//! Consumption statistics of the power-saving mode: the battery current, read
//! twice a minute from the power tick that runs anyway, filed under the
//! situation it was read in (screen, playback and its format, radios, the deep
//! buffer), with min, max, mean and the time seen. A couple of sysfs reads per
//! sample and nothing written until the power-off: next to nothing.
//!
//! The R1's gauge has no current sensor; its reading is an estimate from the
//! run time, which follows a change only slowly. So a situation counts only
//! once it has held for two minutes.

use std::sync::Mutex;
use std::time::Instant;

/// A reading at most this often.
pub const SAMPLE_MS: u64 = 30_000;
/// A situation this young is not yet what the gauge reports.
pub const SETTLE_MS: u64 = 120_000;
const MAX_BUCKETS: usize = 24;
const FILE_NAME: &str = "powerstats.txt";

/// What the audio is, coarsely: what decides the decoder's work.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    None,
    /// Up to 48 kHz and 16 bit.
    Cd,
    HiRes,
    Dsd,
}

impl Format {
    fn code(self) -> &'static str {
        match self {
            Format::None => "-",
            Format::Cd => "cd",
            Format::HiRes => "hr",
            Format::Dsd => "dsd",
        }
    }

    fn from_code(s: &str) -> Format {
        match s {
            "cd" => Format::Cd,
            "hr" => Format::HiRes,
            "dsd" => Format::Dsd,
            _ => Format::None,
        }
    }

    pub fn of(rate: u32, bits: u32, dsd: bool) -> Format {
        if dsd {
            Format::Dsd
        } else if rate == 0 {
            Format::None
        } else if rate > 48_000 || bits > 16 {
            Format::HiRes
        } else {
            Format::Cd
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Situation {
    pub screen: bool,
    pub playing: bool,
    pub format: Format,
    pub wifi: bool,
    pub bluetooth: bool,
    pub deep: bool,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Bucket {
    pub situation: Situation,
    pub samples: u32,
    pub min_ma: i32,
    pub max_ma: i32,
    pub sum_ma: i64,
    pub seconds: u64,
}

impl Bucket {
    pub fn mean_ma(&self) -> i32 {
        if self.samples == 0 {
            0
        } else {
            (self.sum_ma / self.samples as i64) as i32
        }
    }
}

#[derive(Default)]
pub struct Stats {
    buckets: Vec<Bucket>,
    since: Option<(Situation, u64)>,
    last_sample: Option<u64>,
}

impl Stats {
    pub const fn new() -> Stats {
        Stats { buckets: Vec::new(), since: None, last_sample: None }
    }

    /// Every tick: whether a reading is due now for `sit`.
    pub fn due(&mut self, sit: Situation, now_ms: u64) -> bool {
        if self.since.is_none_or(|(s, _)| s != sit) {
            self.since = Some((sit, now_ms));
        }
        if self.last_sample.is_some_and(|t| now_ms.saturating_sub(t) < SAMPLE_MS) {
            return false;
        }
        self.last_sample = Some(now_ms);
        self.since.is_some_and(|(_, t)| now_ms.saturating_sub(t) >= SETTLE_MS)
    }

    /// A discharge reading (charging ones are not consumption).
    pub fn add(&mut self, sit: Situation, ma: i32, seconds: u64) {
        if ma <= 0 {
            return;
        }
        if let Some(b) = self.buckets.iter_mut().find(|b| b.situation == sit) {
            b.samples += 1;
            b.min_ma = b.min_ma.min(ma);
            b.max_ma = b.max_ma.max(ma);
            b.sum_ma += ma as i64;
            b.seconds += seconds;
            return;
        }
        let b = Bucket { situation: sit, samples: 1, min_ma: ma, max_ma: ma, sum_ma: ma as i64, seconds };
        if self.buckets.len() < MAX_BUCKETS {
            self.buckets.push(b);
        } else if let Some(rare) = self.buckets.iter_mut().min_by_key(|b| b.samples) {
            *rare = b;
        }
    }

    /// Highest mean first.
    pub fn sorted(&self) -> Vec<Bucket> {
        let mut v = self.buckets.clone();
        v.sort_by_key(|b| std::cmp::Reverse(b.mean_ma()));
        v
    }

    pub fn clear(&mut self) {
        self.buckets.clear();
        self.since = None;
    }

    pub fn encode(&self) -> String {
        self.buckets
            .iter()
            .map(|b| {
                let s = b.situation;
                format!(
                    "{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}",
                    s.screen as u8,
                    s.playing as u8,
                    s.format.code(),
                    s.wifi as u8,
                    s.bluetooth as u8,
                    s.deep as u8,
                    b.samples,
                    b.min_ma,
                    b.max_ma,
                    b.sum_ma,
                    b.seconds
                )
            })
            .collect::<Vec<_>>()
            .join(";")
    }

    pub fn decode(text: &str) -> Stats {
        let mut st = Stats::new();
        for item in text.split(';') {
            let f: Vec<&str> = item.split('|').collect();
            if f.len() != 11 || st.buckets.len() >= MAX_BUCKETS {
                continue;
            }
            let flag = |s: &str| s == "1";
            let (Ok(samples), Ok(min_ma), Ok(max_ma), Ok(sum_ma), Ok(seconds)) =
                (f[6].parse(), f[7].parse(), f[8].parse(), f[9].parse(), f[10].parse())
            else {
                continue;
            };
            let situation = Situation {
                screen: flag(f[0]),
                playing: flag(f[1]),
                format: Format::from_code(f[2]),
                wifi: flag(f[3]),
                bluetooth: flag(f[4]),
                deep: flag(f[5]),
            };
            st.buckets.push(Bucket { situation, samples, min_ma, max_ma, sum_ma, seconds });
        }
        st
    }
}

static STATS: Mutex<Option<Stats>> = Mutex::new(None);

/// Beside the main configuration (a configuration value is too short).
fn file() -> Option<std::path::PathBuf> {
    let c = crate::core::config::main();
    Some(c.path()?.parent()?.join(FILE_NAME))
}

fn with<R>(f: impl FnOnce(&mut Stats) -> R) -> R {
    let mut g = STATS.lock().unwrap_or_else(|e| e.into_inner());
    let st = g.get_or_insert_with(|| Stats::decode(&file().and_then(|p| std::fs::read_to_string(p).ok()).unwrap_or_default()));
    f(st)
}

fn now_ms() -> u64 {
    static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_millis() as u64
}

/// The situation now; `screen` and `playing` as the power tick has them.
fn situation(screen: bool, playing: bool) -> Situation {
    let info = crate::audio::player::stream_info();
    Situation {
        screen,
        playing,
        format: if playing { Format::of(info.sample_rate, info.bits, info.dsd_multiple > 0) } else { Format::None },
        wifi: crate::net::wifi::enabled(),
        #[cfg(target_os = "linux")]
        bluetooth: crate::bluetooth::bluetooth::enabled(),
        #[cfg(not(target_os = "linux"))]
        bluetooth: false,
        deep: super::saver::deep(),
    }
}

/// From the power tick; nothing unless the power-saving mode is on.
pub fn tick(screen: bool, playing: bool) {
    if !super::saver::enabled() {
        return;
    }
    let sit = situation(screen, playing);
    if !with(|s| s.due(sit, now_ms())) {
        return;
    }
    #[cfg(target_os = "linux")]
    if let Some(r) = super::system::current::read() {
        with(|s| s.add(sit, r.ma, SAMPLE_MS / 1000));
    }
}

/// Highest mean first.
pub fn snapshot() -> Vec<Bucket> {
    with(|s| s.sorted())
}

pub fn reset() {
    with(|s| s.clear());
    save();
}

/// Kept across a power cycle: written at the power-off and on a reset.
pub fn save() {
    let text = {
        let g = STATS.lock().unwrap_or_else(|e| e.into_inner());
        match g.as_ref() {
            Some(s) => s.encode(),
            None => return, // never loaded: nothing changed
        }
    };
    if let Some(p) = file() {
        let _ = std::fs::write(p, text);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sit(screen: bool, playing: bool) -> Situation {
        Situation { screen, playing, format: if playing { Format::Cd } else { Format::None }, wifi: false, bluetooth: false, deep: false }
    }

    #[test]
    fn settle_sample_and_file() {
        let mut s = Stats::new();
        let dark = sit(false, true);
        assert!(!s.due(dark, 0), "just begun");
        assert!(!s.due(dark, 10_000), "too soon after the last look");
        assert!(!s.due(dark, 60_000), "not settled");
        assert!(s.due(dark, SETTLE_MS + 1000));
        s.add(dark, 60, 30);
        s.add(dark, 80, 30);
        s.add(dark, -300, 30); // charging: not consumption
        s.add(sit(true, true), 150, 30);
        let v = s.sorted();
        assert_eq!(v.len(), 2);
        assert_eq!(v[0].mean_ma(), 150);
        assert_eq!((v[1].min_ma, v[1].max_ma, v[1].mean_ma(), v[1].seconds), (60, 80, 70, 60));
        // A change starts the settling over.
        assert!(!s.due(sit(true, false), SETTLE_MS + 40_000));
    }

    #[test]
    fn round_trip_and_bad_input() {
        let mut s = Stats::new();
        s.add(Situation { screen: false, playing: true, format: Format::Dsd, wifi: true, bluetooth: false, deep: true }, 99, 30);
        s.add(sit(true, false), 120, 30);
        let back = Stats::decode(&s.encode());
        assert_eq!(back.sorted(), s.sorted());
        assert!(Stats::decode("").sorted().is_empty());
        assert_eq!(Stats::decode("1|0|x|0|0|0|2|5|6|11|60;garbage").sorted().len(), 1);
        assert_eq!(Format::of(44100, 16, false), Format::Cd);
        assert_eq!(Format::of(96000, 24, false), Format::HiRes);
        assert_eq!(Format::of(44100, 24, false), Format::HiRes);
        assert_eq!(Format::of(0, 0, false), Format::None);
    }
}
