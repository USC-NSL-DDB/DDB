//! Shared snapshot and event ingestion for local providers.
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{bail, ensure, Context, Result};
use clap::Args;
use futures::future::join_all;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::{
    io::AsyncReadExt,
    time::{sleep, timeout},
};

pub(crate) mod events;
pub(crate) mod follow;
pub(crate) mod provider;
pub(crate) mod publication;
pub(crate) mod runtime;

const MAX_RESPONSE: u64 = 4 * 1024 * 1024;
const REQUEST: &[u8] = b"{\"version\":1,\"operation\":\"snapshot\"}\n";

#[derive(Args, Clone, Debug)]
pub struct Options {
    /// Trusted executable, without shell arguments. Repeat to combine providers.
    #[arg(long = "provider", required = true)]
    providers: Vec<PathBuf>,
    /// Require an exact string attribute match. Repeat for conjunction.
    #[arg(long = "select", value_parser = selector)]
    filters: Vec<(String, String)>,
    /// Keep first-sample membership. Report departures instead of adopting replacements.
    #[arg(long)]
    frozen: bool,
    #[arg(long, default_value_t = 1, value_parser = clap::value_parser!(u32).range(1..))]
    samples: u32,
    #[arg(long, default_value_t = 1000)]
    interval_ms: u32,
    /// Deadline per provider, including process startup.
    #[arg(long, default_value_t = 10000, value_parser = clap::value_parser!(u32).range(1..))]
    timeout_ms: u32,
    /// Emit one JSON object per capture.
    #[arg(long)]
    json: bool,
}

fn selector(s: &str) -> Result<(String, String), String> {
    let (key, value) = s
        .split_once('=')
        .filter(|(k, _)| !k.is_empty())
        .ok_or("expected key=value")?;
    Ok((key.into(), value.into()))
}

#[derive(Clone, Deserialize)]
pub(crate) struct Response {
    version: u32,
    provider: String,
    targets: Vec<Target>,
}

#[derive(Clone, Deserialize, Serialize)]
struct Target {
    #[serde(skip_deserializing)]
    provider: String,
    id: String,
    name: String,
    #[serde(default)]
    attributes: BTreeMap<String, String>,
    #[serde(default)]
    values: BTreeMap<String, Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    coordinate: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

type Identity = (String, String);

impl Target {
    fn identity(&self) -> Identity {
        (self.provider.clone(), self.id.clone())
    }
}

#[derive(Serialize)]
struct Capture {
    sample: u32,
    started_ms: u128,
    finished_ms: u128,
    targets: Vec<Target>,
    errors: Vec<String>,
    missing: Vec<Identity>,
    comparison: &'static str,
    differing_fields: Vec<String>,
}

fn now_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
}

fn decode(bytes: &[u8]) -> Result<Response> {
    let mut response: Response = serde_json::from_slice(bytes).context("invalid snapshot")?;
    ensure!(response.version == 1, "unsupported provider version");
    provider::validate_name(&response.provider)?;
    let mut ids = BTreeSet::new();
    for target in &mut response.targets {
        ensure!(
            !target.id.trim().is_empty() && !target.name.trim().is_empty(),
            "missing target identity"
        );
        ensure!(ids.insert(&target.id), "duplicate target id");
        ensure!(
            target
                .coordinate
                .as_deref()
                .is_none_or(|s| !s.trim().is_empty()),
            "empty coordinate"
        );
        target.provider.clone_from(&response.provider);
    }
    Ok(response)
}

async fn collect(path: &Path, deadline: Duration) -> Result<Response> {
    collect_command(tokio::process::Command::new(path), deadline).await
}

async fn collect_command(command: tokio::process::Command, deadline: Duration) -> Result<Response> {
    let exchange = async {
        let (mut process, stdout) = provider::ProviderProcess::start(command, REQUEST).await?;
        let mut output = stdout.take(MAX_RESPONSE + 1);
        let mut bytes = Vec::new();
        output.read_to_end(&mut bytes).await?;
        ensure!(
            bytes.len() as u64 <= MAX_RESPONSE,
            "provider response exceeds 4 MiB"
        );
        process.finish().await?;
        decode(&bytes)
    };
    timeout(deadline, exchange)
        .await
        .context("provider deadline exceeded")?
}

