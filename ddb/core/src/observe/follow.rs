//! Opt-in session discovery. The configured local helper resolves an
//! immutable identity twice: on discovery, and immediately before attach.
use std::{
    collections::BTreeMap, os::unix::fs::PermissionsExt, path::Path, sync::Arc, time::Duration,
};

use anyhow::{ensure, Result};
use tokio::task::JoinHandle;
use tracing::warn;

use crate::{
    common::config::{Config, DebuggerBackendKind, OnExit, StaticSessionConfig},
    session::{factory::SessionFactory, supervisor::SessionSupervisor},
    shutdown::ShutdownCtrl,
};

pub(crate) fn validate(config: &Config) -> Result<()> {
    let conf = &config.conf;
    let Some(path) = &conf.follow_provider else {
        ensure!(
            conf.follow_symbols.is_none() && conf.follow_group.is_none(),
            "follow_symbols and follow_group require follow_provider"
        );
        return Ok(());
    };
    ensure!(matches!(conf.debugger.backend, DebuggerBackendKind::Gdb)
        && !conf.sudo && !conf.auto_shutdown && matches!(conf.on_exit, OnExit::DETACH)
        && config.service_discovery.is_none() && config.static_sessions.is_empty(),
        "follow_provider requires unprivileged GDB, detach on exit, auto_shutdown: false and no other session sources");
    ensure!(
        Path::new(path).is_absolute()
            && Path::new(path).is_file()
            && Path::new(path).metadata()?.permissions().mode() & 0o111 != 0
            && !path.contains(['\r', '\n', '\0']),
        "follow_provider requires an absolute local executable path"
    );
    ensure!(
        conf.follow_group
            .as_ref()
            .is_some_and(|name| !name.trim().is_empty()),
        "follow_provider requires a nonempty follow_group"
    );
    ensure!(
        conf.follow_symbols
            .as_ref()
            .is_some_and(|file| Path::new(file).is_absolute()
                && Path::new(file).is_file()
                && !file.contains(['\r', '\n', '\0'])),
        "follow_symbols requires an absolute local symbol file"
    );
    Ok(())
}

fn candidates(
    snapshot: super::Response,
    config: &Config,
    path: &str,
    provider: &mut Option<String>,
) -> Result<BTreeMap<String, StaticSessionConfig>> {
    ensure!(
        provider
            .as_ref()
            .is_none_or(|name| *name == snapshot.provider),
        "follow provider changed identity"
    );
    ensure!(
        snapshot.targets.len() <= 64,
        "follow_provider supports up to 64 targets"
    );
    let group = config.conf.follow_group.as_deref().unwrap_or_default();
    let mut next = BTreeMap::new();
    for target in snapshot.targets {
        let pid = target
            .attributes
            .get("ddb.pid")
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or_default();
        ensure!(
            target.error.is_none()
                && pid > 0
                && target.id.len() <= 4096
                && !target.id.contains(['\r', '\n', '\0'])
                && !target.name.chars().any(char::is_control),
            "incomplete follow snapshot"
        );
        let session = StaticSessionConfig {
            tag: target.name,
            alias: group.to_owned(),
            hash: format!("{}:{group}", snapshot.provider),
            pid,
            binary_path: config.conf.follow_symbols.clone().unwrap_or_default(),
            gdb_remote_pipe: Some(vec![path.into(), "--ddb-attach".into(), target.id.clone()]),
            ..Default::default()
        };
        next.insert(target.id, session);
    }
    *provider = Some(snapshot.provider);
    Ok(next)
}

