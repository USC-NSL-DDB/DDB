//! A wait cycle needs simultaneous, unambiguous ownership observations.
//! Ordinary navigation links and past RPC cycles cannot establish one.
use super::{graph::Context, model::Evidence};
use std::collections::{BTreeMap, BTreeSet};

struct Dependency<'a> {
    destination: &'a str,
    waiting: bool,
    observed: u64,
}

pub(super) fn cycles<'a>(contexts: &[Context<'a>], now: u128) -> Vec<Vec<&'a str>> {
    let mut edges = BTreeMap::new();
    for node in contexts {
        let Some(event) = node.events.last() else {
            continue;
        };
        let Some(observed) = event.occurred_ms else {
            continue;
        };
        let mut candidates = event
            .links
            .iter()
            .filter(|edge| matches!(edge.kind.as_str(), "waits_for" | "owned_by"));
        let Some(edge) = candidates.next() else {
            continue;
        };
        if candidates.next().is_some()
            || edge.evidence != Evidence::Observed
            || u128::from(observed) > now
            || edge
                .expires_ms
                .is_none_or(|expiry| u128::from(expiry) <= now)
        {
            continue;
        }
        edges.insert(
            node.id,
            Dependency {
                destination: edge.to.as_str(),
                waiting: edge.kind == "waits_for",
                observed,
            },
        );
    }
    // At most one dependency leaves each node. Every path either ends,
    // meets a prior path or repeats a node in this path.
    let mut done = BTreeSet::new();
    let mut cycles = vec![];
    for &start in edges.keys() {
        let mut positions = BTreeMap::new();
        let mut path = vec![];
        let mut current = start;
        while let Some(edge) = edges.get(current) {
            if let Some(&index) = positions.get(current) {
                cycles.push(path[index..].to_vec());
                break;
            }
            if !done.insert(current) {
                break;
            }
            positions.insert(current, path.len());
            path.push(current);
            let Some(next) = edges.get(edge.destination) else {
                break;
            };
            if next.waiting == edge.waiting || next.observed != edge.observed {
                break;
            }
            current = edge.destination;
        }
    }
    cycles
}
