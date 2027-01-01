//! Publish bounded, read-only provider state through API v2. Readers never
//! execute a provider or wait for a sample.
use std::{
    sync::{Arc, Weak},
    time::Duration,
};

use crate::plugin::host::Source;
use anyhow::Result;
use ddb_api_extension::{ExtensionProvider, ExtensionSchema, ProviderError};
use ddb_api_types::v2::{
    extension_payload, ExtensionDescriptor, ExtensionPayload, PermissionScope,
};
use serde::Serialize;
use sha2::{Digest, Sha256};
use tokio::sync::watch;

use super::{Response, Target};
use crate::state::RuntimeModel;

pub(super) const MAX_BYTES: usize = 128 * 1024;
const MAX_TARGETS: usize = 1000;

const OBSERVATIONS: Definition = Definition {
    id: "ddb.observations",
    title: "External observations",
    description: "Latest provider values by instance",
    uri: "urn:ddb:observations:state:v1",
    schema: include_str!("observations.schema.json"),
};

#[derive(Debug)]
pub(super) struct Definition {
    pub id: &'static str,
    pub title: &'static str,
    pub description: &'static str,
    pub uri: &'static str,
    pub schema: &'static str,
}

#[derive(Debug)]
struct Publication {
    definition: &'static Definition,
    document: watch::Receiver<String>,
}

pub(super) struct Publisher {
    model: Weak<RuntimeModel>,
    sender: watch::Sender<String>,
}

impl Publisher {
    pub(super) fn publish(&self, data: String) {
        if *self.sender.borrow() == data {
            return;
        }
        if self.sender.send(data).is_ok() {
            if let Some(model) = self.model.upgrade() {
                model.extension_state_changed();
            }
        }
    }

    pub(super) async fn closed(&self) {
        self.sender.closed().await;
    }
}

pub(super) fn channel(
    definition: &'static Definition,
    model: &Arc<RuntimeModel>,
    initial: String,
) -> Result<(Arc<dyn ExtensionProvider>, Publisher)> {
    let (sender, document) = watch::channel(initial);
    Ok((
        Arc::new(Publication {
            definition,
            document,
        }),
        Publisher {
            model: Arc::downgrade(model),
            sender,
        },
    ))
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum Status {
    Waiting,
    Ready,
    Partial,
    Failed,
    LimitExceeded,
}

#[derive(Serialize)]
struct Observations<'a> {
    status: Status,
    provider: Option<&'a str>,
    targets: &'a [Target],
}

fn document(status: Status, provider: Option<&str>, targets: &[Target]) -> String {
    serde_json::to_string(&Observations {
        status,
        provider,
        targets,
    })
    .expect("observations contain only JSON values")
}

fn sample(result: Result<Response>) -> String {
    let Ok(response) = result else {
        return document(Status::Failed, None, &[]);
    };
    let provider = Some(response.provider.as_str());
    if response.targets.len() <= MAX_TARGETS {
        let status = if response.targets.iter().any(|t| t.error.is_some()) {
            Status::Partial
        } else {
            Status::Ready
        };
        let state = document(status, provider, &response.targets);
        if state.len() <= MAX_BYTES {
            return state;
        }
    }
    // A prefix of the sample could be mistaken for complete membership.
    document(Status::LimitExceeded, provider, &[])
}

pub(crate) fn start(
    source: Arc<Source>,
    membership: Option<watch::Sender<Option<Response>>>,
    model: &Arc<RuntimeModel>,
) -> Result<Arc<dyn ExtensionProvider>> {
    let (publication, publisher) =
        channel(&OBSERVATIONS, model, document(Status::Waiting, None, &[]))?;

    tokio::spawn(async move {
        let poll = async {
            loop {
                let result = super::collect_command(source.command(), Duration::from_secs(10))
                    .await
                    .and_then(|response| {
                        anyhow::ensure!(response.provider == source.id, "wrong snapshot origin");
                        Ok(response)
                    });
                if let (Ok(response), Some(tx)) = (&result, &membership) {
                    tx.send_replace(Some(response.clone()));
                }
                publisher.publish(sample(result));
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
        };
        tokio::select! {
            _ = publisher.closed() => {},
            _ = poll => {},
        }
    });
    Ok(publication)
}

impl ExtensionProvider for Publication {
    fn descriptor(&self) -> ExtensionDescriptor {
        let definition = self.definition;
        ExtensionDescriptor {
            extension_id: definition.id.into(),
            owner: "DDB".into(),
            version: "1".into(),
            title: definition.title.into(),
            description: definition.description.into(),
            schema_uri: definition.uri.into(),
            schema_hash: format!("{:x}", Sha256::digest(definition.schema)),
            required_scopes: vec![PermissionScope::Read as i32],
            minimum_api_version: Some("v2".into()),
            ..Default::default()
        }
    }

    fn schemas(&self) -> Vec<ExtensionSchema> {
        vec![ExtensionSchema {
            uri: self.definition.uri.into(),
            media_type: "application/schema+json".into(),
            content: self.definition.schema.as_bytes().to_vec(),
        }]
    }

    fn state(&self) -> Result<Vec<ExtensionPayload>, ProviderError> {
        Ok(vec![ExtensionPayload {
            extension_id: self.definition.id.into(),
            schema_version: "1".into(),
            schema_uri: self.definition.uri.into(),
            media_type: "application/json".into(),
            payload: Some(extension_payload::Payload::PayloadJson(
                self.document.borrow().clone(),
            )),
        }])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};

    fn state(targets: Vec<Value>) -> Value {
        let source = json!({"version":1,"provider":"demo.app","targets":targets});
        let response = super::super::decode(&serde_json::to_vec(&source).unwrap()).unwrap();
        let payload = sample(Ok(response));
        assert!(payload.len() <= MAX_BYTES);
        serde_json::from_str(&payload).unwrap()
    }

    #[test]
    fn empty_sample_identifies_its_provider() {
        assert_eq!(
            state(vec![]),
            json!({"status":"ready","provider":"demo.app","targets":[]})
        );
    }

    #[test]
    fn both_limits_replace_the_whole_sample() {
        let mut targets: Vec<_> = (0..MAX_TARGETS)
            .map(|id| json!({"id":id.to_string(),"name":"worker"}))
            .collect();
        assert_eq!(state(targets.clone())["status"], "ready");
        targets.push(json!({"id":"last","name":"worker"}));
        let large =
            vec![json!({"id":"a","name":"worker","values":{"s":"\n".repeat(MAX_BYTES / 2)}})];
        for input in [targets, large] {
            assert_eq!(
                state(input),
                json!({"status":"limit_exceeded","provider":"demo.app","targets":[]})
            );
        }
    }
}
