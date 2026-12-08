//! Per-turn limits for the agent loop.
//!
//! One turn is everything the agent does to answer one message. Without
//! limits a bad turn ran until the iteration cap: single turns used close to
//! 3M input tokens, and a step that kept failing was retried again and again.
//!
//! This module holds the plain logic so it can be tested without a model:
//! - an input-token budget and a wall-clock budget for the whole turn,
//! - a note to the agent once 80 % of either is used,
//! - a count of failed attempts in a row on one step, so the agent stops and
//!   asks the owner instead of retrying,
//! - how long an approval may wait before the turn is parked.
//!
//! The limits come from the agent's `[resources]` table (`ResourceQuota`).

use freeco_types::agent::ResourceQuota;
use freeco_types::message::ContentBlock;
use std::collections::HashMap;
use std::time::{Duration, Instant};

/// Share of a budget after which the agent is told to wrap up.
const NEAR_LIMIT_PERCENT: u64 = 80;

/// Most characters of a tool input or error quoted back to the owner.
const EVIDENCE_INPUT_BYTES: usize = 120;
const EVIDENCE_ERROR_BYTES: usize = 300;

/// The limits for one turn. A zero or `None` means no limit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnLimits {
    pub max_input_tokens: u64,
    pub max_duration: Option<Duration>,
    pub max_step_failures: u32,
    pub approval_park: Option<Duration>,
}

impl TurnLimits {
    /// Read the limits from an agent's resource quota.
    pub fn from_quota(quota: &ResourceQuota) -> Self {
        Self {
            max_input_tokens: quota.max_turn_input_tokens,
            max_duration: match quota.max_turn_minutes {
                0 => None,
                minutes => Some(Duration::from_secs(minutes.saturating_mul(60))),
            },
            max_step_failures: quota.max_step_failures,
            approval_park: match quota.approval_park_secs {
                0 => None,
                secs => Some(Duration::from_secs(secs)),
            },
        }
    }
}

/// Tracks one turn against its limits.
pub struct TurnBudget {
    limits: TurnLimits,
    started: Instant,
    near_limit_noted: bool,
    /// Failed attempts in a row, per step: what was tried and what came back.
    failures: HashMap<String, Vec<String>>,
}

impl TurnBudget {
    /// Start the clock for a new turn.
    pub fn new(limits: TurnLimits) -> Self {
        Self {
            limits,
            started: Instant::now(),
            near_limit_noted: false,
            failures: HashMap::new(),
        }
    }

    /// How long an approval may wait before the turn is parked.
    pub fn approval_park(&self) -> Option<Duration> {
        self.limits.approval_park
    }

    /// Time left before the wall-clock budget runs out.
    pub fn time_left(&self) -> Option<Duration> {
        self.limits
            .max_duration
            .map(|max| max.saturating_sub(self.started.elapsed()))
    }

    /// The reason to stop, when the turn is over a budget.
    pub fn over_limit(&self, input_tokens: u64) -> Option<String> {
        self.over_limit_at(input_tokens, self.started.elapsed())
    }

    fn over_limit_at(&self, input_tokens: u64, elapsed: Duration) -> Option<String> {
        let max_tokens = self.limits.max_input_tokens;
        if max_tokens > 0 && input_tokens >= max_tokens {
            return Some(format!(
                "it used {input_tokens} input tokens (the limit per turn is {max_tokens})"
            ));
        }
        if let Some(max) = self.limits.max_duration {
            if elapsed >= max {
                return Some(format!(
                    "it ran for {} minutes (the limit per turn is {})",
                    elapsed.as_secs() / 60,
                    max.as_secs() / 60
                ));
            }
        }
        None
    }

    /// A note for the agent the first time 80 % of a budget is used.
    pub fn near_limit_note(&mut self, input_tokens: u64) -> Option<String> {
        self.near_limit_note_at(input_tokens, self.started.elapsed())
    }

    fn near_limit_note_at(&mut self, input_tokens: u64, elapsed: Duration) -> Option<String> {
        if self.near_limit_noted {
            return None;
        }
        let max_tokens = self.limits.max_input_tokens;
        let tokens_near = max_tokens > 0
            && input_tokens.saturating_mul(100) >= max_tokens.saturating_mul(NEAR_LIMIT_PERCENT);
        let time_near = self.limits.max_duration.is_some_and(|max| {
            elapsed.as_millis() * 100 >= max.as_millis() * u128::from(NEAR_LIMIT_PERCENT)
        });
        if !tokens_near && !time_near {
            return None;
        }
        self.near_limit_noted = true;
        Some(format!(
            "[System: this turn has used {NEAR_LIMIT_PERCENT}% of its budget. Finish the step \
             you are on. If the task is not done, stop, summarise what you did and what is \
             left, and ask the owner how to go on. Do not start new work.]"
        ))
    }

