# Inspect logical work in a running DDB

A worker can run multiple tasks on one OS thread. A task can also move to
another thread. A runtime provider reports each task separately, including
which process it observed and which data it could read.

## Choose the right interface

The debugger adapter owns a live process. For example, a Delve adapter can
report a goroutine at a breakpoint. An authorized client uses ListThreads,
GetExecutionState, ListFrames and ListVariables to inspect that stop. Recheck
the execution version before publishing any values. Discard a capture if the
thread, session, server instance or revision changed. Use Execute with a
fresh execution guard to step the live process.

A provider can publish that evidence as a runtime unit. It can also publish
tasks without any debugger, such as a Ray task waiting in a queue. Use
`stop_scope: process` for native stop bindings. The binding records the
server, session, thread and execution state ID with revision (`id@revision`)
at capture time. DDB checks shape and uniqueness. The provider is responsible
for the evidence. A sample may outlive its stop and never grants control.

## Inspect a capture

Set `DDB_API_TOKEN` to a read token. List the available units, copy the
reference for the task of interest and inspect that exact capture.

```sh
endpoint=http://127.0.0.1:5000
ddb runtime --endpoint "$endpoint" --json
ddb runtime --endpoint "$endpoint" --ref "$ref" --json
ddb follow --endpoint "$endpoint" --runtime-ref "$ref" --depth 3 --json
```

Each publication replaces one provider's entire sample. DDB assigns fresh
references even when IDs repeat. If a reference expires, list again and
check the provider, target and incarnation before choosing a new one.
A reference identifies captured data. It cannot tell you whether the
process is still stopped or whether a write committed.

The graph contains the selected sample only. Its sequence numbers describe
row order. Follow walks observed links, marks inferred links and reports
incomplete evidence when the sample contains gaps. Use `--reverse` to find
tasks waiting on an owner. Use the existing [event history](events.md) for
transitions across samples.

## Write a provider

Bundle both modules from the [plugin SDK](../../sdk/plugin-python/README.md)
in a trusted executable. Use the [normal installation steps](installed-plugins.md)
with package ID `example.jobs` and protocol 2. No debugger service grants or
native sessions are needed for this example.

```python
from ddb_plugin import serve
from ddb_runtime import runtime_provider, snapshot

jobs = runtime_provider("example.jobs.tasks", "Jobs", "Current job attempts")

def start(runtime):
    worker = dict(kind="task", target="worker-A/start-71", name="apply")
    runtime.publish(jobs.id, snapshot(
        sample="capture-1",
        units=[
            dict(worker, id="7", incarnation="job-7/attempt-1", state="waiting",
                 frames=[{"function":"apply", "locals":[
                     {"name":"phase","value":"Running"},
                     {"name":"revision","unavailable":"optimized out"}]}]),
            dict(worker, id="9", incarnation="job-9/attempt-3", state="running"),
        ],
        links=[{"from":"7","to":"9","kind":"waits_for"}],
    ))

serve("example.jobs", "1", [jobs], protocol=2, on_start=start)
```

For live data, run a watcher until `runtime.closed` is set. Publish an
empty sample with a gap on collection failure or expiry. The host retires
disconnected providers. A connected collector owns its freshness policy.
Report process stops as `stop_scope="process"` and observation alone as
`"none"`. Both reject `--hold`. Independent suspension requires a separate
[cooperative participant](barriers.md).

## Public read contract

Any protocol 2 provider can register with state schema
`{"type":"object","x-ddb-runtime":1}`. Publish ordinary state replacements
matching the [schema](../../core/src/observe/runtime.schema.json), omitting
the host-owned `ref` field. The Python helper limits input to 48 KiB.
Use dotted provider names, at most 256 units, 512 links and 32 outgoing
links per unit. Keep identifiers within 512 UTF-8 bytes.

- Use a target incarnation that changes after replacement. Keep the unit
  incarnation stable across thread changes and change it on reuse or retry.
  Unit IDs must be unique within a sample. Both endpoints must be present.
- Attribute a native stop only with exact evidence for all four fields of
  `binding`. A thread label alone cannot establish this association.
  Duplicate stop claims in a sample are rejected. Native operations still
  require their own authorization and a current DDB stop.
- Omit frames if unavailable. For each approved local, report either a
  rendered value or an explanation of why it was unavailable.
- Report observed links directly. Set `evidence` to `inferred` for hypotheses.

Clients discover the schema URI `urn:ddb:runtime:v1:<provider>` and call
`DebuggerService.ListExtensionStates`. Match the provider and schema URI,
then look up the exact reference in the returned JSON. Require exactly
one match on each fresh read. The CLI omits frames in its list display.
**Every DDB reader can access the complete published sample**, including
locals. Never publish secrets or fields outside the operator's allowlist.
