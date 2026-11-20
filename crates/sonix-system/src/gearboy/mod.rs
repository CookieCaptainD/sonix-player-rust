//! `src/system/gearboy`: the running emulator (this file, gearboy.c), the
//! ROM catalogue (gbdb) and the touchscreen as a gamepad (gbinput).
//!
//! Pacing comes from the audio: each frame's 738 samples per channel go to a
//! PCM with a short buffer, and the write blocks until the DAC has taken
//! them -- the Game Boy's 59.73 fps at the crystal's rate. The core's
//! finished 160x144 frame is handed over under a short lock; the UI thread
//! does the 3x upscale in `present`, so the large image has one writer and
//! no seam.

pub mod gbdb;
#[cfg(target_os = "linux")]
pub mod gbinput;

pub const SCREEN_W: usize = 480;
pub const SCREEN_H: usize = 432;
pub const TITLE_MAX: usize = 128;
const GB_WIDTH: usize = 160;
const GB_HEIGHT: usize = 144;

pub const KEY_RIGHT: u16 = 0x01;
pub const KEY_LEFT: u16 = 0x02;
pub const KEY_UP: u16 = 0x04;
pub const KEY_DOWN: u16 = 0x08;
pub const KEY_A: u16 = 0x10;
pub const KEY_B: u16 = 0x20;
pub const KEY_SELECT: u16 = 0x40;
pub const KEY_START: u16 = 0x80;

/// The five DMG palettes, lightest to darkest.
pub const PALETTES: [[[u8; 3]; 4]; 5] = [
    [[0x9B, 0xBC, 0x0F], [0x8B, 0xAC, 0x0F], [0x30, 0x62, 0x30], [0x0F, 0x38, 0x0F]],
    [[0xF5, 0xFA, 0xEF], [0x86, 0xC2, 0x70], [0x2F, 0x69, 0x57], [0x0B, 0x19, 0x20]],
    [[0xFF, 0xFF, 0xFF], [0xB6, 0xB6, 0xB6], [0x67, 0x67, 0x67], [0x00, 0x00, 0x00]],
    [[0xFF, 0xF6, 0xD3], [0xF9, 0xA8, 0x75], [0xEB, 0x6B, 0x6F], [0x7C, 0x3F, 0x58]],
    [[0xE0, 0xF8, 0xD0], [0x88, 0xC0, 0x70], [0x34, 0x68, 0x56], [0x08, 0x18, 0x20]],
];

// ---------------------------------------------------------------------------
// the upscale: integer 3x, every pixel an exact 3x3 square
// ---------------------------------------------------------------------------

pub fn blit3x(src: &[u16], dst: &mut [u16]) {
    for y in 0..GB_HEIGHT {
        let s = &src[y * GB_WIDTH..(y + 1) * GB_WIDTH];
        let base = y * 3 * SCREEN_W;
        {
            let row = &mut dst[base..base + SCREEN_W];
            for (x, &p) in s.iter().enumerate() {
                row[x * 3..x * 3 + 3].fill(p);
            }
        }
        dst.copy_within(base..base + SCREEN_W, base + SCREEN_W);
        dst.copy_within(base..base + SCREEN_W, base + 2 * SCREEN_W);
    }
}

/// RGB565 dimmed without splitting channels.
fn dim75(p: u16) -> u16 {
    ((p >> 1) & 0x7BEF) + ((p >> 2) & 0x39E7)
}

fn dim50(p: u16) -> u16 {
    (p >> 1) & 0x7BEF
}

fn dim25(p: u16) -> u16 {
    (p >> 2) & 0x39E7
}

/// The panels' pixel grid: 1 GBC (light), 2 GBC dot matrix, 3 GB dot matrix
/// (with the darker corner that rounds the cell).
pub fn blit3x_grid(src: &[u16], dst: &mut [u16], shader: i32) {
    let strong = shader >= 2;
    let corner = shader == 3;
    let dim = |p| if strong { dim50(p) } else { dim75(p) };
    for y in 0..GB_HEIGHT {
        let s = &src[y * GB_WIDTH..(y + 1) * GB_WIDTH];
        let base = y * 3 * SCREEN_W;
        {
            let row = &mut dst[base..base + SCREEN_W];
            for (x, &p) in s.iter().enumerate() {
                row[x * 3] = p;
                row[x * 3 + 1] = p;
                row[x * 3 + 2] = dim(p);
            }
        }
        dst.copy_within(base..base + SCREEN_W, base + SCREEN_W);
        let row2 = &mut dst[base + 2 * SCREEN_W..base + 3 * SCREEN_W];
        for (x, &p) in s.iter().enumerate() {
            let d = dim(p);
            row2[x * 3] = d;
            row2[x * 3 + 1] = d;
            row2[x * 3 + 2] = if corner { dim25(p) } else { d };
        }
    }
}

