//! The file browser (browser.c).
//!
//! A windowed list: a widget per file does not fit in ten free megabytes, so
//! ROW_POOL row widgets are built once and re-pointed at entries as the list
//! scrolls. Directories are read on a thread of their own (exFAT on a slow
//! card takes seconds), artwork on the cover loader's.

use crate::library::playlistpage;
use crate::lv::{self, font, sys::*, Event, Obj, Style, Timer, Ui, UiRef, RADIUS_CIRCLE};
use crate::lv::{OPA_COVER, OPA_TRANSP};
use crate::nowplaying::cover::CoverImage;
use crate::nowplaying::{coverloader, player};
use crate::screens;
use crate::settings::musicsettings;
use crate::shell::gui::{self, GuiConfig};
use crate::shell::icons::*;
use crate::shell::theme::{self, STYLE_ACCENT_BG, STYLE_CARD, STYLE_CARD_PRESSED, STYLE_ICON, STYLE_SCREEN, STYLE_TEXT};
use crate::shell::{settingsrow, switcher, toast};
use sonix_system::core::{config, thread, utils};
use sonix_system::core::lang::tr;
use sonix_system::library::{cue, folderorder};
use sonix_system::playback::{device_state, playlist};
use sonix_system::{log_err, log_info};
use std::cmp::Ordering;
use std::sync::{Condvar, Mutex};

/// The artwork in front of each row.
const THUMB_SIZE: i32 = 72;
// The pitch is what the windowing is built on: row height plus gap.
const ROW_HEIGHT: i32 = 100;
const LIST_ROW_GAP: i32 = 8;
const ROW_PITCH: i32 = ROW_HEIGHT + LIST_ROW_GAP;
const LIST_ROW_RADIUS: i32 = 12;
const LIST_ROW_PAD: i32 = 14;
// The now-playing mark: an accent bar in the row's own left padding.
const PLAYMARK_WIDTH: i32 = 6;
const PLAYMARK_HEIGHT: i32 = 52;
const PLAYMARK_INSET: i32 = 4;
/// A 720 px panel shows six or seven; the spares cover the part rows.
const ROW_POOL: usize = 10;
const THUMB_TICK_PERIOD_MS: u32 = 40;
/// Big audio files a folder's cue sheets may claim between them.
const CUE_CLAIM_MAX: usize = 8;
/// Only so a pathological directory cannot eat the heap.
const MAX_ENTRIES: usize = 20000;

/// One entry: what the row says, what gets appended to the folder (a cue
/// track says "1. Blue Train" and opens "album.cue?track=1"), where a track
/// sits on its record, and whether it is a folder.
#[derive(Clone, Debug)]
struct Entry {
    name: String,
    file: Option<String>,
    place: folderorder::Place,
    is_dir: bool,
}

impl Entry {
    fn file(&self) -> &str {
        self.file.as_deref().unwrap_or(&self.name)
    }
}

/// Folders first; tracks in their record's order (folderorder), the rest
/// alphabetically by file -- and two tracks of one sheet by their number,
/// where "10." would sort between "1." and "2.".
fn entry_cmp(a: &Entry, b: &Entry) -> Ordering {
    if a.is_dir != b.is_dir {
        return if a.is_dir { Ordering::Less } else { Ordering::Greater };
    }
    folderorder::cmp(&a.place, &b.place)
        .then_with(|| cue::order_tracks(a.file(), b.file()).unwrap_or_else(|| strcasecmp(a.file(), b.file())))
}

/// C's strcasecmp: ASCII letters folded, bytes compared.
fn strcasecmp(a: &str, b: &str) -> Ordering {
    a.bytes().map(|c| c.to_ascii_lowercase()).cmp(b.bytes().map(|c| c.to_ascii_lowercase()))
}

/// From the name alone: .mp4 is left out, it is almost always a film.
fn is_playable_file(name: &str) -> bool {
    const EXTS: [&str; 17] = [
        ".wav", ".mp3", ".flac", ".ogg", ".m4b", ".m4a", ".alac", ".aac", ".dsf", ".dff", ".aif", ".aiff", ".aifc", ".caf",
        ".opus", ".wv", ".ape",
    ];
    !playlist::is_junk_name(name) && EXTS.iter().any(|e| utils::has_extension(name, e))
}

/// Reads one directory, sorted, as the browser lists it: its folders and
/// what can be played, a cue sheet's long file split into its tracks. None
/// when the folder cannot be opened. Off the UI thread.
fn list_directory(path: &str, split_sheets: bool) -> Option<Vec<Entry>> {
    let dir = std::fs::read_dir(path).ok()?;
    let names: Vec<(String, Option<bool>)> = dir
        .filter_map(|e| e.ok())
        .filter_map(|e| {
            let kind = e.file_type().ok().map(|t| if t.is_dir() { Some(true) } else if t.is_file() || t.is_symlink() { Some(false) } else { None }).flatten();
            e.file_name().into_string().ok().map(|n| (n, kind))
        })
        .collect();
    let mut out: Vec<Entry> = Vec::new();

    // The sheets first: what they hold decides what the second pass lists.
    // The long file a sheet describes is claimed and not listed.
    let mut claims: Vec<String> = Vec::new();
    if split_sheets {
        for (name, _) in names.iter().filter(|(n, _)| !n.starts_with('.') && cue::is_sheet(n)) {
            let Some(sheet) = cue::parse(&format!("{path}/{name}")) else { continue };
            if sheet.split {
                continue; // not one this player follows: the folder stays as it is
            }
            for t in &sheet.tracks {
                if out.len() >= MAX_ENTRIES {
                    break;
                }
                let label = if t.title.is_empty() { t.number.to_string() } else { format!("{}. {}", t.number, t.title) };
                out.push(Entry { name: label, file: Some(cue::virtual_path(name, t.number)), place: Default::default(), is_dir: false });
            }
            // Only the name: a sheet whose audio lives elsewhere claims nothing.
            if claims.len() < CUE_CLAIM_MAX {
                claims.push(sheet.audio_path.rsplit('/').next().unwrap_or(&sheet.audio_path).to_owned());
            }
        }
    }

    let mut skipped = 0usize;
    for (name, kind) in names {
        // Hidden entries stay hidden, and so do a desktop's leftovers.
        if name.starts_with('.') || playlist::is_junk_name(&name) {
            continue;
        }
        // The type when the filesystem says it; exFAT does not, and a name
        // ending in .flac needs no stat.
        let is_dir = match kind {
            Some(d) => d,
            None if is_playable_file(&name) => false,
            None => match std::fs::metadata(format!("{path}/{name}")) {
                Ok(m) => m.is_dir(),
                Err(_) => continue,
            },
        };
        if !is_dir && (!is_playable_file(&name) || claims.contains(&name)) {
            continue;
        }
        if out.len() >= MAX_ENTRIES {
            skipped += 1;
            continue;
        }
        out.push(Entry { name, file: None, place: Default::default(), is_dir });
    }
    if skipped > 0 {
        log_err!("browser: '{path}' holds more than {MAX_ENTRIES} entries, {skipped} not shown");
    }

    // Where each track sits on its record: the answer the folder queue gets,
    // so a tap's queue runs down the list as shown.
    let files: Vec<usize> = (0..out.len()).filter(|i| !out[*i].is_dir).collect();
    if !files.is_empty() {
        let file_names: Vec<String> = files.iter().map(|i| out[*i].file().to_owned()).collect();
        let places = folderorder::places(path, &file_names, true);
        for (i, p) in files.iter().zip(places) {
            out[*i].place = p;
        }
    }
    out.sort_by(entry_cmp);
    Some(out)
}

