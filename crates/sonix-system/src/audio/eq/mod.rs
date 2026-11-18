//! `src/system/audio/eq.c`: the sound settings that run in software on the
//! decoded PCM.
//!
//! * a 10-band graphic equaliser (the stock player's "geq": peaking biquads at
//!   the ISO octave centres, ±12 dB in half-dB steps, three widths);
//! * PEQ, a 10-band parametric equaliser (frequency, gain, Q and shape per
//!   band) in the Equalizer APO form AutoEq publishes ([`apo`]);
//! * MSEB, the stock player's MageSound tuning rebuilt on the same biquads;
//! * soundfield, balance, mono and crossfeed ([`effects`]).
//!
//! The UI thread writes the settings and bumps a version; the audio thread
//! rebuilds its filters when the version it last saw is stale ([`engine`]).
//! Torn reads are harmless: the next buffer rebuilds from the settled values.

pub mod apo;
pub mod effects;
pub mod engine;

use crate::core::config;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::Relaxed};
use std::sync::{Mutex, MutexGuard};

pub use effects::{balance, crossfeed, mono, soundfield};
pub use engine::{auto_headroom_tenths, peq_response_tenths, process, process_s32, response_curve};

pub const BANDS: usize = 10;
pub const GAIN_MIN_DB: i32 = -12;
pub const GAIN_MAX_DB: i32 = 12;
pub const STEP_TENTHS: i32 = 5;

/// How wide each band reaches into its neighbours ([eq] width).
pub const WIDTH_WIDE: i32 = 0;
pub const WIDTH_NORMAL: i32 = 1;
pub const WIDTH_NARROW: i32 = 2;
pub const WIDTHS: i32 = 3;

/// The ISO octave centres every 10-band graphic EQ uses.
pub const BAND_FREQ: [i32; BANDS] = [31, 63, 125, 250, 500, 1000, 2000, 4000, 8000, 16000];

pub const PEQ_BANDS: usize = 10;
pub const PEQ_FREQ_MIN: i32 = 20;
pub const PEQ_FREQ_MAX: i32 = 20000;
/// Tenths of a dB: compensation curves go down to half a decibel.
pub const PEQ_GAIN_MIN_TENTHS: i32 = -150;
pub const PEQ_GAIN_MAX_TENTHS: i32 = 150;
/// Hundredths, 0.10 to 10.00.
pub const PEQ_Q_MIN: i32 = 10;
pub const PEQ_Q_MAX: i32 = 1000;
pub const PEQ_Q_DEFAULT: i32 = 100;
pub const PEQ_PREAMP_MIN_TENTHS: i32 = -150;
pub const PEQ_PREAMP_MAX_TENTHS: i32 = 60;

/// The parametric's shapes, in the order the page shows them.
pub const PEQ_TYPE_PEAK: i32 = 0;
pub const PEQ_TYPE_LOWSHELF: i32 = 1;
pub const PEQ_TYPE_HIGHSHELF: i32 = 2;
pub const PEQ_TYPE_LOWPASS: i32 = 3;
pub const PEQ_TYPE_HIGHPASS: i32 = 4;
pub const PEQ_TYPE_COUNT: i32 = 5;

/// Starting frequencies, spread over octaves so the page reads at a glance.
const PEQ_DEFAULT_FREQ: [i32; PEQ_BANDS] = [31, 62, 125, 250, 500, 1000, 2000, 4000, 8000, 16000];

pub const MSEB_BANDS: usize = 10;
/// How far the sliders travel: 20 (the stock player's), 40 or 100.
pub const MSEB_RANGE_DEFAULT: i32 = 100;
pub const MSEB_VALUE_MIN: i32 = -100;
pub const MSEB_VALUE_MAX: i32 = 100;