#[cfg(target_os = "linux")]
mod emu {
    use super::*;
    use crate::core::config;
    use sonix_ffi::gb::*;
    use std::ffi::CString;
    use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU16, AtomicU32, Ordering::*};
    use std::sync::{Mutex, MutexGuard};

    const SAMPLE_RATE: i32 = 44100;
    /// The emulator's clock and the finger-to-sound delay.
    const AUDIO_BUFFER_MS: u32 = 46;
    /// One real frame's worth of silence while paused.
    const PAUSE_FRAMES: usize = 738;
    const STATE_SLOT: i32 = 1;

    static STOP: AtomicBool = AtomicBool::new(false);
    static RUNNING: AtomicBool = AtomicBool::new(false);
    static FAILED: AtomicBool = AtomicBool::new(false);
    static PAUSED: AtomicBool = AtomicBool::new(false);
    static KEYS: AtomicU16 = AtomicU16::new(0);
    static FRAMES: AtomicU32 = AtomicU32::new(0);
    static WANT_SAVE: AtomicBool = AtomicBool::new(false);
    static WANT_LOAD: AtomicBool = AtomicBool::new(false);
    static STATE_RESULT: AtomicI32 = AtomicI32::new(0);
    static WANT_VIDEO: AtomicBool = AtomicBool::new(false);
    /// Read by the UI thread only (the upscale runs there).
    static SHADER: AtomicI32 = AtomicI32::new(0);

    /// The last finished 160x144 frame. The core renders into a buffer of its
    /// own thread and copies the result in here (46 KB) under the lock; the
    /// UI thread copies it out the same way. Neither waits on an emulated
    /// frame, and the upscale never sees half of one.
    struct Frames {
        buf: Vec<u16>,
        ready: bool,
    }

    static FRAMEBUF: Mutex<Option<Frames>> = Mutex::new(None);
    /// The 480x432 image, written by the UI thread in present().
    static SCREEN: Mutex<Option<Vec<u16>>> = Mutex::new(None);
    static INFO: Mutex<(String, String)> = Mutex::new((String::new(), String::new()));
    static THREAD: Mutex<Option<std::thread::JoinHandle<()>>> = Mutex::new(None);

    fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
        m.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn cs(s: &str) -> CString {
        CString::new(s).unwrap_or_default()
    }

    fn setting(key: &str, default: i64, max: i64) -> i64 {
        config::main().get_int("gearboy", key, default).clamp(0, max)
    }

    struct Core(*mut gb_core_t);
    // The core is used by its own thread only.
    unsafe impl Send for Core {}

    impl Drop for Core {
        fn drop(&mut self) {
            unsafe { gb_core_destroy(self.0) };
        }
    }

    fn apply_video(core: &Core) {
        let pal = setting("palette", 0, 4) as usize;
        let corr = config::main().get_int("gearboy", "gbc_correction", 1) != 0;
        unsafe {
            gb_core_set_dmg_palette(core.0, &PALETTES[pal]);
            gb_core_set_color_correction(core.0, corr);
        }
    }

    /// Palette, shader and colour correction reread; mid-game too.
    pub fn refresh_video_settings() {
        SHADER.store(setting("shader", 0, 3) as i32, Relaxed);
        WANT_VIDEO.store(true, Relaxed);
    }

    pub fn running() -> bool {
        RUNNING.load(Relaxed)
    }

    pub fn failed() -> bool {
        FAILED.load(Relaxed)
    }

    pub fn title() -> String {
        lock(&INFO).1.clone()
    }

    pub fn frame_count() -> u32 {
        FRAMES.load(Acquire)
    }

    pub fn set_keys(mask: u16) {
        KEYS.store(mask, Relaxed);
    }

    pub fn paused() -> bool {
        PAUSED.load(Relaxed)
    }

    /// No key survives a pause: fingers leave for the menu.
    pub fn set_paused(p: bool) {
        if p {
            KEYS.store(0, Relaxed);
        }
        PAUSED.store(p, Relaxed);
    }

    pub fn request_savestate() {
        WANT_SAVE.store(true, Relaxed);
    }

    pub fn request_loadstate() {
        WANT_LOAD.store(true, Relaxed);
    }

    /// 0 nothing, +1 saved, +2 loaded, -1/-2 failed; consumed.
    pub fn take_state_result() -> i32 {
        STATE_RESULT.swap(0, Relaxed)
    }

    /// The core's last finished frame scaled into the screen image; UI
    /// thread, right before invalidating. False with nothing to show.
    pub fn present() -> bool {
        let small: Vec<u16> = {
            let f = lock(&FRAMEBUF);
            let Some(f) = f.as_ref().filter(|f| f.ready) else { return false };
            f.buf.clone()
        };
        let mut s = lock(&SCREEN);
        let Some(screen) = s.as_mut() else { return false };
        match SHADER.load(Relaxed) {
            0 => blit3x(&small, screen),
            sh => blit3x_grid(&small, screen, sh),
        }
        true
    }

    /// The 480x432 RGB565 image, None until a game runs.
    pub fn with_screen<R>(f: impl FnOnce(&[u16]) -> R) -> Option<R> {
        lock(&SCREEN).as_deref().map(f)
    }

    /// Created on first use; "" (next to the ROM) without a card.
    fn saves_dir() -> String {
        let dir = gbdb::saves_dir();
        if dir.is_empty() {
            return dir;
        }
        let _ = std::fs::create_dir_all(&dir);
        dir
    }

    /// One frame into `pixels` (GB_FRAME_MAX_PIXELS: the core can write past
    /// 160x144), then published.
    fn run_frame(core: &Core, pixels: &mut [u16], audio: &mut [i16]) -> i32 {
        let mut samples = 0;
        unsafe { gb_core_run_frame(core.0, pixels.as_mut_ptr(), audio.as_mut_ptr(), &mut samples) };
        if let Some(f) = lock(&FRAMEBUF).as_mut() {
            f.buf.copy_from_slice(&pixels[..GB_WIDTH * GB_HEIGHT]);
            f.ready = true;
        }
        FRAMES.fetch_add(1, Release);
        samples
    }

    fn write_audio(audio: &[i16], frames: usize) {
        let bytes = unsafe { std::slice::from_raw_parts(audio.as_ptr().cast::<u8>(), frames * 4) };
        crate::audio::external::write(bytes, frames);
    }

    fn worker(rom: String) {
        let raw = unsafe { gb_core_create() };
        if raw.is_null() {
            crate::log_err!("gearboy: the core does not start (memory)");
            FAILED.store(true, Relaxed);
            RUNNING.store(false, Relaxed);
            return;
        }
        let core = Core(raw);
        unsafe { gb_core_set_sample_rate(core.0, SAMPLE_RATE) };
        // Boot ROMs before the load: its reset decides whether they are used.
        if config::main().get_int("gearboy", "bootrom", 0) != 0 {
            let bios = gbdb::bios_dir();
            if !bios.is_empty() {
                let ok = unsafe { gb_core_set_bootroms(core.0, cs(&format!("{bios}/dmg_boot.bin")).as_ptr(), cs(&format!("{bios}/cgb_boot.bin")).as_ptr()) };
                crate::log_info!("gearboy: boot roms {} {bios}", if ok { "loaded from" } else { "asked for but missing in" });
            }
        }
        apply_video(&core);
        SHADER.store(setting("shader", 0, 3) as i32, Relaxed);
        WANT_VIDEO.store(false, Relaxed);
        // The header decides DMG or colour; never forced.
        if !unsafe { gb_core_load_file(core.0, cs(&rom).as_ptr(), false) } {
            crate::log_err!("gearboy: {rom} does not load");
            FAILED.store(true, Relaxed);
            RUNNING.store(false, Relaxed);
            return;
        }
        let saves = cs(&saves_dir());
        unsafe { gb_core_load_ram(core.0, saves.as_ptr()) };
        let name = unsafe { std::ffi::CStr::from_ptr(gb_core_rom_name(core.0)) }.to_string_lossy().into_owned();
        let color = unsafe { gb_core_is_color(core.0) };
        crate::log_info!("gearboy: {} ({name}) -- {}", title(), if color { "colour" } else { "DMG" });
        // A mute game beats one that will not start.
        let have_audio = crate::audio::external::begin_latency(SAMPLE_RATE as u32, 2, 16, AUDIO_BUFFER_MS);
        if !have_audio {
            crate::log_err!("gearboy: no audio; playing silently");
        }
        let mut audio = vec![0i16; GB_AUDIO_MAX_SAMPLES];
        let mut pixels = vec![0u16; GB_FRAME_MAX_PIXELS];
        while !STOP.load(Relaxed) {
            if WANT_VIDEO.swap(false, Relaxed) {
                apply_video(&core);
            }
            if PAUSED.load(Relaxed) {
                // The menu's requests, with no frame in flight.
                if WANT_SAVE.swap(false, Relaxed) {
                    let ok = unsafe { gb_core_save_state(core.0, saves.as_ptr(), STATE_SLOT) };
                    STATE_RESULT.store(if ok { 1 } else { -1 }, Relaxed);
                }
                if WANT_LOAD.swap(false, Relaxed) {
                    let ok = unsafe { gb_core_load_state(core.0, saves.as_ptr(), STATE_SLOT) };
                    STATE_RESULT.store(if ok { 2 } else { -2 }, Relaxed);
                    if ok {
                        // One frame so the screen shows the point restored.
                        run_frame(&core, &mut pixels, &mut audio);
                    }
                }
                if have_audio {
                    audio[..PAUSE_FRAMES * 2].fill(0);
                    write_audio(&audio, PAUSE_FRAMES);
                } else {
                    std::thread::sleep(std::time::Duration::from_millis(16));
                }
                continue;
            }
            unsafe { gb_core_set_keys(core.0, KEYS.load(Relaxed)) };
            let samples = run_frame(&core, &mut pixels, &mut audio);
            if have_audio && samples > 0 {
                // The blocking write is the clock.
                write_audio(&audio, samples as usize / 2);
            } else if !have_audio {
                std::thread::sleep(std::time::Duration::from_millis(16));
            }
        }
        if have_audio {
            crate::audio::external::end();
        }
        // The player's progress, before the core goes.
        unsafe { gb_core_save_ram(core.0, saves.as_ptr()) };
        drop(core);
        RUNNING.store(false, Relaxed);
    }

    /// Starts a game; stops music (a PCM has one writer). False when one is
    /// already running or the thread does not start.
    pub fn start(rom_path: &str, title: &str) -> bool {
        if rom_path.is_empty() || running() {
            return false;
        }
        // A thread that ended on its own (the ROM did not load) is joined.
        if let Some(t) = lock(&THREAD).take() {
            let _ = t.join();
        }
        crate::audio::player::stop();
        *lock(&SCREEN) = Some(vec![0u16; SCREEN_W * SCREEN_H]);
        *lock(&FRAMEBUF) = Some(Frames { buf: vec![0u16; GB_WIDTH * GB_HEIGHT], ready: false });
        let t: String = if title.is_empty() { rom_path } else { title }.chars().take(TITLE_MAX - 1).collect();
        *lock(&INFO) = (rom_path.to_string(), t);
        FRAMES.store(0, Relaxed);
        KEYS.store(0, Relaxed);
        PAUSED.store(false, Relaxed);
        WANT_SAVE.store(false, Relaxed);
        WANT_LOAD.store(false, Relaxed);
        STATE_RESULT.store(0, Relaxed);
        STOP.store(false, Relaxed);
        FAILED.store(false, Relaxed);
        RUNNING.store(true, Relaxed);
        let rom = rom_path.to_string();
        match std::thread::Builder::new().name("gearboy".into()).spawn(move || worker(rom)) {
            Ok(h) => {
                *lock(&THREAD) = Some(h);
                true
            }
            Err(_) => {
                crate::log_err!("gearboy: the thread does not start");
                RUNNING.store(false, Relaxed);
                false
            }
        }
    }

    /// Stops, saves cartridge RAM, frees the buffers (half a megabyte).
    pub fn stop() {
        let Some(t) = lock(&THREAD).take() else { return };
        STOP.store(true, Relaxed);
        PAUSED.store(false, Relaxed);
        let _ = t.join();
        RUNNING.store(false, Relaxed);
        *lock(&INFO) = (String::new(), String::new());
        *lock(&SCREEN) = None;
        *lock(&FRAMEBUF) = None;
    }
}

#[cfg(target_os = "linux")]
pub use emu::*;

/// Without the core (host builds off Linux): nothing runs.
#[cfg(not(target_os = "linux"))]
pub fn running() -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upscale() {
        let mut src = vec![0u16; GB_WIDTH * GB_HEIGHT];
        src[0] = 0xFFFF;
        src[1] = 0x1234;
        let mut dst = vec![0u16; SCREEN_W * SCREEN_H];
        blit3x(&src, &mut dst);
        assert_eq!(&dst[0..6], &[0xFFFF, 0xFFFF, 0xFFFF, 0x1234, 0x1234, 0x1234]);
        assert_eq!(dst[2 * SCREEN_W + 2], 0xFFFF);
        blit3x_grid(&src, &mut dst, 3);
        assert_eq!(&dst[0..3], &[0xFFFF, 0xFFFF, dim50(0xFFFF)]);
        assert_eq!(dst[2 * SCREEN_W + 2], dim25(0xFFFF));
        assert_eq!(dim75(0xFFFF), 0x7BEF + 0x39E7);
    }
}
