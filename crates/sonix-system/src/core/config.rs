//! Port of `src/system/core/config.c`: the `.ini` settings stores.
//!
//! Same file format, same limits and the same truncation as the C code, so a
//! `device_config.ini` written by either build reads back identically in the
//! other. The two global stores (`main`, `ebook`) sit behind mutexes; the C
//! code had none, the callers only ever touched them from one thread.

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

/// See config.c: ~146 fixed keys counted, 384 leaves room.
pub const CONFIG_MAX_ENTRIES: usize = 384;
/// One entry per book ever opened.
pub const EBOOK_MAX_ENTRIES: usize = 512;

// Buffer sizes of the C struct, terminator included: at most N-1 bytes kept.
const SECTION_LEN: usize = 32;
const KEY_LEN: usize = 32;
const VALUE_LEN: usize = 128;

#[derive(Clone, Debug, PartialEq, Eq)]
struct Entry {
    section: String,
    key: String,
    value: String,
}

#[derive(Debug)]
pub struct ConfigStore {
    entries: Vec<Entry>,
    capacity: usize,
    path: Option<PathBuf>,
    dirty: bool,
    name: &'static str, // what the log calls it
}

/// `snprintf(buf, N, "%s", s)`: keeps at most `n - 1` bytes, cut back to a
/// UTF-8 boundary (C would cut mid-character; a valid String cannot).
fn clamp(s: &str, n: usize) -> String {
    let mut end = s.len().min(n - 1);
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_owned()
}

fn trim(s: &str) -> &str {
    s.trim_matches(|c| matches!(c, ' ' | '\t' | '\r' | '\n'))
}

use super::utils::strtoll as parse_long;

impl ConfigStore {
    pub const fn new(name: &'static str, capacity: usize) -> Self {
        Self { entries: Vec::new(), capacity, path: None, dirty: false, name }
    }

    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    pub fn is_dirty(&self) -> bool {
        self.dirty
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    fn find(&self, section: &str, key: &str) -> Option<usize> {
        self.entries.iter().position(|e| e.section == section && e.key == key)
    }

    /// Loads `path`, remembering it for `save`. False when there is no file
    /// yet: the store then starts empty, which is the defaults.
    pub fn init(&mut self, path: impl AsRef<Path>) -> bool {
        self.entries.clear();
        self.dirty = false;
        let path = path.as_ref();
        if path.as_os_str().is_empty() {
            self.path = None;
            return false;
        }
        self.path = Some(path.to_owned());

        let text = match fs::read(path) {
            Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
            Err(_) => {
                crate::log_info!("{}: {} not there yet, starting from defaults", self.name, path.display());
                return false;
            }
        };
        self.load_str(&text);
        self.dirty = false; // what was just read is by definition already on disk
        crate::log_info!("{}: loaded {} settings from {}", self.name, self.entries.len(), path.display());
        true
    }

    /// The parser of `init`, without the file.
    pub fn load_str(&mut self, text: &str) {
        let mut section = String::new();
        for line in text.lines() {
            let line = trim(line);
            if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
                continue; // blank or comment
            }
            if let Some(rest) = line.strip_prefix('[') {
                if let Some(close) = rest.find(']') {
                    section = clamp(trim(&rest[..close]), SECTION_LEN);
                }
                continue;
            }
            // Not a key/value line: ignored rather than failing the load.
            if let Some((k, v)) = line.split_once('=') {
                self.set(&section, trim(k), trim(v));
            }
        }
    }

