use std::sync::Arc;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

/// Bound retained requests and bytes before joining Tokio's FIFO worker queue.
/// The claimed sender is unauthenticated, so it cannot choose queue priority.
pub(crate) struct FrameAdmissionQueue {
    requests: Arc<Semaphore>,
    bytes: Arc<Semaphore>,
    workers: Arc<Semaphore>,
}

pub(crate) struct FrameAdmissionPermit {
    _request: OwnedSemaphorePermit,
    _bytes: OwnedSemaphorePermit,
    _worker: OwnedSemaphorePermit,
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
        let worker = self.workers.clone().acquire_owned().await.map_err(|_| ())?;
        Ok(FrameAdmissionPermit {
            _request: request,
            _bytes: bytes,
            _worker: worker,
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

    #[tokio::test]
    async fn cancelled_caller_keeps_running_work_reserved() {
        let queue = FrameAdmissionQueue::with_limits(1, 1, 1);
        let permit = queue.acquire(1).await.unwrap();
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (finish_tx, finish_rx) = std::sync::mpsc::channel();
        let work = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            started_tx.send(()).unwrap();
            finish_rx.recv().unwrap();
        });
        started_rx.await.unwrap();
        work.abort();
        assert!(queue.acquire(1).await.is_err());
        finish_tx.send(()).unwrap();
        work.await.unwrap();
        assert!(queue.acquire(1).await.is_ok());
    }
}
