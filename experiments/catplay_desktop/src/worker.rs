//! Supervised worker lifecycle: orderly shutdown on *all* exits + bounded join.
//!
//! ## Contract
//! A worker supervised with [`spawn_supervised_worker`] always signals the
//! shared shutdown flag before the caller can observe its termination, on
//! **every** exit path:
//!   * startup failure (e.g. runtime construction error, before any work runs),
//!   * ordinary error return,
//!   * **panic / unwind** (caught and converted; the shutdown guard runs
//!     during unwinding regardless),
//!   * normal completion.
//!
//! The shared flag is the same `Arc<AtomicBool>` handed to
//! `catplay_desktop::presentation::run_source_with_shutdown`, so the UI loop
//! exits **promptly** on worker exit instead of waiting for operator window
//! close. Worker error is then propagated to the caller (see [`WorkerOutcome`])
//! rather than being reported only after the UI has already returned.
//!
//! ## Bounded termination vs. the five-second OS handler wait
//! [`SupervisedWorker::join_bounded`] bounds *how long we wait for actual
//! worker termination* (`recv_timeout` on a completion channel; on timeout the
//! worker is **not** killed — `std` cannot cancel a running thread — shutdown
//! has already been requested, and the thread is left to finish detached).
//!
//! This is **distinct** from `catplay_desktop::bootstrap::wait_for_shutdown_complete`,
//! which on Windows `CTRL_CLOSE`/`CTRL_LOGOFF`/`CTRL_SHUTDOWN` waits at most
//! **five seconds** for `bootstrap::mark_shutdown_complete` (an atomic
//! "cleanup done" flag) before returning to the OS handler, and which does
//! **not** itself verify that any worker `reconcile`/`shutdown` has finished.
//! The OS-handler 5s wait and this worker-join bound are independent layers;
//! neither one kills the worker, and "handler returned" never implies "worker
//! terminated." On `std`, actual worker termination is only ever *bounded in
//! waiting*, not *forced*.
//!
//! ## Failure propagation
//! [`WorkerOutcome::into_result`] maps termination into `Result<(), String>`:
//! worker error -> `Err`, panic -> `Err`, timeout -> `Err`. The shutdown
//! signal is delivered *before* the error is propagated, so orderly UI
//! shutdown is never contingent on the error being observed.

use std::any::Any;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

/// Bounded wait for actual worker termination after shutdown is requested,
/// before giving up and returning [`WorkerOutcome::TimedOut`]. Not a kill.
///
/// Independent of the **five-second** OS shutdown-handler wait in
/// `catplay_desktop::bootstrap` (`wait_for_shutdown_complete(5s)`), which only
/// bounds waiting for `mark_shutdown_complete`, not worker termination.
pub const DEFAULT_WORKER_JOIN_TIMEOUT: Duration = Duration::from_secs(5);

/// Terminal outcome of a supervised worker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkerOutcome {
    /// Worker returned `Ok(())`.
    Ok,
    /// Worker returned `Err(message)` (incl. startup/runtime-construction
    /// failure and async body error).
    Error(String),
    /// Worker panicked / unwound; captured panic message.
    Panicked(String),
    /// Worker did not terminate within the bound. Shutdown was requested;
    /// worker not killed; not joined. This is not silently treated as `Ok`.
    TimedOut(Duration),
}

impl WorkerOutcome {
    /// Propagate termination as a `Result`, preserving failure detail.
    pub fn into_result(self) -> Result<(), String> {
        match self {
            WorkerOutcome::Ok => Ok(()),
            WorkerOutcome::Error(e) => Err(format!("receiver worker: {e}")),
            WorkerOutcome::Panicked(m) => Err(format!("receiver worker panicked: {m}")),
            WorkerOutcome::TimedOut(d) => Err(format!(
                "receiver worker did not terminate within {d:?}; shutdown was requested but worker not killed"
            )),
        }
    }

    /// `true` only for [`WorkerOutcome::Ok`].
    pub fn is_ok(&self) -> bool {
        matches!(self, WorkerOutcome::Ok)
    }
}

