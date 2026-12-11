//! A fixed pool of threads that run SCSI commands, so that a slow command
//! does not hold up the connection that received it.

use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex};
use std::thread;

type Job = Box<dyn FnOnce() + Send + 'static>;

pub struct Pool {
    tx: Sender<Job>,
}

impl Pool {
    pub fn new(threads: usize, name: &str) -> Pool {
        let (tx, rx) = mpsc::channel::<Job>();
        let rx = Arc::new(Mutex::new(rx));
        for i in 0..threads.max(1) {
            let rx = rx.clone();
            thread::Builder::new()
                .name(format!("{}-{}", name, i))
                .spawn(move || loop {
                    // The guard is dropped at the end of this statement, so
                    // other workers can take jobs while this one runs.
                    let job = match rx.lock().unwrap_or_else(|e| e.into_inner()).recv() {
                        Ok(job) => job,
                        Err(_) => return, // the pool was dropped
                    };
                    if catch_unwind(AssertUnwindSafe(job)).is_err() {
                        crate::error!("a worker job panicked");
                    }
                })
                .expect("cannot start a worker thread");
        }
        Pool { tx }
    }

    pub fn spawn(&self, job: impl FnOnce() + Send + 'static) {
        // Workers only stop when the pool is dropped, so this cannot fail
        // while `self` exists.
        let _ = self.tx.send(Box::new(job));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn runs_every_job_and_survives_panics() {
        let pool = Pool::new(4, "test");
        let done = Arc::new(AtomicUsize::new(0));
        let (tx, rx) = mpsc::channel();
        for i in 0..100 {
            let done = done.clone();
            let tx = tx.clone();
            pool.spawn(move || {
                if i == 13 {
                    let _ = tx.send(());
                    panic!("job 13 fails on purpose");
                }
                done.fetch_add(1, Ordering::SeqCst);
                let _ = tx.send(());
            });
        }
        for _ in 0..100 {
            rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
        }
        assert_eq!(done.load(Ordering::SeqCst), 99);
    }
}
