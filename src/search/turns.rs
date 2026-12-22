//! Turns on the search threads, so no search waits for all the others.
//!
//! Every search splits its work over the one rayon pool. Rayon keeps no
//! order between the searches that share it: a thread that waits for a
//! piece of its own search picks up pieces of others, and an idle thread
//! prefers work already split up over a search that has just arrived. With
//! 16 clients searching back to back at 302,000 files, half the answers
//! took under 0.2 s and a few took over 8 s.
//!
//! A search reads its files in steps (`SearchEngine::run_candidates`), and
//! each parallel step waits for its turn ([`Turns::step`]). The next turn
//! goes to the search that has had the least time on the threads, so a
//! cheap search is done soon even beside slow regexes. A new search does
//! not start from zero: it starts from a clock that moves on by each step's
//! time shared out over the searches there are ([`Queue::done`]), so new
//! searches cannot keep passing an old one for ever.
//!
//! What is not a search takes no turns: the watcher and `/api/check` have
//! pools of their own, and the index build shares these threads.

use std::cell::Cell;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError};
use std::thread::Thread;
use std::time::{Duration, Instant};

/// Parallel steps that run at once: one for every two search threads.
///
/// Measured over HTTP on 4 cores at 302,000 files with 1, 2 and 4 at once:
/// one left threads idle at the end of each step (4 cheap clients beside a
/// slow regex got 8 answers a second, against 16 with two; measured with
/// turns in order of arrival), and with four
/// they waited longer beside four slow regexes (half of the answers within
/// 3.0 s, against 0.4 s with two). Kept in proportion on bigger machines,
/// where a cheap search's small steps would not fill every core.
fn steps_at_once(threads: usize) -> usize {
    (threads / 2).max(1)
}

static SEARCHES: LazyLock<Gate> =
    LazyLock::new(|| Gate::new(steps_at_once(rayon::current_num_threads())));

thread_local! {
    /// This thread holds a turn: work inside it must not wait for another.
    static HOLDING: Cell<bool> = const { Cell::new(false) };
}

/// One search's turns, kept from its first parallel step to its last.
pub struct Turns {
    gate: &'static Gate,
    /// Its place on the queue's clock; set by the first step.
    at: Option<Duration>,
}

impl Turns {
    #[allow(clippy::new_without_default)]
    pub fn new() -> Self {
        Self {
            gate: &SEARCHES,
            at: None,
        }
    }

    /// Run one parallel step when the search's turn comes.
    ///
    /// Runs `step` at once, taking no turn, inside another turn and on a
    /// rayon thread: the steps ahead may need that very thread to finish.
    pub fn step<R>(&mut self, step: impl FnOnce() -> R) -> R {
        if HOLDING.get() || rayon::current_thread_index().is_some() {
            return step();
        }
        let started_at = self.gate.wait(self.at);
        HOLDING.set(true);
        // Passes the turn on even when the step panics.
        let turn = Turn {
            gate: self.gate,
            began: Instant::now(),
        };
        let out = step();
        self.at = Some(started_at + turn.began.elapsed());
        out
    }
}

struct Turn {
    gate: &'static Gate,
    began: Instant,
}

impl Drop for Turn {
    fn drop(&mut self) {
        HOLDING.set(false);
        let next = self.gate.queue().done(self.began.elapsed());
        if let Some(next) = next {
            next.called.store(true, Ordering::Release);
            next.thread.unpark();
        }
    }
}

struct Waiter {
    thread: Thread,
    called: AtomicBool,
}

struct Gate {
    queue: Mutex<Queue<Arc<Waiter>>>,
}

impl Gate {
    const fn new(at_once: usize) -> Self {
        Self {
            queue: Mutex::new(Queue::new(at_once)),
        }
    }

    /// Nothing panics while the lock is held, so a poisoned one is sound.
    fn queue(&self) -> MutexGuard<'_, Queue<Arc<Waiter>>> {
        self.queue.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Wait for a turn; returns the search's place on the clock.
    fn wait(&self, at: Option<Duration>) -> Duration {
        let (me, at) = {
            let mut queue = self.queue();
            let at = at.unwrap_or(queue.clock);
            if queue.start(at) {
                return at;
            }
            let me = Arc::new(Waiter {
                thread: std::thread::current(),
                called: AtomicBool::new(false),
            });
            queue.waiting.push((at, me.clone()));
            (me, at)
        };
        // `park` can return early; only `called` means the turn is ours.
        while !me.called.load(Ordering::Acquire) {
            std::thread::park();
        }
        at
    }
}

/// Who runs and who is next.
struct Queue<W> {
    free: usize,
    /// Time on the threads that a search that was here all along has had.
    clock: Duration,
    /// In order of arrival, each with its place on the clock.
    waiting: Vec<(Duration, W)>,
}

