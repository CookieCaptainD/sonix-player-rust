//! Parametric presets: text files in the Equalizer APO format AutoEq
//! publishes for every headphone ("ParametricEQ.txt"), so a file from AutoEq,
//! Equalizer APO or REW loads as it is, and one saved here opens in any of
//! them:
//!
//! ```text
//!     Preamp: -6.2 dB
//!     Filter 1: ON LSC Fc 105 Hz Gain 6.5 dB Q 0.70
//!     Filter 2: ON PK Fc 162 Hz Gain -2.8 dB Q 0.60
//! ```
//!
//! They live in `<card>/PEQ`, a folder the user can see. Presets of the older
//! format in `<card>/.local/peq` are rewritten the first time the card is seen.
//! What APO has and this chain does not (band-pass, notch, all-pass, more than
//! ten filters, a curve per channel) is left out and counted.

use super::*;

static DIRS: Mutex<(String, String)> = Mutex::new((String::new(), String::new())); // (PEQ, legacy)

/// APO's LP/HP and shelves written without a Q get the Butterworth 0.71.
const APO_Q_DEFAULT: f64 = 0.71;
/// A folder of AutoEq downloads can be long.
const LIST_MAX: usize = 512;

/// "-6.2" from tenths, without a locale's decimal comma: APO reads a point.
fn tenths_text(tenths: i32) -> String {
    let a = tenths.unsigned_abs();
    format!("{}{}.{}", if tenths < 0 { "-" } else { "" }, a / 10, a % 10)
}

fn apo_type_name(kind: i32) -> &'static str {
    match kind {
        PEQ_TYPE_LOWSHELF => "LSC",
        PEQ_TYPE_HIGHSHELF => "HSC",
        PEQ_TYPE_LOWPASS => "LPQ",
        PEQ_TYPE_HIGHPASS => "HPQ",
        _ => "PK",
    }
}

pub(crate) fn write_apo(path: &str, bands: &[PeqBand; PEQ_BANDS], preamp_tenths: i32) -> bool {
    let mut text = format!("Preamp: {} dB\n", tenths_text(preamp_tenths));
    for (i, b) in bands.iter().enumerate() {
        text += &format!("Filter {}: {} {} Fc {} Hz", i + 1, if b.on { "ON" } else { "OFF" }, apo_type_name(b.kind), b.freq);
        // APO's LPQ and HPQ have no gain; writing one would not load back.
        if b.kind != PEQ_TYPE_LOWPASS && b.kind != PEQ_TYPE_HIGHPASS {
            text += &format!(" Gain {} dB", tenths_text(b.gain_tenths));
        }
        text += &format!(" Q {}.{:02}\n", b.q_cent / 100, b.q_cent % 100);
    }
    match std::fs::write(path, text) {
        Ok(()) => true,
        Err(e) => {
            crate::log_err!("peq: cannot write '{path}': {e}");
            false
        }
    }
}

/// APO's filter names, and what each becomes here.
fn apo_type(name: &str) -> Option<i32> {
    const TYPES: [(&str, i32); 11] = [
        ("PK", PEQ_TYPE_PEAK),
        ("PEQ", PEQ_TYPE_PEAK),
        ("MODAL", PEQ_TYPE_PEAK),
        ("LSC", PEQ_TYPE_LOWSHELF),
        ("LS", PEQ_TYPE_LOWSHELF),
        ("HSC", PEQ_TYPE_HIGHSHELF),
        ("HS", PEQ_TYPE_HIGHSHELF),
        ("LP", PEQ_TYPE_LOWPASS),
        ("LPQ", PEQ_TYPE_LOWPASS),
        ("HP", PEQ_TYPE_HIGHPASS),
        ("HPQ", PEQ_TYPE_HIGHPASS),
    ];
    TYPES.iter().find(|(n, _)| n.eq_ignore_ascii_case(name)).map(|(_, t)| *t)
}

fn round_scaled(v: f64, scale: f64) -> i32 {
    let v = v * scale;
    (if v >= 0.0 { v + 0.5 } else { v - 0.5 }) as i32
}

/// strtod: the leading number of a word, if there is one.
fn number(word: Option<&str>) -> Option<f64> {
    let w = word?;
    let end = w
        .char_indices()
        .take_while(|&(i, c)| c.is_ascii_digit() || c == '.' || ((c == '-' || c == '+') && i == 0) || c == 'e' || c == 'E')
        .count();
    (1..=end).rev().find_map(|n| w[..n].parse::<f64>().ok())
}

enum Filter {
    Ok(PeqBand),
    Unusable, // a shape this chain does not have, or no frequency
    Empty,    // REW's "None": a slot with no filter in it
}

