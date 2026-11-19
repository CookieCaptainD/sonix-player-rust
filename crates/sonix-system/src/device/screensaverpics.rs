//! `src/system/device/screensaverpics.c`: the Screensaver folder on the card
//! -- which of its pictures this screen can show (baseline JPEG, no larger
//! than the screen, portrait), judged from the headers alone, and one at
//! random.

use crate::library::jpeginfo;
use std::sync::Mutex;

const IMAGES_DIR_NAME: &str = "Screensaver";
/// Unusable draws before giving up; each costs one header read.
const PICK_TRIES: usize = 8;

static CARD_ROOT: Mutex<String> = Mutex::new(String::new());

/// Where the card is mounted; "" leaves the folder unreachable.
pub fn set_root(root: Option<&str>) {
    *CARD_ROOT.lock().unwrap_or_else(|e| e.into_inner()) = root.unwrap_or("").to_string();
}

/// The folder, or "" without a card.
pub fn dir() -> String {
    let root = CARD_ROOT.lock().unwrap_or_else(|e| e.into_inner()).clone();
    if root.is_empty() {
        String::new()
    } else {
        format!("{root}/{IMAGES_DIR_NAME}")
    }
}

pub fn usable(dir: &str, name: &str, max_w: i32, max_h: i32) -> bool {
    !dir.is_empty()
        && jpeginfo::has_extension(name)
        && jpeginfo::read(&format!("{dir}/{name}"))
            .is_some_and(|i| !i.progressive && i.width <= max_w && i.height <= max_h && i.height >= i.width)
}

fn names(dir: &str) -> Vec<String> {
    std::fs::read_dir(dir)
        .map(|d| d.flatten().filter_map(|e| e.file_name().into_string().ok()).collect())
        .unwrap_or_default()
}

/// At least one; stops at the first.
pub fn any(max_w: i32, max_h: i32) -> bool {
    let d = dir();
    !d.is_empty() && names(&d).iter().any(|n| usable(&d, n, max_w, max_h))
}

/// A small 32-bit xorshift seeded from the clock (mips32 has no 64-bit
/// atomics): the sequence has to vary, not be unpredictable.
fn rand_below(n: usize) -> usize {
    use std::sync::atomic::{AtomicU32, Ordering::Relaxed};
    static STATE: AtomicU32 = AtomicU32::new(0);
    let mut x = STATE.load(Relaxed);
    if x == 0 {
        x = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(1, |d| d.subsec_nanos()) | 1;
    }
    x ^= x << 13;
    x ^= x >> 17;
    x ^= x << 5;
    STATE.store(x, Relaxed);
    (x % n as u32) as usize
}

/// One name uniformly in a single pass (the nth candidate replaces the held
/// one with probability 1/n), leaving out `avoid` and what was tried.
fn sample(names: &[String], avoid: Option<&str>, tried: &[String]) -> Option<String> {
    let mut seen = 0;
    let mut pick = None;
    for n in names {
        if !jpeginfo::has_extension(n) || avoid == Some(n.as_str()) || tried.contains(n) {
            continue;
        }
        seen += 1;
        if rand_below(seen) == 0 {
            pick = Some(n.clone());
        }
    }
    pick
}

/// One picture at random as a full path, avoiding `current` (a path or a
/// bare name) while anything else will do; the current one as a last resort.
pub fn pick(current: Option<&str>, max_w: i32, max_h: i32) -> Option<String> {
    let d = dir();
    if d.is_empty() {
        return None;
    }
    let shown = current.filter(|c| !c.is_empty()).map(|c| c.rsplit('/').next().unwrap_or(c));
    let mut tried = Vec::new();
    while tried.len() < PICK_TRIES {
        // Read afresh each time, as the C walks the folder per draw.
        let Some(name) = sample(&names(&d), shown, &tried) else { break };
        if usable(&d, &name, max_w, max_h) {
            return Some(format!("{d}/{name}"));
        }
        tried.push(name);
    }
    shown.filter(|s| usable(&d, s, max_w, max_h)).map(|s| format!("{d}/{s}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sampling_skips() {
        let names: Vec<String> = ["a.jpg", "b.png", "c.JPEG"].iter().map(|s| s.to_string()).collect();
        for _ in 0..20 {
            assert_eq!(sample(&names, Some("a.jpg"), &[]).as_deref(), Some("c.JPEG"));
        }
        assert_eq!(sample(&names, Some("a.jpg"), &["c.JPEG".into()]), None);
    }
}
