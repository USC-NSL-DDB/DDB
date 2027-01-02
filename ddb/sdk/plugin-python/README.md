# DDB plugin SDK for Python

Use `ddb_plugin` inside a trusted provider executable. It requires Python
3.11 or later and the standard library. The plugin has its own release
number, independent of this SDK, DDB and the client API.

## Observe execution

This `__main__.py` publishes the current number of stopped threads.
Configure the package with protocol 2 and grant the execution subscription
for the sessions to observe. No debugger service grant is needed.

```python
from ddb_plugin import Provider, serve

counts = Provider("org.example.demo.counts", "Counts", "Visible stops",
                  {"type": "object"}, {"stopped": None})

def observe(runtime, event):
    sessions = event["sessions"]
    stopped = None if sessions is None else sum(
        thread["stop"] is not None
        for session in sessions for thread in session["threads"]
    )
    runtime.publish(counts.id, {"stopped": stopped, "gap": event["gap"]})

serve("org.example.demo", "1.0.0", [counts], protocol=2, on_execution=observe)
```

Every event is a full replacement. Use `server`, `session`, `thread` and
`stop` together for exact identity. A null `sessions` invalidates the old
view. The SDK keeps at most one waiting snapshot and marks skipped updates
with `gap` and `resync`. Do not infer individual transitions from a gap.

## Read an approved set of fields

For an action with `services=("read_fields",)`, call
`invocation.read_fields("request")` while the target is stopped. The host
checks the configured top-frame function and reads the named integer
fields together. The result includes the stop binding and a `values`
dictionary of decimal strings. See the [operator configuration](../../docs/api/installed-plugins.md#read-fields-from-a-stopped-function).

## Publish tasks or goroutines

Use [ddb_runtime](ddb_runtime.py) with protocol 2 to publish tasks, stacks,
locals and relationships. The [runtime guide](../../docs/api/runtime.md)
shows how a read-only client follows a task across a capture.

## Combine providers

- Pass any number of registered providers to the same `serve` call within
  the host limit. Use `on_start(runtime)` to read `runtime.settings` and
  launch a background watch. Return promptly. Call `runtime.publish(id, value)`
  with a complete state object matching that provider's schema. Stop the
  watch when `runtime.closed` is set. A forced process exit can bypass cleanup.
- Actions run concurrently with the observer. Protect shared caches with
  a lock and release it before publishing or requesting debugger services.
  An observer exception disconnects the package to retire stale state.
- Only an authorized action handler can call `invocation.list_frames(limit)`
  on its own thread. Declare `services=("list_frames",)` on the action.
  `invocation.binding` identifies the admitted stop. Check
  `invocation.cancelled.is_set()` during long work and return promptly.
  Keep the invocation local to that handler. A side-effect-free v2 stack
  action may declare `read_only=True`. DDB still requires control unless
  the operator approves that exact provider and action in `read_inspections`.

The SDK defaults to protocol 1 for sequential actions and a single
callback. Set `protocol=2` in `serve` and `protocol: 2` in the operator
configuration for live providers, up to four overlapping actions and up to
four sequential callbacks per action. A protocol or grant mismatch fails
at startup. The SDK has no client API or application runtime dependency.

## Package a plugin

Place `__main__.py` in an otherwise empty `plugin/` directory. Run these
commands from the directory containing the SDK wheel and `plugin/`.

```sh
python3 -m pip install --no-index --no-deps --no-compile --target plugin \
  ./ddb_plugin_sdk-0.4.0-py3-none-any.whl
python3 -m zipapp plugin -p '/usr/bin/python3 -I' -o demo.pyz
sha256sum demo.pyz
```

Distribute the zipapp and its reviewed digest to the DDB operator.
Bundle any additional dependencies the isolated interpreter will need.
Keep stdout dedicated to the SDK. DDB launches the executable and owns
authorization, deadlines and termination. Install only trusted code since
the process runs as the DDB user.

## Test and build the SDK

From this SDK directory, run `python3 -B -m unittest -v` and
`python3 -m pip wheel --no-deps . --wheel-dir dist`. The wheel contains
only the SDK modules and distribution metadata.
