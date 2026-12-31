# Distributed debugging

DDB relates debugger sessions to the work performed by distributed applications.

## Language

**Target instance**

One incarnation of an application process. A replacement has a different identity even when its name is reused.

**Execution context**

A unit of work that can move between threads or targets. Each retry is a separate execution context.

**Attempt**

One dispatch of a call. Sibling attempts and retries can share a trace.

**Binding**

Evidence connecting an execution context to a thread at a particular debugger stop.

**Relationship**

A directed link between two execution contexts with a stated source of evidence and optional expiry.

**Producer epoch**

One lifetime of an event source's sequence and context identifiers.

**Capture**

A detached record of an observation and the exact target instance it describes.
