//! A barrier is owned by one command pipe. Transport acknowledgments can
//! prepare participants, but only a matching application hook can arrive.
use std::collections::BTreeMap;
use std::time::Duration;

use anyhow::{bail, ensure, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use tokio::time::Instant;
use uuid::Uuid;

pub(super) fn valid_id(value: &str) -> bool {
    !value.trim().is_empty() && value.len() <= 512 && !value.chars().any(char::is_control)
}

/// Exactly one context per target. A sequence lets us reject duplicate targets.
#[derive(Deserialize, Debug)]
#[serde(deny_unknown_fields)]
pub(super) struct Participant {
    target: String,
    context: String,
}

#[derive(Deserialize, Debug)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum Command {
    Arm {
        hook: String,
        members: Vec<Participant>,
        quorum: Option<usize>,
        timeout_ms: u64,
    },
    Status,
    Wait {
        barrier: String,
        wait_ms: Option<u64>,
    },
    Release {
        barrier: String,
        target: String,
        context: String,
        stop: String,
    },
    Cancel {
        barrier: String,
    },
}

#[derive(Deserialize, Debug)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum Notice {
    Armed,
    Checked {
        nonce: String,
        stop: Option<String>,
    },
    Arrived {
        stop: String,
        context: String,
        values: Map<String, Value>,
    },
    Released {
        stop: String,
    },
    Cancelled,
    Withdrawn {
        reason: String,
    },
    Rejected {
        reason: String,
    },
}

#[derive(Deserialize)]
pub(super) struct Message {
    pub barrier: String,
    #[serde(flatten)]
    pub notice: Notice,
}

#[derive(Serialize, Debug)]
struct Stop {
    barrier: String,
    target: String,
    context: String,
    stop: String,
    values: Map<String, Value>,
}

#[derive(Debug)]
enum Phase {
    Preparing,
    Armed,
    Held(Stop),
    Releasing(String),
    Released,
}

#[derive(Debug)]
struct Member {
    context: String,
    phase: Phase,
    challenge: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum State {
    Arming,
    Armed,
    Ready,
    Completed,
    Cancelled,
    Failed,
    Expired,
}

#[derive(Debug)]
pub(super) struct Barrier {
    pub id: String,
    pub hook: String,
    members: BTreeMap<String, Member>,
    quorum: usize,
    pub deadline: Instant,
    pub state: State,
    reason: Option<String>,
}

impl Barrier {
    pub fn new(
        hook: String,
        members: Vec<Participant>,
        quorum: Option<usize>,
        timeout_ms: u64,
    ) -> Result<Self> {
        let quorum = quorum.unwrap_or(members.len());
        ensure!((1..=members.len()).contains(&quorum), "invalid quorum");
        ensure!(
            (1..=120_000).contains(&timeout_ms),
            "deadline must be 1..120000 ms"
        );
        ensure!(
            valid_id(&hook)
                && members
                    .iter()
                    .all(|p| valid_id(&p.target) && valid_id(&p.context)),
            "invalid hook, target or context"
        );
        let mut roster = BTreeMap::new();
        for p in members {
            let member = Member {
                context: p.context,
                phase: Phase::Preparing,
                challenge: None,
            };
            ensure!(
                roster.insert(p.target, member).is_none(),
                "multiple contexts on one target are unsupported"
            );
        }
        Ok(Self {
            id: Uuid::new_v4().to_string(),
            hook,
            quorum,
            deadline: Instant::now() + Duration::from_millis(timeout_ms),
            state: State::Arming,
            reason: None,
            members: roster,
        })
    }

    pub fn active(&self) -> bool {
        matches!(self.state, State::Arming | State::Armed | State::Ready)
    }
    pub fn includes(&self, id: &str) -> bool {
        self.members
            .get(id)
            .is_some_and(|m| !matches!(m.phase, Phase::Released))
    }
    pub fn participants(&self) -> impl Iterator<Item = (&str, &str)> {
        self.members
            .iter()
            .map(|(id, m)| (id.as_str(), m.context.as_str()))
    }

    pub fn end(&mut self, state: State, reason: impl Into<String>) {
        if self.active() {
            self.state = state;
            self.reason = Some(reason.into());
        }
    }
    pub fn expire(&mut self) {
        if Instant::now() >= self.deadline {
            self.end(State::Expired, "deadline exceeded");
        }
    }

