//! One reader routes replies by epoch and call. Only an invocation's
//! future borrows debugger services. Dropping it revokes the grant.
use super::{
    wire::{self, Peer, DEADLINE},
    Service, StateSink,
};
use crate::state::RuntimeModel;
use anyhow::{ensure, Context, Result};
use ddb_api_extension::{InvocationServices, ProviderError, ProviderErrorKind};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Weak},
};
use tokio::{
    sync::{mpsc, watch, OwnedSemaphorePermit, Semaphore},
    time::{timeout, Instant},
};
use uuid::Uuid;

pub(super) const MAX_CALLS: usize = 4;
pub(super) const MAX_CALLBACKS: usize = 4;
const READ_BUDGET: usize = 96 * 1024;
const QUEUE: usize = MAX_CALLS * 3;

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum Reply {
    ListFrames {
        epoch: String,
        call: String,
        limit: u32,
    },
    ReadFields {
        epoch: String,
        call: String,
        set: String,
    },
    Result {
        epoch: String,
        call: String,
        value: Value,
    },
    Error {
        epoch: String,
        call: String,
    },
    Publish {
        epoch: String,
        provider: String,
        seq: u64,
        value: Value,
    },
}
enum Read {
    Frames(u32),
    Fields(String),
}
enum Response {
    Read(Read),
    Done(Option<Value>),
}
struct Slot {
    _permit: OwnedSemaphorePermit,
    replies: mpsc::Sender<Response>,
    remaining: usize,
    reading: bool,
    cancel_deadline: Option<Instant>,
}
enum Command {
    Start(String, Slot, Value),
    Snapshot(String, &'static str, Option<Value>),
    Cancel(String),
}
pub(super) struct Connection {
    epoch: String,
    live: bool,
    alive: watch::Receiver<bool>,
    capacity: Arc<Semaphore>,
    field_sets: BTreeMap<String, ddb_api_extension::FrameFields>,
    commands: mpsc::Sender<Command>,
}
struct Pending<'a> {
    commands: &'a mpsc::Sender<Command>,
    call: Option<String>,
}
impl Drop for Pending<'_> {
    fn drop(&mut self) {
        // A slot can queue a start, a service response and a cancellation.
        // It stays occupied until a terminal reply.
        if let Some(id) = self.call.take() {
            let _ = self.commands.try_send(Command::Cancel(id));
        }
    }
}
fn unavailable() -> ProviderError {
    ProviderError::new(ProviderErrorKind::Unavailable, "plugin unavailable or busy")
}
pub(super) struct Router {
    epoch: String,
    live: bool,
    inbox: mpsc::Receiver<Command>,
    slots: BTreeMap<String, Slot>,
    pub sinks: BTreeMap<String, StateSink>,
}

impl Connection {
    pub(super) fn channel(
        peer: &Peer,
        live: bool,
        field_sets: BTreeMap<String, ddb_api_extension::FrameFields>,
    ) -> (Arc<Self>, Router) {
        let (commands, inbox) = mpsc::channel(QUEUE);
        let connection = Arc::new(Self {
            epoch: peer.epoch.clone(),
            live,
            alive: peer.alive.subscribe(),
            field_sets,
            capacity: Arc::new(Semaphore::new(if live { MAX_CALLS } else { 1 })),
            commands,
        });
        let router = Router {
            epoch: peer.epoch.clone(),
            live,
            inbox,
            slots: BTreeMap::new(),
            sinks: BTreeMap::new(),
        };
        (connection, router)
    }

    pub(super) fn supports_cancellation(&self) -> bool {
        self.live
    }

    pub(super) fn available(&self) -> bool {
        *self.alive.borrow() && !self.commands.is_closed()
    }

