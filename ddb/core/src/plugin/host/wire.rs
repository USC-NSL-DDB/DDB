//! Framing, artifact launch and lifetime of one installed package.
use std::{process::Stdio, time::Duration};

use anyhow::{ensure, Context, Result};
use nix::{
    sys::signal::{killpg, Signal},
    unistd::Pid,
};
use serde_json::{json, Value};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    process::{Child, ChildStdin, ChildStdout},
    sync::{oneshot, watch},
    time::timeout,
};
use uuid::Uuid;

use super::{
    artifact,
    duplex::{MAX_CALLBACKS, MAX_CALLS},
    Package, Registration,
};

pub(super) const MAX_BYTES: usize = 65536;
pub(super) const DEADLINE: Duration = Duration::from_secs(5);

struct Worker {
    child: Child,
    group: Option<Pid>,
    alive: watch::Sender<bool>,
    _directory: tempfile::TempDir,
}

impl Worker {
    fn retire(&mut self) {
        if let Some(group) = self.group.take() {
            self.alive.send_replace(false);
            let _ = killpg(group, Signal::SIGKILL);
        }
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.retire();
    }
}

pub(super) async fn send(input: &mut ChildStdin, message: Value) -> Result<()> {
    let mut bytes = serde_json::to_vec(&message)?;
    ensure!(bytes.len() <= MAX_BYTES, "plugin message too large");
    bytes.push(b'\n');
    input.write_all(&bytes).await?;
    Ok(())
}

pub(super) async fn receive<T: serde::de::DeserializeOwned>(
    output: &mut BufReader<ChildStdout>,
) -> Result<T> {
    let mut line = Vec::new();
    output
        .take(MAX_BYTES as u64 + 1)
        .read_until(b'\n', &mut line)
        .await?;
    ensure!(
        line.last() == Some(&b'\n'),
        "oversized or incomplete plugin message"
    );
    serde_json::from_slice(&line).context("invalid plugin message")
}

pub(super) struct Peer {
    pub epoch: String,
    pub alive: watch::Sender<bool>,
    pub input: ChildStdin,
    pub output: BufReader<ChildStdout>,
    pub lifetime: oneshot::Sender<()>,
}

impl Peer {
    pub(super) async fn open(
        package: &Package,
        mut shutdown: watch::Receiver<bool>,
    ) -> Result<(Self, Registration)> {
        let dir = tempfile::tempdir()?;
        let program = artifact::install(&package.path, &package.sha256, dir.path())?;
        let mut command = super::isolated(&program, dir.path());
        command
            .process_group(0)
            .kill_on_drop(true)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        // A simultaneous fork may retain the staged file's close-on-exec
        // write descriptor until its own exec. ETXTBSY means no program ran.
        let mut attempts = 0;
        let mut child = loop {
            match command.spawn() {
                Ok(child) => break child,
                Err(e) if e.raw_os_error() == Some(nix::libc::ETXTBSY) && attempts < 5 => {
                    attempts += 1;
                    tokio::time::sleep(Duration::from_millis(5 * attempts)).await;
                }
                Err(e) => return Err(e).context("starting installed DDB plugin"),
            }
        };
        let (lifetime, retired) = oneshot::channel();
        let mut input = child.stdin.take().context("plugin stdin")?;
        let mut output = BufReader::new(child.stdout.take().context("plugin stdout")?);
        let (alive, _) = watch::channel(true);
        let mut worker = Worker {
            group: Some(Pid::from_raw(child.id().context("plugin pid")? as i32)),
            child,
            alive: alive.clone(),
            _directory: dir,
        };
        tokio::spawn(async move {
            tokio::select! {
                _ = worker.child.wait() => return,
                _ = shutdown.changed() => {},
                _ = retired => {},
            }
            worker.retire();
            let _ = worker.child.wait().await;
        });

        let epoch = Uuid::new_v4().to_string();

        let mut hello = json!({"type":"hello", "versions":[package.protocol], "epoch":epoch,
            "max_bytes":MAX_BYTES, "services":package.services});
        if package.protocol == 2 {
            hello["settings"] = json!(package.settings);
            hello["max_in_flight"] = json!(MAX_CALLS);
            hello["max_callbacks"] = json!(MAX_CALLBACKS);
            hello["subscriptions"] = if package.execution_tags.is_empty() {
                json!([])
            } else {
                json!(["execution"])
            };
        }
        let registration: Registration = timeout(DEADLINE, async {
            send(&mut input, hello).await?;
            receive(&mut output).await
        })
        .await
        .context("plugin handshake timed out")??;
        ensure!(
            registration.kind == "register"
                && registration.version == package.protocol
                && registration.epoch == epoch
                && registration
                    .subscriptions
                    .iter()
                    .all(|kind| kind == "execution" && !package.execution_tags.is_empty()),
            "incompatible plugin handshake"
        );
        ensure!(registration.id == package.id, "unexpected plugin identity");
        Ok((
            Self {
                epoch,
                alive,
                input,
                output,
                lifetime,
            },
            registration,
        ))
    }
}