// ---------------------------------------------------------------------------
// The reader thread. Every submit bumps the request number; a finished
// listing carries the number it answers, and only a match is adopted.
// ---------------------------------------------------------------------------

#[derive(Default)]
struct Reader {
    request: String,
    request_seq: u32,
    pending: bool,
    working: bool, // picked up and being read: keeps busy() true throughout
    ready: Option<(u32, Option<Vec<Entry>>)>, // (seq, listing or failure)
}

static READER: Mutex<Option<Reader>> = Mutex::new(None);
static READER_WAKE: Condvar = Condvar::new();

fn reader<R>(f: impl FnOnce(&mut Reader) -> R) -> R {
    let mut g = READER.lock().unwrap_or_else(|e| e.into_inner());
    f(g.get_or_insert_with(Reader::default))
}

fn reader_loop() {
    thread::be_background(Some("browser reader"));
    loop {
        let (path, seq) = {
            let mut g = READER.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                let r = g.get_or_insert_with(Reader::default);
                if r.pending {
                    break;
                }
                g = READER_WAKE.wait(g).unwrap_or_else(|e| e.into_inner());
            }
            let r = g.get_or_insert_with(Reader::default);
            r.pending = false;
            r.ready = None;
            r.working = true;
            (r.request.clone(), r.request_seq)
        };
        let listing = list_directory(&path, true);
        // The previous folder's artwork goes back to the kernel, off the UI.
        #[cfg(target_env = "gnu")]
        if listing.is_some() {
            unsafe { libc::malloc_trim(0) };
        }
        reader(|r| {
            r.ready = Some((seq, listing));
            r.working = false;
        });
    }
}

fn reader_submit(path: &str) {
    reader(|r| {
        r.request = path.to_owned();
        r.request_seq = r.request_seq.wrapping_add(1);
        r.pending = true;
        r.ready = None;
    });
    READER_WAKE.notify_one();
}

fn reader_busy() -> bool {
    reader(|r| r.pending || r.working || r.ready.is_some())
}

// ---------------------------------------------------------------------------
// State
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
struct RowW {
    button: Obj,
    icon: Obj,
    label: Obj,
    check: Obj,    // the tick while choosing
    playmark: Obj, // the bar on the row of the playing file
}

/// A row's place: which entry of which listing, and its artwork's progress.
#[derive(Clone, Copy)]
struct RowS {
    index: i32,
    generation: u32,
    thumb_requested: bool,
    thumb_settled: bool,
}

const ROW_IDLE: RowS = RowS { index: -1, generation: 0, thumb_requested: false, thumb_settled: false };

static ROW_W: Ui<[Option<RowW>; ROW_POOL]> = Ui::new([None; ROW_POOL]);
static ROW_S: Ui<[RowS; ROW_POOL]> = Ui::new([ROW_IDLE; ROW_POOL]);
/// The artwork on a row; the widget points into it.
static THUMBS: UiRef<Vec<Option<CoverImage>>> = UiRef::new(Vec::new());

fn rs(i: usize) -> RowS {
    ROW_S.get()[i]
}
fn set_rs(i: usize, s: RowS) {
    let mut a = ROW_S.get();
    a[i] = s;
    ROW_S.set(a);
}

/// What is on screen.
static SHOWN: UiRef<Vec<Entry>> = UiRef::new(Vec::new());
/// Bumped on every adopted listing; a row from generation 0 is never current.
static GENERATION: Ui<u32> = Ui::new(1);

static FILE_LIST: Ui<Option<Obj>> = Ui::new(None); // the viewport
static LIST_BODY: Ui<Option<Obj>> = Ui::new(None); // as tall as the list
static THUMB_TIMER: Ui<Option<Timer>> = Ui::new(None);
static STYLE_LIST_BTN: Style = Style::new();
static STYLE_LIST_ERROR: Style = Style::new();
static ROOT_PATH: UiRef<String> = UiRef::new(String::new());
static CURRENT_PATH: UiRef<String> = UiRef::new(String::new());
static ROOT_BTN: Ui<Option<Obj>> = Ui::new(None);
static SHUFFLE_BTN: Ui<Option<Obj>> = Ui::new(None);
static TITLE: Ui<Option<Obj>> = Ui::new(None);
static CFG: UiRef<Option<GuiConfig>> = UiRef::new(None);
/// The file playing, cached: row_bind runs on every scroll step.
static NP_PATH: UiRef<String> = UiRef::new(String::new());

