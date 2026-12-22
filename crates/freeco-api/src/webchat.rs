//! Embedded WebChat UI served as static HTML.
//!
//! The production dashboard is assembled at compile time from separate
//! HTML/CSS/JS files under `static/` using `include_str!()`. This keeps
//! single-binary deployment while allowing organized source files.
//!
//! Features:
//! - Alpine.js SPA with hash-based routing (10 panels)
//! - Dark/light theme toggle with system preference detection
//! - Responsive layout with collapsible sidebar
//! - Markdown rendering + syntax highlighting (bundled locally)
//! - WebSocket real-time chat with HTTP fallback
//! - Agent management, workflows, memory browser, audit log, and more

use axum::http::header;
use axum::response::IntoResponse;

/// Nonce placeholder in compile-time HTML, replaced at request time.
const NONCE_PLACEHOLDER: &str = "__NONCE__";

/// Compile-time ETag based on the crate version.
/// Not used for the dashboard page (nonce prevents caching) but retained
/// for potential future use by static asset handlers.
#[allow(dead_code)]
const ETAG: &str = concat!("\"freeco-", env!("CARGO_PKG_VERSION"), "\"");

/// Embedded logo PNG for single-binary deployment.
const LOGO_PNG: &[u8] = include_bytes!("../static/logo.png");

/// Embedded favicon ICO for browser tabs.
const FAVICON_ICO: &[u8] = include_bytes!("../static/favicon.ico");

/// GET /logo.png — Serve the Freeco logo.
pub async fn logo_png() -> impl IntoResponse {
    (
        [
            (header::CONTENT_TYPE, "image/png"),
            (header::CACHE_CONTROL, "public, max-age=86400, immutable"),
        ],
        LOGO_PNG,
    )
}

/// GET /favicon.ico — Serve the Freeco favicon.
pub async fn favicon_ico() -> impl IntoResponse {
    (
        [
            (header::CONTENT_TYPE, "image/x-icon"),
            (header::CACHE_CONTROL, "public, max-age=86400, immutable"),
        ],
        FAVICON_ICO,
    )
}

/// Self-hosted web fonts, so the dashboard makes no request to Google.
///
/// The page used to load Inter and Geist Mono from fonts.googleapis.com and
/// fonts.gstatic.com, which sent the viewer's IP address and browser to Google
/// on every single page load -- the only third-party request the dashboard
/// made. Both families are SIL Open Font License 1.1, so they ship here.
///
/// A fixed table rather than a directory read: the name in the URL only ever
/// selects one of these compiled-in files, so no request can reach the disk.
const FONT_FILES: &[(&str, &[u8])] = &[
    (
        "geist-mono-cyrillic-ext.woff2",
        include_bytes!("../static/fonts/geist-mono-cyrillic-ext.woff2"),
    ),
    (
        "geist-mono-cyrillic.woff2",
        include_bytes!("../static/fonts/geist-mono-cyrillic.woff2"),
    ),
    (
        "geist-mono-latin-ext.woff2",
        include_bytes!("../static/fonts/geist-mono-latin-ext.woff2"),
    ),
    (
        "geist-mono-latin.woff2",
        include_bytes!("../static/fonts/geist-mono-latin.woff2"),
    ),
    (
        "geist-mono-vietnamese.woff2",
        include_bytes!("../static/fonts/geist-mono-vietnamese.woff2"),
    ),
    (
        "inter-cyrillic-ext.woff2",
        include_bytes!("../static/fonts/inter-cyrillic-ext.woff2"),
    ),
    (
        "inter-cyrillic.woff2",
        include_bytes!("../static/fonts/inter-cyrillic.woff2"),
    ),
    (
        "inter-greek-ext.woff2",
        include_bytes!("../static/fonts/inter-greek-ext.woff2"),
    ),
    (
        "inter-greek.woff2",
        include_bytes!("../static/fonts/inter-greek.woff2"),
    ),
    (
        "inter-latin-ext.woff2",
        include_bytes!("../static/fonts/inter-latin-ext.woff2"),
    ),
    (
        "inter-latin.woff2",
        include_bytes!("../static/fonts/inter-latin.woff2"),
    ),
    (
        "inter-vietnamese.woff2",
        include_bytes!("../static/fonts/inter-vietnamese.woff2"),
    ),
];

