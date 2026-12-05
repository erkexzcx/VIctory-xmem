//! Threads kept for work that comes as a count of jobs: a caller hands a
//! pool `count` and a function, works on the jobs itself beside the pool's
//! threads, and has every number below `count` called once when it returns
//! ([`Pool::each`]).

use std::sync::{Condvar, Mutex, MutexGuard, OnceLock};

/// Threads kept, and the work they are at.
struct Pool {
    state: Mutex<State>,
    more: Condvar,
    idle: Condvar,
    /// One batch at a time.
    turn: Mutex<()>,
    threads: usize,
}

struct State {
    /// What to do with each number below `count`.
    work: Option<Work>,
    next: usize,
    count: usize,
    /// Helpers inside a call.
    running: usize,
    panicked: bool,
}

#[derive(Clone, Copy)]
struct Work(*const (dyn Fn(usize) + Sync));

// SAFETY: the closure may be called from any thread (`Sync`), and
// `Pool::each` keeps it alive until no helper is inside a call.
unsafe impl Send for Work {}

impl Pool {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn new(name: &'static str, threads: usize) -> &'static Pool {
        let pool: &'static Pool = Box::leak(Box::new(Pool {
            state: Mutex::new(State {
                work: None,
                next: 0,
                count: 0,
                running: 0,
                panicked: false,
            }),
            more: Condvar::new(),
            idle: Condvar::new(),
            turn: Mutex::new(()),
            threads,
        }));
        for i in 1..threads {
            // (A helper that is not there is only missed.)
            let _ = std::thread::Builder::new()
                .name(format!("{name}-{i}"))
                .spawn(move || pool.help());
        }
        pool
    }

    fn help(&self) {
        let mut state = self.state();
        loop {
            let Some((work, from, to)) = take(&mut state) else {
                state = self.more.wait(state).unwrap_or_else(|e| e.into_inner());
                continue;
            };
            state.running += 1;
            drop(state);
            let ran = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                for i in from..to {
                    let working = crate::timeline::span("a landing's job");
                    // SAFETY: counted in `running`, so `each` has not returned.
                    unsafe { (*work.0)(i) };
                    working.end();
                }
            }));
            state = self.state();
            state.running -= 1;
            state.panicked |= ran.is_err();
            if state.running == 0 {
                self.idle.notify_all();
            }
        }
    }

    /// Calls `f` with every number below `count`, on the pool's threads and
    /// this one, and returns when every call has.
    fn each(&self, count: usize, f: &(dyn Fn(usize) + Sync)) {
        if count < 2 || self.threads < 2 {
            (0..count).for_each(f);
            return;
        }
        let _spread = crate::timeline::span("landing: spread over threads");
        let _turn = self.turn.lock().unwrap_or_else(|e| e.into_inner());
        // SAFETY: the lifetime is left out only until this call returns, and
        // it does not before no helper is inside `f` and none can enter.
        let work = Work(unsafe {
            std::mem::transmute::<
                *const (dyn Fn(usize) + Sync + '_),
                *const (dyn Fn(usize) + Sync + 'static),
            >(f)
        });
        let mut state = self.state();
        (state.work, state.next, state.count, state.panicked) = (Some(work), 0, count, false);
        drop(state);
        if count > self.threads {
            self.more.notify_all();
        } else {
            (1..count).for_each(|_| self.more.notify_one());
        }
        let ran = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            loop {
                let Some((_, from, to)) = take(&mut self.state()) else {
                    break;
                };
                for i in from..to {
                    f(i);
                }
            }
        }));
        let mut state = self.state();
        // (After a panic here: nothing more is begun.)
        state.work = None;
        while state.running > 0 {
            state = self.idle.wait(state).unwrap_or_else(|e| e.into_inner());
        }
        let panicked = state.panicked;
        drop(state);
        if let Err(panic) = ran {
            std::panic::resume_unwind(panic);
        }
        assert!(!panicked, "a job of landing panicked");
    }
}

/// The next numbers of the batch, if there is one: a few at a time, since
/// a job's work can cost less than taking the lock for each would.
fn take(state: &mut State) -> Option<(Work, usize, usize)> {
    let work = state.work?;
    if state.next >= state.count {
        return None;
    }
    let n = ((state.count - state.next) / 8).clamp(1, 32);
    let from = state.next;
    state.next += n;
    Some((work, from, (from + n).min(state.count)))
}

/// [`Pool::each`] on threads kept for a submission's own steps: what goes up
/// to copies in the card's memory, the slots of steps done on the card.
pub(crate) fn each_under(count: usize, f: &(dyn Fn(usize) + Sync)) {
    static POOL: OnceLock<&'static Pool> = OnceLock::new();
    POOL.get_or_init(|| Pool::new("victory-under", 6))
        .each(count, f);
}

/// Calls `f` with every number below `count`, on this thread and on threads
/// kept for making descriptors. Those for `records`, the heaps' records copied
/// as bytes, are others than those for the views picked by index: submissions
/// wait for the first, lists for the second, and each kept the other waiting.
pub(crate) fn each_view(records: bool, count: usize, f: &(dyn Fn(usize) + Sync)) {
    static POOLS: [OnceLock<&'static Pool>; 2] = [const { OnceLock::new() }; 2];
    POOLS[usize::from(records)]
        .get_or_init(|| {
            let threads: usize = if records { 6 } else { 4 };
            Pool::new(
                if records {
                    "victory-records"
                } else {
                    "victory-views"
                },
                threads.clamp(1, 16),
            )
        })
        .each(count, f);
}

#[cfg(test)]
mod tests;
