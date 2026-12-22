//! Emergency stop: one latch that halts the whole system.
//!
//! The owner's STOP button engages it. While it is engaged no agent run
//! starts, no model is called, no tool runs, and every model call already in
//! flight is cancelled: [`crate::drivers::latched::LatchedDriver`] races each
//! call against [`EmergencyStop::token`], and dropping the request future
//! closes its connection to the provider.
//!
//! The latch is written to `<home>/estop.json` before anything is cancelled,
//! so a restart comes back stopped. It stays engaged until the owner releases
//! it explicitly.

use freeco_types::error::{FreecoError, FreecoResult};
use serde::{Deserialize, Serialize};
use std::future::Future;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use tokio::sync::Notify;

/// The name of the marker file in the FreEco home directory.
pub const ESTOP_FILE: &str = "estop.json";

/// What the owner sees when something is refused because of the stop.
pub const HALTED_MESSAGE: &str =
    "Emergency stop is engaged. Nothing runs until the owner resumes the system.";

/// A one-shot cancellation signal, like a cancellation token.
///
/// Once cancelled it stays cancelled. A released latch hands out a fresh one.
#[derive(Clone, Debug, Default)]
pub struct HaltToken(Arc<TokenInner>);

#[derive(Debug, Default)]
struct TokenInner {
    cancelled: AtomicBool,
    notify: Notify,
}

impl HaltToken {
    /// A token that is not cancelled.
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether the token has been cancelled.
    pub fn is_cancelled(&self) -> bool {
        self.0.cancelled.load(Ordering::SeqCst)
    }

    /// Cancel the token and wake everything waiting on it.
    pub fn cancel(&self) {
        self.0.cancelled.store(true, Ordering::SeqCst);
        self.0.notify.notify_waiters();
    }

    /// Resolves once the token is cancelled (at once if it already is).
    pub async fn cancelled(&self) {
        loop {
            let notified = self.0.notify.notified();
            tokio::pin!(notified);
            // Register before checking, so a cancel between the check and
            // the await is not missed.
            notified.as_mut().enable();
            if self.is_cancelled() {
                return;
            }
            notified.await;
        }
    }
}

/// Who engaged the stop, when and why. Stored in `estop.json`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct EstopRecord {
    /// RFC 3339 time the stop was engaged.
    pub engaged_at: String,
    /// Who engaged it (`dashboard`, `tray`, `cli`, ...).
    pub actor: String,
    /// Why, in the owner's or the caller's words.
    pub reason: String,
}

/// The process-wide emergency-stop latch.
#[derive(Debug)]
pub struct EmergencyStop {
    engaged: AtomicBool,
    token: RwLock<HaltToken>,
    record: RwLock<Option<EstopRecord>>,
    /// `<home>/estop.json`, or `None` for a latch that is not persisted.
    path: Option<PathBuf>,
    /// Held for the whole of `engage` and `release`, so the marker, the
    /// flag, the record and the token always change together. Without it a
    /// STOP pressed during a release could be undone in memory while the
    /// marker stays on disk.
    transition: Mutex<()>,
}

impl EmergencyStop {
    /// The marker file path for a FreEco home directory.
    pub fn file_path(home: &Path) -> PathBuf {
        home.join(ESTOP_FILE)
    }

    /// Load the latch for `home`: engaged when `estop.json` exists.
    ///
    /// A marker that cannot be read or parsed still counts as engaged: the
    /// stop fails closed.
    pub fn load(home: &Path) -> Self {
        let path = Self::file_path(home);
        let record = if path.exists() {
            let parsed = std::fs::read_to_string(&path)
                .ok()
                .and_then(|s| serde_json::from_str::<EstopRecord>(&s).ok());
            Some(parsed.unwrap_or_else(|| EstopRecord {
                engaged_at: String::new(),
                actor: "unknown".to_string(),
                reason: "estop.json present".to_string(),
            }))
        } else {
            None
        };
        let engaged = record.is_some();
        let token = HaltToken::new();
        if engaged {
            token.cancel();
        }
        Self {
            engaged: AtomicBool::new(engaged),
            token: RwLock::new(token),
            record: RwLock::new(record),
            path: Some(path),
            transition: Mutex::new(()),
        }
    }

    /// A latch that lives in memory only (tests, tools without a home).
    pub fn in_memory() -> Self {
        Self {
            engaged: AtomicBool::new(false),
            token: RwLock::new(HaltToken::new()),
            record: RwLock::new(None),
            path: None,
            transition: Mutex::new(()),
        }
    }

    /// Whether the stop is engaged.
    pub fn is_engaged(&self) -> bool {
        self.engaged.load(Ordering::SeqCst)
    }

