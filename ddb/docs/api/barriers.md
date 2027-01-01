# Hold and release application tasks

Use backend coordination when a connector can park a particular task at a known point **before** an effect. The coordinator owns the schedule. A provider inside each worker owns task suspension and the values it exposes. The application decides whether the effect commits.

Use [events and follow](events.md) for historical navigation. Observations, thread IDs, trace IDs and [native peer pauses](stop-policies.md) alone cannot grant execution control.

## Order two deliveries

Run a task provider in each worker and give the coordinator a trusted loopback endpoint for each one. On Kubernetes, forward each Pod separately. Use a fresh shared secret in the providers and in the coordinator's private token file. Plaintext endpoints belong on isolated development workloads.

The Python client starts a managed local `ddb serve` when given endpoints. In this example `submit` starts a delivery asynchronously and propagates the context and barrier ID to that worker. Its future resolves after the application has checked the committed result.

```python
import os
from uuid import uuid4
from ddb_api.barrier import Coordinator

def schedule(endpoints, submit):
    with Coordinator(endpoints, os.environ["DDB_BARRIER_TOKEN"]) as owner:
        a, b = (peer["target"] for peer in owner.targets)
        attempts = {a: uuid4().hex, b: uuid4().hex}
        bid = owner.arm("order.checked", attempts, timeout_ms=15000)
        jobs = {target: submit(target, context, bid) for target, context in attempts.items()}
        stops = owner.wait(barrier=bid)
        print(stops[a]["values"], stops[b]["values"])
        owner.release(stops[a])
        first = jobs[a].result(timeout=3)
        assert owner.status()["stops"] == [stops[b]]
        owner.release(stops[b])
        return first, jobs[b].result(timeout=3)
```

Put the checkpoint between reading the prior effect and attempting the write. Keep shared locks out of the waiting region. Compare the final ledger after two workers both report zero. A separate check and insert can produce two effects. Enforcing uniqueness in the same transaction should produce one. Read back the first commit **before** releasing B. A release acknowledgment alone only grants permission to continue.

A synchronous RPC connector can use a single participant. Allocate a fresh context for each dispatch, arm the selected receiver before sending and check the receiver's incarnation and actual handler binding. Refuse live stepping when the transport cannot enforce that match. Keep RPC deadlines running.

## Guarantees and limits

- Each authenticated connection pins a single target incarnation. Labels are for display. Reconnecting, a replacement Pod or a retry requires fresh eligibility. DDB never transfers a stop to a replacement.
- One owner can arm one barrier with one context per participating target. All participants must advertise task scope and the selected hook. A provider must support independent progress, for example a failpoint on a dedicated worker thread or a scheduler that parks just that task. Process-wide stops and two contexts on one target are rejected.
- Arm waits for all rules to be installed. Only observed, distinct held tasks count toward quorum, which defaults to all. At quorum the barrier becomes ready. Earlier releases still count, and remaining eligible tasks can arrive later. Use status to see them and cancel any remaining rules when done.
- Release checks the owning socket, barrier, target, context and stop. Before each grant, DDB asks **every unreleased participant** to confirm its current stop or absence of a stop. This catches prior withdrawals even if DDB itself was suspended. A participant can still withdraw after answering. There is no distributed transaction across tasks.
- Revocation aborts remaining protected actions. Already granted work can finish. If a release acknowledgment is lost, status names the `unconfirmed` target. Inspect application state before deciding whether to retry. Never assume rollback.
- A local `wait(timeout_ms=...)` timeout leaves the barrier active. An owner cancellation, application override, lost participant or barrier deadline retires the outstanding rules. Use `owner.cancel(bid)` to avoid cancelling a newer barrier. The provider must also abort on lost owner or local expiry, including while DDB is unavailable.
- A [native group stop](stop-policies.md) can suspend the provider thread. It cannot add an arrival, and a task release cannot resume a native stop. If confirmation times out, DDB abandons the schedule. Resolve the native stop separately and start a new schedule.

## Local owner protocol

Enable this optional automation grant on an existing `ddb serve` backend. Create an operator-owned directory with mode 0700. Keep a random participant secret (32–4096 UTF-8 bytes) in a file with mode 0600. Choose a new socket path for each backend start.

