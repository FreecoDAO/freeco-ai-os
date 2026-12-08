//! Permission grants: the owner's remembered "Always allow" answers.
//!
//! A grant says that one agent may use one tool without being asked again.
//! For a shell call it is narrowed to a command prefix (`git log`), so
//! allowing `git log` once does not allow `git push`. An empty prefix covers
//! the whole tool. The deny list is applied by the caller before a grant is
//! looked up or stored: a grant can never widen it.

use chrono::Utc;
use freeco_types::error::{FreecoError, FreecoResult};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::sync::{Arc, Mutex};

/// One remembered answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermissionGrant {
    pub id: String,
    pub agent_id: String,
    pub tool_name: String,
    /// Command prefix for shell calls; empty for the whole tool.
    pub command_prefix: String,
    pub created_at: String,
    /// Who clicked "Always allow", when known.
    pub created_by: Option<String>,
}

/// Grant store backed by the shared SQLite connection.
#[derive(Clone)]
pub struct GrantStore {
    conn: Arc<Mutex<Connection>>,
}

impl GrantStore {
    pub fn new(conn: Arc<Mutex<Connection>>) -> Self {
        Self { conn }
    }

    fn lock(&self) -> FreecoResult<std::sync::MutexGuard<'_, Connection>> {
        self.conn
            .lock()
            .map_err(|e| FreecoError::Internal(e.to_string()))
    }

    /// Store a grant. Storing the same agent, tool and prefix again returns
    /// the grant that already exists.
    pub fn add(
        &self,
        agent_id: &str,
        tool_name: &str,
        command_prefix: &str,
        created_by: Option<&str>,
    ) -> FreecoResult<PermissionGrant> {
        let conn = self.lock()?;
        let id = uuid::Uuid::new_v4().to_string();
        let now = Utc::now().to_rfc3339();
        conn.execute(
            "INSERT OR IGNORE INTO permission_grants \
             (id, agent_id, tool_name, command_prefix, created_at, created_by) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![id, agent_id, tool_name, command_prefix, now, created_by],
        )
        .map_err(|e| FreecoError::Memory(e.to_string()))?;
        conn.query_row(
            "SELECT id, agent_id, tool_name, command_prefix, created_at, created_by \
             FROM permission_grants \
             WHERE agent_id = ?1 AND tool_name = ?2 AND command_prefix = ?3",
            params![agent_id, tool_name, command_prefix],
            row_to_grant,
        )
        .map_err(|e| FreecoError::Memory(e.to_string()))
    }

    /// Whether this agent holds a grant for this tool and exact prefix.
    pub fn has(&self, agent_id: &str, tool_name: &str, command_prefix: &str) -> bool {
        let Ok(conn) = self.lock() else {
            return false;
        };
        conn.query_row(
            "SELECT 1 FROM permission_grants \
             WHERE agent_id = ?1 AND tool_name = ?2 AND command_prefix = ?3",
            params![agent_id, tool_name, command_prefix],
            |_| Ok(()),
        )
        .optional()
        .ok()
        .flatten()
        .is_some()
    }

    /// Every grant, newest first.
    pub fn list(&self) -> FreecoResult<Vec<PermissionGrant>> {
        let conn = self.lock()?;
        let mut stmt = conn
            .prepare(
                "SELECT id, agent_id, tool_name, command_prefix, created_at, created_by \
                 FROM permission_grants ORDER BY created_at DESC",
            )
            .map_err(|e| FreecoError::Memory(e.to_string()))?;
        let rows = stmt
            .query_map([], row_to_grant)
            .map_err(|e| FreecoError::Memory(e.to_string()))?;
        Ok(rows.filter_map(|r| r.ok()).collect())
    }

    /// Delete a grant. Returns `false` when there was no grant with this id.
    pub fn revoke(&self, id: &str) -> FreecoResult<bool> {
        let conn = self.lock()?;
        let n = conn
            .execute("DELETE FROM permission_grants WHERE id = ?1", params![id])
            .map_err(|e| FreecoError::Memory(e.to_string()))?;
        Ok(n > 0)
    }
}

fn row_to_grant(row: &rusqlite::Row<'_>) -> rusqlite::Result<PermissionGrant> {
    Ok(PermissionGrant {
        id: row.get(0)?,
        agent_id: row.get(1)?,
        tool_name: row.get(2)?,
        command_prefix: row.get(3)?,
        created_at: row.get(4)?,
        created_by: row.get(5)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::migration::run_migrations;

    fn store() -> GrantStore {
        let conn = Connection::open_in_memory().unwrap();
        run_migrations(&conn).unwrap();
        GrantStore::new(Arc::new(Mutex::new(conn)))
    }

    #[test]
    fn a_grant_matches_only_its_agent_tool_and_prefix() {
        let s = store();
        s.add("a1", "shell_exec", "git log", Some("owner")).unwrap();
        assert!(s.has("a1", "shell_exec", "git log"));
        assert!(!s.has("a1", "shell_exec", "git push"));
        assert!(!s.has("a2", "shell_exec", "git log"));
        assert!(!s.has("a1", "process_start", "git log"));
    }

    #[test]
    fn adding_twice_keeps_one_grant() {
        let s = store();
        let first = s.add("a1", "shell_exec", "ls", None).unwrap();
        let again = s.add("a1", "shell_exec", "ls", None).unwrap();
        assert_eq!(first.id, again.id);
        assert_eq!(s.list().unwrap().len(), 1);
    }

    #[test]
    fn revoke_removes_the_grant() {
        let s = store();
        let g = s.add("a1", "shell_exec", "cargo test", None).unwrap();
        assert!(s.revoke(&g.id).unwrap());
        assert!(!s.has("a1", "shell_exec", "cargo test"));
        assert!(s.list().unwrap().is_empty());
        assert!(!s.revoke(&g.id).unwrap(), "a second revoke finds nothing");
    }
}