    /// Count the results of one batch of tool calls. Returns the message for
    /// the owner when one step has now failed too many times in a row.
    ///
    /// `inputs` maps each tool-use id to its input, so a shell command is
    /// counted per program rather than as one big "shell_exec" step.
    pub fn record_results(
        &mut self,
        results: &[ContentBlock],
        inputs: &HashMap<String, serde_json::Value>,
    ) -> Option<String> {
        let max = self.limits.max_step_failures;
        let mut stop: Option<String> = None;
        for block in results {
            let ContentBlock::ToolResult {
                tool_use_id,
                tool_name,
                content,
                is_error,
            } = block
            else {
                continue;
            };
            let input = inputs
                .get(tool_use_id)
                .cloned()
                .unwrap_or(serde_json::Value::Null);
            let key = step_key(tool_name, &input);
            if !*is_error {
                self.failures.remove(&key);
                continue;
            }
            let input_text = input.to_string();
            let attempt = format!(
                "`{}` returned: {}",
                freeco_types::truncate_str(&input_text, EVIDENCE_INPUT_BYTES),
                freeco_types::truncate_str(content.trim(), EVIDENCE_ERROR_BYTES)
            );
            let attempts = self.failures.entry(key.clone()).or_default();
            attempts.push(attempt);
            if max > 0 && attempts.len() as u32 >= max && stop.is_none() {
                stop = Some(stop_and_ask_message(&key, attempts));
            }
        }
        stop
    }
}

/// What counts as "the same step": the tool, and for a shell command also the
/// program it runs.
pub fn step_key(tool_name: &str, input: &serde_json::Value) -> String {
    if tool_name == "shell_exec" {
        if let Some(program) = input
            .get("command")
            .and_then(|c| c.as_str())
            .and_then(|c| c.split_whitespace().next())
        {
            return format!("{tool_name} ({program})");
        }
    }
    tool_name.to_string()
}

fn stop_and_ask_message(step: &str, attempts: &[String]) -> String {
    let mut text = format!(
        "I stopped instead of trying again. The step `{step}` failed {} times in a row.\n\n\
         What I tried:\n",
        attempts.len()
    );
    for (n, attempt) in attempts.iter().enumerate() {
        text.push_str(&format!("{}. {attempt}\n", n + 1));
    }
    text.push_str(
        "\nHow do you want me to go on? I can try another way if you tell me which, \
         you can give me what is missing, or you can do this step yourself.",
    );
    text
}

/// The message that ends a turn stopped by a budget.
pub fn budget_stop_message(reason: &str, progress: &str) -> String {
    let mut text = format!("I stopped this turn because {reason}.");
    let progress = progress.trim();
    if !progress.is_empty() {
        text.push_str("\n\nWhat I had so far:\n");
        text.push_str(freeco_types::truncate_str(progress, 2000));
    }
    text.push_str("\n\nTell me if I should go on, and I will continue from here.");
    text
}

