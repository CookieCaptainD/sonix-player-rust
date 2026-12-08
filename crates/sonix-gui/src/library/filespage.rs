//! The file manager (filespage.c): every file on the card, dot files
//! included, with rename, move, copy, delete and a new folder. Moving and
//! copying run on a thread under the modal, with a progress bar by bytes.

use crate::library::{imageview, textview};
use crate::lv::{self, font, sys::*, Event, Obj, Timer, Ui, UiRef};
use crate::lv::{OPA_60, OPA_COVER, OPA_TRANSP};
use crate::nowplaying::{coverflow, player};
use crate::screens::FILESPAGE;
use crate::shell::gui::{self, GuiConfig};
use crate::shell::icons::*;
use crate::shell::keyboard::{self, Accept, Keyboard};
use crate::shell::popover::{self, Item};
use crate::shell::theme::{self, STYLE_CARD, STYLE_CARD_PRESSED, STYLE_ICON, STYLE_SCREEN, STYLE_TEXT, STYLE_TEXT_DIM};
use crate::shell::{confirm, settingsrow, switcher, toast};
use sonix_system::core::lang::{tr, trf};
use sonix_system::core::thread;
use sonix_system::device::system::storage;
use sonix_system::library::library::scan;
use sonix_system::log_err;
use sonix_system::playback::playlist;
use std::fs;
use std::io::{Read, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

/// A 64-bit counter shared with the worker. Not an AtomicU64: mips32 (the
/// R1) has no 64-bit atomics.
struct Counter(Mutex<u64>);

impl Counter {
    const fn new(v: u64) -> Counter {
        Counter(Mutex::new(v))
    }
    fn lock(&self) -> std::sync::MutexGuard<'_, u64> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }
    fn store(&self, v: u64, _: Ordering) {
        *self.lock() = v;
    }
    fn load(&self, _: Ordering) -> u64 {
        *self.lock()
    }
    fn fetch_add(&self, v: u64, _: Ordering) {
        *self.lock() += v;
    }
}

/// A tap that ends a gesture is not a tap.
fn gesture_not_tap() -> bool {
    player::sheet_drag_active() || switcher::back_drag_active() || coverflow::drag_active()
}

/// Limits against a pathological card, not any real one.
const MAX_ENTRIES: usize = 2000;
const PATH_MAX_LEN: usize = 640;
const NAME_MAX: usize = 255;
// A screenful at a time: every row costs a stat for its size.
const ROWS_FIRST: usize = 14;
const ROWS_MORE: usize = 14;
const ROW_HEIGHT: i32 = 76;

#[derive(Clone, Debug, PartialEq)]
struct Entry {
    name: String,
    dir: bool,
}

static ROOT: UiRef<String> = UiRef::new(String::new()); // as far up as this goes
static PATH: UiRef<String> = UiRef::new(String::new()); // the folder on screen
static ENTRIES: UiRef<Vec<Entry>> = UiRef::new(Vec::new());
static BUILT: Ui<usize> = Ui::new(0);
/// While the list is pulled apart: emptying it scrolls, and that scroll must
/// not append the outgoing folder's rows to the incoming one.
static REBUILDING: Ui<bool> = Ui::new(false);

static FILE_LIST: Ui<Option<Obj>> = Ui::new(None);
static TITLE: Ui<Option<Obj>> = Ui::new(None);

// The name dialog: a full-screen layer, the field at the top, the keyboard below.
static NAME_LAYER: Ui<Option<Obj>> = Ui::new(None);
static NAME_HEADING: Ui<Option<Obj>> = Ui::new(None);
static NAME_FIELD: Ui<Option<Obj>> = Ui::new(None);
static NAME_KEYBOARD: Ui<Option<Keyboard>> = Ui::new(None);
static NAMING_NEW_FOLDER: Ui<bool> = Ui::new(false);
/// The entry the menu, the dialog or the picker acts on.
static ACTING_ON: UiRef<String> = UiRef::new(String::new());

#[derive(Clone, Copy, PartialEq)]
enum Op {
    None,
    Move,
    Copy,
}
static PENDING_OP: Ui<Op> = Ui::new(Op::None);
/// Bytes, not files: one album and a hundred thumbnails would sit at 1 %.
/// The total is counted by the worker, and only when there is a copy.
static OP_TOTAL: Counter = Counter::new(0);
static OP_DONE: Counter = Counter::new(0);
static OP_PROGRESS: Ui<Option<Timer>> = Ui::new(None);

static PICK_LAYER: Ui<Option<Obj>> = Ui::new(None);
static PICK_LIST: Ui<Option<Obj>> = Ui::new(None);
static PICK_TITLE: Ui<Option<Obj>> = Ui::new(None);
static PICK_HERE_LABEL: Ui<Option<Obj>> = Ui::new(None);
static PICK_PATH: UiRef<String> = UiRef::new(String::new());

fn path() -> String {
    PATH.with(|p| p.clone())
}
fn root() -> String {
    ROOT.with(|p| p.clone())
}
fn acting_on() -> String {
    ACTING_ON.with(|a| a.clone())
}

// ---------------------------------------------------------------------------
// What a file is: the glyph by extension, the families the transfer page uses.
// ---------------------------------------------------------------------------

const EXT_AUDIO: &[&str] = &[
    "iso", "dff", "dsf", "dts", "ape", "flac", "aif", "aiff", "wav", "rf64", "w64", "m4a", "aac", "mp2", "mp3", "ogg", "oga", "wma", "opus",
    "dsd", "wv", "mpc", "tak", "tta",
];
const EXT_AUDIOBOOK: &[&str] = &["m4b", "aa", "aax"];
const EXT_PLAYLIST: &[&str] = &["m3u", "m3u8", "cue"];
const EXT_IMAGE: &[&str] = &["bmp", "png", "jpg", "jpeg", "gif", "webp"];
const EXT_TEXT: &[&str] = &["lrc", "txt", "t", "ini", "nfo"];
const EXT_FIRMWARE: &[&str] = &["upt"];
const EXT_GAME: &[&str] = &["gb", "gbc", "sav"];
const EXT_BOOK: &[&str] = &["epub"];

fn ext_of(name: &str) -> &str {
    name.rsplit_once('.').map_or("", |(_, e)| e)
}

fn ext_in(ext: &str, list: &[&str]) -> bool {
    list.iter().any(|e| e.eq_ignore_ascii_case(ext))
}

const FAMILIES: [(&[&str], &Icon); 8] = [
    (EXT_AUDIO, &ICON_FILES_MUSIC),
    (EXT_AUDIOBOOK, &ICON_FILES_AUDIOBOOK),
    (EXT_PLAYLIST, &ICON_FILES_PLAYLIST),
    (EXT_IMAGE, &ICON_FILES_IMAGE),
    (EXT_TEXT, &ICON_FILES_TEXT),
    (EXT_FIRMWARE, &ICON_FILES_UPDATE),
    (EXT_GAME, &ICON_FILES_GAME),
    (EXT_BOOK, &ICON_FILES_BOOK),
];

fn glyph_for(e: &Entry) -> &'static Icon {
    if e.dir {
        return &ICON_FOLDER;
    }
    let ext = ext_of(&e.name);
    FAMILIES.iter().find(|(l, _)| ext_in(ext, l)).map_or(&ICON_FILE, |(_, i)| i)
}

