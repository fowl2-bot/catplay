//! Opt-in one-shot idle clips for the native dashboard.
//!
//! A clip is a local H.264 Annex-B file that is parsed and validated once with
//! the same [`ConfigGate`] as the mirror ingress, then replayed as it is. There
//! is no decoder or encoder involved. Playback policy (when to start and stop)
//! belongs to the screen owner, `OverlayManager`.
use super::unit::{START, check_nal};
use super::{AccessUnit, ConfigGate, Configuration};
use catplay_carplay::video::{AvccConfig, AvccConfigExtended, EncodedVideoFrame, NalChunk};
use catplay_fb::split_annexb_nals;
use std::{
    io::Read,
    path::Path,
    sync::Arc,
    time::{Duration, Instant},
};

pub const CLIP_WIDTH: u32 = 800;
pub const CLIP_HEIGHT: u32 = 480;
pub const CLIP_FPS: u32 = 24;
/// Ten seconds: an idle animation is short and never continuous.
pub const MAX_CLIP_FRAMES: usize = 240;
pub const MAX_CLIP_BYTES: u64 = 4 * 1024 * 1024;
const MAX_UNIT_BYTES: usize = 512 * 1024;
const MAX_UNIT_NALS: usize = 16;
const BASELINE_PROFILE: u8 = 66;
/// File names looked up in the configured directory, in preview order.
pub const CLIP_NAMES: [&str; 3] = ["Pickup.h264", "Play.h264", "Charge.h264"];

#[derive(Debug, Clone, PartialEq, Eq)]
struct Picture {
    data: Vec<u8>,
    chunks: Vec<NalChunk>,
    keyframe: bool,
}

/// A validated clip. The first picture is an IDR and every picture shares one
/// SPS/PPS configuration.
#[derive(Debug)]
pub struct IdleClip {
    sps_pps: Vec<u8>,
    pictures: Vec<Picture>,
}

impl IdleClip {
    pub fn parse(data: &[u8]) -> Result<Self, &'static str> {
        if data.len() as u64 > MAX_CLIP_BYTES {
            return Err("file too large");
        }
        let nals = split_annexb_nals(data).map_err(|_| "not an Annex-B stream")?;
        let mut gate = ConfigGate::default();
        let mut configuration: Option<Arc<Configuration>> = None;
        let mut pictures = Vec::new();
        // Non-picture NALs belong to the next picture. One slice ends a picture;
        // the gate rejects a second slice of the same picture as a new unit.
        let mut unit = AccessUnit {
            timestamp: 0,
            data: Vec::new(),
            nals: Vec::new(),
        };
        for nal in nals {
            let payload = nal.payload();
            check_nal(payload).map_err(|_| "malformed NAL unit")?;
            if unit.nals.len() >= MAX_UNIT_NALS || unit.data.len() + payload.len() + START.len() > MAX_UNIT_BYTES {
                return Err("access unit too large");
            }
            unit.data.extend_from_slice(&START);
            let start = unit.data.len();
            unit.data.extend_from_slice(payload);
            unit.nals.push(start..unit.data.len());
            if !matches!(nal.nal_type(), 1 | 5) {
                continue;
            }
            let complete = std::mem::replace(
                &mut unit,
                AccessUnit {
                    timestamp: 0,
                    data: Vec::new(),
                    nals: Vec::new(),
                },
            );
            let frame = gate
                .push(complete)
                .map_err(|_| "unsupported or broken H.264 stream")?
                .ok_or("stream does not start with SPS, PPS and an IDR picture")?;
            let config = frame.configuration();
            if config.profile() != BASELINE_PROFILE {
                return Err("not Baseline profile");
            }
            if (config.width(), config.height()) != (CLIP_WIDTH, CLIP_HEIGHT) {
                return Err("not 800x480");
            }
            match configuration.as_ref() {
                Some(first) if first.annex_b() != config.annex_b() => return Err("parameter sets change mid-clip"),
                Some(_) => {}
                None => configuration = Some(Arc::new(Configuration::clone(config))),
            }
            if pictures.len() >= MAX_CLIP_FRAMES {
                return Err("too many pictures");
            }
            let keyframe = frame.is_keyframe();
            let data = frame.into_annex_b();
            let chunks = chunks(&data)?;
            pictures.push(Picture { data, chunks, keyframe });
        }
        if !unit.nals.is_empty() {
            return Err("data after the last picture");
        }
        let configuration = configuration.ok_or("no picture")?;
        Ok(Self {
            sps_pps: configuration.annex_b().to_vec(),
            pictures,
        })
    }

    pub fn load(path: &Path) -> Result<Self, &'static str> {
        // Checked before opening: opening a FIFO would block.
        if !std::fs::metadata(path).is_ok_and(|m| m.is_file()) {
            return Err("not a readable file");
        }
        let mut data = Vec::new();
        std::fs::File::open(path)
            .and_then(|f| f.take(MAX_CLIP_BYTES + 1).read_to_end(&mut data))
            .map_err(|_| "read failed")?;
        Self::parse(&data)
    }

    /// Loads the known clips of `dir`. Unusable files are logged and skipped.
    pub fn load_dir(dir: &Path) -> Vec<Arc<Self>> {
        CLIP_NAMES
            .iter()
            .filter_map(|name| match Self::load(&dir.join(name)) {
                Ok(clip) => Some(Arc::new(clip)),
                Err(reason) => {
                    log::warn!("Idle clip {name} unusable: {reason}");
                    None
                }
            })
            .collect()
    }

    pub fn len(&self) -> usize {
        self.pictures.len()
    }

    /// Offset of picture `index` from the start of the clip.
    pub fn offset(index: usize) -> Duration {
        Duration::from_nanos(index as u64 * 1_000_000_000 / u64::from(CLIP_FPS))
    }

    /// Picture `index` ready for the screen transmitter.
    pub fn frame(&self, index: usize, pts: Instant, latency: Duration) -> Option<EncodedVideoFrame> {
        let picture = self.pictures.get(index)?;
        Some(EncodedVideoFrame {
            pts: pts.into(),
            width: CLIP_WIDTH,
            height: CLIP_HEIGHT,
            data: picture.data.as_slice().into(),
            config: Some(AvccConfigExtended {
                hevc: false,
                avcc: AvccConfig {
                    nal_size_len: 4,
                    sps_pps: self.sps_pps.clone(),
                },
                video_latency: latency,
                width: CLIP_WIDTH,
                height: CLIP_HEIGHT,
                respect_timestamps: true,
                view_rect: None,
            }),
            nal_offsets: Some(picture.chunks.clone()),
            is_keyframe: Some(picture.keyframe),
            chacha_tag_buf: Default::default(),
            header_buf: Default::default(),
        })
    }
}

