//! Settings > Media sync: the simple-media-proxy client (sonix_system::sync).
//! The switch, the proxy's address (typed on a screen with the keyboard),
//! pairing with the 6-digit code from the web UI on a keypad, "Sync
//! everything" with what it is doing, the content per source (its own sync
//! button, its playlists as switches, "search new media" and its single
//! items), and the nightly run. Syncs and the content calls run on threads of
//! their own; these pages poll while they are on screen.

use crate::lv::{self, font, sys::*, Event, Obj, Timer, Ui};
use crate::shell::gui::GuiConfig;
use crate::shell::keyboard::{self, Accept, Keyboard};
use crate::shell::settingsrow::{self, Duration};
use crate::shell::switcher;
use crate::shell::theme::{STYLE_CARD, STYLE_CARD_PRESSED, STYLE_SCREEN, STYLE_TEXT, STYLE_TEXT_DIM};
use crate::shell::{confirm, toast};
use sonix_system::core::lang::{tr, trf};
use sonix_system::sync::{self, Activity, Job, Outcome};

const POLL_MS: u32 = 500;
const KEYBOARD_H: i32 = 316;
const KEY_H: i32 = 86;
const KEY_GAP: i32 = 10;

#[derive(Clone, Copy, Default)]
struct W {
    screen: Option<Obj>,
    enabled: Option<Obj>,
    server: Option<Obj>,
    name: Option<Obj>,
    pairing: Option<Obj>,
    unpair_row: Option<Obj>,
    now: Option<Obj>,
    last: Option<Obj>,
    items: Option<Obj>,
    schedule: Option<Obj>,
    time: Duration,
    charging: Option<Obj>,
    charging_card: Option<Obj>,
    /// Everything below the switch.
    details: [Option<Obj>; 12],
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Field {
    Url,
    Search,
}

#[derive(Clone, Copy)]
struct Edit {
    screen: Obj,
    title: Obj,
    field: Obj,
    hint: Obj,
    keyboard: Keyboard,
}

/// The keypad for the pairing code.
#[derive(Clone, Copy)]
struct Pad {
    screen: Obj,
    digits: Obj,
    status: Obj,
}

/// A page whose rows below `fixed` are built from the content view's state.
#[derive(Clone, Copy)]
struct ListPage {
    screen: Obj,
    container: Obj,
    status: Obj,
    fixed: u32,
}

static W: Ui<W> = Ui::new(W {
    screen: None,
    enabled: None,
    server: None,
    name: None,
    pairing: None,
    unpair_row: None,
    now: None,
    last: None,
    items: None,
    schedule: None,
    time: Duration { card: None, toggle: None, wheels: None, hours: None, minutes: None },
    charging: None,
    charging_card: None,
    details: [None; 12],
});
static EDIT: Ui<Option<Edit>> = Ui::new(None);
static EDITING: Ui<Field> = Ui::new(Field::Url);
static PAD: Ui<Option<Pad>> = Ui::new(None);
static CODE: Ui<[u8; sync::PAIR_CODE_LEN]> = Ui::new([0; sync::PAIR_CODE_LEN]);
static CODE_LEN: Ui<usize> = Ui::new(0);
/// A pairing this page started and has not reported yet.
static PAIRING: Ui<bool> = Ui::new(false);
static CONTENT: Ui<Option<ListPage>> = Ui::new(None);
static RESULTS: Ui<Option<ListPage>> = Ui::new(None);
/// The source "search new media" was opened for.
static SEARCH_PROVIDER: Ui<Option<&'static str>> = Ui::new(None);
static SEEN_SERIAL: Ui<u32> = Ui::new(u32::MAX);
static SEEN_BROWSE: Ui<(u32, u32)> = Ui::new((u32::MAX, u32::MAX));
static WAS_RUNNING: Ui<bool> = Ui::new(false);
static POLLER: Ui<Option<Timer>> = Ui::new(None);
static CONTENT_NOW: Ui<Option<Obj>> = Ui::new(None);

pub fn screen() -> Option<Obj> {
    W.get().screen
}

fn note(parent: Obj, key: &str) -> Obj {
    let n = Obj::label(parent);
    n.long_mode(LV_LABEL_LONG_MODE_WRAP);
    n.width(lv::pct(100));
    n.add_style(&STYLE_TEXT_DIM, 0);
    n.style_text_font(font::ui22(), 0);
    n.text(&tr(key));
    n
}

/// "dd.mm. hh:mm" in local time.
fn when(ms: i64) -> String {
    if ms <= 0 {
        return tr("sync_never");
    }
    let t = (ms / 1000) as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    if unsafe { libc::localtime_r(&t, &mut tm) }.is_null() {
        return String::new();
    }
    format!("{:02}.{:02}. {:02}:{:02}", tm.tm_mday, tm.tm_mon + 1, tm.tm_hour, tm.tm_min)
}

fn activity_text(s: &sync::Status) -> String {
    let key = match s.activity {
        Activity::Idle => return tr("sync_now_start"),
        Activity::Connecting => "sync_connecting",
        Activity::Pairing => "sync_pairing",
        Activity::Uploading => "sync_uploading",
        Activity::Checking => "sync_checking",
        Activity::Downloading => "sync_downloading",
    };
    if s.total > 0 {
        format!("{} {}/{}", tr(key), s.done, s.total)
    } else {
        tr(key)
    }
}

/// What the "sync" row of everything (`None`) or of one source shows.
fn sync_row_text(s: &sync::Status, provider: Option<&str>) -> String {
    if s.running && s.activity != Activity::Pairing && s.provider.as_deref() == provider {
        format!("{} · {}", activity_text(s), tr("sync_tap_to_stop"))
    } else {
        tr("sync_now_start")
    }
}

fn short(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        text.to_string()
    } else {
        format!("{}…", text.chars().take(max - 1).collect::<String>())
    }
}

