//! Offline geometry model and canvas preview for declared CarPlay view areas.
//!
//! This editor only stages local geometry. It has no protocol, receiver, or
//! persistence integration; callers must explicitly apply changed display
//! declarations through the existing reconnect flow.

/// A rectangle in display-pixel coordinates.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ViewArea {
    pub name: String,
    pub x: u16,
    pub y: u16,
    pub width: u16,
    pub height: u16,
}

impl ViewArea {
    pub fn valid_for(&self, display_width: u16, display_height: u16) -> bool {
        !self.name.trim().is_empty()
            && self.width >= 2
            && self.height >= 2
            && self.x % 2 == 0
            && self.y % 2 == 0
            && self.width % 2 == 0
            && self.height % 2 == 0
            && self.x.checked_add(self.width).is_some_and(|right| right <= display_width)
            && self.y.checked_add(self.height).is_some_and(|bottom| bottom <= display_height)
    }
}

/// Insets measured inward from each edge, in display pixels.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SafeAreaInsets {
    pub top: u16,
    pub right: u16,
    pub bottom: u16,
    pub left: u16,
}

impl SafeAreaInsets {
    fn valid_for(self, width: u16, height: u16) -> bool {
        [self.top, self.right, self.bottom, self.left].iter().all(|v| v % 2 == 0)
            && u32::from(self.left) + u32::from(self.right) < u32::from(width)
            && u32::from(self.top) + u32::from(self.bottom) < u32::from(height)
    }
}

/// An independent, local-only staging model for a display declaration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ViewAreaEditor {
    display_width: u16,
    display_height: u16,
    areas: Vec<ViewArea>,
    selected: usize,
    safe_insets: SafeAreaInsets,
}

impl ViewAreaEditor {
    pub fn new(display_width: u16, display_height: u16) -> Option<Self> {
        if display_width < 2 || display_height < 2 || display_width % 2 != 0 || display_height % 2 != 0 {
            return None;
        }
        Some(Self {
            display_width,
            display_height,
            areas: vec![ViewArea {
                name: "Default".into(),
                x: 0,
                y: 0,
                width: display_width,
                height: display_height,
            }],
            selected: 0,
            safe_insets: SafeAreaInsets::default(),
        })
    }

