use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{Mutex as AsyncMutex, Notify, OwnedSemaphorePermit, Semaphore};
use tokio::time::Instant;

const WORK_BURST: Duration = Duration::from_millis(100);

enum DispatchWait {
    Ready,
    Refill(Duration),
    Completion,
}

struct WorkBalance {
    updated: Instant,
    credit_ns: i128,
    active: u32,
}

impl WorkBalance {
    fn new(now: Instant) -> Self {
        Self {
            updated: now,
            credit_ns: WORK_BURST.as_nanos() as i128,
            active: 0,
        }
    }

    fn update(&mut self, now: Instant) {
        // One worker-second refills per second. Account active work before it
        // finishes; a long call must not be invisible to the next dispatcher.
        let elapsed = now.saturating_duration_since(self.updated).as_nanos() as i128;
        self.credit_ns = self
            .credit_ns
            .saturating_add(elapsed.saturating_mul(1 - i128::from(self.active)));
        if self.active == 0 {
            self.credit_ns = self.credit_ns.min(WORK_BURST.as_nanos() as i128);
        }
        self.updated = self.updated.max(now);
    }

    fn start(&mut self, now: Instant) {
        self.update(now);
        self.active = self.active.saturating_add(1);
    }

    fn finish(&mut self, now: Instant) {
        self.update(now);
        self.active = self.active.saturating_sub(1);
    }

    fn wait(&mut self, now: Instant) -> DispatchWait {
        self.update(now);
        if self.credit_ns > 0 {
            DispatchWait::Ready
        } else if self.active == 0 {
            let nanos = self
                .credit_ns
                .unsigned_abs()
                .saturating_add(1)
                .min(u64::MAX.into());
            DispatchWait::Refill(Duration::from_nanos(nanos as u64))
        } else {
            // Active occupancy consumes all refill. Only a completion can
            // make progress; a guessed retry interval would spin here.
            DispatchWait::Completion
        }
    }
}

struct WorkBudget {
    balance: Mutex<WorkBalance>,
    changed: Notify,
}

impl WorkBudget {
    fn balance(&self) -> std::sync::MutexGuard<'_, WorkBalance> {
        self.balance
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    async fn wait(&self) {
        loop {
            let changed = self.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            let wait = {
                let mut balance = self.balance();
                balance.wait(Instant::now())
            };
            match wait {
                DispatchWait::Ready => return,
                DispatchWait::Refill(delay) => {
                    tokio::select! {
                        _ = tokio::time::sleep(delay) => {},
                        _ = &mut changed => {},
                    }
                }
                DispatchWait::Completion => changed.await,
            }
        }
    }
}

/// Bound retained requests and bytes before joining Tokio's FIFO worker queue.
/// The claimed sender is unauthenticated, so it cannot choose queue priority.
pub(crate) struct FrameAdmissionQueue {
    requests: Arc<Semaphore>,
    bytes: Arc<Semaphore>,
    workers: Arc<Semaphore>,
    dispatch: AsyncMutex<()>,
    budget: Arc<WorkBudget>,
}

pub(crate) struct FrameAdmissionLease {
    _request: OwnedSemaphorePermit,
    _bytes: OwnedSemaphorePermit,
}

pub(crate) struct FrameAdmissionPermit {
    lease: Arc<FrameAdmissionLease>,
    _worker: OwnedSemaphorePermit,
    budget: Arc<WorkBudget>,
}

pub(crate) struct FrameAdmissionWork(FrameAdmissionPermit);

impl FrameAdmissionPermit {
    // Retain intake across VM stages and in the running closure if its caller
    // disconnects. A stage releases only its worker and execution charge.
    pub(crate) fn lease(&self) -> Arc<FrameAdmissionLease> {
        self.lease.clone()
    }

    /// Start inside the blocking closure, excluding dispatch and worker waits.
    pub(crate) fn start(self) -> FrameAdmissionWork {
        {
            let mut balance = self.budget.balance();
            balance.start(Instant::now());
        }
        self.budget.changed.notify_waiters();
        FrameAdmissionWork(self)
    }
}