/// A known extension is a file: no stat needed (exFAT fills in no type).
fn ext_is_known(name: &str) -> bool {
    let ext = ext_of(name);
    !ext.is_empty() && FAMILIES.iter().any(|(l, _)| ext_in(ext, l))
}

/// The player's way of putting a size on screen.
fn human_size(bytes: u64) -> String {
    if bytes >= 1 << 30 {
        format!("{:.2} GB", bytes as f64 / 1073741824.0)
    } else if bytes >= 1 << 20 {
        format!("{:.1} MB", bytes as f64 / 1048576.0)
    } else if bytes >= 1024 {
        format!("{} KB", bytes / 1024)
    } else {
        format!("{bytes} B")
    }
}

/// The folder on screen joined with an entry. None when too long: a
/// shortened path names another file, and for delete that is another file
/// deleted.
fn child_path(name: &str) -> Option<String> {
    let full = format!("{}/{name}", path());
    (full.len() < PATH_MAX_LEN + NAME_MAX + 2).then_some(full)
}

// ---------------------------------------------------------------------------
// Reading a folder
// ---------------------------------------------------------------------------

/// Folders first, then by name. Unlike the music browser a dot file is
/// shown: a file manager that hides files is not one. A desktop's junk is not.
fn read_folder(dir: &str) -> Vec<Entry> {
    let Ok(rd) = fs::read_dir(dir) else { return Vec::new() };
    let mut out = Vec::new();
    let mut skipped = 0;
    for e in rd.filter_map(|e| e.ok()) {
        let Ok(name) = e.file_name().into_string() else { continue };
        if playlist::is_junk_name(&name) {
            continue;
        }
        if out.len() >= MAX_ENTRIES {
            skipped += 1;
            continue;
        }
        let ft = e.file_type().ok();
        let is_dir = match ft {
            Some(t) if t.is_dir() => true,
            Some(t) if t.is_file() || t.is_symlink() => false,
            _ if ext_is_known(&name) => false,
            _ => fs::metadata(e.path()).is_ok_and(|m| m.is_dir()),
        };
        out.push(Entry { name, dir: is_dir });
    }
    if skipped > 0 {
        log_err!("files: '{dir}' holds more than {MAX_ENTRIES} entries, {skipped} not listed");
    }
    out.sort_by(|a, b| {
        b.dir.cmp(&a.dir).then_with(|| a.name.bytes().map(|c| c.to_ascii_lowercase()).cmp(b.name.bytes().map(|c| c.to_ascii_lowercase())))
    });
    out
}