    pub fn get<'a>(&'a self, section: &str, key: &str) -> Option<&'a str> {
        self.find(section, key).map(|i| self.entries[i].value.as_str())
    }

    pub fn get_or<'a>(&'a self, section: &str, key: &str, fallback: &'a str) -> &'a str {
        self.get(section, key).unwrap_or(fallback)
    }

    pub fn get_int(&self, section: &str, key: &str, fallback: i64) -> i64 {
        self.get(section, key).and_then(parse_long).unwrap_or(fallback)
    }

    pub fn get_bool(&self, section: &str, key: &str, fallback: bool) -> bool {
        match self.get(section, key).and_then(|v| v.bytes().next()) {
            Some(c) => matches!(c, b'1' | b't' | b'T' | b'y' | b'Y'),
            None => fallback,
        }
    }

    pub fn set(&mut self, section: &str, key: &str, value: &str) {
        if let Some(i) = self.find(section, key) {
            let value = clamp(value, VALUE_LEN);
            if self.entries[i].value != value {
                self.entries[i].value = value;
                self.dirty = true;
            }
            return;
        }
        if self.entries.len() >= self.capacity {
            crate::log_err!("{}: no room for {}/{}", self.name, section, key);
            return;
        }
        self.entries.push(Entry {
            section: clamp(section, SECTION_LEN),
            key: clamp(key, KEY_LEN),
            value: clamp(value, VALUE_LEN),
        });
        self.dirty = true;
    }

    pub fn set_int(&mut self, section: &str, key: &str, value: i64) {
        self.set(section, key, &value.to_string());
    }

    pub fn set_bool(&mut self, section: &str, key: &str, value: bool) {
        self.set(section, key, if value { "1" } else { "0" });
    }

    /// Moves a whole section into `to`, leaving nothing behind. Returns how
    /// many entries moved.
    pub fn move_section(&mut self, to: &mut ConfigStore, section: &str) -> usize {
        let before = self.entries.len();
        let mut moved = Vec::new();
        self.entries.retain(|e| {
            let hit = e.section == section;
            if hit {
                moved.push((e.key.clone(), e.value.clone()));
            }
            !hit
        });
        for (k, v) in &moved {
            to.set(section, k, v);
        }
        if self.entries.len() != before {
            self.dirty = true;
        }
        moved.len()
    }

    /// The file `save` writes: sections in order of first appearance.
    pub fn to_ini(&self) -> String {
        let mut out = String::from("# sonix_player settings. Rewritten by the player; hand edits are read back.\n");
        let mut seen: Vec<&str> = Vec::new();
        for e in &self.entries {
            if seen.contains(&e.section.as_str()) {
                continue;
            }
            seen.push(&e.section);
            out.push_str(&format!("\n[{}]\n", e.section));
            for f in self.entries.iter().filter(|f| f.section == e.section) {
                out.push_str(&format!("{} = {}\n", f.key, f.value));
            }
        }
        out
    }

    /// Writes beside the file and renames over it, so a power cut leaves the
    /// old settings or the new ones, never half a file. Nothing to do (no
    /// path, nothing changed) counts as success.
    pub fn save(&mut self) -> bool {
        let Some(path) = self.path.clone() else { return true };
        if !self.dirty {
            return true;
        }
        let mut temp = path.clone().into_os_string();
        temp.push(".tmp");
        let temp = PathBuf::from(temp);

        let write = || -> io::Result<()> {
            let mut f = fs::File::create(&temp)?;
            f.write_all(self.to_ini().as_bytes())?;
            f.flush()
        };
        if write().is_err() {
            crate::log_err!("{}: cannot write {}: keeping settings in memory only", self.name, temp.display());
            let _ = fs::remove_file(&temp);
            return false;
        }
        if fs::rename(&temp, &path).is_err() {
            let _ = fs::remove_file(&temp);
            crate::log_err!("{}: could not replace {}", self.name, path.display());
            return false;
        }
        self.dirty = false;
        true
    }
}

static MAIN: Mutex<ConfigStore> = Mutex::new(ConfigStore::new("config", CONFIG_MAX_ENTRIES));
static EBOOK: Mutex<ConfigStore> = Mutex::new(ConfigStore::new("ebook config", EBOOK_MAX_ENTRIES));

