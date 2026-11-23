//! Which round buttons the control centre carries, and where (the order half
//! of quickpanel.c). Pure: the config file comes in and goes out through
//! closures, so the migrations can be tested without a store.
//!
//! Buttons are kept by name rather than by index, so a button added later joins
//! a saved layout instead of shifting everything after it. The grid and the
//! list of the ones left out together hold every button exactly once, whatever
//! the config file says.

use crate::shell::icons::*;

/// Places in the grid; the card shows the first [`SLOT_VISIBLE`] before it
/// is stretched.
pub const SLOT_COUNT: usize = 16;
pub const SLOT_VISIBLE: usize = 8;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
pub enum Button {
    Wifi = 0,
    Bluetooth,
    Airplay,
    Mseb,
    Eq,
    Fade,
    Gain,
    Lineout,
    Sonixlink,
    Peq,
    Dlna,
    // One per sleep timer: switching off "the sleep timer" from here must not
    // switch off somebody else's.
    SleepMusic,
    SleepAudiobook,
    SleepPodcast,
    WifiTransfer,
    Gapless,
}

pub const COUNT: usize = 16;

/// An empty place in the grid.
pub const NONE: u8 = COUNT as u8;

impl Button {
    pub const ALL: [Button; COUNT] = [
        Button::Wifi,
        Button::Bluetooth,
        Button::Airplay,
        Button::Mseb,
        Button::Eq,
        Button::Fade,
        Button::Gain,
        Button::Lineout,
        Button::Sonixlink,
        Button::Peq,
        Button::Dlna,
        Button::SleepMusic,
        Button::SleepAudiobook,
        Button::SleepPodcast,
        Button::WifiTransfer,
        Button::Gapless,
    ];

    pub fn from_u8(i: u8) -> Option<Button> {
        Button::ALL.get(i as usize).copied()
    }

    /// What the config file carries: never retranslated or renamed.
    pub fn key(self) -> &'static str {
        match self {
            Button::Wifi => "wifi",
            Button::Bluetooth => "bluetooth",
            Button::Airplay => "airplay",
            Button::Mseb => "mseb",
            Button::Eq => "eq",
            Button::Fade => "fade",
            Button::Gain => "gain",
            Button::Lineout => "lineout",
            Button::Sonixlink => "sonixlink",
            Button::Peq => "peq",
            Button::Dlna => "dlna",
            Button::SleepMusic => "sleep_music",
            Button::SleepAudiobook => "sleep_audiobook",
            Button::SleepPodcast => "sleep_podcast",
            Button::WifiTransfer => "wifi_transfer",
            Button::Gapless => "gapless",
        }
    }

    /// The row's name on the settings page, a translation tag.
    pub fn tag(self) -> &'static str {
        match self {
            Button::Wifi => "wi_fi",
            Button::Bluetooth => "bluetooth",
            Button::Airplay => "airplay",
            Button::Mseb => "mseb",
            Button::Eq => "equaliser",
            Button::Fade => "fade",
            Button::Gain => "gain",
            Button::Lineout => "quickpanel_line_out",
            Button::Sonixlink => "sonixlink",
            Button::Peq => "peq",
            Button::Dlna => "dlna",
            Button::SleepMusic => "quickpanel_sleep_music",
            Button::SleepAudiobook => "quickpanel_sleep_audiobook",
            Button::SleepPodcast => "quickpanel_sleep_podcast",
            Button::WifiTransfer => "wifitransfer_title",
            Button::Gapless => "musicsettings_gapless_playback",
        }
    }

    /// The glyph it carries. Gain and gapless draw whichever of their two
    /// matches the setting; this is the one that says what the button is for.
    pub fn icon(self) -> &'static Icon {
        match self {
            Button::Wifi => &ICON_WIFI,
            Button::Bluetooth => &ICON_BLUETOOTH,
            Button::Airplay => &ICON_AIRPLAY_QUICK,
            Button::Mseb => &ICON_MSEB,
            Button::Eq => &ICON_EQUALIZER,
            Button::Fade => &ICON_FADE_TRACK,
            Button::Gain => &ICON_LOW_GAIN,
            Button::Lineout => &ICON_LINEOUT,
            Button::Sonixlink => &ICON_SONIXLINK_QUICK,
            Button::Peq => &ICON_PEQ_QUICK,
            Button::Dlna => &ICON_DLNA_QUICK,
            Button::SleepMusic => &ICON_SLEEP_MUSIC_QUICK,
            Button::SleepAudiobook => &ICON_SLEEP_AUDIOBOOK_QUICK,
            Button::SleepPodcast => &ICON_SLEEP_PODCAST_QUICK,
            Button::WifiTransfer => &ICON_WIFI_TRANSFER_QUICK,
            Button::Gapless => &ICON_GAPLESS_ON_QUICK,
        }
    }
}

/// What an empty place in the grid is written as.
const EMPTY_KEY: &str = "-";