    pub fn display_size(&self) -> (u16, u16) { (self.display_width, self.display_height) }
    pub fn areas(&self) -> &[ViewArea] { &self.areas }
    pub fn areas_mut(&mut self) -> &mut [ViewArea] { &mut self.areas }
    pub fn set_display_size(&mut self, width: u16, height: u16) -> bool {
        if width < 2 || height < 2 || width % 2 != 0 || height % 2 != 0 { return false; }
        self.display_width = width;
        self.display_height = height;
        true
    }
    pub fn selected_index(&self) -> usize { self.selected }
    pub fn safe_insets(&self) -> SafeAreaInsets { self.safe_insets }
    pub fn selected_area(&self) -> &ViewArea { &self.areas[self.selected] }
    pub fn selected_coordinates(&self) -> (u16, u16, u16, u16) {
        let a = &self.areas[self.selected];
        (a.x, a.y, a.width, a.height)
    }
    pub fn area_count(&self) -> usize { self.areas.len() }
    pub fn validation_message(&self) -> Option<&'static str> {
        self.validate().err()
    }
    pub fn selected_valid(&self) -> bool {
        self.areas[self.selected].valid_for(self.display_width, self.display_height)
    }

    /// Validate the complete staged declaration before any caller applies it.
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.areas.is_empty() { return Err("at least one view area is required"); }
        if self.selected >= self.areas.len() { return Err("selected area index is out of range"); }
        if !self.safe_insets.valid_for(self.display_width, self.display_height) {
            return Err("safe-area insets must be even and leave a nonempty display area");
        }
        if self.areas.iter().any(|area| !area.valid_for(self.display_width, self.display_height)) {
            return Err("view areas need a name and even, nonempty bounds inside the display");
        }
        Ok(())
    }

    pub fn select(&mut self, index: usize) -> bool {
        if index >= self.areas.len() { return false; }
        self.selected = index;
        true
    }

    pub fn rename_selected(&mut self, name: impl Into<String>) -> bool {
        let name = name.into();
        if name.trim().is_empty() || name.len() > 64 || name.contains('\0') { return false; }
        self.areas[self.selected].name = name;
        true
    }

    /// Create a shifted copy that remains entirely inside the display.
    pub fn duplicate_selected(&mut self) -> bool {
        let mut copy = self.selected_area().clone();
        if self.areas.len() >= 16 { return false; }
        if copy.width == self.display_width { copy.width = (copy.width / 2) & !1; }
        if copy.height == self.display_height { copy.height = (copy.height / 2) & !1; }
        copy.name = format!("{} copy", copy.name);
        let shifted_x = copy.x.saturating_add(16);
        let shifted_y = copy.y.saturating_add(16);
        copy.x = if u32::from(shifted_x) + u32::from(copy.width) <= u32::from(self.display_width) {
            shifted_x
        } else {
            self.display_width.saturating_sub(copy.width)
        } & !1;
        copy.y = if u32::from(shifted_y) + u32::from(copy.height) <= u32::from(self.display_height) {
            shifted_y
        } else {
            self.display_height.saturating_sub(copy.height)
        } & !1;
        self.areas.push(copy);
        self.selected = self.areas.len() - 1;
        true
    }

    pub fn delete_selected(&mut self) -> bool {
        if self.areas.len() <= 1 { return false; }
        self.areas.remove(self.selected);
        self.selected = self.selected.min(self.areas.len() - 1);
        true
    }

    /// Move the selected rectangle, snapping coordinates to even pixels.
    pub fn move_selected(&mut self, x: u16, y: u16) -> bool {
        let area = &mut self.areas[self.selected];
        let x = x & !1;
        let y = y & !1;
        if u32::from(x) + u32::from(area.width) > u32::from(self.display_width)
            || u32::from(y) + u32::from(area.height) > u32::from(self.display_height) { return false; }
        area.x = x;
        area.y = y;
        true
    }

    /// Resize from the top-left origin, snapping dimensions down to even pixels.
    pub fn resize_selected(&mut self, width: u16, height: u16) -> bool {
        let area = &mut self.areas[self.selected];
        let width = width & !1;
        let height = height & !1;
        if width < 2 || height < 2
            || u32::from(area.x) + u32::from(width) > u32::from(self.display_width)
            || u32::from(area.y) + u32::from(height) > u32::from(self.display_height) { return false; }
        area.width = width;
        area.height = height;
        true
    }

    pub fn set_safe_insets(&mut self, insets: SafeAreaInsets) -> bool {
        if !insets.valid_for(self.display_width, self.display_height) { return false; }
        self.safe_insets = insets;
        true
    }

    /// Render a scaled display, selected declaration, and safe-area guide.
    /// The output is a plain ARGB buffer and requires no window/device.
    pub fn render(&self, buffer: &mut [u32], width: usize, height: usize) -> bool {
        let Some(len) = width.checked_mul(height) else { return false; };
        if width == 0 || height == 0 || buffer.len() < len { return false; }
        buffer[..len].fill(0xff101820);
        let scale = (width * 1000 / usize::from(self.display_width))
            .min(height * 1000 / usize::from(self.display_height));
        let canvas_w = usize::from(self.display_width) * scale / 1000;
        let canvas_h = usize::from(self.display_height) * scale / 1000;
        let origin_x = (width - canvas_w) / 2;
        let origin_y = (height - canvas_h) / 2;
        fill(buffer, width, height, origin_x, origin_y, canvas_w, canvas_h, 0xff243443);
        for (index, area) in self.areas.iter().enumerate() {
            let x = origin_x + usize::from(area.x) * scale / 1000;
            let y = origin_y + usize::from(area.y) * scale / 1000;
            let w = usize::from(area.width) * scale / 1000;
            let h = usize::from(area.height) * scale / 1000;
            let color = if index == self.selected { 0xff5ba6d8 } else { 0xff557060 };
            outline(buffer, width, height, x, y, w, h, color);
        }
        let safe = self.safe_insets;
        let x = origin_x + usize::from(safe.left) * scale / 1000;
        let y = origin_y + usize::from(safe.top) * scale / 1000;
        let w = canvas_w.saturating_sub((usize::from(safe.left) + usize::from(safe.right)) * scale / 1000);
        let h = canvas_h.saturating_sub((usize::from(safe.top) + usize::from(safe.bottom)) * scale / 1000);
        outline(buffer, width, height, x, y, w, h, 0xffffc45c);
        true
    }
}

