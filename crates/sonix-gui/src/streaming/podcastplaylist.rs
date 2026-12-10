use crate::lv::{self, font, sys::*, Obj, Ui, UiRef, OPA_TRANSP};

use crate::shell::gui::GuiConfig;
use crate::shell::theme::{STYLE_CARD, STYLE_CARD_PRESSED, STYLE_SCREEN, STYLE_TEXT, STYLE_TEXT_DIM};
use crate::shell::{switcher, toast};
use sonix_system::core::lang::tr;
use sonix_system::library::library::playlists as dbpl;
use sonix_system::streaming::{podcastcache, podcaststate};

const ROW_HEIGHT: i32 = 92;
const ROW_GAP: i32 = 8;

static SCREEN: Ui<Option<Obj>> = Ui::new(None);
static TITLE: Ui<Option<Obj>> = Ui::new(None);
static LIST: Ui<Option<Obj>> = Ui::new(None);
static EMPTY: Ui<Option<Obj>> = Ui::new(None);
static NAME: UiRef<String> = UiRef::new(String::new());

fn rebuild_rows() {
    let Some(list) = LIST.get() else { return };
    list.clean();
    let name = NAME.with(|n| n.clone());
    let rows = dbpl::page(&name, 0, 800);
    if let Some(empty) = EMPTY.get() { empty.hidden(!rows.is_empty()); }
    for r in rows {
        let row = Obj::button(list);
        row.size(lv::pct(100), ROW_HEIGHT);
        row.add_style(&STYLE_CARD, 0);
        row.add_style(&STYLE_CARD_PRESSED, LV_STATE_PRESSED);
        row.style_radius(12, 0);
        row.style_border_width(0, 0);
        row.style_shadow_width(0, 0);
        row.style_pad_hor(16, 0);
        row.style_pad_ver(10, 0);
        row.flex_flow(LV_FLEX_FLOW_ROW);
        row.flex_align(LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);

        let texts = Obj::new_obj(row);
        texts.flex_grow(1);
        texts.height(lv::pct(100));
        texts.style_bg_opa(OPA_TRANSP, 0);
        texts.style_border_width(0, 0);
        texts.style_pad_all(0, 0);
        texts.scrollable(false);
        texts.flex_flow(LV_FLEX_FLOW_COLUMN);
        texts.flex_align(LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_START);

        let tl = Obj::label(texts);
        let title = if !r.title.is_empty() { r.title.clone() } else if !r.path.is_empty() { r.path.rsplit('/').next().unwrap_or(&r.path).to_string() } else { tr("podcast_episode") };
        tl.text(&title);
        tl.long_mode(LV_LABEL_LONG_MODE_DOTS);
        tl.width(lv::pct(100));
        tl.height(font::ui24().line_height());
        tl.add_style(&STYLE_TEXT, 0);
        tl.style_text_font(font::ui24(), 0);

        let mut detail = if !r.feed_title.is_empty() { r.feed_title.clone() } else { r.artist.clone() };
        let played = (r.episode_id > 0 && podcaststate::get_episode(r.episode_id).is_some_and(|s| s.played))
            || (!r.path.is_empty() && podcaststate::get(&r.path).is_some_and(|s| s.played));
        if played {
            if !detail.is_empty() { detail.push_str(" · "); }
            detail.push_str(&tr("podcast_heard"));
        }
        if !detail.is_empty() {
            let dl = Obj::label(texts);
            dl.text(&detail);
            dl.long_mode(LV_LABEL_LONG_MODE_DOTS);
            dl.width(lv::pct(100));
            dl.add_style(&STYLE_TEXT_DIM, 0);
            dl.style_text_font(font::ui16(), 0);
        }

        let playable = (!r.path.is_empty() && std::path::Path::new(&r.path).exists())
            || (r.episode_id > 0 && podcastcache::find(r.episode_id).is_some())
            || !r.enclosure.is_empty();
        row.on(LV_EVENT_CLICKED, move |_| {
            if playable {
                toast::error("podcast_could_not_start");
            } else {
                toast::error("podcast_could_not_start");
            }
        });
    }
}

pub fn init(cfg: &GuiConfig) {
    let s = Obj::screen();
    s.add_style(&STYLE_SCREEN, 0);
    SCREEN.set(Some(s));

    let root = Obj::new_obj(s);
    root.size(lv::pct(100), lv::pct(100));
    root.style_bg_opa(OPA_TRANSP, 0);
    root.style_border_width(0, 0);
    root.style_pad_all(cfg.padding, 0);
    root.style_pad_row(12, 0);
    root.flex_flow(LV_FLEX_FLOW_COLUMN);
    root.flex_align(LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_START);
    root.scrollable(false);

    let title = Obj::label(root);
    title.text(&tr("playlists"));
    title.add_style(&STYLE_TEXT, 0);
    title.style_text_font(font::ui28(), 0);
    TITLE.set(Some(title));

    let list = Obj::new_obj(root);
    list.width(lv::pct(100));
    list.flex_grow(1);
    list.style_bg_opa(OPA_TRANSP, 0);
    list.style_border_width(0, 0);
    list.style_pad_all(0, 0);
    list.style_pad_row(ROW_GAP, 0);
    list.flex_flow(LV_FLEX_FLOW_COLUMN);
    list.flex_align(LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_START);
    LIST.set(Some(list));

    let empty = Obj::label(root);
    empty.text(&tr("podcast_no_episodes"));
    empty.add_style(&STYLE_TEXT_DIM, 0);
    empty.style_text_font(font::ui20(), 0);
    empty.hidden(true);
    EMPTY.set(Some(empty));
}

pub fn open(name: &str) {
    NAME.with(|n| *n = name.to_string());
    if let Some(t) = TITLE.get() { t.text(name); }
    rebuild_rows();
    if let Some(s) = SCREEN.get() { switcher::switch_screen(s); }
}

pub fn screen() -> Option<Obj> { SCREEN.get() }
