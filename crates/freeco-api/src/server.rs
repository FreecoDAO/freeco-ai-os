//! Freeco daemon server — boots the kernel and serves the HTTP API.

use crate::channel_bridge;
use crate::middleware;
use crate::rate_limiter;
use crate::routes::{self, AppState};
use crate::webchat;
use crate::ws;
use axum::Router;
use freeco_kernel::FreecoKernel;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::time::Instant;
use tower_http::compression::CompressionLayer;
use tower_http::cors::CorsLayer;
use tower_http::trace::TraceLayer;
use tracing::info;

/// Daemon info written to `~/.freeco-ai/daemon.json` so the CLI can find us.
#[derive(serde::Serialize, serde::Deserialize)]
pub struct DaemonInfo {
    pub pid: u32,
    pub listen_addr: String,
    pub started_at: String,
    pub version: String,
    pub platform: String,
}

/// Build the full API router with all routes, middleware, and state.
///
/// This is extracted from `run_daemon()` so that embedders (e.g. freeco-desktop)
/// can create the router without starting the full daemon lifecycle.
///
/// Returns `(router, shared_state)`. The caller can use `state.bridge_manager`
/// to shut down the bridge on exit.
pub async fn build_router(
    kernel: Arc<FreecoKernel>,
    listen_addr: SocketAddr,
) -> (Router<()>, Arc<AppState>) {
    // Start channel bridges (Telegram, etc.)
    let bridge = channel_bridge::start_channel_bridge(kernel.clone()).await;

    let channels_config = kernel.config.channels.clone();
    let state = Arc::new(AppState {
        kernel: kernel.clone(),
        started_at: Instant::now(),
        peer_registry: kernel.peer_registry.get().map(|r| Arc::new(r.clone())),
        bridge_manager: tokio::sync::Mutex::new(bridge),
        channels_config: tokio::sync::RwLock::new(channels_config),
        shutdown_notify: Arc::new(tokio::sync::Notify::new()),
        clawhub_cache: dashmap::DashMap::new(),
        provider_probe_cache: freeco_kernel_runtime::provider_health::ProbeCache::new(),
        budget_config: Arc::new(tokio::sync::RwLock::new(kernel.config.budget.clone())),
        local_ai: std::sync::Arc::new(tokio::sync::RwLock::new(Default::default())),
        services: std::sync::Arc::new(tokio::sync::RwLock::new(Default::default())),
        frozen: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        frozen_agents: std::sync::Arc::new(std::sync::Mutex::new(Default::default())),
        security: Arc::new(crate::security::SecurityService::default()),
    });
    start_runtime_watchdog(kernel.clone());
    start_backup_scheduler(
        kernel.config.home_dir.clone(),
        kernel.config.data_dir.clone(),
        kernel
            .config
            .memory
            .sqlite_path
            .clone()
            .unwrap_or_else(|| kernel.config.data_dir.join("freeco.db")),
    );

    // Learn what each key is actually entitled to, in the background.
    //
    // Model availability is two questions -- is there a key, and does that key
    // reach this model -- and only the first was ever asked at boot. The probe
    // that answers the second existed but a button in Settings was its only
    // caller, so on a machine where nobody pressed it `served_models.json`
    // never appeared and every model of a keyed provider was offered. Doing it
    // here makes the picker honest from the first page load instead.
    //
    // Detached and never awaited: the control plane must come up whether or
    // not a provider answers, so a slow or unreachable one costs nothing.
    {
        let probe_state = state.clone();
        tokio::spawn(async move {
            let summary = crate::routes::probe_and_register_models(&probe_state).await;
            info!(
                probed = ?summary.checked,
                skipped = ?summary.skipped,
                added = summary.added.len(),
                "model entitlement probe complete"
            );
        });
    }

    // Start WS cron broadcaster — subscribes to kernel event bus and pushes
    // cron job results to all connected WebSocket clients in real-time.
    ws::start_ws_cron_broadcaster(kernel.clone());

    // CORS: allow localhost origins by default. If API key is set, the API
    // is protected anyway. For development, permissive CORS is convenient.
    let cors = if state.kernel.config.api_key.trim().is_empty() {
        // No auth → restrict CORS to localhost origins (include both 127.0.0.1 and localhost)
        let port = listen_addr.port();
        let mut origins: Vec<axum::http::HeaderValue> = vec![
            format!("http://{listen_addr}").parse().unwrap(),
            format!("http://localhost:{port}").parse().unwrap(),
        ];
        // Also allow common dev ports
        for p in [3000u16, 8080] {
            if p != port {
                if let Ok(v) = format!("http://127.0.0.1:{p}").parse() {
                    origins.push(v);
                }

                if let Ok(v) = format!("http://localhost:{p}").parse() {
                    origins.push(v);
                }
            }
        }
        CorsLayer::new()
            .allow_origin(origins)
            .allow_methods(tower_http::cors::Any)
            .allow_headers(tower_http::cors::Any)
    } else {
        // Auth enabled → restrict CORS to localhost + configured origins.
        // SECURITY: CorsLayer::permissive() is dangerous — any website could
        // make cross-origin requests. Restrict to known origins instead.
        let mut origins: Vec<axum::http::HeaderValue> = vec![
            format!("http://{listen_addr}").parse().unwrap(),
            "http://localhost:4200".parse().unwrap(),
            "http://127.0.0.1:4200".parse().unwrap(),
            "http://localhost:8080".parse().unwrap(),
            "http://127.0.0.1:8080".parse().unwrap(),
        ];
        // Add the actual listen address variants
        if listen_addr.port() != 4200 && listen_addr.port() != 8080 {
            if let Ok(v) = format!("http://localhost:{}", listen_addr.port()).parse() {
                origins.push(v);
            }
            if let Ok(v) = format!("http://127.0.0.1:{}", listen_addr.port()).parse() {
                origins.push(v);
            }
        }
        CorsLayer::new()
            .allow_origin(origins)
            .allow_methods(tower_http::cors::Any)
            .allow_headers(tower_http::cors::Any)
    };

    // Warn if dashboard auth is enabled but the password hash is not Argon2id.
    let ph = &state.kernel.config.auth.password_hash;
    if state.kernel.config.auth.enabled && !ph.is_empty() && !ph.starts_with("$argon2") {
        tracing::warn!(
            "Dashboard auth password_hash is not in Argon2id format. \
             Login will fail. Regenerate with: freeco auth hash-password"
        );
    }

    // Trim whitespace so `api_key = ""` or `api_key = "  "` both disable auth.
    let api_key = state.kernel.config.api_key.trim().to_string();
    let allow_no_auth = middleware::allow_no_auth_from_env();

    // Fail-closed warning: if no api_key and no dashboard auth, and the
    // server is bound to a non-loopback address without an explicit opt-in,
    // shout about it. The middleware will reject non-loopback traffic.
    let bind_is_loopback = listen_addr.ip().is_loopback();
    crate::csrf::set_listens_on_loopback(bind_is_loopback);
    if api_key.is_empty() && !state.kernel.config.auth.enabled && !bind_is_loopback {
        if allow_no_auth {
            tracing::warn!(
                "FREECO_AI_ALLOW_NO_AUTH=1 is set. Running WITHOUT authentication on {}. \
                 Anyone reachable at this address can read/write agents, channels, and keys.",
                listen_addr
            );
        } else {
            tracing::warn!(
                "No api_key configured and server is bound to {} (non-loopback). \
                 Non-loopback requests will be rejected with 401. \
                 Set FREECO_AI_API_KEY (or api_key in config.toml), or bind to 127.0.0.1, \
                 or set FREECO_AI_ALLOW_NO_AUTH=1 to explicitly run open.",
                listen_addr
            );
        }
    }

    let auth_state = crate::middleware::AuthState::from_config(&state.kernel.config, allow_no_auth);
    let gcra_limiter = rate_limiter::create_rate_limiter();

    let app = Router::new()
        .route("/", axum::routing::get(webchat::webchat_page))
        .route("/fonts/{name}", axum::routing::get(webchat::font_file))
        .route("/vendor/{name}", axum::routing::get(webchat::vendor_file))
        .route("/starnet/{name}", axum::routing::get(webchat::starnet_file))
        .route("/logo.png", axum::routing::get(webchat::logo_png))
        .route("/favicon.ico", axum::routing::get(webchat::favicon_ico))
        .route("/manifest.json", axum::routing::get(webchat::manifest_json))
        .route("/sw.js", axum::routing::get(webchat::sw_js))
        .route(
            "/api/metrics",
            axum::routing::get(routes::prometheus_metrics),
        )
        .route("/api/health", axum::routing::get(routes::health))
        .route(
            "/api/health/detail",
            axum::routing::get(routes::health_detail),
        )
        .route("/api/status", axum::routing::get(routes::status))
        .route("/api/version", axum::routing::get(routes::version))
        .route(
            "/api/agents",
            axum::routing::get(routes::list_agents).post(routes::spawn_agent),
        )
        .route(
            "/api/agents/{id}",
            axum::routing::get(routes::get_agent)
                .delete(routes::kill_agent)
                .patch(routes::patch_agent),
        )
        .route(
            "/api/agents/{id}/uninstall",
            axum::routing::delete(routes::uninstall_agent),
        )
        .route(
            "/api/agents/{id}/mode",
            axum::routing::put(routes::set_agent_mode),
        )
        .route("/api/profiles", axum::routing::get(routes::list_profiles))
        .route(
            "/api/agents/{id}/restart",
            axum::routing::post(routes::restart_agent),
        )
        .route(
            "/api/agents/{id}/start",
            axum::routing::post(routes::restart_agent),
        )
        .route(
            // Issue #890 — alias so dashboards and external orchestrators can
            // wake an inactive agent via a verb that matches the agent_activate tool.
            "/api/agents/{id}/activate",
            axum::routing::post(routes::restart_agent),
        )
        // Above the 2 MB default body limit, so a long paste reaches the
        // handler, which keeps it in the agent's workspace.
        .route(
            "/api/agents/{id}/message",
            axum::routing::post(routes::send_message).layer(axum::extract::DefaultBodyLimit::max(
                routes::MAX_MESSAGE_BYTES + 1024 * 1024,
            )),
        )
        .route(
            "/api/agents/{id}/message/stream",
            axum::routing::post(routes::send_message_stream).layer(
                axum::extract::DefaultBodyLimit::max(routes::MAX_MESSAGE_BYTES + 1024 * 1024),
            ),
        )
        .route(
            "/api/agents/{id}/session",
            axum::routing::get(routes::get_agent_session),
        )
        .route(
            "/api/agents/{id}/sessions",
            axum::routing::get(routes::list_agent_sessions).post(routes::create_agent_session),
        )
        .route(
            "/api/agents/{id}/sessions/{session_id}/switch",
            axum::routing::post(routes::switch_agent_session),
        )
        .route(
            "/api/agents/{id}/session/reset",
            axum::routing::post(routes::reset_session),
        )
        .route(
            "/api/agents/{id}/history",
            axum::routing::get(routes::get_agent_history).delete(routes::clear_agent_history),
        )
        .route(
            "/api/agents/{id}/session/compact",
            axum::routing::post(routes::compact_session),
        )
        .route(
            "/api/agents/{id}/stop",
            axum::routing::post(routes::stop_agent),
        )
        // Stop sign: stop the run and pause the agent, keeping everything.
        .route(
            "/api/agents/{id}/pause",
            axum::routing::post(routes::pause_agent),
        )
        .route(
            "/api/agents/{id}/resume",
            axum::routing::post(routes::resume_agent),
        )
        // Messages sent while the agent is still answering: they join the
        // running turn at its next step, kept on the server until then.
        .route(
            "/api/agents/{id}/pending",
            axum::routing::get(routes::list_pending_messages)
                .post(routes::post_pending_message)
                .layer(axum::extract::DefaultBodyLimit::max(
                    routes::MAX_MESSAGE_BYTES + 1024 * 1024,
                )),
        )
        .route(
            "/api/agents/{id}/pending/{msg_id}",
            axum::routing::delete(routes::cancel_pending_message),
        )
        .route("/api/assistant", axum::routing::get(routes::get_assistant))
        .route(
            "/api/config/default-model",
            axum::routing::put(routes::set_default_model),
        )
        .route(
            "/api/sessions/route",
            axum::routing::post(routes::route_session),
        )
        // The assistant popup: which conversation a new message belongs in.
        .route(
            "/api/dispatch",
            axum::routing::post(crate::dispatch::dispatch),
        )
        // Dictation: the words in a piece of audio, nothing stored.
        .route(
            "/api/transcribe",
            axum::routing::post(routes::transcribe_only).layer(
                axum::extract::DefaultBodyLimit::max(routes::MAX_UPLOAD_SIZE + 1024 * 1024),
            ),
        )
        // Read a reply aloud with a local voice; 404 means use the browser's.
        .route("/api/speak", axum::routing::post(routes::speak))
        .route(
            "/api/agents/{id}/model",
            axum::routing::put(routes::set_model),
        )
        .route(
            "/api/agents/{id}/tools",
            axum::routing::get(routes::get_agent_tools).put(routes::set_agent_tools),
        )
        .route(
            "/api/agents/{id}/skills",
            axum::routing::get(routes::get_agent_skills).put(routes::set_agent_skills),
        )
        .route(
            "/api/agents/{id}/mcp_servers",
            axum::routing::get(routes::get_agent_mcp_servers).put(routes::set_agent_mcp_servers),
        )
        .route(
            "/api/agents/{id}/identity",
            axum::routing::patch(routes::update_agent_identity),
        )
        .route(
            "/api/agents/{id}/config",
            axum::routing::patch(routes::patch_agent_config),
        )
        .route(
            "/api/agents/{id}/clone",
            axum::routing::post(routes::clone_agent),
        )
        .route(
            "/api/agents/{id}/files",
            axum::routing::get(routes::list_agent_files),
        )
        .route(
            "/api/agents/{id}/files/{filename}",
            axum::routing::get(routes::get_agent_file).put(routes::set_agent_file),
        )
        .route(
            "/api/agents/{id}/deliveries",
            axum::routing::get(routes::get_agent_deliveries),
        )
        .route(
            "/api/agents/{id}/upload",
            // Above the 2 MB default, which refused most documents and
            // videos (from the dashboard and from WhatsApp) with a 413.
            axum::routing::post(routes::upload_file).layer(axum::extract::DefaultBodyLimit::max(
                routes::MAX_UPLOAD_SIZE + 1024 * 1024,
            )),
        )
        .route("/api/agents/{id}/ws", axum::routing::get(ws::agent_ws))
        // Upload serving
        .route(
            "/api/uploads/{file_id}",
            axum::routing::get(routes::serve_upload),
        )
        // Channel endpoints
        .route("/api/channels", axum::routing::get(routes::list_channels))
        .route(
            "/api/channels/{name}/configure",
            axum::routing::post(routes::configure_channel).delete(routes::remove_channel),
        )
        .route(
            "/api/channels/{name}/test",
            axum::routing::post(routes::test_channel),
        )
        .route(
            "/api/channels/reload",
            axum::routing::post(routes::reload_channels),
        )
        // WhatsApp QR login flow
        .route(
            "/api/channels/whatsapp/qr/start",
            axum::routing::post(routes::whatsapp_qr_start),
        )
        .route(
            "/api/channels/whatsapp/qr/status",
            axum::routing::get(routes::whatsapp_qr_status),
        )
        .route(
            "/api/channels/whatsapp/status",
            axum::routing::get(routes::whatsapp_status),
        )
        // Template endpoints
        .route("/api/templates", axum::routing::get(routes::list_templates))
        .route(
            "/api/templates/{name}",
            axum::routing::get(routes::get_template),
        )
        // Memory endpoints
        .route(
            "/api/memory/agents/{id}/kv",
            axum::routing::get(routes::get_agent_kv),
        )
        .route(
            "/api/memory/agents/{id}/kv/{key}",
            axum::routing::get(routes::get_agent_kv_key)
                .put(routes::set_agent_kv_key)
                .delete(routes::delete_agent_kv_key),
        )
        // Trigger endpoints
        .route(
            "/api/triggers",
            axum::routing::get(routes::list_triggers).post(routes::create_trigger),
        )
        .route(
            "/api/triggers/{id}",
            axum::routing::delete(routes::delete_trigger).put(routes::update_trigger),
        )
        // Schedule (cron job) endpoints
        .route(
            "/api/schedules",
            axum::routing::get(routes::list_schedules).post(routes::create_schedule),
        )
        .route(
            "/api/schedules/{id}",
            axum::routing::delete(routes::delete_schedule).put(routes::update_schedule),
        )
        .route(
            "/api/schedules/{id}/run",
            axum::routing::post(routes::run_schedule),
        )
        .route(
            "/api/schedules/{id}/delivery-log",
            axum::routing::get(routes::schedule_delivery_log),
        )
        // Workflow endpoints
        .route(
            "/api/workflows",
            axum::routing::get(routes::list_workflows).post(routes::create_workflow),
        )
        .route(
            "/api/workflows/{id}",
            axum::routing::get(routes::get_workflow)
                .put(routes::update_workflow)
                .delete(routes::delete_workflow),
        )
        .route(
            "/api/workflows/{id}/run",
            axum::routing::post(routes::run_workflow),
        )
        .route(
            "/api/workflows/{id}/runs",
            axum::routing::get(routes::list_workflow_runs),
        )
        .route(
            "/api/security/audits",
            axum::routing::get(routes::list_security_audits),
        )
        .route(
            "/api/company-chart",
            axum::routing::get(routes::company_chart),
        )
        .route(
            "/api/security/scan",
            axum::routing::post(routes::scan_security_content),
        )
        .route(
            "/api/security/pending",
            axum::routing::get(routes::list_security_pending),
        )
        .route(
            "/api/security/approve/{content_hash}",
            axum::routing::post(routes::approve_security_content),
        )
        .route(
            "/api/backups",
            axum::routing::get(routes::list_backups).post(routes::create_backup),
        )
        .route(
            "/api/backups/restore",
            axum::routing::post(routes::restore_backup),
        )
        .route(
            "/api/backups/services",
            axum::routing::post(routes::backup_service_data),
        )
        // Skills endpoints
        .route("/api/skills", axum::routing::get(routes::list_skills))
        .route(
            "/api/skills/install",
            axum::routing::post(routes::install_skill),
        )
        .route(
            "/api/skills/uninstall",
            axum::routing::post(routes::uninstall_skill),
        )
        .route(
            "/api/skills/reload",
            axum::routing::post(routes::reload_skills),
        )
        // Audit trail (issue #1174 — instance-side wrapper integration)
        .route(
            "/api/audit/append",
            axum::routing::post(routes::audit_append),
        )
        .route(
            "/api/skills/{id}/config",
            axum::routing::get(routes::get_skill_config).put(routes::put_skill_config),
        )
        .route(
            "/api/skills/{id}/config/{var_name}",
            axum::routing::delete(routes::delete_skill_config_var),
        )
        .route(
            "/api/marketplace/search",
            axum::routing::get(routes::marketplace_search),
        )
        // GitHub skill install (pinned to a commit, scanned before install)
        .route(
            "/api/skills/github/preview",
            axum::routing::post(routes::github_skill_preview),
        )
        .route(
            "/api/skills/github/install",
            axum::routing::post(routes::github_skill_install),
        )
        // ClawHub (OpenClaw ecosystem) endpoints
        .route(
            "/api/clawhub/search",
            axum::routing::get(routes::clawhub_search),
        )
        .route(
            "/api/clawhub/browse",
            axum::routing::get(routes::clawhub_browse),
        )
        .route(
            "/api/clawhub/skill/{slug}",
            axum::routing::get(routes::clawhub_skill_detail),
        )
        .route(
            "/api/clawhub/skill/{slug}/code",
            axum::routing::get(routes::clawhub_skill_code),
        )
        .route(
            "/api/clawhub/install",
            axum::routing::post(routes::clawhub_install),
        )
        // Hands endpoints
        .route("/api/hands", axum::routing::get(routes::list_hands))
        .route(
            "/api/hands/install",
            axum::routing::post(routes::install_hand),
        )
        .route(
            "/api/hands/upsert",
            axum::routing::post(routes::upsert_hand),
        )
        .route(
            "/api/hands/active",
            axum::routing::get(routes::list_active_hands),
        )
        .route("/api/hands/{hand_id}", axum::routing::get(routes::get_hand))
        .route(
            "/api/hands/{hand_id}/activate",
            axum::routing::post(routes::activate_hand),
        )
        .route(
            "/api/hands/{hand_id}/check-deps",
            axum::routing::post(routes::check_hand_deps),
        )
        .route(
            "/api/hands/{hand_id}/install-deps",
            axum::routing::post(routes::install_hand_deps),
        )
        .route(
            "/api/hands/{hand_id}/settings",
            axum::routing::get(routes::get_hand_settings).put(routes::update_hand_settings),
        )
        .route(
            "/api/hands/instances/{id}/pause",
            axum::routing::post(routes::pause_hand),
        )
        .route(
            "/api/hands/instances/{id}/resume",
            axum::routing::post(routes::resume_hand),
        )
        .route(
            "/api/hands/instances/{id}",
            axum::routing::delete(routes::deactivate_hand),
        )
        .route(
            "/api/hands/instances/{id}/stats",
            axum::routing::get(routes::hand_stats),
        )
        .route(
            "/api/hands/instances/{id}/browser",
            axum::routing::get(routes::hand_instance_browser),
        )
        // MCP server endpoints
        .route(
            "/api/mcp/servers",
            axum::routing::get(routes::list_mcp_servers).post(routes::add_mcp_server),
        )
        .route(
            "/api/mcp/servers/{name}",
            axum::routing::delete(routes::remove_mcp_server),
        )
        // Audit endpoints
        .route(
            "/api/audit/recent",
            axum::routing::get(routes::audit_recent),
        )
        .route(
            "/api/audit/verify",
            axum::routing::get(routes::audit_verify),
        )
        // Live log streaming (SSE)
        .route("/api/logs/stream", axum::routing::get(routes::logs_stream))
        // Peer/Network endpoints
        .route("/api/peers", axum::routing::get(routes::list_peers))
        .route(
            "/api/network/status",
            axum::routing::get(routes::network_status),
        )
        // Agent communication (Comms) endpoints
        .route(
            "/api/comms/topology",
            axum::routing::get(routes::comms_topology),
        )
        .route(
            "/api/comms/events",
            axum::routing::get(routes::comms_events),
        )
        .route(
            "/api/comms/events/stream",
            axum::routing::get(routes::comms_events_stream),
        )
        .route("/api/comms/send", axum::routing::post(routes::comms_send))
        .route("/api/comms/task", axum::routing::post(routes::comms_task));

    // Split into a second router chunk to stay within axum's type nesting limit.
    let app = app
        // Tools endpoint
        .route("/api/tools", axum::routing::get(routes::list_tools))
        // Config endpoints
        .route("/api/config", axum::routing::get(routes::get_config))
        .route(
            "/api/config/schema",
            axum::routing::get(routes::config_schema),
        )
        .route("/api/config/set", axum::routing::post(routes::config_set))
        .route(
            "/api/local-ai/status",
            axum::routing::get(crate::local_ai::local_ai_status),
        )
        .route(
            "/api/local-ai/recommendation",
            axum::routing::get(crate::local_ai::local_ai_recommendation),
        )
        .route(
            "/api/local-ai/setup",
            axum::routing::post(crate::local_ai::local_ai_setup),
        )
        // Companies, projects and teams. Without a surface the structure is
        // invisible, and a conversation that belongs to a project the user
        // cannot see is the same as one that belongs nowhere.
        // The sidebar's chat and task lists and the Live view.
        .route(
            "/api/activity",
            axum::routing::get(crate::live_routes::activity),
        )
        .route(
            "/api/org/chats",
            axum::routing::get(crate::live_routes::recent_chats),
        )
        .route(
            "/api/tasks",
            axum::routing::get(crate::live_routes::list_tasks),
        )
        // The Starnet view: rooms (teams), desks (agents), states and tasks
        // in one read-only poll.
        .route(
            "/api/starnet/state",
            axum::routing::get(crate::live_routes::starnet_state),
        )
        .route(
            "/api/org/overview",
            axum::routing::get(crate::org_routes::overview),
        )
        .route(
            "/api/org/companies",
            axum::routing::get(crate::org_routes::list_companies)
                .post(crate::org_routes::create_company),
        )
        .route(
            "/api/org/projects",
            axum::routing::get(crate::org_routes::list_projects)
                .post(crate::org_routes::create_project),
        )
        .route(
            "/api/org/teams",
            axum::routing::get(crate::org_routes::list_teams).post(crate::org_routes::create_team),
        )
        .route(
            "/api/org/projects/{id}",
            axum::routing::get(crate::org_routes::get_project)
                .put(crate::org_routes::update_project),
        )
        .route(
            "/api/org/projects/{id}/sessions",
            axum::routing::get(crate::org_routes::project_sessions),
        )
        .route(
            "/api/org/projects/{id}/conversations",
            axum::routing::post(crate::org_routes::start_project_conversation),
        )
        .route(
            "/api/org/teams/{id}/members",
            axum::routing::get(crate::teams_routes::list_members)
                .post(crate::teams_routes::add_member)
                .put(crate::org_routes::set_team_member),
        )
        // Every unattended run: schedules, triggers, background ticks.
        .route("/api/runs/history", axum::routing::get(routes::run_history))
        // What changed in the organisation, and who changed it.
        .route(
            "/api/org/changes",
            axum::routing::get(crate::org_routes::changes),
        )
        .route(
            "/api/org/teams/{id}/run",
            axum::routing::post(crate::org_routes::run_team),
        )
        // The Chamber: every conversation (agent chats and every channel)
        // in one inbox, filtered for the caller by crate::access.
        .route(
            "/api/chamber/conversations",
            axum::routing::get(crate::chamber::list_conversations),
        )
        .route(
            "/api/chamber/conversations/{id}/messages",
            axum::routing::get(crate::chamber::conversation_messages),
        )
        .route(
            "/api/chamber/conversations/{id}/reply",
            axum::routing::post(crate::chamber::reply),
        )
        .route(
            "/api/chamber/stream",
            axum::routing::get(crate::chamber::stream),
        )
        // The Teams floor: who is on each team, who is working right now,
        // each team's task board and the latest hand-offs between agents.
        .route(
            "/api/teams/floor",
            axum::routing::get(crate::teams_routes::floor),
        )
        .route(
            "/api/org/teams/{id}/members/{agent_id}",
            axum::routing::delete(crate::teams_routes::remove_member),
        )
        .route(
            "/api/org/teams/{id}/tasks",
            axum::routing::get(crate::teams_routes::team_tasks)
                .post(crate::teams_routes::post_team_task),
        )
        // Team boards: move, assign, edit or delete a card; and the rest of
        // companies and teams. Permission is checked per team in the handler
        // (`team_access`).
        .route(
            "/api/org/teams/{id}/tasks/{task_id}",
            axum::routing::put(crate::teams_routes::update_team_task)
                .delete(crate::teams_routes::delete_team_task),
        )
        .route(
            "/api/org/teams/{id}",
            axum::routing::put(crate::teams_routes::update_team),
        )
        .route(
            "/api/org/companies/{id}",
            axum::routing::get(crate::teams_routes::get_company)
                .put(crate::teams_routes::update_company)
                .delete(crate::teams_routes::delete_company),
        )
        .route(
            "/api/sessions/{id}/assign",
            axum::routing::put(crate::org_routes::assign_session),
        )
        .route(
            "/api/sessions/{id}/archive",
            axum::routing::put(crate::org_routes::archive_session),
        )
        .route(
            "/api/sessions/{id}/trash",
            axum::routing::put(crate::org_routes::trash_session),
        )
        // Sandbox visibility: a security boundary nobody can see is one
        // nobody can trust, so its real state is queryable and the one-time
        // image download is an explicit action rather than a silent pull.
        .route(
            "/api/sandbox/status",
            axum::routing::get(crate::sandbox_status::sandbox_status),
        )
        .route(
            "/api/sandbox/pull",
            axum::routing::post(crate::sandbox_status::sandbox_pull),
        )
        // Ollama-free local runtime: llama.cpp + Gemma 4 GGUF (resumable from HF)
        .route(
            "/api/local-ai/llama/catalog",
            axum::routing::get(crate::local_ai::llama_catalog),
        )
        .route(
            "/api/local-ai/llama/setup",
            axum::routing::post(crate::local_ai::llama_setup),
        )
        .route(
            "/api/models/autoconfig",
            axum::routing::post(crate::local_ai::models_autoconfig),
        )
        // Free models, fetched live from OpenRouter rather than hardcoded.
        // Which models are free changes weekly, so a baked-in list is correct
        // the day it ships and quietly wrong afterwards - and a first-run
        // screen recommending a model that no longer exists is worse than one
        // recommending nothing.
        .route(
            "/api/models/free",
            axum::routing::get(crate::openrouter_free::list_free_models),
        )
        // One-click service provisioning (Freeco installs + runs + connects)
        .route(
            "/api/services",
            axum::routing::get(crate::services::list_services),
        )
        .route(
            "/api/services/status",
            axum::routing::get(crate::services::service_status),
        )
        .route(
            "/api/services/{id}/install",
            axum::routing::post(crate::services::install_service),
        )
        .route(
            "/api/services/vm-fix/{id}",
            axum::routing::post(crate::services::vm_fix),
        )
        .route(
            "/api/services/{id}/connect",
            axum::routing::post(crate::crm::connect_service),
        )
        // Secrets typed into a chat: found before sending, kept in the vault.
        .route(
            "/api/gateway/scan",
            // A long paste is scanned too, or a key inside it is not offered
            // to the vault.
            axum::routing::post(crate::secret_guard::scan).layer(
                axum::extract::DefaultBodyLimit::max(routes::MAX_MESSAGE_BYTES + 1024 * 1024),
            ),
        )
        .route(
            "/api/vault/secrets",
            axum::routing::post(crate::secret_guard::save_secret),
        )
        // MCP over Streamable HTTP: external clients as team members.
        .route(
            "/mcp",
            axum::routing::post(crate::mcp_http::handle)
                .get(crate::mcp_http::method_not_allowed)
                .delete(crate::mcp_http::method_not_allowed),
        )
        .route(
            "/api/system/freeze",
            axum::routing::get(routes::get_freeze)
                .post(routes::freeze_system)
                .delete(routes::unfreeze_system),
        )
        .route(
            "/api/system/unfreeze",
            axum::routing::post(routes::unfreeze_system),
        )
        // Approval endpoints
        .route(
            "/api/approvals",
            axum::routing::get(routes::list_approvals).post(routes::create_approval),
        )
        .route(
            "/api/approvals/{id}/approve",
            axum::routing::post(routes::approve_request),
        )
        .route(
            "/api/approvals/{id}/reject",
            axum::routing::post(routes::reject_request),
        )
        // Remembered "Always allow" answers, revocable from Settings.
        .route(
            "/api/permissions/grants",
            axum::routing::get(routes::list_permission_grants),
        )
        .route(
            "/api/permissions/grants/{id}",
            axum::routing::delete(routes::revoke_permission_grant),
        )
        // Usage endpoints
        .route("/api/usage", axum::routing::get(routes::usage_stats))
        .route(
            "/api/usage/summary",
            axum::routing::get(routes::usage_summary),
        )
        .route(
            "/api/usage/by-model",
            axum::routing::get(routes::usage_by_model),
        )
        .route("/api/usage/daily", axum::routing::get(routes::usage_daily))
        // By agent, model, team, project and company, from the stored calls.
        .route(
            "/api/usage/breakdown",
            axum::routing::get(crate::usage_breakdown::breakdown),
        )
        // Budget endpoints
        .route(
            "/api/budget",
            axum::routing::get(routes::budget_status).put(routes::update_budget),
        )
        .route(
            "/api/budget/agents",
            axum::routing::get(routes::agent_budget_ranking),
        )
        .route(
            "/api/budget/agents/{id}",
            axum::routing::get(routes::agent_budget_status).put(routes::update_agent_budget),
        )
        // Session endpoints
        // The working surface around a conversation -- see chat_tools.rs.
        .route(
            "/api/agents/{id}/workspace/tree",
            axum::routing::get(crate::chat_tools::workspace_tree),
        )
        .route(
            "/api/agents/{id}/workspace/file",
            axum::routing::get(crate::chat_tools::workspace_file),
        )
        .route(
            "/api/agents/{id}/workspace/changes",
            axum::routing::get(crate::chat_tools::workspace_changes),
        )
        .route(
            "/api/agents/{id}/artifacts",
            axum::routing::get(crate::chat_tools::artifacts),
        )
        .route(
            "/api/agents/{id}/terminal",
            axum::routing::post(crate::chat_tools::terminal),
        )
        .route(
            "/api/agents/{id}/browser/screenshot",
            axum::routing::get(crate::chat_tools::browser_screenshot),
        )
        .route(
            "/api/agents/{id}/background",
            axum::routing::get(crate::chat_tools::background),
        )
        .route(
            "/api/agents/{id}/conversation",
            axum::routing::delete(crate::chat_tools::conversation_delete),
        )
        .route(
            "/api/agents/{id}/conversation/label",
            axum::routing::put(crate::chat_tools::conversation_label),
        )
        .route(
            "/api/agents/{id}/conversation/archive",
            axum::routing::post(crate::chat_tools::conversation_archive),
        )
        .route(
            "/api/agents/{id}/conversation/archives",
            axum::routing::get(crate::chat_tools::conversation_archives),
        )
        .route(
            "/api/agents/{id}/conversation/archives/{file}/restore",
            axum::routing::post(crate::chat_tools::conversation_restore),
        )
        .route(
            "/api/agents/{id}/conversation/fork",
            axum::routing::post(crate::chat_tools::conversation_fork),
        )
        .route(
            "/api/agents/{id}/output-style",
            axum::routing::put(crate::chat_tools::set_output_style),
        )
        .route(
            "/api/agents/{id}/tasks",
            axum::routing::post(crate::chat_tools::create_task),
        )
        .route(
            "/api/output-styles",
            axum::routing::get(crate::chat_tools::output_styles),
        )
        .route("/api/sessions", axum::routing::get(routes::list_sessions))
        .route(
            "/api/sessions/search",
            axum::routing::get(routes::search_sessions),
        )
        .route("/api/tenancy", axum::routing::get(routes::get_tenancy))
        .route(
            "/api/tenancy/users",
            axum::routing::post(routes::create_tenancy_user),
        )
        // Registered before the `/api/sessions/{id}` routes so "orphaned" is
        // not swallowed as a session id.
        .route(
            "/api/sessions/orphaned",
            axum::routing::get(routes::list_orphaned_sessions),
        )
        .route(
            "/api/sessions/orphaned/adopt",
            axum::routing::post(routes::adopt_orphaned_sessions),
        )
        .route(
            "/api/sessions/{id}",
            axum::routing::get(routes::get_session_detail).delete(routes::delete_session),
        )
        .route(
            "/api/sessions/{id}/label",
            axum::routing::put(routes::set_session_label),
        )
        .route(
            "/api/agents/{id}/sessions/by-label/{label}",
            axum::routing::get(routes::find_session_by_label),
        )
        // Agent update
        .route(
            "/api/agents/{id}/update",
            axum::routing::put(routes::update_agent),
        )
        // Security dashboard endpoint
        .route("/api/security", axum::routing::get(routes::security_status))
        // Model catalog endpoints
        .route("/api/models", axum::routing::get(routes::list_models))
        .route(
            "/api/models/refresh",
            axum::routing::post(routes::refresh_models),
        )
        .route(
            "/api/models/aliases",
            axum::routing::get(routes::list_aliases),
        )
        .route(
            "/api/models/custom",
            axum::routing::post(routes::add_custom_model),
        )
        .route(
            "/api/models/custom/{*id}",
            axum::routing::delete(routes::remove_custom_model),
        )
        .route("/api/models/{*id}", axum::routing::get(routes::get_model))
        .route("/api/providers", axum::routing::get(routes::list_providers))
        // Copilot OAuth (must be before parametric {name} routes)
        .route(
            "/api/providers/github-copilot/oauth/start",
            axum::routing::post(routes::copilot_oauth_start),
        )
        .route(
            "/api/providers/github-copilot/oauth/poll/{poll_id}",
            axum::routing::get(routes::copilot_oauth_poll),
        )
        .route(
            "/api/providers/{name}/key",
            axum::routing::post(routes::set_provider_key).delete(routes::delete_provider_key),
        )
        .route(
            "/api/providers/{name}/test",
            axum::routing::post(routes::test_provider),
        )
        .route(
            "/api/providers/{name}/url",
            axum::routing::put(routes::set_provider_url),
        )
        .route(
            "/api/skills/create",
            axum::routing::post(routes::create_skill),
        )
        // Migration endpoints
        .route(
            "/api/migrate/detect",
            axum::routing::get(routes::migrate_detect),
        )
        .route(
            "/api/migrate/scan",
            axum::routing::post(routes::migrate_scan),
        )
        .route("/api/migrate", axum::routing::post(routes::run_migrate))
        // Cron job management endpoints
        .route(
            "/api/cron/jobs",
            axum::routing::get(routes::list_cron_jobs).post(routes::create_cron_job),
        )
        .route(
            "/api/cron/jobs/{id}",
            axum::routing::delete(routes::delete_cron_job),
        )
        .route(
            "/api/cron/jobs/{id}/enable",
            axum::routing::put(routes::toggle_cron_job),
        )
        .route(
            "/api/cron/jobs/{id}/status",
            axum::routing::get(routes::cron_job_status),
        )
        .route(
            "/api/cron/jobs/{id}/run",
            axum::routing::post(routes::run_cron_job),
        )
        // Webhook trigger endpoints (external event injection)
        .route("/hooks/wake", axum::routing::post(routes::webhook_wake))
        .route("/hooks/agent", axum::routing::post(routes::webhook_agent))
        .route("/api/shutdown", axum::routing::post(routes::shutdown))
        // Chat commands endpoint (dynamic slash menu)
        .route("/api/commands", axum::routing::get(routes::list_commands))
        // Config reload endpoint
        .route(
            "/api/config/reload",
            axum::routing::post(routes::config_reload),
        )
        // Agent binding routes
        .route(
            "/api/bindings",
            axum::routing::get(routes::list_bindings).post(routes::add_binding),
        )
        .route(
            "/api/bindings/{index}",
            axum::routing::delete(routes::remove_binding),
        )
        // A2A (Agent-to-Agent) Protocol endpoints
        .route(
            "/.well-known/agent.json",
            axum::routing::get(routes::a2a_agent_card),
        )
        .route("/a2a/agents", axum::routing::get(routes::a2a_list_agents))
        .route(
            "/a2a/tasks/send",
            axum::routing::post(routes::a2a_send_task),
        )
        .route("/a2a/tasks/{id}", axum::routing::get(routes::a2a_get_task))
        .route(
            "/a2a/tasks/{id}/cancel",
            axum::routing::post(routes::a2a_cancel_task),
        )
        // A2A management (outbound) endpoints
        .route(
            "/api/a2a/agents",
            axum::routing::get(routes::a2a_list_external_agents),
        )
        .route(
            "/api/a2a/discover",
            axum::routing::post(routes::a2a_discover_external),
        )
        .route(
            "/api/a2a/send",
            axum::routing::post(routes::a2a_send_external),
        )
        .route(
            "/api/a2a/tasks/{id}/status",
            axum::routing::get(routes::a2a_external_task_status),
        )
        // Integration management endpoints
        .route(
            "/api/integrations",
            axum::routing::get(routes::list_integrations),
        )
        .route(
            "/api/integrations/available",
            axum::routing::get(routes::list_available_integrations),
        )
        .route(
            "/api/integrations/add",
            axum::routing::post(routes::add_integration),
        )
        .route(
            "/api/integrations/{id}",
            axum::routing::delete(routes::remove_integration),
        )
        .route(
            "/api/integrations/{id}/reconnect",
            axum::routing::post(routes::reconnect_integration),
        )
        .route(
            "/api/integrations/health",
            axum::routing::get(routes::integrations_health),
        )
        .route(
            "/api/integrations/reload",
            axum::routing::post(routes::reload_integrations),
        )
        // Device pairing endpoints
        .route(
            "/api/pairing/request",
            axum::routing::post(routes::pairing_request),
        )
        .route(
            "/api/pairing/complete",
            axum::routing::post(routes::pairing_complete),
        )
        .route(
            "/api/pairing/devices",
            axum::routing::get(routes::pairing_devices),
        )
        .route(
            "/api/pairing/devices/{id}",
            axum::routing::delete(routes::pairing_remove_device),
        )
        .route(
            "/api/pairing/notify",
            axum::routing::post(routes::pairing_notify),
        )
        // OpenAI-compatible API
        .route(
            "/v1/chat/completions",
            axum::routing::post(crate::openai_compat::chat_completions),
        )
        .route(
            "/v1/models",
            axum::routing::get(crate::openai_compat::list_models),
        )
        // Dashboard authentication endpoints
        .route("/api/auth/login", axum::routing::post(routes::auth_login))
        .route("/api/auth/logout", axum::routing::post(routes::auth_logout))
        .route(
            "/api/auth/set-password",
            axum::routing::post(routes::auth_set_password),
        )
        .route("/api/auth/check", axum::routing::get(routes::auth_check))
        .route(
            "/api/auth/dismiss-setup",
            axum::routing::post(routes::auth_dismiss_setup),
        )
        .route(
            "/api/auth/disable",
            axum::routing::post(routes::auth_disable),
        )
        // User management (RBAC accounts) — owner-gated inside the handlers.
        .route(
            "/api/users",
            axum::routing::get(routes::users_list).post(routes::user_upsert),
        )
        .route(
            "/api/users/{name}",
            axum::routing::delete(routes::user_delete),
        )
        .layer(axum::middleware::from_fn_with_state(
            auth_state,
            middleware::auth,
        ))
        .layer(axum::middleware::from_fn_with_state(
            gcra_limiter,
            rate_limiter::gcra_rate_limit,
        ))
        // Above auth in the stack, so it runs first: a cross-site request is
        // refused before anything looks at who is asking. With dashboard auth
        // off, every loopback request is trusted, and a page on any website can
        // reach 127.0.0.1 -- CORS stops the reply being read, not the request
        // arriving, which is no help when the request itself is the damage.
        .layer(axum::middleware::from_fn(crate::csrf::guard))
        .layer(axum::middleware::from_fn(middleware::security_headers))
        .layer(axum::middleware::from_fn(middleware::request_logging))
        .layer(CompressionLayer::new())
        .layer(TraceLayer::new_for_http())
        .layer(cors)
        .with_state(state.clone());

    (app, state)
}

