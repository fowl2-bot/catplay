//! Host-only loopback fixture, not a firmware listener or HTTP implementation.
use catplay_wolfssl_transport::{Deadline, Server, Socket};
use std::{
    ffi::CString,
    io::{self, Write},
    net::TcpListener,
    os::fd::IntoRawFd,
};

const REQUEST: &[u8] = b"GET /probe HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n";
const RESPONSE: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nOK";

fn main() {
    let mut args = std::env::args();
    let _ = args.next();
    let cert = CString::new(args.next().expect("PEM chain")).unwrap();
    let key = CString::new(args.next().expect("PEM private key")).unwrap();
    assert!(args.next().is_none());
    let tls = Server::new(&cert, &key).expect("valid TLS context");
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    println!("PORT={}", listener.local_addr().unwrap().port());
    io::stdout().flush().unwrap();
    loop {
        let (stream, _) = listener.accept().unwrap();
        let result = (|| {
            let deadline = Deadline::after_ms(1500)?;
            let socket = unsafe { Socket::from_raw_fd(stream.into_raw_fd()) };
            let mut session = tls.accept(socket, deadline)?;
            let mut got = [0; REQUEST.len()];
            let mut off = 0;
            while off < got.len() {
                let n = session.read(&mut got[off..])?;
                if n == 0 {
                    return Err(catplay_wolfssl_transport::Error::Closed);
                }
                off += n;
            }
            // Fixed test bytes exercise only the transport, not an HTTP parser.
            if got != REQUEST {
                return Err(catplay_wolfssl_transport::Error::Configuration);
            }
            session.write_all(RESPONSE)?;
            session.close_notify()
        })();
        match result {
            Ok(()) => println!("OK"),
            Err(e) => println!("ERROR={e:?}"),
        }
        io::stdout().flush().unwrap();
    }
}
