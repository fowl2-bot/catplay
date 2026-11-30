//! Isolated, no_std transport prototype for the existing CatPlay HTTP parser.
//! Not wired into firmware. Certificate paths and the listening socket must
//! be selected by the caller; this module never creates a listener.
#![no_std]

use core::{
    ffi::{CStr, c_int},
    marker::PhantomData,
    ptr::NonNull,
};
use wolfcrypt_sys as w;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    Socket,
    Clock,
    Timeout,
    Closed,
    Configuration,
    Tls(c_int),
}

const SUCCESS: c_int = w::WOLFSSL_SUCCESS as c_int;
// wolfSSL_get_error returns OpenSSL-compatible positive error codes.
const WANT_READ: c_int = w::WOLFSSL_ERROR_WANT_READ as c_int;
const WANT_WRITE: c_int = w::WOLFSSL_ERROR_WANT_WRITE as c_int;
const ZERO_RETURN: c_int = w::WOLFSSL_ERROR_ZERO_RETURN as c_int;

// An absolute deadline shared by handshake, request parsing and response.
// Repeated partial records do not reset the budget.
#[derive(Clone, Copy)]
pub struct Deadline(u64);

impl Deadline {
    pub fn after_ms(ms: u32) -> Result<Self, Error> {
        Ok(Self(monotonic_ms()?.checked_add(ms.into()).ok_or(Error::Clock)?))
    }

    fn remaining_ms(self) -> Result<c_int, Error> {
        let now = monotonic_ms()?;
        let remaining = self
            .0
            .checked_sub(now)
            .filter(|n| *n > 0)
            .ok_or(Error::Timeout)?;
        Ok(remaining.min(c_int::MAX as u64) as c_int)
    }
}

fn monotonic_ms() -> Result<u64, Error> {
    let mut ts = core::mem::MaybeUninit::<libc::timespec>::uninit();
    // SAFETY: clock_gettime initializes the supplied timespec on success.
    if unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, ts.as_mut_ptr()) } != 0 {
        return Err(Error::Clock);
    }
    let ts = unsafe { ts.assume_init() };
    let seconds = u64::try_from(ts.tv_sec).map_err(|_| Error::Clock)?;
    let nanos = u64::try_from(ts.tv_nsec).map_err(|_| Error::Clock)?;
    seconds
        .checked_mul(1000)
        .and_then(|s| s.checked_add(nanos / 1_000_000))
        .ok_or(Error::Clock)
}

/// Exclusive ownership of an accepted, connected TCP socket.
pub struct Socket(c_int);

impl Socket {
    /// # Safety
    /// fd must be an open, connected TCP socket, uniquely owned by the caller,
    /// transferred here permanently. No other code may close it, change its
    /// file status flags or read/write it after transfer.
    pub unsafe fn from_raw_fd(fd: c_int) -> Self {
        Self(fd)
    }

    fn nonblocking(&self) -> Result<(), Error> {
        // SAFETY: descriptor remains owned by self.
        let flags = unsafe { libc::fcntl(self.0, libc::F_GETFL) };
        if flags < 0 || unsafe { libc::fcntl(self.0, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
            return Err(Error::Socket);
        }
        let flags = unsafe { libc::fcntl(self.0, libc::F_GETFD) };
        if flags < 0 || unsafe { libc::fcntl(self.0, libc::F_SETFD, flags | libc::FD_CLOEXEC) } < 0 {
            return Err(Error::Socket);
        }
        Ok(())
    }

    fn wait(&self, events: libc::c_short, deadline: Deadline) -> Result<(), Error> {
        loop {
            let timeout = deadline.remaining_ms()?;
            let mut pfd = libc::pollfd {
                fd: self.0,
                events,
                revents: 0,
            };
            // SAFETY: a single initialized pollfd is valid throughout the call.
            let rc = unsafe { libc::poll(&mut pfd, 1, timeout) };
            if rc == 0 {
                return Err(Error::Timeout);
            }
            if rc < 0 {
                // SAFETY: errno is thread-local and valid after a failed poll.
                if unsafe { *libc::__errno_location() } == libc::EINTR {
                    continue;
                }
                return Err(Error::Socket);
            }
            if pfd.revents & libc::POLLNVAL != 0 {
                return Err(Error::Socket);
            }
            if pfd.revents & events != 0 {
                return Ok(());
            }
            if pfd.revents & (libc::POLLERR | libc::POLLHUP) != 0 {
                return Err(Error::Closed);
            }
        }
    }
}

impl Drop for Socket {
    fn drop(&mut self) {
        // SAFETY: this object owns the descriptor. Do not retry close on EINTR.
        unsafe { libc::close(self.0) };
    }
}

/// One context per listener. Context and sessions deliberately !Send/!Sync.
/// The process must not separately call wolfSSL_Cleanup or change global
/// wolfSSL initialization policy while this object is alive.
pub struct Server {
    ctx: NonNull<w::WOLFSSL_CTX>,
    _single_thread: PhantomData<*mut ()>,
}

impl Server {
    /// Use a provisioned certificate chain and matching PEM private key.
    /// No generated device key, anonymous cipher, client trust bypass or
    /// plaintext fallback. The caller must protect the private key.
    pub fn new(cert: &CStr, key: &CStr) -> Result<Self, Error> {
        // SAFETY: wolfSSL_Init/Cleanup are a balanced reference pair. The
        // context owns the method returned by wolfTLSv1_3_server_method.
        if unsafe { w::wolfSSL_Init() } != SUCCESS {
            return Err(Error::Configuration);
        }
        let Some(ctx) = NonNull::new(unsafe { w::wolfSSL_CTX_new(w::wolfTLSv1_3_server_method()) }) else {
            unsafe { w::wolfSSL_Cleanup() };
            return Err(Error::Configuration);
        };
        let server = Self {
            ctx,
            _single_thread: PhantomData,
        };
        let p = server.ctx.as_ptr();
        // The TLS 1.3-specific method rejects legacy protocols.
        // SAFETY: valid owned context; strings are NUL-terminated for these
        // synchronous loading calls. On error RAII releases the context.
        if unsafe { w::wolfSSL_CTX_use_certificate_chain_file(p, cert.as_ptr()) } != SUCCESS
            || unsafe { w::wolfSSL_CTX_use_PrivateKey_file(p, key.as_ptr(), w::WOLFSSL_FILETYPE_PEM as c_int) } != SUCCESS
            || unsafe { w::wolfSSL_CTX_check_private_key(p) } != SUCCESS
        {
            return Err(Error::Configuration);
        }
        Ok(server)
    }

