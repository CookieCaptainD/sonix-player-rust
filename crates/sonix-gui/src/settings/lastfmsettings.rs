//! The Last.fm page, reached from Music settings, and its sign-in screen
//! (lastfmsettings.c). Also runs the once-a-second timer that tells the
//! Last.fm and play-count code what is playing.

use crate::lv::{self, font, sys::*, Obj, Ui, OPA_TRANSP};
use crate::shell::confirm;
use crate::shell::gui::GuiConfig;
use crate::shell::icons::{ICON_EYE, ICON_EYE_OFF};
use crate::shell::keyboard::{self, Accept, Keyboard};
use crate::shell::settingsrow;
use crate::shell::switcher;
use crate::shell::theme::{STYLE_CARD, STYLE_ICON, STYLE_SCREEN, STYLE_TEXT_DIM};
use crate::shell::toast;
use sonix_system::audio::player as audio;
use sonix_system::core::lang::{tr, trf};
use sonix_system::lastfm::{self, LoginResult, State};
use sonix_system::library::playcount;
use sonix_system::net::wifi;
use sonix_system::playback::{audiobook, device_state};
use sonix_system::streaming::{podcastcache, radio};

const TICK_MS: u32 = 1000;
const KEYBOARD_H: i32 = 316;

#[derive(Clone, Copy)]
struct PageW {
    screen: Obj,
    enabled: Obj,
    account: Obj,
    status: Obj,
    queued: Obj,
    note: Obj,
}

#[derive(Clone, Copy)]
struct LoginW {
    screen: Obj,
    user: Obj,
    password: Obj,
    eye: Obj,
    keyboard: Keyboard,
}

static PAGE: Ui<Option<PageW>> = Ui::new(None);
static LOGIN: Ui<Option<LoginW>> = Ui::new(None);
static SEEN_LOGIN_SERIAL: Ui<u32> = Ui::new(0);
static WAITING_FOR_LOGIN: Ui<bool> = Ui::new(false);

pub fn screen() -> Option<Obj> {
    PAGE.get().map(|p| p.screen)
}

fn status_text(st: &lastfm::Status) -> String {
    match st.state {
        State::Unavailable => tr("lastfm_unavailable"),
        State::Off => tr("lastfm_state_off"),
        State::SignedOut => tr("lastfm_not_signed_in"),
        State::SigningIn => tr("lastfm_state_signing_in"),
        State::Connected => tr("connected"),
        State::SessionExpired => tr("lastfm_state_session_expired"),
        State::Refused => st.detail.clone(),
    }
}

fn refresh() {
    let Some(p) = PAGE.get() else { return };
    let st = lastfm::status();
    p.enabled.set_state(LV_STATE_CHECKED, st.enabled);
    if st.state == State::Unavailable {
        p.enabled.add_state(LV_STATE_DISABLED);
    }
    p.account.text(&if st.user.is_empty() { tr("lastfm_not_signed_in") } else { st.user.clone() });
    p.status.text(&status_text(&st));
    p.note.text(&tr(if st.state == State::Unavailable { "api_keys_unavailable" } else { "lastfm_note" }));
    p.queued.text(&st.queued.to_string());
}

/// The keyboard writes into the last field touched; one caret blinks.
fn focus_field(l: &LoginW, field: Obj) {
    let other = if field == l.user { l.password } else { l.user };
    keyboard::set_field(l.keyboard, field);
    field.add_state(LV_STATE_FOCUSED);
    other.remove_state(LV_STATE_FOCUSED);
    keyboard::show_caret(field, true);
    keyboard::show_caret(other, false);
}

fn open_login() {
    let Some(l) = LOGIN.get() else { return };
    l.user.ta_text("");
    l.password.ta_text("");
    l.password.ta_password_mode(true);
    l.eye.src(&*ICON_EYE);
    keyboard::refresh_password(l.password);
    keyboard::reset(l.keyboard);
    focus_field(&l, l.user);
    switcher::switch_screen(l.screen);
}

