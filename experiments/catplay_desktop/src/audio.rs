//! Bounded, allocation-free streaming audio conversion for the desktop frontend.
//!
//! Pure DSP: no CPAL, no desktop feature, no I/O. Safe to reuse from receiver
//! adapters that need the same resampling/channel-conversion seam. All internal
//! buffers are preallocated at construction; `convert_from_scratch` never
//! allocates, blocks, or touches the network.
use std::f64::consts::PI;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioSpec {
    pub rate: u32,
    pub channels: u16,
}

impl AudioSpec {
    pub const fn new(rate: u32, channels: u16) -> Self {
        Self { rate, channels }
    }
    pub const fn is_valid(self) -> bool {
        self.rate > 0 && (self.channels == 1 || self.channels == 2)
    }
    pub const fn frames_to_samples(self, frames: usize) -> usize {
        frames.saturating_mul(self.channels as usize)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConvertError {
    InvalidSpec,
}

impl std::fmt::Display for ConvertError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidSpec => f.write_str("invalid audio spec"),
        }
    }
}

impl std::error::Error for ConvertError {}

/// Preallocated streaming PCM converter. Handles mono<->stereo and arbitrary
/// sample-rate conversion with a windowed-sinc FIR (anti-aliased downsampling).
/// Construction allocates; steady-state conversion does not.
pub struct AudioConverter {
    src: AudioSpec,
    dst: AudioSpec,
    /// Fractional source-frame position relative to `history` start.
    phase: f64,
    step: f64,
    /// Per-channel history in interleaved frames as f32.
    history: Vec<f32>,
    history_frames: usize,
    /// Precomputed polyphase filter: phases x taps.
    filter: Vec<f32>,
    taps: usize,
    phases: usize,
    /// Input scratch: carry_frames at front, then new input.
    input_scratch: Vec<i16>,
    carry_frames: usize,
}

const DEFAULT_TAPS: usize = 16;
const DEFAULT_PHASES: usize = 512;
const MAX_TAPS: usize = 64;
const MAX_PHASES: usize = 2048;
const MAX_RATE: u32 = 192_000;
const MAX_RATE_RATIO: u32 = 16;

impl AudioConverter {
    pub fn new(src: AudioSpec, dst: AudioSpec) -> Result<Self, ConvertError> {
        Self::with_quality(src, dst, DEFAULT_TAPS, DEFAULT_PHASES)
    }

    pub fn conversion_supported(src: AudioSpec, dst: AudioSpec) -> bool {
        if !src.is_valid() || !dst.is_valid() {
            return false;
        }
        if src.rate > MAX_RATE || dst.rate > MAX_RATE {
            return false;
        }
        let ratio_up = dst.rate / src.rate.max(1);
        let ratio_down = src.rate / dst.rate.max(1);
        ratio_up <= MAX_RATE_RATIO && ratio_down <= MAX_RATE_RATIO
    }

    pub fn with_quality(src: AudioSpec, dst: AudioSpec, taps: usize, phases: usize) -> Result<Self, ConvertError> {
        if !src.is_valid() || !dst.is_valid() || taps == 0 || phases == 0 {
            return Err(ConvertError::InvalidSpec);
        }
        if taps > MAX_TAPS || phases > MAX_PHASES || src.rate > MAX_RATE || dst.rate > MAX_RATE {
            return Err(ConvertError::InvalidSpec);
        }
        let ratio_up = dst.rate / src.rate.max(1);
        let ratio_down = src.rate / dst.rate.max(1);
        if ratio_up > MAX_RATE_RATIO || ratio_down > MAX_RATE_RATIO {
            return Err(ConvertError::InvalidSpec);
        }
        let step = src.rate as f64 / dst.rate as f64;
        let filter = if src.rate == dst.rate {
            Vec::new()
        } else {
            build_filter(taps, phases, step)
        };
        let history_frames = if src.rate == dst.rate { 0 } else { taps * 2 };
        let history = vec![0.0f32; history_frames * src.channels as usize];
        let max_dst_frames = 4096usize;
        let max_src_frames = ((max_dst_frames as f64 * step).ceil() as usize).saturating_add(taps * 2 + 2);
        let input_scratch = vec![0i16; max_src_frames * src.channels as usize];
        Ok(Self {
            src,
            dst,
            phase: taps as f64,
            step,
            history,
            history_frames,
            filter,
            taps,
            phases,
            input_scratch,
            carry_frames: 0,
        })
    }

