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

The standalone CLI launches each trusted executable directly once per sample. The provider inherits the user's environment and privileges. Use an executable wrapper for arguments. DDB sends the request above as one JSON line and closes stdin. Return one UTF-8 JSON document on stdout and exit successfully. Stderr is discarded. Only run trusted programs. Limit returned data to the fields intended for display and archival. Selection happens after collection.

- Use a unique dotted provider name of at most 255 bytes with ASCII alphanumeric or hyphen segments. Each target needs a nonempty name and an ID unique within that provider. Include the process incarnation in the ID. A reused Pod name or PID alone is insufficient.
- Optional `attributes` are string pairs. Each repeated `--select key=value` must match. By default each sample selects again. With `--frozen`, the first sample fixes membership by (provider, ID), even if attributes change. Initial discovery gaps cannot be filled later in frozen mode.
- Optional `values` maps field names to JSON values. Missing fields differ from explicit null. Supply an optional nonempty `coordinate` string to identify a comparable cohort, for example log prefix plus applied index. It is a provider assertion, not a consistency guarantee.
- Return a target-level `error` string when a known target cannot be read. A nonzero exit, invalid response or timeout fails that provider. Captures continue and the command exits nonzero after any incomplete sample. A successful empty selection is allowed.
- At most 16 concurrent providers, 4 MiB per response and a default 10 second deadline per process (`--timeout-ms`). The interval is a delay after collection. Providers should clean up helpers and avoid background processes.

DDB compares complete selections of at least two targets from one provider with one coordinate. Without coordinates the comparison is best effort. Mixed providers or coordinates are incomparable. Partial captures are insufficient. Narrow a selection to compare a single cohort.

## Read the latest sample from a running backend

Grant a verified plugin the observations role and run `ddb serve ./debug.yaml`.

```yaml
Conf:
  plugins:
    - id: team.workers
      path: /opt/team/workers
      sha256: "<verified digest>"
      roles: [observations]
      settings: {namespace: staging}
```

DDB stages the pinned executable and writes non-secret string settings to `settings.json` beside it. A source receives only PATH and LANG from the host. Its provider must match the package ID. The source protocol is v1 over separate pipes with no callback authority. Add `actions` to the roles for a separate duplex worker. Omitted roles default to actions alone. Only one producer per source role can publish to each backend. [Attachment](../debugger-backends.md) is an independent grant.

Every API reader can see the sample, including attributes and errors. Restrict the provider output accordingly.

With the service URL in `DDB_ENDPOINT` and a read token in `DDB_API_TOKEN`, request `ddb.observations` through API v2 `ListExtensionStates`.

```sh
curl -fsS -H "Authorization: Bearer $DDB_API_TOKEN" -H 'Content-Type: application/json' \
  -d '{"extensionId":"ddb.observations"}' \
  "$DDB_ENDPOINT/api/v2/rpc/ddb.api.v2.DebuggerService/ListExtensionStates" \
  | jq '.extensionStates[0].payloads[0].payloadJson | fromjson'
```

The [state schema](../../core/src/observe/observations.schema.json) preserves the provider name and an array of targets. Identify a target by `provider` and `id`. Each target retains its name, attributes, typed JSON values, optional coordinate and any target error. A missing value remains distinct from an explicit null.

| Status | Meaning |
| --- | --- |
| `waiting` | No completed sample yet. |
| `ready` | The sample succeeded, including a valid empty selection. |
| `partial` | At least one target reported an error. Check each target. |
| `failed` | The provider failed, timed out or returned an invalid sample. |
| `limit_exceeded` | The sample exceeded 1,000 targets or 128 KiB of encoded state. |

Only `ready` and `partial` can contain targets. The provider is null while waiting or after a failure. New results replace prior state. The backend publishes changes through the state journal. Each sample has a ten-second deadline and the next starts two seconds after completion. Reading state never starts a sample. Use the CLI for frozen selections, comparisons and archival.
