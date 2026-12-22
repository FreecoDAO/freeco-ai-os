//! Core agent execution loop.
//!
//! The agent loop handles receiving a user message, recalling relevant memories,
//! calling the LLM, executing tool calls, and saving the conversation.

use crate::auth_cooldown::{CooldownVerdict, ProviderCooldown};
use crate::context_budget::{apply_context_guard, truncate_tool_result_dynamic, ContextBudget};
use crate::context_overflow::{recover_from_overflow, RecoveryStage};
use crate::embedding::EmbeddingDriver;
use crate::kernel_handle::KernelHandle;
use crate::llm_driver::{
    CompletionRequest, CompletionResponse, DriverConfig, LlmDriver, LlmError, StreamEvent,
};
use crate::llm_errors;
use crate::loop_guard::{LoopGuard, LoopGuardConfig, LoopGuardVerdict};
use crate::mcp::McpConnection;
use crate::tool_runner;
use crate::turn_budget::{TurnBudget, TurnLimits};
use crate::web_search::WebToolsContext;
use freeco_memory::session::Session;
use freeco_memory::MemorySubstrate;
use freeco_skills::registry::SkillRegistry;
use freeco_types::agent::{AgentManifest, FallbackModel};
use freeco_types::error::{FreecoError, FreecoResult};
use freeco_types::memory::{Memory, MemoryFilter, MemorySource};
use freeco_types::message::{ContentBlock, Message, MessageContent, Role, StopReason, TokenUsage};
use freeco_types::tool::{ToolCall, ToolDefinition};
use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

/// Maximum iterations in the agent loop before giving up.
const MAX_ITERATIONS: u32 = 50;

/// Maximum retries for rate-limited or overloaded API calls.
const MAX_RETRIES: u32 = 3;

/// Base delay for exponential backoff (milliseconds).
const BASE_RETRY_DELAY_MS: u64 = 1000;

/// Default timeout for individual tool executions (seconds).
/// Raised from 60s to 120s for browser automation and long-running builds.
/// Overridable via `FREECO_AI_TOOL_TIMEOUT_SECS` env var. Set to `0` to disable
/// the timeout entirely (useful for slow local inference like vLLM on old GPUs).
const TOOL_TIMEOUT_SECS: u64 = 120;

/// Default timeout for inter-agent tool calls (seconds).
/// Agent delegation (agent_send, agent_spawn) can involve a full agent loop on the
/// target, so these need a significantly longer timeout than regular tools.
/// Overridable via `FREECO_AI_AGENT_TOOL_TIMEOUT_SECS` env var. Set to `0` to
/// disable (issue #1125: slow vLLM rigs running Hands need unbounded waits).
const AGENT_TOOL_TIMEOUT_SECS: u64 = 600;

/// Parse a u64 env var, returning `None` when unset or unparseable so the
/// caller falls back to the compiled-in default.
fn env_timeout_secs(var: &str) -> Option<u64> {
    std::env::var(var).ok().and_then(|s| s.trim().parse().ok())
}

fn env_timeout_secs_with_legacy(current: &str, legacy: &str) -> Option<u64> {
    env_timeout_secs(current).or_else(|| env_timeout_secs(legacy))
}

/// Returns the appropriate timeout duration for a given tool name.
/// Inter-agent calls get a longer timeout since they may trigger full agent loops.
///
/// Returns `None` when the operator opted out by setting the relevant env var
/// to `0`. In that case the tool runs with no upper bound, which is what users
/// on slow local inference (vLLM on old GPUs) want for Hands and inter-agent
/// delegation (issue #1125).
/// What to tell the model when a tool runs out of time.
///
/// "Tool 'agent_send' timed out after 600s" gave the sending agent nothing to
/// act on, so it retried the same send and waited another ten minutes. The
/// usual cause is that the other agent never got an answer from its own model -
/// an exhausted balance, or a fallback naming a model that does not exist - so
/// say that, and say what to do instead of waiting again.
fn timeout_message(tool_name: &str, timeout_secs: u64) -> String {
    match tool_name {
        "agent_send" | "agent_delegate" | "agent_spawn" => format!(
            "Tool '{tool_name}' timed out after {timeout_secs}s: the other agent did not \
             reply in time. The usual cause is that its model is not answering - an \
             exhausted provider balance, or a fallback model that does not exist. Do not \
             resend the same message and wait again. Tell the user which agent did not \
             answer, and carry on with what you can do yourself."
        ),
        _ => format!("Tool '{tool_name}' timed out after {timeout_secs}s."),
    }
}

pub(crate) fn tool_timeout_for(tool_name: &str) -> Option<Duration> {
    let secs = match tool_name {
        "agent_send" | "agent_delegate" | "agent_spawn" => env_timeout_secs_with_legacy(
            "FREECO_AI_AGENT_TOOL_TIMEOUT_SECS",
            "OPENFANG_AGENT_TOOL_TIMEOUT_SECS",
        )
        .unwrap_or(AGENT_TOOL_TIMEOUT_SECS),
        _ => env_timeout_secs_with_legacy(
            "FREECO_AI_TOOL_TIMEOUT_SECS",
            "OPENFANG_TOOL_TIMEOUT_SECS",
        )
        .unwrap_or(TOOL_TIMEOUT_SECS),
    };
    if secs == 0 {
        None
    } else {
        Some(Duration::from_secs(secs))
    }
}

/// Maximum consecutive MaxTokens continuations before returning partial response.
/// Raised from 3 to 5 to allow longer-form generation.
const MAX_CONTINUATIONS: u32 = 5;

/// Default maximum message history size before auto-trimming to prevent context overflow.
/// Per-agent overrides come from `AgentManifest::max_history_messages` (issue #871).
#[allow(dead_code)]
const MAX_HISTORY_MESSAGES: usize = freeco_types::agent::DEFAULT_MAX_HISTORY_MESSAGES;

/// Manifest metadata key, set by the kernel: the index in the session where
/// the last compaction ended. History before it reaches the model as the
/// compaction summary instead of verbatim.
pub const HISTORY_FROM_KEY: &str = "history_from";

/// The stored conversation as it is sent: from the compaction point on,
/// starting at a request, without system messages.
fn history_for_model(session_messages: &[Message], manifest: &AgentManifest) -> Vec<Message> {
    let from = manifest
        .metadata
        .get(HISTORY_FROM_KEY)
        .and_then(|v| v.as_u64())
        .map(|v| v as usize)
        .filter(|&v| v < session_messages.len())
        .unwrap_or(0);
    // Start at a request, so no tool result arrives without its call.
    let from = (from..session_messages.len())
        .find(|&i| is_user_turn(&session_messages[i]))
        .unwrap_or(from);
    session_messages[from..]
        .iter()
        .filter(|m| m.role != Role::System)
        .cloned()
        .collect()
}

/// Detect when the LLM claims to have performed an action (sent, posted, emailed)
/// without actually calling any tools. Prevents hallucinated completions.
fn phantom_action_detected(text: &str) -> bool {
    let lower = text.to_lowercase();
    let action_verbs = ["sent ", "posted ", "emailed ", "delivered ", "forwarded "];
    let channel_refs = [
        "telegram",
        "whatsapp",
        "slack",
        "discord",
        "email",
        "channel",
        "message sent",
        "successfully sent",
        "has been sent",
    ];
    let has_action = action_verbs.iter().any(|v| lower.contains(v));
    let has_channel = channel_refs.iter().any(|c| lower.contains(c));
    has_action && has_channel
}

/// Returns true when the agent response text indicates an intentional silent completion.
/// Matches `NO_REPLY` (exact) and `[SILENT]` (case-insensitive).
fn is_silent_token(text: &str) -> bool {
    let trimmed = text.trim();
    trimmed == "NO_REPLY" || trimmed.eq_ignore_ascii_case("[silent]")
}

/// Extra guidance injected after failed tool calls to prevent fabricated follow-up actions.
const TOOL_ERROR_GUIDANCE: &str =
    "[System: One or more tool calls failed. Failed tools did not produce usable data. Do NOT invent missing results, cite nonexistent search results, or pretend failed tools succeeded. If your next steps depend on a failed tool, either retry with a materially different approach or explain the failure to the user and stop. Do not write files, store memory, or take downstream actions based on failed tool outputs.]";

/// Note added after approval denials. It used to suggest `auto_approve = true`
/// or `--yolo`, which told the agent to ask the owner to switch approvals off.
fn approval_denied_notice(denial_count: usize) -> String {
    format!(
        "[System: {denial_count} tool call(s) were denied by approval policy. \
         Do NOT retry denied tools on your own. Explain to the owner what you wanted to do and why. \
         Retry only if the owner says to, and they approve the call when it is asked again. \
         Never suggest turning approvals off.]"
    )
}

fn append_tool_error_guidance(tool_result_blocks: &mut Vec<ContentBlock>) {
    let has_tool_error = tool_result_blocks
        .iter()
        .any(|block| matches!(block, ContentBlock::ToolResult { is_error: true, .. }));
    if has_tool_error {
        tool_result_blocks.push(ContentBlock::Text {
            text: TOOL_ERROR_GUIDANCE.to_string(),
            provider_metadata: None,
        });
    }
}

/// Build an assistant message that preserves Thinking blocks alongside the
/// final visible text.
///
/// Issue #1098 — thinking-model state preservation.  When the LLM response
/// contains `ContentBlock::Thinking` (Anthropic extended thinking with
/// signatures, Gemini 2.5+ thoughts, OpenAI-compat reasoning_content,
/// MiniMax/Qwen inline `<think>` blocks), the prior code stored only the
/// final text via `Message::assistant(text)` — discarding all reasoning
/// state.  On the next turn the model re-derived its answer from scratch
/// and quality degraded.
///
/// This helper preserves the full block list whenever any Thinking block is
/// present, otherwise returns the legacy `Message::assistant(text)` form so
/// downstream consumers (channel formatters, JSONL mirrors, embeddings) keep
/// working without changes.
///
/// Note: we deliberately replace any visible Text blocks in `response_blocks`
/// with `final_text` so that any post-processing the agent loop applied
/// (phantom-action recovery, accumulated_text fallback, EmptyResponse guard
/// stub) is reflected in the persisted message.
fn build_assistant_message_preserving_thinking(
    response_blocks: &[ContentBlock],
    final_text: &str,
) -> Message {
    // Key on either Thinking or RedactedThinking — Anthropic/Bedrock both
    // reject extended-thinking history that drops the redacted variant, so a
    // turn that contains only RedactedThinking must still be preserved.
    let has_reasoning = response_blocks.iter().any(|b| {
        matches!(
            b,
            ContentBlock::Thinking { .. } | ContentBlock::RedactedThinking { .. }
        )
    });
    if !has_reasoning {
        return Message::assistant(final_text.to_string());
    }

    // Preserve order: Thinking / RedactedThinking blocks first (in original
    // order), then a single Text block carrying `final_text`. Tool blocks
    // aren't expected here (StopReason::EndTurn path), but copy them through
    // if present so we don't drop information.
    let mut blocks: Vec<ContentBlock> = Vec::with_capacity(response_blocks.len() + 1);
    let mut emitted_text = false;
    for b in response_blocks {
        match b {
            ContentBlock::Thinking { .. } | ContentBlock::RedactedThinking { .. } => {
                blocks.push(b.clone())
            }
            ContentBlock::Text { .. } if !emitted_text => {
                blocks.push(ContentBlock::Text {
                    text: final_text.to_string(),
                    provider_metadata: None,
                });
                emitted_text = true;
            }
            ContentBlock::Text { .. } => {
                // Drop additional text blocks — final_text already captures
                // the canonical visible message.
            }
            other => blocks.push(other.clone()),
        }
    }
    if !emitted_text && !final_text.is_empty() {
        blocks.push(ContentBlock::Text {
            text: final_text.to_string(),
            provider_metadata: None,
        });
    }

    Message::assistant_with_blocks(blocks)
}

/// Strip a provider prefix from a model ID before sending to the API.
///
/// Many models are stored as `provider/org/model` (e.g.
/// `openrouter/google/gemini-2.5-flash`) but the upstream API expects just
/// `org/model` (e.g. `google/gemini-2.5-flash`).
///
/// The prefix is only removed when what remains is still an `org/model` pair.
/// Some providers publish models under their own name, so the leading segment
/// is part of the real id rather than a prefix we added: NVIDIA serves
/// `nvidia/nemotron-3-ultra-550b-a55b`, and OpenRouter's routers are
/// `openrouter/free` and `openrouter/auto`. Stripping those produced
/// `nemotron-3-ultra-550b-a55b` and `free`, which no provider has ever heard
/// of, so the request 404'd, the fallback chain fired, and the user was shown
/// an error about a different model on a provider they had not chosen — with
/// the dashboard still displaying the model they picked.
///
/// This is the same rule `OpenAiDriver::effective_model` applies on the way
/// out; the two disagreeing is what let a correct id be corrupted at save time
/// and then look correct everywhere except in the request.
pub fn strip_provider_prefix(model: &str, provider: &str) -> String {
    strip_provider_prefix_known(model, provider, |_| false)
}

/// Remove a redundant `provider/` prefix, deciding by what the provider serves.
///
/// Whether the prefix belongs to the id cannot be worked out from its shape.
/// NVIDIA genuinely serves `nvidia/nemotron-3-ultra-550b-a55b`, prefix and all.
/// OpenAI serves `gpt-5.6-terra-pro`, and `openai/gpt-5.6-terra-pro` is
/// OpenRouter's name for the same model -- send that to OpenAI directly and it
/// 404s, then the fallback chain reports an error about a different model on a
/// provider the user never picked.
///
/// An earlier version guessed from shape: strip only if a `/` remained. That is
/// right for `nvidia/...` and wrong for `openai/gpt-...`, which left agents
/// displaying `openai / openai/gpt-5.6-terra-pro` -- a doubled prefix that is
/// not a real id anywhere.
///
/// So ask instead. `known` reports whether the catalog carries an id for this
/// provider: if the full prefixed form is real, keep it; if only the bare form
/// is, strip. When the catalog knows neither -- a model newer than our list --
/// fall back to keeping what the user typed, since inventing an id they did not
/// ask for is worse than passing theirs through unchanged.
pub fn strip_provider_prefix_known(
    model: &str,
    provider: &str,
    known: impl Fn(&str) -> bool,
) -> String {
    let slash_prefix = format!("{}/", provider);
    if let Some(rest) = model.strip_prefix(&slash_prefix) {
        if known(model) {
            return model.to_string(); // the prefix is part of the real id
        }
        if known(rest) {
            return rest.to_string(); // the prefix was ours to remove
        }
        // Neither is in the catalog. Keep the shape heuristic as a last resort:
        // a remaining `/` means it still names an org, which is the common form
        // for gateway ids.
        if rest.contains('/') {
            return rest.to_string();
        }
        return model.to_string();
    }
    if let Some(rest) = model.strip_prefix(&format!("{}:", provider)) {
        return rest.to_string();
    }
    model.to_string()
}

/// Whether the kernel marked this run as a guest's (someone other than the
/// agent's owner): `metadata.guest = true` on the run's copy of the manifest.
fn is_guest_run(manifest: &AgentManifest) -> bool {
    manifest
        .metadata
        .get("guest")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
}

#[cfg(test)]
mod strip_provider_prefix_tests {
    use super::{should_try_fallback, strip_provider_prefix};
    use crate::llm_errors;

    #[test]
    fn removes_a_prefix_we_added() {
        assert_eq!(
            strip_provider_prefix("openrouter/google/gemini-2.5-flash", "openrouter"),
            "google/gemini-2.5-flash"
        );
    }

    /// The regression this guard exists for. NVIDIA publishes under its own
    /// name, so `nvidia/` is the id, not a prefix.
    #[test]
    fn keeps_a_provider_name_that_is_part_of_the_id() {
        for id in [
            "nvidia/nemotron-3-ultra-550b-a55b",
            "nvidia/nemotron-3.5-lightning-30b-a3b",
        ] {
            assert_eq!(strip_provider_prefix(id, "nvidia"), id);
        }
        // OpenRouter's own routers are the same shape.
        assert_eq!(
            strip_provider_prefix("openrouter/free", "openrouter"),
            "openrouter/free"
        );
        assert_eq!(
            strip_provider_prefix("openrouter/auto", "openrouter"),
            "openrouter/auto"
        );
    }

    #[test]
    fn leaves_unprefixed_ids_alone() {
        assert_eq!(strip_provider_prefix("gpt-4o", "openai"), "gpt-4o");
    }

    /// A model that is missing, slow, overloaded, or given too much context is
    /// worth retrying elsewhere. The streaming path once caught only the first
    /// of those, so a busy primary failed hard in the dashboard while the same
    /// request recovered from the CLI.
    #[test]
    fn transient_and_missing_models_fall_back() {
        use llm_errors::LlmErrorCategory as C;
        for c in [
            C::ModelNotFound,
            C::Timeout,
            C::Overloaded,
            C::ContextOverflow,
        ] {
            assert!(should_try_fallback(c), "{c:?} should fall back");
        }
    }

    /// A subscription or quota limit hands over to the next configured model
    /// instead of stopping the agent until the limit resets.
    #[test]
    fn limits_fall_back_to_the_configured_chain() {
        use llm_errors::LlmErrorCategory as C;
        for c in [C::RateLimit, C::Billing] {
            assert!(should_try_fallback(c), "{c:?} should fall back");
        }
    }

    /// A wrong or revoked key is the owner's to fix; working around it would
    /// hide that it is broken.
    #[test]
    fn auth_never_falls_back() {
        assert!(!should_try_fallback(llm_errors::LlmErrorCategory::Auth));
    }
}

/// Default context window size (tokens) for token-based trimming.
const DEFAULT_CONTEXT_WINDOW: usize = 200_000;

/// Agent lifecycle phase within the execution loop.
/// Used for UX indicators (typing, reactions) without coupling to channel types.
#[derive(Debug, Clone, PartialEq)]
pub enum LoopPhase {
    /// Agent is calling the LLM.
    Thinking,
    /// Agent is executing a tool.
    ToolUse { tool_name: String },
    /// Agent is streaming tokens.
    Streaming,
    /// Agent finished successfully.
    Done,
    /// Agent encountered an error.
    Error,
}

/// Callback for agent lifecycle phase changes.
/// Implementations should be non-blocking (fire-and-forget) to avoid slowing the loop.
pub type PhaseCallback = Arc<dyn Fn(LoopPhase) + Send + Sync>;

/// Result of an agent loop execution.
#[derive(Debug)]
pub struct AgentLoopResult {
    /// The final text response from the agent.
    pub response: String,
    /// Total token usage across all LLM calls.
    pub total_usage: TokenUsage,
    /// Number of iterations the loop ran.
    pub iterations: u32,
    /// Estimated cost in USD (populated by the kernel after the loop returns).
    pub cost_usd: Option<f64>,
    /// True when the agent intentionally chose not to reply (NO_REPLY token or [[silent]]).
    pub silent: bool,
    /// Reply directives extracted from the agent's response.
    pub directives: freeco_types::message::ReplyDirectives,
    /// The model that actually produced this reply, as `provider/model`.
    ///
    /// Set only when it is *not* the configured one -- that is, when the
    /// primary failed and a fallback answered instead. Substituting the model
    /// silently is worse than failing: the user is told they are on the model
    /// they picked, the answers change character, and there is nothing to point
    /// at. Being rate-limited onto a weaker free model and not being told is
    /// the case that prompted this.
    pub served_by_fallback: Option<String>,
}

/// Build the user-turn message, combining text with any image content blocks.
///
/// When the turn has both text and image blocks the text is emitted as the
/// first block followed by the images so the LLM sees the full multimodal
/// turn. When only one is present the single-mode representation is used.
fn build_user_turn_message(user_message: &str, blocks: Option<Vec<ContentBlock>>) -> Message {
    match blocks {
        Some(blocks) if !blocks.is_empty() => {
            if user_message.trim().is_empty() {
                Message::user_with_blocks(blocks)
            } else {
                let mut combined = Vec::with_capacity(blocks.len() + 1);
                combined.push(ContentBlock::Text {
                    text: user_message.to_string(),
                    provider_metadata: None,
                });
                combined.extend(blocks);
                Message::user_with_blocks(combined)
            }
        }
        _ => Message::user(user_message),
    }
}

/// Outcome of waiting for a human approval inside a turn.
enum ApprovalWait {
    /// The approval step finished: `Some` is a refusal to use as the result.
    Done(Option<freeco_types::tool::ToolResult>),
    /// Nobody answered in time; the turn is parked.
    Parked,
}

/// Wait for the approval step, but no longer than `park_after`.
///
/// The approval itself can wait for hours. A turn must not: after
/// `park_after` the turn ends with a "waiting for your approval" message and
/// the request stays open for the owner to answer later.
async fn wait_for_approval<F>(approval: F, park_after: Option<Duration>) -> ApprovalWait
where
    F: std::future::Future<Output = Option<freeco_types::tool::ToolResult>>,
{
    match park_after {
        Some(limit) => match tokio::time::timeout(limit, approval).await {
            Ok(refused) => ApprovalWait::Done(refused),
            Err(_) => ApprovalWait::Parked,
        },
        None => ApprovalWait::Done(approval.await),
    }
}

/// End a turn early with a message for the owner: a budget ran out, one step
/// kept failing, or an approval is still waiting.
///
/// The session history is already consistent when this is called (every
/// tool call has its result), so the message is added as the agent's reply.
#[allow(clippy::too_many_arguments)]
async fn end_turn_early(
    reason: &str,
    text: String,
    session: &mut Session,
    memory: &MemorySubstrate,
    manifest: &AgentManifest,
    agent_id_str: &str,
    hooks: Option<&crate::hooks::HookRegistry>,
    on_phase: Option<&PhaseCallback>,
    total_usage: TokenUsage,
    iterations: u32,
) -> AgentLoopResult {
    warn!(agent = %manifest.name, reason, iterations, "Turn ended early");
    session.messages.push(Message::assistant(text.clone()));
    if let Err(e) = memory.save_session_async(session).await {
        warn!("Failed to save session when ending the turn early: {e}");
    }
    if let Some(hook_reg) = hooks {
        let ctx = crate::hooks::HookContext {
            agent_name: &manifest.name,
            agent_id: agent_id_str,
            event: freeco_types::agent::HookEvent::AgentLoopEnd,
            data: serde_json::json!({
                "iterations": iterations,
                "reason": reason,
            }),
        };
        let _ = hook_reg.fire(&ctx);
    }
    if let Some(cb) = on_phase {
        cb(LoopPhase::Done);
    }
    AgentLoopResult {
        response: text,
        total_usage,
        iterations,
        cost_usd: None,
        silent: false,
        directives: Default::default(),
        served_by_fallback: None,
    }
}

/// Result text for a call that was not run because the turn was parked.
fn parked_tool_result(tool_use_id: &str, tool_name: &str, waiting: bool) -> ContentBlock {
    let content = if waiting {
        "Not run yet: waiting for the owner's approval. The turn was parked; \
         the request stays open."
    } else {
        "Not run: the turn was parked while waiting for an approval."
    };
    ContentBlock::ToolResult {
        tool_use_id: tool_use_id.to_string(),
        tool_name: tool_name.to_string(),
        content: content.to_string(),
        is_error: false,
    }
}