/// Watch the container runtime, and say something the first time it changes.
///
/// `runtime()` caches the runtime name once a probe succeeds, so a VM that
/// stops afterwards is invisible to it: every container operation fails with
/// podman's own error and nothing reports why. Here that gap gets closed on a
/// 60s tick.
///
/// Two deliberate restraints, both learned from this codebase:
///
/// Logging happens only on a **transition**. A warning every minute about a
/// runtime the user deliberately stopped is noise, and a log people learn to
/// ignore is worse than no log.
///
/// Auto-start is **rate-limited to once every ten minutes**. The agent
/// auto-recovery loop performed 94 restarts in a single run precisely because
/// nothing limited it, and starting a VM is far more expensive than restarting
/// an agent.
fn start_runtime_watchdog(kernel: Arc<freeco_kernel::FreecoKernel>) {
    use freeco_hands::container::RuntimeStatus;
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(std::time::Duration::from_secs(60));
        let mut previous: Option<RuntimeStatus> = None;
        let mut last_start_attempt: Option<tokio::time::Instant> = None;
        // Podman VM problems seen on the last tick, so each is logged once when
        // it appears and once when it clears rather than every minute.
        let mut previous_vm_issues: Vec<&'static str> = Vec::new();
        let mut last_tick_wall = std::time::SystemTime::now();
        loop {
            interval.tick().await;

            // Waking from sleep shows up as a jump in wall-clock time between
            // two one-minute ticks. The Podman VM rarely survives sleep intact,
            // and a start attempt made in the seconds before the PC dozed off
            // again would otherwise hold the next one back for ten minutes --
            // on a laptop that sleeps several times a day, long enough for the
            // owner to find every service down.
            let now_wall = std::time::SystemTime::now();
            let gap = now_wall.duration_since(last_tick_wall).unwrap_or_default();
            last_tick_wall = now_wall;
            if gap > std::time::Duration::from_secs(180) {
                info!(
                    asleep_secs = gap.as_secs(),
                    "resumed from sleep; rechecking the container runtime now"
                );
                last_start_attempt = None;
                previous = None;
            }

            let status = freeco_hands::container::runtime_status().await;

            if previous.as_ref() != Some(&status) {
                match &status {
                    RuntimeStatus::Running { name } => {
                        info!(runtime = %name, "container runtime is available")
                    }
                    RuntimeStatus::Stopped => tracing::warn!(
                        "container runtime stopped — service hands cannot run. \
                         Recover with `podman machine start`"
                    ),
                    RuntimeStatus::NotInstalled => {
                        tracing::warn!("no container runtime found — service hands are unavailable")
                    }
                }
                previous = Some(status.clone());
            }

            // While the runtime is up, look for VM problems that stop services
            // working: a missing /etc/resolv.conf (every `run` fails while the
            // probe above still reports healthy) and a disabled
            // podman-restart.service (services stay down after every reboot).
            // Both fixes need sudo inside the VM, which is the user's decision,
            // so the watchdog only reports them -- in the log when one appears
            // or clears, and on Settings > Services, which offers the fix as a
            // button.
            if matches!(status, RuntimeStatus::Running { .. }) {
                let issues = freeco_hands::container::vm_issues().await;
                let ids: Vec<&'static str> = issues.iter().map(|issue| issue.id).collect();
                if ids != previous_vm_issues {
                    for issue in issues
                        .iter()
                        .filter(|issue| !previous_vm_issues.contains(&issue.id))
                    {
                        tracing::warn!(
                            issue = issue.id,
                            "{} -- {} Fix it from Settings > Services.",
                            issue.title,
                            issue.problem
                        );
                    }
                    for gone in previous_vm_issues.iter().filter(|id| !ids.contains(*id)) {
                        info!(issue = %gone, "Podman VM issue resolved");
                    }
                    previous_vm_issues = ids;
                }

                // Put back service hands whose containers are gone.
                //
                // `restart: unless-stopped` is a runtime policy, and it does not
                // survive the VM itself stopping: the whole Podman machine comes
                // back with every container exited. The instance records still
                // say Active, so the product reports services that are not
                // running -- exactly the "Active while serving nothing" failure
                // the container wiring was written to end, arriving by a
                // different route. The CRM was down for a day this way.
                //
                // Reconciling here rather than on next use means the user finds
                // it already running instead of discovering it broken.
                for inst in kernel.hand_registry.list_instances() {
                    let is_service = kernel
                        .hand_registry
                        .get_definition(&inst.hand_id)
                        .and_then(|d| d.container.clone());
                    let Some(spec) = is_service else { continue };

                    let tenant = inst.tenant_id.clone();
                    let alive = if spec.is_native_stack() {
                        // A stack is up only if every one of its containers is.
                        let mut all = true;
                        for svc in &spec.services {
                            let name = freeco_hands::container::service_container_name(
                                &inst.hand_id,
                                tenant.as_deref(),
                                &svc.name,
                            );
                            if !freeco_hands::container::is_running(&name).await {
                                all = false;
                                break;
                            }
                        }
                        all
                    } else {
                        let name = freeco_hands::container::container_name(
                            &inst.hand_id,
                            tenant.as_deref(),
                        );
                        freeco_hands::container::is_running(&name).await
                    };
                    if alive {
                        continue;
                    }

                    tracing::warn!(
                        hand = %inst.hand_id,
                        "service hand is recorded active but its containers are gone — restarting"
                    );
                    match kernel
                        .start_hand_service(&inst.hand_id, &inst.instance_id)
                        .await
                    {
                        Ok(_) => tracing::info!(hand = %inst.hand_id, "service hand restarted"),
                        // Reported, not retried in a tight loop: the next tick is
                        // a minute away, which is the right pace for something
                        // that pulls images and waits on health checks.
                        Err(e) => tracing::warn!(
                            hand = %inst.hand_id,
                            error = %e,
                            "could not restart service hand"
                        ),
                    }
                }
            }

            let mut action = "none";
            if status == RuntimeStatus::Stopped {
                let due = last_start_attempt
                    .is_none_or(|t| t.elapsed() >= std::time::Duration::from_secs(600));
                if due {
                    last_start_attempt = Some(tokio::time::Instant::now());
                    if freeco_hands::container::try_start_runtime().await {
                        info!("container runtime recovered");
                        previous = None; // re-announce the new state next tick
                        action = "started runtime: recovered";
                    } else {
                        action = "started runtime: FAILED";
                    }
                } else {
                    action = "runtime stopped; waiting out the retry backoff";
                }
            }
            write_watchdog_heartbeat(&kernel.config.home_dir, &status, gap.as_secs(), action);
        }
    });
}