fn current() -> String {
    CURRENT_PATH.with(|p| p.clone())
}
fn root() -> String {
    ROOT_PATH.with(|p| p.clone())
}
fn shown_count() -> usize {
    SHOWN.with(|s| s.len())
}
fn entry(i: usize) -> Option<Entry> {
    SHOWN.with(|s| s.get(i).cloned())
}

fn row_show_glyph(w: RowW, is_dir: bool) {
    // Everything that is not a folder is playable: the note, not a page.
    w.icon.src(if is_dir { &*ICON_FOLDER } else { &*ICON_MUSIC2 });
    w.icon.add_style(&STYLE_ICON, 0);
    w.icon.style_image_recolor_opa(OPA_COVER, 0);
}

fn row_drop_thumb(i: usize) {
    // Whatever the worker was doing for this row is no longer wanted.
    coverloader::release(i);
    let had = THUMBS.with(|t| t.get(i).is_some_and(|t| t.is_some()));
    if had {
        // The widget lets go of the pixels before they go.
        if let Some(w) = ROW_W.get()[i] {
            let s = rs(i);
            let is_dir = s.index >= 0 && entry(s.index as usize).is_some_and(|e| e.is_dir);
            row_show_glyph(w, is_dir);
        }
        THUMBS.with(|t| t[i] = None);
    }
    let s = rs(i);
    set_rs(i, RowS { thumb_requested: false, thumb_settled: false, ..s });
}

fn row_update_playmark(i: usize) {
    let Some(w) = ROW_W.get()[i] else { return };
    let s = rs(i);
    let np = NP_PATH.with(|p| p.clone());
    let playing = s.index >= 0
        && !np.is_empty()
        && entry(s.index as usize).is_some_and(|e| {
            let full = format!("{}/{}", current(), e.file());
            if e.is_dir {
                // Somewhere under the folder, at any depth; the separator keeps
                // "Rock" from claiming "Rockabilly".
                np.strip_prefix(&full).is_some_and(|rest| rest.starts_with('/'))
            } else {
                np == full
            }
        });
    w.playmark.hidden(!playing);
}

pub fn notify_now_playing() {
    if ROW_W.get()[0].is_none() {
        return; // during the boot restore, before the page exists
    }
    NP_PATH.with(|p| *p = device_state::get().current_file);
    (0..ROW_POOL).for_each(row_update_playmark);
}

/// Points row `i` at an entry: moves a widget and rewrites a label.
fn row_bind(i: usize, index: i32) {
    let Some(w) = ROW_W.get()[i] else { return };
    let s = rs(i);
    if s.index == index && s.generation == GENERATION.get() {
        return;
    }
    row_drop_thumb(i);
    set_rs(i, RowS { index, generation: GENERATION.get(), ..rs(i) });
    let Some(e) = (index >= 0).then(|| entry(index as usize)).flatten() else {
        w.button.hidden(true);
        w.check.hidden(true);
        // The mark goes with the entry: the first row comes back for messages.
        w.playmark.hidden(true);
        return;
    };
    w.button.hidden(false);
    w.button.y(index * ROW_PITCH);
    w.label.text(&e.name);
    row_show_glyph(w, e.is_dir);
    row_update_playmark(i);
    row_update_selection(i);
}

/// Entry `index` always lives in widget `index % ROW_POOL`, so as the band
/// slides only the row that scrolled out is rebound, and the covers stay on
/// rows that never left the screen.
fn window_update() {
    let count = shown_count() as i32;
    if count == 0 {
        (0..ROW_POOL).for_each(|i| row_bind(i, -1));
        return;
    }
    let scroll = FILE_LIST.obj().scroll_y().max(0);
    let first = (scroll / ROW_PITCH - 1).min(count - ROW_POOL as i32).max(0);
    for k in 0..ROW_POOL as i32 {
        let index = first + k;
        row_bind(index as usize % ROW_POOL, if index < count { index } else { -1 });
    }
}

fn thumb_timer_run(run: bool) {
    if let Some(t) = THUMB_TIMER.get() {
        if run {
            t.resume()
        } else {
            t.pause()
        }
    }
}

/// Every tick: takes over a finished listing, posts artwork requests and
/// picks up pictures. Nothing is decoded here.
fn thumbs_update() {
    if reader(|r| r.ready.is_some()) {
        adopt_listing();
    }
    let mut busy = false;
    for i in 0..ROW_POOL {
        let s = rs(i);
        if s.index < 0 || s.thumb_settled {
            continue;
        }
        let Some(e) = entry(s.index as usize) else { continue };
        // Folders keep their icon: artwork for every album scrolled past is
        // memory spent on a row that already says "folder".
        if e.is_dir {
            set_rs(i, RowS { thumb_settled: true, ..s });
            continue;
        }
        if !s.thumb_requested {
            coverloader::request(i, &format!("{}/{}", current(), e.file()), THUMB_SIZE);
            set_rs(i, RowS { thumb_requested: true, ..s });
            busy = true;
            continue;
        }
        match coverloader::take(i) {
            None => busy = true, // still decoding
            Some(found) => {
                set_rs(i, RowS { thumb_settled: true, ..s });
                if let (Some(img), Some(w)) = (found, ROW_W.get()[i]) {
                    // Album art is not tinted.
                    let dsc = THUMBS.with(|t| t[i].insert(img).image().raw().cast());
                    w.icon.src_raw(dsc);
                    w.icon.style_image_recolor_opa(OPA_TRANSP, 0);
                }
            }
        }
    }
    if !busy && !reader_busy() {
        thumb_timer_run(false);
    }
}

// ---------------------------------------------------------------------------
// Navigation
// ---------------------------------------------------------------------------

/// Scroll positions remembered on the way down, restored on the way up.
const SCROLL_STACK_DEPTH: usize = 12;
static SCROLL_STACK: UiRef<Vec<i32>> = UiRef::new(Vec::new());
static PENDING_SCROLL: Ui<i32> = Ui::new(-1);

