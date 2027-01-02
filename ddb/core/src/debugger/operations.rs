//! Semantic operations shared by headless clients, stop policies and plugins.
//! Only the debugger module translates these into session commands.
use anyhow::{ensure, Result};
use ddb_api_extension::FrameFields;
use ddb_config::{BackendKind, DebuggerConfig, NativeSetup};

#[derive(Debug, Copy, Clone)]
pub enum Motion {
    Continue,
    Pause,
    Next,
    StepIn,
    StepOut,
}

impl Motion {
    // Native adapters implement the time-aware variant in one debugger call.
    pub fn command(self) -> &'static str {
        match self {
            Self::Continue => "-record-time-and-continue",
            Self::Pause => "-exec-interrupt",
            Self::Next => "-record-time-and-next",
            Self::StepIn => "-record-time-and-step",
            Self::StepOut => "-record-time-and-finish",
        }
    }
}

pub fn read_fields(config: &DebuggerConfig, thread: u64, fields: &FrameFields) -> Result<String> {
    let reader = match (fields.reader(), &config.backend) {
        (Some(name), BackendKind::Gdb) if config.gdb.readers.contains_key(name) => {
            format!("@{name} ")
        }
        (Some(name), BackendKind::Lldb) if config.lldb.readers.contains_key(name) => {
            format!("@{name} ")
        }
        (None, BackendKind::Gdb | BackendKind::Mock) => String::new(),
        _ => anyhow::bail!("requested frame reader is unavailable"),
    };
    let paths = fields
        .paths()
        .values()
        .map(|parts| parts.join("."))
        .collect::<Vec<_>>()
        .join(" ");
    Ok(format!(
        "-ddb-read-fields --thread {thread} --frame 0 {} {reader}{paths}",
        fields.function()
    ))
}

/// Transport pinned bytes in the correlated bootstrap, including over SSH.
/// The debugger never reopens the operator's source path.
pub fn install_readers(setup: &NativeSetup) -> Result<Vec<String>> {
    use std::fmt::Write;
    setup
        .readers
        .iter()
        .map(|(id, reader)| {
            let source = crate::plugin::host::verified(&reader.path, &reader.sha256)?;
            ensure!(source.len() <= 32 * 1024, "reader exceeds 32 KiB");
            let mut command = format!("-ddb-install-reader {id} {} ", reader.minimum_major);
            for byte in source {
                write!(command, "{byte:02x}")?;
            }
            Ok(command)
        })
        .collect()
}
