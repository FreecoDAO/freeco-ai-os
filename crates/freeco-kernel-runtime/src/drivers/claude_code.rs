//! Claude Code CLI backend driver.
//!
//! Spawns the `claude` CLI (Claude Code) as a subprocess in print mode (`-p`),
//! which is non-interactive and handles its own authentication.
//! This allows users with Claude Code installed to use it as an LLM provider
//! without needing a separate API key.
//!
//! Tracks active subprocess PIDs and enforces message timeouts to prevent
//! hung CLI processes from blocking agents indefinitely.

use crate::llm_driver::{CompletionRequest, CompletionResponse, LlmDriver, LlmError, StreamEvent};
use async_trait::async_trait;
use dashmap::DashMap;
use freeco_types::message::{ContentBlock, MessageContent, Role, StopReason, TokenUsage};
use serde::Deserialize;
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncReadExt};
use tracing::{debug, info, warn};

/// Environment variable names (and suffixes) to strip from the subprocess
/// to prevent leaking API keys from other providers. We keep the full env
/// intact (so Node.js, NVM, SSL, proxies, etc. all work) and only remove
/// secrets that belong to other LLM providers.
const SENSITIVE_ENV_EXACT: &[&str] = &[
    "OPENAI_API_KEY",
    "ANTHROPIC_API_KEY",
    "GEMINI_API_KEY",
    "GOOGLE_API_KEY",
    "GROQ_API_KEY",
    "DEEPSEEK_API_KEY",
    "MISTRAL_API_KEY",
    "TOGETHER_API_KEY",
    "FIREWORKS_API_KEY",
    "OPENROUTER_API_KEY",
    "PERPLEXITY_API_KEY",
    "COHERE_API_KEY",
    "AI21_API_KEY",
    "CEREBRAS_API_KEY",
    "SAMBANOVA_API_KEY",
    "HUGGINGFACE_API_KEY",
    "XAI_API_KEY",
    "REPLICATE_API_TOKEN",
    "BRAVE_API_KEY",
    "TAVILY_API_KEY",
    "ELEVENLABS_API_KEY",
];

/// Suffixes that indicate a secret — remove any env var ending with these
/// unless it starts with `CLAUDE_`.
const SENSITIVE_SUFFIXES: &[&str] = &["_SECRET", "_TOKEN", "_PASSWORD"];

/// Default subprocess timeout in seconds (5 minutes).
const DEFAULT_MESSAGE_TIMEOUT_SECS: u64 = 300;

/// LLM driver that delegates to the Claude Code CLI.
pub struct ClaudeCodeDriver {
    cli_path: String,
    skip_permissions: bool,
    /// Active subprocess PIDs keyed by a caller-provided label (e.g. agent name).
    /// Allows external code to check if a subprocess is running and kill it.
    active_pids: Arc<DashMap<String, u32>>,
    /// Message timeout in seconds. CLI subprocesses that exceed this are killed.
    message_timeout_secs: u64,
    /// Run the CLI inside a container instead of on the host:
    /// `(runtime binary, container name)`, from a CLI path such as
    /// `podman:freeco-claude`. The container has the CLI installed and the
    /// owner's token is passed per call, never stored in it.
    container: Option<(String, String)>,
}

/// Containers this process ran the CLI in (`(runtime, name)`), so the
/// emergency stop can kill the CLI inside them. Killing the `podman exec`
/// client does not end the process it started in the container.
static USED_CONTAINERS: std::sync::Mutex<Vec<(String, String)>> = std::sync::Mutex::new(Vec::new());

fn remember_container(runtime: &str, name: &str) {
    let mut used = USED_CONTAINERS.lock().unwrap_or_else(|e| e.into_inner());
    if !used.iter().any(|(r, n)| r == runtime && n == name) {
        used.push((runtime.to_string(), name.to_string()));
    }
}

/// The containers the driver has run the CLI in.
fn used_containers() -> Vec<(String, String)> {
    USED_CONTAINERS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

/// Kills the driver's CLI calls inside the container and nothing else:
/// every process whose command line is a print-mode call (`-p
/// --output-format`, which only the driver uses), or that renamed itself to
/// plain `claude`. PID 1 and the script's own shell are skipped. The pattern
/// is split by quotes so the script's own command line never matches it.
/// Needs only `sh` and `/proc`, not `pkill`.
const KILL_CLI_IN_CONTAINER: &str = r#"for p in /proc/[0-9]*; do pid=${p#/proc/}; [ "$pid" = 1 ] && continue; [ "$pid" = $$ ] && continue; cmd=$(tr '\0' ' ' < "$p/cmdline" 2>/dev/null); case "$cmd" in *"-p --output-"format*|"claude"|"claude ") kill -9 "$pid" 2>/dev/null;; esac; done; exit 0"#;

/// Emergency stop: kill every Claude Code CLI call the driver started inside
/// a container (`podman:<name>` / `docker:<name>`). Only containers the
/// driver itself exec'd into are touched, never the daemon's own container
/// or an unrelated one. Each step is bounded. Returns how many containers
/// were reached.
pub async fn kill_container_calls() -> usize {
    let mut reached = 0;
    for (runtime, name) in used_containers() {
        let ran = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            crate::quiet_command::quiet_async(&runtime)
                .args(["exec", name.as_str(), "sh", "-c", KILL_CLI_IN_CONTAINER])
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status(),
        )
        .await;
        match ran {
            Ok(Ok(status)) if status.success() => {
                warn!(container = %name, "Emergency stop: Claude Code calls in the container killed");
                reached += 1;
            }
            _ => {
                warn!(container = %name, "Emergency stop: could not reach the Claude Code container")
            }
        }
    }
    reached
}

/// Node options for the CLI in its container: connect over IPv4 first and
/// do not race IPv6. See `build_command`.
const NODE_NET_OPTIONS: &str =
    "NODE_OPTIONS=--no-network-family-autoselection --dns-result-order=ipv4first";

/// Claude Code's own tools, switched off for every call.
///
/// FreEco runs the tools: the agent's sandbox, the CRM, the task board, each
/// with its capability checks and approvals. The CLI's built-ins would act on
/// whatever machine the CLI runs on, outside all of that.
const BUILTIN_TOOLS: &str = "Bash,BashOutput,KillShell,Edit,MultiEdit,Write,Read,Glob,Grep,LS,\
NotebookEdit,NotebookRead,WebFetch,WebSearch,Task,TodoWrite,ExitPlanMode,SlashCommand";

/// The CLI's own system prompt is replaced with this; the agent's real
/// instructions travel in the input, where they have no length limit.
const DRIVER_SYSTEM_PROMPT: &str = "You are the reasoning engine of an agent in FreEco.ai. \
The input holds three sections: <system> (the agent's instructions - follow them as your \
system prompt), <tools> (the tools you may call, if any) and <conversation>. Reply as the \
Assistant to the last message of the conversation.";

