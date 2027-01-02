"""Publish detached logical execution units from a protocol 2 provider."""

from __future__ import annotations

import json
from typing import Iterable

from ddb_plugin import Document, Provider


def snapshot(
    *,
    sample: str,
    units: Iterable[Document],
    links: Iterable[Document] = (),
    gaps: Iterable[str] = (),
    stop_scope: str = "none",
) -> Document:
    """Make a bounded full replacement. Omit unapproved frames and variables."""
    if stop_scope not in ("none", "process"):
        raise ValueError("expected none or process stop scope")
    if not isinstance(sample, str) or not sample.strip():
        raise ValueError("missing sample ID")
    value = {
        "sample": sample,
        "units": list(units),
        "links": list(links),
        "gaps": list(gaps),
        "stop_scope": stop_scope,
    }
    ids = set()
    stops = set()
    for unit in value["units"]:
        for key in ("id", "incarnation", "target", "kind", "name", "state"):
            if not isinstance(unit.get(key), str) or not unit[key].strip():
                raise ValueError(f"missing unit {key}")
        if "binding" in unit:
            binding = unit["binding"]
            keys = ("server", "session", "thread", "stop")
            if (stop_scope != "process" or not isinstance(binding, dict)
                    or set(binding) != set(keys)
                    or not all(isinstance(v, str) and v.strip() for v in binding.values())):
                raise ValueError("expected a complete process stop binding")
            key = tuple(binding[k] for k in keys)
            if key in stops:
                raise ValueError("ambiguous runtime stop")
            stops.add(key)
        if unit["id"] in ids:
            raise ValueError("duplicate unit ID")
        ids.add(unit["id"])
    for link in value["links"]:
        if link.get("from") not in ids or link.get("to") not in ids:
            raise ValueError("unknown link endpoint")
    # Return a detached copy. The host validates the complete wire contract.
    data = json.dumps(value, allow_nan=False, separators=(",", ":"))
    if len(data) > 48 * 1024:
        raise ValueError("runtime snapshot exceeds 48 KiB")
    return json.loads(data)


def runtime_provider(provider_id: str, title: str, description: str) -> Provider:
    """Register one runtime provider. Pass it to serve with protocol=2."""
    return Provider(
        provider_id,
        title,
        description,
        {"type": "object", "x-ddb-runtime": 1},
        snapshot(sample="startup", units=[], gaps=["waiting for first sample"]),
    )