impl Capture {
    fn compare(&mut self) {
        if self.targets.len() < 2 || self.incomplete() {
            self.comparison = "insufficient";
            return;
        }
        let first = &self.targets[0];
        if self
            .targets
            .iter()
            .any(|t| t.coordinate != first.coordinate || t.provider != first.provider)
        {
            self.comparison = "incomparable";
            return;
        }
        self.comparison = if first.coordinate.is_some() {
            "same-coordinate"
        } else {
            "best-effort"
        };
        let mut fields = BTreeMap::new();
        for target in &self.targets {
            for (field, value) in &target.values {
                let (original, count, different) = fields.entry(field).or_insert((value, 0, false));
                *count += 1;
                *different |= *original != value;
            }
        }
        for (field, (_, count, different)) in fields {
            if different || count != self.targets.len() {
                self.differing_fields.push(field.clone());
            }
        }
    }

    fn incomplete(&self) -> bool {
        !self.errors.is_empty()
            || !self.missing.is_empty()
            || self.targets.iter().any(|t| t.error.is_some())
    }

    fn display(&self) {
        println!(
            "Sample {}  |  {} targets  |  {}",
            self.sample,
            self.targets.len(),
            self.comparison
        );
        for t in &self.targets {
            println!("{}  {:?}  [{:?}]", t.provider, t.name, t.id);
            if let Some(c) = &t.coordinate {
                println!("  coordinate = {c:?}");
            }
            for (field, value) in &t.values {
                let marker = if self.differing_fields.binary_search(field).is_ok() {
                    '*'
                } else {
                    ' '
                };
                println!(" {marker} {} = {value}", field.escape_debug());
            }
            if let Some(error) = &t.error {
                println!("  error = {error:?}");
            }
        }
        for (provider, id) in &self.missing {
            println!("  missing {provider} {id:?}");
        }
        for error in &self.errors {
            eprintln!("{error:?}");
        }
    }
}

pub async fn run(options: Options) -> Result<()> {
    interruptible(sample(options)).await
}

async fn interruptible(work: impl std::future::Future<Output = Result<()>>) -> Result<()> {
    use tokio::signal::unix::{signal, SignalKind};
    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut terminate = signal(SignalKind::terminate())?;
    tokio::select! {
        _ = interrupt.recv() => bail!("observation interrupted"),
        _ = terminate.recv() => bail!("observation terminated"),
        result = work => result,
    }
}

async fn sample(options: Options) -> Result<()> {
    ensure!(
        options.providers.len() <= 16,
        "at most 16 providers per sample"
    );
    let deadline = Duration::from_millis(options.timeout_ms.into());
    let mut membership: Option<BTreeSet<Identity>> = None;
    let mut partial = false;
    for sample in 1..=options.samples {
        let started_ms = now_ms();
        let results = join_all(options.providers.iter().map(|path| collect(path, deadline))).await;
        let mut capture = Capture {
            sample,
            started_ms,
            finished_ms: now_ms(),
            targets: vec![],
            errors: vec![],
            missing: vec![],
            comparison: "insufficient",
            differing_fields: vec![],
        };
        let mut providers = BTreeSet::new();
        for (path, result) in options.providers.iter().zip(results) {
            match result {
                Err(error) => capture
                    .errors
                    .push(format!("{}: {error:#}", path.display())),
                Ok(response) => {
                    if !providers.insert(response.provider.clone()) {
                        capture
                            .errors
                            .push(format!("duplicate provider {}", response.provider));
                        continue;
                    }
                    capture
                        .targets
                        .extend(response.targets.into_iter().filter(|target| {
                            if let Some(frozen) = &membership {
                                frozen.contains(&target.identity())
                            } else {
                                options
                                    .filters
                                    .iter()
                                    .all(|(k, v)| target.attributes.get(k) == Some(v))
                            }
                        }));
                }
            }
        }
        capture.targets.sort_by_cached_key(Target::identity);
        if options.frozen {
            let present: BTreeSet<_> = capture.targets.iter().map(Target::identity).collect();
            if let Some(frozen) = &membership {
                capture.missing = frozen.difference(&present).cloned().collect();
            } else {
                membership = Some(present);
            }
        }
        capture.compare();
        partial |= capture.incomplete();
        if options.json {
            println!("{}", serde_json::to_string(&capture)?);
        } else {
            capture.display();
        }
        if sample != options.samples {
            sleep(Duration::from_millis(options.interval_ms.into())).await;
        }
    }
    if partial {
        bail!("incomplete observation, see capture outcomes");
    }
    Ok(())
}
