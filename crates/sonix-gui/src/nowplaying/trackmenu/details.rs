//! The details page: everything known about a file (the details half of
//! trackmenu.c).

use super::*;
use sonix_system::audio::{player as audio, replaygain};
use sonix_system::decode::{self, Decoder, Format};
use sonix_system::device::system::storage;
use sonix_system::library::metadata::Metadata;
use sonix_system::streaming::{qobuzcache, tidalcache};

static CARD: Ui<Option<Obj>> = Ui::new(None);
static SCROLL: Ui<Option<Obj>> = Ui::new(None);
/// A specific file (from a library list's menu), or empty: what is playing.
static PATH: UiRef<String> = UiRef::new(String::new());

pub(super) fn set_path(p: &str) {
    PATH.with(|s| *s = p.to_owned());
}

/// A printf-style translation with the conversions the language files use
/// here: `%d`, `%g`, `%.Nf` and `%+.Nf`. `lang::trf` only knows the integer
/// and string ones.
fn cformat(key: &str, args: &[f64]) -> String {
    let t = tr(key);
    let mut out = String::new();
    let mut args = args.iter();
    let mut chars = t.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '%' {
            out.push(c);
            continue;
        }
        if chars.peek() == Some(&'%') {
            chars.next();
            out.push('%');
            continue;
        }
        let plus = chars.next_if_eq(&'+').is_some();
        let mut precision = None;
        if chars.next_if_eq(&'.').is_some() {
            let mut n = 0;
            while let Some(d) = chars.next_if(|c| c.is_ascii_digit()) {
                n = n * 10 + d.to_digit(10).unwrap_or(0) as usize;
            }
            precision = Some(n);
        }
        let v = args.next().copied().unwrap_or(0.0);
        let text = match chars.next() {
            Some('d') | Some('i') => format!("{}", v as i64),
            Some('g') => shortest(v),
            Some('f') => format!("{:.*}", precision.unwrap_or(6), v),
            Some(other) => format!("%{other}"),
            None => String::new(),
        };
        if plus && v >= 0.0 {
            out.push('+');
        }
        out.push_str(&text);
    }
    out
}

/// C's `%g` for the values seen here: six significant digits, no trailing
/// zeros (44.1, 48, 352.8).
fn shortest(v: f64) -> String {
    if v == 0.0 {
        return "0".into();
    }
    let digits = (5 - v.abs().log10().floor() as i32).max(0) as usize;
    let s = format!("{v:.digits$}");
    if s.contains('.') {
        s.trim_end_matches('0').trim_end_matches('.').to_owned()
    } else {
        s
    }
}

fn add_row(name: &str, value: &str) {
    if value.is_empty() {
        return; // an empty field is noise, not information
    }
    let row = Obj::new_obj(CARD.obj());
    row.size(lv::pct(100), SIZE_CONTENT);
    row.style_bg_opa(OPA_TRANSP, 0);
    row.style_border_width(0, 0);
    row.style_pad_all(0, 0);
    row.style_pad_gap(2, 0);
    row.scrollable(false);
    // Presses over the text climb to the scroll surface, where the swipes start.
    row.event_bubble(true);
    row.flex_flow(LV_FLEX_FLOW_COLUMN);

    let n = Obj::label(row);
    n.text(&tr(name));
    n.add_style(&STYLE_TEXT_DIM, 0);
    n.style_text_font(font::ui18(), 0);

    let v = Obj::label(row);
    v.text(value);
    v.long_mode(LV_LABEL_LONG_MODE_WRAP);
    v.width(lv::pct(100));
    v.add_style(&STYLE_TEXT, 0);
    v.style_text_font(font::ui24(), 0);
}

/// The path as on the card: the mount point says nothing.
fn card_path(file: &str) -> &str {
    const ROOTS: [&str; 3] = ["/mnt/sd_0", "/data/mnt/sd_0", "/usr/data/mnt/sd_0"];
    let mounted = storage::sd_root();
    for root in mounted.as_deref().into_iter().chain(ROOTS) {
        if !root.is_empty() {
            if let Some(rest) = file.strip_prefix(root).and_then(|r| r.strip_prefix('/')) {
                return rest;
            }
        }
    }
    file
}