    /// `Err(Halted)` while engaged.
    pub fn check(&self) -> FreecoResult<()> {
        if self.is_engaged() {
            Err(FreecoError::Halted)
        } else {
            Ok(())
        }
    }

    /// The current cancellation token. Cancelled while engaged; a release
    /// replaces it with a fresh one.
    pub fn token(&self) -> HaltToken {
        self.token.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Who engaged the stop and when, while it is engaged.
    pub fn record(&self) -> Option<EstopRecord> {
        self.record
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Engage the stop. Returns `Ok(true)` when it was not engaged before.
    ///
    /// The marker is written and synced to disk first, then the flag is set,
    /// then the token is cancelled. A failed write still engages the stop in
    /// memory -- stopping never waits on the disk -- and the error is
    /// returned so the caller can report that it will not survive a restart.
    ///
    /// Engaging again while engaged keeps the first record; the marker is
    /// rewritten with that same record, so disk and memory agree and a
    /// marker write that failed before is retried.
    pub fn engage(&self, actor: &str, reason: &str) -> std::io::Result<bool> {
        let _transition = self.transition.lock().unwrap_or_else(|e| e.into_inner());
        let was = self.is_engaged();
        let rec = self
            .record()
            .filter(|_| was)
            .unwrap_or_else(|| EstopRecord {
                engaged_at: chrono::Utc::now().to_rfc3339(),
                actor: actor.to_string(),
                reason: reason.to_string(),
            });
        let persisted = match &self.path {
            Some(p) => write_marker_file(p, &rec),
            None => Ok(()),
        };
        *self.record.write().unwrap_or_else(|e| e.into_inner()) = Some(rec);
        self.engaged.store(true, Ordering::SeqCst);
        self.token().cancel();
        persisted.map(|_| !was)
    }

    /// Release the stop. Returns `Ok(true)` when it was engaged.
    ///
    /// The marker is removed first; if that fails the stop stays engaged
    /// (fail closed) and the error is returned.
    pub fn release(&self) -> std::io::Result<bool> {
        let _transition = self.transition.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(p) = &self.path {
            match std::fs::remove_file(p) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
        }
        // A fresh token before the flag clears: anything that sees the
        // latch released also gets a token that is not cancelled.
        *self.token.write().unwrap_or_else(|e| e.into_inner()) = HaltToken::new();
        *self.record.write().unwrap_or_else(|e| e.into_inner()) = None;
        Ok(self.engaged.swap(false, Ordering::SeqCst))
    }

    /// Run `fut` unless the stop is or becomes engaged.
    ///
    /// Checks first, then races `fut` against the token. When the stop wins,
    /// `fut` is dropped, which cancels whatever it was doing.
    pub async fn guard<F: Future>(&self, fut: F) -> FreecoResult<F::Output> {
        self.check()?;
        let token = self.token();
        tokio::select! {
            biased;
            _ = token.cancelled() => Err(FreecoError::Halted),
            out = fut => Ok(out),
        }
    }
}

/// Write the marker file for an engaged stop (write, sync, then rename).
///
/// Used by the latch, and by anything that must stop a daemon it cannot
/// reach: the next start comes back stopped.
pub fn write_marker(home: &Path, actor: &str, reason: &str) -> std::io::Result<()> {
    let rec = EstopRecord {
        engaged_at: chrono::Utc::now().to_rfc3339(),
        actor: actor.to_string(),
        reason: reason.to_string(),
    };
    write_marker_file(&EmergencyStop::file_path(home), &rec)
}

fn write_marker_file(path: &Path, rec: &EstopRecord) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let body = serde_json::to_vec_pretty(rec).map_err(std::io::Error::other)?;
    let tmp = path.with_extension("json.tmp");
    {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(&body)?;
        f.sync_all()?;
    }
    std::fs::rename(&tmp, path)
}

static GLOBAL: OnceLock<Arc<EmergencyStop>> = OnceLock::new();

/// Install the process-wide latch. The first call wins; later calls (a
/// second kernel in the same process, as in tests) are ignored and return
/// `false`.
pub fn install_global(latch: Arc<EmergencyStop>) -> bool {
    GLOBAL.set(latch).is_ok()
}

/// The process-wide latch, once a kernel has installed it.
pub fn global() -> Option<&'static Arc<EmergencyStop>> {
    GLOBAL.get()
}