/// Run the agent execution loop for a single user message.
///
/// This is the core of Freeco: it loads session context, recalls memories,
/// runs the LLM in a tool-use loop, and saves the updated session.
#[allow(clippy::too_many_arguments)]
pub async fn run_agent_loop(
    manifest: &AgentManifest,
    user_message: &str,
    session: &mut Session,
    memory: &MemorySubstrate,
    driver: Arc<dyn LlmDriver>,
    available_tools: &[ToolDefinition],
    kernel: Option<Arc<dyn KernelHandle>>,
    skill_registry: Option<&SkillRegistry>,
    mcp_connections: Option<&tokio::sync::Mutex<Vec<McpConnection>>>,
    web_ctx: Option<&WebToolsContext>,
    browser_ctx: Option<&crate::browser::BrowserManager>,
    embedding_driver: Option<&(dyn EmbeddingDriver + Send + Sync)>,
    workspace_root: Option<&Path>,
    on_phase: Option<&PhaseCallback>,
    media_engine: Option<&crate::media_understanding::MediaEngine>,
    tts_engine: Option<&crate::tts::TtsEngine>,
    docker_config: Option<&freeco_types::config::DockerSandboxConfig>,
    hooks: Option<&crate::hooks::HookRegistry>,
    context_window_tokens: Option<usize>,
    process_manager: Option<&crate::process_manager::ProcessManager>,
    user_content_blocks: Option<Vec<ContentBlock>>,
) -> FreecoResult<AgentLoopResult> {
    info!(agent = %manifest.name, "Starting agent loop");

    // Emergency stop: nothing starts while it is engaged, and every model
    // call of this run is cancelled the moment it is engaged.
    let estop = crate::estop::latch_for(kernel.as_ref());
    if let Some(latch) = &estop {
        latch.check()?;
    }
    let driver: Arc<dyn LlmDriver> = match &estop {
        Some(latch) => crate::drivers::latched::LatchedDriver::wrap(driver, Arc::clone(latch)),
        None => driver,
    };

    // Extract hand-allowed env vars from manifest metadata (set by kernel for hand settings)
    let hand_allowed_env: Vec<String> = manifest
        .metadata
        .get("hand_allowed_env")
        .and_then(|v| serde_json::from_value(v.clone()).ok())
        .unwrap_or_default();

    // A guest's run (see the kernel's `guest` module) neither reads nor adds
    // to the agent's long-term memory: it holds the owner's and every other
    // person's conversations.
    let guest_run = is_guest_run(manifest);

    // Recall relevant memories — prefer vector similarity search when embedding driver is available
    let memories = if guest_run {
        Vec::new()
    } else if let Some(emb) =
        embedding_driver.filter(|_| crate::embedding::worth_embedding(user_message))
    {
        match crate::embedding::embed_one_within(
            emb,
            user_message,
            crate::embedding::RECALL_EMBED_BUDGET,
        )
        .await
        {
            Ok(query_vec) => {
                debug!("Using vector recall (dims={})", query_vec.len());
                memory
                    .recall_with_embedding_async(
                        user_message,
                        5,
                        Some(MemoryFilter {
                            agent_id: Some(session.agent_id),
                            ..Default::default()
                        }),
                        Some(&query_vec),
                    )
                    .await
                    .unwrap_or_default()
            }
            Err(e) => {
                warn!("Embedding recall failed, falling back to text search: {e}");
                memory
                    .recall(
                        user_message,
                        5,
                        Some(MemoryFilter {
                            agent_id: Some(session.agent_id),
                            ..Default::default()
                        }),
                    )
                    .await
                    .unwrap_or_default()
            }
        }
    } else {
        memory
            .recall(
                user_message,
                5,
                Some(MemoryFilter {
                    agent_id: Some(session.agent_id),
                    ..Default::default()
                }),
            )
            .await
            .unwrap_or_default()
    };

    // Fire BeforePromptBuild hook
    let agent_id_str = session.agent_id.0.to_string();
    if let Some(hook_reg) = hooks {
        let ctx = crate::hooks::HookContext {
            agent_name: &manifest.name,
            agent_id: agent_id_str.as_str(),
            event: freeco_types::agent::HookEvent::BeforePromptBuild,
            data: serde_json::json!({
                "system_prompt": &manifest.model.system_prompt,
                "user_message": user_message,
            }),
        };
        let _ = hook_reg.fire(&ctx);
    }

    // Build the system prompt — base prompt comes from kernel (prompt_builder),
    // we append recalled memories here since they are resolved at loop time.
    let mut system_prompt = manifest.model.system_prompt.clone();
    if !memories.is_empty() {
        let mem_pairs: Vec<(String, String)> = memories
            .iter()
            .map(|m| (String::new(), m.content.clone()))
            .collect();
        system_prompt.push_str("\n\n");
        system_prompt.push_str(&crate::prompt_builder::build_memory_section(&mem_pairs));
    }

    // Add the user message to session history.
    // When content blocks are provided (e.g. text + image from a channel),
    // combine them with the user text so the LLM sees the full multimodal turn.
    session
        .messages
        .push(build_user_turn_message(user_message, user_content_blocks));

    // Build the messages for the LLM, filtering system messages
    // System prompt goes into the separate `system` field.
    // NOTE: We build llm_messages BEFORE stripping images so the LLM
    // sees the full image data for the current turn.
    let llm_messages: Vec<Message> = history_for_model(&session.messages, manifest);

    // Strip Image blocks from session to prevent base64 bloat.
    // The LLM already received them via llm_messages above.
    for msg in session.messages.iter_mut() {
        if let MessageContent::Blocks(blocks) = &mut msg.content {
            let had_images = blocks
                .iter()
                .any(|b| matches!(b, ContentBlock::Image { .. }));
            if had_images {
                blocks.retain(|b| !matches!(b, ContentBlock::Image { .. }));
                if blocks.is_empty() {
                    blocks.push(ContentBlock::Text {
                        text: "[Image processed]".to_string(),
                        provider_metadata: None,
                    });
                }
            }
        }
    }

    // Keep the message before anything can fail. The conversation was saved
    // only once a reply was done, so a provider error, a refused request or
    // a pressed Stop took the user's message with it: it showed while typed,
    // was gone on reload, and the agent never knew it had been asked.
    if let Err(e) = memory.save_session_async(session).await {
        warn!(agent = %manifest.name, "Could not save the incoming message: {e}");
    }

    // Validate and repair session history (drop orphans, merge consecutive)
    let mut messages = crate::session_repair::validate_and_repair(&llm_messages);

    let mut total_usage = TokenUsage::default();
    let final_response;
    // Accumulate text from intermediate iterations (tool_use turns may include text
    // alongside tool calls — this text would otherwise be lost when the final
    // EndTurn iteration has empty text).
    let mut accumulated_text = String::new();

    // Shrink tool results the model has already read.
    //
    // The per-result caps are a percentage of the context window, which stops
    // one prompt overflowing but does nothing about cost across turns: a
    // result allowed at 30% of a large window is then re-sent on every
    // subsequent turn in the history. Measured here at 23.0M input tokens
    // against 734k output - a 31:1 ratio, and about EUR 25 spent almost
    // entirely on re-transmitting payloads the model had already seen.
    //
    // The most recent results keep full fidelity because they are what the
    // next turn reasons about. Older ones keep their head and tail, which is
    // enough to know what ran and how it ended. Nothing is lost from the
    // stored session; this only governs what goes back over the wire.
    messages = crate::context_budget::compact_historical_tool_results(messages);

    // Safety valve: trim excessively long message histories to prevent context overflow.
    // The full compaction system handles sophisticated summarization, but this prevents
    // the catastrophic case where 200+ messages cause instant context overflow.
    // Per-agent cap: manifest override -> runtime default (issue #871).
    // The cap counts turns (what the user said plus everything that
    // followed), never raw messages, and is off by default: the whole
    // conversation is sent, and compaction near the context window keeps it
    // in size.
    let max_history = manifest.effective_max_history_messages();
    let trim_count = turn_trim_count(&messages, max_history);
    if trim_count > 0 {
        warn!(
            agent = %manifest.name,
            total_messages = messages.len(),
            trimming = trim_count,
            max_turns = max_history,
            "Trimming old messages to prevent context overflow"
        );
        // What the trim drops is carried in the system prompt instead: the
        // user's words verbatim, the agent's replies in short. Dropping it
        // outright made a long chat forget its own start.
        let dropped: Vec<Message> = messages.drain(..trim_count).collect();
        if let Some(note) = crate::earlier_conversation::render(
            &dropped,
            context_window_tokens.unwrap_or(DEFAULT_CONTEXT_WINDOW),
        ) {
            system_prompt.push_str("\n\n");
            system_prompt.push_str(&note);
        }
        // Re-validate after trimming: the drain may have split a ToolUse/ToolResult
        // pair across the cut boundary, leaving orphaned blocks that cause the LLM
        // to return empty responses (input_tokens=0).
        messages = crate::session_repair::validate_and_repair(&messages);
        // Ensure history starts with a user turn: trimming may have left an
        // assistant turn at position 0, which strict providers (e.g. Gemini)
        // reject with INVALID_ARGUMENT on function-call turns.
        messages = crate::session_repair::ensure_starts_with_user(messages);
    }

    // Inject canonical context as the first user message (not in system prompt)
    // to keep the system prompt stable across turns for provider prompt caching.
    //
    // After the trim, not before it: inserted first, it was the oldest message
    // and so the first one the trim removed, which meant it reached the model
    // only in conversations short enough not to need it.
    if let Some(cc_msg) = manifest
        .metadata
        .get("canonical_context_msg")
        .and_then(|v| v.as_str())
    {
        if !cc_msg.is_empty() {
            messages.insert(0, Message::user(cc_msg));
        }
    }

    // Use autonomous config max_iterations if set, else default
    let max_iterations = manifest
        .autonomous
        .as_ref()
        .map(|a| a.max_iterations)
        .unwrap_or(MAX_ITERATIONS);

    // Initialize loop guard — scale circuit breaker for autonomous agents
    let loop_guard_config = {
        let mut cfg = LoopGuardConfig::default();
        if max_iterations > cfg.global_circuit_breaker {
            cfg.global_circuit_breaker = max_iterations * 3;
        }
        cfg
    };
    let mut loop_guard = LoopGuard::new(loop_guard_config);
    // Per-turn limits: input tokens, minutes, failures on one step, and how
    // long an approval may hold the turn.
    let mut turn_budget = TurnBudget::new(TurnLimits::from_quota(&manifest.resources));
    let mut consecutive_max_tokens: u32 = 0;

    // Build context budget from model's actual context window (or fallback to default)
    let ctx_window = context_window_tokens.unwrap_or(DEFAULT_CONTEXT_WINDOW);
    let context_budget = ContextBudget::new(ctx_window);
    let mut any_tools_executed = false;

    for iteration in 0..max_iterations {
        debug!(iteration, "Agent loop iteration");
        if let Some(latch) = &estop {
            latch.check()?;
        }

        // Per-turn budget: once it is used up, stop and ask instead of
        // running on. Checked between model calls, when every tool call in
        // the history already has its result.
        if iteration > 0 {
            if let Some(reason) = turn_budget.over_limit(total_usage.input_tokens) {
                let text = crate::turn_budget::budget_stop_message(&reason, &accumulated_text);
                return Ok(end_turn_early(
                    "turn_budget",
                    text,
                    session,
                    memory,
                    manifest,
                    &agent_id_str,
                    hooks,
                    on_phase,
                    total_usage,
                    iteration,
                )
                .await);
            }
        }

        // What the owner sent while this turn was running joins it here, at
        // the next step, instead of waiting for the whole run (see mid_turn).
        if iteration > 0
            && messages.last().is_some_and(|m| m.role == Role::User)
            && crate::mid_turn::apply(session, &mut messages) > 0
        {
            if let Err(e) = memory.save_session_async(session).await {
                warn!("Failed to save a message sent mid-turn: {e}");
            }
        }

        // Context overflow recovery pipeline (replaces emergency_trim_messages)
        let recovery =
            recover_from_overflow(&mut messages, &system_prompt, available_tools, ctx_window);
        if recovery == RecoveryStage::FinalError {
            warn!("Context overflow unrecoverable — suggest /reset or /compact");
        }

        // Re-validate tool_call/tool_result pairing after overflow drains
        // which may have broken assistant→tool ordering invariants.
        if recovery != RecoveryStage::None {
            messages = crate::session_repair::validate_and_repair(&messages);
            // Ensure history starts with a user turn after overflow recovery.
            messages = crate::session_repair::ensure_starts_with_user(messages);
        }

        // Context guard: compact oversized tool results before LLM call
        apply_context_guard(&mut messages, &context_budget, available_tools);

        // Strip provider prefix: "openrouter/google/gemini-2.5-flash" → "google/gemini-2.5-flash"
        let api_model = strip_provider_prefix(&manifest.model.model, &manifest.model.provider);

        let request = CompletionRequest {
            model: api_model,
            messages: messages.clone(),
            tools: available_tools.to_vec(),
            max_tokens: manifest.model.max_tokens,
            temperature: manifest.model.temperature,
            system: Some(system_prompt.clone()),
            thinking: None,
        };

        // Notify phase: Thinking
        if let Some(cb) = on_phase {
            cb(LoopPhase::Thinking);
        }

        // Stamp last_active before the (potentially long) LLM call so the
        // heartbeat monitor doesn't flag us as unresponsive mid-iteration.
        if let Some(k) = &kernel {
            k.touch_agent(&agent_id_str);
        }

        // Mask secrets before the request leaves this machine.
        //
        // This is the only point every provider call passes through, so it is
        // the only place the gateway can be applied once rather than in each
        // of the twenty-odd drivers. A gateway wired into just one driver
        // protects only the users who chose that provider.
        let gateway = kernel.as_ref().and_then(|k| k.data_gateway());
        let mut request = request;
        if let Some(gw) = gateway.as_ref() {
            match mask_request(gw, request) {
                Ok((masked, report)) => {
                    if report.masked > 0 {
                        info!(
                            masked = report.masked,
                            kinds = ?report.kinds,
                            "Data gateway masked values before the provider call"
                        );
                    }
                    request = masked;
                }
                Err(blocked) => {
                    // Blocked, not silently stripped: a user whose request was
                    // refused needs to know it was refused rather than wonder
                    // why the answer ignores what they asked about.
                    return Err(FreecoError::LlmDriver(blocked));
                }
            }
        }

        // Call LLM with retry, error classification, and circuit breaker
        let provider_name = manifest.model.provider.as_str();
        let mut served_by_fallback: Option<String> = None;
        let mut response = call_with_retry(
            &*driver,
            request,
            Some(provider_name),
            None,
            &manifest.fallback_models,
            &mut served_by_fallback,
            estop.as_ref(),
        )
        .await?;

        if let Some(gw) = gateway.as_ref() {
            restore_response(gw, &mut response);
        }
        // After the restore, which can put a real secret back into the text:
        // the reply is stored, shown and sent to channels from here on.
        let known_secrets = kernel
            .as_ref()
            .map(|k| k.known_secrets())
            .unwrap_or_default();
        redact_response_text(&mut response, &known_secrets);

        total_usage.input_tokens += response.usage.input_tokens;
        total_usage.output_tokens += response.usage.output_tokens;

        // Recover tool calls output as text by models that don't use the tool_calls API field
        // (e.g. Groq/Llama, DeepSeek emit `<function=name>{json}</function>` in text)
        if matches!(
            response.stop_reason,
            StopReason::EndTurn | StopReason::StopSequence
        ) && response.tool_calls.is_empty()
        {
            let recovered = recover_text_tool_calls(&response.text(), available_tools);
            if !recovered.is_empty() {
                info!(
                    count = recovered.len(),
                    "Recovered text-based tool calls → promoting to ToolUse"
                );
                response.tool_calls = recovered;
                response.stop_reason = StopReason::ToolUse;
                // Build ToolUse content blocks from recovered calls
                let mut new_blocks: Vec<ContentBlock> = Vec::new();
                for tc in &response.tool_calls {
                    new_blocks.push(ContentBlock::ToolUse {
                        id: tc.id.clone(),
                        name: tc.name.clone(),
                        input: tc.input.clone(),
                        provider_metadata: None,
                    });
                }
                response.content = new_blocks;
            }
        }

        match response.stop_reason {
            StopReason::EndTurn | StopReason::StopSequence => {
                // LLM is done — extract text and save
                let text = response.text();

                // Parse reply directives from the response text
                let (cleaned_text, parsed_directives) =
                    crate::reply_directives::parse_directives(&text);
                let text = cleaned_text;

                // NO_REPLY / [SILENT]: agent intentionally chose not to reply.
                // [SILENT] must not be stored literally — it reinforces silence in future turns.
                if is_silent_token(&text) || parsed_directives.silent {
                    debug!(agent = %manifest.name, "Agent chose NO_REPLY/silent — silent completion");
                    session
                        .messages
                        .push(Message::assistant("[no reply needed]".to_string()));
                    memory
                        .save_session_async(session)
                        .await
                        .map_err(|e| FreecoError::Memory(e.to_string()))?;
                    return Ok(AgentLoopResult {
                        served_by_fallback: None,
                        response: String::new(),
                        total_usage,
                        iterations: iteration + 1,
                        cost_usd: None,
                        silent: true,
                        directives: freeco_types::message::ReplyDirectives {
                            reply_to: parsed_directives.reply_to,
                            current_thread: parsed_directives.current_thread,
                            silent: true,
                        },
                    });
                }

                // One-shot retry: if the LLM returns empty text with no tool use,
                // try once more before accepting the empty result.
                // Triggers on first call OR when input_tokens=0 (silently failed request).
                if text.trim().is_empty()
                    && response.tool_calls.is_empty()
                    && !response.has_any_content()
                {
                    let is_silent_failure =
                        response.usage.input_tokens == 0 && response.usage.output_tokens == 0;
                    if iteration == 0 || is_silent_failure {
                        warn!(
                            agent = %manifest.name,
                            iteration,
                            input_tokens = response.usage.input_tokens,
                            output_tokens = response.usage.output_tokens,
                            silent_failure = is_silent_failure,
                            "Empty response, retrying once"
                        );
                        // Re-validate messages before retry — the history may have
                        // broken tool_use/tool_result pairs that caused the failure.
                        if is_silent_failure {
                            messages = crate::session_repair::validate_and_repair(&messages);
                        }
                        messages.push(Message::assistant("[no response]".to_string()));
                        messages.push(Message::user("Please provide your response.".to_string()));
                        continue;
                    }
                }

                // Guard against empty response — covers both iteration 0 and post-tool cycles.
                // Use accumulated_text from intermediate tool_use iterations as fallback.
                let text = if text.trim().is_empty() {
                    if !accumulated_text.is_empty() {
                        debug!(
                            agent = %manifest.name,
                            accumulated_len = accumulated_text.len(),
                            "Using accumulated text from intermediate tool_use iterations"
                        );
                        accumulated_text.clone()
                    } else {
                        warn!(
                            agent = %manifest.name,
                            iteration,
                            input_tokens = total_usage.input_tokens,
                            output_tokens = total_usage.output_tokens,
                            messages_count = messages.len(),
                            "Empty response from LLM — guard activated"
                        );
                        if any_tools_executed {
                            "[Task completed — the agent executed tools but did not produce a text summary.]".to_string()
                        } else {
                            "[The model returned an empty response. This usually means the model is overloaded, the context is too large, or the API key lacks credits. Try again or check /status.]".to_string()
                        }
                    }
                } else {
                    text
                };
                // Phantom action detection: if the LLM claims it performed a
                // channel action (send, post, email, etc.) but never actually
                // called the corresponding tool, re-prompt once to force real
                // tool usage instead of hallucinated completion.
                let text = if !any_tools_executed
                    && iteration == 0
                    && phantom_action_detected(&text)
                {
                    warn!(agent = %manifest.name, "Phantom action detected — re-prompting for real tool use");
                    messages.push(Message::assistant(text));
                    messages.push(Message::user(
                        "[System: You claimed to perform an action but did not call any tools. \
                         You must use the appropriate tool (e.g., channel_send, web_fetch, file_write) \
                         to actually perform the action. Do not claim completion without executing tools.]"
                    ));
                    continue;
                } else {
                    text
                };

                final_response = text.clone();
                // Issue #1098: persist Thinking blocks alongside the text so
                // reasoning models retain state across turns.  When the
                // response carries any Thinking content (Anthropic extended
                // thinking, Gemini 2.5 thought signatures, DeepSeek-R1/Qwen3
                // `reasoning_content`, MiniMax inline `<think>`), save the
                // full content blocks; otherwise fall back to the legacy
                // Text shape so existing sessions/snapshots stay readable.
                let assistant_msg =
                    build_assistant_message_preserving_thinking(&response.content, &text);
                session.messages.push(assistant_msg);

                // Prune NO_REPLY heartbeat turns to save context budget
                crate::session_repair::prune_heartbeat_turns(&mut session.messages, 10);

                // Save session
                memory
                    .save_session_async(session)
                    .await
                    .map_err(|e| FreecoError::Memory(e.to_string()))?;

                // Remember this interaction (with embedding if available)
                let interaction_text = format!(
                    "User asked: {}\nI responded: {}",
                    user_message, final_response
                );
                if guest_run {
                    // Nothing kept: see `guest_run`.
                } else if let Some(emb) = embedding_driver {
                    match crate::embedding::embed_one_within(
                        emb,
                        &interaction_text,
                        crate::embedding::RECALL_EMBED_BUDGET,
                    )
                    .await
                    {
                        Ok(vec) => {
                            let _ = memory
                                .remember_with_embedding_async(
                                    session.agent_id,
                                    &interaction_text,
                                    MemorySource::Conversation,
                                    "episodic",
                                    HashMap::new(),
                                    Some(&vec),
                                )
                                .await;
                        }
                        Err(e) => {
                            warn!("Embedding for remember failed: {e}");
                            let _ = memory
                                .remember(
                                    session.agent_id,
                                    &interaction_text,
                                    MemorySource::Conversation,
                                    "episodic",
                                    HashMap::new(),
                                )
                                .await;
                        }
                    }
                } else {
                    let _ = memory
                        .remember(
                            session.agent_id,
                            &interaction_text,
                            MemorySource::Conversation,
                            "episodic",
                            HashMap::new(),
                        )
                        .await;
                }

                // Notify phase: Done
                if let Some(cb) = on_phase {
                    cb(LoopPhase::Done);
                }

                info!(
                    agent = %manifest.name,
                    iterations = iteration + 1,
                    tokens = total_usage.total(),
                    "Agent loop completed"
                );

                // Fire AgentLoopEnd hook
                if let Some(hook_reg) = hooks {
                    let ctx = crate::hooks::HookContext {
                        agent_name: &manifest.name,
                        agent_id: agent_id_str.as_str(),
                        event: freeco_types::agent::HookEvent::AgentLoopEnd,
                        data: serde_json::json!({
                            "iterations": iteration + 1,
                            "response_length": final_response.len(),
                        }),
                    };
                    let _ = hook_reg.fire(&ctx);
                }

                return Ok(AgentLoopResult {
                    response: final_response,
                    total_usage,
                    iterations: iteration + 1,
                    cost_usd: None,
                    silent: false,
                    directives: Default::default(),
                    served_by_fallback: None,
                });
            }
            StopReason::ToolUse => {
                // Reset MaxTokens continuation counter on tool use
                consecutive_max_tokens = 0;
                any_tools_executed = true;

                // Capture any text content from this tool_use turn — the LLM may
                // produce text alongside tool calls (e.g., a message to the user
                // before calling memory_store). Without this, the text is lost if
                // the next iteration returns EndTurn with empty text.
                let intermediate_text = response.text();
                if !intermediate_text.trim().is_empty() {
                    if !accumulated_text.is_empty() {
                        accumulated_text.push_str("\n\n");
                    }
                    accumulated_text.push_str(intermediate_text.trim());
                }

                // Execute tool calls
                let assistant_blocks = response.content.clone();

                // Add assistant message with tool use blocks
                session.messages.push(Message {
                    role: Role::Assistant,
                    content: MessageContent::Blocks(assistant_blocks.clone()),
                    ..Default::default()
                });
                messages.push(Message {
                    role: Role::Assistant,
                    content: MessageContent::Blocks(assistant_blocks),
                    ..Default::default()
                });

                // Build allowed tool names list for capability enforcement
                let allowed_tool_names: Vec<String> =
                    available_tools.iter().map(|t| t.name.clone()).collect();
                let caller_id_str = session.agent_id.to_string();
                // Allowances ("Allow for this conversation") are scoped to
                // this session, so the gate needs its id.
                let caller_session_str = session.id.0.to_string();

                // Execute each tool call with loop guard, timeout, and truncation
                let mut tool_result_blocks = Vec::new();
                let calls = deduplicate_tool_calls(&response);
                let call_inputs: HashMap<String, serde_json::Value> = calls
                    .iter()
                    .map(|c| (c.id.clone(), c.input.clone()))
                    .collect();
                let mut parked_on: Option<String> = None;
                for (call_idx, tool_call) in calls.iter().copied().enumerate() {
                    // Loop guard check
                    let verdict = loop_guard.check(&tool_call.name, &tool_call.input);
                    match &verdict {
                        LoopGuardVerdict::CircuitBreak(msg) => {
                            warn!(tool = %tool_call.name, "Circuit breaker triggered");
                            // Save session before bailing
                            if let Err(e) = memory.save_session_async(session).await {
                                warn!("Failed to save session on circuit break: {e}");
                            }
                            // Fire AgentLoopEnd hook on circuit break
                            if let Some(hook_reg) = hooks {
                                let ctx = crate::hooks::HookContext {
                                    agent_name: &manifest.name,
                                    agent_id: agent_id_str.as_str(),
                                    event: freeco_types::agent::HookEvent::AgentLoopEnd,
                                    data: serde_json::json!({
                                        "reason": "circuit_break",
                                        "error": msg.as_str(),
                                    }),
                                };
                                let _ = hook_reg.fire(&ctx);
                            }
                            return Err(FreecoError::Internal(msg.clone()));
                        }
                        LoopGuardVerdict::Block(msg) => {
                            warn!(tool = %tool_call.name, "Tool call blocked by loop guard");
                            tool_result_blocks.push(ContentBlock::ToolResult {
                                tool_use_id: tool_call.id.clone(),
                                tool_name: tool_call.name.clone(),
                                content: msg.clone(),
                                is_error: true,
                            });
                            continue;
                        }
                        _ => {} // Allow or Warn — proceed with execution
                    }

                    // Polling the same thing again: wait first, longer each
                    // time, but never past the turn's time budget.
                    if let Some(ms) = loop_guard.get_poll_backoff(&tool_call.name, &tool_call.input)
                    {
                        let mut wait = Duration::from_millis(ms);
                        if let Some(left) = turn_budget.time_left() {
                            wait = wait.min(left);
                        }
                        debug!(tool = %tool_call.name, wait_ms = wait.as_millis() as u64, "Poll backoff");
                        tokio::time::sleep(wait).await;
                    }

                    debug!(tool = %tool_call.name, id = %tool_call.id, "Executing tool");

                    // Notify phase: ToolUse
                    if let Some(cb) = on_phase {
                        let sanitized: String = tool_call
                            .name
                            .chars()
                            .filter(|c| !c.is_control())
                            .take(64)
                            .collect();
                        cb(LoopPhase::ToolUse {
                            tool_name: sanitized,
                        });
                    }

                    // Fire BeforeToolCall hook (can block execution)
                    if let Some(hook_reg) = hooks {
                        let ctx = crate::hooks::HookContext {
                            agent_name: &manifest.name,
                            agent_id: &caller_id_str,
                            event: freeco_types::agent::HookEvent::BeforeToolCall,
                            data: serde_json::json!({
                                "tool_name": &tool_call.name,
                                "input": &tool_call.input,
                            }),
                        };
                        if let Err(reason) = hook_reg.fire(&ctx) {
                            tool_result_blocks.push(ContentBlock::ToolResult {
                                tool_use_id: tool_call.id.clone(),
                                tool_name: tool_call.name.clone(),
                                content: format!(
                                    "Hook blocked tool '{}': {}",
                                    tool_call.name, reason
                                ),
                                is_error: true,
                            });
                            continue;
                        }
                    }

                    // Resolve effective exec policy (per-agent override or global)
                    let effective_exec_policy = manifest.exec_policy.as_ref();

                    // Timeout-wrapped execution. `tool_timeout_for` returns None
                    // when the operator disabled the timeout (issue #1125).
                    let timeout_opt = tool_timeout_for(&tool_call.name);
                    // Any human approval is asked for first, outside the
                    // deadline: a person may take longer to answer than the
                    // tool is allowed to run.
                    // An approval nobody answers in time parks the turn
                    // instead of holding it for hours.
                    let refused = match wait_for_approval(
                        tool_runner::approve_before_deadline(
                            &tool_call.id,
                            &tool_call.name,
                            &tool_call.input,
                            kernel.as_ref(),
                            Some(&allowed_tool_names),
                            Some(&caller_id_str),
                            Some(&caller_session_str),
                            effective_exec_policy,
                        ),
                        turn_budget.approval_park(),
                    )
                    .await
                    {
                        ApprovalWait::Done(refused) => refused,
                        ApprovalWait::Parked => {
                            warn!(tool = %tool_call.name, "Approval not answered in time, parking the turn");
                            tool_result_blocks.push(parked_tool_result(
                                &tool_call.id,
                                &tool_call.name,
                                true,
                            ));
                            for rest in calls.iter().skip(call_idx + 1) {
                                tool_result_blocks
                                    .push(parked_tool_result(&rest.id, &rest.name, false));
                            }
                            parked_on = Some(tool_call.name.clone());
                            break;
                        }
                    };
                    // Emergency stop: a tool approved while stopped does not run,
                    // and one running when the stop is engaged is dropped.
                    if let Some(latch) = &estop {
                        latch.check()?;
                    }
                    let exec_fut = unless_halted(
                        estop.as_deref(),
                        tool_runner::run_approved(
                            &tool_call.id,
                            tool_runner::execute_tool(
                                &tool_call.id,
                                &tool_call.name,
                                &tool_call.input,
                                kernel.as_ref(),
                                Some(&allowed_tool_names),
                                Some(&caller_id_str),
                                Some(&caller_session_str),
                                skill_registry,
                                mcp_connections,
                                web_ctx,
                                browser_ctx,
                                if hand_allowed_env.is_empty() {
                                    None
                                } else {
                                    Some(&hand_allowed_env)
                                },
                                workspace_root,
                                media_engine,
                                effective_exec_policy,
                                tts_engine,
                                docker_config,
                                process_manager,
                            ),
                        ),
                    );
                    let result = match (refused, timeout_opt) {
                        (Some(refused), _) => refused,
                        (None, Some(timeout)) => {
                            let timeout_secs = timeout.as_secs();
                            match tokio::time::timeout(timeout, exec_fut).await {
                                Ok(result) => result?,
                                Err(_) => {
                                    warn!(tool = %tool_call.name, "Tool execution timed out after {}s", timeout_secs);
                                    freeco_types::tool::ToolResult {
                                        tool_use_id: tool_call.id.clone(),
                                        content: timeout_message(&tool_call.name, timeout_secs),
                                        is_error: true,
                                    }
                                }
                            }
                        }
                        (None, None) => exec_fut.await?,
                    };

                    // Fire AfterToolCall hook
                    if let Some(hook_reg) = hooks {
                        let ctx = crate::hooks::HookContext {
                            agent_name: &manifest.name,
                            agent_id: caller_id_str.as_str(),
                            event: freeco_types::agent::HookEvent::AfterToolCall,
                            data: serde_json::json!({
                                "tool_name": &tool_call.name,
                                "result": &result.content,
                                "is_error": result.is_error,
                            }),
                        };
                        let _ = hook_reg.fire(&ctx);
                    }

                    // Dynamic truncation based on context budget (replaces flat MAX_TOOL_RESULT_CHARS)
                    let content = truncate_tool_result_dynamic(&result.content, &context_budget);

                    // Append warning if verdict was Warn
                    let mut final_content = if let LoopGuardVerdict::Warn(ref warn_msg) = verdict {
                        format!("{content}\n\n[LOOP GUARD] {warn_msg}")
                    } else {
                        content
                    };
                    // Same call, same result again: say so. After a few
                    // repeats the guard blocks the next identical call.
                    if let Some(repeat_msg) = loop_guard.record_outcome(
                        &tool_call.name,
                        &tool_call.input,
                        &result.content,
                    ) {
                        final_content.push_str(&format!("\n\n[LOOP GUARD] {repeat_msg}"));
                    }

                    tool_result_blocks.push(ContentBlock::ToolResult {
                        tool_use_id: result.tool_use_id,
                        tool_name: tool_call.name.clone(),
                        content: final_content,
                        is_error: result.is_error,
                    });
                }

                append_tool_error_guidance(&mut tool_result_blocks);

                // Detect approval denials and inject guidance to prevent infinite retry loops
                let denial_count = tool_result_blocks
                    .iter()
                    .filter(|b| {
                        matches!(b, ContentBlock::ToolResult { content, is_error: true, .. }
                        if content.contains("requires human approval and was denied"))
                    })
                    .count();
                if denial_count > 0 {
                    tool_result_blocks.push(ContentBlock::Text {
                        text: approval_denied_notice(denial_count),
                        provider_metadata: None,
                    });
                }

                // Detect tool errors and inject guidance to prevent fabrication
                let error_count = tool_result_blocks
                    .iter()
                    .filter(|b| matches!(b, ContentBlock::ToolResult { is_error: true, .. }))
                    .count();
                let non_denial_errors = error_count.saturating_sub(denial_count);
                if non_denial_errors > 0 {
                    tool_result_blocks.push(ContentBlock::Text {
                        text: format!(
                            "[System: {} tool(s) returned errors. Report the error honestly \
                             to the user. Do NOT fabricate results or pretend the tool succeeded. \
                             If a search or fetch failed, tell the user it failed and suggest \
                             alternatives instead of making up data.]",
                            non_denial_errors
                        ),
                        provider_metadata: None,
                    });
                }

                // Count failures per step; near the budget, tell the agent
                // to wrap up.
                let failure_stop = if parked_on.is_none() {
                    turn_budget.record_results(&tool_result_blocks, &call_inputs)
                } else {
                    None
                };
                if parked_on.is_none() && failure_stop.is_none() {
                    if let Some(note) = turn_budget.near_limit_note(total_usage.input_tokens) {
                        tool_result_blocks.push(ContentBlock::Text {
                            text: note,
                            provider_metadata: None,
                        });
                    }
                }

                // Add tool results as a user message (Anthropic API requirement)
                let tool_results_msg = Message {
                    role: Role::User,
                    content: MessageContent::Blocks(tool_result_blocks.clone()),
                    ..Default::default()
                };
                session.messages.push(tool_results_msg.clone());
                messages.push(tool_results_msg);

                // Interim save after tool execution to prevent data loss on crash
                if let Err(e) = memory.save_session_async(session).await {
                    warn!("Failed to interim-save session: {e}");
                }

                // A parked approval or a step that keeps failing ends the
                // turn with a question for the owner.
                let early_stop = match (parked_on, failure_stop) {
                    (Some(tool_name), _) => Some((
                        "approval_parked",
                        crate::turn_budget::parked_message(&tool_name),
                    )),
                    (None, Some(text)) => Some(("step_failures", text)),
                    (None, None) => None,
                };
                if let Some((reason, text)) = early_stop {
                    return Ok(end_turn_early(
                        reason,
                        text,
                        session,
                        memory,
                        manifest,
                        &agent_id_str,
                        hooks,
                        on_phase,
                        total_usage,
                        iteration + 1,
                    )
                    .await);
                }
            }
            StopReason::MaxTokens => {
                consecutive_max_tokens += 1;
                if consecutive_max_tokens >= MAX_CONTINUATIONS {
                    // Return partial response instead of continuing forever
                    let text = response.text();
                    let text = if text.trim().is_empty() {
                        "[Partial response — token limit reached with no text output.]".to_string()
                    } else {
                        text
                    };
                    // Issue #1148: preserve Thinking / RedactedThinking blocks
                    // present in the response so reasoning state survives
                    // MaxTokens truncation — same as the EndTurn branch.
                    let assistant_msg =
                        build_assistant_message_preserving_thinking(&response.content, &text);
                    session.messages.push(assistant_msg);
                    if let Err(e) = memory.save_session_async(session).await {
                        warn!("Failed to save session on max continuations: {e}");
                    }
                    warn!(
                        iteration,
                        consecutive_max_tokens,
                        "Max continuations reached, returning partial response"
                    );
                    // Fire AgentLoopEnd hook
                    if let Some(hook_reg) = hooks {
                        let ctx = crate::hooks::HookContext {
                            agent_name: &manifest.name,
                            agent_id: agent_id_str.as_str(),
                            event: freeco_types::agent::HookEvent::AgentLoopEnd,
                            data: serde_json::json!({
                                "iterations": iteration + 1,
                                "reason": "max_continuations",
                            }),
                        };
                        let _ = hook_reg.fire(&ctx);
                    }
                    return Ok(AgentLoopResult {
                        served_by_fallback: None,
                        response: text,
                        total_usage,
                        iterations: iteration + 1,
                        cost_usd: None,
                        silent: false,
                        directives: Default::default(),
                    });
                }
                // Model hit token limit — add partial response and continue.
                // Issue #1148: preserve full response content (Thinking,
                // RedactedThinking, etc.) so reasoning state is not dropped
                // when continuing across the token-limit boundary.
                let text = response.text();
                let assistant_msg =
                    build_assistant_message_preserving_thinking(&response.content, &text);
                session.messages.push(assistant_msg.clone());
                messages.push(assistant_msg);
                session.messages.push(Message::user("Please continue."));
                messages.push(Message::user("Please continue."));
                warn!(iteration, "Max tokens hit, continuing");
            }
        }
    }

    // Save session before failing so conversation history is preserved
    if let Err(e) = memory.save_session_async(session).await {
        warn!("Failed to save session on max iterations: {e}");
    }

    // Fire AgentLoopEnd hook on max iterations exceeded
    if let Some(hook_reg) = hooks {
        let ctx = crate::hooks::HookContext {
            agent_name: &manifest.name,
            agent_id: agent_id_str.as_str(),
            event: freeco_types::agent::HookEvent::AgentLoopEnd,
            data: serde_json::json!({
                "reason": "max_iterations_exceeded",
                "iterations": max_iterations,
            }),
        };
        let _ = hook_reg.fire(&ctx);
    }

    Err(FreecoError::MaxIterationsExceeded(max_iterations))
}