/// The stock engine's parameter set (master_temp, bass0, bass1, thickness,
/// vocal, female, male_vocal, female_vocal, instruments, air), as labels.
pub const MSEB_BAND_NAME: [&str; MSEB_BANDS] = [
    "eq_temperature",
    "eq_extended_bass",
    "eq_bass_texture",
    "eq_note_thickness",
    "eq_vocals",
    "eq_female_overtones",
    "eq_male_vocal",
    "eq_female_vocal",
    "eq_instruments",
    "eq_air",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PeqBand {
    pub on: bool,
    pub kind: i32, // PEQ_TYPE_*
    pub freq: i32, // Hz
    pub gain_tenths: i32,
    pub q_cent: i32,
}

impl PeqBand {
    /// Off, peaking, its default frequency, zero gain, Q 1.00.
    pub fn default_for(index: usize) -> PeqBand {
        PeqBand { on: false, kind: PEQ_TYPE_PEAK, freq: PEQ_DEFAULT_FREQ[index], gain_tenths: 0, q_cent: PEQ_Q_DEFAULT }
    }

    fn clamped(mut self) -> PeqBand {
        self.kind = self.kind.clamp(0, PEQ_TYPE_COUNT - 1);
        self.freq = self.freq.clamp(PEQ_FREQ_MIN, PEQ_FREQ_MAX);
        self.gain_tenths = self.gain_tenths.clamp(PEQ_GAIN_MIN_TENTHS, PEQ_GAIN_MAX_TENTHS);
        self.q_cent = self.q_cent.clamp(PEQ_Q_MIN, PEQ_Q_MAX);
        self
    }
}

/// The settings the engine reads when it rebuilds.
#[derive(Clone)]
pub(crate) struct Settings {
    pub band_tenths: [i32; BANDS],
    pub width: i32,
    pub mseb_value: [i32; MSEB_BANDS],
    pub mseb_range: i32,
    pub peq: [PeqBand; PEQ_BANDS],
    pub peq_preamp_tenths: i32,
}

static SETTINGS: Mutex<Settings> = Mutex::new(Settings {
    band_tenths: [0; BANDS],
    width: WIDTH_NORMAL,
    mseb_value: [0; MSEB_BANDS],
    mseb_range: MSEB_RANGE_DEFAULT,
    peq: [PeqBand { on: false, kind: 0, freq: 1000, gain_tenths: 0, q_cent: 100 }; PEQ_BANDS],
    peq_preamp_tenths: 0,
});

pub(crate) static EQ_ENABLED: AtomicBool = AtomicBool::new(false);
pub(crate) static MSEB_ENABLED: AtomicBool = AtomicBool::new(false);
pub(crate) static PEQ_ENABLED: AtomicBool = AtomicBool::new(false);
/// Bumped after every settings change; the engine rebuilds on a new value.
pub(crate) static VERSION: AtomicU32 = AtomicU32::new(1);

/// Where the named presets live, once the card's root is known.
static DIRS: Mutex<PresetDirs> = Mutex::new(PresetDirs { eq: String::new(), mseb: String::new() });
struct PresetDirs {
    eq: String,
    mseb: String,
}

pub(crate) fn settings() -> MutexGuard<'static, Settings> {
    SETTINGS.lock().unwrap_or_else(|e| e.into_inner())
}

fn bump() {
    VERSION.fetch_add(1, Relaxed);
}

/// A gain in tenths of a dB, inside the range and on a step (half away from
/// zero).
fn band_clamp(tenths: i64) -> i32 {
    let t = tenths.clamp(GAIN_MIN_DB as i64 * 10, GAIN_MAX_DB as i64 * 10);
    let half = STEP_TENTHS as i64 / 2;
    let steps = if t >= 0 { (t + half) / STEP_TENTHS as i64 } else { -((-t + half) / STEP_TENTHS as i64) };
    (steps * STEP_TENTHS as i64) as i32
}

/// A band in whole dB, rounded half away from zero.
fn band_whole_db(tenths: i32) -> i32 {
    (if tenths >= 0 { tenths + 5 } else { tenths - 5 }) / 10
}

