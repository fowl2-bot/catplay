//! Ownership adapter for a previously authenticated carkit byte stream.
//! The originating lockdown session is retained until the service is dropped.
//! No pairing, USB enumeration, or live device operations are implemented here.
use std::{
    io,
    pin::Pin,
    task::{Context, Poll},
};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

/// Keep the carkit service and its originating lockdown session together.
/// Field order matters: the service must be dropped before the lockdown guard.
/// Closing the write side does not release the guard while reads remain possible.
pub struct CarkitStream<S, L> {
    service: S,
    _lockdown: L,
}

impl<S, L> CarkitStream<S, L> {
    pub fn new(service: S, lockdown: L) -> Self {
        Self {
            service,
            _lockdown: lockdown,
        }
    }

    #[cfg(all(feature = "usb-host-system-mux", target_os = "linux"))]
    pub(crate) fn into_parts(self) -> (S, L) {
        (self.service, self._lockdown)
    }
}

impl<S: AsyncRead + Unpin, L: Unpin> AsyncRead for CarkitStream<S, L> {
    fn poll_read(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().service).poll_read(cx, buf)
    }
}

impl<S: AsyncWrite + Unpin, L: Unpin> AsyncWrite for CarkitStream<S, L> {
    fn poll_write(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.get_mut().service).poll_write(cx, buf)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().service).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().service).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream, duplex};

    struct Guard(Arc<Mutex<Vec<&'static str>>>);
    impl Drop for Guard {
        fn drop(&mut self) {
            self.0.lock().unwrap().push("lockdown");
        }
    }

    struct Service(DuplexStream, Arc<Mutex<Vec<&'static str>>>);
    impl Drop for Service {
        fn drop(&mut self) {
            self.1.lock().unwrap().push("service");
        }
    }
    impl AsyncRead for Service {
        fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
            Pin::new(&mut self.0).poll_read(cx, buf)
        }
    }
    impl AsyncWrite for Service {
        fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
            Pin::new(&mut self.0).poll_write(cx, buf)
        }
        fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Pin::new(&mut self.0).poll_flush(cx)
        }
        fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Pin::new(&mut self.0).poll_shutdown(cx)
        }
    }

    #[tokio::test]
    async fn retains_lockdown_through_io_shutdown_and_eof() {
        let events = Arc::new(Mutex::new(Vec::new()));
        let (service, mut peer) = duplex(2);
        let mut stream = CarkitStream::new(Service(service, events.clone()), Guard(events.clone()));
        let (a, b) = tokio::join!(stream.write_all(b"hello"), async {
            let mut buf = [0; 5];
            peer.read_exact(&mut buf).await.unwrap();
            assert_eq!(&buf, b"hello");
        });
        a.unwrap();
        assert_eq!(b, ());
        stream.flush().await.unwrap();
        stream.shutdown().await.unwrap();
        assert!(events.lock().unwrap().is_empty());
        let (a, _) = tokio::join!(
            async {
                let mut buf = [0; 5];
                stream.read_exact(&mut buf).await.unwrap();
                assert_eq!(&buf, b"world");
                stream.read(&mut buf).await.unwrap()
            },
            async {
                peer.write_all(b"world").await.unwrap();
                peer.shutdown().await.unwrap();
            }
        );
        assert_eq!(a, 0);
        assert!(events.lock().unwrap().is_empty());
        drop(stream);
        assert_eq!(*events.lock().unwrap(), ["service", "lockdown"]);
    }

    #[test]
    fn split_halves_retain_one_lease_until_both_are_dropped() {
        let events = Arc::new(Mutex::new(Vec::new()));
        let (service, _peer) = duplex(2);
        let (read, write) = tokio::io::split(CarkitStream::new(Service(service, events.clone()), Guard(events.clone())));
        drop(read);
        assert!(events.lock().unwrap().is_empty());
        drop(write);
        assert_eq!(*events.lock().unwrap(), ["service", "lockdown"]);
    }
}