/// Is this message something the user said, as opposed to a tool result
/// (which also travels with the user role)?
pub(crate) fn is_user_turn(m: &Message) -> bool {
    if m.role != Role::User {
        return false;
    }
    match &m.content {
        MessageContent::Text(t) => !t.trim().is_empty(),
        MessageContent::Blocks(blocks) => blocks
            .iter()
            .any(|b| matches!(b, ContentBlock::Text { text, .. } if !text.trim().is_empty())),
    }
}

/// How many leading messages to drop so that only the last `max_turns`
/// turns reach the model. `0` means keep everything.
///
/// A turn is one thing the user said plus everything that followed it: the
/// agent's tool calls, their results, its reply. The cap counted raw messages,
/// and every tool call is two of them, so a single answer with nine tool
/// calls pushed the request it answered out of the window -- the next message
/// ("build it and test") arrived without the conversation it referred to, and
/// the agent said, truthfully, that it had no context. Cutting only where the
/// user spoke keeps a request and its steps together.
///
/// This shapes what is sent, not what is stored: the saved conversation keeps
/// every message.
pub(crate) fn turn_trim_count(messages: &[Message], max_turns: usize) -> usize {
    if max_turns == 0 {
        return 0;
    }
    let starts: Vec<usize> = messages
        .iter()
        .enumerate()
        .filter(|(_, m)| is_user_turn(m))
        .map(|(i, _)| i)
        .collect();
    if starts.len() <= max_turns {
        return 0;
    }
    starts[starts.len() - max_turns]
}

/// Run every message in a request through the gateway.
///
/// Returns the masked request, or the reason it was refused. Tool definitions
/// and system prompts are scanned along with user text: a key pasted into a
/// system prompt leaves the machine exactly as readily as one in a message.
fn mask_request(
    gw: &freeco_datagateway::DataGateway,
    mut request: CompletionRequest,
) -> Result<(CompletionRequest, freeco_datagateway::Report), String> {
    let mut total = freeco_datagateway::Report {
        masked: 0,
        allowed: 0,
        kinds: Vec::new(),
    };
    let mut mask = |text: &mut String| -> Result<(), String> {
        let (masked, report) = gw.process_outbound(text).map_err(|e| e.to_string())?;
        if masked != *text {
            *text = masked;
        }
        total.masked += report.masked;
        total.allowed += report.allowed;
        for kind in report.kinds {
            if !total.kinds.contains(&kind) {
                total.kinds.push(kind);
            }
        }
        Ok(())
    };
    // The system prompt carries injected context -- memory, the conversation
    // summary -- so a key the user pasted earlier can reach it.
    if let Some(system) = request.system.as_mut() {
        mask(system)?;
    }
    for message in &mut request.messages {
        match &mut message.content {
            MessageContent::Text(text) => mask(text)?,
            // Structured messages are where tool results and attachments live.
            // Scanning only plain-text messages let a key read from a file, or
            // returned by a tool, go out untouched.
            MessageContent::Blocks(blocks) => {
                for block in blocks.iter_mut() {
                    match block {
                        ContentBlock::Text { text, .. } => mask(text)?,
                        ContentBlock::ToolResult { content, .. } => mask(content)?,
                        ContentBlock::ToolUse { input, .. } => {
                            for_each_json_string(input, &mut mask)?
                        }
                        _ => {}
                    }
                }
            }
        }
    }
    Ok((request, total))
}