    pub fn accept(&self, socket: Socket, deadline: Deadline) -> Result<Session<'_>, Error> {
        deadline.remaining_ms()?;
        socket.nonblocking()?;
        // SAFETY: the context outlives the returned session.
        let ssl = NonNull::new(unsafe { w::wolfSSL_new(self.ctx.as_ptr()) }).ok_or(Error::Configuration)?;
        let mut session = Session {
            ssl,
            socket,
            deadline,
            _server: self,
        };
        // wolfSSL_set_fd borrows the socket; Session owns and closes it.
        if unsafe { w::wolfSSL_set_fd(ssl.as_ptr(), session.socket.0) } != SUCCESS {
            return Err(Error::Socket);
        }
        // Prevent an untrusted peer closing a socket from killing the process.
        unsafe { w::wolfSSL_SetIOWriteFlags(ssl.as_ptr(), libc::MSG_NOSIGNAL) };
        session.handshake()?;
        Ok(session)
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        // SAFETY: no Session borrowing self can remain alive.
        unsafe {
            w::wolfSSL_CTX_free(self.ctx.as_ptr());
            w::wolfSSL_Cleanup();
        }
    }
}

pub struct Session<'a> {
    ssl: NonNull<w::WOLFSSL>,
    socket: Socket,
    deadline: Deadline,
    _server: &'a Server,
}

impl Session<'_> {
    fn retry(&self, rc: c_int) -> Result<(), Error> {
        // SAFETY: called immediately after a failed operation on this SSL.
        match unsafe { w::wolfSSL_get_error(self.ssl.as_ptr(), rc) } {
            WANT_READ => self.socket.wait(libc::POLLIN, self.deadline),
            WANT_WRITE => self.socket.wait(libc::POLLOUT, self.deadline),
            ZERO_RETURN => Err(Error::Closed),
            n => Err(Error::Tls(n)),
        }
    }

    fn handshake(&mut self) -> Result<(), Error> {
        loop {
            self.deadline.remaining_ms()?;
            let rc = unsafe { w::wolfSSL_accept(self.ssl.as_ptr()) };
            if rc == SUCCESS {
                return Ok(());
            }
            self.retry(rc)?;
        }
    }

    /// Read decrypted bytes into the existing HTTP parser's bounded buffer.
    pub fn read(&mut self, out: &mut [u8]) -> Result<usize, Error> {
        if out.is_empty() {
            return Ok(0);
        }
        let len = out.len().min(c_int::MAX as usize) as c_int;
        loop {
            self.deadline.remaining_ms()?;
            let rc = unsafe { w::wolfSSL_read(self.ssl.as_ptr(), out.as_mut_ptr().cast(), len) };
            if rc > 0 {
                return Ok(rc as usize);
            }
            self.retry(rc)?;
        }
    }

    /// Retry WANT_READ/WRITE using exactly the same pointer and length;
    /// advance the slice only after a successful partial write.
    pub fn write_all(&mut self, mut bytes: &[u8]) -> Result<(), Error> {
        while !bytes.is_empty() {
            self.deadline.remaining_ms()?;
            let len = bytes.len().min(c_int::MAX as usize) as c_int;
            let rc = unsafe { w::wolfSSL_write(self.ssl.as_ptr(), bytes.as_ptr().cast(), len) };
            if rc > 0 {
                bytes = bytes.get(rc as usize..).ok_or(Error::Configuration)?;
            } else {
                self.retry(rc)?;
            }
        }
        Ok(())
    }

    /// Send close_notify within the same budget. Do not wait for the peer's
    /// close_notify (HTTP response is complete and socket is single-use).
    pub fn close_notify(&mut self) -> Result<(), Error> {
        loop {
            self.deadline.remaining_ms()?;
            let rc = unsafe { w::wolfSSL_shutdown(self.ssl.as_ptr()) };
            // SHUTDOWN_NOT_DONE depends on the actual linked build flags.
            // In that case the local close_notify has already been sent.
            if rc == SUCCESS || rc == w::WOLFSSL_SHUTDOWN_NOT_DONE as c_int {
                return Ok(());
            }
            self.retry(rc)?;
        }
    }
}

impl Drop for Session<'_> {
    fn drop(&mut self) {
        // SAFETY: free SSL before dropping owned socket. Never perform
        // network I/O in Drop; errors/timeouts close instead of falling back.
        unsafe { w::wolfSSL_free(self.ssl.as_ptr()) };
    }
}
