//! Port of `src/system/core/lang.c`: the interface in more than one language.
//!
//! One flat UTF-8 INI per language in `<SONIX_RESOURCE_DIR>/language`, split
//! at the FIRST '=' (`tag = translation`). The keys are tags from the source.
//! A tag the chosen language does not have yet is shown in English, from a
//! copy of `assets/language/English.ini` built into the binary: the files on
//! the card can be older than the binary (they ship apart from it), and a
//! new feature's texts would otherwise show as bare tags. Only a tag missing
//! from English too shows as itself, deliberately ugly.
//!
//! The re-labelling of what is already on screen walks LVGL's object tree and
//! belongs to the GUI port: here it is a hook ([`set_relabel_hook`]) that is
//! handed the table being left and the one being entered, plus
//! [`Table::convert`] which does the per-text work.

use std::collections::HashMap as StdHashMap;
use std::hash::{BuildHasherDefault, DefaultHasher};

/// A fixed-seed hasher: RandomState seeds itself with getrandom (GLIBC_2.25),
/// which the R1's glibc 2.22 does not have.
type HashMap<K, V> = StdHashMap<K, V, BuildHasherDefault<DefaultHasher>>;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, RwLock};

use super::config;
use super::respath::SONIX_RESOURCE_DIR;

/// The language of the first boot, until someone chooses.
pub const FIRST_BOOT: &str = "English";
const FALLBACK: &str = "Italiano";
const MAX_ENTRIES: usize = 2048;
const MAX_LISTED: usize = 16;

/// The English texts of this build, for tags the loaded file lacks.
static BUILTIN_ENGLISH: &str = include_str!("../../../../assets/language/English.ini");

/// [`BUILTIN_ENGLISH`], parsed on first use.
pub fn builtin_english() -> &'static Table {
    static T: std::sync::OnceLock<Table> = std::sync::OnceLock::new();
    T.get_or_init(|| Table::parse(BUILTIN_ENGLISH))
}

pub fn default_dir() -> PathBuf {
    Path::new(SONIX_RESOURCE_DIR).join("language")
}

/// One language: entries in file order, indexed both ways.
#[derive(Debug, Default)]
pub struct Table {
    entries: Vec<(String, String)>,
    by_key: HashMap<String, usize>,   // a later duplicate wins, as the C hash chain did
    by_value: HashMap<String, usize>, // the earliest entry wins (nearest the top of the file)
}

fn trim(s: &str) -> &str {
    s.trim_matches(|c| matches!(c, ' ' | '\t' | '\r' | '\n'))
}

/// `\n`, `\t`, and a backslash before anything else is that character.
fn unescape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut it = s.chars();
    while let Some(c) = it.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match it.next() {
            Some('n') => out.push('\n'),
            Some('t') => out.push('\t'),
            Some(o) => out.push(o),
            None => out.push('\\'),
        }
    }
    out
}

impl Table {
    pub fn parse(text: &str) -> Self {
        let mut t = Table::default();
        for line in text.lines() {
            let s = trim(line);
            if s.is_empty() || s.starts_with(['#', ';', '[']) {
                continue;
            }
            if let Some((k, v)) = s.split_once('=') {
                t.add(unescape(trim(k)), unescape(trim(v)));
            }
        }
        t
    }

    pub fn load(path: impl AsRef<Path>) -> Option<Self> {
        let bytes = fs::read(path).ok()?;
        Some(Self::parse(&String::from_utf8_lossy(&bytes)))
    }

    fn add(&mut self, key: String, value: String) {
        // An empty translation means "not done yet", not "show nothing".
        if self.entries.len() >= MAX_ENTRIES || key.is_empty() || value.is_empty() {
            return;
        }
        let i = self.entries.len();
        self.by_key.insert(key.clone(), i);
        self.by_value.entry(value.clone()).or_insert(i);
        self.entries.push((key, value));
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn find(&self, key: &str) -> Option<&str> {
        self.by_key.get(key).map(|&i| self.entries[i].1.as_str())
    }

    /// The tag behind a translation, for re-labelling what is on screen.
    pub fn find_by_value(&self, value: &str) -> Option<&str> {
        self.by_value.get(value).map(|&i| self.entries[i].0.as_str())
    }

    /// What a text shown in language `from` becomes in `to`: recognised as a
    /// translation in `from` (or the built-in English standing in for it) or
    /// as a bare tag; anything else (a song title) comes back unchanged. A tag
    /// `to` lacks becomes the built-in English, as [`Lang::tr`] would show it.
    pub fn convert<'a>(from: &'a Table, to: &'a Table, shown: &'a str) -> &'a str {
        let en = builtin_english();
        let key = from.find_by_value(shown).or_else(|| en.find_by_value(shown)).unwrap_or(shown);
        to.find(key).or_else(|| en.find(key)).unwrap_or(key)
    }
}

