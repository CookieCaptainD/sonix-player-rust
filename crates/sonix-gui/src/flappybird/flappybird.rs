//! Flappy Bird, from the More page (flappybird.c).
//!
//! The artwork is read from usr/resource/sonix/gui/flappybird when the game is
//! opened and freed when it is left: nothing of it stays in memory in between.
//! The best score is kept in the config, [flappybird] best, and whether the
//! game plays its own sounds -- stopping the music -- in [flappybird] sound.

use std::time::Instant;

use super::flappysound::{self, Sfx};
use crate::lv::{self, sys::*, Event, Image, Obj, Timer, Ui, UiRef, OPA_COVER};
use crate::screens;
use crate::shell::gui::{self, GuiConfig};
use crate::shell::{switcher, topbar, volume_overlay};
use sonix_system::core::config;
use sonix_system::core::respath::SONIX_RESOURCE_DIR;

// ---------------------------------------------------------------------------
// the world
// ---------------------------------------------------------------------------
//
// The game runs in the artwork's own pixels, 60 steps a second, and every
// drawing is shown at four times its size, drawn straight into the frame. The
// background and the ground are kept already widened four times (`bg_wide`,
// `ground_wide`), so a row of either is one or two copies.

const ART_MAX_BYTES: u64 = 256 * 1024;

const SCALE: i32 = 4;

const STEP_US: i64 = 16667;
const MAX_STEPS_PER_TICK: i64 = 4;
// A gap between two ticks from which the steps it held are made up.
const CATCH_UP_US: i64 = 50000;
// The tick's own period. Each tick runs the steps its time is worth and puts
// the frame on the panel before returning.
const TICK_MS: u32 = 16;
// A gap between two ticks this long means the panel was dark: a game in
// progress waits for a tap instead of carrying on.
const STALL_US: i64 = 250000;

const BG_W: i32 = 144;
const BG_H: i32 = 256;
const GROUND_W: i32 = 168;
const GROUND_H: i32 = 56;

// The game itself runs in units of half an artwork pixel -- the 288x512
// coordinates of the original, whose physics this reproduces -- and a unit is
// UNIT_PX panel pixels.
const UNIT_PX: i32 = SCALE / 2;

// Units a step for the ground and the pipes; panel pixels a step for the
// background, a quarter of the ground's speed.
const WORLD_SPEED: i32 = 2;
const BG_PX_PER_STEP: i32 = 1;

const PIPE_W: i32 = 26; // artwork pixels
const PIPE_H: i32 = 160;
const PIPE_W_U: i32 = PIPE_W * 2;
const PIPE_H_U: i32 = PIPE_H * 2;
const PIPE_GAP_U: i32 = 96;
const PIPE_SPACING_U: i32 = 157;
const PIPE_COUNT: usize = 3;
const FIRST_PIPE_AHEAD_U: i32 = 120;
// The opening stays this far from the top of the screen and from the ground,
// and moves at least PIPE_MIN_CHANGE_U from one pipe to the next.
const PIPE_MARGIN_U: i32 = 32;
const PIPE_MIN_CHANGE_U: i32 = 24;

// The bird is a BIRD_BOX_U square hit box with its left edge at BIRD_LEFT_U,
// and the drawing centred on it.
const BIRD_W: i32 = 17; // artwork pixels
const BIRD_H: i32 = 12;
const BIRD_BOX_U: i32 = 20;
const BIRD_LEFT_U: i32 = 62;

// Per step, in units. The height is a whole number moved by the speed
// truncated toward zero, and a flap takes only with the top of the box on the
// screen. With the whole drawing above the screen the bird is lost.
const GRAVITY: f32 = 0.3;
const FLAP_VELOCITY: f32 = -5.0;
const MAX_FALL: f32 = 8.0;
const LOST_ABOVE_U: i32 = -(BIRD_BOX_U / 2 + BIRD_H);

// Degrees, positive with the beak down. A flap sets the turning speed to
// ROT_FLAP_RATE, which grows by ROT_ACCEL a step; the angle stays within
// ROT_MIN..ROT_MAX.
const ROT_FLAP_RATE: f32 = -10.0;
const ROT_ACCEL: f32 = 0.4;
const ROT_MIN: f32 = -20.0;
const ROT_MAX: f32 = 90.0;

// The wings go 1-2-3-2 on an animation clock of ANIM_MS_PER_STEP a step: one
// drawing every IDLE_FRAME_MS while waiting, and after a flap FLAP_FRAMES
// drawings of FLAP_FRAME_MS each, then the middle drawing until the next flap.
const ANIM_MS_PER_STEP: f32 = 15.0;
const IDLE_FRAME_MS: f32 = 100.0;
const FLAP_FRAME_MS: f32 = 1000.0 / 30.0;
const FLAP_FRAMES: i32 = 12;

// While waiting the bird bobs BOB_U units up and down, BOB_DEG_STEP degrees of
// a sine a step.
const BOB_U: f32 = 4.0;
const BOB_DEG_STEP: i32 = 8;

const MEDAL_BRONZE_AT: i32 = 10;
const MEDAL_SILVER_AT: i32 = 20;
const MEDAL_GOLD_AT: i32 = 30;

// The white flash of a hit, in steps. Then, counted from the bird coming to
// rest on the ground: Game Over, the board rising, the score counting up.
const FLASH_STEPS: i32 = 12;
const FLASH_OPA: i32 = 220;
const OVER_LABEL_AT: i32 = 24;
const OVER_LABEL_STEPS: i32 = 12;
const OVER_BOARD_AT: i32 = 54;
const OVER_BOARD_STEPS: i32 = 24;
const OVER_COUNT_AT: i32 = OVER_BOARD_AT + OVER_BOARD_STEPS;
const OVER_COUNT_STEPS: i32 = 45;
const OVER_DONE_AT: i32 = OVER_COUNT_AT + OVER_COUNT_STEPS;

// Half of a fade through black between two screens of the game.
const FADE_STEPS: i32 = 10;

// Screen positions, in panel pixels, for the 720-row panel. On a taller one
// the menus and the labels move down by half the extra rows (layout_shift).
const TITLE_LOGO_Y: i32 = 96;
const TITLE_PLAY_ABOVE_GROUND: i32 = 20;
const CORNER_MARGIN: i32 = 24;
const SCORE_Y: i32 = 40;
const READY_LABEL_Y: i32 = 100;
const HOW_TO_ABOVE_GROUND: i32 = 16;
const READY_BIRD_ABOVE_HOW_TO: i32 = 34;
const OVER_LABEL_Y: i32 = 60;
const OVER_BOARD_Y: i32 = 170;
const OVER_BUTTONS_GAP: i32 = 24;
const BUTTON_PRESS_SHIFT: i32 = SCALE;

// Artwork pixels between two digits: the running score's overlap by one, the
// board's stand one apart.
const DIGIT_GAP_BIG: i32 = -1;
const DIGIT_GAP_SMALL: i32 = 1;

// Where things sit on the score board, in its own pixels.
const BOARD_MEDAL_X: i32 = 12;
const BOARD_MEDAL_Y: i32 = 21;
const BOARD_DIGITS_RIGHT: i32 = 103;
const BOARD_SCORE_Y: i32 = 17;
const BOARD_BEST_Y: i32 = 38;
const BOARD_BEST_LABEL_X: i32 = 85; // the printed BEST: left edge, top row, height
const BOARD_BEST_LABEL_Y: i32 = 30;
const BOARD_BEST_LABEL_H: i32 = 6;
const BOARD_NEW_GAP: i32 = 3;

// ---------------------------------------------------------------------------
// the artwork
// ---------------------------------------------------------------------------

/// RGB565 pixels and a mask: every PNG in the set is either fully opaque or
/// fully transparent per pixel. `mask` is None for a drawing with no hole.
/// `wide`, for the drawings put on every frame, holds the rows already
/// widened SCALE times (keep_wide).
#[derive(Default)]
struct Sprite {
    w: i32,
    h: i32,
    rgb: Vec<u16>,
    mask: Option<Vec<bool>>,
    wide: Option<Vec<u16>>,
}

const BIRD_COLOURS: usize = 8;
const BIRD_NAMES: [&str; BIRD_COLOURS] = ["yellow", "red", "blue", "green", "peach", "purple", "cow", "rare"];
// How often each bird comes out, out of the sum: the cow is rare, the rare
// one rarer.
const BIRD_WEIGHTS: [u32; BIRD_COLOURS] = [10, 10, 10, 10, 10, 10, 3, 1];
const MEDAL_NAMES: [&str; 3] = ["bronze", "silver", "gold"];