impl ClaudeCodeDriver {
    /// Create a new Claude Code driver.
    ///
    /// `cli_path` overrides the CLI binary path; defaults to `"claude"` on PATH.
    /// `skip_permissions` adds `--dangerously-skip-permissions` to the spawned
    /// command so that the CLI runs non-interactively (required for daemon mode).
    pub fn new(cli_path: Option<String>, skip_permissions: bool) -> Self {
        if skip_permissions {
            warn!(
                "Claude Code driver: --dangerously-skip-permissions enabled. \
                 The CLI will not prompt for tool approvals. \
                 Freeco's own capability/RBAC system enforces access control."
            );
        }

        let cli_path = cli_path
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "claude".to_string());
        let container = Self::parse_container(&cli_path);
        Self {
            cli_path,
            skip_permissions,
            active_pids: Arc::new(DashMap::new()),
            message_timeout_secs: DEFAULT_MESSAGE_TIMEOUT_SECS,
            container,
        }
    }

    /// What to do when the CLI could not be started.
    ///
    /// Never "install it on this machine": the CLI belongs in FreEco's
    /// `freeco-claude` container, and the old advice to `npm install -g` it
    /// on the host is exactly what owners have asked agents never to do.
    fn spawn_error(&self, e: std::io::Error) -> LlmError {
        LlmError::Http(match &self.container {
            Some((runtime, name)) => format!(
                "Claude Code could not start in its container '{name}' ({e}). \
                 Check that {runtime} is running and the container is up \
                 ({runtime} start {name})."
            ),
            None => format!(
                "Claude Code is not set up ({e}). FreEco runs it in its \
                 freeco-claude container: add claude-code = \"podman:freeco-claude\" \
                 under [provider_urls] in config.toml and restart FreEco. \
                 Do not install it on this computer."
            ),
        })
    }

    /// `podman:<name>` or `docker:<name>` — run the CLI in that container.
    fn parse_container(cli_path: &str) -> Option<(String, String)> {
        let (runtime, name) = cli_path.split_once(':')?;
        let runtime = runtime.trim();
        let name = name.trim();
        let valid_name = !name.is_empty()
            && name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.');
        if (runtime == "podman" || runtime == "docker") && valid_name {
            Some((runtime.to_string(), name.to_string()))
        } else {
            None
        }
    }

    /// The command for one call, and the text to write to its stdin.
    ///
    /// The conversation goes through stdin, not `-p <prompt>`: a Windows
    /// command line is capped near 32,000 characters, so passing the history
    /// as an argument failed on any real conversation.
    fn build_command(
        &self,
        request: &CompletionRequest,
        streaming: bool,
    ) -> (tokio::process::Command, String) {
        let mut cmd = match &self.container {
            Some((runtime, name)) => {
                remember_container(runtime, name);
                let mut c = tokio::process::Command::new(runtime);
                // `-e NAME` without a value copies it from this process, so
                // the token reaches the CLI without being written into the
                // container's configuration.
                c.args([
                    "exec",
                    "-i",
                    "-e",
                    "CLAUDE_CODE_OAUTH_TOKEN",
                    // IPv4 first, without Node's 250 ms switch to IPv6. Over
                    // a VPN the IPv4 connection takes longer than that, Node
                    // moved on to IPv6, which the container cannot route,
                    // and every call failed: "api.anthropic.com timed out".
                    "-e",
                    NODE_NET_OPTIONS,
                    name,
                    "claude",
                ]);
                c
            }
            None => tokio::process::Command::new(&self.cli_path),
        };
        // A dropped call kills the CLI: the emergency stop cancels a call by
        // dropping it, and the child must not keep talking to the model.
        cmd.kill_on_drop(true);
        cmd.arg("-p").arg("--output-format");
        if streaming {
            // Partial messages: the reply arrives token by token as
            // `stream_event` lines instead of one whole message at the end.
            cmd.arg("stream-json")
                .arg("--verbose")
                .arg("--include-partial-messages");
        } else {
            cmd.arg("json");
        }
        cmd.arg("--system-prompt").arg(DRIVER_SYSTEM_PROMPT);
        cmd.arg("--disallowedTools").arg(BUILTIN_TOOLS);
        if self.skip_permissions {
            cmd.arg("--dangerously-skip-permissions");
        }
        if let Some(model) = Self::model_flag(&request.model) {
            cmd.arg("--model").arg(model);
        }
        if let Some(effort) = Self::effort_flag(&request.model) {
            cmd.arg("--effort").arg(effort);
        }
        Self::apply_env_filter(&mut cmd);
        if self.container.is_none() {
            // Inject HOME so the CLI can find its credentials (~/.claude/)
            // when Freeco runs as a service without a login shell.
            if let Some(home) = home_dir() {
                cmd.env("HOME", &home);
            }
        }
        cmd.stdin(std::process::Stdio::piped());
        cmd.stdout(std::process::Stdio::piped());
        cmd.stderr(std::process::Stdio::piped());
        (cmd, Self::build_input(request))
    }

    /// Write the input and close stdin, so the CLI sees end of input.
    ///
    /// On its own task: a large input written while the child is also
    /// writing could otherwise fill both pipes and stall.
    fn feed_stdin(child: &mut tokio::process::Child, input: String) {
        if let Some(mut stdin) = child.stdin.take() {
            tokio::spawn(async move {
                use tokio::io::AsyncWriteExt;
                let _ = stdin.write_all(input.as_bytes()).await;
                let _ = stdin.shutdown().await;
            });
        }
    }

    /// The whole input for one call: instructions, tools, conversation.
    fn build_input(request: &CompletionRequest) -> String {
        let mut out = String::new();
        if let Some(sys) = request.system.as_deref().filter(|s| !s.trim().is_empty()) {
            out.push_str("<system>\n");
            out.push_str(sys);
            out.push_str("\n</system>\n\n");
        }
        if !request.tools.is_empty() {
            out.push_str("<tools>\n");
            out.push_str(
                "You can call the tools below. To call one, write exactly\n\
                 <function=TOOL_NAME>{\"parameter\": \"value\"}</function>\n\
                 with the input as JSON matching the tool's schema. You may call several in one \
                 reply. After your calls, stop: the results arrive in the next message, and only \
                 then continue. These are your only tools. Never say you ran a tool you did not \
                 call, and never invent a result.\n\n",
            );
            for tool in &request.tools {
                out.push_str(&format!(
                    "- {}: {}\n  input schema: {}\n",
                    tool.name, tool.description, tool.input_schema
                ));
            }
            out.push_str("</tools>\n\n");
        }
        out.push_str("<conversation>\n");
        out.push_str(&Self::build_prompt(request));
        out.push_str("\n</conversation>\n");
        out
    }

    /// Turn `<function=…>` calls in a reply into real tool calls.
    ///
    /// Uses the same parser the agent loop falls back on, so the format the
    /// tools section teaches is the one that is read back.
    fn extract_tool_calls(
        text: String,
        request: &CompletionRequest,
    ) -> (
        Vec<ContentBlock>,
        Vec<freeco_types::tool::ToolCall>,
        StopReason,
    ) {
        let calls = if request.tools.is_empty() {
            Vec::new()
        } else {
            crate::agent_loop::recover_text_tool_calls(&text, &request.tools)
        };
        if calls.is_empty() {
            return (
                vec![ContentBlock::Text {
                    text,
                    provider_metadata: None,
                }],
                Vec::new(),
                StopReason::EndTurn,
            );
        }
        let mut blocks = Vec::new();
        let preamble = text
            .find("<function=")
            .map(|i| text[..i].trim())
            .unwrap_or("");
        if !preamble.is_empty() {
            blocks.push(ContentBlock::Text {
                text: preamble.to_string(),
                provider_metadata: None,
            });
        }
        for call in &calls {
            blocks.push(ContentBlock::ToolUse {
                id: call.id.clone(),
                name: call.name.clone(),
                input: call.input.clone(),
                provider_metadata: None,
            });
        }
        (blocks, calls, StopReason::ToolUse)
    }

    /// Create a new Claude Code driver with a custom timeout.
    pub fn with_timeout(
        cli_path: Option<String>,
        skip_permissions: bool,
        timeout_secs: u64,
    ) -> Self {
        let mut driver = Self::new(cli_path, skip_permissions);
        driver.message_timeout_secs = timeout_secs;
        driver
    }

    /// Get a snapshot of active subprocess PIDs.
    /// Returns a vec of (label, pid) pairs.
    pub fn active_pids(&self) -> Vec<(String, u32)> {
        self.active_pids
            .iter()
            .map(|entry| (entry.key().clone(), *entry.value()))
            .collect()
    }

    /// Get the shared PID map for external monitoring.
    pub fn pid_map(&self) -> Arc<DashMap<String, u32>> {
        Arc::clone(&self.active_pids)
    }

    /// Detect if the Claude Code CLI is available on PATH.
    pub fn detect() -> Option<String> {
        let output = std::process::Command::new("claude")
            .arg("--version")
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .output()
            .ok()?;

        if output.status.success() {
            Some(String::from_utf8_lossy(&output.stdout).trim().to_string())
        } else {
            None
        }
    }

    /// Build a text prompt from the completion request messages.
    ///
    /// The Claude Code CLI is text-only (`-p <prompt>`), so non-text content
    /// blocks (images, etc.) cannot be sent natively. Rather than dropping
    /// them silently — which causes the model to hallucinate about content
    /// it can't see — we render each non-text block as a synthetic
    /// `[attachment: ...]` marker. The model still can't *view* the
    /// attachment, but it knows the attachment exists and can acknowledge
    /// it coherently instead of confabulating.
    fn build_prompt(request: &CompletionRequest) -> String {
        let mut parts = Vec::new();

        for msg in &request.messages {
            let role_label = match msg.role {
                Role::User => "User",
                Role::Assistant => "Assistant",
                Role::System => "System",
            };
            let rendered = Self::render_content(&msg.content);
            if !rendered.is_empty() {
                parts.push(format!("[{role_label}]\n{rendered}"));
            }
        }

        parts.join("\n\n")
    }

    /// Render message content for the text-only CLI prompt.
    ///
    /// Text blocks pass through verbatim. Image blocks are rendered as
    /// `[attachment: <media_type> image, ~N KB — not viewable on this
    /// provider]` so the model receives a positive signal that an
    /// attachment arrived. Tool calls and results are rendered as text;
    /// thinking is omitted.
    fn render_content(content: &MessageContent) -> String {
        match content {
            MessageContent::Text(s) => s.clone(),
            MessageContent::Blocks(blocks) => blocks
                .iter()
                .filter_map(|b| match b {
                    ContentBlock::Text { text, .. } => {
                        if text.is_empty() {
                            None
                        } else {
                            Some(text.clone())
                        }
                    }
                    ContentBlock::Image { media_type, data } => {
                        // base64 → ~3/4 the length in decoded bytes.
                        let approx_kb = (data.len().saturating_mul(3) / 4) / 1024;
                        Some(format!(
                            "[attachment: {media_type} image, ~{approx_kb} KB — not viewable on this provider]"
                        ))
                    }
                    // Earlier tool calls and their results, in the form the
                    // tools section teaches. Dropping them left the model
                    // blind to every result and calling the same tool again.
                    ContentBlock::ToolUse { name, input, .. } => {
                        Some(format!("<function={name}>{input}</function>"))
                    }
                    ContentBlock::ToolResult {
                        tool_name,
                        content,
                        is_error,
                        ..
                    } => {
                        let label = if tool_name.is_empty() {
                            "tool"
                        } else {
                            tool_name.as_str()
                        };
                        let status = if *is_error { " (error)" } else { "" };
                        Some(format!("[Result of {label}{status}]\n{content}"))
                    }
                    ContentBlock::Thinking { .. }
                    | ContentBlock::RedactedThinking { .. }
                    | ContentBlock::Unknown => None,
                })
                .collect::<Vec<_>>()
                .join("\n"),
        }
    }

    /// Map a model ID like "claude-code/opus" to CLI --model flag value.
    /// The effort in an id such as `claude-code/claude-opus-5-5@high`, when
    /// it is one the CLI accepts (low, medium, high, xhigh, max).
    fn effort_flag(model: &str) -> Option<&'static str> {
        let effort = model.rsplit_once('@')?.1;
        ["low", "medium", "high", "xhigh", "max"]
            .into_iter()
            .find(|e| *e == effort)
    }

    fn model_flag(model: &str) -> Option<String> {
        let stripped = model.strip_prefix("claude-code/").unwrap_or(model);
        // The effort travels as its own flag.
        let stripped = stripped.split_once('@').map(|(m, _)| m).unwrap_or(stripped);
        match stripped {
            "opus" => Some("opus".to_string()),
            "sonnet" => Some("sonnet".to_string()),
            "haiku" => Some("haiku".to_string()),
            _ => Some(stripped.to_string()),
        }
    }

    /// Apply security env filtering to a command.
    ///
    /// Instead of `env_clear()` (which breaks Node.js, NVM, SSL, proxies),
    /// we keep the full environment and only remove known sensitive API keys
    /// from other LLM providers.
    fn apply_env_filter(cmd: &mut tokio::process::Command) {
        for key in SENSITIVE_ENV_EXACT {
            cmd.env_remove(key);
        }
        // Remove any env var with a sensitive suffix, unless it's CLAUDE_*
        for (key, _) in std::env::vars() {
            if key.starts_with("CLAUDE_") {
                continue;
            }
            let upper = key.to_uppercase();
            for suffix in SENSITIVE_SUFFIXES {
                if upper.ends_with(suffix) {
                    cmd.env_remove(&key);
                    break;
                }
            }
        }
    }
}