/// Apply `f` to every string inside a JSON value, keys excluded.
///
/// Walks the value rather than editing its serialised text: a restored value
/// containing a quote or a backslash would otherwise produce invalid JSON.
fn for_each_json_string(
    value: &mut serde_json::Value,
    f: &mut dyn FnMut(&mut String) -> Result<(), String>,
) -> Result<(), String> {
    match value {
        serde_json::Value::String(s) => f(s),
        serde_json::Value::Array(items) => {
            for item in items {
                for_each_json_string(item, f)?;
            }
            Ok(())
        }
        serde_json::Value::Object(map) => {
            for (_, v) in map.iter_mut() {
                for_each_json_string(v, f)?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

/// Put the real values back into a provider's reply.
///
/// Text, because models echo their input and the user would otherwise read
/// their own data back as placeholders. Tool-call arguments too: a model that
/// was shown `FRECO_REDACTED_…` for an address or a key passes that placeholder
/// to the tool, and the tool has to act on the real value or it fails.
fn restore_response(gw: &freeco_datagateway::DataGateway, response: &mut CompletionResponse) {
    fn restore_json(gw: &freeco_datagateway::DataGateway, input: &mut serde_json::Value) {
        let _ = for_each_json_string(input, &mut |s: &mut String| -> Result<(), String> {
            if let Ok(restored) = gw.process_inbound(s) {
                *s = restored;
            }
            Ok(())
        });
    }
    for block in &mut response.content {
        match block {
            ContentBlock::Text { text, .. } => {
                if let Ok(restored) = gw.process_inbound(text) {
                    *text = restored;
                }
            }
            ContentBlock::ToolUse { input, .. } => restore_json(gw, input),
            _ => {}
        }
    }
    for call in &mut response.tool_calls {
        restore_json(gw, &mut call.input);
    }
}

/// Replace known secrets and key patterns in the reply's text blocks
/// (`secret_redact`). Tool-call arguments are left alone: a tool may need a
/// real value, and file writes that would store one are refused by the tool
/// runner instead.
fn redact_response_text(response: &mut CompletionResponse, known: &[(String, String)]) {
    for block in &mut response.content {
        if let ContentBlock::Text { text, .. } = block {
            let clean = match crate::secret_redact::redact(text, known) {
                std::borrow::Cow::Owned(clean) => Some(clean),
                std::borrow::Cow::Borrowed(_) => None,
            };
            if let Some(clean) = clean {
                *text = clean;
            }
        }
    }
}

/// Is this the kind of failure another model could plausibly succeed at?
///
/// A rate limit or a used-up allowance (RateLimit, Billing) moves down the
/// chain. The chain only ever holds models the owner configured, and the case
/// it exists for is exactly this one: a Claude subscription that has hit its
/// limit for the next few hours should hand over to GLM or Nemotron, not stop
/// the agent until the limit resets. Excluding these had made every
/// subscription limit a hard failure.
///
/// Auth stays excluded: a wrong or revoked key is fixed by the owner, and
/// working around it would hide that it is broken.
///
/// Shared by the streaming and non-streaming paths so they cannot drift apart
/// again -- they had, and the streaming one is the path the dashboard uses.
/// Seconds before the one retry of a request that never reached the provider.
const CONNECT_RETRY_DELAY_SECS: u64 = 2;

/// The request never reached the provider: no connection, no DNS. Nothing
/// was sent or streamed, so trying again cannot duplicate anything.
fn is_connect_failure(raw: &str) -> bool {
    let lower = raw.to_lowercase();
    lower.contains("error sending request")
        || lower.contains("dns error")
        || lower.contains("connection refused")
}

pub fn should_try_fallback(category: llm_errors::LlmErrorCategory) -> bool {
    matches!(
        category,
        llm_errors::LlmErrorCategory::ModelNotFound
            | llm_errors::LlmErrorCategory::Timeout
            | llm_errors::LlmErrorCategory::Overloaded
            | llm_errors::LlmErrorCategory::ContextOverflow
            | llm_errors::LlmErrorCategory::RateLimit
            | llm_errors::LlmErrorCategory::Billing
    )
}

/// `driver` wrapped with the emergency stop, when there is one.
fn with_latch(
    driver: Arc<dyn LlmDriver>,
    latch: Option<&Arc<crate::estop::EmergencyStop>>,
) -> Arc<dyn LlmDriver> {
    match latch {
        Some(latch) => crate::drivers::latched::LatchedDriver::wrap(driver, Arc::clone(latch)),
        None => driver,
    }
}

/// Run `fut` unless the emergency stop is or becomes engaged; with no latch
/// it simply runs.
async fn unless_halted<F: std::future::Future>(
    latch: Option<&crate::estop::EmergencyStop>,
    fut: F,
) -> FreecoResult<F::Output> {
    match latch {
        Some(latch) => latch.guard(fut).await,
        None => Ok(fut.await),
    }
}

/// Call an LLM driver with automatic retry on rate-limit and overload errors.
///
/// Uses the `llm_errors` classifier for smart error handling and the
/// `ProviderCooldown` circuit breaker to prevent request storms.
///
/// When the primary model returns a `ModelNotFound` error and `fallback_models`
/// is non-empty, each fallback is tried in order before propagating the error.
async fn call_with_retry(
    driver: &dyn LlmDriver,
    request: CompletionRequest,
    provider: Option<&str>,
    cooldown: Option<&ProviderCooldown>,
    fallback_models: &[FallbackModel],
    // Set to `provider/model` when a fallback answered instead of the primary,
    // so the caller can tell the user which model actually replied. Left
    // untouched on the normal path.
    served_by: &mut Option<String>,
    // The emergency stop. Fallback drivers are created here, not through
    // the kernel, so each one is wrapped with it too.
    latch: Option<&Arc<crate::estop::EmergencyStop>>,
) -> FreecoResult<crate::llm_driver::CompletionResponse> {
    // Check circuit breaker before calling
    if let (Some(provider), Some(cooldown)) = (provider, cooldown) {
        match cooldown.check(provider) {
            CooldownVerdict::Reject {
                reason,
                retry_after_secs,
            } => {
                return Err(FreecoError::LlmDriver(format!(
                    "Provider '{provider}' is in cooldown ({reason}). Retry in {retry_after_secs}s."
                )));
            }
            CooldownVerdict::AllowProbe => {
                debug!(provider, "Allowing probe request through circuit breaker");
            }
            CooldownVerdict::Allow => {}
        }
    }

    let mut last_error = None;

    for attempt in 0..=MAX_RETRIES {
        match driver.complete(request.clone()).await {
            Ok(response) => {
                // Record success with circuit breaker
                if let (Some(provider), Some(cooldown)) = (provider, cooldown) {
                    cooldown.record_success(provider);
                }
                return Ok(response);
            }
            // The emergency stop: not an error to retry or fall back from.
            Err(LlmError::Halted) => return Err(FreecoError::Halted),
            Err(LlmError::RateLimited { retry_after_ms }) => {
                if attempt == MAX_RETRIES {
                    if let (Some(provider), Some(cooldown)) = (provider, cooldown) {
                        cooldown.record_failure(provider, false);
                    }
                    return Err(FreecoError::LlmDriver(format!(
                        "Rate limited after {} retries",
                        MAX_RETRIES
                    )));
                }
                let delay = std::cmp::max(retry_after_ms, BASE_RETRY_DELAY_MS * 2u64.pow(attempt));
                warn!(
                    attempt,
                    delay_ms = delay,
                    "Rate limited, retrying after delay"
                );
                tokio::time::sleep(std::time::Duration::from_millis(delay)).await;
                last_error = Some("Rate limited".to_string());
            }
            Err(LlmError::Overloaded { retry_after_ms }) => {
                if attempt == MAX_RETRIES {
                    if let (Some(provider), Some(cooldown)) = (provider, cooldown) {
                        cooldown.record_failure(provider, false);
                    }
                    return Err(FreecoError::LlmDriver(format!(
                        "Model overloaded after {} retries",
                        MAX_RETRIES
                    )));
                }
                let delay = std::cmp::max(retry_after_ms, BASE_RETRY_DELAY_MS * 2u64.pow(attempt));
                warn!(
                    attempt,
                    delay_ms = delay,
                    "Model overloaded, retrying after delay"
                );
                tokio::time::sleep(std::time::Duration::from_millis(delay)).await;
                last_error = Some("Overloaded".to_string());
            }
            Err(e) => {
                // Use classifier for smarter error handling
                let raw_error = e.to_string();
                let status = match &e {
                    LlmError::Api { status, .. } => Some(*status),
                    _ => None,
                };
                let classified = llm_errors::classify_error(&raw_error, status);
                warn!(
                    category = ?classified.category,
                    retryable = classified.is_retryable,
                    raw = %raw_error,
                    "LLM error classified: {}",
                    classified.sanitized_message
                );

                // The connection itself failed (network down for a moment, DNS
                // gone): nothing reached the provider, so trying the same model
                // once more cannot duplicate anything. A brief blip used to end
                // the turn with "error sending request".
                if attempt == 0 && is_connect_failure(&raw_error) {
                    warn!("Could not reach the model provider, retrying once in 2s");
                    tokio::time::sleep(std::time::Duration::from_secs(CONNECT_RETRY_DELAY_SECS))
                        .await;
                    last_error = Some(raw_error);
                    continue;
                }

                if let (Some(provider), Some(cooldown)) = (provider, cooldown) {
                    cooldown.record_failure(provider, classified.is_billing);
                }

                // --- Fallback chain ---
                // Originally only ModelNotFound fell back (issue #845), which
                // meant a model that was configured but *unreachable* — a local
                // server that is not running, a provider outage, a prompt that
                // overflows this model's context — failed hard and the user saw
                // "I couldn't reach a language model" even though other working
                // models were configured. Any error that another model could
                // plausibly succeed at now triggers the chain, a reached limit
                // included; only Auth does not (see `should_try_fallback`).
                let should_fall_back = should_try_fallback(classified.category);
                if should_fall_back && !fallback_models.is_empty() {
                    warn!(
                        "Primary model failed ({:?}), trying {} fallback model(s)",
                        classified.category,
                        fallback_models.len()
                    );
                    for (fb_idx, fb) in fallback_models.iter().enumerate() {
                        let api_key = fb
                            .api_key_env
                            .as_deref()
                            .and_then(|env_name| std::env::var(env_name).ok());
                        let fb_config = DriverConfig {
                            provider: fb.provider.clone(),
                            api_key,
                            base_url: fb.base_url.clone(),
                            skip_permissions: true,
                            subprocess_timeout_secs: None,
                        };
                        let fb_driver = match crate::drivers::create_driver(&fb_config) {
                            Ok(d) => d,
                            Err(driver_err) => {
                                warn!(
                                    fallback_index = fb_idx,
                                    provider = %fb.provider,
                                    model = %fb.model,
                                    error = %driver_err,
                                    "Failed to create fallback driver, skipping"
                                );
                                continue;
                            }
                        };
                        // A fallback obeys the emergency stop like the
                        // primary: refused while engaged, dropped mid-call.
                        let fb_driver = with_latch(fb_driver, latch);
                        let mut fb_request = request.clone();
                        fb_request.model = fb.model.clone();
                        warn!(
                            fallback_index = fb_idx,
                            provider = %fb.provider,
                            model = %fb.model,
                            "Trying fallback model"
                        );
                        match fb_driver.complete(fb_request).await {
                            Ok(response) => {
                                info!(
                                    fallback_index = fb_idx,
                                    provider = %fb.provider,
                                    model = %fb.model,
                                    "Fallback model succeeded"
                                );
                                *served_by = Some(format!("{}/{}", fb.provider, fb.model));
                                return Ok(response);
                            }
                            // The emergency stop ends the chain.
                            Err(LlmError::Halted) => return Err(FreecoError::Halted),
                            Err(fb_err) => {
                                warn!(
                                    fallback_index = fb_idx,
                                    provider = %fb.provider,
                                    model = %fb.model,
                                    error = %fb_err,
                                    "Fallback model failed"
                                );
                            }
                        }
                    }
                    // All fallbacks exhausted — fall through to return the
                    // original ModelNotFound error below.
                }

                // Include raw error detail so dashboard users can debug
                let user_msg = if classified.category == llm_errors::LlmErrorCategory::Format {
                    format!("{} — raw: {}", classified.sanitized_message, raw_error)
                } else {
                    classified.sanitized_message
                };
                return Err(FreecoError::LlmDriver(user_msg));
            }
        }
    }

    Err(FreecoError::LlmDriver(
        last_error.unwrap_or_else(|| "Unknown error".to_string()),
    ))
}

/// Call an LLM driver in streaming mode with automatic retry on rate-limit and overload errors.
///
/// Uses the `llm_errors` classifier and `ProviderCooldown` circuit breaker.
///
/// When the primary model returns a `ModelNotFound` error and `fallback_models`
/// is non-empty, each fallback is tried in order before propagating the error.
async fn stream_with_retry(
    driver: &dyn LlmDriver,
    request: CompletionRequest,
    tx: mpsc::Sender<StreamEvent>,
    provider: Option<&str>,
    cooldown: Option<&ProviderCooldown>,
    fallback_models: &[FallbackModel],
    // The emergency stop; fallback drivers created here are wrapped with it.
    latch: Option<&Arc<crate::estop::EmergencyStop>>,
) -> FreecoResult<crate::llm_driver::CompletionResponse> {
    // Check circuit breaker before calling
    if let (Some(provider), Some(cooldown)) = (provider, cooldown) {
        match cooldown.check(provider) {
            CooldownVerdict::Reject {
                reason,
                retry_after_secs,
            } => {
                return Err(FreecoError::LlmDriver(format!(
                    "Provider '{provider}' is in cooldown ({reason}). Retry in {retry_after_secs}s."
                )));
            }
            CooldownVerdict::AllowProbe => {
                debug!(
                    provider,
                    "Allowing probe request through circuit breaker (stream)"
                );
            }
            CooldownVerdict::Allow => {}
        }
    }

    let mut last_error = None;

    for attempt in 0..=MAX_RETRIES {
        match driver.stream(request.clone(), tx.clone()).await {
            Ok(response) => {
                if let (Some(provider), Some(cooldown)) = (provider, cooldown) {
                    cooldown.record_success(provider);
                }
                return Ok(response);
            }
            // The emergency stop: not an error to retry or fall back from.
            Err(LlmError::Halted) => return Err(FreecoError::Halted),
            Err(LlmError::RateLimited { retry_after_ms }) => {
                if attempt == MAX_RETRIES {
                    if let (Some(provider), Some(cooldown)) = (provider, cooldown) {
                        cooldown.record_failure(provider, false);
                    }
                    return Err(FreecoError::LlmDriver(format!(
                        "Rate limited after {} retries",
                        MAX_RETRIES
                    )));
                }
                let delay = std::cmp::max(retry_after_ms, BASE_RETRY_DELAY_MS * 2u64.pow(attempt));
                warn!(
                    attempt,
                    delay_ms = delay,
                    "Rate limited (stream), retrying after delay"
                );
                tokio::time::sleep(std::time::Duration::from_millis(delay)).await;
                last_error = Some("Rate limited".to_string());
            }
            Err(LlmError::Overloaded { retry_after_ms }) => {
                if attempt == MAX_RETRIES {
                    if let (Some(provider), Some(cooldown)) = (provider, cooldown) {
                        cooldown.record_failure(provider, false);
                    }
                    return Err(FreecoError::LlmDriver(format!(
                        "Model overloaded after {} retries",
                        MAX_RETRIES
                    )));
                }
                let delay = std::cmp::max(retry_after_ms, BASE_RETRY_DELAY_MS * 2u64.pow(attempt));
                warn!(
                    attempt,
                    delay_ms = delay,
                    "Model overloaded (stream), retrying after delay"
                );
                tokio::time::sleep(std::time::Duration::from_millis(delay)).await;
                last_error = Some("Overloaded".to_string());
            }
            Err(e) => {
                let raw_error = e.to_string();
                let status = match &e {
                    LlmError::Api { status, .. } => Some(*status),
                    _ => None,
                };
                let classified = llm_errors::classify_error(&raw_error, status);
                warn!(
                    category = ?classified.category,
                    retryable = classified.is_retryable,
                    raw = %raw_error,
                    "LLM stream error classified: {}",
                    classified.sanitized_message
                );

                // The connection itself failed (network down for a moment, DNS
                // gone): nothing reached the provider, so trying the same model
                // once more cannot duplicate anything. A brief blip used to end
                // the turn with "error sending request".
                if attempt == 0 && is_connect_failure(&raw_error) {
                    warn!("Could not reach the model provider, retrying once in 2s");
                    tokio::time::sleep(std::time::Duration::from_secs(CONNECT_RETRY_DELAY_SECS))
                        .await;
                    last_error = Some(raw_error);
                    continue;
                }

                if let (Some(provider), Some(cooldown)) = (provider, cooldown) {
                    cooldown.record_failure(provider, classified.is_billing);
                }

                // --- Fallback chain (issue #845) ---
                // Uses the same predicate as the non-streaming path. These two
                // drifted apart: non-streaming grew Timeout, Overloaded and
                // ContextOverflow while this one still only caught
                // ModelNotFound, so an overloaded primary fell back in one mode
                // and failed hard in the other. The dashboard streams, so the
                // narrower of the two was the one users actually hit.
                if should_try_fallback(classified.category) && !fallback_models.is_empty() {
                    warn!(
                        "Primary model not found (stream), trying {} fallback model(s)",
                        fallback_models.len()
                    );
                    for (fb_idx, fb) in fallback_models.iter().enumerate() {
                        let api_key = fb
                            .api_key_env
                            .as_deref()
                            .and_then(|env_name| std::env::var(env_name).ok());
                        let fb_config = DriverConfig {
                            provider: fb.provider.clone(),
                            api_key,
                            base_url: fb.base_url.clone(),
                            skip_permissions: true,
                            subprocess_timeout_secs: None,
                        };
                        let fb_driver = match crate::drivers::create_driver(&fb_config) {
                            Ok(d) => d,
                            Err(driver_err) => {
                                warn!(
                                    fallback_index = fb_idx,
                                    provider = %fb.provider,
                                    model = %fb.model,
                                    error = %driver_err,
                                    "Failed to create fallback stream driver, skipping"
                                );
                                continue;
                            }
                        };
                        // A fallback obeys the emergency stop like the
                        // primary: refused while engaged, dropped mid-call.
                        let fb_driver = with_latch(fb_driver, latch);
                        let mut fb_request = request.clone();
                        fb_request.model = fb.model.clone();
                        warn!(
                            fallback_index = fb_idx,
                            provider = %fb.provider,
                            model = %fb.model,
                            "Trying fallback model (stream)"
                        );
                        match fb_driver.stream(fb_request, tx.clone()).await {
                            Ok(response) => {
                                info!(
                                    fallback_index = fb_idx,
                                    provider = %fb.provider,
                                    model = %fb.model,
                                    "Fallback model succeeded (stream)"
                                );
                                return Ok(response);
                            }
                            // The emergency stop ends the chain.
                            Err(LlmError::Halted) => return Err(FreecoError::Halted),
                            Err(fb_err) => {
                                warn!(
                                    fallback_index = fb_idx,
                                    provider = %fb.provider,
                                    model = %fb.model,
                                    error = %fb_err,
                                    "Fallback model failed (stream)"
                                );
                            }
                        }
                    }
                }

                let user_msg = if classified.category == llm_errors::LlmErrorCategory::Format {
                    format!("{} — raw: {}", classified.sanitized_message, raw_error)
                } else {
                    classified.sanitized_message
                };
                return Err(FreecoError::LlmDriver(user_msg));
            }
        }
    }

    Err(FreecoError::LlmDriver(
        last_error.unwrap_or_else(|| "Unknown error".to_string()),
    ))
}

/// Run the agent execution loop with streaming support.
///
/// Like `run_agent_loop`, but sends `StreamEvent`s to the provided channel
/// as tokens arrive from the LLM. Tool execution happens between LLM calls
/// and is not streamed.
#[allow(clippy::too_many_arguments)]
pub async fn run_agent_loop_streaming(
    manifest: &AgentManifest,
    user_message: &str,
    session: &mut Session,
    memory: &MemorySubstrate,
    driver: Arc<dyn LlmDriver>,
    available_tools: &[ToolDefinition],
    kernel: Option<Arc<dyn KernelHandle>>,
    stream_tx: mpsc::Sender<StreamEvent>,
    skill_registry: Option<&SkillRegistry>,
    mcp_connections: Option<&tokio::sync::Mutex<Vec<McpConnection>>>,
    web_ctx: Option<&WebToolsContext>,
    browser_ctx: Option<&crate::browser::BrowserManager>,
    embedding_driver: Option<&(dyn EmbeddingDriver + Send + Sync)>,
    workspace_root: Option<&Path>,
    on_phase: Option<&PhaseCallback>,
    media_engine: Option<&crate::media_understanding::MediaEngine>,
    tts_engine: Option<&crate::tts::TtsEngine>,
    docker_config: Option<&freeco_types::config::DockerSandboxConfig>,
    hooks: Option<&crate::hooks::HookRegistry>,
    context_window_tokens: Option<usize>,
    process_manager: Option<&crate::process_manager::ProcessManager>,
    user_content_blocks: Option<Vec<ContentBlock>>,
) -> FreecoResult<AgentLoopResult> {
    info!(agent = %manifest.name, "Starting streaming agent loop");

    // Emergency stop: nothing starts while it is engaged, and every model
    // call of this run is cancelled the moment it is engaged.
    let estop = crate::estop::latch_for(kernel.as_ref());
    if let Some(latch) = &estop {
        latch.check()?;
    }
    let driver: Arc<dyn LlmDriver> = match &estop {
        Some(latch) => crate::drivers::latched::LatchedDriver::wrap(driver, Arc::clone(latch)),
        None => driver,
    };

    // Extract hand-allowed env vars from manifest metadata (set by kernel for hand settings)
    let hand_allowed_env: Vec<String> = manifest
        .metadata
        .get("hand_allowed_env")
        .and_then(|v| serde_json::from_value(v.clone()).ok())
        .unwrap_or_default();

    // A guest's run (see the kernel's `guest` module) neither reads nor adds
    // to the agent's long-term memory: it holds the owner's and every other
    // person's conversations.
    let guest_run = is_guest_run(manifest);

    // Recall relevant memories — prefer vector similarity search when embedding driver is available
    let memories = if guest_run {
        Vec::new()
    } else if let Some(emb) =
        embedding_driver.filter(|_| crate::embedding::worth_embedding(user_message))
    {
        match crate::embedding::embed_one_within(
            emb,
            user_message,
            crate::embedding::RECALL_EMBED_BUDGET,
        )
        .await
        {
            Ok(query_vec) => {
                debug!("Using vector recall (streaming, dims={})", query_vec.len());
                memory
                    .recall_with_embedding_async(
                        user_message,
                        5,
                        Some(MemoryFilter {
                            agent_id: Some(session.agent_id),
                            ..Default::default()
                        }),
                        Some(&query_vec),
                    )
                    .await
                    .unwrap_or_default()
            }
            Err(e) => {
                warn!("Embedding recall failed (streaming), falling back to text search: {e}");
                memory
                    .recall(
                        user_message,
                        5,
                        Some(MemoryFilter {
                            agent_id: Some(session.agent_id),
                            ..Default::default()
                        }),
                    )
                    .await
                    .unwrap_or_default()
            }
        }
    } else {
        memory
            .recall(
                user_message,
                5,
                Some(MemoryFilter {
                    agent_id: Some(session.agent_id),
                    ..Default::default()
                }),
            )
            .await
            .unwrap_or_default()
    };

    // Fire BeforePromptBuild hook
    let agent_id_str = session.agent_id.0.to_string();
    if let Some(hook_reg) = hooks {
        let ctx = crate::hooks::HookContext {
            agent_name: &manifest.name,
            agent_id: agent_id_str.as_str(),
            event: freeco_types::agent::HookEvent::BeforePromptBuild,
            data: serde_json::json!({
                "system_prompt": &manifest.model.system_prompt,
                "user_message": user_message,
            }),
        };
        let _ = hook_reg.fire(&ctx);
    }

    // Build the system prompt — base prompt comes from kernel (prompt_builder),
    // we append recalled memories here since they are resolved at loop time.
    let mut system_prompt = manifest.model.system_prompt.clone();
    if !memories.is_empty() {
        let mem_pairs: Vec<(String, String)> = memories
            .iter()
            .map(|m| (String::new(), m.content.clone()))
            .collect();
        system_prompt.push_str("\n\n");
        system_prompt.push_str(&crate::prompt_builder::build_memory_section(&mem_pairs));
    }

    // Add the user message to session history.
    // When content blocks are provided (e.g. text + image from a channel),
    // combine them with the user text so the LLM sees the full multimodal turn.
    session
        .messages
        .push(build_user_turn_message(user_message, user_content_blocks));

    let llm_messages: Vec<Message> = history_for_model(&session.messages, manifest);

    // Strip Image blocks from session to prevent base64 bloat.
    // The LLM already received them via llm_messages above.
    for msg in session.messages.iter_mut() {
        if let MessageContent::Blocks(blocks) = &mut msg.content {
            let had_images = blocks
                .iter()
                .any(|b| matches!(b, ContentBlock::Image { .. }));
            if had_images {
                blocks.retain(|b| !matches!(b, ContentBlock::Image { .. }));
                if blocks.is_empty() {
                    blocks.push(ContentBlock::Text {
                        text: "[Image processed]".to_string(),
                        provider_metadata: None,
                    });
                }
            }
        }
    }

    // Keep the message before anything can fail. The conversation was saved
    // only once a reply was done, so a provider error, a refused request or
    // a pressed Stop took the user's message with it: it showed while typed,
    // was gone on reload, and the agent never knew it had been asked.
    if let Err(e) = memory.save_session_async(session).await {
        warn!(agent = %manifest.name, "Could not save the incoming message: {e}");
    }

    // Validate and repair session history (drop orphans, merge consecutive)
    let mut messages = crate::session_repair::validate_and_repair(&llm_messages);

    let mut total_usage = TokenUsage::default();
    let final_response;
    let mut accumulated_text = String::new();

    // Safety valve: trim excessively long message histories to prevent context overflow.
    // Per-agent cap: manifest override -> runtime default (issue #871).
    // The cap counts turns (what the user said plus everything that
    // followed), never raw messages, and is off by default: the whole
    // conversation is sent, and compaction near the context window keeps it
    // in size.
    let max_history = manifest.effective_max_history_messages();
    let trim_count = turn_trim_count(&messages, max_history);
    if trim_count > 0 {
        warn!(
            agent = %manifest.name,
            total_messages = messages.len(),
            trimming = trim_count,
            max_turns = max_history,
            "Trimming old messages to prevent context overflow (streaming)"
        );
        // What the trim drops is carried in the system prompt instead: the
        // user's words verbatim, the agent's replies in short. Dropping it
        // outright made a long chat forget its own start.
        let dropped: Vec<Message> = messages.drain(..trim_count).collect();
        if let Some(note) = crate::earlier_conversation::render(
            &dropped,
            context_window_tokens.unwrap_or(DEFAULT_CONTEXT_WINDOW),
        ) {
            system_prompt.push_str("\n\n");
            system_prompt.push_str(&note);
        }
        // Re-validate after trimming: the drain may have split a ToolUse/ToolResult
        // pair across the cut boundary, leaving orphaned blocks that cause the LLM
        // to return empty responses (input_tokens=0).
        messages = crate::session_repair::validate_and_repair(&messages);
        // Ensure history starts with a user turn: trimming may have left an
        // assistant turn at position 0, which strict providers (e.g. Gemini)
        // reject with INVALID_ARGUMENT on function-call turns.
        messages = crate::session_repair::ensure_starts_with_user(messages);
    }

    // Inject canonical context as the first user message (not in system prompt)
    // to keep the system prompt stable across turns for provider prompt caching.
    //
    // After the trim, not before it: inserted first, it was the oldest message
    // and so the first one the trim removed, which meant it reached the model
    // only in conversations short enough not to need it.
    if let Some(cc_msg) = manifest
        .metadata
        .get("canonical_context_msg")
        .and_then(|v| v.as_str())
    {
        if !cc_msg.is_empty() {
            messages.insert(0, Message::user(cc_msg));
        }
    }

    // Use autonomous config max_iterations if set, else default
    let max_iterations = manifest
        .autonomous
        .as_ref()
        .map(|a| a.max_iterations)
        .unwrap_or(MAX_ITERATIONS);

    // Initialize loop guard — scale circuit breaker for autonomous agents
    let loop_guard_config = {
        let mut cfg = LoopGuardConfig::default();
        if max_iterations > cfg.global_circuit_breaker {
            cfg.global_circuit_breaker = max_iterations * 3;
        }
        cfg
    };
    let mut loop_guard = LoopGuard::new(loop_guard_config);
    // Per-turn limits: input tokens, minutes, failures on one step, and how
    // long an approval may hold the turn.
    let mut turn_budget = TurnBudget::new(TurnLimits::from_quota(&manifest.resources));
    let mut consecutive_max_tokens: u32 = 0;

    // Build context budget from model's actual context window (or fallback to default)
    let ctx_window = context_window_tokens.unwrap_or(DEFAULT_CONTEXT_WINDOW);
    let context_budget = ContextBudget::new(ctx_window);
    let mut any_tools_executed = false;

    for iteration in 0..max_iterations {
        debug!(iteration, "Streaming agent loop iteration");
        if let Some(latch) = &estop {
            latch.check()?;
        }

        // Per-turn budget: once it is used up, stop and ask instead of
        // running on. Checked between model calls, when every tool call in
        // the history already has its result.
        if iteration > 0 {
            if let Some(reason) = turn_budget.over_limit(total_usage.input_tokens) {
                let text = crate::turn_budget::budget_stop_message(&reason, &accumulated_text);
                let _ = stream_tx
                    .send(StreamEvent::TextDelta { text: text.clone() })
                    .await;
                return Ok(end_turn_early(
                    "turn_budget",
                    text,
                    session,
                    memory,
                    manifest,
                    &agent_id_str,
                    hooks,
                    on_phase,
                    total_usage,
                    iteration,
                )
                .await);
            }
        }

        // What the owner sent while this turn was running joins it here, at
        // the next step, instead of waiting for the whole run (see mid_turn).
        if iteration > 0
            && messages.last().is_some_and(|m| m.role == Role::User)
            && crate::mid_turn::apply(session, &mut messages) > 0
        {
            if let Err(e) = memory.save_session_async(session).await {
                warn!("Failed to save a message sent mid-turn: {e}");
            }
        }

        // Context overflow recovery pipeline (replaces emergency_trim_messages)
        let recovery =
            recover_from_overflow(&mut messages, &system_prompt, available_tools, ctx_window);
        match &recovery {
            RecoveryStage::None => {}
            RecoveryStage::FinalError => {
                if stream_tx.send(StreamEvent::PhaseChange {
                    phase: "context_warning".to_string(),
                    detail: Some("Context overflow unrecoverable. Use /reset or /compact.".to_string()),
                }).await.is_err() {
                    warn!("Stream consumer disconnected while sending context overflow warning");
                }
            }
            _ => {
                if stream_tx.send(StreamEvent::PhaseChange {
                    phase: "context_warning".to_string(),
                    detail: Some("Older messages trimmed to stay within context limits. Use /compact for smarter summarization.".to_string()),
                }).await.is_err() {
                    warn!("Stream consumer disconnected while sending context trim warning");
                }
            }
        }

        // Re-validate tool_call/tool_result pairing after overflow drains
        // which may have broken assistant→tool ordering invariants.
        // (Matches the non-streaming loop; fixes Qwen3.5-plus "tool_calls must
        // be followed by tool messages" errors after context overflow recovery.)
        if recovery != RecoveryStage::None {
            messages = crate::session_repair::validate_and_repair(&messages);
            // Ensure history starts with a user turn after overflow recovery.
            messages = crate::session_repair::ensure_starts_with_user(messages);
        }

        // Context guard: compact oversized tool results before LLM call
        apply_context_guard(&mut messages, &context_budget, available_tools);

        // Strip provider prefix: "openrouter/google/gemini-2.5-flash" → "google/gemini-2.5-flash"
        let api_model = strip_provider_prefix(&manifest.model.model, &manifest.model.provider);

        let request = CompletionRequest {
            model: api_model,
            messages: messages.clone(),
            tools: available_tools.to_vec(),
            max_tokens: manifest.model.max_tokens,
            temperature: manifest.model.temperature,
            system: Some(system_prompt.clone()),
            thinking: None,
        };

        // Notify phase: on first iteration emit Streaming; on subsequent
        // iterations (after tool execution) emit Thinking so the UI shows
        // "Thinking..." instead of overwriting streamed text with "streaming".
        if let Some(cb) = on_phase {
            if iteration == 0 {
                cb(LoopPhase::Streaming);
            } else {
                cb(LoopPhase::Thinking);
            }
        }

        // Stamp last_active before the (potentially long) LLM call so the
        // heartbeat monitor doesn't flag us as unresponsive mid-iteration.
        if let Some(k) = &kernel {
            k.touch_agent(&agent_id_str);
        }

        // Mask secrets before the request leaves this machine -- on this path
        // too. The gateway was applied only to the non-streaming loop, and this
        // is the one the dashboard chat and the popup use, so everything a user
        // typed there went to the provider unscanned while the log showed the
        // gateway busy masking background ticks.
        let gateway = kernel.as_ref().and_then(|k| k.data_gateway());
        let mut request = request;
        if let Some(gw) = gateway.as_ref() {
            match mask_request(gw, request) {
                Ok((masked, report)) => {
                    if report.masked > 0 {
                        info!(
                            masked = report.masked,
                            kinds = ?report.kinds,
                            "Data gateway masked values before the provider call (streaming)"
                        );
                    }
                    request = masked;
                }
                Err(blocked) => return Err(FreecoError::LlmDriver(blocked)),
            }
        }

        // Stream LLM call with retry, error classification, and circuit breaker
        let provider_name = manifest.model.provider.as_str();
        let mut response = stream_with_retry(
            &*driver,
            request,
            stream_tx.clone(),
            Some(provider_name),
            None,
            &manifest.fallback_models,
            estop.as_ref(),
        )
        .await?;

        // The streamed deltas already shown may carry placeholders; the final
        // reply, which replaces them in the chat, carries the real values.
        if let Some(gw) = gateway.as_ref() {
            restore_response(gw, &mut response);
        }
        // After the restore, which can put a real secret back into the text:
        // the reply is stored, shown and sent to channels from here on.
        let known_secrets = kernel
            .as_ref()
            .map(|k| k.known_secrets())
            .unwrap_or_default();
        redact_response_text(&mut response, &known_secrets);

        total_usage.input_tokens += response.usage.input_tokens;
        total_usage.output_tokens += response.usage.output_tokens;

        // Recover tool calls output as text (streaming path)
        if matches!(
            response.stop_reason,
            StopReason::EndTurn | StopReason::StopSequence
        ) && response.tool_calls.is_empty()
        {
            let recovered = recover_text_tool_calls(&response.text(), available_tools);
            if !recovered.is_empty() {
                info!(
                    count = recovered.len(),
                    "Recovered text-based tool calls (streaming) → promoting to ToolUse"
                );
                response.tool_calls = recovered;
                response.stop_reason = StopReason::ToolUse;
                let mut new_blocks: Vec<ContentBlock> = Vec::new();
                for tc in &response.tool_calls {
                    new_blocks.push(ContentBlock::ToolUse {
                        id: tc.id.clone(),
                        name: tc.name.clone(),
                        input: tc.input.clone(),
                        provider_metadata: None,
                    });
                }
                response.content = new_blocks;
            }
        }

        match response.stop_reason {
            StopReason::EndTurn | StopReason::StopSequence => {
                let text = response.text();

                // Parse reply directives from the streaming response text
                let (cleaned_text_s, parsed_directives_s) =
                    crate::reply_directives::parse_directives(&text);
                let text = cleaned_text_s;

                // NO_REPLY / [SILENT]: agent intentionally chose not to reply.
                // [SILENT] must not be stored literally — it reinforces silence in future turns.
                if is_silent_token(&text) || parsed_directives_s.silent {
                    debug!(agent = %manifest.name, "Agent chose NO_REPLY/silent (streaming) — silent completion");
                    session
                        .messages
                        .push(Message::assistant("[no reply needed]".to_string()));
                    memory
                        .save_session_async(session)
                        .await
                        .map_err(|e| FreecoError::Memory(e.to_string()))?;
                    return Ok(AgentLoopResult {
                        served_by_fallback: None,
                        response: String::new(),
                        total_usage,
                        iterations: iteration + 1,
                        cost_usd: None,
                        silent: true,
                        directives: freeco_types::message::ReplyDirectives {
                            reply_to: parsed_directives_s.reply_to,
                            current_thread: parsed_directives_s.current_thread,
                            silent: true,
                        },
                    });
                }

                // One-shot retry: if the LLM returns empty text with no tool use,
                // try once more before accepting the empty result.
                // Triggers on first call OR when input_tokens=0 (silently failed request).
                if text.trim().is_empty()
                    && response.tool_calls.is_empty()
                    && !response.has_any_content()
                {
                    let is_silent_failure =
                        response.usage.input_tokens == 0 && response.usage.output_tokens == 0;
                    if iteration == 0 || is_silent_failure {
                        warn!(
                            agent = %manifest.name,
                            iteration,
                            input_tokens = response.usage.input_tokens,
                            output_tokens = response.usage.output_tokens,
                            silent_failure = is_silent_failure,
                            "Empty response (streaming), retrying once"
                        );
                        // Re-validate messages before retry — the history may have
                        // broken tool_use/tool_result pairs that caused the failure.
                        if is_silent_failure {
                            messages = crate::session_repair::validate_and_repair(&messages);
                        }
                        messages.push(Message::assistant("[no response]".to_string()));
                        messages.push(Message::user("Please provide your response.".to_string()));
                        continue;
                    }
                }

                // Guard against empty response — use accumulated text as fallback (streaming).
                let text = if text.trim().is_empty() {
                    if !accumulated_text.is_empty() {
                        debug!(
                            agent = %manifest.name,
                            accumulated_len = accumulated_text.len(),
                            "Using accumulated text from intermediate tool_use iterations (streaming)"
                        );
                        accumulated_text.clone()
                    } else {
                        warn!(
                            agent = %manifest.name,
                            iteration,
                            input_tokens = total_usage.input_tokens,
                            output_tokens = total_usage.output_tokens,
                            messages_count = messages.len(),
                            "Empty response from LLM (streaming) — guard activated"
                        );
                        if any_tools_executed {
                            "[Task completed — the agent executed tools but did not produce a text summary.]".to_string()
                        } else {
                            "[The model returned an empty response. This usually means the model is overloaded, the context is too large, or the API key lacks credits. Try again or check /status.]".to_string()
                        }
                    }
                } else {
                    text
                };
                final_response = text.clone();
                // Issue #1098: preserve Thinking blocks (with Anthropic
                // signatures / Gemini thought signatures / inline-think /
                // reasoning_content) on the persisted assistant turn.  See
                // build_assistant_message_preserving_thinking for details.
                let assistant_msg =
                    build_assistant_message_preserving_thinking(&response.content, &text);
                session.messages.push(assistant_msg);

                // Prune NO_REPLY heartbeat turns to save context budget
                crate::session_repair::prune_heartbeat_turns(&mut session.messages, 10);

                memory
                    .save_session_async(session)
                    .await
                    .map_err(|e| FreecoError::Memory(e.to_string()))?;

                // Remember this interaction (with embedding if available)
                let interaction_text = format!(
                    "User asked: {}\nI responded: {}",
                    user_message, final_response
                );
                if guest_run {
                    // Nothing kept: see `guest_run`.
                } else if let Some(emb) = embedding_driver {
                    match crate::embedding::embed_one_within(
                        emb,
                        &interaction_text,
                        crate::embedding::RECALL_EMBED_BUDGET,
                    )
                    .await
                    {
                        Ok(vec) => {
                            let _ = memory
                                .remember_with_embedding_async(
                                    session.agent_id,
                                    &interaction_text,
                                    MemorySource::Conversation,
                                    "episodic",
                                    HashMap::new(),
                                    Some(&vec),
                                )
                                .await;
                        }
                        Err(e) => {
                            warn!("Embedding for remember failed (streaming): {e}");
                            let _ = memory
                                .remember(
                                    session.agent_id,
                                    &interaction_text,
                                    MemorySource::Conversation,
                                    "episodic",
                                    HashMap::new(),
                                )
                                .await;
                        }
                    }
                } else {
                    let _ = memory
                        .remember(
                            session.agent_id,
                            &interaction_text,
                            MemorySource::Conversation,
                            "episodic",
                            HashMap::new(),
                        )
                        .await;
                }

                // Notify phase: Done
                if let Some(cb) = on_phase {
                    cb(LoopPhase::Done);
                }

                info!(
                    agent = %manifest.name,
                    iterations = iteration + 1,
                    tokens = total_usage.total(),
                    "Streaming agent loop completed"
                );

                // Fire AgentLoopEnd hook
                if let Some(hook_reg) = hooks {
                    let ctx = crate::hooks::HookContext {
                        agent_name: &manifest.name,
                        agent_id: agent_id_str.as_str(),
                        event: freeco_types::agent::HookEvent::AgentLoopEnd,
                        data: serde_json::json!({
                            "iterations": iteration + 1,
                            "response_length": final_response.len(),
                        }),
                    };
                    let _ = hook_reg.fire(&ctx);
                }

                return Ok(AgentLoopResult {
                    response: final_response,
                    total_usage,
                    iterations: iteration + 1,
                    cost_usd: None,
                    silent: false,
                    directives: Default::default(),
                    served_by_fallback: None,
                });
            }
            StopReason::ToolUse => {
                // Reset MaxTokens continuation counter on tool use
                consecutive_max_tokens = 0;
                any_tools_executed = true;

                // Capture text from intermediate tool_use turns (streaming path).
                let intermediate_text = response.text();
                if !intermediate_text.trim().is_empty() {
                    if !accumulated_text.is_empty() {
                        accumulated_text.push_str("\n\n");
                    }
                    accumulated_text.push_str(intermediate_text.trim());
                }

                let assistant_blocks = response.content.clone();

                session.messages.push(Message {
                    role: Role::Assistant,
                    content: MessageContent::Blocks(assistant_blocks.clone()),
                    ..Default::default()
                });
                messages.push(Message {
                    role: Role::Assistant,
                    content: MessageContent::Blocks(assistant_blocks),
                    ..Default::default()
                });

                let allowed_tool_names: Vec<String> =
                    available_tools.iter().map(|t| t.name.clone()).collect();
                let caller_id_str = session.agent_id.to_string();
                // Allowances ("Allow for this conversation") are scoped to
                // this session, so the gate needs its id.
                let caller_session_str = session.id.0.to_string();

                // Execute each tool call with loop guard, timeout, and truncation
                let mut tool_result_blocks = Vec::new();
                let calls = deduplicate_tool_calls(&response);
                let call_inputs: HashMap<String, serde_json::Value> = calls
                    .iter()
                    .map(|c| (c.id.clone(), c.input.clone()))
                    .collect();
                let mut parked_on: Option<String> = None;
                for (call_idx, tool_call) in calls.iter().copied().enumerate() {
                    // Loop guard check
                    let verdict = loop_guard.check(&tool_call.name, &tool_call.input);
                    match &verdict {
                        LoopGuardVerdict::CircuitBreak(msg) => {
                            warn!(tool = %tool_call.name, "Circuit breaker triggered (streaming)");
                            if let Err(e) = memory.save_session_async(session).await {
                                warn!("Failed to save session on circuit break: {e}");
                            }
                            // Fire AgentLoopEnd hook on circuit break
                            if let Some(hook_reg) = hooks {
                                let ctx = crate::hooks::HookContext {
                                    agent_name: &manifest.name,
                                    agent_id: agent_id_str.as_str(),
                                    event: freeco_types::agent::HookEvent::AgentLoopEnd,
                                    data: serde_json::json!({
                                        "reason": "circuit_break",
                                        "error": msg.as_str(),
                                    }),
                                };
                                let _ = hook_reg.fire(&ctx);
                            }
                            return Err(FreecoError::Internal(msg.clone()));
                        }
                        LoopGuardVerdict::Block(msg) => {
                            warn!(tool = %tool_call.name, "Tool call blocked by loop guard (streaming)");
                            tool_result_blocks.push(ContentBlock::ToolResult {
                                tool_use_id: tool_call.id.clone(),
                                tool_name: tool_call.name.clone(),
                                content: msg.clone(),
                                is_error: true,
                            });
                            continue;
                        }
                        _ => {} // Allow or Warn — proceed with execution
                    }

                    // Polling the same thing again: wait first, longer each
                    // time, but never past the turn's time budget.
                    if let Some(ms) = loop_guard.get_poll_backoff(&tool_call.name, &tool_call.input)
                    {
                        let mut wait = Duration::from_millis(ms);
                        if let Some(left) = turn_budget.time_left() {
                            wait = wait.min(left);
                        }
                        debug!(tool = %tool_call.name, wait_ms = wait.as_millis() as u64, "Poll backoff");
                        tokio::time::sleep(wait).await;
                    }

                    debug!(tool = %tool_call.name, id = %tool_call.id, "Executing tool (streaming)");

                    // Notify phase: ToolUse
                    if let Some(cb) = on_phase {
                        let sanitized: String = tool_call
                            .name
                            .chars()
                            .filter(|c| !c.is_control())
                            .take(64)
                            .collect();
                        cb(LoopPhase::ToolUse {
                            tool_name: sanitized,
                        });
                    }

                    // Fire BeforeToolCall hook (can block execution)
                    if let Some(hook_reg) = hooks {
                        let ctx = crate::hooks::HookContext {
                            agent_name: &manifest.name,
                            agent_id: &caller_id_str,
                            event: freeco_types::agent::HookEvent::BeforeToolCall,
                            data: serde_json::json!({
                                "tool_name": &tool_call.name,
                                "input": &tool_call.input,
                            }),
                        };
                        if let Err(reason) = hook_reg.fire(&ctx) {
                            tool_result_blocks.push(ContentBlock::ToolResult {
                                tool_use_id: tool_call.id.clone(),
                                tool_name: tool_call.name.clone(),
                                content: format!(
                                    "Hook blocked tool '{}': {}",
                                    tool_call.name, reason
                                ),
                                is_error: true,
                            });
                            continue;
                        }
                    }

                    // Resolve effective exec policy (per-agent override or global)
                    let effective_exec_policy = manifest.exec_policy.as_ref();

                    // Timeout-wrapped execution. `tool_timeout_for` returns None
                    // when the operator disabled the timeout (issue #1125).
                    let timeout_opt = tool_timeout_for(&tool_call.name);
                    // Any human approval is asked for first, outside the
                    // deadline: a person may take longer to answer than the
                    // tool is allowed to run.
                    // An approval nobody answers in time parks the turn
                    // instead of holding it for hours.
                    let refused = match wait_for_approval(
                        tool_runner::approve_before_deadline(
                            &tool_call.id,
                            &tool_call.name,
                            &tool_call.input,
                            kernel.as_ref(),
                            Some(&allowed_tool_names),
                            Some(&caller_id_str),
                            Some(&caller_session_str),
                            effective_exec_policy,
                        ),
                        turn_budget.approval_park(),
                    )
                    .await
                    {
                        ApprovalWait::Done(refused) => refused,
                        ApprovalWait::Parked => {
                            warn!(tool = %tool_call.name, "Approval not answered in time, parking the turn");
                            tool_result_blocks.push(parked_tool_result(
                                &tool_call.id,
                                &tool_call.name,
                                true,
                            ));
                            for rest in calls.iter().skip(call_idx + 1) {
                                tool_result_blocks
                                    .push(parked_tool_result(&rest.id, &rest.name, false));
                            }
                            parked_on = Some(tool_call.name.clone());
                            break;
                        }
                    };
                    // Emergency stop: a tool approved while stopped does not run,
                    // and one running when the stop is engaged is dropped.
                    if let Some(latch) = &estop {
                        latch.check()?;
                    }
                    let exec_fut = unless_halted(
                        estop.as_deref(),
                        tool_runner::run_approved(
                            &tool_call.id,
                            tool_runner::execute_tool(
                                &tool_call.id,
                                &tool_call.name,
                                &tool_call.input,
                                kernel.as_ref(),
                                Some(&allowed_tool_names),
                                Some(&caller_id_str),
                                Some(&caller_session_str),
                                skill_registry,
                                mcp_connections,
                                web_ctx,
                                browser_ctx,
                                if hand_allowed_env.is_empty() {
                                    None
                                } else {
                                    Some(&hand_allowed_env)
                                },
                                workspace_root,
                                media_engine,
                                effective_exec_policy,
                                tts_engine,
                                docker_config,
                                process_manager,
                            ),
                        ),
                    );
                    let result = match (refused, timeout_opt) {
                        (Some(refused), _) => refused,
                        (None, Some(timeout)) => {
                            let timeout_secs = timeout.as_secs();
                            match tokio::time::timeout(timeout, exec_fut).await {
                                Ok(result) => result?,
                                Err(_) => {
                                    warn!(tool = %tool_call.name, "Tool execution timed out after {}s (streaming)", timeout_secs);
                                    freeco_types::tool::ToolResult {
                                        tool_use_id: tool_call.id.clone(),
                                        content: timeout_message(&tool_call.name, timeout_secs),
                                        is_error: true,
                                    }
                                }
                            }
                        }
                        (None, None) => exec_fut.await?,
                    };

                    // Fire AfterToolCall hook
                    if let Some(hook_reg) = hooks {
                        let ctx = crate::hooks::HookContext {
                            agent_name: &manifest.name,
                            agent_id: caller_id_str.as_str(),
                            event: freeco_types::agent::HookEvent::AfterToolCall,
                            data: serde_json::json!({
                                "tool_name": &tool_call.name,
                                "result": &result.content,
                                "is_error": result.is_error,
                            }),
                        };
                        let _ = hook_reg.fire(&ctx);
                    }

                    // Dynamic truncation based on context budget (replaces flat MAX_TOOL_RESULT_CHARS)
                    let content = truncate_tool_result_dynamic(&result.content, &context_budget);

                    // Append warning if verdict was Warn
                    let mut final_content = if let LoopGuardVerdict::Warn(ref warn_msg) = verdict {
                        format!("{content}\n\n[LOOP GUARD] {warn_msg}")
                    } else {
                        content
                    };
                    // Same call, same result again: say so. After a few
                    // repeats the guard blocks the next identical call.
                    if let Some(repeat_msg) = loop_guard.record_outcome(
                        &tool_call.name,
                        &tool_call.input,
                        &result.content,
                    ) {
                        final_content.push_str(&format!("\n\n[LOOP GUARD] {repeat_msg}"));
                    }

                    // Notify client of tool execution result (detect dead consumer)
                    let preview: String = final_content.chars().take(300).collect();
                    if stream_tx
                        .send(StreamEvent::ToolExecutionResult {
                            id: tool_call.id.clone(),
                            name: tool_call.name.clone(),
                            result_preview: preview,
                            is_error: result.is_error,
                        })
                        .await
                        .is_err()
                    {
                        warn!(agent = %manifest.name, "Stream consumer disconnected — continuing tool loop but will not stream further");
                    }

                    tool_result_blocks.push(ContentBlock::ToolResult {
                        tool_use_id: result.tool_use_id,
                        tool_name: tool_call.name.clone(),
                        content: final_content,
                        is_error: result.is_error,
                    });
                }

                append_tool_error_guidance(&mut tool_result_blocks);

                // Detect approval denials and inject guidance to prevent infinite retry loops
                let denial_count = tool_result_blocks
                    .iter()
                    .filter(|b| {
                        matches!(b, ContentBlock::ToolResult { content, is_error: true, .. }
                        if content.contains("requires human approval and was denied"))
                    })
                    .count();
                if denial_count > 0 {
                    tool_result_blocks.push(ContentBlock::Text {
                        text: approval_denied_notice(denial_count),
                        provider_metadata: None,
                    });
                }

                // Detect tool errors and inject guidance to prevent fabrication
                let error_count = tool_result_blocks
                    .iter()
                    .filter(|b| matches!(b, ContentBlock::ToolResult { is_error: true, .. }))
                    .count();
                let non_denial_errors = error_count.saturating_sub(denial_count);
                if non_denial_errors > 0 {
                    tool_result_blocks.push(ContentBlock::Text {
                        text: format!(
                            "[System: {} tool(s) returned errors. Report the error honestly \
                             to the user. Do NOT fabricate results or pretend the tool succeeded. \
                             If a search or fetch failed, tell the user it failed and suggest \
                             alternatives instead of making up data.]",
                            non_denial_errors
                        ),
                        provider_metadata: None,
                    });
                }

                // Count failures per step; near the budget, tell the agent
                // to wrap up.
                let failure_stop = if parked_on.is_none() {
                    turn_budget.record_results(&tool_result_blocks, &call_inputs)
                } else {
                    None
                };
                if parked_on.is_none() && failure_stop.is_none() {
                    if let Some(note) = turn_budget.near_limit_note(total_usage.input_tokens) {
                        tool_result_blocks.push(ContentBlock::Text {
                            text: note,
                            provider_metadata: None,
                        });
                    }
                }

                let tool_results_msg = Message {
                    role: Role::User,
                    content: MessageContent::Blocks(tool_result_blocks.clone()),
                    ..Default::default()
                };
                session.messages.push(tool_results_msg.clone());
                messages.push(tool_results_msg);

                if let Err(e) = memory.save_session_async(session).await {
                    warn!("Failed to interim-save session: {e}");
                }

                // A parked approval or a step that keeps failing ends the
                // turn with a question for the owner.
                let early_stop = match (parked_on, failure_stop) {
                    (Some(tool_name), _) => Some((
                        "approval_parked",
                        crate::turn_budget::parked_message(&tool_name),
                    )),
                    (None, Some(text)) => Some(("step_failures", text)),
                    (None, None) => None,
                };
                if let Some((reason, text)) = early_stop {
                    let _ = stream_tx
                        .send(StreamEvent::TextDelta { text: text.clone() })
                        .await;
                    return Ok(end_turn_early(
                        reason,
                        text,
                        session,
                        memory,
                        manifest,
                        &agent_id_str,
                        hooks,
                        on_phase,
                        total_usage,
                        iteration + 1,
                    )
                    .await);
                }
            }
            StopReason::MaxTokens => {
                consecutive_max_tokens += 1;
                if consecutive_max_tokens >= MAX_CONTINUATIONS {
                    let text = response.text();
                    let text = if text.trim().is_empty() {
                        "[Partial response — token limit reached with no text output.]".to_string()
                    } else {
                        text
                    };
                    // Issue #1148: preserve Thinking / RedactedThinking blocks
                    // present in the response so reasoning state survives
                    // MaxTokens truncation — same as the EndTurn branch.
                    let assistant_msg =
                        build_assistant_message_preserving_thinking(&response.content, &text);
                    session.messages.push(assistant_msg);
                    if let Err(e) = memory.save_session_async(session).await {
                        warn!("Failed to save session on max continuations: {e}");
                    }
                    warn!(
                        iteration,
                        consecutive_max_tokens,
                        "Max continuations reached (streaming), returning partial response"
                    );
                    // Fire AgentLoopEnd hook
                    if let Some(hook_reg) = hooks {
                        let ctx = crate::hooks::HookContext {
                            agent_name: &manifest.name,
                            agent_id: agent_id_str.as_str(),
                            event: freeco_types::agent::HookEvent::AgentLoopEnd,
                            data: serde_json::json!({
                                "iterations": iteration + 1,
                                "reason": "max_continuations",
                            }),
                        };
                        let _ = hook_reg.fire(&ctx);
                    }
                    return Ok(AgentLoopResult {
                        served_by_fallback: None,
                        response: text,
                        total_usage,
                        iterations: iteration + 1,
                        cost_usd: None,
                        silent: false,
                        directives: Default::default(),
                    });
                }
                // Issue #1148: preserve full response content (Thinking,
                // RedactedThinking, etc.) so reasoning state is not dropped
                // when continuing across the token-limit boundary.
                let text = response.text();
                let assistant_msg =
                    build_assistant_message_preserving_thinking(&response.content, &text);
                session.messages.push(assistant_msg.clone());
                messages.push(assistant_msg);
                session.messages.push(Message::user("Please continue."));
                messages.push(Message::user("Please continue."));
                warn!(iteration, "Max tokens hit (streaming), continuing");
            }
        }
    }

    if let Err(e) = memory.save_session_async(session).await {
        warn!("Failed to save session on max iterations: {e}");
    }

    // Fire AgentLoopEnd hook on max iterations exceeded
    if let Some(hook_reg) = hooks {
        let ctx = crate::hooks::HookContext {
            agent_name: &manifest.name,
            agent_id: agent_id_str.as_str(),
            event: freeco_types::agent::HookEvent::AgentLoopEnd,
            data: serde_json::json!({
                "reason": "max_iterations_exceeded",
                "iterations": max_iterations,
            }),
        };
        let _ = hook_reg.fire(&ctx);
    }

    Err(FreecoError::MaxIterationsExceeded(max_iterations))
}

/// Recover tool calls that LLMs output as plain text instead of the proper
/// `tool_calls` API field. Covers Groq/Llama, DeepSeek, Qwen, and Ollama models.
///
/// Supported patterns:
/// 1. `<function=tool_name>{"key":"value"}</function>`
/// 2. `<function>tool_name{"key":"value"}</function>`
/// 3. `<tool>tool_name{"key":"value"}</tool>`
/// 4. Markdown code blocks containing `tool_name {"key":"value"}`
/// 5. Backtick-wrapped `tool_name {"key":"value"}`
/// 6. `[TOOL_CALL]...[/TOOL_CALL]` blocks (JSON or arrow syntax) — issue #354
/// 7. `<tool_call>{"name":"tool","arguments":{...}}</tool_call>` — Qwen3, issue #332
/// 8. Bare JSON `{"name":"tool","arguments":{...}}` objects (last resort, only if no tags found)
/// 9. `<function name="tool" parameters="{...}" />` — XML attribute style (Groq/Llama)
/// 10. `<|plugin|>...<|endofblock|>` — Qwen/ChatGLM thinking-model format
/// 11. `Action: tool\nAction Input: {"key":"value"}` — ReAct-style (LM Studio, GPT-OSS)
/// 12. `tool_name\n{"key":"value"}` — bare name + JSON on next line (Llama 4 Scout)
/// 13. `<tool_use>{"name":"tool","arguments":{...}}</tool_use>` — Llama 3.1+ variant
/// 14. `<function=tool><parameter=name>value</parameter></function>` — nested XML parameter style
///
/// Validates tool names against available tools and returns synthetic `ToolCall` entries.
pub(crate) fn recover_text_tool_calls(
    text: &str,
    available_tools: &[ToolDefinition],
) -> Vec<ToolCall> {
    let mut calls = Vec::new();
    let tool_names: Vec<&str> = available_tools.iter().map(|t| t.name.as_str()).collect();

    // Pattern 1: <function=TOOL_NAME>JSON_BODY</function>
    let mut search_from = 0;
    while let Some(start) = text[search_from..].find("<function=") {
        let abs_start = search_from + start;
        let after_prefix = abs_start + "<function=".len();

        // Extract tool name (ends at '>')
        let Some(name_end) = text[after_prefix..].find('>') else {
            search_from = after_prefix;
            continue;
        };
        let tool_name = &text[after_prefix..after_prefix + name_end];
        let json_start = after_prefix + name_end + 1;

        // Find closing </function>
        let Some(close_offset) = text[json_start..].find("</function>") else {
            search_from = json_start;
            continue;
        };
        let json_body = text[json_start..json_start + close_offset].trim();
        search_from = json_start + close_offset + "</function>".len();

        // Validate: tool name must be in available_tools
        if !tool_names.contains(&tool_name) {
            warn!(
                tool = tool_name,
                "Text-based tool call for unknown tool — skipping"
            );
            continue;
        }

        // Parse JSON input, or fall back to nested XML parameter blocks.
        let input: serde_json::Value = match serde_json::from_str(json_body) {
            Ok(v) => v,
            Err(json_err) => match parse_xml_parameter_blocks(json_body) {
                Some(v) => v,
                None => {
                    warn!(tool = tool_name, error = %json_err, "Failed to parse text-based tool call payload — skipping");
                    continue;
                }
            },
        };

        info!(
            tool = tool_name,
            "Recovered text-based tool call → synthetic ToolUse"
        );
        calls.push(ToolCall {
            id: format!("recovered_{}", uuid::Uuid::new_v4()),
            name: tool_name.to_string(),
            input,
        });
    }

    // Pattern 2: <function>TOOL_NAME{JSON_BODY}</function>
    // (Groq/Llama variant — tool name immediately followed by JSON object)
    search_from = 0;
    while let Some(start) = text[search_from..].find("<function>") {
        let abs_start = search_from + start;
        let after_tag = abs_start + "<function>".len();

        // Find closing </function>
        let Some(close_offset) = text[after_tag..].find("</function>") else {
            search_from = after_tag;
            continue;
        };
        let inner = &text[after_tag..after_tag + close_offset];
        search_from = after_tag + close_offset + "</function>".len();

        // The inner content is "tool_name{json}" — find the first '{' to split
        let Some(brace_pos) = inner.find('{') else {
            continue;
        };
        let tool_name = inner[..brace_pos].trim();
        let json_body = inner[brace_pos..].trim();

        if tool_name.is_empty() {
            continue;
        }

        // Validate: tool name must be in available_tools
        if !tool_names.contains(&tool_name) {
            warn!(
                tool = tool_name,
                "Text-based tool call (variant 2) for unknown tool — skipping"
            );
            continue;
        }

        // Parse JSON input
        let input: serde_json::Value = match serde_json::from_str(json_body) {
            Ok(v) => v,
            Err(e) => {
                warn!(tool = tool_name, error = %e, "Failed to parse text-based tool call JSON (variant 2) — skipping");
                continue;
            }
        };

        // Avoid duplicates if pattern 1 already captured this call
        if calls
            .iter()
            .any(|c| c.name == tool_name && c.input == input)
        {
            continue;
        }

        info!(
            tool = tool_name,
            "Recovered text-based tool call (variant 2) → synthetic ToolUse"
        );
        calls.push(ToolCall {
            id: format!("recovered_{}", uuid::Uuid::new_v4()),
            name: tool_name.to_string(),
            input,
        });
    }

    // Pattern 3: <tool>TOOL_NAME{JSON}</tool>  (Qwen / DeepSeek variant)
    search_from = 0;
    while let Some(start) = text[search_from..].find("<tool>") {
        let abs_start = search_from + start;
        let after_tag = abs_start + "<tool>".len();

        let Some(close_offset) = text[after_tag..].find("</tool>") else {
            search_from = after_tag;
            continue;
        };
        let inner = &text[after_tag..after_tag + close_offset];
        search_from = after_tag + close_offset + "</tool>".len();

        let Some(brace_pos) = inner.find('{') else {
            continue;
        };
        let tool_name = inner[..brace_pos].trim();
        let json_body = inner[brace_pos..].trim();

        if tool_name.is_empty() || !tool_names.contains(&tool_name) {
            continue;
        }

        let input: serde_json::Value = match serde_json::from_str(json_body) {
            Ok(v) => v,
            Err(_) => continue,
        };

        if calls
            .iter()
            .any(|c| c.name == tool_name && c.input == input)
        {
            continue;
        }

        info!(
            tool = tool_name,
            "Recovered text-based tool call (<tool> variant) → synthetic ToolUse"
        );
        calls.push(ToolCall {
            id: format!("recovered_{}", uuid::Uuid::new_v4()),
            name: tool_name.to_string(),
            input,
        });
    }

    // Pattern 4: Markdown code blocks containing tool_name {JSON}
    // Matches: ```\nexec {"command":"ls"}\n``` or ```bash\nexec {"command":"ls"}\n```
    {
        let mut in_block = false;
        let mut block_content = String::new();
        for line in text.lines() {
            let trimmed = line.trim();
            if trimmed.starts_with("```") {
                if in_block {
                    // End of block — try to extract tool call from content
                    let content = block_content.trim();
                    if let Some(brace_pos) = content.find('{') {
                        let potential_tool = content[..brace_pos].trim();
                        if tool_names.contains(&potential_tool) {
                            if let Ok(input) = serde_json::from_str::<serde_json::Value>(
                                content[brace_pos..].trim(),
                            ) {
                                if !calls
                                    .iter()
                                    .any(|c| c.name == potential_tool && c.input == input)
                                {
                                    info!(
                                        tool = potential_tool,
                                        "Recovered tool call from markdown code block"
                                    );
                                    calls.push(ToolCall {
                                        id: format!("recovered_{}", uuid::Uuid::new_v4()),
                                        name: potential_tool.to_string(),
                                        input,
                                    });
                                }
                            }
                        }
                    }
                    block_content.clear();
                    in_block = false;
                } else {
                    in_block = true;
                    block_content.clear();
                }
            } else if in_block {
                if !block_content.is_empty() {
                    block_content.push('\n');
                }
                block_content.push_str(trimmed);
            }
        }
    }

    // Pattern 5: Backtick-wrapped tool call: `tool_name {"key":"value"}`
    {
        let parts: Vec<&str> = text.split('`').collect();
        // Every odd-indexed element is inside backticks
        for chunk in parts.iter().skip(1).step_by(2) {
            let trimmed = chunk.trim();
            if let Some(brace_pos) = trimmed.find('{') {
                let potential_tool = trimmed[..brace_pos].trim();
                if !potential_tool.is_empty()
                    && !potential_tool.contains(' ')
                    && tool_names.contains(&potential_tool)
                {
                    if let Ok(input) =
                        serde_json::from_str::<serde_json::Value>(trimmed[brace_pos..].trim())
                    {
                        if !calls
                            .iter()
                            .any(|c| c.name == potential_tool && c.input == input)
                        {
                            info!(
                                tool = potential_tool,
                                "Recovered tool call from backtick-wrapped text"
                            );
                            calls.push(ToolCall {
                                id: format!("recovered_{}", uuid::Uuid::new_v4()),
                                name: potential_tool.to_string(),
                                input,
                            });
                        }
                    }
                }
            }
        }
    }

    // Pattern 6: [TOOL_CALL]...[/TOOL_CALL] blocks (Ollama models like Qwen, issue #354)
    // Handles both JSON args and custom `{tool => "name", args => {--key "value"}}` syntax.
    search_from = 0;
    while let Some(start) = text[search_from..].find("[TOOL_CALL]") {
        let abs_start = search_from + start;
        let after_tag = abs_start + "[TOOL_CALL]".len();

        let Some(close_offset) = text[after_tag..].find("[/TOOL_CALL]") else {
            search_from = after_tag;
            continue;
        };
        let inner = text[after_tag..after_tag + close_offset].trim();
        search_from = after_tag + close_offset + "[/TOOL_CALL]".len();

        // Try standard JSON first: {"name":"tool","arguments":{...}}
        if let Some((tool_name, input)) = parse_json_tool_call_object(inner, &tool_names) {
            if !calls
                .iter()
                .any(|c| c.name == tool_name && c.input == input)
            {
                info!(
                    tool = tool_name.as_str(),
                    "Recovered tool call from [TOOL_CALL] block (JSON)"
                );
                calls.push(ToolCall {
                    id: format!("recovered_{}", uuid::Uuid::new_v4()),
                    name: tool_name,
                    input,
                });
            }
            continue;
        }

        // Custom arrow syntax: {tool => "name", args => {--key "value"}}
        if let Some((tool_name, input)) = parse_arrow_syntax_tool_call(inner, &tool_names) {
            if !calls
                .iter()
                .any(|c| c.name == tool_name && c.input == input)
            {
                info!(
                    tool = tool_name.as_str(),
                    "Recovered tool call from [TOOL_CALL] block (arrow syntax)"
                );
                calls.push(ToolCall {
                    id: format!("recovered_{}", uuid::Uuid::new_v4()),
                    name: tool_name,
                    input,
                });
            }
        }
    }

    // Pattern 7: <tool_call>JSON</tool_call> (Qwen3 models on Ollama, issue #332)
    search_from = 0;
    while let Some(start) = text[search_from..].find("<tool_call>") {
        let abs_start = search_from + start;
        let after_tag = abs_start + "<tool_call>".len();

        let Some(close_offset) = text[after_tag..].find("</tool_call>") else {
            search_from = after_tag;
            continue;
        };
        let inner = text[after_tag..after_tag + close_offset].trim();
        search_from = after_tag + close_offset + "</tool_call>".len();

        if let Some((tool_name, input)) = parse_json_tool_call_object(inner, &tool_names) {
            if !calls
                .iter()
                .any(|c| c.name == tool_name && c.input == input)
            {
                info!(
                    tool = tool_name.as_str(),
                    "Recovered tool call from <tool_call> block"
                );
                calls.push(ToolCall {
                    id: format!("recovered_{}", uuid::Uuid::new_v4()),
                    name: tool_name,
                    input,
                });
            }
        }
    }

    // Pattern 9: <function name="tool" parameters="{...}" /> — XML attribute style
    // Groq/Llama sometimes emit self-closing XML with name/parameters attributes.
    // The parameters value is HTML-entity-escaped JSON (&quot; etc.).
    {
        use regex_lite::Regex;
        // Match both self-closing <function ... /> and <function ...></function>
        let re =
            Regex::new(r#"<function\s+name="([^"]+)"\s+parameters="([^"]*)"[^/]*/?>"#).unwrap();
        for caps in re.captures_iter(text) {
            let tool_name = caps.get(1).unwrap().as_str();
            let raw_params = caps.get(2).unwrap().as_str();

            if !tool_names.contains(&tool_name) {
                warn!(
                    tool = tool_name,
                    "XML-attribute tool call for unknown tool — skipping"
                );
                continue;
            }

            // Unescape HTML entities (&quot; &amp; &lt; &gt; &apos;)
            let unescaped = raw_params
                .replace("&quot;", "\"")
                .replace("&amp;", "&")
                .replace("&lt;", "<")
                .replace("&gt;", ">")
                .replace("&apos;", "'");

            let input: serde_json::Value = match serde_json::from_str(&unescaped) {
                Ok(v) => v,
                Err(e) => {
                    warn!(tool = tool_name, error = %e, "Failed to parse XML-attribute tool call params — skipping");
                    continue;
                }
            };

            if calls
                .iter()
                .any(|c| c.name == tool_name && c.input == input)
            {
                continue;
            }

            info!(
                tool = tool_name,
                "Recovered XML-attribute tool call → synthetic ToolUse"
            );
            calls.push(ToolCall {
                id: format!("recovered_{}", uuid::Uuid::new_v4()),
                name: tool_name.to_string(),
                input,
            });
        }
    }

    // Pattern 10: <|plugin|>...<|endofblock|> (Qwen/ChatGLM thinking-model format)
    search_from = 0;
    while let Some(start) = text[search_from..].find("<|plugin|>") {
        let abs_start = search_from + start;
        let after_tag = abs_start + "<|plugin|>".len();

        let close_tag = "<|endofblock|>";
        let Some(close_offset) = text[after_tag..].find(close_tag) else {
            search_from = after_tag;
            continue;
        };
        let inner = text[after_tag..after_tag + close_offset].trim();
        search_from = after_tag + close_offset + close_tag.len();

        if let Some((tool_name, input)) = parse_json_tool_call_object(inner, &tool_names) {
            if !calls
                .iter()
                .any(|c| c.name == tool_name && c.input == input)
            {
                info!(
                    tool = tool_name.as_str(),
                    "Recovered tool call from <|plugin|> block"
                );
                calls.push(ToolCall {
                    id: format!("recovered_{}", uuid::Uuid::new_v4()),
                    name: tool_name,
                    input,
                });
            }
        }
    }

    // Pattern 11: Action: tool_name\nAction Input: {JSON} (ReAct-style, LM Studio / GPT-OSS)
    {
        let lines: Vec<&str> = text.lines().collect();
        let mut i = 0;
        while i < lines.len() {
            let line = lines[i].trim();
            if let Some(tool_part) = line
                .strip_prefix("Action:")
                .or_else(|| line.strip_prefix("action:"))
            {
                let tool_name = tool_part.trim();
                if tool_names.contains(&tool_name) {
                    // Look for "Action Input:" on the next line(s)
                    if i + 1 < lines.len() {
                        let next = lines[i + 1].trim();
                        if let Some(json_part) = next
                            .strip_prefix("Action Input:")
                            .or_else(|| next.strip_prefix("action input:"))
                            .or_else(|| next.strip_prefix("action_input:"))
                        {
                            let json_str = json_part.trim();
                            if let Ok(input) = serde_json::from_str::<serde_json::Value>(json_str) {
                                if !calls
                                    .iter()
                                    .any(|c| c.name == tool_name && c.input == input)
                                {
                                    info!(
                                        tool = tool_name,
                                        "Recovered tool call from Action/Action Input pattern"
                                    );
                                    calls.push(ToolCall {
                                        id: format!("recovered_{}", uuid::Uuid::new_v4()),
                                        name: tool_name.to_string(),
                                        input,
                                    });
                                }
                            }
                            i += 2;
                            continue;
                        }
                    }
                }
            }
            i += 1;
        }
    }

    // Pattern 12: tool_name\n{"key":"value"} — bare name + JSON on next line (Llama 4 Scout)
    {
        let lines: Vec<&str> = text.lines().collect();
        for i in 0..lines.len().saturating_sub(1) {
            let name_line = lines[i].trim();
            // Tool name must be a single word matching a known tool
            if name_line.contains(' ') || name_line.contains('{') || name_line.is_empty() {
                continue;
            }
            if !tool_names.contains(&name_line) {
                continue;
            }
            // Next line must be valid JSON
            let json_line = lines[i + 1].trim();
            if !json_line.starts_with('{') {
                continue;
            }
            if let Ok(input) = serde_json::from_str::<serde_json::Value>(json_line) {
                if !calls
                    .iter()
                    .any(|c| c.name == name_line && c.input == input)
                {
                    info!(
                        tool = name_line,
                        "Recovered tool call from name+JSON line pair"
                    );
                    calls.push(ToolCall {
                        id: format!("recovered_{}", uuid::Uuid::new_v4()),
                        name: name_line.to_string(),
                        input,
                    });
                }
            }
        }
    }

    // Pattern 13: <tool_use>JSON</tool_use> (Llama 3.1+ variant)
    search_from = 0;
    while let Some(start) = text[search_from..].find("<tool_use>") {
        let abs_start = search_from + start;
        let after_tag = abs_start + "<tool_use>".len();

        let Some(close_offset) = text[after_tag..].find("</tool_use>") else {
            search_from = after_tag;
            continue;
        };
        let inner = text[after_tag..after_tag + close_offset].trim();
        search_from = after_tag + close_offset + "</tool_use>".len();

        if let Some((tool_name, input)) = parse_json_tool_call_object(inner, &tool_names) {
            if !calls
                .iter()
                .any(|c| c.name == tool_name && c.input == input)
            {
                info!(
                    tool = tool_name.as_str(),
                    "Recovered tool call from <tool_use> block"
                );
                calls.push(ToolCall {
                    id: format!("recovered_{}", uuid::Uuid::new_v4()),
                    name: tool_name,
                    input,
                });
            }
        }
    }

    // Pattern 8: Bare JSON tool call objects in text (common Ollama fallback)
    // Matches: {"name":"tool_name","arguments":{"key":"value"}} not already inside tags
    // Only try this if no calls were found by tag-based patterns, to avoid false positives.
    if calls.is_empty() {
        // Scan for JSON objects that look like tool calls
        let mut scan_from = 0;
        while let Some(brace_start) = text[scan_from..].find('{') {
            let abs_brace = scan_from + brace_start;
            // Try to parse a JSON object starting here
            if let Some((tool_name, input)) =
                try_parse_bare_json_tool_call(&text[abs_brace..], &tool_names)
            {
                if !calls
                    .iter()
                    .any(|c| c.name == tool_name && c.input == input)
                {
                    info!(
                        tool = tool_name.as_str(),
                        "Recovered tool call from bare JSON object in text"
                    );
                    calls.push(ToolCall {
                        id: format!("recovered_{}", uuid::Uuid::new_v4()),
                        name: tool_name,
                        input,
                    });
                }
            }
            scan_from = abs_brace + 1;
        }
    }

    calls
}

/// Parse a JSON object that represents a tool call.
/// Supports formats:
/// - `{"name":"tool","arguments":{"key":"value"}}`
/// - `{"name":"tool","parameters":{"key":"value"}}`
/// - `{"function":"tool","arguments":{"key":"value"}}`
/// - `{"tool":"tool_name","args":{"key":"value"}}`
fn parse_json_tool_call_object(
    text: &str,
    tool_names: &[&str],
) -> Option<(String, serde_json::Value)> {
    let obj: serde_json::Value = serde_json::from_str(text).ok()?;
    let obj = obj.as_object()?;

    // Extract tool name from various field names
    let name = obj
        .get("name")
        .or_else(|| obj.get("function"))
        .or_else(|| obj.get("tool"))
        .and_then(|v| v.as_str())?;

    if !tool_names.contains(&name) {
        return None;
    }

    // Extract arguments from various field names
    let args = obj
        .get("arguments")
        .or_else(|| obj.get("parameters"))
        .or_else(|| obj.get("args"))
        .or_else(|| obj.get("input"))
        .cloned()
        .unwrap_or(serde_json::json!({}));

    // If arguments is a string (some models stringify it), try to parse it
    let args = if let Some(s) = args.as_str() {
        serde_json::from_str(s).unwrap_or(serde_json::json!({}))
    } else {
        args
    };

    Some((name.to_string(), args))
}

fn unescape_xml_entities(text: &str) -> String {
    text.replace("&quot;", "\"")
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&apos;", "'")
}

fn parse_xml_parameter_blocks(text: &str) -> Option<serde_json::Value> {
    use regex_lite::Regex;

    let re = Regex::new(r#"(?s)<parameter=([A-Za-z0-9_.:-]+)>\s*(.*?)\s*</parameter>"#).unwrap();
    let mut params = serde_json::Map::new();

    for caps in re.captures_iter(text) {
        let Some(name) = caps.get(1).map(|m| m.as_str().trim()) else {
            continue;
        };
        if name.is_empty() {
            continue;
        }

        let raw_value = caps.get(2).map(|m| m.as_str()).unwrap_or_default();
        let value_text = unescape_xml_entities(raw_value).trim().to_string();
        let value =
            serde_json::from_str(&value_text).unwrap_or(serde_json::Value::String(value_text));
        params.insert(name.to_string(), value);
    }

    if params.is_empty() {
        None
    } else {
        Some(serde_json::Value::Object(params))
    }
}

/// Parse the custom arrow syntax used by some Ollama models:
/// `{tool => "name", args => {--key "value"}}` or `{tool => "name", args => {"key":"value"}}`
fn parse_arrow_syntax_tool_call(
    text: &str,
    tool_names: &[&str],
) -> Option<(String, serde_json::Value)> {
    // Extract tool name: look for `tool => "name"` or `tool=>"name"`
    let tool_marker_pos = text.find("tool")?;
    let after_tool = &text[tool_marker_pos + 4..];
    // Skip whitespace and `=>`
    let after_arrow = after_tool.trim_start();
    let after_arrow = after_arrow.strip_prefix("=>")?;
    let after_arrow = after_arrow.trim_start();

    // Extract quoted tool name
    let tool_name = if let Some(stripped) = after_arrow.strip_prefix('"') {
        let end_quote = stripped.find('"')?;
        &stripped[..end_quote]
    } else {
        // Unquoted: take until comma, whitespace, or '}'
        let end = after_arrow
            .find(|c: char| c == ',' || c == '}' || c.is_whitespace())
            .unwrap_or(after_arrow.len());
        &after_arrow[..end]
    };

    if tool_name.is_empty() || !tool_names.contains(&tool_name) {
        return None;
    }

    // Extract args: look for `args => {` or `args=>{`
    let args_value = if let Some(args_pos) = text.find("args") {
        let after_args = &text[args_pos + 4..];
        let after_args = after_args.trim_start();
        let after_args = after_args.strip_prefix("=>")?;
        let after_args = after_args.trim_start();

        if after_args.starts_with('{') {
            // Try standard JSON parse first
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(after_args) {
                v
            } else {
                // Parse `--key "value"` / `--key value` style args
                parse_dash_dash_args(after_args)
            }
        } else {
            serde_json::json!({})
        }
    } else {
        serde_json::json!({})
    };

    Some((tool_name.to_string(), args_value))
}

/// Parse `{--key "value", --flag}` or `{--command "ls -F /"}` style arguments
/// into a JSON object.
fn parse_dash_dash_args(text: &str) -> serde_json::Value {
    let mut map = serde_json::Map::new();

    // Strip outer braces — find matching close brace
    let inner = if text.starts_with('{') {
        let mut depth = 0;
        let mut end = text.len();
        for (i, c) in text.char_indices() {
            match c {
                '{' => depth += 1,
                '}' => {
                    depth -= 1;
                    if depth == 0 {
                        end = i;
                        break;
                    }
                }
                _ => {}
            }
        }
        text[1..end].trim()
    } else {
        text.trim()
    };

    // Parse --key "value" or --key value pairs
    let mut remaining = inner;
    while let Some(dash_pos) = remaining.find("--") {
        remaining = &remaining[dash_pos + 2..];

        // Extract key: runs until whitespace, '=', '"', or end
        let key_end = remaining
            .find(|c: char| c.is_whitespace() || c == '=' || c == '"')
            .unwrap_or(remaining.len());
        let key = &remaining[..key_end];
        if key.is_empty() {
            continue;
        }
        remaining = &remaining[key_end..];
        remaining = remaining.trim_start();

        // Skip optional '='
        if remaining.starts_with('=') {
            remaining = remaining[1..].trim_start();
        }

        // Extract value
        if remaining.starts_with('"') {
            // Quoted value — find closing quote
            if let Some(end_quote) = remaining[1..].find('"') {
                let value = &remaining[1..1 + end_quote];
                map.insert(
                    key.to_string(),
                    serde_json::Value::String(value.to_string()),
                );
                remaining = &remaining[2 + end_quote..];
            } else {
                // Unclosed quote — take rest
                let value = &remaining[1..];
                map.insert(
                    key.to_string(),
                    serde_json::Value::String(value.to_string()),
                );
                break;
            }
        } else {
            // Unquoted value — take until next --, comma, }, or end
            let val_end = remaining
                .find([',', '}'])
                .or_else(|| remaining.find("--"))
                .unwrap_or(remaining.len());
            let value = remaining[..val_end].trim();
            if !value.is_empty() {
                map.insert(
                    key.to_string(),
                    serde_json::Value::String(value.to_string()),
                );
            } else {
                // Flag with no value — set to true
                map.insert(key.to_string(), serde_json::Value::Bool(true));
            }
            remaining = &remaining[val_end..];
        }

        // Skip comma separator
        remaining = remaining.trim_start();
        if remaining.starts_with(',') {
            remaining = remaining[1..].trim_start();
        }
    }

    serde_json::Value::Object(map)
}

/// Try to parse a bare JSON object as a tool call.
/// The JSON must have a "name"/"function"/"tool" field matching a known tool.
fn try_parse_bare_json_tool_call(
    text: &str,
    tool_names: &[&str],
) -> Option<(String, serde_json::Value)> {
    // Find the end of this JSON object by counting braces
    let mut depth = 0;
    let mut end = 0;
    for (i, c) in text.char_indices() {
        match c {
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    end = i + 1;
                    break;
                }
            }
            _ => {}
        }
    }
    if end == 0 {
        return None;
    }

    parse_json_tool_call_object(&text[..end], tool_names)
}

/// Deduplicate tool calls from the response.
/// Returns a reference to the deduplicated tool calls.
pub fn deduplicate_tool_calls(response: &crate::llm_driver::CompletionResponse) -> Vec<&ToolCall> {
    let mut hash_set = std::collections::HashSet::new();
    let mut deduplicated = Vec::new();
    for tool_call in &response.tool_calls {
        let hash = LoopGuard::compute_hash(&tool_call.name, &tool_call.input);
        if hash_set.insert(hash) {
            deduplicated.push(tool_call);
        }
    }
    deduplicated
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm_driver::{CompletionResponse, LlmError};
    use async_trait::async_trait;
    use freeco_types::tool::ToolCall;
    use std::sync::atomic::{AtomicU32, Ordering};

    #[test]
    fn approval_denied_notice_never_suggests_turning_approvals_off() {
        let n = approval_denied_notice(2);
        assert!(n.contains("2 tool call(s) were denied"));
        assert!(n.contains("Do NOT retry denied tools"));
        assert!(n.contains("Never suggest turning approvals off"));
        assert!(!n.contains("--yolo"));
        assert!(!n.contains("auto_approve"));
    }

    #[test]
    fn test_max_iterations_constant() {
        assert_eq!(MAX_ITERATIONS, 50);
    }

    /// Issue #1098: when a response carries Thinking blocks, the persisted
    /// assistant turn must keep them so the next turn round-trips reasoning
    /// state to the model.
    #[test]
    fn test_build_assistant_message_preserves_thinking() {
        let response_blocks = vec![
            ContentBlock::Thinking {
                thinking: "Let me reason carefully...".to_string(),
                signature: Some("sig_anthropic_xyz".to_string()),
                provider_metadata: Some(serde_json::json!({
                    "format": "anthropic_extended_thinking"
                })),
            },
            ContentBlock::Text {
                text: "Initial response text".to_string(),
                provider_metadata: None,
            },
        ];
        // Final text might differ from the original Text block (phantom-action
        // recovery / synthesis fallback rewrites it). The helper should adopt
        // final_text into the persisted Text block.
        let final_text = "Initial response text";
        let msg = build_assistant_message_preserving_thinking(&response_blocks, final_text);
        assert_eq!(msg.role, Role::Assistant);
        let blocks = match &msg.content {
            MessageContent::Blocks(b) => b,
            other => panic!("expected blocks, got {other:?}"),
        };
        assert_eq!(blocks.len(), 2, "must preserve thinking + text");
        match &blocks[0] {
            ContentBlock::Thinking {
                thinking,
                signature,
                ..
            } => {
                assert_eq!(thinking, "Let me reason carefully...");
                assert_eq!(signature.as_deref(), Some("sig_anthropic_xyz"));
            }
            _ => panic!("expected Thinking first"),
        }
        match &blocks[1] {
            ContentBlock::Text { text, .. } => assert_eq!(text, "Initial response text"),
            _ => panic!("expected Text second"),
        }
    }

    /// Without thinking, fall back to the legacy `Message::assistant(text)`
    /// shape so existing JSONL mirrors and embeddings keep working.
    #[test]
    fn test_build_assistant_message_no_thinking_is_plain_text() {
        let response_blocks = vec![ContentBlock::Text {
            text: "Hi.".to_string(),
            provider_metadata: None,
        }];
        let msg = build_assistant_message_preserving_thinking(&response_blocks, "Hi.");
        match msg.content {
            MessageContent::Text(t) => assert_eq!(t, "Hi."),
            _ => panic!("expected plain text content for non-thinking responses"),
        }
    }

    /// Final text supplied by the loop (e.g. recovery stub) must replace
    /// the original text part — the persisted message reflects what was
    /// actually returned to the user, not the raw LLM output.
    #[test]
    fn test_build_assistant_message_final_text_replaces_original_text() {
        let response_blocks = vec![
            ContentBlock::Thinking {
                thinking: "deliberation".to_string(),
                signature: None,
                provider_metadata: Some(serde_json::json!({"format": "inline_think"})),
            },
            ContentBlock::Text {
                text: "raw LLM output".to_string(),
                provider_metadata: None,
            },
        ];
        let final_text = "[Task completed — recovered after empty response.]";
        let msg = build_assistant_message_preserving_thinking(&response_blocks, final_text);
        let blocks = match &msg.content {
            MessageContent::Blocks(b) => b,
            _ => panic!("expected blocks"),
        };
        let saved_text = blocks.iter().find_map(|b| match b {
            ContentBlock::Text { text, .. } => Some(text.as_str()),
            _ => None,
        });
        assert_eq!(saved_text, Some(final_text));
    }

    /// Issue #1148 — when the LLM hits MaxTokens, the persisted assistant
    /// turn must keep `Thinking` and `RedactedThinking` blocks so reasoning
    /// state survives across the token-limit boundary. The helper used by
    /// the MaxTokens branches is the same `build_assistant_message_preserving_thinking`
    /// that EndTurn uses; this test pins that contract for both block types
    /// so the four MaxTokens persistence sites stay correct.
    #[test]
    fn test_build_assistant_message_preserves_redacted_thinking_for_max_tokens() {
        let response_blocks = vec![
            ContentBlock::Thinking {
                thinking: "Mid-stream reasoning".to_string(),
                signature: Some("sig_xyz".to_string()),
                provider_metadata: Some(serde_json::json!({
                    "format": "anthropic_extended_thinking"
                })),
            },
            ContentBlock::RedactedThinking {
                data: "encrypted_blob_abc".to_string(),
            },
            ContentBlock::Text {
                text: "Partial answer before token limit".to_string(),
                provider_metadata: None,
            },
        ];
        let final_text = "Partial answer before token limit";
        let msg = build_assistant_message_preserving_thinking(&response_blocks, final_text);
        let blocks = match &msg.content {
            MessageContent::Blocks(b) => b,
            other => panic!("expected Blocks content for MaxTokens persistence, got {other:?}"),
        };

        // All reasoning blocks must survive the persistence step so the
        // follow-up "Please continue." turn carries them back to the model.
        let has_thinking = blocks
            .iter()
            .any(|b| matches!(b, ContentBlock::Thinking { .. }));
        let has_redacted = blocks
            .iter()
            .any(|b| matches!(b, ContentBlock::RedactedThinking { .. }));
        assert!(
            has_thinking,
            "Thinking block must be preserved on MaxTokens"
        );
        assert!(
            has_redacted,
            "RedactedThinking block must be preserved on MaxTokens"
        );

        // Verify the opaque blob is byte-identical (Anthropic rejects altered data).
        for b in blocks {
            if let ContentBlock::RedactedThinking { data } = b {
                assert_eq!(data, "encrypted_blob_abc");
            }
        }

        // Final text reflects what the user will see.
        let saved_text = blocks.iter().find_map(|b| match b {
            ContentBlock::Text { text, .. } => Some(text.as_str()),
            _ => None,
        });
        assert_eq!(saved_text, Some(final_text));
    }

    /// Issue #1187 — a turn that contains only `RedactedThinking` (no
    /// `Thinking` block) must still trigger the block-preserving path. The
    /// previous gate keyed solely on `Thinking`, so redacted-only turns were
    /// downgraded to plain text and the encrypted blob was lost on the next
    /// request, which Anthropic/Bedrock reject.
    #[test]
    fn test_build_assistant_message_preserves_redacted_only() {
        let response_blocks = vec![
            ContentBlock::RedactedThinking {
                data: "encrypted_only".to_string(),
            },
            ContentBlock::Text {
                text: "Answer".to_string(),
                provider_metadata: None,
            },
        ];
        let msg = build_assistant_message_preserving_thinking(&response_blocks, "Answer");
        let blocks = match &msg.content {
            MessageContent::Blocks(b) => b,
            other => panic!("expected Blocks content for redacted-only turn, got {other:?}"),
        };
        let has_redacted = blocks.iter().any(
            |b| matches!(b, ContentBlock::RedactedThinking { data } if data == "encrypted_only"),
        );
        assert!(
            has_redacted,
            "RedactedThinking-only turn must be preserved as Blocks"
        );
    }

    #[test]
    fn test_retry_constants() {
        assert_eq!(MAX_RETRIES, 3);
        assert_eq!(BASE_RETRY_DELAY_MS, 1000);
    }

    #[test]
    fn test_dynamic_truncate_short_unchanged() {
        use crate::context_budget::{truncate_tool_result_dynamic, ContextBudget};
        let budget = ContextBudget::new(200_000);
        let short = "Hello, world!";
        assert_eq!(truncate_tool_result_dynamic(short, &budget), short);
    }

    #[test]
    fn test_dynamic_truncate_over_limit() {
        use crate::context_budget::{truncate_tool_result_dynamic, ContextBudget};
        let budget = ContextBudget::new(200_000);
        let long = "x".repeat(budget.per_result_cap() + 10_000);
        let result = truncate_tool_result_dynamic(&long, &budget);
        assert!(result.len() <= budget.per_result_cap() + 200);
        assert!(result.contains("[TRUNCATED:"));
    }

    #[test]
    fn test_dynamic_truncate_newline_boundary() {
        use crate::context_budget::{truncate_tool_result_dynamic, ContextBudget};
        // Small budget to force truncation
        let budget = ContextBudget::new(1_000);
        let content = (0..200)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let result = truncate_tool_result_dynamic(&content, &budget);
        // Should break at a newline, not mid-line
        let before_marker = result.split("[TRUNCATED:").next().unwrap();
        let trimmed = before_marker.trim_end();
        assert!(!trimmed.is_empty());
    }

    #[test]
    fn test_max_continuations_constant() {
        assert_eq!(MAX_CONTINUATIONS, 5);
    }

    #[test]
    fn test_tool_timeout_constant() {
        assert_eq!(TOOL_TIMEOUT_SECS, 120);
        assert_eq!(AGENT_TOOL_TIMEOUT_SECS, 600);
    }

    /// All `tool_timeout_for` cases live in one test (defaults plus env
    /// overrides) to avoid env-var races between parallel test threads.
    /// Issue #1125: operators on slow local inference (vLLM on old GPUs) need
    /// to disable or extend the inter-agent timeout via env var.
    #[test]
    fn test_tool_timeout_for_agent_tools() {
        // Baseline: no env overrides → compiled-in defaults.
        std::env::remove_var("FREECO_AI_AGENT_TOOL_TIMEOUT_SECS");
        std::env::remove_var("FREECO_AI_TOOL_TIMEOUT_SECS");
        assert_eq!(
            tool_timeout_for("agent_send"),
            Some(Duration::from_secs(600))
        );
        assert_eq!(
            tool_timeout_for("agent_spawn"),
            Some(Duration::from_secs(600))
        );
        assert_eq!(
            tool_timeout_for("file_read"),
            Some(Duration::from_secs(120))
        );
        assert_eq!(
            tool_timeout_for("shell_exec"),
            Some(Duration::from_secs(120))
        );

        // Override: set to 0 → timeout disabled.
        std::env::set_var("FREECO_AI_AGENT_TOOL_TIMEOUT_SECS", "0");
        std::env::set_var("FREECO_AI_TOOL_TIMEOUT_SECS", "0");
        assert_eq!(tool_timeout_for("agent_send"), None);
        assert_eq!(tool_timeout_for("agent_spawn"), None);
        assert_eq!(tool_timeout_for("file_read"), None);

        // Override: custom positive values are honored verbatim.
        std::env::set_var("FREECO_AI_AGENT_TOOL_TIMEOUT_SECS", "1800");
        std::env::set_var("FREECO_AI_TOOL_TIMEOUT_SECS", "300");
        assert_eq!(
            tool_timeout_for("agent_send"),
            Some(Duration::from_secs(1800))
        );
        assert_eq!(
            tool_timeout_for("file_read"),
            Some(Duration::from_secs(300))
        );

        // Override: unparseable values fall back to compiled-in defaults.
        std::env::set_var("FREECO_AI_AGENT_TOOL_TIMEOUT_SECS", "not-a-number");
        std::env::set_var("FREECO_AI_TOOL_TIMEOUT_SECS", "");
        assert_eq!(
            tool_timeout_for("agent_send"),
            Some(Duration::from_secs(600))
        );
        assert_eq!(
            tool_timeout_for("file_read"),
            Some(Duration::from_secs(120))
        );

        std::env::remove_var("FREECO_AI_AGENT_TOOL_TIMEOUT_SECS");
        std::env::remove_var("FREECO_AI_TOOL_TIMEOUT_SECS");
    }

    #[test]
    fn test_max_history_messages() {
        // No cap by default: the whole conversation is sent, and compaction
        // near the context window keeps it in size.
        assert_eq!(MAX_HISTORY_MESSAGES, 0);
        assert_eq!(
            freeco_types::agent::DEFAULT_MAX_HISTORY_MESSAGES,
            MAX_HISTORY_MESSAGES
        );
    }

    /// Issue #871: an agent with a manifest override uses that value.
    #[test]
    fn test_effective_max_history_uses_manifest_override() {
        let mut manifest = freeco_types::agent::AgentManifest {
            max_history_messages: Some(40),
            ..Default::default()
        };
        assert_eq!(manifest.effective_max_history_messages(), 40);

        manifest.max_history_messages = Some(6);
        assert_eq!(manifest.effective_max_history_messages(), 6);
    }

    /// Issue #871: an agent without an override falls back to the runtime
    /// default. `Some(0)` is also treated as the default to avoid an agent
    /// accidentally disabling history entirely.
    #[test]
    fn test_effective_max_history_falls_back_to_default() {
        let mut manifest = freeco_types::agent::AgentManifest {
            max_history_messages: None,
            ..Default::default()
        };
        assert_eq!(
            manifest.effective_max_history_messages(),
            MAX_HISTORY_MESSAGES
        );

        manifest.max_history_messages = Some(0);
        assert_eq!(
            manifest.effective_max_history_messages(),
            MAX_HISTORY_MESSAGES
        );
    }

    /// Issue #871: `max_history_messages` round-trips through serde with
    /// `#[serde(default)]`, so manifests without the field still deserialize.
    #[test]
    fn test_manifest_max_history_round_trip_json() {
        let json_no_override = r#"{"name":"worker","module":"builtin:chat"}"#;
        let manifest: freeco_types::agent::AgentManifest =
            serde_json::from_str(json_no_override).unwrap();
        assert_eq!(manifest.max_history_messages, None);
        assert_eq!(
            manifest.effective_max_history_messages(),
            MAX_HISTORY_MESSAGES
        );

        let json_with_override =
            r#"{"name":"orchestrator","module":"builtin:chat","max_history_messages":40}"#;
        let manifest: freeco_types::agent::AgentManifest =
            serde_json::from_str(json_with_override).unwrap();
        assert_eq!(manifest.max_history_messages, Some(40));
        assert_eq!(manifest.effective_max_history_messages(), 40);
    }

    fn sample_image_block() -> ContentBlock {
        ContentBlock::Image {
            media_type: "image/png".to_string(),
            data: "aGVsbG8=".to_string(),
        }
    }

    #[test]
    fn test_build_user_turn_text_only() {
        let msg = build_user_turn_message("hello", None);
        assert_eq!(msg.role, Role::User);
        match msg.content {
            MessageContent::Text(text) => assert_eq!(text, "hello"),
            MessageContent::Blocks(_) => panic!("expected Text content for text-only turn"),
        }
    }

    #[test]
    fn test_build_user_turn_images_only() {
        let msg = build_user_turn_message("", Some(vec![sample_image_block()]));
        assert_eq!(msg.role, Role::User);
        match msg.content {
            MessageContent::Blocks(blocks) => {
                assert_eq!(blocks.len(), 1);
                assert!(matches!(blocks[0], ContentBlock::Image { .. }));
            }
            MessageContent::Text(_) => panic!("expected Blocks content for images-only turn"),
        }
    }

    #[test]
    fn test_build_user_turn_text_and_images_combined() {
        let msg =
            build_user_turn_message("what is in this image?", Some(vec![sample_image_block()]));
        assert_eq!(msg.role, Role::User);
        match msg.content {
            MessageContent::Blocks(blocks) => {
                assert_eq!(blocks.len(), 2, "text must be combined with images");
                match &blocks[0] {
                    ContentBlock::Text { text, .. } => {
                        assert_eq!(text, "what is in this image?");
                    }
                    _ => panic!("expected first block to be user text"),
                }
                assert!(matches!(blocks[1], ContentBlock::Image { .. }));
            }
            MessageContent::Text(_) => panic!("expected Blocks content for multimodal turn"),
        }
    }

    #[test]
    fn test_build_user_turn_whitespace_text_treated_as_empty() {
        let msg = build_user_turn_message("   \n", Some(vec![sample_image_block()]));
        match msg.content {
            MessageContent::Blocks(blocks) => {
                assert_eq!(blocks.len(), 1);
                assert!(matches!(blocks[0], ContentBlock::Image { .. }));
            }
            MessageContent::Text(_) => panic!("expected Blocks content"),
        }
    }

    #[test]
    fn test_build_user_turn_empty_blocks_falls_back_to_text() {
        let msg = build_user_turn_message("hi", Some(Vec::new()));
        match msg.content {
            MessageContent::Text(text) => assert_eq!(text, "hi"),
            MessageContent::Blocks(_) => panic!("expected Text content when blocks are empty"),
        }
    }

    // --- Integration tests for empty response guards ---

    fn test_manifest() -> AgentManifest {
        AgentManifest {
            name: "test-agent".to_string(),
            model: freeco_types::agent::ModelConfig {
                system_prompt: "You are a test agent.".to_string(),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    /// Mock driver that simulates: first call returns ToolUse with no text,
    /// second call returns EndTurn with empty text. This reproduces the bug
    /// where the LLM ends with no text after a tool-use cycle.
    struct EmptyAfterToolUseDriver {
        call_count: AtomicU32,
    }

    impl EmptyAfterToolUseDriver {
        fn new() -> Self {
            Self {
                call_count: AtomicU32::new(0),
            }
        }
    }

    #[async_trait]
    impl LlmDriver for EmptyAfterToolUseDriver {
        async fn complete(
            &self,
            _request: CompletionRequest,
        ) -> Result<CompletionResponse, LlmError> {
            let call = self.call_count.fetch_add(1, Ordering::Relaxed);
            if call == 0 {
                // First call: LLM wants to use a tool (with no text block)
                Ok(CompletionResponse {
                    content: vec![ContentBlock::ToolUse {
                        id: "tool_1".to_string(),
                        name: "fake_tool".to_string(),
                        input: serde_json::json!({"query": "test"}),
                        provider_metadata: None,
                    }],
                    stop_reason: StopReason::ToolUse,
                    tool_calls: vec![ToolCall {
                        id: "tool_1".to_string(),
                        name: "fake_tool".to_string(),
                        input: serde_json::json!({"query": "test"}),
                    }],
                    usage: TokenUsage {
                        input_tokens: 10,
                        output_tokens: 5,
                    },
                })
            } else {
                // Second call: LLM returns EndTurn with EMPTY text (the bug)
                Ok(CompletionResponse {
                    content: vec![],
                    stop_reason: StopReason::EndTurn,
                    tool_calls: vec![],
                    usage: TokenUsage {
                        input_tokens: 10,
                        output_tokens: 0,
                    },
                })
            }
        }
    }

    /// Mock driver that returns empty text with MaxTokens stop reason,
    /// repeated MAX_CONTINUATIONS times to trigger the max continuations path.
    struct EmptyMaxTokensDriver;

    #[async_trait]
    impl LlmDriver for EmptyMaxTokensDriver {
        async fn complete(
            &self,
            _request: CompletionRequest,
        ) -> Result<CompletionResponse, LlmError> {
            Ok(CompletionResponse {
                content: vec![],
                stop_reason: StopReason::MaxTokens,
                tool_calls: vec![],
                usage: TokenUsage {
                    input_tokens: 10,
                    output_tokens: 0,
                },
            })
        }
    }

    /// Mock driver that returns normal text (sanity check).
    struct NormalDriver;

    #[async_trait]
    impl LlmDriver for NormalDriver {
        async fn complete(
            &self,
            _request: CompletionRequest,
        ) -> Result<CompletionResponse, LlmError> {
            Ok(CompletionResponse {
                content: vec![ContentBlock::Text {
                    text: "Hello from the agent!".to_string(),
                    provider_metadata: None,
                }],
                stop_reason: StopReason::EndTurn,
                tool_calls: vec![],
                usage: TokenUsage {
                    input_tokens: 10,
                    output_tokens: 8,
                },
            })
        }
    }

    /// Mock driver that calls a tool the agent does not have, with new
    /// arguments every time, so every attempt fails.
    struct AlwaysFailingToolDriver {
        call_count: AtomicU32,
        input_tokens: u64,
    }

    impl AlwaysFailingToolDriver {
        fn new(input_tokens: u64) -> Self {
            Self {
                call_count: AtomicU32::new(0),
                input_tokens,
            }
        }
    }

    #[async_trait]
    impl LlmDriver for AlwaysFailingToolDriver {
        async fn complete(
            &self,
            _request: CompletionRequest,
        ) -> Result<CompletionResponse, LlmError> {
            let call = self.call_count.fetch_add(1, Ordering::Relaxed);
            let id = format!("tool_{call}");
            let input = serde_json::json!({ "attempt": call });
            Ok(CompletionResponse {
                content: vec![ContentBlock::ToolUse {
                    id: id.clone(),
                    name: "fake_tool".to_string(),
                    input: input.clone(),
                    provider_metadata: None,
                }],
                stop_reason: StopReason::ToolUse,
                tool_calls: vec![ToolCall {
                    id,
                    name: "fake_tool".to_string(),
                    input,
                }],
                usage: TokenUsage {
                    input_tokens: self.input_tokens,
                    output_tokens: 5,
                },
            })
        }
    }

    async fn run_turn(
        manifest: &AgentManifest,
        driver: Arc<dyn LlmDriver>,
    ) -> (AgentLoopResult, freeco_memory::session::Session) {
        let memory = freeco_memory::MemorySubstrate::open_in_memory(0.01).unwrap();
        let mut session = freeco_memory::session::Session {
            id: freeco_types::agent::SessionId::new(),
            agent_id: freeco_types::agent::AgentId::new(),
            messages: Vec::new(),
            context_window_tokens: 0,
            label: None,
        };
        let result = run_agent_loop(
            manifest,
            "Do the thing",
            &mut session,
            &memory,
            driver,
            &[],
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .await
        .expect("the turn ends with a message, not an error");
        (result, session)
    }

    /// After three failed attempts on one step the agent stops and asks,
    /// instead of retrying until the iteration cap.
    #[tokio::test]
    async fn three_failures_on_one_step_end_the_turn_with_a_question() {
        let driver = Arc::new(AlwaysFailingToolDriver::new(10));
        let (result, session) = run_turn(&test_manifest(), driver.clone()).await;

        assert_eq!(driver.call_count.load(Ordering::Relaxed), 3);
        assert_eq!(result.iterations, 3);
        assert!(
            result.response.contains("failed 3 times in a row"),
            "{}",
            result.response
        );
        assert!(result.response.contains("How do you want me to go on?"));
        // What it tried is listed as evidence.
        assert!(result.response.contains("Permission denied"));
        // The question is saved as the agent's reply.
        let last = session.messages.last().unwrap();
        assert_eq!(last.role, Role::Assistant);
    }

    /// The input-token budget for the turn stops it between model calls.
    #[tokio::test]
    async fn the_turn_budget_stops_the_turn() {
        let mut manifest = test_manifest();
        manifest.resources.max_turn_input_tokens = 150;
        manifest.resources.max_step_failures = 0;
        let driver = Arc::new(AlwaysFailingToolDriver::new(100));
        let (result, _) = run_turn(&manifest, driver.clone()).await;

        // 100 tokens after the first call, 200 after the second: no third.
        assert_eq!(driver.call_count.load(Ordering::Relaxed), 2);
        assert!(
            result.response.contains("200 input tokens"),
            "{}",
            result.response
        );
        assert!(result.response.contains("Tell me if I should go on"));
        assert_eq!(result.total_usage.input_tokens, 200);
    }

    /// An approval nobody answers in time parks the turn; one that is
    /// answered is passed through.
    #[tokio::test]
    async fn an_unanswered_approval_parks_the_turn() {
        let never = std::future::pending::<Option<freeco_types::tool::ToolResult>>();
        assert!(matches!(
            wait_for_approval(never, Some(Duration::from_millis(10))).await,
            ApprovalWait::Parked
        ));
        let answered = async { None };
        assert!(matches!(
            wait_for_approval(answered, Some(Duration::from_secs(5))).await,
            ApprovalWait::Done(None)
        ));
        let no_park = async { None };
        assert!(matches!(
            wait_for_approval(no_park, None).await,
            ApprovalWait::Done(None)
        ));
    }

    #[tokio::test]
    async fn test_empty_response_after_tool_use_returns_fallback() {
        let memory = freeco_memory::MemorySubstrate::open_in_memory(0.01).unwrap();
        let agent_id = freeco_types::agent::AgentId::new();
        let mut session = freeco_memory::session::Session {
            id: freeco_types::agent::SessionId::new(),
            agent_id,
            messages: Vec::new(),
            context_window_tokens: 0,
            label: None,
        };
        let manifest = test_manifest();
        let driver: Arc<dyn LlmDriver> = Arc::new(EmptyAfterToolUseDriver::new());

        let result = run_agent_loop(
            &manifest,
            "Do something with tools",
            &mut session,
            &memory,
            driver,
            &[], // no tools registered — the tool call will fail, which is fine
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None, // on_phase
            None, // media_engine
            None, // tts_engine
            None, // docker_config
            None, // hooks
            None, // context_window_tokens
            None, // process_manager
            None, // user_content_blocks
        )
        .await
        .expect("Loop should complete without error");

        // The response MUST NOT be empty — it should contain our fallback text
        assert!(
            !result.response.trim().is_empty(),
            "Response should not be empty after tool use, got: {:?}",
            result.response
        );
        assert!(
            result.response.contains("Task completed"),
            "Expected fallback message, got: {:?}",
            result.response
        );
    }

    #[tokio::test]
    async fn test_tool_error_injects_no_fabrication_guidance() {
        let memory = freeco_memory::MemorySubstrate::open_in_memory(0.01).unwrap();
        let agent_id = freeco_types::agent::AgentId::new();
        let mut session = freeco_memory::session::Session {
            id: freeco_types::agent::SessionId::new(),
            agent_id,
            messages: Vec::new(),
            context_window_tokens: 0,
            label: None,
        };
        let manifest = test_manifest();
        let driver: Arc<dyn LlmDriver> = Arc::new(EmptyAfterToolUseDriver::new());

        run_agent_loop(
            &manifest,
            "Do something with tools",
            &mut session,
            &memory,
            driver,
            &[], // no tools registered — the tool call will fail, which is fine
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None, // on_phase
            None, // media_engine
            None, // tts_engine
            None, // docker_config
            None, // hooks
            None, // context_window_tokens
            None, // process_manager
            None, // user_content_blocks
        )
        .await
        .expect("Loop should complete without error");

        let guidance_seen = session.messages.iter().any(|msg| {
            match &msg.content {
            MessageContent::Blocks(blocks) => blocks.iter().any(|block| {
                matches!(block, ContentBlock::Text { text, .. } if text == TOOL_ERROR_GUIDANCE)
            }),
            _ => false,
        }
        });

        assert!(
            guidance_seen,
            "Expected tool error guidance in session messages after failed tool call"
        );
    }

    #[tokio::test]
    async fn test_empty_response_max_tokens_returns_fallback() {
        let memory = freeco_memory::MemorySubstrate::open_in_memory(0.01).unwrap();
        let agent_id = freeco_types::agent::AgentId::new();
        let mut session = freeco_memory::session::Session {
            id: freeco_types::agent::SessionId::new(),
            agent_id,
            messages: Vec::new(),
            context_window_tokens: 0,
            label: None,
        };
        let manifest = test_manifest();
        let driver: Arc<dyn LlmDriver> = Arc::new(EmptyMaxTokensDriver);

        let result = run_agent_loop(
            &manifest,
            "Tell me something long",
            &mut session,
            &memory,
            driver,
            &[],
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None, // on_phase
            None, // media_engine
            None, // tts_engine
            None, // docker_config
            None, // hooks
            None, // context_window_tokens
            None, // process_manager
            None, // user_content_blocks
        )
        .await
        .expect("Loop should complete without error");

        // Should hit MAX_CONTINUATIONS and return fallback instead of empty
        assert!(
            !result.response.trim().is_empty(),
            "Response should not be empty on max tokens, got: {:?}",
            result.response
        );
        assert!(
            result.response.contains("token limit"),
            "Expected max-tokens fallback message, got: {:?}",
            result.response
        );
    }

    #[tokio::test]
    async fn test_normal_response_not_replaced_by_fallback() {
        let memory = freeco_memory::MemorySubstrate::open_in_memory(0.01).unwrap();
        let agent_id = freeco_types::agent::AgentId::new();
        let mut session = freeco_memory::session::Session {
            id: freeco_types::agent::SessionId::new(),
            agent_id,
            messages: Vec::new(),
            context_window_tokens: 0,
            label: None,
        };
        let manifest = test_manifest();
        let driver: Arc<dyn LlmDriver> = Arc::new(NormalDriver);

        let result = run_agent_loop(
            &manifest,
            "Say hello",
            &mut session,
            &memory,
            driver,
            &[],
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None, // on_phase
            None, // media_engine
            None, // tts_engine
            None, // docker_config
            None, // hooks
            None, // context_window_tokens
            None, // process_manager
            None, // user_content_blocks
        )
        .await
        .expect("Loop should complete without error");

        // Normal response should pass through unchanged
        assert_eq!(result.response, "Hello from the agent!");
    }

    #[tokio::test]
    async fn test_streaming_empty_response_after_tool_use_returns_fallback() {
        let memory = freeco_memory::MemorySubstrate::open_in_memory(0.01).unwrap();
        let agent_id = freeco_types::agent::AgentId::new();
        let mut session = freeco_memory::session::Session {
            id: freeco_types::agent::SessionId::new(),
            agent_id,
            messages: Vec::new(),
            context_window_tokens: 0,
            label: None,
        };
        let manifest = test_manifest();
        let driver: Arc<dyn LlmDriver> = Arc::new(EmptyAfterToolUseDriver::new());
        let (tx, _rx) = mpsc::channel(64);

        let result = run_agent_loop_streaming(
            &manifest,
            "Do something with tools",
            &mut session,
            &memory,
            driver,
            &[],
            None,
            tx,
            None,
            None,
            None,
            None,
            None,
            None,
            None, // on_phase
            None, // media_engine
            None, // tts_engine
            None, // docker_config
            None, // hooks
            None, // context_window_tokens
            None, // process_manager
            None, // user_content_blocks
        )
        .await
        .expect("Streaming loop should complete without error");

        assert!(
            !result.response.trim().is_empty(),
            "Streaming response should not be empty after tool use, got: {:?}",
            result.response
        );
        assert!(
            result.response.contains("Task completed"),
            "Expected fallback message in streaming, got: {:?}",
            result.response
        );
    }

    /// Mock driver that returns empty text on first call (EndTurn), then normal text on second.
    /// This tests the one-shot retry logic for iteration 0 empty responses.
    struct EmptyThenNormalDriver {
        call_count: AtomicU32,
    }

    impl EmptyThenNormalDriver {
        fn new() -> Self {
            Self {
                call_count: AtomicU32::new(0),
            }
        }
    }

    #[async_trait]
    impl LlmDriver for EmptyThenNormalDriver {
        async fn complete(
            &self,
            _request: CompletionRequest,
        ) -> Result<CompletionResponse, LlmError> {
            let call = self.call_count.fetch_add(1, Ordering::Relaxed);
            if call == 0 {
                // First call: empty EndTurn (triggers retry)
                Ok(CompletionResponse {
                    content: vec![],
                    stop_reason: StopReason::EndTurn,
                    tool_calls: vec![],
                    usage: TokenUsage {
                        input_tokens: 10,
                        output_tokens: 0,
                    },
                })
            } else {
                // Second call (retry): normal response
                Ok(CompletionResponse {
                    content: vec![ContentBlock::Text {
                        text: "Recovered after retry!".to_string(),
                        provider_metadata: None,
                    }],
                    stop_reason: StopReason::EndTurn,
                    tool_calls: vec![],
                    usage: TokenUsage {
                        input_tokens: 15,
                        output_tokens: 8,
                    },
                })
            }
        }
    }

    /// Mock driver that always returns empty EndTurn (no recovery on retry).
    /// Tests that the fallback message appears when retry also fails.
    struct AlwaysEmptyDriver;

    #[async_trait]
    impl LlmDriver for AlwaysEmptyDriver {
        async fn complete(
            &self,
            _request: CompletionRequest,
        ) -> Result<CompletionResponse, LlmError> {
            Ok(CompletionResponse {
                content: vec![],
                stop_reason: StopReason::EndTurn,
                tool_calls: vec![],
                usage: TokenUsage {
                    input_tokens: 10,
                    output_tokens: 0,
                },
            })
        }
    }

    #[tokio::test]
    async fn test_empty_first_response_retries_and_recovers() {
        let memory = freeco_memory::MemorySubstrate::open_in_memory(0.01).unwrap();
        let agent_id = freeco_types::agent::AgentId::new();
        let mut session = freeco_memory::session::Session {
            id: freeco_types::agent::SessionId::new(),
            agent_id,
            messages: Vec::new(),
            context_window_tokens: 0,
            label: None,
        };
        let manifest = test_manifest();
        let driver: Arc<dyn LlmDriver> = Arc::new(EmptyThenNormalDriver::new());

        let result = run_agent_loop(
            &manifest,
            "Hello",
            &mut session,
            &memory,
            driver,
            &[],
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None, // context_window_tokens
            None, // process_manager
            None, // user_content_blocks
        )
        .await
        .expect("Loop should recover via retry");

        assert_eq!(result.response, "Recovered after retry!");
        assert_eq!(
            result.iterations, 2,
            "Should have taken 2 iterations (retry)"
        );
    }

    #[tokio::test]
    async fn test_empty_first_response_fallback_when_retry_also_empty() {
        let memory = freeco_memory::MemorySubstrate::open_in_memory(0.01).unwrap();
        let agent_id = freeco_types::agent::AgentId::new();
        let mut session = freeco_memory::session::Session {
            id: freeco_types::agent::SessionId::new(),
            agent_id,
            messages: Vec::new(),
            context_window_tokens: 0,
            label: None,
        };
        let manifest = test_manifest();
        let driver: Arc<dyn LlmDriver> = Arc::new(AlwaysEmptyDriver);

        let result = run_agent_loop(
            &manifest,
            "Hello",
            &mut session,
            &memory,
            driver,
            &[],
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None, // context_window_tokens
            None, // process_manager
            None, // user_content_blocks
        )
        .await
        .expect("Loop should complete with fallback");

        // No tools were executed, so should get the empty response message
        assert!(
            result.response.contains("empty response"),
            "Expected empty response fallback (no tools executed), got: {:?}",
            result.response
        );
    }

    #[tokio::test]
    async fn test_max_history_messages_constant() {
        assert_eq!(MAX_HISTORY_MESSAGES, 0);
    }

    #[tokio::test]
    async fn test_streaming_empty_response_max_tokens_returns_fallback() {
        let memory = freeco_memory::MemorySubstrate::open_in_memory(0.01).unwrap();
        let agent_id = freeco_types::agent::AgentId::new();
        let mut session = freeco_memory::session::Session {
            id: freeco_types::agent::SessionId::new(),
            agent_id,
            messages: Vec::new(),
            context_window_tokens: 0,
            label: None,
        };
        let manifest = test_manifest();
        let driver: Arc<dyn LlmDriver> = Arc::new(EmptyMaxTokensDriver);
        let (tx, _rx) = mpsc::channel(64);

        let result = run_agent_loop_streaming(
            &manifest,
            "Tell me something long",
            &mut session,
            &memory,
            driver,
            &[],
            None,
            tx,
            None,
            None,
            None,
            None,
            None,
            None,
            None, // on_phase
            None, // media_engine
            None, // tts_engine
            None, // docker_config
            None, // hooks
            None, // context_window_tokens
            None, // process_manager
            None, // user_content_blocks
        )
        .await
        .expect("Streaming loop should complete without error");

        assert!(
            !result.response.trim().is_empty(),
            "Streaming response should not be empty on max tokens, got: {:?}",
            result.response
        );
        assert!(
            result.response.contains("token limit"),
            "Expected max-tokens fallback in streaming, got: {:?}",
            result.response
        );
    }

    #[test]
    fn test_recover_text_tool_calls_basic() {
        let tools = vec![ToolDefinition {
            name: "web_search".into(),
            description: "Search the web".into(),
            input_schema: serde_json::json!({}),
        }];
        let text =
            r#"Let me search for that. <function=web_search>{"query":"rust async"}</function>"#;
        let calls = recover_text_tool_calls(text, &tools);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].name, "web_search");
        assert_eq!(calls[0].input["query"], "rust async");
        assert!(calls[0].id.starts_with("recovered_"));
    }

    #[test]
    fn test_recover_text_tool_calls_xml_parameters() {
        let tools = vec![ToolDefinition {
            name: "shell_exec".into(),
            description: "Execute".into(),
            input_schema: serde_json::json!({}),
        }];
        let text = r#"<function=shell_exec><parameter=command>python3 "/tmp/run.py" --flag value</parameter></function>"#;
        let calls = recover_text_tool_calls(text, &tools);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].name, "shell_exec");
        assert_eq!(
            calls[0].input["command"],
            r#"python3 "/tmp/run.py" --flag value"#
        );
    }

    #[test]
    fn test_recover_text_tool_calls_xml_parameters_with_wrapper() {
        let tools = vec![ToolDefinition {
            name: "shell_exec".into(),
            description: "Execute".into(),
            input_schema: serde_json::json!({}),
        }];
        let text = r#"<tool_call>
<function=shell_exec>
<parameter=command>python3 "/tmp/poll.py" --job-id "abc123"</parameter>
</function>
</tool_call>"#;
        let calls = recover_text_tool_calls(text, &tools);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].name, "shell_exec");
        assert_eq!(
            calls[0].input["command"],
            r#"python3 "/tmp/poll.py" --job-id "abc123""#
        );
    }

    #[test]
    fn test_recover_text_tool_calls_unknown_tool() {
        let tools = vec![ToolDefinition {
            name: "web_search".into(),
            description: "Search the web".into(),
            input_schema: serde_json::json!({}),
        }];
        let text = r#"<function=hack_system>{"cmd":"rm -rf /"}</function>"#;
        let calls = recover_text_tool_calls(text, &tools);
        assert!(calls.is_empty(), "Unknown tools should be rejected");
    }

    #[test]
    fn test_recover_text_tool_calls_invalid_json() {
        let tools = vec![ToolDefinition {
            name: "web_search".into(),
            description: "Search the web".into(),
            input_schema: serde_json::json!({}),
        }];
        let text = r#"<function=web_search>not valid json</function>"#;
        let calls = recover_text_tool_calls(text, &tools);
        assert!(calls.is_empty(), "Invalid JSON should be skipped");
    }

    #[test]
    fn test_recover_text_tool_calls_multiple() {
        let tools = vec![
            ToolDefinition {
                name: "web_search".into(),
                description: "Search".into(),
                input_schema: serde_json::json!({}),
            },
            ToolDefinition {
                name: "read_file".into(),
                description: "Read a file".into(),
                input_schema: serde_json::json!({}),
            },
        ];
        let text = r#"<function=web_search>{"query":"hello"}</function> then <function=read_file>{"path":"a.txt"}</function>"#;
        let calls = recover_text_tool_calls(text, &tools);
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].name, "web_search");
        assert_eq!(calls[1].name, "read_file");
    }

    #[test]
    fn test_recover_text_tool_calls_no_pattern() {
        let tools = vec![ToolDefinition {
            name: "web_search".into(),
            description: "Search".into(),
            input_schema: serde_json::json!({}),
        }];
        let text = "Just a normal response with no tool calls.";
        let calls = recover_text_tool_calls(text, &tools);
        assert!(calls.is_empty());
    }

    #[test]
    fn test_recover_text_tool_calls_empty_tools() {
        let text = r#"<function=web_search>{"query":"hello"}</function>"#;
        let calls = recover_text_tool_calls(text, &[]);
        assert!(calls.is_empty(), "No tools = no recovery");
    }

    // --- Deep edge-case tests for text-to-tool recovery ---

    #[test]
    fn test_recover_text_tool_calls_nested_json() {
        let tools = vec![ToolDefinition {
            name: "web_search".into(),
            description: "Search".into(),
            input_schema: serde_json::json!({}),
        }];
        let text = r#"<function=web_search>{"query":"rust","filters":{"lang":"en","year":2024}}</function>"#;
        let calls = recover_text_tool_calls(text, &tools);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].input["filters"]["lang"], "en");
    }

    #[test]
    fn test_recover_text_tool_calls_with_surrounding_text() {
        let tools = vec![ToolDefinition {
            name: "web_search".into(),
            description: "Search".into(),
            input_schema: serde_json::json!({}),
        }];
        let text = "Sure, let me search that for you.\n\n<function=web_search>{\"query\":\"rust async programming\"}</function>\n\nI'll get back to you with results.";
        let calls = recover_text_tool_calls(text, &tools);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].input["query"], "rust async programming");
    }

    #[test]
    fn test_recover_text_tool_calls_whitespace_in_json() {
        let tools = vec![ToolDefinition {
            name: "web_search".into(),
            description: "Search".into(),
            input_schema: serde_json::json!({}),
        }];
        // Some models emit pretty-printed JSON
        let text = "<function=web_search>\n  {\"query\": \"hello world\"}\n</function>";
        let calls = recover_text_tool_calls(text, &tools);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].input["query"], "hello world");
    }

    #[test]
    fn test_recover_text_tool_calls_unclosed_tag() {
        let tools = vec![ToolDefinition {
            name: "web_search".into(),
            description: "Search".into(),
            input_schema: serde_json::json!({}),
        }];
        // Missing </function> — should gracefully skip
        let text = r#"<function=web_search>{"query":"test"}"#;
        let calls = recover_text_tool_calls(text, &tools);
        assert!(calls.is_empty(), "Unclosed tag should be skipped");
    }

    #[test]
    fn test_recover_text_tool_calls_missing_closing_bracket() {
        let tools = vec![ToolDefinition {
            name: "web_search".into(),
            description: "Search".into(),
            input_schema: serde_json::json!({}),
        }];
        // Missing > after tool name
        let text = r#"<function=web_search{"query":"test"}</function>"#;
        let calls = recover_text_tool_calls(text, &tools);
        // The parser finds > inside JSON, will likely produce invalid tool name
        // or invalid JSON — either way, should not panic
        // (just verifying no panic / no bad behavior)
        let _ = calls;
    }

    #[test]
    fn test_recover_text_tool_calls_empty_json_object() {
        let tools = vec![ToolDefinition {
            name: "list_files".into(),
            description: "List".into(),
            input_schema: serde_json::json!({}),
        }];
        let text = r#"<function=list_files>{}</function>"#;
        let calls = recover_text_tool_calls(text, &tools);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].name, "list_files");
        assert_eq!(calls[0].input, serde_json::json!({}));
    }

    #[test]
    fn test_recover_text_tool_calls_mixed_valid_invalid() {
        let tools = vec![
            ToolDefinition {
                name: "web_search".into(),
                description: "Search".into(),
                input_schema: serde_json::json!({}),
            },
            ToolDefinition {
                name: "read_file".into(),
                description: "Read".into(),
                input_schema: serde_json::json!({}),
            },
        ];
        // First: valid, second: unknown tool, third: valid
        let text = r#"<function=web_search>{"q":"a"}</function> <function=unknown>{"x":1}</function> <function=read_file>{"path":"b"}</function>"#;
        let calls = recover_text_tool_calls(text, &tools);
        assert_eq!(calls.len(), 2, "Should recover 2 valid, skip 1 unknown");
        assert_eq!(calls[0].name, "web_search");
        assert_eq!(calls[1].name, "read_file");
    }

    // --- Variant 2 pattern tests: <function>NAME{JSON}</function> ---

    #[test]
    fn test_recover_variant2_basic() {
        let tools = vec![ToolDefinition {
            name: "web_fetch".into(),
            description: "Fetch".into(),
            input_schema: serde_json::json!({}),
        }];
        let text = r#"<function>web_fetch{"url":"https://example.com"}</function>"#;
        let calls = recover_text_tool_calls(text, &tools);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].name, "web_fetch");
        assert_eq!(calls[0].input["url"], "https://example.com");
    }

    #[test]
    fn test_recover_variant2_unknown_tool() {
        let tools = vec![ToolDefinition {
            name: "web_search".into(),
            description: "Search".into(),
            input_schema: serde_json::json!({}),
        }];
        let text = r#"<function>unknown_tool{"q":"test"}</function>"#;
        let calls = recover_text_tool_calls(text, &tools);
        assert_eq!(calls.len(), 0);
    }

    #[test]
    fn test_recover_variant2_with_surrounding_text() {
        let tools = vec![ToolDefinition {
            name: "web_search".into(),
            description: "Search".into(),
            input_schema: serde_json::json!({}),
        }];
        let text = r#"Let me search for that. <function>web_search{"query":"rust lang"}</function> I'll find the answer."#;
        let calls = recover_text_tool_calls(text, &tools);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].name, "web_search");
    }

    #[test]
    fn test_recover_both_variants_mixed() {
        let tools = vec![
            ToolDefinition {
                name: "web_search".into(),
                description: "Search".into(),
                input_schema: serde_json::json!({}),
            },
            ToolDefinition {
                name: "web_fetch".into(),
                description: "Fetch".into(),
                input_schema: serde_json::json!({}),
            },
        ];
        // Mix of variant 1 and variant 2
        let text = r#"<function=web_search>{"q":"a"}</function> <function>web_fetch{"url":"https://x.com"}</function>"#;
        let calls = recover_text_tool_calls(text, &tools);
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].name, "web_search");
        assert_eq!(calls[1].name, "web_fetch");
    }

    #[test]
    fn test_recover_tool_tag_variant() {
        let tools = vec![ToolDefinition {
            name: "exec".into(),
            description: "Execute".into(),
            input_schema: serde_json::json!({}),
        }];
        let text = r#"I'll run that for you. <tool>exec{"command":"ls -la"}</tool>"#;
        let calls = recover_text_tool_calls(text, &tools);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].name, "exec");
        assert_eq!(calls[0].input["command"], "ls -la");
    }

    #[test]
    fn test_recover_markdown_code_block() {
        let tools = vec![ToolDefinition {
            name: "exec".into(),
            description: "Execute".into(),
            input_schema: serde_json::json!({}),
        }];
        let text = "I'll execute that command:\n```\nexec {\"command\": \"ls -la\"}\n```";
        let calls = recover_text_tool_calls(text, &tools);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].name, "exec");
        assert_eq!(calls[0].input["command"], "ls -la");
    }

    #[test]
    fn test_recover_markdown_code_block_with_lang() {
        let tools = vec![ToolDefinition {
            name: "web_search".into(),
            description: "Search".into(),
            input_schema: serde_json::json!({}),
        }];
        let text = "```json\nweb_search {\"query\": \"rust\"}\n```";
        let calls = recover_text_tool_calls(text, &tools);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].name, "web_search");
    }

    #[test]
    fn test_recover_backtick_wrapped() {
        let tools = vec![ToolDefinition {
            name: "exec".into(),
            description: "Execute".into(),
            input_schema: serde_json::json!({}),
        }];
        let text = r#"Let me run `exec {"command":"pwd"}` for you."#;
        let calls = recover_text_tool_calls(text, &tools);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].name, "exec");
        assert_eq!(calls[0].input["command"], "pwd");
    }

    #[test]
    fn test_recover_backtick_ignores_unknown_tool() {
        let tools = vec![ToolDefinition {
            name: "exec".into(),
            description: "Execute".into(),
            input_schema: serde_json::json!({}),
        }];
        let text = r#"Try `unknown_tool {"key":"val"}` instead."#;
        let calls = recover_text_tool_calls(text, &tools);
        assert!(calls.is_empty());
    }

    #[test]
    fn test_recover_no_duplicates_across_patterns() {
        let tools = vec![ToolDefinition {
            name: "exec".into(),
            description: "Execute".into(),
            input_schema: serde_json::json!({}),
        }];
        // Same call in both function tag and tool tag — should only appear once
        let text =
            r#"<function=exec>{"command":"ls"}</function> <tool>exec{"command":"ls"}</tool>"#;
        let calls = recover_text_tool_calls(text, &tools);
        assert_eq!(calls.len(), 1);
    }

    // --- Pattern 6: [TOOL_CALL]...[/TOOL_CALL] tests (issue #354) ---

    #[test]
    fn test_recover_tool_call_block_json() {
        let tools = vec![ToolDefinition {
            name: "shell_exec".into(),
            description: "Execute shell command".into(),
            input_schema: serde_json::json!({}),
        }];
        let text = "[TOOL_CALL]\n{\"name\": \"shell_exec\", \"arguments\": {\"command\": \"ls -la\"}}\n[/TOOL_CALL]";
        let calls = recover_text_tool_calls(text, &tools);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].name, "shell_exec");
        assert_eq!(calls[0].input["command"], "ls -la");
    }

    #[test]
    fn test_recover_tool_call_block_arrow_syntax() {
        let tools = vec![ToolDefinition {
            name: "shell_exec".into(),
            description: "Execute shell command".into(),
            input_schema: serde_json::json!({}),
        }];
        // Exact format from issue #354
        let text = "[TOOL_CALL]\n{tool => \"shell_exec\", args => {\n--command \"ls -F /\"\n}}\n[/TOOL_CALL]";
        let calls = recover_text_tool_calls(text, &tools);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].name, "shell_exec");
        assert_eq!(calls[0].input["command"], "ls -F /");
    }

    #[test]
    fn test_recover_tool_call_block_unknown_tool() {
        let tools = vec![ToolDefinition {
            name: "shell_exec".into(),
            description: "Execute".into(),
            input_schema: serde_json::json!({}),
        }];
        let text = "[TOOL_CALL]\n{\"name\": \"hack_system\", \"arguments\": {\"cmd\": \"rm -rf /\"}}\n[/TOOL_CALL]";
        let calls = recover_text_tool_calls(text, &tools);
        assert!(calls.is_empty());
    }

    #[test]
    fn test_recover_tool_call_block_multiple() {
        let tools = vec![
            ToolDefinition {
                name: "shell_exec".into(),
                description: "Execute".into(),
                input_schema: serde_json::json!({}),
            },
            ToolDefinition {
                name: "file_read".into(),
                description: "Read".into(),
                input_schema: serde_json::json!({}),
            },
        ];
        let text = "[TOOL_CALL]\n{\"name\": \"shell_exec\", \"arguments\": {\"command\": \"ls\"}}\n[/TOOL_CALL]\nSome text.\n[TOOL_CALL]\n{\"name\": \"file_read\", \"arguments\": {\"path\": \"/tmp/test.txt\"}}\n[/TOOL_CALL]";
        let calls = recover_text_tool_calls(text, &tools);
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].name, "shell_exec");
        assert_eq!(calls[1].name, "file_read");
    }

    #[test]
    fn test_recover_tool_call_block_unclosed() {
        let tools = vec![ToolDefinition {
            name: "shell_exec".into(),
            description: "Execute".into(),
            input_schema: serde_json::json!({}),
        }];
        // Unclosed [TOOL_CALL] — pattern 6 skips it, but pattern 8 (bare JSON)
        // still finds the valid JSON tool call object.
        let text = "[TOOL_CALL]\n{\"name\": \"shell_exec\", \"arguments\": {\"command\": \"ls\"}}";
        let calls = recover_text_tool_calls(text, &tools);
        assert_eq!(calls.len(), 1, "Bare JSON fallback should recover this");
        assert_eq!(calls[0].name, "shell_exec");
    }

    // --- Pattern 7: <tool_call>JSON</tool_call> tests (Qwen3, issue #332) ---

    #[test]
    fn test_recover_tool_call_xml_basic() {
        let tools = vec![ToolDefinition {
            name: "shell_exec".into(),
            description: "Execute".into(),
            input_schema: serde_json::json!({}),
        }];
        let text = "<tool_call>\n{\"name\": \"shell_exec\", \"arguments\": {\"command\": \"ls -la\"}}\n</tool_call>";
        let calls = recover_text_tool_calls(text, &tools);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].name, "shell_exec");
        assert_eq!(calls[0].input["command"], "ls -la");
    }

    #[test]
    fn test_recover_tool_call_xml_with_surrounding_text() {
        let tools = vec![ToolDefinition {
            name: "web_search".into(),
            description: "Search".into(),
            input_schema: serde_json::json!({}),
        }];
        let text = "I'll search for that.\n\n<tool_call>\n{\"name\": \"web_search\", \"arguments\": {\"query\": \"rust async\"}}\n</tool_call>\n\nLet me get results.";
        let calls = recover_text_tool_calls(text, &tools);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].name, "web_search");
        assert_eq!(calls[0].input["query"], "rust async");
    }

    #[test]
    fn test_recover_tool_call_xml_function_field() {
        let tools = vec![ToolDefinition {
            name: "file_read".into(),
            description: "Read".into(),
            input_schema: serde_json::json!({}),
        }];
        let text = "<tool_call>{\"function\": \"file_read\", \"arguments\": {\"path\": \"/etc/hosts\"}}</tool_call>";
        let calls = recover_text_tool_calls(text, &tools);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].name, "file_read");
    }

    #[test]
    fn test_recover_tool_call_xml_parameters_field() {
        let tools = vec![ToolDefinition {
            name: "web_fetch".into(),
            description: "Fetch".into(),
            input_schema: serde_json::json!({}),
        }];
        let text = "<tool_call>{\"name\": \"web_fetch\", \"parameters\": {\"url\": \"https://example.com\"}}</tool_call>";
        let calls = recover_text_tool_calls(text, &tools);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].name, "web_fetch");
        assert_eq!(calls[0].input["url"], "https://example.com");
    }

    #[test]
    fn test_recover_tool_call_xml_stringified_args() {
        let tools = vec![ToolDefinition {
            name: "shell_exec".into(),
            description: "Execute".into(),
            input_schema: serde_json::json!({}),
        }];
        let text = "<tool_call>{\"name\": \"shell_exec\", \"arguments\": \"{\\\"command\\\": \\\"pwd\\\"}\"}</tool_call>";
        let calls = recover_text_tool_calls(text, &tools);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].name, "shell_exec");
        assert_eq!(calls[0].input["command"], "pwd");
    }

    #[test]
    fn test_recover_tool_call_xml_unknown_tool() {
        let tools = vec![ToolDefinition {
            name: "shell_exec".into(),
            description: "Execute".into(),
            input_schema: serde_json::json!({}),
        }];
        let text = "<tool_call>{\"name\": \"hack_system\", \"arguments\": {\"cmd\": \"rm -rf /\"}}</tool_call>";
        let calls = recover_text_tool_calls(text, &tools);
        assert!(calls.is_empty());
    }

    #[test]
    fn test_recover_tool_call_xml_multiple() {
        let tools = vec![
            ToolDefinition {
                name: "shell_exec".into(),
                description: "Execute".into(),
                input_schema: serde_json::json!({}),
            },
            ToolDefinition {
                name: "web_search".into(),
                description: "Search".into(),
                input_schema: serde_json::json!({}),
            },
        ];
        let text = "<tool_call>{\"name\": \"shell_exec\", \"arguments\": {\"command\": \"ls\"}}</tool_call>\n<tool_call>{\"name\": \"web_search\", \"arguments\": {\"query\": \"rust\"}}</tool_call>";
        let calls = recover_text_tool_calls(text, &tools);
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].name, "shell_exec");
        assert_eq!(calls[1].name, "web_search");
    }

    // --- Pattern 8: Bare JSON tool call object tests ---

    #[test]
    fn test_recover_bare_json_tool_call() {
        let tools = vec![ToolDefinition {
            name: "shell_exec".into(),
            description: "Execute".into(),
            input_schema: serde_json::json!({}),
        }];
        let text =
            "I'll run that: {\"name\": \"shell_exec\", \"arguments\": {\"command\": \"ls -la\"}}";
        let calls = recover_text_tool_calls(text, &tools);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].name, "shell_exec");
        assert_eq!(calls[0].input["command"], "ls -la");
    }

    #[test]
    fn test_recover_bare_json_no_false_positive() {
        let tools = vec![ToolDefinition {
            name: "shell_exec".into(),
            description: "Execute".into(),
            input_schema: serde_json::json!({}),
        }];
        let text = "The config looks like {\"debug\": true, \"level\": \"info\"}";
        let calls = recover_text_tool_calls(text, &tools);
        assert!(calls.is_empty());
    }

    #[test]
    fn test_recover_bare_json_skipped_when_tags_found() {
        let tools = vec![ToolDefinition {
            name: "shell_exec".into(),
            description: "Execute".into(),
            input_schema: serde_json::json!({}),
        }];
        let text = "<function=shell_exec>{\"command\":\"ls\"}</function> {\"name\": \"shell_exec\", \"arguments\": {\"command\": \"pwd\"}}";
        let calls = recover_text_tool_calls(text, &tools);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].input["command"], "ls");
    }

    // --- Pattern 9: XML-attribute style <function name="..." parameters="..." /> ---

    #[test]
    fn test_recover_xml_attribute_basic() {
        let tools = vec![ToolDefinition {
            name: "web_search".into(),
            description: "Search".into(),
            input_schema: serde_json::json!({}),
        }];
        let text = r#"<function name="web_search" parameters="{&quot;query&quot;: &quot;best crypto 2024&quot;}" />"#;
        let calls = recover_text_tool_calls(text, &tools);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].name, "web_search");
        assert_eq!(calls[0].input["query"], "best crypto 2024");
    }

    #[test]
    fn test_recover_xml_attribute_unknown_tool() {
        let tools = vec![ToolDefinition {
            name: "web_search".into(),
            description: "Search".into(),
            input_schema: serde_json::json!({}),
        }];
        let text = r#"<function name="unknown_tool" parameters="{&quot;x&quot;: 1}" />"#;
        let calls = recover_text_tool_calls(text, &tools);
        assert!(calls.is_empty());
    }

    #[test]
    fn test_recover_xml_attribute_non_selfclosing() {
        let tools = vec![ToolDefinition {
            name: "shell_exec".into(),
            description: "Execute".into(),
            input_schema: serde_json::json!({}),
        }];
        let text = r#"<function name="shell_exec" parameters="{&quot;command&quot;: &quot;ls&quot;}"></function>"#;
        let calls = recover_text_tool_calls(text, &tools);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].name, "shell_exec");
    }

    // --- Pattern 10: <|plugin|>...<|endofblock|> tests ---

    #[test]
    fn test_recover_plugin_block() {
        let tools = vec![ToolDefinition {
            name: "web_search".into(),
            description: "Search".into(),
            input_schema: serde_json::json!({}),
        }];
        let text = "<|plugin|>\n{\"name\": \"web_search\", \"arguments\": {\"query\": \"rust\"}}\n<|endofblock|>";
        let calls = recover_text_tool_calls(text, &tools);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].name, "web_search");
        assert_eq!(calls[0].input["query"], "rust");
    }

    #[test]
    fn test_recover_plugin_block_unknown_tool() {
        let tools = vec![ToolDefinition {
            name: "web_search".into(),
            description: "Search".into(),
            input_schema: serde_json::json!({}),
        }];
        let text =
            "<|plugin|>\n{\"name\": \"hack\", \"arguments\": {\"cmd\": \"rm\"}}\n<|endofblock|>";
        let calls = recover_text_tool_calls(text, &tools);
        assert!(calls.is_empty());
    }

    // --- Pattern 11: Action/Action Input tests ---

    #[test]
    fn test_recover_action_input() {
        let tools = vec![ToolDefinition {
            name: "web_search".into(),
            description: "Search".into(),
            input_schema: serde_json::json!({}),
        }];
        let text = "Action: web_search\nAction Input: {\"query\": \"rust programming\"}";
        let calls = recover_text_tool_calls(text, &tools);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].name, "web_search");
        assert_eq!(calls[0].input["query"], "rust programming");
    }

    #[test]
    fn test_recover_action_input_unknown_tool() {
        let tools = vec![ToolDefinition {
            name: "web_search".into(),
            description: "Search".into(),
            input_schema: serde_json::json!({}),
        }];
        let text = "Action: unknown_tool\nAction Input: {\"key\": \"value\"}";
        let calls = recover_text_tool_calls(text, &tools);
        assert!(calls.is_empty());
    }

    // --- Pattern 12: name + JSON on next line tests ---

    #[test]
    fn test_recover_name_json_nextline() {
        let tools = vec![ToolDefinition {
            name: "shell_exec".into(),
            description: "Execute".into(),
            input_schema: serde_json::json!({}),
        }];
        let text = "shell_exec\n{\"command\": \"ls -la\"}";
        let calls = recover_text_tool_calls(text, &tools);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].name, "shell_exec");
        assert_eq!(calls[0].input["command"], "ls -la");
    }

    #[test]
    fn test_recover_name_json_nextline_unknown() {
        let tools = vec![ToolDefinition {
            name: "shell_exec".into(),
            description: "Execute".into(),
            input_schema: serde_json::json!({}),
        }];
        let text = "unknown_tool\n{\"command\": \"ls\"}";
        let calls = recover_text_tool_calls(text, &tools);
        assert!(calls.is_empty());
    }

    // --- Pattern 13: <tool_use> tests ---

    #[test]
    fn test_recover_tool_use_block() {
        let tools = vec![ToolDefinition {
            name: "web_search".into(),
            description: "Search".into(),
            input_schema: serde_json::json!({}),
        }];
        let text =
            "<tool_use>{\"name\": \"web_search\", \"arguments\": {\"query\": \"test\"}}</tool_use>";
        let calls = recover_text_tool_calls(text, &tools);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].name, "web_search");
    }

    #[test]
    fn test_recover_tool_use_block_unknown() {
        let tools = vec![ToolDefinition {
            name: "web_search".into(),
            description: "Search".into(),
            input_schema: serde_json::json!({}),
        }];
        let text = "<tool_use>{\"name\": \"hack\", \"arguments\": {\"cmd\": \"rm\"}}</tool_use>";
        let calls = recover_text_tool_calls(text, &tools);
        assert!(calls.is_empty());
    }

    // --- Helper function tests ---

    #[test]
    fn test_parse_dash_dash_args_basic() {
        let result = parse_dash_dash_args("{--command \"ls -F /\"}");
        assert_eq!(result["command"], "ls -F /");
    }

    #[test]
    fn test_parse_dash_dash_args_multiple() {
        let result = parse_dash_dash_args("{--file \"test.txt\", --verbose}");
        assert_eq!(result["file"], "test.txt");
        assert_eq!(result["verbose"], true);
    }

    #[test]
    fn test_parse_dash_dash_args_unquoted_value() {
        let result = parse_dash_dash_args("{--count 5}");
        assert_eq!(result["count"], "5");
    }

    #[test]
    fn test_parse_json_tool_call_object_standard() {
        let tool_names = vec!["shell_exec"];
        let result = parse_json_tool_call_object(
            "{\"name\": \"shell_exec\", \"arguments\": {\"command\": \"ls\"}}",
            &tool_names,
        );
        assert!(result.is_some());
        let (name, args) = result.unwrap();
        assert_eq!(name, "shell_exec");
        assert_eq!(args["command"], "ls");
    }

    #[test]
    fn test_parse_json_tool_call_object_function_field() {
        let tool_names = vec!["web_fetch"];
        let result = parse_json_tool_call_object(
            "{\"function\": \"web_fetch\", \"parameters\": {\"url\": \"https://x.com\"}}",
            &tool_names,
        );
        assert!(result.is_some());
        let (name, args) = result.unwrap();
        assert_eq!(name, "web_fetch");
        assert_eq!(args["url"], "https://x.com");
    }

    #[test]
    fn test_parse_json_tool_call_object_unknown_tool() {
        let tool_names = vec!["shell_exec"];
        let result =
            parse_json_tool_call_object("{\"name\": \"unknown\", \"arguments\": {}}", &tool_names);
        assert!(result.is_none());
    }

    // --- End-to-end integration test: text-as-tool-call recovery through agent loop ---

    /// Mock driver that simulates a Groq/Llama model outputting tool calls as text.
    /// Call 1: Returns text with `<function=web_search>...</function>` (EndTurn, no tool_calls)
    /// Call 2: Returns a normal text response (after tool result is provided)
    struct TextToolCallDriver {
        call_count: AtomicU32,
    }

    impl TextToolCallDriver {
        fn new() -> Self {
            Self {
                call_count: AtomicU32::new(0),
            }
        }
    }

    /// Mock driver that emits nested XML parameter-style tool calls as plain text.
    struct NestedXmlTextToolCallDriver {
        call_count: AtomicU32,
    }

    impl NestedXmlTextToolCallDriver {
        fn new() -> Self {
            Self {
                call_count: AtomicU32::new(0),
            }
        }
    }

    #[async_trait]
    impl LlmDriver for NestedXmlTextToolCallDriver {
        async fn complete(
            &self,
            _request: CompletionRequest,
        ) -> Result<CompletionResponse, LlmError> {
            let call = self.call_count.fetch_add(1, Ordering::Relaxed);
            if call == 0 {
                Ok(CompletionResponse {
                    content: vec![ContentBlock::Text {
                        text: "<tool_call><function=web_search><parameter=query>rust async</parameter></function></tool_call>".to_string(),
                        provider_metadata: None,
                    }],
                    stop_reason: StopReason::EndTurn,
                    tool_calls: vec![],
                    usage: TokenUsage {
                        input_tokens: 18,
                        output_tokens: 10,
                    },
                })
            } else {
                Ok(CompletionResponse {
                    content: vec![ContentBlock::Text {
                        text: "Recovered nested XML tool call successfully.".to_string(),
                        provider_metadata: None,
                    }],
                    stop_reason: StopReason::EndTurn,
                    tool_calls: vec![],
                    usage: TokenUsage {
                        input_tokens: 24,
                        output_tokens: 8,
                    },
                })
            }
        }
    }

    #[async_trait]
    impl LlmDriver for TextToolCallDriver {
        async fn complete(
            &self,
            _request: CompletionRequest,
        ) -> Result<CompletionResponse, LlmError> {
            let call = self.call_count.fetch_add(1, Ordering::Relaxed);
            if call == 0 {
                // Simulate Groq/Llama: tool call as text, not in tool_calls field
                Ok(CompletionResponse {
                    content: vec![ContentBlock::Text {
                        text: r#"Let me search for that. <function=web_search>{"query":"rust async"}</function>"#.to_string(),
                        provider_metadata: None,
                    }],
                    stop_reason: StopReason::EndTurn,
                    tool_calls: vec![], // BUG: no tool_calls!
                    usage: TokenUsage {
                        input_tokens: 20,
                        output_tokens: 15,
                    },
                })
            } else {
                // After tool result, return normal response
                Ok(CompletionResponse {
                    content: vec![ContentBlock::Text {
                        text: "Based on the search results, Rust async is great!".to_string(),
                        provider_metadata: None,
                    }],
                    stop_reason: StopReason::EndTurn,
                    tool_calls: vec![],
                    usage: TokenUsage {
                        input_tokens: 30,
                        output_tokens: 12,
                    },
                })
            }
        }
    }

    #[tokio::test]
    async fn test_text_tool_call_recovery_e2e() {
        // This is THE critical test: a model outputs a tool call as text,
        // the recovery code detects it, promotes it to ToolUse, executes the tool,
        // and the agent loop continues to produce a final response.
        let memory = freeco_memory::MemorySubstrate::open_in_memory(0.01).unwrap();
        let agent_id = freeco_types::agent::AgentId::new();
        let mut session = freeco_memory::session::Session {
            id: freeco_types::agent::SessionId::new(),
            agent_id,
            messages: Vec::new(),
            context_window_tokens: 0,
            label: None,
        };
        let manifest = test_manifest();
        let driver: Arc<dyn LlmDriver> = Arc::new(TextToolCallDriver::new());

        // Provide web_search as an available tool so recovery can match it
        let tools = vec![ToolDefinition {
            name: "web_search".into(),
            description: "Search the web".into(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "query": {"type": "string"}
                }
            }),
        }];

        let result = run_agent_loop(
            &manifest,
            "Search for rust async programming",
            &mut session,
            &memory,
            driver,
            &tools,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None, // on_phase
            None, // media_engine
            None, // tts_engine
            None, // docker_config
            None, // hooks
            None, // context_window_tokens
            None, // process_manager
            None, // user_content_blocks
        )
        .await
        .expect("Agent loop should complete");

        // The response should contain the second call's output, NOT the raw function tag
        assert!(
            !result.response.contains("<function="),
            "Response should not contain raw function tags, got: {:?}",
            result.response
        );
        assert!(
            result.iterations >= 2,
            "Should have at least 2 iterations (tool call + final response), got: {}",
            result.iterations
        );
        // Verify the final text response came through
        assert!(
            result.response.contains("search results") || result.response.contains("Rust async"),
            "Expected final response text, got: {:?}",
            result.response
        );
    }

    #[tokio::test]
    async fn test_nested_xml_text_tool_call_recovery_e2e() {
        let memory = freeco_memory::MemorySubstrate::open_in_memory(0.01).unwrap();
        let agent_id = freeco_types::agent::AgentId::new();
        let mut session = freeco_memory::session::Session {
            id: freeco_types::agent::SessionId::new(),
            agent_id,
            messages: Vec::new(),
            context_window_tokens: 0,
            label: None,
        };
        let manifest = test_manifest();
        let driver: Arc<dyn LlmDriver> = Arc::new(NestedXmlTextToolCallDriver::new());

        let tools = vec![ToolDefinition {
            name: "web_search".into(),
            description: "Search the web".into(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "query": {"type": "string"}
                }
            }),
        }];

        let result = run_agent_loop(
            &manifest,
            "Search for rust async programming",
            &mut session,
            &memory,
            driver,
            &tools,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .await
        .expect("Agent loop should recover nested XML tool calls");

        assert!(
            !result.response.contains("<tool_call>"),
            "Response should not contain raw tool_call tags, got: {:?}",
            result.response
        );
        assert!(
            !result.response.contains("<function="),
            "Response should not contain raw function tags, got: {:?}",
            result.response
        );
        assert!(
            result
                .response
                .contains("Recovered nested XML tool call successfully."),
            "Expected final response text, got: {:?}",
            result.response
        );
        assert!(
            result.iterations >= 2,
            "Should have at least 2 iterations (tool call + final response), got: {}",
            result.iterations
        );
    }

    /// Mock driver that returns NO text-based tool calls — just normal text.
    /// Verifies recovery does NOT interfere with normal flow.
    #[tokio::test]
    async fn test_normal_flow_unaffected_by_recovery() {
        let memory = freeco_memory::MemorySubstrate::open_in_memory(0.01).unwrap();
        let agent_id = freeco_types::agent::AgentId::new();
        let mut session = freeco_memory::session::Session {
            id: freeco_types::agent::SessionId::new(),
            agent_id,
            messages: Vec::new(),
            context_window_tokens: 0,
            label: None,
        };
        let manifest = test_manifest();
        let driver: Arc<dyn LlmDriver> = Arc::new(NormalDriver);

        let tools = vec![ToolDefinition {
            name: "web_search".into(),
            description: "Search the web".into(),
            input_schema: serde_json::json!({}),
        }];

        let result = run_agent_loop(
            &manifest,
            "Say hello",
            &mut session,
            &memory,
            driver,
            &tools, // tools available but not used
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None, // user_content_blocks
        )
        .await
        .expect("Normal loop should complete");

        assert_eq!(result.response, "Hello from the agent!");
        assert_eq!(
            result.iterations, 1,
            "Normal response should complete in 1 iteration"
        );
    }

    // --- Streaming path: text-as-tool-call recovery ---

    #[tokio::test]
    async fn test_text_tool_call_recovery_streaming_e2e() {
        let memory = freeco_memory::MemorySubstrate::open_in_memory(0.01).unwrap();
        let agent_id = freeco_types::agent::AgentId::new();
        let mut session = freeco_memory::session::Session {
            id: freeco_types::agent::SessionId::new(),
            agent_id,
            messages: Vec::new(),
            context_window_tokens: 0,
            label: None,
        };
        let manifest = test_manifest();
        let driver: Arc<dyn LlmDriver> = Arc::new(TextToolCallDriver::new());

        let tools = vec![ToolDefinition {
            name: "web_search".into(),
            description: "Search the web".into(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "query": {"type": "string"}
                }
            }),
        }];

        let (tx, mut rx) = mpsc::channel(64);

        let result = run_agent_loop_streaming(
            &manifest,
            "Search for rust async programming",
            &mut session,
            &memory,
            driver,
            &tools,
            None,
            tx,
            None,
            None,
            None,
            None,
            None,
            None,
            None, // on_phase
            None, // media_engine
            None, // tts_engine
            None, // docker_config
            None, // hooks
            None, // context_window_tokens
            None, // process_manager
            None, // user_content_blocks
        )
        .await
        .expect("Streaming loop should complete");

        // Same assertions as non-streaming
        assert!(
            !result.response.contains("<function="),
            "Streaming: response should not contain raw function tags, got: {:?}",
            result.response
        );
        assert!(
            result.iterations >= 2,
            "Streaming: should have at least 2 iterations, got: {}",
            result.iterations
        );

        // Drain the stream channel to verify events were sent
        let mut events = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            events.push(ev);
        }
        assert!(!events.is_empty(), "Should have received stream events");
    }

    #[test]
    fn test_silent_detection_uppercase() {
        assert!(is_silent_token("[SILENT]"));
    }

    #[test]
    fn test_silent_detection_lowercase() {
        assert!(is_silent_token("[silent]"));
    }

    #[test]
    fn test_silent_detection_mixed_case() {
        assert!(is_silent_token("[Silent]"));
    }

    #[test]
    fn test_silent_detection_with_whitespace() {
        assert!(is_silent_token("  [SILENT]  "));
    }

    #[test]
    fn test_silent_detection_no_reply() {
        assert!(is_silent_token("NO_REPLY"));
    }

    #[test]
    fn test_silent_detection_rejects_normal_text() {
        assert!(!is_silent_token("Hello, how can I help?"));
        assert!(!is_silent_token("SILENT"));
        assert!(!is_silent_token(""));
    }
}