/// The latch for code that may or may not have a kernel handle: the
/// kernel's own when there is one, otherwise the process-wide latch.
pub fn latch_for(
    kernel: Option<&Arc<dyn crate::kernel_handle::KernelHandle>>,
) -> Option<Arc<EmergencyStop>> {
    kernel
        .and_then(|k| k.emergency_stop())
        .or_else(|| global().cloned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn engage_and_release_in_memory() {
        let latch = EmergencyStop::in_memory();
        assert!(!latch.is_engaged());
        assert!(latch.check().is_ok());
        assert!(latch.engage("test", "why").unwrap());
        assert!(latch.is_engaged());
        assert!(matches!(latch.check(), Err(FreecoError::Halted)));
        assert!(latch.token().is_cancelled());
        // A second engage is not a new one.
        assert!(!latch.engage("test", "again").unwrap());
        assert_eq!(latch.record().unwrap().reason, "why");
        assert!(latch.release().unwrap());
        assert!(!latch.is_engaged());
        assert!(!latch.token().is_cancelled());
        assert!(latch.record().is_none());
    }

    #[test]
    fn persists_across_load() {
        let tmp = tempfile::tempdir().unwrap();
        let latch = EmergencyStop::load(tmp.path());
        assert!(!latch.is_engaged());
        latch.engage("dashboard", "owner pressed STOP").unwrap();
        assert!(EmergencyStop::file_path(tmp.path()).exists());

        // A "restart": a new latch from the same home comes back engaged.
        let again = EmergencyStop::load(tmp.path());
        assert!(again.is_engaged());
        assert!(again.token().is_cancelled());
        assert_eq!(again.record().unwrap().actor, "dashboard");

        again.release().unwrap();
        assert!(!EmergencyStop::file_path(tmp.path()).exists());
        assert!(!EmergencyStop::load(tmp.path()).is_engaged());
    }

    #[test]
    fn repeat_engage_keeps_disk_and_memory_in_step() {
        let tmp = tempfile::tempdir().unwrap();
        let latch = EmergencyStop::load(tmp.path());
        assert!(latch.engage("dashboard", "first").unwrap());
        assert!(!latch.engage("tray", "second").unwrap());
        assert_eq!(latch.record().unwrap().reason, "first");
        assert_eq!(
            EmergencyStop::load(tmp.path()).record().unwrap().reason,
            "first"
        );
    }

    #[test]
    fn concurrent_engage_and_release_never_split_disk_from_memory() {
        // Whatever order engage and release land in, the marker on disk and
        // the flag in memory must agree once both are done.
        for _ in 0..200 {
            let tmp = tempfile::tempdir().unwrap();
            let latch = Arc::new(EmergencyStop::load(tmp.path()));
            latch.engage("test", "first").unwrap();
            let a = Arc::clone(&latch);
            let b = Arc::clone(&latch);
            let t1 = std::thread::spawn(move || a.release().unwrap());
            let t2 = std::thread::spawn(move || b.engage("test", "again").unwrap());
            t1.join().unwrap();
            t2.join().unwrap();
            let on_disk = EmergencyStop::file_path(tmp.path()).exists();
            assert_eq!(latch.is_engaged(), on_disk);
            assert_eq!(latch.token().is_cancelled(), on_disk);
            assert_eq!(latch.record().is_some(), on_disk);
        }
    }

    #[test]
    fn unreadable_marker_fails_closed() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(EmergencyStop::file_path(tmp.path()), b"not json").unwrap();
        let latch = EmergencyStop::load(tmp.path());
        assert!(latch.is_engaged());
    }

    #[test]
    fn write_marker_engages_next_load() {
        let tmp = tempfile::tempdir().unwrap();
        write_marker(tmp.path(), "cli", "daemon unreachable").unwrap();
        let latch = EmergencyStop::load(tmp.path());
        assert!(latch.is_engaged());
        assert_eq!(latch.record().unwrap().actor, "cli");
    }

    #[tokio::test]
    async fn guard_cancels_in_flight_work() {
        let latch = Arc::new(EmergencyStop::in_memory());
        let l2 = Arc::clone(&latch);
        let started = std::time::Instant::now();
        let run =
            tokio::spawn(
                async move { l2.guard(tokio::time::sleep(Duration::from_secs(30))).await },
            );
        tokio::time::sleep(Duration::from_millis(50)).await;
        latch.engage("test", "stop").unwrap();
        let out = tokio::time::timeout(Duration::from_secs(1), run)
            .await
            .expect("guard must end within a second")
            .unwrap();
        assert!(matches!(out, Err(FreecoError::Halted)));
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[tokio::test]
    async fn guard_refuses_while_engaged_and_runs_after_release() {
        let latch = EmergencyStop::in_memory();
        latch.engage("test", "stop").unwrap();
        assert!(matches!(
            latch.guard(async { 1 }).await,
            Err(FreecoError::Halted)
        ));
        latch.release().unwrap();
        assert_eq!(latch.guard(async { 2 }).await.unwrap(), 2);
    }
}
