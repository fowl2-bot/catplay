use bytes::BytesMut;
use catplay_iap2_link::PacketFrame;
use catplay_util::{AsyncShutdown, EventReconciler, EventSleeper, EventToken, event_select, sleeper};
use log::{debug, trace};
use std::io;
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadHalf, WriteHalf, split},
    select,
};

use crate::{
    CsmSessionError, CsmSessionResult,
    tokio::{AsyncClient, AsyncClientDrain},
};

#[derive(EventReconciler, AsyncShutdown)]
#[reconcile_error(CsmSessionError)]
#[reconcile_func(reconcile)]
pub struct AsyncClientStream<S: AsyncRead + AsyncWrite + Send> {
    #[reconcile_pop]
    error: Option<CsmSessionError>,

    #[reconcile]
    #[shutdown]
    client: AsyncClient,
    client_tx: AsyncClientDrain,
    read_half: ReadHalf<S>,
    write_half: WriteHalf<S>,
    rx_frame: Option<PacketFrame<Vec<u8>>>,
    rx_buf: BytesMut,
    tx_buf: BytesMut,
    tx_needs_flush: bool,
}

impl<S: AsyncRead + AsyncWrite + Send> AsyncClientStream<S> {
    const PIPE_BUFFER: usize = 16384;

    pub fn new(client: AsyncClient, client_tx: AsyncClientDrain, stream: S) -> Self {
        let spl = split(stream);

        Self {
            read_half: spl.0,
            write_half: spl.1,
            rx_frame: None,
            rx_buf: BytesMut::with_capacity(Self::PIPE_BUFFER),
            tx_buf: BytesMut::new(),
            tx_needs_flush: false,
            error: None,
            client,
            client_tx,
        }
    }

    async fn reconcile(&mut self) -> CsmSessionResult<()> {
        if self.tx_buf.is_empty()
            && !self.tx_needs_flush
            && let Some(frame) = self.client_tx.take()
        {
            debug!("Received TX frame sized {} / total buf {}", frame.frame.len(), self.tx_buf.len());
            trace!(
                "... frame that was written: index={:?} bytes={}",
                frame.packet_index,
                frame.frame.len()
            );
            self.tx_buf.extend_from_slice(frame.frame.as_ref());
        }

        Ok(())
    }

    async fn sleep_io(
        read_half: &mut ReadHalf<S>,
        write_half: &mut WriteHalf<S>,
        rx_frame: &mut Option<PacketFrame<Vec<u8>>>,
        rx_buf: &mut BytesMut,
        tx_buf: &mut BytesMut,
        tx_needs_flush: &mut bool,
        error: &mut Option<CsmSessionError>,
    ) -> Option<EventToken> {
        select! {
            v = read_half.read_buf(rx_buf) => match v {
                Ok(0) => {
                    error.replace(io::Error::new(io::ErrorKind::UnexpectedEof, "iAP2 transport closed").into());
                }
                Ok(n) => {
                    debug!("Read {n} bytes");
                    debug_assert!(rx_frame.is_none());
                    let frame: PacketFrame<Vec<u8>> = PacketFrame::new(None, rx_buf.split().into());
                    trace!(
                        "... frame that was read: index={:?} bytes={}",
                        frame.packet_index,
                        frame.frame.len()
                    );
                    rx_frame.replace(frame);
                }
                Err(err) => {
                    error.replace(err.into());
                }
            },
            v = async {
                if !tx_buf.is_empty() {
                    let n = write_half.write_buf(tx_buf).await?;
                    if n == 0 {
                        return Err(io::Error::new(io::ErrorKind::WriteZero, "iAP2 transport made no write progress"));
                    }
                    debug!("Wrote {n} bytes");
                    *tx_needs_flush = true;
                } else {
                    // Buffered TLS streams require explicit flush. Keep reads
                    // independently pollable while the flush is pending.
                    write_half.flush().await?;
                    *tx_needs_flush = false;
                }
                Ok::<(), io::Error>(())
            }, if !tx_buf.is_empty() || *tx_needs_flush => {
                if let Err(err) = v {
                    error.replace(err.into());
                }
            }
        }

        Some(EventToken(1))
    }

    /// Stop the iAP2 client and reclaim its exclusively owned transport.
    /// This deliberately discards queued protocol bytes rather than trying
    /// to flush a stale session. The owner can then close the transport.
    pub async fn into_shutdown_stream(mut self) -> S
    where
        S: Unpin,
    {
        self.shutdown().await;
        self.read_half.unsplit(self.write_half)
    }

    pub fn client_mut(&mut self) -> &mut AsyncClient {
        &mut self.client
    }
}

