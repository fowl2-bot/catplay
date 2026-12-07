//! Native disconnected dashboard using the dongle's exact normalized menu/layout.
#[path = "../../../carplay/native_dashboard_shared/layout.rs"]
pub mod layout;
#[path = "../../../carplay/native_dashboard_shared/menu.rs"]
pub mod menu;

use menu::{Context, Event, Input, Menu, Owner, Page};

pub struct Dashboard {
    menu: Menu,
    context: Context,
    visible: bool,
    armed: bool,
    pressed: bool,
}
impl Default for Dashboard {
    fn default() -> Self {
        let context = Context { owner: Owner::Dashboard, epoch: 1, display: 0, device: 0 };
        Self { menu: Menu::new(context), context, visible:false, armed:false, pressed:false }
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
        }
        if !visible || !focused {
            self.send(Input::Cancel);
            self.armed = false;
            self.pressed = false;
            return;
        }
        if !self.armed {
            self.armed = !down;
            return;
        }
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