fn pack565(px: &[u8]) -> u16 {
    ((px[0] as u16 & 0xF8) << 8) | ((px[1] as u16 & 0xFC) << 3) | (px[2] as u16 >> 3)
}

/// Each artwork pixel repeated SCALE times across.
fn widen_row(dst: &mut [u16], src: &[u16]) {
    for (d, &s) in dst.chunks_exact_mut(SCALE as usize).zip(src) {
        d.fill(s);
    }
}

impl Sprite {
    fn load(name: &str) -> Option<Sprite> {
        let path = format!("{SONIX_RESOURCE_DIR}/gui/flappybird/{name}.png");
        let size = match std::fs::metadata(&path) {
            Ok(m) => m.len(),
            Err(e) => {
                println!("flappybird: {path}: {e}");
                return None;
            }
        };
        let file = (size > 0 && size <= ART_MAX_BYTES).then(|| std::fs::read(&path).ok()).flatten();
        let Some(file) = file else {
            println!("flappybird: {path} cannot be read");
            return None;
        };
        let (mut w, mut h, mut comp) = (0, 0, 0);
        let p = unsafe { sonix_ffi::stb::stbi_load_from_memory(file.as_ptr(), file.len() as i32, &mut w, &mut h, &mut comp, 4) };
        if p.is_null() || w <= 0 || h <= 0 {
            println!("flappybird: {path} cannot be decoded");
            if !p.is_null() {
                unsafe { sonix_ffi::stb::stbi_image_free(p.cast()) };
            }
            return None;
        }
        let rgba = unsafe { std::slice::from_raw_parts(p, (w * h * 4) as usize) };
        let rgb = rgba.chunks_exact(4).map(pack565).collect();
        let mask: Vec<bool> = rgba.chunks_exact(4).map(|px| px[3] >= 128).collect();
        unsafe { sonix_ffi::stb::stbi_image_free(p.cast()) };
        let mask = (!mask.iter().all(|&m| m)).then_some(mask);
        Some(Sprite { w, h, rgb, mask, wide: None })
    }

    fn keep_wide(&mut self) {
        let mut wide = vec![0u16; (self.w * self.h * SCALE) as usize];
        widen(&mut wide, self, 0, self.h);
        self.wide = Some(wide);
    }

    fn row(&self, y: i32) -> &[u16] {
        &self.rgb[(y * self.w) as usize..((y + 1) * self.w) as usize]
    }
}

/// `rows` rows of `s` from `row0`, each pixel repeated SCALE times across.
fn widen(dst: &mut [u16], s: &Sprite, row0: i32, rows: i32) {
    let w = (s.w * SCALE) as usize;
    for y in 0..rows {
        widen_row(&mut dst[y as usize * w..(y as usize + 1) * w], s.row(row0 + y));
    }
}

/// For each of `out.len()` rows of `s` from `row0`: its colour when the whole
/// row is one colour, otherwise -1.
fn find_flat_rows(s: &Sprite, row0: i32, out: &mut [i32]) {
    for (y, o) in out.iter_mut().enumerate() {
        let src = s.row(row0 + y as i32);
        *o = if src.iter().all(|&p| p == src[0]) { src[0] as i32 } else { -1 };
    }
}

#[derive(Default)]
struct Art {
    bg: [Sprite; 2], // day, night
    ground: Sprite,
    pipe_upper: Sprite, // pipe-up.png: hangs from the top, mouth down
    pipe_lower: Sprite, // pipe-down.png: stands on the ground, mouth up
    bird: Vec<[Sprite; 3]>,
    digit_big: Vec<Sprite>,   // score-game-N: the score while playing
    digit_small: Vec<Sprite>, // score-N: the score board
    medal: Vec<Sprite>,
    logo: Sprite,
    get_ready: Sprite,
    how_to: Sprite,
    game_over: Sprite,
    board: Sprite,
    new: Sprite,
    play: Sprite,
    menu: Sprite,
    exit: Sprite,
    sound_on: Sprite,
    sound_off: Sprite,
}

impl Art {
    /// Every file, or None at the first one missing. The drawing code relies
    /// on the sizes of the background, the ground, the pipes and the bird, so
    /// those are checked too.
    fn load() -> Option<Art> {
        let l = Sprite::load;
        let mut a = Art {
            bg: [l("BG-day")?, l("BG-night")?],
            ground: l("ground")?,
            pipe_upper: l("pipe-up")?,
            pipe_lower: l("pipe-down")?,
            logo: l("logo")?,
            get_ready: l("get-ready")?,
            how_to: l("how-to")?,
            game_over: l("game-over")?,
            board: l("score-board")?,
            new: l("new-record-label")?,
            play: l("play-button")?,
            menu: l("menu")?,
            exit: l("exit-button")?,
            sound_on: l("sound-on")?,
            sound_off: l("sound-off")?,
            ..Default::default()
        };
        for name in BIRD_NAMES {
            let one = |i: i32| l(&format!("bird-{name}-{i:02}")).filter(|s| s.w == BIRD_W && s.h == BIRD_H);
            a.bird.push([one(1)?, one(2)?, one(3)?]);
        }
        for i in 0..10 {
            a.digit_big.push(l(&format!("score-game-{i}"))?);
            a.digit_small.push(l(&format!("score-{i}"))?);
        }
        for m in MEDAL_NAMES {
            a.medal.push(l(&format!("medal-{m}"))?);
        }
        a.checked()
    }

    fn checked(mut self) -> Option<Art> {
        let ok = self.bg.iter().all(|b| b.w == BG_W && b.h == BG_H)
            && self.ground.w == GROUND_W
            && self.ground.h == GROUND_H
            && [&self.pipe_upper, &self.pipe_lower].iter().all(|p| p.w == PIPE_W && p.h == PIPE_H);
        if !ok {
            println!("flappybird: the background, ground, pipe or bird drawings are not the expected size");
            return None;
        }
        for s in [&mut self.pipe_upper, &mut self.pipe_lower, &mut self.get_ready, &mut self.how_to] {
            s.keep_wide();
        }
        for d in &mut self.digit_big {
            d.keep_wide();
        }
        Some(self)
    }
}

// ---------------------------------------------------------------------------
// the frame
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Area {
    x1: i32,
    y1: i32,
    x2: i32,
    y2: i32,
}

/// `opa` 0..255, rounded to 256ths.
fn blend565(fg: u16, bg: u16, opa: u32) -> u16 {
    let a = opa + (opa >> 7);
    let inv = 256 - a;
    let (fg, bg) = (fg as u32, bg as u32);
    let r = (((fg >> 11) & 31) * a + ((bg >> 11) & 31) * inv) >> 8;
    let g = (((fg >> 5) & 63) * a + ((bg >> 5) & 63) * inv) >> 8;
    let b = ((fg & 31) * a + (bg & 31) * inv) >> 8;
    ((r << 11) | (g << 5) | b) as u16
}

struct Frame {
    px: Vec<u16>,
    w: i32,
    h: i32,
}

impl Frame {
    fn row(&mut self, y: i32) -> &mut [u16] {
        let w = self.w as usize;
        &mut self.px[y as usize * w..(y as usize + 1) * w]
    }

    /// Row `y` from a horizontally repeating row, `offset` pixels scrolled.
    fn wrap_row(&mut self, y: i32, src: &[u16], mut offset: usize) {
        let row = self.row(y);
        let mut x = 0;
        while x < row.len() {
            let n = (src.len() - offset).min(row.len() - x);
            row[x..x + n].copy_from_slice(&src[offset..offset + n]);
            x += n;
            offset = 0;
        }
    }

    fn fill_span(&mut self, y: i32, x1: i32, x2: i32, colour: u16) {
        self.row(y)[x1 as usize..=x2 as usize].fill(colour);
    }