fn refresh() {
    let w = W.get();
    let cfg = sync::config();
    let s = sync::status();
    if let Some(sw) = w.enabled {
        sw.set_state(LV_STATE_CHECKED, cfg.enabled);
    }
    for d in w.details.into_iter().flatten() {
        d.hidden(!cfg.enabled);
    }
    if let Some(v) = w.server {
        let host = cfg.url.trim_start_matches("http://");
        v.text(&if host.is_empty() { tr("sync_not_set") } else { short(host, 22) });
    }
    if let Some(v) = w.name {
        v.text(&if s.paired && !cfg.device_name.is_empty() { short(&cfg.device_name, 20) } else { tr("sync_device_unnamed") });
    }
    if let Some(v) = w.pairing {
        v.text(&tr(if s.activity == Activity::Pairing {
            "sync_pairing"
        } else if s.paired {
            "sync_paired"
        } else {
            "sync_not_paired"
        }));
    }
    if let Some(r) = w.unpair_row {
        r.hidden(!cfg.enabled || !s.paired);
    }
    if let Some(v) = w.now {
        v.text(&sync_row_text(&s, None));
    }
    if let Some(v) = w.last {
        let mut t = when(s.last_sync_ms);
        if s.last_outcome != Outcome::None && s.last_outcome != Outcome::Ok {
            t = format!("{t} · {}", tr(s.last_outcome.key()));
        }
        v.text(&short(&t, 30));
    }
    if let Some(v) = w.items {
        let l = &s.last;
        v.text(&trf("sync_items_value", &[&s.items, &l.files, &l.removed, &s.pending_events]));
    }
    if let Some(sw) = w.schedule {
        sw.set_state(LV_STATE_CHECKED, cfg.schedule);
    }
    for o in [w.time.card, w.charging_card].into_iter().flatten() {
        o.hidden(!cfg.enabled || !cfg.schedule);
    }
    if let Some(sw) = w.charging {
        sw.set_state(LV_STATE_CHECKED, cfg.charging_only);
    }
    settingsrow::duration_set_minutes(&w.time, cfg.schedule_minute);
    settingsrow::duration_repaint(&w.time);
}

