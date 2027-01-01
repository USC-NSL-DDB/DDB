//! A plugin has one isolated duplex stream and one active call at a time.
//! No host lock is held during I/O or when awaiting a debugger callback.
use std::{process::Stdio, sync::Mutex, time::Duration};

use anyhow::{bail, ensure, Context, Result};
use ddb_api_extension::{InvocationServices, ProviderError, ProviderErrorKind};
use nix::{
    sys::signal::{killpg, Signal},
    unistd::Pid,
};
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    process::{Child, ChildStdin, ChildStdout, Command},
    sync::{oneshot, watch},
    time::timeout,
};
use uuid::Uuid;

use super::{artifact, Package, Registration};

const MAX_BYTES: usize = 65536;
const DEADLINE: Duration = Duration::from_secs(5);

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

struct Pipes {
    input: ChildStdin,
    output: BufReader<ChildStdout>,
    // Dropping the last owner or cancelling an in-flight exchange revokes
    // the process. Its unread replies cannot be used in a later call.
    _lifetime: oneshot::Sender<()>,
}

impl Pipes {
    async fn send(&mut self, message: Value) -> Result<()> {
        let mut bytes = serde_json::to_vec(&message)?;
        ensure!(bytes.len() <= MAX_BYTES, "plugin message too large");
        bytes.push(b'\n');
        self.input.write_all(&bytes).await?;
        Ok(())
    }

    async fn receive<T: serde::de::DeserializeOwned>(&mut self) -> Result<T> {
        let mut line = Vec::new();
        (&mut self.output)
            .take(MAX_BYTES as u64 + 1)
            .read_until(b'\n', &mut line)
            .await?;
        ensure!(
            line.last() == Some(&b'\n'),
            "oversized or incomplete plugin message"
        );
        serde_json::from_slice(&line).context("invalid plugin message")
    }
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum Reply {
    ListFrames {
        epoch: String,
        call: String,
        limit: u32,
    },
    Result {
        epoch: String,
        call: String,
        value: Value,
    },
    Error {
        epoch: String,
        call: String,
    },
}

pub(super) struct Connection {
    epoch: String,
    alive: watch::Receiver<bool>,
    idle: Mutex<Option<Pipes>>,
}

impl Connection {
    pub(super) async fn open(
        package: &Package,
        mut shutdown: watch::Receiver<bool>,
    ) -> Result<(Self, Registration)> {
        let dir = tempfile::tempdir()?;
        let program = artifact::install(&package.path, &package.sha256, dir.path())?;
        let mut command = Command::new(program);
        command
            .current_dir(dir.path())
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("LANG", "C.UTF-8")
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
        let mut pipes = Pipes {
            input: child.stdin.take().context("plugin stdin")?,
            output: BufReader::new(child.stdout.take().context("plugin stdout")?),
            _lifetime: lifetime,
        };
        let (liveness, alive) = watch::channel(true);
        let mut worker = Worker {
            group: Some(Pid::from_raw(child.id().context("plugin pid")? as i32)),
            child,
            alive: liveness,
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
        let hello = json!({"type":"hello", "versions":[1], "epoch":epoch,
            "max_bytes":MAX_BYTES, "services":package.services});
        let registration: Registration = timeout(DEADLINE, async {
            pipes.send(hello).await?;
            pipes.receive().await
        })
        .await
        .context("plugin handshake timed out")??;
        ensure!(
            registration.kind == "register"
                && registration.version == 1
                && registration.epoch == epoch,
            "incompatible plugin handshake"
        );
        ensure!(registration.id == package.id, "unexpected plugin identity");
        Ok((
            Self {
                epoch,
                alive,
                idle: Mutex::new(Some(pipes)),
            },
            registration,
        ))
    }

    pub(super) fn available(&self) -> bool {
        *self.alive.borrow()
    }

    pub(super) async fn invoke(
        &self,
        provider: &str,
        action: &str,
        payload: Value,
        frames: bool,
        services: &dyn InvocationServices,
    ) -> Result<Value, ProviderError> {
        let unavailable =
            || ProviderError::new(ProviderErrorKind::Unavailable, "plugin unavailable or busy");
        if !self.available() {
            return Err(unavailable());
        }
        let mut pipes = self.idle.lock().unwrap().take().ok_or_else(unavailable)?;
        let call = Uuid::new_v4().to_string();
        let message = json!({"type":"invoke","epoch":self.epoch,"call":call,
            "provider":provider,"action":action,"payload":payload});
        // A callback can be blocked in the debugger with neither pipe
        // active. Revoke its read lease as soon as the peer goes away.
        let mut alive = self.alive.clone();
        let result = tokio::select! {
            biased;
            _ = alive.wait_for(|running| !*running) => return Err(unavailable()),
            result = timeout(DEADLINE, self.exchange(
                &mut pipes, message, &call, frames, services,
            )) => result,
        };
        match result {
            Ok(Ok(value)) => {
                self.idle.lock().unwrap().replace(pipes);
                value.ok_or_else(|| {
                    ProviderError::new(ProviderErrorKind::Failed, "plugin action failed")
                })
            }
            _ => Err(unavailable()),
        }
    }

    async fn exchange(
        &self,
        pipes: &mut Pipes,
        message: Value,
        expected: &str,
        mut frames: bool,
        services: &dyn InvocationServices,
    ) -> Result<Option<Value>> {
        pipes.send(message).await?;
        let mut read_failed = false;
        loop {
            let reply: Reply = pipes.receive().await?;
            let (epoch, call) = match &reply {
                Reply::ListFrames { epoch, call, .. }
                | Reply::Result { epoch, call, .. }
                | Reply::Error { epoch, call } => (epoch, call),
            };
            ensure!(
                epoch == &self.epoch && call == expected,
                "stale plugin response"
            );
            match reply {
                Reply::ListFrames { limit, .. } => {
                    if !frames || !(1..=32).contains(&limit) {
                        bail!("plugin callback outside grant");
                    }
                    frames = false;
                    let reply = match services.list_frames(limit).await {
                        Ok(value) => {
                            json!({"type":"frames","epoch":self.epoch,"call":expected,"value":value})
                        }
                        Err(_) => {
                            // A stale debugger stop is local to this call. Keep
                            // the stream synchronized and reject any result.
                            read_failed = true;
                            json!({"type":"frames_error","epoch":self.epoch,"call":expected})
                        }
                    };
                    pipes.send(reply).await?;
                }
                Reply::Result { value, .. } => return Ok((!read_failed).then_some(value)),
                Reply::Error { .. } => return Ok(None),
            }
        }
    }
}