    pub fn src(&self) -> AudioSpec {
        self.src
    }
    pub fn dst(&self) -> AudioSpec {
        self.dst
    }
    pub fn is_passthrough(&self) -> bool {
        self.src == self.dst
    }

    /// Resets streaming state, including carried input. Keeps preallocated buffers.
    pub fn reset(&mut self) {
        for s in &mut self.history {
            *s = 0.0;
        }
        self.phase = self.taps as f64;
        self.carry_frames = 0;
    }

    /// Maximum source frames that may be read to produce `dst_frames` output frames.
    /// Upper bound ignoring carry; prefer `needed_new_frames_for` in callbacks.
    pub fn max_src_frames_for(&self, dst_frames: usize) -> usize {
        if self.src.rate == self.dst.rate {
            return dst_frames;
        }
        ((dst_frames as f64 * self.step).ceil() as usize).saturating_add(self.taps + 2)
    }

    /// New source frames needed, beyond already-buffered carry, to produce up to
    /// `dst_frames`. Accounts for resampler phase/history/carry so callbacks do not
    /// over-read and accumulate latency.
    pub fn needed_new_frames_for(&self, dst_frames: usize) -> usize {
        if dst_frames == 0 {
            return 0;
        }
        if self.src.rate == self.dst.rate {
            return dst_frames.saturating_sub(self.carry_frames);
        }
        // Need total_frames (history+carry+new) such that last output frame's
        // center = floor(phase + (dst_frames-1)*step) <= total_frames.
        let last_center = (self.phase + (dst_frames.saturating_sub(1)) as f64 * self.step).floor();
        let needed_total = if last_center.is_sign_negative() {
            0usize
        } else {
            (last_center as usize).saturating_add(1)
        };
        let have = self.history_frames.saturating_add(self.carry_frames);
        needed_total.saturating_sub(have)
    }

    /// Source frames currently buffered as carry (accepted but not yet consumed).
    pub fn carry_frames(&self) -> usize {
        self.carry_frames
    }

    /// Maximum source frames that fit in the preallocated input scratch, excluding carry.
    pub fn input_scratch_capacity_frames(&self) -> usize {
        let ch = self.src.channels as usize;
        if ch == 0 {
            0
        } else {
            (self.input_scratch.len() / ch).saturating_sub(self.carry_frames)
        }
    }

    /// Ensures input scratch can hold `carry_frames + frames` source frames.
    /// Non-growing: caps at preallocated capacity to avoid RT allocations.
    pub fn ensure_input_scratch(&mut self, frames: usize) {
        let _ = frames;
        // Intentionally non-growing. Preallocation is bounded at construction.
    }

    /// Returns a mutable slice for `frames` new source frames after carry.
    /// Caps at preallocated capacity to avoid callback allocations.
    pub fn input_scratch_mut(&mut self, frames: usize) -> &mut [i16] {
        let cap = self.input_scratch_capacity_frames();
        let frames = frames.min(cap);
        let ch = self.src.channels as usize;
        let start = self.carry_frames * ch;
        let end = start + frames * ch;
        &mut self.input_scratch[start..end]
    }

    /// Convert `src_frames` of new input (appended after carry) into `dst`.
    ///
    /// Returns `(accepted_new, dst_frames_produced)`. `accepted_new` frames are
    /// accepted into converter state and MUST NOT be re-fed by the caller.
    /// Accepted-but-unconsumed frames are retained internally as bounded carry
    /// and will be consumed by subsequent calls. No allocations.
    pub fn convert_from_scratch(&mut self, src_frames: usize, dst: &mut [i16]) -> (usize, usize) {
        let dst_ch = self.dst.channels as usize;
        let src_ch = self.src.channels as usize;
        if dst_ch == 0 || src_ch == 0 || dst.len() % dst_ch != 0 {
            return (0, 0);
        }
        let max_new = (self.input_scratch.len() / src_ch).saturating_sub(self.carry_frames);
        let accepted_new = src_frames.min(max_new);
        let total_src_frames = self.carry_frames + accepted_new;
        let dst_frames = dst.len() / dst_ch;
        if self.src.rate == self.dst.rate {
            let (consumed_total, produced) = self.convert_same_rate(total_src_frames, dst, dst_frames);
            self.carry_frames = total_src_frames.saturating_sub(consumed_total);
            if self.carry_frames > 0 {
                let start = consumed_total * src_ch;
                let len = self.carry_frames * src_ch;
                self.input_scratch.copy_within(start..start + len, 0);
            }
            return (accepted_new, produced);
        }
        let (consumed_total, produced) = self.resample(total_src_frames, dst, dst_frames);
        let unconsumed = total_src_frames.saturating_sub(consumed_total);
        if unconsumed > 0 {
            let start = consumed_total * src_ch;
            let len = unconsumed * src_ch;
            self.input_scratch.copy_within(start..start + len, 0);
        }
        self.carry_frames = unconsumed;
        (accepted_new, produced)
    }

