//! Opt-in session discovery. The configured local helper resolves an
//! immutable identity twice: on discovery, and immediately before attach.
use std::{collections::BTreeMap, path::Path, sync::Arc};

use anyhow::{ensure, Result};
use tokio::task::JoinHandle;
use tracing::warn;

use crate::{
    common::config::{Config, DebuggerBackendKind, OnExit, StaticSessionConfig},
    session::{factory::SessionFactory, supervisor::SessionSupervisor},
    shutdown::ShutdownCtrl,
};

#[derive(Clone)]
pub(crate) struct Membership {
    pub source: Arc<crate::plugin::host::Source>,
    pub snapshots: tokio::sync::watch::Receiver<Option<super::Response>>,
}

fn grant(config: &Config) -> Option<&crate::plugin::host::Attachment> {
    config.conf.plugins.iter().find_map(|p| p.attach.as_ref())
}

pub(crate) fn validate(config: &Config) -> Result<()> {
    let conf = &config.conf;
    let Some(attach) = grant(config) else {
        return Ok(());
    };
    ensure!(matches!(conf.debugger.backend, DebuggerBackendKind::Gdb)
        && !conf.sudo && !conf.auto_shutdown && matches!(conf.on_exit, OnExit::DETACH)
        && config.service_discovery.is_none(),
        "attachment requires unprivileged GDB, detach on exit, auto_shutdown: false and ServiceDiscovery disabled");
    ensure!(!attach.group.trim().is_empty(), "empty attachment group");
    let mut tags = std::collections::BTreeSet::new();
    for session in &config.static_sessions {
        ensure!(
            !session.tag.trim().is_empty() && tags.insert(&session.tag),
            "static sessions alongside discovery need distinct nonempty tags"
        );
        ensure!(
            !session.hash.trim().is_empty() && session.alias != attach.group,
            "static sessions require a separate group from discovered targets"
        );
        ensure!(
            !matches!(session.on_exit, Some(OnExit::KILL)),
            "all sessions must detach on exit with discovery enabled"
        );
    }
    let file = &attach.symbols;
    ensure!(
        Path::new(file).is_absolute()
            && Path::new(file).is_file()
            && !file.contains(['\r', '\n', '\0']),
        "attachment requires an absolute local symbol file"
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
        "attachment supports up to 64 targets"
    );
    let attach = grant(config).ok_or_else(|| anyhow::anyhow!("missing attachment grant"))?;
    let group = &attach.group;
    let hash = format!("{}:{group}", snapshot.provider);
    // Reject the entire sample before retiring or admitting any session.
    // Breakpoints follow group hashes and subscriptions may select tags.
    for session in &config.static_sessions {
        ensure!(
            session.hash != hash,
            "static and discovered group hashes overlap"
        );
        ensure!(
            snapshot.targets.iter().all(|t| t.name != session.tag),
            "discovered target shadows a static session tag"
        );
    }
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
            alias: group.clone(),
            hash: hash.clone(),
            pid,
            binary_path: attach.symbols.clone(),
            gdb_remote_pipe: Some(vec![
                "/usr/bin/env".into(),
                "-i".into(),
                "PATH=/usr/bin:/bin".into(),
                path.into(),
                "--ddb-attach".into(),
                target.id.clone(),
            ]),
            ..Default::default()
        };
        next.insert(target.id, session);
    }
    *provider = Some(snapshot.provider);
    Ok(next)
}

pub(crate) fn spawn(
    mut membership: Membership,
    config: Arc<Config>,
    factory: SessionFactory,
    supervisor: Arc<SessionSupervisor>,
    shutdown: Arc<ShutdownCtrl>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut active = BTreeMap::new();
        let mut provider = None;
        while !shutdown.should_shutdown() {
            tokio::select! {
                _ = shutdown.wait_for_exit() => return,
                changed = membership.snapshots.changed()=>if changed.is_err(){return},
            }
            let Some(snapshot) = membership.snapshots.borrow_and_update().clone() else {
                continue;
            };
            let Some(path) = membership.source.path.to_str() else {
                return;
            };
            let result = candidates(snapshot, &config, path, &mut provider);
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
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::observe::decode;
    use serde_json::json;

    fn project() -> Config {
        Config::from_str("Conf:\n  plugins: [{id: org.test, path: /bin/sh, sha256: test, roles: [observations], attach: {group: workers, symbols: /bin/sh}}]\n  auto_shutdown: false\n  on_exit: detach").unwrap()
    }

    #[test]
    fn rejects_unsafe_modes_and_orphan_settings() {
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
        config.conf.plugins[0]
            .attach
            .as_mut()
            .unwrap()
            .group
            .clear();
        assert!(validate(&config).is_err());
    }

    #[test]
    fn static_sessions_stay_outside_discovery_groups_and_selections() {
        let mut config = project();
        let caller = StaticSessionConfig {
            tag: "client".into(),
            alias: "clients".into(),
            hash: "local".into(),
            pid: 42,
            ..Default::default()
        };
        config.static_sessions.push(caller.clone());
        validate(&config).unwrap();
        let sample = || {
            decode(
                br#"{"version":1,"provider":"org.test","targets":[
            {"name":"worker","id":"a","attributes":{"ddb.pid":"123"}}
        ]}"#,
            )
            .unwrap()
        };
        let next = candidates(sample(), &config, "/bin/sh", &mut None).unwrap();
        assert_eq!(next.len(), 1);
        assert_eq!(next["a"].hash, "org.test:workers");
        config.static_sessions[0].tag = "worker".into();
        let mut provider = None;
        assert!(candidates(sample(), &config, "/bin/sh", &mut provider).is_err());
        config.static_sessions[0] = caller.clone();
        config.static_sessions[0].hash = "org.test:workers".into();
        assert!(candidates(sample(), &config, "/bin/sh", &mut provider).is_err());
        assert!(provider.is_none());
        config.static_sessions[0] = caller.clone();
        config.static_sessions[0].alias = "workers".into();
        assert!(validate(&config).is_err());
        config.static_sessions[0] = caller.clone();
        config.static_sessions[0].on_exit = Some(OnExit::KILL);
        assert!(validate(&config).is_err());
        config.static_sessions = vec![caller.clone(), caller];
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
            &[
                "/usr/bin/env",
                "-i",
                "PATH=/usr/bin:/bin",
                "/bin/sh",
                "--ddb-attach",
                "a' x"
            ]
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