// Browser position kept across restart: saved after a listing loads and on
// navigation/scroll (debounced), then restored the first time the page is opened.
static BROWSER_STARTED: Ui<bool> = Ui::new(false);
static BROWSER_USER_CHOSE: Ui<bool> = Ui::new(false);
static LISTING_LOADED: Ui<bool> = Ui::new(false);
static SUPPRESS_SCROLL_SAVE: Ui<bool> = Ui::new(false);
static SAVE_AFTER_LISTING: Ui<bool> = Ui::new(false);
static BROWSER_STATE_DIRTY: Ui<bool> = Ui::new(false);
static STATE_TIMER: Ui<Option<Timer>> = Ui::new(None);

fn state_file_path() -> Option<std::path::PathBuf> {
    let c = config::main();
    let p = c.path()?;
    let mut s = p.as_os_str().to_os_string();
    s.push(".browser");
    Some(std::path::PathBuf::from(s))
}

fn save_browser_state() {
    if !BROWSER_STATE_DIRTY.get() || !LISTING_LOADED.get() {
        return;
    }
    let Some(file) = state_file_path() else { return };
    let folder = current();
    if folder.is_empty() {
        return;
    }
    let scroll = FILE_LIST.get().map(|l| l.scroll_y().max(0)).unwrap_or(0);
    let stack: Vec<i32> = SCROLL_STACK.with(|s| s.clone());
    let mut text = String::from("SNXBRW3\n");
    text.push_str(&scroll.to_string());
    text.push('\n');
    text.push_str(&stack.iter().map(|v| v.to_string()).collect::<Vec<_>>().join(","));
    text.push('\n');
    text.push_str(&folder);
    let tmp = file.with_extension("browser.tmp");
    let ok = std::fs::write(&tmp, text.as_bytes()).is_ok() && std::fs::rename(&tmp, &file).is_ok();
    if ok {
        BROWSER_STATE_DIRTY.set(false);
    } else {
        let _ = std::fs::remove_file(&tmp);
    }
}

fn state_timer_cb() {
    save_browser_state();
    if let Some(t) = STATE_TIMER.get() {
        t.pause();
    }
}

fn browser_user_navigation() {
    BROWSER_USER_CHOSE.set(true);
    save_browser_state();
    SAVE_AFTER_LISTING.set(true);
}

pub fn state_flush() {
    save_browser_state();
}

fn load_browser_state() -> Option<(String, i32, Vec<i32>)> {
    let file = state_file_path()?;
    let text = std::fs::read_to_string(file).ok()?;
    let mut lines = text.lines();
    if lines.next()? != "SNXBRW3" {
        return None;
    }
    let scroll: i32 = lines.next()?.parse().ok()?;
    let stack_line = lines.next()?;
    let stack: Vec<i32> = if stack_line.is_empty() {
        Vec::new()
    } else {
        stack_line
            .split(',')
            .map(|v| v.parse::<i32>().ok())
            .collect::<Option<Vec<_>>>()?
    };
    let folder = lines.collect::<Vec<_>>().join("\n");
    if scroll < 0 || folder.is_empty() || stack.len() > SCROLL_STACK_DEPTH || stack.iter().any(|v| *v < 0) {
        return None;
    }
    Some((folder, scroll, stack))
}

fn inside_root(root: &str, path: &str) -> bool {
    if root.is_empty() {
        return false;
    }
    if root == "/" {
        return path.starts_with('/');
    }
    path == root || path.strip_prefix(root).is_some_and(|rest| rest.starts_with('/'))
}

fn canonical_dir(root: &str, folder: &str) -> Option<String> {
    let real_root = std::fs::canonicalize(root).ok()?;
    let real_folder = std::fs::canonicalize(folder).ok()?;
    if !inside_root(&real_root.to_string_lossy(), &real_folder.to_string_lossy()) {
        return None;
    }
    let meta = std::fs::metadata(&real_folder).ok()?;
    if !meta.is_dir() {
        return None;
    }
    let real_root_s = real_root.to_string_lossy();
    let real_folder_s = real_folder.to_string_lossy();
    let suffix = if real_root_s == "/" {
        real_folder_s.trim_start_matches('/').to_owned()
    } else {
        real_folder_s
            .strip_prefix(real_root_s.as_ref())
            .unwrap_or("")
            .trim_start_matches('/')
            .to_owned()
    };
    if suffix.is_empty() {
        Some(root.to_owned())
    } else if root.ends_with('/') {
        Some(format!("{root}{suffix}"))
    } else {
        Some(format!("{root}/{suffix}"))
    }
}

fn choose_start_dir(root: &str, saved: Option<(String, i32, Vec<i32>)>, track: Option<String>) -> (String, i32, Vec<i32>, bool) {
    if let Some((saved_folder, saved_scroll, saved_stack)) = saved {
        if let Some(chosen) = canonical_dir(root, &saved_folder) {
            return (chosen, saved_scroll.max(0), saved_stack, true);
        }
    }

    // The remembered track's folder, when it is still there and on this card.
    if let Some(track) = track {
        if !track.is_empty() {
            let (sheet, _) = cue::split_path(&track);
            let parent = match sheet.rfind('/') {
                Some(0) => "/".to_owned(),
                Some(i) => sheet[..i].to_owned(),
                None => String::new(),
            };
            if !parent.is_empty() && std::fs::metadata(sheet).is_ok_and(|m| m.is_file()) {
                if let Some(chosen) = canonical_dir(root, &parent) {
                    return (chosen, 0, Vec::new(), false);
                }
            }
        }
    }

    // A card laid out the usual way, with no history at all.
    let music = format!("{root}/Music");
    if let Some(chosen) = canonical_dir(root, &music) {
        return (chosen, 0, Vec::new(), false);
    }

    (root.to_owned(), 0, Vec::new(), false)
}

fn row_of_button(b: Obj) -> Option<usize> {
    (0..ROW_POOL).find(|i| ROW_W.get()[*i].is_some_and(|w| w.button == b))
}

