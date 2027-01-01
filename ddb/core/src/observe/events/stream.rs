//! Pull from a single producer with pipe backpressure and a bounded deduplication set.
use std::{collections::HashSet, path::Path, time::Duration};

use anyhow::{ensure, Context, Result};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, BufReader},
    process::ChildStdout,
    time::timeout,
};

use super::{
    super::{now_ms, provider::ProviderProcess},
    model::Event,
    Record,
};

const REQUEST: &[u8] = b"{\"version\":1,\"operation\":\"events\"}\n";
pub(super) const MAX_EVENT: u64 = 64 * 1024;

#[derive(Default)]
struct Cursor {
    producer: Option<(String, String)>,
    high: u64,
    keys: HashSet<String>,
    gap: u64,
}

impl Cursor {
    fn admit(&mut self, event: Event) -> Result<Option<Record>> {
        event.validate()?;
        let (name, epoch) = self
            .producer
            .get_or_insert_with(|| (event.provider.clone(), event.epoch.clone()));
        ensure!(
            *name == event.provider && *epoch == event.epoch,
            "provider or epoch changed within one stream"
        );
        if event.seq <= self.high {
            return Ok(None);
        }
        self.gap += event.seq - self.high - 1;
        self.high = event.seq;
        if let Some(key) = &event.key {
            if !self.keys.insert(key.clone()) {
                return Ok(None);
            }
            ensure!(
                self.keys.len() <= 16_384,
                "event key budget exhausted, start a new epoch"
            );
        }
        Ok(Some(Record {
            event,
            received_ms: now_ms(),
            gap: std::mem::take(&mut self.gap),
            filtered: false,
            capture: None,
        }))
    }
}

pub(super) struct Stream {
    process: ProviderProcess,
    output: BufReader<ChildStdout>,
    cursor: Cursor,
    deadline: Duration,
}

impl Stream {
    pub(super) async fn open(path: &Path, deadline: Duration) -> Result<Self> {
        Self::start(tokio::process::Command::new(path), deadline).await
    }
    pub(super) async fn start(
        command: tokio::process::Command,
        deadline: Duration,
    ) -> Result<Self> {
        let (process, stdout) = timeout(deadline, ProviderProcess::start(command, REQUEST))
            .await
            .context("provider startup deadline exceeded")??;
        Ok(Self {
            process,
            output: BufReader::new(stdout),
            cursor: Cursor::default(),
            deadline,
        })
    }

    pub(super) async fn next(&mut self) -> Result<Option<Record>> {
        timeout(self.deadline, self.read())
            .await
            .context("event provider deadline exceeded")?
    }

    async fn read(&mut self) -> Result<Option<Record>> {
        let mut bytes = Vec::new();
        loop {
            bytes.clear();
            let count = (&mut self.output)
                .take(MAX_EVENT + 1)
                .read_until(b'\n', &mut bytes)
                .await?;
            if count == 0 {
                self.process.finish().await?;
                ensure!(self.cursor.gap == 0, "provider ended with a sequence gap");
                return Ok(None);
            }
            ensure!(count as u64 <= MAX_EVENT, "event exceeds 64 KiB");
            ensure!(bytes.ends_with(b"\n"), "unterminated event");
            let event = serde_json::from_slice(&bytes).context("invalid event")?;
            if let Some(record) = self.cursor.admit(event)? {
                return Ok(Some(record));
            }
        }
    }
}
