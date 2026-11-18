//! `decode.c`, the format half: which decoder a file goes to, by its name and,
//! where the name may lie, by its first bytes. Plus the file identity the
//! decoder's kept tables are tied to.

use super::sndfile;
use crate::core::utils::has_extension;
use crate::library::cue;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::time::SystemTime;

/// The compressed formats the decoder reads. WAV is plain PCM and handled by
/// the audio code itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    Unknown,
    Mp3,
    Flac,
    OggVorbis,
    /// AAC in an MP4 (.m4a, .m4b, .mp4), through the firmware's libfdk-aac.
    AacMp4,
    /// .dsf and .dff up to DSD256: DoP to the DAC, or filtered to PCM.
    Dsd,
    /// AIFF/AIFF-C and CAF through the firmware's libsndfile.
    Sndfile,
    /// ALAC in an MP4: never detected by name -- the decoder finds it in the
    /// sample entry of an .m4a it opened as AAC.
    AlacMp4,
    Opus,
    WavPack,
    /// Raw ADTS AAC (.aac).
    AacAdts,
    Ape,
}

/// Where the data starts behind up to four ID3v2 tags; 0 without one.
pub(crate) fn past_id3(f: &mut File) -> u64 {
    let mut at = 0u64;
    for _ in 0..4 {
        let mut h = [0u8; 10];
        if f.seek(SeekFrom::Start(at)).is_err() || f.read_exact(&mut h).is_err() || &h[..3] != b"ID3" {
            break;
        }
        let size = (h[6] as u64 & 0x7F) << 21 | (h[7] as u64 & 0x7F) << 14 | (h[8] as u64 & 0x7F) << 7 | h[9] as u64 & 0x7F;
        at += 10 + size + if h[3] >= 4 && h[5] & 0x10 != 0 { 10 } else { 0 };
    }
    at
}

/// ".alac" names a codec, not a container: converters produce an MP4 or a
/// CAF under it. "caff" at the start is a CAF; anything else (including a bare
/// name with nothing to open) is taken as MP4, by far the commoner case.
fn alac_container_of(path: &str) -> Format {
    let mut head = [0u8; 8];
    let caf = File::open(path).and_then(|mut f| f.read_exact(&mut head)).is_ok() && &head[..4] == b"caff";
    if !caf {
        Format::AacMp4
    } else if sndfile::available() {
        Format::Sndfile
    } else {
        Format::Unknown
    }
}

/// What the first bytes say, for a file whose name says something else (an
/// .m4a saved as .mp3, Opus named .ogg). Only a positive match counts. The
/// flag is set when the match is only an MPEG frame header, weaker evidence
/// than a container's signature.
fn sniff(path: &str) -> (Format, bool) {
    let Ok(mut f) = File::open(path) else { return (Format::Unknown, false) };
    let start = past_id3(&mut f);
    let mut head = [0u8; 64];
    let mut got = 0;
    if f.seek(SeekFrom::Start(start)).is_ok() {
        while got < head.len() {
            match f.read(&mut head[got..]) {
                Ok(0) | Err(_) => break,
                Ok(n) => got += n,
            }
        }
    }
    let head = &head[..got];
    if got < 12 {
        return (Format::Unknown, false);
    }
    if head.starts_with(b"fLaC") {
        return (Format::Flac, false);
    }
    if head.starts_with(b"OggS") {
        // The first packet of the first page names the codec.
        let packet = 27 + head[26] as usize;
        if head.get(packet..packet + 8) == Some(b"OpusHead") {
            return (Format::Opus, false);
        }
        if head.get(packet..packet + 7) == Some(b"\x01vorbis") {
            return (Format::OggVorbis, false);
        }
        return (Format::Unknown, false);
    }
    if &head[4..8] == b"ftyp" {
        return (Format::AacMp4, false);
    }
    if head.starts_with(b"wvpk") {
        return (Format::WavPack, false);
    }
    if head.starts_with(b"MAC ") {
        return (Format::Ape, false);
    }
    if head.starts_with(b"DSD ") || head.starts_with(b"FRM8") {
        return (Format::Dsd, false);
    }
    // An MPEG audio frame header: eleven sync bits, version, layer. Layer 00
    // is reserved in MPEG audio and is what ADTS has.
    if head[0] == 0xFF && head[1] & 0xE0 == 0xE0 && (head[1] >> 3) & 3 != 1 {
        if (head[1] >> 1) & 3 != 0 {
            return (Format::Mp3, true);
        }
        if head[1] & 0xF6 == 0xF0 {
            return (Format::AacAdts, true);
        }
        return (Format::Unknown, true);
    }
    (Format::Unknown, false)
}

/// The format the name says.
fn by_name(path: &str) -> Format {
    let ext = |e: &str| has_extension(path, e);
    if ext(".mp3") {
        Format::Mp3
    } else if ext(".alac") {
        alac_container_of(path)
    } else if ext(".flac") {
        Format::Flac
    } else if ext(".ogg") {
        Format::OggVorbis
    } else if ext(".m4b") || ext(".m4a") || ext(".mp4") {
        Format::AacMp4
    } else if ext(".dsf") || ext(".dff") {
        Format::Dsd
    } else if ext(".opus") {
        Format::Opus
    } else if ext(".wv") {
        Format::WavPack
    } else if ext(".ape") {
        Format::Ape
    } else if ext(".aac") {
        Format::AacAdts
    } else if sndfile::handles(path) && sndfile::available() {
        // Last, and only if the library is there: an unplayable extension stays
        // unknown rather than becoming a file that fails to open.
        Format::Sndfile
    } else {
        Format::Unknown
    }
}

