//! The "Processes" page under Developer options (processespage.c): how much
//! RAM is in use and which processes hold it. Read-only, taken from /proc on
//! every open, so no timer runs behind a page nobody is looking at.

use crate::lv::{self, font, sys::*, Obj, Ui, OPA_TRANSP, SIZE_CONTENT};
use crate::screens;
use crate::shell::gui::GuiConfig;
use crate::shell::icons::ICON_REFRESH;
use crate::shell::settingsrow;
use crate::shell::theme::{STYLE_CARD, STYLE_ICON, STYLE_TEXT_DIM};
use sonix_system::core::lang::tr;
use sonix_system::core::mem;

/// How many are collected, and how many (the largest) are shown.
const PROC_MAX: usize = 200;
const PROC_SHOWN: usize = 60;

static RAM_LABEL: Ui<Option<Obj>> = Ui::new(None);
/// Emptied and refilled on every SCREEN_LOADED.
static PROC_LIST: Ui<Option<Obj>> = Ui::new(None);

pub fn screen() -> Option<Obj> {
    screens::PROCESSESPAGE.get()
}

/// One line of /proc/meminfo's text, in kB; None when absent.
fn meminfo_field(text: &str, key: &str) -> Option<i64> {
    text.lines().find_map(|l| {
        let rest = l.strip_prefix(key)?.strip_prefix(':')?;
        rest.trim_start().split(|c: char| !c.is_ascii_digit()).next()?.parse().ok()
    })
}

/// Available memory: MemAvailable, or on kernels without it free + buffers +
/// cached.
fn mem_available(text: &str) -> i64 {
    meminfo_field(text, "MemAvailable").unwrap_or_else(|| {
        ["MemFree", "Buffers", "Cached"].iter().map(|k| meminfo_field(text, k).unwrap_or(0).max(0)).sum()
    })
}

/// "12,3 MB" above a megabyte, "820 kB" below: a small process must not read
/// as "0 MB".
fn format_kb(kb: i64) -> String {
    if kb < 0 {
        "-".into()
    } else if kb >= 1024 {
        format!("{},{} MB", kb / 1024, (kb % 1024) * 10 / 1024)
    } else {
        format!("{kb} kB")
    }
}

/// Resident memory in kB from a statm line (second field, in pages).
fn statm_rss_kb(statm: &str, page_kb: i64) -> Option<i64> {
    let mut it = statm.split_ascii_whitespace();
    it.next()?.parse::<i64>().ok()?;
    Some(it.next()?.parse::<i64>().ok()? * page_kb)
}

/// The PIDs: (comm, rss kB), largest first.
fn collect_processes() -> Vec<(String, i64)> {
    let page_kb = (unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as i64 / 1024).max(1);
    let mut rows = Vec::new();
    let Ok(dir) = std::fs::read_dir("/proc") else { return rows };
    for e in dir.flatten() {
        if rows.len() >= PROC_MAX {
            break;
        }
        let name = e.file_name();
        let Some(pid) = name.to_str().filter(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit())) else {
            continue;
        };
        // Gone already: skipped.
        let Ok(comm) = std::fs::read_to_string(format!("/proc/{pid}/comm")) else { continue };
        let comm: String = comm.lines().next().unwrap_or("").chars().take(23).collect();
        if comm.is_empty() {
            continue;
        }
        let rss = std::fs::read_to_string(format!("/proc/{pid}/statm"))
            .ok()
            .and_then(|s| statm_rss_kb(&s, page_kb))
            .unwrap_or(-1);
        rows.push((comm, rss));
    }
    rows.sort_by(|a, b| b.1.cmp(&a.1));
    rows
}

/// A list row: name on the left, memory on the right, no touch handling.
fn add_proc_row(list: Obj, name: &str, rss_kb: i64) {
    let card = Obj::new_obj(list);
    card.width(lv::pct(100));
    card.height(SIZE_CONTENT);
    card.add_style(&STYLE_CARD, 0);
    card.style_radius(12, 0);
    card.style_border_width(0, 0);
    card.style_shadow_width(0, 0);
    card.style_pad_hor(18, 0);
    card.style_pad_ver(10, 0);
    card.scrollable(false);

    let n = Obj::label(card);
    n.text(name);
    n.long_mode(LV_LABEL_LONG_MODE_DOTS);
    n.width(lv::pct(62));
    n.style_text_font(font::ui22(), 0);
    n.align(LV_ALIGN_LEFT_MID, 0, 0);

    let m = Obj::label(card);
    m.text(&format_kb(rss_kb));
    m.add_style(&STYLE_TEXT_DIM, 0);
    m.style_text_font(font::ui20(), 0);
    m.align(LV_ALIGN_RIGHT_MID, 0, 0);
}

