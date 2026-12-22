//! Execution approval manager — gates dangerous operations behind human approval.

use chrono::Utc;
use dashmap::DashMap;
use freeco_types::approval::{
    ApprovalDecision, ApprovalPolicy, ApprovalRequest, ApprovalResponse, RiskLevel,
    SESSION_GRANT_TTL_HOURS,
};
use serde::Serialize;
use std::collections::VecDeque;
use tracing::{debug, info, warn};
use uuid::Uuid;

/// Max pending requests per agent.
const MAX_PENDING_PER_AGENT: usize = 5;
/// Max recent approval records to retain for history and UI visibility.
const MAX_RECENT_APPROVALS: usize = 100;

/// Manages approval requests with oneshot channels for blocking resolution.
///
/// A turn that waits too long for an answer is parked: the agent loop stops
/// waiting, but the request stays open for the owner. A pending request
/// whose waiter is gone is "parked". When the agent asks for the same action
/// again it takes over the parked request instead of opening a second one,
/// and an answer given while nobody waited is kept for that next ask.
pub struct ApprovalManager {
    pending: DashMap<Uuid, PendingRequest>,
    recent: std::sync::Mutex<VecDeque<ApprovalRecord>>,
    policy: std::sync::RwLock<ApprovalPolicy>,
    /// Answers given to parked requests, waiting for the agent to ask again.
    late: std::sync::Mutex<Vec<LateDecision>>,
    /// The kernel's emergency stop: while engaged every request is denied,
    /// waits end, and nothing can be approved.
    estop: std::sync::OnceLock<std::sync::Arc<freeco_kernel_runtime::estop::EmergencyStop>>,
    /// The owner's "Allow for this conversation" answers. Held in memory
    /// only, so a restart clears every one of them; each also ends at a hard
    /// expiry, when its conversation ends, when its agent is stopped, or
    /// when the owner revokes it. Nothing is ever allowed globally.
    session_grants: std::sync::Mutex<Vec<SessionGrant>>,
}

/// One "Allow for this conversation" answer: this agent may run this tool
/// (narrowed to a command prefix for shell calls; empty means the whole
/// tool) without asking again, in this conversation only.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SessionGrant {
    pub id: Uuid,
    pub agent_id: String,
    pub session_id: String,
    pub tool_name: String,
    /// Command prefix for shell calls; empty for the whole tool.
    pub command_prefix: String,
    pub created_at: chrono::DateTime<Utc>,
    /// Hard limit: the allowance ends here even if the conversation goes on.
    pub expires_at: chrono::DateTime<Utc>,
    /// Who gave the allowance, when known.
    pub created_by: Option<String>,
}

impl SessionGrant {
    fn is_live(&self, now: chrono::DateTime<Utc>) -> bool {
        self.expires_at > now
    }

    fn covers(&self, agent_id: &str, session_id: &str, tool_name: &str, prefix: &str) -> bool {
        self.agent_id == agent_id
            && self.session_id == session_id
            && self.tool_name == tool_name
            && self.command_prefix == prefix
    }
}

/// An answer to a parked request.
struct LateDecision {
    request: ApprovalRequest,
    decision: ApprovalDecision,
}

/// When a request stops being valid: its own timeout after it was made.
fn expires_at(req: &ApprovalRequest) -> chrono::DateTime<Utc> {
    let secs = i64::try_from(req.timeout_secs).unwrap_or(i64::MAX);
    chrono::Duration::try_seconds(secs)
        .and_then(|d| req.requested_at.checked_add_signed(d))
        .unwrap_or(chrono::DateTime::<Utc>::MAX_UTC)
}

/// Two requests ask for the same action by the same agent in the same
/// conversation. An answer given in one conversation is never reused in
/// another.
fn same_action(a: &ApprovalRequest, b: &ApprovalRequest) -> bool {
    a.agent_id == b.agent_id
        && a.session_id == b.session_id
        && a.tool_name == b.tool_name
        && a.action_summary == b.action_summary
}

struct PendingRequest {
    request: ApprovalRequest,
    sender: tokio::sync::oneshot::Sender<ApprovalDecision>,
}

#[derive(Debug, Clone)]
pub struct ApprovalRecord {
    pub request: ApprovalRequest,
    pub decision: ApprovalDecision,
    pub decided_at: chrono::DateTime<Utc>,
    pub decided_by: Option<String>,
}

impl ApprovalManager {
    pub fn new(policy: ApprovalPolicy) -> Self {
        Self {
            pending: DashMap::new(),
            recent: std::sync::Mutex::new(VecDeque::new()),
            policy: std::sync::RwLock::new(policy),
            late: std::sync::Mutex::new(Vec::new()),
            estop: std::sync::OnceLock::new(),
            session_grants: std::sync::Mutex::new(Vec::new()),
        }
    }

