//! AutoEq search (peqautoeq.c): find a pair of headphones in the AutoEq
//! database, download its ParametricEQ.txt, save it as a PEQ preset and apply
//! it. The index and the profiles are cached under .local/autoeq on the card;
//! the network work runs on a worker thread, one job at a time.

use crate::lv::{self, font, sys::*, Obj, Ui, UiRef, OPA_TRANSP};
use crate::shell::gui::{self, GuiConfig};
use crate::shell::icons::*;
use crate::shell::keyboard::{self, Accept, Keyboard};
use crate::shell::theme::{STYLE_CARD, STYLE_ICON, STYLE_TEXT_DIM};
use crate::shell::{settingsrow, switcher, toast};
use sonix_system::audio::eq::peq;
use sonix_system::core::lang::tr;
use sonix_system::core::thread;
use sonix_system::net::{http, wifi};
use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

const RESULT_MAX: usize = 20;
const INDEX_MAX: usize = 4 * 1024 * 1024;
const PROFILE_MAX: usize = 128 * 1024;

const INDEX_URL: &str = "https://raw.githubusercontent.com/jaakkopasanen/AutoEq/refs/heads/master/results/INDEX.md";
const RESULTS_URL: &str = "https://raw.githubusercontent.com/jaakkopasanen/AutoEq/refs/heads/master/results/";

