//! Cross-process advisory lock for the JSON-backed stores. Several server processes (Claude Desktop starts more than
//! one) share a data directory, and two load-modify-save cycles racing each other lose one side's write.
//!
//! The lock is `<store>.lock`, created exclusively and holding `<pid>-<uuid>`: the same file and token the TypeScript
//! app writes, so both apps exclude each other on one data directory.

use std::fs::OpenOptions;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use crate::logger::logger;
use crate::regular_file::read_regular_file;

const LOCK_RETRY_MS: u64 = 50;
const LOCK_ACQUIRE_TIMEOUT_MS: u64 = 10_000;
// A lock file older than this is assumed to belong to a process that died while holding it, when its PID cannot be
// checked.
const STALE_LOCK_MS: u128 = 30_000;
const EMPTY_LOCK_STALE_MS: u128 = 2_000;
// Taking over a stale lock is itself a critical section: two waiters that both judge a lock stale would otherwise
// each remove "the" lock, and the second would remove the first's new one. Stealing is serialized behind a guard file
// and the verdict is taken again while holding it.
const STEAL_GUARD_STALE_MS: u128 = 5_000;

#[derive(Debug, thiserror::Error)]
pub enum FileLockError {
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error(
        "Timed out after {LOCK_ACQUIRE_TIMEOUT_MS}ms waiting for lock {path} (held by {owner}). Another process is using the same data directory right now."
    )]
    Timeout { path: String, owner: String },
}

// Windows refuses to open a file another process has just deleted with EPERM/EACCES/EBUSY instead of letting the
// exclusive create succeed; that is contention, not a real failure.
fn is_windows_contention(error: &io::Error) -> bool {
    cfg!(windows) && crate::atomic_write::is_busy(error)
}

fn age_ms(path: &Path) -> Option<u128> {
    let modified = std::fs::metadata(path).ok()?.modified().ok()?;
    Some(
        SystemTime::now()
            .duration_since(modified)
            .map_or(0, |age| age.as_millis()),
    )
}

/// Whether process `pid` exists: `Some(false)` when it does not, `Some(true)` when it does (also when it belongs to
/// another user), `None` when the probe was inconclusive. Sends no signal.
pub fn is_process_alive(pid: u32) -> Option<bool> {
    #[cfg(unix)]
    {
        use rustix::io::Errno;
        let pid = rustix::process::Pid::from_raw(i32::try_from(pid).ok()?)?;
        match rustix::process::test_kill_process(pid) {
            Ok(()) => Some(true),
            Err(Errno::SRCH) => Some(false),
            Err(Errno::PERM) => Some(true),
            Err(_) => None,
        }
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        None
    }
}

fn is_stale(lock_path: &Path) -> bool {
    // Already gone: not stale, just no longer contended.
    let Some(age) = age_ms(lock_path) else {
        return false;
    };
    let content = read_regular_file(lock_path, None).ok();
    // The token encodes its holder's PID: a dead holder's lock is stealable at once, a live one's never, however old.
    let pid = content.as_deref().and_then(|text| {
        let digits: String = text.chars().take_while(char::is_ascii_digit).collect();
        (!digits.is_empty() && text[digits.len()..].starts_with('-'))
            .then(|| digits.parse::<u32>().ok())
            .flatten()
    });
    if let Some(pid) = pid {
        match is_process_alive(pid) {
            Some(false) => return true,
            Some(true) => return false,
            // Inconclusive: fall through to the age check.
            None => {}
        }
    }
    // An empty lock is a holder that crashed between creating the file and writing its token.
    if content.as_deref() == Some("") && age > EMPTY_LOCK_STALE_MS {
        return true;
    }
    age > STALE_LOCK_MS
}

fn steal_stale(lock_path: &Path) -> io::Result<()> {
    let guard = crate::atomic_write::temp_path(lock_path, ".steal");
    match OpenOptions::new().write(true).create_new(true).open(&guard) {
        Ok(file) => drop(file),
        // The guard is being removed right now; look again.
        Err(error) if is_windows_contention(&error) => return Ok(()),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            // Someone else is stealing right now. A guard left by a process that died mid-steal is removed once old.
            if age_ms(&guard).is_some_and(|age| age > STEAL_GUARD_STALE_MS) {
                let _ = std::fs::remove_file(&guard);
            }
            return Ok(());
        }
        Err(error) => return Err(error),
    }
    if is_stale(lock_path) {
        logger().warn(
            &format!(
                "Stale lock file detected, stealing it: {}",
                lock_path.display()
            ),
            "FileLock",
            None,
        );
        let _ = std::fs::remove_file(lock_path);
    }
    let _ = std::fs::remove_file(&guard);
    Ok(())
}

