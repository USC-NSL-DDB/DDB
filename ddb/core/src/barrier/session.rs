//! Serialize owner commands with asynchronous task arrivals. Only one
//! barrier per owner can be active. A fresh arm replaces terminal state.
use std::{collections::BTreeSet, time::Duration};

use anyhow::{bail, ensure, Context, Result};
use serde_json::{json, Value};
use tokio::time::{timeout_at, Instant};

use super::{
    state::{Barrier, Command, Notice, State},
    wire::{Delivery, Peers, IO_TIMEOUT},
};

pub(super) struct Session {
    pub peers: Peers,
    current: Option<Barrier>,
}

impl Session {
    pub fn new(peers: Peers) -> Self {
        Self {
            peers,
            current: None,
        }
    }

    fn active(&self) -> bool {
        self.current.as_ref().is_some_and(Barrier::active)
    }

    /// The owner sees a snapshot after every command. Wait is a bounded
    /// long poll, so another thread can cancel on the same command socket.
    pub async fn execute(&mut self, command: Command) -> Result<Value> {
        self.expire().await;
        match command {
            Command::Status => {}
            Command::Arm {
                hook,
                members,
                quorum,
                timeout_ms,
            } => {
                ensure!(!self.active(), "a barrier is already active");
                let barrier = Barrier::new(hook, members, quorum, timeout_ms)?;
                for (target, _) in barrier.participants() {
                    let peer = self
                        .peers
                        .targets
                        .get(target)
                        .context("unknown target incarnation")?;
                    ensure!(
                        peer.hooks.contains(&barrier.hook),
                        "unsupported checkpoint on {target}"
                    );
                }
                self.current = Some(barrier);
                if let Err(err) = self.arm().await {
                    self.fail(err.to_string()).await;
                    return Err(err);
                }
            }
            Command::Wait { barrier, wait_ms } => {
                let wait_ms = wait_ms.unwrap_or(100);
                ensure!(wait_ms <= 100, "wait exceeds 100 ms");
                let current = self.owned(&barrier)?;
                if current.state == State::Armed {
                    let end = current
                        .deadline
                        .min(Instant::now() + Duration::from_millis(wait_ms));
                    self.poll_until(end, |b| b.state == State::Armed).await;
                }
            }
            Command::Release {
                barrier,
                target,
                context,
                stop,
            } => {
                let b = self.owned(&barrier)?;
                let nonce = b.begin_check(&target, &context, &stop)?;
                let end = b.deadline.min(Instant::now() + IO_TIMEOUT);
                if let Err(err) = self.check(&nonce, &target, &stop, end).await {
                    self.fail(err.to_string()).await;
                    return Err(err);
                }
                if let Err(err) = self.release(&target, &barrier, &stop, end).await {
                    self.fail(format!("release outcome unknown: {err}")).await;
                    return Err(err.context("release outcome unknown"));
                }
            }
            Command::Cancel { barrier } => {
                let current = self.owned(&barrier)?;
                if current.active() {
                    current.end(State::Cancelled, "owner cancelled");
                    self.disarm().await;
                }
            }
        }
        self.expire().await;
        Ok(self
            .current
            .as_ref()
            .map_or_else(|| json!({"state":"idle","stops":[]}), Barrier::status))
    }

    fn owned(&mut self, id: &str) -> Result<&mut Barrier> {
        let barrier = self.current.as_mut().context("no barrier")?;
        ensure!(barrier.id == id, "stale barrier");
        Ok(barrier)
    }

    async fn arm(&mut self) -> Result<()> {
        let b = self.current.as_ref().unwrap();
        let end = b.deadline.min(Instant::now() + IO_TIMEOUT);
        for (target, context) in b.participants() {
            let ttl = b
                .deadline
                .saturating_duration_since(Instant::now())
                .as_millis();
            ensure!(ttl > 0, "arm deadline exceeded");
            let request =
                json!({"type":"arm","barrier":b.id,"hook":b.hook,"context":context,"ttl_ms":ttl});
            self.peers.send(target, request, end).await?;
        }
        self.poll_until(end, |b| b.state == State::Arming).await;
        let b = self.current.as_ref().unwrap();
        if !matches!(b.state, State::Armed | State::Ready) {
            bail!("participants did not arm: {:?}", b.state);
        }
        Ok(())
    }