/// JSON output from `claude -p --output-format json`.
///
/// The CLI may return the response text in different fields depending on
/// version: `result`, `content`, or `text`. We try all three.
/// All fields use `#[serde(default)]` so deserialization never fails on
/// missing keys — older and newer CLI versions differ in which fields are emitted.
#[derive(Debug, Deserialize)]
struct ClaudeJsonOutput {
    // Fix: `result` now has #[serde(default)] so deserialization succeeds
    // even when the CLI emits the response in `content` or `text` instead.
    #[serde(default)]
    result: Option<String>,
    #[serde(default)]
    content: Option<String>,
    #[serde(default)]
    text: Option<String>,
    #[serde(default)]
    usage: Option<ClaudeUsage>,
    #[serde(default)]
    #[allow(dead_code)]
    cost_usd: Option<f64>,
}

/// Usage stats from Claude CLI JSON output.
#[derive(Debug, Deserialize, Default)]
struct ClaudeUsage {
    #[serde(default)]
    input_tokens: u64,
    #[serde(default)]
    output_tokens: u64,
    #[serde(default)]
    cache_read_input_tokens: u64,
    #[serde(default)]
    cache_creation_input_tokens: u64,
}

impl ClaudeUsage {
    /// The whole prompt counts as input, cached or not.
    ///
    /// The CLI reports only the uncached remainder as `input_tokens` (often
    /// 2), so usage, cost and context pressure read a 60k-token prompt as
    /// nearly empty.
    fn token_usage(&self) -> TokenUsage {
        TokenUsage {
            input_tokens: self.input_tokens
                + self.cache_read_input_tokens
                + self.cache_creation_input_tokens,
            output_tokens: self.output_tokens,
        }
    }
}

