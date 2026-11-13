//! Graceful stop of the supervised child (`ARCHITECTURE.md` 10.3).
//!
//! When the launcher is told to stop (the service manager's SIGTERM, or Ctrl-C), it asks its child to stop the same
//! way: the child stops accepting, finishes in-flight requests and flushes within [`GRACE`], then is killed. The next
//! version binds the same addresses within seconds; the lease window covers the gap.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

/// How long a child gets to finish in-flight requests before it is killed.
pub const GRACE: Duration = Duration::from_secs(5);

/// Set once the launcher was told to stop.
#[derive(Clone, Default)]
pub struct StopFlag(Arc<AtomicBool>);

impl StopFlag {
    pub fn new() -> StopFlag {
        StopFlag::default()
    }

    /// Whether a stop was requested.
    pub fn requested(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }

    /// Requests a stop.
    pub fn request(&self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

/// Sets `flag` when the process receives SIGTERM or Ctrl-C. The listener runs on its own thread.
pub fn on_termination(flag: StopFlag) {
    let _ = std::thread::Builder::new()
        .name("kordlet-launcher-signal".into())
        .spawn(move || {
            let Ok(rt) = tokio::runtime::Builder::new_current_thread().enable_all().build() else {
                return;
            };
            rt.block_on(async {
                #[cfg(unix)]
                {
                    use tokio::signal::unix::{SignalKind, signal};
                    match signal(SignalKind::terminate()) {
                        Ok(mut term) => {
                            tokio::select! {
                                _ = term.recv() => {}
                                _ = tokio::signal::ctrl_c() => {}
                            }
                        }
                        Err(_) => {
                            let _ = tokio::signal::ctrl_c().await;
                        }
                    }
                }
                #[cfg(not(unix))]
                {
                    let _ = tokio::signal::ctrl_c().await;
                }
            });
            flag.request();
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_flag_is_shared_by_its_clones() {
        let flag = StopFlag::new();
        let seen = flag.clone();
        assert!(!seen.requested());
        flag.request();
        assert!(seen.requested());
    }
}