    async fn check(&mut self, nonce: &str, target: &str, stop: &str, end: Instant) -> Result<()> {
        let b = self.current.as_ref().unwrap();
        for (id, _) in b.participants() {
            if b.includes(id) {
                let request = json!({"type":"check","barrier":b.id,"nonce":nonce});
                self.peers.send(id, request, end).await?;
            }
        }
        self.poll_until(end, Barrier::checking).await;
        ensure!(Instant::now() < end, "participant confirmation timed out");
        self.current.as_mut().unwrap().authorize(target, stop)
    }

    async fn release(
        &mut self,
        target: &str,
        barrier: &str,
        stop: &str,
        end: Instant,
    ) -> Result<()> {
        let request = json!({"type":"release","barrier":barrier,"stop":stop});
        self.peers.send(target, request, end).await?;
        self.poll_until(end, Barrier::releasing).await;
        ensure!(
            !self.current.as_ref().unwrap().releasing(),
            "release not confirmed"
        );
        Ok(())
    }

    async fn poll_until(&mut self, end: Instant, pending: impl Fn(&Barrier) -> bool) {
        while self
            .current
            .as_ref()
            .is_some_and(|b| b.active() && pending(b))
        {
            if Instant::now() >= end {
                break;
            }
            match timeout_at(end, self.peers.inbox.recv()).await {
                Ok(Some(delivery)) => self.receive(delivery).await,
                _ => break,
            }
        }
        self.expire().await;
    }

    pub async fn receive(&mut self, (id, result): Delivery) {
        if result.is_err() {
            self.peers.remove(&id);
        }
        let Some(b) = &mut self.current else { return };
        if !b.active() || !b.includes(&id) {
            return;
        }
        match result {
            Ok(msg) if msg.barrier == b.id => {
                if let Err(err) = b.receive(&id, msg.notice) {
                    b.end(State::Failed, err.to_string());
                }
            }
            // A late cancellation acknowledgment belongs to its previous barrier.
            Ok(_) => return,
            Err(_) => b.end(State::Failed, format!("lost participant {id}")),
        }
        if !b.active() && b.state != State::Completed {
            self.disarm().await;
        }
    }

    pub fn deadline(&self) -> Option<Instant> {
        self.current
            .as_ref()
            .filter(|b| b.active())
            .map(|b| b.deadline)
    }

    pub async fn expire(&mut self) {
        if self.deadline().is_some_and(|t| t <= Instant::now()) {
            self.current.as_mut().unwrap().expire();
            self.disarm().await;
        }
    }

    async fn fail(&mut self, reason: String) {
        if self.active() {
            self.current.as_mut().unwrap().end(State::Failed, reason);
            self.disarm().await;
        }
    }

    async fn disarm(&mut self) {
        let b = self.current.as_ref().unwrap();
        // Wait for revocation before reusing any participant. A stopped
        // process may be unable to acknowledge, so bound the entire sweep.
        let end = Instant::now() + Duration::from_millis(500);
        let mut pending = BTreeSet::new();
        for (target, _) in b.participants() {
            if b.includes(target) {
                let cancel = json!({"type":"cancel","barrier":b.id});
                if self.peers.send(target, cancel, end).await.is_ok() {
                    pending.insert(target.to_owned());
                }
            }
        }
        while !pending.is_empty() && Instant::now() < end {
            let Ok(Some((id, result))) = timeout_at(end, self.peers.inbox.recv()).await else {
                break;
            };
            match result {
                Ok(msg) if msg.barrier == b.id && matches!(msg.notice, Notice::Cancelled) => {}
                Err(_) => self.peers.remove(&id),
                _ => continue,
            }
            pending.remove(&id);
        }
        for target in pending {
            self.peers.remove(&target);
        }
    }
}