// ---------------------------------------------------------------------------
// Selection: a long press starts it; a tap then chooses or lets go, the last
// one let go ends it. A chosen folder stands for everything playable under
// it, in the browser's order.
// ---------------------------------------------------------------------------

const SELECTION_MAX_TRACKS: usize = 20000;
const GATHER_MAX_DEPTH: usize = 16;

static SELECTING: Ui<bool> = Ui::new(false);
static CHOSEN: UiRef<Vec<bool>> = UiRef::new(Vec::new());
static CHOSEN_COUNT: Ui<usize> = Ui::new(0);
static GATHERING: Ui<bool> = Ui::new(false);
static SEL_BTNS: Ui<[Option<Obj>; 4]> = Ui::new([None; 4]); // queue, fav, add, close

fn row_update_selection(i: usize) {
    let Some(w) = ROW_W.get()[i] else { return };
    let s = rs(i);
    let on = SELECTING.get() && s.index >= 0 && CHOSEN.with(|c| c.get(s.index as usize).copied().unwrap_or(false));
    if on {
        w.check.style_image_recolor(theme::theme().accent, 0);
    }
    w.check.hidden(!on);
}

fn selection_stop() {
    if !SELECTING.replace(false) {
        return;
    }
    CHOSEN.with(|c| c.clear());
    CHOSEN_COUNT.set(0);
    update_corner_buttons();
    (0..ROW_POOL).for_each(row_update_selection);
}

fn selection_start() -> bool {
    if SELECTING.get() {
        return true;
    }
    let n = shown_count();
    if n == 0 {
        return false;
    }
    CHOSEN.with(|c| *c = vec![false; n]);
    SELECTING.set(true);
    CHOSEN_COUNT.set(0);
    update_corner_buttons();
    (0..ROW_POOL).for_each(row_update_selection);
    true
}

fn selection_toggle(i: usize) {
    let index = rs(i).index;
    if !SELECTING.get() || index < 0 {
        return;
    }
    let Some(now) = CHOSEN.with(|c| {
        c.get_mut(index as usize).map(|v| {
            *v = !*v;
            *v
        })
    }) else {
        return;
    };
    if now {
        CHOSEN_COUNT.set(CHOSEN_COUNT.get() + 1);
    } else {
        CHOSEN_COUNT.set(CHOSEN_COUNT.get() - 1);
        if CHOSEN_COUNT.get() == 0 {
            selection_stop();
            return;
        }
    }
    row_update_selection(i);
}

fn entry_long_pressed(e: Event) {
    if player::sheet_drag_active() || switcher::back_drag_active() || GATHERING.get() {
        return;
    }
    let Some(i) = row_of_button(e.current_target()) else { return };
    let index = rs(i).index;
    if index < 0 || index as usize >= shown_count() {
        return;
    }
    // The lift that ends this press would come as a click and take the row
    // straight back out.
    let indev = unsafe { lv_indev_active() };
    if !indev.is_null() {
        unsafe { lv_indev_wait_release(indev) };
    }
    if !selection_start() {
        return;
    }
    if !CHOSEN.with(|c| c[index as usize]) {
        selection_toggle(i);
    }
}

#[derive(Clone, Copy)]
enum Send {
    Queue,
    Favourites,
    Playlist,
}

/// Everything playable under `dir`: its folders walked in turn, then its
/// tracks. False once no more can be taken.
fn gather_walk(out: &mut Vec<String>, dir: &str, depth: usize) -> bool {
    if depth > GATHER_MAX_DEPTH {
        return true;
    }
    for e in list_directory(dir, true).unwrap_or_default() {
        let path = format!("{dir}/{}", e.file());
        let more = if e.is_dir { gather_walk(out, &path, depth + 1) } else { gather_add(out, path) };
        if !more {
            return false;
        }
    }
    true
}

fn gather_add(out: &mut Vec<String>, path: String) -> bool {
    if out.len() >= SELECTION_MAX_TRACKS {
        return false;
    }
    out.push(path);
    true
}

fn gather_done(to: Send, paths: Vec<String>) {
    GATHERING.set(false);
    toast::busy_end();
    if paths.is_empty() {
        toast::error("browser_no_audio_files");
        return;
    }
    match to {
        Send::Queue => {
            let queued = paths.iter().filter(|p| playlist::enqueue(p)).count();
            if queued > 0 {
                // Written down now: a power-off before the next load loses it.
                device_state::queue_changed();
                toast::success(if queued == 1 { "added_to_the_queue" } else { "queue_tracks_added" });
            } else {
                toast::error("playlist_cannot_add_the_tracks");
            }
        }
        Send::Favourites => playlistpage::add_favourites(&paths),
        Send::Playlist => playlistpage::add_tracks(&paths),
    }
}

/// Hands the chosen rows to a thread that turns them into tracks (a folder
/// can be a whole collection) and leaves the mode.
fn selection_send(to: Send) {
    if !SELECTING.get() || CHOSEN_COUNT.get() == 0 || GATHERING.get() {
        return;
    }
    let cur = current();
    let roots: Vec<(String, bool)> = SHOWN.with(|s| {
        CHOSEN.with(|c| {
            s.iter().zip(c.iter()).filter(|(_, on)| **on).map(|(e, _)| (format!("{cur}/{}", e.file()), e.is_dir)).collect()
        })
    });
    selection_stop();
    GATHERING.set(true);
    toast::busy("browser_gathering_tracks");
    let spawned = std::thread::Builder::new().name("browser gather".into()).spawn(move || {
        thread::be_low_priority(Some("browser gather"));
        let mut out = Vec::new();
        for (path, is_dir) in roots {
            let more = if is_dir { gather_walk(&mut out, &path, 0) } else { gather_add(&mut out, path) };
            if !more {
                break;
            }
        }
        gui::post(move || gather_done(to, out));
    });
    if spawned.is_err() {
        gather_done(to, Vec::new());
    }
}