/// The @font-face rules pointing at the files above.
const FONTS_CSS: &str = include_str!("../static/fonts/fonts.css");

/// GET /fonts/{name} — serve one of the compiled-in font files.
/// The three KaTeX files, compiled in and served same-origin: the old
/// loader pulled them from cdn.jsdelivr.net at runtime, which needed a
/// blanket script host in the CSP. Served read-only, exact-name matches.
pub async fn vendor_file(
    axum::extract::Path(name): axum::extract::Path<String>,
) -> axum::response::Response {
    let (ctype, body): (&str, &'static [u8]) = match name.as_str() {
        "katex.min.js" => (
            "application/javascript; charset=utf-8",
            include_bytes!("../static/vendor/katex.min.js"),
        ),
        "auto-render.min.js" => (
            "application/javascript; charset=utf-8",
            include_bytes!("../static/vendor/auto-render.min.js"),
        ),
        "katex.min.css" => (
            "text/css; charset=utf-8",
            include_bytes!("../static/vendor/katex.min.css"),
        ),
        _ => return (axum::http::StatusCode::NOT_FOUND, "not found").into_response(),
    };
    (
        [
            (header::CONTENT_TYPE, ctype),
            (header::CACHE_CONTROL, "public, max-age=86400"),
        ],
        body,
    )
        .into_response()
}

pub async fn font_file(
    axum::extract::Path(name): axum::extract::Path<String>,
) -> axum::response::Response {
    if name == "fonts.css" {
        return (
            [
                (header::CONTENT_TYPE, "text/css; charset=utf-8"),
                (header::CACHE_CONTROL, "public, max-age=86400"),
            ],
            FONTS_CSS,
        )
            .into_response();
    }
    match FONT_FILES.iter().find(|(n, _)| *n == name) {
        Some((_, bytes)) => (
            [
                (header::CONTENT_TYPE, "font/woff2"),
                (header::CACHE_CONTROL, "public, max-age=31536000, immutable"),
            ],
            *bytes,
        )
            .into_response(),
        None => axum::http::StatusCode::NOT_FOUND.into_response(),
    }
}