    /// Convenience: convert from `src` into `dst`. Non-allocating; accepts only
    /// frames that fit in preallocated scratch (caller must not re-feed accepted frames).
    pub fn convert(&mut self, src: &[i16], dst: &mut [i16]) -> (usize, usize) {
        let src_ch = self.src.channels as usize;
        if src_ch == 0 || src.len() % src_ch != 0 {
            return (0, 0);
        }
        let src_frames = src.len() / src_ch;
        let cap = self.input_scratch_capacity_frames();
        let src_frames = src_frames.min(cap);
        let start = self.carry_frames * src_ch;
        let n = src_frames * src_ch;
        self.input_scratch[start..start + n].copy_from_slice(&src[..n]);
        self.convert_from_scratch(src_frames, dst)
    }

    fn convert_same_rate(&mut self, total_src_frames: usize, dst: &mut [i16], dst_frames: usize) -> (usize, usize) {
        let n = total_src_frames.min(dst_frames);
        let src_ch = self.src.channels as usize;
        let dst_ch = self.dst.channels as usize;
        let in_n = n * src_ch;
        let out_n = n * dst_ch;
        if src_ch == dst_ch {
            dst[..out_n].copy_from_slice(&self.input_scratch[..in_n]);
        } else {
            convert_channels(&self.input_scratch[..in_n], src_ch, &mut dst[..out_n], dst_ch, n);
        }
        (n, n)
    }

    fn resample(&mut self, total_src_frames: usize, dst: &mut [i16], dst_frames: usize) -> (usize, usize) {
        let src_ch = self.src.channels as usize;
        let dst_ch = self.dst.channels as usize;
        let taps = self.taps;
        let phases = self.phases;
        let step = self.step;
        let half_taps = taps as i64;
        let total_frames = self.history_frames + total_src_frames;

        let mut produced = 0usize;
        let mut phase = self.phase;
        while produced < dst_frames {
            let center = phase.floor() as i64;
            let frac = phase - center as f64;
            let phase_idx = ((frac * phases as f64).round() as usize).min(phases - 1);
            let base = center - half_taps as i64;
            let end = base + taps as i64;
            if end > total_frames as i64 {
                break;
            }
            let filter_base = phase_idx * taps;
            if dst_ch == 1 && src_ch == 2 {
                let mut acc = 0.0f32;
                for t in 0..taps {
                    let idx = (base + t as i64) as usize;
                    let l = self.sample_at(idx, 0, 2, total_src_frames);
                    let r = self.sample_at(idx, 1, 2, total_src_frames);
                    acc += 0.5 * (l + r) * self.filter[filter_base + t];
                }
                dst[produced] = f32_to_i16(acc);
            } else {
                for dc in 0..dst_ch {
                    let sc = if src_ch == dst_ch {
                        dc
                    } else if src_ch == 1 {
                        0
                    } else {
                        dc.min(src_ch - 1)
                    };
                    let mut acc = 0.0f32;
                    for t in 0..taps {
                        let idx = (base + t as i64) as usize;
                        let sample = self.sample_at(idx, sc, src_ch, total_src_frames);
                        acc += sample * self.filter[filter_base + t];
                    }
                    dst[produced * dst_ch + dc] = f32_to_i16(acc);
                }
            }
            produced += 1;
            phase += step;
        }

        let consumed_input = consumed_frames(phase, taps, total_src_frames, self.history_frames);
        let absolute_consumed = consumed_input + self.history_frames;
        let history_start = absolute_consumed.saturating_sub(self.history_frames);
        self.advance_history(absolute_consumed, total_src_frames, src_ch);
        self.phase = phase - history_start as f64;
        (consumed_input, produced)
    }

    #[inline]
    fn sample_at(&self, idx: usize, channel: usize, src_ch: usize, total_src_frames: usize) -> f32 {
        if idx < self.history_frames {
            self.history[idx * src_ch + channel]
        } else {
            let si = idx - self.history_frames;
            if si < total_src_frames {
                self.input_scratch[si * src_ch + channel] as f32 / 32768.0
            } else {
                0.0
            }
        }
    }