fn entry_clicked(e: Event) {
    if player::sheet_drag_active() || switcher::back_drag_active() {
        return; // a swipe across the row
    }
    let Some(i) = row_of_button(e.target()) else { return };
    let index = rs(i).index;
    let Some(en) = (index >= 0).then(|| entry(index as usize)).flatten() else { return };
    if SELECTING.get() {
        selection_toggle(i);
        return;
    }
    let full = format!("{}/{}", current(), en.file());
    if en.is_dir {
        // Where this level was scrolled to, for the way back up.
        let y = FILE_LIST.obj().scroll_y();
        SCROLL_STACK.with(|s| {
            if s.len() < SCROLL_STACK_DEPTH {
                s.push(y)
            }
        });
        PENDING_SCROLL.set(-1);
        browser_user_navigation();
        open_dir(&full);
    } else {
        player::play_file(&full);
        if let Some(p) = screens::PLAYER.get() {
            switcher::switch_screen(p);
        }
    }
}

fn has_tracks() -> bool {
    SHOWN.with(|s| s.iter().any(|e| !e.is_dir))
}

fn update_corner_buttons() {
    let sel = SELECTING.get();
    if let Some(b) = ROOT_BTN.get() {
        b.hidden(sel || !can_go_up());
    }
    if let Some(b) = SHUFFLE_BTN.get() {
        b.hidden(sel || !has_tracks());
    }
    for b in SEL_BTNS.get().into_iter().flatten() {
        b.hidden(!sel);
    }
    if let Some(t) = TITLE.get() {
        CFG.with(|c| {
            if let Some(c) = c {
                settingsrow::title_corner_slots(Some(t), c, if sel { 4 } else { 2 });
            }
        });
    }
}

/// This folder in a random order, through the folder queue (a custom queue
/// would turn "Play by folder" off): shuffle first, from a random track.
fn shuffle_clicked() {
    let tracks: Vec<String> = SHOWN.with(|s| s.iter().filter(|e| !e.is_dir).map(|e| e.file().to_owned()).collect());
    if tracks.is_empty() || current().is_empty() {
        return;
    }
    let wanted = if tracks.len() > 1 { (unsafe { lv_rand(0, tracks.len() as u32 - 1) }) as usize } else { 0 };
    playlist::set_mode(if musicsettings::endless_shuffle() { playlist::Mode::ShuffleRepeat } else { playlist::Mode::Shuffle });
    player::play_file(&format!("{}/{}", current(), tracks[wanted]));
    if let Some(p) = screens::PLAYER.get() {
        switcher::switch_screen(p);
    }
}

pub fn open_dir_public(path: &str) {
    browser_user_navigation();
    // A direct open is not a step down from the folder on screen, so the old
    // ancestor scrolls no longer describe the walk back from here.
    SCROLL_STACK.with(|s| s.clear());
    PENDING_SCROLL.set(-1);
    open_dir(path);
}

pub fn refresh() {
    let root = root();
    if !BROWSER_STARTED.get() || !BROWSER_USER_CHOSE.get() {
        let saved = load_browser_state();
        let track = if config::main().get_int("player", "remember_track", 0) != 0 {
            sonix_system::library::library::state::playback_state_load().map(|(vp, _)| {
                let (sheet, _) = cue::split_path(&vp);
                sheet.to_owned()
            })
        } else {
            None
        };
        let (chosen, scroll, stack, used_saved) = choose_start_dir(&root, saved, track);
        CURRENT_PATH.with(|p| *p = chosen);
        PENDING_SCROLL.set(scroll);
        SCROLL_STACK.with(|s| {
            s.clear();
            if used_saved {
                s.extend(stack.into_iter().take(SCROLL_STACK_DEPTH));
            }
        });
        BROWSER_STARTED.set(true);
    } else if LISTING_LOADED.get() {
        // Re-read the folder on the way back in (the card may have changed):
        // put the position down first, and come back to it after the listing.
        save_browser_state();
        let y = FILE_LIST.get().map(|l| l.scroll_y()).unwrap_or(0);
        PENDING_SCROLL.set(y);
    }

    let cur = current();
    if !cur.is_empty() {
        open_dir(&cur);
    } else if !root.is_empty() {
        CURRENT_PATH.with(|p| *p = root.clone());
        PENDING_SCROLL.set(0);
        SCROLL_STACK.with(|s| s.clear());
        open_dir(&root);
    }
}

/// Whether going back walks up a folder rather than leaving the page.
pub fn can_go_up() -> bool {
    let cur = current();
    !cur.is_empty() && cur != root()
}

pub fn go_up() -> bool {
    let (cur, root) = (current(), root());
    if cur == root {
        return false; // the caller leaves the browser instead
    }
    let mut parent = match cur.rfind('/') {
        Some(i) if i > 0 => cur[..i].to_owned(),
        _ => cur.clone(),
    };
    // Never above the card's root.
    if !parent.starts_with(&root) {
        parent = root;
    }
    PENDING_SCROLL.set(SCROLL_STACK.with(|s| s.pop()).unwrap_or(-1));
    browser_user_navigation();
    open_dir(&parent);
    true
}

/// The first row doubles as the place messages are shown.
fn set_message(key: &str) {
    let Some(w) = ROW_W.get()[0] else { return };
    w.button.hidden(false);
    w.button.y(0);
    w.icon.hidden(true);
    // A sentence is not a track.
    w.playmark.hidden(true);
    w.label.text(&tr(key));
    w.label.add_style(&STYLE_LIST_ERROR, 0);
}

fn clear_message() {
    let Some(w) = ROW_W.get()[0] else { return };
    w.icon.hidden(false);
    w.label.remove_style(Some(&STYLE_LIST_ERROR), 0);
}

fn open_dir(path: &str) {
    LISTING_LOADED.set(false);
    // The chosen rows belong to the listing about to go.
    selection_stop();
    CURRENT_PATH.with(|p| *p = path.to_owned());
    thumb_timer_run(false);
    // Park every row before its entries go away.
    (0..ROW_POOL).for_each(|i| row_bind(i, -1));
    SHOWN.with(|s| s.clear());
    LIST_BODY.obj().height(ROW_PITCH);
    FILE_LIST.obj().scroll_to_y(0, false);
    clear_message();
    set_message("reading");
    reader_submit(path);
    if let Some(t) = THUMB_TIMER.get() {
        t.reset();
        t.resume();
    }
}

