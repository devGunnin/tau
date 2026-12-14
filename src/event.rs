use serde::{Deserialize, Serialize};

/// Token counts of one run. The four fields are disjoint, so their sum is the total.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tokens {
    /// Input tokens that were neither read from nor written to the prompt cache.
    pub input: u64,
    /// Output tokens, reasoning included.
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
}

impl Tokens {
    pub fn total(&self) -> u64 {
        self.input + self.output + self.cache_read + self.cache_write
    }

    pub(crate) fn revise_message(self, previous: Self, current: Self) -> Self {
        // A result can correct the total below an earlier message estimate. Apply only the change.
        let revise = |total: u64, before: u64, after: u64| {
            if after >= before {
                total.saturating_add(after - before)
            } else {
                total.saturating_sub(before - after)
            }
        };
        Self {
            input: revise(self.input, previous.input, current.input),
            output: revise(self.output, previous.output, current.output),
            cache_read: revise(self.cache_read, previous.cache_read, current.cache_read),
            cache_write: revise(self.cache_write, previous.cache_write, current.cache_write),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Ok,
    Failed,
    TimedOut,
    Cancelled,
    Blocked,
}

/// The last event of every run.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Done {
    pub status: Status,
    /// Completed turn reports in order, or the last streamed message if no report arrived.
    pub final_text: String,
    pub tokens: Tokens,
    /// The latest cost reported by the CLI, if available.
    pub cost_usd: Option<f64>,
    pub seconds: f64,
    /// Pass to `RunSpec::resume` to continue this conversation.
    pub session: Option<String>,
    /// Why the run did not end `ok`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Something the caller should know about an otherwise valid result.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
}

/// What a run reports while it works. Serialises to the JSON lines `pneuma run` prints.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Event {
    Session {
        id: String,
    },
    /// A complete message from the agent.
    Text {
        text: String,
    },
    /// The agent started a tool call.
    Tool {
        name: String,
        summary: String,
    },
    /// Running totals of this run so far; the last one equals `Done::tokens`.
    Usage {
        #[serde(flatten)]
        tokens: Tokens,
        cost_usd: Option<f64>,
    },
    Done(Done),
}