/// While one of the pages is on screen: repaint what moved, and say how a
/// sync or a pairing ended.
fn poll() {
    let s = sync::status();
    let b = sync::browse();
    let active = lv::screen_active();
    if s.serial != SEEN_SERIAL.get() {
        SEEN_SERIAL.set(s.serial);
        if WAS_RUNNING.replace(s.running) && !s.running {
            if PAIRING.replace(false) {
                pairing_ended(s.last_outcome);
            } else {
                match s.last_outcome {
                    Outcome::Ok => toast::success(s.last_outcome.key()),
                    Outcome::None => {}
                    o => toast::error(o.key()),
                }
            }
        }
        refresh();
        repaint_pad();
    }
    let seen = (s.serial, b.serial);
    if seen != SEEN_BROWSE.get() {
        SEEN_BROWSE.set(seen);
        if let Some(p) = CONTENT.get().filter(|p| p.screen == active) {
            if let Some(v) = CONTENT_NOW.get() {
                v.text(&sync_row_text(&s, None));
            }
            build_content(p, &b, &s);
        }
        if let Some(p) = RESULTS.get().filter(|p| p.screen == active) {
            build_results(p, &b);
        }
    }
}

fn start_polling() {
    SEEN_SERIAL.set(u32::MAX);
    SEEN_BROWSE.set((u32::MAX, u32::MAX));
    WAS_RUNNING.set(sync::busy());
    if let Some(t) = POLLER.get() {
        t.resume();
    }
    poll();
}

/// Off once none of the pages is on screen.
fn stop_polling_unless_ours() {
    let a = lv::screen_active();
    let ours = [W.get().screen, EDIT.get().map(|e| e.screen), PAD.get().map(|p| p.screen), CONTENT.get().map(|p| p.screen), RESULTS.get().map(|p| p.screen)];
    if ours.into_iter().flatten().any(|s| s == a) {
        return;
    }
    if let Some(t) = POLLER.get() {
        t.pause();
    }
}

fn watch(screen: Obj) {
    screen.on(LV_EVENT_SCREEN_LOADED, |_| start_polling());
    screen.on(LV_EVENT_SCREEN_UNLOADED, |_| stop_polling_unless_ours());
}

fn ready_to_sync() -> bool {
    let cfg = sync::config();
    if cfg.url.is_empty() {
        open_edit(Field::Url);
        return false;
    }
    if !sync::status().paired {
        toast::error("sync_result_not_paired");
        return false;
    }
    true
}

/// "Sync everything", or one source's button; a tap while it runs stops it.
fn sync_clicked(provider: Option<String>) {
    let s = sync::status();
    if s.running {
        if s.activity != Activity::Pairing && s.provider == provider {
            sync::cancel();
        }
        return;
    }
    if !ready_to_sync() {
        return;
    }
    let started = match &provider {
        Some(p) => sync::sync_provider(p),
        None => sync::sync_now(),
    };
    if started {
        WAS_RUNNING.set(true);
    }
    refresh();
}

fn unpair_clicked() {
    confirm::show(
        Some("sync_unpair"),
        Some(&tr("sync_unpair_note")),
        Some("leave"),
        Some(Box::new(|| {
            sync::unpair();
            refresh();
        })),
    );
}

// ---------------------------------------------------------------------------
// the text screen (address, search)
// ---------------------------------------------------------------------------

fn open_edit(which: Field) {
    let Some(e) = EDIT.get() else { return };
    EDITING.set(which);
    let (title, placeholder, hint, text) = match which {
        Field::Url => ("sync_server", "sync_server_placeholder", "sync_server_note", sync::config().url),
        Field::Search => ("sync_search", "sync_search_placeholder", "", sync::browse().query),
    };
    e.title.text(&tr(title));
    e.field.ta_placeholder(&tr(placeholder));
    e.field.ta_text(&text);
    e.hint.text(&if hint.is_empty() { String::new() } else { tr(hint) });
    keyboard::reset(e.keyboard);
    keyboard::set_field(e.keyboard, e.field);
    keyboard::show_caret(e.field, true);
    switcher::switch_screen(e.screen);
}

fn edit_accept() {
    let Some(e) = EDIT.get() else { return };
    let text = e.field.ta_get_text();
    match EDITING.get() {
        Field::Url => {
            sync::set_url(&text);
            switcher::back();
            refresh();
        }
        Field::Search => {
            let Some(p) = SEARCH_PROVIDER.get() else { return };
            if text.trim().is_empty() {
                return;
            }
            sync::browse_request(Job::Search(p.to_string(), text.trim().to_string()));
            switcher::back();
            if let Some(r) = RESULTS.get() {
                switcher::switch_screen(r.screen);
            }
        }
    }
}

