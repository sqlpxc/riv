//! A private lazy pool per codec state. The calling thread is one of the
//! workers, and can drain the entire queue if the other workers are late.
use rayon_core::{ThreadPool, ThreadPoolBuilder};
use std::io;
use std::sync::{Mutex, OnceLock};

#[derive(Default)]
pub(crate) struct Pool<S> {
    threads: Option<ThreadPool>,
    // Private to the session. Scheduling can change between frames; no
    // scratch object ever holds prediction or dictionary state for a peer.
    lanes: Vec<S>,
}

impl<S: Send + Default> Pool<S> {
    pub fn run<T: Send>(
        &mut self,
        tasks: &mut [T],
        workers: usize,
        execute: impl Fn(&mut T, &mut S) -> io::Result<()> + Sync,
    ) -> io::Result<()> {
        if tasks.is_empty() {
            return Ok(());
        }
        let parallel = tasks.len().min(workers);
        if self.lanes.len() < parallel {
            self.lanes.resize_with(parallel, S::default);
        }
        let (caller, others) = self.lanes[..parallel].split_first_mut().unwrap();
        if parallel == 1 {
            return tasks.iter_mut().try_for_each(|task| execute(task, caller));
        }
        let pool = match &self.threads {
            Some(pool) => pool,
            None => self.threads.insert(
                ThreadPoolBuilder::new()
                    .num_threads(workers - 1)
                    .thread_name(|i| format!("riv-core-{i}"))
                    .build()
                    .map_err(io::Error::other)?,
            ),
        };
        let queue = Mutex::new(tasks.iter_mut());
        let failure = OnceLock::new();
        let drain = |lane: &mut S| {
            while failure.get().is_none() {
                // Only claiming a disjoint slice needs a lock. Do not hold
                // it during compression, validation or CRC calculation.
                let task = queue.lock().unwrap().next();
                let Some(task) = task else { break };
                if let Err(e) = execute(task, lane) {
                    let _ = failure.set(e);
                    break;
                }
            }
        };
        pool.in_place_scope(|scope| {
            let drain = &drain;
            for lane in others {
                scope.spawn(move |_| drain(lane));
            }
            drain(caller);
        });
        // No borrowed frame can outlive the scope. Packet assembly and
        // reference commits only happen on the caller after success.
        failure.into_inner().map_or(Ok(()), Err)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounded_workers_reused_after_job_error() {
        let mut pool = Pool::<usize>::default();
        let mut tasks = [0; 12];
        pool.run(&mut tasks, 1, |_, _| Ok(())).unwrap();
        assert!(pool.threads.is_none());
        pool.run(&mut tasks[..1], 4, |_, _| Ok(())).unwrap();
        assert!(pool.threads.is_none());
        assert!(pool
            .run(&mut tasks, 4, |_, _| Err(io::Error::other("bad strip")))
            .is_err());
        let ids = || std::thread::current().id();
        let before = pool.threads.as_ref().unwrap().broadcast(|_| ids());
        assert_eq!(before.len(), 3);
        for _ in 0..10 {
            pool.run(&mut tasks, 4, |slot, lane| {
                *slot += 1;
                *lane += 1;
                Ok(())
            })
            .unwrap();
        }
        assert_eq!(tasks, [10; 12]);
        assert_eq!(pool.lanes.iter().sum::<usize>(), 120);
        assert_eq!(pool.threads.as_ref().unwrap().broadcast(|_| ids()), before);
    }
}