/// Which decoder handles this file.
pub fn detect(path: &str) -> Format {
    // A track of a CUE sheet: the audio file the sheet names decides.
    let (sheet, track) = cue::split_path(path);
    if track > 0 {
        let Some(c) = cue::parse(sheet) else { return Format::Unknown };
        let inner = detect(&c.audio_path);
        // A disc ripped to one .wav: plain WAV plays whole in the audio code,
        // the opposite of what a sheet asks, so the track goes to libsndfile,
        // which is a decoder and gets the window like any other.
        if inner == Format::Unknown && sndfile::available() {
            return Format::Sndfile;
        }
        return inner;
    }
    let named = by_name(path);
    // Only formats read here are second-guessed, and only for a real path:
    // album art passes bare names, with nothing to open.
    if named == Format::Unknown || named == Format::Sndfile || has_extension(path, ".alac") || !path.contains('/') {
        return named;
    }
    let (found, by_sync) = sniff(path);
    if found == Format::Unknown || found == named || (by_sync && matches!(named, Format::Mp3 | Format::AacAdts)) {
        return named;
    }
    found
}

/// A file as it is now: same name, size and modification time means the same
/// file, so a table built over it may be reused (by the Linux-only decoder).
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(not(unix), allow(dead_code))]
pub(crate) struct FileVersion {
    path: String,
    size: u64,
    mtime: Option<SystemTime>,
}

#[cfg_attr(not(unix), allow(dead_code))]
impl FileVersion {
    pub(crate) fn read(path: &str) -> Option<FileVersion> {
        let m = std::fs::metadata(path).ok().filter(|m| m.is_file())?;
        if path.is_empty() {
            return None;
        }
        Some(FileVersion { path: path.to_owned(), size: m.len(), mtime: m.modified().ok() })
    }


    /// The file has not changed since `self` was read.
    pub(crate) fn still_same(&self) -> bool {
        FileVersion::read(&self.path).is_some_and(|now| now == *self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(name: &str, data: &[u8]) -> String {
        let p = std::env::temp_dir().join(format!("sonix-fmt-{}-{name}", std::process::id()));
        std::fs::write(&p, data).unwrap();
        p.to_string_lossy().replace('\\', "/")
    }

    #[test]
    fn names_and_contents() {
        assert_eq!(detect("song.mp3"), Format::Mp3); // a bare name: not opened
        assert_eq!(detect("x.FLAC"), Format::Flac);
        assert_eq!(detect("book.m4b"), Format::AacMp4);
        assert_eq!(detect("a.txt"), Format::Unknown);

        // An .m4a saved as .mp3, a FLAC renamed .ogg, Opus named .ogg.
        let mut mp4 = b"\0\0\0\x18ftypM4A ".to_vec();
        mp4.resize(32, 0);
        let p = temp("lie.mp3", &mp4);
        assert_eq!(detect(&p), Format::AacMp4);
        let mut flac = b"fLaC".to_vec();
        flac.resize(32, 0);
        let q = temp("lie.ogg", &flac);
        assert_eq!(detect(&q), Format::Flac);
        let mut opus = b"OggS\0\x02".to_vec();
        opus.resize(26, 0);
        opus.push(1);
        opus.push(19);
        opus.extend_from_slice(b"OpusHead");
        opus.resize(64, 0);
        let r = temp("opus.ogg", &opus);
        assert_eq!(detect(&r), Format::Opus);
        // An MPEG sync in a .m4a promising a container counts...
        let mut mpeg = vec![0xFF, 0xFB, 0x90, 0x00];
        mpeg.resize(32, 0);
        let s = temp("sync.m4a", &mpeg);
        assert_eq!(detect(&s), Format::Mp3);
        // ...but not against a name that is MPEG already.
        let t = temp("sync.aac", &mpeg);
        assert_eq!(detect(&t), Format::AacAdts);
        for f in [p, q, r, s, t] {
            std::fs::remove_file(f).unwrap();
        }
    }

    #[test]
    fn id3_is_skipped() {
        let mut data = b"ID3\x04\0\0\0\0\0\x05".to_vec();
        data.extend_from_slice(&[0; 5]);
        data.extend_from_slice(b"fLaC");
        data.resize(64, 0);
        let p = temp("id3.mp3", &data);
        assert_eq!(past_id3(&mut File::open(&p).unwrap()), 15);
        assert_eq!(detect(&p), Format::Flac);
        std::fs::remove_file(&p).unwrap();
    }

    #[test]
    fn file_version() {
        let p = temp("ver", b"abc");
        let v = FileVersion::read(&p).unwrap();
        assert!(v.still_same());
        std::fs::write(&p, b"abcd").unwrap();
        assert!(!v.still_same());
        std::fs::remove_file(&p).unwrap();
        assert!(FileVersion::read(&p).is_none());
    }
}