    /// Tie the manager to the kernel's emergency stop. The first call wins.
    pub fn set_emergency_stop(
        &self,
        latch: std::sync::Arc<freeco_kernel_runtime::estop::EmergencyStop>,
    ) {
        let _ = self.estop.set(latch);
    }

    /// Whether the emergency stop is engaged.
    fn halted(&self) -> bool {
        self.estop.get().is_some_and(|l| l.is_engaged())
    }

    /// Check if a tool requires approval based on current policy.
    pub fn requires_approval(&self, tool_name: &str) -> bool {
        let policy = self.policy.read().unwrap_or_else(|e| e.into_inner());
        policy.require_approval.iter().any(|t| t == tool_name)
    }

    /// Submit an approval request. Returns a future that resolves when approved/denied/timed out.
    pub async fn request_approval(&self, req: ApprovalRequest) -> ApprovalDecision {
        // Emergency stop: nothing is asked, nothing is approved.
        if self.halted() {
            warn!(agent_id = %req.agent_id, tool = %req.tool_name, "Approval denied: emergency stop engaged");
            return ApprovalDecision::Denied;
        }
        self.prune_parked();

        // The owner already answered this while the turn was parked.
        if let Some(decision) = self.take_late_decision(&req) {
            info!(agent_id = %req.agent_id, tool = %req.tool_name, ?decision, "Using the answer given while parked");
            return decision;
        }

        let (tx, rx) = tokio::sync::oneshot::channel();

        // The same action is still open from a parked turn: wait on that
        // request rather than showing the owner a second one.
        let parked_id = self
            .pending
            .iter()
            .find(|r| r.value().sender.is_closed() && same_action(&r.value().request, &req))
            .map(|r| *r.key());
        let mut tx = Some(tx);
        let mut adopted = None;
        if let Some(pid) = parked_id {
            if let Some(mut entry) = self.pending.get_mut(&pid) {
                if let Some(sender) = tx.take() {
                    entry.sender = sender;
                }
                let left = (expires_at(&entry.request) - Utc::now())
                    .to_std()
                    .unwrap_or_default();
                adopted = Some((pid, left, entry.request.clone()));
            }
        }

        let (id, timeout, req_for_timeout) = match (adopted, tx) {
            (Some(found), _) => {
                info!(request_id = %found.0, "Waiting again on a parked approval request");
                found
            }
            (None, None) => return ApprovalDecision::Denied,
            (None, Some(tx)) => {
                // Check per-agent pending limit. Parked requests do not count:
                // nobody is held up by them, and they expire on their own.
                let agent_pending = self
                    .pending
                    .iter()
                    .filter(|r| {
                        r.value().request.agent_id == req.agent_id && !r.value().sender.is_closed()
                    })
                    .count();
                if agent_pending >= MAX_PENDING_PER_AGENT {
                    warn!(agent_id = %req.agent_id, "Approval request rejected: too many pending");
                    return ApprovalDecision::Denied;
                }
                let timeout = std::time::Duration::from_secs(req.timeout_secs);
                let id = req.id;
                let req_for_timeout = req.clone();
                self.pending.insert(
                    id,
                    PendingRequest {
                        request: req,
                        sender: tx,
                    },
                );
                (id, timeout, req_for_timeout)
            }
        };

        info!(request_id = %id, "Approval request submitted, waiting for resolution");

        // The wait also ends when the emergency stop is engaged.
        let token = self.estop.get().map(|l| l.token());
        let halted = async {
            match &token {
                Some(t) => t.cancelled().await,
                None => std::future::pending::<()>().await,
            }
        };
        let waited = tokio::select! {
            biased;
            _ = halted => None,
            r = tokio::time::timeout(timeout, rx) => Some(r),
        };
        let Some(waited) = waited else {
            let request = self
                .pending
                .remove(&id)
                .map(|(_, pending)| pending.request)
                .unwrap_or(req_for_timeout);
            self.push_recent(request, ApprovalDecision::Denied, None, Utc::now());
            warn!(request_id = %id, "Approval request denied: emergency stop engaged");
            return ApprovalDecision::Denied;
        };
        match waited {
            Ok(Ok(decision)) => {
                // An approval that raced the stop does not count.
                if self.halted() {
                    return ApprovalDecision::Denied;
                }
                debug!(request_id = %id, ?decision, "Approval resolved");
                decision
            }
            _ => {
                let request = self
                    .pending
                    .remove(&id)
                    .map(|(_, pending)| pending.request)
                    .unwrap_or(req_for_timeout);
                self.push_recent(request, ApprovalDecision::TimedOut, None, Utc::now());
                warn!(request_id = %id, "Approval request timed out");
                ApprovalDecision::TimedOut
            }
        }
    }