/// One "Filter N: ON PK Fc 105 Hz Gain -2.8 dB Q 0.70", after the colon.
fn parse_filter(rest: &str) -> Filter {
    let mut words = rest.split_whitespace();
    let Some(mut word) = words.next() else { return Filter::Empty };
    let on = !word.eq_ignore_ascii_case("OFF");
    if word.eq_ignore_ascii_case("ON") || word.eq_ignore_ascii_case("OFF") {
        match words.next() {
            Some(w) => word = w,
            None => return Filter::Empty,
        }
    }
    if word.eq_ignore_ascii_case("None") {
        return Filter::Empty;
    }
    let Some(kind) = apo_type(word) else { return Filter::Unusable };
    let (mut fc, mut gain, mut q) = (None, 0.0, APO_Q_DEFAULT);
    while let Some(w) = words.next() {
        if w.eq_ignore_ascii_case("Fc") {
            if let Some(v) = number(words.next()) {
                fc = Some(v);
            }
        } else if w.eq_ignore_ascii_case("Gain") {
            if let Some(v) = number(words.next()) {
                gain = v;
            }
        } else if w.eq_ignore_ascii_case("Q") {
            if let Some(v) = number(words.next()) {
                q = v;
            }
        } else if w.eq_ignore_ascii_case("BW") {
            // "BW Oct 1.5": the width in octaves, Q said another way.
            if words.next().is_some_and(|u| u.eq_ignore_ascii_case("Oct")) {
                if let Some(v) = number(words.next()).filter(|&v| v > 0.0) {
                    let n = 2f64.powf(v);
                    q = n.sqrt() / (n - 1.0);
                }
            }
        }
    }
    let Some(fc) = fc else { return Filter::Unusable };
    Filter::Ok(
        PeqBand {
            on,
            kind,
            freq: round_scaled(fc, 1.0),
            gain_tenths: round_scaled(gain, 10.0),
            q_cent: round_scaled(q, 100.0),
        }
        .clamped(),
    )
}

/// An APO file: the bands (unnamed ones at their defaults), the preamp, and
/// how many filters could not come along. `None` when unreadable or without
/// a usable filter.
pub(crate) fn read_apo(path: &str) -> Option<([PeqBand; PEQ_BANDS], i32, u32)> {
    let text = std::fs::read(path).ok()?;
    let text = String::from_utf8_lossy(&text);
    let mut bands: [PeqBand; PEQ_BANDS] = std::array::from_fn(PeqBand::default_for);
    let (mut preamp, mut ignored, mut count) = (0, 0u32, 0usize);
    for (n, line) in text.lines().enumerate() {
        // Notepad's byte order mark would hide the first "Preamp".
        let line = if n == 0 { line.trim_start_matches('\u{feff}') } else { line };
        let line = line.trim_start_matches([' ', '\t']);
        if line.starts_with('#') || line.is_empty() {
            continue;
        }
        let Some((key, rest)) = line.split_once(':') else { continue };
        let k = key.as_bytes();
        if key.eq_ignore_ascii_case("Preamp") {
            if let Some(db) = number(rest.split_whitespace().next()) {
                preamp = round_scaled(db, 10.0).clamp(PEQ_PREAMP_MIN_TENTHS, PEQ_PREAMP_MAX_TENTHS);
            }
        } else if k.len() >= 7 && k[..7].eq_ignore_ascii_case(b"Channel") {
            // A curve for one channel; this chain has one for both, the first.
            if count > 0 {
                break;
            }
        } else if k.len() >= 6 && k[..6].eq_ignore_ascii_case(b"Filter") {
            match parse_filter(rest) {
                Filter::Empty => {}
                Filter::Unusable => ignored += 1,
                Filter::Ok(b) if count < PEQ_BANDS => {
                    bands[count] = b;
                    count += 1;
                }
                Filter::Ok(_) => ignored += 1,
            }
        }
    }
    (count > 0).then_some((bands, preamp, ignored))
}

/// The .ini of the presets from before the APO format.
fn read_legacy(path: &str) -> Option<([PeqBand; PEQ_BANDS], i32)> {
    let text = std::fs::read(path).ok()?;
    let mut bands: [PeqBand; PEQ_BANDS] = std::array::from_fn(PeqBand::default_for);
    let mut preamp = 0;
    for line in String::from_utf8_lossy(&text).lines() {
        if let Some(v) = line.strip_prefix("preamp=").and_then(crate::core::utils::strtoll) {
            preamp = (v as i32).clamp(PEQ_PREAMP_MIN_TENTHS, PEQ_PREAMP_MAX_TENTHS);
            continue;
        }
        // b%d=%d,%d,%d,%d,%d
        let Some((i, rest)) = line.strip_prefix('b').and_then(|r| r.split_once('=')) else { continue };
        let Some(i) = crate::core::utils::strtoll(i).filter(|&i| (0..PEQ_BANDS as i64).contains(&i)) else { continue };
        let f: Vec<i64> = rest.split(',').map_while(crate::core::utils::strtoll).collect();
        if f.len() >= 5 {
            bands[i as usize] = PeqBand {
                on: f[0] != 0,
                kind: f[1] as i32,
                freq: f[2] as i32,
                gain_tenths: f[3] as i32,
                q_cent: f[4] as i32,
            }
            .clamped();
        }
    }
    Some((bands, preamp))
}

