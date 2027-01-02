# Debugger backends

DDB separates its runtime model from debugger-native protocols. GDB/MI remains
the compatible user command dialect, but MI values, parsing, token framing, and
bootstrap commands do not leak into command-flow or state code.

```text
DDB command plan
      |
      v
session runtime ---- DebuggerProtocol ---- native transport
      |                                      |
      v                                      v
neutral records                       GDB/MI or LLDB JSON
      |
      v
event reducers and domain services
```

## Backend boundaries

`DebuggerBackend` owns static and lifecycle behavior:

- backend identity and capability validation
- bundled runtime assets
- debugger process startup
- attach or launch bootstrap
- interrupt, signal delivery, console, framework-action, and shutdown commands
- construction of the per-session protocol codec

Startup is an explicit two-phase plan. A backend may first write the minimal
native prelude needed to install its structured protocol; the session then
waits for protocol readiness and submits every attach, launch, configuration,
and framework action as a normal token-correlated command. Any structured
`error` result aborts activation with the debugger's diagnostic.

`DebuggerProtocol` owns the stateful wire boundary:

- command token and thread framing
- buffering fragmented or coalesced stdout
- parsing native results, events, and stream output
- normalization into `ProtocolRecord`, `Dict`, and `Value`

Each session owns one codec. Protocol buffers are never global or shared across
sessions.

`FrameworkPlugin` describes semantic requirements such as loading the core
runtime or sending a post-start signal. It does not render GDB or LLDB syntax.
The selected backend validates and renders those requirements.

The LLDB backend uses a bundled Python bridge inside LLDB's supported embedded
interpreter. The bridge is a native adapter, not a second runtime model: it
maps the DDB command dialect to `SBTarget`, `SBProcess`, `SBThread`, and
`SBFrame`, then emits prefixed JSON records. Rust remains the owner of routing,
global identities, state transitions, and distributed-backtrace traversal.

Each LLDB session uses an unpredictable channel id in its record prefix. A
record is accepted only when that exact prefix begins the stdout line; inferior
output containing the static marker or another session's prefix remains stream
output. The bridge emits readiness through the same session-bound framing.

## Configuration

Select LLDB with:

```yaml
Conf:
  Debugger:
    backend: lldb
```

Static attach and binary-launch sessions use the same configuration shape for
GDB and LLDB. Persistent backend-specific setup belongs in the project YAML:

```yaml
Conf:
  Debugger:
    backend: gdb
    pretty_printing: true
    source_mappings:
      - from: /build/application
        to: /srv/source/application
    # Optional temporary function breakpoint, installed after symbols load.
    entry_function: main
    gdb:
      commands:
        - set print elements 33
    lldb:
      commands:
        - settings set target.max-children-count 33
Tui:
  source_roots:
    - name: frontend-checkout
      path: ../checkout
      debugger_path: /build/application
  stack_mode: distributed
```

DDB runs only the selected backend's commands, once per session bootstrap.
Setup runs after attach or symbol loading, before execution and framework
post-start actions. Failure prevents activation; prior side effects are not
rolled back. Source mappings use absolute debugger-host paths and preserve
list order. Native commands require a trusted configuration file. GDB's
`pretty_printing` enables MI visualizers but does not load external packages
or change auto-load trust. Frontend refresh/reconnect does not repeat setup.

