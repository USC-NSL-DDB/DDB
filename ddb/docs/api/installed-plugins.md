# Install a headless plugin

A plugin author can ship one executable containing multiple providers.
DDB starts it as a local process and publishes its state, schemas and actions
through API v2. A client can use any UI or no UI. Keep client credentials
in the client. Application instrumentation, if needed, ships separately.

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