/// Record what the watchdog saw and did on its last tick.
///
/// The daemon's log goes wherever the process that launched it points stdout,
/// and a daemon started without that redirected leaves no trace: when the
/// container runtime failed to come back after sleep, there was no way to tell
/// whether the watchdog had tried, failed, or never run. This file is written
/// by the watchdog itself, on every tick, so the question always has an
/// answer. One small overwrite per minute, never an append that grows.
fn write_watchdog_heartbeat(
    home: &std::path::Path,
    status: &freeco_hands::container::RuntimeStatus,
    gap_secs: u64,
    action: &str,
) {
    let dir = home.join("logs");
    if std::fs::create_dir_all(&dir).is_err() {
        return;
    }
    let body = serde_json::json!({
        "checked_at": chrono::Utc::now().to_rfc3339(),
        "runtime": format!("{status:?}"),
        "seconds_since_previous_tick": gap_secs,
        "resumed_from_sleep": gap_secs > 180,
        "action": action,
        "pid": std::process::id(),
    });
    let _ = std::fs::write(
        dir.join("watchdog.json"),
        serde_json::to_string_pretty(&body).unwrap_or_default(),
    );
}

/// Create an encrypted recovery point daily. Individual failures are logged and
/// never prevent the local control plane from starting.
fn start_backup_scheduler(
    home_dir: std::path::PathBuf,
    data_dir: std::path::PathBuf,
    db_path: std::path::PathBuf,
) {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(std::time::Duration::from_secs(24 * 60 * 60));
        interval.tick().await;
        loop {
            // Taken before `home_dir` moves into the blocking task below.
            let backups_dir = home_dir.join("backups");
            let home_dir = home_dir.clone();
            let data_dir = data_dir.clone();
            let db_path = db_path.clone();
            let result = tokio::task::spawn_blocking(move || {
                crate::backup::create_backup(&home_dir, &data_dir, &db_path, 7)
            })
            .await;
            match result {
                Ok(Ok(backup)) => info!(path = %backup.path, "scheduled encrypted backup created"),
                Ok(Err(error)) => tracing::warn!(%error, "scheduled encrypted backup failed"),
                Err(error) => tracing::warn!(%error, "scheduled backup task failed"),
            }
            // The archive above covers ~/.freeco-ai only. Service data lives in
            // container volumes, which it never reached -- so it is saved here,
            // on the same schedule. Its retention is lower: one run can be
            // gigabytes, where an archive is megabytes.
            match crate::service_backup::export_service_data(
                &backups_dir,
                crate::service_backup::RETENTION_RUNS,
            )
            .await
            {
                Ok(r) => info!(
                    directory = %r.directory,
                    saved = r.saved.len(),
                    failed = r.failed.len(),
                    "scheduled service data backup"
                ),
                Err(error) => tracing::warn!(%error, "scheduled service data backup failed"),
            }
            interval.tick().await;
        }
    });
}