impl<W> Queue<W> {
    const fn new(at_once: usize) -> Self {
        Self {
            free: at_once,
            clock: Duration::ZERO,
            waiting: Vec::new(),
        }
    }

    /// Take a free turn, if there is one.
    fn start(&mut self, at: Duration) -> bool {
        if self.free == 0 {
            return false;
        }
        self.free -= 1;
        self.clock = self.clock.max(at);
        true
    }

    /// A step that took `took` is over: the search its turn goes to, or
    /// `None` when none waits. A turn never becomes free while a search
    /// waits, so a newcomer cannot take it.
    fn done(&mut self, took: Duration) -> Option<W> {
        self.clock += took / (self.waiting.len() as u32 + 1);
        // The first of the lowest: earlier arrivals win a tie.
        let next = (0..self.waiting.len()).min_by_key(|&i| self.waiting[i].0);
        let Some(next) = next else {
            self.free += 1;
            return None;
        };
        let (at, waiter) = self.waiting.remove(next);
        self.clock = self.clock.max(at);
        Some(waiter)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    const MS: Duration = Duration::from_millis(1);

    /// Turns on a gate of their own, for a test.
    fn gate(at_once: usize) -> impl Fn() -> Turns {
        let gate: &'static Gate = Box::leak(Box::new(Gate::new(at_once)));
        move || Turns { gate, at: None }
    }

    #[test]
    fn equal_searches_run_in_order_of_arrival() {
        let mut q = Queue::new(1);
        assert!(q.start(q.clock));
        assert!(!q.start(q.clock));
        for name in ["a", "b", "c"] {
            q.waiting.push((q.clock, name));
        }
        assert_eq!(q.done(MS), Some("a"));
        assert_eq!(q.done(MS), Some("b"));
        assert_eq!(q.done(MS), Some("c"));
        assert_eq!(q.done(MS), None);
        assert_eq!(q.free, 1);
    }

    #[test]
    fn a_cheap_search_passes_those_that_had_more_time() {
        let mut q = Queue::new(1);
        let start = q.clock;
        assert!(q.start(start));
        // Two slow regexes, 50 ms a step, and a search with 1 ms steps.
        q.waiting.push((start, "slow 2"));
        assert_eq!(q.done(50 * MS), Some("slow 2"));
        q.waiting.push((start + 50 * MS, "slow 1"));
        let cheap = q.clock;
        q.waiting.push((cheap, "cheap"));
        assert_eq!(q.done(50 * MS), Some("cheap"));
        q.waiting.push((start + 50 * MS, "slow 2"));
        q.waiting.push((cheap + MS, "cheap"));
        assert_eq!(q.done(MS), Some("cheap"));
    }

    #[test]
    fn new_searches_do_not_pass_an_old_one_for_ever() {
        let mut q = Queue::new(1);
        assert!(q.start(q.clock));
        // The old search has had 200 ms; a new 10 ms one arrives with
        // every step.
        q.waiting.push((q.clock + 200 * MS, "old"));
        let mut passed = 0;
        loop {
            q.waiting.push((q.clock, "new"));
            if q.done(10 * MS) == Some("old") {
                break;
            }
            passed += 1;
            assert!(passed < 1000, "the old search never got a turn");
        }
        // Each step moves the clock by 10 ms shared by the three there are.
        assert!((55..=65).contains(&passed), "{passed}");
    }

    #[test]
    fn no_more_steps_at_once_than_allowed_and_every_turn_comes_back() {
        let turns = gate(2);
        let (running, most) = (AtomicUsize::new(0), AtomicUsize::new(0));
        std::thread::scope(|s| {
            for _ in 0..8 {
                s.spawn(|| {
                    let mut mine = turns();
                    for _ in 0..200 {
                        mine.step(|| {
                            let now = running.fetch_add(1, Ordering::SeqCst) + 1;
                            most.fetch_max(now, Ordering::SeqCst);
                            std::thread::yield_now();
                            running.fetch_sub(1, Ordering::SeqCst);
                        });
                    }
                });
            }
        });
        assert!(most.load(Ordering::SeqCst) <= 2);
        assert_eq!(turns().gate.queue().free, 2);
    }

    #[test]
    fn nested_steps_and_pool_threads_do_not_wait() {
        let turns = gate(1);
        turns().step(|| {
            // Either would wait for ever if it queued behind this turn.
            assert_eq!(turns().step(|| 1), 1);
            let pool = rayon::ThreadPoolBuilder::new()
                .num_threads(1)
                .build()
                .unwrap();
            assert_eq!(pool.install(|| turns().step(|| 2)), 2);
        });
        assert_eq!(turns().gate.queue().free, 1);
    }

    #[test]
    fn a_step_that_panics_passes_its_turn_on() {
        let turns = gate(1);
        let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            turns().step(|| panic!("a step failed"));
        }));
        assert!(caught.is_err());
        assert_eq!(turns().step(|| 3), 3);
    }
}