    /// Resolve a pending request (called by API/UI).
    pub fn resolve(
        &self,
        request_id: Uuid,
        decision: ApprovalDecision,
        decided_by: Option<String>,
    ) -> Result<ApprovalResponse, String> {
        if decision == ApprovalDecision::Approved && self.halted() {
            return Err(
                "The emergency stop is engaged: nothing can be approved until the system is resumed."
                    .to_string(),
            );
        }
        match self.pending.remove(&request_id) {
            Some((_, pending)) => {
                let response = ApprovalResponse {
                    request_id,
                    decision,
                    decided_at: Utc::now(),
                    decided_by,
                };
                self.push_recent(
                    pending.request.clone(),
                    decision,
                    response.decided_by.clone(),
                    response.decided_at,
                );
                // Send the decision to the waiting agent. When nobody waits
                // (the turn was parked), keep it for the agent's next ask.
                if pending.sender.send(decision).is_err() {
                    self.late
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push(LateDecision {
                            request: pending.request,
                            decision,
                        });
                }
                info!(request_id = %request_id, ?decision, "Approval request resolved");
                Ok(response)
            }
            None => Err(format!("No pending approval request with id {request_id}")),
        }
    }

    /// List all pending requests (for API/dashboard display).
    pub fn list_pending(&self) -> Vec<ApprovalRequest> {
        self.prune_parked();
        self.pending
            .iter()
            .map(|r| r.value().request.clone())
            .collect()
    }

    /// One pending request, if it is still waiting.
    pub fn pending_request(&self, request_id: Uuid) -> Option<ApprovalRequest> {
        self.pending
            .get(&request_id)
            .map(|r| r.value().request.clone())
    }

    /// List recent non-pending approvals, newest first.
    pub fn list_recent(&self, limit: usize) -> Vec<ApprovalRecord> {
        let recent = self.recent.lock().unwrap_or_else(|e| e.into_inner());
        recent.iter().take(limit).cloned().collect()
    }

    /// Number of pending requests.
    pub fn pending_count(&self) -> usize {
        self.pending.len()
    }

    /// Update the approval policy (for hot-reload).
    pub fn update_policy(&self, policy: ApprovalPolicy) {
        *self.policy.write().unwrap_or_else(|e| e.into_inner()) = policy;
    }