/// Start the Freeco daemon: boot kernel + HTTP API server.
///
/// This function blocks until Ctrl+C or a shutdown request.
pub async fn run_daemon(
    kernel: FreecoKernel,
    listen_addr: &str,
    daemon_info_path: Option<&Path>,
) -> Result<(), Box<dyn std::error::Error>> {
    let addr: SocketAddr = listen_addr.parse()?;

    let kernel = Arc::new(kernel);
    kernel.set_self_handle();
    kernel.start_background_agents();

    // Config file hot-reload watcher (polls every 30 seconds)
    {
        let k = kernel.clone();
        let config_path = kernel.config.home_dir.join("config.toml");
        tokio::spawn(async move {
            let mut last_modified = std::fs::metadata(&config_path)
                .and_then(|m| m.modified())
                .ok();
            loop {
                tokio::time::sleep(std::time::Duration::from_secs(30)).await;
                let current = std::fs::metadata(&config_path)
                    .and_then(|m| m.modified())
                    .ok();
                if current != last_modified && current.is_some() {
                    last_modified = current;
                    tracing::info!("Config file changed, reloading...");
                    match k.reload_config() {
                        Ok(plan) => {
                            if plan.has_changes() {
                                tracing::info!("Config hot-reload applied: {:?}", plan.hot_actions);
                            } else {
                                tracing::debug!("Config hot-reload: no actionable changes");
                            }
                        }
                        Err(e) => tracing::warn!("Config hot-reload failed: {e}"),
                    }
                }
            }
        });
    }

    let (app, state) = build_router(kernel.clone(), addr).await;

    // Write daemon info file
    if let Some(info_path) = daemon_info_path {
        // Check if another daemon is already running with this PID file
        if info_path.exists() {
            if let Ok(existing) = std::fs::read_to_string(info_path) {
                if let Ok(info) = serde_json::from_str::<DaemonInfo>(&existing) {
                    // PID alive AND the health endpoint responds → truly running
                    if is_process_alive(info.pid) && is_daemon_responding(&info.listen_addr) {
                        return Err(format!(
                            "Another daemon (PID {}) is already running at {}",
                            info.pid, info.listen_addr
                        )
                        .into());
                    }
                }
            }
            // Stale PID file (process dead or different process reused PID), remove it
            info!("Removing stale daemon info file");
            let _ = std::fs::remove_file(info_path);
        }

        let daemon_info = DaemonInfo {
            pid: std::process::id(),
            listen_addr: addr.to_string(),
            started_at: chrono::Utc::now().to_rfc3339(),
            version: env!("CARGO_PKG_VERSION").to_string(),
            platform: std::env::consts::OS.to_string(),
        };
        if let Ok(json) = serde_json::to_string_pretty(&daemon_info) {
            let _ = std::fs::write(info_path, json);
            // SECURITY: Restrict daemon info file permissions (contains PID and port).
            restrict_permissions(info_path);
        }
    }

    info!("Freeco API server listening on http://{addr}");
    info!("WebChat UI available at http://{addr}/",);
    info!("WebSocket endpoint: ws://{addr}/api/agents/{{id}}/ws",);

    // Use SO_REUSEADDR to allow binding immediately after reboot (avoids TIME_WAIT).
    let socket = socket2::Socket::new(
        if addr.is_ipv4() {
            socket2::Domain::IPV4
        } else {
            socket2::Domain::IPV6
        },
        socket2::Type::STREAM,
        None,
    )?;
    socket.set_reuse_address(true)?;
    socket.set_nonblocking(true)?;
    socket.bind(&addr.into())?;
    socket.listen(1024)?;
    let listener = tokio::net::TcpListener::from_std(std::net::TcpListener::from(socket))?;

    // Run server with graceful shutdown.
    // SECURITY: `into_make_service_with_connect_info` injects the peer
    // SocketAddr so the auth middleware can check for loopback connections.
    let api_shutdown = state.shutdown_notify.clone();
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown_signal(api_shutdown))
    .await?;

    // Clean up daemon info file
    if let Some(info_path) = daemon_info_path {
        let _ = std::fs::remove_file(info_path);
    }

    // Stop channel bridges
    if let Some(ref mut b) = *state.bridge_manager.lock().await {
        b.stop().await;
    }

    // Shutdown kernel
    kernel.shutdown();

    info!("Freeco daemon stopped");
    Ok(())
}

