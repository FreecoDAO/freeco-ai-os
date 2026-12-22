//! Multi-layer tool policy resolution.
//!
//! Provides deny-wins, glob-pattern based tool access control with
//! agent-level and global rules, group expansion, and depth restrictions.

use serde::{Deserialize, Serialize};

/// Effect of a policy rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PolicyEffect {
    /// Allow the tool.
    Allow,
    /// Deny the tool.
    Deny,
}

/// A single tool policy rule with glob pattern support.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolPolicyRule {
    /// Glob pattern to match tool names (e.g., "shell_*", "web_*", "mcp_github_*").
    pub pattern: String,
    /// Whether to allow or deny matching tools.
    pub effect: PolicyEffect,
}

/// Tool group — named collection of tool patterns.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolGroup {
    /// Group name (e.g., "web_tools", "code_tools").
    pub name: String,
    /// Tool name patterns in this group.
    pub tools: Vec<String>,
}

/// Complete tool policy configuration.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ToolPolicy {
    /// Agent-level rules (highest priority, checked first).
    pub agent_rules: Vec<ToolPolicyRule>,
    /// Global rules (checked after agent rules).
    pub global_rules: Vec<ToolPolicyRule>,
    /// Named tool groups for grouping patterns.
    pub groups: Vec<ToolGroup>,
    /// Maximum subagent nesting depth. Default: 10.
    pub subagent_max_depth: u32,
    /// Maximum concurrent subagents. Default: 5.
    pub subagent_max_concurrent: u32,
}

impl ToolPolicy {
    /// Check if any rules are configured.
    pub fn is_empty(&self) -> bool {
        self.agent_rules.is_empty() && self.global_rules.is_empty()
    }
}

/// Result of a tool access check.
#[derive(Debug, Clone, PartialEq)]
pub enum ToolAccessResult {
    /// Tool is allowed.
    Allowed,
    /// Tool is denied by a specific rule.
    Denied {
        rule_pattern: String,
        source: String,
    },
    /// Depth limit exceeded.
    DepthExceeded { current: u32, max: u32 },
}

/// Resolve whether a tool is accessible given the policy and current depth.
///
/// Priority: deny-wins, agent rules > global rules, explicit > wildcard.
pub fn resolve_tool_access(tool_name: &str, policy: &ToolPolicy, depth: u32) -> ToolAccessResult {
    // Check depth limit for subagent-related tools
    if is_subagent_tool(tool_name) && depth > policy.subagent_max_depth {
        return ToolAccessResult::DepthExceeded {
            current: depth,
            max: policy.subagent_max_depth,
        };
    }

    // Expand groups: check if tool_name matches any group tool pattern
    let expanded_tool_names = expand_groups(tool_name, &policy.groups);

    // Phase 1: Check agent rules (highest priority)
    // Deny-wins: if any deny matches, tool is denied regardless of allows
    for rule in &policy.agent_rules {
        if rule.effect == PolicyEffect::Deny
            && matches_pattern(&rule.pattern, tool_name, &expanded_tool_names)
        {
            return ToolAccessResult::Denied {
                rule_pattern: rule.pattern.clone(),
                source: "agent".to_string(),
            };
        }
    }

    // Phase 2: Check global rules for denies
    for rule in &policy.global_rules {
        if rule.effect == PolicyEffect::Deny
            && matches_pattern(&rule.pattern, tool_name, &expanded_tool_names)
        {
            return ToolAccessResult::Denied {
                rule_pattern: rule.pattern.clone(),
                source: "global".to_string(),
            };
        }
    }

    // Phase 3: If there are any allow rules, tool must match at least one
    let has_allow_rules = policy
        .agent_rules
        .iter()
        .any(|r| r.effect == PolicyEffect::Allow)
        || policy
            .global_rules
            .iter()
            .any(|r| r.effect == PolicyEffect::Allow);

    if has_allow_rules {
        let agent_allows = policy.agent_rules.iter().any(|r| {
            r.effect == PolicyEffect::Allow
                && matches_pattern(&r.pattern, tool_name, &expanded_tool_names)
        });
        let global_allows = policy.global_rules.iter().any(|r| {
            r.effect == PolicyEffect::Allow
                && matches_pattern(&r.pattern, tool_name, &expanded_tool_names)
        });

        if agent_allows || global_allows {
            return ToolAccessResult::Allowed;
        }

        return ToolAccessResult::Denied {
            rule_pattern: "(not in any allow list)".to_string(),
            source: "implicit_deny".to_string(),
        };
    }

    // No rules configured — allow by default
    ToolAccessResult::Allowed
}