```yaml
Conf:
  auto_shutdown: false
  coordination:
    socket: /run/user/1000/ddb/owner
    token_file: /run/user/1000/ddb/secret
    endpoints: ["127.0.0.1:9001", "127.0.0.1:9002"]
```

Use `with Coordinator.connect("/run/user/1000/ddb/owner") as owner:` for that backend. The Unix socket accepts one owner with the directory owner's UID. The owner cannot choose other endpoints. The authority extends to processes running as that user, including explicitly trusted plugins. Run only trusted code under the account. This protocol is local and independent of HTTP bearer scopes.

Use 1–32 loopback sockets. Each command and provider frame is a UTF-8 JSON object of at most 64 KiB including the newline. Use one request at a time. Read the initial `{"ok":true,"targets":[...]}` before writing commands. Close the socket to relinquish ownership.

```json
{"op":"arm","hook":"checked","members":[{"target":"p1","context":"c1"},{"target":"p2","context":"c2"}],"quorum":2,"timeout_ms":15000}
{"op":"wait","barrier":"B","wait_ms":100}
{"op":"status"}
{"op":"release","barrier":"B","target":"p1","context":"c1","stop":"S"}
{"op":"cancel","barrier":"B"}
```

Use the returned IDs in place of `B` and `S`. Successful replies include `ok`, `state` and `stops`. After arm they also include `barrier`, `hook`, `quorum`, `released`, `unconfirmed` and `reason`. Each stop has `barrier`, `target`, `context`, `stop` and detached `values`. Check for `{"ok":false,"error":"..."}` before reading state.

States are `idle`, `armed`, `ready`, `completed`, `cancelled`, `expired` and `failed`. Arm replaces a terminal barrier. Wait polls for 0–100 ms per command, default 100. The SDK repeats polls until readiness, termination or its local timeout. The barrier deadline is 1–120000 ms from arm. Handshake, arm and release each have a three-second I/O budget. Cancellation allows 500 ms for acknowledgments and drops unresponsive connections.

## Implement a checkpoint provider

Accept one authenticated owner. Pin a fresh incarnation ID on startup. Use nonempty printable UTF-8 IDs of at most 512 bytes and advertise 1–64 distinct hook names. Verify the token before returning any data. Use detached JSON objects for inspection and exclude secrets.

| Direction | Example frame |
| --- | --- |
| DDB → provider | `{"type":"hello","version":1,"token":"..."}` |
| Provider → DDB | `{"type":"ready","version":1,"scope":"task","target":"p1","label":"worker","hooks":["checked"]}` |
| DDB → provider | `{"type":"arm","barrier":"B","hook":"checked","context":"c1","ttl_ms":14999}` |
| Provider → DDB | `{"type":"armed","barrier":"B"}` |
| Provider → DDB | `{"type":"arrived","barrier":"B","context":"c1","stop":"S","values":{"seen":0}}` |
| DDB → provider | `{"type":"check","barrier":"B","nonce":"N"}` |
| Provider → DDB | `{"type":"checked","barrier":"B","nonce":"N","stop":"S"}` |
| DDB → provider | `{"type":"release","barrier":"B","stop":"S"}` |
| Provider → DDB | `{"type":"released","barrier":"B","stop":"S"}` |
| DDB → provider | `{"type":"cancel","barrier":"B"}` |
| Provider → DDB | `{"type":"cancelled","barrier":"B"}` |

Install each rule once. Match the exact hook, context and barrier on dispatch. Atomically claim the rule for one task, park it, then report a fresh stop ID. Return `stop:null` on check if still armed without an arrival. Preserve frame order. Reject stale or duplicate dispatches that explicitly request control. Validate ownership, stop and local deadline again on release. Revoke only the named rule on cancellation.

Send `{"type":"withdrawn","barrier":"B","reason":"override"}` on local override or use reason `expired` at the monotonic deadline. Reject invalid instructions with `{"type":"rejected","barrier":"B","reason":"stale"}`. Abort protected work on disconnect, cancellation or expiry. No fallback may run a protected action merely because its rule disappeared.

Run `cargo test -p ddb --test barrier` from the Rust workspace with Python 3.11+ to exercise the owner and [scripted peers](../../sdk/python/tests/barrier_smoke.py).
