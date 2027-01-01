//! Read-only event rules. A capture is a later observation of the same instance.
pub(crate) mod follow;
mod graph;
pub(crate) mod live;
mod model;
mod stream;
mod waits;

use anyhow::{ensure, Result};
use clap::Args;
use serde::{Deserialize, Serialize};
use std::{
    io::{self, Write},
    path::{Path, PathBuf},
    time::Duration,
};

use super::{collect, now_ms, Target};
use model::Event;
use stream::Stream;

#[derive(Args, Clone, Debug)]
pub(crate) struct Options {
    /// Trusted event provider executable.
    #[arg(long)]
    provider: PathBuf,
    /// Match this exact event kind.
    #[arg(long)]
    on: Option<String>,
    /// Match this exact target instance.
    #[arg(long)]
    target: Option<String>,
    /// Match this exact execution context.
    #[arg(long)]
    context: Option<String>,
    /// Run this snapshot provider once per match.
    #[arg(long, requires = "on")]
    capture: Option<PathBuf>,
    /// Require a recent producer timestamp before and after sampling.
    #[arg(long, requires = "capture")]
    max_age_ms: Option<u64>,
    /// End after this many matches.
    #[arg(long, value_parser=clap::value_parser!(u64).range(1..))]
    limit: Option<u64>,
    /// Deadline per accepted event or snapshot.
    #[arg(long, default_value_t=10000,value_parser=clap::value_parser!(u32).range(1..))]
    timeout_ms: u32,
    /// Write one JSON record per match.
    #[arg(long)]
    json: bool,
}

#[derive(Deserialize, Serialize)]
struct Record {
    event: Event,
    received_ms: u128,
    gap: u64,
    filtered: bool,
    // Only local CLI rules take later captures. Remote history uses the event itself.
    #[serde(skip_deserializing, skip_serializing_if = "Option::is_none")]
    capture: Option<Capture>,
}

#[derive(Serialize)]
struct Capture {
    started_ms: u128,
    finished_ms: u128,
    #[serde(flatten)]
    outcome: Outcome,
}

#[derive(Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
enum Outcome {
    Captured { target: Target },
    Missing,
    Stale,
    ProviderMismatch,
    Failed,
}

impl Event {
    fn matches(&self, options: &Options) -> bool {
        options.on.as_ref().is_none_or(|v| v == &self.kind)
            && options.target.as_ref().is_none_or(|v| v == &self.target)
            && options.context.as_ref().is_none_or(|v| v == &self.context)
    }

    fn fresh(&self, at: u128, age: Option<u64>) -> bool {
        age.is_none_or(|limit| {
            self.occurred_ms
                .and_then(|t| at.checked_sub(t.into()))
                .is_some_and(|a| a <= limit.into())
        })
    }

    async fn capture(&self, path: &Path, deadline: Duration, age: Option<u64>) -> Capture {
        let started_ms = now_ms();
        let outcome = if self.fresh(started_ms, age) {
            match collect(path, deadline).await {
                Err(_) => Outcome::Failed,
                Ok(snapshot) if snapshot.provider != self.provider => Outcome::ProviderMismatch,
                Ok(snapshot) => match snapshot.targets.into_iter().find(|t| t.id == self.target) {
                    None => Outcome::Missing,
                    Some(target) if target.error.is_some() => Outcome::Failed,
                    Some(target) => Outcome::Captured { target },
                },
            }
        } else {
            Outcome::Stale
        };
        let finished_ms = now_ms();
        let outcome = if self.fresh(finished_ms, age) {
            outcome
        } else {
            Outcome::Stale
        };
        Capture {
            started_ms,
            finished_ms,
            outcome,
        }
    }
}

impl Record {
    fn write(&self, json: bool) -> Result<()> {
        let mut output = io::stdout().lock();
        if json {
            serde_json::to_writer(&mut output, self)?;
            writeln!(output)?;
        } else {
            let e = &self.event;
            writeln!(
                output,
                "{}@{} #{}  {}  {:?}  {:?}  {}",
                e.provider,
                e.epoch,
                e.seq,
                e.kind,
                e.context,
                e.target,
                serde_json::to_string(&e.values)?
            )?;
            if let Some(c) = &self.capture {
                writeln!(output, "  capture {}", serde_json::to_string(c)?)?;
            }
        }
        output.flush()?;
        Ok(())
    }
}

pub(crate) async fn run(options: Options) -> Result<()> {
    super::interruptible(consume(options)).await
}

async fn consume(options: Options) -> Result<()> {
    let deadline = Duration::from_millis(options.timeout_ms.into());
    let mut stream = Stream::open(&options.provider, deadline).await?;
    let mut matched = 0;
    let mut incomplete = false;
    let mut gap = 0;
    while let Some(mut record) = stream.next().await? {
        if record.gap > 0 {
            eprintln!(
                "sequence gap of {} before event {}",
                record.gap, record.event.seq
            );
            incomplete = true;
            gap += record.gap;
        }
        if !record.event.matches(&options) {
            continue;
        }
        record.gap = std::mem::take(&mut gap);
        record.filtered =
            options.on.is_some() || options.context.is_some() || options.target.is_some();
        if let Some(path) = &options.capture {
            let capture = record
                .event
                .capture(path, deadline, options.max_age_ms)
                .await;
            incomplete |= !matches!(capture.outcome, Outcome::Captured { .. });
            record.capture = Some(capture);
        }
        record.write(options.json)?;
        matched += 1;
        if options.limit == Some(matched) {
            break;
        }
    }
    ensure!(!incomplete, "incomplete event stream or capture");
    Ok(())
}