// ---------------------------------------------------------------------------
// The work: written out rather than shelling out, so a name with a quote in
// it is just a name.
// ---------------------------------------------------------------------------

/// Deletes a file or a folder and everything in it.
fn remove_tree(target: &Path) -> bool {
    let Ok(m) = fs::symlink_metadata(target) else { return false };
    if !m.is_dir() {
        let ok = fs::remove_file(target).is_ok();
        if ok {
            sonix_system::sync::on_deleted(&target.to_string_lossy());
        }
        return ok;
    }
    let mut ok = true;
    if let Ok(rd) = fs::read_dir(target) {
        for e in rd.filter_map(|e| e.ok()) {
            ok &= remove_tree(&e.path());
        }
    } else {
        return false;
    }
    fs::remove_dir(target).is_ok() && ok
}

/// What the job amounts to; a symlink counts as itself.
fn tree_bytes(target: &Path) -> u64 {
    let Ok(m) = fs::symlink_metadata(target) else { return 0 };
    if !m.is_dir() {
        return m.len();
    }
    fs::read_dir(target).map_or(0, |rd| rd.filter_map(|e| e.ok()).map(|e| tree_bytes(&e.path())).sum())
}

const COPY_CHUNK: usize = 64 * 1024;

/// A half-written copy is worse than none: it is removed.
fn copy_file(from: &Path, to: &Path) -> bool {
    let run = || -> std::io::Result<()> {
        let mut input = fs::File::open(from)?;
        let mut out = fs::File::create(to)?;
        let mut buf = vec![0u8; COPY_CHUNK];
        loop {
            let n = input.read(&mut buf)?;
            if n == 0 {
                break;
            }
            out.write_all(&buf[..n])?;
            OP_DONE.fetch_add(n as u64, Ordering::Relaxed);
        }
        out.sync_all()
    };
    let ok = run().is_ok();
    if !ok {
        let _ = fs::remove_file(to);
    }
    ok
}

fn copy_tree(from: &Path, to: &Path) -> bool {
    let Ok(m) = fs::symlink_metadata(from) else { return false };
    if !m.is_dir() {
        return copy_file(from, to);
    }
    if fs::create_dir(to).is_err() {
        return false;
    }
    let Ok(rd) = fs::read_dir(from) else { return false };
    let mut ok = true;
    for e in rd.filter_map(|e| e.ok()) {
        ok &= copy_tree(&e.path(), &to.join(e.file_name()));
    }
    ok
}

/// True when `inner` is `outer` or under it: a folder cannot go into itself.
fn path_is_within(inner: &str, outer: &str) -> bool {
    inner.strip_prefix(outer).is_some_and(|r| r.is_empty() || r.starts_with('/'))
}

/// A name that would step out of the folder is not a name.
fn name_is_usable(name: &str) -> bool {
    !name.is_empty() && name != "." && name != ".." && !name.contains('/')
}

// ---------------------------------------------------------------------------
// The thread that does it, and the way back. The worker never touches LVGL:
// a timer reads the two counters.
// ---------------------------------------------------------------------------

const OP_PROGRESS_MS: u32 = 200;
static OP_OK: AtomicBool = AtomicBool::new(false);

fn op_progress_stop() {
    if let Some(t) = OP_PROGRESS.replace(None) {
        t.delete();
    }
}

fn op_finished() {
    op_progress_stop();
    gui::modal_hide();
    let moved = PENDING_OP.get() == Op::Move;
    if OP_OK.load(Ordering::Relaxed) {
        toast::success(if moved { "files_moved" } else { "files_copied" });
    } else {
        gui::notify_popup(if moved { "files_could_not_move_it" } else { "files_could_not_copy_it" });
    }
    PENDING_OP.set(Op::None);
    storage::card_files_recheck(); // a database may have been moved away
    rebuild();
}

/// Within the card a move is a rename. Across a boundary it becomes a copy
/// and then a delete, so a failure halfway leaves the original in place.
fn op_work(op: Op, source: &str, target: &str) -> bool {
    let (s, t) = (Path::new(source), Path::new(target));
    if op == Op::Move && fs::rename(s, t).is_ok() {
        return true;
    }
    OP_TOTAL.store(tree_bytes(s), Ordering::Relaxed);
    let copied = copy_tree(s, t);
    if op == Op::Move {
        copied && remove_tree(s)
    } else {
        copied
    }
}

