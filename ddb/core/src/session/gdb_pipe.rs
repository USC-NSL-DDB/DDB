//! GDB may not read its remote descriptor while the inferior is stopped.
//! Supervise the stdio helper independently so its exit invalidates that stop.

use std::{
    fs::Permissions,
    os::unix::fs::PermissionsExt,
    os::unix::io::OwnedFd,
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Duration,
};

use anyhow::{Context, Result};
use tokio::{net::UnixListener, process::Command, task::JoinHandle};

use super::lifecycle::{SessionTerminationCause, SessionTerminationReporter};

#[derive(Debug)]
pub(super) struct GdbPipe {
    task: JoinHandle<()>,
    pending: Arc<AtomicBool>,
}

impl GdbPipe {
    pub(super) fn listen(
        argv: &[String],
        termination: SessionTerminationReporter,
    ) -> Result<(PathBuf, Self)> {
        let (program, args) = argv.split_first().context("empty remote helper command")?;
        let mut command = Command::new(program);
        command
            .args(args)
            .process_group(0)
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true);
        // A short, private path avoids sockaddr_un limits and GDB command quoting.
        let dir = tempfile::Builder::new()
            .prefix("ddb-")
            .permissions(Permissions::from_mode(0o700))
            .tempdir_in("/tmp")?;
        let path = dir.path().join("gdb");
        let listener = UnixListener::bind(&path)?;
        let pending = Arc::new(AtomicBool::new(false));
        let connected = Arc::clone(&pending);
        let task = tokio::spawn(async move {
            let status = async move {
                // No remote attach until GDB has loaded local symbols and connected.
                let (stream, _) = listener.accept().await?;
                drop(listener);
                drop(dir);
                let stream = stream.into_std()?;
                stream.set_nonblocking(false)?;
                let socket = OwnedFd::from(stream);
                command.stdin(socket.try_clone()?).stdout(socket);
                let mut child = command.spawn()?;
                connected.store(true, Ordering::Release);
                drop(command);
                child.wait().await
            }
            .await;
            let cause = match status {
                Ok(status) => SessionTerminationCause::TransportExited {
                    status: status.code().map(|code| code as u32),
                },
                Err(error) => SessionTerminationCause::TransportFault {
                    message: format!("GDB remote helper failed: {error}"),
                },
            };
            termination.terminate(cause);
        });
        Ok((path, Self { task, pending }))
    }

    pub(super) fn needs_detach(&self) -> bool {
        self.pending.load(Ordering::Acquire)
    }

    pub(super) fn confirm_release(&self) {
        self.pending.store(false, Ordering::Release);
    }

    pub(super) fn exited(&self) -> bool {
        self.task.is_finished()
    }

    pub(super) async fn close(mut self) {
        if tokio::time::timeout(Duration::from_secs(2), &mut self.task)
            .await
            .is_err()
        {
            self.task.abort();
            let _ = (&mut self.task).await;
        }
    }
}

impl Drop for GdbPipe {
    fn drop(&mut self) {
        self.task.abort();
    }
}