    /// Get a copy of the current policy.
    pub fn policy(&self) -> ApprovalPolicy {
        self.policy
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    // -----------------------------------------------------------------------
    // "Allow for this conversation" allowances
    // -----------------------------------------------------------------------

    fn grants_lock(&self) -> std::sync::MutexGuard<'_, Vec<SessionGrant>> {
        self.session_grants
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    /// Allow this agent to use this tool and prefix without asking again in
    /// this conversation, until the hard expiry. Allowing the same thing
    /// again returns the allowance that already exists, with its original
    /// expiry: a repeat click never extends it.
    pub fn grant_session(
        &self,
        agent_id: &str,
        session_id: &str,
        tool_name: &str,
        command_prefix: &str,
        created_by: Option<String>,
    ) -> SessionGrant {
        let now = Utc::now();
        let mut grants = self.grants_lock();
        grants.retain(|g| g.is_live(now));
        if let Some(existing) = grants
            .iter()
            .find(|g| g.covers(agent_id, session_id, tool_name, command_prefix))
        {
            return existing.clone();
        }
        let grant = SessionGrant {
            id: Uuid::new_v4(),
            agent_id: agent_id.to_string(),
            session_id: session_id.to_string(),
            tool_name: tool_name.to_string(),
            command_prefix: command_prefix.to_string(),
            created_at: now,
            expires_at: now + chrono::Duration::hours(SESSION_GRANT_TTL_HOURS),
            created_by,
        };
        grants.push(grant.clone());
        info!(
            agent_id,
            session_id,
            tool = tool_name,
            prefix = command_prefix,
            "Allowed for this conversation"
        );
        grant
    }

    /// Whether a live allowance covers this agent, conversation, tool and
    /// exact prefix. Always `false` while the emergency stop is engaged.
    pub fn has_session_grant(
        &self,
        agent_id: &str,
        session_id: &str,
        tool_name: &str,
        command_prefix: &str,
    ) -> bool {
        if self.halted() {
            return false;
        }
        let now = Utc::now();
        self.grants_lock()
            .iter()
            .any(|g| g.is_live(now) && g.covers(agent_id, session_id, tool_name, command_prefix))
    }

    /// Every live allowance, newest first.
    pub fn list_session_grants(&self) -> Vec<SessionGrant> {
        let now = Utc::now();
        let mut grants = self.grants_lock();
        grants.retain(|g| g.is_live(now));
        let mut out = grants.clone();
        out.sort_by_key(|g| std::cmp::Reverse(g.created_at));
        out
    }

    /// Revoke one allowance. Returns it, or `None` when there was none.
    pub fn revoke_grant(&self, id: Uuid) -> Option<SessionGrant> {
        let mut grants = self.grants_lock();
        let idx = grants.iter().position(|g| g.id == id)?;
        Some(grants.remove(idx))
    }

    /// Revoke every allowance matching both filters (`None` matches any).
    /// Returns what was revoked.
    pub fn revoke_matching(
        &self,
        agent_id: Option<&str>,
        session_id: Option<&str>,
    ) -> Vec<SessionGrant> {
        let mut grants = self.grants_lock();
        let (gone, kept): (Vec<_>, Vec<_>) = grants.drain(..).partition(|g| {
            agent_id.is_none_or(|a| g.agent_id == a) && session_id.is_none_or(|s| g.session_id == s)
        });
        *grants = kept;
        gone
    }

    /// Revoke every allowance given in this conversation.
    pub fn revoke_session(&self, session_id: &str) -> Vec<SessionGrant> {
        self.revoke_matching(None, Some(session_id))
    }

    /// Revoke every allowance held by this agent, in any conversation.
    pub fn revoke_agent(&self, agent_id: &str) -> Vec<SessionGrant> {
        self.revoke_matching(Some(agent_id), None)
    }

    /// Revoke every allowance.
    pub fn revoke_all(&self) -> Vec<SessionGrant> {
        self.revoke_matching(None, None)
    }

    /// Classify the risk level of a tool invocation.
    pub fn classify_risk(tool_name: &str) -> RiskLevel {
        match tool_name {
            "shell_exec" => RiskLevel::Critical,
            "browser_run_js" => RiskLevel::High,
            "file_write" | "file_delete" | "skill_install_github" => RiskLevel::High,
            "web_fetch" | "browser_navigate" => RiskLevel::Medium,
            _ => RiskLevel::Low,
        }
    }

    /// Drop parked requests and kept answers once their own timeout has
    /// passed. A waiting request times out by itself; a parked one has
    /// nobody left to time it out.
    fn prune_parked(&self) {
        let now = Utc::now();
        let expired: Vec<Uuid> = self
            .pending
            .iter()
            .filter(|r| r.value().sender.is_closed() && expires_at(&r.value().request) <= now)
            .map(|r| *r.key())
            .collect();
        for id in expired {
            if let Some((_, pending)) = self.pending.remove_if(&id, |_, p| p.sender.is_closed()) {
                self.push_recent(pending.request, ApprovalDecision::TimedOut, None, now);
            }
        }
        self.late
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|l| expires_at(&l.request) > now);
    }

    /// Take the answer given to a parked request for the same action.
    fn take_late_decision(&self, req: &ApprovalRequest) -> Option<ApprovalDecision> {
        let mut late = self.late.lock().unwrap_or_else(|e| e.into_inner());
        let idx = late.iter().position(|l| same_action(&l.request, req))?;
        Some(late.remove(idx).decision)
    }

