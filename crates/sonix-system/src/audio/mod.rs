//! `src/system/audio`.

pub mod alsa_controls;
pub mod decimate;
pub mod eq;
pub mod headset;
pub mod metronome;
pub mod readahead;
pub mod replaygain;
pub mod speed;
pub mod swvolume;
#[cfg(unix)]
pub mod waveform;