fn create_dir_owner_only(directory: &Path) -> io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(directory)
}

/// A held lock. Dropping it releases the lock, unless another process stole it as stale meanwhile: that lock is
/// theirs now, and removing it would let a third caller in while they still hold it.
#[derive(Debug)]
pub struct FileLockGuard {
    lock_path: PathBuf,
    token: String,
}

impl Drop for FileLockGuard {
    fn drop(&mut self) {
        if read_regular_file(&self.lock_path, None).is_ok_and(|current| current != self.token) {
            return;
        }
        let _ = std::fs::remove_file(&self.lock_path);
    }
}

/// Takes the lock for `store_path`, waiting up to 10 s. Blocking: call it from `spawn_blocking` on a runtime.
pub fn acquire_file_lock(store_path: &Path) -> Result<FileLockGuard, FileLockError> {
    let lock_path = crate::atomic_write::temp_path(store_path, ".lock");
    // A lock is often the first thing written, so it may be what creates the data directory: owner-only.
    if let Some(parent) = lock_path.parent().filter(|p| !p.as_os_str().is_empty()) {
        create_dir_owner_only(parent)?;
    }
    let deadline = Instant::now() + Duration::from_millis(LOCK_ACQUIRE_TIMEOUT_MS);
    let token = format!("{}-{}", std::process::id(), uuid::Uuid::new_v4());
    loop {
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&lock_path)
        {
            Ok(mut file) => {
                if let Err(error) = file.write_all(token.as_bytes()) {
                    // Left behind, a lock without our token is one nobody owns and everybody waits on.
                    drop(file);
                    let _ = std::fs::remove_file(&lock_path);
                    return Err(error.into());
                }
                return Ok(FileLockGuard { lock_path, token });
            }
            Err(error) => {
                let contended_on_windows = is_windows_contention(&error);
                if error.kind() != io::ErrorKind::AlreadyExists && !contended_on_windows {
                    return Err(error.into());
                }
                if !contended_on_windows && is_stale(&lock_path) {
                    steal_stale(&lock_path)?;
                    continue;
                }
                if Instant::now() > deadline {
                    let owner =
                        read_regular_file(&lock_path, None).unwrap_or_else(|_| "unknown".into());
                    return Err(FileLockError::Timeout {
                        path: lock_path.display().to_string(),
                        owner: owner.trim().to_owned(),
                    });
                }
                std::thread::sleep(Duration::from_millis(LOCK_RETRY_MS));
            }
        }
    }
}

/// Runs `f` while holding the lock for `store_path`, against every other process doing the same. The lock is
/// released even when `f` fails or panics.
pub fn with_file_lock<T, E: From<FileLockError>>(
    store_path: &Path,
    f: impl FnOnce() -> Result<T, E>,
) -> Result<T, E> {
    let _guard = acquire_file_lock(store_path)?;
    f()
}

#[cfg(all(test, unix))]
mod tests {
    use std::sync::{Arc, Mutex, mpsc};
    use std::thread;

    use super::*;

    fn backdate(path: &Path, ms: u64) {
        let file = OpenOptions::new().write(true).open(path).unwrap();
        file.set_modified(SystemTime::now() - Duration::from_millis(ms))
            .unwrap();
    }

    fn dead_pid() -> u32 {
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let pid = child.id();
        child.wait().unwrap();
        pid
    }

    fn locked<T>(store: &Path, f: impl FnOnce() -> T) -> T {
        with_file_lock::<_, FileLockError>(store, || Ok(f())).unwrap()
    }

