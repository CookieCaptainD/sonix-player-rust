//! A row of tabs in one rounded trough (tabbar.c), the way GNOME switches the
//! views of one page: the tabs share the width and the one showing is filled
//! with the accent. For a handful of short names where pills would wrap.

use super::theme::{self, STYLE_CARD};
use crate::lv::{self, font, sys::*, Event, Obj, OPA_40, OPA_COVER, OPA_TRANSP, SIZE_CONTENT};
use sonix_system::core::lang::tr;

pub const MAX: usize = 4;
const TAB_HEIGHT: i32 = 46;
const TROUGH_PAD: i32 = 4;
const TAB_PAD: i32 = 10;

#[derive(Default)]
pub struct Tabbar {
    pub bar: Option<Obj>,
    pub tabs: Vec<Obj>,
    pub labels: Vec<Obj>,
    /// -1 for none.
    pub active: i32,
}

impl Tabbar {
    /// Each tab as wide as its name plus an equal share of what is left, so a
    /// long name is not cut to a third while short ones sit in empty space.
    /// When the names do not fit, each gives up width in proportion and is
    /// shortened with an ellipsis.
    fn layout(&self) {
        let Some(bar) = self.bar else { return };
        let n = self.tabs.len() as i32;
        if n == 0 {
            return;
        }
        for l in &self.labels {
            l.long_mode(LV_LABEL_LONG_MODE_CLIP);
            l.width(SIZE_CONTENT);
        }
        bar.update_layout();
        let natural: Vec<i32> = self.labels.iter().map(|l| l.get_width() + 2 * TAB_PAD).collect();
        let sum: i32 = natural.iter().sum();
        let inner = bar.content_width() - TROUGH_PAD * (n - 1);
        let extra = (inner - sum) / n;
        for (i, tab) in self.tabs.iter().enumerate() {
            let w = if extra >= 0 { natural[i] + extra } else { natural[i] * inner / sum };
            tab.width(w);
            if extra < 0 {
                self.labels[i].long_mode(LV_LABEL_LONG_MODE_DOTS);
                self.labels[i].width(w - 2 * TAB_PAD);
            }
        }
    }

    /// The empty trough in `parent`, as wide as its content.
    pub fn create(&mut self, parent: Obj) -> Obj {
        self.tabs.clear();
        self.labels.clear();
        self.active = -1;
        let bar = Obj::new_obj(parent);
        bar.remove_style_all();
        bar.size(lv::pct(100), SIZE_CONTENT);
        bar.add_style(&STYLE_CARD, 0);
        bar.style_radius(14, 0);
        bar.style_border_width(0, 0);
        bar.style_shadow_width(0, 0);
        bar.style_pad_all(TROUGH_PAD, 0);
        bar.style_pad_column(TROUGH_PAD, 0);
        bar.scrollable(false);
        // Presses between the tabs belong to the page under it, which carries
        // the swipe back and the player sheet.
        bar.event_bubble(true);
        bar.flex_flow(LV_FLEX_FLOW_ROW);
        bar.flex_align(LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);
        self.bar = Some(bar);
        bar
    }

    /// A tab named by the key `text`; `on_click` gets its clicks.
    pub fn add(&mut self, text: &str, on_click: Option<fn(Event)>) -> Option<Obj> {
        let bar = self.bar?;
        if self.tabs.len() >= MAX {
            return None;
        }
        let tab = Obj::button(bar);
        tab.size(SIZE_CONTENT, TAB_HEIGHT);
        tab.style_radius(10, 0);
        tab.style_shadow_width(0, 0);
        tab.style_border_width(0, 0);
        tab.style_pad_hor(TAB_PAD, 0);
        tab.style_pad_ver(0, 0);
        tab.event_bubble(true);
        if let Some(cb) = on_click {
            tab.on(LV_EVENT_CLICKED, cb);
        }
        let label = Obj::label(tab);
        label.text(&tr(text));
        label.style_text_font(font::ui20(), 0);
        label.center();
        self.tabs.push(tab);
        self.labels.push(label);
        self.set_active(self.active);
        self.layout();
        Some(tab)
    }

    /// The tab showing, -1 for none. Also repaints, after a theme change.
    pub fn set_active(&mut self, index: i32) {
        self.active = index;
        let t = theme::theme();
        for (i, (tab, label)) in self.tabs.iter().zip(&self.labels).enumerate() {
            let on = i as i32 == index;
            tab.style_bg_opa(if on { OPA_COVER } else { OPA_TRANSP }, 0);
            tab.style_bg_color(t.accent, 0);
            // Pressed, an idle tab darkens as a row would.
            tab.style_bg_opa(OPA_COVER, LV_STATE_PRESSED);
            tab.style_bg_color(if on { t.accent } else { t.surface_pressed }, LV_STATE_PRESSED);
            label.style_text_color(if on { lv::WHITE } else { t.text_primary }, 0);
            let off = tab.has_state(LV_STATE_DISABLED);
            tab.style_opa(if off { OPA_40 } else { OPA_COVER }, 0);
        }
    }

    /// What a tab says, already translated (a name with a count, say).
    pub fn set_text(&mut self, index: i32, text: &str) {
        let Some(l) = self.labels.get(index as usize).copied() else { return };
        if index < 0 || l.get_text() == text {
            return;
        }
        l.text(text);
        self.layout();
    }

    /// Greys a tab out and stops it answering.
    pub fn set_enabled(&mut self, index: i32, enabled: bool) {
        let Some(t) = self.tabs.get(index as usize).copied() else { return };
        if index < 0 {
            return;
        }
        t.set_state(LV_STATE_DISABLED, !enabled);
        self.set_active(self.active);
    }
}