#[derive(Clone, Default, Debug, PartialEq)]
struct Profile {
    name: String,
    path: String,
    source: String,
    display: String,
    duplicate_name: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Action {
    Search,
    UpdateDatabase,
    DownloadProfile,
}

struct Job {
    action: Action,
    query: String,
    error: String,
    selected: Profile,
    results: Vec<Profile>,
    preset: String,
    cache: String,
    profile_text: Vec<u8>,
}

impl Job {
    fn new(action: Action) -> Job {
        Job {
            action,
            query: String::new(),
            error: String::new(),
            selected: Profile::default(),
            results: Vec::new(),
            preset: String::new(),
            cache: String::new(),
            profile_text: Vec::new(),
        }
    }
}

/// The card's root, for the worker as well as the UI thread.
static SD_ROOT: Mutex<String> = Mutex::new(String::new());
static JOB_BUSY: AtomicBool = AtomicBool::new(false);

static SEARCH_SCREEN: Ui<Option<Obj>> = Ui::new(None);
static SEARCH_FIELD: Ui<Option<Obj>> = Ui::new(None);
static SEARCH_LIST: Ui<Option<Obj>> = Ui::new(None);
static RESULTS_SCREEN: Ui<Option<Obj>> = Ui::new(None);
static RESULTS_EMPTY: Ui<Option<Obj>> = Ui::new(None);
static SEARCH_KEYBOARD: Ui<Option<Keyboard>> = Ui::new(None);
static RESULT_ITEMS: UiRef<Vec<Profile>> = UiRef::new(Vec::new());
static RELOAD_CB: Ui<Option<fn()>> = Ui::new(None);

/// The search page, once built.
pub fn screen() -> Option<Obj> {
    SEARCH_SCREEN.get()
}

/// What the PEQ page redraws after a profile is applied.
pub fn set_reload_cb(cb: fn()) {
    RELOAD_CB.set(Some(cb));
}

// ---------------------------------------------------------------------------
// Paths and files
// ---------------------------------------------------------------------------

struct Paths {
    local: String,
    autoeq: String,
    profiles: String,
    index: String,
}

fn sd_root() -> String {
    SD_ROOT.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

fn paths() -> Option<Paths> {
    let root = sd_root();
    if root.is_empty() {
        return None;
    }
    let local = format!("{root}/.local");
    let autoeq = format!("{local}/autoeq");
    Some(Paths { profiles: format!("{autoeq}/profiles"), index: format!("{autoeq}/INDEX.md"), local, autoeq })
}

fn make_dir(path: &str) -> bool {
    std::fs::create_dir(path).is_ok() || std::fs::metadata(path).is_ok_and(|m| m.is_dir())
}

fn ensure_dirs() -> Option<Paths> {
    let p = paths()?;
    (make_dir(&p.local) && make_dir(&p.autoeq) && make_dir(&p.profiles)).then_some(p)
}

/// Through a temporary file, so a half-written file never takes the name.
fn write_file(path: &str, data: &[u8]) -> bool {
    let temp = format!("{path}.tmp");
    if std::fs::write(&temp, data).is_ok() && std::fs::rename(&temp, path).is_ok() {
        return true;
    }
    let _ = std::fs::remove_file(&temp);
    false
}

fn read_file(path: &str, max: usize) -> Option<Vec<u8>> {
    let size = std::fs::metadata(path).ok()?.len();
    if size > max as u64 {
        return None;
    }
    std::fs::read(path).ok()
}

// ---------------------------------------------------------------------------
// The job slot
// ---------------------------------------------------------------------------

fn begin_job() -> bool {
    JOB_BUSY.compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire).is_ok()
}

fn end_job() {
    JOB_BUSY.store(false, Ordering::Release);
}

fn is_busy() -> bool {
    JOB_BUSY.load(Ordering::Acquire)
}

// ---------------------------------------------------------------------------
// Parsing INDEX.md
// ---------------------------------------------------------------------------

/// FNV-1a.
fn hash_text(text: &[u8]) -> u32 {
    text.iter().fold(2166136261u32, |h, &b| (h ^ b as u32).wrapping_mul(16777619))
}

/// Case-insensitive substring; an empty query matches everything.
fn has_text(text: &str, query: &str) -> bool {
    query.is_empty() || text.to_ascii_lowercase().contains(&query.to_ascii_lowercase())
}

/// Who measured it: "by [oratory1990](...)" after the link, else the folder
/// the profile sits in, else just AutoEq.
fn profile_source(meta: &str, path: &str) -> String {
    let mut meta = meta.trim_start_matches([' ', '\t']);
    meta = meta.strip_prefix("by ").unwrap_or(meta);
    let mut source = if let Some(rest) = meta.strip_prefix('[') {
        rest.find(']').map(|e| rest[..e].trim_end().to_owned()).unwrap_or_default()
    } else {
        meta.trim_end().to_owned()
    };
    if source.is_empty() {
        if let Some(last) = path.rfind('/').filter(|&l| l > 0) {
            let parent = &path[..last];
            let start = parent.rfind('/').map_or(0, |s| s + 1);
            source = parent[start..].trim_end().to_owned();
        }
    }
    if source.is_empty() {
        source = "AutoEq".to_owned();
    }
    source
}

/// A model listed more than once gets its source after the name.
fn finish_result_names(results: &mut [Profile]) {
    let names: Vec<String> = results.iter().map(|r| r.name.clone()).collect();
    for r in results.iter_mut() {
        let matches = names.iter().filter(|n| n.eq_ignore_ascii_case(&r.name)).count();
        r.duplicate_name = r.duplicate_name || matches > 1;
        r.display = if r.duplicate_name { format!("{} [{}]", r.name, r.source) } else { r.name.clone() };
    }
}

// INDEX.md is Markdown; balance parentheses so profile paths containing them
// remain intact while parsing the link target.
fn parse_index(text: &str, query: &str) -> Vec<Profile> {
    let mut results: Vec<Profile> = Vec::new();
    for line in text.split('\n') {
        if line.len() >= 2048 {
            continue;
        }
        let row = line.trim_end();
        let Some(start) = row.find("- [") else { continue };
        let after = start + 3;
        let Some(name_end) = row[after..].find("](").map(|i| after + i) else { continue };
        let mut depth = 1;
        let mut path_end = None;
        for (i, b) in row.bytes().enumerate().skip(name_end + 2) {
            if b == b'(' {
                depth += 1;
            } else if b == b')' {
                depth -= 1;
                if depth == 0 {
                    path_end = Some(i);
                    break;
                }
            }
        }
        let Some(path_end) = path_end else { continue };
        if !has_text(&row[after..], query) {
            continue;
        }
        let name = &row[after..name_end];
        let path = &row[name_end + 2..path_end];
        if name.is_empty() || name.len() >= 128 || path.is_empty() || path.len() >= 512 {
            continue;
        }
        let mut item = Profile {
            name: name.to_owned(),
            path: path.to_owned(),
            source: profile_source(&row[path_end + 1..], path),
            ..Default::default()
        };
        let mut duplicate = false;
        for r in results.iter_mut() {
            if r.name.eq_ignore_ascii_case(&item.name) {
                if r.path == item.path {
                    duplicate = true;
                    break;
                }
                r.duplicate_name = true;
                item.duplicate_name = true;
            }
        }
        if !duplicate && results.len() < RESULT_MAX {
            results.push(item);
        }
    }
    finish_result_names(&mut results);
    results
}

/// Percent-encodes a repository path, keeping its slashes and any escapes
/// already in it. None for what cannot be a plain file path.
fn encode_path(input: &str) -> Option<String> {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let b = input.as_bytes();
    let mut out = String::with_capacity(b.len() * 3);
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        if c == b'/' || c.is_ascii_alphanumeric() || b"-_.~".contains(&c) {
            out.push(c as char);
        } else if c == b'%' && i + 2 < b.len() && b[i + 1].is_ascii_hexdigit() && b[i + 2].is_ascii_hexdigit() {
            out.push('%');
            out.push(b[i + 1] as char);
            out.push(b[i + 2] as char);
            i += 2;
        } else {
            if matches!(c, b'?' | b'#' | b'\\') {
                return None;
            }
            out.push('%');
            out.push(HEX[(c >> 4) as usize] as char);
            out.push(HEX[(c & 15) as usize] as char);
        }
        i += 1;
    }
    Some(out)
}