/// RAII guard: on `Drop`, set the shared shutdown flag (`Release`).
///
/// Runs on **every** scope exit, including early `return`, `?`, and panic
/// unwinding, so a worker can never leave the UI waiting on operator close.
pub struct ShutdownOnDrop {
    flag: Arc<AtomicBool>,
}

impl ShutdownOnDrop {
    pub fn new(flag: Arc<AtomicBool>) -> Self {
        Self { flag }
    }
}

impl Drop for ShutdownOnDrop {
    fn drop(&mut self) {
        self.flag.store(true, Ordering::Release);
    }
}

/// A spawned, supervised worker.
pub struct SupervisedWorker {
    /// Completion channel; the **only** way termination is observed. The
    /// `JoinHandle` returned by `spawn` is discarded (thread runs detached
    /// and self-terminates after sending); `JoinHandle::join` is **never**
    /// called, so termination waiting is always bounded by `recv_timeout`.
    done: Receiver<WorkerOutcome>,
    shutdown: Arc<AtomicBool>,
}

/// Spawn `body` on a named thread under shutdown supervision.
///
/// On **any** exit of `body` (startup error, error, panic unwind, normal), a
/// [`ShutdownOnDrop`] guard sets `shutdown`, a terminal [`WorkerOutcome`] is
/// sent on a completion channel, and shutdown remains requested. Panics in
/// `body` are caught (`catch_unwind`) and reported as
/// [`WorkerOutcome::Panicked`]; they do not silently escape or hang the
/// caller. `spawn` itself failing returns `io::Error` *and* sets `shutdown`.
pub fn spawn_supervised_worker<F>(name: &str, shutdown: Arc<AtomicBool>, body: F) -> std::io::Result<SupervisedWorker>
where
    F: FnOnce() -> Result<(), String> + Send + 'static,
{
    let (done_tx, done_rx) = mpsc::channel::<WorkerOutcome>();
    let worker_shutdown = shutdown.clone();

    let spawn_result = std::thread::Builder::new()
        .name(name.to_string())
        .spawn(move || {
            // Signal shutdown on EVERY exit path, including panic unwind, before
            // signaling completion to the caller.
            let shutdown_guard = ShutdownOnDrop::new(worker_shutdown);
            let outcome = match catch_unwind(AssertUnwindSafe(body)) {
                Ok(Ok(())) => WorkerOutcome::Ok,
                Ok(Err(e)) => WorkerOutcome::Error(e),
                Err(payload) => WorkerOutcome::Panicked(panic_message(payload.as_ref())),
            };
            // Publish shutdown before completion, including on a caught panic.
            // A caller observing the channel must not race the guard's drop.
            drop(shutdown_guard);
            let _ = done_tx.send(outcome);
        });

    match spawn_result {
        // Discard JoinHandle: worker is detached; completion is observed
        // via `done`; termination is awaited only with `recv_timeout`.
        Ok(_handle) => Ok(SupervisedWorker { done: done_rx, shutdown }),
        Err(e) => {
            // No worker will ever run; still request orderly shutdown.
            shutdown.store(true, Ordering::Release);
            Err(e)
        }
    }
}

impl SupervisedWorker {
    /// Explicitly request shutdown (idempotent).
    pub fn request_shutdown(&self) {
        self.shutdown.store(true, Ordering::Release);
    }

    /// Shared shutdown flag (cloneable).
    pub fn shutdown_flag(&self) -> Arc<AtomicBool> {
        self.shutdown.clone()
    }

    /// Whether shutdown has been requested.
    pub fn shutdown_requested(&self) -> bool {
        self.shutdown.load(Ordering::Acquire)
    }