/// Check if a tool name is related to subagent spawning.
fn is_subagent_tool(name: &str) -> bool {
    name == "agent_spawn" || name == "agent_call" || name == "spawn_agent"
}

/// Check if a tool name matches any expanded group tool names.
fn expand_groups(tool_name: &str, groups: &[ToolGroup]) -> Vec<String> {
    let mut expanded = vec![tool_name.to_string()];
    for group in groups {
        for pattern in &group.tools {
            if glob_match(pattern, tool_name) {
                // Add the group name as a pseudo-match
                expanded.push(format!("@{}", group.name));
            }
        }
    }
    expanded
}

/// Check if a pattern matches the tool name or any expanded name.
fn matches_pattern(pattern: &str, tool_name: &str, expanded: &[String]) -> bool {
    // Direct match
    if glob_match(pattern, tool_name) {
        return true;
    }
    // Group reference match (e.g., "@web_tools")
    if pattern.starts_with('@') {
        return expanded.iter().any(|e| e == pattern);
    }
    false
}

/// Simple glob matching supporting `*` as wildcard.
///
/// `*` matches any sequence of characters (including empty).
/// E.g., `"shell_*"` matches `"shell_exec"`, `"shell_write"`.
fn glob_match(pattern: &str, text: &str) -> bool {
    if pattern == "*" {
        return true;
    }
    if !pattern.contains('*') {
        return pattern == text;
    }

    let parts: Vec<&str> = pattern.split('*').collect();

    if parts.len() == 2 {
        // Simple prefix/suffix match
        let prefix = parts[0];
        let suffix = parts[1];
        return text.starts_with(prefix)
            && text.ends_with(suffix)
            && text.len() >= prefix.len() + suffix.len();
    }

    // General glob: greedy left-to-right matching
    let mut pos = 0;
    for (i, part) in parts.iter().enumerate() {
        if part.is_empty() {
            continue;
        }
        if i == 0 {
            // Must match prefix
            if !text.starts_with(part) {
                return false;
            }
            pos = part.len();
        } else if i == parts.len() - 1 {
            // Must match suffix
            if !text[pos..].ends_with(part) {
                return false;
            }
        } else {
            // Must find in remaining text
            match text[pos..].find(part) {
                Some(found) => pos = pos + found + part.len(),
                None => return false,
            }
        }
    }
    true
}

// ---------------------------------------------------------------------------
// Depth-aware subagent tool restrictions
// ---------------------------------------------------------------------------

/// Tools denied to ALL subagents (depth > 0). These are admin/scheduling tools
/// that should only be invoked by top-level agents.
const SUBAGENT_DENY_ALWAYS: &[&str] = &[
    "cron_create",
    "cron_cancel",
    "schedule_create",
    "schedule_delete",
    "hand_activate",
    "hand_deactivate",
    "process_start",
    "skill_install_github",
];

/// Tools refused to any agent running inside another agent's call (depth > 0),
/// both when its tool list is built and when a call executes. Such an agent
/// takes orders from another model, not from the user, so it may not change
/// what every agent is told and can run. `SUBAGENT_DENY_ALWAYS` names more
/// tools; `filter_tools_by_depth` applies it to every limited copy an agent
/// forks with `agent_delegate` (see [`subtask_tools`]), not yet to agents
/// asked with `agent_send`.
pub const SUBAGENT_DENY_ENFORCED: &[&str] = &["skill_install_github"];

/// Tools denied to leaf subagents (depth >= max_depth - 1). Prevents deep spawn chains.
const SUBAGENT_DENY_LEAF: &[&str] = &["agent_spawn", "agent_kill"];

/// Filter a list of tools based on the current agent depth.
///
/// - `depth == 0`: no restrictions (top-level agent)
/// - `depth > 0`: strips SUBAGENT_DENY_ALWAYS tools
/// - `depth >= max_depth - 1`: additionally strips SUBAGENT_DENY_LEAF tools
pub fn filter_tools_by_depth(tools: &[String], depth: u32, max_depth: u32) -> Vec<String> {
    if depth == 0 {
        return tools.to_vec();
    }

    let is_leaf = max_depth > 0 && depth >= max_depth.saturating_sub(1);

    tools
        .iter()
        .filter(|name| {
            let n = name.as_str();
            if SUBAGENT_DENY_ALWAYS.contains(&n) {
                return false;
            }
            if is_leaf && SUBAGENT_DENY_LEAF.contains(&n) {
                return false;
            }
            true
        })
        .cloned()
        .collect()
}