fn build_edit(cfg: &GuiConfig) {
    let screen = Obj::screen();
    screen.add_style(&STYLE_SCREEN, 0);
    let title = settingsrow::title(screen, cfg, "sync_server");
    let top = settingsrow::content_top(cfg);
    let f = Obj::textarea(screen);
    f.ta_one_line(true);
    f.size(cfg.screen_width - 2 * cfg.padding, 62);
    f.scrollbar_mode(LV_SCROLLBAR_MODE_OFF);
    f.align(LV_ALIGN_TOP_LEFT, cfg.padding, top);
    f.add_style(&STYLE_CARD, 0);
    f.style_radius(12, 0);
    f.style_border_width(0, 0);
    f.style_shadow_width(0, 0);
    f.style_pad_all(14, 0);
    f.style_text_font(font::ui24(), 0);
    keyboard::style_caret(f);
    let hint = Obj::label(screen);
    hint.long_mode(LV_LABEL_LONG_MODE_WRAP);
    hint.width(cfg.screen_width - 2 * cfg.padding);
    hint.align(LV_ALIGN_TOP_LEFT, cfg.padding, top + 78);
    hint.add_style(&STYLE_TEXT_DIM, 0);
    hint.style_text_font(font::ui22(), 0);
    hint.text(&tr("sync_server_note"));
    let kb = keyboard::create(screen, cfg.screen_width, KEYBOARD_H, f, Accept::Text("ok"), edit_accept);
    switcher::attach_back_gesture(Some(screen));
    watch(screen);
    EDIT.set(Some(Edit { screen, title, field: f, hint, keyboard: kb }));
}

// ---------------------------------------------------------------------------
// the pairing keypad: six digits, 1-9 in three rows, then Delete / 0 / OK
// ---------------------------------------------------------------------------

fn open_pad() {
    let Some(p) = PAD.get() else { return };
    if sync::config().url.is_empty() {
        open_edit(Field::Url);
        return;
    }
    if !sync::status().running {
        CODE_LEN.set(0);
        p.status.text(&tr("sync_pair_hint"));
        p.status.remove_style(Some(&STYLE_TEXT), 0);
    }
    repaint_pad();
    switcher::switch_screen(p.screen);
}

fn repaint_pad() {
    let Some(p) = PAD.get() else { return };
    let code = CODE.get();
    let n = CODE_LEN.get();
    let shown: Vec<String> = (0..sync::PAIR_CODE_LEN).map(|i| if i < n { (code[i] as char).to_string() } else { "_".into() }).collect();
    p.digits.text(&shown.join(" "));
    if PAIRING.get() {
        p.status.text(&tr("sync_pairing"));
    }
}

fn pad_status(text: &str, alert: bool) {
    let Some(p) = PAD.get() else { return };
    p.status.text(text);
    if alert {
        p.status.add_style(&STYLE_TEXT, 0);
    } else {
        p.status.remove_style(Some(&STYLE_TEXT), 0);
    }
}

fn key_pressed(k: u8) {
    if PAIRING.get() {
        return;
    }
    let n = CODE_LEN.get();
    match k {
        b'0'..=b'9' if n < sync::PAIR_CODE_LEN => {
            let mut c = CODE.get();
            c[n] = k;
            CODE.set(c);
            CODE_LEN.set(n + 1);
        }
        b'<' if n > 0 => CODE_LEN.set(n - 1),
        b'k' => {
            let c = CODE.get();
            let code: String = c[..n].iter().map(|&b| b as char).collect();
            if !sync::valid_code(&code) {
                pad_status(&tr("sync_pair_hint"), true);
                return;
            }
            if sync::pair_code(&code) {
                PAIRING.set(true);
                WAS_RUNNING.set(true);
                pad_status(&tr("sync_pairing"), false);
            } else {
                toast::error("sync_result_server_error");
            }
        }
        _ => {}
    }
    repaint_pad();
}

/// 401: say so and let the code be typed again; paired: the name, and back.
fn pairing_ended(o: Outcome) {
    match o {
        Outcome::Paired => {
            let name = sync::config().device_name;
            toast::success(&trf("sync_paired_as", &[&name]));
            if PAD.get().is_some_and(|p| p.screen == lv::screen_active()) {
                switcher::back();
            }
        }
        Outcome::PairingRejected => {
            CODE_LEN.set(0);
            pad_status(&tr(o.key()), true);
        }
        o => pad_status(&tr(o.key()), true),
    }
    repaint_pad();
}

