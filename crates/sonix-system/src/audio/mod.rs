//! `src/system/audio`. `audio.c` is split into `player` (commands and state,
//! every platform), `wav`, and the Linux-only `pcm` (ALSA), `playback` (the
//! thread) and `external` (sources other than files).

pub mod alsa_controls;
pub mod decimate;
pub mod deepbuf;
pub mod eq;
#[cfg(target_os = "linux")]
pub mod external;
pub mod headset;
pub mod metronome;
#[cfg(target_os = "linux")]
mod pcm;
#[cfg(target_os = "linux")]
pub mod playback;
pub mod player;
pub mod readahead;
pub mod replaygain;
pub mod speed;
pub mod swvolume;
pub mod usbaudio;
#[cfg(target_os = "linux")]
pub mod usbdac;
pub mod wav;
#[cfg(unix)]
pub mod waveform;
