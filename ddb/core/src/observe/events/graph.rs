//! Bounded, read-only history for a single producer epoch. No debugger handles.
use anyhow::{ensure, Result};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet, VecDeque};

use super::model::{Binding, Event, Evidence};

#[derive(Default)]
pub(super) struct History {
    events: Vec<Event>,
    last: u64,
    incomplete: bool,
    bytes: usize,
    keys: BTreeSet<String>,
}

pub(super) enum Root<'a> {
    Context(&'a str),
    Trace(&'a str),
    Stop(&'a Binding),
    All,
}

#[derive(Serialize)]
pub(super) struct View<'a> {
    pub provider: &'a str,
    pub epoch: &'a str,
    pub roots: BTreeSet<&'a str>,
    pub incomplete: bool,
    pub truncated: bool,
    pub contexts: Vec<Context<'a>>,
    pub links: Vec<Relationship<'a>>,
    pub wait_cycles: Vec<Vec<&'a str>>,
}

#[derive(Serialize)]
pub(super) struct Context<'a> {
    pub id: &'a str,
    pub events: Vec<&'a Event>,
}

#[derive(Serialize)]
pub(super) struct Relationship<'a> {
    pub from: &'a str,
    pub to: &'a str,
    pub kind: &'a str,
    pub evidence: Evidence,
    pub seq: u64,
    pub status: &'static str,
}

impl History {
    pub fn add(&mut self, event: Event, incomplete: bool) -> Result<()> {
        event.validate()?;
        if let Some(first) = self.events.first() {
            ensure!(
                event.provider == first.provider && event.epoch == first.epoch,
                "expected one provider epoch"
            );
        }
        ensure!(
            event.seq > self.last,
            "journal sequence is not strictly increasing"
        );
        if let Some(key) = &event.key {
            ensure!(self.keys.insert(key.clone()), "duplicate journal key");
        }
        self.incomplete |= incomplete || event.seq != self.last + 1;
        self.bytes += serde_json::to_vec(&event)?.len();
        ensure!(
            self.events.len() < 4096 && self.bytes <= 8 * 1024 * 1024,
            "history limit exceeded, narrow the event window"
        );
        self.last = event.seq;
        self.events.push(event);
        Ok(())
    }

    pub fn query(&self, root: Root<'_>, depth: u8, reverse: bool, now: u128) -> Result<View<'_>> {
        let mut by_context: BTreeMap<&str, Vec<&Event>> = BTreeMap::new();
        let mut roots = BTreeSet::new();
        for e in &self.events {
            by_context.entry(&e.context).or_default().push(e);
            if match root {
                Root::Context(id) => e.context == id,
                Root::Trace(trace) => e.trace.as_deref() == Some(trace),
                Root::Stop(binding) => e.binding.as_ref() == Some(binding),
                Root::All => true,
            } {
                roots.insert(e.context.as_str());
            }
        }
        ensure!(!roots.is_empty(), "no execution context matched");
        let first = &self.events[0];
        let mut adjacent: BTreeMap<&str, Vec<_>> = BTreeMap::new();
        for event in &self.events {
            for link in &event.links {
                let source = if reverse { &link.to } else { &event.context };
                adjacent.entry(source).or_default().push((event, link));
            }
        }

        let mut pending: VecDeque<_> = roots.iter().map(|id| (*id, 0)).collect();
        let mut visited = roots.clone();
        let mut contexts = vec![];
        let mut links = vec![];
        let mut truncated = false;
        while let Some((id, level)) = pending.pop_front() {
            contexts.push(Context {
                id,
                events: by_context.remove(id).expect("known context"),
            });
            let Some(edges) = adjacent.get(id) else {
                continue;
            };
            for (event, link) in edges {
                let next = if reverse {
                    event.context.as_str()
                } else {
                    link.to.as_str()
                };
                let status = if link.expires_ms.is_some_and(|t| u128::from(t) <= now) {
                    "expired"
                } else if !visited.contains(next) && !by_context.contains_key(next) {
                    "missing"
                } else if link.evidence == Evidence::Inferred {
                    "inferred"
                } else if !visited.contains(next) && level == depth {
                    truncated = true;
                    "depth_limit"
                } else {
                    if visited.insert(next) {
                        pending.push_back((next, level + 1));
                    }
                    "resolved"
                };
                links.push(Relationship {
                    from: &event.context,
                    to: &link.to,
                    kind: &link.kind,
                    evidence: link.evidence,
                    seq: event.seq,
                    status,
                });
            }
        }
        Ok(View {
            provider: &first.provider,
            epoch: &first.epoch,
            roots,
            incomplete: self.incomplete,
            truncated,
            wait_cycles: if self.incomplete || truncated {
                vec![]
            } else {
                super::waits::cycles(&contexts, now)
            },
            contexts,
            links,
        })
    }
}