fn account_clicked() {
    let st = lastfm::status();
    if st.state == State::Unavailable {
        toast::error("api_keys_unavailable");
        return;
    }
    if st.state == State::SigningIn {
        return;
    }
    if !st.user.is_empty() {
        let message = trf("sign_out_confirm_note", &[&"Last.fm"]);
        confirm::show(
            Some("lastfm_sign_out"),
            Some(&message),
            Some("leave"),
            Some(Box::new(|| {
                lastfm::logout();
                toast::success("signed_out");
                refresh();
            })),
        );
        return;
    }
    open_login();
}

fn build_page(cfg: &GuiConfig) {
    let screen = Obj::screen();
    let container = settingsrow::page(screen, cfg, "lastfm");

    let (_, enabled) = settingsrow::toggle(container, "lastfm_scrobble", |e| {
        let on = e.target().checked();
        lastfm::set_enabled(on);
        let st = lastfm::status();
        // Switched on with no account behind it: the sign-in is next.
        if on && st.user.is_empty() && st.state != State::SigningIn {
            open_login();
        }
        refresh();
    });
    let (_, account) = settingsrow::add(container, "lastfm_account", true, |_| account_clicked());
    let (status_row, status) = settingsrow::add(container, "lastfm_status", true, |_| {});
    let (queued_row, queued) = settingsrow::add(container, "lastfm_queued", true, |_| {});
    status_row.clickable(false);
    queued_row.clickable(false);
    let (account, status, queued) = (account.unwrap(), status.unwrap(), queued.unwrap());

    // A user name or a message from Last.fm can be longer than the room
    // beside the name: one line, cut with an ellipsis.
    for v in [account, status] {
        v.long_mode(LV_LABEL_LONG_MODE_DOTS);
        v.style_max_width(lv::pct(60), 0);
        v.height(font::ui24().line_height());
    }

    let note = Obj::label(container);
    note.long_mode(LV_LABEL_LONG_MODE_WRAP);
    note.width(lv::pct(100));
    note.add_style(&STYLE_TEXT_DIM, 0);
    note.style_text_font(font::ui22(), 0);
    note.text(&tr("lastfm_note"));

    screen.on(LV_EVENT_SCREEN_LOADED, |_| refresh());
    switcher::attach_back_gesture(Some(screen));
    PAGE.set(Some(PageW { screen, enabled, account, status, queued, note }));
}

fn login_accept() {
    let Some(l) = LOGIN.get() else { return };
    let (name, password) = (l.user.ta_get_text(), l.password.ta_get_text());
    if name.is_empty() || password.is_empty() {
        toast::error("credentials_required");
        return;
    }
    let w = wifi::status();
    if w.state != wifi::State::Connected || w.ip.is_empty() {
        toast::error("enable_wi_fi_first");
        return;
    }
    lastfm::login(&name, &password);
    l.password.ta_text("");
    WAITING_FOR_LOGIN.set(true);
    toast::busy("lastfm_state_signing_in");
}

fn make_field(parent: Obj, cfg: &GuiConfig, placeholder: &str, y: i32) -> Obj {
    let f = Obj::textarea(parent);
    f.ta_one_line(true);
    f.ta_placeholder(&tr(placeholder));
    f.size(cfg.screen_width - 2 * cfg.padding, 62);
    f.scrollbar_mode(LV_SCROLLBAR_MODE_OFF);
    f.align(LV_ALIGN_TOP_LEFT, cfg.padding, y);
    f.add_style(&STYLE_CARD, 0);
    f.style_radius(12, 0);
    f.style_border_width(0, 0);
    f.style_shadow_width(0, 0);
    f.style_pad_all(14, 0);
    f.style_text_font(font::ui24(), 0);
    keyboard::style_caret(f);
    f.on(LV_EVENT_CLICKED, |e| {
        if let Some(l) = LOGIN.get() {
            focus_field(&l, e.target());
        }
    });
    f
}

