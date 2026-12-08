#[cfg(any(windows, target_os = "linux", test))]
mod peer_routes;
#[cfg(any(windows, target_os = "linux"))]
pub use peer_routes::BluetoothPeerRoute;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub use linux::*;
#[cfg(windows)]
mod windows_manager;
#[cfg(windows)]
pub use windows_manager::*;

#[cfg(test)]
use std::sync::Arc;

// A late remote completion carries its original registration receiver.
// It is never rebound to a new car/registration.
fn registration_admitted(registration: &tokio::sync::watch::Receiver<bool>, admission: &dyn Fn() -> bool) -> bool {
    *registration.borrow() && admission()
}

async fn while_registration_live(mut registration: tokio::sync::watch::Receiver<bool>, task: impl Future<Output = ()>) {
    tokio::select! {
        biased;
        _ = registration.wait_for(|live| !*live) => {},
        _ = task => {},
    }
}

#[cfg(test)]
mod registration_epoch_tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;
    use tokio::sync::{oneshot, watch};

    #[tokio::test]
    async fn delayed_remote_completion_cannot_join_next_registration() {
        let (old_owner, old_callback) = watch::channel(true);
        let (dispatched, dispatched_rx) = oneshot::channel();
        let (complete, complete_rx) = oneshot::channel();
        let remote = tokio::spawn(async move {
            dispatched.send(()).unwrap();
            complete_rx.await.unwrap();
            registration_admitted(&old_callback, &|| true)
        });
        dispatched_rx.await.unwrap();
        old_owner.send_replace(false);
        let (_new_owner, new_callback) = watch::channel(true);
        assert!(registration_admitted(&new_callback, &|| true));
        complete.send(()).unwrap();
        assert!(!remote.await.unwrap());
    }

    #[tokio::test]
    async fn revocation_cancels_an_idle_admitted_stream() {
        let (owner, callback) = watch::channel(true);
        let (started, started_rx) = oneshot::channel();
        let finished = Arc::new(AtomicBool::new(false));
        let signal = finished.clone();
        let task = tokio::spawn(async move {
            while_registration_live(callback, async move {
                started.send(()).unwrap();
                std::future::pending::<()>().await;
            })
            .await;
            signal.store(true, Ordering::Release);
        });
        started_rx.await.unwrap();
        owner.send_replace(false);
        tokio::time::timeout(Duration::from_secs(1), task)
            .await
            .unwrap()
            .unwrap();
        assert!(finished.load(Ordering::Acquire));
    }

    #[test]
    fn current_car_admission_is_required_even_with_live_registration() {
        let (_owner, callback) = watch::channel(true);
        assert!(!registration_admitted(&callback, &|| false));
        assert!(registration_admitted(&callback, &|| true));
    }
}
