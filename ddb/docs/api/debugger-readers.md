# Read framework values at a native stop

A provider may need to interpret a runtime's structure layout. Package a small
Python file with the integration. The operator installs it separately from the
provider executable because it runs with full debugger privileges. Use only
reviewed code. A digest verifies bytes and provides no sandbox.

For example, a GDB reader can extract the high bits of an order number.

```python
def read(frame, path):
    return int(frame.read_var(path)) >> 16
```

Use `ddb plugin install FILE --sha256 DIGEST --dir ABSOLUTE_DIRECTORY` for
each artifact. Use the reported paths and matching SHA-256 digests below.

```yaml
Conf:
  Debugger:
    backend: gdb
    gdb:
      readers:
        orders.shard:
          path: /opt/debuggers/READER_DIGEST
          sha256: READER_DIGEST
          minimum_major: 15
  plugins:
    - id: example.orders
      protocol: 2
      path: /opt/plugins/PROVIDER_DIGEST
      sha256: PROVIDER_DIGEST
      services: [read_fields]
      field_sets:
        order:
          reader: orders.shard
          function: handle
          fields: {shard: [id]}
```

Declare `read_fields` on the provider action. Call
`invocation.read_fields("order")["values"]["shard"]` from the handler.
Clients discover the action and its schemas through GetCapabilities and
invoke it with a thread and current execution version. The host controls
the target, function, reader and fields. Values are decimal strings to
preserve 64-bit integers. No console grant is needed. The usual callback
limits, stop checks and explicit grants for read-only actions still apply.

The native adapter sends the verified source (up to 32 KiB) during each
debugger's startup before launching or attaching. Use a self-contained module.
The reader receives a top-frame object and one dotted path at a time. It must
return an integer without resuming the process or calling inferior code.
Use `lldb.readers` for LLDB and implement the same function with an SBFrame.
A missing reader, version mismatch or unexpected function fails the operation.
The GDB default with no reader remains literal structure traversal.

Run the complete example from the Rust workspace with GDB and LLDB installed.

```sh
cargo build -p ddb
DDB="$PWD/target/debug/ddb" PYTHONPATH=sdk/python/src python3 core/tests/debugger_readers.py
```
