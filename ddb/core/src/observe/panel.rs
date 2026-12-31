//! Publish a bounded view of a trusted provider through API v2. Provider
//! execution stays outside state() and never holds the runtime model.
use std::{
    path::Path,
    sync::{Arc, Weak},
    time::Duration,
};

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

const OBSERVATION_SCHEMA: &str = r#"{
    "type":"object","required":["presentations"],
    "properties":{"presentations":{"type":"object","required":["observations"],
        "properties":{"observations":{"type":"object","required":["rows"],
            "properties":{"rows":{"type":"array","maxItems":1000,
                "items":{"type":"array","minItems":3,"maxItems":3,"items":{"type":"string"}}}}}}}}
}"#;

const OBSERVATIONS: Table = Table {
    id: "ddb.observations",
    title: "External observations",
    description: "Latest provider values by instance",
    presentation: "observations",
    presentation_title: "Observations",
    columns: &["Target", "Field", "Value"],
    uri: "urn:ddb:observations:table:v1",
    schema: OBSERVATION_SCHEMA,
};

#[derive(Debug)]
pub(super) struct Table {
    pub id: &'static str,
    pub title: &'static str,
    pub description: &'static str,
    pub presentation: &'static str,
    pub presentation_title: &'static str,
    pub columns: &'static [&'static str],
    pub uri: &'static str,
    pub schema: &'static str,
}

#[derive(Debug)]
struct Panel {
    table: &'static Table,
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
    table: &'static Table,
    path: &Path,
    model: &Arc<RuntimeModel>,
    initial: String,
) -> Result<(Arc<dyn ExtensionProvider>, Publisher)> {
    ensure!(
        path.is_absolute() && path.is_file(),
        "{} requires an absolute path to a trusted executable",
        table.id
    );
    let (sender, document) = watch::channel(initial);
    Ok((
        Arc::new(Panel { table, document }),
        Publisher {
            model: Arc::downgrade(model),
            sender,
        },
    ))
}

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
    let (panel, publisher) = channel(
        &OBSERVATIONS,
        path,
        model,
        status("Collecting observations"),
    )?;
    let path = path.to_owned();
    tokio::spawn(async move {
        let sample = async {
            loop {
                let next = match super::collect(&path, Duration::from_secs(10)).await {
                    Ok(response) => render(response),
                    Err(_) => status("Provider failed. Check locally with ddb observe."),
                };
                publisher.publish(next);
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
        };
        tokio::select! {
            _ = publisher.closed() => {},
            _ = sample => {},
        }
    });
    Ok(panel)
}

impl ExtensionProvider for Panel {
    fn descriptor(&self) -> ExtensionDescriptor {
        let columns = self
            .table
            .columns
            .iter()
            .copied()
            .map(|name| ExtensionColumnDescriptor {
                id: name.to_ascii_lowercase(),
                title: name.into(),
                value_type: Some("string".into()),
            })
            .collect();
        ExtensionDescriptor {
            extension_id: self.table.id.into(),
            owner: "DDB".into(),
            version: "1".into(),
            title: self.table.title.into(),
            description: self.table.description.into(),
            schema_uri: self.table.uri.into(),
            schema_hash: format!("{:x}", Sha256::digest(self.table.schema)),
            required_scopes: vec![PermissionScope::Read as i32],
            presentations: vec![ExtensionPresentationDescriptor {
                id: self.table.presentation.into(),
                title: self.table.presentation_title.into(),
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
            uri: self.table.uri.into(),
            media_type: "application/schema+json".into(),
            content: self.table.schema.as_bytes().to_vec(),
        }]
    }

    fn state(&self) -> Result<Vec<ExtensionPayload>, ProviderError> {
        Ok(vec![ExtensionPayload {
            extension_id: self.table.id.into(),
            schema_version: "1".into(),
            schema_uri: self.table.uri.into(),
            media_type: "application/json".into(),
            payload: Some(extension_payload::Payload::PayloadJson(
                self.document.borrow().clone(),
            )),
        }])
    }
}