/// Rewrites every preset left in the legacy folder into the new one. The old
/// file is renamed, not deleted, and a preset already there under the same
/// name is left alone.
fn migrate_legacy(dir: &str, legacy: &str) {
    for name in names_in(legacy, ".ini", false, usize::MAX, false) {
        let from = format!("{legacy}/{name}.ini");
        let to = format!("{dir}/{name}.txt");
        let Some((bands, preamp)) = read_legacy(&from) else { continue };
        let _ = std::fs::create_dir(dir);
        if !std::path::Path::new(&to).exists() && !write_apo(&to, &bands, preamp) {
            continue;
        }
        let _ = std::fs::rename(&from, format!("{from}.migrated"));
        crate::log_err!("peq: preset '{name}.ini' moved to {to}");
    }
}

/// The card's root is known: presets in `<card>/PEQ`, and the old ones moved.
pub fn presets_set_dir(sd_root: &str) {
    let (dir, legacy) =
        if sd_root.is_empty() { (String::new(), String::new()) } else { (format!("{sd_root}/PEQ"), format!("{sd_root}/.local/peq")) };
    *DIRS.lock().unwrap_or_else(|e| e.into_inner()) = (dir.clone(), legacy.clone());
    if !dir.is_empty() {
        migrate_legacy(&dir, &legacy);
    }
}

fn preset_path(name: &str) -> Option<(String, String)> {
    let dir = DIRS.lock().unwrap_or_else(|e| e.into_inner()).0.clone();
    (!dir.is_empty() && name_is_usable(name)).then(|| (format!("{dir}/{name}.txt"), dir))
}

pub fn preset_save(name: &str) -> bool {
    let Some((path, dir)) = preset_path(name) else { return false };
    let _ = std::fs::create_dir(dir);
    let s = settings().clone();
    write_apo(&path, &s.peq, s.peq_preamp_tenths)
}

/// Replaces the whole chain: the file's filters in order from the first band,
/// the rest off, and its preamp. `Some(ignored)` with the filters that could
/// not come along; `None`, changing nothing, when unreadable or unusable.
pub fn preset_load(name: &str) -> Option<u32> {
    let (path, _) = preset_path(name)?;
    let (bands, preamp, ignored) = read_apo(&path)?;
    {
        let mut s = settings();
        s.peq = bands;
        s.peq_preamp_tenths = preamp;
    }
    // Into the config with one write to the card at the end.
    let mut c = config::main();
    for (i, b) in bands.iter().enumerate() {
        peq::store_band(&mut c, i, b);
    }
    c.set_int("peq", "preamp", preamp as i64);
    c.save();
    bump();
    Some(ignored)
}

pub fn preset_delete(name: &str) -> bool {
    preset_path(name).is_some_and(|(p, _)| std::fs::remove_file(p).is_ok())
}

/// Alphabetical: a folder of AutoEq downloads is a list of headphone names.
pub fn preset_names() -> Vec<String> {
    let dir = DIRS.lock().unwrap_or_else(|e| e.into_inner()).0.clone();
    if dir.is_empty() {
        return Vec::new();
    }
    names_in(&dir, ".txt", true, LIST_MAX, true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn autoeq_file_round_trip() {
        let p = std::env::temp_dir().join(format!("sonix-apo-{}.txt", std::process::id()));
        let path = p.to_str().unwrap();
        std::fs::write(
            path,
            "\u{feff}Preamp: -6.2 dB\nFilter 1: ON LSC Fc 105 Hz Gain 6.5 dB Q 0.70\n\
             Filter 2: ON PK Fc 162 Hz Gain -2.8 dB Q 0.60\nFilter 3: ON BP Fc 1000 Hz\n\
             Filter 4: None\nFilter 5: OFF HP Fc 20 Hz\nFilter 6: ON PK Fc 3000 Hz Gain 2 dB BW Oct 1\n",
        )
        .unwrap();
        let (bands, preamp, ignored) = read_apo(path).unwrap();
        assert_eq!((preamp, ignored), (-62, 1));
        assert_eq!(bands[0], PeqBand { on: true, kind: PEQ_TYPE_LOWSHELF, freq: 105, gain_tenths: 65, q_cent: 70 });
        assert_eq!(bands[1].gain_tenths, -28);
        assert_eq!((bands[2].on, bands[2].kind, bands[2].q_cent), (false, PEQ_TYPE_HIGHPASS, 71));
        assert_eq!(bands[3].q_cent, 141); // one octave
        assert_eq!(bands[4], PeqBand::default_for(4));

        assert!(write_apo(path, &bands, -62));
        let text = std::fs::read_to_string(path).unwrap();
        assert!(text.starts_with("Preamp: -6.2 dB\nFilter 1: ON LSC Fc 105 Hz Gain 6.5 dB Q 0.70\n"));
        assert!(text.contains("Filter 3: OFF HPQ Fc 20 Hz Q 0.71\n"));
        let (again, pre, _) = read_apo(path).unwrap();
        assert_eq!((again[..4].to_vec(), pre), (bands[..4].to_vec(), -62));
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn numbers_and_text() {
        assert_eq!(number(Some("-6.2")), Some(-6.2));
        assert_eq!(number(Some("105Hz")), Some(105.0));
        assert_eq!(number(Some("x")), None);
        assert_eq!(tenths_text(-62), "-6.2");
        assert_eq!(tenths_text(5), "0.5");
    }
}
