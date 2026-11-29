use std::{
    io::{self},
    net::{SocketAddr, TcpListener, TcpStream, ToSocketAddrs},
    time::Duration,
};

use tokio::{
    net::{
        TcpListener as TokioTcpListener, TcpSocket as TokioTcpSocket, TcpStream as TokioTcpStream,
    },
    time::timeout,
};

pub enum TcpBootstrap {
    Connect(TokioTcpSocket, SocketAddr, Duration),
    AcceptOnce(TokioTcpListener, SocketAddr, Duration),
    PreConnected(TokioTcpStream),
}

impl TcpBootstrap {
    pub async fn resolve(self) -> io::Result<TokioTcpStream> {
        let ret = match self {
            TcpBootstrap::Connect(sock, ip, t) => timeout(t, async move { sock.connect(ip).await })
                .await
                .map_err(|_| {
                    io::Error::new(
                        io::ErrorKind::TimedOut,
                        format!("timed out connecting to {ip} in {t:?}"),
                    )
                })??,
            TcpBootstrap::AcceptOnce(sock, ip, t) => {
                timeout(t, async move { sock.accept().await })
                    .await
                    .map_err(|_| {
                        io::Error::new(
                            io::ErrorKind::TimedOut,
                            format!("timed out connecting to {ip} in {t:?}"),
                        )
                    })??
                    .0
            }
            TcpBootstrap::PreConnected(sock) => sock,
        };
        Ok(ret)
    }

    pub fn connect(ip: impl ToSocketAddrs, timeout: Duration) -> io::Result<Self> {
        // TODO: try all IPs
        let ip = ip.to_socket_addrs()?.next().unwrap();
        let socket = if ip.is_ipv6() {
            TokioTcpSocket::new_v6()?
        } else {
            TokioTcpSocket::new_v4()?
        };

        let timeout = match timeout {
            Duration::ZERO => Duration::MAX,
            _ => timeout,
        };

        Ok(TcpBootstrap::Connect(socket, ip, timeout))
    }

    pub fn accept_once(
        bind_ip: impl ToSocketAddrs,
        timeout: Duration,
    ) -> io::Result<(Self, SocketAddr)> {
        let listener = TcpListener::bind(bind_ip)?;
        listener.set_nonblocking(true)?;

        let listener = TokioTcpListener::from_std(listener)?;
        let local_addr = listener.local_addr()?;

        let timeout = match timeout {
            Duration::ZERO => Duration::MAX,
            _ => timeout,
        };

        Ok((
            TcpBootstrap::AcceptOnce(listener, local_addr, timeout),
            local_addr,
        ))
    }

    pub fn external(stream: TcpStream) -> io::Result<Self> {
        stream.set_nonblocking(true)?;
        let stream = stream.try_into()?;

        Ok(TcpBootstrap::PreConnected(stream))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[tokio::test]
    async fn explicit_loopback_bootstrap_bidirectional() {
        for addr in [
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            IpAddr::V6(Ipv6Addr::LOCALHOST),
        ] {
            let limit = Duration::from_secs(2);
            let (accept, local) = TcpBootstrap::accept_once((addr, 0), limit).unwrap();
            assert_eq!(local.ip(), addr);
            let connect = TcpBootstrap::connect(local, limit).unwrap();
            let (server, client) = tokio::join!(accept.resolve(), connect.resolve());
            let (mut server, mut client) = (server.unwrap(), client.unwrap());
            assert_eq!(server.local_addr().unwrap(), local);
            assert_eq!(server.peer_addr().unwrap(), client.local_addr().unwrap());
            tokio::time::timeout(limit, async {
                client.write_all(b"ping").await.unwrap();
                let mut buf = [0; 4];
                server.read_exact(&mut buf).await.unwrap();
                assert_eq!(&buf, b"ping");
                server.write_all(b"pong").await.unwrap();
                client.read_exact(&mut buf).await.unwrap();
                assert_eq!(&buf, b"pong");
                drop(server);
                assert_eq!(client.read(&mut buf).await.unwrap(), 0);
            })
            .await
            .unwrap();
        }
    }

    #[tokio::test]
    async fn loopback_accept_timeout_releases_listener() {
        let (accept, _local) =
            TcpBootstrap::accept_once(("127.0.0.1", 0), Duration::from_millis(30)).unwrap();
        assert_eq!(
            accept.resolve().await.unwrap_err().kind(),
            io::ErrorKind::TimedOut
        );
    }
}