/// StarNet sprites for the Starnet view (MIT, see
/// `static/starnet/THIRD_PARTY_NOTICES.md`): six generic characters in six
/// poses each plus four pieces of furniture, about 71 KB in all.
///
/// A fixed table, like the fonts: the name in the URL only selects one of
/// these compiled-in files, so no request can reach the disk.
const STARNET_FILES: &[(&str, &[u8])] = &[
    (
        "alien-blink_south.png",
        include_bytes!("../static/starnet/alien-blink_south.png"),
    ),
    (
        "alien-gesture_south_0.png",
        include_bytes!("../static/starnet/alien-gesture_south_0.png"),
    ),
    (
        "alien-gesture_south_2.png",
        include_bytes!("../static/starnet/alien-gesture_south_2.png"),
    ),
    (
        "alien-gesture_south_4.png",
        include_bytes!("../static/starnet/alien-gesture_south_4.png"),
    ),
    (
        "alien-gesture_south_6.png",
        include_bytes!("../static/starnet/alien-gesture_south_6.png"),
    ),
    (
        "alien-sit_south.png",
        include_bytes!("../static/starnet/alien-sit_south.png"),
    ),
    (
        "astronaut-blink_south.png",
        include_bytes!("../static/starnet/astronaut-blink_south.png"),
    ),
    (
        "astronaut-gesture_south_0.png",
        include_bytes!("../static/starnet/astronaut-gesture_south_0.png"),
    ),
    (
        "astronaut-gesture_south_2.png",
        include_bytes!("../static/starnet/astronaut-gesture_south_2.png"),
    ),
    (
        "astronaut-gesture_south_4.png",
        include_bytes!("../static/starnet/astronaut-gesture_south_4.png"),
    ),
    (
        "astronaut-gesture_south_6.png",
        include_bytes!("../static/starnet/astronaut-gesture_south_6.png"),
    ),
    (
        "astronaut-sit_south.png",
        include_bytes!("../static/starnet/astronaut-sit_south.png"),
    ),
    (
        "bear-blink_south.png",
        include_bytes!("../static/starnet/bear-blink_south.png"),
    ),
    (
        "bear-gesture_south_0.png",
        include_bytes!("../static/starnet/bear-gesture_south_0.png"),
    ),
    (
        "bear-gesture_south_2.png",
        include_bytes!("../static/starnet/bear-gesture_south_2.png"),
    ),
    (
        "bear-gesture_south_4.png",
        include_bytes!("../static/starnet/bear-gesture_south_4.png"),
    ),
    (
        "bear-gesture_south_6.png",
        include_bytes!("../static/starnet/bear-gesture_south_6.png"),
    ),
    (
        "bear-sit_south.png",
        include_bytes!("../static/starnet/bear-sit_south.png"),
    ),
    (
        "capybara-blink_south.png",
        include_bytes!("../static/starnet/capybara-blink_south.png"),
    ),
    (
        "capybara-gesture_south_0.png",
        include_bytes!("../static/starnet/capybara-gesture_south_0.png"),
    ),
    (
        "capybara-gesture_south_2.png",
        include_bytes!("../static/starnet/capybara-gesture_south_2.png"),
    ),
    (
        "capybara-gesture_south_4.png",
        include_bytes!("../static/starnet/capybara-gesture_south_4.png"),
    ),
    (
        "capybara-gesture_south_6.png",
        include_bytes!("../static/starnet/capybara-gesture_south_6.png"),
    ),
    (
        "capybara-sit_south.png",
        include_bytes!("../static/starnet/capybara-sit_south.png"),
    ),
    (
        "furniture-chair.png",
        include_bytes!("../static/starnet/furniture-chair.png"),
    ),
    (
        "furniture-desk.png",
        include_bytes!("../static/starnet/furniture-desk.png"),
    ),
    (
        "furniture-plant.png",
        include_bytes!("../static/starnet/furniture-plant.png"),
    ),
    (
        "furniture-whiteboard.png",
        include_bytes!("../static/starnet/furniture-whiteboard.png"),
    ),
    (
        "robot-blink_south.png",
        include_bytes!("../static/starnet/robot-blink_south.png"),
    ),
    (
        "robot-gesture_south_0.png",
        include_bytes!("../static/starnet/robot-gesture_south_0.png"),
    ),
    (
        "robot-gesture_south_2.png",
        include_bytes!("../static/starnet/robot-gesture_south_2.png"),
    ),
    (
        "robot-gesture_south_4.png",
        include_bytes!("../static/starnet/robot-gesture_south_4.png"),
    ),
    (
        "robot-gesture_south_6.png",
        include_bytes!("../static/starnet/robot-gesture_south_6.png"),
    ),
    (
        "robot-sit_south.png",
        include_bytes!("../static/starnet/robot-sit_south.png"),
    ),
    (
        "skeleton-blink_south.png",
        include_bytes!("../static/starnet/skeleton-blink_south.png"),
    ),
    (
        "skeleton-gesture_south_0.png",
        include_bytes!("../static/starnet/skeleton-gesture_south_0.png"),
    ),
    (
        "skeleton-gesture_south_2.png",
        include_bytes!("../static/starnet/skeleton-gesture_south_2.png"),
    ),
    (
        "skeleton-gesture_south_4.png",
        include_bytes!("../static/starnet/skeleton-gesture_south_4.png"),
    ),
    (
        "skeleton-gesture_south_6.png",
        include_bytes!("../static/starnet/skeleton-gesture_south_6.png"),
    ),
    (
        "skeleton-sit_south.png",
        include_bytes!("../static/starnet/skeleton-sit_south.png"),
    ),
];