fn op_start(source: String, target: String) {
    OP_TOTAL.store(0, Ordering::Relaxed);
    OP_DONE.store(0, Ordering::Relaxed);
    let op = PENDING_OP.get();
    gui::modal_show(None, theme::theme().accent, Some(if op == Op::Move { "moving" } else { "copying" }), None);
    let (s2, t2) = (source.clone(), target.clone());
    let spawned = std::thread::Builder::new().name("filesop".into()).spawn(move || {
        thread::be_background(Some("filesop"));
        OP_OK.store(op_work(op, &s2, &t2), Ordering::Relaxed);
        gui::post(op_finished);
    });
    if spawned.is_err() {
        // No thread to be had: done here rather than not at all, pause and all.
        OP_OK.store(op_work(op, &source, &target), Ordering::Relaxed);
        op_finished();
        return;
    }
    op_progress_stop();
    OP_PROGRESS.set(Some(Timer::new(OP_PROGRESS_MS, |_| {
        let (total, done) = (OP_TOTAL.load(Ordering::Relaxed), OP_DONE.load(Ordering::Relaxed));
        // No bar until the walk has a total: a rename never gets one.
        gui::modal_progress(if total > 0 { (done * 100 / total) as i32 } else { -1 });
    })));
}

// ---------------------------------------------------------------------------
// The menu's actions
// ---------------------------------------------------------------------------

fn delete_confirmed() {
    let name = acting_on();
    if name.is_empty() {
        return;
    }
    ACTING_ON.with(|a| a.clear());
    let full = child_path(&name);
    let ok = full.as_deref().is_some_and(|f| remove_tree(Path::new(f)));
    // Music in the library leaves it with the files, failure or not: what
    // went, went.
    if let Some(f) = full {
        scan::forget_deleted(&[f]);
    }
    if ok {
        toast::success("files_deleted");
    } else {
        gui::notify_popup("files_could_not_delete_it");
    }
    storage::card_files_recheck();
    rebuild();
}

fn menu_delete() {
    let name = acting_on();
    if name.is_empty() {
        return;
    }
    // The name goes in the question: by the time the dialog is up, which of
    // forty rows the menu belonged to is not obvious.
    let question = trf("files_delete_x_question", &[&name]);
    confirm::show(Some(&question), None, Some("delete"), Some(Box::new(delete_confirmed)));
}

fn name_layer_show(heading: &str, initial: &str) {
    NAME_HEADING.obj().text(&tr(heading));
    let field = NAME_FIELD.obj();
    field.ta_text(initial);
    if let Some(kb) = NAME_KEYBOARD.get() {
        keyboard::reset(kb);
        keyboard::set_field(kb, field);
    }
    let l = NAME_LAYER.obj();
    l.hidden(false);
    l.move_foreground();
}

fn name_layer_hide() {
    NAME_LAYER.obj().hidden(true);
    ACTING_ON.with(|a| a.clear());
    NAMING_NEW_FOLDER.set(false);
}

fn name_accept() {
    let name = NAME_FIELD.obj().ta_get_text();
    let Some(target) = Some(name.as_str()).filter(|n| name_is_usable(n)).and_then(child_path) else {
        gui::notify_popup("files_name_invalid");
        return;
    };
    // Neither may quietly take the place of what is there.
    if fs::symlink_metadata(&target).is_ok() {
        gui::notify_popup("files_name_taken");
        return;
    }
    let ok = if NAMING_NEW_FOLDER.get() {
        let ok = fs::create_dir(&target).is_ok();
        if !ok {
            gui::notify_popup("files_create_failed");
        }
        ok
    } else {
        let ok = child_path(&acting_on()).is_some_and(|from| fs::rename(from, &target).is_ok());
        if !ok {
            gui::notify_popup("files_could_not_rename_it");
        }
        ok
    };
    name_layer_hide();
    if ok {
        storage::card_files_recheck(); // a renamed database is a missing one
        rebuild();
    }
}

// ---------------------------------------------------------------------------
// Choosing where: the same walk, folders only, "here" at the bottom.
// ---------------------------------------------------------------------------

