//! Keeping episodes on the card (podcastpage.c, "the card that follows the
//! download"): podcastdl keeps one download at a time, so the episodes chosen
//! together go down one after the other behind the same card.

use super::worker::BROWSING;
use crate::lv::{self, font, sys::*, Obj, Timer, Ui, UiRef, OPA_60, OPA_COVER, RADIUS_CIRCLE, SIZE_CONTENT};
use crate::shell::gui::GuiConfig;
use crate::shell::theme::{theme, STYLE_CARD, STYLE_TEXT, STYLE_TEXT_DIM};
use crate::shell::toast;
use sonix_system::core::lang::{tr, trf};
use sonix_system::device::power;
use sonix_system::streaming::podcast::Episode;
use sonix_system::streaming::podcastdl::{self, State};

const POLL_MS: u32 = 250;

#[derive(Clone, Copy)]
struct Widgets {
    veil: Obj,
    title: Obj,
    name: Obj,
    bar: Obj,
    amount: Obj,
    timer: Timer,
}

struct Queue {
    episodes: Vec<Episode>,
    /// While it runs, its card covers the page: one queue at a time.
    running: bool,
    next: usize,
    done: usize,
    failed: usize,
    cancelled: bool,
    feed_title: String,
}

static W: Ui<Option<Widgets>> = Ui::new(None);
static Q: UiRef<Queue> = UiRef::new(Queue {
    episodes: Vec::new(),
    running: false,
    next: 0,
    done: 0,
    failed: 0,
    cancelled: false,
    feed_title: String::new(),
});

fn close(w: Widgets) {
    w.timer.pause();
    w.veil.hidden(true);
    power::hold_screen_on(false);
}

/// "12.4 / 58.0 MB · 21%", or the megabytes alone when the server gave no
/// length.
fn amount_text(done: i64, total: i64) -> String {
    let mb = |b: i64| b as f64 / (1024.0 * 1024.0);
    if total > 0 {
        let permille = done * 1000 / total;
        format!("{:.1} / {:.1} MB \u{b7} {}%", mb(done), mb(total), permille / 10)
    } else {
        format!("{:.1} MB", mb(done))
    }
}

fn paint(w: Widgets, done: i64, total: i64) {
    w.bar.bar_value(if total > 0 { (done * 1000 / total) as i32 } else { 0 }, false);
    w.amount.text(&amount_text(done, total));
}

/// The next episode of the queue that is not on the card yet. False when
/// none is left to start.
fn start_next(w: Widgets) -> bool {
    loop {
        let item = Q.with(|q| {
            if q.cancelled || q.next >= q.episodes.len() {
                return None;
            }
            q.next += 1;
            Some((q.episodes[q.next - 1].clone(), q.feed_title.clone(), q.next, q.episodes.len()))
        });
        let Some((episode, feed_title, number, count)) = item else { return false };
        if podcastdl::exists(&episode, &feed_title) {
            continue;
        }
        let (author, image) = BROWSING.lock().unwrap_or_else(|e| e.into_inner()).clone();
        if !podcastdl::start(&episode, &feed_title, &author, &image) {
            Q.with(|q| q.failed += 1);
            continue;
        }
        w.name.text(&episode.title);
        if count > 1 {
            let n = trf("podcast_download_count", &[&number, &count]);
            w.title.text(&format!("{} \u{b7} {n}", tr("podcast_downloading")));
        } else {
            w.title.text(&tr("podcast_downloading"));
        }
        paint(w, 0, 0);
        return true;
    }
}

/// What the queue came to, once it is over.
fn report() {
    let (done, failed, cancelled) = Q.with(|q| (q.done, q.failed, q.cancelled));
    if cancelled {
        return;
    }
    if done == 0 && failed > 0 {
        toast::error("podcast_download_failed");
    } else if done == 1 && failed == 0 {
        toast::success("podcast_download_done");
    } else if done > 0 {
        let text = trf("podcast_downloads_done", &[&done]);
        if failed > 0 {
            toast::error(&text);
        } else {
            toast::success(&text);
        }
    }
}

fn finish() {
    Q.with(|q| {
        q.episodes.clear();
        q.running = false;
        q.next = 0;
    });
}

fn poll() {
    let Some(w) = W.get() else { return };
    let (state, done, total) = podcastdl::state();
    paint(w, done, total);
    if matches!(state, State::Running) {
        return;
    }
    podcastdl::acknowledge();
    Q.with(|q| match state {
        State::Done => q.done += 1,
        State::Failed => q.failed += 1,
        State::Cancelled => q.cancelled = true,
        _ => {}
    });
    if start_next(w) {
        return;
    }
    close(w);
    report();
    finish();
}