`Tui` fields are frontend-owned. DDB validates their shared schema without
opening frontend files or exporting them through the API. `SourceRoots`
remains the explicit backend source-export setting. Launch the combined file
with `ddb tui project.yaml`; see the [TUI configuration guide](../../ddb-tui/README.md#one-project-configuration).

`ddb serve --set Conf.Debugger.backend=lldb project.yaml` applies a typed
configuration override. `ddb tui --ddb-set Conf.Debugger.backend=lldb project.yaml`
forwards it to that same loader. Managed startup reserves API transport and
authentication settings. Overrides never run through a shell.

Backend-neutral hooks remain available as `PrerunDebuggerCommands` and
`PostrunDebuggerCommands`. The legacy `PrerunGdbCommands` and
`PostrunGdbCommands` keys remain accepted when reading existing files.

LLDB eagerly warms at most 64 stack frames after the first stop for each
process. LLDB otherwise charges its one-time unwind and symbol-cache
construction to the first backtrace request. The stop event is flushed before
the warmup runs, warmup failures are non-fatal, and later stops reuse LLDB's
caches. Startup-sensitive deployments can disable this latency optimization:

```yaml
Conf:
  Debugger:
    backend: lldb
    eager_stack_warmup: false
```

Disabling it preserves stack contents but makes the first stack or remote
metadata request substantially slower on debug-info-heavy binaries.

Debugger commands and scripts are backend-native. A script configured under
`Plugin.DebuggerScripts` must therefore be valid for the selected backend.

## Supported behavior

| Behavior | GDB | LLDB | Mock |
| --- | --- | --- | --- |
| Local binary launch and PID attach | Yes | Yes | Deterministic fixture |
| Threads, processes, sources, frames, registers | Yes | Yes | Fixture subset |
| Breakpoints and execution control | Yes | Yes | Fixture subset |
| Console commands and expression evaluation | Yes | Yes | Fixture subset |
| Frame-filter custom command | Yes | Yes | No |
| Signal listing and delivery | Yes | Yes | Fixture subset |
| Pause-time/`FAKETIME` execution commands | Yes | Yes | No |
| gRPC/Nu remote backtrace and context switching | Yes | Yes | Yes |
| Proclet migration and heap restoration | Yes | No; rejected at startup | No |
| Service Weaver remote backtrace extraction | Yes | No; rejected at startup | Yes |

Unsupported capability combinations fail during backend resolution, before the
application runtime starts. They must not degrade into partial sessions or
silently change command semantics.

## Signal delivery contract

The public `DebuggerControlService.Execute` action `SIGNAL`, legacy
`-send-signal`, and framework startup signals all use
`DebuggerBackend::signal_command(&DebuggerSignal)`. `DebuggerSignal` validates
one signal token, so framework plugins and user requests cannot inject console
commands. Signal names and numbers are interpreted for the target platform.

The operation delivers a signal and resumes the stopped process, subject to
its debugger's signal stop/pass policy. It does not promise that the process
will remain running: the debugger may stop on that signal, and SIGKILL ends the
process. A thread target selects its owning session. Command flow interrupts
a running process first and holds one session lease across interrupt and
delivery so another command cannot interleave. It restores any saved execution
registers left by distributed-stack inspection before delivering the signal,
using the same restoration step as Continue. A failed interrupt or restoration
aborts delivery.
The post-attach startup handshake already has a stopped process. Unsupported signals or delivery mechanisms must return errors, never
silently continue without delivering the signal.

Framework plugins declare `DebuggerBootstrapAction::Signal`, without command
syntax. Its shared implementation validates the token and delegates to the same
backend method as an ordinary signal request. A new backend must implement that
method explicitly, including returning an error for unsupported delivery.
Generic command flow must not render `signal ...` or another debugger's syntax.
Raw console commands remain backend-native and are a separate interface.

GDB renders its native `signal` command. LLDB renders the bridge's
`-exec-signal` operation. On Linux, LLDB's native asynchronous signal path rejects
stopped processes. Its bridge queues an OS signal on the inferior's host before
resuming. This also works for DDB's SSH sessions because the bridge runs on the
target host. The bridge rejects stopped non-host LLDB platforms, where a local
PID could refer to a different process. This platform-specific mechanism stays
inside the LLDB implementation, without changes to connectors or framework
plugins.

For the gRPC/Nu startup handshake, the connector consumes signal 40 through
`sigwait` and raises SIGTRAP for the initial pause. Signal 40 is a framework
requirement, not a special case in command flow. The LLDB signal implementation
also handles other signals. GDB's `signal 0` convention is backend-specific and
is not supported by LLDB; portable clients use Continue to resume normally.

The real API suite exercises the same typed signal request on GDB and LLDB for
both stopped and running targets. Distributed-stack tests verify that nonfatal
signal delivery restores a reconstructed caller first, on both backends.
LLDB bootstrap tests additionally cover named
signals and the real greeter suite checks the signal-40 connector handshake.

## Pause-time and FAKETIME contract

The `-record-time-and-continue`, `-record-time-and-next`,
`-record-time-and-step`, and `-record-time-and-finish` commands compensate the
inferior's realtime clock for time spent stopped in either debugger. GDB and
LLDB follow the same rules:

- If the inferior has no `FAKETIME` environment entry, the command resumes
  normally without clock synchronization.
- If `FAKETIME` is present, the inferior must also contain the exact entry
  `FAKETIME_NO_CACHE=1`. libfaketime otherwise caches its configuration for up
  to ten seconds and does not observe the debugger's memory update promptly.
- The existing `FAKETIME` entry must be long enough for the accumulated
  negative offset. A debugger can overwrite environment storage, but it cannot
  safely grow that storage in place.
- Synchronization uses one bounded memory write followed by read-after-write
  verification. The accumulated pause time is committed only after verification
  succeeds.
- A configured-but-invalid target returns an error and remains stopped. The
  debugger never resumes with a stale or partially written clock offset.

For local binary launch, when DDB itself is started with `FAKETIME`, both
backends replace the launched inferior's value with a fixed-width initial value
and add `FAKETIME_NO_CACHE=1` before the process starts. Loading libfaketime is
still the caller's responsibility, normally through `LD_PRELOAD`.

Attach mode cannot change libfaketime's constructor-time cache policy. Start the
target with a writable fixed-width value and no-cache mode before attaching:

```bash
LD_PRELOAD=/path/to/libfaketimeMT.so.1 \
FAKETIME=-00000000000000000000.000000000 \
FAKETIME_NO_CACHE=1 \
FAKETIME_DONT_FAKE_MONOTONIC=1 \
FAKETIME_DISABLE_SHM=1 \
./application
```

`FAKETIME_DONT_FAKE_MONOTONIC=1` keeps duration and sleep clocks monotonic;
`FAKETIME_DISABLE_SHM=1` prevents independent test or service processes from
sharing libfaketime state.

The real integration suite verifies this contract against the inferior's actual
`SystemTime` under both backends. It covers launch, attach, every record-time
resume action, repeated accumulation, undersized buffers, missing no-cache
configuration, and the fail-closed no-resume behavior.

## Adding another backend

1. Add its configuration variant and backend module under `core/src/debugger/`.
2. Implement `DebuggerBackend`, including a truthful capability declaration
   and fail-fast validation for unsupported framework requirements. Implement the
   signal-delivery contract above rather than relying on a GDB console fallback.
3. Implement a per-session `DebuggerProtocol`. Keep native parser types inside
   the backend module and normalize at this boundary.
4. Render all bootstrap and shutdown behavior in the backend. Do not add native
   command branches to `SessionProcess`, framework plugins, reducers, or state.
5. Map the DDB command vocabulary used by command-flow services. Unknown
   pass-through commands must return an explicit backend error.
6. Add codec tests for fragmentation, coalescing, malformed input, scalar
   normalization, and maximum record size.
   Shared-output protocols must also cover strict record boundaries,
   per-session channel isolation, and explicit readiness.
7. Add real integration coverage for launch/attach, breakpoint lifecycle,
   source queries, custom commands, clean shutdown, and distributed backtraces
   where the backend advertises support.
8. Run the correctness gates in `runtime-architecture.md` and compare the same
   release benchmark scenarios before and after hot-path changes.

## Performance constraints

Protocol codecs buffer bytes once per session and parse only complete records.
Application payloads move as owned neutral values; compatibility rendering is
deferred until presentation. Native debugger noise is classified as stream
output instead of triggering parser retries. Backend shutdown must close its
transport promptly rather than consuming the generic forced-close timeout.

Distributed-backtrace latency is measured after sessions are stopped and ready.
For LLDB this means the default one-time stack warmup is session-readiness work,
not command work. Benchmark startup/readiness separately when changing the
warmup policy; do not treat moving work across that boundary as eliminating it.

Do not add a second parse/serialize cycle between `DebuggerProtocol` and
command flow. If a backend requires a bridge, its structured output should map
directly to the neutral record schema.

## Attach through a local GDB remote pipe

With GDB on the developer machine, each static attach session can run a
trusted transport helper that speaks the GDB remote serial protocol on
standard input and output. The helper chooses and verifies the process.
For a container, verify the selected Pod UID, container incarnation, process
start time and executable identity before starting gdbserver in the container.

```yaml
Conf:
  on_exit: detach
StaticSessions:
  - tag: worker-1
    start_mode: attach
    pid: 1234
    binary_path: /local/symbols/worker
    gdb_remote_pipe: ["/usr/bin/gdbserver", "--attach", "-", "1234"]
```

Start with `ddb tui config.yaml` or `ddb serve config.yaml`. Replace 1234
and the symbol file for your own test process. The example runs gdbserver
locally. A remote helper may use the same pipe with a different argv.
The required positive pid describes the intended target. DDB executes the
supplied argv, which must select that PID itself. DDB never adds a second
local attach. Optional binary_path loads matching local symbols first.
Use a trusted helper that stays in the foreground for the whole connection.
DDB passes arguments directly and connects the helper's standard input and
output to GDB through a private Unix socket. DDB rejects multiline arguments,
sudo, binary launch, other debugger backends and kill-on-exit in this mode.

When the helper exits unexpectedly, DDB retires that session even if GDB
is idle at a breakpoint. Subscribe to `DdbEventService.SubscribeOutput`
for a session log warning when DDB cannot confirm detach. A discovery
sample with the same identity does not trigger an automatic retry.
Check the original worker before starting a new session. A surviving
tracer can sometimes remove its breakpoints on disconnect. Killing the
tracer can leave trap instructions in the process. Silence on a live pipe
alone cannot establish a disconnect.

For remote interrupts, DDB asks a supporting stub to stop all threads of
the selected process (`vCont;t`). This works for PID 1 and processes without
a matching process group. If GDB lacks Python packet support or the stub
does not advertise the stop action, DDB uses GDB's normal interrupt, which
can time out on these targets. A rejected stop request fails immediately.
DDB waits for a debugger stop event before reporting success.

## Follow a group of GDB targets

Use this mode only when you intend to attach to every matching instance,
including future replacements. Attaching stops the process and can affect
timeouts or health checks. For read-only discovery, run `ddb observe`.

```yaml
Conf:
  plugins:
    - id: team.workers
      path: /opt/team/worker-provider
      sha256: "<verified digest>"
      roles: [observations]
      attach: {group: workers, symbols: /opt/build/worker}
  auto_shutdown: false
  on_exit: detach
```

Start `ddb tui workers.yaml` or `ddb serve workers.yaml`. Use one trusted
local executable, one matching local binary and one service group for discovery.
Leave `ServiceDiscovery` unset. Select the workers group
when adding a breakpoint. Continue the stopped sessions and watch for
new sessions as the application changes.

You can keep a fixed caller in `StaticSessions` while the plugin follows a
changing group of servers. Give each static session a unique nonempty tag,
a nonempty group hash, a group alias distinct from the discovered group
and a detach policy. DDB rejects an entire discovery sample if a target
reuses a static tag or the discovered group hash overlaps a static group.
Changes in discovery membership only retire sessions from that provider.
Select the server group explicitly to keep a breakpoint off the caller.

Publication and admission use the same sample. A slow admission can skip intermediate samples. The host stages a verified package in a private directory. Only the explicit attach grant enables remote pipes. The package receives a clean environment and can read non-secret string settings from `settings.json` beside its executable.

The executable implements two modes.

1. With no arguments it answers the [v1 snapshot request](api/observation-providers.md).
   Return a complete list of eligible instances, each with a positive decimal
   PID in the string attribute `ddb.pid`. Include the process incarnation
   in the opaque ID. A PID or display name alone can be reused.

   ```json
   {"version":1,"provider":"team.workers","targets":[{"name":"worker-a","id":"instance-8a2","attributes":{"ddb.pid":"1"}}]}
   ```

2. With `--ddb-attach ID` it receives the ID as one argument, verifies the
   target still belongs to the selected workload and matches the expected
   process, PID and executable, then runs a GDB remote transport on stdio.
   Reject stale instances. Never infer a replacement from a name. Reserve
   stdin and stdout for GDB in this mode. The executable and symbol path
   come exclusively from the local configuration.

DDB polls two seconds after each observation. It rejects incomplete
snapshots, duplicate IDs, a change of provider name, more than 64 targets
and discovery calls exceeding ten seconds. A failed poll preserves previous
membership. Return a nonzero exit on discovery failure. A successful empty
list requests detach from every member.

DDB retries failed admissions on subsequent polls. Once admitted, an
instance is remembered until absent from a complete snapshot, even after
manual detach or loss of transport. Restart DDB to retry it immediately.
Replacement IDs receive new session IDs. Group breakpoints are installed
on joining sessions while the group exists. There is a gap before attachment.
Keep one member attached during a rollout and recheck rules if the group
empties. A successful startup alone does not guarantee that all instances
are attached. Check sessions and diagnostics before relying on a breakpoint.