impl Drop for FrameAdmissionWork {
    fn drop(&mut self) {
        // Update debt before releasing the worker, including rejection/unwind.
        {
            let mut balance = self.0.budget.balance();
            balance.finish(Instant::now());
        }
        self.0.budget.changed.notify_waiters();
    }
}

impl FrameAdmissionQueue {
    pub(crate) fn new(max_request_bytes: u32) -> Self {
        Self::with_limits(32, max_request_bytes.saturating_mul(2), 2)
    }

    fn with_limits(requests: usize, bytes: u32, workers: usize) -> Self {
        Self {
            requests: Arc::new(Semaphore::new(requests)),
            bytes: Arc::new(Semaphore::new((bytes as usize).min(Semaphore::MAX_PERMITS))),
            workers: Arc::new(Semaphore::new(workers)),
            dispatch: AsyncMutex::new(()),
            budget: Arc::new(WorkBudget {
                balance: Mutex::new(WorkBalance::new(Instant::now())),
                changed: Notify::new(),
            }),
        }
    }

    pub(crate) async fn acquire(&self, bytes: usize) -> Result<FrameAdmissionPermit, ()> {
        let bytes = u32::try_from(bytes).map_err(|_| ())?;
        let request = self.requests.clone().try_acquire_owned().map_err(|_| ())?;
        let bytes = self
            .bytes
            .clone()
            .try_acquire_many_owned(bytes)
            .map_err(|_| ())?;
        self.resume(Arc::new(FrameAdmissionLease {
            _request: request,
            _bytes: bytes,
        }))
        .await
    }