#[cfg(test)]
mod gateway_wiring_tests {
    use super::*;
    use freeco_datagateway::{DataGateway, Policy};
    use std::sync::{Arc, Mutex};

    fn gw() -> DataGateway {
        let conn = Arc::new(Mutex::new(rusqlite::Connection::open_in_memory().unwrap()));
        DataGateway::new(conn, Policy::default()).unwrap()
    }

    fn text_request(body: &str) -> CompletionRequest {
        CompletionRequest {
            model: "test".to_string(),
            messages: vec![Message::user(body)],
            tools: Vec::new(),
            max_tokens: 256,
            temperature: 0.0,
            system: None,
            thinking: None,
        }
    }

    /// The wiring, not the gateway: the gateway's own masking is tested in its
    /// crate. What matters here is that a request travelling this path is
    /// actually handed to it, which is exactly what was missing.
    #[test]
    fn a_key_in_a_message_does_not_reach_the_provider() {
        let g = gw();
        let (masked, report) =
            mask_request(&g, text_request("deploy with sk-ant-0123456789abcdefgh")).unwrap();
        assert_eq!(report.masked, 1, "the key should have been masked");
        let MessageContent::Text(sent) = &masked.messages[0].content else {
            panic!("expected text");
        };
        assert!(
            !sent.contains("sk-ant-"),
            "key still in outbound text: {sent}"
        );
    }

