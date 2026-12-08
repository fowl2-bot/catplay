//! Shared local-only AirPlay sink fixture for offline tests and preview.
use catplay_carplay::{
    audio::{AudioPlayerBox, AudioPlayerEvent, AudioStreamBasicDescription, RingBuffer, RingProducer},
    carplay_rx::{AirPlayReceiverSink, sink::AirPlayReceiverHandleImpl},
    clock::{MediaClockProxy, MediaClockSession},
    msg::{AudioFormat, AudioType, InfoMessageResponse, StreamType},
    rtsp_frame::{RtspDrain, RtspError, RtspQueue},
    screen::rx::ScreenReceiverSink,
    video::{AnnexBConverter, AvccConfig, AvccConfigExtended, NalType},
};
use catplay_desktop::settings::DesktopSettings;
use catplay_desktop_receiver::Desktop;
use futures::{executor::block_on, future::BoxFuture};
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

pub struct Harness {
    pub desktop: Desktop,
    pub receiver: catplay_desktop_receiver::Receiver,
    pub rtsp_drain: RtspDrain,
    pub task_rx: futures::channel::mpsc::UnboundedReceiver<BoxFuture<'static, ()>>,
    _close_rx: futures::channel::mpsc::Receiver<RtspError>,
}

impl Harness {
    pub fn from_settings(settings: &DesktopSettings) -> Self {
        Self::attach(Desktop::from_launch_settings(settings, false).unwrap())
    }

    pub fn attach(desktop: Desktop) -> Self {
        let mut receiver = desktop.sink();
        let (rtsp_queue, rtsp_drain) = RtspQueue::fifo();
        let (task_tx, task_rx) = futures::channel::mpsc::unbounded();
        let (close_tx, close_rx) = futures::channel::mpsc::channel(4);
        let clock = MediaClockProxy::new(Arc::new(Mutex::new(MediaClockSession::new())));
        let handle = Arc::new(AirPlayReceiverHandleImpl::new(
            Some(rtsp_queue),
            clock,
            task_tx,
            "lo",
            true,
            close_tx,
        ));
        receiver.init(handle).unwrap();
        Self {
            desktop,
            receiver,
            rtsp_drain,
            task_rx,
            _close_rx: close_rx,
        }
    }

    pub fn advertise_info(&mut self) -> InfoMessageResponse {
        let mut info = InfoMessageResponse::default();
        block_on(self.receiver.on_info(&mut info));
        info
    }

    pub fn open_screen(&mut self, width: u32, height: u32, sps_pps: Vec<u8>) -> Box<dyn ScreenReceiverSink> {
        let mut screen = block_on(self.receiver.open_screen(Duration::ZERO)).unwrap();
        block_on(screen.init()).unwrap();
        let cfg = AvccConfigExtended {
            hevc: false,
            width,
            height,
            video_latency: Duration::ZERO,
            respect_timestamps: true,
            view_rect: None,
            avcc: AvccConfig { nal_size_len: 4, sps_pps },
        };
        block_on(screen.set_avcc_config(cfg)).unwrap();
        screen
    }

    pub fn open_started_audio(
        &mut self,
        stream: StreamType,
        audio_type: AudioType,
        wire_format: AudioFormat,
        rate: u32,
        channels: u8,
        ring_samples: usize,
    ) -> (AudioPlayerBox<i16>, RingProducer<i16>) {
        let fmt = AudioStreamBasicDescription::fill_pcm(rate, 16, 16, channels, false);
        let mut player = block_on(
            self.receiver
                .open_audio(Duration::from_millis(20), stream, audio_type, wire_format, fmt, false),
        )
        .unwrap();
        let (producer, consumer) = RingBuffer::<i16>::spsc(ring_samples);
        player.init(consumer, fmt).unwrap();
        player.on_event(AudioPlayerEvent::Start);
        (player, producer)
    }

    pub fn drain_rtsp_count(&mut self) -> usize {
        while let Ok(Some(_fut)) = self.task_rx.try_next() {}
        self.rtsp_drain.drain().len()
    }
}

pub fn split_annex_b_for_airplay(annex_b: &[u8]) -> (Vec<u8>, Vec<u8>, bool) {
    let chunks = AnnexBConverter::scan_only(annex_b, 4, false).unwrap();
    let mut sps_pps = Vec::new();
    let mut slices = Vec::new();
    let mut is_key = false;
    for chunk in chunks {
        let end = chunk.prefix_start + chunk.prefix_len + chunk.data_size;
        let nal = &annex_b[chunk.prefix_start..end];
        let nal_type = annex_b
            .get(chunk.prefix_start + chunk.prefix_len)
            .map(|b| NalType::from_byte(*b));
        match nal_type {
            Some(NalType::Sps | NalType::Pps) => sps_pps.extend_from_slice(nal),
            Some(NalType::IdrSlice) => {
                is_key = true;
                slices.extend_from_slice(nal);
            }
            _ => slices.extend_from_slice(nal),
        }
    }
    (sps_pps, slices, is_key)
}