    fn push_recent(
        &self,
        request: ApprovalRequest,
        decision: ApprovalDecision,
        decided_by: Option<String>,
        decided_at: chrono::DateTime<Utc>,
    ) {
        let mut recent = self.recent.lock().unwrap_or_else(|e| e.into_inner());
        recent.push_front(ApprovalRecord {
            request,
            decision,
            decided_at,
            decided_by,
        });
        while recent.len() > MAX_RECENT_APPROVALS {
            recent.pop_back();
        }
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use freeco_types::approval::ApprovalPolicy;
    use std::sync::Arc;

    fn default_manager() -> ApprovalManager {
        ApprovalManager::new(ApprovalPolicy::default())
    }

    fn make_request(agent_id: &str, tool_name: &str, timeout_secs: u64) -> ApprovalRequest {
        ApprovalRequest {
            id: Uuid::new_v4(),
            agent_id: agent_id.to_string(),
            tool_name: tool_name.to_string(),
            description: "test operation".to_string(),
            action_summary: "test action".to_string(),
            aim: "verify the approval flow end to end".to_string(),
            consequences: "nothing outside the test harness is affected".to_string(),
            reversible: Some(true),
            risk_level: RiskLevel::High,
            requested_at: Utc::now(),
            timeout_secs,
            remember_prefix: None,
            session_id: None,
        }
    }

    // -----------------------------------------------------------------------
    // requires_approval
    // -----------------------------------------------------------------------

    #[test]
    fn test_requires_approval_default() {
        let mgr = default_manager();
        assert!(mgr.requires_approval("shell_exec"));
        assert!(mgr.requires_approval("browser_run_js"));
        assert!(mgr.requires_approval("channel_send"));
        assert!(!mgr.requires_approval("browser_read_page"));
        assert!(!mgr.requires_approval("file_read"));
    }

    #[test]
    fn test_browser_run_js_is_high_risk() {
        assert_eq!(
            ApprovalManager::classify_risk("browser_run_js"),
            RiskLevel::High
        );
    }

    #[test]
    fn test_requires_approval_custom_policy() {
        let policy = ApprovalPolicy {
            require_approval: vec!["file_write".to_string(), "file_delete".to_string()],
            timeout_secs: 30,
            auto_approve: false,
        };
        let mgr = ApprovalManager::new(policy);
        assert!(mgr.requires_approval("file_write"));
        assert!(mgr.requires_approval("file_delete"));
        assert!(!mgr.requires_approval("shell_exec"));
        assert!(!mgr.requires_approval("file_read"));
    }

    // -----------------------------------------------------------------------
    // classify_risk
    // -----------------------------------------------------------------------

    #[test]
    fn test_classify_risk() {
        assert_eq!(
            ApprovalManager::classify_risk("shell_exec"),
            RiskLevel::Critical
        );
        assert_eq!(
            ApprovalManager::classify_risk("file_write"),
            RiskLevel::High
        );
        assert_eq!(
            ApprovalManager::classify_risk("file_delete"),
            RiskLevel::High
        );
        assert_eq!(
            ApprovalManager::classify_risk("skill_install_github"),
            RiskLevel::High
        );
        assert_eq!(
            ApprovalManager::classify_risk("web_fetch"),
            RiskLevel::Medium
        );
        assert_eq!(
            ApprovalManager::classify_risk("browser_navigate"),
            RiskLevel::Medium
        );
        assert_eq!(ApprovalManager::classify_risk("file_read"), RiskLevel::Low);
        assert_eq!(
            ApprovalManager::classify_risk("unknown_tool"),
            RiskLevel::Low
        );
    }

    // -----------------------------------------------------------------------
    // resolve nonexistent
    // -----------------------------------------------------------------------

    #[test]
    fn test_resolve_nonexistent() {
        let mgr = default_manager();
        let result = mgr.resolve(Uuid::new_v4(), ApprovalDecision::Approved, None);
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("No pending approval request"));
    }

    // -----------------------------------------------------------------------
    // list_pending empty
    // -----------------------------------------------------------------------

    #[test]
    fn test_list_pending_empty() {
        let mgr = default_manager();
        assert!(mgr.list_pending().is_empty());
        assert!(mgr.list_recent(10).is_empty());
    }

    // -----------------------------------------------------------------------
    // update_policy
    // -----------------------------------------------------------------------

    #[test]
    fn test_update_policy() {
        let mgr = default_manager();
        assert!(mgr.requires_approval("shell_exec"));
        assert!(!mgr.requires_approval("file_write"));

        let new_policy = ApprovalPolicy {
            require_approval: vec!["file_write".to_string()],
            timeout_secs: 120,
            auto_approve: false,
        };
        mgr.update_policy(new_policy);

        assert!(!mgr.requires_approval("shell_exec"));
        assert!(mgr.requires_approval("file_write"));

        let policy = mgr.policy();
        assert_eq!(policy.timeout_secs, 120);
    }

    // -----------------------------------------------------------------------
    // pending_count
    // -----------------------------------------------------------------------

    #[test]
    fn test_pending_count() {
        let mgr = default_manager();
        assert_eq!(mgr.pending_count(), 0);
    }

    // -----------------------------------------------------------------------
    // request_approval — timeout
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn test_request_approval_timeout() {
        let mgr = Arc::new(default_manager());
        let req = make_request("agent-1", "shell_exec", 10);
        let decision = mgr.request_approval(req).await;
        assert_eq!(decision, ApprovalDecision::TimedOut);
        // After timeout, pending map should be cleaned up
        assert_eq!(mgr.pending_count(), 0);
        let recent = mgr.list_recent(10);
        assert_eq!(recent.len(), 1);
        assert_eq!(recent[0].decision, ApprovalDecision::TimedOut);
        assert_eq!(recent[0].request.tool_name, "shell_exec");
    }