    #[test]
    fn ordinary_text_is_untouched() {
        let g = gw();
        let original = "Summarise the attached report.";
        let (masked, report) = mask_request(&g, text_request(original)).unwrap();
        assert_eq!(report.masked, 0);
        let MessageContent::Text(sent) = &masked.messages[0].content else {
            panic!("expected text");
        };
        assert_eq!(sent, original);
    }

    /// A number that passes the card checksum must not stop the request: it
    /// sits in history, so a refusal would refuse every later request too. A
    /// phone number in a tool call did exactly that to the CEO's chat.
    #[test]
    fn a_card_like_number_is_masked_not_refused() {
        let g = gw();
        let (masked, report) = mask_request(&g, text_request("card 4242 4242 4242 4242")).unwrap();
        assert_eq!(report.masked, 1);
        let MessageContent::Text(sent) = &masked.messages[0].content else {
            panic!("expected text");
        };
        assert!(!sent.contains("4242 4242"), "card still present: {sent}");
    }

    fn tool_round(id: &str) -> Vec<Message> {
        vec![
            Message::assistant_with_blocks(vec![ContentBlock::ToolUse {
                id: id.to_string(),
                name: "file_write".to_string(),
                input: serde_json::json!({}),
                provider_metadata: None,
            }]),
            Message::user_with_blocks(vec![ContentBlock::ToolResult {
                tool_use_id: id.to_string(),
                tool_name: "file_write".to_string(),
                content: "ok".to_string(),
                is_error: false,
            }]),
        ]
    }