    pub(super) async fn invoke(
        &self,
        provider: &str,
        action: &str,
        payload: Value,
        granted: &BTreeSet<Service>,
        services: &dyn InvocationServices,
    ) -> Result<Value, ProviderError> {
        if !self.available() {
            return Err(unavailable());
        }
        let permit = self
            .capacity
            .clone()
            .try_acquire_owned()
            .map_err(|_| unavailable())?;
        let call = Uuid::new_v4().to_string();
        let mut message = json!({"type":"invoke","epoch":self.epoch,"call":call,
            "provider":provider,"action":action,"payload":payload});
        if self.live {
            message["binding"] = if !granted.is_empty() {
                services.stop_binding().ok_or_else(unavailable)?
            } else {
                Value::Null
            };
        }
        // Re-encoding JSON can expand numbers and escaping. Check the complete
        // envelope before the shared writer sees it or a slot is registered.
        if serde_json::to_writer(&mut vec![0; wire::MAX_BYTES][..], &message).is_err() {
            return Err(ProviderError::new(
                ProviderErrorKind::InvalidRequest,
                "plugin invocation exceeds wire limit",
            ));
        }
        let (replies, mut rx) = mpsc::channel(1);
        let slot = Slot {
            _permit: permit,
            replies,
            remaining: if granted.is_empty() {
                0
            } else if self.live {
                MAX_CALLBACKS
            } else {
                1
            },
            reading: false,
            cancel_deadline: None,
        };
        self.commands
            .try_send(Command::Start(call.clone(), slot, message))
            .map_err(|_| unavailable())?;
        let mut pending = Pending {
            commands: &self.commands,
            call: Some(call.clone()),
        };
        let mut alive = self.alive.clone();
        let exchange = async {
            let mut budget = READ_BUDGET;
            let mut failed = false;
            while let Some(reply) = rx.recv().await {
                match reply {
                    Response::Read(read) => {
                        let (kind, snapshot) = match read {
                            Read::Frames(limit) if granted.contains(&Service::ListFrames) => {
                                ("frames", services.list_frames(limit).await)
                            }
                            Read::Fields(name) if granted.contains(&Service::ReadFields) => {
                                let fields = self.field_sets.get(&name).ok_or_else(unavailable)?;
                                ("fields", services.read_fields(fields).await)
                            }
                            _ => return Err(unavailable()),
                        };
                        let value = snapshot.ok().filter(|v| {
                            let size = v.to_string().len();
                            if size > 48 * 1024 || size > budget {
                                return false;
                            }
                            budget -= size;
                            true
                        });
                        failed |= value.is_none();
                        self.commands
                            .try_send(Command::Snapshot(call.clone(), kind, value))
                            .map_err(|_| unavailable())?;
                    }
                    Response::Done(value) => {
                        pending.call.take();
                        return value.filter(|_| !failed).ok_or_else(|| {
                            ProviderError::new(ProviderErrorKind::Failed, "plugin action failed")
                        });
                    }
                }
            }
            Err(unavailable())
        };
        tokio::select! {
            biased;
            _ = alive.wait_for(|running| !*running) => Err(unavailable()),
            result = timeout(DEADLINE, exchange) => result.unwrap_or_else(|_| Err(unavailable())),
        }
    }
}

impl Router {
    fn command(&mut self, command: Command) -> Result<Option<Value>> {
        Ok(Some(match command {
            Command::Start(id, slot, message) => {
                self.slots.insert(id, slot);
                message
            }
            Command::Snapshot(call, kind, value) => {
                let slot = self.slots.get_mut(&call).context("unknown callback")?;
                slot.reading = false;
                if let Some(value) = value {
                    json!({"type":kind,"epoch":self.epoch,"call":call,"value":value})
                } else {
                    slot.remaining = 0;
                    json!({"type":format!("{kind}_error"),"epoch":self.epoch,"call":call})
                }
            }
            Command::Cancel(call) => {
                let Some(slot) = self.slots.get_mut(&call) else {
                    return Ok(None);
                };
                ensure!(self.live, "v1 cancellation");
                slot.cancel_deadline = Some(Instant::now() + DEADLINE);
                json!({"type":"cancel","epoch":self.epoch,"call":call})
            }
        }))
    }