// ---------------------------------------------------------------------------
// Subtasks: limited copies of an agent
// ---------------------------------------------------------------------------

/// How deep limited copies may go: a copy (depth 1) may fork once more, a
/// copy of a copy (depth 2) may not.
pub const MAX_SUBTASK_DEPTH: u32 = 2;

/// What a limited copy of an agent, forked with `agent_delegate`, may do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubtaskProfile {
    /// Read local files, memory and the organisation; change nothing.
    Explore,
    /// Explore plus the web: search, fetch and read pages.
    Research,
    /// Everything the parent holds, minus [`SUBTASK_DENY`].
    Worker,
}

impl SubtaskProfile {
    /// The profile named `name` (`explore`, `research` or `worker`).
    pub fn parse(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "explore" => Some(Self::Explore),
            "research" => Some(Self::Research),
            "worker" => Some(Self::Worker),
            _ => None,
        }
    }

    /// The profile's name, as the tool takes it.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Explore => "explore",
            Self::Research => "research",
            Self::Worker => "worker",
        }
    }

    /// The tools this profile may hold, or `None` for every tool the parent
    /// holds (the worker).
    fn allowed(self) -> Option<&'static [&'static str]> {
        match self {
            Self::Explore => Some(SUBTASK_EXPLORE_TOOLS),
            Self::Research => Some(SUBTASK_RESEARCH_TOOLS),
            Self::Worker => None,
        }
    }
}

/// The read-only toolbox of an explore copy.
const SUBTASK_EXPLORE_TOOLS: &[&str] = &[
    "file_read",
    "file_list",
    "memory_recall",
    "knowledge_query",
    "skill_list",
    "skill_describe",
    "system_info",
    "system_time",
    "agent_list",
    "agent_describe",
    "agent_find",
    "task_list",
];

/// The toolbox of a research copy: explore plus reading the web.
const SUBTASK_RESEARCH_TOOLS: &[&str] = &[
    "file_read",
    "file_list",
    "memory_recall",
    "knowledge_query",
    "skill_list",
    "skill_describe",
    "system_info",
    "system_time",
    "agent_list",
    "agent_describe",
    "agent_find",
    "task_list",
    "web_search",
    "web_fetch",
    "browser_navigate",
    "browser_read_page",
    "browser_screenshot",
    "browser_scroll",
    "browser_back",
    "browser_wait",
    "browser_close",
];

/// Tools no limited copy gets, whatever its profile and whatever its parent
/// holds: running the installation, the host shell, containers and Hands,
/// schedules, and changing agents, keys, skills or the organisation. A copy
/// takes its orders from another model, so these stay with the agent the
/// owner talks to. Posting to the task queue and publishing events are left
/// out too: whoever picks those up runs outside the copy's limits.
pub const SUBTASK_DENY: &[&str] = &[
    "shell_exec",
    "agent_spawn",
    "agent_kill",
    "agent_activate",
    "agent_sleep",
    "agent_set_model",
    "agent_skills_set",
    "provider_key_set",
    "skill_install_github",
    "skill_github_preview",
    "skill_reload",
    "channel_send",
    "a2a_send",
    "company_create",
    "team_create",
    "team_add_member",
    "project_create",
    "session_fork",
    "session_rename",
    "system_audit",
    "task_post",
    "event_publish",
];

/// Name prefixes no limited copy gets: host processes, containers, Hands
/// and anything scheduled.
const SUBTASK_DENY_PREFIXES: &[&str] = &["process_", "container_", "hand_", "cron_", "schedule_"];

/// Whether no limited copy may hold `tool`.
pub fn subtask_denied(tool: &str) -> bool {
    SUBTASK_DENY.contains(&tool) || SUBTASK_DENY_PREFIXES.iter().any(|p| tool.starts_with(p))
}