/// "t<band>" in tenths and "band<band>" in whole dB, so an older build reading
/// the file still finds its own.
fn band_store(c: &mut config::ConfigStore, i: usize, tenths: i32) {
    c.set_int("eq", &format!("band{i}"), band_whole_db(tenths) as i64);
    c.set_int("eq", &format!("t{i}"), tenths as i64);
}

const NO_TENTHS: i64 = 100_000;

/// Loads every setting of the module from the config. Once at boot, before
/// playback can start.
pub fn init() {
    let c = config::main();
    let mut s = settings();
    EQ_ENABLED.store(c.get_int("eq", "enabled", 0) != 0, Relaxed);
    for i in 0..BANDS {
        let mut t = c.get_int("eq", &format!("t{i}"), NO_TENTHS);
        if t == NO_TENTHS {
            t = c.get_int("eq", &format!("band{i}"), 0) * 10;
        }
        s.band_tenths[i] = band_clamp(t);
    }
    let w = c.get_int("eq", "width", WIDTH_NORMAL as i64);
    s.width = if (0..WIDTHS as i64).contains(&w) { w as i32 } else { WIDTH_NORMAL };

    effects::load(&c);

    MSEB_ENABLED.store(c.get_int("mseb", "enabled", 0) != 0, Relaxed);
    let range = c.get_int("mseb", "range", MSEB_RANGE_DEFAULT as i64) as i32;
    s.mseb_range = if [20, 40, 100].contains(&range) { range } else { MSEB_RANGE_DEFAULT };
    for i in 0..MSEB_BANDS {
        s.mseb_value[i] = c.get_int("mseb", &format!("v{i}"), 0).clamp(MSEB_VALUE_MIN as i64, MSEB_VALUE_MAX as i64) as i32;
    }

    PEQ_ENABLED.store(c.get_int("peq", "enabled", 0) != 0, Relaxed);
    s.peq_preamp_tenths = (c.get_int("peq", "preamp", 0) as i32).clamp(PEQ_PREAMP_MIN_TENTHS, PEQ_PREAMP_MAX_TENTHS);
    for i in 0..PEQ_BANDS {
        let d = PeqBand::default_for(i);
        let k = |w: &str| format!("b{i}_{w}");
        s.peq[i] = PeqBand {
            on: c.get_int("peq", &k("on"), 0) != 0,
            kind: c.get_int("peq", &k("type"), d.kind as i64) as i32,
            freq: c.get_int("peq", &k("freq"), d.freq as i64) as i32,
            gain_tenths: c.get_int("peq", &k("gain"), 0) as i32,
            q_cent: c.get_int("peq", &k("q"), d.q_cent as i64) as i32,
        }
        .clamped();
    }
    drop(s);
    bump();
}

/// Sets a config int and saves, without holding the settings lock.
fn save_int(section: &str, key: &str, value: i64) {
    let mut c = config::main();
    c.set_int(section, key, value);
    c.save();
}

// ---------------------------------------------------------------------------
// The graphic equaliser
// ---------------------------------------------------------------------------

/// Saved to config.
pub fn set_enabled(enabled: bool) {
    EQ_ENABLED.store(enabled, Relaxed);
    bump();
    save_int("eq", "enabled", enabled as i64);
}

pub fn enabled() -> bool {
    EQ_ENABLED.load(Relaxed)
}

/// Tenths of a dB, clamped and rounded to the step. Not written to the card:
/// [`save`] does, when a finger lifts.
pub fn set_band_tenths(band: usize, tenths: i32) {
    if band >= BANDS {
        return;
    }
    let t = band_clamp(tenths as i64);
    settings().band_tenths[band] = t;
    bump();
    band_store(&mut config::main(), band, t);
}

pub fn band_tenths(band: usize) -> i32 {
    if band < BANDS {
        settings().band_tenths[band]
    } else {
        0
    }
}

pub fn save() {
    config::main().save();
}

/// Whole dB, clamped, saved.
pub fn set_band(band: usize, gain_db: i32) {
    set_band_tenths(band, gain_db * 10);
    save();
}

