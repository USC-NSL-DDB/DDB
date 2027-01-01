//! One bounded window per backend. Reading extension state never starts a process.
use anyhow::{ensure, Context, Result};
use ddb_api_client::{
    v2::{extension_payload, ListExtensionStatesRequest},
    ClientConfig, DdbClient,
};
use ddb_api_extension::ExtensionProvider;
use serde::{Deserialize, Serialize};
use std::{collections::VecDeque, sync::Arc, time::Duration};
use tokio::time::{interval, MissedTickBehavior};

use super::{graph::History, Record, Stream};
use crate::plugin::host::Source;
use crate::{
    observe::publication::{self, Definition, Publisher, MAX_BYTES},
    state::RuntimeModel,
};

const EXECUTIONS: Definition = Definition {
    id: "ddb.executions",
    uri: "urn:ddb:executions:state:v1",
    title: "Execution events",
    description: "Recent execution contexts and originating target instances",
    schema: include_str!("executions.schema.json"),
};

const MAX_RECORDS: usize = 64;
// Reserve enough room for all field names, the longest status and two u64 counters.
const ENVELOPE_BYTES: usize = 128;

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Status {
    Waiting,
    Live,
    Ended,
    Failed,
}

#[derive(Serialize, Deserialize)]
struct Snapshot<T> {
    status: Status,
    evicted: u64,
    gaps: u64,
    records: Vec<T>,
}

#[derive(Default)]
struct Window {
    records: VecDeque<(usize, Record)>,
    bytes: usize,
    evicted: u64,
    gaps: u64,
}

impl Window {
    fn append(&mut self, record: Record) -> Result<()> {
        // Include a separator so even an array of small records fits the budget.
        let size = serde_json::to_vec(&record)?.len() + 1;
        self.gaps += record.gap;
        self.bytes += size;
        self.records.push_back((size, record));
        while self.records.len() > MAX_RECORDS || self.bytes + ENVELOPE_BYTES > MAX_BYTES {
            let (size, _) = self.records.pop_front().expect("over capacity");
            self.bytes -= size;
            self.evicted += 1;
        }
        Ok(())
    }

    fn document(&self, status: Status) -> String {
        serde_json::to_string(&Snapshot {
            status,
            evicted: self.evicted,
            gaps: self.gaps,
            records: self.records.iter().map(|(_, record)| record).collect(),
        })
        .expect("execution events contain only JSON values")
    }
}

pub(crate) fn start(
    source: Arc<Source>,
    model: &Arc<RuntimeModel>,
) -> Result<Arc<dyn ExtensionProvider>> {
    let mut window = Window::default();
    let (state, publisher) =
        publication::channel(&EXECUTIONS, model, window.document(Status::Waiting))?;

    tokio::spawn(async move {
        tokio::select! {
            _ = publisher.closed() => {},
            result = pump(&source, &mut window, &publisher) => {
                let status = if result.is_ok() { Status::Ended } else { Status::Failed };
                publisher.publish(window.document(status));
            }
        }
    });
    Ok(state)
}

async fn pump(source: &Source, window: &mut Window, publisher: &Publisher) -> Result<()> {
    let mut stream = Stream::start(source.command(), Duration::from_secs(300)).await?;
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
                    publisher.publish(window.document(Status::Live));
                    changed = false;
                }
                result = &mut next => {
                    let Some(record) = result? else { return Ok(()) };
                    ensure!(record.event.provider==source.id,"wrong event origin");
                    window.append(record)?;
                    changed = true;
                    break;
                }
            }
        }
    }
}

fn history(data: &str) -> Result<History> {
    ensure!(
        data.len() <= MAX_BYTES,
        "execution window exceeds byte limit"
    );
    let snapshot: Snapshot<Record> = serde_json::from_str(data)?;
    ensure!(
        !snapshot.records.is_empty(),
        "no recorded events (provider {:?})",
        snapshot.status
    );
    ensure!(
        snapshot.status != Status::Waiting,
        "unexpected records before provider startup"
    );
    ensure!(
        snapshot.records.len() <= MAX_RECORDS,
        "execution window exceeds record limit"
    );
    let incomplete =
        snapshot.status == Status::Failed || snapshot.evicted != 0 || snapshot.gaps != 0;
    let mut history = History::default();
    for record in snapshot.records {
        history.add(
            record.event,
            incomplete || record.gap != 0 || record.filtered,
        )?;
    }
    Ok(history)
}