fn build_pad(cfg: &GuiConfig) {
    let screen = Obj::screen();
    screen.add_style(&STYLE_SCREEN, 0);
    settingsrow::title(screen, cfg, "sync_pair_title");
    let top = settingsrow::content_top(cfg);
    let width = cfg.screen_width - 2 * cfg.padding;

    let digits = Obj::label(screen);
    digits.width(width);
    digits.style_text_align(LV_TEXT_ALIGN_CENTER, 0);
    digits.add_style(&STYLE_TEXT, 0);
    digits.style_text_font(font::ui64_bold(), 0);
    digits.align(LV_ALIGN_TOP_LEFT, cfg.padding, top);

    let status = Obj::label(screen);
    status.long_mode(LV_LABEL_LONG_MODE_WRAP);
    status.width(width);
    status.style_text_align(LV_TEXT_ALIGN_CENTER, 0);
    status.add_style(&STYLE_TEXT_DIM, 0);
    status.style_text_font(font::ui22(), 0);
    status.align(LV_ALIGN_TOP_LEFT, cfg.padding, top + 88);

    let grid = Obj::new_obj(screen);
    let key_w = (width - 2 * KEY_GAP) / 3;
    grid.size(width, 4 * KEY_H + 3 * KEY_GAP);
    grid.align(LV_ALIGN_BOTTOM_LEFT, cfg.padding, -cfg.padding);
    grid.style_bg_opa(0, 0);
    grid.style_border_width(0, 0);
    grid.style_pad_all(0, 0);
    grid.style_pad_gap(KEY_GAP, 0);
    grid.scrollable(false);
    grid.flex_flow(LV_FLEX_FLOW_ROW_WRAP);
    for k in *b"123456789<0k" {
        let b = Obj::button(grid);
        b.size(key_w, KEY_H);
        b.add_style(&STYLE_CARD, 0);
        b.add_style(&STYLE_CARD_PRESSED, LV_STATE_PRESSED);
        b.style_radius(14, 0);
        b.style_shadow_width(0, 0);
        let l = Obj::label(b);
        l.add_style(&STYLE_TEXT, 0);
        match k {
            b'<' => {
                l.text(&tr("sync_pair_clear"));
                l.style_text_font(font::ui24(), 0);
            }
            b'k' => {
                l.text(&tr("ok"));
                l.style_text_font(font::ui24_bold(), 0);
            }
            d => {
                l.text(&(d as char).to_string());
                l.style_text_font(font::ui36_bold(), 0);
            }
        }
        l.center();
        b.on(LV_EVENT_CLICKED, move |_| key_pressed(k));
    }
    switcher::attach_back_gesture(Some(screen));
    watch(screen);
    PAD.set(Some(Pad { screen, digits, status }));
}

// ---------------------------------------------------------------------------
// the content per source, and the search results
// ---------------------------------------------------------------------------

/// Drops the rows built last time.
fn clear_rows(p: ListPage) {
    while p.container.child_count() > p.fixed {
        if let Some(c) = p.container.child(p.container.child_count() as i32 - 1) {
            c.delete();
        } else {
            break;
        }
    }
}

/// The status line: busy, or what the last call ran into.
fn list_status(p: ListPage, b: &sync::Browse, empty: bool) {
    let text = match (b.busy, b.error) {
        (true, _) if empty => tr("sync_loading"),
        (_, Some(e)) => tr(e),
        _ => String::new(),
    };
    p.status.hidden(text.is_empty());
    p.status.text(&text);
}

fn leak(s: &str) -> &'static str {
    // The few source ids of a session: kept for the search screen.
    Box::leak(s.to_string().into_boxed_str())
}

fn open_search(provider: &str) {
    let keep = SEARCH_PROVIDER.get().filter(|p| *p == provider).unwrap_or_else(|| leak(provider));
    SEARCH_PROVIDER.set(Some(keep));
    open_edit(Field::Search);
}

fn hit_text(h: &sync::remote::Hit) -> String {
    if h.subtitle.is_empty() {
        h.title.clone()
    } else {
        format!("{} · {}", h.title, h.subtitle)
    }
}

