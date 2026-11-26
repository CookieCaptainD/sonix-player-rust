//! Flappy Bird's sound effects (flappysound.c), from
//! usr/resource/sonix/gui/flappybird/sounds.
//!
//! A thread mixes whatever is sounding into the external PCM, writing silence
//! in between, from start() to stop(). Music and radio are stopped first: the
//! PCM takes a single writer.

use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Mutex, MutexGuard};
use std::thread::JoinHandle;

use sonix_system::core::respath::SONIX_RESOURCE_DIR;
use sonix_system::decode::{Decoder, Format};

const RATE: u32 = 44100;
const MIX_FRAMES: usize = 441; // 10 ms
#[cfg(target_os = "linux")]
const BUFFER_MS: u32 = 46;

// Samples at or below this level at the end of a file are cut off.
const TAIL_SILENCE: i32 = 64;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Sfx {
    Wing,
    Point,
    Hit,
    Die,
    Swoosh,
}

const SFX_COUNT: usize = 5;

const FILES: [&str; SFX_COUNT] = ["sfx_wing.ogg", "sfx_point.ogg", "sfx_hit.ogg", "sfx_die.ogg", "sfx_swooshing.ogg"];

#[derive(Default)]
struct Sound {
    pcm: Vec<i16>, // interleaved, `channels` of them (1 or 2)
    channels: usize,
    frames: usize,
    pos: usize, // next frame to play; `frames` when silent
}

static SOUNDS: Mutex<[Sound; SFX_COUNT]> =
    Mutex::new([const { Sound { pcm: Vec::new(), channels: 0, frames: 0, pos: 0 } }; SFX_COUNT]);
static MIXER: Mutex<Option<JoinHandle<()>>> = Mutex::new(None);
static STOP: AtomicBool = AtomicBool::new(false);

fn sounds() -> MutexGuard<'static, [Sound; SFX_COUNT]> {
    SOUNDS.lock().unwrap_or_else(|e| e.into_inner())
}

/// Frames left once the quiet tail is cut.
fn trimmed_frames(pcm: &[i16], channels: usize) -> usize {
    let mut frames = pcm.len() / channels;
    while frames > 0 && pcm[(frames - 1) * channels..frames * channels].iter().all(|&s| (s as i32).abs() <= TAIL_SILENCE) {
        frames -= 1;
    }
    frames
}

fn sound_load(name: &str) -> Option<Sound> {
    let path = format!("{SONIX_RESOURCE_DIR}/gui/flappybird/sounds/{name}");
    let Some(mut dec) = Decoder::open(&path, Format::OggVorbis) else {
        println!("flappysound: {path} cannot be used (does not open)");
        return None;
    };
    let channels = dec.channels() as usize;
    let rate = dec.sample_rate();
    if (channels != 1 && channels != 2) || rate != RATE {
        println!("flappysound: {path} cannot be used ({channels} channels, {rate} Hz)");
        return None;
    }
    let mut pcm = Vec::new();
    let mut buf = [0i16; 4096];
    loop {
        let n = dec.read_s16(&mut buf) as usize;
        if n == 0 {
            break;
        }
        pcm.extend_from_slice(&buf[..n * channels]);
    }
    let frames = trimmed_frames(&pcm, channels);
    if frames == 0 {
        println!("flappysound: {path} cannot be used (no audio)");
        return None;
    }
    Some(Sound { pcm, channels, frames, pos: frames })
}

/// Adds what is sounding into `mix` (stereo) and moves each sound on.
fn mix_into(sounds: &mut [Sound], mix: &mut [i32; MIX_FRAMES * 2]) {
    mix.fill(0);
    for s in sounds.iter_mut() {
        let n = s.frames.saturating_sub(s.pos).min(MIX_FRAMES);
        if n == 0 {
            continue;
        }
        let src = &s.pcm[s.pos * s.channels..];
        for f in 0..n {
            let l = src[f * s.channels] as i32;
            let r = if s.channels == 2 { src[f * 2 + 1] as i32 } else { l };
            mix[f * 2] += l;
            mix[f * 2 + 1] += r;
        }
        s.pos += n;
    }
}