    /// Revalidate every outstanding rule before admitting a release. The
    /// owner may have been paused while a provider withdrew or was replaced.
    pub fn begin_check(&mut self, target: &str, context: &str, stop: &str) -> Result<String> {
        ensure!(self.state == State::Ready, "barrier is not ready");
        let m = self.members.get(target).context("not a participant")?;
        ensure!(m.context == context, "wrong execution context");
        ensure!(
            matches!(&m.phase, Phase::Held(s) if s.stop == stop),
            "stale or unowned stop"
        );
        let nonce = Uuid::new_v4().to_string();
        for m in self.members.values_mut() {
            if !matches!(m.phase, Phase::Released) {
                m.challenge = Some(nonce.clone());
            }
        }
        Ok(nonce)
    }

    pub fn checking(&self) -> bool {
        self.members.values().any(|m| m.challenge.is_some())
    }

    pub fn authorize(&mut self, target: &str, stop: &str) -> Result<()> {
        ensure!(
            Instant::now() < self.deadline && self.state == State::Ready && !self.checking(),
            "participant confirmation failed"
        );
        let m = self.members.get_mut(target).context("not a participant")?;
        ensure!(
            matches!(&m.phase, Phase::Held(s) if s.stop == stop),
            "stop changed"
        );
        m.phase = Phase::Releasing(stop.to_owned());
        Ok(())
    }

    pub fn releasing(&self) -> bool {
        self.members
            .values()
            .any(|m| matches!(m.phase, Phase::Releasing(_)))
    }

    pub fn receive(&mut self, target: &str, notice: Notice) -> Result<()> {
        self.expire();
        if !self.active() {
            return Ok(());
        }
        let member = self
            .members
            .get_mut(target)
            .context("unexpected participant")?;
        match notice {
            Notice::Armed if matches!(member.phase, Phase::Preparing) => {
                member.phase = Phase::Armed
            }
            Notice::Checked { nonce, stop } => {
                let expected = match &member.phase {
                    Phase::Held(s) => Some(&s.stop),
                    Phase::Armed => None,
                    _ => bail!("unexpected participant confirmation"),
                };
                ensure!(
                    member.challenge.as_ref() == Some(&nonce) && stop.as_ref() == expected,
                    "participant stop changed"
                );
                member.challenge = None;
            }
            Notice::Arrived {
                stop,
                context,
                values,
            } => {
                ensure!(
                    member.context == context && valid_id(&stop),
                    "invalid arrival"
                );
                if matches!(&member.phase, Phase::Held(s) if s.stop == stop)
                    || matches!(&member.phase, Phase::Releasing(id) if *id == stop)
                {
                    return Ok(());
                }
                ensure!(
                    matches!(member.phase, Phase::Armed),
                    "arrival outside armed checkpoint"
                );
                member.phase = Phase::Held(Stop {
                    barrier: self.id.clone(),
                    target: target.into(),
                    context,
                    stop,
                    values,
                });
            }
            Notice::Released { stop } if matches!(&member.phase, Phase::Releasing(id) if *id == stop) =>
            {
                member.phase = Phase::Released;
            }
            Notice::Withdrawn { reason } => {
                let state = if reason == "expired" {
                    State::Expired
                } else {
                    State::Cancelled
                };
                self.end(state, format!("{target} withdrew: {reason}"));
                return Ok(());
            }
            Notice::Rejected { reason } => bail!("{target} rejected request: {reason}"),
            _ => bail!("unexpected checkpoint acknowledgment"),
        }
        self.refresh();
        Ok(())
    }

    fn refresh(&mut self) {
        let mut arrived = 0;
        let mut released = 0;
        for member in self.members.values() {
            match &member.phase {
                Phase::Preparing => return,
                Phase::Armed => {}
                Phase::Held(_) | Phase::Releasing(_) => arrived += 1,
                Phase::Released => {
                    arrived += 1;
                    released += 1;
                }
            }
        }
        self.state = if released == self.members.len() {
            State::Completed
        } else if arrived >= self.quorum {
            State::Ready
        } else {
            State::Armed
        };
    }

    pub fn status(&self) -> Value {
        let held = self
            .members
            .values()
            .filter_map(|m| match &m.phase {
                Phase::Held(s) if self.active() => Some(s),
                _ => None,
            })
            .collect::<Vec<_>>();
        let released = self
            .members
            .iter()
            .filter_map(|(id, m)| matches!(m.phase, Phase::Released).then_some(id))
            .collect::<Vec<_>>();
        // If a peer disappears mid-release the action may already have run.
        let unconfirmed = self
            .members
            .iter()
            .find_map(|(id, m)| matches!(m.phase, Phase::Releasing(_)).then_some(id));
        json!({"unconfirmed":unconfirmed,"barrier":self.id,"state":self.state,"hook":self.hook,"quorum":self.quorum,
               "reason":self.reason,"stops":held,"released":released})
    }
}