/// SECURITY: Restrict file permissions to owner-only (0600) on Unix.
/// On non-Unix platforms this is a no-op.
#[cfg(unix)]
fn restrict_permissions(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
}

#[cfg(not(unix))]
fn restrict_permissions(_path: &Path) {}

/// Read daemon info from the standard location.
pub fn read_daemon_info(home_dir: &Path) -> Option<DaemonInfo> {
    let info_path = home_dir.join("daemon.json");
    let contents = std::fs::read_to_string(info_path).ok()?;
    serde_json::from_str(&contents).ok()
}

/// Wait for an OS termination signal OR an API shutdown request.
///
/// On Unix: listens for SIGINT, SIGTERM, and API notify.
/// On Windows: listens for Ctrl+C and API notify.
async fn shutdown_signal(api_shutdown: Arc<tokio::sync::Notify>) {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut sigint = signal(SignalKind::interrupt()).expect("Failed to listen for SIGINT");
        let mut sigterm = signal(SignalKind::terminate()).expect("Failed to listen for SIGTERM");

        tokio::select! {
            _ = sigint.recv() => {
                info!("Received SIGINT (Ctrl+C), shutting down...");
            }
            _ = sigterm.recv() => {
                info!("Received SIGTERM, shutting down...");
            }
            _ = api_shutdown.notified() => {
                info!("Shutdown requested via API, shutting down...");
            }
        }
    }

    #[cfg(not(unix))]
    {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {
                info!("Ctrl+C received, shutting down...");
            }
            _ = api_shutdown.notified() => {
                info!("Shutdown requested via API, shutting down...");
            }
        }
    }
}

