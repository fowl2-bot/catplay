//! Fade-in for music that resumes after a phone call, against a loud burst at hangup.
//!
//! The call-state producer calls [`CallEndSignal::notify`]. Each music PCM pair,
//! including one opened after the call, then ramps its next audible samples from
//! silence to unity. Gain never exceeds 1, so the ramp cannot clip.

use std::{
    f32::consts::PI,
    sync::{Arc, LazyLock, Mutex, PoisonError},
    time::{Duration, Instant},
};

use catplay_carplay::audio::{RingConsumer, RingProducer, RingSegment};

const FADE_IN: Duration = Duration::from_millis(120);
/// Music starting later than this after the call is not ramped.
const PENDING_FOR: Duration = Duration::from_secs(10);
const SCRATCH_SAMPLES: usize = 512;

#[derive(Clone, Default)]
pub(crate) struct CallEndSignal {
    /// Count of call ends and the time of the latest one.
    latest: Arc<Mutex<(u64, Option<Instant>)>>,
}

impl CallEndSignal {
    pub(crate) fn shared() -> Self {
        static SHARED: LazyLock<CallEndSignal> = LazyLock::new(CallEndSignal::default);
        SHARED.clone()
    }

    pub(crate) fn notify(&self) {
        let mut latest = self.latest.lock().unwrap_or_else(PoisonError::into_inner);
        *latest = (latest.0 + 1, Some(Instant::now()));
    }

