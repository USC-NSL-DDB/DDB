# `ddb-api-client`

Typed Python 3.11+ client for the public DDB API v2 HTTP/ProtoJSON binding. It
uses only the standard library at runtime and can be embedded in CLIs, IDE
plugins, notebooks, and alternative debugger frontends.

```python
import os

from ddb_api import DdbClient

with DdbClient(
    "http://127.0.0.1:5000",
    bearer_token=os.environ.get("DDB_API_TOKEN"),
) as client:
    server, capabilities = client.handshake()
    snapshot = client.get_snapshot({
        "sections": ["SNAPSHOT_SECTION_TOPOLOGY", "SNAPSHOT_SECTION_EXECUTION"],
    })["snapshot"]
    print(server["version"], capabilities["schemaVersion"], snapshot["threads"])
```

`call()` covers every generated public unary method. `collect()` follows
bounded cursor pages; `stream()` parses bounded NDJSON; `state_sync()` performs
snapshot-plus-replay and rehydrates after typed replay gaps. State and output
subscriptions reconnect with bounded exponential backoff. Exiting the context
manager or calling `close()` closes active responses, interrupts retry waits,
and rejects new requests.

Mutation contexts receive a UUID idempotency key when omitted, and all requests
receive an RFC 3339 deadline. Typed API errors retain the complete `DdbError`
response. The client reports `is_api_version_unavailable()` only for an untyped
HTTP 404. Typed not-found, authentication, malformed-response, and transport
failures do not trigger a v1 fallback.

The `ddb_api.generated.types` module contains forward-compatible `TypedDict`
definitions generated directly from Protobuf. Regenerate checked-in bindings
from the Rust workspace with:

```bash
cargo run -p ddb-api-codegen -- generate
```

## Follow a call across stopped workers

A runtime provider can link a stopped caller to a stopped handler with
observed evidence, such as the same unique request ID. Start with a runtime
reference returned by the backend. A read token is sufficient.

```python
from ddb_api.runtime import linked_stacks

for worker in linked_stacks(client, "example.http.calls", ref, relationship="calls"):
    print(worker["id"], worker["frames"][0]["functionName"])
```

This reads live stacks from up to 16 bound units in one publication. Each
binding must match the server, session, thread and execution version before
and after inspection. The client rejects gaps, inferred links, branches,
cycles and changed publications. Handle `BindingError` or an API failure
by discarding the read and selecting a fresh capture. The provider supplies
the relationship. DDB checks the stops. A successful read is historical and
does not prevent a subsequent resume.

To run the HTTP integration test, use a checkout containing installed debugger
adapters and runtime providers. Set `DDB` to the built binary, `DDB_DAP` to
a reviewed adapter file and `PYTHON` to an absolute interpreter path with
debugpy installed. From this directory run
`PYTHONPATH=src:../../core/tests python3 tests/live_runtime.py`. The test
starts a real HTTP server and client, checks both request IDs, reads the linked
stacks, resumes the server, rejects the expired read and verifies HTTP 204.

## Coordinate application tasks

Use `from ddb_api.barrier import Coordinator` to connect to a backend with
`Coordinator.connect(path)` or start a managed `ddb serve` with `Coordinator(endpoints, token)`. A task provider in each worker exposes checkpoints. The owner
can arm a fixed set of attempts, wait for quorum, inspect and release individual
stops, or cancel outstanding work. See the
[barrier protocol and Python example](https://github.com/USC-NSL-DDB/DDB/blob/85e17588c3fa8ca62a5f982f0e1c98ac083803ba/ddb/docs/api/barriers.md).

## Compare live native workers

This optional API client runs under your account with a control token.
Use it only as a standalone example. Do not install it as a plugin or
supply the API token to a plugin. The client checks the observed stop
before and after reading values. It cannot guarantee atomic multi-watch
reads. Installed plugin stack inspection uses a separate guarded service.

Start a backend with `ddb serve ./debug.yaml` and configure a [CONTROL
token](https://github.com/USC-NSL-DDB/DDB/blob/dev/ddb/docs/api/security.md).
In a separate terminal, run the following
from the Rust workspace (`ddb/`) with `DDB_API_TOKEN` set to that token.
This example assumes that two native workers are already stopped and expose
the same global variable `queue_depth`.

```bash
export PYTHONPATH="$PWD/sdk/python/src"
export DDB_ENDPOINT=http://127.0.0.1:5000
export DDB_WATCH='{"queue_depth":"queue_depth"}'
ddb observe --provider ./sdk/python/examples/native_observations.py --json
```

Set `DDB_WATCH` to a JSON object mapping observation names to trusted
debugger expressions. DDB evaluates each expression in the innermost frame
of the sole stopped thread or, for multiple stopped threads, the selected
one. Evaluation can execute target code. Use side-effect-free reads.
The provider issues no pause or resume commands. CLI selection filters the
returned observations after evaluation, so use a backend containing only
the sessions you intend to inspect.

The JSON output preserves debugger-formatted strings and includes thread,
execution identity and revision in each target's attributes. The provider
checks the stop before inspection and after each evaluation. A running
session, ambiguous thread, changed stop or failed evaluation produces an
error on that target and discards its partial values. A successful comparison
is best effort because each session is inspected independently. Use
`--samples 2 --interval-ms 500` to repeat or increase `--timeout-ms` for
slow remote sessions.

### Bind a watch sample to an application attempt

With a DDB build containing `events` and `follow`, keep the environment
above and supply one more trusted expression identifying the current
attempt. Use a unique ID per attempt across all sampled sessions.

```bash
export DDB_CONTEXT_WATCH=attempt_id
ddb events --provider ./sdk/python/examples/native_observations.py --json > stops.ndjson
read -r server session thread stop < <(python3 -c '
import json
b = json.loads(open("stops.ndjson").readline())["event"]["binding"]
print(b["server"], b["session"], b["thread"], b["stop"])')
ddb follow --from stops.ndjson --at "$server" "$session" "$thread" "$stop"
```

The provider samples once and emits one `native.watch` event per session
in a fresh epoch. It checks the context expression like every other watch.
Use a decimal integer or a short string. For a C character array, try
`DDB_CONTEXT_WATCH='(char *)attempt_name'` so GDB prints the string.
If any session lacks a usable context or stable stop, the request fails.
Run `ddb observe` first to inspect per-session watch errors.

The stop combines the execution state ID with its revision. Resuming the
same thread and stopping again produces a distinct binding. A recorded
binding identifies historical evidence and grants no execution control.