    /// The case that lost a conversation: one answer with nine tool calls is
    /// eighteen messages, and a 20-message cap then dropped the request that
    /// answer belonged to. Counting turns keeps the request with its steps.
    #[test]
    fn a_tool_heavy_answer_does_not_push_its_request_out_of_view() {
        let mut history = vec![
            Message::user("What can you do?"),
            Message::assistant("Plenty."),
            Message::user("A quick dev setup for a local WhatsApp gateway"),
        ];
        for i in 0..9 {
            history.extend(tool_round(&format!("t{i}")));
        }
        history.push(Message::assistant("Files created in whatsapp-gateway/."));
        history.push(Message::user("build it and test"));

        let mut kept = history;
        let cut = turn_trim_count(&kept, 2);
        kept.drain(..cut);
        let said: Vec<String> = kept
            .iter()
            .filter(|m| is_user_turn(m))
            .map(|m| m.content.text_content())
            .collect();
        assert_eq!(
            said,
            vec![
                "A quick dev setup for a local WhatsApp gateway".to_string(),
                "build it and test".to_string()
            ],
            "the request the tool calls answered must survive the trim"
        );
        // Every tool call kept still has its result.
        let uses = kept
            .iter()
            .filter(|m| matches!(&m.content, MessageContent::Blocks(b) if b.iter().any(|x| matches!(x, ContentBlock::ToolUse { .. }))))
            .count();
        assert_eq!(uses, 9);
    }

