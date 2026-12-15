//! One instance per data directory holds the background-sync lease and does the background work (sync loop, IDLE
//! watch); the others serve tools from the index and take over when the holder exits or stops refreshing the lease.
//! Any problem with the lock file itself lets the instance work as if it held the lease, so the lock can only help.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use pmb_core::file_lock::is_process_alive;
use pmb_core::js::now_millis;
use pmb_core::logger::logger;
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::store::create_private_dir;

const LEASE_FILE: &str = "background-sync.lock";
const LEASE_STALE_MS: i64 = 2 * 60_000;
const HEARTBEAT: Duration = Duration::from_secs(30);

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LeaseFile {
    token: String,
    pid: f64,
    heartbeat_at: f64,
}

struct Shared {
    path: PathBuf,
    token: String,
    holding: AtomicBool,
}

impl Shared {
    fn lease(&self) -> String {
        json!({ "token": self.token, "pid": std::process::id(), "heartbeatAt": now_millis() })
            .to_string()
    }

    fn write_lease(&self) -> std::io::Result<()> {
        open_owner_only(&self.path, false)?.write_all(self.lease().as_bytes())
    }

    /// The lease on disk; `None` when missing or half-written.
    fn read_lease(&self) -> Option<LeaseFile> {
        serde_json::from_str(&std::fs::read_to_string(&self.path).ok()?).ok()
    }

    fn holds_on_disk(&self) -> bool {
        self.read_lease()
            .is_some_and(|lease| lease.token == self.token)
    }
}

fn open_owner_only(path: &Path, create_new: bool) -> std::io::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true);
    if create_new {
        options.create_new(true);
    } else {
        options.create(true).truncate(true);
    }
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(path)
}

// `process.kill(pid, 0)` in the reference: alive unless the kill fails with anything but EPERM.
fn process_is_alive(pid: f64) -> bool {
    if pid.fract() != 0.0 || !(0.0..=f64::from(u32::MAX)).contains(&pid) {
        return false;
    }
    // INFALLIBLE: integral and within u32 range, checked above.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let pid = pid as u32;
    is_process_alive(pid).unwrap_or(false)
}

/// The background-sync lease of one data directory (`background-sync.lock`).
pub struct SyncLeader {
    data_dir: PathBuf,
    shared: Arc<Shared>,
    heartbeat: Mutex<Option<Sender<()>>>,
}

impl SyncLeader {
    pub fn new(data_dir: impl Into<PathBuf>) -> Self {
        let data_dir = data_dir.into();
        Self {
            shared: Arc::new(Shared {
                path: data_dir.join(LEASE_FILE),
                token: uuid::Uuid::new_v4().to_string(),
                holding: AtomicBool::new(false),
            }),
            data_dir,
            heartbeat: Mutex::new(None),
        }
    }

    pub fn is_holder(&self) -> bool {
        self.shared.holding.load(Ordering::SeqCst)
    }

    /// True when this instance holds the lease (taking it if it is free or stale). Safe to call often.
    pub fn try_acquire(&self) -> bool {
        match self.try_acquire_inner() {
            Ok(held) => held,
            Err(error) => {
                logger().warn(
                    "Background sync lock unavailable; running without it",
                    "SyncLeader",
                    Some(json!({ "error": pmb_core::logger::error_data(&error) })),
                );
                true
            }
        }
    }

    fn try_acquire_inner(&self) -> std::io::Result<bool> {
        let shared = &self.shared;
        if self.is_holder() && shared.holds_on_disk() {
            shared.write_lease()?;
            return Ok(true);
        }
        shared.holding.store(false, Ordering::SeqCst);
        create_private_dir(&self.data_dir)?;
        for _ in 0..2 {
            match open_owner_only(&shared.path, true) {
                Ok(mut file) => {
                    file.write_all(shared.lease().as_bytes())?;
                    return Ok(self.become_holder());
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error),
            }
            let current = shared.read_lease();
            if current
                .as_ref()
                .is_some_and(|lease| lease.token == shared.token)
            {
                return Ok(self.become_holder());
            }
            #[allow(clippy::cast_precision_loss)]
            let now = now_millis() as f64;
            let stale = current.is_none_or(|lease| {
                now - lease.heartbeat_at > LEASE_STALE_MS as f64 || !process_is_alive(lease.pid)
            });
            if !stale {
                return Ok(false);
            }
            // Another instance may have removed it first; the next attempt sorts out who wins.
            let _ = std::fs::remove_file(&shared.path);
        }
        Ok(false)
    }