/// A single content block inside an `assistant` stream-json event.
/// The CLI emits `{"type":"text","text":"..."}` blocks inside `message.content`.
#[derive(Debug, Deserialize, Default)]
struct ClaudeMessageBlock {
    #[serde(default, rename = "type")]
    block_type: String,
    #[serde(default)]
    text: String,
}

/// Nested `message` object carried by `type=assistant` stream-json events.
#[derive(Debug, Deserialize, Default)]
struct ClaudeAssistantMessage {
    #[serde(default)]
    content: Vec<ClaudeMessageBlock>,
}

/// Stream JSON event from `claude -p --output-format stream-json --verbose`.
///
/// Newer CLI versions (≥2.x) carry the response text inside the nested
/// `message.content[].text` of `type=assistant` events rather than a
/// flat `content` string.  Both layouts are handled here so that real-time
/// token streaming works across CLI versions.
#[derive(Debug, Deserialize)]
struct ClaudeStreamEvent {
    #[serde(default)]
    r#type: String,
    /// Flat content string — used by older CLI versions and some event types.
    #[serde(default)]
    content: Option<String>,
    /// Final result text carried by `type=result` events.
    #[serde(default)]
    result: Option<String>,
    /// Nested assistant message — used by newer CLI `type=assistant` events.
    #[serde(default)]
    message: Option<ClaudeAssistantMessage>,
    #[serde(default)]
    usage: Option<ClaudeUsage>,
    /// Set on a `result` event that reports a failure ("Not logged in").
    #[serde(default)]
    is_error: bool,
    /// The API event wrapped by a `stream_event` line (partial messages).
    #[serde(default)]
    event: Option<serde_json::Value>,
}

/// Turns the CLI's stream-json lines into stream events, in order.
///
/// Kept apart from the process handling so the order of what reaches the
/// chat can be tested without a CLI.
struct StreamParser {
    full_text: String,
    error_result: Option<String>,
    usage: TokenUsage,
    /// Text arrived as partial deltas since the last whole `assistant`
    /// message, which then repeats it and must not be sent again.
    partial_text: bool,
    /// Where the search for the next `<function=` call starts.
    scan_from: usize,
    /// Tool calls announced so far.
    tools_announced: usize,
    /// Tools the agent holds; a call to anything else is not announced.
    tool_names: Vec<String>,
}

const FUNCTION_TAG: &str = "<function=";

impl StreamParser {
    fn new(request: &CompletionRequest) -> Self {
        Self {
            full_text: String::new(),
            error_result: None,
            usage: TokenUsage::default(),
            partial_text: false,
            scan_from: 0,
            tools_announced: 0,
            tool_names: request.tools.iter().map(|t| t.name.clone()).collect(),
        }
    }

    /// The events one line of CLI output produces.
    fn feed(&mut self, line: &str) -> Vec<StreamEvent> {
        let mut out = Vec::new();
        let event = match serde_json::from_str::<ClaudeStreamEvent>(line) {
            Ok(event) => event,
            Err(e) => {
                // Not valid JSON — treat as raw text
                warn!(line = %line, error = %e, "Non-JSON line from Claude CLI");
                self.push_text(line.to_string(), &mut out);
                return out;
            }
        };
        match event.r#type.as_str() {
            "stream_event" => {
                let Some(inner) = event.event.as_ref() else {
                    return out;
                };
                if inner.get("type").and_then(|t| t.as_str()) != Some("content_block_delta") {
                    return out;
                }
                let delta = inner.get("delta");
                let field = |name: &str| {
                    delta
                        .and_then(|d| d.get(name))
                        .and_then(|v| v.as_str())
                        .unwrap_or_default()
                        .to_string()
                };
                match delta.and_then(|d| d.get("type")).and_then(|t| t.as_str()) {
                    Some("text_delta") => {
                        let text = field("text");
                        if !text.is_empty() {
                            self.partial_text = true;
                            self.push_text(text, &mut out);
                        }
                    }
                    Some("thinking_delta") => {
                        let text = field("thinking");
                        if !text.is_empty() {
                            out.push(StreamEvent::ThinkingDelta { text });
                        }
                    }
                    _ => {}
                }
            }
            "content" | "text" | "assistant" | "content_block_delta" => {
                // Older CLI: flat `content` string.
                // CLI ≥2.x (type=assistant): text is nested in
                // `message.content[].text`; the flat `content`
                // field is absent or null.
                if event.r#type == "assistant" && std::mem::take(&mut self.partial_text) {
                    // Already sent delta by delta.
                    return out;
                }
                let chunk = event.content.clone().unwrap_or_default();
                let nested: String = event
                    .message
                    .as_ref()
                    .map(|msg| {
                        msg.content
                            .iter()
                            .filter(|b| b.block_type == "text")
                            .map(|b| b.text.as_str())
                            .collect::<Vec<_>>()
                            .join("")
                    })
                    .unwrap_or_default();
                let text_chunk = if !chunk.is_empty() { chunk } else { nested };
                if !text_chunk.is_empty() {
                    self.push_text(text_chunk, &mut out);
                }
            }
            "result" | "done" | "complete" => {
                // A failure ("Not logged in") is the error,
                // not the reply: keep it out of the chat text.
                if event.is_error {
                    self.error_result = event.result.clone();
                    return out;
                }
                if let Some(ref result) = event.result {
                    if self.full_text.is_empty() && !result.is_empty() {
                        self.push_text(result.clone(), &mut out);
                    }
                }
                if let Some(usage) = event.usage {
                    self.usage = usage.token_usage();
                }
            }
            _ => {
                // Unknown event type — try content field as fallback
                if let Some(content) = event.content {
                    self.push_text(content, &mut out);
                }
            }
        }
        out
    }

    /// Add reply text, then announce any tool call it completes.
    fn push_text(&mut self, text: String, out: &mut Vec<StreamEvent>) {
        self.full_text.push_str(&text);
        out.push(StreamEvent::TextDelta { text });
        self.announce_tools(out);
    }

    /// `<function=NAME>` written so far becomes a tool start, so the chat
    /// shows "Using NAME..." while the call is still being written instead
    /// of after the whole reply.
    fn announce_tools(&mut self, out: &mut Vec<StreamEvent>) {
        loop {
            let rest = &self.full_text[self.scan_from..];
            let Some(at) = rest.find(FUNCTION_TAG) else {
                // Keep a tag cut off by the end of this delta in reach of
                // the next search.
                let mut from = self.full_text.len().saturating_sub(FUNCTION_TAG.len());
                while !self.full_text.is_char_boundary(from) {
                    from -= 1;
                }
                self.scan_from = self.scan_from.max(from);
                return;
            };
            let name_start = self.scan_from + at + FUNCTION_TAG.len();
            let Some(len) = self.full_text[name_start..].find('>') else {
                // The name is not finished yet.
                self.scan_from += at;
                return;
            };
            let name = self.full_text[name_start..name_start + len]
                .trim()
                .to_string();
            self.scan_from = name_start + len + 1;
            if self.tool_names.contains(&name) {
                self.tools_announced += 1;
                out.push(StreamEvent::ToolUseStart {
                    id: format!("cc-tool-{}", self.tools_announced),
                    name,
                });
            }
        }
    }
}