fn add_gain(name: &str, gain_db: f32, peak: f32) {
    let text = if peak > 0.0 {
        cformat("trackmenu_rg_gain_peak", &[gain_db as f64, peak as f64])
    } else {
        format!("{:+.2} dB", gain_db)
    };
    add_row(name, &text);
}

fn file_size(path: &str) -> Option<u64> {
    std::fs::metadata(path).ok().map(|m| m.len()).filter(|n| *n > 0)
}

fn streamed(file: &str) -> bool {
    qobuzcache::owns(file) || tidalcache::owns(file)
}

/// What the decoder reports and the file declares, gathered once.
struct Format_ {
    bits: u32,
    sample_rate: f64,
    channels: u32,
    duration: f64,
    codec: String,
    kbps: u32,
    lossy: bool,
}

/// The common tail of both variants: tags, format, size, path. `playing`
/// adds what the player applies right now.
fn fill(file: &str, tags: &Metadata, f: &Format_, playing: bool) {
    let name = file.rsplit('/').next().unwrap_or(file);
    add_row("trackmenu_title", if tags.title.is_empty() { name } else { &tags.title });
    add_row("trackmenu_artist", &tags.artist);
    add_row("trackmenu_album_artist", &tags.album_artist);
    add_row("trackmenu_album", &tags.album);
    add_row("genre", &tags.genre);
    for (key, n) in [("trackmenu_year", tags.year), ("track", tags.track_number), ("trackmenu_disc_number", tags.disc_number)] {
        if n > 0 {
            add_row(key, &n.to_string());
        }
    }

    // A lossy file is described by its bitrate: bits and kHz belong to the PCM
    // leaving the decoder, the same for 96 and 320 kbps.
    if f.lossy {
        let text = match (f.kbps, f.codec.is_empty()) {
            (0, _) => f.codec.clone(),
            (k, true) => format!("{k} kbps"),
            (k, false) => format!("{k} kbps {}", f.codec),
        };
        add_row("trackmenu_format", &text);
    } else if f.sample_rate > 0.0 {
        let bits = if f.bits > 0 { f.bits } else { 16 };
        let text = cformat("trackmenu_bit_khz_channels", &[bits as f64, f.sample_rate / 1000.0, f.channels as f64]);
        add_row("trackmenu_format", &text);
    }

    // How dense a local lossless file is; a streamed one may be half there.
    if !f.lossy && !streamed(file) && f.duration > 0.5 {
        if let Some(size) = file_size(file) {
            add_row("trackmenu_bitrate", &format!("{} kbps", (size as f64 * 8.0 / f.duration / 1000.0 + 0.5) as i64));
        }
    }

    if tags.has_track_gain {
        add_gain("trackmenu_rg_track", tags.track_gain_db, tags.track_peak);
    }
    if tags.has_album_gain {
        add_gain("trackmenu_rg_album", tags.album_gain_db, tags.album_peak);
    }
    // The applied figure: the mode's pick, lowered against clipping, capped.
    if playing && (tags.has_track_gain || tags.has_album_gain) {
        if replaygain::mode() == replaygain::Mode::Off {
            add_row("trackmenu_rg_applied", &tr("trackmenu_rg_off"));
        } else {
            add_row("trackmenu_rg_applied", &format!("{:+.2} dB", replaygain::current_db()));
        }
    }

    // No size for a streamed track: the cache file may still be downloading.
    if !streamed(file) {
        if let Ok(m) = std::fs::metadata(file) {
            add_row("trackmenu_size", &format!("{:.1} MB", m.len() as f64 / (1024.0 * 1024.0)));
        }
    }

    // The source service instead of a cache path nobody chose.
    if qobuzcache::owns(file) {
        add_row("trackmenu_source", "qobuz");
    } else if tidalcache::owns(file) {
        add_row("trackmenu_source", "tidal");
    } else {
        add_row("trackmenu_file", card_path(file));
    }
}

/// The real average for a lossy file that declares no bitrate.
fn average_kbps(path: &str, duration: f64) -> u32 {
    file_size(path).map_or(0, |s| (s as f64 * 8.0 / duration / 1000.0 + 0.5) as u32)
}

