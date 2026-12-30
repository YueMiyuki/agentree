//! A small work queue: jobs run on several threads and may produce more jobs.

use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};

struct Queue<J> {
    jobs: Vec<J>,
    running: usize,
}

/// Locks a mutex even if another thread panicked while holding it.
pub fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Number of threads for work that is limited by file-system metadata.
///
/// macOS does much of it for one thread at a time: listing 18,000 directories takes 320 ms with one thread, 180 ms
/// with four and 250 ms with eight. On Linux it takes a tenth of that, and eight threads are not faster than four.
pub fn io_threads() -> usize {
    std::thread::available_parallelism().map_or(4, |n| n.get().clamp(1, 4))
}

/// Runs `work` on every job, on `threads` threads, until no job is left.
///
/// `work` pushes follow-up jobs into the vector it is given.
pub fn run<J: Send>(threads: usize, seeds: Vec<J>, work: impl Fn(J, &mut Vec<J>) + Sync) {
    /// Marks a job as finished even if `work` panics, so that other threads do not wait forever.
    struct Finish<'a, J> {
        queue: &'a Mutex<Queue<J>>,
        wake: &'a Condvar,
        found: Vec<J>,
    }
    impl<J> Drop for Finish<'_, J> {
        fn drop(&mut self) {
            let mut queue = lock(self.queue);
            queue.running -= 1;
            queue.jobs.append(&mut self.found);
            self.wake.notify_all();
        }
    }

    let threads = threads.max(1);
    let queue = Mutex::new(Queue { jobs: seeds, running: 0 });
    let wake = Condvar::new();
    let worker = || {
        loop {
            let job = {
                let mut guard = lock(&queue);
                loop {
                    if let Some(job) = guard.jobs.pop() {
                        guard.running += 1;
                        break job;
                    }
                    if guard.running == 0 {
                        return;
                    }
                    guard = wake.wait(guard).unwrap_or_else(PoisonError::into_inner);
                }
            };
            let mut finish = Finish { queue: &queue, wake: &wake, found: Vec::new() };
            work(job, &mut finish.found);
        }
    };
    if threads == 1 {
        worker();
        return;
    }
    std::thread::scope(|scope| {
        for _ in 0..threads {
            scope.spawn(worker);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn run_processes_jobs_that_jobs_create() {
        let seen = AtomicUsize::new(0);
        run(4, vec![6_u32], |depth, more| {
            seen.fetch_add(1, Ordering::Relaxed);
            if depth > 0 {
                more.extend([depth - 1, depth - 1]);
            }
        });
        assert_eq!(seen.into_inner(), 127);
    }

    #[test]
    fn run_returns_when_there_is_nothing_to_do() {
        run(4, Vec::<u32>::new(), |_, _| unreachable!());
    }
}