/// The header line `[Language: English]`: the name the file gives itself.
fn declared_name(path: &Path) -> Option<String> {
    let text = fs::read(path).ok()?;
    let text = String::from_utf8_lossy(&text);
    text.lines().find_map(|line| {
        let s = trim(line).strip_prefix('[')?;
        let s = &s[..s.find(']')?];
        if !s.get(..8)?.eq_ignore_ascii_case("language") {
            return None;
        }
        let v = trim(&s[s.find(':')? + 1..]);
        (!v.is_empty()).then(|| v.to_owned())
    })
}

/// `#Uxxxx` (four hex digits) decoded, as in `Fran#U00e7ais`.
fn decode_hash_u(name: &str) -> String {
    let mut out = String::new();
    let mut rest = name;
    while !rest.is_empty() {
        let b = rest.as_bytes();
        if b.len() >= 6 && b[0] == b'#' && (b[1] == b'U' || b[1] == b'u') && b[2..6].iter().all(u8::is_ascii_hexdigit) {
            if let Some(c) = u32::from_str_radix(&rest[2..6], 16).ok().and_then(char::from_u32) {
                out.push(c);
                rest = &rest[6..];
                continue;
            }
        }
        let c = rest.chars().next().unwrap();
        out.push(c);
        rest = &rest[c.len_utf8()..];
    }
    out
}

/// The loaded language and where the files are.
#[derive(Debug)]
pub struct Lang {
    dir: PathBuf,
    current: String,
    table: Table,
}

impl Lang {
    fn path_for(&self, name: &str) -> PathBuf {
        self.dir.join(format!("{name}.ini"))
    }

    /// Loads `chosen` (or [`FIRST_BOOT`] when nobody has chosen) from `dir`,
    /// falling back to Italiano. Missing files are not an error: the tags show.
    pub fn new(dir: impl Into<PathBuf>, chosen: Option<&str>) -> Self {
        let mut l = Lang { dir: dir.into(), current: chosen.unwrap_or(FIRST_BOOT).to_owned(), table: Table::default() };
        let path = l.path_for(&l.current);
        if let Some(t) = Table::load(&path) {
            crate::log_info!("lang: {}, {} texts from {}", l.current, t.len(), path.display());
            l.table = t;
        } else {
            crate::log_err!("lang: no {}.ini in {}: THE TAGS WILL SHOW. Install the language files.", l.current, l.dir.display());
            if l.current != FALLBACK {
                if let Some(t) = Table::load(l.path_for(FALLBACK)) {
                    crate::log_info!("lang: falling back to {FALLBACK}, {} texts", t.len());
                    l.current = FALLBACK.to_owned();
                    l.table = t;
                }
            }
        }
        l
    }

    /// `tr`: the translation, else the built-in English, else the text itself.
    pub fn tr<'a>(&'a self, text: &'a str) -> &'a str {
        self.table.find(text).or_else(|| builtin_english().find(text)).unwrap_or(text)
    }

    pub fn current(&self) -> &str {
        &self.current
    }

    pub fn table(&self) -> &Table {
        &self.table
    }