fn make_profile_url(item: &Profile) -> Option<String> {
    let path = item.path.strip_prefix("./").unwrap_or(&item.path);
    let encoded = encode_path(path)?;
    let file = http::url_encode(&format!("{} ParametricEQ.txt", item.name));
    Some(format!("{RESULTS_URL}{encoded}/{file}"))
}

/// At most `limit` bytes of whole characters, with what a file name cannot
/// hold turned into dashes.
fn copy_name_part(source: &str, limit: usize) -> String {
    let mut out = String::new();
    for ch in source.chars() {
        if out.len() + ch.len_utf8() > limit {
            break;
        }
        out.push(if "/\\:*?\"<>|".contains(ch) { '-' } else { ch });
    }
    out
}

fn preset_name(item: &Profile) -> String {
    if !item.duplicate_name {
        return copy_name_part(&item.name, 100);
    }
    let model = copy_name_part(&item.name, 66);
    let mut source = copy_name_part(&item.source, 24);
    if source.is_empty() {
        source = "AutoEq".to_owned();
    }
    format!("{model} [{source}]")
}

fn cache_path(profiles_dir: &str, item: &Profile) -> String {
    // Hash the profile name and source path to keep same-name profiles separate.
    let hash = hash_text(item.name.as_bytes()) ^ hash_text(item.path.as_bytes());
    format!("{profiles_dir}/{hash:08x}.txt")
}

// ---------------------------------------------------------------------------
// The worker
// ---------------------------------------------------------------------------

fn http_error_or(key: &str) -> String {
    http::last_error().filter(|e| !e.is_empty()).unwrap_or_else(|| tr(key))
}

fn download_index(p: &Paths, job: &mut Job) -> bool {
    let temp = format!("{}/INDEX.md.tmp", p.autoeq);
    let Some(mut stream) = http::Stream::open(INDEX_URL, 35) else {
        job.error = http_error_or("peq_autoeq_error_index_download");
        return false;
    };
    if stream.content_length > INDEX_MAX as i64 {
        job.error = tr("peq_autoeq_error_index_download");
        return false;
    }
    let expected = stream.content_length;
    let Ok(mut file) = std::fs::File::create(&temp) else {
        job.error = tr("peq_autoeq_error_database_save");
        return false;
    };

    let mut buffer = vec![0u8; 8192];
    let mut total = 0usize;
    let (mut too_large, mut read_failed, mut write_failed) = (false, false, false);
    loop {
        let count = stream.read(&mut buffer);
        if count < 0 {
            read_failed = true;
            break;
        }
        if count == 0 {
            break;
        }
        let count = count as usize;
        if total + count > INDEX_MAX {
            too_large = true;
            break;
        }
        if file.write_all(&buffer[..count]).is_err() {
            write_failed = true;
            break;
        }
        total += count;
    }
    drop(stream);
    if file.sync_all().is_err() {
        write_failed = true;
    }
    drop(file);
    if !write_failed && expected > 0 && total as i64 != expected {
        read_failed = true;
    }
    if total == 0 {
        read_failed = true;
    }
    if !too_large && !read_failed && !write_failed && std::fs::rename(&temp, &p.index).is_ok() {
        return true;
    }
    let _ = std::fs::remove_file(&temp);
    job.error = tr(if too_large || read_failed { "peq_autoeq_error_index_download" } else { "peq_autoeq_error_database_save" });
    false
}

fn load_search_results(p: &Paths, job: &mut Job) -> bool {
    let cached = std::fs::metadata(&p.index).is_ok_and(|m| m.len() > 0 && m.len() <= INDEX_MAX as u64);
    if !cached && !download_index(p, job) {
        return false;
    }
    let Some(index) = read_file(&p.index, INDEX_MAX) else {
        job.error = tr("peq_autoeq_error_database_save");
        return false;
    };
    job.results = parse_index(&String::from_utf8_lossy(&index), &job.query);
    true
}

