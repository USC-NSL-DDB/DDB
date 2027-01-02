# Debugger adapter protocol 1

An adapter owns a debugger connection for **one session**. An application
provider interprets framework data. A client connects to DDB's public v2 API
to inspect and control all the workers. The backend keeps the attachments
when the client exits. Each server selects one adapter package. Each worker
gets a separate adapter process, a private channel and local IDs.

## Install

Run `ddb plugin install FILE --sha256 DIGEST --dir ABSOLUTE_DIRECTORY`.
Set the reported absolute path in the server configuration. Only install
reviewed code. An adapter controls a process and runs as the DDB user. DDB
checks the digest again, stages an executable in a private directory, clears
the inherited environment and provides PATH and LANG. It supplies no API
credentials. Pin any debugger dependencies separately.

```yaml
Framework: unspecified
Conf:
  Debugger:
    backend: adapter
    adapter:
      path: /opt/ddb/ADAPTER_DIGEST
      sha256: ADAPTER_DIGEST
      settings: {server: delve, executable: /opt/go/bin/dlv}
  on_exit: kill
StaticSessions:
  - {tag: west, hash: workers, start_mode: binary, binary_path: /srv/app, stop_at_entry: true}
  - {tag: east, hash: workers, start_mode: binary, binary_path: /srv/app, stop_at_entry: true}
```

Use `ddb serve CONFIG` with normal API authentication. Discover the group
using ListGroups and pass its groupId to CreateBreakpoint and Execute.
Inspect each thread with GetExecutionState, ListFrames and ListVariables.
Use the returned execution state ID, revision and server instance as the
execution guard on a thread-specific step. Check every target outcome when
an operation fails. Group control can succeed on only some workers.

## Implement an adapter

Read one JSON object per line from stdin. The first line carries `versions`
(an array containing 1), `channel`, `tag` and operator-supplied string
`settings`. Reject unknown versions. Prefix each stdout JSON line with
`@DDB@<channel>@`. Start with `{"type":"ready","message":"adapter/1"}`.
Keep the channel private and wrap program output as stream records. The
line limit is 16 MiB. See [the executable test](../../core/tests/adapter_sessions.py).

Each request carries a numeric `id`, an `operation`, a `params` object and
an optional local `thread`. Return one result per request. Use the same id
as `token`. Use `done` for success, `running` for accepted resume and
`error` with a `msg` payload for refusal. Execution events report actual
state transitions independently of acceptance. Preserve event order even
if a breakpoint fires before the resume reply.

| Operation | Parameters | Result payload |
| --- | --- | --- |
| launch | program, args, stopAtEntry, entryFunction | {} |
| attach | pid | {} |
| continue, pause, next, stepIn, stepOut, select | selected thread when applicable | {} |
| processes, threads | none | groups or threads with local IDs |
| stack | start and inclusive end, possibly null | stack of frames with level, func, file, fullname, line |
| locals | frame level | variables with name, type, value, numchild |
| setBreakpoint | function or path and line, enabled, condition | bkpt with local number |
| enableBreakpoint, condition, deleteBreakpoint | id and changed value if any | {} |
| breakpoints | none | BreakpointTable with body entries containing bkpt |
| disconnect | terminate | confirm release with done before exiting |

For example, a stopped process can send this sequence after the ready record.
The prefix is omitted here.

```json
{"type":"event","message":"thread-group-added","payload":{"id":"i1"}}
{"type":"event","message":"thread-group-started","payload":{"id":"i1","pid":300}}
{"type":"event","message":"thread-created","payload":{"id":1,"group-id":"i1"}}
{"type":"event","message":"stopped","payload":{"thread-id":1,"stopped-threads":"all","reason":"breakpoint-hit","bkptno":3,"frame":{"func":"work","line":14}}}
{"type":"result","message":"done","token":1,"payload":{}}
```

Use `thread-id: all` for an all-stop pause with no principal thread. Emit
`running` with `thread-id`, `thread-exited` with id and group-id, and
`thread-group-exited` with id. Output uses type `stream`, stream
`inferiorstdout` or `inferiorstderr` and message text.

Protocol 1 supports local adapter processes including adapters that reach a
remote debugger over an operator-managed tunnel. It excludes sudo, native
console commands, register substitution and native caller reconstruction.
Use GDB or LLDB for cross-process native backtraces and
[verified debugger scripts](debugger-readers.md). Application-level links
and cooperative checkpoints are independent of the debugger protocol.
