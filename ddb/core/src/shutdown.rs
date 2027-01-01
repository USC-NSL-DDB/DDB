use std::{future::IntoFuture, sync::Mutex, time::Duration};
use tokio::{
    signal::unix::{signal, SignalKind},
    sync::watch,
    time::timeout,
};
use tracing::error;

const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShutdownCause {
    SigInt,
    SigTerm,
    UserExit,
    StdinEof,
    ParentExited,
    ApiRequest,
    StdinError,
    NoSessions,
    DbgMgrInitFailure,
    ApiServerInitFailure,
    Other,
}

pub struct ShutdownCtrl {
    tx: Mutex<watch::Sender<bool>>,
    rx: Mutex<watch::Receiver<bool>>,
    state: Mutex<Option<ShutdownCause>>, // None until first trigger
}

impl ShutdownCtrl {
    #[inline]
    pub fn new() -> Self {
        let (tx, rx) = watch::channel(false);
        ShutdownCtrl {
            tx: Mutex::new(tx),
            rx: Mutex::new(rx),
            state: Mutex::new(None),
        }
    }

    /// Waits asynchronously until a shutdown signal is triggered.
    ///
    /// This function subscribes to this controller and blocks until
    /// a shutdown event occurs (e.g., SIGINT, SIGTERM, or user exit).
    /// It returns immediately once the shutdown signal is received.
    ///
    #[inline]
    pub async fn wait_for_exit(&self) {
        let mut mgr_sig = self.subscribe();
        match mgr_sig.changed().await {
            Ok(_) => {}
            Err(e) => {
                error!("Error: {}", e);
            }
        }
    }
}

impl ShutdownCtrl {
    /// Subscribes to shutdown notifications.
    ///
    /// Returns a receiver that will be notified when shutdown is triggered.
    pub fn subscribe(&self) -> watch::Receiver<bool> {
        self.rx.lock().unwrap().clone()
    }

    /// Triggers shutdown with the given cause.
    ///
    /// Returns `true` if this call initiated the shutdown, `false` if shutdown was already triggered.
    /// Only the first call to this function will succeed; subsequent calls are no-ops.
    pub fn trigger_once(&self, cause: ShutdownCause) -> bool {
        let mut state = self.state.lock().unwrap();
        if state.is_some() {
            return false;
        }
        *state = Some(cause);
        let _ = self.tx.lock().unwrap().send(true);
        true
    }

    pub fn should_shutdown(&self) -> bool {
        *self.rx.lock().unwrap().borrow()
    }

    /// Returns the cause of shutdown, or `None` if shutdown has not been triggered.
    pub fn cause(&self) -> Option<ShutdownCause> {
        *self.state.lock().unwrap()
    }

    /// A managed server belongs to its launcher, even if the launcher is killed
    /// before it can send an API shutdown request or close the debugger sessions.
    pub async fn wait_for_managed_parent(&self, parent: nix::unistd::Pid) {
        let mut stop = self.subscribe();
        loop {
            if *stop.borrow() {
                return;
            }
            if parent.as_raw() <= 1 || nix::unistd::getppid() != parent {
                self.trigger_once(ShutdownCause::ParentExited);
                return;
            }
            tokio::select! {
                _ = stop.changed() => return,
                _ = tokio::time::sleep(std::time::Duration::from_millis(250)) => {}
            }
        }
    }

    /// Waits for SIGINT or SIGTERM, or returns when another source requests shutdown.
    ///
    /// The root task supervisor owns this future, so signal handling is joined
    /// with every other component instead of being detached.
    /// Register synchronously before starting any child processes.
    pub fn wait_for_signal(
        self: &std::sync::Arc<Self>,
    ) -> impl std::future::Future<Output = ()> + Send + 'static {
        let mut sigint =
            signal(SignalKind::interrupt()).expect("failed to register SIGINT handler");
        let mut sigterm =
            signal(SignalKind::terminate()).expect("failed to register SIGTERM handler");
        let mut shutdown = self.subscribe();
        let ctrl = self.clone();
        async move {
            tokio::select! {
                _ = sigint.recv() => {
                    ctrl.trigger_once(ShutdownCause::SigInt);
                }
                _ = sigterm.recv() => {
                    ctrl.trigger_once(ShutdownCause::SigTerm);
                }
                _ = shutdown.changed() => {}
            }
        }
    }

    /// Runs a cleanup function with a timeout.
    ///
    /// The cleanup function will be cancelled if it doesn't complete within `SHUTDOWN_TIMEOUT`.
    pub async fn shutdown_cleanup<F>(&self, cleanup_fn: F)
    where
        F: IntoFuture,
    {
        let _ = timeout(SHUTDOWN_TIMEOUT, cleanup_fn).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trigger_once_records_only_the_first_shutdown_cause() {
        let ctrl = ShutdownCtrl::new();

        assert!(ctrl.trigger_once(ShutdownCause::UserExit));
        assert!(!ctrl.trigger_once(ShutdownCause::SigInt));
        assert!(ctrl.should_shutdown());
        assert_eq!(ctrl.cause(), Some(ShutdownCause::UserExit));
    }
}
