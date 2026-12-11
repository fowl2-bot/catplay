//! One bounded decode lane per pane. The worker never owns a receiver or HID
//! handle: stale completion can only be discarded by the presentation owner.
use super::split_binding::Active;
use catplay_desktop::{Frame, VideoCodec, software::H264Decoder, split::Session};
use std::{
    sync::mpsc::{self, Receiver, SyncSender, TryRecvError},
    thread::{self, JoinHandle},
    time::Instant,
};

pub(super) struct Job {
    pub session: Session,
    pub active: Active,
    pub deadline: Instant,
    pub packet: Frame,
}

/// CPU-only transfer; don't move a DecodedFrame's Windows GPU handle across
/// threads. The eventual native GPU path needs its own device ownership.
pub(super) struct CpuRaster {
    pub width: usize,
    pub height: usize,
    pub pixels: Vec<u32>,
}
pub(super) struct Completion {
    pub session: Session,
    pub active: Active,
    pub deadline: Instant,
    pub result: Result<Option<CpuRaster>, String>,
}

pub(super) struct Lane {
    tx: SyncSender<Job>,
    rx: Receiver<Completion>,
    in_flight: bool,
    thread: JoinHandle<()>,
}
impl Lane {
    pub fn new() -> Result<Self, String> {
        let mut decoder: Option<H264Decoder> = None;
        let mut previous = None;
        Self::spawn_with(move |job| {
            if previous != Some(job.session) || decoder.is_none() {
                decoder = Some(H264Decoder::new().map_err(|e| e.to_string())?);
                previous = Some(job.session);
            }
            if job.packet.codec != VideoCodec::H264 {
                return Err("offline split reference supports H.264 only".into());
            }
            let decoded = decoder
                .as_mut()
                .unwrap()
                .decode(&job.packet)
                .map_err(|e| e.to_string())?;
            decoded
                .map(|f| {
                    if f.generation != job.active.generation || f.ownership_epoch != job.active.epoch {
                        return Err("decoder returned a mismatched generation".into());
                    }
                    Ok(CpuRaster {
                        width: f.width,
                        height: f.height,
                        pixels: f.pixels,
                    })
                })
                .transpose()
        })
    }

    pub(super) fn spawn_with<F>(mut decode: F) -> Result<Self, String>
    where
        F: FnMut(&Job) -> Result<Option<CpuRaster>, String> + Send + 'static,
    {
        let (tx, jobs) = mpsc::sync_channel::<Job>(1);
        let (results, rx) = mpsc::sync_channel::<Completion>(1);
        let thread = thread::Builder::new()
            .name("split-decode".into())
            .spawn(move || {
                while let Ok(job) = jobs.recv() {
                    let result = decode(&job);
                    if results
                        .send(Completion {
                            session: job.session,
                            active: job.active,
                            deadline: job.deadline,
                            result,
                        })
                        .is_err()
                    {
                        break;
                    }
                }
            })
            .map_err(|e| e.to_string())?;
        Ok(Self {
            tx,
            rx,
            in_flight: false,
            thread,
        })
    }
    pub fn busy(&self) -> bool {
        self.in_flight
    }
    pub fn finished(&self) -> bool {
        self.thread.is_finished()
    }
    pub fn submit(&mut self, job: Job) -> Result<(), String> {
        if self.in_flight {
            return Err("decode lane already has an outstanding job".into());
        }
        self.tx.try_send(job).map_err(|e| e.to_string())?;
        self.in_flight = true;
        Ok(())
    }
    pub fn take(&mut self) -> Result<Option<Completion>, String> {
        if !self.in_flight {
            return if self.finished() {
                Err("decode lane exited".into())
            } else {
                Ok(None)
            };
        }
        match self.rx.try_recv() {
            Ok(done) => {
                self.in_flight = false;
                Ok(Some(done))
            }
            Err(TryRecvError::Empty) => Ok(None),
            Err(TryRecvError::Disconnected) => {
                self.in_flight = false;
                Err("decode lane exited with outstanding job".into())
            }
        }
    }
}
// Dropping disconnects both channels and detaches the thread. A blocked codec
// cannot be forcibly killed by std; never replace a live lane during rebinding.
// No detached lane retains a Desktop or can publish into a later binding.

#[cfg(test)]
mod tests {
    use super::*;
    use catplay_desktop::split::Pane;
    use std::time::Duration;
    fn job(pane: Pane, incarnation: u64) -> Job {
        Job {
            session: Session {
                pane,
                incarnation,
                generation: 1,
            },
            active: Active {
                generation: 1,
                epoch: 1,
                display: (800, 480),
            },
            deadline: Instant::now(),
            packet: Frame {
                codec: VideoCodec::H264,
                ownership_epoch: 1,
                generation: 1,
                pts_us: 0,
                keyframe: true,
                annex_b: vec![],
            },
        }
    }
    #[test]
    fn blocked_lane_does_not_block_peer_or_admit_second_job() {
        let (entered_tx, entered_rx) = mpsc::sync_channel(1);
        let (release_tx, release_rx) = mpsc::sync_channel(1);
        let mut a = Lane::spawn_with(move |_| {
            entered_tx.send(()).unwrap();
            release_rx.recv().unwrap();
            Ok(None)
        })
        .unwrap();
        let mut b = Lane::spawn_with(|_| Ok(None)).unwrap();
        a.submit(job(Pane::A, 1)).unwrap();
        entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(a.submit(job(Pane::A, 2)).is_err());
        assert!(a.take().unwrap().is_none());
        b.submit(job(Pane::B, 1)).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(done) = b.take().unwrap() {
                assert_eq!(done.session.pane, Pane::B);
                assert!(done.result.is_ok());
                break;
            }
            assert!(Instant::now() < deadline, "peer lane did not progress");
            thread::yield_now();
        }
        assert!(a.busy());
        release_tx.send(()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(done) = a.take().unwrap() {
                assert_eq!(done.session.incarnation, 1);
                break;
            }
            assert!(Instant::now() < deadline, "old lane did not drain");
            thread::yield_now();
        }
        assert!(!a.busy());
    }
}