    fn receive(&mut self, reply: Reply, model: &Weak<RuntimeModel>) -> Result<()> {
        let epoch = match &reply {
            Reply::Publish { epoch, .. }
            | Reply::ListFrames { epoch, .. }
            | Reply::ReadFields { epoch, .. }
            | Reply::Error { epoch, .. }
            | Reply::Result { epoch, .. } => epoch,
        };
        ensure!(epoch == &self.epoch, "stale plugin response");
        match reply {
            Reply::Publish {
                provider,
                seq,
                value,
                ..
            } => {
                ensure!(self.live, "unexpected state update");
                let sink = self
                    .sinks
                    .get_mut(&provider)
                    .context("unregistered provider")?;
                if sink.publish(seq, value)? {
                    if let Some(model) = model.upgrade() {
                        model.extension_state_changed();
                    }
                }
            }
            Reply::ListFrames { call, limit, .. } => {
                ensure!((1..=32).contains(&limit), "invalid frame limit");
                self.read(&call, Read::Frames(limit))?;
            }
            Reply::ReadFields { call, set, .. } => self.read(&call, Read::Fields(set))?,
            Reply::Result { call, value, .. } => self.finish(call, Some(value))?,
            Reply::Error { call, .. } => self.finish(call, None)?,
        }
        Ok(())
    }

    fn read(&mut self, call: &str, request: Read) -> Result<()> {
        let slot = self.slots.get_mut(call).context("unknown callback")?;
        ensure!(
            !slot.reading && slot.remaining > 0,
            "callback outside grant"
        );
        slot.remaining -= 1;
        slot.reading = true;
        if slot.cancel_deadline.is_none() {
            // A dropped receiver has revoked the grant even if cancel is queued.
            let _ = slot.replies.try_send(Response::Read(request));
        }
        Ok(())
    }

    fn finish(&mut self, call: String, value: Option<Value>) -> Result<()> {
        let slot = self.slots.remove(&call).context("unknown call")?;
        if slot.cancel_deadline.is_none() {
            ensure!(!slot.reading, "unfinished callback");
            let replies = slot.replies;
            drop(slot._permit);
            let _ = replies.try_send(Response::Done(value));
        }
        Ok(())
    }

    async fn run(
        &mut self,
        mut replies: mpsc::Receiver<Reply>,
        out: mpsc::Sender<Value>,
        model: &Weak<RuntimeModel>,
    ) -> Result<()> {
        loop {
            let expiry = self.slots.values().filter_map(|s| s.cancel_deadline).min();
            let deadline = expiry.unwrap_or_else(|| Instant::now() + DEADLINE);
            tokio::select! {
                _ = tokio::time::sleep_until(deadline), if expiry.is_some() => anyhow::bail!("cancellation not acknowledged"),
                command = self.inbox.recv() => {
                    let Some(command) = command else { return Ok(()) };
                    if let Some(value) = self.command(command)? {
                        out.try_send(value).context("stalled plugin")?;
                    }
                }
                reply = replies.recv() => self.receive(reply.context("plugin disconnected")?, model)?,
            }
        }
    }

    pub(super) fn start(
        mut self,
        peer: Peer,
        model: Weak<RuntimeModel>,
        mut updates: Option<super::subscription::Updates>,
    ) {
        tokio::spawn(async move {
            let Peer {
                mut input,
                mut output,
                alive,
                lifetime,
                epoch,
            } = peer;
            let (tx, rx) = mpsc::channel(1);
            let (out, mut messages) = mpsc::channel(QUEUE);
            let reader = async {
                while let Ok(reply) = wire::receive(&mut output).await {
                    if tx.send(reply).await.is_err() {
                        break;
                    }
                }
            };
            let writer = async {
                loop {
                    let message = tokio::select! {
                        biased;
                        value = messages.recv() => value,
                        event = super::subscription::next(&mut updates, &epoch) => event,
                    };
                    let Some(message) = message else { break };
                    if !matches!(
                        timeout(DEADLINE, wire::send(&mut input, message)).await,
                        Ok(Ok(()))
                    ) {
                        break;
                    }
                }
            };
            let mut running = alive.subscribe();
            tokio::select! {
                _ = running.wait_for(|active| !*active) => {},
                _ = reader => {},
                _ = writer => {},
                _ = self.run(rx, out, &model) => {},
            }
            alive.send_replace(false);
            drop(lifetime);
            if let Some(model) = model.upgrade() {
                model.extension_state_changed();
            }
        });
    }
}