/// A list is written as two keys of at most eight names each (`order` and
/// `order_more`, `hidden` and `hidden_more`): a setting holds 127 characters
/// and sixteen names do not fit in them.
const LIST_SPLIT: usize = 8;

/// The layout the config file is written in.
///
///   1  no grid and no list of the ones left out; every button was in the panel
///   2  a visible list and a hidden list, crossfade out and SonixLink in its place
///   3  a grid of eight places that can be empty
///   4  a grid of sixteen places, written without the empty ones at its end and
///      split over two keys each
///
/// An older file is brought forward on the way in; nothing is written until
/// the settings page is used.
pub const VERSION: i64 = 4;

/// One comma-separated list of names, keeping only names that are still
/// buttons and not taken by an earlier list; "-" stays an empty place.
fn parse_list(saved: &str, cap: usize, placed: &mut [bool; COUNT]) -> Vec<u8> {
    let mut out = Vec::new();
    for item in saved.split(',') {
        if out.len() >= cap {
            break;
        }
        let name = item.trim_matches(' ');
        if name.is_empty() {
            continue;
        }
        if name == EMPTY_KEY {
            out.push(NONE);
            continue;
        }
        if let Some(b) = Button::ALL.iter().find(|b| !placed[**b as usize] && b.key() == name) {
            placed[*b as usize] = true;
            out.push(*b as u8);
        }
    }
    out
}

#[derive(Clone, Debug, PartialEq)]
pub struct Layout {
    /// The grid, [`NONE`] where it is empty.
    pub slots: [u8; SLOT_COUNT],
    /// The buttons that are not in the grid.
    pub hidden: Vec<u8>,
}

impl Layout {
    /// From the [quickpanel] keys, `get` answering "" for a missing one.
    pub fn load(version: i64, get: impl Fn(&str) -> String) -> Layout {
        let grid = if version < 4 { SLOT_VISIBLE } else { SLOT_COUNT };
        let mut placed = [false; COUNT];

        let mut line = parse_list(&get("order"), LIST_SPLIT, &mut placed);
        if version >= 4 {
            let more = parse_list(&get("order_more"), SLOT_COUNT - line.len(), &mut placed);
            line.extend(more);
        }
        let mut hidden = parse_list(&get("hidden"), COUNT, &mut placed);
        let cap = COUNT - hidden.len();
        hidden.extend(parse_list(&get("hidden_more"), cap, &mut placed));
        // An empty place means nothing among the ones left out.
        hidden.retain(|b| *b != NONE);

        // Anything the file did not mention goes into the panel -- a control
        // nobody has decided about is better offered than hidden -- except
        // crossfade, which the migration takes out, and the buttons that
        // arrived into a panel already holding eight, which wait among the
        // unused ones.
        for b in Button::ALL {
            if placed[b as usize] {
                continue;
            }
            let waits = matches!(
                b,
                Button::Dlna
                    | Button::SleepMusic
                    | Button::SleepAudiobook
                    | Button::SleepPodcast
                    | Button::WifiTransfer
                    | Button::Gapless
            );
            if (version < 2 && b == Button::Fade) || waits {
                hidden.push(b as u8);
            } else {
                line.push(b as u8);
            }
        }

        if version < 2 {
            // Crossfade out, SonixLink into the place it held; by name, since
            // the saved order is the user's.
            if let Some(i) = line.iter().position(|b| *b == Button::Fade as u8) {
                line[i] = Button::Sonixlink as u8;
                hidden.push(Button::Fade as u8);
                // SonixLink was appended above as an unmentioned button.
                if let Some(j) = line[i + 1..].iter().position(|b| *b == Button::Sonixlink as u8) {
                    line.remove(i + 1 + j);
                }
            }
        }

        // Into the grid: a copy from version 3 on, the pour below it.
        let mut slots = [NONE; SLOT_COUNT];
        for (s, b) in slots.iter_mut().zip(line.iter().take(grid)) {
            *s = *b;
        }
        // Whatever did not fit, which only the buttons appended above can be.
        hidden.extend(line.iter().skip(grid).filter(|b| **b < NONE));
        Layout { slots, hidden }
    }

    /// The four list keys; the caller writes the version and saves.
    pub fn save(&self, mut set: impl FnMut(&str, &str)) {
        // Up to the last button: trailing empty places read back the same.
        let last = self.slots.iter().rposition(|b| *b < NONE).map_or(0, |i| i + 1);
        let head = last.min(LIST_SPLIT);
        set("order", &write_list(&self.slots[..head]));
        set("order_more", &write_list(&self.slots[head..last]));
        let head = self.hidden.len().min(LIST_SPLIT);
        set("hidden", &write_list(&self.hidden[..head]));
        set("hidden_more", &write_list(&self.hidden[head..]));
    }

    pub fn in_use_count(&self) -> usize {
        self.slots.iter().filter(|b| **b < NONE).count()
    }

