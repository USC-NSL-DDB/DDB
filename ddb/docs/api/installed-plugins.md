# Install a headless plugin

A plugin author can ship one executable containing multiple providers.
DDB starts it as a local process and publishes its state, schemas and actions
through API v2. A client can use any UI or no UI. Keep client credentials
in the client. Application instrumentation, if needed, ships separately.

See [runtime providers](runtime.md) to publish logical tasks, stacks and relationships.

## Package a provider

This example uses Python 3.11 on Linux and the standalone
[plugin SDK](../../sdk/plugin-python/ddb_plugin.py). Save it as
`plugin/__main__.py` and copy `ddb_plugin.py` into the same directory.
No client SDK or DDB build is required.

```python
from ddb_plugin import Action, Provider, serve

request = {"type": "object", "required": ["stop"],
           "properties": {"stop": {"type": "string", "minLength": 1}},
           "additionalProperties": False}
response = {"type": "object", "required": ["server", "session", "thread",
                                            "stop", "frames", "truncated"],
            "properties": {"frames": {"type": "array", "maxItems": 4}}}

def inspect(grant, args):
    return grant.list_frames(4)

action = Action("stack", "Read stack", request, response, inspect, ("list_frames",))
serve("org.example.demo", "1.0.0", [
    Provider("org.example.demo.worker", "Worker", "Read a stopped stack",
             {"type": "object"}, {}, (action,)),
    Provider("org.example.demo.info", "Info", "Package metadata",
             {"type": "object"}, {"release": "1.0.0"}),
])
```

```sh
python3 -m zipapp plugin -p '/usr/bin/python3 -I' -o demo.pyz
sha256sum demo.pyz
```

Distribute the executable privately. Supply its SHA-256 over a trusted
channel. The pin authenticates only the supplied bytes. The local interpreter
and any external dependencies remain part of the operator's trust decision.

## Configure the server

Set `PIN` to the reviewed digest. Run as the server user in a private
directory. Installation prints the absolute path to put in the session YAML.

```sh
ddb plugin install demo.pyz --sha256 "$PIN" --dir "$HOME/.local/share/ddb/plugins"
```

```yaml
Conf:
  plugins:
    - id: org.example.demo
      path: /absolute/path/printed/by/install
      sha256: "<lowercase SHA-256>"
      services: [list_frames]
```

Start `ddb serve debug.yaml` with your usual authenticated sessions. DDB
verifies the executable again and runs a private copy. To upgrade, install
the new artifact and change the path and pin together. To disable it, remove
the entry. Restart the server after either change.

Only run trusted plugins. The child runs under DDB's OS identity, with a
private working directory, protocol pipes, discarded stderr and only
`PATH=/usr/bin:/bin` and `LANG=C.UTF-8` in its initial environment. No API
token or backend endpoint is passed. Filesystem and network access still
follow the OS account. Use separate OS isolation where that access matters.

## Call from an independent client

1. Call `GetCapabilities` with read authority. Find the extension and action
   by ID. Use `GetExtensionSchema` with the advertised state, request and
   response URIs. Read startup state with `ListExtensionStates`.
2. Resolve an explicit stopped thread with `ListSessions`, `ListThreads` and
   `GetExecutionState`. Build the stop key as `executionStateId@revision`.
3. Call `InvokeExtensionAction` with read and control authority, an idempotency
   key, the extension and action IDs and a thread target. Set the payload's
   extension ID, advertised version and request schema URI. Use media type
   `application/json` and encode `{"stop":"<exact key>"}` as `payloadJson`.
4. Follow the operation ID with `GetOperation` or the operation event stream.
   On completion decode `result.extensionAction.payload.payloadJson` against
   the response schema. Check the returned server, session, thread and stop.
   Each frame has a level and nullable function. File and line are optional.
   Check `truncated` before interpreting a partial stack.

See the [public API test](../../core/tests/api_v2.rs) for a complete request.
A stale target, missing permission or invalid action may fail admission.
After admission, inspect terminal operation status for cancellation, timeout
or provider failure. `CancelOperation` revokes pending inspection. A native
read already dispatched can finish. DDB discards late results.

## Read fields from a stopped function

Use `read_fields` to inspect a few integer values without granting a plugin
access to an expression evaluator. The operator chooses the function and
literal paths. For example, add these entries to a protocol 2 package.