    fn advance_history(&mut self, absolute_consumed: usize, total_src_frames: usize, src_ch: usize) {
        if self.history_frames == 0 {
            return;
        }
        let keep = self.history_frames;
        let total = self.history_frames + total_src_frames;
        // New history is the `keep` frames immediately before absolute_consumed.
        let start = absolute_consumed.saturating_sub(keep);
        for i in 0..keep {
            let idx = start + i;
            for c in 0..src_ch {
                let val = if idx < self.history_frames {
                    self.history[idx * src_ch + c]
                } else if idx < total {
                    let si = idx - self.history_frames;
                    if si < total_src_frames {
                        self.input_scratch[si * src_ch + c] as f32 / 32768.0
                    } else {
                        0.0
                    }
                } else {
                    0.0
                };
                self.history[i * src_ch + c] = val;
            }
        }
    }
}

fn consumed_frames(phase: f64, taps: usize, total_src_frames: usize, history_frames: usize) -> usize {
    let safe = (phase.floor() as i64 - taps as i64).max(0) as usize;
    let consumed = safe.saturating_sub(history_frames);
    consumed.min(total_src_frames)
}

#[inline]
fn f32_to_i16(v: f32) -> i16 {
    let v = if v.is_finite() { v } else { 0.0 };
    let v = v.clamp(-1.0, 1.0);
    (v * 32767.0) as i16
}

fn convert_channels(src: &[i16], src_ch: usize, dst: &mut [i16], dst_ch: usize, frames: usize) {
    for i in 0..frames {
        let si = i * src_ch;
        let di = i * dst_ch;
        if src_ch == 1 && dst_ch == 2 {
            let s = src[si];
            dst[di] = s;
            dst[di + 1] = s;
        } else if src_ch == 2 && dst_ch == 1 {
            let l = src[si] as i32;
            let r = src[si + 1] as i32;
            dst[di] = ((l + r) / 2) as i16;
        } else if src_ch == dst_ch {
            for c in 0..src_ch {
                dst[di + c] = src[si + c];
            }
        } else {
            for c in 0..dst_ch {
                let sc = c.min(src_ch - 1);
                dst[di + c] = src[si + sc];
            }
        }
    }
}

/// Build polyphase windowed-sinc filter table.
/// `step = src_rate / dst_rate`. For downsampling (step > 1), cutoff is
/// dst_rate/(2*src_rate) to anti-alias; for upsampling, cutoff is 0.5.
fn build_filter(taps: usize, phases: usize, step: f64) -> Vec<f32> {
    let mut table = vec![0.0f32; phases * taps];
    let cutoff = 0.5 / step.max(1.0);
    let half = taps as i64 / 2;
    for p in 0..phases {
        let frac = p as f64 / phases as f64;
        let mut sum = 0.0f64;
        for t in 0..taps {
            let n = t as i64 - half;
            let x = n as f64 - frac;
            let sinc = if x.abs() < 1e-12 {
                2.0 * cutoff
            } else {
                (2.0 * PI * cutoff * x).sin() / (PI * x)
            };
            let w = blackman_window(t, taps);
            let v = sinc * w;
            table[p * taps + t] = v as f32;
            sum += v;
        }
        if sum.abs() > 1e-12 {
            let inv = (1.0 / sum) as f32;
            for t in 0..taps {
                table[p * taps + t] *= inv;
            }
        }
    }
    table
}

