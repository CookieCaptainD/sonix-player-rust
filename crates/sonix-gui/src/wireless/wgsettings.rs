//! The WireGuard page: status and a connect/disconnect action.
//! Uses system tools/scripts (`wg`, `wg-up`, `wg-down`) when present.

use std::path::Path;
use std::process::Command;

use crate::lv::{self, font, sys::*, Obj, Ui};
use crate::screens;
use crate::shell::gui::GuiConfig;
use crate::shell::settingsrow;
use crate::shell::theme::{STYLE_TEXT, STYLE_TEXT_DIM};
use crate::shell::toast;

static STATUS: Ui<Option<Obj>> = Ui::new(None);
static DETAIL: Ui<Option<Obj>> = Ui::new(None);
static ACTION_ROW: Ui<Option<Obj>> = Ui::new(None);

/// The page's screen, once built.
pub fn screen() -> Option<Obj> {
    screens::WGSETTINGS.get()
}

fn env_config() -> Option<String> {
    std::env::var("SONIX_WG_CONFIG").ok().filter(|v| !v.is_empty())
}

fn config_paths() -> Vec<String> {
    let mut out = Vec::new();
    if let Some(cfg) = env_config() {
        out.push(cfg);
    }
    out.extend([
        "/usr/data/wireguard/wg0.conf".to_string(),
        "/mnt/sd_0/wg0.conf".to_string(),
        "/mnt/sd_0/wireguard/wg0.conf".to_string(),
    ]);
    out
}

fn has_config() -> bool {
    config_paths().iter().any(|p| Path::new(p).is_file())
}

fn cmd_ok(program: &str, args: &[&str]) -> bool {
    Command::new(program)
        .args(args)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

fn wg_is_up() -> bool {
    cmd_ok("ip", &["link", "show", "wg0"]) || cmd_ok("wg", &["show", "wg0"])
}

fn command_exists(name: &str) -> bool {
    cmd_ok("sh", &["-lc", &format!("command -v {name} >/dev/null 2>&1")])
}

fn find_script(name: &str) -> String {
    let candidates = [
        format!("/mnt/sd_0/{name}"),
        format!("/usr/data/wireguard/{name}"),
        format!("/usr/bin/{name}"),
    ];
    for p in candidates {
        if Path::new(&p).is_file() {
            return p;
        }
    }
    name.to_string()
}

fn read_cmd_line(program: &str, args: &[&str]) -> String {
    let out = Command::new(program).args(args).output();
    let Ok(out) = out else { return String::new() };
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn wg_address() -> String {
    // Prefer the live interface address.
    let addr = read_cmd_line("sh", &["-lc", "ip -4 -o addr show dev wg0 2>/dev/null | awk '{print $4}' | head -n1"]);
    if !addr.is_empty() {
        return addr;
    }
    String::new()
}

fn set_status(status: &str, detail: &str) {
    if let Some(l) = STATUS.get() {
        l.text(status);
    }
    if let Some(l) = DETAIL.get() {
        l.text(detail);
        l.hidden(detail.is_empty());
    }
}

fn action_label() -> Option<Obj> {
    ACTION_ROW.get().and_then(|row| row.child(0))
}

fn set_action_label(text: &str) {
    if let Some(l) = action_label() {
        l.text(text);
    }
}

fn tools_available() -> bool {
    // We can operate if wg-up/wg-down scripts exist or wg tools are present.
    let has_wg = command_exists("wg") || Path::new("/usr/bin/wg").is_file();
    let has_up = command_exists("wg-up") || Path::new("/usr/bin/wg-up").is_file() || Path::new("/mnt/sd_0/wg-up").is_file() || Path::new("/usr/data/wireguard/wg-up").is_file();
    let has_down = command_exists("wg-down") || Path::new("/usr/bin/wg-down").is_file() || Path::new("/mnt/sd_0/wg-down").is_file() || Path::new("/usr/data/wireguard/wg-down").is_file();
    has_wg || (has_up && has_down)
}

fn refresh_status() {
    if !has_config() {
        set_status("No config", "");
        set_action_label("Connect");
        return;
    }
    if !tools_available() {
        let up = wg_is_up();
        if up {
            set_status("Connected", &wg_address());
            set_action_label("Disconnect");
        } else {
            set_status("Unavailable", "WireGuard tools not found");
            set_action_label("Connect");
        }
        return;
    }

    if wg_is_up() {
        set_status("Connected", &wg_address());
        set_action_label("Disconnect");
    } else {
        set_status("Disconnected", "");
        set_action_label("Connect");
    }
}

fn run_script(name: &str) -> bool {
    let script = find_script(name);
    Command::new("sh")
        .arg("-c")
        .arg(format!("{} >/tmp/wg-ui.log 2>&1", shell_escape(&script)))
        .status()
        .is_ok_and(|s| s.success())
}

fn shell_escape(s: &str) -> String {
    // Simple single-quote escape for paths/names we control.
    format!("'{}'", s.replace('\'', "'\\''"))
}

fn action_cb(_e: crate::lv::Event) {
    if !has_config() {
        toast::plain("No WireGuard config");
        return;
    }
    if !tools_available() {
        toast::plain("WireGuard tools not found");
        refresh_status();
        return;
    }

    let connected = wg_is_up();
    let ok = if connected {
        run_script("wg-down")
    } else {
        run_script("wg-up")
    };
    if !ok {
        toast::plain("WireGuard command failed");
    }
    refresh_status();
}

fn screen_loaded(_e: crate::lv::Event) {
    refresh_status();
}

pub fn init(cfg: &GuiConfig) {
    let Some(screen) = screen() else { return };
    let c = settingsrow::page(screen, cfg, "WireGuard");

    let status = Obj::label(c);
    status.width(lv::pct(100));
    status.add_style(&STYLE_TEXT, 0);
    status.style_text_font(font::ui26(), 0);
    status.style_text_align(LV_TEXT_ALIGN_CENTER, 0);
    status.text("");
    STATUS.set(Some(status));

    let detail = Obj::label(c);
    detail.width(lv::pct(100));
    detail.add_style(&STYLE_TEXT, 0);
    detail.style_text_font(font::ui26(), 0);
    detail.style_text_align(LV_TEXT_ALIGN_CENTER, 0);
    detail.style_pad_bottom(12, 0);
    detail.text("");
    detail.hidden(true);
    DETAIL.set(Some(detail));

    let action_row = settingsrow::action(c, "Connect", action_cb);
    ACTION_ROW.set(Some(action_row));

    let hint = Obj::label(c);
    hint.width(lv::pct(100));
    hint.add_style(&STYLE_TEXT_DIM, 0);
    hint.style_text_font(font::ui20(), 0);
    hint.long_mode(LV_LABEL_LONG_MODE_WRAP);
    hint.text("Config: /usr/data/wireguard/wg0.conf\n(No autostart without config. SD fallback: /mnt/sd_0/wg0.conf)");
    let _ = hint;

    screen.on(LV_EVENT_SCREEN_LOADED, screen_loaded);
    refresh_status();
}

pub fn page_stop() {
    // No background work to stop.
}
