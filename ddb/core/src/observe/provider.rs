//! All external providers use the same cancellation and stdio lifecycle.
use std::{path::Path, process::Stdio};

use anyhow::{ensure, Context, Result};
use nix::{
    sys::signal::{killpg, Signal},
    unistd::Pid,
};
use tokio::{
    io::AsyncWriteExt,
    process::{ChildStdout, Command},
};

pub(super) fn validate_name(name: &str) -> Result<()> {
    ensure!(
        name.len() <= 255
            && name.contains('.')
            && name.split('.').all(|part| !part.is_empty()
                && part.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')),
        "expected a dotted provider name"
    );
    Ok(())
}

// Killing just the immediate process leaves pipe-holding helpers running
// when a caller cancels a sample. A waited child has no id, so a reused
// process group is never signalled.
pub(super) struct ProviderProcess(tokio::process::Child);

impl Drop for ProviderProcess {
    fn drop(&mut self) {
        if let Some(id) = self.0.id() {
            let _ = killpg(Pid::from_raw(id as i32), Signal::SIGKILL);
        }
    }
}

impl ProviderProcess {
    pub(super) async fn start(path: &Path, request: &[u8]) -> Result<(Self, ChildStdout)> {
        let mut process = Self(
            Command::new(path)
                .process_group(0)
                .kill_on_drop(true)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .context("cannot start provider")?,
        );
        let mut input = process.0.stdin.take().context("missing provider input")?;
        input.write_all(request).await?;
        drop(input);
        let output = process.0.stdout.take().context("missing provider output")?;
        Ok((process, output))
    }

    pub(super) async fn finish(&mut self) -> Result<()> {
        let status = self.0.wait().await?;
        ensure!(status.success(), "provider exited with {status}");
        Ok(())
    }
}