fn blackman_window(i: usize, n: usize) -> f64 {
    if n <= 1 {
        return 1.0;
    }
    let x = 2.0 * PI * i as f64 / (n - 1) as f64;
    0.42 - 0.5 * x.cos() + 0.08 * (2.0 * x).cos()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_sine(rate: u32, freq: f64, frames: usize, channels: u16) -> Vec<i16> {
        let mut out = Vec::with_capacity(frames * channels as usize);
        for i in 0..frames {
            let t = i as f64 / rate as f64;
            let s = (2.0 * PI * freq * t).sin();
            let v = (s * 12000.0) as i16;
            for _ in 0..channels {
                out.push(v);
            }
        }
        out
    }

    fn convert_all(src: AudioSpec, dst: AudioSpec, input: &[i16], chunk_frames: usize) -> Vec<i16> {
        let mut conv = AudioConverter::new(src, dst).unwrap();
        let src_ch = src.channels as usize;
        let dst_ch = dst.channels as usize;
        let total_src_frames = input.len() / src_ch;
        let est_dst = ((total_src_frames as f64 * dst.rate as f64 / src.rate as f64).ceil() as usize) + 64;
        let mut out = Vec::new();
        let mut pos = 0usize;
        while pos < total_src_frames {
            let take = (total_src_frames - pos).min(chunk_frames.max(1));
            let in_slice = &input[pos * src_ch..(pos + take) * src_ch];
            let max_out_frames = ((take as f64 * dst.rate as f64 / src.rate as f64).ceil() as usize) + 64;
            let mut dst_buf = vec![0i16; max_out_frames * dst_ch];
            let (accepted, produced) = conv.convert(in_slice, &mut dst_buf);
            out.extend_from_slice(&dst_buf[..produced * dst_ch]);
            assert!(accepted <= take);
            pos += accepted;
            if accepted == 0 && produced == 0 {
                // Scratch full or no progress; drain by producing without new input.
                let mut drain = vec![0i16; max_out_frames * dst_ch];
                let (_, p) = conv.convert(&[], &mut drain);
                out.extend_from_slice(&drain[..p * dst_ch]);
                if p == 0 {
                    break;
                }
            }
        }
        // Flush with silence to drain filter tail.
        for _ in 0..8 {
            let flush_in = vec![0i16; 256 * src_ch];
            let mut flush_out = vec![0i16; 512 * dst_ch];
            let (c, p) = conv.convert(&flush_in, &mut flush_out);
            out.extend_from_slice(&flush_out[..p * dst_ch]);
            if c == 0 && p == 0 {
                break;
            }
        }
        out.truncate(est_dst * dst_ch);
        out
    }

    #[test]
    fn passthrough_same_spec() {
        let spec = AudioSpec::new(48000, 2);
        let mut c = AudioConverter::new(spec, spec).unwrap();
        let input = [1i16, -1, 2, -2, 3, -3, 4, -4];
        let mut out = [0i16; 8];
        let (consumed, produced) = c.convert(&input, &mut out);
        assert_eq!((consumed, produced), (4, 4));
        assert_eq!(out, input);
    }

    #[test]
    fn mono_stereo_same_rate() {
        let src = AudioSpec::new(48000, 1);
        let dst = AudioSpec::new(48000, 2);
        let mut c = AudioConverter::new(src, dst).unwrap();
        let input = [100i16, -200, 300];
        let mut out = [0i16; 6];
        let (consumed, produced) = c.convert(&input, &mut out);
        assert_eq!((consumed, produced), (3, 3));
        assert_eq!(out, [100, 100, -200, -200, 300, 300]);

        let mut c2 = AudioConverter::new(dst, src).unwrap();
        let input2 = [100i16, 200, -100, -300];
        let mut out2 = [0i16; 2];
        let (consumed, produced) = c2.convert(&input2, &mut out2);
        assert_eq!((consumed, produced), (2, 2));
        assert_eq!(out2, [150, -200]);
    }

    #[test]
    fn common_carplay_rates_produce_reasonable_length() {
        let rates = [8000u32, 16000, 24000, 44100, 48000];
        for &sr in &rates {
            for &dr in &rates {
                for &ch in &[1u16, 2u16] {
                    let src = AudioSpec::new(sr, ch);
                    let dst = AudioSpec::new(dr, ch);
                    let input = make_sine(sr, 440.0, sr as usize / 10, ch); // 100ms
                    let out = convert_all(src, dst, &input, 256);
                    let out_frames = out.len() / ch as usize;
                    let expected = ((input.len() / ch as usize) as f64 * dr as f64 / sr as f64) as usize;
                    // Allow tolerance for filter tail/flush.
                    let min = expected.saturating_sub(256);
                    let max = expected + 512;
                    assert!(
                        out_frames >= min && out_frames <= max,
                        "sr={sr} dr={dr} ch={ch} out={out_frames} expected={expected}"
                    );
                    // No clipped-beyond-i16 values (i16 already is) and no NaN-like junk;
                    // check signal is not all silence for audible tone.
                    let energy: i64 = out.iter().map(|s| (*s as i64).abs()).sum();
                    assert!(energy > 0, "silent output sr={sr} dr={dr} ch={ch}");
                }
            }
        }
    }

    #[test]
    fn fragmented_callback_equivalence() {
        let src = AudioSpec::new(48000, 2);
        let dst = AudioSpec::new(44100, 2);
        let input = make_sine(48000, 1000.0, 4800, 2); // 100ms
        let whole = convert_all(src, dst, &input, input.len() / 2);
        for &chunk in &[1usize, 2, 3, 7, 64, 128, 256, 1024] {
            let fragmented = convert_all(src, dst, &input, chunk);
            let n = whole.len().min(fragmented.len());
            // Allow tiny differences at chunk boundaries due to carry/state? No -
            // same input sequence in same order should be deterministic.
            let mut diff_count = 0usize;
            let mut max_diff = 0i32;
            for i in 0..n {
                let d = (whole[i] as i32 - fragmented[i] as i32).abs();
                if d != 0 {
                    diff_count += 1;
                    max_diff = max_diff.max(d);
                }
            }
            // Allow tiny f32 rounding differences from different history/carry boundaries.
            assert!(
                max_diff <= 4,
                "chunk={chunk} diff_count={diff_count} max_diff={max_diff} n={n} whole={} frag={}",
                whole.len(),
                fragmented.len()
            );
            assert_eq!(whole.len(), fragmented.len(), "chunk={chunk} length mismatch");
        }
    }

    #[test]
    fn no_stale_samples_after_reset() {
        let src = AudioSpec::new(48000, 1);
        let dst = AudioSpec::new(16000, 1);
        let mut conv = AudioConverter::new(src, dst).unwrap();
        let loud = vec![30000i16; 4800];
        let mut out = vec![0i16; 2000];
        conv.convert(&loud, &mut out);
        conv.reset();
        let silence = vec![0i16; 4800];
        let mut out2 = vec![0i16; 2000];
        let (_, produced) = conv.convert(&silence, &mut out2);
        // After reset and feeding silence, output should be silence (after filter settling).
        let tail = &out2[produced.saturating_sub(200)..produced];
        let max_tail = tail.iter().map(|s| s.unsigned_abs()).max().unwrap_or(0);
        assert!(max_tail < 100, "stale/nonzero after reset: max_tail={max_tail}");
    }

    #[test]
    fn long_run_drift_and_clipping() {
        let src = AudioSpec::new(44100, 2);
        let dst = AudioSpec::new(48000, 2);
        let mut conv = AudioConverter::new(src, dst).unwrap();
        let chunk_src = 441usize; // 10ms
        let chunk_dst = ((chunk_src as f64 * 48000.0 / 44100.0).ceil() as usize) + 8;
        let mut total_in = 0usize;
        let mut total_out = 0usize;
        for iter in 0..10_000u32 {
            let mut input = Vec::with_capacity(chunk_src * 2);
            for i in 0..chunk_src {
                let t = (total_in + i) as f64 / 44100.0;
                let s = (2.0 * PI * 440.0 * t).sin();
                let v = (s * 30000.0) as i16;
                input.push(v);
                input.push(v);
            }
            let mut out = vec![0i16; chunk_dst * 2];
            let (consumed, produced) = conv.convert(&input, &mut out);
            total_in += consumed;
            total_out += produced;
            if iter % 1000 == 0 || consumed == 0 {
                eprintln!(
                    "iter={iter} c={consumed} p={produced} in={total_in} out={total_out} cap={}",
                    conv.input_scratch_capacity_frames()
                );
            }
            if consumed == 0 {
                let mut retry_out = vec![0i16; chunk_dst * 2];
                let (c2, p2) = conv.convert(&[], &mut retry_out);
                total_out += p2;
                eprintln!("retry c2={c2} p2={p2}");
                if c2 == 0 && p2 == 0 {
                    break;
                }
            }
        }
        let total_fed = 10_000usize * chunk_src;
        let expected_out = (total_fed as f64 * 48000.0 / 44100.0) as i64;
        let drift = (total_out as i64 - expected_out).abs();
        assert!(
            drift < 4096,
            "drift too large: fed={total_fed} in={total_in} out={total_out} expected={expected_out} drift={drift}"
        );
        assert!(total_in > 44100 * 90, "ran too little: total_in={total_in}");
    }

    #[test]
    fn downsampling_anti_aliases_high_freq() {
        // 12kHz tone at 48k should be heavily attenuated when downsampled to 16k (Nyquist 8k).
        let src = AudioSpec::new(48000, 1);
        let dst = AudioSpec::new(16000, 1);
        let input = make_sine(48000, 12000.0, 48000, 1); // 1s
        let out = convert_all(src, dst, &input, 256);
        // Skip startup transient.
        let tail = &out[out.len() / 4..];
        let rms = (tail.iter().map(|s| (*s as f64) * (*s as f64)).sum::<f64>() / tail.len() as f64).sqrt();
        assert!(rms < 1500.0, "high freq not attenuated enough: rms={rms}");

        // 2kHz tone should pass through reasonably.
        let input2 = make_sine(48000, 2000.0, 48000, 1);
        let out2 = convert_all(src, dst, &input2, 256);
        let tail2 = &out2[out2.len() / 4..];
        let rms2 = (tail2.iter().map(|s| (*s as f64) * (*s as f64)).sum::<f64>() / tail2.len() as f64).sqrt();
        assert!(rms2 > 3000.0, "low freq too attenuated: rms={rms2}");
    }

    #[test]
    fn output_capacity_zero_and_one() {
        let src = AudioSpec::new(48000, 2);
        let dst = AudioSpec::new(44100, 2);
        let mut conv = AudioConverter::new(src, dst).unwrap();
        let input = make_sine(48000, 440.0, 128, 2);
        let mut out0 = [0i16; 0];
        let (a0, p0) = conv.convert(&input, &mut out0);
        assert_eq!(p0, 0);
        // accepted frames may be carried; no panic, no output.
        let mut out1 = [0i16; 2]; // 1 frame
        let mut total_p = 0usize;
        let mut total_a = a0;
        let mut src_pos = a0;
        for _ in 0..4096 {
            let (a, p) = if src_pos < 128 {
                let in_slice = &input[src_pos * 2..(src_pos + 1).min(128) * 2];
                let r = conv.convert(in_slice, &mut out1);
                src_pos += in_slice.len() / 2;
                r
            } else {
                conv.convert(&[], &mut out1)
            };
            total_a += a;
            total_p += p;
            if src_pos >= 128 && p == 0 {
                break;
            }
        }
        assert!(total_p > 0);
        let _ = total_a;
    }

    #[test]
    fn extreme_ratios_bounded() {
        // Large ratio should be rejected to prevent huge allocations.
        let bad = AudioConverter::new(AudioSpec::new(8000, 1), AudioSpec::new(192000, 1));
        assert!(bad.is_err());
        let bad2 = AudioConverter::new(AudioSpec::new(48000, 1), AudioSpec::new(1000, 1));
        assert!(bad2.is_err());
        // Within bound should work.
        let ok = AudioConverter::new(AudioSpec::new(12000, 1), AudioSpec::new(48000, 1));
        assert!(ok.is_ok());
    }

    #[test]
    fn impulse_timing_stable() {
        let src = AudioSpec::new(48000, 1);
        let dst = AudioSpec::new(48000, 1);
        let mut conv = AudioConverter::new(src, dst).unwrap();
        let mut input = vec![0i16; 256];
        input[100] = 10000;
        let mut out = vec![0i16; 256];
        let (a, p) = conv.convert(&input, &mut out);
        assert_eq!(a, 256);
        assert_eq!(p, 256);
        let peak = out
            .iter()
            .enumerate()
            .max_by_key(|(_, s)| s.unsigned_abs())
            .unwrap()
            .0;
        assert_eq!(peak, 100, "impulse moved: peak={peak}");
    }

    #[test]
    fn no_stale_generation_tail_after_reset() {
        let src = AudioSpec::new(48000, 1);
        let dst = AudioSpec::new(44100, 1);
        let mut conv = AudioConverter::new(src, dst).unwrap();
        let loud = vec![20000i16; 480];
        let mut out = vec![0i16; 512];
        conv.convert(&loud, &mut out);
        // Reset simulates generation/stream change.
        conv.reset();
        let silence = vec![0i16; 4800];
        let mut all = Vec::new();
        let mut pos = 0;
        while pos < silence.len() {
            let take = (silence.len() - pos).min(128);
            let mut dst_buf = vec![0i16; 256];
            let (a, p) = conv.convert(&silence[pos..pos + take], &mut dst_buf);
            all.extend_from_slice(&dst_buf[..p]);
            pos += a.max(1);
            if a == 0 && p == 0 {
                break;
            }
        }
        let tail = &all[all.len().saturating_sub(256)..];
        let max_tail = tail.iter().map(|s| s.unsigned_abs()).max().unwrap_or(0);
        assert!(max_tail < 50, "stale tail after reset: {max_tail}");
    }

    fn callback_pump_counting(src: AudioSpec, dst: AudioSpec, dst_frames_per_cb: &[usize], callbacks: usize) -> (usize, usize, usize) {
        let mut conv = AudioConverter::new(src, dst).unwrap();
        let src_ch = src.channels as usize;
        let dst_ch = dst.channels as usize;
        let mut total_read = 0usize;
        let mut total_produced = 0usize;
        let mut max_carry = 0usize;
        let mut src_counter = 0usize;
        for i in 0..callbacks {
            let dst_frames = dst_frames_per_cb[i % dst_frames_per_cb.len()].max(1);
            let mut out = vec![0i16; dst_frames * dst_ch];
            let mut produced = 0usize;
            while produced < dst_frames {
                let remaining = dst_frames - produced;
                let out_off = produced * dst_ch;
                if conv.carry_frames() > 0 {
                    let (_, got) = conv.convert_from_scratch(0, &mut out[out_off..]);
                    if got > 0 {
                        produced += got;
                        continue;
                    }
                }
                let needed = conv.needed_new_frames_for(remaining);
                if needed == 0 {
                    let (_, got) = conv.convert_from_scratch(0, &mut out[out_off..]);
                    if got == 0 {
                        break;
                    }
                    produced += got;
                    continue;
                }
                let cap = conv.input_scratch_capacity_frames();
                let take = needed.min(cap).max(1);
                let in_buf = conv.input_scratch_mut(take);
                let actual = in_buf.len() / src_ch;
                for f in 0..actual {
                    // deterministic non-silent signal
                    let v = ((src_counter + f) % 1000) as i16 * 10;
                    for c in 0..src_ch {
                        in_buf[f * src_ch + c] = v;
                    }
                }
                src_counter += actual;
                total_read += actual;
                let (accepted, got) = conv.convert_from_scratch(actual, &mut out[out_off..]);
                assert_eq!(accepted, actual, "counting mock should accept all read frames");
                if got > 0 {
                    produced += got;
                    continue;
                }
                if conv.carry_frames() == 0 {
                    break;
                }
            }
            total_produced += produced;
            max_carry = max_carry.max(conv.carry_frames());
        }
        (total_read, total_produced, max_carry)
    }

    #[test]
    fn callback_pump_bounded_carry_48k_to_44100() {
        // Repro from reviews: 100 callbacks * 441 frames at 48k->44.1k should not
        // accumulate ~40ms carry or read ~49900 source frames.
        let src = AudioSpec::new(48000, 2);
        let dst = AudioSpec::new(44100, 2);
        let (read, produced, max_carry) = callback_pump_counting(src, dst, &[441], 100);
        let expected_read = (produced as f64 * 48000.0 / 44100.0).ceil() as usize;
        let excess = read.saturating_sub(expected_read);
        assert!(
            excess <= 512,
            "excess source read: read={read} produced={produced} expected~{expected_read} excess={excess} max_carry={max_carry}"
        );
        assert!(
            max_carry <= 512,
            "carry grew too large: max_carry={max_carry} read={read} produced={produced}"
        );
    }

    #[test]
    fn callback_pump_bounded_carry_44100_to_48k_varied_sizes() {
        let src = AudioSpec::new(44100, 2);
        let dst = AudioSpec::new(48000, 2);
        let (read, produced, max_carry) = callback_pump_counting(src, dst, &[480, 256, 512, 1, 960, 127], 500);
        let expected_read = (produced as f64 * 44100.0 / 48000.0).ceil() as usize;
        let excess = read.saturating_sub(expected_read);
        assert!(
            excess <= 1024,
            "excess source read: read={read} produced={produced} expected~{expected_read} excess={excess} max_carry={max_carry}"
        );
        assert!(max_carry <= 1024, "carry grew too large: max_carry={max_carry}");
        assert!(produced > 480 * 400, "too little produced: {produced}");
    }

    #[test]
    fn needed_new_frames_for_accounts_for_carry() {
        let mut conv = AudioConverter::new(AudioSpec::new(48000, 1), AudioSpec::new(44100, 1)).unwrap();
        let input = vec![1i16; 480];
        let mut tiny = [0i16; 1];
        let (accepted, produced) = conv.convert(&input, &mut tiny);
        assert_eq!(produced, 1);
        assert!(accepted > 0);
        if conv.carry_frames() > 0 {
            let needed = conv.needed_new_frames_for(441);
            let raw = conv.max_src_frames_for(441);
            assert!(
                needed <= raw,
                "needed should account for carry: needed={needed} raw={raw} carry={}",
                conv.carry_frames()
            );
        }
    }
}
