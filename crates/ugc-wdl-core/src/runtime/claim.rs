//! Claims on call cache keys (`[call_cache] claim`), so that runs that start
//! together compute a call they share once.
//!
//! The cache is looked up before a task runs and stored to after it, and
//! nothing between the two tells another process that the result is on its
//! way: two runs started at the same moment each find nothing and each
//! compute. A claim is a file beside the entry, `<key>.claim`, made with an
//! exclusive create by the process that goes on to run the task and removed
//! when its task ends. A process that finds another's claim waits: for the
//! entry to appear (then it's a cache hit), for the claim to go without one
//! (the holder was stopped: it claims the key itself, and whoever else waits
//! then waits for it), or for the claim to go stale.
//!
//! A holder whose task fails says so before it lets go, in a note beside the
//! entry, `<key>.failed`. Everyone who was waiting then runs the task, at
//! once: one of them with the claim, the others without one. Were they to
//! take the claim in turn, a call that fails would be tried by one run after
//! another, and the last of a hundred would hear of it a hundred tasks later.
//! A waiter goes by a note that is new since it began to wait (what the file
//! says, not its time: no two clocks are compared), so one left by an older
//! failure sends nobody off. The note goes when a result is stored for the
//! key.
//!
//! A claim is kept fresh by its holder, which sets the file's modification
//! time every quarter of `claim_stale_after`; one older than that belonged
//! to a process that was killed, and is taken over. No file lock is used:
//! the cache directory is often on a network file system, where locks held
//! by a dead client are another site's problem each.
//!
//! A claim never stands in the way of a result: whatever happens to the
//! file, the worst case is what happens without claims, that a call is
//! computed twice.

use std::collections::HashSet;
use std::fs;
use std::io::{self, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use super::backend::{Report, Reporter};
use super::settings::Settings;
use ugc_wdl_lang::py;

/// How often a waiting process looks again, at first and at most.
const POLL_FIRST: Duration = Duration::from_millis(200);
const POLL_MAX: Duration = Duration::from_secs(5);
/// How long after taking a stale claim over a process looks whether the file
/// is still its own (two may take the same one over at the same moment).
const SETTLE: Duration = Duration::from_millis(300);

/// What trying to claim a key came to.
#[derive(Debug, PartialEq, Eq)]
pub enum Claimed {
    /// This process holds the claim, and runs the task.
    Held,
    /// Another process does (what its claim file says of it).
    Other(String),
}

/// The claims of one run.
pub struct Claims {
    enabled: bool,
    dir: String,
    stale_after: Duration,
    /// What this process writes into its claim files.
    owner: String,
    held: Arc<Mutex<HashSet<String>>>,
    stop: Arc<AtomicBool>,
}

impl Claims {
    /// Claims are made only where a result will be stored and looked for:
    /// with `[call_cache] claim` and both `put` and `get`.
    pub fn new(settings: &Settings, owner: String) -> Claims {
        let enabled =
            settings.call_cache_claim && settings.call_cache_put && settings.call_cache_get;
        let claims = Claims {
            enabled,
            dir: settings.call_cache_dir.clone(),
            stale_after: Duration::from_secs_f64(settings.call_cache_claim_stale_after.max(1.0)),
            owner,
            held: Arc::default(),
            stop: Arc::default(),
        };
        if enabled {
            claims.keep_fresh();
        }
        claims
    }

    pub fn enabled(&self) -> bool {
        self.enabled
    }

    fn path(&self, key: &str) -> String {
        py::join(&self.dir, &format!("{key}.claim"))
    }

    /// The cache entry the claim is for (as `CallCache` names it).
    fn entry(&self, key: &str) -> String {
        py::join(&self.dir, &format!("{key}.json"))
    }

    /// Claim `key`, or say who has.
    pub fn claim(&self, key: &str) -> io::Result<Claimed> {
        let path = self.path(key);
        if let Some(parent) = std::path::Path::new(&path).parent() {
            fs::create_dir_all(parent)?;
        }
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(mut f) => {
                f.write_all(self.owner.as_bytes())?;
                self.held.lock().expect("held").insert(key.to_string());
                Ok(Claimed::Held)
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                let other = fs::read_to_string(&path).unwrap_or_default();
                Ok(Claimed::Other(other.trim().to_string()))
            }
            Err(e) => Err(e),
        }
    }

    /// The note that a holder's task failed.
    fn note(&self, key: &str) -> String {
        py::join(&self.dir, &format!("{key}.failed"))
    }

    /// Let go of a claim this process holds: its task has ended with a result
    /// in the cache, or was stopped.
    pub fn release(&self, key: &str) {
        if self.held.lock().expect("held").remove(key) {
            let _ = fs::remove_file(self.path(key));
        }
    }

    /// Let go of a claim this process holds because its task failed, saying
    /// so first to those who wait (each note differs from the one before).
    pub fn fail(&self, key: &str) {
        if self.held.lock().expect("held").remove(key) {
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos());
            let _ = fs::write(self.note(key), format!("{} {nanos}", self.owner));
            let _ = fs::remove_file(self.path(key));
        }
    }

    /// A result was stored for `key`: the note of a failure before it, if
    /// there is one, has nothing more to say.
    pub fn stored(&self, key: &str) {
        if self.enabled {
            let _ = fs::remove_file(self.note(key));
        }
    }

    /// Wait, in a thread, for another process's claim on `key` to come to
    /// something, then send [`Report::Claim`]: the driver looks the key up
    /// again, and if there is still nothing claims it, or runs the task
    /// whoever holds the claim by then if the holder's task `failed`.
    pub fn wait(&self, key: &str, reporter: Reporter) {
        let (path, entry) = (self.path(key), self.entry(key));
        let (stale_after, owner) = (self.stale_after, self.owner.clone());
        let stop = self.stop.clone();
        let note = self.note(key);
        std::thread::spawn(move || {
            let before = fs::read_to_string(&note).ok();
            let mut pause = POLL_FIRST;
            let mut failed = false;
            loop {
                if stop.load(Ordering::Relaxed) {
                    return;
                }
                std::thread::sleep(pause);
                pause = (pause * 2).min(POLL_MAX);
                if fs::metadata(&entry).is_ok() {
                    break;
                }
                // (looked at before the claim: by now another who waited
                // may hold one, and it is not to be waited for in turn)
                let now = fs::read_to_string(&note).ok();
                if now.is_some() && now != before {
                    failed = true;
                    break;
                }
                match age(&path) {
                    // (gone: the holder was stopped before its task ended)
                    None => break,
                    Some(age) if age > stale_after => {
                        // the holder is dead: write over its claim, and see
                        // after a moment whose the file is
                        if fs::write(&path, owner.as_bytes()).is_ok() {
                            std::thread::sleep(SETTLE);
                            if fs::read_to_string(&path).is_ok_and(|s| s == owner) {
                                let _ = fs::remove_file(&path);
                                break;
                            }
                        }
                    }
                    Some(_) => {}
                }
            }
            let _ = reporter.tx.send(Report::Claim {
                key: reporter.key,
                failed,
            });
        });
    }

    /// Set the modification time of the claims held to now, every quarter of
    /// the time after which one is stale.
    fn keep_fresh(&self) {
        let (dir, held, stop) = (self.dir.clone(), self.held.clone(), self.stop.clone());
        let every = (self.stale_after / 4).max(Duration::from_millis(250));
        std::thread::spawn(move || {
            let tick = Duration::from_millis(250);
            let mut waited = Duration::ZERO;
            while !stop.load(Ordering::Relaxed) {
                std::thread::sleep(tick);
                waited += tick;
                if waited < every {
                    continue;
                }
                waited = Duration::ZERO;
                let keys: Vec<String> = held.lock().expect("held").iter().cloned().collect();
                for key in keys {
                    let path = py::join(&dir, &format!("{key}.claim"));
                    if let Ok(f) = fs::OpenOptions::new().write(true).open(&path) {
                        let _ = f.set_modified(SystemTime::now());
                    }
                }
            }
        });
    }
}

