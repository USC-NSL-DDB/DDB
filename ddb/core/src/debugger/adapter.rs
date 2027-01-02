//! Installed debugger processes speak adapter/1 over dedicated stdio.
//! Session routing and stop authority stay with the normal command runtime.
use super::{
    protocol::{json::JsonProtocol, DebuggerProtocol, ProtocolCommand},
    BundledDebuggerAsset, Config, DebuggerBackend, DebuggerBootstrapPlan, DebuggerSessionContext,
    DebuggerSignal, FrameworkDebuggerBootstrap, FrameworkPlugin, OnExit, Path, PathBuf,
    SessionRequest,
};
use crate::session::{SessionMode, SessionStart};
use anyhow::{bail, ensure, Context, Result};
use bytes::Bytes;
use serde_json::{json, Value};

#[derive(Debug)]
pub struct Adapter {
    _directory: tempfile::TempDir,
    program: PathBuf,
}

impl Adapter {
    pub fn load(config: &Config) -> Result<Self> {
        config.conf.debugger.validate()?;
        ensure!(
            !config.conf.sudo && config.frame_filter.is_none(),
            "installed adapters do not support sudo or native frame filters"
        );
        let package = config
            .conf
            .debugger
            .adapter
            .as_ref()
            .context("missing debugger adapter")?;
        let dir = tempfile::tempdir()?;
        let program = crate::plugin::host::install(&package.path, &package.sha256, dir.path())?;
        Ok(Self {
            program,
            _directory: dir,
        })
    }

    fn start(
        config: &Config,
        session: &SessionRequest,
        bootstrap: &FrameworkDebuggerBootstrap,
        context: &DebuggerSessionContext,
    ) -> Result<DebuggerBootstrapPlan> {
        ensure!(
            bootstrap.scripts.is_empty()
                && !bootstrap.requires_proclet_runtime
                && bootstrap.pre_attach_commands.is_empty()
                && bootstrap.post_start_actions.is_empty()
                && session.prerun_debugger_cmds.is_empty()
                && session.postrun_debugger_cmds.is_empty(),
            "native debugger commands require a native adapter"
        );
        let target = match &session.mode {
            SessionMode::Local(SessionStart::Binary { path, args }) => {
                let path = Path::new(path).canonicalize()?;
                format!(
                    "launch {}",
                    json!({"program":path,"args":args,"stopAtEntry":session.stop_at_entry,"entryFunction":config.conf.debugger.entry_function})
                )
            }
            SessionMode::Local(SessionStart::Attach(pid)) => {
                format!("attach {}", json!({"pid":pid}))
            }
            _ => bail!("adapter requires a local launch or attach"),
        };
        let settings = &config
            .conf
            .debugger
            .adapter
            .as_ref()
            .context("missing adapter")?
            .settings;
        let hello = json!({"versions":[1],"channel":context.channel_id(),"settings":settings,"tag":session.tag});
        Ok(DebuggerBootstrapPlan {
            protocol_prelude: format!("{hello}\n"),
            commands: vec![target],
        })
    }
}

impl DebuggerBackend for Adapter {
    fn name(&self) -> &'static str {
        "adapter"
    }
    fn create_protocol(&self, c: &DebuggerSessionContext) -> Box<dyn DebuggerProtocol> {
        Box::new(JsonProtocol::adapter(c.channel_id()))
    }
    fn bundled_assets(&self, _: &Config) -> Vec<BundledDebuggerAsset> {
        vec![]
    }
    fn build_start_command(&self, _: bool) -> String {
        self.program.display().to_string()
    }
    fn adapter_program(&self) -> Option<&Path> {
        Some(&self.program)
    }
    fn build_local_binary_commands(
        &self,
        c: &Config,
        s: &SessionRequest,
        _: &dyn FrameworkPlugin,
        b: &FrameworkDebuggerBootstrap,
        ctx: &DebuggerSessionContext,
    ) -> Result<DebuggerBootstrapPlan> {
        Self::start(c, s, b, ctx)
    }
    fn build_remote_attach_commands(
        &self,
        c: &Config,
        s: &SessionRequest,
        _: &dyn FrameworkPlugin,
        b: &FrameworkDebuggerBootstrap,
        ctx: &DebuggerSessionContext,
    ) -> Result<DebuggerBootstrapPlan> {
        Self::start(c, s, b, ctx)
    }
    fn interrupt_command(&self) -> String {
        "-exec-interrupt".into()
    }
    fn console_exec_command(&self, _: &str) -> String {
        "-unsupported-console".into()
    }
    fn signal_command(&self, _: &DebuggerSignal) -> Result<String> {
        bail!("adapter does not support signal delivery")
    }
    fn shutdown_commands(&self, exit: &OnExit) -> String {
        match exit {
            OnExit::KILL => "disconnect kill",
            OnExit::DETACH => "disconnect detach",
        }
        .into()
    }
}