pub(super) async fn fetch(endpoint: &str, timeout: Duration) -> Result<History> {
    let mut config = ClientConfig::new(endpoint);
    config.bearer_token = std::env::var("DDB_API_TOKEN").ok();
    config.request_timeout = timeout;
    let client = DdbClient::new(config)?;
    let response = client
        .list_extension_states(ListExtensionStatesRequest {
            extension_id: Some(EXECUTIONS.id.into()),
            ..Default::default()
        })
        .await?;
    let json = response
        .extension_states
        .iter()
        .filter(|e| e.extension_id == EXECUTIONS.id)
        .flat_map(|e| e.payloads.iter())
        .find_map(|p| match &p.payload {
            Some(extension_payload::Payload::PayloadJson(data))
                if p.extension_id == EXECUTIONS.id
                    && p.schema_uri == EXECUTIONS.uri
                    && p.schema_version == "1"
                    && p.media_type == "application/json" =>
            {
                Some(data)
            }
            _ => None,
        })
        .context("backend has no execution events extension")?;
    history(json)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::observe::events::graph::Root;
    use serde_json::json;

    fn record(seq: u64) -> Record {
        let event = serde_json::from_value(json!({
            "provider":"lab.runs","version":1,"epoch":"example","seq":seq,
            "kind":"update","target":"server-1","context":"task"
        }))
        .unwrap();
        Record {
            event,
            received_ms: 1,
            gap: 0,
            filtered: false,
            capture: None,
        }
    }

    #[test]
    fn evictions_retain_sequence_order_and_earlier_gap_counts() {
        let mut window = Window::default();
        for seq in 3..=68 {
            let mut next = record(seq);
            if seq == 3 {
                next.gap = 2;
            }
            window.append(next).unwrap();
        }
        let document = window.document(Status::Ended);
        let state: Snapshot<Record> = serde_json::from_str(&document).unwrap();
        assert_eq!(state.evicted, 2);
        assert_eq!(state.gaps, 2);
        let retained: Vec<_> = state.records.iter().map(|r| r.event.seq).collect();
        assert_eq!(retained, (5..=68).collect::<Vec<_>>());
        let history = history(&document).unwrap();
        assert!(history.query(Root::All, 0, false, 0).unwrap().incomplete);
    }

    #[test]
    fn escaped_values_count_against_the_wire_limit() {
        let mut window = Window::default();
        for seq in 1..=3 {
            let mut next = record(seq);
            next.event
                .values
                .insert("data".into(), json!("\n".repeat(24 * 1024)));
            window.append(next).unwrap();
        }
        let document = window.document(Status::Live);
        assert!(document.len() <= MAX_BYTES);
        let state: Snapshot<Record> = serde_json::from_str(&document).unwrap();
        assert_eq!(state.records.len(), 2);
        assert_eq!(state.evicted, 1);
    }

    #[test]
    fn read_checks_window_bounds_and_preserves_terminal_failures() {
        let mut window = Window::default();
        assert!(history(&window.document(Status::Waiting)).is_err());
        window.append(record(1)).unwrap();
        for (status, expected) in [(Status::Ended, false), (Status::Failed, true)] {
            let history = history(&window.document(status)).unwrap();
            assert_eq!(
                history.query(Root::All, 0, false, 0).unwrap().incomplete,
                expected
            );
        }
        let oversized = Snapshot {
            status: Status::Ended,
            evicted: 0,
            gaps: 0,
            records: (1..=65).map(record).collect(),
        };
        assert!(history(&serde_json::to_string(&oversized).unwrap()).is_err());
        assert!(history(&format!(
            "{}{}",
            " ".repeat(MAX_BYTES),
            window.document(Status::Ended)
        ))
        .is_err());
    }
}