fn rebuild() {
    CARD.obj().clean();
    let path = PATH.with(|p| p.clone());
    if !path.is_empty() {
        // A library track: tags from the file, format from the decoder's
        // header (opened and closed without decoding).
        let tags = metadata::read(&path);
        let format = decode::detect(&path);
        let mut f = Format_ { bits: 0, sample_rate: 0.0, channels: 0, duration: 0.0, codec: String::new(), kbps: 0, lossy: false };
        if let Some(d) = (format != Format::Unknown).then(|| Decoder::open_info(&path, format)).flatten() {
            f.bits = d.source_bits();
            f.channels = d.channels();
            f.sample_rate = d.sample_rate() as f64;
            f.codec = d.codec_name().to_owned();
            f.kbps = d.bitrate_kbps();
            f.lossy = d.is_lossy();
            let frames = d.total_pcm_frames();
            if f.sample_rate > 0.0 && frames > 0 {
                f.duration = frames as f64 / f.sample_rate;
            }
        }
        if f.lossy && f.kbps == 0 && f.duration > 0.5 {
            f.kbps = average_kbps(&path, f.duration);
        }
        fill(&path, &tags, &f, false);
        return;
    }

    let s = device_state::get();
    if s.current_file.is_empty() {
        add_row("trackmenu_state", &tr("trackmenu_nothing_is_playing"));
        return;
    }
    // The stream as it is actually played.
    let info = audio::stream_info();
    let mut f = Format_ {
        bits: info.bits,
        sample_rate: s.stream_sample_rate as f64,
        channels: s.stream_channels.max(0) as u32,
        duration: s.progress_total_secs,
        codec: info.codec.clone(),
        kbps: info.bitrate_kbps,
        lossy: info.lossy,
    };
    if f.lossy && f.kbps == 0 && !streamed(&s.current_file) && f.duration > 0.5 {
        f.kbps = average_kbps(&s.current_file, f.duration);
    }
    fill(&s.current_file, &s.metadata, &f, true);
}

pub(super) fn build(cfg: &GuiConfig) {
    let screen = screens::DETAILS.obj();
    screen.add_style(&STYLE_SCREEN, 0);
    settingsrow::title(screen, cfg, "details");
    let top = settingsrow::content_top(cfg);

    let scroll = Obj::new_obj(screen);
    scroll.size(cfg.screen_width, cfg.screen_height - top);
    scroll.align(LV_ALIGN_TOP_LEFT, 0, top);
    scroll.style_bg_opa(OPA_TRANSP, 0);
    scroll.style_border_width(0, 0);
    scroll.style_radius(0, 0);
    scroll.style_pad_hor(cfg.padding, 0);
    scroll.style_pad_ver(0, 0);
    scroll.scroll_dir(LV_DIR_VER);
    SCROLL.set(Some(scroll));

    let card = Obj::new_obj(scroll);
    card.width(lv::pct(100));
    card.height(SIZE_CONTENT);
    card.add_style(&STYLE_CARD, 0);
    card.style_radius(12, 0);
    card.style_border_width(0, 0);
    card.style_shadow_width(0, 0);
    card.style_pad_all(18, 0);
    card.style_pad_gap(14, 0);
    card.scrollable(false);
    card.event_bubble(true);
    card.flex_flow(LV_FLEX_FLOW_COLUMN);
    CARD.set(Some(card));

    // Not the player-sheet drag: the page is opened from the player, so
    // dragging it back into the player meant two things at once.
    switcher::attach_back_gesture(Some(scroll));
    screen.on(LV_EVENT_SCREEN_LOADED, |_| {
        rebuild();
        // Always from the top, after the rebuild sets the content height.
        if let Some(s) = SCROLL.get() {
            s.scroll_to_y(0, false);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn printf_subset() {
        assert_eq!(shortest(44.1), "44.1");
        assert_eq!(shortest(48.0), "48");
        assert_eq!(shortest(352.8), "352.8");
        assert_eq!(shortest(2822.4), "2822.4");
        // Untranslated keys come back as themselves.
        assert_eq!(cformat("%+.2f dB, peak %.3f", &[-6.5, 0.98]), "-6.50 dB, peak 0.980");
        assert_eq!(cformat("%+.2f / %d bit / %g kHz", &[1.25, 24.0, 96.0]), "+1.25 / 24 bit / 96 kHz");
    }

    #[test]
    fn card_paths() {
        assert_eq!(card_path("/mnt/sd_0/Music/a.flac"), "Music/a.flac");
        assert_eq!(card_path("/tmp/a.flac"), "/tmp/a.flac");
    }
}
