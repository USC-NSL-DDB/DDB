//! Operator grants for installed producers. The staged program stays alive
//! through every poll and remote attachment, even if the install changes.
use super::{artifact, Package};
use anyhow::{ensure, Result};
use serde::{Deserialize, Serialize};
use std::{path::PathBuf, sync::Arc};
use tokio::process::Command;

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Role {
    Actions,
    Observations,
    Events,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Attachment {
    pub group: String,
    pub symbols: String,
}

#[derive(Debug)]
pub(crate) struct Source {
    pub id: String,
    pub path: PathBuf,
    _dir: tempfile::TempDir,
}

impl Source {
    fn stage(package: &Package) -> Result<Arc<Self>> {
        let dir = tempfile::tempdir()?;
        let path = artifact::install(&package.path, &package.sha256, dir.path())?;
        std::fs::write(
            dir.path().join("settings.json"),
            serde_json::to_vec(&package.settings)?,
        )?;
        Ok(Arc::new(Self {
            id: package.id.clone(),
            path,
            _dir: dir,
        }))
    }

    pub fn command(&self) -> Command {
        super::isolated(&self.path, self._dir.path())
    }
}

#[derive(Default)]
pub(crate) struct Sources {
    pub observations: Option<Arc<Source>>,
    pub events: Option<Arc<Source>>,
}

impl Sources {
    pub fn stage(packages: &[Package]) -> Result<Self> {
        let mut sources = Self::default();
        for pkg in packages {
            ensure!(!pkg.roles.is_empty(), "missing plugin roles");
            ensure!(
                pkg.roles.contains(&Role::Actions) || pkg.services.is_empty(),
                "only actions can receive callbacks"
            );
            ensure!(
                pkg.attach.is_none() || pkg.roles.contains(&Role::Observations),
                "attachment requires observations"
            );
            if pkg.roles.iter().any(|r| *r != Role::Actions) {
                crate::observe::provider::validate_name(&pkg.id)?;
                let source = Source::stage(pkg)?;
                for role in &pkg.roles {
                    let slot = match role {
                        Role::Actions => continue,
                        Role::Observations => &mut sources.observations,
                        Role::Events => &mut sources.events,
                    };
                    ensure!(
                        slot.replace(source.clone()).is_none(),
                        "duplicate source role {role:?}"
                    );
                }
            }
        }
        Ok(sources)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use sha2::{Digest, Sha256};

    #[test]
    fn sources_require_unique_roles_explicit_grants_and_verified_bytes() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let code = b"#!/bin/sh\nexit 0\n";
        std::fs::write(file.path(), code).unwrap();
        let mut pkg: Package = serde_json::from_value(json!({
            "id":"example.source","path":file.path(),"sha256":format!("{:x}",Sha256::digest(code)),
            "roles":["observations","events"],"settings":{"group":"workers"}
        }))
        .unwrap();
        let staged = Sources::stage(std::slice::from_ref(&pkg)).unwrap();
        let first = staged.observations.unwrap();
        assert!(Arc::ptr_eq(&first, &staged.events.unwrap()));
        assert_eq!(
            std::fs::read_to_string(first.path.with_file_name("settings.json")).unwrap(),
            r#"{"group":"workers"}"#
        );
        assert!(Sources::stage(&[pkg.clone(), pkg.clone()]).is_err());
        pkg.roles.remove(&Role::Observations);
        pkg.attach = Some(Attachment {
            group: "workers".into(),
            symbols: "/bin/sh".into(),
        });
        assert!(Sources::stage(std::slice::from_ref(&pkg)).is_err());
        pkg.attach = None;
        std::fs::write(file.path(), b"changed").unwrap();
        assert!(Sources::stage(&[pkg]).is_err());
        assert_eq!(std::fs::read(&first.path).unwrap(), code);
    }
}