fn pick_rebuild() {
    let list = PICK_LIST.obj();
    list.clean();
    let pick = PICK_PATH.with(|p| p.clone());
    let title = if pick == root() { tr("file_explorer") } else { pick.rsplit('/').next().unwrap_or(&pick).to_owned() };
    PICK_TITLE.obj().text(&title);
    PICK_HERE_LABEL.obj().text(&tr(if PENDING_OP.get() == Op::Move { "files_move_here" } else { "files_copy_here" }));

    let mut names: Vec<String> = fs::read_dir(&pick)
        .map(|rd| {
            rd.filter_map(|e| e.ok())
                .filter(|e| fs::metadata(e.path()).is_ok_and(|m| m.is_dir()))
                .filter_map(|e| e.file_name().into_string().ok())
                .filter(|n| !n.starts_with('.') && !playlist::is_junk_name(n))
                .take(MAX_ENTRIES)
                .collect()
        })
        .unwrap_or_default();
    names.sort_by_key(|n| n.to_ascii_lowercase());

    let accent = theme::theme().accent;
    for name in names {
        let row = card_row(list);
        let label_text = name.clone();
        row.on(LV_EVENT_CLICKED, move |_| {
            if gesture_not_tap() {
                return;
            }
            let next = format!("{}/{name}", PICK_PATH.with(|p| p.clone()));
            if next.len() >= PATH_MAX_LEN {
                gui::notify_popup("files_too_deep");
                return;
            }
            PICK_PATH.with(|p| *p = next);
            pick_rebuild();
            PICK_LIST.obj().scroll_to_y(0, false);
        });
        let g = Obj::image(row);
        g.src(&*ICON_FOLDER);
        g.add_style(&STYLE_ICON, 0);
        g.style_image_recolor(accent, 0);
        g.style_image_recolor_opa(OPA_COVER, 0);
        row_label(row, &label_text);
    }
}

fn pick_hide() {
    PICK_LAYER.obj().hidden(true);
    PENDING_OP.set(Op::None);
    ACTING_ON.with(|a| a.clear());
}

fn pick_here() {
    let name = acting_on();
    if PENDING_OP.get() == Op::None || name.is_empty() {
        return;
    }
    let pick = PICK_PATH.with(|p| p.clone());
    let target = format!("{pick}/{name}");
    let Some(source) = child_path(&name).filter(|_| target.len() < PATH_MAX_LEN + NAME_MAX + 2) else {
        gui::notify_popup("files_too_deep");
        return;
    };
    if pick == path() {
        gui::notify_popup("files_it_is_already_there");
        return;
    }
    if path_is_within(&pick, &source) {
        gui::notify_popup("files_move_into_itself");
        return;
    }
    if fs::symlink_metadata(&target).is_ok() {
        gui::notify_popup("files_name_taken");
        return;
    }
    PICK_LAYER.obj().hidden(true);
    ACTING_ON.with(|a| a.clear());
    op_start(source, target);
}

fn pick_show(op: Op) {
    PENDING_OP.set(op);
    PICK_PATH.with(|p| *p = root());
    pick_rebuild();
    PICK_LIST.obj().scroll_to_y(0, false);
    let l = PICK_LAYER.obj();
    l.hidden(false);
    l.move_foreground();
}

// ---------------------------------------------------------------------------
// The rows
// ---------------------------------------------------------------------------

fn card_row(parent: Obj) -> Obj {
    let row = Obj::button(parent);
    row.size(lv::pct(100), ROW_HEIGHT);
    row.add_style(&STYLE_CARD, 0);
    row.add_style(&STYLE_CARD_PRESSED, LV_STATE_PRESSED);
    row.style_radius(12, 0);
    row.style_border_width(0, 0);
    row.style_shadow_width(0, 0);
    row.style_pad_hor(16, 0);
    row.style_pad_column(14, 0);
    row.flex_flow(LV_FLEX_FLOW_ROW);
    row.flex_align(LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);
    row
}

/// One line, then dots: without a height a long name wraps past the row.
fn row_label(row: Obj, text: &str) {
    let l = Obj::label(row);
    l.text(text);
    l.long_mode(LV_LABEL_LONG_MODE_DOTS);
    l.flex_grow(1);
    l.height(32);
    l.add_style(&STYLE_TEXT, 0);
    l.style_text_font(font::ui22(), 0);
}

fn entry_menu(e: Event, index: usize) {
    if gesture_not_tap() {
        return;
    }
    let Some(en) = ENTRIES.with(|x| x.get(index).cloned()) else { return };
    ACTING_ON.with(|a| *a = en.name);
    let items = [
        Item::new("rename", || {
            let name = acting_on();
            if !name.is_empty() {
                NAMING_NEW_FOLDER.set(false);
                name_layer_show("rename", &name);
            }
        }),
        Item::new("files_move_to", || {
            if !acting_on().is_empty() {
                pick_show(Op::Move)
            }
        }),
        Item::new("files_copy_to", || {
            if !acting_on().is_empty() {
                pick_show(Op::Copy)
            }
        }),
        Item::new("delete", menu_delete),
    ];
    popover::show(e.target(), &items);
}