impl Drop for Claims {
    /// The run is over: no claim outlives it.
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let keys: Vec<String> = self.held.lock().expect("held").drain().collect();
        for key in keys {
            let _ = fs::remove_file(self.path(&key));
        }
    }
}

/// How long ago a file was last modified; `None` if it isn't there.
fn age(path: &str) -> Option<Duration> {
    let modified = fs::metadata(path).ok()?.modified().ok()?;
    Some(
        SystemTime::now()
            .duration_since(modified)
            .unwrap_or_default(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    fn claims(dir: &str, owner: &str, stale: f64) -> Claims {
        Claims {
            enabled: true,
            dir: dir.to_string(),
            stale_after: Duration::from_secs_f64(stale),
            owner: owner.to_string(),
            held: Arc::default(),
            stop: Arc::default(),
        }
    }

    fn waited(c: &Claims, key: &str) -> mpsc::Receiver<Report> {
        let (tx, rx) = mpsc::channel();
        c.wait(key, Reporter { key: 7, tx });
        rx
    }

    #[test]
    fn one_holder_and_the_other_told_who() {
        let dir = tempdir("claim-one");
        let (a, b) = (claims(&dir, "run a", 60.0), claims(&dir, "run b", 60.0));
        assert_eq!(a.claim("t/d/k").unwrap(), Claimed::Held);
        assert_eq!(b.claim("t/d/k").unwrap(), Claimed::Other("run a".into()));
        // another key is free
        assert_eq!(b.claim("t/d/other").unwrap(), Claimed::Held);
        a.release("t/d/k");
        assert_eq!(b.claim("t/d/k").unwrap(), Claimed::Held);
        // releasing what one doesn't hold leaves the holder's file
        a.release("t/d/k");
        assert!(fs::metadata(py::join(&dir, "t/d/k.claim")).is_ok());
        drop(b);
        assert!(fs::metadata(py::join(&dir, "t/d/k.claim")).is_err());
    }

    #[test]
    fn a_waiter_hears_of_the_entry_and_of_a_claim_let_go() {
        let dir = tempdir("claim-wait");
        let (a, b) = (claims(&dir, "run a", 60.0), claims(&dir, "run b", 60.0));
        assert_eq!(a.claim("t/d/k").unwrap(), Claimed::Held);
        let rx = waited(&b, "t/d/k");
        assert!(rx.recv_timeout(Duration::from_millis(600)).is_err());
        fs::write(py::join(&dir, "t/d/k.json"), "{}").unwrap();
        assert!(matches!(
            rx.recv_timeout(Duration::from_secs(10)),
            Ok(Report::Claim {
                key: 7,
                failed: false
            })
        ));
        // and without an entry, when the holder lets go
        assert_eq!(a.claim("t/d/stopped").unwrap(), Claimed::Held);
        let rx = waited(&b, "t/d/stopped");
        a.release("t/d/stopped");
        assert!(matches!(
            rx.recv_timeout(Duration::from_secs(10)),
            Ok(Report::Claim {
                key: 7,
                failed: false
            })
        ));
    }

    /// Everyone who waits hears that the holder's task failed, also those
    /// who look after another has taken the claim; one who comes later waits
    /// for that one.
    #[test]
    fn a_failure_is_heard_by_all_who_waited() {
        let dir = tempdir("claim-failed");
        let run = |name: &str| claims(&dir, name, 60.0);
        let (a, b, c, d) = (run("run a"), run("run b"), run("run c"), run("run d"));
        let (key, note) = ("t/d/k", py::join(&dir, "t/d/k.failed"));
        assert_eq!(a.claim(key).unwrap(), Claimed::Held);
        let (rx_b, rx_c) = (waited(&b, key), waited(&c, key));
        std::thread::sleep(Duration::from_millis(100));
        a.fail(key);
        // b is quick, and has the claim before c looks
        assert_eq!(b.claim(key).unwrap(), Claimed::Held);
        for rx in [rx_b, rx_c] {
            assert!(matches!(
                rx.recv_timeout(Duration::from_secs(10)),
                Ok(Report::Claim {
                    key: 7,
                    failed: true
                })
            ));
        }
        assert_eq!(c.claim(key).unwrap(), Claimed::Other("run b".into()));
        // d finds the note of a's failure there already: it waits for b
        let rx_d = waited(&d, key);
        assert!(rx_d.recv_timeout(Duration::from_millis(900)).is_err());
        // and hears of b's own failure, which is another note
        let first = fs::read_to_string(&note).unwrap();
        b.fail(key);
        assert_ne!(fs::read_to_string(&note).unwrap(), first);
        assert!(matches!(
            rx_d.recv_timeout(Duration::from_secs(10)),
            Ok(Report::Claim {
                key: 7,
                failed: true
            })
        ));
        // failing what one doesn't hold says nothing; a result ends the note
        fs::remove_file(&note).unwrap();
        a.fail(key);
        assert!(fs::metadata(&note).is_err());
        assert_eq!(d.claim(key).unwrap(), Claimed::Held);
        d.fail(key);
        d.stored(key);
        assert!(fs::metadata(&note).is_err());
        assert!(fs::metadata(py::join(&dir, "t/d/k.claim")).is_err());
    }

    #[test]
    fn a_stale_claim_is_taken_over_and_a_fresh_one_is_not() {
        let dir = tempdir("claim-stale");
        // a holder that was killed: its file stays, and nothing keeps it fresh
        fs::create_dir_all(py::join(&dir, "t/d")).unwrap();
        fs::write(py::join(&dir, "t/d/k.claim"), "run dead").unwrap();
        let b = claims(&dir, "run b", 1.0);
        assert_eq!(b.claim("t/d/k").unwrap(), Claimed::Other("run dead".into()));
        let rx = waited(&b, "t/d/k");
        assert!(matches!(
            rx.recv_timeout(Duration::from_secs(15)),
            Ok(Report::Claim {
                key: 7,
                failed: false
            })
        ));
        assert_eq!(b.claim("t/d/k").unwrap(), Claimed::Held);
        // a live holder keeps its claim fresh, and keeps it
        let a = claims(&dir, "run a", 1.0);
        a.keep_fresh();
        assert_eq!(a.claim("t/d/live").unwrap(), Claimed::Held);
        let rx = waited(&b, "t/d/live");
        assert!(rx.recv_timeout(Duration::from_millis(2500)).is_err());
        assert_eq!(
            fs::read_to_string(py::join(&dir, "t/d/live.claim")).unwrap(),
            "run a"
        );
    }

    fn tempdir(name: &str) -> String {
        let dir = std::env::temp_dir().join(format!("ugc-wdl-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir.to_string_lossy().into_owned()
    }
}