pub(crate) fn spawn(
    path: String,
    config: Arc<Config>,
    factory: SessionFactory,
    supervisor: Arc<SessionSupervisor>,
    shutdown: Arc<ShutdownCtrl>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut active = BTreeMap::new();
        let mut provider = None;
        while !shutdown.should_shutdown() {
            let result = tokio::select! {
                _ = shutdown.wait_for_exit() => return,
                sample = super::collect(Path::new(&path), Duration::from_secs(10)) =>
                    sample.and_then(|snapshot| candidates(snapshot, &config, &path, &mut provider)),
            };
            match result {
                Err(error) => warn!(%error, "ignoring failed discovery snapshot"),
                Ok(next) => {
                    active.retain(|id, sid| {
                        if next.contains_key(id) {
                            return true;
                        }
                        supervisor.retire_discovered(*sid);
                        false
                    });
                    for (id, session) in next {
                        if shutdown.should_shutdown() {
                            return;
                        }
                        if active.contains_key(&id) {
                            continue;
                        }
                        let result = match factory.create_static(session) {
                            Ok(process) => supervisor.admit(process).await,
                            Err(error) => Err(error),
                        };
                        match result {
                            Ok(sid) => {
                                active.insert(id, sid);
                            }
                            Err(error) => {
                                warn!(?id, %error, "could not attach discovered instance")
                            }
                        }
                    }
                }
            }
            tokio::select! {
                _ = shutdown.wait_for_exit() => return,
                _ = tokio::time::sleep(Duration::from_secs(2)) => {}
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::observe::decode;
    use serde_json::json;

    fn project() -> Config {
        Config::from_str("Conf:\n  follow_provider: /bin/sh\n  follow_group: workers\n  follow_symbols: /bin/sh\n  auto_shutdown: false\n  on_exit: detach").unwrap()
    }

    #[test]
    fn rejects_mixed_sources_unsafe_modes_and_orphan_settings() {
        validate(&Config::default()).unwrap();
        let mut config = project();
        validate(&config).unwrap();
        config.static_sessions.push(Default::default());
        assert!(validate(&config).is_err());
        config.static_sessions.clear();
        config.conf.sudo = true;
        assert!(validate(&config).is_err());
        config.conf.sudo = false;
        config.conf.auto_shutdown = true;
        assert!(validate(&config).is_err());
        config.conf.auto_shutdown = false;
        config.conf.on_exit = OnExit::KILL;
        assert!(validate(&config).is_err());
        config.conf.on_exit = OnExit::DETACH;
        config.conf.follow_provider = None;
        assert!(validate(&config).is_err());
    }

    #[test]
    fn only_the_trusted_program_can_provide_a_transport() {
        let snapshot = decode(
            br#"{"version":1,"provider":"org.test","targets":[
            {"name":"worker","id":"a' x","attributes":{"ddb.pid":"123","command":"arbitrary"}},
            {"name":"worker","id":"b","attributes":{"ddb.pid":"123"}}
        ]}"#,
        )
        .unwrap();
        let next = candidates(snapshot, &project(), "/bin/sh", &mut None).unwrap();
        assert_eq!(next.len(), 2);
        let session = &next["a' x"];
        assert_eq!(session.alias, "workers");
        assert_eq!(session.hash, next["b"].hash);
        assert_eq!(session.pid, 123);
        assert_eq!(session.binary_path, "/bin/sh");
        assert_eq!(
            session.gdb_remote_pipe.as_ref().unwrap(),
            &["/bin/sh", "--ddb-attach", "a' x"]
        );
    }

    #[test]
    fn only_complete_snapshots_can_change_membership_or_pin_provider() {
        let valid = json!({"name":"worker","id":"x","attributes":{"ddb.pid":"42"}});
        let snapshot = |targets| {
            let data = json!({"version":1, "provider":"example.source", "targets":targets});
            decode(&serde_json::to_vec(&data).unwrap())
        };
        let config = project();
        let mut provider = None;
        assert!(snapshot(vec![valid.clone(), valid.clone()]).is_err());
        for invalid in [
            json!({"name":"other","id":"y"}),
            json!({"name":"other","id":"y","attributes":{"ddb.pid":"0"}}),
            json!({"name":"other","id":"y","attributes":{"ddb.pid":"10"},"error":"missing"}),
            json!({"name":"other","id":"y\n","attributes":{"ddb.pid":"10"}}),
        ] {
            let input = snapshot(vec![valid.clone(), invalid]).unwrap();
            assert!(candidates(input, &config, "/bin/sh", &mut provider).is_err());
            assert_eq!(provider, None);
        }
        let too_many = (0..65)
            .map(|i| json!({"name":"worker","id":i.to_string(),"attributes":{"ddb.pid":"1"}}))
            .collect();
        assert!(candidates(
            snapshot(too_many).unwrap(),
            &config,
            "/bin/sh",
            &mut provider
        )
        .is_err());
        let empty = snapshot(vec![]).unwrap();
        assert!(candidates(empty, &config, "/bin/sh", &mut provider)
            .unwrap()
            .is_empty());
        assert_eq!(provider.as_deref(), Some("example.source"));
        let mut changed = snapshot(vec![valid]).unwrap();
        changed.provider = "another.source".into();
        assert!(candidates(changed, &config, "/bin/sh", &mut provider).is_err());
    }
}