    // -----------------------------------------------------------------------
    // request_approval — approve
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn test_request_approval_approve() {
        let mgr = Arc::new(default_manager());
        let req = make_request("agent-1", "shell_exec", 60);
        let request_id = req.id;

        let mgr2 = Arc::clone(&mgr);
        tokio::spawn(async move {
            // Small delay to let the request register
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            let result = mgr2.resolve(
                request_id,
                ApprovalDecision::Approved,
                Some("admin".to_string()),
            );
            assert!(result.is_ok());
            let resp = result.unwrap();
            assert_eq!(resp.decision, ApprovalDecision::Approved);
            assert_eq!(resp.decided_by, Some("admin".to_string()));
        });

        let decision = mgr.request_approval(req).await;
        assert_eq!(decision, ApprovalDecision::Approved);
        let recent = mgr.list_recent(10);
        assert_eq!(recent.len(), 1);
        assert_eq!(recent[0].decision, ApprovalDecision::Approved);
        assert_eq!(recent[0].decided_by.as_deref(), Some("admin"));
    }

    // -----------------------------------------------------------------------
    // request_approval — deny
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn test_request_approval_deny() {
        let mgr = Arc::new(default_manager());
        let req = make_request("agent-1", "shell_exec", 60);
        let request_id = req.id;

        let mgr2 = Arc::clone(&mgr);
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            let result = mgr2.resolve(request_id, ApprovalDecision::Denied, None);
            assert!(result.is_ok());
        });

        let decision = mgr.request_approval(req).await;
        assert_eq!(decision, ApprovalDecision::Denied);
        let recent = mgr.list_recent(10);
        assert_eq!(recent.len(), 1);
        assert_eq!(recent[0].decision, ApprovalDecision::Denied);
    }

    // -----------------------------------------------------------------------
    // max pending per agent
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn test_max_pending_per_agent() {
        let mgr = Arc::new(default_manager());

        // Fill up 5 pending requests for agent-1 (they will all be waiting)
        let mut ids = Vec::new();
        for _ in 0..MAX_PENDING_PER_AGENT {
            let req = make_request("agent-1", "shell_exec", 300);
            ids.push(req.id);
            let mgr_clone = Arc::clone(&mgr);
            tokio::spawn(async move {
                mgr_clone.request_approval(req).await;
            });
        }

        // Give spawned tasks time to register
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert_eq!(mgr.pending_count(), MAX_PENDING_PER_AGENT);

        // 6th request for the same agent should be immediately denied
        let req6 = make_request("agent-1", "shell_exec", 300);
        let decision = mgr.request_approval(req6).await;
        assert_eq!(decision, ApprovalDecision::Denied);

        // A different agent should still be able to submit
        let req_other = make_request("agent-2", "shell_exec", 300);
        let other_id = req_other.id;
        let mgr2 = Arc::clone(&mgr);
        tokio::spawn(async move {
            mgr2.request_approval(req_other).await;
        });
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        assert_eq!(mgr.pending_count(), MAX_PENDING_PER_AGENT + 1);

        // Cleanup: resolve all pending to avoid hanging tasks
        for id in &ids {
            let _ = mgr.resolve(*id, ApprovalDecision::Denied, None);
        }
        let _ = mgr.resolve(other_id, ApprovalDecision::Denied, None);
    }

    // -----------------------------------------------------------------------
    // policy defaults
    // -----------------------------------------------------------------------

    #[test]
    fn test_policy_defaults() {
        let mgr = default_manager();
        let policy = mgr.policy();
        assert_eq!(
            policy.require_approval,
            vec![
                "shell_exec".to_string(),
                "browser_run_js".to_string(),
                "channel_send".to_string()
            ]
        );
        // Four hours, not sixty seconds. A minute was long enough only if the
        // user happened to be watching the screen at that moment; otherwise
        // the request auto-denied before it was ever seen, and the agent
        // reported a refusal the user never made. Deliberate -- if this drops
        // back to a value measured in seconds, that is a regression.
        assert_eq!(
            policy.timeout_secs,
            freeco_types::assistant_rights::ASSISTANT_APPROVAL_TIMEOUT_SECS
        );
        assert!(
            policy.timeout_secs >= 3600,
            "an approval must outlive a coffee break"
        );
    }

    // -----------------------------------------------------------------------
    // parked turns
    // -----------------------------------------------------------------------

    /// Stop waiting the way the agent loop does when it parks a turn.
    async fn park(mgr: &ApprovalManager, req: ApprovalRequest) {
        let waited = tokio::time::timeout(
            std::time::Duration::from_millis(20),
            mgr.request_approval(req),
        )
        .await;
        assert!(waited.is_err(), "the request should still be open");
    }

    #[tokio::test]
    async fn a_parked_request_stays_open_and_its_late_answer_is_used() {
        let mgr = default_manager();
        park(&mgr, make_request("agent-1", "shell_exec", 300)).await;

        let pending = mgr.list_pending();
        assert_eq!(pending.len(), 1, "the owner still sees the request");
        mgr.resolve(pending[0].id, ApprovalDecision::Approved, None)
            .unwrap();

        // The agent asks again for the same action and gets the answer at once.
        let again = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            mgr.request_approval(make_request("agent-1", "shell_exec", 300)),
        )
        .await
        .expect("no new wait");
        assert_eq!(again, ApprovalDecision::Approved);

        // The answer is used once.
        park(&mgr, make_request("agent-1", "shell_exec", 300)).await;
        assert_eq!(mgr.list_pending().len(), 1);
    }

    #[tokio::test]
    async fn asking_again_takes_over_the_parked_request() {
        let mgr = Arc::new(default_manager());
        park(&mgr, make_request("agent-1", "shell_exec", 300)).await;
        let parked_id = mgr.list_pending()[0].id;

        let waiter = {
            let mgr = Arc::clone(&mgr);
            tokio::spawn(async move {
                mgr.request_approval(make_request("agent-1", "shell_exec", 300))
                    .await
            })
        };
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;

        let pending = mgr.list_pending();
        assert_eq!(pending.len(), 1, "no second card for the same action");
        assert_eq!(pending[0].id, parked_id);

        mgr.resolve(parked_id, ApprovalDecision::Denied, None)
            .unwrap();
        assert_eq!(waiter.await.unwrap(), ApprovalDecision::Denied);
    }

    #[tokio::test]
    async fn parked_requests_do_not_fill_the_pending_limit() {
        let mgr = Arc::new(default_manager());
        for n in 0..MAX_PENDING_PER_AGENT {
            let mut req = make_request("agent-1", "shell_exec", 300);
            req.action_summary = format!("action {n}");
            park(&mgr, req).await;
        }

        let waiter = {
            let mgr = Arc::clone(&mgr);
            tokio::spawn(async move {
                mgr.request_approval(make_request("agent-1", "shell_exec", 300))
                    .await
            })
        };
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        let fresh = mgr
            .list_pending()
            .into_iter()
            .find(|r| r.action_summary == "test action")
            .expect("the new request was accepted");
        mgr.resolve(fresh.id, ApprovalDecision::Approved, None)
            .unwrap();
        assert_eq!(waiter.await.unwrap(), ApprovalDecision::Approved);
    }

    #[tokio::test]
    async fn a_parked_request_expires_at_its_own_timeout() {
        let mgr = default_manager();
        let mut req = make_request("agent-1", "shell_exec", 60);
        req.requested_at = Utc::now() - chrono::Duration::try_seconds(120).unwrap();
        park(&mgr, req).await;

        assert!(mgr.list_pending().is_empty());
        let recent = mgr.list_recent(1);
        assert_eq!(recent[0].decision, ApprovalDecision::TimedOut);
    }

    // -----------------------------------------------------------------------
    // emergency stop
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn emergency_stop_denies_new_requests() {
        let mgr = default_manager();
        let latch = Arc::new(freeco_kernel_runtime::estop::EmergencyStop::in_memory());
        mgr.set_emergency_stop(Arc::clone(&latch));
        latch.engage("test", "stop").unwrap();
        let decision = mgr
            .request_approval(make_request("agent-1", "shell_exec", 60))
            .await;
        assert_eq!(decision, ApprovalDecision::Denied);
        assert!(mgr.list_pending().is_empty());
    }

    #[tokio::test]
    async fn emergency_stop_ends_a_waiting_request_and_blocks_approval() {
        let mgr = Arc::new(default_manager());
        let latch = Arc::new(freeco_kernel_runtime::estop::EmergencyStop::in_memory());
        mgr.set_emergency_stop(Arc::clone(&latch));
        let req = make_request("agent-1", "shell_exec", 60);
        let id = req.id;
        let m2 = Arc::clone(&mgr);
        let waiter = tokio::spawn(async move { m2.request_approval(req).await });
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        latch.engage("test", "stop").unwrap();
        // Approving while stopped is refused: the tool does not run.
        assert!(mgr.resolve(id, ApprovalDecision::Approved, None).is_err());
        let decision = tokio::time::timeout(std::time::Duration::from_secs(1), waiter)
            .await
            .expect("the wait ends within a second")
            .unwrap();
        assert_eq!(decision, ApprovalDecision::Denied);
    }

    // -----------------------------------------------------------------------
    // "Allow for this conversation" allowances
    // -----------------------------------------------------------------------

    #[test]
    fn an_allowance_covers_its_agent_session_tool_and_prefix_only() {
        let mgr = default_manager();
        mgr.grant_session("agent-1", "s1", "shell_exec", "git log", Some("api".into()));
        assert!(mgr.has_session_grant("agent-1", "s1", "shell_exec", "git log"));
        assert!(!mgr.has_session_grant("agent-1", "s2", "shell_exec", "git log"));
        assert!(!mgr.has_session_grant("agent-2", "s1", "shell_exec", "git log"));
        assert!(!mgr.has_session_grant("agent-1", "s1", "shell_exec", "git push"));
        assert!(!mgr.has_session_grant("agent-1", "s1", "file_write", "git log"));
    }

    #[test]
    fn an_allowance_has_a_hard_expiry_that_a_repeat_does_not_extend() {
        let mgr = default_manager();
        let g = mgr.grant_session("agent-1", "s1", "shell_exec", "git log", None);
        let hours = (g.expires_at - g.created_at).num_hours();
        assert_eq!(hours, SESSION_GRANT_TTL_HOURS);
        let again = mgr.grant_session("agent-1", "s1", "shell_exec", "git log", None);
        assert_eq!(again, g, "a repeat returns the same allowance");
        assert_eq!(mgr.list_session_grants().len(), 1);

        // Past its expiry it no longer counts and is no longer listed.
        mgr.grants_lock()[0].expires_at = Utc::now() - chrono::Duration::seconds(1);
        assert!(!mgr.has_session_grant("agent-1", "s1", "shell_exec", "git log"));
        assert!(mgr.list_session_grants().is_empty());
    }

    #[test]
    fn allowances_can_be_revoked_one_by_session_by_agent_or_all() {
        let mgr = default_manager();
        let one = mgr.grant_session("a1", "s1", "shell_exec", "git log", None);
        mgr.grant_session("a1", "s1", "web_fetch", "", None);
        mgr.grant_session("a1", "s2", "shell_exec", "git log", None);
        mgr.grant_session("a2", "s3", "shell_exec", "git log", None);
        mgr.grant_session("a3", "s4", "shell_exec", "git log", None);

        assert_eq!(mgr.revoke_grant(one.id), Some(one.clone()));
        assert_eq!(mgr.revoke_grant(one.id), None, "already gone");
        assert!(!mgr.has_session_grant("a1", "s1", "shell_exec", "git log"));

        assert_eq!(mgr.revoke_session("s1").len(), 1);
        assert_eq!(mgr.revoke_agent("a1").len(), 1);
        assert_eq!(mgr.revoke_matching(Some("a2"), Some("other")).len(), 0);
        assert_eq!(mgr.revoke_matching(Some("a2"), Some("s3")).len(), 1);
        assert_eq!(mgr.list_session_grants().len(), 1);
        assert_eq!(mgr.revoke_all().len(), 1);
        assert!(mgr.list_session_grants().is_empty());
    }

    /// Allowances are never written anywhere: a new manager (a restart)
    /// starts with none.
    #[test]
    fn a_restart_starts_with_no_allowances() {
        let mgr = default_manager();
        mgr.grant_session("agent-1", "s1", "shell_exec", "git log", None);
        drop(mgr);
        let restarted = default_manager();
        assert!(restarted.list_session_grants().is_empty());
        assert!(!restarted.has_session_grant("agent-1", "s1", "shell_exec", "git log"));
    }

    #[test]
    fn the_emergency_stop_suspends_allowances() {
        let mgr = default_manager();
        let latch = Arc::new(freeco_kernel_runtime::estop::EmergencyStop::in_memory());
        mgr.set_emergency_stop(Arc::clone(&latch));
        mgr.grant_session("agent-1", "s1", "shell_exec", "git log", None);
        latch.engage("test", "stop").unwrap();
        assert!(!mgr.has_session_grant("agent-1", "s1", "shell_exec", "git log"));
    }

    /// An answer given to a parked request in one conversation is not used
    /// by the same agent asking the same thing in another conversation.
    #[tokio::test]
    async fn a_late_answer_stays_in_its_own_conversation() {
        let mgr = default_manager();
        let mut req = make_request("agent-1", "shell_exec", 300);
        req.session_id = Some("s1".into());
        park(&mgr, req).await;
        let pending = mgr.list_pending();
        mgr.resolve(pending[0].id, ApprovalDecision::Approved, None)
            .unwrap();

        let mut other = make_request("agent-1", "shell_exec", 300);
        other.session_id = Some("s2".into());
        park(&mgr, other).await;
        assert_eq!(
            mgr.list_pending().len(),
            1,
            "the other conversation is asked itself"
        );

        let mut same = make_request("agent-1", "shell_exec", 300);
        same.session_id = Some("s1".into());
        let again = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            mgr.request_approval(same),
        )
        .await
        .expect("no new wait");
        assert_eq!(again, ApprovalDecision::Approved);
    }
}