    pub fn release(&self) {
        // Dropping the sender stops the heartbeat thread.
        self.heartbeat
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if !self.shared.holding.swap(false, Ordering::SeqCst) {
            return;
        }
        // Best effort: a leftover file goes stale and is taken over.
        if self.shared.holds_on_disk() {
            let _ = std::fs::remove_file(&self.shared.path);
        }
    }

    fn become_holder(&self) -> bool {
        self.shared.holding.store(true, Ordering::SeqCst);
        let mut heartbeat = self
            .heartbeat
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if heartbeat.is_none() {
            let (stop, stopped) = mpsc::channel::<()>();
            let shared = Arc::clone(&self.shared);
            std::thread::spawn(move || {
                while let Err(RecvTimeoutError::Timeout) = stopped.recv_timeout(HEARTBEAT) {
                    if shared.holds_on_disk() {
                        // Staleness handles a lease that cannot be refreshed.
                        let _ = shared.write_lease();
                    } else {
                        shared.holding.store(false, Ordering::SeqCst);
                    }
                }
            });
            *heartbeat = Some(stop);
        }
        true
    }
}

impl Drop for SyncLeader {
    fn drop(&mut self) {
        self.heartbeat
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_one_instance_holds_the_lease_and_the_next_takes_over_on_release() {
        let dir = tempfile::tempdir().unwrap();
        let first = SyncLeader::new(dir.path());
        let second = SyncLeader::new(dir.path());
        assert!(first.try_acquire());
        assert!(!second.try_acquire());
        assert!(first.try_acquire(), "the holder keeps it");
        first.release();
        assert!(second.try_acquire());
        second.release();
        assert!(!dir.path().join(LEASE_FILE).exists());
    }

    #[test]
    fn a_lease_from_a_dead_process_or_without_a_recent_heartbeat_is_taken_over() {
        let dir = tempfile::tempdir().unwrap();
        let lock = dir.path().join(LEASE_FILE);
        let write = |text: String| std::fs::write(&lock, text).unwrap();
        write(
            json!({ "token": "x", "pid": 2_147_000_000u32, "heartbeatAt": now_millis() })
                .to_string(),
        );
        let a = SyncLeader::new(dir.path());
        assert!(a.try_acquire(), "its process does not exist");
        a.release();
        write(
            json!({ "token": "y", "pid": std::process::id(), "heartbeatAt": now_millis() - 10 * 60_000 })
                .to_string(),
        );
        let b = SyncLeader::new(dir.path());
        assert!(b.try_acquire(), "no heartbeat for minutes");
        b.release();
        write("not json".into());
        let c = SyncLeader::new(dir.path());
        assert!(c.try_acquire(), "an unreadable lease counts as none");
        c.release();
    }

    #[test]
    fn a_live_recent_lease_of_another_instance_is_respected() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join(LEASE_FILE),
            json!({ "token": "z", "pid": std::process::id(), "heartbeatAt": now_millis() })
                .to_string(),
        )
        .unwrap();
        assert!(!SyncLeader::new(dir.path()).try_acquire());
    }

    // tests/fixtures/sync-leader/gen.mjs: a lease the TypeScript app left behind; its heartbeat is long past.
    #[test]
    fn a_lease_left_by_the_typescript_app_is_read_and_taken_over() {
        let dir = tempfile::tempdir().unwrap();
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/sync-leader/background-sync.lock");
        std::fs::copy(fixture, dir.path().join(LEASE_FILE)).unwrap();
        let leader = SyncLeader::new(dir.path());
        assert!(
            leader.shared.read_lease().is_some(),
            "the reference's lease parses"
        );
        assert!(leader.try_acquire());
        let lease: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(dir.path().join(LEASE_FILE)).unwrap())
                .unwrap();
        let keys: Vec<&String> = lease.as_object().unwrap().keys().collect();
        assert_eq!(keys, ["token", "pid", "heartbeatAt"]);
        leader.release();
    }

    #[test]
    fn a_lock_that_cannot_be_created_never_blocks_the_instance() {
        let dir = tempfile::tempdir().unwrap();
        let blocker = dir.path().join("file");
        std::fs::write(&blocker, "x").unwrap();
        assert!(SyncLeader::new(blocker.join("inside")).try_acquire());
    }
}
