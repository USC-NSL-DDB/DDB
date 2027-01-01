//! A connection pins one authenticated process incarnation for its entire lifetime.
use std::{collections::BTreeMap, net::SocketAddr, time::Duration};

use anyhow::{bail, ensure, Context, Result};
use futures::future::try_join_all;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::{
    io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader},
    net::{tcp::OwnedWriteHalf, TcpStream},
    sync::mpsc,
    task::JoinSet,
    time::{timeout, timeout_at, Instant},
};

use super::state::{valid_id, Message};

pub(super) const IO_TIMEOUT: Duration = Duration::from_secs(3);
pub(super) const MAX_FRAME: usize = 64 * 1024;

#[derive(Deserialize, Serialize)]
pub(super) struct Target {
    #[serde(rename = "type", skip_serializing)]
    kind: String,
    #[serde(skip_serializing)]
    version: u32,
    pub target: String,
    label: String,
    pub hooks: Vec<String>,
    scope: String,
}

pub(super) type Delivery = (String, Result<Message>);

pub(super) struct Peers {
    pub targets: BTreeMap<String, Target>,
    writers: BTreeMap<String, OwnedWriteHalf>,
    pub inbox: mpsc::Receiver<Delivery>,
    _readers: JoinSet<()>,
}

async fn send_frame(writer: &mut (impl AsyncWrite + Unpin), value: &Value) -> Result<()> {
    let mut data = serde_json::to_vec(value)?;
    data.push(b'\n');
    ensure!(data.len() <= MAX_FRAME, "frame too large");
    writer.write_all(&data).await?;
    Ok(())
}

pub(super) async fn read_frame<T: serde::de::DeserializeOwned>(
    reader: &mut (impl AsyncBufRead + Unpin),
) -> Result<T> {
    let mut bytes = vec![];
    let count = reader
        .take(MAX_FRAME as u64 + 1)
        .read_until(b'\n', &mut bytes)
        .await?;
    ensure!(count > 0, "participant disconnected");
    ensure!(
        count <= MAX_FRAME && bytes.ends_with(b"\n"),
        "invalid frame length"
    );
    serde_json::from_slice(&bytes).context("invalid checkpoint message")
}

async fn handshake(address: SocketAddr, token: &str) -> Result<(Target, BufReader<TcpStream>)> {
    let mut socket = TcpStream::connect(address).await?;
    socket.set_nodelay(true)?;
    send_frame(
        &mut socket,
        &json!({"type":"hello","version":1,"token":token}),
    )
    .await?;
    let mut reader = BufReader::new(socket);
    let target: Target = read_frame(&mut reader)
        .await
        .context("checkpoint handshake failed")?;
    ensure!(
        target.kind == "ready" && target.version == 1 && target.scope == "task",
        "expected a v1 task-scoped checkpoint provider"
    );
    ensure!(
        valid_id(&target.target)
            && valid_id(&target.label)
            && (1..=64).contains(&target.hooks.len())
            && target.hooks.iter().all(|name| valid_id(name)),
        "invalid target capabilities"
    );
    Ok((target, reader))
}

impl Peers {
    pub async fn connect(addresses: Vec<SocketAddr>, token: &str) -> Result<Self> {
        ensure!(
            (1..=32).contains(&addresses.len()),
            "expected 1..32 endpoints"
        );
        ensure!(
            addresses.iter().all(|address| address.ip().is_loopback()),
            "checkpoint endpoints must use loopback"
        );
        ensure!(
            (32..=4096).contains(&token.len()),
            "expected a 32..4096 byte checkpoint token"
        );
        let connected = timeout(
            IO_TIMEOUT,
            try_join_all(addresses.into_iter().map(|addr| handshake(addr, token))),
        )
        .await
        .context("checkpoint handshake timed out")??;
        let (tx, inbox) = mpsc::channel(64);
        let mut readers = JoinSet::new();
        let mut writers = BTreeMap::new();
        let mut targets = BTreeMap::new();
        for (target, reader) in connected {
            ensure!(reader.buffer().is_empty(), "unexpected data before arm");
            let id = target.target.clone();
            ensure!(
                targets.insert(id.clone(), target).is_none(),
                "duplicate target incarnation"
            );
            let (read, write) = reader.into_inner().into_split();
            writers.insert(id.clone(), write);
            let tx = tx.clone();
            readers.spawn(async move {
                let mut read = BufReader::new(read);
                loop {
                    let message = read_frame(&mut read).await;
                    let failed = message.is_err();
                    if tx.send((id.clone(), message)).await.is_err() || failed {
                        break;
                    }
                }
            });
        }
        Ok(Self {
            targets,
            writers,
            inbox,
            _readers: readers,
        })
    }

    pub fn remove(&mut self, id: &str) {
        self.writers.remove(id);
        self.targets.remove(id);
    }

    pub async fn send(&mut self, id: &str, data: Value, deadline: Instant) -> Result<()> {
        let Some(writer) = self.writers.get_mut(id) else {
            bail!("target disconnected")
        };
        // Never reuse a stream after a potentially partial write.
        if Instant::now() >= deadline
            || !matches!(
                timeout_at(deadline, send_frame(writer, &data)).await,
                Ok(Ok(()))
            )
        {
            self.remove(id);
            bail!("checkpoint write failed or timed out");
        }
        Ok(())
    }
}