/// Saved to config.
pub fn set_width(width: i32) {
    if !(0..WIDTHS).contains(&width) {
        return;
    }
    settings().width = width;
    bump();
    save_int("eq", "width", width as i64);
}

pub fn width() -> i32 {
    settings().width
}

/// Every band back to 0 dB.
pub fn reset() {
    for i in 0..BANDS {
        set_band(i, 0);
    }
}

/// A ready-made curve: whole dB per band, in the order of [`BAND_FREQ`].
pub struct Preset {
    pub name: &'static str,
    pub gain_db: [i32; BANDS],
}

pub const DEFAULT_PRESETS: &[Preset] = &[
    Preset { name: "eq_flat", gain_db: [0, 0, 0, 0, 0, 0, 0, 0, 0, 0] },
    Preset { name: "eq_rock", gain_db: [5, 4, 2, -1, -2, 0, 3, 4, 5, 5] },
    Preset { name: "eq_pop", gain_db: [-1, 0, 2, 4, 4, 2, 0, -1, -1, -1] },
    Preset { name: "eq_jazz", gain_db: [3, 2, 1, 2, -1, -1, 0, 1, 2, 3] },
    Preset { name: "eq_classical", gain_db: [4, 3, 2, 0, -1, -1, 0, 2, 3, 4] },
    Preset { name: "eq_dance", gain_db: [6, 5, 3, 0, -1, -2, 1, 3, 4, 4] },
    Preset { name: "eq_bass", gain_db: [7, 6, 4, 2, 0, 0, 0, 0, 0, 0] },
    Preset { name: "eq_treble", gain_db: [0, 0, 0, 0, 0, 1, 3, 5, 6, 7] },
    Preset { name: "eq_vocal", gain_db: [-2, -2, -1, 2, 4, 4, 3, 1, 0, -1] },
    Preset { name: "eq_acoustic", gain_db: [4, 3, 1, 0, 1, 1, 2, 3, 3, 2] },
];

pub fn apply_preset(p: &Preset) {
    for (i, &g) in p.gain_db.iter().enumerate() {
        set_band(i, g);
    }
}

/// A preset name that can be a file name: not empty, at most 100 bytes, none
/// of the characters FAT refuses.
pub(crate) fn name_is_usable(name: &str) -> bool {
    !name.is_empty() && name.len() <= 100 && !name.contains(['/', '\\', ':', '*', '?', '"', '<', '>', '|'])
}

/// Creates a directory and the .local above it: a single-level mkdir worked
/// only because something else happened to create .local first.
pub(crate) fn mkdir_with_parent(dir: &str) {
    if let Some(i) = dir.rfind('/').filter(|&i| i > 0) {
        let _ = std::fs::create_dir(&dir[..i]);
    }
    let _ = std::fs::create_dir(dir);
}

/// The names of the `.ext` files in `dir`, without the extension; `sorted`
/// alphabetically ignoring case, else in the directory's order.
pub(crate) fn names_in(dir: &str, ext: &str, skip_hidden: bool, max: usize, sorted: bool) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .map(|rd| {
            rd.flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .filter(|n| n.len() >= ext.len() + 1 && n[n.len() - ext.len()..].eq_ignore_ascii_case(ext))
                .filter(|n| !(skip_hidden && n.starts_with('.')))
                .map(|n| n[..n.len() - ext.len()].to_owned())
                .take(max)
                .collect()
        })
        .unwrap_or_default();
    if sorted {
        names.sort_by_key(|n| n.to_ascii_lowercase());
    }
    names
}

/// The user's own presets, one file each in `<card>/.local/eq`.
pub fn presets_set_dir(sd_root: &str) {
    DIRS.lock().unwrap_or_else(|e| e.into_inner()).eq =
        if sd_root.is_empty() { String::new() } else { format!("{sd_root}/.local/eq") };
}

fn eq_preset_path(name: &str) -> Option<String> {
    let dir = DIRS.lock().unwrap_or_else(|e| e.into_inner()).eq.clone();
    (!dir.is_empty() && name_is_usable(name)).then(|| format!("{dir}/{name}.ini"))
}