/// A text file opens to be read and a picture to be looked at; any other
/// file does nothing on a tap (the dots are for the menu); a folder opens.
fn row_clicked(index: usize) {
    if gesture_not_tap() {
        return;
    }
    let Some(en) = ENTRIES.with(|x| x.get(index).cloned()) else { return };
    let Some(full) = child_path(&en.name) else {
        gui::notify_popup("files_too_deep");
        return;
    };
    if !en.dir {
        let ext = ext_of(&en.name);
        if ext_in(ext, EXT_TEXT) {
            if !textview::open(&full) {
                gui::notify_popup("files_text_unreadable");
            }
        } else if ext_in(ext, EXT_IMAGE) {
            imageview::open(&full);
        }
        return;
    }
    if full.len() >= PATH_MAX_LEN {
        gui::notify_popup("files_too_deep");
        return;
    }
    PATH.with(|p| *p = full);
    rebuild();
    FILE_LIST.obj().scroll_to_y(0, false);
}

fn build_row(list: Obj, index: usize, e: &Entry) {
    let row = card_row(list);
    row.event_bubble(true);
    row.on(LV_EVENT_CLICKED, move |_| row_clicked(index));

    let g = Obj::image(row);
    g.src(&**glyph_for(e));
    g.add_style(&STYLE_ICON, 0);
    // What can be entered, in the accent; the rest in the quiet colour.
    let t = theme::theme();
    g.style_image_recolor(if e.dir { t.accent } else { t.text_secondary }, 0);
    g.style_image_recolor_opa(OPA_COVER, 0);
    row_label(row, &e.name);

    // The size, asked of the card only for rows really built.
    if !e.dir {
        if let Some(m) = child_path(&e.name).and_then(|f| fs::metadata(f).ok()) {
            let s = Obj::label(row);
            s.text(&human_size(m.len()));
            s.add_style(&STYLE_TEXT_DIM, 0);
            s.style_text_font(font::ui18(), 0);
        }
    }

    let dots = Obj::button(row);
    dots.size(44, 44);
    dots.style_bg_opa(OPA_TRANSP, 0);
    dots.style_border_width(0, 0);
    dots.style_shadow_width(0, 0);
    dots.style_pad_all(0, 0);
    dots.on(LV_EVENT_CLICKED, move |ev| entry_menu(ev, index));
    let dg = Obj::image(dots);
    dg.src(&*ICON_ELLIPSIS_VERTICAL);
    dg.add_style(&STYLE_ICON, 0);
    dg.style_image_opa(OPA_60, 0);
    dg.center();
}

fn rows_add(n: usize) {
    let list = FILE_LIST.obj();
    let from = BUILT.get();
    let batch: Vec<Entry> = ENTRIES.with(|x| x.iter().skip(from).take(n).cloned().collect());
    for (k, e) in batch.iter().enumerate() {
        build_row(list, from + k, e);
    }
    BUILT.set(from + batch.len());
}

/// Until there is something below the fold, so a scroll can ask for more.
fn rows_fill() {
    let list = FILE_LIST.obj();
    for _ in 0..4 {
        if BUILT.get() >= ENTRIES.with(|x| x.len()) {
            return;
        }
        list.update_layout();
        if list.scroll_bottom() > 0 {
            return;
        }
        rows_add(ROWS_MORE);
    }
}

/// The folder's own name; the card's is the page's.
fn title_refresh() {
    let p = path();
    let text = if p == root() { tr("file_explorer") } else { p.rsplit('/').next().unwrap_or(&p).to_owned() };
    TITLE.obj().text(&text);
}

fn rebuild() {
    REBUILDING.set(true);
    let list = FILE_LIST.obj();
    list.clean();
    let entries = read_folder(&path());
    let empty = entries.is_empty();
    ENTRIES.with(|x| *x = entries);
    BUILT.set(0);
    title_refresh();
    REBUILDING.set(false);
    if empty {
        let l = Obj::label(list);
        l.text(&tr("files_this_folder_is_empty"));
        l.style_text_align(LV_TEXT_ALIGN_CENTER, 0);
        l.width(lv::pct(100));
        l.add_style(&STYLE_TEXT_DIM, 0);
        l.style_text_font(font::ui22(), 0);
        l.style_pad_top(80, 0);
        return;
    }
    rows_add(ROWS_FIRST);
    rows_fill();
}

fn up_one(p: &str) -> Option<String> {
    match p.rfind('/') {
        Some(i) if i > 0 => Some(p[..i].to_owned()),
        _ => None,
    }
}