/// The tools a limited copy with `profile` gets, at inter-agent depth `depth`
/// (the copy's own depth, 1 for a copy of a top-level agent).
///
/// Always a subset of `parent_tools`: the parent's list is filtered, never
/// added to. From it go every tool outside the profile, every tool in
/// [`SUBTASK_DENY`], what [`filter_tools_by_depth`] removes at that depth,
/// and the delegation tools unless a worker copy may still fork
/// (`depth < MAX_SUBTASK_DEPTH`).
pub fn subtask_tools(profile: SubtaskProfile, parent_tools: &[String], depth: u32) -> Vec<String> {
    let may_fork = profile == SubtaskProfile::Worker && depth < MAX_SUBTASK_DEPTH;
    let mut out: Vec<String> = Vec::new();
    for name in parent_tools {
        let name = freeco_types::tool_compat::normalize_tool_name(name);
        if let Some(allowed) = profile.allowed() {
            if !allowed.contains(&name) {
                continue;
            }
        }
        if subtask_denied(name) {
            continue;
        }
        if !may_fork && (name == "agent_delegate" || name == "agent_send") {
            continue;
        }
        if !out.iter().any(|t| t == name) {
            out.push(name.to_string());
        }
    }
    filter_tools_by_depth(&out, depth.max(1), MAX_SUBTASK_DEPTH)
}

/// Refuse a copy's toolbox unless every tool in it is one the parent holds,
/// using the same capability check that guards spawning a child agent from
/// a manifest.
pub fn check_subtask_subset(parent_tools: &[String], child_tools: &[String]) -> Result<(), String> {
    use freeco_types::capability::{validate_capability_inheritance, Capability};
    let as_caps = |tools: &[String]| -> Vec<Capability> {
        tools
            .iter()
            .map(|t| {
                Capability::ToolInvoke(
                    freeco_types::tool_compat::normalize_tool_name(t).to_string(),
                )
            })
            .collect()
    };
    validate_capability_inheritance(&as_caps(parent_tools), &as_caps(child_tools))
}

// ---------------------------------------------------------------------------
// The CEO role
// ---------------------------------------------------------------------------

/// Tools the agent holding the CEO role always gets, whatever its manifest
/// lists: what it takes to run the installation the way an operator would.
///
/// The CEO is whichever agent carries the `ceo` tag; the dashboard gives the
/// tag to the agent it opens as the main chat. That agent's manifest was
/// written for its other job (concierge, assistant), so it listed none of
/// these, and the CEO could not see a container, switch a skill or change a
/// model however it was asked. Granting by role means the CEO can do its job
/// on every install without anyone editing a manifest. The owner can still
/// take any of these away with the agent's tool blocklist.
///
/// The CEO is the concierge that runs the other agents, so it can create,
/// put to sleep, wake and remove them (`agent_kill`), split work
/// (`agent_delegate`), run the task board and set up run schedules. The
/// kernel refuses to kill a protected agent (the main assistant) or the
/// caller itself, so `agent_kill` cannot remove the entry point.
///
/// Deliberately absent: `shell_exec` and `sandbox_exec` (the container tools
/// below need neither) and `cron_create` (its delivery can write host files
/// and message any recipient without the `channel_send` approval;
/// `schedule_create` covers run schedules without that).
pub const CEO_MANAGEMENT_TOOLS: &[&str] = &[
    // Agents
    "agent_list",
    "agent_describe",
    "agent_find",
    "agent_send",
    "agent_delegate",
    "agent_spawn",
    "agent_activate",
    "agent_sleep",
    "agent_kill",
    "agent_set_model",
    "agent_skills_set",
    // The task board, to hand out work and check it was done
    "task_post",
    "task_list",
    "task_claim",
    "task_complete",
    // Run schedules
    "schedule_create",
    "schedule_list",
    "schedule_delete",
    "cron_list",
    "cron_cancel",
    // Models and providers
    "provider_list",
    "provider_key_set",
    "model_list",
    // Skills
    "skill_list",
    "skill_describe",
    "skill_reload",
    // Containers and the services that run in them
    "container_list",
    "container_logs",
    "container_start",
    "container_stop",
    "container_restart",
    "hand_list",
    "hand_status",
    "hand_activate",
    "hand_deactivate",
    // The organisation
    "org_overview",
    "system_audit",
];

/// Read-only tools every agent gets, whatever its manifest or tool profile
/// lists. They report facts about the installation and change nothing, so no
/// agent needs to be trusted with them. The owner can still take one away
/// with the agent's tool blocklist.
pub const ALWAYS_GRANTED_TOOLS: &[&str] = &["system_info"];

