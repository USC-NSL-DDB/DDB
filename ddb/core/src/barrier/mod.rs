//! Private, single-owner command session. A pipe EOF, exit or broken
//! connection revokes ownership. Participants also enforce their own TTL.
mod session;
mod state;
mod wire;

use anyhow::{ensure, Context, Result};
use clap::Args;
use serde_json::json;
use std::{
    io::{self, BufRead, Read, Write},
    net::SocketAddr,
};
use tokio::{
    signal::unix::{signal, SignalKind},
    sync::mpsc,
    time::sleep_until,
};

use session::Session;
use state::Command;
use wire::{Peers, MAX_FRAME};

#[derive(Args, Clone, Debug)]
pub(crate) struct Options {
    /// Trusted task checkpoint endpoint on loopback. Repeat for more processes.
    #[arg(long = "endpoint", required = true)]
    endpoints: Vec<SocketAddr>,
}

fn commands() -> mpsc::Receiver<Result<Command>> {
    let (tx, rx) = mpsc::channel(8);
    // An async stdin read can block Tokio runtime shutdown after a signal.
    std::thread::spawn(move || {
        let mut input = io::stdin().lock();
        loop {
            let mut bytes = vec![];
            if input
                .by_ref()
                .take(MAX_FRAME as u64 + 1)
                .read_until(b'\n', &mut bytes)
                .is_err()
                || !bytes.ends_with(b"\n")
                || bytes.len() > MAX_FRAME
            {
                break;
            }
            let cmd = serde_json::from_slice(&bytes).context("invalid barrier command");
            if tx.blocking_send(cmd).is_err() {
                break;
            }
        }
    });
    rx
}

fn reply(value: serde_json::Value) -> Result<()> {
    let mut out = io::stdout().lock();
    serde_json::to_writer(&mut out, &value)?;
    writeln!(out)?;
    out.flush()?;
    Ok(())
}

pub(crate) async fn run(options: Options) -> Result<()> {
    let token = std::env::var("DDB_BARRIER_TOKEN").context("missing DDB_BARRIER_TOKEN")?;
    let peers = Peers::connect(options.endpoints, &token).await?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut terminate = signal(SignalKind::terminate())?;
    tokio::select! {
        _ = interrupt.recv() => Ok(()),
        _ = terminate.recv() => Ok(()),
        result = supervise(Session::new(peers)) => result,
    }
}

async fn supervise(mut session: Session) -> Result<()> {
    let mut input = commands();
    let targets: Vec<_> = session.peers.targets.values().collect();
    ensure!(!targets.is_empty(), "missing participants");
    reply(json!({"ok":true,"targets":targets}))?;
    loop {
        let deadline = session.deadline();
        tokio::select! {
            _ = async { if let Some(t) = deadline { sleep_until(t).await; } }, if deadline.is_some() => session.expire().await,
            Some(delivery) = session.peers.inbox.recv() => session.receive(delivery).await,
            command = input.recv() => {
                let Some(command) = command else { return Ok(()) };
                let result = match command {
                    Ok(command) => session.execute(command).await,
                    Err(error) => Err(error),
                };
                match result {
                    Ok(mut status) => {
                        status["ok"] = json!(true);
                        reply(status)?;
                    }
                    Err(error) => reply(json!({"ok":false,"error":error.to_string()}))?,
                }
            }
        }
    }
}
