//! `VICTORY_PICK_REFRESH_AHEAD=1`: the first refresh of a texture staging
//! a pass or bake pick made (a `once` one) runs on a background thread as
//! soon as the pick is listed, instead of in the front refresh at
//! submission, where the submitting thread waited 4.5-6.6 ms a frame for
//! ~350 of them on camera turns. The bytes are checked again at submission
//! (`Staging::refresh_timed`): by the write-watch asking taken before they
//! were read, or by hashing them again where nothing watches the memory.
//!
//! A pool of its own, not `shadow::wide`: that one blocks its callers and
//! shares its queue with the submitting thread's refreshes.

use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex, OnceLock};

use crate::texture::Staging;

const THREADS: usize = 3;

/// Jobs waiting at most; a send beyond it is dropped, and the submission
/// captures that staging as it does without the switch.
const QUEUE_MAX: usize = 4096;

/// Workers that started (none: `send` does nothing).
static STARTED_WORKERS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Whether the switch is on; read and logged once.
pub(crate) fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    let on = *ON.get_or_init(|| {
        let on = crate::switch::on("VICTORY_PICK_REFRESH_AHEAD");
        tracing::info!(
            on,
            "pick-time texture refresh ahead (VICTORY_PICK_REFRESH_AHEAD)"
        );
        on
    });
    #[cfg(feature = "diagnostics")]
    {
        static OFF: crate::capture::Live = crate::capture::Live::new(
            "pick-refresh-off",
            "VICTORY_PICK_REFRESH_AHEAD turned off",
        );
        if on && OFF.on() {
            return false;
        }
    }
    on
}

struct Pool {
    jobs: Mutex<VecDeque<Arc<Staging>>>,
    more: Condvar,
}

fn pool() -> &'static Pool {
    static POOL: OnceLock<Pool> = OnceLock::new();
    static STARTED: std::sync::Once = std::sync::Once::new();
    let pool = POOL.get_or_init(|| Pool {
        jobs: Mutex::new(VecDeque::new()),
        more: Condvar::new(),
    });
    STARTED.call_once(|| {
        for i in 0..THREADS {
            let spawned = std::thread::Builder::new()
                .name(format!("victory-pick-refresh-{i}"))
                .spawn(move || {
                    crate::cores::keep_on_fast_cores("victory-pick-refresh");
                    let pool = POOL.get().expect("made above");
                    loop {
                        let staging = {
                            let mut jobs = pool.jobs.lock().unwrap_or_else(|e| e.into_inner());
                            loop {
                                if let Some(s) = jobs.pop_front() {
                                    break s;
                                }
                                jobs = pool.more.wait(jobs).unwrap_or_else(|e| e.into_inner());
                            }
                        };
                        #[cfg(feature = "diagnostics")]
                        let started = crate::clock::Instant::now();
                        // A panic loses the job (submission captures anew),
                        // not the worker; `last`'s lock is not poisoned
                        // for the rest (`into_inner` everywhere).
                        let done = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            staging.refresh_ahead()
                        }));
                        if done.is_err() {
                            staging.refresh_ahead_failed();
                            static WARNED: std::sync::Once = std::sync::Once::new();
                            WARNED.call_once(|| {
                                tracing::warn!(
                                    "a pick refresh ahead job panicked (the submission captures anew)"
                                );
                            });
                        }
                        #[cfg(feature = "diagnostics")]
                        count(&WORKER_US, started.elapsed().as_micros() as u64);
                    }
                });
            match spawned {
                Ok(_) => {
                    STARTED_WORKERS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
                Err(e) => tracing::warn!(?e, i, "pick refresh ahead worker not started"),
            }
        }
    });
    pool
}

/// Queues `staging` for [`Staging::refresh_ahead`]; never blocks on it.
pub(crate) fn send(staging: Arc<Staging>) {
    let pool = pool();
    if STARTED_WORKERS.load(std::sync::atomic::Ordering::Relaxed) == 0 {
        return;
    }
    let depth = {
        let mut jobs = pool.jobs.lock().unwrap_or_else(|e| e.into_inner());
        if jobs.len() >= QUEUE_MAX {
            drop(jobs);
            #[cfg(feature = "diagnostics")]
            count(&COUNTS[DROPPED], 1);
            return;
        }
        jobs.push_back(staging);
        jobs.len()
    };
    #[cfg(feature = "diagnostics")]
    {
        count(&COUNTS[SENT], 1);
        DEEPEST.fetch_max(depth as u64, std::sync::atomic::Ordering::Relaxed);
    }
    let _ = depth;
    pool.more.notify_one();
}

/// What is counted (diagnostics) between two lines of [`line`].
#[cfg(feature = "diagnostics")]
pub(crate) const SENT: usize = 0;
#[cfg(feature = "diagnostics")]
pub(crate) const CAPTURED: usize = 1;
#[cfg(feature = "diagnostics")]
pub(crate) const TOO_LATE: usize = 2;
#[cfg(feature = "diagnostics")]
pub(crate) const CLEAN: usize = 3;
#[cfg(feature = "diagnostics")]
pub(crate) const REWRITTEN: usize = 4;
#[cfg(feature = "diagnostics")]
pub(crate) const NO_WATCH: usize = 5;
#[cfg(feature = "diagnostics")]
pub(crate) const NO_WATCH_SAME: usize = 6;
#[cfg(feature = "diagnostics")]
pub(crate) const DROPPED: usize = 7;

#[cfg(feature = "diagnostics")]
pub(crate) static COUNTS: [std::sync::atomic::AtomicU64; 8] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 8];
#[cfg(feature = "diagnostics")]
static WORKER_US: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
#[cfg(feature = "diagnostics")]
static DEEPEST: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

#[cfg(feature = "diagnostics")]
pub(crate) fn count(counter: &std::sync::atomic::AtomicU64, n: u64) {
    counter.fetch_add(n, std::sync::atomic::Ordering::Relaxed);
}

/// The per-second line: the counts a frame, worker milliseconds a frame and
/// the deepest queue, each taken to zero. Printed only when something was
/// counted.
#[cfg(feature = "diagnostics")]
pub(crate) fn line(frames: f64) {
    use std::sync::atomic::Ordering::Relaxed;
    let pick = COUNTS
        .each_ref()
        .map(|c| c.swap(0, Relaxed) as f64 / frames);
    let pick_ms = WORKER_US.swap(0, Relaxed) as f64 / 1000.0 / frames;
    let pick_deepest = DEEPEST.swap(0, Relaxed);
    if pick.iter().all(|&n| n == 0.0) && pick_ms == 0.0 {
        return;
    }
    let on = if enabled() { "on" } else { "off" };
    tracing::info!(
        "pick refresh ahead per frame (VICTORY_PICK_REFRESH_AHEAD {on}): sent {:.1}, captured {:.1}, too late {:.1}, dropped {:.1}; \
         at submission: clean {:.1}, rewritten {:.1}, no watch {:.1} (same {:.1}); workers {pick_ms:.2} ms, deepest queue {pick_deepest}",
        pick[SENT],
        pick[CAPTURED],
        pick[TOO_LATE],
        pick[DROPPED],
        pick[CLEAN],
        pick[REWRITTEN],
        pick[NO_WATCH],
        pick[NO_WATCH_SAME],
    );
}