/// The message that ends a turn parked on an approval.
pub fn parked_message(tool_name: &str) -> String {
    format!(
        "I am waiting for your approval to run `{tool_name}`. The request is still open in \
         the dashboard. Approve or deny it, then send me a message and I will continue \
         from here."
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::loop_guard::{LoopGuard, LoopGuardConfig, LoopGuardVerdict};

    fn limits() -> TurnLimits {
        TurnLimits::from_quota(&ResourceQuota::default())
    }

    fn result(id: &str, tool: &str, content: &str, is_error: bool) -> ContentBlock {
        ContentBlock::ToolResult {
            tool_use_id: id.to_string(),
            tool_name: tool.to_string(),
            content: content.to_string(),
            is_error,
        }
    }

    #[test]
    fn defaults_follow_d38() {
        let l = limits();
        assert_eq!(l.max_input_tokens, 200_000);
        assert_eq!(l.max_duration, Some(Duration::from_secs(15 * 60)));
        assert_eq!(l.max_step_failures, 3);
        assert_eq!(l.approval_park, Some(Duration::from_secs(300)));
    }

    #[test]
    fn zero_means_no_limit() {
        let quota = ResourceQuota {
            max_turn_input_tokens: 0,
            max_turn_minutes: 0,
            approval_park_secs: 0,
            ..Default::default()
        };
        let budget = TurnBudget::new(TurnLimits::from_quota(&quota));
        assert!(budget
            .over_limit_at(u64::MAX, Duration::from_secs(86_400))
            .is_none());
        assert!(budget.approval_park().is_none());
        assert!(budget.time_left().is_none());
    }

    #[test]
    fn budget_stops_at_the_token_limit() {
        let budget = TurnBudget::new(limits());
        assert!(budget.over_limit_at(199_999, Duration::ZERO).is_none());
        let reason = budget.over_limit_at(200_000, Duration::ZERO).unwrap();
        assert!(reason.contains("200000 input tokens"), "{reason}");
    }

    #[test]
    fn budget_stops_at_the_time_limit() {
        let budget = TurnBudget::new(limits());
        assert!(budget
            .over_limit_at(0, Duration::from_secs(14 * 60))
            .is_none());
        let reason = budget
            .over_limit_at(0, Duration::from_secs(15 * 60))
            .unwrap();
        assert!(reason.contains("15 minutes"), "{reason}");
    }

    #[test]
    fn near_limit_note_comes_once_at_eighty_percent() {
        let mut budget = TurnBudget::new(limits());
        assert!(budget.near_limit_note_at(150_000, Duration::ZERO).is_none());
        assert!(budget.near_limit_note_at(160_000, Duration::ZERO).is_some());
        assert!(budget.near_limit_note_at(190_000, Duration::ZERO).is_none());

        let mut by_time = TurnBudget::new(limits());
        assert!(by_time
            .near_limit_note_at(0, Duration::from_secs(12 * 60))
            .is_some());
    }

    #[test]
    fn three_failures_on_one_step_stop_and_ask() {
        let mut budget = TurnBudget::new(limits());
        let inputs: HashMap<String, serde_json::Value> = [
            ("a".to_string(), serde_json::json!({"command": "git push"})),
            (
                "b".to_string(),
                serde_json::json!({"command": "git push -f"}),
            ),
            (
                "c".to_string(),
                serde_json::json!({"command": "git push origin"}),
            ),
        ]
        .into_iter()
        .collect();

        assert!(budget
            .record_results(&[result("a", "shell_exec", "denied", true)], &inputs)
            .is_none());
        assert!(budget
            .record_results(&[result("b", "shell_exec", "denied", true)], &inputs)
            .is_none());
        let msg = budget
            .record_results(&[result("c", "shell_exec", "denied", true)], &inputs)
            .expect("third failure stops");
        assert!(msg.contains("shell_exec (git)"), "{msg}");
        assert!(msg.contains("3 times in a row"), "{msg}");
        assert!(msg.contains("git push origin"), "{msg}");
        assert!(msg.contains("How do you want me to go on?"), "{msg}");
    }

    #[test]
    fn a_success_resets_the_count_and_other_steps_do_not_count() {
        let mut budget = TurnBudget::new(limits());
        let inputs = HashMap::new();
        let fail = |id: &str| result(id, "web_fetch", "404", true);
        assert!(budget
            .record_results(&[fail("1"), fail("2")], &inputs)
            .is_none());
        assert!(budget
            .record_results(&[result("3", "web_fetch", "ok", false)], &inputs)
            .is_none());
        assert!(budget
            .record_results(&[fail("4"), fail("5")], &inputs)
            .is_none());
        // Another tool failing does not add to web_fetch.
        assert!(budget
            .record_results(&[result("6", "file_read", "missing", true)], &inputs)
            .is_none());
        assert!(budget.record_results(&[fail("7")], &inputs).is_some());
    }

    /// Identical results are caught by the loop guard's outcome detector; its
    /// blocks are errors, so the same step then counts as failing and the
    /// turn stops and asks instead of going on.
    #[test]
    fn repeated_identical_outcomes_lead_to_a_stop() {
        let mut guard = LoopGuard::new(LoopGuardConfig::default());
        let mut budget = TurnBudget::new(limits());
        let params = serde_json::json!({"path": "notes.md"});
        let inputs: HashMap<String, serde_json::Value> =
            (0..10).map(|i| (i.to_string(), params.clone())).collect();

        let mut stop = None;
        for i in 0..10 {
            let id = i.to_string();
            let block = match guard.check("file_read", &params) {
                LoopGuardVerdict::Block(msg) => result(&id, "file_read", &msg, true),
                LoopGuardVerdict::CircuitBreak(_) => panic!("breaker before the stop"),
                _ => {
                    guard.record_outcome("file_read", &params, "same text");
                    result(&id, "file_read", "same text", false)
                }
            };
            stop = budget.record_results(&[block], &inputs);
            if stop.is_some() {
                break;
            }
        }
        let msg = stop.expect("repeats end in a stop");
        assert!(msg.contains("`file_read` failed 3 times"), "{msg}");
    }

    #[test]
    fn zero_failures_setting_never_stops() {
        let quota = ResourceQuota {
            max_step_failures: 0,
            ..Default::default()
        };
        let mut budget = TurnBudget::new(TurnLimits::from_quota(&quota));
        let inputs = HashMap::new();
        for i in 0..10 {
            assert!(budget
                .record_results(&[result(&i.to_string(), "x", "e", true)], &inputs)
                .is_none());
        }
    }

    #[test]
    fn messages_say_what_to_do() {
        let m = budget_stop_message("it ran for 15 minutes", "Found three files.");
        assert!(m.contains("15 minutes") && m.contains("Found three files."));
        assert!(parked_message("shell_exec").contains("waiting for your approval"));
    }
}
