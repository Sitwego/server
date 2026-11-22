use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use tokio::sync::Notify;
use tokio_util::sync::{CancellationToken, WaitForCancellationFutureOwned};

/// Live sockets, and a way to ask them all to finish.
///
/// Each socket holds a [`DrainGuard`] for its lifetime and watches
/// [`Drain::signal`]. On shutdown the server calls [`Drain::drain`], which
/// fires every signal and waits until the guards are gone or the timeout
/// passes. Once draining, [`Drain::guard`] refuses new sockets.
#[derive(Clone, Default)]
pub struct Drain {
    token: CancellationToken,
    inner: Arc<Inner>,
}

#[derive(Default)]
struct Inner {
    live: AtomicUsize,
    idle: Notify,
}

impl Drain {
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers a socket. `None` once draining has started: the caller
    /// should refuse the socket instead of serving it.
    pub fn guard(&self) -> Option<DrainGuard> {
        if self.token.is_cancelled() {
            return None;
        }
        self.inner.live.fetch_add(1, Ordering::SeqCst);
        Some(DrainGuard {
            inner: self.inner.clone(),
        })
    }

    /// Resolves when draining starts.
    pub fn signal(&self) -> WaitForCancellationFutureOwned {
        self.token.clone().cancelled_owned()
    }

    pub fn is_draining(&self) -> bool {
        self.token.is_cancelled()
    }

    /// How many sockets are live.
    pub fn live(&self) -> usize {
        self.inner.live.load(Ordering::SeqCst)
    }

    /// Fires every signal, then waits up to `timeout` for every socket to
    /// finish. Returns how many were still live when it gave up (0 when all
    /// finished).
    pub async fn drain(&self, timeout: Duration) -> usize {
        self.token.cancel();
        let wait = async {
            loop {
                let idle = self.inner.idle.notified();
                if self.live() == 0 {
                    return;
                }
                idle.await;
            }
        };
        let _ = tokio::time::timeout(timeout, wait).await;
        self.live()
    }
}

/// Held by a live socket; dropping it counts the socket as finished.
pub struct DrainGuard {
    inner: Arc<Inner>,
}

impl Drop for DrainGuard {
    fn drop(&mut self) {
        if self.inner.live.fetch_sub(1, Ordering::SeqCst) == 1 {
            self.inner.idle.notify_waiters();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn drain_waits_for_every_guard() {
        let drain = Drain::new();
        let a = drain.guard().unwrap();
        let b = drain.guard().unwrap();
        assert_eq!(drain.live(), 2);

        let signal = drain.signal();
        let release = tokio::spawn(async move {
            signal.await;
            drop(a);
            tokio::time::sleep(Duration::from_millis(20)).await;
            drop(b);
        });
        assert_eq!(drain.drain(Duration::from_secs(1)).await, 0);
        release.await.unwrap();
    }

    #[tokio::test]
    async fn drain_gives_up_after_the_timeout() {
        let drain = Drain::new();
        let _stuck = drain.guard().unwrap();
        assert_eq!(drain.drain(Duration::from_millis(50)).await, 1);
    }

    #[tokio::test]
    async fn no_new_sockets_once_draining() {
        let drain = Drain::new();
        assert!(!drain.is_draining());
        assert_eq!(drain.drain(Duration::from_millis(10)).await, 0);
        assert!(drain.is_draining());
        assert!(drain.guard().is_none());
    }
}