fn clear_profile_cache(p: &Paths) -> bool {
    let Ok(dir) = std::fs::read_dir(&p.profiles) else { return false };
    let mut ok = true;
    for entry in dir {
        match entry {
            Ok(e) => ok &= std::fs::remove_file(e.path()).is_ok(),
            Err(_) => ok = false,
        }
    }
    ok
}

fn download_profile(job: &mut Job) -> bool {
    if let Some(text) = read_file(&job.cache, PROFILE_MAX) {
        job.profile_text = text;
        return true;
    }
    let Some(url) = make_profile_url(&job.selected) else {
        job.error = tr("peq_autoeq_error_profile_url");
        return false;
    };
    let Some(text) = http::get(&url, PROFILE_MAX, 30) else {
        job.error = http_error_or("peq_autoeq_error_profile_download");
        return false;
    };
    write_file(&job.cache, &text);
    job.profile_text = text;
    true
}

fn worker(mut job: Job) {
    thread::be_background(Some("autoeq"));
    match ensure_dirs() {
        None => job.error = tr("peq_autoeq_need_card"),
        Some(p) => match job.action {
            Action::Search => {
                load_search_results(&p, &mut job);
            }
            Action::UpdateDatabase => {
                if download_index(&p, &mut job) && !clear_profile_cache(&p) {
                    job.error = tr("peq_autoeq_error_clear_profile_cache");
                }
            }
            Action::DownloadProfile => {
                download_profile(&mut job);
            }
        },
    }
    if !gui::post(move || job_done(job)) {
        end_job();
    }
}

fn start_job(job: Job, busy_key: &str) -> bool {
    if !begin_job() {
        return false;
    }
    toast::busy(busy_key);
    if std::thread::Builder::new().name("autoeq".into()).spawn(move || worker(job)).is_err() {
        end_job();
        toast::busy_end();
        toast::error("peq_autoeq_error_start");
        return false;
    }
    true
}

// ---------------------------------------------------------------------------
// Back on the UI thread
// ---------------------------------------------------------------------------

fn save_and_apply(job: &Job) -> bool {
    let root = sd_root();
    let peq_dir = format!("{root}/PEQ");
    if root.is_empty() || !make_dir(&peq_dir) {
        toast::error("peq_autoeq_error_peq_folder");
        return false;
    }

    let id = hash_text(job.preset.as_bytes()) ^ hash_text(&job.profile_text);
    let stage_name = format!("AutoEq Stage {id:08x}");
    let stage_path = format!("{peq_dir}/{stage_name}.txt");
    let preset_path = format!("{peq_dir}/{}.txt", job.preset);
    if !write_file(&stage_path, &job.profile_text) {
        toast::error("peq_autoeq_error_save_profile");
        return false;
    }

    // Load the stage file through the regular PEQ parser before renaming it, so
    // a download with no supported filters cannot replace an existing preset.
    let Some(ignored) = peq::preset_load(&stage_name) else {
        let _ = std::fs::remove_file(&stage_path);
        toast::error("peq_autoeq_error_unsupported_profile");
        return false;
    };
    let replaced = match std::fs::metadata(&preset_path) {
        Ok(_) => true,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
        Err(_) => {
            let _ = std::fs::remove_file(&stage_path);
            toast::error("peq_autoeq_error_save_preset");
            return false;
        }
    };
    if std::fs::rename(&stage_path, &preset_path).is_err() {
        let _ = std::fs::remove_file(&stage_path);
        toast::error("peq_autoeq_error_save_preset");
        return false;
    }

    peq::set_enabled(true);
    if let Some(cb) = RELOAD_CB.get() {
        cb();
    }
    if replaced && ignored > 0 {
        toast::success(&format!("{} {}", tr("peq_autoeq_unsupported_filters"), tr("peq_autoeq_profile_applied_replaced")));
    } else if replaced {
        toast::success("peq_autoeq_profile_applied_replaced");
    } else if ignored > 0 {
        toast::success("peq_autoeq_unsupported_filters");
    } else {
        toast::success("peq_autoeq_profile_applied");
    }
    if let Some(s) = super::peqpage::screen() {
        switcher::switch_screen_return_to(s);
    }
    true
}