/// The message for a failed CLI run, from whatever the CLI said.
///
/// The CLI reports most failures, "Not logged in" among them, as a JSON
/// result on stdout with nothing on stderr, so the user saw only "exited with
/// code 1: no stderr". The sign-in advice names the container command, not a
/// host install.
fn failure_message(code: i32, detail: &str) -> String {
    let lower = detail.to_lowercase();
    if lower.contains("not logged in")
        || lower.contains("not authenticated")
        || lower.contains("/login")
        || lower.contains("credentials")
        || lower.contains("invalid api key")
    {
        format!(
            "Claude Code is not signed in ({detail}). In a terminal run: \
             podman exec -it freeco-claude claude setup-token -- then paste the \
             token into the FreEco chat; it is stored as CLAUDE_CODE_OAUTH_TOKEN."
        )
    } else if detail.is_empty() {
        format!("Claude Code exited with code {code} without saying why.")
    } else {
        format!("Claude Code exited with code {code}: {detail}")
    }
}

/// The `result` text of a JSON reply, when the CLI put its error there.
fn result_text(stdout: &str) -> Option<String> {
    stdout.lines().rev().find_map(|line| {
        let v: serde_json::Value = serde_json::from_str(line.trim()).ok()?;
        v.get("result")?.as_str().map(str::to_string)
    })
}

#[async_trait]
impl LlmDriver for ClaudeCodeDriver {
    async fn complete(&self, request: CompletionRequest) -> Result<CompletionResponse, LlmError> {
        let (mut cmd, input) = self.build_command(&request, false);

        debug!(cli = %self.cli_path, skip_permissions = self.skip_permissions, "Spawning Claude Code CLI");

        // Spawn child process instead of cmd.output() so we can track PID and timeout
        let mut child = cmd.spawn().map_err(|e| self.spawn_error(e))?;

        Self::feed_stdin(&mut child, input);

        // Track the PID using the model name as label (best identifier available)
        let pid_label = request.model.clone();
        if let Some(pid) = child.id() {
            self.active_pids.insert(pid_label.clone(), pid);
            debug!(pid = pid, model = %pid_label, "Claude Code CLI subprocess started");
        }

        // Drain stdout and stderr concurrently while waiting for the process.
        // Sequential drain (wait → read) deadlocks when the subprocess writes
        // more than the OS pipe buffer (~64 KB): the child blocks on write,
        // child.wait() never returns, the timeout fires, and output is lost.
        let child_stdout = child.stdout.take();
        let child_stderr = child.stderr.take();

        let stdout_task = tokio::spawn(async move {
            let mut buf = Vec::new();
            if let Some(mut out) = child_stdout {
                let _ = out.read_to_end(&mut buf).await;
            }
            buf
        });
        let stderr_task = tokio::spawn(async move {
            let mut buf = Vec::new();
            if let Some(mut err) = child_stderr {
                let _ = err.read_to_end(&mut buf).await;
            }
            buf
        });

        // Wait with timeout
        let timeout_duration = std::time::Duration::from_secs(self.message_timeout_secs);
        let wait_result = tokio::time::timeout(timeout_duration, child.wait()).await;

        // Collect pipe output — tasks complete once the process closes its end
        let stdout_bytes = stdout_task.await.unwrap_or_default();
        let stderr_bytes = stderr_task.await.unwrap_or_default();

        // Clear PID tracking regardless of outcome
        self.active_pids.remove(&pid_label);

        let status = match wait_result {
            Ok(Ok(status)) => status,
            Ok(Err(e)) => {
                warn!(error = %e, model = %pid_label, "Claude Code CLI subprocess failed");
                return Err(LlmError::Http(format!(
                    "Claude Code CLI subprocess failed: {e}"
                )));
            }
            Err(_elapsed) => {
                // Timeout — kill the process
                warn!(
                    timeout_secs = self.message_timeout_secs,
                    model = %pid_label,
                    "Claude Code CLI subprocess timed out, killing process"
                );
                let _ = child.kill().await;
                return Err(LlmError::Http(format!(
                    "Claude Code CLI subprocess timed out after {}s — process killed",
                    self.message_timeout_secs
                )));
            }
        };

        if !status.success() {
            let stderr = String::from_utf8_lossy(&stderr_bytes).trim().to_string();
            let stdout_str = String::from_utf8_lossy(&stdout_bytes).trim().to_string();
            let detail = if !stderr.is_empty() {
                stderr
            } else {
                result_text(&stdout_str).unwrap_or(stdout_str)
            };
            let detail = &detail;
            let code = status.code().unwrap_or(1);

            warn!(
                exit_code = code,
                model = %pid_label,
                stderr = %detail,
                "Claude Code CLI exited with error"
            );

            // Provide actionable error messages
            let message = if detail.contains("permission")
                || detail.contains("--dangerously-skip-permissions")
            {
                format!(
                    "Claude Code CLI requires permissions acceptance. \
                     Run: claude --dangerously-skip-permissions (once to accept)\nDetail: {detail}"
                )
            } else {
                failure_message(code, detail)
            };

            return Err(LlmError::Api {
                status: code as u16,
                message,
            });
        }

        info!(model = %pid_label, "Claude Code CLI subprocess completed successfully");

        let stdout = String::from_utf8_lossy(&stdout_bytes);

        // Try JSON parse first
        if let Ok(parsed) = serde_json::from_str::<ClaudeJsonOutput>(&stdout) {
            let text = parsed
                .result
                .or(parsed.content)
                .or(parsed.text)
                .unwrap_or_default();
            let usage = parsed.usage.unwrap_or_default();
            let (content, tool_calls, stop_reason) = Self::extract_tool_calls(text, &request);
            return Ok(CompletionResponse {
                content,
                stop_reason,
                tool_calls,
                usage: usage.token_usage(),
            });
        }

        // Fallback: treat entire stdout as plain text
        let text = stdout.trim().to_string();
        let (content, tool_calls, stop_reason) = Self::extract_tool_calls(text, &request);
        Ok(CompletionResponse {
            content,
            stop_reason,
            tool_calls,
            usage: TokenUsage {
                input_tokens: 0,
                output_tokens: 0,
            },
        })
    }