```yaml
services: [read_fields]
field_sets:
  request:
    function: Queue::accept
    fields:
      order_id: [message, order_id]
      count: [count]
```

Declare `services=("read_fields",)` on the action. Its handler can call
`invocation.read_fields("request")`. The result contains the bound server,
session, thread, stop, function and a `values` object. Integer values are
decimal strings to preserve 64-bit precision. The operator grants access
to **all** configured sets to each action that declares this service.
Only approve read access if every such field can be disclosed to readers.

The host accepts up to 16 named sets with 1–8 fields each. Each path
has 1–6 identifiers of at most 64 ASCII characters. The first names a
local variable or argument in the top frame. Subsequent names select
structure members, following pointers or references as needed. Function
names accept ASCII letters, digits, underscores, colons and dots up to
256 characters. Matching debug information is required. A different
function, missing field, unavailable value, unsupported type or stale stop
fails the whole inspection. Only GDB currently implements these reads.

A protocol 2 plugin sends `read_fields` with `epoch`, `call` and `set`.
The response is `fields` with `value`, or `fields_error`. Field and stack
requests share the same callback and byte limits. No field paths or
debugger commands are accepted over this callback.

## Authorize one inspection for read-only callers

For protocol 2, a plugin author may declare a side-effect-free action with
`Action("stack", "Read stack", request, response, inspect, ("list_frames",), read_only=True)`.
Use a request schema for application arguments alone. The operator must
review the pinned executable and explicitly enable each such action.

```yaml
protocol: 2
services: [list_frames]
read_inspections:
  org.example.demo.worker: [stack]
```

DDB rejects mismatched approvals and requires at least one inspection service
for a read-only action. Without operator approval the action requires control.
The declaration cannot prevent trusted code from accessing external systems.
Reserve approval for actions whose external behavior you have verified.
Ordinary control actions and `CancelOperation` still require control authority.

The HTTP and gRPC transports authenticate a reader for `InvokeExtensionAction`.
The application then enforces the registered action's own `requiredScope`
before admission. Inspect the descriptor in `GetCapabilities`. Provide the
explicit thread target and idempotency key as before. Copy the server and
execution version from that thread's `GetExecutionState` response.

```python
state = execution["executionState"]
request["preconditions"] = {
    "serverInstanceId": execution["context"]["serverInstanceId"],
    "resourceVersion": {
        "resourceId": state["executionStateId"],
        "revision": state["revision"],
    },
}
request["payload"]["payloadJson"] = "{}"  # if the schema accepts no arguments
```

Use exactly one source of stop identity. DDB rejects a typed version combined
with a top-level `stop` field. Older packages can still use `payload.stop`
on its own. The host validates the current session and exact thread stop,
supplies `invocation.binding` to the v2 handler, rechecks every read and
discards a stale result even if the same thread stops again.

## Protocol v1

Use one UTF-8 JSON object per line on stdin and stdout, up to 65,536 bytes
excluding LF. Reserve stdout for protocol messages. The SDK defines the
[exact registration fields and message exchange](../../sdk/plugin-python/ddb_plugin.py).

- DDB sends `hello` with versions, a fresh epoch, byte limit and service grants.
  Reply with `register`, version 1, matching epoch and package ID, a release
  and a nonempty provider list. Prefix each provider ID with the package ID
  and a dot. Declare state, self-contained JSON Schema 2020-12 documents
  without references, and each action's request, response and service list.
  DDB rejects collisions, incompatible handshakes and missing grants.
- DDB sends `invoke` with epoch, call ID, provider, action and JSON payload.
  Echo the epoch and call ID on every reply. Return `result` with a value or
  `error` without exception details. The SDK uses object inputs and outputs.
- A granted action can first send one `list_frames` with a limit of 1–32.
  DDB replies with `frames` for the admitted stop only. The plugin cannot
  select another thread. A failed read returns `frames_error` with the same
  epoch and call ID. Reply with `error` to finish the call. Other actions
  remain usable. The callback and action input each have a 48 KiB
  limit. Frame data is detached before leaving DDB.