/// Re-reads everything from /proc and redraws the RAM card and the list.
fn rebuild() {
    if let Some(label) = RAM_LABEL.get() {
        let info = std::fs::read_to_string("/proc/meminfo").unwrap_or_default();
        let total = meminfo_field(&info, "MemTotal").unwrap_or(-1);
        if total > 0 {
            let avail = mem_available(&info);
            let used = (total - avail).max(0);
            let pct = used * 100 / total;
            // The player's own heap, on a third line: watching it while walking
            // the pages is what tells a growth from a level.
            let (heap_used, _) = mem::heap_usage();
            label.text(&format!(
                "{}: {} / {} ({pct}%)\n{}: {}\n{}: {}",
                tr("processes_ram_used"),
                format_kb(used),
                format_kb(total),
                tr("processes_ram_free"),
                format_kb(avail),
                tr("processes_player_heap"),
                format_kb((heap_used / 1024) as i64)
            ));
        } else {
            label.text("/proc/meminfo?");
        }
    }
    let Some(list) = PROC_LIST.get() else { return };
    list.clean();
    for (name, rss) in collect_processes().iter().take(PROC_SHOWN) {
        add_proc_row(list, name, *rss);
    }
}

pub fn init(cfg: &GuiConfig) {
    let screen = screens::PROCESSESPAGE.get().unwrap_or_else(|| {
        let s = Obj::screen();
        screens::PROCESSESPAGE.set(Some(s));
        s
    });
    let container = settingsrow::page(screen, cfg, "processes");

    // Refresh on demand, top right like the other corner buttons: watching a
    // process grow should not need leaving and re-entering for each figure.
    settingsrow::title_corner_slots(settingsrow::page_title(screen), cfg, 1);
    let button = Obj::button(screen);
    button.size(56, 56);
    button.style_bg_opa(OPA_TRANSP, 0);
    button.style_border_width(0, 0);
    button.style_shadow_width(0, 0);
    button.style_pad_all(0, 0);
    button.align(LV_ALIGN_TOP_RIGHT, -cfg.padding, cfg.padding + cfg.top_bar_height);
    button.on(LV_EVENT_CLICKED, |_| rebuild());
    let icon = Obj::image(button);
    icon.src(&*ICON_REFRESH);
    icon.add_style(&STYLE_ICON, 0);
    icon.center();

    let ram_card = Obj::new_obj(container);
    ram_card.width(lv::pct(100));
    ram_card.height(SIZE_CONTENT);
    ram_card.add_style(&STYLE_CARD, 0);
    ram_card.style_radius(12, 0);
    ram_card.style_border_width(0, 0);
    ram_card.style_shadow_width(0, 0);
    ram_card.style_pad_all(18, 0);
    ram_card.scrollable(false);

    let ram = Obj::label(ram_card);
    ram.width(lv::pct(100));
    ram.style_text_font(font::ui22(), 0);
    ram.text("");
    RAM_LABEL.set(Some(ram));

    let list_title = Obj::label(container);
    list_title.text(&tr("processes_running_processes"));
    list_title.add_style(&STYLE_TEXT_DIM, 0);
    list_title.style_text_font(font::ui18(), 0);
    list_title.style_pad_top(6, 0);

    let list = Obj::new_obj(container);
    list.width(lv::pct(100));
    list.height(SIZE_CONTENT);
    list.style_bg_opa(0, 0);
    list.style_border_width(0, 0);
    list.style_pad_all(0, 0);
    list.style_pad_row(8, 0);
    list.flex_flow(LV_FLEX_FLOW_COLUMN);
    list.scrollable(false);
    PROC_LIST.set(Some(list));

    rebuild();
    screen.on(LV_EVENT_SCREEN_LOADED, |_| rebuild());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn meminfo_and_sizes() {
        let text = "MemTotal:        61440 kB\nMemFree:  1000 kB\nBuffers: 200 kB\nCached: 300 kB\n";
        assert_eq!(meminfo_field(text, "MemTotal"), Some(61440));
        assert_eq!(meminfo_field(text, "Mem"), None);
        assert_eq!(mem_available(text), 1500);
        assert_eq!(mem_available("MemAvailable: 42 kB\nMemFree: 1 kB"), 42);
        assert_eq!(format_kb(-1), "-");
        assert_eq!(format_kb(820), "820 kB");
        assert_eq!(format_kb(12 * 1024 + 307), "12,2 MB");
        assert_eq!(statm_rss_kb("100 25 3 0 0 0 0", 4), Some(100));
        assert_eq!(statm_rss_kb("100", 4), None);
    }
}