    /// The `.ini` files in the directory (at most 16), one per declared
    /// language: `Francais.ini` and `Fran#U00e7ais.ini` count once.
    /// Sorted by the library collation (file name), with a byte tie-break so
    /// equal-folded spellings keep a fixed order.
    pub fn list(&self) -> Vec<String> {
        let Ok(rd) = fs::read_dir(&self.dir) else { return Vec::new() };
        let mut names: Vec<String> = Vec::new();
        let mut labels: Vec<String> = Vec::new();
        for e in rd.flatten() {
            let file = e.file_name();
            let Some(name) = file.to_str().and_then(|f| f.strip_suffix(".ini")) else { continue };
            if name.is_empty() || name.len() >= 64 || names.len() >= MAX_LISTED {
                continue;
            }
            let label = declared_name(&e.path()).unwrap_or_else(|| name.to_owned());
            if !labels.contains(&label) {
                labels.push(label);
                names.push(name.to_owned());
            }
        }
        names.sort_by(|a, b| {
            crate::library::library::collate::compare(a.as_bytes(), b.as_bytes())
                .then_with(|| a.as_bytes().cmp(b.as_bytes()))
        });
        names
    }

    /// A language's name as it is spelled: the file's own header, else the
    /// file name with `#Uxxxx` decoded.
    pub fn display_name(&self, name: &str) -> String {
        declared_name(&self.path_for(name)).unwrap_or_else(|| decode_hash_u(name))
    }

    /// Loads another language. `Ok(old table)` on success (for re-labelling),
    /// `Err(())` when the file cannot be read and nothing changed. The same
    /// language again is a no-op success with `None`.
    #[allow(clippy::result_unit_err)]
    pub fn switch(&mut self, name: &str) -> Result<Option<Table>, ()> {
        if name.is_empty() || name == self.current {
            return Ok(None);
        }
        let path = self.path_for(name);
        let Some(next) = Table::load(&path) else {
            crate::log_err!("lang: {} not readable", path.display());
            return Err(());
        };
        self.current = name.to_owned();
        crate::log_info!("lang: switched to {name} ({} texts)", next.len());
        Ok(Some(std::mem::replace(&mut self.table, next)))
    }
}

// ---------------------------------------------------------------------------
// The player's one language, as the C module's globals.
// ---------------------------------------------------------------------------

static LANG: RwLock<Option<Lang>> = RwLock::new(None);
type RelabelHook = fn(from: &Table, to: &Table);
static RELABEL: Mutex<Option<RelabelHook>> = Mutex::new(None);

/// `lang_init`: reads the language named in `[ui] language` from `dir`
/// (default [`default_dir`]).
pub fn init(dir: Option<&Path>) {
    let chosen = config::main().get("ui", "language").map(str::to_owned);
    let l = Lang::new(dir.map_or_else(default_dir, Path::to_path_buf), chosen.as_deref());
    *LANG.write().unwrap_or_else(|e| e.into_inner()) = Some(l);
}

/// Runs `f` with the loaded language (or `None` before [`init`]).
pub fn with<R>(f: impl FnOnce(Option<&Lang>) -> R) -> R {
    f(LANG.read().unwrap_or_else(|e| e.into_inner()).as_ref())
}

/// `tr`: the translation of `text`, or `text` itself.
pub fn tr(text: &str) -> String {
    with(|l| l.map_or(text, |l| l.tr(text)).to_owned())
}

/// A translated printf-style message (the C code passes `tr(key)` as a
/// format): each `%s`, `%d`, `%u`, `%i` or `%ld` takes the next argument in
/// order, `%%` is a percent sign. Translations carry nothing fancier.
pub fn trf(text: &str, args: &[&dyn std::fmt::Display]) -> String {
    let t = tr(text);
    let mut out = String::with_capacity(t.len() + 16);
    let mut args = args.iter();
    let mut chars = t.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '%' {
            out.push(c);
            continue;
        }
        if chars.peek() == Some(&'l') {
            chars.next();
        }
        match chars.next() {
            Some('%') => out.push('%'),
            Some('s' | 'd' | 'u' | 'i') => {
                if let Some(a) = args.next() {
                    out += &a.to_string();
                }
            }
            Some(other) => {
                out.push('%');
                out.push(other);
            }
            None => out.push('%'),
        }
    }
    out
}

#[cfg(test)]
#[test]
fn trf_fills_printf_slots() {
    assert_eq!(trf("no %s on %d (100%%)", &[&"card", &3]), "no card on 3 (100%)");
    assert_eq!(trf("%ld left", &[&7i64]), "7 left");
}

/// `lang_current`.
pub fn current() -> String {
    with(|l| l.map_or(FIRST_BOOT, Lang::current).to_owned())
}

