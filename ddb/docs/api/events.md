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

Keep one dotted provider name and one unique epoch per stream. Scope each context to that pair. Use a distinct context per attempt, even for retries sharing a trace. The target must match the immutable ID from the snapshot provider. Include `version`, `provider`, `epoch`, `seq`, `kind`, `target` and `context` in every event. The following fields are optional.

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
- Every JSON output line carries `event`, `received_ms`, `gap`, `filtered` and, when requested, `capture`. The capture records start and finish times. Only a successful `captured` result contains a target. Check `missing`, `provider_mismatch`, `failed` and `stale` explicitly. Missing or future timestamps fail a freshness check. Filtering runs locally and cannot restrict what a provider reads.
- Gaps, unsuccessful captures, malformed input and producer failures produce a nonzero exit. Earlier complete lines remain usable. DDB accepts up to 64 KiB per newline-terminated frame, 512 bytes per identifier and 16,384 distinct keys. Pipe backpressure bounds the queue while DDB reads a snapshot. The default deadline is ten seconds per accepted event and per snapshot. Change it with `--timeout-ms`.
- On interruption or when the limit is reached DDB cancels the producer process group. Providers must handle disconnection and keep helpers in that group. The first version has no durable cursor or control channel.

## Follow an execution

```sh
ddb follow --from events.ndjson --list
ddb follow --from events.ndjson --context check-7 --json
ddb follow --from events.ndjson --context handler-3 --reverse
ddb follow --from events.ndjson --trace checkout-2
ddb follow --from events.ndjson --at SERVER SESSION THREAD STOP
ddb follow --provider ./worker-events --context check-7
```

The example above emits `check-7`. Substitute recorded identifiers for the other queries. A finite provider is read through EOF. Prefer an unfiltered journal from one provider epoch for repeated inspection. Only the original event contributes to the graph. Keep later captures in the journal for separate analysis.

Each result preserves the matched `roots`, distinct `contexts` with their ordered events and directed `links` with source sequence numbers. A trace can yield several roots. A stop query matches all four identifiers exactly and returns every matching context. The result describes recorded history, including later movements of those contexts. It grants no live execution authority.

An observed link with a recorded endpoint is `resolved`. Missing handlers, inferred links and expired evidence are visible but never followed. Use `--reverse` to find callers. `--depth` limits breadth-first traversal to 0–32 hops (default 8). Cycles do not revisit contexts. A depth cutoff sets `truncated`. Sequence jumps and filtered journals set `incomplete`. Mixed epochs, duplicate keys and non-increasing sequences fail. A query accepts up to 4,096 events and 8 MiB of event data. Journals are capped at 64 MiB and 5 MiB per line.

### Interpreting wait cycles

A lock provider can publish a synchronized checkpoint. Give all records the same `occurred_ms`, one context per task and lock, and explicit edge expiry. Record a task's `waits_for` edge to the lock and that lock's `owned_by` edge to the owner. Publish a fresh record without the edge when the wait or ownership ends.

`wait_cycles` includes only alternating cycles from the latest record for each participant at a common checkpoint with a single observed, unexpired dependency each. Incomplete or truncated traversals suppress diagnosis. A positive result describes a wait at that checkpoint. Timeouts and cancellation may still break it. An empty result does not prove progress.

## Query a running backend

Set `Conf.event_provider` to the absolute path of a trusted producer in your session YAML and run `ddb serve ./debug.yaml`. The backend starts it once, independently of session discovery and `Conf.observation_provider`. With a read token in `DDB_API_TOKEN`, query the backend's endpoint.

```sh
ddb follow --endpoint http://127.0.0.1:5000 --list
ddb follow --endpoint http://127.0.0.1:5000 --context check-7 --json
```

The CLI reads API v2 `ListExtensionStates` with extension ID `ddb.executions`. Decode `payloadJson` once to read the [execution state](../../core/src/observe/events/executions.schema.json). It contains `status` (waiting, live, ended or failed), cumulative counts of `evicted` records and missing sequence numbers (`gaps`), and an ordered `records` array. Each record contains the original `event`, `received_ms`, `gap` and `filtered`. Use the event's provider, epoch and sequence for identity. Every authorized reader can see the event values. Avoid publishing credentials or request bodies.

The backend retains up to 64 events within 128 KiB of encoded state, publishes updates at most ten times per second while streaming and marks final state at EOF or failure. A failed provider, evictions or gaps mark the query incomplete. Each query checks link expiry at read time. The idle timeout is five minutes. Restart the backend to start a new producer. Use `ddb events --json` for a longer recording. Reading this window never reruns the provider or executes a debugger command.