    /// Request shutdown and wait **bounded** for actual worker termination.
    ///
    /// * requests shutdown (`Release`) before waiting,
    /// * `recv_timeout(timeout)` on the completion channel,
    /// * on [`WorkerOutcome::TimedOut`]: worker not killed, not joined, no
    ///   unbounded block; shutdown already requested; error surfaced,
    /// * `std::thread::JoinHandle::join` is **never called**; the
    ///   `JoinHandle` is discarded at spawn; termination waiting is always
    ///   bounded by `timeout`. `std` cannot cancel a running thread; on
    ///   timeout a still-running worker is left detached with shutdown
    ///   already requested (it can no longer block the caller).
    pub fn join_bounded(self, timeout: Duration) -> WorkerOutcome {
        self.shutdown.store(true, Ordering::Release);

        match self.done.recv_timeout(timeout) {
            Ok(outcome) => outcome,
            Err(RecvTimeoutError::Timeout) => WorkerOutcome::TimedOut(timeout),
            Err(RecvTimeoutError::Disconnected) => {
                // Sender dropped without sending; defensive (catch_unwind
                // normally converts panic to WorkerOutcome::Panicked).
                WorkerOutcome::Panicked("worker channel disconnected before reporting outcome".to_string())
            }
        }
    }

    /// Bounded join using [`DEFAULT_WORKER_JOIN_TIMEOUT`].
    pub fn join_bounded_default(self) -> WorkerOutcome {
        self.join_bounded(DEFAULT_WORKER_JOIN_TIMEOUT)
    }
}