/// GET /starnet/{name} — serve one of the compiled-in Starnet sprites.
pub async fn starnet_file(
    axum::extract::Path(name): axum::extract::Path<String>,
) -> axum::response::Response {
    match STARNET_FILES.iter().find(|(n, _)| *n == name) {
        Some((_, bytes)) => (
            [
                (header::CONTENT_TYPE, "image/png"),
                (header::CACHE_CONTROL, "public, max-age=86400"),
            ],
            *bytes,
        )
            .into_response(),
        None => axum::http::StatusCode::NOT_FOUND.into_response(),
    }
}

/// Embedded PWA manifest for installable web app support.
const MANIFEST_JSON: &str = include_str!("../static/manifest.json");

/// Embedded service worker for PWA support.
const SW_JS: &str = include_str!("../static/sw.js");

/// GET /manifest.json — Serve the PWA web app manifest.
pub async fn manifest_json() -> impl IntoResponse {
    (
        [
            (header::CONTENT_TYPE, "application/manifest+json"),
            (header::CACHE_CONTROL, "public, max-age=86400, immutable"),
        ],
        MANIFEST_JSON,
    )
}

/// GET /sw.js — Serve the PWA service worker.
pub async fn sw_js() -> impl IntoResponse {
    (
        [
            (header::CONTENT_TYPE, "application/javascript"),
            (header::CACHE_CONTROL, "no-cache"),
        ],
        SW_JS,
    )
}

/// GET / — Serve the Freeco Dashboard single-page application.
///
/// Generates a unique CSP nonce on every request and injects it into both
/// the `<script>` tags and the `Content-Security-Policy` header. This
/// replaces `'unsafe-inline'` so only our own scripts execute.
pub async fn webchat_page() -> impl IntoResponse {
    let nonce = uuid::Uuid::new_v4().to_string();
    let html = WEBCHAT_HTML.replace(NONCE_PLACEHOLDER, &nonce);
    // 'unsafe-eval' is required by the standard Alpine.js build the dashboard
    // ships: it compiles every x-data / @click expression with
    // `new AsyncFunction`. Without it each handler throws EvalError, so no
    // button works - including Skip and Set password on the sign-in prompt,
    // which then cannot be dismissed. Moving to the Alpine CSP build would
    // let this go; until then, removing it breaks the whole dashboard.
    let csp = format!(
        "default-src 'self'; \
         script-src 'self' 'nonce-{nonce}' 'unsafe-eval'; \
         style-src 'self' 'unsafe-inline' https://cdn.jsdelivr.net; \
         img-src 'self' data: blob:; \
         connect-src 'self' ws://localhost:* ws://127.0.0.1:* wss://localhost:* wss://127.0.0.1:* https://cdn.jsdelivr.net https://api.github.com; \
         font-src 'self' https://cdn.jsdelivr.net; \
         media-src 'self' blob:; \
         frame-src 'self' blob:; \
         object-src 'none'; \
         base-uri 'self'; \
         form-action 'self'"
    );
    (
        [
            (header::CONTENT_TYPE, "text/html; charset=utf-8".to_string()),
            (
                header::HeaderName::from_static("content-security-policy"),
                csp,
            ),
            (header::CACHE_CONTROL, "no-store".to_string()),
        ],
        html,
    )
}

