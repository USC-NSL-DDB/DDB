use anyhow::{ensure, Context, Result};
use clap::{ArgGroup, Args};
use serde::Deserialize;
use std::{
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::{
    fs::File,
    io::{AsyncBufReadExt, AsyncReadExt, BufReader},
};

use super::{
    super::{interruptible, now_ms},
    graph::{History, Root, View},
    model::{Binding, Event},
    stream::Stream,
};

#[derive(Args, Clone, Debug)]
#[command(group(ArgGroup::new("source").required(true).args(["from","provider","endpoint"])))]
#[command(group(ArgGroup::new("root").required(true).args(["context","trace","at","list","runtime_ref"])))]
pub(crate) struct Options {
    /// NDJSON journal written by ddb events --json.
    #[arg(long)]
    from: Option<PathBuf>,
    /// Query the backend's current execution window with DDB_API_TOKEN.
    #[arg(long)]
    endpoint: Option<String>,
    /// Read a finite event provider through EOF.
    #[arg(long)]
    provider: Option<PathBuf>,
    /// Exact context in this producer epoch.
    #[arg(long)]
    context: Option<String>,
    /// Include every context with this trace, preserving siblings.
    #[arg(long)]
    trace: Option<String>,
    /// Resolve a recorded stop. Return all matching contexts.
    #[arg(long,num_args=4,value_names=["SERVER","SESSION","THREAD","STOP"])]
    at: Option<Vec<String>>,
    /// Follow links within the exact runtime sample selected by ddb runtime.
    #[arg(long, requires = "endpoint")]
    runtime_ref: Option<String>,
    /// List every recorded context.
    #[arg(long)]
    list: bool,
    /// Walk incoming relationships instead.
    #[arg(long)]
    reverse: bool,
    /// Maximum number of hops.
    #[arg(long,default_value_t=8,value_parser=clap::value_parser!(u8).range(0..=32))]
    depth: u8,
    #[arg(long,default_value_t=10000,value_parser=clap::value_parser!(u32).range(1..))]
    timeout_ms: u32,
    #[arg(long)]
    json: bool,
}

// Deliberately project only the event. A later snapshot cannot reconstruct a stop.
#[derive(Deserialize)]
struct Archived {
    event: Event,
    #[serde(default)]
    filtered: bool,
    gap: u64,
}

async fn replay(path: &Path) -> Result<History> {
    let file = File::open(path)
        .await
        .context("cannot open event journal")?;
    ensure!(
        file.metadata().await?.is_file(),
        "expected a regular event journal"
    );
    let mut reader = BufReader::new(file);
    let mut history = History::default();
    let mut buf = vec![];
    const MAX_LINE: u64 = 5 * 1024 * 1024;
    let mut total = 0;
    loop {
        buf.clear();
        let n = (&mut reader)
            .take(MAX_LINE + 1)
            .read_until(b'\n', &mut buf)
            .await?;
        if n == 0 {
            break;
        }
        total += n;
        ensure!(
            n as u64 <= MAX_LINE && total <= 64 * 1024 * 1024,
            "journal exceeds the input limit"
        );
        ensure!(buf.ends_with(b"\n"), "truncated event journal");
        let row: Archived = serde_json::from_slice(&buf).context("invalid journal record")?;
        history.add(row.event, row.gap != 0 || row.filtered)?;
    }
    Ok(history)
}

pub(crate) async fn run(options: Options) -> Result<()> {
    interruptible(inspect(options)).await
}

async fn inspect(options: Options) -> Result<()> {
    let mut runtime_root = None;
    let history = if let Some(key) = options.runtime_ref {
        let providers = super::super::runtime::fetch(
            options.endpoint.as_deref().context("missing backend")?,
            None,
            Duration::from_millis(options.timeout_ms.into()),
        )
        .await?;
        let (snapshot, unit) = super::super::runtime::resolve(&providers, &key)?;
        runtime_root = Some(unit["id"].as_str().context("missing unit id")?.to_owned());
        sample_history(snapshot)?
    } else if let Some(path) = &options.from {
        replay(path).await?
    } else if let Some(endpoint) = &options.endpoint {
        super::live::fetch(endpoint, Duration::from_millis(options.timeout_ms.into())).await?
    } else {
        let mut source = Stream::open(
            options
                .provider
                .as_deref()
                .context("missing event provider")?,
            Duration::from_millis(options.timeout_ms.into()),
        )
        .await?;
        let mut history = History::default();
        while let Some(row) = source.next().await? {
            history.add(row.event, row.gap != 0)?;
        }
        history
    };
    let binding;
    let root = if let Some(id) = runtime_root.as_ref().or(options.context.as_ref()) {
        Root::Context(id)
    } else if let Some(trace) = &options.trace {
        Root::Trace(trace)
    } else if let Some(at) = options.at {
        let [server, session, thread, stop]: [String; 4] =
            at.try_into().expect("four arguments required by clap");
        binding = Binding {
            server,
            session,
            thread,
            stop,
        };
        Root::Stop(&binding)
    } else {
        Root::All
    };
    let view = history.query(root, options.depth, options.reverse, now_ms())?;
    if options.json {
        println!("{}", serde_json::to_string(&view)?);
    } else {
        display(&view)?;
    }
    Ok(())
}

// Project one replacement into the existing graph. The sequence is a row
// number within this sample. It carries no ordering across samples.
fn sample_history(snapshot: &serde_json::Value) -> Result<History> {
    use serde_json::json;
    let mut history = History::default();
    let edges = snapshot["links"]
        .as_array()
        .context("missing runtime links")?;
    let incomplete = !snapshot["gaps"]
        .as_array()
        .context("missing gaps")?
        .is_empty();
    for (index, unit) in snapshot["units"]
        .as_array()
        .context("missing runtime units")?
        .iter()
        .enumerate()
    {
        let links:Vec<_>=edges.iter().filter(|e|e["from"]==unit["id"]).map(|e|json!({
            "kind":e["kind"],"to":e["to"],"evidence":e["evidence"].as_str().unwrap_or("observed")
        })).collect();
        history.add(serde_json::from_value(json!({
            "version":1,"provider":snapshot["provider"],"epoch":snapshot["sample"],"seq":index+1,
            "context":unit["id"],"kind":"runtime.sample","target":unit["target"],"links":links,
            "binding":unit["binding"],
            "values":{"kind":unit["kind"],"state":unit["state"],"name":unit["name"],"incarnation":unit["incarnation"],"ref":unit["ref"]}
        }))?,incomplete)?;
    }
    Ok(history)
}

fn display(view: &View<'_>) -> Result<()> {
    println!(
        "{}@{}  {} matching contexts",
        view.provider,
        view.epoch,
        view.roots.len()
    );
    if view.incomplete {
        println!("  Warning: incomplete history");
    }
    if view.truncated {
        println!("  Warning: traversal depth reached");
    }
    for c in &view.contexts {
        println!("  {}", c.id);
        for e in &c.events {
            println!(
                "    #{} {} on {}  {}",
                e.seq,
                e.kind,
                e.target,
                serde_json::to_string(&e.values)?
            );
        }
    }
    for l in &view.links {
        println!("  {} --{}--> {} [{}]", l.from, l.kind, l.to, l.status);
    }
    Ok(())
}