    async fn stream(
        &self,
        request: CompletionRequest,
        tx: tokio::sync::mpsc::Sender<StreamEvent>,
    ) -> Result<CompletionResponse, LlmError> {
        let (mut cmd, input) = self.build_command(&request, true);

        debug!(cli = %self.cli_path, "Spawning Claude Code CLI (streaming)");

        let mut child = cmd.spawn().map_err(|e| self.spawn_error(e))?;

        // Track PID
        Self::feed_stdin(&mut child, input);

        let pid_label = format!("{}-stream", request.model);
        if let Some(pid) = child.id() {
            self.active_pids.insert(pid_label.clone(), pid);
            debug!(pid = pid, model = %pid_label, "Claude Code CLI streaming subprocess started");
        }

        let stdout = child.stdout.take().ok_or_else(|| {
            self.active_pids.remove(&pid_label);
            LlmError::Http("No stdout from claude CLI".to_string())
        })?;

        let reader = tokio::io::BufReader::new(stdout);
        let mut lines = reader.lines();

        let mut parser = StreamParser::new(&request);
        let started = std::time::Instant::now();
        let mut first_text_ms: Option<u64> = None;

        let timeout_duration = std::time::Duration::from_secs(self.message_timeout_secs);
        let stream_result = tokio::time::timeout(timeout_duration, async {
            while let Ok(Some(line)) = lines.next_line().await {
                if line.trim().is_empty() {
                    continue;
                }
                for event in parser.feed(&line) {
                    if first_text_ms.is_none() && matches!(event, StreamEvent::TextDelta { .. }) {
                        first_text_ms = Some(started.elapsed().as_millis() as u64);
                    }
                    let _ = tx.send(event).await;
                }
            }
        })
        .await;

        // One line per call, so the next latency question needs no guessing.
        info!(
            model = %pid_label,
            first_text_ms = first_text_ms.unwrap_or(0),
            total_ms = started.elapsed().as_millis() as u64,
            input_tokens = parser.usage.input_tokens,
            "Claude Code call timing"
        );
        let StreamParser {
            full_text,
            error_result,
            usage: final_usage,
            ..
        } = parser;

        // Clear PID tracking
        self.active_pids.remove(&pid_label);

        if stream_result.is_err() {
            warn!(
                timeout_secs = self.message_timeout_secs,
                model = %pid_label,
                "Claude Code CLI streaming subprocess timed out, killing process"
            );
            let _ = child.kill().await;
            return Err(LlmError::Http(format!(
                "Claude Code CLI streaming subprocess timed out after {}s — process killed",
                self.message_timeout_secs
            )));
        }

        // Wait for process to finish
        let status = child
            .wait()
            .await
            .map_err(|e| LlmError::Http(format!("Claude CLI wait failed: {e}")))?;

        if !status.success() {
            let code = status.code().unwrap_or(1);
            // Read stderr for diagnostic info
            let stderr_text = if let Some(mut err) = child.stderr.take() {
                let mut buf = Vec::new();
                let _ = err.read_to_end(&mut buf).await;
                String::from_utf8_lossy(&buf).trim().to_string()
            } else {
                String::new()
            };
            warn!(
                exit_code = code,
                model = %pid_label,
                stderr = %stderr_text,
                "Claude Code CLI streaming subprocess exited with error"
            );
            let detail = if stderr_text.is_empty() {
                error_result.unwrap_or_default()
            } else {
                stderr_text
            };
            return Err(LlmError::Api {
                status: code as u16,
                message: failure_message(code, &detail),
            });
        }

        let _ = tx
            .send(StreamEvent::ContentComplete {
                stop_reason: StopReason::EndTurn,
                usage: final_usage,
            })
            .await;

        let (content, tool_calls, stop_reason) = Self::extract_tool_calls(full_text, &request);
        Ok(CompletionResponse {
            content,
            stop_reason,
            tool_calls,
            usage: final_usage,
        })
    }
}

/// Check if the Claude Code CLI is available.
pub fn claude_code_available() -> bool {
    ClaudeCodeDriver::detect().is_some() || claude_credentials_exist()
}

/// Check if Claude credentials file exists.
///
/// Different Claude CLI versions store credentials at different paths:
/// - `~/.claude/.credentials.json` (older versions)
/// - `~/.claude/credentials.json` (newer versions)
fn claude_credentials_exist() -> bool {
    if let Some(home) = home_dir() {
        let claude_dir = home.join(".claude");
        claude_dir.join(".credentials.json").exists()
            || claude_dir.join("credentials.json").exists()
    } else {
        false
    }
}