fn lock(m: &'static Mutex<ConfigStore>) -> MutexGuard<'static, ConfigStore> {
    // A panic elsewhere must not take the settings with it.
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// `config_main_store()`: the player's settings.
pub fn main() -> MutexGuard<'static, ConfigStore> {
    lock(&MAIN)
}

/// `config_ebook_store()`: the reader's per-book state.
pub fn ebook() -> MutexGuard<'static, ConfigStore> {
    lock(&EBOOK)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_like_the_c_reader() {
        let mut s = ConfigStore::new("t", 16);
        s.load_str("# c\n; c\n\n[ audio ]\n volume = 42 \nnoequals\n[keys]\nbutton_play=next\n");
        assert_eq!(s.get("audio", "volume"), Some("42"));
        assert_eq!(s.get("keys", "button_play"), Some("next"));
        assert_eq!(s.len(), 2);
    }

    #[test]
    fn ints_follow_strtol() {
        let mut s = ConfigStore::new("t", 16);
        for (k, v) in [("a", " -12x"), ("b", "x1"), ("c", ""), ("d", "+7")] {
            s.set("s", k, v);
        }
        assert_eq!(s.get_int("s", "a", 0), -12);
        assert_eq!(s.get_int("s", "b", 5), 5);
        assert_eq!(s.get_int("s", "c", 5), 5);
        assert_eq!(s.get_int("s", "d", 0), 7);
        assert_eq!(s.get_int("s", "missing", 9), 9);
    }

    #[test]
    fn bools_and_dirty_tracking() {
        let mut s = ConfigStore::new("t", 16);
        s.set_bool("s", "on", true);
        assert!(s.is_dirty());
        assert!(s.get_bool("s", "on", false));
        s.set("s", "y", "yes");
        assert!(s.get_bool("s", "y", false));
        s.set("s", "n", "no");
        assert!(!s.get_bool("s", "n", true));
        assert!(s.get_bool("s", "missing", true));
    }

    #[test]
    fn full_table_drops_new_keys_but_updates_old() {
        let mut s = ConfigStore::new("t", 1);
        s.set("s", "a", "1");
        s.set("s", "b", "2");
        assert_eq!(s.get("s", "b"), None);
        s.set("s", "a", "3");
        assert_eq!(s.get("s", "a"), Some("3"));
    }

    #[test]
    fn truncates_like_snprintf() {
        let mut s = ConfigStore::new("t", 4);
        let long = "v".repeat(200);
        s.set("s", "k", &long);
        assert_eq!(s.get("s", "k").unwrap().len(), VALUE_LEN - 1);
        s.set("s", &"k".repeat(40), "x");
        assert_eq!(s.get("s", &"k".repeat(KEY_LEN - 1)), Some("x"));
    }

    #[test]
    fn ini_groups_sections_in_first_seen_order() {
        let mut s = ConfigStore::new("t", 8);
        s.set("b", "1", "x");
        s.set("a", "2", "y");
        s.set("b", "3", "z");
        let ini = s.to_ini();
        assert!(ini.ends_with("\n[b]\n1 = x\n3 = z\n\n[a]\n2 = y\n"), "{ini}");
        let mut r = ConfigStore::new("t", 8);
        r.load_str(&ini);
        assert_eq!(r.to_ini(), ini);
    }

    #[test]
    fn move_section() {
        let mut a = ConfigStore::new("a", 8);
        let mut b = ConfigStore::new("b", 8);
        a.set("ebook", "x", "1");
        a.set("keep", "y", "2");
        a.set("ebook", "z", "3");
        assert_eq!(a.move_section(&mut b, "ebook"), 2);
        assert_eq!(a.len(), 1);
        assert_eq!(b.get("ebook", "z"), Some("3"));
    }

    #[test]
    fn save_and_reload() {
        let dir = std::env::temp_dir().join(format!("sonix-cfg-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("device_config.ini");
        let mut s = ConfigStore::new("t", 8);
        assert!(!s.init(&path));
        s.set_int("audio", "volume", 30);
        assert!(s.save());
        assert!(!s.is_dirty());
        let mut r = ConfigStore::new("t", 8);
        assert!(r.init(&path));
        assert_eq!(r.get_int("audio", "volume", 0), 30);
        fs::remove_dir_all(&dir).unwrap();
    }
}
