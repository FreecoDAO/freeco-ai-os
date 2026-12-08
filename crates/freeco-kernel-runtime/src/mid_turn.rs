//! Messages the owner sends while an agent is still answering.
//!
//! The dashboard used to hold such a message in the browser until the reply
//! ended: it waited for the whole run, and it was lost when the owner switched
//! screens or reloaded. Now it is handed to the server at once and kept here,
//! by conversation. The running turn picks it up at its next step -- after the
//! current tool call or model reply -- the way Claude Code does, so the agent
//! reads it while it is still working. What a run never picks up (it ended
//! first, or it does not go through the agent loop) is sent by the caller as
//! the next turn once the conversation is free.
//!
//! Kept in the daemon's memory, not in the browser: it survives switching
//! screens and reloads. A message taken into a turn is part of that
//! conversation and is saved with it.

use freeco_memory::session::Session;
use freeco_types::agent::{AgentId, SessionId};
use freeco_types::message::Message;
use serde::Serialize;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex};

/// One message waiting for the running turn of its conversation.
#[derive(Debug, Clone, Serialize)]
pub struct PendingMessage {
    /// Handle for cancelling it before it is taken.
    pub id: u64,
    /// The agent whose conversation it is for.
    pub agent_id: AgentId,
    /// The conversation it is for.
    pub session_id: SessionId,
    /// What the owner wrote.
    pub text: String,
    /// When it was sent (RFC 3339).
    pub sent_at: String,
}

static NEXT_ID: AtomicU64 = AtomicU64::new(1);
static PENDING: LazyLock<Mutex<HashMap<SessionId, Vec<PendingMessage>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn store() -> std::sync::MutexGuard<'static, HashMap<SessionId, Vec<PendingMessage>>> {
    PENDING.lock().unwrap_or_else(|e| e.into_inner())
}

/// Keep a message for the running turn of `session_id`. Returns it, with the
/// id that cancels it.
pub fn push(agent_id: AgentId, session_id: SessionId, text: &str) -> PendingMessage {
    let msg = PendingMessage {
        id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
        agent_id,
        session_id,
        text: text.to_string(),
        sent_at: chrono::Utc::now().to_rfc3339(),
    };
    store().entry(session_id).or_default().push(msg.clone());
    msg
}

/// Messages still waiting in a conversation, oldest first.
pub fn list(session_id: SessionId) -> Vec<PendingMessage> {
    store().get(&session_id).cloned().unwrap_or_default()
}

/// Remove one waiting message. `None` when the turn already took it (or it
/// was cancelled before).
pub fn take(session_id: SessionId, id: u64) -> Option<PendingMessage> {
    let mut map = store();
    let list = map.get_mut(&session_id)?;
    let pos = list.iter().position(|m| m.id == id)?;
    let msg = list.remove(pos);
    if list.is_empty() {
        map.remove(&session_id);
    }
    Some(msg)
}

/// Remove and return every waiting message of a conversation, oldest first.
pub fn drain(session_id: SessionId) -> Vec<PendingMessage> {
    store().remove(&session_id).unwrap_or_default()
}

/// Drop every waiting message for an agent, in all its conversations. A
/// paused agent must not be restarted by what was waiting for it.
pub fn clear_agent(agent_id: AgentId) -> usize {
    let mut map = store();
    let mut dropped = 0;
    map.retain(|_, list| {
        let before = list.len();
        list.retain(|m| m.agent_id != agent_id);
        dropped += before - list.len();
        !list.is_empty()
    });
    dropped
}

/// Called by the agent loop between steps: every message waiting for this
/// conversation goes into the turn as a user message, both into what the
/// model reads next and into the saved conversation. Returns how many.
///
/// Only call it where the last message is the user's side (tool results, a
/// continue prompt): a user message must not split an assistant tool call
/// from its results.
pub fn apply(session: &mut Session, messages: &mut Vec<Message>) -> usize {
    let waiting = drain(session.id);
    for m in &waiting {
        let msg = Message::user(m.text.clone());
        session.messages.push(msg.clone());
        messages.push(msg);
    }
    waiting.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session(agent: AgentId) -> Session {
        Session {
            id: SessionId::new(),
            agent_id: agent,
            messages: Vec::new(),
            context_window_tokens: 0,
            label: None,
        }
    }

    #[test]
    fn a_message_sent_mid_turn_reaches_the_running_loop() {
        let agent = AgentId::new();
        let mut s = session(agent);
        let mut llm = vec![Message::user("first")];
        push(agent, s.id, "also check the second file");
        assert_eq!(list(s.id).len(), 1);

        assert_eq!(apply(&mut s, &mut llm), 1);
        assert_eq!(llm.len(), 2);
        assert_eq!(llm[1].content.text_content(), "also check the second file");
        assert_eq!(s.messages.len(), 1, "it is saved with the conversation");
        // Taken once: nothing is left for a second step or a follow-up turn.
        assert!(list(s.id).is_empty());
        assert_eq!(apply(&mut s, &mut llm), 0);
    }

    #[test]
    fn a_taken_or_cancelled_message_is_not_sent_again() {
        let agent = AgentId::new();
        let sid = SessionId::new();
        let m = push(agent, sid, "hello");
        assert!(take(sid, m.id).is_some());
        assert!(take(sid, m.id).is_none());
    }

    #[test]
    fn pausing_an_agent_drops_only_its_waiting_messages() {
        let a = AgentId::new();
        let b = AgentId::new();
        let sa = SessionId::new();
        let sb = SessionId::new();
        push(a, sa, "for a");
        push(b, sb, "for b");
        assert_eq!(clear_agent(a), 1);
        assert!(list(sa).is_empty());
        assert_eq!(list(sb).len(), 1);
        drain(sb);
    }
}
