# Provider events

Use `ddb events` for a live, read-only event stream. An event records what a provider observed. An optional capture reads the same target instance **later**. No event pauses a process or guarantees that a particular operation has not yet run.

```sh
ddb events --provider ./worker-events --json > events.ndjson
ddb events --provider ./worker-events --on health.timeout \
    --capture ./worker-state --max-age-ms 1000 --limit 1 --json
```

The first command preserves all events. The second takes one [snapshot](observation-providers.md) on a matching warning. Exact `--on`, `--context` and `--target` filters combine with AND. The limit counts matches. A finite producer may end with zero matches.

## Write a provider

DDB starts the configured executable directly, sends `{"version":1,"operation":"events"}` followed by a newline and closes stdin. Emit UTF-8 JSON records on stdout, one per line. Flush each record. Use trusted executables and publish only data suitable for the operator to retain. Here is a complete provider for the first command. Save as `worker-events` and run `chmod +x worker-events`.

```python
#!/usr/bin/env python3
import json, sys, time, uuid

if json.loads(sys.stdin.readline()) != {"version": 1, "operation": "events"}:
    sys.exit(2)
print(json.dumps({
    "version": 1, "provider": "example.workers", "epoch": uuid.uuid4().hex,
    "seq": 1, "kind": "health.timeout", "target": "instance-a",
    "context": "check-7", "occurred_ms": time.time_ns() // 1_000_000,
    "values": {"pending": 1}
}), flush=True)
```

Keep one dotted provider name and one unique epoch per stream. Scope each context to that pair. Use a distinct context per attempt, even for retries sharing a trace. The target must match the immutable ID from the snapshot provider. The eight fields through `context` are required. The following fields are optional.

| Field | Meaning |
| --- | --- |
| `occurred_ms` | Source Unix time in milliseconds. A freshness limit requires synchronized clocks. |
| `values` | Detached JSON object measured at the event. |
| `key` | Optional unique fact ID for deduplication across sequence numbers within this stream. |
| `trace` | Correlation label shared by related attempts. |
| `binding` | Exact debugger stop with four strings `server`, `session`, `thread`, `stop`. |
| `links` | Up to 32 objects with `kind`, destination context `to`, `evidence` of `observed` or `inferred` and optional `expires_ms` Unix time. |

## Delivery and failure

- Start `seq` at 1 and increase by one. DDB suppresses duplicate or lower sequence numbers and repeated keys before applying rules. Sequence gaps appear on stderr and on the next matching record as `gap`. Missing events cannot be recovered by resending lower numbers. Restarting the command resets deduplication.
- Every JSON output line carries `event`, `received_ms`, `gap` and, when requested, `capture`. The capture records start and finish times. Only a successful `captured` result contains a target. Check `missing`, `provider_mismatch`, `failed` and `stale` explicitly. Missing or future timestamps fail a freshness check. Filtering runs locally and cannot restrict what a provider reads.
- Gaps, unsuccessful captures, malformed input and producer failures produce a nonzero exit. Earlier complete lines remain usable. DDB accepts up to 64 KiB per newline-terminated frame, 512 bytes per identifier and 16,384 distinct keys. Pipe backpressure bounds the queue while DDB reads a snapshot. The default deadline is ten seconds per accepted event and per snapshot. Change it with `--timeout-ms`.
- On interruption or when the limit is reached DDB cancels the producer process group. Providers must handle disconnection and keep helpers in that group. The first version has no durable cursor or control channel.
