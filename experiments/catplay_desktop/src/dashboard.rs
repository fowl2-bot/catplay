//! Native disconnected dashboard using the dongle's exact normalized menu/layout.
#[path = "../../../carplay/native_dashboard_shared/layout.rs"]
pub mod layout;
#[path = "../../../carplay/native_dashboard_shared/menu.rs"]
pub mod menu;

use menu::{Context, Event, Input, Menu, Owner, Page};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NativePhase { Down, Move, Up, Cancel }

pub struct Dashboard {
    menu: Menu,
    context: Context,
    visible: bool,
    armed: bool,
    pressed: bool,
    native_contact: Option<u32>,
}
impl Default for Dashboard {
    fn default() -> Self {
        let context = Context { owner: Owner::Dashboard, epoch: 1, display: 0, device: 0 };
        Self { menu: Menu::new(context), context, visible:false, armed:false, pressed:false, native_contact:None }
    }
}
impl Dashboard {
    pub fn view(&self) -> (Page, usize) { self.menu.view() }
    pub fn update(&mut self, visible: bool, focused: bool, down: bool, point: Option<(u16,u16)>) {
        if visible != self.visible {
            self.context.epoch += 1;
            self.menu.reset(self.context);
            self.visible = visible;
            self.armed = false;
            self.pressed = false;
            self.native_contact = None;
        }
        if !visible || !focused {
            self.send(Input::Cancel);
            self.armed = false;
            self.pressed = false;
            self.native_contact = None;
            return;
        }
        if !self.armed {
            self.armed = !down;
            return;
        }
        if self.native_contact.is_some() { return; }
        let input = match (self.pressed,down,point) {
            (false,true,Some((x,y))) => Some(Input::Down(x,y)),
            (true,true,Some((x,y))) => Some(Input::Move(x,y)),
            (true,false,Some((x,y))) => Some(Input::Up(x,y)),
            (_,_,None) => Some(Input::Cancel),
            _ => None,
        };
        if let Some(input) = input { self.send(input); }
        self.pressed = down;
    }
    /// Consume exactly one native pointer contact, separately from polled mouse input.
    pub fn native_ready(&self) -> bool { self.visible && self.armed }
    pub fn native_cancel(&mut self) {
        self.native_contact = None;
        self.send(Input::Cancel);
    }
    pub fn native(&mut self, id:u32, phase:NativePhase, point:Option<(u16,u16)>) {
        if !self.native_ready() { return; }
        match phase {
            NativePhase::Down if self.native_contact.is_none() => {
                self.native_contact = Some(id);
                if let Some((x,y)) = point { self.send(Input::Down(x,y)); }
            }
            NativePhase::Move if self.native_contact == Some(id) => {
                if let Some((x,y)) = point { self.send(Input::Move(x,y)); }
                else { self.send(Input::Cancel); }
            }
            NativePhase::Up if self.native_contact == Some(id) => {
                if let Some((x,y)) = point { self.send(Input::Up(x,y)); }
                self.native_cancel();
            }
            NativePhase::Cancel if self.native_contact == Some(id) => self.native_cancel(),
            _ => {}
        }
    }
    pub fn key(&mut self, input: Input) {
        if self.visible && self.armed { self.send(input); }
    }
    fn send(&mut self,input: Input) { self.menu.apply(Event { context: self.context,input }); }
}
pub fn point(size: (usize,usize), p: (f32,f32)) -> Option<(u16,u16)> {
    if !p.0.is_finite() || !p.1.is_finite() || p.0 < 0. || p.1 < 0. { return None; }
    let (w,h) = (u32::try_from(size.0).ok()?,u32::try_from(size.1).ok()?);
    layout::Geometry::new(w,h,0,0,w,h)?.normalize(p.0 as u32,p.1 as u32)
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn dashboard_ignores_held_click_and_resets_on_projection() {
        let mut d = Dashboard::default();
        let row = Some((100,300));
        d.update(true,true,true,row);
        d.update(true,true,false,row);
        assert_eq!(d.view().0,Page::Home);
        d.update(true,true,true,row);
        d.update(true,true,false,row);
        assert_eq!(d.view().0,Page::Connections);
        d.update(false,true,true,row);
        d.update(true,true,true,row);
        d.update(true,true,false,row);
        assert_eq!(d.view().0,Page::Home);
    }
    #[test]
    fn native_contact_cannot_cross_focus_or_ownership() {
        let mut d = Dashboard::default();
        let row=Some((100,300));
        d.update(true,true,false,None);
        d.native(1,NativePhase::Down,row);
        d.native(2,NativePhase::Up,row);
        assert_eq!(d.view().0,Page::Home);
        d.update(true,false,false,None);
        d.update(true,true,false,None);
        d.native(1,NativePhase::Up,row);
        assert_eq!(d.view().0,Page::Home);
        d.native(3,NativePhase::Down,row);
        d.update(true,true,false,None);
        d.native(3,NativePhase::Up,row);
        assert_eq!(d.view().0,Page::Connections);
        d.update(false,true,false,None);
        d.update(true,true,false,None);
        d.native(3,NativePhase::Up,row);
        assert_eq!(d.view().0,Page::Home);
    }
    #[test]
    fn focus_loss_cancels_press() {
        let mut d = Dashboard::default();
        let row=Some((100,300));
        d.update(true,true,false,row);
        d.update(true,true,true,row);
        d.update(true,false,true,row);
        d.update(true,true,false,row);
        assert_eq!(d.view().0,Page::Home);
        d.key(Input::Select);
        assert_eq!(d.view().0,Page::Connections);
    }
}