fn cancel() {
    Q.with(|q| q.cancelled = true);
    podcastdl::cancel();
    if let Some(w) = W.get() {
        w.amount.text(&tr("podcast_download_cancelling"));
    }
}

/// Downloads `episodes` into the folder named after `feed_title`, behind the
/// card. Those already on the card are left out.
pub(super) fn start(episodes: Vec<Episode>, feed_title: &str) {
    let Some(w) = W.get() else { return };
    if episodes.is_empty() || Q.with(|q| q.running) || podcastdl::busy() {
        toast::error("podcast_download_failed");
        return;
    }
    let all_there = episodes.iter().all(|e| podcastdl::exists(e, feed_title));
    let count = episodes.len();
    if all_there {
        toast::plain(if count == 1 { "podcast_already_downloaded" } else { "podcast_all_already_downloaded" });
        return;
    }
    Q.with(|q| {
        *q = Queue { episodes, running: true, next: 0, done: 0, failed: 0, cancelled: false, feed_title: feed_title.to_string() };
    });
    if !start_next(w) {
        toast::error("podcast_download_failed");
        finish();
        return;
    }
    // Theme colours are read at every opening: the card is built once.
    w.bar.style_bg_color(theme().accent, LV_PART_INDICATOR);
    w.veil.hidden(false);
    w.veil.move_foreground();
    power::hold_screen_on(true);
    w.timer.reset();
    w.timer.resume();
}

pub(super) fn build(cfg: &GuiConfig) {
    let veil = Obj::new_obj(lv::layer_top());
    veil.size(lv::pct(100), lv::pct(100));
    veil.style_bg_color(lv::BLACK, 0);
    veil.style_bg_opa(OPA_60, 0);
    veil.style_border_width(0, 0);
    veil.style_radius(0, 0);
    veil.scrollable(false);
    veil.clickable(true);
    veil.hidden(true);

    let card = Obj::new_obj(veil);
    card.size(cfg.screen_width - 2 * cfg.padding, SIZE_CONTENT);
    card.add_style(&STYLE_CARD, 0);
    card.style_radius(16, 0);
    card.style_border_width(0, 0);
    card.style_shadow_width(0, 0);
    card.style_pad_all(20, 0);
    card.style_pad_row(14, 0);
    card.scrollable(false);
    card.flex_flow(LV_FLEX_FLOW_COLUMN);
    card.align(LV_ALIGN_CENTER, 0, cfg.top_bar_height / 2);

    let title = Obj::label(card);
    title.text(&tr("podcast_downloading"));
    title.add_style(&STYLE_TEXT, 0);
    title.style_text_font(font::ui24(), 0);

    let name = Obj::label(card);
    name.long_mode(LV_LABEL_LONG_MODE_DOTS);
    name.width(lv::pct(100));
    name.style_max_height(2 * font::ui20().line_height(), 0);
    name.add_style(&STYLE_TEXT_DIM, 0);
    name.style_text_font(font::ui20(), 0);

    let bar = Obj::bar(card);
    bar.size(lv::pct(100), 12);
    bar.bar_range(0, 1000);
    bar.style_bg_color(theme().surface_pressed, LV_PART_MAIN);
    bar.style_bg_opa(OPA_COVER, LV_PART_MAIN);
    bar.style_bg_color(theme().accent, LV_PART_INDICATOR);
    bar.style_radius(RADIUS_CIRCLE, LV_PART_MAIN);
    bar.style_radius(RADIUS_CIRCLE, LV_PART_INDICATOR);

    let amount = Obj::label(card);
    amount.add_style(&STYLE_TEXT_DIM, 0);
    amount.style_text_font(font::ui18(), 0);

    let cancel_btn = Obj::button(card);
    cancel_btn.size(lv::pct(100), 56);
    cancel_btn.style_radius(RADIUS_CIRCLE, 0);
    cancel_btn.style_shadow_width(0, 0);
    cancel_btn.style_border_width(0, 0);
    cancel_btn.style_bg_color(theme().surface_pressed, 0);
    cancel_btn.on(LV_EVENT_CLICKED, |_| cancel());
    let cancel_label = Obj::label(cancel_btn);
    cancel_label.text(&tr("cancel"));
    cancel_label.style_text_font(font::ui22(), 0);
    cancel_label.style_text_color(theme().text_primary, 0);
    cancel_label.center();

    let timer = Timer::new(POLL_MS, |_| poll());
    timer.pause();
    W.set(Some(Widgets { veil, title, name, bar, amount, timer }));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn amounts() {
        assert_eq!(amount_text(0, 0), "0.0 MB");
        assert_eq!(amount_text(5 * 1024 * 1024, 10 * 1024 * 1024), "5.0 / 10.0 MB \u{b7} 50%");
    }
}