    pub(crate) fn latest(&self) -> (u64, Option<Instant>) {
        *self.latest.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Raised-cosine ramp over interleaved frames.
struct Ramp {
    channels: usize,
    frames: usize,
    position: usize,
}

impl Ramp {
    fn new(sample_rate: usize, channels: usize) -> Self {
        Self {
            channels: channels.clamp(1, SCRATCH_SAMPLES),
            frames: (sample_rate * FADE_IN.as_millis() as usize / 1000).max(1),
            position: 0,
        }
    }

    fn done(&self) -> bool {
        self.position >= self.frames
    }

    fn apply(&mut self, samples: &mut [i16]) {
        for frame in samples.chunks_mut(self.channels) {
            if self.done() {
                return;
            }
            // Leading silence must not use up the ramp.
            if self.position == 0 && frame.iter().all(|&s| s == 0) {
                continue;
            }
            let gain = 0.5 - 0.5 * (PI * self.position as f32 / self.frames as f32).cos();
            for sample in frame {
                *sample = (f32::from(*sample) * gain) as i16;
            }
            self.position += 1;
        }
    }

    fn skip(&mut self, samples: usize) {
        if self.position > 0 {
            self.position = self.position.saturating_add(samples / self.channels);
        }
    }
}

/// Per-pair state. Only music pairs get one.
pub(crate) struct CallEndFade {
    signal: CallEndSignal,
    seen: u64,
    sample_rate: usize,
    channels: usize,
    ramp: Option<Ramp>,
}

impl CallEndFade {
    pub(crate) fn new(signal: CallEndSignal) -> Self {
        Self {
            signal,
            seen: 0,
            sample_rate: 48_000,
            channels: 2,
            ramp: None,
        }
    }

    pub(crate) fn configure(&mut self, sample_rate: usize, channels: usize) {
        self.sample_rate = sample_rate;
        self.channels = channels;
    }

    /// Same contract as `RingProducer::transfer_from`, ramping while a call end is pending.
    pub(crate) fn transfer(&mut self, destination: &mut RingProducer<i16>, source: &mut RingConsumer<i16>) -> usize {
        let (seen, at) = self.signal.latest();
        if seen != self.seen {
            self.seen = seen;
            self.ramp = at
                .is_some_and(|at| at.elapsed() <= PENDING_FOR)
                .then(|| Ramp::new(self.sample_rate, self.channels));
        }
        let Some(ramp) = self.ramp.as_mut() else {
            return destination.transfer_from(source);
        };

        let stat = destination.stat();
        let free = stat.capacity.saturating_sub(stat.readable);
        let chunk = SCRATCH_SAMPLES - SCRATCH_SAMPLES % ramp.channels;
        let mut scratch = [0i16; SCRATCH_SAMPLES];
        let mut transferred = 0;
        for segment in source.iter_segments(free, false) {
            match segment {
                RingSegment::Data(data) => {
                    for part in data.chunks(chunk) {
                        let out = &mut scratch[..part.len()];
                        out.copy_from_slice(part);
                        ramp.apply(out);
                        destination.write(out);
                    }
                }
                RingSegment::Gap(n) | RingSegment::Overflow(n) => {
                    ramp.skip(n);
                    destination.advance_timeline(n);
                }
                RingSegment::Underflow(_) => unreachable!("underflow emission is disabled"),
            }
            transferred += segment.len();
        }
        if ramp.done() {
            self.ramp = None;
        }
        transferred
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use catplay_carplay::audio::RingBuffer;

    const RATE: usize = 48_000;
    const RAMP_FRAMES: usize = RATE * 120 / 1000;

    fn run(fade: &mut CallEndFade, input: &[i16]) -> Vec<i16> {
        let (mut writer, mut source) = RingBuffer::spsc(input.len());
        let (mut destination, mut reader) = RingBuffer::spsc(input.len());
        writer.write(input);
        assert_eq!(fade.transfer(&mut destination, &mut source), input.len());
        let mut out = vec![0; input.len()];
        reader.read(&mut out).unwrap();
        out
    }

    #[test]
    fn passes_through_until_a_call_ends() {
        let signal = CallEndSignal::default();
        let mut fade = CallEndFade::new(signal);
        let input = [i16::MIN, i16::MAX, -1, 1];
        assert_eq!(run(&mut fade, &input), input);
    }

    #[test]
    fn ramp_starts_silent_rises_and_never_exceeds_the_input() {
        let signal = CallEndSignal::default();
        let mut fade = CallEndFade::new(signal.clone());
        signal.notify();
        let input: Vec<i16> = std::iter::repeat_n([i16::MAX, i16::MIN], RAMP_FRAMES + 100).flatten().collect();
        // Split across transfers to check that the ramp position persists.
        let (head, tail) = input.split_at(RAMP_FRAMES);
        let mut out = run(&mut fade, head);
        out.extend(run(&mut fade, tail));
        assert_eq!(&out[..2], &[0, 0]);
        let mut previous = [0, 0];
        for frame in out.chunks(2) {
            assert!(frame[0] >= previous[0] && frame[1] <= previous[1], "monotonic, no wrap");
            previous = [frame[0], frame[1]];
        }
        assert_eq!(&out[2 * RAMP_FRAMES..], &input[2 * RAMP_FRAMES..]);
        assert_eq!(run(&mut fade, &input[..8]), &input[..8], "one ramp per call end");
    }

    #[test]
    fn leading_silence_does_not_use_up_the_ramp() {
        let signal = CallEndSignal::default();
        let mut fade = CallEndFade::new(signal.clone());
        signal.notify();
        let silence = vec![0; 4 * RAMP_FRAMES];
        assert_eq!(run(&mut fade, &silence), silence);
        assert_eq!(run(&mut fade, &[10_000; 4])[..2], [0, 0]);
    }

    #[test]
    fn pair_created_after_the_call_still_ramps() {
        let signal = CallEndSignal::default();
        signal.notify();
        let mut fade = CallEndFade::new(signal);
        assert_eq!(run(&mut fade, &[10_000; 4])[..2], [0, 0]);
    }

    #[test]
    fn gaps_keep_the_timeline() {
        let signal = CallEndSignal::default();
        let mut fade = CallEndFade::new(signal.clone());
        signal.notify();
        let (mut writer, mut source) = RingBuffer::<i16>::spsc(64);
        let (mut destination, _reader) = RingBuffer::<i16>::spsc(64);
        writer.write(&[100; 4]);
        writer.advance_timeline(6);
        writer.write(&[100; 4]);
        assert_eq!(fade.transfer(&mut destination, &mut source), 14);
        assert_eq!(destination.stat().written, 14);
    }
}