/// The chevron goes up a folder while there is one, and off the page from
/// the card's root; inside the dialog or the picker it closes or walks those.
fn back_guard() -> bool {
    if NAME_LAYER.get().is_some_and(|l| !l.is_hidden()) {
        name_layer_hide();
        return true;
    }
    if PICK_LAYER.get().is_some_and(|l| !l.is_hidden()) {
        let pick = PICK_PATH.with(|p| p.clone());
        if pick != root() {
            if let Some(up) = up_one(&pick) {
                PICK_PATH.with(|p| *p = up);
                pick_rebuild();
                PICK_LIST.obj().scroll_to_y(0, false);
                return true;
            }
        }
        pick_hide();
        return true;
    }
    let p = path();
    if p == root() {
        return false;
    }
    let Some(up) = up_one(&p) else { return false };
    PATH.with(|x| *x = up);
    rebuild();
    FILE_LIST.obj().scroll_to_y(0, false);
    true
}

fn back_guard_peek() -> bool {
    NAME_LAYER.get().is_some_and(|l| !l.is_hidden()) || PICK_LAYER.get().is_some_and(|l| !l.is_hidden()) || path() != root()
}

pub fn open() {
    PATH.with(|p| *p = root());
    if let Some(s) = FILESPAGE.get() {
        switcher::switch_screen(s);
    }
}

fn icon_button(parent: Obj, cfg: &GuiConfig, glyph: &'static Icon, cb: fn()) -> Obj {
    let b = Obj::button(parent);
    b.size(56, 56);
    b.align(LV_ALIGN_TOP_RIGHT, -cfg.padding, cfg.padding + cfg.top_bar_height);
    b.style_bg_opa(OPA_TRANSP, 0);
    b.style_border_width(0, 0);
    b.style_shadow_width(0, 0);
    b.style_pad_all(0, 0);
    b.on(LV_EVENT_CLICKED, move |_| cb());
    let i = Obj::image(b);
    i.src(&**glyph);
    i.add_style(&STYLE_ICON, 0);
    i.style_image_recolor_opa(OPA_COVER, 0);
    i.center();
    b
}

fn layer(screen: Obj, cfg: &GuiConfig) -> Obj {
    let l = Obj::new_obj(screen);
    l.size(cfg.screen_width, cfg.screen_height);
    l.align(LV_ALIGN_TOP_LEFT, 0, 0);
    l.add_style(&STYLE_SCREEN, 0);
    l.style_bg_opa(OPA_COVER, 0);
    l.bare();
    l.hidden(true);
    l
}

fn heading(parent: Obj, cfg: &GuiConfig, key: &str) -> Obj {
    let h = Obj::label(parent);
    h.text(&tr(key));
    h.add_style(&STYLE_TEXT, 0);
    h.style_text_font(font::ui24(), 0);
    h.align(LV_ALIGN_TOP_LEFT, cfg.padding + 56 + 14, cfg.padding + cfg.top_bar_height + 10);
    h
}

