# TEST-PLAN.md — the MCP page and the local-services block (OWNER ORDER 8)

Every control on the extended Settings > "Voice AI & tool servers (MCP)"
page, with the allow/deny cases. Run against a TEST instance (never
production first), per CLAUDE.md live-integration rules.

## Controls and expected results

| # | Control | Steps | Expected |
|---|---------|-------|----------|
| 1 | Server list | Open Settings > MCP as owner | Configured servers listed with name, transport, timeout, status, tool count; env/header values are never shown (only names + headers_vaulted) |
| 2 | Add server (form) | Add another tool server → name + transport + URL → Connect | Server saved AND connected live (`applied: true`); its tools appear in the table without a restart |
| 3 | Add duplicate name | Add a server whose name already exists | 4xx with a clear error; no second connection; list unchanged |
| 4 | Add with missing vault var | headers = ["Authorization: Bearer ${NO_SUCH_VAR}"] | Per-server error naming the variable; no literal `${...}` is sent or stored as a value |
| 5 | Server detail panel | Click a server row | URL/transport, status, last error, latency, timeout, header names (no values), per-agent attach list |
| 6 | Edit timeout | Detail panel → change timeout → save | Persisted; applied on next reconnect; audit log records the change |
| 7 | Test connection | Detail panel → Test connection | Live reconnect of that server; success toast with the result; failure toast names the error |
| 8 | Reconnect after failure | Kill the server process → Test connection | First attempts fail with the error shown; after the server is back, Test connection succeeds without a daemon restart |
| 9 | Disable/Enable | Detail panel → Disable | Server disconnected from active use; Enable reconnects it; both audited |
| 10 | Remove server | Detail panel → Remove → confirm | Confirmation dialog first; then disconnected immediately, tools gone from the table, audit logged |
| 11 | Tool detail | Click a tool row | Full description, input schema, source server, agents holding it |
| 12 | Grant/revoke tool per agent | Tool detail → grant to agent X | Applied without restart; X's next turn has the tool; audited |
| 13 | Revoke tool | Tool detail → revoke from agent X | Applied without restart; the tool is no longer offered to X |
| 14 | Tool filters | Filter by server / agent / enabled / text | Only matching rows show; empty result is an honest empty state, not stale rows |
| 15 | "Try it" | Tool detail → Try it → valid args | The tool runs with the CALLER's own permissions; approval rules still fire for approval-gated tools; result shown in the panel |
| 16 | "Try it" deny case | Try it as a non-admin on an admin-gated server action | 403, no execution, attempt audited |
| 17 | Local services block | Open the page with [media] pointing at local Speaches | Speaches row shows stt/tts URLs, model, configured=true; hand rows (accounting, graphify if configured) show health/serving; no keys or connection strings anywhere in the block |
| 18 | Speaches down | Stop Speaches → refresh | The block reports the endpoint as down (local_only never falls back to cloud); the page says so in words, not just a red dot |
| 19 | Restart-free persistence | Add a server → restart the daemon | The server persists (it lives in config.toml) and reconnects at boot; nothing is lost |
| 20 | Restart-free removal | Remove a server → check /api/mcp/servers | Gone from the list immediately; its tools are not served to any agent |

## Allow/deny (roles)

| Case | Expected |
|------|----------|
| Owner/admin: every control on the page | Works; every change in the audit log |
| user/kid/viewer: open the page | Read-only view of what they may see; no add/remove/edit controls rendered |
| user/kid/viewer: POST/DELETE /api/mcp/servers via curl | 403 (server-side check, not UI hiding) |
| Non-admin: GET /api/services/status | 200 read-only rows (no secrets), writes still 403 |
| API-key caller (owner level) | Full access, audited like admin |
| Unauthenticated (non-loopback) | 401 before any listing |

## Restart-free behaviour (the core ORDER 8 promise)

- ReloadMcpServers hot action: add a server via the page, then GET
  /api/agents — its tools are offered without a restart.
- Remove via the page → the tool disappears from the agents' tool lists on
  the next turn.
- The config reload response's `restart_required` no longer triggers for
  MCP-only changes.

## Evidence to record

Per row: request/response pairs (curl -i), a screenshot of the detail
panels, the audit-log entries for every mutating step, and the tool list
before/after for cases 2, 12, 13, and 20. Write pass/fail per item to
/workspace/mission/TEST-RESULTS.md.