    pub(crate) async fn resume(
        &self,
        lease: Arc<FrameAdmissionLease>,
    ) -> Result<FrameAdmissionPermit, ()> {
        // Keep one FIFO dispatcher through both waits. A completion can add
        // debt while a worker is unavailable, so check the budget afterwards.
        let _dispatch = self.dispatch.lock().await;
        let worker = self.workers.clone().acquire_owned().await.map_err(|_| ())?;
        self.budget.wait().await;
        Ok(FrameAdmissionPermit {
            lease,
            _worker: worker,
            budget: self.budget.clone(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::Future;
    use std::pin::pin;
    use std::task::{Context, Poll, Waker};

    fn poll<F: Future>(future: std::pin::Pin<&mut F>) -> Poll<F::Output> {
        future.poll(&mut Context::from_waker(Waker::noop()))
    }

    #[test]
    fn queued_submission_precedes_later_rejected_work() {
        let queue = FrameAdmissionQueue::with_limits(8, 80, 2);
        let mut first = pin!(queue.acquire(10));
        let Poll::Ready(Ok(first)) = poll(first.as_mut()) else {
            panic!("first worker")
        };
        let mut second = pin!(queue.acquire(10));
        let Poll::Ready(Ok(second)) = poll(second.as_mut()) else {
            panic!("second worker")
        };
        let mut valid = pin!(queue.acquire(10));
        assert!(poll(valid.as_mut()).is_pending());
        let mut later = pin!(queue.acquire(10));
        assert!(poll(later.as_mut()).is_pending());
        drop(first);
        assert!(poll(later.as_mut()).is_pending());
        let Poll::Ready(Ok(valid)) = poll(valid.as_mut()) else {
            panic!("queued worker")
        };
        drop(valid);
        assert!(matches!(poll(later.as_mut()), Poll::Ready(Ok(_))));
        drop(second);
    }

    #[test]
    fn intake_limits_and_cancelled_waits_release_capacity() {
        let queue = FrameAdmissionQueue::with_limits(2, 3, 1);
        let mut running = pin!(queue.acquire(1));
        let Poll::Ready(Ok(running)) = poll(running.as_mut()) else {
            panic!("worker")
        };
        {
            let mut waiting = pin!(queue.acquire(2));
            assert!(poll(waiting.as_mut()).is_pending());
            let mut count_limited = pin!(queue.acquire(0));
            assert!(matches!(poll(count_limited.as_mut()), Poll::Ready(Err(()))));
        }
        let mut byte_limited = pin!(queue.acquire(3));
        assert!(matches!(poll(byte_limited.as_mut()), Poll::Ready(Err(()))));
        let mut waiting = pin!(queue.acquire(2));
        assert!(poll(waiting.as_mut()).is_pending());
        drop(running);
        assert!(matches!(poll(waiting.as_mut()), Poll::Ready(Ok(_))));
        assert_eq!(queue.requests.available_permits(), 2);
        assert_eq!(queue.bytes.available_permits(), 3);
    }

    #[test]
    fn policy_stage_retains_intake_when_later_arrivals_fill_capacity() {
        let queue = FrameAdmissionQueue::with_limits(3, 6, 1);
        let mut first = pin!(queue.acquire(2));
        let Poll::Ready(Ok(first)) = poll(first.as_mut()) else {
            panic!("first stage")
        };
        let lease = first.lease();
        let first = first.start();
        let mut later = pin!(queue.acquire(2));
        assert!(poll(later.as_mut()).is_pending());
        drop(first);
        assert_eq!(queue.budget.balance().active, 0);
        let mut latest = pin!(queue.acquire(2));
        assert!(poll(latest.as_mut()).is_pending());
        let mut overflow = pin!(queue.acquire(2));
        let overflow_result = poll(overflow.as_mut());
        assert_eq!(queue.requests.available_permits(), 0);
        assert_eq!(queue.bytes.available_permits(), 0);

        let mut policy = pin!(queue.resume(lease));
        assert!(poll(policy.as_mut()).is_pending());
        assert!(matches!(overflow_result, Poll::Ready(Err(()))));
        let Poll::Ready(Ok(later)) = poll(later.as_mut()) else {
            panic!("first stage must release its worker before rejoining")
        };
        drop(later.start());
        assert!(poll(policy.as_mut()).is_pending());
        let Poll::Ready(Ok(latest)) = poll(latest.as_mut()) else {
            panic!("preserve dispatch order for accepted later arrivals")
        };
        drop(latest.start());
        let Poll::Ready(Ok(policy)) = poll(policy.as_mut()) else {
            panic!("accepted policy stage must survive full intake")
        };
        drop(policy.start());
        assert_eq!(queue.requests.available_permits(), 3);
        assert_eq!(queue.bytes.available_permits(), 6);
        assert_eq!(queue.workers.available_permits(), 1);
        assert_eq!(queue.budget.balance().active, 0);
    }

    #[test]
    fn cancelled_policy_wait_releases_intake_without_holding_worker() {
        let queue = FrameAdmissionQueue::with_limits(2, 2, 1);
        let mut first = pin!(queue.acquire(1));
        let Poll::Ready(Ok(first)) = poll(first.as_mut()) else {
            panic!("first stage")
        };
        let lease = first.lease();
        let first = first.start();
        let mut later = pin!(queue.acquire(1));
        assert!(poll(later.as_mut()).is_pending());
        drop(first);
        {
            let mut policy = pin!(queue.resume(lease));
            assert!(poll(policy.as_mut()).is_pending());
            assert_eq!(queue.requests.available_permits(), 0);
        }
        assert_eq!(queue.requests.available_permits(), 1);
        assert_eq!(queue.bytes.available_permits(), 1);
        let Poll::Ready(Ok(later)) = poll(later.as_mut()) else {
            panic!("policy cancellation must leave the worker available")
        };
        drop(later);
        assert_eq!(queue.requests.available_permits(), 2);
        assert_eq!(queue.bytes.available_permits(), 2);
        assert_eq!(queue.workers.available_permits(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn cancelled_policy_caller_retains_running_intake_and_worker() {
        let queue = FrameAdmissionQueue::with_limits(1, 1, 1);
        let first = queue.acquire(1).await.unwrap();
        let lease = first.lease();
        drop(first.start());
        let policy = queue.resume(lease).await.unwrap();
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (finish_tx, finish_rx) = std::sync::mpsc::channel();
        let (done_tx, done_rx) = tokio::sync::oneshot::channel();
        let caller = tokio::spawn(async move {
            tokio::task::spawn_blocking(move || {
                let work = policy.start();
                started_tx.send(()).unwrap();
                finish_rx.recv().unwrap();
                drop(work);
                done_tx.send(()).unwrap();
            })
            .await
        });
        started_rx.await.unwrap();
        caller.abort();
        assert!(caller.await.unwrap_err().is_cancelled());
        assert!(queue.acquire(1).await.is_err());
        assert_eq!(queue.workers.available_permits(), 0);
        assert_eq!(queue.budget.balance().active, 1);
        finish_tx.send(()).unwrap();
        done_rx.await.unwrap();
        assert_eq!(queue.requests.available_permits(), 1);
        assert_eq!(queue.bytes.available_permits(), 1);
        assert_eq!(queue.workers.available_permits(), 1);
        assert_eq!(queue.budget.balance().active, 0);
    }

    #[tokio::test(start_paused = true)]
    async fn cancelled_caller_keeps_running_work_reserved() {
        let queue = FrameAdmissionQueue::with_limits(2, 2, 2);
        let first = queue.acquire(1).await.unwrap().start();
        let permit = queue.acquire(1).await.unwrap();
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (finish_tx, finish_rx) = std::sync::mpsc::channel();
        let work = tokio::task::spawn_blocking(move || {
            let _permit = permit.start();
            started_tx.send(()).unwrap();
            finish_rx.recv().unwrap();
        });
        started_rx.await.unwrap();
        work.abort();
        tokio::time::advance(Duration::from_millis(250)).await;
        assert!(queue.acquire(1).await.is_err());
        finish_tx.send(()).unwrap();
        work.await.unwrap();
        assert_eq!(queue.budget.balance().active, 1);
        assert_eq!(queue.budget.balance().credit_ns, -150_000_000);
        drop(first);
        let mut waiting = pin!(queue.acquire(1));
        assert!(poll(waiting.as_mut()).is_pending());
        tokio::time::advance(Duration::from_millis(151)).await;
        assert!(matches!(poll(waiting.as_mut()), Poll::Ready(Ok(_))));
    }

    #[test]
    fn one_running_worker_consumes_refill_without_a_completion_penalty() {
        let now = Instant::now();
        let mut budget = WorkBalance::new(now);
        budget.start(now);
        assert!(matches!(
            budget.wait(now + Duration::from_secs(10)),
            DispatchWait::Ready
        ));
        assert_eq!(budget.credit_ns, 100_000_000);
        budget.finish(now + Duration::from_secs(10));
        assert_eq!(budget.credit_ns, 100_000_000);
    }

    #[test]
    fn active_work_spends_credit_and_keeps_debt_until_idle_refill() {
        let now = Instant::now();
        let mut budget = WorkBalance::new(now);
        budget.start(now);
        budget.start(now);
        let overlap_end = now + Duration::from_millis(250);
        assert!(matches!(budget.wait(overlap_end), DispatchWait::Completion));
        assert_eq!(budget.credit_ns, -150_000_000);
        budget.finish(overlap_end);
        let finish = now + Duration::from_secs(5);
        assert!(matches!(budget.wait(finish), DispatchWait::Completion));
        assert_eq!(budget.credit_ns, -150_000_000);
        budget.finish(finish);
        assert!(
            matches!(budget.wait(finish), DispatchWait::Refill(delay) if delay == Duration::from_nanos(150_000_001))
        );
        let zero = finish + Duration::from_millis(150);
        assert!(
            matches!(budget.wait(zero), DispatchWait::Refill(delay) if delay == Duration::from_nanos(1))
        );
        assert!(matches!(
            budget.wait(zero + Duration::from_nanos(1)),
            DispatchWait::Ready
        ));
        budget.update(zero + Duration::from_secs(100));
        assert_eq!(budget.credit_ns, 100_000_000);
    }

    #[tokio::test(start_paused = true)]
    async fn cancellation_before_execution_does_not_charge_queue_time() {
        let queue = FrameAdmissionQueue::with_limits(2, 2, 1);
        let permit = queue.acquire(1).await.unwrap();
        {
            let mut queued = pin!(queue.acquire(1));
            assert!(poll(queued.as_mut()).is_pending());
            tokio::time::advance(Duration::from_secs(10)).await;
        }
        drop(permit);
        let mut balance = queue.budget.balance();
        assert!(matches!(balance.wait(Instant::now()), DispatchWait::Ready));
        assert_eq!(balance.active, 0);
        assert_eq!(balance.credit_ns, 100_000_000);
        assert_eq!(queue.requests.available_permits(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn cancelled_budget_waiter_hands_off_without_refunding_debt() {
        let queue = FrameAdmissionQueue::with_limits(4, 4, 2);
        let first = queue.acquire(1).await.unwrap().start();
        let second = queue.acquire(1).await.unwrap().start();
        tokio::time::advance(Duration::from_millis(250)).await;
        drop(first);
        let mut later = pin!(queue.acquire(1));
        {
            let mut cancelled = pin!(queue.acquire(1));
            assert!(poll(cancelled.as_mut()).is_pending());
            assert!(poll(later.as_mut()).is_pending());
        }
        assert!(poll(later.as_mut()).is_pending());
        tokio::time::advance(Duration::from_secs(1)).await;
        assert!(poll(later.as_mut()).is_pending());
        assert_eq!(queue.budget.balance().credit_ns, -150_000_000);
        drop(second);
        assert!(poll(later.as_mut()).is_pending());
        tokio::time::advance(Duration::from_millis(151)).await;
        assert!(matches!(poll(later.as_mut()), Poll::Ready(Ok(_))));
        assert_eq!(queue.budget.balance().active, 0);
    }

    #[tokio::test(start_paused = true)]
    async fn queued_legitimate_work_progresses_before_later_attempts_after_debt() {
        let queue = FrameAdmissionQueue::with_limits(5, 5, 2);
        let rejected_first = queue.acquire(1).await.unwrap().start();
        let rejected_second = queue.acquire(1).await.unwrap().start();
        let mut legitimate = pin!(queue.acquire(1));
        assert!(poll(legitimate.as_mut()).is_pending());
        let mut later = pin!(queue.acquire(1));
        assert!(poll(later.as_mut()).is_pending());

        tokio::time::advance(Duration::from_millis(250)).await;
        drop(rejected_first);
        assert!(poll(later.as_mut()).is_pending());
        assert!(poll(legitimate.as_mut()).is_pending());
        assert_eq!(queue.budget.balance().credit_ns, -150_000_000);
        let mut latest = pin!(queue.acquire(1));
        assert!(poll(latest.as_mut()).is_pending());

        drop(rejected_second);
        assert!(poll(legitimate.as_mut()).is_pending());
        assert_eq!(queue.budget.balance().credit_ns, -150_000_000);
        tokio::time::advance(Duration::from_millis(151)).await;
        assert!(poll(latest.as_mut()).is_pending());
        assert!(poll(later.as_mut()).is_pending());
        let Poll::Ready(Ok(legitimate)) = poll(legitimate.as_mut()) else {
            panic!("earlier accepted work must progress after debt is repaid")
        };
        let legitimate = legitimate.start();
        let Poll::Ready(Ok(later)) = poll(later.as_mut()) else {
            panic!("later work may proceed only after the accepted request")
        };
        let later = later.start();
        assert!(poll(latest.as_mut()).is_pending());
        drop(legitimate);
        drop(later);
    }

    #[tokio::test(start_paused = true)]
    async fn rejected_and_panicked_work_keep_their_charge() {
        for panic in [false, true] {
            let queue = FrameAdmissionQueue::with_limits(2, 2, 2);
            let first = queue.acquire(1).await.unwrap().start();
            let permit = queue.acquire(1).await.unwrap();
            let (started_tx, started_rx) = tokio::sync::oneshot::channel();
            let (finish_tx, finish_rx) = std::sync::mpsc::channel();
            let work = tokio::task::spawn_blocking(move || {
                let _permit = permit.start();
                started_tx.send(()).unwrap();
                finish_rx.recv().unwrap();
                if panic {
                    panic!("bounded admission panic control");
                }
                Err::<(), _>("authorization rejected")
            });
            started_rx.await.unwrap();
            tokio::time::advance(Duration::from_millis(250)).await;
            finish_tx.send(()).unwrap();
            let result = work.await;
            assert_eq!(result.is_err(), panic);
            if let Ok(result) = result {
                assert_eq!(result, Err("authorization rejected"));
            }
            assert_eq!(queue.budget.balance().credit_ns, -150_000_000);
            assert_eq!(queue.budget.balance().active, 1);
            drop(first);
            assert_eq!(queue.budget.balance().active, 0);
            assert_eq!(queue.budget.balance().credit_ns, -150_000_000);
        }
    }
}