/// Translate the router's internal vocabulary here. External adapters never
/// have to parse MI quoting, group IDs or global thread selectors.
pub(super) fn request(input: ProtocolCommand<'_>) -> Result<Bytes> {
    let (op, rest) = input
        .command
        .trim()
        .split_once(' ')
        .unwrap_or((input.command.trim(), ""));
    let mut args = rest.split_whitespace().collect::<Vec<_>>();
    let mut thread = input.thread_id;
    let mut frame = 0u64;
    if matches!(
        op,
        "-stack-list-frames" | "-stack-list-variables" | "-thread-info" | "-thread-select"
    ) {
        for flag in ["--thread", "--frame"] {
            if let Some(i) = args.iter().position(|arg| *arg == flag) {
                let value = args.get(i + 1).context("missing selector")?.parse()?;
                if flag == "--frame" {
                    frame = value;
                } else {
                    thread = Some(value);
                }
                args.drain(i..=i + 1);
            }
        }
    }
    let empty = json!({});
    let (operation, params) = match op {
        "disconnect" => ("disconnect", json!({"terminate":rest=="kill"})),
        "launch" | "attach" => (op, serde_json::from_str::<Value>(rest)?),
        "-exec-continue" | "-record-time-and-continue" => ("continue", empty),
        "-exec-interrupt" | "-exec-interrupt-if-running" => ("pause", empty),
        "-exec-step" | "-record-time-and-step" => ("stepIn", empty),
        "-exec-next" | "-record-time-and-next" => ("next", empty),
        "-exec-finish" | "-record-time-and-finish" => ("stepOut", empty),
        "-thread-info" => ("threads", empty),
        "-thread-select" => {
            thread = Some(rest.parse()?);
            ("select", empty)
        }
        "-list-thread-groups" => ("processes", empty),
        "-stack-list-frames" => {
            let start = args
                .first()
                .map(|v| v.parse::<u32>())
                .transpose()?
                .unwrap_or(0);
            let end = args.get(1).map(|v| v.parse::<u32>()).transpose()?;
            ("stack", json!({"start":start,"end":end}))
        }
        "-stack-list-variables" => ("locals", json!({"frame":frame})),
        "-break-insert" => {
            let (loc, p) = crate::cmd_flow::breakpoint::parse_breakpoint_definition(rest)?;
            ensure!(
                !p.hardware && !p.temporary && p.ignore_count.is_none(),
                "unsupported breakpoint option"
            );
            (
                "setBreakpoint",
                json!({"function":loc.function_name(),"path":loc.path(),"line":loc.line(),"enabled":p.enabled,"condition":p.condition}),
            )
        }
        "-break-list" => ("breakpoints", empty),
        "-break-delete" | "-break-enable" | "-break-disable" => {
            let id = rest.parse::<u64>()?;
            if op == "-break-delete" {
                ("deleteBreakpoint", json!({"id":id}))
            } else {
                (
                    "enableBreakpoint",
                    json!({"id":id,"enabled":op=="-break-enable"}),
                )
            }
        }
        "-break-condition" => {
            let (id, expr) = rest.split_once(' ').unwrap_or((rest, ""));
            let condition = if expr.is_empty() {
                None
            } else {
                Some(serde_json::from_str::<String>(expr)?)
            };
            (
                "condition",
                json!({"id":id.parse::<u64>()?,"condition":condition}),
            )
        }
        _ => bail!("operation unavailable through adapter/1"),
    };
    let mut bytes = serde_json::to_vec(
        &json!({"id":input.token,"operation":operation,"thread":thread,"params":params}),
    )?;
    bytes.push(b'\n');
    Ok(Bytes::from(bytes))
}
