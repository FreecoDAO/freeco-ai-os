//! System-wide keyboard shortcuts for the Freeco desktop app.

use tauri::{Emitter, Manager};
use tauri_plugin_global_shortcut::{Code, Modifiers, ShortcutState};
use tracing::warn;

/// The emergency-stop hotkey: three modifiers, so it is not pressed by
/// accident and no common application binds it.
pub const ESTOP_SHORTCUT: &str = "ctrl+shift+alt+s";

/// Build the global shortcut plugin with 4 system-wide shortcuts:
///
/// - `Ctrl+Shift+O` — Show/focus the Freeco window
/// - `Ctrl+Shift+N` — Show window + navigate to agents page
/// - `Ctrl+Shift+C` — Show window + navigate to chat page
/// - `Ctrl+Shift+Alt+S` — EMERGENCY STOP: halt the whole system in-process,
///   without opening the window (same as the tray's Emergency STOP)
///
/// Returns `Result` so `lib.rs` can handle registration failure gracefully.
pub fn build_shortcut_plugin<R: tauri::Runtime>(
) -> Result<tauri::plugin::TauriPlugin<R>, tauri_plugin_global_shortcut::Error> {
    let plugin = tauri_plugin_global_shortcut::Builder::new()
        .with_shortcuts([
            "ctrl+shift+o",
            "ctrl+shift+n",
            "ctrl+shift+c",
            ESTOP_SHORTCUT,
        ])?
        .with_handler(|app, shortcut, event| {
            if event.state != ShortcutState::Pressed {
                return;
            }

            // The emergency stop comes first and does nothing else: no window
            // is raised, so a single key press halts everything.
            if shortcut.matches(
                Modifiers::CONTROL | Modifiers::SHIFT | Modifiers::ALT,
                Code::KeyS,
            ) {
                if !crate::tray::engage_estop(
                    app,
                    "hotkey",
                    "Emergency STOP hotkey (Ctrl+Shift+Alt+S)",
                ) {
                    warn!("Emergency STOP hotkey pressed, but the kernel is not running");
                }
                return;
            }

            // All shortcuts show/focus the window first
            if let Some(w) = app.get_webview_window("main") {
                let _ = w.show();
                let _ = w.unminimize();
                let _ = w.set_focus();
            }

            if shortcut.matches(Modifiers::CONTROL | Modifiers::SHIFT, Code::KeyN) {
                if let Err(e) = app.emit("navigate", "agents") {
                    warn!("Failed to emit navigate event: {e}");
                }
            } else if shortcut.matches(Modifiers::CONTROL | Modifiers::SHIFT, Code::KeyC) {
                if let Err(e) = app.emit("navigate", "chat") {
                    warn!("Failed to emit navigate event: {e}");
                }
            }
            // Ctrl+Shift+O just shows the window (already done above)
        })
        .build();

    Ok(plugin)
}

#[cfg(test)]
mod tests {
    use super::ESTOP_SHORTCUT;
    use tauri_plugin_global_shortcut::{Code, Modifiers, Shortcut};

    #[test]
    fn the_estop_hotkey_parses_to_ctrl_shift_alt_s() {
        let parsed: Shortcut = ESTOP_SHORTCUT.parse().expect("valid shortcut");
        assert!(parsed.matches(
            Modifiers::CONTROL | Modifiers::SHIFT | Modifiers::ALT,
            Code::KeyS
        ));
        // Not one of the window shortcuts.
        assert!(!parsed.matches(Modifiers::CONTROL | Modifiers::SHIFT, Code::KeyS));
    }
}