pub fn init(cfg: &GuiConfig) {
    let r = if cfg.sd_root_path.is_empty() { "/".to_owned() } else { cfg.sd_root_path.clone() };
    ROOT.with(|x| *x = r.clone());
    PATH.with(|x| *x = r);

    let screen = FILESPAGE.obj();
    screen.add_style(&STYLE_SCREEN, 0);
    let title = settingsrow::title(screen, cfg, "file_explorer");
    settingsrow::title_corner_slots(Some(title), cfg, 1);
    TITLE.set(Some(title));

    // About the folder, not an entry: a corner button, not a menu row.
    icon_button(screen, cfg, &ICON_FOLDER_NEW, || {
        ACTING_ON.with(|a| a.clear());
        NAMING_NEW_FOLDER.set(true);
        name_layer_show("files_new_folder", "");
    });

    let top = settingsrow::content_top(cfg);
    let list = Obj::new_obj(screen);
    list.size(lv::pct(100), cfg.screen_height - top);
    list.align(LV_ALIGN_TOP_LEFT, 0, top);
    list.style_bg_opa(OPA_TRANSP, 0);
    list.style_border_width(0, 0);
    list.style_radius(0, 0);
    list.style_pad_hor(cfg.padding, 0);
    list.style_pad_ver(0, 0);
    list.style_pad_gap(8, 0);
    list.scroll_dir(LV_DIR_VER);
    list.flex_flow(LV_FLEX_FLOW_COLUMN);
    // Here: an empty folder has no rows and still answers the swipe back.
    list.event_bubble(true);
    list.on(LV_EVENT_SCROLL, move |_| {
        if REBUILDING.get() || BUILT.get() >= ENTRIES.with(|x| x.len()) {
            return;
        }
        if list.scroll_bottom() < list.get_height() {
            rows_add(ROWS_MORE);
        }
    });
    FILE_LIST.set(Some(list));

    // The naming dialog.
    let nl = layer(screen, cfg);
    NAME_LAYER.set(Some(nl));
    NAME_HEADING.set(Some(heading(nl, cfg, "files_new_folder")));
    icon_button(nl, cfg, &ICON_CLOSE, name_layer_hide);
    let field = Obj::textarea(nl);
    field.ta_one_line(true);
    field.ta_max_length(NAME_MAX as u32);
    field.ta_placeholder(&tr("name"));
    field.size(cfg.screen_width - 2 * cfg.padding, 62);
    field.scrollbar_mode(LV_SCROLLBAR_MODE_OFF);
    field.align(LV_ALIGN_TOP_LEFT, cfg.padding, cfg.padding + cfg.top_bar_height + 60);
    field.add_style(&STYLE_CARD, 0);
    field.style_radius(12, 0);
    field.style_border_width(0, 0);
    field.style_shadow_width(0, 0);
    field.style_pad_all(14, 0);
    field.style_text_font(font::ui24(), 0);
    keyboard::style_caret(field);
    NAME_FIELD.set(Some(field));
    NAME_KEYBOARD.set(Some(keyboard::create(nl, cfg.screen_width, 316, field, Accept::Text("ok"), name_accept)));

    // The destination picker.
    let pl = layer(screen, cfg);
    PICK_LAYER.set(Some(pl));
    PICK_TITLE.set(Some(heading(pl, cfg, "file_explorer")));
    icon_button(pl, cfg, &ICON_CLOSE, pick_hide);
    // The button first, so the list is sized against what it leaves.
    let here = Obj::button(pl);
    here.size(cfg.screen_width - 2 * cfg.padding, 64);
    here.align(LV_ALIGN_BOTTOM_MID, 0, -cfg.padding);
    here.style_radius(14, 0);
    here.style_bg_color(theme::theme().accent, 0);
    here.style_border_width(0, 0);
    here.style_shadow_width(0, 0);
    here.on(LV_EVENT_CLICKED, |_| pick_here());
    let hl = Obj::label(here);
    hl.text(&tr("files_move_here"));
    hl.style_text_color(lv::WHITE, 0);
    hl.style_text_font(font::ui24(), 0);
    hl.center();
    PICK_HERE_LABEL.set(Some(hl));

    let plist = Obj::new_obj(pl);
    plist.size(lv::pct(100), cfg.screen_height - top - 64 - 2 * cfg.padding);
    plist.align(LV_ALIGN_TOP_LEFT, 0, top);
    plist.style_bg_opa(OPA_TRANSP, 0);
    plist.style_border_width(0, 0);
    plist.style_radius(0, 0);
    plist.style_pad_hor(cfg.padding, 0);
    plist.style_pad_ver(0, 0);
    plist.style_pad_gap(8, 0);
    plist.scroll_dir(LV_DIR_VER);
    plist.flex_flow(LV_FLEX_FLOW_COLUMN);
    PICK_LIST.set(Some(plist));

    screen.on(LV_EVENT_SCREEN_LOADED, |_| rebuild());
    switcher::attach_back_gesture(Some(list));
    switcher::set_back_guard(Some(screen), back_guard);
    switcher::set_back_guard_peek(Some(screen), back_guard_peek);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_sizes_and_trees() {
        assert_eq!(human_size(512), "512 B");
        assert_eq!(human_size(2048), "2 KB");
        assert_eq!(human_size(5 * 1048576 + 1), "5.0 MB");
        assert!(name_is_usable("a.flac") && !name_is_usable("..") && !name_is_usable("a/b"));
        assert!(path_is_within("/sd/a/b", "/sd/a") && path_is_within("/sd/a", "/sd/a") && !path_is_within("/sd/ab", "/sd/a"));
        assert!(std::ptr::eq(glyph_for(&Entry { name: "x.FLAC".into(), dir: false }), &ICON_FILES_MUSIC));
        assert!(ext_is_known("cover.jpg") && !ext_is_known("Music"));

        let base = std::env::temp_dir().join(format!("sonix-files-{}", std::process::id()));
        let src = base.join("src");
        fs::create_dir_all(src.join("sub")).unwrap();
        fs::write(src.join("a.txt"), b"hello").unwrap();
        fs::write(src.join("sub/b.txt"), b"world!").unwrap();
        assert_eq!(tree_bytes(&src), 11);
        assert!(copy_tree(&src, &base.join("copy")));
        assert_eq!(fs::read(base.join("copy/sub/b.txt")).unwrap(), b"world!");
        let names: Vec<_> = read_folder(src.to_str().unwrap()).into_iter().map(|e| (e.name, e.dir)).collect();
        assert_eq!(names, [("sub".to_owned(), true), ("a.txt".to_owned(), false)]);
        assert!(remove_tree(&base));
        assert!(!base.exists());
    }
}
