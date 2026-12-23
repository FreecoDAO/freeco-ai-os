//! Agent runtime and execution environment.
//!
//! Manages the agent execution loop, LLM driver abstraction,
//! tool execution, and WASM sandboxing for untrusted skill/plugin code.

/// Default User-Agent header sent with all outgoing HTTP requests.
/// Some LLM providers (e.g. Moonshot, Qwen) reject requests without one.
pub const USER_AGENT: &str = "freeco/0.3.48";

pub mod a2a;
pub mod accounting_tool;
pub mod activity;
pub mod agent_context;
pub mod agent_loop;
pub mod apply_patch;
pub mod audit;
pub mod auth_cooldown;
pub mod browser;
pub mod build_info;
pub mod command_lane;
pub mod compactor;
pub mod container_admin;
pub mod container_policy;
pub mod context_budget;
pub mod context_overflow;
pub mod copilot_oauth;
pub mod crm_tool;
pub mod docker_sandbox;
pub mod drivers;
pub mod earlier_conversation;
pub mod embedding;
pub mod estop;
pub mod graceful_shutdown;
pub mod hooks;
pub mod host_functions;
pub mod image_gen;
pub mod injection_guard;

pub mod js_guard;
pub mod kernel_handle;
pub mod link_understanding;
pub mod llm_driver;
pub mod llm_errors;
pub mod loop_guard;
pub mod mcp;
pub mod mcp_server;
pub mod media_understanding;
pub mod mid_turn;
pub mod model_catalog;
pub mod permission_rules;
pub mod process_manager;
pub mod prompt_builder;
pub mod provider_health;
pub mod python_runtime;
pub mod quiet_command;
pub mod reply_directives;
pub mod retry;
pub mod routing;
pub mod sandbox;
pub mod secret_redact;
pub mod session_repair;
pub mod shell_bleed;
pub mod str_utils;
pub mod subprocess_sandbox;
pub mod think_filter;
pub mod tool_policy;
pub mod tool_runner;
pub mod tts;
pub mod turn_budget;
pub mod web_cache;
pub mod web_content;
pub mod web_fetch;
pub mod web_search;
pub mod workspace_context;
pub mod workspace_sandbox;