/// The embedded HTML/CSS/JS for the Freeco Dashboard.
///
/// Assembled at compile time from organized static files.
/// All vendor libraries (Alpine.js, marked.js, highlight.js) are bundled
/// locally — no CDN dependency. Alpine.js is included LAST because it
/// immediately processes x-data directives and fires alpine:init on load.
/// KaTeX is loaded dynamically from jsdelivr CDN when needed for LaTeX rendering.
const WEBCHAT_HTML: &str = concat!(
    include_str!("../static/index_head.html"),
    "<style>\n",
    include_str!("../static/css/theme.css"),
    "\n",
    include_str!("../static/css/layout.css"),
    "\n",
    include_str!("../static/css/components.css"),
    "\n",
    include_str!("../static/vendor/github-dark.min.css"),
    "\n</style>\n",
    include_str!("../static/index_body.html"),
    // Vendor libs: marked + highlight first (used by app.js), then Chart.js
    "<script nonce=\"__NONCE__\">\n",
    include_str!("../static/vendor/marked.min.js"),
    "\n",
    include_str!("../static/vendor/dompurify.min.js"),
    "\n</script>\n",
    "<script nonce=\"__NONCE__\">\n",
    include_str!("../static/vendor/highlight.min.js"),
    "\n</script>\n",
    "<script nonce=\"__NONCE__\">\n",
    include_str!("../static/vendor/chart.umd.min.js"),
    "\n</script>\n",
    // App code
    "<script nonce=\"__NONCE__\">\n",
    include_str!("../static/js/api.js"),
    "\n",
    include_str!("../static/js/app.js"),
    "\n",
    include_str!("../static/js/pages/overview.js"),
    "\n",
    include_str!("../static/js/katex.js"),
    "\n",
    // Shared chat behaviour, before the pages that mix it in.
    include_str!("../static/js/shared/inline-approvals.js"),
    "\n",
    include_str!("../static/js/pages/chat.js"),
    "\n",
    include_str!("../static/js/pages/agents.js"),
    "\n",
    include_str!("../static/js/pages/projects.js"),
    "\n",
    include_str!("../static/js/pages/teams.js"),
    "\n",
    include_str!("../static/js/pages/chamber.js"),
    "\n",
    include_str!("../static/js/pages/sidenav.js"),
    "\n",
    include_str!("../static/js/pages/live.js"),
    "\n",
    include_str!("../static/js/pages/starnet.js"),
    "\n",
    include_str!("../static/js/pages/workflows.js"),
    "\n",
    include_str!("../static/js/pages/workflow-builder.js"),
    "\n",
    include_str!("../static/js/pages/channels.js"),
    "\n",
    include_str!("../static/js/pages/skills.js"),
    "\n",
    include_str!("../static/js/pages/hands.js"),
    "\n",
    include_str!("../static/js/pages/scheduler.js"),
    "\n",
    include_str!("../static/js/pages/settings.js"),
    "\n",
    include_str!("../static/js/pages/usage.js"),
    "\n",
    include_str!("../static/js/pages/sessions.js"),
    "\n",
    include_str!("../static/js/pages/logs.js"),
    "\n",
    include_str!("../static/js/pages/wizard.js"),
    "\n",
    include_str!("../static/js/pages/approvals.js"),
    "\n",
    include_str!("../static/js/pages/comms.js"),
    "\n",
    include_str!("../static/js/pages/runtime.js"),
    "\n",
    include_str!("../static/js/pages/assistant.js"),
    "\n</script>\n",
    // Alpine.js MUST be last — it processes x-data and fires alpine:init
    "<script nonce=\"__NONCE__\">\n",
    include_str!("../static/vendor/alpine.min.js"),
    "\n</script>\n",
    "</body></html>"
);

#[cfg(test)]
mod tests {
    use super::*;

    /// The characters and poses `static/js/pages/starnet.js` asks for.
    const CHARACTERS: [&str; 6] = [
        "astronaut",
        "robot",
        "alien",
        "capybara",
        "bear",
        "skeleton",
    ];
    const POSES: [&str; 6] = [
        "sit_south",
        "blink_south",
        "gesture_south_0",
        "gesture_south_2",
        "gesture_south_4",
        "gesture_south_6",
    ];
    const FURNITURE: [&str; 4] = ["desk", "chair", "plant", "whiteboard"];

    #[test]
    fn every_starnet_sprite_is_a_png() {
        for (name, bytes) in STARNET_FILES {
            assert!(name.ends_with(".png"), "{name}");
            assert_eq!(&bytes[..8], b"\x89PNG\r\n\x1a\n", "{name} is not a PNG");
        }
    }

    #[test]
    fn every_sprite_the_page_asks_for_is_served() {
        let have = |n: &str| STARNET_FILES.iter().any(|(f, _)| *f == n);
        for c in CHARACTERS {
            for p in POSES {
                assert!(have(&format!("{c}-{p}.png")), "{c}-{p}.png");
            }
        }
        for f in FURNITURE {
            assert!(have(&format!("furniture-{f}.png")), "furniture-{f}.png");
        }
        assert_eq!(
            STARNET_FILES.len(),
            CHARACTERS.len() * POSES.len() + FURNITURE.len()
        );
    }