/// Takes the finished listing over, on the UI thread.
fn adopt_listing() {
    // Park the rows while their indices still mean the old listing; this also
    // makes window_update rebind every row.
    (0..ROW_POOL).for_each(|i| row_bind(i, -1));
    // Decided in one hold of the lock: a listing for a folder already left,
    // or none at all, is not taken.
    let taken = reader(|r| {
        let seq = r.request_seq;
        match r.ready.take() {
            Some((s, listing)) if s == seq => Some(listing),
            other => {
                r.ready = other;
                None
            }
        }
    });
    let Some(listing) = taken else {
        set_message("reading");
        return;
    };
    GENERATION.set(GENERATION.get().wrapping_add(1));
    let failed = listing.is_none();
    let count = listing.as_ref().map_or(0, Vec::len);
    SHOWN.with(|s| *s = listing.unwrap_or_default());
    clear_message();

    // The body is as tall as the whole list: the scroll range comes from it.
    let list = FILE_LIST.obj();
    LIST_BODY.obj().height(if count > 0 { count as i32 * ROW_PITCH } else { ROW_PITCH });
    // A walk back up resumes where the level was left, within the folder.
    let max = count as i32 * ROW_PITCH - list.get_height();
    let target = PENDING_SCROLL.replace(-1).max(0).min(max.max(0));
    SUPPRESS_SCROLL_SAVE.set(true);
    list.scroll_to_y(target, false);
    SUPPRESS_SCROLL_SAVE.set(false);
    LISTING_LOADED.set(!failed);
    if SAVE_AFTER_LISTING.replace(false) && LISTING_LOADED.get() {
        BROWSER_STATE_DIRTY.set(true);
        save_browser_state();
    }

    if failed {
        set_message("browser_open_failed");
    } else if count == 0 {
        set_message("browser_no_audio_files");
    } else {
        window_update();
    }
    update_corner_buttons();
    log_info!("browser: '{}': {count} entries, {ROW_POOL} row widgets", current());
}

// ---------------------------------------------------------------------------

/// The fixed pool of rows, built once: the browser never creates a widget
/// again, whatever is opened.
fn build_rows(body: Obj, width: i32) {
    let mut rows = [None; ROW_POOL];
    for r in rows.iter_mut() {
        let button = Obj::button(body);
        button.size(width, ROW_HEIGHT);
        button.x(0);
        button.add_style(&STYLE_CARD, 0);
        button.add_style(&STYLE_LIST_BTN, 0);
        button.add_style(&STYLE_CARD_PRESSED, LV_STATE_PRESSED);
        button.hidden(true);
        button.event_bubble(true); // a swipe can start on a row
        button.on(LV_EVENT_CLICKED, entry_clicked);
        button.on(LV_EVENT_LONG_PRESSED, entry_long_pressed);
        button.flex_flow(LV_FLEX_FLOW_ROW);
        button.flex_align(LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);

        let icon = Obj::image(button);
        icon.size(THUMB_SIZE, THUMB_SIZE);
        icon.inner_align(LV_IMAGE_ALIGN_CENTER);

        let label = Obj::label(button);
        label.long_mode(LV_LABEL_LONG_MODE_DOTS);
        label.flex_grow(1);
        label.add_style(&STYLE_TEXT, 0);
        label.style_text_font(font::ui24(), 0);
        // Two lines at most: a cap, not a height, so one line stays centred.
        label.style_max_height(2 * font::ui24().line_height() + label.get_text_line_space(LV_PART_MAIN), 0);

        let check = Obj::image(button);
        check.src(&*ICON_CHECK);
        check.add_style(&STYLE_ICON, 0);
        check.style_image_recolor_opa(OPA_COVER, 0);
        check.clickable(false);
        check.hidden(true);

        // In the row's own left padding: it marks without moving anything.
        let playmark = Obj::new_obj(button);
        playmark.ignore_layout(true);
        playmark.size(PLAYMARK_WIDTH, PLAYMARK_HEIGHT);
        playmark.align(LV_ALIGN_LEFT_MID, PLAYMARK_INSET - LIST_ROW_PAD, 0);
        playmark.add_style(&STYLE_ACCENT_BG, 0);
        playmark.style_radius(RADIUS_CIRCLE, 0);
        playmark.style_border_width(0, 0);
        playmark.style_shadow_width(0, 0);
        playmark.style_pad_all(0, 0);
        playmark.scrollable(false);
        playmark.clickable(false);
        playmark.hidden(true);
        *r = Some(RowW { button, icon, label, check, playmark });
    }
    ROW_W.set(rows);
    ROW_S.set([ROW_IDLE; ROW_POOL]);
    THUMBS.with(|t| *t = (0..ROW_POOL).map(|_| None).collect());
}

fn corner_button(screen: Obj, cfg: &GuiConfig, slot: i32, glyph: &'static Icon, cb: fn()) -> Obj {
    let b = Obj::button(screen);
    b.size(56, 56);
    b.style_bg_opa(OPA_TRANSP, 0);
    b.style_border_width(0, 0);
    b.style_shadow_width(0, 0);
    b.style_pad_all(0, 0);
    b.align(LV_ALIGN_TOP_RIGHT, -cfg.padding - slot * 62, cfg.padding + cfg.top_bar_height);
    b.on(LV_EVENT_CLICKED, move |_| cb());
    b.hidden(true);
    let image = Obj::image(b);
    image.src(&**glyph);
    image.add_style(&STYLE_ICON, 0);
    image.center();
    b
}

static READER_STARTED: Ui<bool> = Ui::new(false);

