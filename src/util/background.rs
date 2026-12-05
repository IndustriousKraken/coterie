//! A bounded, single-worker queue for best-effort side effects that
//! must not hold up the request that caused them.
//!
//! Notification delivery (SMTP, Discord with its retry/backoff) can take
//! seconds. A member submitting a proposal should not wait on that, and
//! a failure there must never undo what they did — so the caller enqueues
//! and returns, and one worker drains the queue in order.
//!
//! The trade-offs, stated so nobody has to rediscover them:
//!   - **Bounded.** A full queue drops the new job with a warning rather
//!     than growing without limit or blocking the caller.
//!   - **Serial.** One job at a time, so a burst cannot open a pile of
//!     SMTP connections at once. Each job is time-boxed so one hung
//!     endpoint cannot stall everything behind it.
//!   - **In-memory.** Jobs still queued when the process exits are lost.
//!     That is acceptable for notifications and for nothing that has to
//!     happen.

use std::{future::Future, pin::Pin, sync::Mutex, time::Duration};

use tokio::sync::{mpsc, oneshot};

type Job = Pin<Box<dyn Future<Output = ()> + Send + 'static>>;

enum Message {
    Job { label: &'static str, job: Job },
    Barrier(oneshot::Sender<()>),
}

pub struct BackgroundQueue {
    tx: mpsc::Sender<Message>,
    /// Held until the first enqueue, which starts the worker. Deferred
    /// so the queue can be constructed outside a Tokio runtime.
    rx: Mutex<Option<mpsc::Receiver<Message>>>,
    job_timeout: Duration,
}

impl BackgroundQueue {
    pub fn new(capacity: usize, job_timeout: Duration) -> Self {
        let (tx, rx) = mpsc::channel(capacity);
        Self {
            tx,
            rx: Mutex::new(Some(rx)),
            job_timeout,
        }
    }

    /// Queue `job` and return immediately. Returns whether it was
    /// accepted; a refusal (queue full, or no runtime to run it on) is
    /// logged here, so callers may ignore the result.
    pub fn spawn<F>(&self, label: &'static str, job: F) -> bool
    where
        F: Future<Output = ()> + Send + 'static,
    {
        if !self.ensure_worker() {
            tracing::warn!("Background job '{}' dropped: no async runtime", label);
            return false;
        }
        match self.tx.try_send(Message::Job {
            label,
            job: Box::pin(job),
        }) {
            Ok(()) => true,
            Err(mpsc::error::TrySendError::Full(_)) => {
                tracing::warn!("Background job '{}' dropped: queue is full", label);
                false
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {
                tracing::warn!("Background job '{}' dropped: worker has stopped", label);
                false
            }
        }
    }

    /// Resolve once every job queued before this call has finished.
    /// Tests use it to observe side effects deterministically; shutdown
    /// uses it to let pending notifications out.
    pub async fn flush(&self) {
        if !self.ensure_worker() {
            return;
        }
        let (done_tx, done_rx) = oneshot::channel();
        if self.tx.send(Message::Barrier(done_tx)).await.is_ok() {
            let _ = done_rx.await;
        }
    }

    fn ensure_worker(&self) -> bool {
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return false;
        };
        let rx = self.rx.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(rx) = rx {
            handle.spawn(run_worker(rx, self.job_timeout));
        }
        true
    }
}

async fn run_worker(mut rx: mpsc::Receiver<Message>, job_timeout: Duration) {
    while let Some(message) = rx.recv().await {
        match message {
            Message::Job { label, job } => {
                // Its own task, so a panicking job ends that job and not
                // the worker.
                let mut task = tokio::spawn(job);
                match tokio::time::timeout(job_timeout, &mut task).await {
                    Ok(Ok(())) => {}
                    Ok(Err(e)) => tracing::error!("Background job '{}' failed: {}", label, e),
                    Err(_) => {
                        task.abort();
                        tracing::error!(
                            "Background job '{}' abandoned after {:?}",
                            label,
                            job_timeout
                        );
                    }
                }
            }
            Message::Barrier(done) => {
                let _ = done.send(());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };

    #[tokio::test]
    async fn runs_jobs_in_order_and_flush_waits_for_them() {
        let queue = BackgroundQueue::new(8, Duration::from_secs(5));
        let seen = Arc::new(Mutex::new(Vec::new()));
        for n in 0..3 {
            let seen = seen.clone();
            assert!(queue.spawn("test", async move {
                tokio::task::yield_now().await;
                seen.lock().unwrap().push(n);
            }));
        }
        queue.flush().await;
        assert_eq!(*seen.lock().unwrap(), vec![0, 1, 2]);
    }

    #[tokio::test]
    async fn spawn_does_not_wait_for_the_job() {
        let queue = BackgroundQueue::new(8, Duration::from_secs(5));
        let (release, gate) = oneshot::channel::<()>();
        let ran = Arc::new(AtomicUsize::new(0));
        let ran_in_job = ran.clone();
        queue.spawn("test", async move {
            let _ = gate.await;
            ran_in_job.fetch_add(1, Ordering::SeqCst);
        });
        assert_eq!(ran.load(Ordering::SeqCst), 0, "spawn returned first");
        release.send(()).unwrap();
        queue.flush().await;
        assert_eq!(ran.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_full_queue_drops_instead_of_blocking() {
        let queue = BackgroundQueue::new(1, Duration::from_secs(5));
        let (release, gate) = oneshot::channel::<()>();
        queue.spawn("blocker", async move {
            let _ = gate.await;
        });
        // Let the worker pick the blocker up, freeing the one slot.
        tokio::task::yield_now().await;
        tokio::task::yield_now().await;
        assert!(queue.spawn("fits", async {}));
        assert!(!queue.spawn("overflow", async {}));
        release.send(()).unwrap();
        queue.flush().await;
    }

    #[tokio::test]
    async fn a_panicking_or_hung_job_does_not_stop_the_worker() {
        let queue = BackgroundQueue::new(8, Duration::from_millis(50));
        let ran = Arc::new(AtomicUsize::new(0));
        queue.spawn("panics", async { panic!("boom") });
        queue.spawn("hangs", std::future::pending());
        let ran_in_job = ran.clone();
        queue.spawn("survivor", async move {
            ran_in_job.fetch_add(1, Ordering::SeqCst);
        });
        queue.flush().await;
        assert_eq!(ran.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn spawn_outside_a_runtime_is_refused_not_a_panic() {
        let queue = BackgroundQueue::new(8, Duration::from_secs(5));
        assert!(!queue.spawn("no runtime", async {}));
    }
}
