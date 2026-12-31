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

This CLI runs independently of `ddb serve`. It samples provider data, has no synchronous stop authority and does not install a live rule. Use the debugger's existing session controls for execution. See [extension authoring](extension-authoring.md) for linked API extensions.