fn fill(buffer: &mut [u32], width: usize, height: usize, x: usize, y: usize, w: usize, h: usize, color: u32) {
    let x1 = x.saturating_add(w).min(width);
    let y1 = y.saturating_add(h).min(height);
    for row in y.min(height)..y1 { buffer[row * width + x.min(width)..row * width + x1].fill(color); }
}

fn outline(buffer: &mut [u32], width: usize, height: usize, x: usize, y: usize, w: usize, h: usize, color: u32) {
    if w == 0 || h == 0 { return; }
    fill(buffer, width, height, x, y, w, 1, color);
    fill(buffer, width, height, x, y.saturating_add(h - 1), w, 1, color);
    fill(buffer, width, height, x, y, 1, h, color);
    fill(buffer, width, height, x.saturating_add(w - 1), y, 1, h, color);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn geometry_edits_are_bounded_even_and_local() {
        let mut editor = ViewAreaEditor::new(800, 480).unwrap();
        assert_eq!(editor.validate(), Ok(()));
        assert!(editor.duplicate_selected());
        assert!(editor.rename_selected("Navigation"));
        assert!(editor.move_selected(100, 80));
        assert!(editor.resize_selected(300, 200));
        assert_eq!(editor.selected_area(), &ViewArea { name: "Navigation".into(), x: 100, y: 80, width: 300, height: 200 });
        assert!(!editor.move_selected(700, 400));
        assert!(!editor.resize_selected(0, 200));
        assert_eq!(editor.selected_area().x, 100);
        assert!(editor.delete_selected());
        assert!(!editor.delete_selected());
        assert_eq!(editor.areas().len(), 1);
        assert_eq!(editor.display_size(), (800, 480));
    }

    #[test]
    fn invalid_names_dimensions_and_insets_are_rejected() {
        assert!(ViewAreaEditor::new(801, 480).is_none());
        let mut editor = ViewAreaEditor::new(800, 480).unwrap();
        assert!(!editor.rename_selected("   "));
        assert!(!editor.set_safe_insets(SafeAreaInsets { top: 3, ..SafeAreaInsets::default() }));
        assert!(!editor.set_safe_insets(SafeAreaInsets { left: 400, right: 400, ..SafeAreaInsets::default() }));
        assert!(editor.set_safe_insets(SafeAreaInsets { top: 20, right: 40, bottom: 20, left: 40 }));
        assert_eq!(editor.validate(), Ok(()));
    }

    #[test]
    fn even_dimension_and_bounds_validation_is_visible() {
        let area = ViewArea { name: "Odd".into(), x: 0, y: 0, width: 801, height: 480 };
        assert!(!area.valid_for(800, 480));
        let area = ViewArea { name: "OutOfBounds".into(), x: 798, y: 0, width: 4, height: 480 };
        assert!(!area.valid_for(800, 480));
        let area = ViewArea { name: "EmptyName".into(), x: 0, y: 0, width: 0, height: 0 };
        assert!(!area.valid_for(800, 480));
        let editor = ViewAreaEditor::new(800, 480).unwrap();
        assert!(editor.selected_valid());
        assert!(editor.validation_message().is_none());
    }

    #[test]
    fn selected_coordinates_and_validation_message_are_exposed() {
        let mut editor = ViewAreaEditor::new(800, 480).unwrap();
        assert_eq!(editor.selected_coordinates(), (0, 0, 800, 480));
        assert_eq!(editor.area_count(), 1);
        assert_eq!(editor.validation_message(), None);
        assert!(!editor.rename_selected("   "));
        assert_eq!(editor.validation_message(), None);
    }

    #[test]
    fn display_coordinate_preview_renders_without_external_services() {
        let mut editor = ViewAreaEditor::new(800, 480).unwrap();
        assert!(editor.set_safe_insets(SafeAreaInsets { top: 20, right: 20, bottom: 20, left: 20 }));
        let mut pixels = vec![0; 320 * 240];
        assert!(editor.render(&mut pixels, 320, 240));
        assert!(pixels.contains(&0xffffc45c), "safe-area guide should be visible");
        assert!(pixels.contains(&0xff5ba6d8), "selected area outline should be visible");
        assert!(!editor.render(&mut pixels[..10], 320, 240));
    }
}