    /// `s` at four times its size with its top left at (x, y), down to row
    /// `y_end` (exclusive). Opaque runs go in as straight copies.
    fn blit4_clipped(&mut self, s: &Sprite, x: i32, y: i32, y_end: i32, opa: u32) {
        if opa == 0 {
            return;
        }
        let y_end = y_end.min(self.h);
        let mut tmp = [0u16; 1024];
        for j in 0..s.h {
            let top = y + j * SCALE;
            if top >= y_end {
                break;
            }
            if top + SCALE <= 0 {
                continue;
            }
            let src = s.row(j);
            let m = s.mask.as_ref().map(|m| &m[(j * s.w) as usize..((j + 1) * s.w) as usize]);
            let opaque = |i: i32| m.is_none_or(|m| m[i as usize]);
            let mut i = 0;
            while i < s.w {
                if !opaque(i) {
                    i += 1;
                    continue;
                }
                let mut run = i;
                while run < s.w && opaque(run) {
                    run += 1;
                }
                // Pixels i..run-1 are opaque: widened (or taken widened), then
                // written into each of the SCALE rows, clipped left and right.
                let x0 = x + i * SCALE;
                let x1 = (x + run * SCALE).min(self.w);
                let cut = if x0 < 0 { -x0 } else { 0 };
                if x0 + cut < x1 {
                    let wide: &[u16] = match &s.wide {
                        Some(w) => &w[((j * s.w + i) * SCALE) as usize..],
                        None => {
                            widen_row(&mut tmp, &src[i as usize..run as usize]);
                            &tmp
                        }
                    };
                    let from = &wide[cut as usize..(x1 - x0) as usize];
                    for r in 0..SCALE {
                        let py = top + r;
                        if py < 0 || py >= y_end {
                            continue;
                        }
                        let seg = &mut self.row(py)[(x0 + cut) as usize..x1 as usize];
                        if opa >= 255 {
                            seg.copy_from_slice(from);
                        } else {
                            for (d, &f) in seg.iter_mut().zip(from) {
                                *d = blend565(f, *d, opa);
                            }
                        }
                    }
                }
                i = run;
            }
        }
    }

    fn blit4(&mut self, s: &Sprite, x: i32, y: i32, opa: u32) {
        let h = self.h;
        self.blit4_clipped(s, x, y, h, opa);
    }

    /// `s` at four times its size, centred on (cx, cy) and turned by `deg`,
    /// positive anticlockwise. Nearest neighbour, so the pixels stay square.
    fn blit4_turned(&mut self, s: &Sprite, cx: f32, cy: f32, deg: f32) {
        if deg.abs() < 0.5 {
            let x = (cx - (s.w * SCALE) as f32 / 2.0).round() as i32;
            let y = (cy - (s.h * SCALE) as f32 / 2.0).round() as i32;
            self.blit4(s, x, y, 255);
            return;
        }
        let rad = deg.to_radians();
        let (cs, sn) = (rad.cos() / SCALE as f32, rad.sin() / SCALE as f32);
        let reach = (((s.w * s.w + s.h * s.h) as f32).sqrt() * SCALE as f32 / 2.0).ceil() as i32 + 1;
        let (x0, y0) = (cx.floor() as i32 - reach, cy.floor() as i32 - reach);
        for py in y0..=y0 + 2 * reach {
            if py < 0 || py >= self.h {
                continue;
            }
            let w = self.w;
            let row = self.row(py);
            // The source position of the first pixel of the row, then one step
            // along the turned x axis per pixel.
            let dx = x0 as f32 + 0.5 - cx;
            let dy = py as f32 + 0.5 - cy;
            let mut u = cs * dx - sn * dy + s.w as f32 / 2.0;
            let mut v = sn * dx + cs * dy + s.h as f32 / 2.0;
            for px in x0..=x0 + 2 * reach {
                if px >= 0 && px < w && u >= 0.0 && v >= 0.0 {
                    let (iu, iv) = (u as i32, v as i32);
                    if iu < s.w && iv < s.h {
                        let k = (iv * s.w + iu) as usize;
                        if s.mask.as_ref().is_none_or(|m| m[k]) {
                            row[px as usize] = s.rgb[k];
                        }
                    }
                }
                u += cs;
                v += sn;
            }
        }
    }

    /// The whole frame tinted with `colour` at `opa`.
    fn wash(&mut self, colour: u16, opa: u32) {
        if opa == 0 {
            return;
        }
        if opa >= 255 {
            self.px.fill(colour);
            return;
        }
        for p in &mut self.px {
            *p = blend565(colour, *p, opa);
        }
    }

    fn draw_number(&mut self, digits: &[Sprite], gap: i32, value: i32, mut x: i32, y: i32) {
        for b in value.to_string().bytes() {
            let d = &digits[(b - b'0') as usize];
            self.blit4(d, x, y, 255);
            x += (d.w + gap) * SCALE;
        }
    }
}

fn number_width(digits: &[Sprite], gap: i32, value: i32) -> i32 {
    let t = value.to_string();
    let w: i32 = t.bytes().map(|b| digits[(b - b'0') as usize].w).sum();
    (w + (t.len() as i32 - 1) * gap) * SCALE
}

fn ease_out(p: f32) -> f32 {
    if p <= 0.0 {
        return 0.0;
    }
    if p >= 1.0 {
        return 1.0;
    }
    let q = 1.0 - p;
    1.0 - q * q * q
}

/// Edges touching count.
#[allow(clippy::too_many_arguments)]
fn boxes_touch(x: i32, y: i32, w: i32, h: i32, px: i32, py: i32, pw: i32, ph: i32) -> bool {
    x + w >= px && x <= px + pw && y + h >= py && y <= py + ph
}

// ---------------------------------------------------------------------------
// state
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum State {
    Title,  // logo, play and exit
    Ready,  // Get Ready: the first tap starts the game
    Play,
    Paused, // the panel went dark mid-game: frozen until the next tap
    Dying,  // hit a pipe, falling to the ground
    Over,
}

