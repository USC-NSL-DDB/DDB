//! Publish a bounded view of a trusted provider through API v2. Provider
//! execution stays outside state() and never holds the runtime model.
use std::{path::Path, sync::Arc, time::Duration};

use anyhow::{ensure, Result};
use ddb_api_extension::{ExtensionProvider, ExtensionSchema, ProviderError};
use ddb_api_types::v2::{
    extension_payload, ExtensionColumnDescriptor, ExtensionDescriptor, ExtensionPayload,
    ExtensionPresentationDescriptor, ExtensionPresentationKind, PermissionScope,
};
use serde_json::json;
use sha2::{Digest, Sha256};
use tokio::sync::watch;

use crate::state::RuntimeModel;

const ID: &str = "ddb.observations";
const URI: &str = "urn:ddb:observations:table:v1";
const SCHEMA: &str = r#"{
    "type":"object","required":["presentations"],
    "properties":{"presentations":{"type":"object","required":["observations"],
        "properties":{"observations":{"type":"object","required":["rows"],
            "properties":{"rows":{"type":"array","maxItems":1000,
                "items":{"type":"array","minItems":3,"maxItems":3,"items":{"type":"string"}}}}}}}}
}"#;

#[derive(Debug)]
struct Panel(watch::Receiver<String>);

fn document(rows: Vec<[String; 3]>) -> String {
    json!({"presentations":{"observations":{"rows":rows}}}).to_string()
}

fn status(message: &str) -> String {
    document(vec![["DDB".into(), "status".into(), message.into()]])
}

fn render(response: super::Response) -> String {
    let Some(rows) = table_rows(response) else {
        return status("Panel limit exceeded. Narrow the provider selection.");
    };
    if rows.is_empty() {
        return status("No matching targets");
    }
    document(rows)
}

fn table_rows(response: super::Response) -> Option<Vec<[String; 3]>> {
    let mut rows = vec![];
    let mut size = 0;
    for target in response.targets {
        let mut add = |key: &str, value: String| {
            size += target.name.len() + key.len() + value.len();
            if rows.len() >= 1000 || size > 128 * 1024 {
                return None;
            }
            rows.push([target.name.clone(), key.into(), value]);
            Some(())
        };
        add("instance", target.id)?;
        if let Some(coordinate) = target.coordinate {
            add("coordinate", coordinate)?;
        }
        if let Some(error) = target.error {
            add("error", error)?;
        }
        for (key, value) in target.values {
            add(&key, value.to_string())?;
        }
    }
    Some(rows)
}

pub(crate) fn start(path: &Path, model: &Arc<RuntimeModel>) -> Result<Arc<dyn ExtensionProvider>> {
    ensure!(
        path.is_absolute() && path.is_file(),
        "Conf.observation_provider must be an absolute path to a trusted executable"
    );
    let path = path.to_owned();
    let (sender, receiver) = watch::channel(status("Collecting observations"));
    let model = Arc::downgrade(model);
    tokio::spawn(async move {
        loop {
            let next = tokio::select! {
                _ = sender.closed() => return,
                result = super::collect(&path, Duration::from_secs(10)) => match result {
                    Ok(response) => render(response),
                    Err(_) => status("Provider failed. Check locally with ddb observe."),
                },
            };
            if *sender.borrow() != next {
                if sender.send(next).is_err() {
                    return;
                }
                let Some(model) = model.upgrade() else { return };
                model.extension_state_changed();
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    });
    Ok(Arc::new(Panel(receiver)))
}

impl ExtensionProvider for Panel {
    fn descriptor(&self) -> ExtensionDescriptor {
        let columns = ["Target", "Field", "Value"]
            .into_iter()
            .map(|name| ExtensionColumnDescriptor {
                id: name.to_ascii_lowercase(),
                title: name.into(),
                value_type: Some("string".into()),
            })
            .collect();
        ExtensionDescriptor {
            extension_id: ID.into(),
            owner: "DDB".into(),
            version: "1".into(),
            title: "External observations".into(),
            description: "Latest provider values by instance".into(),
            schema_uri: URI.into(),
            schema_hash: format!("{:x}", Sha256::digest(SCHEMA)),
            required_scopes: vec![PermissionScope::Read as i32],
            presentations: vec![ExtensionPresentationDescriptor {
                id: "observations".into(),
                title: "Observations".into(),
                kind: ExtensionPresentationKind::Table as i32,
                columns,
                ..Default::default()
            }],
            minimum_api_version: Some("v2".into()),
            ..Default::default()
        }
    }

    fn schemas(&self) -> Vec<ExtensionSchema> {
        vec![ExtensionSchema {
            uri: URI.into(),
            media_type: "application/schema+json".into(),
            content: SCHEMA.as_bytes().to_vec(),
        }]
    }

    fn state(&self) -> Result<Vec<ExtensionPayload>, ProviderError> {
        Ok(vec![ExtensionPayload {
            extension_id: ID.into(),
            schema_version: "1".into(),
            schema_uri: URI.into(),
            media_type: "application/json".into(),
            payload: Some(extension_payload::Payload::PayloadJson(
                self.0.borrow().clone(),
            )),
        }])
    }
}
