//! An event describes one execution context at one target incarnation.
use std::collections::BTreeMap;

use anyhow::{ensure, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::super::provider;

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Event {
    pub version: u32,
    pub provider: String,
    pub epoch: String,
    pub seq: u64,
    pub kind: String,
    pub target: String,
    pub context: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trace: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub occurred_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub binding: Option<Binding>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub links: Vec<Link>,
    #[serde(default)]
    pub values: BTreeMap<String, Value>,
}

/// A stop-scoped association. It confers no debugger control authority.
#[derive(Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(super) struct Binding {
    pub server: String,
    pub session: String,
    pub thread: String,
    pub stop: String,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Link {
    pub kind: String,
    pub to: String,
    pub evidence: Evidence,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_ms: Option<u64>,
}

#[derive(Debug, Deserialize, Serialize, Copy, Clone, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub(super) enum Evidence {
    Observed,
    Inferred,
}

fn identifier(s: &str) -> Result<()> {
    ensure!(
        s.len() <= 512 && !s.trim().is_empty() && !s.chars().any(char::is_control),
        "invalid event identifier"
    );
    Ok(())
}

impl Event {
    pub(super) fn validate(&self) -> Result<()> {
        ensure!(
            self.version == 1 && self.seq > 0,
            "expected event v1 with positive sequence"
        );
        provider::validate_name(&self.provider)?;
        for s in [&self.epoch, &self.kind, &self.context, &self.target]
            .into_iter()
            .chain(self.trace.iter())
            .chain(self.key.iter())
        {
            identifier(s)?;
        }
        if let Some(b) = &self.binding {
            for s in [&b.server, &b.session, &b.thread, &b.stop] {
                identifier(s)?;
            }
        }
        ensure!(self.links.len() <= 32, "too many event relationships");
        for link in &self.links {
            identifier(&link.kind)?;
            identifier(&link.to)?;
        }
        Ok(())
    }
}
