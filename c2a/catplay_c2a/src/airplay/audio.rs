use super::{Error, Packet, StreamId};

/// UxPlay L16 export: 44.1 kHz, two channels, signed network-order PCM.
/// No sample-rate conversion or audio/video synchronization.
pub const AUDIO_RATE: u32 = 44_100;
pub const AUDIO_CHANNELS: usize = 2;
const MAX_FRAMES: usize = 2048;

/// One authenticated receiver generation, strict sample/packet continuity.
/// Writes decoded samples into caller-owned storage (no allocation).
pub struct AudioIngress {
    stream: StreamId,
    next: Option<(u16, u32)>,
    failed: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioBlock {
    pub timestamp: u32,
    pub frames: usize,
}

impl AudioIngress {
    pub fn new(stream: StreamId, negotiated_rate: u32, negotiated_channels: usize) -> Result<Self, Error> {
        if negotiated_rate != AUDIO_RATE || negotiated_channels != AUDIO_CHANNELS {
            return Err(Error::Unsupported);
        }
        Ok(Self {
            stream,
            next: None,
            failed: false,
        })
    }

    pub fn invalidate(&mut self) {
        self.failed = true;
    }

    pub fn push(&mut self, datagram: &[u8], output: &mut [i16]) -> Result<AudioBlock, Error> {
        if self.failed {
            return Err(Error::Epoch);
        }
        let result = self.process(datagram, output);
        if result
            .as_ref()
            .is_err_and(|e| !matches!(e, Error::ForeignStream | Error::PayloadType))
        {
            self.invalidate();
        }
        result
    }

    fn process(&mut self, datagram: &[u8], output: &mut [i16]) -> Result<AudioBlock, Error> {
        let p = Packet::parse(datagram, self.stream)?;
        if !p.payload.len().is_multiple_of(4) {
            return Err(Error::Nal);
        }
        let frames = p.payload.len() / 4;
        if frames == 0 || frames > MAX_FRAMES || output.len() < frames * 2 {
            return Err(Error::Budget);
        }
        if let Some((seq, ts)) = self.next {
            if p.sequence != seq {
                return Err(Error::Sequence);
            }
            if p.timestamp != ts {
                return Err(Error::Timestamp);
            }
        }
        for (dst, src) in output.iter_mut().zip(p.payload.chunks_exact(2)) {
            *dst = i16::from_be_bytes([src[0], src[1]]);
        }
        self.next = Some((p.sequence.wrapping_add(1), p.timestamp.wrapping_add(frames as u32)));
        Ok(AudioBlock {
            timestamp: p.timestamp,
            frames,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::super::rtp::tests::packet;
    use super::*;
    #[test]
    fn signed_samples_and_wrap() {
        let mut a = AudioIngress::new(StreamId::new(42, 96).unwrap(), 44100, 2).unwrap();
        let mut out = [0; 4];
        let b = a
            .push(
                &packet(65535, u32::MAX - 1, true, &[0x7f, 0xff, 0x80, 0, 0, 0, 0xff, 0xff]),
                &mut out,
            )
            .unwrap();
        assert_eq!(b.frames, 2);
        assert_eq!(out, [32767, -32768, 0, -1]);
        assert_eq!(
            a.push(&packet(0, 0, true, &[0, 1, 0, 2]), &mut out)
                .unwrap()
                .frames,
            1
        );
    }
    #[test]
    fn failed_block_does_not_write_or_resume() {
        let mut a = AudioIngress::new(StreamId::new(42, 96).unwrap(), 44100, 2).unwrap();
        let mut out = [7; 4];
        assert_eq!(a.push(&packet(1, 0, true, &[0, 1, 0]), &mut out), Err(Error::Nal));
        assert_eq!(out, [7; 4]);
        assert_eq!(a.push(&packet(2, 0, true, &[0, 1, 0, 2]), &mut out), Err(Error::Epoch));
    }
    #[test]
    fn unsupported_negotiated_rate() {
        assert!(matches!(
            AudioIngress::new(StreamId::new(42, 96).unwrap(), 48000, 2),
            Err(Error::Unsupported)
        ));
    }
}