/// Whether an agent with these tags holds the CEO role.
pub fn holds_ceo_role(tags: &[String]) -> bool {
    tags.iter().any(|t| t.trim().eq_ignore_ascii_case("ceo"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_ceo_role_is_read_from_the_tag_in_any_case() {
        assert!(holds_ceo_role(&["freeco".into(), "ceo".into()]));
        assert!(holds_ceo_role(&["CEO".into()]));
        assert!(!holds_ceo_role(&[
            "executive".into(),
            "ceo-assistant".into()
        ]));
        assert!(!holds_ceo_role(&[]));
    }

    #[test]
    fn every_ceo_tool_is_a_real_builtin_tool() {
        let builtin: Vec<String> = crate::tool_runner::builtin_tool_definitions()
            .into_iter()
            .map(|t| t.name)
            .collect();
        for name in CEO_MANAGEMENT_TOOLS {
            assert!(
                builtin.iter().any(|b| b == name),
                "{name} is granted to the CEO but is not a built-in tool"
            );
        }
        // Nothing unconfined comes with the role, and no schedule that can
        // deliver outside the approval gate.
        for absent in ["shell_exec", "sandbox_exec", "file_delete", "cron_create"] {
            assert!(!CEO_MANAGEMENT_TOOLS.contains(&absent), "{absent}");
        }
        // The concierge manages the agents it runs: create, sleep, wake,
        // remove, and the task board to check their work.
        for present in [
            "agent_spawn",
            "agent_sleep",
            "agent_activate",
            "agent_kill",
            "agent_delegate",
            "task_post",
            "task_list",
            "task_complete",
            "schedule_create",
        ] {
            assert!(CEO_MANAGEMENT_TOOLS.contains(&present), "{present}");
        }
    }

    #[test]
    fn test_glob_match_exact() {
        assert!(glob_match("shell_exec", "shell_exec"));
        assert!(!glob_match("shell_exec", "web_search"));
    }

    #[test]
    fn test_glob_match_wildcard() {
        assert!(glob_match("shell_*", "shell_exec"));
        assert!(glob_match("shell_*", "shell_write"));
        assert!(!glob_match("shell_*", "web_search"));
        assert!(glob_match("*", "anything"));
    }

    #[test]
    fn test_glob_match_prefix_suffix() {
        assert!(glob_match("mcp_*_list", "mcp_github_list"));
        assert!(!glob_match("mcp_*_list", "mcp_github_create"));
    }

    #[test]
    fn test_deny_wins() {
        let policy = ToolPolicy {
            agent_rules: vec![
                ToolPolicyRule {
                    pattern: "shell_*".to_string(),
                    effect: PolicyEffect::Allow,
                },
                ToolPolicyRule {
                    pattern: "shell_exec".to_string(),
                    effect: PolicyEffect::Deny,
                },
            ],
            ..Default::default()
        };

        let result = resolve_tool_access("shell_exec", &policy, 0);
        assert!(matches!(result, ToolAccessResult::Denied { .. }));

        // shell_write should still be allowed
        let result = resolve_tool_access("shell_write", &policy, 0);
        assert_eq!(result, ToolAccessResult::Allowed);
    }

    #[test]
    fn test_agent_rules_override_global() {
        let policy = ToolPolicy {
            agent_rules: vec![ToolPolicyRule {
                pattern: "web_search".to_string(),
                effect: PolicyEffect::Deny,
            }],
            global_rules: vec![ToolPolicyRule {
                pattern: "web_search".to_string(),
                effect: PolicyEffect::Allow,
            }],
            ..Default::default()
        };

        let result = resolve_tool_access("web_search", &policy, 0);
        assert!(matches!(result, ToolAccessResult::Denied { .. }));
    }

    #[test]
    fn test_group_expansion() {
        let policy = ToolPolicy {
            agent_rules: vec![ToolPolicyRule {
                pattern: "@web_tools".to_string(),
                effect: PolicyEffect::Deny,
            }],
            groups: vec![ToolGroup {
                name: "web_tools".to_string(),
                tools: vec!["web_*".to_string()],
            }],
            ..Default::default()
        };

        let result = resolve_tool_access("web_search", &policy, 0);
        assert!(matches!(result, ToolAccessResult::Denied { .. }));

        let result = resolve_tool_access("shell_exec", &policy, 0);
        assert_eq!(result, ToolAccessResult::Allowed);
    }

    #[test]
    fn test_depth_restriction() {
        let policy = ToolPolicy {
            subagent_max_depth: 3,
            ..Default::default()
        };

        let result = resolve_tool_access("agent_spawn", &policy, 4);
        assert!(matches!(result, ToolAccessResult::DepthExceeded { .. }));

        let result = resolve_tool_access("agent_spawn", &policy, 2);
        assert_eq!(result, ToolAccessResult::Allowed);
    }

    #[test]
    fn test_no_rules_allows_all() {
        let policy = ToolPolicy::default();
        let result = resolve_tool_access("anything", &policy, 0);
        assert_eq!(result, ToolAccessResult::Allowed);
    }

    #[test]
    fn test_implicit_deny_when_allow_rules_exist() {
        let policy = ToolPolicy {
            agent_rules: vec![ToolPolicyRule {
                pattern: "web_*".to_string(),
                effect: PolicyEffect::Allow,
            }],
            ..Default::default()
        };

        let result = resolve_tool_access("web_search", &policy, 0);
        assert_eq!(result, ToolAccessResult::Allowed);

        let result = resolve_tool_access("shell_exec", &policy, 0);
        assert!(matches!(result, ToolAccessResult::Denied { .. }));
    }

    // --- Depth-aware tool filtering tests ---

    #[test]
    fn test_depth_0_allows_all() {
        let tools: Vec<String> = vec!["cron_create", "agent_spawn", "web_search", "file_read"]
            .into_iter()
            .map(String::from)
            .collect();
        let filtered = filter_tools_by_depth(&tools, 0, 5);
        assert_eq!(filtered.len(), 4);
    }

    #[test]
    fn test_depth_1_denies_always() {
        let tools: Vec<String> = vec![
            "cron_create",
            "cron_cancel",
            "schedule_create",
            "schedule_delete",
            "hand_activate",
            "hand_deactivate",
            "process_start",
            "web_search",
            "file_read",
            "agent_spawn",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        let filtered = filter_tools_by_depth(&tools, 1, 5);
        // Should keep: web_search, file_read, agent_spawn (not leaf)
        assert_eq!(filtered.len(), 3);
        assert!(filtered.contains(&"web_search".to_string()));
        assert!(filtered.contains(&"file_read".to_string()));
        assert!(filtered.contains(&"agent_spawn".to_string()));
    }

    #[test]
    fn test_leaf_depth_denies_spawn() {
        let tools: Vec<String> = vec!["agent_spawn", "agent_kill", "web_search", "file_read"]
            .into_iter()
            .map(String::from)
            .collect();
        // max_depth=5, depth=4 -> leaf (4 >= 5-1)
        let filtered = filter_tools_by_depth(&tools, 4, 5);
        assert_eq!(filtered.len(), 2);
        assert!(filtered.contains(&"web_search".to_string()));
        assert!(filtered.contains(&"file_read".to_string()));
    }

    #[test]
    fn test_preserves_non_denied() {
        let tools: Vec<String> = vec!["web_search", "file_read", "shell_exec", "memory_store"]
            .into_iter()
            .map(String::from)
            .collect();
        let filtered = filter_tools_by_depth(&tools, 3, 5);
        assert_eq!(filtered, tools); // None of these are denied
    }

    #[test]
    fn test_empty_list() {
        let tools: Vec<String> = vec![];
        let filtered = filter_tools_by_depth(&tools, 2, 5);
        assert!(filtered.is_empty());
    }

    #[test]
    fn test_unknown_tools_preserved() {
        let tools: Vec<String> = vec!["custom_tool", "mcp_github_create"]
            .into_iter()
            .map(String::from)
            .collect();
        let filtered = filter_tools_by_depth(&tools, 3, 5);
        assert_eq!(filtered.len(), 2);
    }

    // --- Subtask profiles ---

    fn every_builtin_tool() -> Vec<String> {
        crate::tool_runner::builtin_tool_definitions()
            .into_iter()
            .map(|t| t.name)
            .collect()
    }

    const PROFILES: [SubtaskProfile; 3] = [
        SubtaskProfile::Explore,
        SubtaskProfile::Research,
        SubtaskProfile::Worker,
    ];

    #[test]
    fn a_copy_never_gains_a_tool_its_parent_lacks() {
        let parents: Vec<Vec<String>> = vec![
            every_builtin_tool(),
            vec!["file_read".into(), "web_fetch".into(), "agent_send".into()],
            vec!["mcp_github_create".into(), "file_write".into()],
            vec![],
        ];
        for parent in &parents {
            for profile in PROFILES {
                for depth in 0..=3 {
                    let child = subtask_tools(profile, parent, depth);
                    for tool in &child {
                        assert!(
                            parent.iter().any(|p| p == tool),
                            "{profile:?} copy at depth {depth} gained {tool}"
                        );
                    }
                    check_subtask_subset(parent, &child)
                        .expect("the capability check agrees it is a subset");
                }
            }
        }
    }

    #[test]
    fn the_capability_check_refuses_a_tool_the_parent_lacks() {
        let parent: Vec<String> = vec!["file_read".into()];
        let child: Vec<String> = vec!["file_read".into(), "shell_exec".into()];
        assert!(check_subtask_subset(&parent, &child).is_err());
    }

    #[test]
    fn no_copy_holds_admin_shell_hand_or_container_tools() {
        let all = every_builtin_tool();
        for profile in PROFILES {
            for depth in 1..=2 {
                let child = subtask_tools(profile, &all, depth);
                for tool in &child {
                    assert!(!subtask_denied(tool), "{profile:?} holds {tool}");
                    assert!(!SUBAGENT_DENY_ALWAYS.contains(&tool.as_str()), "{tool}");
                    for prefix in ["hand_", "container_", "process_", "cron_", "schedule_"] {
                        assert!(!tool.starts_with(prefix), "{profile:?} holds {tool}");
                    }
                }
                assert!(!child.iter().any(|t| t == "shell_exec"));
            }
        }
    }

    #[test]
    fn a_worker_copy_of_the_ceo_gets_none_of_the_ceo_management_tools_that_change_things() {
        let mut ceo = every_builtin_tool();
        ceo.extend(CEO_MANAGEMENT_TOOLS.iter().map(|t| t.to_string()));
        let child = subtask_tools(SubtaskProfile::Worker, &ceo, 1);
        for tool in [
            "agent_spawn",
            "agent_set_model",
            "agent_skills_set",
            "provider_key_set",
            "skill_reload",
            "container_stop",
            "container_restart",
            "hand_activate",
            "system_audit",
            "task_post",
            "event_publish",
        ] {
            assert!(!child.iter().any(|t| t == tool), "worker copy holds {tool}");
        }
    }

    #[test]
    fn explore_is_read_only_and_research_adds_only_the_web() {
        let all = every_builtin_tool();
        let explore = subtask_tools(SubtaskProfile::Explore, &all, 1);
        for tool in ["file_write", "apply_patch", "memory_store", "web_fetch"] {
            assert!(!explore.iter().any(|t| t == tool), "explore holds {tool}");
        }
        assert!(explore.iter().any(|t| t == "file_read"));
        let research = subtask_tools(SubtaskProfile::Research, &all, 1);
        assert!(research.iter().any(|t| t == "web_fetch"));
        assert!(!research.iter().any(|t| t == "file_write"));
        for tool in &explore {
            assert!(research.contains(tool), "research lacks {tool}");
        }
    }

    #[test]
    fn only_a_worker_above_the_depth_cap_may_fork_again() {
        let all = every_builtin_tool();
        let can_fork = |tools: &[String]| {
            tools
                .iter()
                .any(|t| t == "agent_delegate" || t == "agent_send")
        };
        assert!(can_fork(&subtask_tools(SubtaskProfile::Worker, &all, 1)));
        assert!(!can_fork(&subtask_tools(
            SubtaskProfile::Worker,
            &all,
            MAX_SUBTASK_DEPTH
        )));
        assert!(!can_fork(&subtask_tools(SubtaskProfile::Explore, &all, 1)));
        assert!(!can_fork(&subtask_tools(SubtaskProfile::Research, &all, 1)));
    }

    #[test]
    fn profiles_parse_by_name() {
        assert_eq!(
            SubtaskProfile::parse("Explore"),
            Some(SubtaskProfile::Explore)
        );
        assert_eq!(
            SubtaskProfile::parse(" research "),
            Some(SubtaskProfile::Research)
        );
        assert_eq!(
            SubtaskProfile::parse("worker"),
            Some(SubtaskProfile::Worker)
        );
        assert_eq!(SubtaskProfile::parse("admin"), None);
        for p in PROFILES {
            assert_eq!(SubtaskProfile::parse(p.as_str()), Some(p));
        }
    }
}