fn build_content(p: ListPage, b: &sync::Browse, s: &sync::Status) {
    clear_rows(p);
    list_status(p, b, b.providers.is_empty());
    for pr in &b.providers {
        let head = settingsrow::heading(p.container, &pr.name);
        head.text(&pr.name);
        if pr.locked {
            note(p.container, "sync_provider_locked");
            continue;
        }
        if let Some(e) = &pr.last_error {
            let n = note(p.container, "");
            n.text(&trf("sync_provider_error", &[&short(e, 80)]));
        }
        let id = pr.id.clone();
        let (_, v) = settingsrow::add(p.container, "sync_provider_sync", true, move |_| sync_clicked(Some(id.clone())));
        if let Some(v) = v {
            v.text(&sync_row_text(s, Some(&pr.id)));
        }
        let lists = b.playlists.get(&pr.id).map(Vec::as_slice).unwrap_or(&[]);
        if lists.is_empty() && b.playlists.contains_key(&pr.id) {
            note(p.container, "sync_playlists_none");
        }
        for pl in lists {
            let name = if pl.smart { format!("{} · {}", pl.name, tr("sync_playlist_smart")) } else { pl.name.clone() };
            let (pid, lid) = (pr.id.clone(), pl.id.clone());
            let (card, sw) = settingsrow::toggle(p.container, &name, move |e| sync::browse_request(Job::Select(pid.clone(), lid.clone(), e.target().checked())));
            if let Some(l) = settingsrow::name_label(Some(card)) {
                l.text(&name);
            }
            sw.set_state(LV_STATE_CHECKED, pl.selected);
        }
        let id = pr.id.clone();
        settingsrow::add(p.container, "sync_search", false, move |_| open_search(&id));
        let virt = b.virtual_items.get(&pr.id).map(Vec::as_slice).unwrap_or(&[]);
        if !virt.is_empty() {
            settingsrow::heading(p.container, "sync_virtual");
        }
        for h in virt {
            let text = hit_text(h);
            let (pid, item) = (pr.id.clone(), h.id.clone());
            let (card, sw) = settingsrow::toggle(p.container, &text, move |e| sync::browse_request(Job::Virtual(pid.clone(), item.clone(), e.target().checked())));
            if let Some(l) = settingsrow::name_label(Some(card)) {
                l.text(&text);
            }
            sw.set_state(LV_STATE_CHECKED, true);
        }
    }
}

fn build_results(p: ListPage, b: &sync::Browse) {
    clear_rows(p);
    list_status(p, b, !b.searched);
    if b.searched && !b.busy && b.hits.is_empty() && b.error.is_none() {
        p.status.hidden(false);
        p.status.text(&tr("sync_search_none"));
    }
    if !b.searched {
        return;
    }
    for h in &b.hits {
        let text = hit_text(h);
        let (pid, item) = (b.provider.clone(), h.id.clone());
        let (card, sw) = settingsrow::toggle(p.container, &text, move |e| sync::browse_request(Job::Virtual(pid.clone(), item.clone(), e.target().checked())));
        if let Some(l) = settingsrow::name_label(Some(card)) {
            l.text(&text);
        }
        sw.set_state(LV_STATE_CHECKED, h.in_virtual);
    }
}

fn status_label(parent: Obj) -> Obj {
    let l = note(parent, "");
    l.hidden(true);
    l
}

fn build_content_page(cfg: &GuiConfig) {
    let screen = Obj::screen();
    let container = settingsrow::page(screen, cfg, "sync_content");
    note(container, "sync_content_note");
    let (_, now) = settingsrow::add(container, "sync_now", true, |_| sync_clicked(None));
    if let Some(v) = now {
        v.text(&tr("sync_now_start"));
    }
    let status = status_label(container);
    let fixed = container.child_count();
    let page = ListPage { screen, container, status, fixed };
    screen.on(LV_EVENT_SCREEN_LOADED, move |_| {
        if let Some(v) = now {
            v.text(&sync_row_text(&sync::status(), None));
        }
        sync::browse_request(Job::Providers);
    });
    // The "everything" row follows the status too (see poll()).
    CONTENT_NOW.set(now);
    watch(screen);
    switcher::attach_back_gesture(Some(screen));
    CONTENT.set(Some(page));
}

