use super::*;
use crate::testutil::{with_lvgl, H, W};

#[test]
fn rows_are_a_pitch_apart_without_discs() {
    assert_eq!(model::row_y_in(0, &[], 0), 0);
    assert_eq!(model::row_y_in(0, &[], 3), 3 * ROW_PITCH);
    assert_eq!(model::row_y_in(250, &[], 2), 250 + 2 * ROW_PITCH);
    // Above the first row and inside the head is the first row.
    assert_eq!(model::row_at_y_in(250, &[], 10, 0), 0);
    assert_eq!(model::row_at_y_in(250, &[], 10, 250 + ROW_PITCH + 5), 1);
    // Clamped to the list.
    assert_eq!(model::row_at_y_in(0, &[], 10, 100 * ROW_PITCH), 9);
    assert_eq!(model::row_at_y_in(0, &[], 0, 500), 0);
}

#[test]
fn disc_headings_push_their_rows_down() {
    // Two discs: rows 0..4 and 4..8, a heading above rows 0 and 4.
    let discs = [0, 4];
    assert_eq!(model::row_y_in(0, &discs, 0), DISC_HEAD_PITCH);
    assert_eq!(model::row_y_in(0, &discs, 3), DISC_HEAD_PITCH + 3 * ROW_PITCH);
    assert_eq!(model::row_y_in(0, &discs, 4), 2 * DISC_HEAD_PITCH + 4 * ROW_PITCH);
    // The end of the list, gap included.
    assert_eq!(model::row_y_in(100, &discs, 8), 100 + 2 * DISC_HEAD_PITCH + 8 * ROW_PITCH);
    // Every row's top maps back to that row, and so does a point inside it.
    for i in 0..8 {
        let y = model::row_y_in(100, &discs, i);
        assert_eq!(model::row_at_y_in(100, &discs, 8, y), i);
        assert_eq!(model::row_at_y_in(100, &discs, 8, y + ROW_HEIGHT - 1), i);
    }
    // The heading above row 4 still belongs to row 3.
    let heading = model::row_y_in(0, &discs, 4) - 1;
    assert_eq!(model::row_at_y_in(0, &discs, 8, heading), 3);
}

#[test]
fn disc_runs_need_two_to_a_box_set() {
    assert!(head::disc_runs(&[1, 1, 1]).is_empty());
    assert_eq!(head::disc_runs(&[1, 1, 2, 2, 3]), vec![(0, 1), (2, 2), (4, 3)]);
    let disarray: Vec<u16> = (0..(DISC_HEAD_MAX as u16 + 1)).collect();
    assert!(head::disc_runs(&disarray).is_empty());
}

#[test]
fn dedupe_keeps_the_first_of_each() {
    let v = |s: &[&str]| s.iter().map(|x| x.to_string()).collect::<Vec<_>>();
    assert_eq!(select::dedupe_paths(v(&["/a", "/b", "/a", "/c", "/b"])), v(&["/a", "/b", "/c"]));
    assert_eq!(select::dedupe_paths(v(&[])), v(&[]));
}

#[test]
fn sort_masks_pick_the_order() {
    let none = SortMasks::default();
    assert_eq!(order_for(none, List::Tracks, Filter::None), (Order::Default, false));
    let m = SortMasks { desc: bit(List::Albums), added: bit(List::Albums), year: 0 };
    assert_eq!(order_for(m, List::Albums, Filter::None), (Order::Added, true));
    // Inside one artist there is no date to go by: the name, still reversed.
    assert_eq!(order_for(m, List::Albums, Filter::Artist), (Order::Default, true));
    // By year runs either way in the database, never read backwards.
    let y = SortMasks { desc: bit(List::Tracks), added: 0, year: bit(List::Tracks) };
    assert_eq!(order_for(y, List::Tracks, Filter::None), (Order::YearDesc, false));
    // Artists have no year.
    let ya = SortMasks { desc: 0, added: 0, year: bit(List::Artists) };
    assert_eq!(order_for(ya, List::Artists, Filter::None), (Order::Default, false));
}

#[test]
fn sort_menu_choices_round_trip() {
    use menus::SortChoice::*;
    for choice in [NameAz, NameZa, AddedNew, AddedOld, YearUp, YearDown] {
        let m = menus::masks_for_choice(SortMasks::default(), List::Tracks, choice);
        assert_eq!(menus::current_choice(m, List::Tracks, Filter::None), choice);
        // Other lists' bits are left alone.
        let other = menus::masks_for_choice(SortMasks { desc: bit(List::Genres), added: 0, year: 0 }, List::Tracks, choice);
        assert_ne!(other.desc & bit(List::Genres), 0);
    }
    // The app is told a list by year runs A-Z.
    let prefs = sort_prefs_of(SortMasks { desc: bit(List::Tracks) | bit(List::Artists), added: 2, year: bit(List::Tracks) }, true);
    assert_eq!(prefs, SortPrefs { desc_mask: bit(List::Artists), added_mask: 2, artist_by_album: false, favourites_reversed: true });
}