#[derive(Clone, Copy, Default)]
struct Pipe {
    x: i32,       // left edge, units
    gap_top: i32, // units
    scored: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Wings {
    Idle,
    Flap,
    Rest,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Btn {
    Nothing,
    Play,
    Menu,
    Exit,
    Sound,
}

#[derive(Clone, Copy, Default)]
struct Layout {
    panel_w: i32,
    panel_h: i32,
    ground_top: i32,   // artwork pixels
    bg_row0: i32,      // the background's row at the top of the panel
    layout_shift: i32, // panel pixels
}

/// How the frames went, for one line in the log when the game is left.
struct Stats {
    ticks: u32,
    frames: u32,
    late: u32,
    slow: u32,
    since: Instant,
    longest_gap: i64,
    longest_work: i64,
    work: i64,
}

impl Stats {
    fn new(now: Instant) -> Stats {
        Stats { ticks: 0, frames: 0, late: 0, slow: 0, since: now, longest_gap: 0, longest_work: 0, work: 0 }
    }
}

struct Game {
    lay: Layout,
    art: Art,
    fr: Frame,
    bg_wide: Vec<u16>,     // ground_top rows of BG_W * SCALE, from bg_row0
    ground_wide: Vec<u16>, // GROUND_H rows of GROUND_W * SCALE
    // Per row of bg_wide and ground_wide: its colour when the row is one
    // colour, otherwise -1. Below ground_varied_rows every row of the ground
    // is one colour.
    bg_flat: Vec<i32>,
    ground_flat: Vec<i32>,
    ground_varied_rows: i32,
    // Panel rows above `band_top` are background of one colour per row: while
    // the bird is in the air only the moving things in it change. Below it,
    // down to the ground's last changing row, every row changes as it scrolls.
    band_top: i32,
    // The frame and both pages of the panel hold the last frame whole, so the
    // next one can be drawn in part (see render).
    frame_whole: bool,
    drawn_state: Option<State>,
    // Where the moving things were drawn above band_top in the last frame, and
    // the areas the last render changed, for the invalidation.
    moved: Vec<Area>,
    changed: Vec<Area>,
    dirty: bool,
    last: Instant,
    stats: Stats,

    state: State,
    pipes: [Pipe; PIPE_COUNT],
    bird_c: i32, // top of the hit box, units
    bird_v: f32,
    bird_g: f32,
    rot_q: f32,
    rot_r: f32,
    bob_deg: i32,
    wings: Wings,
    wing_ms: f32,
    wing_i: i32,
    bird_colour: usize,
    // The look was chosen for the title screen and the game that follows keeps it.
    look_kept: bool,
    world_px: i32, // how far ground and pipes have moved, panel pixels
    bg_px: i32,
    score: i32,
    best: i32,
    best_before: i32,
    new_best: bool,
    best_unsaved: bool,
    over_t: i32,
    flash_t: i32,
    fade_t: i32,
    fade_action: Option<fn(&mut Game)>,
    pressed_button: Btn,
    // The game's own sounds, [flappybird] sound. Off leaves the music playing.
    sound_on: bool,
    rng: u32,
    dsc: Box<Image>,
}

impl Game {
    fn new(lay: Layout, art: Art, sound_on: bool, best: i32, seed: u32) -> Game {
        let now = Instant::now();
        let n = (lay.panel_w * lay.panel_h) as usize;
        let fr = Frame { px: vec![0; n], w: lay.panel_w, h: lay.panel_h };
        let header = Image::header(LV_COLOR_FORMAT_RGB565, lay.panel_w as u32, lay.panel_h as u32, lay.panel_w as u32 * 2);
        let dsc = Box::new(Image::new(header, fr.px.as_ptr().cast(), (n * 2) as u32));
        let mut g = Game {
            lay,
            fr,
            bg_wide: vec![0; (lay.ground_top * BG_W * SCALE) as usize],
            ground_wide: vec![0; (GROUND_H * GROUND_W * SCALE) as usize],
            bg_flat: vec![-1; BG_H as usize],
            ground_flat: vec![-1; GROUND_H as usize],
            ground_varied_rows: 0,
            band_top: 0,
            frame_whole: false,
            drawn_state: None,
            moved: Vec::new(),
            changed: Vec::new(),
            dirty: true,
            last: now,
            stats: Stats::new(now),
            state: State::Title,
            pipes: [Pipe::default(); PIPE_COUNT],
            bird_c: 0,
            bird_v: 0.0,
            bird_g: 0.0,
            rot_q: 0.0,
            rot_r: 0.0,
            bob_deg: 0,
            wings: Wings::Idle,
            wing_ms: 0.0,
            wing_i: 0,
            bird_colour: 0,
            look_kept: false,
            world_px: 0,
            bg_px: 0,
            score: 0,
            best,
            best_before: 0,
            new_best: false,
            best_unsaved: false,
            over_t: 0,
            flash_t: -1,
            fade_t: -1,
            fade_action: None,
            pressed_button: Btn::Nothing,
            sound_on,
            rng: seed | 1,
            dsc,
            art,
        };
        widen(&mut g.ground_wide, &g.art.ground, 0, GROUND_H);
        find_flat_rows(&g.art.ground, 0, &mut g.ground_flat);
        g.ground_varied_rows = g.ground_flat.iter().rposition(|&f| f < 0).map_or(0, |y| y as i32 + 1);
        g.go_title();
        // Opens out of black.
        g.fade_t = FADE_STEPS;
        g.render(true);
        g
    }

    fn rand(&mut self) -> u32 {
        // xorshift32: plenty for pipe heights and bird colours.
        let mut x = self.rng;
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        self.rng = x;
        x
    }

    fn play(&self, sfx: Sfx) {
        if self.sound_on {
            flappysound::play(sfx);
        }
    }

    // -- layout ---------------------------------------------------------------

    fn ground_top_px(&self) -> i32 {
        self.lay.ground_top * SCALE
    }

    fn how_to_y(&self) -> i32 {
        self.ground_top_px() - self.art.how_to.h * SCALE - HOW_TO_ABOVE_GROUND
    }

    fn ready_bird_y_px(&self) -> i32 {
        self.how_to_y() - READY_BIRD_ABOVE_HOW_TO
    }

    fn buttons_shown(&self) -> bool {
        self.state == State::Title || (self.state == State::Over && self.over_t >= OVER_COUNT_AT)
    }

    /// The rectangle of `b` on the panel, before any press shift. None when
    /// the button is not on screen now.
    fn button_rect(&self, b: Btn) -> Option<Area> {
        if !self.buttons_shown() {
            return None;
        }
        let (pw, ph) = (self.lay.panel_w, self.lay.panel_h);
        let a = &self.art;
        let (s, x, y) = if b == Btn::Sound {
            // Bottom right, on the title screen and after a game.
            let s = &a.sound_on;
            (s, pw - s.w * SCALE - CORNER_MARGIN, ph - s.h * SCALE - CORNER_MARGIN)
        } else if self.state == State::Title {
            match b {
                Btn::Play => (&a.play, (pw - a.play.w * SCALE) / 2, self.ground_top_px() - a.play.h * SCALE - TITLE_PLAY_ABOVE_GROUND),
                Btn::Exit => (&a.exit, pw - a.exit.w * SCALE - CORNER_MARGIN, CORNER_MARGIN),
                _ => return None,
            }
        } else {
            // Play under the board, Menu under Play.
            let play_y = OVER_BOARD_Y + self.lay.layout_shift + a.board.h * SCALE + OVER_BUTTONS_GAP;
            let (s, y) = match b {
                Btn::Play => (&a.play, play_y),
                Btn::Menu => (&a.menu, play_y + a.play.h * SCALE + OVER_BUTTONS_GAP),
                _ => return None,
            };
            (s, (pw - s.w * SCALE) / 2, y)
        };
        Some(Area { x1: x, y1: y, x2: x + s.w * SCALE - 1, y2: y + s.h * SCALE - 1 })
    }

    fn draw_button(&mut self, b: Btn) {
        let Some(r) = self.button_rect(b) else { return };
        let shift = if self.pressed_button == b { BUTTON_PRESS_SHIFT } else { 0 };
        let a = &self.art;
        let s = match b {
            Btn::Play => &a.play,
            Btn::Menu => &a.menu,
            Btn::Exit => &a.exit,
            Btn::Sound if self.sound_on => &a.sound_on,
            Btn::Sound => &a.sound_off,
            Btn::Nothing => return,
        };
        self.fr.blit4(s, r.x1, r.y1 + shift, 255);
    }

    fn button_at(&self, x: i32, y: i32) -> Btn {
        for b in [Btn::Play, Btn::Menu, Btn::Exit, Btn::Sound] {
            if let Some(a) = self.button_rect(b) {
                if x >= a.x1 && x <= a.x2 && y >= a.y1 && y <= a.y2 {
                    return b;
                }
            }
        }
        Btn::Nothing
    }

    // -- the game -------------------------------------------------------------

    fn ground_u(&self) -> i32 {
        self.lay.ground_top * 2
    }

    fn bob(&self) -> f32 {
        (self.bob_deg as f32).to_radians().sin() * BOB_U
    }

    fn wing_frame(&self) -> usize {
        const SEQUENCE: [usize; 4] = [0, 1, 2, 1];
        if self.wings == Wings::Rest {
            1
        } else {
            SEQUENCE[(self.wing_i % 4) as usize]
        }
    }

    fn wings_set(&mut self, w: Wings) {
        self.wings = w;
        self.wing_ms = 0.0;
        self.wing_i = 0;
    }

    fn wings_tick(&mut self) {
        if self.wings == Wings::Rest {
            return;
        }
        self.wing_ms += ANIM_MS_PER_STEP;
        if self.wing_ms >= if self.wings == Wings::Flap { FLAP_FRAME_MS } else { IDLE_FRAME_MS } {
            self.wing_ms = 0.0;
            self.wing_i += 1;
            if self.wings == Wings::Flap && self.wing_i >= FLAP_FRAMES {
                self.wings = Wings::Rest;
            }
        }
    }

    /// The top of an opening, at least PIPE_MIN_CHANGE_U away from `previous`
    /// (None for none) when the range allows it.
    fn random_gap_top(&mut self, previous: Option<i32>) -> i32 {
        let lo = PIPE_MARGIN_U;
        let hi = self.ground_u() - PIPE_MARGIN_U - PIPE_GAP_U;
        if hi <= lo {
            return lo;
        }
        let mut top = lo;
        for _ in 0..8 {
            top = lo + (self.rand() % (hi - lo + 1) as u32) as i32;
            if previous.is_none_or(|p| (top - p).abs() >= PIPE_MIN_CHANGE_U) {
                break;
            }
        }
        top
    }

    fn pipes_reset(&mut self) {
        for i in 0..PIPE_COUNT {
            let previous = (i > 0).then(|| self.pipes[i - 1].gap_top);
            let gap_top = self.random_gap_top(previous);
            self.pipes[i] = Pipe { x: self.lay.panel_w / UNIT_PX + FIRST_PIPE_AHEAD_U + i as i32 * PIPE_SPACING_U, gap_top, scored: false };
        }
    }

    /// A point as the left edge of a pipe reaches the left edge of the hit box.
    fn pipes_advance(&mut self) {
        for p in &mut self.pipes {
            p.x -= WORLD_SPEED;
        }
        for i in 0..PIPE_COUNT {
            if self.pipes[i].x + PIPE_W_U < 0 {
                let last = (0..PIPE_COUNT).max_by_key(|&k| (self.pipes[k].x, std::cmp::Reverse(k))).unwrap_or(0);
                let (lx, lg) = (self.pipes[last].x, self.pipes[last].gap_top);
                let gap_top = self.random_gap_top(Some(lg));
                self.pipes[i] = Pipe { x: lx + PIPE_SPACING_U, gap_top, scored: false };
            }
            let p = &mut self.pipes[i];
            if !p.scored && p.x <= BIRD_LEFT_U {
                p.scored = true;
                self.score += 1;
                self.play(Sfx::Point);
            }
        }
    }

    fn randomise_look(&mut self) {
        let total: u32 = BIRD_WEIGHTS.iter().sum();
        let mut pick = self.rand() % total;
        self.bird_colour = 0;
        while pick >= BIRD_WEIGHTS[self.bird_colour] {
            pick -= BIRD_WEIGHTS[self.bird_colour];
            self.bird_colour += 1;
        }
        let bg = &self.art.bg[(self.rand() % 2) as usize];
        let rows = self.lay.ground_top;
        widen(&mut self.bg_wide, bg, self.lay.bg_row0, rows);
        find_flat_rows(bg, self.lay.bg_row0, &mut self.bg_flat[..rows as usize]);
        self.band_top = self.bg_flat[..rows as usize].iter().take_while(|&&f| f >= 0).count() as i32 * SCALE;
    }

    fn bird_reset(&mut self) {
        self.bird_v = 0.0;
        self.bird_g = 0.0;
        self.rot_q = 0.0;
        self.rot_r = 0.0;
        self.bob_deg = 0;
        self.wings_set(Wings::Idle);
    }

    fn go_title(&mut self) {
        self.randomise_look();
        self.look_kept = true;
        self.state = State::Title;
        self.bird_reset();
        self.flash_t = -1;
    }

    fn go_ready(&mut self) {
        if !self.look_kept {
            self.randomise_look();
        }
        self.look_kept = false;
        self.state = State::Ready;
        self.score = 0;
        self.new_best = false;
        self.bird_reset();
        self.bird_c = self.ready_bird_y_px() / UNIT_PX - BIRD_BOX_U / 2;
        self.flash_t = -1;
        self.over_t = 0;
        self.pipes_reset();
    }

    fn fade_to(&mut self, action: fn(&mut Game)) {
        self.fade_t = 0;
        self.fade_action = Some(action);
    }

    fn flap(&mut self) {
        if self.bird_c >= 0 {
            self.bird_v = FLAP_VELOCITY;
            self.bird_g = GRAVITY;
            self.rot_r = ROT_FLAP_RATE;
            self.wings_set(Wings::Flap);
            self.play(Sfx::Wing);
        }
    }

    /// The bob is where the bird is when the game starts.
    fn start_play(&mut self) {
        self.state = State::Play;
        self.bird_c = self.ready_bird_y_px() / UNIT_PX - BIRD_BOX_U / 2 + self.bob().round() as i32;
        self.flap();
    }

    fn bird_floor(&self) -> i32 {
        self.ground_u() - BIRD_BOX_U
    }

    fn bird_on_ground(&self) -> bool {
        self.bird_c >= self.bird_floor()
    }

    fn hit(&mut self) {
        self.flash_t = 0;
        self.over_t = 0;
        self.best_before = self.best;
        if self.score > self.best {
            self.best = self.score;
            self.new_best = true;
            // Saved once the board has settled: a card write is too slow for
            // the middle of the fall.
            config::main().set_int("flappybird", "best", self.best as i64);
            self.best_unsaved = true;
        }
        self.state = if self.bird_on_ground() { State::Over } else { State::Dying };
        self.play(Sfx::Hit);
        if self.state == State::Dying {
            self.play(Sfx::Die);
        }
    }

    fn bird_fall(&mut self) {
        self.bird_v = (self.bird_v + self.bird_g).min(MAX_FALL);
        self.bird_c = (self.bird_c as f32 + self.bird_v) as i32;
        if self.bird_c > self.bird_floor() {
            self.bird_c = self.bird_floor();
            self.bird_v = 0.0;
            self.bird_g = 0.0;
        }
        self.rot_q += self.rot_r;
        self.rot_r += ROT_ACCEL;
        self.rot_q = self.rot_q.clamp(ROT_MIN, ROT_MAX);
    }

    fn bird_hits_pipe(&self) -> bool {
        self.pipes.iter().any(|p| {
            boxes_touch(BIRD_LEFT_U, self.bird_c, BIRD_BOX_U, BIRD_BOX_U, p.x, p.gap_top - PIPE_H_U, PIPE_W_U, PIPE_H_U)
                || boxes_touch(BIRD_LEFT_U, self.bird_c, BIRD_BOX_U, BIRD_BOX_U, p.x, p.gap_top + PIPE_GAP_U, PIPE_W_U, PIPE_H_U)
        })
    }

    fn step(&mut self) {
        let st = self.state;
        if matches!(st, State::Title | State::Ready | State::Play) {
            self.world_px = (self.world_px + WORLD_SPEED * UNIT_PX) % (GROUND_W * SCALE);
            self.bg_px = (self.bg_px + BG_PX_PER_STEP) % (BG_W * SCALE);
        }
        if matches!(st, State::Title | State::Ready) {
            self.bob_deg = (self.bob_deg + BOB_DEG_STEP) % 360;
        }
        if st != State::Paused && st != State::Over {
            self.wings_tick();
        }

        match st {
            State::Play => {
                self.pipes_advance();
                self.bird_fall();
                if self.bird_on_ground() || self.bird_hits_pipe() || self.bird_c < LOST_ABOVE_U {
                    self.hit();
                }
            }
            State::Dying => {
                self.bird_fall();
                if self.bird_on_ground() {
                    self.state = State::Over;
                }
            }
            _ => {}
        }

        if self.state == State::Over {
            self.over_t += 1;
            if self.over_t == OVER_BOARD_AT {
                self.play(Sfx::Swoosh);
            }
        }
        if self.flash_t >= 0 {
            self.flash_t += 1;
            if self.flash_t > FLASH_STEPS {
                self.flash_t = -1;
            }
        }
        if self.fade_t >= 0 {
            self.fade_t += 1;
            if self.fade_t == FADE_STEPS {
                if let Some(action) = self.fade_action.take() {
                    action(self);
                }
            }
            if self.fade_t >= 2 * FADE_STEPS {
                self.fade_t = -1;
            }
        }

        if self.state == State::Over && self.over_t == OVER_DONE_AT && self.best_unsaved {
            self.best_unsaved = false;
            config::main().save();
        }

        let still = (self.state == State::Over && self.over_t > OVER_DONE_AT) || self.state == State::Paused;
        if !still || self.flash_t >= 0 || self.fade_t >= 0 {
            self.dirty = true;
        }
    }

    // -- the picture ----------------------------------------------------------

    /// The background from panel row `from` down to the ground.
    fn draw_background(&mut self, from: i32) {
        let w = (BG_W * SCALE) as usize;
        for y in from..self.ground_top_px() {
            let sy = (y / SCALE) as usize;
            let flat = self.bg_flat[sy];
            if flat >= 0 {
                self.fr.row(y).fill(flat as u16);
            } else {
                self.fr.wrap_row(y, &self.bg_wide[sy * w..(sy + 1) * w], self.bg_px as usize % w);
            }
        }
    }

    /// The ground down to the last row that changes as it scrolls, or all of it.
    fn draw_ground(&mut self, whole: bool) {
        let w = (GROUND_W * SCALE) as usize;
        let top = self.ground_top_px();
        let end = if whole { self.lay.panel_h } else { top + self.ground_varied_rows * SCALE };
        for y in top..end {
            let sy = (((y - top) / SCALE).min(GROUND_H - 1)) as usize;
            let flat = self.ground_flat[sy];
            if flat >= 0 {
                self.fr.row(y).fill(flat as u16);
            } else {
                self.fr.wrap_row(y, &self.ground_wide[sy * w..(sy + 1) * w], self.world_px as usize % w);
            }
        }
    }

    fn draw_board(&mut self) {
        let p = (self.over_t - OVER_BOARD_AT) as f32 / OVER_BOARD_STEPS as f32;
        if p <= 0.0 {
            return;
        }
        let (pw, ph) = (self.lay.panel_w, self.lay.panel_h);
        let a = &self.art;
        let target = OVER_BOARD_Y + self.lay.layout_shift;
        let bx = (pw - a.board.w * SCALE) / 2;
        let by = ph + ((target - ph) as f32 * ease_out(p)).round() as i32;
        self.fr.blit4(&a.board, bx, by, 255);

        let c = self.over_t - OVER_COUNT_AT;
        let shown = if c < OVER_COUNT_STEPS { if c <= 0 { 0 } else { self.score * c / OVER_COUNT_STEPS } } else { self.score };
        let best_shown = if self.new_best { shown.max(self.best_before) } else { self.best };
        let right = bx + BOARD_DIGITS_RIGHT * SCALE;
        let ds = &a.digit_small;
        self.fr.draw_number(ds, DIGIT_GAP_SMALL, shown, right - number_width(ds, DIGIT_GAP_SMALL, shown), by + BOARD_SCORE_Y * SCALE);
        self.fr.draw_number(ds, DIGIT_GAP_SMALL, best_shown, right - number_width(ds, DIGIT_GAP_SMALL, best_shown), by + BOARD_BEST_Y * SCALE);

        if self.over_t >= OVER_DONE_AT {
            let medal = match self.score {
                s if s >= MEDAL_GOLD_AT => Some(2),
                s if s >= MEDAL_SILVER_AT => Some(1),
                s if s >= MEDAL_BRONZE_AT => Some(0),
                _ => None,
            };
            if let Some(m) = medal {
                self.fr.blit4(&a.medal[m], bx + BOARD_MEDAL_X * SCALE, by + BOARD_MEDAL_Y * SCALE, 255);
            }
            if self.new_best {
                // Left of the printed BEST, on its bottom row.
                self.fr.blit4(
                    &a.new,
                    bx + (BOARD_BEST_LABEL_X - BOARD_NEW_GAP - a.new.w) * SCALE,
                    by + (BOARD_BEST_LABEL_Y + BOARD_BEST_LABEL_H - a.new.h) * SCALE,
                    255,
                );
            }
        }
    }

    fn draw_score(&mut self) {
        let db = &self.art.digit_big;
        let w = number_width(db, DIGIT_GAP_BIG, self.score);
        self.fr.draw_number(db, DIGIT_GAP_BIG, self.score, (self.lay.panel_w - w) / 2, SCORE_Y);
    }

    fn bird_cx(&self) -> f32 {
        ((BIRD_LEFT_U + BIRD_BOX_U / 2) * UNIT_PX) as f32
    }

    fn bird_cy(&self) -> f32 {
        if self.state == State::Ready {
            self.ready_bird_y_px() as f32 + self.bob() * UNIT_PX as f32
        } else {
            ((self.bird_c + BIRD_BOX_U / 2) * UNIT_PX) as f32
        }
    }

    fn score_shown(&self) -> bool {
        matches!(self.state, State::Play | State::Dying) && self.over_t < OVER_LABEL_AT
    }

    fn pipes_shown(&self) -> bool {
        matches!(self.state, State::Play | State::Paused | State::Dying | State::Over)
    }

    /// Adds the area, cut to the panel above band_top, when anything is left.
    fn add_area(&self, list: &mut Vec<Area>, x1: i32, y1: i32, x2: i32, y2: i32) {
        let a = Area { x1: x1.max(0), y1: y1.max(0), x2: x2.min(self.lay.panel_w - 1), y2: y2.min(self.band_top - 1) };
        if a.x1 <= a.x2 && a.y1 <= a.y2 {
            list.push(a);
        }
    }

    /// The bird, the pipes and the running score, as far as they reach above
    /// band_top.
    fn moving_areas(&self) -> Vec<Area> {
        let mut out = Vec::with_capacity(8);
        let reach = (((BIRD_W * BIRD_W + BIRD_H * BIRD_H) as f32).sqrt() * SCALE as f32 / 2.0).ceil() as i32 + 2;
        let (cx, cy) = (self.bird_cx() as i32, self.bird_cy() as i32);
        self.add_area(&mut out, cx - reach, cy - reach, cx + reach, cy + reach);
        if self.score_shown() {
            let w = number_width(&self.art.digit_big, DIGIT_GAP_BIG, self.score);
            let x = (self.lay.panel_w - w) / 2;
            self.add_area(&mut out, x, SCORE_Y, x + w - 1, SCORE_Y + self.art.digit_big[0].h * SCALE - 1);
        }
        if self.pipes_shown() {
            for p in &self.pipes {
                let x = p.x * UNIT_PX;
                self.add_area(&mut out, x, 0, x + PIPE_W * SCALE - 1, self.band_top - 1);
            }
        }
        out
    }

    /// A whole frame, or with `whole` false one where the background above
    /// band_top is painted back only where the moving things were and are, and
    /// the one-colour bottom of the ground is left as it is. Everything else
    /// is drawn as always: what does not move comes out the same.
    fn render(&mut self, whole: bool) {
        let now = self.moving_areas();
        let (pw, ph) = (self.lay.panel_w, self.lay.panel_h);

        self.changed.clear();
        if whole {
            self.changed.push(Area { x1: 0, y1: 0, x2: pw - 1, y2: ph - 1 });
            self.draw_background(0);
        } else {
            for a in self.moved.iter().chain(&now) {
                for y in a.y1..=a.y2 {
                    self.fr.fill_span(y, a.x1, a.x2, self.bg_flat[(y / SCALE) as usize] as u16);
                }
                self.changed.push(*a);
            }
            let bottom = (self.lay.ground_top + self.ground_varied_rows) * SCALE - 1;
            self.changed.push(Area { x1: 0, y1: self.band_top, x2: pw - 1, y2: bottom });
            self.draw_background(self.band_top);
        }
        self.moved = now;

        if self.pipes_shown() {
            let ground = self.ground_top_px();
            let a = &self.art;
            for p in &self.pipes {
                self.fr.blit4_clipped(&a.pipe_upper, p.x * UNIT_PX, (p.gap_top - PIPE_H_U) * UNIT_PX, ground, 255);
                self.fr.blit4_clipped(&a.pipe_lower, p.x * UNIT_PX, (p.gap_top + PIPE_GAP_U) * UNIT_PX, ground, 255);
            }
        }
        self.draw_ground(whole);

        let wf = self.wing_frame();
        // Whole degrees, as the original draws it; anticlockwise here.
        let bird_turn = -(self.rot_q as i32) as f32;
        let (bcx, bcy) = (self.bird_cx(), self.bird_cy());
        let title_bird_y = self.ground_top_px() as f32 / 2.0 + self.bob() * UNIT_PX as f32;
        let how_to_y = self.how_to_y();
        let shift = self.lay.layout_shift;
        let a = &self.art;
        let bird = &a.bird[self.bird_colour][wf];

        match self.state {
            State::Title => {
                self.fr.blit4(&a.logo, (pw - a.logo.w * SCALE) / 2, TITLE_LOGO_Y + shift, 255);
                self.fr.blit4_turned(bird, pw as f32 / 2.0, title_bird_y, 0.0);
                self.draw_button(Btn::Play);
                self.draw_button(Btn::Exit);
                self.draw_button(Btn::Sound);
            }
            State::Ready => {
                self.fr.blit4(&a.get_ready, (pw - a.get_ready.w * SCALE) / 2, READY_LABEL_Y + shift, 255);
                self.fr.blit4(&a.how_to, (pw - a.how_to.w * SCALE) / 2, how_to_y, 255);
                self.fr.blit4_turned(bird, bcx, bcy, 0.0);
            }
            State::Play | State::Paused | State::Dying | State::Over => {
                self.fr.blit4_turned(bird, bcx, bcy, bird_turn);
                if self.state == State::Paused {
                    self.fr.blit4(&a.get_ready, (pw - a.get_ready.w * SCALE) / 2, READY_LABEL_Y + shift, 255);
                } else if self.over_t < OVER_LABEL_AT {
                    self.draw_score();
                }
                let a = &self.art;
                if self.over_t >= OVER_LABEL_AT {
                    let p = ((self.over_t - OVER_LABEL_AT) as f32 / OVER_LABEL_STEPS as f32).min(1.0);
                    let y = OVER_LABEL_Y + shift - ((1.0 - ease_out(p)) * 6.0 * SCALE as f32).round() as i32;
                    self.fr.blit4(&a.game_over, (pw - a.game_over.w * SCALE) / 2, y, (255.0 * p).round() as u32);
                }
                if self.state == State::Over {
                    self.draw_board();
                    self.draw_button(Btn::Play);
                    self.draw_button(Btn::Menu);
                    self.draw_button(Btn::Sound);
                }
            }
        }

        if self.flash_t >= 0 {
            self.fr.wash(0xFFFF, (FLASH_OPA * (FLASH_STEPS - self.flash_t) / FLASH_STEPS) as u32);
        }
        if self.fade_t >= 0 {
            let t = if self.fade_t <= FADE_STEPS { self.fade_t } else { 2 * FADE_STEPS - self.fade_t };
            self.fr.wash(0x0000, (255 * t / FADE_STEPS) as u32);
        }
    }

    // -- the page -------------------------------------------------------------

    /// Runs the steps the time since the last tick is worth; the areas to
    /// invalidate when a frame was drawn.
    fn tick(&mut self, now: Instant) -> Option<Vec<Area>> {
        let elapsed = now.duration_since(self.last).as_micros() as i64;
        self.last = now;

        // One step a tick, so the world moves by the same amount between every
        // two frames on the panel. A tick late by a frame or two, as when the
        // music's decoder has had the processor, still moves one step: the
        // game slows for that moment rather than jumping. Only a longer gap is
        // made up.
        let mut steps = 1;
        if elapsed > STALL_US {
            steps = 0;
            if self.state == State::Play {
                self.state = State::Paused;
                self.dirty = true;
            }
        } else if elapsed * 2 > STEP_US * 3 {
            self.stats.late += 1;
            if elapsed >= CATCH_UP_US {
                steps = ((elapsed + STEP_US / 2) / STEP_US).min(MAX_STEPS_PER_TICK);
            }
        }
        for _ in 0..steps {
            self.step();
        }
        self.stats.ticks += 1;
        if elapsed <= STALL_US {
            self.stats.longest_gap = self.stats.longest_gap.max(elapsed);
        }

        if !self.dirty {
            return None;
        }
        self.dirty = false;
        // While the bird is in the air, after one whole frame, the frames are
        // drawn in part. A change of state takes things off the screen (Get
        // Ready, the how-to) or puts them on: that frame is drawn whole.
        let in_air = matches!(self.state, State::Ready | State::Play | State::Dying) && self.flash_t < 0 && self.fade_t < 0;
        if self.drawn_state != Some(self.state) {
            self.frame_whole = false;
            self.drawn_state = Some(self.state);
        }
        self.render(!(in_air && self.frame_whole));
        self.frame_whole = in_air;
        Some(self.changed.clone())
    }

    fn note_work(&mut self, work: i64) {
        let s = &mut self.stats;
        s.longest_work = s.longest_work.max(work);
        if work > STEP_US {
            s.slow += 1;
        }
        s.work += work;
        s.frames += 1;
    }

    fn press(&mut self, x: i32, y: i32) {
        if self.fade_t >= 0 {
            return;
        }
        match self.state {
            State::Title | State::Over => self.pressed_button = self.button_at(x, y),
            State::Ready => self.start_play(),
            State::Paused => {
                self.state = State::Play;
                self.flap();
            }
            State::Play => self.flap(),
            State::Dying => {}
        }
        self.dirty = true;
    }

    /// True when the exit button was let go on: the page is to be left.
    fn release(&mut self, released: bool, x: i32, y: i32) -> bool {
        let pressed = std::mem::replace(&mut self.pressed_button, Btn::Nothing);
        if pressed == Btn::Nothing {
            return false;
        }
        self.dirty = true;
        if !released || self.fade_t >= 0 || self.button_at(x, y) != pressed {
            return false;
        }
        match pressed {
            Btn::Play => {
                self.play(Sfx::Swoosh);
                self.fade_to(Game::go_ready);
            }
            Btn::Menu => {
                self.play(Sfx::Swoosh);
                self.fade_to(Game::go_title);
            }
            Btn::Sound => {
                self.sound_on = !self.sound_on;
                {
                    let mut c = config::main();
                    c.set_bool("flappybird", "sound", self.sound_on);
                    c.save();
                }
                if self.sound_on {
                    flappysound::start();
                } else {
                    flappysound::stop();
                }
            }
            Btn::Exit => return true,
            Btn::Nothing => {}
        }
        false
    }
}

// ---------------------------------------------------------------------------
// the page
// ---------------------------------------------------------------------------

static LAYOUT: Ui<Layout> = Ui::new(Layout { panel_w: 0, panel_h: 0, ground_top: 0, bg_row0: 0, layout_shift: 0 });
static FRAME_IMAGE: Ui<Option<Obj>> = Ui::new(None);
static TICK_TIMER: Ui<Option<Timer>> = Ui::new(None);
static ACTIVE: Ui<bool> = Ui::new(false);
static GAME: UiRef<Option<Game>> = UiRef::new(None);

/// The page's screen, once built.
pub fn screen() -> Option<Obj> {
    screens::FLAPPYBIRD.get()
}

fn point(e: Event) -> (i32, i32) {
    let indev = e.indev();
    if indev.is_null() {
        return (-1, -1);
    }
    let mut p = lv_point_t { x: 0, y: 0 };
    unsafe { lv_indev_get_point(indev, &mut p) };
    (p.x, p.y)
}

fn tick(timer: Timer) {
    if !ACTIVE.get() {
        timer.pause(); // woken by the standby code at the end of a standby
        return;
    }
    let start = Instant::now();
    let Some(Some(changed)) = GAME.with(|g| g.as_mut().map(|g| g.tick(start))) else { return };
    if let Some(img) = FRAME_IMAGE.get() {
        for a in changed {
            let area = lv_area_t { x1: a.x1, y1: a.y1, x2: a.x2, y2: a.y2 };
            unsafe { lv_obj_invalidate_area(img.raw(), &area) };
        }
    }
    // On the panel now, in step with the frame just drawn, rather than at the
    // display timer's own phase.
    unsafe { lv_refr_now(std::ptr::null_mut()) };
    let work = start.elapsed().as_micros() as i64;
    GAME.with(|g| g.as_mut().map(|g| g.note_work(work)));
}

fn press_cb(e: Event) {
    if !ACTIVE.get() {
        return;
    }
    let (x, y) = point(e);
    GAME.with(|g| g.as_mut().map(|g| g.press(x, y)));
}

fn release_cb(e: Event) {
    if !ACTIVE.get() {
        return;
    }
    let (x, y) = point(e);
    let released = e.code() == LV_EVENT_RELEASED;
    if GAME.with(|g| g.as_mut().is_some_and(|g| g.release(released, x, y))) {
        switcher::back(); // unloading the page frees everything
    }
}

fn release_all() {
    flappysound::stop();
    if let Some(img) = FRAME_IMAGE.get() {
        img.src_raw(std::ptr::null());
    }
    if let Some(g) = GAME.with(|g| g.take()) {
        // LVGL's image cache is keyed by the descriptor's address.
        unsafe { lv_image_cache_drop(g.dsc.raw().cast()) };
        drop(g);
    }
}

fn screen_loaded() {
    topbar::set_hidden(true);
    switcher::back_btn_force_hidden(true);
    volume_overlay::allow_outside_player(true);

    ACTIVE.set(true);
    let now = Instant::now();
    GAME.with(|g| {
        if let Some(g) = g.as_mut() {
            g.pressed_button = Btn::Nothing;
            g.frame_whole = false;
            g.moved.clear();
            g.last = now;
            g.stats = Stats::new(now);
            g.dirty = true;
        }
    });
    if let Some(t) = TICK_TIMER.get() {
        t.resume();
        t.ready();
    }
}

fn screen_unloaded() {
    ACTIVE.set(false);
    let save = GAME.with(|g| {
        let g = g.as_mut()?;
        let s = &g.stats;
        if s.frames > 0 {
            println!(
                "flappybird: {} frames in {:.1} s, {} late ticks, longest gap {:.1} ms; frames {:.1} ms on average, {} over a step, longest {:.1} ms",
                s.frames,
                s.since.elapsed().as_secs_f64(),
                s.late,
                s.longest_gap as f64 / 1000.0,
                s.work as f64 / s.frames as f64 / 1000.0,
                s.slow,
                s.longest_work as f64 / 1000.0
            );
        }
        Some(std::mem::take(&mut g.best_unsaved))
    });
    if save == Some(true) {
        config::main().save();
    }
    if let Some(t) = TICK_TIMER.get() {
        t.pause();
    }
    release_all();

    volume_overlay::allow_outside_player(false);
    switcher::back_btn_force_hidden(false);
    topbar::set_hidden(false);
}

/// Builds the game around `art` and points the image at its frame.
fn show(art: Art, sound_on: bool, best: i32, seed: u32) {
    // Without sound the game still runs.
    if sound_on {
        flappysound::start();
    }
    let g = Game::new(LAYOUT.get(), art, sound_on, best, seed);
    let src = g.dsc.raw();
    GAME.with(|x| *x = Some(g));
    if let Some(img) = FRAME_IMAGE.get() {
        img.src_raw(src.cast());
    }
}

/// Loads the artwork and opens the game on its title screen. When a file is
/// missing or unreadable it says so in a pop-up and stays where it is.
pub fn open() {
    release_all();
    let Some(art) = Art::load() else {
        gui::notify_popup("flappybird_missing_files");
        return;
    };
    let (sound_on, best) = {
        let c = config::main();
        (c.get_bool("flappybird", "sound", true), c.get_int("flappybird", "best", 0) as i32)
    };
    let seed = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(1, |d| d.subsec_nanos() ^ d.as_secs() as u32);
    show(art, sound_on, best, seed);
    if let Some(s) = screen() {
        switcher::switch_screen(s);
    }
}

pub fn init(cfg: &GuiConfig) {
    let (panel_w, panel_h) = (cfg.screen_width, cfg.screen_height);
    let view_h = panel_h / SCALE;
    LAYOUT.set(Layout {
        panel_w,
        panel_h,
        ground_top: view_h - GROUND_H,
        layout_shift: (panel_h - 720) / 2,
        // The background stands on the bottom of the panel.
        bg_row0: BG_H - view_h,
    });

    let scr = screens::FLAPPYBIRD.obj();
    scr.style_bg_color(lv::BLACK, 0);
    scr.style_bg_opa(OPA_COVER, 0);
    scr.scrollable(false);

    let img = Obj::image(scr);
    img.pos(0, 0);
    img.size(panel_w, panel_h);
    img.clickable(false);
    FRAME_IMAGE.set(Some(img));

    scr.on(LV_EVENT_PRESSED, press_cb);
    scr.on(LV_EVENT_RELEASED, release_cb);
    scr.on(LV_EVENT_PRESS_LOST, release_cb);
    scr.on(LV_EVENT_SCREEN_LOADED, |_| screen_loaded());
    scr.on(LV_EVENT_SCREEN_UNLOADED, |_| screen_unloaded());

    let t = Timer::new(TICK_MS, tick);
    t.pause();
    crate::standby::pause_in_standby(t);
    TICK_TIMER.set(Some(t));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spr(w: i32, h: i32, f: impl Fn(i32, i32) -> u16) -> Sprite {
        let rgb = (0..w * h).map(|i| f(i % w, i / w)).collect();
        Sprite { w, h, rgb, mask: None, wide: None }
    }

    fn blank_art() -> Art {
        let plain = |w, h| spr(w, h, |_, _| 0x1234);
        Art {
            bg: [spr(BG_W, BG_H, |x, y| if y < 150 { y as u16 } else { (x ^ y) as u16 }), spr(BG_W, BG_H, |_, y| y as u16)],
            ground: spr(GROUND_W, GROUND_H, |x, y| if y < 10 { x as u16 } else { 7 }),
            pipe_upper: plain(PIPE_W, PIPE_H),
            pipe_lower: plain(PIPE_W, PIPE_H),
            bird: (0..BIRD_COLOURS)
                .map(|_| {
                    let mut b = spr(BIRD_W, BIRD_H, |_, _| 0xF800);
                    b.mask = Some((0..BIRD_W * BIRD_H).map(|i| i % 3 != 0).collect());
                    [b, plain(BIRD_W, BIRD_H), plain(BIRD_W, BIRD_H)]
                })
                .collect(),
            digit_big: (0..10).map(|_| plain(12, 18)).collect(),
            digit_small: (0..10).map(|_| plain(7, 10)).collect(),
            medal: (0..3).map(|_| plain(22, 22)).collect(),
            logo: plain(89, 24),
            get_ready: plain(92, 25),
            how_to: plain(57, 49),
            game_over: plain(96, 21),
            board: plain(113, 57),
            new: plain(16, 7),
            play: plain(52, 29),
            menu: plain(40, 14),
            exit: plain(40, 14),
            sound_on: plain(20, 20),
            sound_off: plain(20, 20),
        }
        .checked()
        .unwrap()
    }

    fn layout(w: i32, h: i32) -> Layout {
        let view_h = h / SCALE;
        Layout { panel_w: w, panel_h: h, ground_top: view_h - GROUND_H, layout_shift: (h - 720) / 2, bg_row0: BG_H - view_h }
    }

    fn game() -> Game {
        Game::new(layout(480, 720), blank_art(), false, 0, 12345)
    }

    #[test]
    fn flappybird_boxes_touch_at_edges() {
        assert!(boxes_touch(0, 0, 10, 10, 10, 10, 5, 5));
        assert!(!boxes_touch(0, 0, 10, 10, 11, 0, 5, 5));
        assert!(!boxes_touch(0, 20, 10, 10, 0, 0, 5, 9));
    }

    #[test]
    fn flappybird_flap_rises_then_falls_to_the_ground() {
        let mut g = game();
        g.go_ready();
        g.fade_t = -1; // past the opening fade, which ignores taps
        g.press(0, 0);
        assert_eq!(g.state, State::Play);
        let c0 = g.bird_c;
        // Move the pipes out of the way: only the ground is to be hit.
        for p in &mut g.pipes {
            p.x = 10_000;
        }
        g.step();
        assert!(g.bird_c < c0, "a flap rises");
        assert!((g.bird_v - (FLAP_VELOCITY + GRAVITY)).abs() < 1e-6);
        let mut n = 0;
        while g.state == State::Play && n < 1000 {
            for p in &mut g.pipes {
                p.x = 10_000;
            }
            g.step();
            n += 1;
        }
        assert_eq!(g.state, State::Over, "landed on the ground");
        assert_eq!(g.bird_c, g.bird_floor());
        assert!(g.rot_q <= ROT_MAX && g.rot_q >= ROT_MIN);
    }

    #[test]
    fn flappybird_scores_passing_a_pipe() {
        let mut g = game();
        g.go_ready();
        g.start_play();
        // A pipe whose left edge reaches the bird this step, the opening
        // around the bird.
        g.pipes[0] = Pipe { x: BIRD_LEFT_U + 1, gap_top: g.bird_c - 30, scored: false };
        g.pipes[1].x = 10_000;
        g.pipes[2].x = 10_000;
        g.step();
        assert_eq!(g.score, 1);
        assert_eq!(g.state, State::Play);
        g.step();
        assert_eq!(g.score, 1, "scored once");
        // Into the pipe's wall: a hit.
        g.pipes[0] = Pipe { x: BIRD_LEFT_U, gap_top: g.bird_c + 200, scored: true };
        g.step();
        assert_eq!(g.state, State::Dying);
        assert_eq!(g.best, 1);
        assert!(g.new_best);
    }

    #[test]
    fn flappybird_gap_tops_stay_in_range() {
        let mut g = game();
        let hi = g.ground_u() - PIPE_MARGIN_U - PIPE_GAP_U;
        let mut prev = None;
        for _ in 0..200 {
            let t = g.random_gap_top(prev);
            assert!((PIPE_MARGIN_U..=hi).contains(&t));
            prev = Some(t);
        }
    }

    #[test]
    fn flappybird_page_runs() {
        use crate::testutil::{with_lvgl, H, W as SW};
        with_lvgl(|| {
            let cfg = GuiConfig { screen_width: SW, screen_height: H, padding: 12, top_bar_height: 48, sd_root_path: "/tmp".into() };
            screens::create_all();
            init(&cfg);
            show(blank_art(), false, 0, 7);
            let s = screen().unwrap();
            s.send_event(LV_EVENT_SCREEN_LOADED, std::ptr::null_mut());
            let t = TICK_TIMER.get().unwrap();
            for _ in 0..30 {
                tick(t);
            }
            // Through the fade, then Play and a game.
            GAME.with(|g| {
                let g = g.as_mut().unwrap();
                assert_eq!(g.fade_t, -1);
                g.go_ready();
                g.start_play();
            });
            for _ in 0..5 {
                tick(t);
            }
            assert!(GAME.with(|g| g.as_ref().unwrap().stats.frames) > 0);
            s.send_event(LV_EVENT_SCREEN_UNLOADED, std::ptr::null_mut());
            assert!(GAME.with(|g| g.is_none()));
        });
    }
}
