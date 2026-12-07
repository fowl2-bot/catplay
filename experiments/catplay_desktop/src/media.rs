//! Shared native media controls. No inferred playback state or global hooks.
use crate::{lab::{InputAction, Session}, PresentationSource};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Previous, PlayPause, Next, Quieter, Louder, Mute,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Target {
    Phone(InputAction), LocalVolume(u8), Unavailable,
}

#[derive(Debug, Default)]
pub struct Panel {
    /// Only the generation that was actually presented to the operator.
    shown_generation: Option<u64>,
    pub status: &'static str,
    unmuted_volume: Option<u8>,
}

impl Panel {
    pub fn observe(&mut self, session: Option<Session>) {
        let generation = session.filter(|s| s.connected && s.screen_owned &&
            s.screen_configured && s.input.media).and_then(|s| s.generation);
        if generation != self.shown_generation {
            self.status = "";
        }
        self.shown_generation = generation;
    }

    pub fn transport_available(&self) -> bool { self.shown_generation.is_some() }

    pub fn dispatch(&mut self, source: &dyn PresentationSource, action: Action, volume: Option<u8>) -> Target {
        use Action::*;
        let input = match action {
            Previous => Some(InputAction::Previous),
            PlayPause => Some(InputAction::PlayPause),
            Next => Some(InputAction::Next),
            _ => None,
        };
        if let Some(input) = input {
            // Receiver verifies generation and advertised descriptor atomically.
            let Some(generation) = self.shown_generation else {
                self.status = "Phone transport unavailable";
                return Target::Unavailable;
            };
            if source.lab_input(generation, input) {
                self.status = "Request sent; phone effect unverified";
                return Target::Phone(input);
            }
            self.status = "Request not sent; session unavailable";
            return Target::Unavailable;
        }
        let Some(volume) = volume else { return Target::Unavailable; };
        let volume = volume.min(100);
        let next = match action {
            Quieter => volume.saturating_sub(5),
            Louder => volume.saturating_add(5).min(100),
            Mute if volume != 0 => { self.unmuted_volume = Some(volume); 0 }
            Mute => self.unmuted_volume.take().unwrap_or(50),
            _ => unreachable!(),
        };
        self.status = "Local playback volume changed";
        Target::LocalVolume(next)
    }
}

/// Layout is shared by hit testing and the renderer (logical 480x320 raster).
pub const BUTTONS: [(Action, (usize, usize, usize, usize), &str); 6] = [
    (Action::Previous, (24, 88, 132, 48), "Previous"),
    (Action::PlayPause, (174, 88, 132, 48), "Play / pause"),
    (Action::Next, (324, 88, 132, 48), "Next"),
    (Action::Quieter, (24, 194, 132, 48), "- 5%"),
    (Action::Mute, (174, 194, 132, 48), "Mute / restore"),
    (Action::Louder, (324, 194, 132, 48), "+ 5%"),
];
pub fn hit(point: (usize, usize), raster: (usize, usize)) -> Option<Action> {
    if raster.0 == 0 || raster.1 == 0 || point.0 >= raster.0 || point.1 >= raster.1 { return None; }
    let x = point.0.saturating_mul(480) / raster.0;
    let y = point.1.saturating_mul(320) / raster.1;
    BUTTONS.iter().find(|(_, (bx,by,w,h), _)| x >= *bx && x < bx+w && y >= *by && y < by+h).map(|(a,_,_)| *a)
}

#[cfg(test)]
mod tests {
    use super::*;
    struct FakeSource(std::sync::Mutex<(u64, Vec<(u64, InputAction)>)>);
    impl PresentationSource for FakeSource {
        fn pop_video(&self) -> Option<(std::time::Instant, crate::Frame)> { None }
        fn is_current(&self, generation: u64) -> bool { self.0.lock().unwrap().0 == generation }
        fn decoder_failed(&self, _: u64) {}
        fn send_touch(&self, _: u64, _: [u8;5]) -> bool { false }
        fn audio_format(&self) -> Option<crate::PcmFormat> { None }
        fn read_pcm(&self, _: u64, out: &mut [i16]) { out.fill(0); }
        fn display_size(&self) -> (u16,u16) { (800,480) }
        fn lab_input(&self, generation: u64, action: InputAction) -> bool {
            let mut state = self.0.lock().unwrap();
            if state.0 != generation { return false; }
            state.1.push((generation, action));
            true
        }
    }
    #[test]
    fn dispatch_fences_replacement_session_and_keeps_local_volume_independent() {
        let source = FakeSource(std::sync::Mutex::new((42,Vec::new())));
        let mut panel = Panel::default();
        assert_eq!(panel.dispatch(&source, Action::PlayPause, Some(50)), Target::Unavailable);
        let mut session = Session { connected:true, screen_owned:true, screen_configured:true,
            generation:Some(42), ..Default::default() };
        session.input.media = true;
        panel.observe(Some(session));
        assert_eq!(panel.dispatch(&source, Action::Previous, None), Target::Phone(InputAction::Previous));
        source.0.lock().unwrap().0 = 43;
        assert_eq!(panel.dispatch(&source, Action::Next, None), Target::Unavailable);
        assert_eq!(source.0.lock().unwrap().1, vec![(42,InputAction::Previous)]);
        panel.observe(None);
        assert_eq!(panel.dispatch(&source, Action::Mute, Some(65)), Target::LocalVolume(0));
        assert_eq!(panel.dispatch(&source, Action::Mute, Some(0)), Target::LocalVolume(65));
        assert_eq!(panel.dispatch(&source, Action::Louder, Some(98)), Target::LocalVolume(100));
        assert_eq!(panel.dispatch(&source, Action::Quieter, Some(2)), Target::LocalVolume(0));
        assert_eq!(panel.dispatch(&source, Action::Mute, None), Target::Unavailable);
    }
    #[test]
    fn hit_targets_and_gaps() {
        for (action, (x,y,w,h), _) in BUTTONS {
            assert_eq!(hit(((x+w/2)*2,(y+h/2)*2),(960,640)), Some(action));
        }
        assert_eq!(hit((320,200),(960,640)), None);
        assert_eq!(hit((960,0),(960,640)), None);
    }
    #[test]
    fn requires_connected_configured_owned_media_generation() {
        let mut panel = Panel::default();
        let mut session = Session { connected: true, screen_owned: true, screen_configured: true,
            generation: Some(42), ..Default::default() };
        panel.observe(Some(session));
        assert!(!panel.transport_available());
        session.input.media = true;
        panel.observe(Some(session));
        assert!(panel.transport_available());
        session.screen_owned = false;
        panel.observe(Some(session));
        assert!(!panel.transport_available());
        panel.observe(None);
        assert!(!panel.transport_available());
    }
}