/// Cross-platform home directory.
fn home_dir() -> Option<std::path::PathBuf> {
    #[cfg(target_os = "windows")]
    {
        std::env::var("USERPROFILE")
            .ok()
            .map(std::path::PathBuf::from)
    }
    #[cfg(not(target_os = "windows"))]
    {
        std::env::var("HOME").ok().map(std::path::PathBuf::from)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_build_prompt_simple() {
        use freeco_types::message::{Message, MessageContent};

        let request = CompletionRequest {
            model: "claude-code/sonnet".to_string(),
            messages: vec![Message {
                role: Role::User,
                content: MessageContent::text("Hello"),
                ..Default::default()
            }],
            tools: vec![],
            max_tokens: 1024,
            temperature: 0.7,
            system: Some("You are helpful.".to_string()),
            thinking: None,
        };

        let prompt = ClaudeCodeDriver::build_prompt(&request);
        assert!(!prompt.contains("[System]"));
        assert!(!prompt.contains("You are helpful."));
        assert!(prompt.contains("[User]"));
        assert!(prompt.contains("Hello"));
    }

    #[test]
    fn test_build_prompt_renders_image_attachment_marker() {
        use freeco_types::message::{ContentBlock, Message, MessageContent};

        // ~12 KB of base64 — decoded ~9 KB.
        let fake_b64 = "A".repeat(12 * 1024);
        let request = CompletionRequest {
            model: "claude-code/sonnet".to_string(),
            messages: vec![Message {
                role: Role::User,
                content: MessageContent::Blocks(vec![
                    ContentBlock::Text {
                        text: "what's in this?".to_string(),
                        provider_metadata: None,
                    },
                    ContentBlock::Image {
                        media_type: "image/png".to_string(),
                        data: fake_b64,
                    },
                ]),
                ..Default::default()
            }],
            tools: vec![],
            max_tokens: 1024,
            temperature: 0.7,
            system: None,
            thinking: None,
        };

        let prompt = ClaudeCodeDriver::build_prompt(&request);
        assert!(prompt.contains("what's in this?"), "text preserved");
        assert!(
            prompt.contains("[attachment: image/png image"),
            "image rendered as synthetic attachment marker, got: {prompt}"
        );
        assert!(
            prompt.contains("not viewable on this provider"),
            "marker explains the limitation, got: {prompt}"
        );
    }

    #[test]
    fn test_build_prompt_image_only_still_emits_marker() {
        use freeco_types::message::{ContentBlock, Message, MessageContent};

        let request = CompletionRequest {
            model: "claude-code/sonnet".to_string(),
            messages: vec![Message {
                role: Role::User,
                content: MessageContent::Blocks(vec![ContentBlock::Image {
                    media_type: "image/jpeg".to_string(),
                    data: "Zm9v".to_string(),
                }]),
                ..Default::default()
            }],
            tools: vec![],
            max_tokens: 1024,
            temperature: 0.7,
            system: None,
            thinking: None,
        };

        let prompt = ClaudeCodeDriver::build_prompt(&request);
        assert!(
            prompt.contains("[User]"),
            "user role label emitted even with image-only content, got: {prompt}"
        );
        assert!(
            prompt.contains("[attachment: image/jpeg image"),
            "bare image renders marker, got: {prompt}"
        );
    }

    #[test]
    fn test_model_flag_mapping() {
        assert_eq!(
            ClaudeCodeDriver::model_flag("claude-code/opus"),
            Some("opus".to_string())
        );
        assert_eq!(
            ClaudeCodeDriver::model_flag("claude-code/sonnet"),
            Some("sonnet".to_string())
        );
        assert_eq!(
            ClaudeCodeDriver::model_flag("claude-code/haiku"),
            Some("haiku".to_string())
        );
        assert_eq!(
            ClaudeCodeDriver::model_flag("custom-model"),
            Some("custom-model".to_string())
        );
    }

    /// A versioned model with an effort becomes `--model <name> --effort <level>`.
    /// "Not logged in" arrives as a JSON result on stdout; it is what the
    /// user is told, with the container command and never a host install.
    #[test]
    fn a_signed_out_cli_says_so_and_how_to_sign_in() {
        let stdout =
            r#"{"type":"result","is_error":true,"result":"Not logged in · Please run /login"}"#;
        let detail = result_text(stdout).expect("the result text is read");
        let msg = failure_message(1, &detail);
        assert!(msg.contains("not signed in"), "{msg}");
        assert!(msg.contains("podman exec -it freeco-claude"), "{msg}");
        assert!(!msg.contains("npm install"), "{msg}");
        assert_eq!(
            failure_message(2, ""),
            "Claude Code exited with code 2 without saying why."
        );
    }

    #[test]
    fn a_cli_that_cannot_start_is_never_installed_on_the_host() {
        for path in [None, Some("podman:freeco-claude".to_string())] {
            let driver = ClaudeCodeDriver::new(path, true);
            let err = driver
                .spawn_error(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    "no such file",
                ))
                .to_string();
            assert!(!err.contains("npm install"), "{err}");
        }
    }

    #[test]
    fn version_and_effort_reach_the_cli() {
        let id = "claude-code/claude-opus-5-5@xhigh";
        assert_eq!(
            ClaudeCodeDriver::model_flag(id),
            Some("claude-opus-5-5".to_string())
        );
        assert_eq!(ClaudeCodeDriver::effort_flag(id), Some("xhigh"));
        assert_eq!(ClaudeCodeDriver::effort_flag("claude-code/opus"), None);
        assert_eq!(
            ClaudeCodeDriver::effort_flag("claude-code/opus@turbo"),
            None
        );
    }

    #[test]
    fn test_new_defaults_to_claude() {
        let driver = ClaudeCodeDriver::new(None, true);
        assert_eq!(driver.cli_path, "claude");
        assert_eq!(driver.message_timeout_secs, DEFAULT_MESSAGE_TIMEOUT_SECS);
        assert!(driver.active_pids().is_empty());
    }

    #[test]
    fn test_new_with_custom_path() {
        let driver = ClaudeCodeDriver::new(Some("/usr/local/bin/claude".to_string()), true);
        assert_eq!(driver.cli_path, "/usr/local/bin/claude");
    }

    #[test]
    fn test_new_with_empty_path() {
        let driver = ClaudeCodeDriver::new(Some(String::new()), true);
        assert_eq!(driver.cli_path, "claude");
    }

    #[test]
    fn test_with_timeout() {
        let driver = ClaudeCodeDriver::with_timeout(None, true, 600);
        assert_eq!(driver.message_timeout_secs, 600);
        assert_eq!(driver.cli_path, "claude");
    }

    #[test]
    fn test_pid_map_shared() {
        let driver = ClaudeCodeDriver::new(None, true);
        let map = driver.pid_map();
        map.insert("test-agent".to_string(), 12345);
        assert_eq!(driver.active_pids().len(), 1);
        assert_eq!(driver.active_pids()[0], ("test-agent".to_string(), 12345));
    }

    #[test]
    fn test_sensitive_env_list_coverage() {
        // Ensure all major provider keys are in the strip list
        assert!(SENSITIVE_ENV_EXACT.contains(&"OPENAI_API_KEY"));
        assert!(SENSITIVE_ENV_EXACT.contains(&"ANTHROPIC_API_KEY"));
        assert!(SENSITIVE_ENV_EXACT.contains(&"GEMINI_API_KEY"));
        assert!(SENSITIVE_ENV_EXACT.contains(&"GROQ_API_KEY"));
        assert!(SENSITIVE_ENV_EXACT.contains(&"DEEPSEEK_API_KEY"));
    }

    fn tool_request() -> CompletionRequest {
        use freeco_types::message::Message;
        use freeco_types::tool::ToolDefinition;
        CompletionRequest {
            model: "claude-code/sonnet".to_string(),
            messages: vec![
                Message {
                    role: Role::User,
                    content: MessageContent::text("List my CRM tasks"),
                    ..Default::default()
                },
                Message {
                    role: Role::Assistant,
                    content: MessageContent::Blocks(vec![ContentBlock::ToolUse {
                        id: "t1".into(),
                        name: "crm_api".into(),
                        input: serde_json::json!({"path": "/rest/tasks"}),
                        provider_metadata: None,
                    }]),
                    ..Default::default()
                },
                Message {
                    role: Role::User,
                    content: MessageContent::Blocks(vec![ContentBlock::ToolResult {
                        tool_use_id: "t1".into(),
                        tool_name: "crm_api".into(),
                        content: "{\"tasks\":[]}".into(),
                        is_error: false,
                    }]),
                    ..Default::default()
                },
            ],
            tools: vec![ToolDefinition {
                name: "crm_api".into(),
                description: "Read and change the CRM".into(),
                input_schema: serde_json::json!({"type": "object"}),
            }],
            max_tokens: 1024,
            temperature: 0.7,
            system: Some("You are the CRM agent.".to_string()),
            thinking: None,
        }
    }

    /// The model is told the tools and sees what earlier calls returned;
    /// both were missing, so a Claude-backed agent could not use FreEco's
    /// tools and could not see results if it had.
    #[test]
    fn input_carries_instructions_tools_and_tool_history() {
        let input = ClaudeCodeDriver::build_input(&tool_request());
        assert!(input.contains("<system>\nYou are the CRM agent."));
        assert!(input.contains("- crm_api: Read and change the CRM"));
        assert!(input.contains("<function=TOOL_NAME>"));
        assert!(input.contains(r#"<function=crm_api>{"path":"/rest/tasks"}</function>"#));
        assert!(input.contains("[Result of crm_api]\n{\"tasks\":[]}"));
    }

    #[test]
    fn tool_calls_in_a_reply_become_real_calls() {
        let req = tool_request();
        let (content, calls, stop) = ClaudeCodeDriver::extract_tool_calls(
            r#"Checking. <function=crm_api>{"path": "/rest/tasks?limit=5"}</function>"#.to_string(),
            &req,
        );
        assert_eq!(stop, StopReason::ToolUse);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].name, "crm_api");
        assert_eq!(calls[0].input["path"], "/rest/tasks?limit=5");
        assert!(matches!(&content[0], ContentBlock::Text { text, .. } if text == "Checking."));

        // A tool the agent does not hold is not called.
        let (_, calls, stop) = ClaudeCodeDriver::extract_tool_calls(
            r#"<function=shell_exec>{"command": "rm -rf /"}</function>"#.to_string(),
            &req,
        );
        assert!(calls.is_empty());
        assert_eq!(stop, StopReason::EndTurn);
    }

    /// What a sequence of CLI lines turns into, as short labels in order.
    fn feed_all(parser: &mut StreamParser, lines: &[&str]) -> Vec<String> {
        lines
            .iter()
            .flat_map(|l| parser.feed(l))
            .map(|ev| match ev {
                StreamEvent::TextDelta { text } => format!("text:{text}"),
                StreamEvent::ThinkingDelta { text } => format!("think:{text}"),
                StreamEvent::ToolUseStart { name, .. } => format!("tool:{name}"),
                other => format!("{other:?}"),
            })
            .collect()
    }

    fn delta(kind: &str, field: &str, value: &str) -> String {
        serde_json::json!({
            "type": "stream_event",
            "event": {
                "type": "content_block_delta",
                "index": 0,
                "delta": {"type": kind, (field): value},
            },
        })
        .to_string()
    }

    /// Partial messages reach the chat token by token, in order, and the
    /// whole message the CLI sends afterwards is not shown a second time.
    #[test]
    fn partial_messages_stream_in_order_without_repeating_the_reply() {
        let mut parser = StreamParser::new(&tool_request());
        let lines = [
            r#"{"type":"system","subtype":"init"}"#.to_string(),
            r#"{"type":"stream_event","event":{"type":"message_start"}}"#.to_string(),
            delta("thinking_delta", "thinking", "Short reply."),
            delta("text_delta", "text", "Hi "),
            delta("text_delta", "text", "there, "),
            delta("text_delta", "text", "friend"),
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"Hi there, friend"}]}}"#
                .to_string(),
            r#"{"type":"result","result":"Hi there, friend","usage":{"input_tokens":2,"cache_read_input_tokens":6640,"cache_creation_input_tokens":55955,"output_tokens":7}}"#
                .to_string(),
        ];
        let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
        assert_eq!(
            feed_all(&mut parser, &refs),
            vec![
                "think:Short reply.",
                "text:Hi ",
                "text:there, ",
                "text:friend"
            ]
        );
        assert_eq!(parser.full_text, "Hi there, friend");
        assert_eq!(parser.usage.input_tokens, 2 + 6640 + 55955);
        assert_eq!(parser.usage.output_tokens, 7);
    }

    /// A CLI without partial messages still delivers the reply, once.
    #[test]
    fn a_whole_message_still_arrives_once() {
        let mut parser = StreamParser::new(&tool_request());
        let out = feed_all(
            &mut parser,
            &[
                r#"{"type":"assistant","message":{"content":[{"type":"text","text":"Hello"}]}}"#,
                r#"{"type":"result","result":"Hello"}"#,
            ],
        );
        assert_eq!(out, vec!["text:Hello"]);
    }

    /// A tool call is announced as soon as its name is written, even when
    /// the tag is split across deltas, and before the call's input arrives.
    #[test]
    fn a_tool_call_is_announced_while_it_is_written() {
        let mut parser = StreamParser::new(&tool_request());
        let lines = [
            delta("text_delta", "text", "Checking. <func"),
            delta("text_delta", "text", "tion=crm_a"),
            delta("text_delta", "text", "pi>{\"path\":"),
            delta("text_delta", "text", " \"/rest/tasks\"}</function>"),
            // A tool the agent does not hold is not announced.
            delta("text_delta", "text", "<function=shell_exec>{}</function>"),
        ];
        let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
        assert_eq!(
            feed_all(&mut parser, &refs),
            vec![
                "text:Checking. <func",
                "text:tion=crm_a",
                "text:pi>{\"path\":",
                "tool:crm_api",
                "text: \"/rest/tasks\"}</function>",
                "text:<function=shell_exec>{}</function>",
            ]
        );
    }

    #[test]
    fn streaming_asks_the_cli_for_partial_messages() {
        let driver = ClaudeCodeDriver::new(Some("podman:freeco-claude".into()), true);
        let args = |streaming| -> Vec<String> {
            let (cmd, _) = driver.build_command(&tool_request(), streaming);
            cmd.as_std()
                .get_args()
                .map(|a| a.to_string_lossy().into_owned())
                .collect()
        };
        assert!(args(true).contains(&"--include-partial-messages".to_string()));
        assert!(!args(false).contains(&"--include-partial-messages".to_string()));
    }

    #[test]
    fn container_calls_are_remembered_for_the_emergency_stop() {
        let driver = ClaudeCodeDriver::new(Some("podman:freeco-estop-test".into()), true);
        let _ = driver.build_command(&tool_request(), false);
        let _ = driver.build_command(&tool_request(), true);
        let used = used_containers();
        let hits = used
            .iter()
            .filter(|(r, n)| r == "podman" && n == "freeco-estop-test")
            .count();
        assert_eq!(hits, 1, "remembered once: {used:?}");
        // A host CLI is not a container.
        let host = ClaudeCodeDriver::new(Some("claude".into()), true);
        let _ = host.build_command(&tool_request(), false);
        assert!(!used_containers().iter().any(|(_, n)| n == "claude"));
    }

    #[test]
    fn the_in_container_kill_matches_only_driver_calls() {
        // Print-mode calls, as the driver builds them, matched by a pattern
        // the script's own command line does not contain.
        assert!(KILL_CLI_IN_CONTAINER.contains(r#"*"-p --output-"format*"#));
        assert!(!KILL_CLI_IN_CONTAINER.contains("-p --output-format"));
        // PID 1 (the container's keep-alive) and the script itself are spared.
        assert!(KILL_CLI_IN_CONTAINER.contains(r#"[ "$pid" = 1 ] && continue"#));
        assert!(KILL_CLI_IN_CONTAINER.contains(r#"[ "$pid" = $$ ] && continue"#));
    }

    #[test]
    fn container_mode_is_parsed_from_the_cli_path() {
        assert_eq!(
            ClaudeCodeDriver::parse_container("podman:freeco-claude"),
            Some(("podman".into(), "freeco-claude".into()))
        );
        assert_eq!(ClaudeCodeDriver::parse_container("claude"), None);
        assert_eq!(
            ClaudeCodeDriver::parse_container("C:\\bin\\claude.exe"),
            None
        );
        assert_eq!(
            ClaudeCodeDriver::parse_container("podman:bad name;rm"),
            None
        );
    }
}
