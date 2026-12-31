//! One bounded window per backend. Reading extension state never starts a process.
use anyhow::{ensure, Context, Result};
use ddb_api_client::{
    v2::{extension_payload, ListExtensionStatesRequest},
    ClientConfig, DdbClient,
};
use ddb_api_extension::ExtensionProvider;
use serde::Deserialize;
use serde_json::json;
use std::{collections::VecDeque, path::Path, sync::Arc, time::Duration};
use tokio::time::{interval, MissedTickBehavior};

use super::{Record, Stream};
use crate::{
    observe::panel::{self, Publisher, Table},
    state::RuntimeModel,
};

const TABLE: Table = Table {
    id: "ddb.executions",
    uri: "urn:ddb:executions:journal:v1",
    title: "Execution events",
    description: "Recent execution contexts and originating target instances",
    presentation: "executions",
    presentation_title: "Latest",
    columns: &["Sequence", "Event", "Context", "Target"],
    schema: r#"{"type":"object","required":["presentations","journal","status","evicted","gaps"],
        "properties":{"presentations":{"type":"object"},"journal":{"type":"string"},
        "status":{"enum":["waiting","live","ended","failed"]},"evicted":{"type":"integer","minimum":0},
        "gaps":{"type":"integer","minimum":0}}}"#,
};

#[derive(Default)]
struct Window {
    records: VecDeque<(String, [String; 4])>,
    bytes: usize,
    evicted: u64,
    gaps: u64,
}

impl Window {
    fn append(&mut self, record: Record) -> Result<()> {
        self.gaps += record.gap;
        let mut line = serde_json::to_string(&record)?;
        line.push('\n');
        let e = record.event;
        self.bytes += line.len();
        self.records
            .push_back((line, [e.seq.to_string(), e.kind, e.context, e.target]));
        while self.records.len() > 64 || self.bytes > 128 * 1024 {
            let (line, _) = self.records.pop_front().expect("over capacity");
            self.bytes -= line.len();
            self.evicted += 1;
        }
        Ok(())
    }

    fn document(&self, status: &str) -> String {
        let mut journal = String::with_capacity(self.bytes);
        let mut rows = vec![[
            "DDB".to_owned(),
            status.to_owned(),
            format!("{} evicted", self.evicted),
            format!("{} gaps", self.gaps),
        ]];
        for (line, _) in &self.records {
            journal.push_str(line);
        }
        rows.extend(self.records.iter().rev().map(|(_, row)| row.clone()));
        json!({"presentations":{"executions":{"rows":rows}},"status":status,"evicted":self.evicted,
               "gaps":self.gaps,"journal":journal})
        .to_string()
    }
}

pub(crate) fn start(path: &Path, model: &Arc<RuntimeModel>) -> Result<Arc<dyn ExtensionProvider>> {
    let mut window = Window::default();
    let (panel, publisher) = panel::channel(&TABLE, path, model, window.document("waiting"))?;
    let path = path.to_owned();
    tokio::spawn(async move {
        tokio::select! {
            _ = publisher.closed() => {},
            result = pump(&path,&mut window,&publisher) => {
                let status = if result.is_ok() { "ended" } else { "failed" };
                publisher.publish(window.document(status));
            }
        }
    });
    Ok(panel)
}

async fn pump(path: &Path, window: &mut Window, publisher: &Publisher) -> Result<()> {
    let mut stream = Stream::open(path, Duration::from_secs(300)).await?;
    let mut refresh = interval(Duration::from_millis(100));
    refresh.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut changed = false;
    loop {
        // Keep the same pending read across ticks so a partial frame survives refresh.
        let next = stream.next();
        tokio::pin!(next);
        loop {
            tokio::select! {
                _ = refresh.tick(), if changed => {
                    publisher.publish(window.document("live"));
                    changed = false;
                }
                result = &mut next => {
                    let Some(record) = result? else { return Ok(()) };
                    window.append(record)?;
                    changed = true;
                    break;
                }
            }
        }
    }
}

#[derive(Deserialize)]
pub(super) struct Snapshot {
    pub journal: String,
    status: String,
    evicted: u64,
    gaps: u64,
}

impl Snapshot {
    pub fn incomplete(&self) -> bool {
        self.status == "failed" || self.evicted != 0 || self.gaps != 0
    }
}

pub(super) async fn fetch(endpoint: &str, timeout: Duration) -> Result<Snapshot> {
    let mut config = ClientConfig::new(endpoint);
    config.bearer_token = std::env::var("DDB_API_TOKEN").ok();
    config.request_timeout = timeout;
    let client = DdbClient::new(config)?;
    let response = client
        .list_extension_states(ListExtensionStatesRequest {
            extension_id: Some(TABLE.id.into()),
            ..Default::default()
        })
        .await?;
    let json = response
        .extension_states
        .iter()
        .filter(|e| e.extension_id == TABLE.id)
        .flat_map(|e| e.payloads.iter())
        .find_map(|p| match &p.payload {
            Some(extension_payload::Payload::PayloadJson(data))
                if p.schema_uri == TABLE.uri && p.schema_version == "1" =>
            {
                Some(data)
            }
            _ => None,
        })
        .context("backend has no execution events extension")?;
    let snapshot: Snapshot = serde_json::from_str(json)?;
    ensure!(
        !snapshot.journal.is_empty(),
        "no recorded events (provider {})",
        snapshot.status
    );
    Ok(snapshot)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn window_shows_newest_first_but_replays_in_sequence_and_accounts_for_loss() {
        let mut window = Window::default();
        for seq in 1..=66_u64 {
            let event=serde_json::from_value(json!({"provider":"lab.runs","version":1,"epoch":"example","seq":seq,"kind":"update","target":"server-1","context":"task"})).unwrap();
            window
                .append(Record {
                    event,
                    received_ms: 1,
                    gap: 0,
                    filtered: false,
                    capture: None,
                })
                .unwrap();
        }
        let document = window.document("ended");
        let data: serde_json::Value = serde_json::from_str(&document).unwrap();
        assert_eq!(data["presentations"]["executions"]["rows"][1][0], "66");
        let snapshot: Snapshot = serde_json::from_str(&document).unwrap();
        assert_eq!(snapshot.evicted, 2);
        assert!(snapshot.incomplete());
        let seq = snapshot
            .journal
            .lines()
            .map(|line| {
                serde_json::from_str::<serde_json::Value>(line).unwrap()["event"]["seq"]
                    .as_u64()
                    .unwrap()
            })
            .collect::<Vec<_>>();
        assert_eq!(seq, (3..=66).collect::<Vec<_>>());
    }
}