- DDB allows up to 16 packages of at most 32 MiB each. Each package has a
  single active call and no waiting queue. A busy package returns unavailable.
  Handshake and exchange each have a five-second deadline. Cancelling an
  in-flight exchange, violating the protocol or losing the transport retires
  that process group. Other packages retain their own connections. Restart
  DDB to reload the retired package.

This version supports startup state and request/response actions. Operation
events come from DDB. Live provider streams, plugin-initiated control and hot
reload are outside v1.

## Protocol v2

Set `protocol: 2` on the package to opt in. The default stays at 1. Both
versions use the same install, supervision, framing, registry, schemas and
action admission. The default `actions` role starts the persistent worker,
including for a state-only package. If configured, the `events` and
`observations` source roles still use their own processes and contracts.

- DDB sends `hello` with `versions: [2]`, the configured string map
  `settings`, `max_in_flight: 4`, `max_callbacks: 4` and a `subscriptions` list.
  Respond with `register`, version 2, the v1 registration fields and the
  subset of offered `subscriptions` you want, defaulting to none. All providers
  in this registration share the process. Keep secrets out of settings.
- Each `invoke` adds `binding`. For a granted stack action DDB supplies
  `{server, session, thread, stop}` from the admitted inspection. Otherwise
  the value is null. Only that call may request frames. Up to four sequential
  reads share its five-second deadline and 96 KiB total callback payload
  budget. Individual reads retain the 48 KiB limit. A failed read invalidates
  the action result. Finish with `error`.
- Different calls may finish in any order. A fifth concurrent call returns
  unavailable. DDB checks the encoded envelope before dispatch. A request
  that expands beyond 65,536 bytes during JSON normalization fails locally.
- Every v2 action is cancellable, including actions with no debugger services.
  The owner with control authority or an administrator may call
  `CancelOperation`. A shorter client deadline also bounds the operation.
  Cancellation discards the result. It cannot undo external effects.
  When an invocation expires or is dropped DDB revokes access,
  sends `cancel` with the epoch and call ID and discards late results. End
  the handler with one terminal reply. Ignore a cancellation that crosses
  your reply. DDB holds the slot until the reply arrives and retires the
  package if it takes more than five additional seconds.
- The worker can send a complete replacement at any time, for example
  `{"type":"publish","epoch":"…","provider":"org.example.demo.info","seq":1,"value":{"release":"1.1.0"}}`.
  Start at one for **each provider** and increment by one, including for
  identical data. DDB validates the registered schema, caches the latest
  value and notifies readers when it changes. Read it through
  `ListExtensionStates` using the public server and extension revision.
  Wire counters belong to one worker epoch.
- Invalid messages, a blocked writer or disconnect retire the package.
  DDB withdraws its live states. Restart DDB for a fresh epoch. Durable
  evidence belongs in the execution history. Never infer continued coverage
  from the last state a client cached.

## Subscribe to debugger state

Enable the passive `execution` subscription for a reviewed package by setting
`protocol: 2` and `execution_tags: [worker]`. Tags match session tags exactly.
Use `["*"]` only to grant every session. An omitted or empty list grants
nothing. The package must also request `execution` in its registration.
Restart DDB after changing grants. Disconnect ends the subscription.

DDB sends a complete initial snapshot and replaces it as visible sessions,
threads or stops change. This is a current view. Transient stops can be missed.
A subscription confers no inspection, interception or control authority.

```json
{"type":"execution","epoch":"…","server":"…","sequence":1,"resync":true,
 "gap":null,"sessions":[{"session":"…","tag":"worker","status":"stopped",
 "threads":[{"thread":"…","backend_thread_id":3,"status":"stopped","stop":"…@12"}]}]}
```

- Replace the cache on every snapshot. Scope sequence numbers to one worker
  epoch. A session ID identifies the attached session. A debugger-local
  thread number can repeat across sessions. Require independent evidence to
  identify a workload incarnation or an application task.
- Invalidate on a null stop, disappearance, disconnect or server change.
  Recheck a stop before acting. No paths, frames or arguments travel with
  these notifications.
- A slow writer has one waiting snapshot. `coalesced` or `lagged` signals
  that intermediate changes may be missing. A non-null list is the latest
  full projection. On `oversize` or `unavailable`, sessions is null and the
  entire old view must be discarded. DDB limits each projection to 512
  combined session and thread rows and 60 KiB serialized. A valid view after
  a gap establishes a new baseline.