/// NAL positions in a buffer that uses four-byte start codes only.
fn chunks(data: &[u8]) -> Result<Vec<NalChunk>, &'static str> {
    let nals = split_annexb_nals(data).map_err(|_| "not an Annex-B stream")?;
    let mut offset = 0;
    Ok(nals
        .iter()
        .map(|nal| {
            let chunk = NalChunk {
                prefix_start: offset,
                prefix_len: nal.start_code_len(),
                data_size: nal.payload().len(),
            };
            offset += nal.as_annexb().len();
            chunk
        })
        .collect())
}

/// Synthetic 800x480 streams built from the project clips' parameter sets and
/// slice headers. Payloads are filler: only headers are parsed.
#[cfg(test)]
pub(crate) mod test_clip {
    pub const SPS: &str = "6742c01fd980c83db011000003000100000300300f183268";
    pub const PPS: &str = "68c961cb20";
    pub const IDR: &str = "6588840af118740004ae5307c70006e5";
    pub const P: [&str; 3] = [
        "419a3815e263358cfffffffff2429974",
        "419a540578bd8effffffffffe2b08fe2",
        "419a760578ebd51d8f27ad7fc45f2fa9",
    ];

    pub fn nal(hex: &str, filler: usize) -> Vec<u8> {
        let mut nal: Vec<u8> = (0..hex.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap())
            .collect();
        nal.resize(nal.len() + filler, 0xaa);
        nal
    }

    /// Joins NALs with alternating four- and three-byte start codes.
    pub fn annex_b(nals: &[Vec<u8>]) -> Vec<u8> {
        let mut data = Vec::new();
        for (i, nal) in nals.iter().enumerate() {
            data.extend_from_slice(if i % 2 == 0 { &[0, 0, 0, 1] } else { &[0, 0, 1] });
            data.extend_from_slice(nal);
        }
        data
    }

    /// SPS, PPS, IDR and `pictures - 1` delta pictures of distinct sizes.
    pub fn nals(pictures: usize) -> Vec<Vec<u8>> {
        let mut nals = vec![nal(SPS, 0), nal(PPS, 0), nal(IDR, 600)];
        nals.extend((1..pictures).map(|i| nal(P[(i - 1) % 3], i)));
        nals
    }

    pub fn stream(pictures: usize) -> Vec<u8> {
        annex_b(&nals(pictures))
    }
}

#[cfg(test)]
mod tests {
    use super::test_clip::{IDR, P, PPS, SPS, annex_b, nal, nals, stream};
    use super::*;