    /// After compaction the model gets the summary plus what follows the
    /// compaction point -- never the whole stored history again, and never a
    /// tool result whose call was left behind the cut.
    #[test]
    fn history_starts_at_the_compaction_point_on_a_request() {
        let mut stored = vec![
            Message::user("old request"),
            Message::assistant("old answer"),
        ];
        stored.push(Message::user(
            "A quick dev setup for a local WhatsApp gateway",
        ));
        stored.extend(tool_round("t0"));
        stored.push(Message::assistant("Files created."));
        stored.push(Message::user("build it and test"));

        let mut manifest = AgentManifest::default();
        assert_eq!(history_for_model(&stored, &manifest).len(), stored.len());

        // A cursor inside the WhatsApp request's tool calls moves on to the
        // next request rather than starting on an orphaned tool result.
        manifest
            .metadata
            .insert(HISTORY_FROM_KEY.to_string(), serde_json::json!(4));
        let sent = history_for_model(&stored, &manifest);
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].content.text_content(), "build it and test");

        manifest
            .metadata
            .insert(HISTORY_FROM_KEY.to_string(), serde_json::json!(2));
        let sent = history_for_model(&stored, &manifest);
        assert_eq!(
            sent[0].content.text_content(),
            "A quick dev setup for a local WhatsApp gateway"
        );
        assert_eq!(sent.len(), stored.len() - 2);
    }

    #[test]
    fn a_short_conversation_is_left_alone() {
        let history = vec![Message::user("hi"), Message::assistant("hello")];
        assert_eq!(turn_trim_count(&history, 12), 0);
        assert_eq!(turn_trim_count(&history, 0), 0);
    }
}

#[cfg(test)]
mod connect_retry_tests {
    use super::*;
    use async_trait::async_trait;
    use std::sync::atomic::{AtomicU32, Ordering};

    /// Fails to connect `failures` times, then answers.
    struct FlakyNetwork {
        failures: u32,
        calls: AtomicU32,
    }

    #[async_trait]
    impl LlmDriver for FlakyNetwork {
        async fn complete(
            &self,
            _request: CompletionRequest,
        ) -> Result<CompletionResponse, LlmError> {
            let n = self.calls.fetch_add(1, Ordering::SeqCst);
            if n < self.failures {
                return Err(LlmError::Http(
                    "error sending request for url (https://api.example/v1): dns error".to_string(),
                ));
            }
            Ok(CompletionResponse {
                content: vec![ContentBlock::Text {
                    text: "back online".to_string(),
                    provider_metadata: None,
                }],
                stop_reason: StopReason::EndTurn,
                tool_calls: vec![],
                usage: TokenUsage {
                    input_tokens: 1,
                    output_tokens: 1,
                },
            })
        }
    }

    fn request() -> CompletionRequest {
        CompletionRequest {
            model: "test".to_string(),
            messages: vec![Message::user("hi")],
            tools: Vec::new(),
            max_tokens: 16,
            temperature: 0.0,
            system: None,
            thinking: None,
        }
    }

    #[test]
    fn connect_failures_are_told_apart_from_other_errors() {
        assert!(is_connect_failure(
            "error sending request for url (https://api.groq.com)"
        ));
        assert!(is_connect_failure("DNS error: failed to lookup address"));
        assert!(!is_connect_failure("HTTP 401: invalid api key"));
    }

    #[tokio::test]
    async fn a_connect_failure_is_retried_once_on_the_same_model() {
        let driver = FlakyNetwork {
            failures: 1,
            calls: AtomicU32::new(0),
        };
        let mut served_by = None;
        let response = call_with_retry(&driver, request(), None, None, &[], &mut served_by, None)
            .await
            .expect("the retry answers");
        assert_eq!(driver.calls.load(Ordering::SeqCst), 2);
        assert!(
            served_by.is_none(),
            "the same model answered, not a fallback"
        );
        assert!(
            matches!(&response.content[0], ContentBlock::Text { text, .. } if text == "back online")
        );
    }

    #[tokio::test]
    async fn a_lasting_outage_is_retried_only_once() {
        let driver = FlakyNetwork {
            failures: u32::MAX,
            calls: AtomicU32::new(0),
        };
        let mut served_by = None;
        let result =
            call_with_retry(&driver, request(), None, None, &[], &mut served_by, None).await;
        assert!(result.is_err());
        assert_eq!(driver.calls.load(Ordering::SeqCst), 2);
    }

    /// A fallback driver is created inside the loop, not by the kernel, so it
    /// must obey the emergency stop too: with the stop engaged the chain ends
    /// with `Halted` and no backup model is called.
    #[tokio::test]
    async fn fallback_models_obey_the_emergency_stop() {
        let driver = FlakyNetwork {
            failures: u32::MAX,
            calls: AtomicU32::new(0),
        };
        let latch = Arc::new(crate::estop::EmergencyStop::in_memory());
        latch.engage("test", "stop").unwrap();
        let fallbacks = vec![FallbackModel {
            provider: "ollama".to_string(),
            model: "backup".to_string(),
            api_key_env: None,
            base_url: Some("http://127.0.0.1:9".to_string()),
        }];
        let mut served_by = None;
        let result = call_with_retry(
            &driver,
            request(),
            None,
            None,
            &fallbacks,
            &mut served_by,
            Some(&latch),
        )
        .await;
        assert!(matches!(result, Err(FreecoError::Halted)), "{result:?}");
        assert!(served_by.is_none(), "no backup model answered");
    }

    #[test]
    fn with_latch_wraps_only_when_there_is_a_latch() {
        struct Never;
        #[async_trait::async_trait]
        impl LlmDriver for Never {
            async fn complete(
                &self,
                _r: CompletionRequest,
            ) -> Result<CompletionResponse, LlmError> {
                Err(LlmError::Http("unused".to_string()))
            }
        }
        let inner: Arc<dyn LlmDriver> = Arc::new(Never);
        let same = with_latch(Arc::clone(&inner), None);
        assert!(Arc::ptr_eq(&inner, &same));
        let latch = Arc::new(crate::estop::EmergencyStop::in_memory());
        let wrapped = with_latch(Arc::clone(&inner), Some(&latch));
        assert!(!Arc::ptr_eq(&inner, &wrapped));
    }

    /// A reply that echoes a secret (one the gateway just restored, or one the
    /// model saw in a file) is stored and sent with the secret replaced.
    #[test]
    fn reply_text_is_redacted_but_tool_arguments_are_not() {
        let known = vec![(
            "CRM_API_KEY".to_string(),
            "crm-7f3k9QzLmP2wXa8B".to_string(),
        )];
        let mut response = CompletionResponse {
            content: vec![
                ContentBlock::Text {
                    text: "Your key is crm-7f3k9QzLmP2wXa8B and gsk_7Hd82kLmN3pQ9rStUv4wXyZ1"
                        .into(),
                    provider_metadata: None,
                },
                ContentBlock::ToolUse {
                    id: "t1".into(),
                    name: "crm_api".into(),
                    input: serde_json::json!({"key": "crm-7f3k9QzLmP2wXa8B"}),
                    provider_metadata: None,
                },
            ],
            stop_reason: StopReason::EndTurn,
            tool_calls: Vec::new(),
            usage: TokenUsage {
                input_tokens: 0,
                output_tokens: 0,
            },
        };
        redact_response_text(&mut response, &known);
        assert_eq!(
            response.text(),
            "Your key is [REDACTED:CRM_API_KEY] and [REDACTED:groq_key]"
        );
        let ContentBlock::ToolUse { input, .. } = &response.content[1] else {
            panic!("expected tool use");
        };
        assert_eq!(input["key"], "crm-7f3k9QzLmP2wXa8B");
    }
}