impl<S: AsyncRead + AsyncWrite + Send> EventSleeper for AsyncClientStream<S> {
    async fn sleep(&mut self) -> Option<EventToken> {
        let token = {
            let mut client = &mut self.client;
            let mut client_tx = &mut self.client_tx;
            let read_half = &mut self.read_half;
            let write_half = &mut self.write_half;
            let rx_frame = &mut self.rx_frame;
            let rx_buf = &mut self.rx_buf;
            let tx_buf = &mut self.tx_buf;
            let tx_needs_flush = &mut self.tx_needs_flush;
            let error = &mut self.error;

            event_select!(
                client,
                client_tx,
                sleeper(Self::sleep_io(
                    read_half,
                    write_half,
                    rx_frame,
                    rx_buf,
                    tx_buf,
                    tx_needs_flush,
                    error
                ))
            )
        };

        if let Some(frame) = self.rx_frame.take() {
            self.client.read_frame(&frame);
        }

        token
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        pin::Pin,
        task::{Context, Poll},
    };
    use tokio::io::ReadBuf;

    #[derive(Default)]
    struct BufferedIo {
        zero_write: bool,
        pending_flush: bool,
        input: Option<u8>,
        pending: Vec<u8>,
        flushed: Vec<u8>,
    }

    impl AsyncRead for BufferedIo {
        fn poll_read(mut self: Pin<&mut Self>, _: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
            if let Some(byte) = self.input.take() {
                buf.put_slice(&[byte]);
                Poll::Ready(Ok(()))
            } else {
                Poll::Pending
            }
        }
    }

    impl AsyncWrite for BufferedIo {
        fn poll_write(mut self: Pin<&mut Self>, _: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
            if self.zero_write {
                return Poll::Ready(Ok(0));
            }
            let n = buf.len().min(2);
            self.pending.extend_from_slice(&buf[..n]);
            Poll::Ready(Ok(n))
        }

        fn poll_flush(mut self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
            if self.pending_flush {
                return Poll::Pending;
            }
            let pending = std::mem::take(&mut self.pending);
            self.flushed.extend_from_slice(&pending);
            Poll::Ready(Ok(()))
        }

        fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    struct Pipe<S> {
        read: ReadHalf<S>,
        write: WriteHalf<S>,
        frame: Option<PacketFrame<Vec<u8>>>,
        rx: BytesMut,
        tx: BytesMut,
        flush: bool,
        err: Option<CsmSessionError>,
    }

    impl<S: AsyncRead + AsyncWrite + Send> Pipe<S> {
        fn new(stream: S, bytes: &[u8]) -> Self {
            let (read, write) = split(stream);
            Self {
                read,
                write,
                frame: None,
                rx: BytesMut::with_capacity(128),
                tx: BytesMut::from(bytes),
                flush: false,
                err: None,
            }
        }

        async fn step(&mut self) {
            AsyncClientStream::<S>::sleep_io(
                &mut self.read,
                &mut self.write,
                &mut self.frame,
                &mut self.rx,
                &mut self.tx,
                &mut self.flush,
                &mut self.err,
            )
            .await;
        }
    }

    #[tokio::test]
    async fn eof_is_transport_error_not_empty_frame() {
        let (stream, peer) = tokio::io::duplex(16);
        drop(peer);
        let mut pipe = Pipe::new(stream, b"");
        pipe.step().await;
        assert!(pipe.frame.is_none());
        assert!(matches!(pipe.err, Some(CsmSessionError::Io(e)) if e.kind() == io::ErrorKind::UnexpectedEof));
    }

    #[tokio::test]
    async fn zero_write_is_transport_error() {
        let mut pipe = Pipe::new(
            BufferedIo {
                zero_write: true,
                ..Default::default()
            },
            b"x",
        );
        pipe.step().await;
        assert!(matches!(pipe.err, Some(CsmSessionError::Io(e)) if e.kind() == io::ErrorKind::WriteZero));
        assert_eq!(&pipe.tx[..], b"x");
    }

    #[tokio::test]
    async fn partial_writes_are_drained_then_flushed() {
        let mut pipe = Pipe::new(BufferedIo::default(), b"hello");
        for remaining in [3, 1, 0] {
            pipe.step().await;
            assert_eq!(pipe.tx.len(), remaining);
            assert!(pipe.flush);
            assert!(pipe.err.is_none());
        }
        pipe.step().await;
        assert!(!pipe.flush);
        let io = pipe.read.unsplit(pipe.write);
        assert!(io.pending.is_empty());
        assert_eq!(io.flushed, b"hello");
    }

    #[tokio::test]
    async fn pending_flush_does_not_block_read() {
        let mut pipe = Pipe::new(
            BufferedIo {
                pending_flush: true,
                input: Some(7),
                ..Default::default()
            },
            b"",
        );
        pipe.flush = true;
        tokio::time::timeout(std::time::Duration::from_secs(1), pipe.step())
            .await
            .unwrap();
        assert!(pipe.flush);
        assert_eq!(pipe.frame.unwrap().frame, vec![7]);
        assert!(pipe.err.is_none());
    }
}
