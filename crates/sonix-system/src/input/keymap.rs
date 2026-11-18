//! Port of `src/system/input/keymap.c`: what the side buttons do.
//!
//! Written by the remapping page on the UI thread, read by the button threads
//! on every press. Atomics instead of the C code's plain ints: same lock-free
//! reads, and no data race in Rust's sense. The config is passed in rather than
//! reached through a global, so the logic is testable without one.

use std::sync::atomic::{AtomicU8, Ordering::Relaxed};

use crate::core::config::ConfigStore;

const SECTION: &str = "keys";

/// Named as the person holding the device sees them, not by kernel code.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Button {
    /// Right side: the top one, on its own.
    Prev = 0,
    /// The media rocker's upper half.
    Play,
    /// Its lower half.
    Next,
    /// Left side volume rocker; flipping the screen does not swap these.
    VolUp,
    VolDown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Action {
    None = 0,
    PlayPause,
    Prev,
    Next,
    VolumeUp,
    VolumeDown,
}

impl Button {
    pub const COUNT: usize = 5;
    pub const ALL: [Button; Self::COUNT] = [Self::Prev, Self::Play, Self::Next, Self::VolUp, Self::VolDown];

    /// Config key, named after the button so a reordering of kernel codes
    /// leaves the user's choice on the right button.
    pub const fn key(self) -> &'static str {
        ["button_prev", "button_play", "button_next", "button_vol_up", "button_vol_down"][self as usize]
    }

    /// What the button does until remapped.
    pub const fn default_action(self) -> Action {
        [Action::Prev, Action::PlayPause, Action::Next, Action::VolumeUp, Action::VolumeDown][self as usize]
    }

    pub fn from_key(name: &str) -> Option<Button> {
        Self::ALL.into_iter().find(|b| b.key() == name)
    }

    fn from_u8(v: u8) -> Option<Button> {
        Self::ALL.get(v as usize).copied()
    }
}

impl Action {
    pub const COUNT: usize = 6;
    pub const ALL: [Action; Self::COUNT] =
        [Self::None, Self::PlayPause, Self::Prev, Self::Next, Self::VolumeUp, Self::VolumeDown];

    /// Stored by name, not number: the .ini stays readable.
    pub const fn key(self) -> &'static str {
        ["none", "play_pause", "prev", "next", "volume_up", "volume_down"][self as usize]
    }

    /// Display name: a translation key, passed through tr() where drawn. Kept
    /// a table, as in C, for tools/extract_strings.py.
    pub const fn name(self) -> &'static str {
        [
            "keymap_nothing",
            "keymap_play_pause",
            "keymap_previous_track",
            "keymap_next_track",
            "keymap_volume_up",
            "keymap_volume_down",
        ][self as usize]
    }

    pub fn from_key(name: &str) -> Option<Action> {
        Self::ALL.into_iter().find(|a| a.key() == name)
    }

    fn from_u8(v: u8) -> Action {
        Self::ALL.get(v as usize).copied().unwrap_or(Action::None)
    }
}

const NO_BUTTON: u8 = Button::COUNT as u8;

pub struct Keymap {
    actions: [AtomicU8; Button::COUNT],
    double_button: AtomicU8,
    double_action: AtomicU8,
}

/// The player's one keymap, as the C module's statics.
pub static KEYMAP: Keymap = Keymap::new();

impl Default for Keymap {
    fn default() -> Self {
        Self::new()
    }
}

impl Keymap {
    pub const fn new() -> Self {
        const fn a(b: Button) -> AtomicU8 {
            AtomicU8::new(b.default_action() as u8)
        }
        Self {
            actions: [a(Button::Prev), a(Button::Play), a(Button::Next), a(Button::VolUp), a(Button::VolDown)],
            double_button: AtomicU8::new(NO_BUTTON),
            double_action: AtomicU8::new(Action::None as u8),
        }
    }

    /// Reads the configuration. Once at startup, before the key threads.
    pub fn init(&self, cfg: &ConfigStore) {
        for b in Button::ALL {
            let a = cfg.get(SECTION, b.key()).and_then(Action::from_key).unwrap_or(b.default_action());
            self.actions[b as usize].store(a as u8, Relaxed);
        }
        let db = cfg.get(SECTION, "double_button").and_then(Button::from_key);
        let da = cfg.get(SECTION, "double_action").and_then(Action::from_key).unwrap_or(Action::None);
        self.double_button.store(db.map_or(NO_BUTTON, |b| b as u8), Relaxed);
        self.double_action.store(da as u8, Relaxed);
    }

    pub fn get(&self, button: Button) -> Action {
        Action::from_u8(self.actions[button as usize].load(Relaxed))
    }

    /// Applies and saves; takes effect from the next press.
    pub fn set(&self, button: Button, action: Action, cfg: &mut ConfigStore) {
        self.actions[button as usize].store(action as u8, Relaxed);
        cfg.set(SECTION, button.key(), action.key());
        cfg.save();
    }

    /// The double click's button, `None` when off.
    pub fn double_button(&self) -> Option<Button> {
        Button::from_u8(self.double_button.load(Relaxed))
    }

    pub fn double_action(&self) -> Action {
        Action::from_u8(self.double_action.load(Relaxed))
    }

    /// `None` or `Action::None` switch the double click off.
    pub fn set_double(&self, button: Option<Button>, action: Action, cfg: &mut ConfigStore) {
        self.double_button.store(button.map_or(NO_BUTTON, |b| b as u8), Relaxed);
        self.double_action.store(action as u8, Relaxed);
        cfg.set(SECTION, "double_button", button.map_or("none", Button::key));
        cfg.set(SECTION, "double_action", action.key());
        cfg.save();
    }

    pub fn double_enabled(&self) -> bool {
        self.double_button().is_some() && self.double_action() != Action::None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_without_config() {
        let k = Keymap::new();
        k.init(&ConfigStore::new("t", 16));
        for b in Button::ALL {
            assert_eq!(k.get(b), b.default_action());
        }
        assert!(!k.double_enabled());
    }

    #[test]
    fn reads_names_and_ignores_garbage() {
        let mut cfg = ConfigStore::new("t", 16);
        cfg.load_str("[keys]\nbutton_play = next\nbutton_next = bogus\ndouble_button = button_play\ndouble_action = prev\n");
        let k = Keymap::new();
        k.init(&cfg);
        assert_eq!(k.get(Button::Play), Action::Next);
        assert_eq!(k.get(Button::Next), Action::Next); // fallback to default
        assert_eq!(k.double_button(), Some(Button::Play));
        assert_eq!(k.double_action(), Action::Prev);
        assert!(k.double_enabled());
    }

    #[test]
    fn set_round_trips_through_config() {
        let mut cfg = ConfigStore::new("t", 16);
        let k = Keymap::new();
        k.set(Button::VolUp, Action::Next, &mut cfg);
        k.set_double(None, Action::VolumeUp, &mut cfg);
        assert_eq!(cfg.get("keys", "button_vol_up"), Some("next"));
        assert_eq!(cfg.get("keys", "double_button"), Some("none"));
        let k2 = Keymap::new();
        k2.init(&cfg);
        assert_eq!(k2.get(Button::VolUp), Action::Next);
        assert!(!k2.double_enabled());
    }

    #[test]
    fn names_match_the_c_tables() {
        assert_eq!(Action::None.name(), "keymap_nothing");
        assert_eq!(Action::VolumeDown.name(), "keymap_volume_down");
        assert_eq!(Button::VolDown.key(), "button_vol_down");
    }
}