/// Complete identity of the idle surface. The GPU presenter skips identical
/// content, so live values and navigation must participate, not just the page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct IdleSurface {
    pub disconnected: bool,
    pub page: Page,
    pub focus: usize,
    pub data: DashboardData,
}

/// Live values used only by the idle dashboard. Missing Lab observations stay unknown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DashboardData {
    pub phone_link: &'static str,
    pub screen_ownership: &'static str,
    pub projection: &'static str,
    pub generation: Option<u64>,
    pub microphone: &'static str,
}

impl DashboardData {
    pub(crate) fn from_session(session: Option<&crate::lab::Session>, projection_active: bool) -> Self {
        let (phone_link, screen_ownership, generation, microphone) = match session {
            Some(session) => (
                if session.connected { "Connected" } else { "Disconnected" },
                if session.screen_owned { "Owned" } else { "Not owned" },
                session.generation,
                match (session.microphone_negotiated, session.microphone_enabled) {
                    (true, true) => "Enabled",
                    (true, false) => "Disabled",
                    (false, _) => "Not negotiated",
                },
            ),
            None => ("Unknown", "Unknown", None, "Unknown"),
        };
        Self { phone_link, screen_ownership, projection: if projection_active { "Active" } else { "Idle" }, generation, microphone }
    }

    pub(crate) fn generation_label(self) -> String {
        self.generation.map(|n| n.to_string()).unwrap_or_else(|| "Unknown".to_owned())
    }
}

#[cfg(test)]
mod dashboard_data_tests {
    use super::menu::Page;
    use super::{DashboardData, IdleSurface};
    use crate::lab::Session;

    #[test]
    fn missing_session_renders_unknown_values() {
        let data = DashboardData::from_session(None, false);
        assert_eq!(data.phone_link, "Unknown");
        assert_eq!(data.screen_ownership, "Unknown");
        assert_eq!(data.projection, "Idle");
        assert_eq!(data.generation_label(), "Unknown");
        assert_eq!(data.microphone, "Unknown");
    }

    #[test]
    fn session_values_feed_idle_dashboard() {
        let session = Session { connected: true, screen_owned: true, generation: Some(42), microphone_negotiated: true, microphone_enabled: true, ..Session::default() };
        let data = DashboardData::from_session(Some(&session), true);
        assert_eq!(data.phone_link, "Connected");
        assert_eq!(data.screen_ownership, "Owned");
        assert_eq!(data.projection, "Active");
        assert_eq!(data.generation_label(), "42");
        assert_eq!(data.microphone, "Enabled");
    }

    #[test]
    fn idle_surface_identity_includes_live_data_and_navigation() {
        let data = DashboardData::from_session(None, false);
        let base = IdleSurface { disconnected: false, page: Page::Connections, focus: 0, data };
        let mut changed = data;
        changed.microphone = "Enabled";
        assert_ne!(base, IdleSurface { data: changed, ..base });
        assert_ne!(base, IdleSurface { disconnected: true, ..base });
        assert_ne!(base, IdleSurface { page: Page::Diagnostics, ..base });
        assert_ne!(base, IdleSurface { focus: 1, ..base });
        assert_eq!(base, IdleSurface { ..base });
    }
}