/// The GUI registers how to re-label what is already on screen.
pub fn set_relabel_hook(hook: RelabelHook) {
    *RELABEL.lock().unwrap_or_else(|e| e.into_inner()) = Some(hook);
}

/// `lang_set`: loads another language, re-labels the screen, saves the
/// choice. False when the file could not be read (nothing changed).
pub fn set(name: &str) -> bool {
    let mut guard = LANG.write().unwrap_or_else(|e| e.into_inner());
    let Some(l) = guard.as_mut() else { return false };
    match l.switch(name) {
        Err(()) => false,
        Ok(None) => true,
        Ok(Some(old)) => {
            if let Some(hook) = *RELABEL.lock().unwrap_or_else(|e| e.into_inner()) {
                hook(&old, l.table());
            }
            let current = l.current().to_owned();
            drop(guard);
            let mut cfg = config::main();
            cfg.set("ui", "language", &current);
            cfg.save();
            true
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const IT: &str = "[Language: Italiano]\n[testi]\npower = Alimentazione\ndup = primo\ndup = secondo\nempty =\n\
                      multi = a\\nb \\\\ c\nformula = x = y\nsame1 = Album\nsame2 = Album\n";

    #[test]
    fn parses_and_finds() {
        let t = Table::parse(IT);
        assert_eq!(t.find("power"), Some("Alimentazione"));
        assert_eq!(t.find("dup"), Some("secondo")); // later wins, as in C
        assert_eq!(t.find("empty"), None);
        assert_eq!(t.find("multi"), Some("a\nb \\ c"));
        assert_eq!(t.find("formula"), Some("x = y"));
        assert_eq!(t.find_by_value("Album"), Some("same1")); // earliest wins
    }

    #[test]
    fn converts_between_languages() {
        let it = Table::parse("power = Alimentazione\n");
        let en = Table::parse("power = Power\n");
        assert_eq!(Table::convert(&it, &en, "Alimentazione"), "Power");
        assert_eq!(Table::convert(&it, &en, "power"), "Power"); // a bare tag
        assert_eq!(Table::convert(&it, &en, "My Song"), "My Song");
    }

    #[test]
    fn hash_u_names() {
        assert_eq!(decode_hash_u("Fran#U00e7ais"), "Français");
        assert_eq!(decode_hash_u("Espa#u00F1ol"), "Español");
        assert_eq!(decode_hash_u("#U00"), "#U00");
        assert_eq!(decode_hash_u("#UD800x"), "#UD800x"); // a lone surrogate stays undecoded
    }

    #[test]
    fn files_list_and_switch() {
        let dir = std::env::temp_dir().join(format!("sonix-lang-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("Italiano.ini"), IT).unwrap();
        fs::write(dir.join("English.ini"), "[Language: English]\npower = Power\n").unwrap();
        fs::write(dir.join("Francais.ini"), "[Language: Français]\n").unwrap();
        fs::write(dir.join("Fran#U00e7ais.ini"), "[Language: Français]\n").unwrap();
        fs::write(dir.join("Espa#U00f1ol.ini"), "").unwrap();
        fs::write(dir.join("notes.txt"), "").unwrap();

        let mut l = Lang::new(&dir, Some("Deutsch")); // missing: falls back
        assert_eq!(l.current(), "Italiano");
        assert_eq!(l.tr("power"), "Alimentazione");
        assert_eq!(l.tr("nope"), "nope");
        // A tag the file lacks comes from the English built into the binary.
        assert_eq!(l.tr("language"), "Language");
        assert_eq!(Table::convert(l.table(), l.table(), "Language"), "Language");

        let mut list = l.list();
        list.sort();
        assert_eq!(list.len(), 4, "{list:?}"); // the two French files count once
        assert_eq!(l.display_name("Espa#U00f1ol"), "Español");
        assert_eq!(l.display_name("English"), "English");

        assert!(l.switch("Klingon").is_err());
        assert_eq!(l.current(), "Italiano");
        let old = l.switch("English").unwrap().unwrap();
        assert_eq!(Table::convert(&old, l.table(), "Alimentazione"), "Power");
        assert!(l.switch("English").unwrap().is_none());
        fs::remove_dir_all(&dir).unwrap();
    }
}