    #[test]
    fn two_concurrent_callers_are_serialized() {
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("store.json");
        let order = Arc::new(Mutex::new(Vec::new()));
        let run = |label: &'static str, ms: u64| {
            let (store, order) = (store.clone(), order.clone());
            thread::spawn(move || {
                locked(&store, || {
                    order.lock().unwrap().push(format!("{label}-start"));
                    thread::sleep(Duration::from_millis(ms));
                    order.lock().unwrap().push(format!("{label}-end"));
                })
            })
        };
        let (a, b) = (run("a", 30), run("b", 5));
        a.join().unwrap();
        b.join().unwrap();
        let order = order.lock().unwrap();
        assert!(
            order[0][..1] == order[1][..1] && order[2][..1] == order[3][..1],
            "interleaved: {order:?}"
        );
    }

    #[test]
    fn the_lock_is_released_even_when_f_fails() {
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("store.json");
        let failed: Result<(), FileLockError> =
            with_file_lock(&store, || Err(io::Error::other("boom").into()));
        assert!(failed.unwrap_err().to_string().contains("boom"));
        assert!(locked(&store, || true));
    }

    #[test]
    fn a_slow_holder_whose_lock_was_stolen_cannot_delete_the_new_owners_lock() {
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("store.json");
        let lock = dir.path().join("store.json.lock");
        let (a_holds_tx, a_holds) = mpsc::channel();
        let (b_holds_tx, b_holds) = mpsc::channel::<()>();
        let windows = Arc::new(Mutex::new((None, None, None)));
        let holder_a = {
            let (store, lock) = (store.clone(), lock.clone());
            thread::spawn(move || {
                locked(&store, || {
                    // Impersonate a dead PID on disk so B steals by the liveness check, not by age.
                    std::fs::write(&lock, "999999-impersonated-dead-holder").unwrap();
                    backdate(&lock, 60_000);
                    a_holds_tx.send(()).unwrap();
                    b_holds.recv_timeout(Duration::from_secs(20)).unwrap();
                })
            })
        };
        a_holds.recv_timeout(Duration::from_secs(20)).unwrap();
        let holder_b = {
            let (store, windows) = (store.clone(), windows.clone());
            thread::spawn(move || {
                locked(&store, || {
                    windows.lock().unwrap().0 = Some(Instant::now());
                    b_holds_tx.send(()).unwrap();
                    thread::sleep(Duration::from_millis(200));
                    windows.lock().unwrap().1 = Some(Instant::now());
                })
            })
        };
        holder_a.join().unwrap();
        let holder_c = {
            let windows = windows.clone();
            thread::spawn(move || {
                locked(&store, || windows.lock().unwrap().2 = Some(Instant::now()))
            })
        };
        holder_b.join().unwrap();
        holder_c.join().unwrap();
        let (b_start, b_end, c_start) = *windows.lock().unwrap();
        assert!(b_start.is_some());
        assert!(
            c_start.unwrap() >= b_end.unwrap(),
            "C must not start until B finishes"
        );
    }

    #[test]
    fn a_lock_older_than_the_stale_threshold_is_stolen() {
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("store.json");
        let lock = dir.path().join("store.json.lock");
        std::fs::write(&lock, "pid-99999-abandoned").unwrap();
        backdate(&lock, 60_000);
        let started = Instant::now();
        assert!(locked(&store, || true));
        // Stolen, not waited for until the 10 s acquire timeout; the margin is for a busy machine.
        assert!(started.elapsed() < Duration::from_secs(8));
    }

    #[test]
    fn a_lock_whose_pid_is_dead_is_stolen_at_once() {
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("store.json");
        std::fs::write(
            dir.path().join("store.json.lock"),
            format!("{}-dead-holder-uuid", dead_pid()),
        )
        .unwrap();
        let started = Instant::now();
        assert!(locked(&store, || true));
        // Stolen, not waited for until the 10 s acquire timeout; the margin is for a busy machine.
        assert!(started.elapsed() < Duration::from_secs(8));
    }

    #[test]
    fn a_lock_whose_pid_is_alive_is_never_stolen_however_old() {
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("store.json");
        let lock = dir.path().join("store.json.lock");
        std::fs::write(&lock, format!("{}-live-holder-uuid", std::process::id())).unwrap();
        backdate(&lock, 60_000);
        let acquired = Arc::new(Mutex::new(false));
        let attempt = {
            let acquired = acquired.clone();
            thread::spawn(move || locked(&store, || *acquired.lock().unwrap() = true))
        };
        thread::sleep(Duration::from_millis(500));
        assert!(
            !*acquired.lock().unwrap(),
            "a live holder's lock must not be stolen"
        );
        std::fs::remove_file(&lock).unwrap();
        attempt.join().unwrap();
        assert!(*acquired.lock().unwrap());
    }

    #[test]
    fn waiters_on_a_dead_processes_lock_still_exclude_each_other() {
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("store.json");
        let pid = dead_pid();
        for trial in 0..60 {
            std::fs::write(&store, "0").unwrap();
            std::fs::write(
                dir.path().join("store.json.lock"),
                format!("{pid}-stale-{trial}"),
            )
            .unwrap();
            let callers: Vec<_> = (0..4)
                .map(|_| {
                    let store = store.clone();
                    thread::spawn(move || {
                        locked(&store, || {
                            let value: u32 =
                                std::fs::read_to_string(&store).unwrap().parse().unwrap();
                            thread::sleep(Duration::from_millis(2));
                            std::fs::write(&store, (value + 1).to_string()).unwrap();
                        })
                    })
                })
                .collect();
            callers.into_iter().for_each(|c| c.join().unwrap());
            assert_eq!(
                std::fs::read_to_string(&store).unwrap(),
                "4",
                "trial {trial}: an update was lost"
            );
        }
    }

    #[test]
    fn a_live_lock_is_never_stolen_however_many_waiters() {
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("store.json");
        let inside = Arc::new(Mutex::new((0, 0)));
        let waiters: Vec<_> = (0..6)
            .map(|_| {
                let (store, inside) = (store.clone(), inside.clone());
                thread::spawn(move || {
                    locked(&store, || {
                        {
                            let mut state = inside.lock().unwrap();
                            state.0 += 1;
                            state.1 = state.1.max(state.0);
                        }
                        thread::sleep(Duration::from_millis(5));
                        inside.lock().unwrap().0 -= 1;
                    })
                })
            })
            .collect();
        waiters.into_iter().for_each(|w| w.join().unwrap());
        assert_eq!(inside.lock().unwrap().1, 1);
    }

    #[test]
    fn an_empty_lock_left_by_a_holder_that_died_before_writing_is_taken_over() {
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("store.json");
        let lock = dir.path().join("store.json.lock");
        std::fs::write(&lock, "").unwrap();
        backdate(&lock, 5_000);
        let started = Instant::now();
        locked(&store, || ());
        // Taken over, not waited for until the 10 s acquire timeout; the margin is for a busy machine.
        assert!(started.elapsed() < Duration::from_secs(8));
    }

    #[test]
    fn a_lock_held_by_a_sigkilled_process_is_reclaimed() {
        let dir = tempfile::tempdir().unwrap();
        let lock = dir.path().join("drafts.json.lock");
        let script = format!(
            "printf '%s-held' \"$$\" > '{}'; exec sleep 30",
            lock.display()
        );
        let mut child = std::process::Command::new("sh")
            .arg("-c")
            .arg(script)
            .spawn()
            .unwrap();
        let waited = Instant::now();
        while !lock.exists() && waited.elapsed() < Duration::from_secs(10) {
            thread::sleep(Duration::from_millis(10));
        }
        thread::sleep(Duration::from_millis(50));
        child.kill().unwrap();
        child.wait().unwrap();
        let started = Instant::now();
        assert_eq!(
            locked(&dir.path().join("drafts.json"), || "acquired"),
            "acquired"
        );
        assert!(started.elapsed() < Duration::from_secs(20));
    }

    #[test]
    fn a_lock_that_is_never_released_times_out_with_the_reference_message() {
        let error = FileLockError::Timeout {
            path: "/d/s.json.lock".into(),
            owner: "1-x".into(),
        };
        assert_eq!(
            error.to_string(),
            "Timed out after 10000ms waiting for lock /d/s.json.lock (held by 1-x). Another process is using the same data directory right now."
        );
    }

    #[test]
    fn process_liveness_probe() {
        assert_eq!(is_process_alive(std::process::id()), Some(true));
        assert_eq!(is_process_alive(dead_pid()), Some(false));
    }
}