    fn error(data: &[u8]) -> &'static str {
        IdleClip::parse(data).unwrap_err()
    }

    #[test]
    fn splits_pictures_and_normalizes_start_codes() {
        let mut source = nals(3);
        // SEI belongs to the following picture.
        source.insert(2, nal("0605", 20));
        let clip = IdleClip::parse(&annex_b(&source)).unwrap();
        assert_eq!(clip.len(), 3);
        assert_eq!(clip.sps_pps, [&START[..], &source[0], &START[..], &source[1]].concat());
        assert_eq!(clip.pictures[0].data, [&START[..], &source[2], &START[..], &source[3]].concat());
        assert_eq!(clip.pictures[1].data, [&START[..], &source[4]].concat());
        assert_eq!(clip.pictures.iter().map(|p| p.keyframe).collect::<Vec<_>>(), [true, false, false]);
        let first = &clip.pictures[0];
        assert_eq!(
            first.chunks,
            [
                NalChunk {
                    prefix_start: 0,
                    prefix_len: 4,
                    data_size: source[2].len()
                },
                NalChunk {
                    prefix_start: 4 + source[2].len(),
                    prefix_len: 4,
                    data_size: source[3].len()
                },
            ]
        );
    }

    #[test]
    fn paces_at_24_fps_and_resets_on_the_first_picture() {
        let clip = IdleClip::parse(&stream(3)).unwrap();
        assert_eq!(IdleClip::offset(24), Duration::from_secs(1));
        assert_eq!(IdleClip::offset(72), Duration::from_secs(3));
        assert_eq!(IdleClip::offset(1), Duration::from_nanos(41_666_666));
        let pts = Instant::now();
        let first = clip.frame(0, pts, Duration::ZERO).unwrap();
        assert!(first.is_known_keyframe());
        assert_eq!((first.width, first.height), (800, 480));
        let config = first.config.unwrap();
        assert!(config.respect_timestamps && !config.hevc);
        assert_eq!(config.avcc.sps_pps, clip.sps_pps);
        assert!(
            !clip
                .frame(1, pts, Duration::ZERO)
                .unwrap()
                .is_known_keyframe()
        );
        assert!(clip.frame(3, pts, Duration::ZERO).is_none());
    }

    #[test]
    fn rejects_unusable_streams() {
        let good = || nals(3);
        assert_eq!(error(b"not h264"), "not an Annex-B stream");
        assert_eq!(error(&vec![0; MAX_CLIP_BYTES as usize + 1]), "file too large");
        assert_eq!(
            error(&annex_b(&[nal(P[0], 0)])),
            "stream does not start with SPS, PPS and an IDR picture"
        );
        // No parameter sets before the IDR.
        assert!(IdleClip::parse(&annex_b(&[nal(IDR, 8)])).is_err());
        let mut trailing = good();
        trailing.push(nal("0605", 4));
        assert_eq!(error(&annex_b(&trailing)), "data after the last picture");
        let mut main_profile = good();
        main_profile[0][1] = 77;
        assert_eq!(error(&annex_b(&main_profile)), "not Baseline profile");
        let mut changed = good();
        // A later, different SPS/PPS followed by its IDR.
        let mut sps = nal(SPS, 0);
        sps[3] = 30;
        changed.extend([sps, nal(PPS, 0), nal(IDR, 8)]);
        assert_eq!(error(&annex_b(&changed)), "parameter sets change mid-clip");
        assert_eq!(error(&stream(MAX_CLIP_FRAMES + 1)), "too many pictures");
        assert_eq!(IdleClip::parse(&stream(MAX_CLIP_FRAMES)).unwrap().len(), MAX_CLIP_FRAMES);
        // 320x240 capture used by the AirPlay experiments.
        assert!(IdleClip::parse(include_bytes!("../../../../experiments/airplay/sample.h264")).is_err());
    }

    #[test]
    fn loads_only_usable_regular_files() {
        let dir = std::env::temp_dir().join(format!("catplay-idle-clips-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("Charge.h264")).unwrap();
        std::fs::write(dir.join("Pickup.h264"), stream(2)).unwrap();
        std::fs::write(dir.join("Play.h264"), b"broken").unwrap();
        std::fs::write(dir.join("Other.h264"), stream(2)).unwrap();
        assert_eq!(IdleClip::load_dir(&dir).len(), 1);
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(IdleClip::load_dir(&dir).is_empty());
    }

    /// Run with `CATPLAY_IDLE_CLIPS_DIR=<dir> cargo test ... -- --ignored`.
    #[test]
    #[ignore = "needs the project clips"]
    fn project_clips_parse_without_rewriting_pictures() {
        let dir = std::path::PathBuf::from(std::env::var_os("CATPLAY_IDLE_CLIPS_DIR").expect("clip directory"));
        for name in CLIP_NAMES {
            let source = std::fs::read(dir.join(name)).unwrap();
            let clip = IdleClip::parse(&source).unwrap_or_else(|e| panic!("{name}: {e}"));
            assert_eq!(clip.pictures.iter().filter(|p| p.keyframe).count(), 1, "{name}");
            let sent: Vec<&[u8]> = clip
                .pictures
                .iter()
                .flat_map(|p| split_annexb_nals(&p.data).unwrap())
                .map(|n| n.payload())
                .collect();
            let original: Vec<&[u8]> = split_annexb_nals(&source)
                .unwrap()
                .iter()
                .filter(|n| !matches!(n.nal_type(), 7 | 8))
                .map(|n| n.payload())
                .collect();
            assert!(sent == original, "{name}: picture data differs");
            println!("{name}: {} pictures, {:?}", clip.len(), IdleClip::offset(clip.len()));
        }
    }
}