/// The bands of a preset file in tenths and its width (`None` when it names
/// none): "t<band>" in tenths wins over "b<band>" in whole dB, all an older
/// file has. `None` when unreadable or without a band.
fn preset_read(path: &str) -> Option<([i32; BANDS], Option<i32>)> {
    let text = std::fs::read(path).ok()?;
    let mut tenths = [0; BANDS];
    let mut fine = [false; BANDS];
    let (mut any, mut width) = (false, None);
    for line in String::from_utf8_lossy(&text).lines() {
        if let Some((i, v)) = scan_kv(line, 't') {
            if i < BANDS {
                tenths[i] = band_clamp(v as i64);
                fine[i] = true;
                any = true;
            }
        } else if let Some((i, v)) = scan_kv(line, 'b') {
            if i < BANDS {
                if !fine[i] {
                    tenths[i] = band_clamp(v as i64 * 10);
                }
                any = true;
            }
        } else if let Some(v) = line.strip_prefix("w=") {
            width = crate::core::utils::strtoll(v).map(|v| v as i32);
        }
    }
    any.then_some((tenths, width))
}

/// `sscanf(line, "<p>%d=%d")`.
pub(crate) fn scan_kv(line: &str, prefix: char) -> Option<(usize, i32)> {
    let rest = line.strip_prefix(prefix)?;
    let (k, v) = rest.split_once('=')?;
    let k = crate::core::utils::strtoll(k)?;
    let v = crate::core::utils::strtoll(v)?;
    (k >= 0).then_some((k as usize, v as i32))
}

pub fn preset_save(name: &str) -> bool {
    let Some(path) = eq_preset_path(name) else { return false };
    mkdir_with_parent(&path[..path.rfind('/').unwrap()]);
    let s = settings().clone();
    let mut text = String::from("# equalizer preset\n");
    for (i, &t) in s.band_tenths.iter().enumerate() {
        text += &format!("b{i}={}\n", band_whole_db(t));
    }
    for (i, &t) in s.band_tenths.iter().enumerate() {
        text += &format!("t{i}={t}\n");
    }
    text += &format!("w={}\n", s.width);
    match std::fs::write(&path, text) {
        Ok(()) => true,
        Err(e) => {
            crate::log_err!("eq: cannot write '{path}': {e}");
            false
        }
    }
}

pub fn preset_load(name: &str) -> bool {
    let Some(path) = eq_preset_path(name) else { return false };
    let Some((tenths, width)) = preset_read(&path) else { return false };
    let width = width.filter(|w| (0..WIDTHS).contains(w));
    {
        let mut s = settings();
        s.band_tenths = tenths;
        if let Some(w) = width {
            s.width = w;
        }
    }
    let mut c = config::main();
    for (i, &t) in tenths.iter().enumerate() {
        band_store(&mut c, i, t);
    }
    if let Some(w) = width {
        c.set_int("eq", "width", w as i64);
    }
    bump();
    c.save();
    true
}

pub fn preset_delete(name: &str) -> bool {
    eq_preset_path(name).is_some_and(|p| std::fs::remove_file(p).is_ok())
}

/// The user's presets, in the directory's order.
pub fn preset_names() -> Vec<String> {
    let dir = DIRS.lock().unwrap_or_else(|e| e.into_inner()).eq.clone();
    if dir.is_empty() {
        return Vec::new();
    }
    names_in(&dir, ".ini", false, usize::MAX, false)
}

// ---------------------------------------------------------------------------
// MSEB settings: UI writes, the audio thread rebuilds on the next buffer.
// ---------------------------------------------------------------------------

pub mod mseb {
    use super::*;

    /// Saved to config.
    pub fn set_enabled(enabled: bool) {
        MSEB_ENABLED.store(enabled, Relaxed);
        bump();
        save_int("mseb", "enabled", enabled as i64);
    }