fn build_login(cfg: &GuiConfig) {
    let screen = Obj::screen();
    screen.add_style(&STYLE_SCREEN, 0);
    settingsrow::title(screen, cfg, "lastfm_sign_in");
    let top = settingsrow::content_top(cfg);

    let user = make_field(screen, cfg, "lastfm_username", top);
    let password = make_field(screen, cfg, "password", top + 78);
    keyboard::style_password(password, 0);
    password.style_pad_right(60, 0);

    let eye_btn = Obj::button(screen);
    eye_btn.size(56, 56);
    eye_btn.align(LV_ALIGN_TOP_RIGHT, -cfg.padding - 4, top + 78 + 3);
    eye_btn.style_bg_opa(OPA_TRANSP, 0);
    eye_btn.style_shadow_width(0, 0);
    eye_btn.style_border_width(0, 0);
    eye_btn.on(LV_EVENT_CLICKED, |_| {
        let Some(l) = LOGIN.get() else { return };
        let hidden = !l.password.ta_get_password_mode();
        l.password.ta_password_mode(hidden);
        l.eye.src(if hidden { &*ICON_EYE } else { &*ICON_EYE_OFF });
        keyboard::refresh_password(l.password);
    });
    let eye = Obj::image(eye_btn);
    eye.add_style(&STYLE_ICON, 0);
    eye.src(&*ICON_EYE);
    eye.center();

    let note = Obj::label(screen);
    note.long_mode(LV_LABEL_LONG_MODE_WRAP);
    note.width(cfg.screen_width - 2 * cfg.padding);
    note.align(LV_ALIGN_TOP_LEFT, cfg.padding, top + 156);
    note.add_style(&STYLE_TEXT_DIM, 0);
    note.style_text_font(font::ui18(), 0);
    note.text(&tr("lastfm_login_note"));

    let kb = keyboard::create(screen, cfg.screen_width, KEYBOARD_H, user, Accept::Text("ok"), login_accept);
    switcher::attach_back_gesture(Some(screen));
    LOGIN.set(Some(LoginW { screen, user, password, eye, keyboard: kb }));
}

fn login_finished(st: &lastfm::Status) {
    if !WAITING_FOR_LOGIN.replace(false) {
        return;
    }
    toast::busy_end();
    match st.login_result {
        LoginResult::Ok => {
            if LOGIN.get().is_some_and(|l| l.screen == lv::screen_active()) {
                switcher::back();
            }
            toast::success("signed_in");
        }
        LoginResult::WrongCredentials => toast::error("lastfm_wrong_credentials"),
        LoginResult::NoReply => toast::error("lastfm_no_reply"),
        LoginResult::Refused => toast::error(&st.detail),
        #[allow(unreachable_patterns)]
        _ => {}
    }
}

/// What is playing, for Last.fm and the player's own play counts, and the
/// page while it is on screen.
fn tick() {
    let file = audio::current_file();
    let playing = audio::status() == audio::Status::Playing;
    let (position, duration) = audio::progress();
    let skip = radio::is_active() || audiobook::is_playing() || podcastcache::is_episode(&file);

    // The player's own count, by the same rule, Last.fm in use or not.
    playcount::note_playback(&playcount::Playback { playing, file: &file, position, duration, skip });

    if lastfm::active() {
        // Tags only once device_state has read them for this very file.
        let (m, tags_file) = device_state::loaded_metadata();
        let tags = !file.is_empty() && tags_file == file;
        let artist = if !tags { "" } else if m.artist.is_empty() { &m.album_artist } else { &m.artist };
        lastfm::note_playback(&lastfm::Playback {
            playing,
            file: &file,
            position,
            duration,
            artist,
            title: if tags { &m.title } else { "" },
            album: if tags { &m.album } else { "" },
            skip,
        });
    }

    let st = lastfm::status();
    if st.login_serial != SEEN_LOGIN_SERIAL.get() {
        SEEN_LOGIN_SERIAL.set(st.login_serial);
        login_finished(&st);
    }
    if screen() == Some(lv::screen_active()) {
        refresh();
    }
}

pub fn init(cfg: &GuiConfig) {
    if PAGE.get().is_some() {
        return;
    }
    build_page(cfg);
    build_login(cfg);
    SEEN_LOGIN_SERIAL.set(lastfm::status().login_serial);
    refresh();
    lv::Timer::new(TICK_MS, |_| tick());
}