    /// The page's own lists match the ones above, so the two cannot drift.
    #[test]
    fn the_page_names_the_same_sprites() {
        let js = include_str!("../static/js/pages/starnet.js");
        for name in CHARACTERS
            .iter()
            .chain(POSES.iter())
            .chain(FURNITURE.iter())
        {
            assert!(
                js.contains(&format!("'{name}'")),
                "starnet.js does not list {name}"
            );
        }
    }

    /// Kept small enough to compile into the binary without a second thought.
    #[test]
    fn the_sprites_stay_small() {
        let total: usize = STARNET_FILES.iter().map(|(_, b)| b.len()).sum();
        assert!(total < 2 * 1024 * 1024, "{total} bytes");
    }

    #[tokio::test]
    async fn an_unknown_sprite_is_not_found() {
        let res = starnet_file(axum::extract::Path("../Cargo.toml".to_string())).await;
        assert_eq!(res.status(), axum::http::StatusCode::NOT_FOUND);
        let res = starnet_file(axum::extract::Path("robot-sit_south.png".to_string())).await;
        assert_eq!(res.status(), axum::http::StatusCode::OK);
        assert_eq!(res.headers()[header::CONTENT_TYPE], "image/png");
    }

    /// The standard Alpine build compiles handlers with `new AsyncFunction`.
    /// Dropping 'unsafe-eval' made every dashboard button dead in v1.0.1,
    /// including the sign-in prompt's Skip and Set password.
    #[tokio::test]
    async fn the_page_policy_lets_alpine_run_its_handlers() {
        let res = webchat_page().await.into_response();
        let csp = res.headers()["content-security-policy"].to_str().unwrap();
        let script_src = csp
            .split(';')
            .map(str::trim)
            .find(|d| d.starts_with("script-src"))
            .expect("script-src directive");
        assert!(script_src.contains("'unsafe-eval'"), "{script_src}");
        assert!(script_src.contains("'nonce-"), "{script_src}");
        assert!(!script_src.contains("'unsafe-inline'"), "{script_src}");
    }

    #[test]
    fn the_dashboard_includes_the_starnet_page() {
        assert!(WEBCHAT_HTML.contains("Alpine.data('starnetPage'"));
        assert!(WEBCHAT_HTML.contains("x-data=\"starnetPage\""));
    }

    /// Dashboard UX: second sidebar (sideNav) is registered and included
    #[test]
    fn the_dashboard_includes_the_side_nav_panel() {
        assert!(WEBCHAT_HTML.contains("Alpine.data('sideNav'"));
        assert!(WEBCHAT_HTML.contains("x-data=\"sideNav\""));
    }

    /// Dashboard UX: new + menu items are present
    #[test]
    fn the_dashboard_plus_menu_has_all_items() {
        // Original items
        assert!(WEBCHAT_HTML.contains("startNew('chat')"));
        assert!(WEBCHAT_HTML.contains("startNew('task')"));
        assert!(WEBCHAT_HTML.contains("startNew('project')"));
        assert!(WEBCHAT_HTML.contains("startNew('team')"));
        assert!(WEBCHAT_HTML.contains("startNew('company')"));
        // New items
        assert!(WEBCHAT_HTML.contains("startNew('agent')"));
        assert!(WEBCHAT_HTML.contains("startNew('scheduled')"));
        assert!(WEBCHAT_HTML.contains("startNew('workflow')"));
    }

    /// Dashboard UX: command palette is registered in app store and has HTML
    #[test]
    fn the_dashboard_includes_command_palette() {
        assert!(WEBCHAT_HTML.contains("paletteOpen"));
        assert!(WEBCHAT_HTML.contains("paletteQuery"));
        assert!(WEBCHAT_HTML.contains("paletteFilter"));
        assert!(WEBCHAT_HTML.contains("paletteExecute"));
        assert!(WEBCHAT_HTML.contains("palette-backdrop"));
        assert!(WEBCHAT_HTML.contains("palette-list"));
        assert!(WEBCHAT_HTML.contains("id=\"palette-input\""));
    }