    pub fn in_use_at(&self, position: usize) -> Option<Button> {
        self.slots.iter().filter(|b| **b < NONE).nth(position).and_then(|b| Button::from_u8(*b))
    }

    pub fn hidden_at(&self, position: usize) -> Option<Button> {
        self.hidden.get(position).and_then(|b| Button::from_u8(*b))
    }

    /// The buttons in the panel without `button`, in order, no gaps.
    fn in_use_without(&self, button: Button) -> Vec<u8> {
        self.slots.iter().copied().filter(|b| *b < NONE && *b != button as u8).collect()
    }

    fn set_slots(&mut self, list: &[u8]) {
        for (i, s) in self.slots.iter_mut().enumerate() {
            *s = list.get(i).copied().unwrap_or(NONE);
        }
    }

    fn hidden_insert(&mut self, button: u8, position: usize) {
        let at = position.min(self.hidden.len());
        self.hidden.insert(at, button);
    }

    /// Puts `button` at `position` among the ones in the panel, closing the
    /// gaps; one too many pushes the last to the top of the ones left out.
    pub fn move_in_use(&mut self, button: Button, position: usize) {
        let mut list = self.in_use_without(button);
        self.hidden.retain(|b| *b != button as u8);
        let at = position.min(list.len());
        list.insert(at, button as u8);
        if list.len() > SLOT_COUNT {
            let last = list.pop().unwrap_or(NONE);
            self.hidden_insert(last, 0);
        }
        self.set_slots(&list);
    }

    /// Puts `button` at `position` among the ones left out.
    pub fn move_hidden(&mut self, button: Button, position: usize) {
        let list = self.in_use_without(button);
        self.set_slots(&list);
        self.hidden.retain(|b| *b != button as u8);
        self.hidden_insert(button as u8, position);
    }
}

fn write_list(items: &[u8]) -> String {
    items
        .iter()
        .map(|b| Button::from_u8(*b).map_or(EMPTY_KEY, Button::key))
        .collect::<Vec<_>>()
        .join(",")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn load(version: i64, keys: &[(&str, &str)]) -> Layout {
        let m: HashMap<&str, &str> = keys.iter().copied().collect();
        Layout::load(version, |k| m.get(k).copied().unwrap_or("").to_owned())
    }

    fn every_button_once(l: &Layout) {
        let mut seen = [0; COUNT];
        for b in l.slots.iter().chain(l.hidden.iter()).filter(|b| **b < NONE) {
            seen[*b as usize] += 1;
        }
        assert!(seen.iter().all(|n| *n == 1), "{l:?}");
    }

    #[test]
    fn fresh_install() {
        let l = load(1, &[]);
        every_button_once(&l);
        // v1: crossfade out, SonixLink was appended in the pour.
        let names: Vec<_> = (0..l.in_use_count()).map(|i| l.in_use_at(i).unwrap()).collect();
        assert_eq!(
            names,
            [Button::Wifi, Button::Bluetooth, Button::Airplay, Button::Mseb, Button::Eq, Button::Gain, Button::Lineout, Button::Sonixlink]
        );
        assert!(l.hidden.contains(&(Button::Peq as u8)));
        assert!(l.hidden.contains(&(Button::Fade as u8)));
    }

    #[test]
    fn v1_fade_becomes_sonixlink_in_place() {
        let l = load(1, &[("order", "fade,wifi")]);
        every_button_once(&l);
        assert_eq!(l.slots[0], Button::Sonixlink as u8);
        assert_eq!(l.slots[1], Button::Wifi as u8);
        assert!(l.hidden.contains(&(Button::Fade as u8)));
    }

    #[test]
    fn v4_round_trip_keeps_gaps() {
        let l = load(4, &[("order", "wifi,-,eq,bogus, mseb ,wifi"), ("order_more", "peq"), ("hidden", "dlna")]);
        every_button_once(&l);
        assert_eq!(&l.slots[..5], &[Button::Wifi as u8, NONE, Button::Eq as u8, Button::Mseb as u8, Button::Peq as u8]);
        let mut saved = HashMap::new();
        l.save(|k, v| {
            saved.insert(k.to_owned(), v.to_owned());
        });
        let again = Layout::load(VERSION, |k| saved.get(k).cloned().unwrap_or_default());
        assert_eq!(again, l);
    }

    #[test]
    fn moves() {
        let mut l = load(4, &[]);
        let n = l.in_use_count();
        l.move_in_use(Button::Dlna, 0);
        assert_eq!(l.in_use_at(0), Some(Button::Dlna));
        assert_eq!(l.in_use_count(), n + 1);
        l.move_hidden(Button::Dlna, 99);
        assert_eq!(l.hidden.last(), Some(&(Button::Dlna as u8)));
        for b in Button::ALL {
            l.move_in_use(b, 0);
        }
        every_button_once(&l);
        assert_eq!(l.in_use_count(), SLOT_COUNT);
    }
}
