//! UxPlay process/IPC contract, Linux only. No runtime start call site is
//! enabled. A trusted supervisor must own authorization and networking.
use super::{FramedRtp, ReadEvent, StreamId};
use std::{
    io,
    os::fd::OwnedFd,
    os::unix::net::UnixStream,
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus, Stdio},
    time::{Duration, Instant},
};

const PT: u8 = 96;
const MTU: usize = 1400;

/// No caller-provided GStreamer pipeline or shell arguments. The executable
/// and private home directory must be provisioned by the trusted installer.
pub struct UxPlayPlan {
    executable: PathBuf,
    private_home: PathBuf,
    name: String,
    geometry: String,
    fps: u8,
    ssrc: u32,
}

impl UxPlayPlan {
    pub fn new(executable: &Path, private_home: &Path, name: &str, width: u16, height: u16, fps: u8, ssrc: u32) -> io::Result<Self> {
        if !executable.is_absolute()
            || !private_home.is_absolute()
            || name.is_empty()
            || name.len() > 48
            || name.starts_with('-')
            || !name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b' ' | b'-' | b'_'))
            || !(16..=1920).contains(&width)
            || !(16..=1080).contains(&height)
            || !(1..=60).contains(&fps)
            || ssrc == 0
            || ssrc == u32::MAX
        {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid UxPlay plan"));
        }
        Ok(Self {
            executable: executable.into(),
            private_home: private_home.into(),
            name: name.into(),
            geometry: format!("{width}x{height}@{fps}"),
            fps,
            ssrc,
        })
    }

    pub fn stream_id(&self) -> StreamId {
        StreamId::new(self.ssrc, PT).expect("fixed valid payload type")
    }

    fn command(&self) -> Command {
        let mut c = Command::new(&self.executable);
        // Do not import a user's rc, injected GST plugin path, preload, or
        // arbitrary runtime environment. Deployment must install plugins and
        // libraries in trusted standard locations.
        c.env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("LANG", "C")
            .env("HOME", &self.private_home)
            .current_dir(&self.private_home)
            .args(["-rc", "/dev/null", "-n", &self.name, "-nh", "-s", &self.geometry])
            .args(["-fps", &self.fps.to_string(), "-pin", "-as", "0", "-nofreeze", "-vrtp"])
            .arg(format!(
                "pt={PT} ssrc={} mtu={MTU} config-interval=-1 ! rtpstreampay ! fdsink fd=0 sync=true",
                self.ssrc
            ));
        c
    }
}

/// Owns one process and its unique inherited socket, not a global service.
/// Must be managed off the UI/transport event loop: stop/drop can wait for
/// the OS to reap a killed child. An unexpected exit invalidates the entire
/// receiver epoch. No automatic restart or reconnect is performed.
pub struct ReceiverChild {
    child: Child,
    media: UnixStream,
    framer: FramedRtp,
    exit: Option<ExitStatus>,
    stopped: bool,
}

impl ReceiverChild {
    /// Diagnostics can contain the pairing PIN; supply protected, drained
    /// destinations, not ordinary persistent logs. Caller is responsible for
    /// authorizing the receiver, network exposure and private directory.
    /// The only intended media channel is inherited fd 0 (a bidirectional
    /// Unix stream, not a pipe with a read-only child endpoint).
    pub fn start(plan: &UxPlayPlan, diagnostics_out: Stdio, diagnostics_err: Stdio) -> io::Result<Self> {
        let mut command = plan.command();
        command.stdout(diagnostics_out).stderr(diagnostics_err);
        Self::spawn(command)
    }

    fn spawn(mut command: Command) -> io::Result<Self> {
        let (media, peer) = UnixStream::pair()?;
        media.set_nonblocking(true)?;
        let framer = FramedRtp::new(MTU, Duration::from_millis(500))?;
        let fd: OwnedFd = peer.into();
        command.stdin(Stdio::from(fd));
        let child = command.spawn()?;
        Ok(Self {
            child,
            media,
            framer,
            exit: None,
            stopped: false,
        })
    }