    pub fn enabled() -> bool {
        MSEB_ENABLED.load(Relaxed)
    }

    /// Clamped to the range; NOT saved (see [`save`]).
    pub fn set_value(band: usize, value: i32) {
        if band >= MSEB_BANDS {
            return;
        }
        let mut s = settings();
        let r = s.mseb_range;
        s.mseb_value[band] = value.clamp(-r, r);
        drop(s);
        bump();
    }

    pub fn value(band: usize) -> i32 {
        if band < MSEB_BANDS {
            settings().mseb_value[band]
        } else {
            0
        }
    }

    /// Persists every value; call when a finger lifts.
    pub fn save() {
        let values = settings().mseb_value;
        let mut c = config::main();
        for (i, v) in values.iter().enumerate() {
            c.set_int("mseb", &format!("v{i}"), *v as i64);
        }
        c.save();
    }

    pub fn range() -> i32 {
        settings().mseb_range
    }

    /// 20, 40 or 100; saved, and a narrower range clamps what no longer fits
    /// (or the sliders would show something the engine is not doing).
    pub fn set_range(range: i32) {
        let range = if [20, 40, 100].contains(&range) { range } else { MSEB_RANGE_DEFAULT };
        {
            let mut s = settings();
            s.mseb_range = range;
            for v in &mut s.mseb_value {
                *v = (*v).clamp(-range, range);
            }
        }
        bump();
        config::main().set_int("mseb", "range", range as i64);
        save();
    }

    /// Every characteristic back to flat.
    pub fn reset() {
        settings().mseb_value = [0; MSEB_BANDS];
        bump();
        save();
    }

    /// Named presets, one file each in `<card>/.local/MSEB`.
    pub fn presets_set_dir(sd_root: &str) {
        DIRS.lock().unwrap_or_else(|e| e.into_inner()).mseb =
            if sd_root.is_empty() { String::new() } else { format!("{sd_root}/.local/MSEB") };
    }

    fn preset_path(name: &str) -> Option<String> {
        let dir = DIRS.lock().unwrap_or_else(|e| e.into_inner()).mseb.clone();
        (!dir.is_empty() && name_is_usable(name)).then(|| format!("{dir}/{name}.ini"))
    }

    pub fn preset_save(name: &str) -> bool {
        let Some(path) = preset_path(name) else { return false };
        mkdir_with_parent(&path[..path.rfind('/').unwrap()]); // on demand
        let s = settings().clone();
        let mut text = format!("# MSEB preset\nrange={}\n", s.mseb_range);
        for (i, v) in s.mseb_value.iter().enumerate() {
            text += &format!("v{i}={v}\n");
        }
        match std::fs::write(&path, text) {
            Ok(()) => true,
            Err(e) => {
                crate::log_err!("mseb: cannot write '{path}': {e}");
                false
            }
        }
    }

    /// The preset carries the range it was made at.
    pub fn preset_load(name: &str) -> bool {
        let Some(path) = preset_path(name) else { return false };
        let Ok(text) = std::fs::read(&path) else { return false };
        let mut values = [0; MSEB_BANDS];
        let mut range = range();
        for line in String::from_utf8_lossy(&text).lines() {
            if let Some(v) = line.strip_prefix("range=").and_then(crate::core::utils::strtoll) {
                range = v as i32;
            } else if let Some((i, v)) = scan_kv(line, 'v') {
                if i < MSEB_BANDS {
                    values[i] = v;
                }
            }
        }
        set_range(range);
        for (i, v) in values.iter().enumerate() {
            set_value(i, *v);
        }
        save();
        true
    }

    pub fn preset_delete(name: &str) -> bool {
        preset_path(name).is_some_and(|p| std::fs::remove_file(p).is_ok())
    }

    pub fn preset_names() -> Vec<String> {
        let dir = DIRS.lock().unwrap_or_else(|e| e.into_inner()).mseb.clone();
        if dir.is_empty() {
            return Vec::new();
        }
        names_in(&dir, ".ini", false, usize::MAX, false)
    }
}

