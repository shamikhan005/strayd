use std::hash::{DefaultHasher, Hash, Hasher};

use serde::{Deserialize, Serialize};
use serde_json::Value;

const WORKING_MS: i64 = 15_000;
const WAIT_MS: i64 = 10_000;
const IDLE_MS: i64 = 60_000;
pub const ACTIVE_MS: i64 = 600_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Working,
    Waiting,
    Looping,
    Idle,
}

impl Status {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Working => "working",
            Self::Waiting => "waiting",
            Self::Looping => "looping",
            Self::Idle => "idle",
        }
    }
}

#[derive(Hash)]
pub enum Signal {
    Start,
    Complete,
    Call { id: Option<String>, signature: u64 },
    Result { id: Option<String>, failed: bool },
    Waiting,
    PlannerResponse,
}

impl Signal {
    pub fn call(id: Option<String>, name: &str, input: &Value) -> Self {
        // Keep a fingerprint rather than storing raw tool arguments in the runtime table.
        let mut hash = DefaultHasher::new();
        name.hash(&mut hash);
        input.hash(&mut hash);
        Self::Call {
            id,
            signature: hash.finish(),
        }
    }
}

#[derive(Default, Serialize, Deserialize)]
pub struct Runtime {
    last_ms: i64,
    completed: bool,
    #[serde(default)]
    waiting: bool,
    pending: Vec<Pending>,
    signature: Option<u64>,
    repeats: u32,
    failed_repeat: bool,
}

#[derive(Serialize, Deserialize)]
struct Pending {
    id: Option<String>,
    since_ms: i64,
    signature: u64,
}

impl Runtime {
    pub fn apply(&mut self, at: i64, signals: &[Signal]) {
        // SQLite already rejects out-of-order logged timestamps. A live row with
        // no timestamp uses receipt time, which may be newer than the next call.
        if at.saturating_sub(self.last_ms) > ACTIVE_MS {
            *self = Self::default();
        }
        self.last_ms = at;
        for signal in signals {
            self.waiting = matches!(signal, Signal::Waiting);
            match signal {
                Signal::Waiting => self.completed = false,
                Signal::PlannerResponse => {
                    // Each planner snapshot lists the current calls, including
                    // tools that never produced a separate result record.
                    self.completed = false;
                    self.pending.clear();
                }
                Signal::Start | Signal::Complete => {
                    *self = Self {
                        last_ms: at,
                        completed: matches!(signal, Signal::Complete),
                        ..Self::default()
                    };
                }
                Signal::Call { id, signature } => {
                    self.completed = false;
                    if id.is_some() && self.pending.iter().any(|p| p.id == *id) {
                        continue;
                    }
                    if self.signature == Some(*signature) {
                        self.repeats = self.repeats.saturating_add(1);
                    } else {
                        self.signature = Some(*signature);
                        self.repeats = 1;
                        self.failed_repeat = false;
                    }
                    self.pending.push(Pending {
                        id: id.clone(),
                        since_ms: at,
                        signature: *signature,
                    });
                }
                Signal::Result { id, failed } => {
                    let matched = self.pending.iter().position(|p| p.id == *id).or_else(|| {
                        (self.pending.len() == 1 && (id.is_none() || self.pending[0].id.is_none()))
                            .then_some(0)
                    });
                    if let Some(index) = matched {
                        let call = self.pending.remove(index);
                        if self.signature == Some(call.signature) && *failed {
                            self.failed_repeat = true;
                        }
                    }
                    if !failed {
                        self.signature = None;
                        self.repeats = 0;
                        self.failed_repeat = false;
                    }
                }
            }
        }
    }

    pub fn classify(&self, now: i64, errors: u32, previous: &str) -> Status {
        let age = now.saturating_sub(self.last_ms);
        if self.completed || age > ACTIVE_MS {
            return Status::Idle;
        }
        if age <= IDLE_MS && (errors >= 3 || (self.repeats >= 3 && self.failed_repeat)) {
            return Status::Looping;
        }
        if self.waiting
            || self
                .pending
                .iter()
                .any(|p| now.saturating_sub(p.since_ms) >= WAIT_MS)
        {
            return Status::Waiting;
        }
        // Preserve working during the quiet period between the two activity thresholds.
        if age <= WORKING_MS || (age <= IDLE_MS && previous == "working") {
            Status::Working
        } else {
            Status::Idle
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use Status::*;

    fn call(id: &str) -> Signal {
        Signal::call(Some(id.into()), "shell", &Value::from("test"))
    }

    fn result(id: &str, failed: bool) -> Signal {
        Signal::Result {
            id: Some(id.into()),
            failed,
        }
    }

    #[test]
    fn pending_requires_elapsed_time_and_matching_result() {
        let mut state = Runtime::default();
        state.apply(0, &[call("a")]);
        assert_eq!(state.classify(9_999, 0, "idle"), Working);
        state.apply(9_999, &[result("other", false)]);
        assert_eq!(state.classify(10_000, 0, "working"), Waiting);
        assert_eq!(state.classify(70_000, 0, "waiting"), Waiting);
        assert_eq!(state.classify(610_000, 0, "waiting"), Idle);
        state.apply(11_000, &[result("a", false)]);
        assert_eq!(state.classify(11_000, 0, "waiting"), Working);
        assert_eq!(state.classify(71_000, 0, "working"), Working);
        assert_eq!(state.classify(71_001, 0, "working"), Idle);
    }

    #[test]
    fn errors_retries_success_and_completion() {
        let mut state = Runtime::default();
        state.apply(0, &[Signal::Start]);
        assert_eq!(state.classify(0, 2, "working"), Working);
        assert_eq!(state.classify(0, 3, "working"), Looping);
        state.apply(1, &[result("a", false)]);
        assert_eq!(state.classify(1, 0, "looping"), Working);
        state.apply(
            2,
            &[
                call("b"),
                result("b", true),
                call("c"),
                result("c", true),
                call("d"),
            ],
        );
        assert_eq!(state.classify(2, 2, "working"), Looping);
        state.apply(3, &[result("d", false)]);
        assert_eq!(state.classify(3, 0, "looping"), Working);
        state.apply(4, &[Signal::Complete]);
        assert_eq!(state.classify(4, 3, "looping"), Idle);
    }
}