    pub fn poll_exit(&mut self) -> io::Result<Option<ExitStatus>> {
        if self.exit.is_none() {
            self.exit = self.child.try_wait()?;
        }
        Ok(self.exit)
    }

    /// Do not drain queued media after child exit. Media received before
    /// exit still requires the caller's independent generation checks.
    pub fn poll_media(&mut self, now: Instant) -> io::Result<ReadEvent<'_>> {
        if self.stopped || self.poll_exit()?.is_some() {
            return Ok(ReadEvent::Eof);
        }
        self.framer.poll(&mut self.media, now)
    }

    /// Close the media path and request termination without blocking on reap.
    /// Safe to invoke from a revocation path; the dedicated supervisor must
    /// later call stop or poll_exit to reap. No queued media remains readable.
    pub fn request_stop(&mut self) -> io::Result<()> {
        self.stopped = true;
        let _ = self.media.shutdown(std::net::Shutdown::Both);
        if self.poll_exit()?.is_some() {
            return Ok(());
        }
        if let Err(e) = self.child.kill() {
            if self.poll_exit()?.is_some() {
                return Ok(());
            }
            return Err(e);
        }
        Ok(())
    }

    /// Reap the terminated child, off the UI/transport event loop.
    pub fn stop(&mut self) -> io::Result<ExitStatus> {
        self.request_stop()?;
        if let Some(exit) = self.poll_exit()? {
            return Ok(exit);
        }
        let exit = self.child.wait()?;
        self.exit = Some(exit);
        Ok(exit)
    }
}
impl Drop for ReceiverChild {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn fixed_argv_and_no_ambient_config() {
        let p = UxPlayPlan::new(
            Path::new("/usr/bin/uxplay"),
            Path::new("/tmp/private"),
            "CatPlay Parked",
            800,
            480,
            30,
            42,
        )
        .unwrap();
        let c = p.command();
        let args: Vec<_> = c.get_args().map(|s| s.to_string_lossy()).collect();
        assert!(args.windows(2).any(|x| x == ["-rc", "/dev/null"]));
        assert!(args.windows(2).any(|x| x == ["-as", "0"]));
        assert!(args.contains(&"-pin".into()));
        assert_eq!(
            args.last().unwrap(),
            "pt=96 ssrc=42 mtu=1400 config-interval=-1 ! rtpstreampay ! fdsink fd=0 sync=true"
        );
        assert!(
            !args
                .iter()
                .any(|x| x.contains("udpsink") || x.contains("tcpserversink"))
        );
        assert!(UxPlayPlan::new(Path::new("uxplay"), Path::new("/tmp"), "bad", 800, 480, 30, 42).is_err());
        assert!(UxPlayPlan::new(Path::new("/usr/bin/uxplay"), Path::new("/tmp"), "-hls", 800, 480, 30, 42).is_err());
    }
    #[test]
    fn actual_inherited_socket_and_reaped_mock_child() {
        // No UxPlay, GStreamer, network or device. The fixture writes a
        // single length-framed RTP record to the inherited socket, then
        // waits for teardown. No extra child process is created.
        let mut c = Command::new("/bin/sh");
        c.args(["-c", "printf '\\000\\014abcdefghijkl' >&0; read ignored"]);
        c.stdout(Stdio::null()).stderr(Stdio::null());
        let mut child = ReceiverChild::spawn(c).unwrap();
        let start = Instant::now();
        loop {
            match child.poll_media(Instant::now()).unwrap() {
                ReadEvent::Packet(p) => {
                    assert_eq!(p, b"abcdefghijkl");
                    break;
                }
                ReadEvent::Pending => {
                    assert!(start.elapsed() < Duration::from_secs(3));
                    std::thread::sleep(Duration::from_millis(1));
                }
                ReadEvent::Eof => panic!("mock exited before record"),
            }
        }
        child.request_stop().unwrap();
        assert_eq!(child.poll_media(Instant::now()).unwrap(), ReadEvent::Eof);
        let exit = child.stop().unwrap();
        assert_eq!(child.poll_exit().unwrap(), Some(exit));
        assert_eq!(child.poll_media(Instant::now()).unwrap(), ReadEvent::Eof);
    }
}