// ---------------------------------------------------------------------------
// PEQ settings
// ---------------------------------------------------------------------------

pub mod peq {
    use super::*;

    /// Saved to config.
    pub fn set_enabled(enabled: bool) {
        PEQ_ENABLED.store(enabled, Relaxed);
        bump();
        save_int("peq", "enabled", enabled as i64);
    }

    pub fn enabled() -> bool {
        PEQ_ENABLED.load(Relaxed)
    }

    pub fn band(index: usize) -> Option<PeqBand> {
        (index < PEQ_BANDS).then(|| settings().peq[index])
    }

    /// Into the config, not yet onto the card.
    pub(crate) fn store_band(c: &mut config::ConfigStore, index: usize, b: &PeqBand) {
        let k = |w: &str| format!("b{index}_{w}");
        c.set_int("peq", &k("on"), b.on as i64);
        c.set_int("peq", &k("type"), b.kind as i64);
        c.set_int("peq", &k("freq"), b.freq as i64);
        c.set_int("peq", &k("gain"), b.gain_tenths as i64);
        c.set_int("peq", &k("q"), b.q_cent as i64);
    }

    /// Clamped, saved. The version is bumped after the value: it is what the
    /// audio thread watches.
    pub fn set_band(index: usize, band: PeqBand) {
        if index >= PEQ_BANDS {
            return;
        }
        let b = band.clamped();
        settings().peq[index] = b;
        bump();
        let mut c = config::main();
        store_band(&mut c, index, &b);
        c.save();
    }

    /// Tenths of a dB.
    pub fn preamp() -> i32 {
        settings().peq_preamp_tenths
    }

    pub fn set_preamp(tenths: i32) {
        let t = tenths.clamp(PEQ_PREAMP_MIN_TENTHS, PEQ_PREAMP_MAX_TENTHS);
        settings().peq_preamp_tenths = t;
        bump();
        save_int("peq", "preamp", t as i64);
    }

    /// One band back to its defaults; the pre-gain belongs to the chain.
    pub fn reset_band(index: usize) {
        if index < PEQ_BANDS {
            set_band(index, PeqBand::default_for(index));
        }
    }

    /// Every band off and back to its defaults, pre-gain included.
    pub fn reset() {
        for i in 0..PEQ_BANDS {
            reset_band(i);
        }
        set_preamp(0);
    }

    pub use super::apo::{preset_delete, preset_load, preset_names, preset_save, presets_set_dir};
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn band_steps() {
        assert_eq!(band_clamp(23), 25);
        assert_eq!(band_clamp(22), 20);
        assert_eq!(band_clamp(-23), -25);
        assert_eq!(band_clamp(500), 120);
        assert_eq!(band_whole_db(25), 3);
        assert_eq!(band_whole_db(-25), -3);
        assert_eq!(band_whole_db(-24), -2);
    }

    #[test]
    fn names_and_lines() {
        assert!(name_is_usable("My curve 2"));
        assert!(!name_is_usable("a/b") && !name_is_usable("") && !name_is_usable(&"x".repeat(101)));
        assert_eq!(scan_kv("t3=-25", 't'), Some((3, -25)));
        assert_eq!(scan_kv("b10=4", 'b'), Some((10, 4)));
        assert_eq!(scan_kv("w=1", 't'), None);
    }

    #[test]
    fn preset_file_reading() {
        let p = std::env::temp_dir().join(format!("sonix-eqp-{}.ini", std::process::id()));
        std::fs::write(&p, "# x\nb0=3\nt0=25\nb1=-2\nw=2\n").unwrap();
        let (t, w) = preset_read(p.to_str().unwrap()).unwrap();
        assert_eq!((t[0], t[1], t[2], w), (25, -20, 0, Some(2)));
        std::fs::write(&p, "nothing here\n").unwrap();
        assert!(preset_read(p.to_str().unwrap()).is_none());
        std::fs::remove_file(&p).unwrap();
    }
}
