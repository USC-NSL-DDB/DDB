# External observation providers (experimental v1)

Build with `cargo build --manifest-path ddb/Cargo.toml -p ddb`. Run the example below from the checkout root.

```sh
chmod +x ./workers.py
ddb/target/debug/ddb observe --provider ./workers.py --select role=worker
ddb/target/debug/ddb observe --provider ./workers.py --samples 3 --interval-ms 250 --frozen --json > captures.ndjson
```

Save this as `workers.py`. Substitute actual reads for the two example records.

```python
#!/usr/bin/env python3
import json
import sys

if json.loads(sys.stdin.readline()) != {"version": 1, "operation": "snapshot"}:
    sys.exit(2)
targets = [
    {"id": instance, "name": instance, "attributes": {"role": "worker"},
     "values": {"generation": generation}, "coordinate": "rollout-5"}
    for instance, generation in [("a-1", 82), ("b-1", 71)]
]
print(json.dumps({"version": 1, "provider": "example.workers", "targets": targets}))
```

The first command marks both differing generation values with an asterisk. The second writes one capture per line. Each capture includes collection start and finish in Unix milliseconds, sample number, targets, provider errors, missing identities, comparison status and differing field names. Save the file to inspect values after a process exits. A capture contains detached JSON values, with no debugger handles.

## Provider contract

DDB launches each trusted executable directly once per sample. The provider inherits the user's environment and privileges. Use an executable wrapper for arguments. DDB sends the request above as one JSON line and closes stdin. Return one UTF-8 JSON document on stdout and exit successfully. Stderr is discarded. Only run trusted programs. Limit returned data to the fields intended for display and archival. Selection happens after collection.

- Use a unique dotted provider name of at most 255 bytes with ASCII alphanumeric or hyphen segments. Each target needs a nonempty name and an ID unique within that provider. Include the process incarnation in the ID. A reused Pod name or PID alone is insufficient.
- Optional `attributes` are string pairs. Each repeated `--select key=value` must match. By default each sample selects again. With `--frozen`, the first sample fixes membership by (provider, ID), even if attributes change. Initial discovery gaps cannot be filled later in frozen mode.
- Optional `values` maps field names to JSON values. Missing fields differ from explicit null. Supply an optional nonempty `coordinate` string to identify a comparable cohort, for example log prefix plus applied index. It is a provider assertion, not a consistency guarantee.
- Return a target-level `error` string when a known target cannot be read. A nonzero exit, invalid response or timeout fails that provider. Captures continue and the command exits nonzero after any incomplete sample. A successful empty selection is allowed.
- At most 16 concurrent providers, 4 MiB per response and a default 10 second deadline per process (`--timeout-ms`). The interval is a delay after collection. Providers should clean up helpers and avoid background processes.

DDB compares complete selections of at least two targets from one provider with one coordinate. Without coordinates the comparison is best effort. Mixed providers or coordinates are incomparable. Partial captures are insufficient. Narrow a selection to compare a single cohort.

## Use the same provider with a debugger session

Set `Conf.observation_provider` to the absolute path of one trusted executable in your session YAML. For example, after building the [paired binaries](../../../README.md), run from the checkout root with the example script above.

```sh
export DDB_TUI_PATH="$PWD/ddb-tui/target/debug/ddb-tui"
ddb/target/debug/ddb tui ddb/examples/managed/mock.yaml --ddb-set "Conf.observation_provider=$PWD/workers.py"
```

Focus Extensions with `0`. The Observations table shows the target name, instance ID, optional coordinate, values and any target error. With `ddb serve`, read the same table through API v2 `ListExtensionStates` for `ddb.observations`. The extension publishes changed rows through the state journal. Each sample has a ten-second deadline and the next starts two seconds after completion. Failures replace old rows. The limit is 1,000 rows and 128 KiB of cell data.

The backend executes the provider with its own environment. Every API reader can see the projected fields. Restrict the provider output accordingly. This view samples independently of debugger stops. Use the CLI for frozen selections, comparisons and archival. See [extension authoring](extension-authoring.md) for linked API extensions.
