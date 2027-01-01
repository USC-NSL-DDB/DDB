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

## Coordinate application tasks

Use `from ddb_api.barrier import Coordinator` to connect to a backend with
`Coordinator.connect(path)` or start a managed `ddb serve` with `Coordinator(endpoints, token)`. A task provider in each worker exposes checkpoints. The owner
can arm a fixed set of attempts, wait for quorum, inspect and release individual
stops, or cancel outstanding work. See the
[barrier protocol and Python example](https://github.com/USC-NSL-DDB/DDB/blob/refactor/backend-coordination/ddb/docs/api/barriers.md).