fn build_results_page(cfg: &GuiConfig) {
    let screen = Obj::screen();
    let container = settingsrow::page(screen, cfg, "sync_search_results");
    let (_, again) = settingsrow::add(container, "sync_search", true, |_| {
        if let Some(p) = SEARCH_PROVIDER.get() {
            open_search(p);
        }
    });
    let status = status_label(container);
    let fixed = container.child_count();
    screen.on(LV_EVENT_SCREEN_LOADED, move |_| {
        if let Some(v) = again {
            v.text(&short(&sync::browse().query, 18));
        }
    });
    watch(screen);
    switcher::attach_back_gesture(Some(screen));
    RESULTS.set(Some(ListPage { screen, container, status, fixed }));
}

fn open_content() {
    if !ready_to_sync() {
        return;
    }
    if let Some(p) = CONTENT.get() {
        switcher::switch_screen(p.screen);
    }
}

// ---------------------------------------------------------------------------
// the page
// ---------------------------------------------------------------------------

fn time_changed(_: Event) {
    sync::set_schedule_minute(settingsrow::duration_minutes(&W.get().time));
}

pub fn init(cfg: &GuiConfig) {
    if W.get().screen.is_some() {
        return;
    }
    build_edit(cfg);
    build_pad(cfg);
    build_content_page(cfg);
    build_results_page(cfg);
    let screen = Obj::screen();
    screen.add_style(&STYLE_SCREEN, 0);
    let container = settingsrow::page(screen, cfg, "sync_title");
    let mut w = W { screen: Some(screen), ..W::default() };

    let (_, sw) = settingsrow::toggle(container, "sync_enabled", |e| {
        sync::set_enabled(e.target().checked());
        refresh();
    });
    w.enabled = Some(sw);
    let intro = note(container, "sync_note");

    let (server_row, server) = settingsrow::add(container, "sync_server", true, |_| open_edit(Field::Url));
    let (pair_row, pairing) = settingsrow::add(container, "sync_pairing_row", true, |_| {
        if !sync::status().running {
            open_pad();
        }
    });
    let pair_note = note(container, "sync_pair_note");
    let (name_row, name) = settingsrow::add(container, "sync_device_name", true, |_| {});
    name_row.clickable(false);
    let unpair_row = settingsrow::action(container, "sync_unpair", |_| unpair_clicked());
    let (now_row, now) = settingsrow::add(container, "sync_now", true, |_| sync_clicked(None));
    let content_row = settingsrow::add(container, "sync_content", false, |_| open_content()).0;
    let (last_row, last) = settingsrow::add(container, "sync_last", true, |_| {});
    let (items_row, items) = settingsrow::add(container, "sync_items", true, |_| {});
    last_row.clickable(false);
    items_row.clickable(false);
    for v in [server, name, pairing, now, last, items].into_iter().flatten() {
        v.long_mode(LV_LABEL_LONG_MODE_DOTS);
        v.style_max_width(lv::pct(62), 0);
        v.height(font::ui24().line_height());
    }

    let heading = settingsrow::heading(container, "sync_section_schedule");
    let (sched_card, sched) = settingsrow::toggle(container, "sync_schedule", |e| {
        sync::set_schedule(e.target().checked());
        refresh();
    });
    w.time = settingsrow::time_of_day(container, "sync_schedule_time", Some(time_changed));
    let (charging_card, charging) = settingsrow::toggle(container, "sync_charging_only", |e| {
        sync::set_charging_only(e.target().checked());
    });

    w.server = server;
    w.name = name;
    w.pairing = pairing;
    w.unpair_row = Some(unpair_row);
    w.now = now;
    w.last = last;
    w.items = items;
    w.schedule = Some(sched);
    w.charging = Some(charging);
    w.charging_card = Some(charging_card);
    w.details = [
        Some(intro),
        Some(server_row),
        Some(pair_row),
        Some(pair_note),
        Some(name_row),
        Some(now_row),
        Some(content_row),
        Some(last_row),
        Some(items_row),
        Some(heading),
        Some(sched_card),
        None,
    ];
    let poll_timer = Timer::new(POLL_MS, |_| poll());
    poll_timer.pause();
    POLLER.set(Some(poll_timer));
    W.set(w);
    refresh();
    watch(screen);
    switcher::attach_back_gesture(Some(screen));
}