/// Check if a process with the given PID is still alive.
fn is_process_alive(pid: u32) -> bool {
    #[cfg(unix)]
    {
        // Signal 0 checks that the process exists without sending anything.
        // Through libc, not `kill -0`: no argument parsing, and pid 0/1 are
        // never "alive" here (pid 0 would mean the caller's own group).
        // SAFETY: a plain libc call on an integer argument.
        i32::try_from(pid).is_ok_and(|p| p > 1 && unsafe { libc::kill(p, 0) } == 0)
    }

    #[cfg(windows)]
    {
        // tasklist /FI "PID eq N" returns "INFO: No tasks..." when no match,
        // or a table row with the PID when found. Check exit code and that
        // "INFO:" is NOT in the output to confirm the process exists.
        std::process::Command::new("tasklist")
            .args(["/FI", &format!("PID eq {pid}"), "/NH"])
            .output()
            .map(|o| {
                o.status.success() && {
                    let out = String::from_utf8_lossy(&o.stdout);
                    !out.contains("INFO:") && out.contains(&pid.to_string())
                }
            })
            .unwrap_or(false)
    }

    #[cfg(not(any(unix, windows)))]
    {
        let _ = pid;
        false
    }
}

/// Check if an Freeco daemon is actually responding at the given address.
/// This avoids false positives where a different process reused the same PID
/// after a system reboot.
fn is_daemon_responding(addr: &str) -> bool {
    // Quick TCP connect check — don't make a full HTTP request to avoid delays
    let addr_only = addr
        .strip_prefix("http://")
        .or_else(|| addr.strip_prefix("https://"))
        .unwrap_or(addr);
    if let Ok(sock_addr) = addr_only.parse::<std::net::SocketAddr>() {
        std::net::TcpStream::connect_timeout(&sock_addr, std::time::Duration::from_millis(500))
            .is_ok()
    } else {
        // Fallback: try connecting to hostname
        std::net::TcpStream::connect(addr_only)
            .map(|_| true)
            .unwrap_or(false)
    }
}