    /// Dashboard UX: conversation filtering and grouping
    #[test]
    fn the_dashboard_has_conversation_filters() {
        assert!(WEBCHAT_HTML.contains("convFilter"));
        assert!(WEBCHAT_HTML.contains("convGroupBy"));
        assert!(WEBCHAT_HTML.contains("needs-me"));
        assert!(WEBCHAT_HTML.contains("needsYouChats"));
        assert!(WEBCHAT_HTML.contains("groupedChats"));
    }

    /// Dashboard UX: context menu for conversations
    #[test]
    fn the_dashboard_has_conversation_context_menu() {
        assert!(WEBCHAT_HTML.contains("contextMenu"));
        assert!(WEBCHAT_HTML.contains("contextMenuAction"));
        assert!(WEBCHAT_HTML.contains("sn-context-menu"));
        assert!(WEBCHAT_HTML.contains("contextMenuAction('open')"));
        assert!(WEBCHAT_HTML.contains("contextMenuAction('split')"));
        assert!(WEBCHAT_HTML.contains("contextMenuAction('rename')"));
        assert!(WEBCHAT_HTML.contains("contextMenuAction('archive')"));
        assert!(WEBCHAT_HTML.contains("contextMenuAction('delete')"));
    }

    /// Dashboard UX: run and context tabs in chat panel
    #[test]
    fn the_dashboard_chat_panel_has_run_and_context_tabs() {
        assert!(WEBCHAT_HTML.contains("panelTab === 'run'"));
        assert!(WEBCHAT_HTML.contains("panelTab === 'context'"));
        assert!(WEBCHAT_HTML.contains("loadRun"));
        assert!(WEBCHAT_HTML.contains("loadContext"));
        assert!(WEBCHAT_HTML.contains("runHistory"));
        assert!(WEBCHAT_HTML.contains("agentContext"));
    }

    /// Dashboard UX: keyboard shortcuts (Ctrl+K for palette, Escape handling)
    #[test]
    fn the_dashboard_has_keyboard_shortcuts() {
        // Ctrl+K opens palette
        assert!(WEBCHAT_HTML.contains("e.key === 'k'"));
        assert!(WEBCHAT_HTML.contains("openPalette"));
        // Escape closes palette, mobile menu, context menus
        assert!(WEBCHAT_HTML.contains("closePalette"));
        assert!(WEBCHAT_HTML.contains("e.key === 'Escape'"));
        // Arrow keys in palette
        assert!(WEBCHAT_HTML.contains("ArrowDown"));
        assert!(WEBCHAT_HTML.contains("ArrowUp"));
    }

    /// Dashboard UX: x-text used for all user-facing text (no innerHTML injection for user text)
    #[test]
    fn the_dashboard_uses_x_text_for_user_content() {
        // Panel titles use x-text
        assert!(WEBCHAT_HTML.contains("x-text=\"t[1]\""));
        // Menu item labels use x-text
        assert!(WEBCHAT_HTML.contains("x-text=\"cmd.label\""));
        assert!(WEBCHAT_HTML.contains("x-text=\"cmd.hint\""));
        // Conversation titles use x-text
        assert!(WEBCHAT_HTML.contains("x-text=\"chatTitle(c)\""));
        assert!(WEBCHAT_HTML.contains("x-text=\"initials(c.agent_name)\""));
    }
}

#[cfg(test)]
mod security_approval_ui_tests {
    use super::WEBCHAT_HTML;

    /// The security approve route existed with nothing in the dashboard
    /// calling it, so a held manifest could not be approved by clicking.
    #[test]
    fn approvals_page_lists_and_approves_security_holds() {
        assert!(WEBCHAT_HTML.contains("/api/security/pending"));
        assert!(WEBCHAT_HTML.contains("/api/security/approve/"));
        assert!(WEBCHAT_HTML.contains("approveSecurity(p)"));
        assert!(WEBCHAT_HTML.contains("securityPending"));
    }
}