fn rebuild_results(results: Vec<Profile>) {
    let (Some(list), Some(empty), Some(screen)) = (SEARCH_LIST.get(), RESULTS_EMPTY.get(), RESULTS_SCREEN.get()) else { return };
    list.clean();
    for (i, r) in results.iter().enumerate() {
        let (row, _) = settingsrow::add(list, &r.display, false, move |_| result_clicked(i));
        settingsrow::name_lines(Some(row), 2);
    }
    empty.hidden(!results.is_empty());
    RESULT_ITEMS.with(|v| *v = results);
    switcher::switch_screen(screen);
}

fn job_done(job: Job) {
    end_job();
    toast::busy_end();
    if !job.error.is_empty() {
        toast::error(&job.error);
        return;
    }
    match job.action {
        Action::Search => {
            if SEARCH_SCREEN.get() == Some(lv::screen_active()) {
                rebuild_results(job.results);
            }
        }
        Action::UpdateDatabase => toast::success("peq_autoeq_database_updated"),
        Action::DownloadProfile => {
            save_and_apply(&job);
        }
    }
}

fn result_clicked(index: usize) {
    if switcher::back_drag_active() || is_busy() {
        return;
    }
    let Some(selected) = RESULT_ITEMS.with(|v| v.get(index).cloned()) else { return };
    let Some(p) = paths() else {
        toast::error("peq_autoeq_need_card");
        return;
    };
    let mut job = Job::new(Action::DownloadProfile);
    job.preset = preset_name(&selected);
    job.cache = cache_path(&p.profiles, &selected);
    job.selected = selected;
    start_job(job, "peq_autoeq_downloading_profile");
}

fn search_accept() {
    let typed = SEARCH_FIELD.get().map(|f| f.ta_get_text()).unwrap_or_default();
    let query = typed.trim();
    if query.is_empty() {
        toast::error("peq_autoeq_enter_name");
        return;
    }
    let mut job = Job::new(Action::Search);
    job.query = query.chars().take(127).collect();
    start_job(job, "peq_autoeq_downloading_database");
}

/// Wi-Fi up with an address. Always on the host build, which has no Wi-Fi.
pub fn network_ready() -> bool {
    if cfg!(not(target_arch = "mips")) {
        return true;
    }
    let s = wifi::status();
    s.state == wifi::State::Connected && !s.ip.is_empty()
}

/// True, after saying why, when there is no network for AutoEq.
pub fn network_needed() -> bool {
    if network_ready() {
        return false;
    }
    gui::notify_popup("peq_autoeq_only_works_over_wi_fi");
    true
}

fn update_database() {
    if is_busy() || network_needed() {
        return;
    }
    start_job(Job::new(Action::UpdateDatabase), "peq_autoeq_downloading_database");
}

fn build_pages(cfg: &GuiConfig) {
    let search_screen = Obj::screen();
    SEARCH_SCREEN.set(Some(search_screen));
    let container = settingsrow::page(search_screen, cfg, "peq_autoeq_search");
    container.height(cfg.screen_height - settingsrow::content_top(cfg) - 316);

    let field = Obj::textarea(container);
    field.ta_one_line(true);
    field.ta_max_length(120);
    field.ta_placeholder(&tr("peq_autoeq_headphones"));
    field.size(lv::pct(100), 62);
    field.add_style(&STYLE_CARD, 0);
    field.style_radius(12, 0);
    field.style_border_width(0, 0);
    field.style_pad_all(14, 0);
    field.style_text_font(font::ui24(), 0);
    keyboard::style_caret(field);
    SEARCH_FIELD.set(Some(field));

    // The database download sits in the title's corner.
    settingsrow::title_corner_slots(settingsrow::page_title(search_screen), cfg, 1);
    let update_btn = Obj::button(search_screen);
    update_btn.size(56, 56);
    update_btn.style_bg_opa(OPA_TRANSP, 0);
    update_btn.style_border_width(0, 0);
    update_btn.style_shadow_width(0, 0);
    update_btn.style_pad_all(0, 0);
    update_btn.align(LV_ALIGN_TOP_RIGHT, -cfg.padding, cfg.padding + cfg.top_bar_height);
    update_btn.on(LV_EVENT_CLICKED, |_| update_database());
    let update_icon = Obj::image(update_btn);
    update_icon.src(&*ICON_AUTOEQ_UPDATE);
    update_icon.add_style(&STYLE_ICON, 0);
    update_icon.center();

    SEARCH_KEYBOARD.set(Some(keyboard::create(search_screen, cfg.screen_width, 316, field, Accept::Icon(&ICON_SEARCH), search_accept)));

    let results_screen = Obj::screen();
    RESULTS_SCREEN.set(Some(results_screen));
    SEARCH_LIST.set(Some(settingsrow::page(results_screen, cfg, "peq_autoeq_results")));
    let empty = Obj::label(results_screen);
    empty.text(&tr("peq_autoeq_no_results"));
    empty.add_style(&STYLE_TEXT_DIM, 0);
    empty.style_text_font(font::ui24(), 0);
    empty.width(cfg.screen_width - 2 * cfg.padding);
    empty.style_text_align(LV_TEXT_ALIGN_CENTER, 0);
    empty.align(LV_ALIGN_TOP_MID, 0, settingsrow::content_top(cfg) + 100);
    empty.hidden(true);
    RESULTS_EMPTY.set(Some(empty));
}