#[test]
fn strip_slots_land_on_rows() {
    let mut counts = [0; INDEX_BUCKETS];
    counts[1] = 3; // A
    counts[3] = 2; // C
    counts[27] = 1; // past Z
    let first = index::bucket_starts(&counts, 6, false);
    assert_eq!((first[1], first[3], first[27], first[2]), (0, 3, 5, -1));
    let rows = index::slot_rows(&first, false);
    // '#' has nothing and lands on A; B lands on C; past the last, the last.
    assert_eq!((rows[0], rows[1], rows[2], rows[3], rows[26], rows[27]), (0, 0, 3, 3, 5, 5));

    // Z-A: the same rows from the other end, the strip turned round.
    let first = index::bucket_starts(&counts, 6, true);
    assert_eq!((first[27], first[3], first[1]), (0, 1, 3));
    let rows = index::slot_rows(&first, true);
    // Slot 25 is B, which nothing starts with: it lands on A below it.
    assert_eq!((rows[0], rows[24], rows[25], rows[26], rows[27]), (0, 1, 3, 3, 3));
}

#[test]
fn tint_stays_in_its_band() {
    // A light sleeve makes a light page, a dark one a dark page.
    let (r, g, b) = head::tint_bg_rgb(0xF0E060, 220, true);
    let l = (r as i32 * 299 + g as i32 * 587 + b as i32 * 114) / 1000;
    assert!((TINT_LIGHT_MIN - 2..=TINT_LIGHT_MAX + 2).contains(&l), "{l}");
    let (r, g, b) = head::tint_bg_rgb(0x103080, 40, false);
    let l = (r as i32 * 299 + g as i32 * 587 + b as i32 * 114) / 1000;
    assert!((TINT_DARK_MIN - 2..=TINT_DARK_MAX + 2).contains(&l), "{l}");
    // Pure red is taken down to TINT_SAT_MAX.
    let (r, g, b) = head::tint_bg_rgb(0xFF0000, 76, false);
    let (hi, lo) = (r.max(g).max(b) as i32, r.min(g).min(b) as i32);
    assert!((hi - lo) * 256 <= hi * TINT_SAT_MAX + 256);
}

#[test]
fn builds_and_loads() {
    with_lvgl(|| {
        let cfg = GuiConfig { screen_width: W, screen_height: H, padding: 12, top_bar_height: 48, sd_root_path: "/tmp".into() };
        screens::create_all();
        init(&cfg);
        for s in [&screens::MEDIALIST, &screens::MEDIALIST_TRACKS, &screens::MEDIALIST_ALBUMS] {
            s.obj().send_event(LV_EVENT_SCREEN_LOADED, std::ptr::null_mut());
        }
        lv::timer_handler();
        notify_now_playing();
        refresh_visible();

        // A list of paths fills the track panel without a library.
        let paths: Vec<String> = (0..40).map(|i| format!("/tmp/none/{i:02} song.flac")).collect();
        let names: Vec<String> = (0..40).map(|i| if i % 2 == 0 { format!("Song {i}") } else { String::new() }).collect();
        open_paths("A playlist", &paths, Some(&names), None, Some("mix"));
        assert_eq!(pc(TRACKS).count, 40);
        assert!(pc(TRACKS).from_paths);
        assert_eq!(model::row_at(TRACKS, 1).map(|r| r.0), Some("01 song.flac".to_owned()));
        let w = pw(TRACKS).unwrap();
        w.list.scroll_to_y(20 * ROW_PITCH, false);
        lv::tick_inc(50);
        lv::timer_handler();
        let bound: Vec<i32> = (0..ROW_POOL).map(|i| rs(TRACKS, i).index).collect();
        assert!(bound.contains(&20), "{bound:?}");

        playlist_renamed("mix", "mix 2");
        assert_eq!(pd(TRACKS, |d| d.playlist.clone()), "mix 2");
        rows::model_remove(TRACKS, 0);
        assert_eq!(pc(TRACKS).count, 39);

        // Without a card nothing opens.
        if !library::is_open() {
            open("Albums", List::Albums, Filter::None, None);
            assert!(!step_back_to_player());
        }
        panel_back_peek();
        assert!(!panel_back_guard());

        // An empty index: each kind of list opens on its own screen, and a
        // second list on the same screen is a step the chevron takes back.
        let db = std::env::temp_dir().join(format!("sonix-medialist-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&db);
        assert!(library::open(db.to_str().unwrap()));
        {
            open("Albums", List::Albums, Filter::None, None);
            assert!(screens::MEDIALIST.is(lv::screen_active()));
            open("Artists", List::Artists, Filter::None, None);
            assert!(panel_back_peek());
            assert!(panel_back_guard());
            assert_eq!(pc(NAMES).kind, List::Albums);
            open("Somebody", List::Albums, Filter::Artist, Some("Somebody"));
            assert!(screens::MEDIALIST_ALBUMS.is(lv::screen_active()));
            open("Record", List::Tracks, Filter::Album, Some("Record"));
            assert!(screens::MEDIALIST_TRACKS.is(lv::screen_active()));
            set_album_head(!album_head());
            set_album_head(!album_head());
            open("Favourites", List::Favourites, Filter::None, None);
            open_artist("Somebody");
            lv::tick_inc(200);
            lv::timer_handler();
            library::close();
        }
        let _ = std::fs::remove_file(&db);
    });
}