fn panic_message(payload: &(dyn Any + Send)) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "unknown panic payload".to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn flag() -> Arc<AtomicBool> {
        Arc::new(AtomicBool::new(false))
    }

    /// Bounded wait helper for asserting the worker itself sets shutdown,
    /// independently of `join_bounded` forcing it.
    fn wait_shutdown(s: &Arc<AtomicBool>, bound: Duration) {
        let start = Instant::now();
        while !s.load(Ordering::Acquire) {
            assert!(start.elapsed() < bound, "worker did not signal shutdown within {bound:?}");
            std::thread::yield_now();
        }
    }

    #[test]
    fn shutdown_guard_sets_flag_on_normal_return() {
        let s = flag();
        {
            let _g = ShutdownOnDrop::new(s.clone());
            assert!(!s.load(Ordering::Acquire));
        }
        assert!(s.load(Ordering::Acquire));
    }

    #[test]
    fn shutdown_guard_sets_flag_on_unwind() {
        let s = flag();
        let r = catch_unwind(AssertUnwindSafe(|| {
            let _g = ShutdownOnDrop::new(s.clone());
            panic!("boom");
        }));
        assert!(r.is_err());
        assert!(s.load(Ordering::Acquire));
    }

    #[test]
    fn completion_is_published_after_shutdown_without_join_request() {
        for result in [Ok(()), Err("startup failed".to_string())] {
            let shutdown = flag();
            let worker = spawn_supervised_worker("completion-order", shutdown.clone(), move || result)
                .expect("spawn");
            // Observe the channel directly: join_bounded would set the flag itself.
            let _ = worker.done.recv_timeout(Duration::from_secs(2)).expect("completion");
            assert!(shutdown.load(Ordering::Acquire));
        }
        let shutdown = flag();
        let worker = spawn_supervised_worker("panic-order", shutdown.clone(), || panic!("test panic"))
            .expect("spawn");
        assert!(matches!(
            worker.done.recv_timeout(Duration::from_secs(2)).expect("completion"),
            WorkerOutcome::Panicked(_)
        ));
        assert!(shutdown.load(Ordering::Acquire));
    }

    #[test]
    fn fake_worker_startup_error_signals_shutdown_and_propagates() {
        let shutdown = flag();
        let worker = spawn_supervised_worker("fake-startup-error", shutdown.clone(), || {
            // Simulate worker runtime construction failing before any work.
            Err("fake startup error: runtime construction failed".to_string())
        })
        .expect("spawn");

        // Worker signals shutdown on its own (not via join_bounded) so UI can exit promptly.
        wait_shutdown(&shutdown, Duration::from_secs(2));

        let outcome = worker.join_bounded(Duration::from_secs(2));
        assert_eq!(
            outcome,
            WorkerOutcome::Error("fake startup error: runtime construction failed".to_string())
        );
        assert!(shutdown.load(Ordering::Acquire));
        assert!(!outcome.is_ok());
        // Failure propagation.
        assert!(outcome.clone().into_result().is_err());
    }

    #[test]
    fn fake_worker_panic_signals_shutdown_and_propagates_unwind() {
        let shutdown = flag();
        let worker = spawn_supervised_worker("fake-panic", shutdown.clone(), || {
            panic!("fake worker panic");
        })
        .expect("spawn");

        wait_shutdown(&shutdown, Duration::from_secs(2));

        let outcome = worker.join_bounded(Duration::from_secs(2));
        match outcome {
            WorkerOutcome::Panicked(msg) => assert!(msg.contains("fake worker panic"), "msg={msg}"),
            other => panic!("expected Panicked, got {other:?}"),
        }
        assert!(shutdown.load(Ordering::Acquire));
    }

    #[test]
    fn fake_worker_panic_with_string_payload_is_captured() {
        let shutdown = flag();
        let worker = spawn_supervised_worker("fake-panic-string", shutdown.clone(), || {
            panic!("{}", String::from("owned panic payload"));
        })
        .expect("spawn");
        let outcome = worker.join_bounded(Duration::from_secs(2));
        assert!(matches!(outcome, WorkerOutcome::Panicked(m) if m.contains("owned panic payload")));
        assert!(shutdown.load(Ordering::Acquire));
    }

    #[test]
    fn normal_worker_ok_signals_shutdown_and_propagates() {
        let shutdown = flag();
        let worker = spawn_supervised_worker("fake-ok", shutdown.clone(), || Ok(())).expect("spawn");
        let outcome = worker.join_bounded(Duration::from_secs(2));
        assert_eq!(outcome, WorkerOutcome::Ok);
        assert!(shutdown.load(Ordering::Acquire));
        assert!(outcome.clone().into_result().is_ok());
    }

    #[test]
    fn stalled_worker_is_bounded_and_not_killed() {
        let shutdown = flag();
        let worker = spawn_supervised_worker("fake-stalled", shutdown.clone(), || {
            // Stalled reconcile/shutdown: ignore shutdown, take a long time.
            std::thread::sleep(Duration::from_millis(500));
            Ok(())
        })
        .expect("spawn");

        let start = Instant::now();
        let outcome = worker.join_bounded(Duration::from_millis(25));
        let elapsed = start.elapsed();

        assert_eq!(outcome, WorkerOutcome::TimedOut(Duration::from_millis(25)));
        assert!(elapsed < Duration::from_millis(250), "not bounded: {elapsed:?}");
        // Shutdown still requested even though worker hasn't terminated.
        assert!(shutdown.load(Ordering::Acquire));
        // Not silently treated as success; error propagated.
        assert!(outcome.clone().into_result().is_err());
    }

    #[test]
    fn stalled_forever_worker_does_not_block_join_bounded() {
        let shutdown = flag();
        let worker = spawn_supervised_worker("fake-stalled-forever", shutdown.clone(), move || {
            loop {
                std::thread::sleep(Duration::from_millis(5));
            }
        })
        .expect("spawn");

        let start = Instant::now();
        let outcome = worker.join_bounded(Duration::from_millis(25));
        assert!(matches!(outcome, WorkerOutcome::TimedOut(_)));
        assert!(start.elapsed() < Duration::from_millis(250));
        assert!(shutdown.load(Ordering::Acquire));
    }

    #[test]
    fn timed_out_then_completed_worker_is_not_joined_unbounded() {
        // Even if the worker would eventually finish, join_bounded returned
        // promptly; we never call JoinHandle::join without a deadline.
        let shutdown = flag();
        let worker = spawn_supervised_worker("fake-slow", shutdown.clone(), || {
            std::thread::sleep(Duration::from_millis(150));
            Ok(())
        })
        .expect("spawn");
        let start = Instant::now();
        let outcome = worker.join_bounded(Duration::from_millis(10));
        assert!(matches!(outcome, WorkerOutcome::TimedOut(_)));
        assert!(start.elapsed() < Duration::from_millis(100));
    }

    #[test]
    fn default_join_timeout_is_bounded_and_documented() {
        assert!(DEFAULT_WORKER_JOIN_TIMEOUT > Duration::ZERO);
    }
}