pub fn init(cfg: &GuiConfig) {
    *SD_ROOT.lock().unwrap_or_else(|e| e.into_inner()) = cfg.sd_root_path.clone();
    build_pages(cfg);
}

/// Opens the search with an empty field and the keyboard up.
pub fn open() {
    let (Some(screen), Some(field)) = (SEARCH_SCREEN.get(), SEARCH_FIELD.get()) else { return };
    field.ta_text("");
    if let Some(kb) = SEARCH_KEYBOARD.get() {
        keyboard::reset(kb);
    }
    switcher::switch_screen(screen);
    field.add_state(LV_STATE_FOCUSED);
    field.send_event(LV_EVENT_FOCUSED, std::ptr::null_mut());
}

#[cfg(test)]
mod tests {
    use super::*;

    const INDEX: &str = "# Index\n\
- [Sennheiser HD 600](./oratory1990/over-ear/Sennheiser HD 600) by [oratory1990](https://x)\n\
- [Sennheiser HD 600](./crinacle/GRAS 43AG-7 over-ear/Sennheiser HD 600) by crinacle on GRAS\n\
- [Sennheiser HD 600](./oratory1990/over-ear/Sennheiser HD 600) by [oratory1990](https://x)\n\
- [Foo (v2)](./Rtings/in-ear/Foo (v2))\n\
- [Sony WH-1000XM4](./Rtings/over-ear/Sony WH-1000XM4) \n";

    #[test]
    fn index_parses_duplicates_and_parentheses() {
        let r = parse_index(INDEX, "hd 600");
        assert_eq!(r.len(), 2);
        assert_eq!(r[0].source, "oratory1990");
        assert_eq!(r[1].source, "crinacle on GRAS");
        assert_eq!(r[0].display, "Sennheiser HD 600 [oratory1990]");
        let r = parse_index(INDEX, "foo");
        assert_eq!(r[0].path, "./Rtings/in-ear/Foo (v2)");
        assert_eq!(r[0].source, "in-ear");
        assert_eq!(r[0].display, "Foo (v2)");
        assert_eq!(parse_index(INDEX, "").len(), 4);
    }

    #[test]
    fn urls_and_names() {
        assert_eq!(encode_path("a b/c%20d").as_deref(), Some("a%20b/c%20d"));
        assert_eq!(encode_path("a?b"), None);
        let p = Profile { name: "Foo (v2)".into(), path: "./Rtings/in-ear/Foo (v2)".into(), ..Default::default() };
        assert_eq!(
            make_profile_url(&p).unwrap(),
            format!("{RESULTS_URL}Rtings/in-ear/Foo%20%28v2%29/Foo%20%28v2%29%20ParametricEQ.txt")
        );
        assert_eq!(copy_name_part("a/b:c", 100), "a-b-c");
        assert_eq!(copy_name_part("aé", 2), "a");
        let d = Profile { name: "X".into(), source: "".into(), duplicate_name: true, ..Default::default() };
        assert_eq!(preset_name(&d), "X [AutoEq]");
        assert_eq!(hash_text(b""), 2166136261);
        assert_eq!(cache_path("/p", &p).len(), "/p/".len() + 12);
    }

    #[test]
    fn page_builds_and_loads() {
        use crate::testutil::{with_lvgl, H, W};
        with_lvgl(|| {
            let cfg = GuiConfig { screen_width: W, screen_height: H, padding: 12, top_bar_height: 48, sd_root_path: "/tmp".into() };
            init(&cfg);
            let s = screen().unwrap();
            s.send_event(LV_EVENT_SCREEN_LOADED, std::ptr::null_mut());
            rebuild_results(vec![Profile { display: "A".into(), ..Default::default() }]);
        });
    }
}