/// Decodes the sounds, one at a time, each installed under the lock as soon as
/// it is ready. Stops early when stop() is waiting. Returns how many loaded.
fn load_all() -> usize {
    let mut loaded = 0;
    for (i, name) in FILES.iter().enumerate() {
        if STOP.load(Relaxed) {
            break;
        }
        if let Some(s) = sound_load(name) {
            sounds()[i] = s;
            loaded += 1;
        }
    }
    loaded
}

/// Loads the sounds, takes the output from music and radio, then mixes. Paced
/// by the PCM: every write blocks until there is room, so the loop runs at the
/// rate the DAC plays. All of it off the interface thread: decoding five Ogg
/// files and stopping a radio stream take long enough to be seen as a freeze.
fn mixer_main() {
    let loaded = load_all();
    println!("flappysound: {loaded} of {SFX_COUNT} sounds loaded");
    if loaded == 0 || STOP.load(Relaxed) {
        return;
    }
    #[cfg(target_os = "linux")]
    {
        use sonix_system::audio::{external, player};
        player::stop();
        if sonix_system::streaming::radio::is_playing() {
            sonix_system::streaming::radio::stop();
        }
        if STOP.load(Relaxed) || !external::begin_latency(RATE, 2, 16, BUFFER_MS) {
            if !STOP.load(Relaxed) {
                eprintln!("flappysound: no PCM; the game plays silently");
            }
            return;
        }
        let mut mix = [0i32; MIX_FRAMES * 2];
        let mut out = [0u8; MIX_FRAMES * 4];
        while !STOP.load(Relaxed) {
            mix_into(&mut *sounds(), &mut mix);
            for (i, v) in mix.iter().enumerate() {
                let s = (*v).clamp(-32768, 32767) as i16;
                out[i * 2..i * 2 + 2].copy_from_slice(&s.to_ne_bytes());
            }
            external::write(&out, MIX_FRAMES);
        }
        external::end();
    }
}

/// Starts a thread that loads the sounds and then runs the mixer, and returns
/// at once. False only when the thread cannot be made. Until a sound has
/// loaded, or when none can be or there is no PCM, the game runs silently and
/// play() does nothing.
pub fn start() -> bool {
    stop();
    STOP.store(false, Relaxed);
    match std::thread::Builder::new().name("flappysound".into()).spawn(mixer_main) {
        Ok(h) => {
            *MIXER.lock().unwrap_or_else(|e| e.into_inner()) = Some(h);
            true
        }
        Err(_) => false,
    }
}

/// Starts `sfx` from its beginning, over whatever else is sounding. Any thread.
pub fn play(sfx: Sfx) {
    let mut s = sounds();
    let s = &mut s[sfx as usize];
    if !s.pcm.is_empty() {
        s.pos = 0;
    }
}

/// Stops the mixer, closes the PCM and frees the sounds.
pub fn stop() {
    let h = MIXER.lock().unwrap_or_else(|e| e.into_inner()).take();
    if let Some(h) = h {
        STOP.store(true, Relaxed);
        let _ = h.join();
    }
    for s in sounds().iter_mut() {
        *s = Sound::default();
    }
}

/// No page of its own: kept for the screen table's uniform interface.
pub fn screen() -> Option<crate::lv::Obj> {
    None
}
pub fn init(_cfg: &crate::shell::gui::GuiConfig) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flappysound_tail_is_trimmed() {
        assert_eq!(trimmed_frames(&[1000, 1000, 64, -64, 10, 0], 2), 1);
        assert_eq!(trimmed_frames(&[0, 0], 1), 0);
        assert_eq!(trimmed_frames(&[5, 200, 3], 1), 2);
    }

    #[test]
    fn flappysound_mix_adds_and_advances() {
        let mut s = [
            Sound { pcm: vec![100, 200, 300], channels: 1, frames: 3, pos: 0 },
            Sound { pcm: vec![1, 2, 3, 4], channels: 2, frames: 2, pos: 1 },
            Sound { pcm: vec![7; 4], channels: 1, frames: 4, pos: 4 },
        ];
        let mut mix = [0i32; MIX_FRAMES * 2];
        mix_into(&mut s, &mut mix);
        assert_eq!(&mix[..6], &[103, 104, 200, 200, 300, 300]);
        assert_eq!((s[0].pos, s[1].pos, s[2].pos), (3, 2, 4));
    }
}