pub fn init(cfg: &GuiConfig) {
    STYLE_LIST_ERROR.init();
    STYLE_LIST_ERROR.text_color(lv::rgb(212, 94, 76));
    // Row geometry; the colours live in the theme's styles.
    STYLE_LIST_BTN.init();
    unsafe {
        let s = STYLE_LIST_BTN.raw();
        lv_style_set_border_width(s, 0);
        lv_style_set_radius(s, LIST_ROW_RADIUS);
        lv_style_set_shadow_width(s, 0);
        lv_style_set_pad_all(s, LIST_ROW_PAD);
        lv_style_set_pad_column(s, 14);
    }

    ROOT_PATH.with(|p| *p = if cfg.sd_root_path.is_empty() { "/".into() } else { cfg.sd_root_path.clone() });
    CFG.with(|c| *c = Some(cfg.clone()));

    let screen = screens::BROWSER.obj();
    screen.add_style(&STYLE_SCREEN, 0);
    let title = settingsrow::title(screen, cfg, "browser_file_browser");
    settingsrow::title_corner_slots(Some(title), cfg, 2); // root, and shuffle beside it
    TITLE.set(Some(title));

    // Straight back to the top of the card; and this folder shuffled, where
    // there is something to play.
    ROOT_BTN.set(Some(corner_button(screen, cfg, 0, &ICON_FOLDER_ROOT, || {
        browser_user_navigation();
        SCROLL_STACK.with(|s| s.clear());
        PENDING_SCROLL.set(-1);
        open_dir(&root());
    })));
    SHUFFLE_BTN.set(Some(corner_button(screen, cfg, 1, &ICON_SHUFFLE, shuffle_clicked)));
    // Selection mode's buttons, from the right: close, playlist, favourites,
    // queue.
    let close = corner_button(screen, cfg, 0, &ICON_CLOSE, selection_stop);
    let add = corner_button(screen, cfg, 1, &ICON_LIST_PLUS, || selection_send(Send::Playlist));
    let fav = corner_button(screen, cfg, 2, &ICON_STAR_PLUS, || selection_send(Send::Favourites));
    let queue = corner_button(screen, cfg, 3, &ICON_LIST_QUEUE, || selection_send(Send::Queue));
    SEL_BTNS.set([Some(queue), Some(fav), Some(add), Some(close)]);
    screen.on(LV_EVENT_SCREEN_UNLOADED, |_| {
        save_browser_state();
        if let Some(t) = STATE_TIMER.get() {
            t.pause(); // nothing is moving on a page that is gone
        }
        selection_stop();
    });

    let top = settingsrow::content_top(cfg);
    let c = Obj::new_obj(screen);
    c.size(lv::pct(100), cfg.screen_height - top);
    c.align(LV_ALIGN_TOP_LEFT, 0, top);
    c.style_bg_opa(OPA_TRANSP, 0);
    c.style_border_width(0, 0);
    c.style_pad_hor(0, 0);
    // The default theme pads vertically too, a dead strip at the bottom.
    c.style_pad_ver(0, 0);
    c.style_radius(0, 0);
    c.flex_flow(LV_FLEX_FLOW_COLUMN);
    c.flex_align(LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);
    c.style_pad_gap(cfg.padding, 0);
    c.scrollable(false);

    // The viewport: nothing in it is laid out by LVGL.
    let list = Obj::new_obj(c);
    list.width(lv::pct(100));
    list.style_bg_opa(OPA_TRANSP, 0);
    list.style_border_width(0, 0);
    list.style_radius(0, 0);
    list.style_pad_hor(cfg.padding, 0);
    list.style_pad_ver(0, 0);
    list.flex_grow(1);
    list.scroll_dir(LV_DIR_VER);
    list.on(LV_EVENT_SCROLL, |_| {
        window_update();
        thumb_timer_run(true);
        if BROWSER_STARTED.get() && LISTING_LOADED.get() && !SUPPRESS_SCROLL_SAVE.get()
            && screens::BROWSER.get().is_some_and(|s| s == lv::screen_active())
        {
            BROWSER_USER_CHOSE.set(true);
            BROWSER_STATE_DIRTY.set(true);
            if let Some(t) = STATE_TIMER.get() {
                t.reset();
                t.resume();
            }
        }
    });
    FILE_LIST.set(Some(list));

    let body = Obj::new_obj(list);
    body.width(lv::pct(100));
    body.height(ROW_PITCH);
    body.style_bg_opa(OPA_TRANSP, 0);
    body.style_border_width(0, 0);
    body.style_pad_all(0, 0);
    body.scrollable(false);
    body.event_bubble(true);
    LIST_BODY.set(Some(body));

    // Full usable width: the row's own padding is not taken off again.
    build_rows(body, cfg.screen_width - 2 * cfg.padding);

    player::sheet_attach_drag(list, true);
    switcher::attach_back_gesture(Some(list));

    coverloader::start();
    if !READER_STARTED.replace(true) && std::thread::Builder::new().name("browser reader".into()).spawn(reader_loop).is_err() {
        log_err!("browser: could not start the directory reader");
        READER_STARTED.set(false);
    }

    let t = Timer::new(THUMB_TICK_PERIOD_MS, |_| thumbs_update());
    t.pause();
    THUMB_TIMER.set(Some(t));

    let st = Timer::new(1000, |_| state_timer_cb());
    st.pause();
    STATE_TIMER.set(Some(st));
    // The first refresh() (on screen entry) chooses the folder so "remember
    // track" has had time to restore before we pick a default.
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists_folders_first_and_skips_the_rest() {
        let root = std::env::temp_dir().join(format!("sonix-browse-{}", std::process::id()));
        std::fs::create_dir_all(root.join("Zeta")).unwrap();
        std::fs::create_dir_all(root.join("alpha")).unwrap();
        std::fs::create_dir_all(root.join(".hidden")).unwrap();
        for f in ["b.flac", "A.mp3", "film.mp4", "notes.txt", "._c.flac"] {
            std::fs::write(root.join(f), b"").unwrap();
        }
        let l = list_directory(root.to_str().unwrap(), true).unwrap();
        let names: Vec<_> = l.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, ["alpha", "Zeta", "A.mp3", "b.flac"]);
        assert!(l[0].is_dir && !l[2].is_dir);
        std::fs::remove_dir_all(&root).ok();
    }
}
