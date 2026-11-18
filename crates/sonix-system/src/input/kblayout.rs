//! Port of `src/system/input/kblayout.c`: the alphabets of the on-screen
//! keyboard, the held-key variants, the nine-key keypad, and which layouts
//! the user has put within reach.
//!
//! Differences from C: letters are `char`s (every letter is one code point),
//! not strings in rotating static buffers; and the two lists are a value
//! ([`LayoutLists`]) that takes the config and the interface language as
//! arguments instead of reaching for globals, so it is testable without
//! `lang`. `kblayout_language_changed` becomes "load again unless
//! [`LayoutLists::has_saved_choice`]".

use crate::core::config::ConfigStore;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Layout {
    English = 0,
    Italian,
    German,
    Spanish,
    French,
    Russian,
    Dutch,
    Polish,
    Portuguese,
    Czech,
    Japanese,
}

pub const ROWS: usize = 3;
pub const T9_KEYS: usize = 9;
/// The most letter keys any layout has (Russian: 12 + 11 + 9).
pub const MAX_KEYS: usize = 32;
pub const MAX_VARIANTS: usize = 9;

struct Info {
    name: &'static str,
    lower: [&'static str; ROWS],
    upper: [&'static str; ROWS],
    t9_lower: [&'static str; T9_KEYS],
    t9_upper: [&'static str; T9_KEYS],
    language: &'static str, // the interface language whose default this is
    key: &'static str,      // the config file keeps names, not indices
}

const LATIN_LOWER: [&str; ROWS] = ["qwertyuiop", "asdfghjkl", "zxcvbnm"];
const LATIN_UPPER: [&str; ROWS] = ["QWERTYUIOP", "ASDFGHJKL", "ZXCVBNM"];
/// The plain Latin keypad; key 0 is punctuation, the same everywhere.
const T9_LATIN_LOWER: [&str; T9_KEYS] = [".,?!'", "abc", "def", "ghi", "jkl", "mno", "pqrs", "tuv", "wxyz"];
const T9_LATIN_UPPER: [&str; T9_KEYS] = [".,?!'", "ABC", "DEF", "GHI", "JKL", "MNO", "PQRS", "TUV", "WXYZ"];

const INFO: [Info; Layout::COUNT] = [
    Info { name: "English", lower: LATIN_LOWER, upper: LATIN_UPPER, t9_lower: T9_LATIN_LOWER, t9_upper: T9_LATIN_UPPER, language: "English", key: "english" },
    // An Italian phone keyboard has no accented vowels on the rows either.
    Info { name: "Italiano", lower: LATIN_LOWER, upper: LATIN_UPPER, t9_lower: T9_LATIN_LOWER, t9_upper: T9_LATIN_UPPER, language: "Italiano", key: "italian" },
    // QWERTZ with the umlauts where a German keyboard has them; the keypad
    // puts them on their base letters' keys.
    Info {
        name: "Deutsch",
        lower: ["qwertzuiopü", "asdfghjklöä", "yxcvbnm"],
        upper: ["QWERTZUIOPÜ", "ASDFGHJKLÖÄ", "YXCVBNM"],
        t9_lower: [".,?!'", "abcä", "def", "ghi", "jkl", "mnoö", "pqrsß", "tuvü", "wxyz"],
        t9_upper: [".,?!'", "ABCÄ", "DEF", "GHI", "JKL", "MNOÖ", "PQRSß", "TUVÜ", "WXYZ"],
        language: "Deutsch",
        key: "german",
    },
    Info {
        name: "Español",
        lower: ["qwertyuiop", "asdfghjklñ", "zxcvbnm"],
        upper: ["QWERTYUIOP", "ASDFGHJKLÑ", "ZXCVBNM"],
        t9_lower: [".,?!'", "abc", "def", "ghi", "jkl", "mnoñ", "pqrs", "tuv", "wxyz"],
        t9_upper: [".,?!'", "ABC", "DEF", "GHI", "JKL", "MNOÑ", "PQRS", "TUV", "WXYZ"],
        language: "Español",
        key: "spanish",
    },
    Info {
        name: "Français",
        lower: ["azertyuiop", "qsdfghjklm", "wxcvbn"],
        upper: ["AZERTYUIOP", "QSDFGHJKLM", "WXCVBN"],
        t9_lower: T9_LATIN_LOWER,
        t9_upper: T9_LATIN_UPPER,
        language: "Français",
        key: "french",
    },
    // ЙЦУКЕН; the keypad shares the 32 letters four to a key, alphabetically.
    Info {
        name: "Русский",
        lower: ["йцукенгшщзхъ", "фывапролджэ", "ячсмитьбю"],
        upper: ["ЙЦУКЕНГШЩЗХЪ", "ФЫВАПРОЛДЖЭ", "ЯЧСМИТЬБЮ"],
        t9_lower: [".,?!'", "абвг", "дежз", "ийкл", "мноп", "рсту", "фхцч", "шщъы", "ьэюя"],
        t9_upper: [".,?!'", "АБВГ", "ДЕЖЗ", "ИЙКЛ", "МНОП", "РСТУ", "ФХЦЧ", "ШЩЪЫ", "ЬЭЮЯ"],
        language: "Russian",
        key: "russian",
    },
    Info { name: "Nederlands", lower: LATIN_LOWER, upper: LATIN_UPPER, t9_lower: T9_LATIN_LOWER, t9_upper: T9_LATIN_UPPER, language: "Nederlands", key: "dutch" },
    // QWERTY, diacritics by holding the base letter; on the keypad, on the
    // base letter's key.
    Info {
        name: "Polski",
        lower: LATIN_LOWER,
        upper: LATIN_UPPER,
        t9_lower: [".,?!'", "abcąć", "defę", "ghi", "jklł", "mnońó", "pqrsś", "tuv", "wxyzźż"],
        t9_upper: [".,?!'", "ABCĄĆ", "DEFĘ", "GHI", "JKLŁ", "MNOŃÓ", "PQRSŚ", "TUV", "WXYZŹŻ"],
        language: "Polski",
        key: "polish",
    },
    // ABNT2: the ç has its own key after L.
    Info {
        name: "Português",
        lower: ["qwertyuiop", "asdfghjklç", "zxcvbnm"],
        upper: ["QWERTYUIOP", "ASDFGHJKLÇ", "ZXCVBNM"],
        t9_lower: [".,?!'", "abcç", "def", "ghi", "jkl", "mno", "pqrs", "tuv", "wxyz"],
        t9_upper: [".,?!'", "ABCÇ", "DEF", "GHI", "JKL", "MNO", "PQRS", "TUV", "WXYZ"],
        language: "Português BR",
        key: "portuguese",
    },
    Info {
        name: "Čeština",
        lower: ["qwertzuiop", "asdfghjkl", "yxcvbnm"],
        upper: ["QWERTZUIOP", "ASDFGHJKL", "YXCVBNM"],
        t9_lower: [".,?!'", "abcáč", "defďéě", "ghií", "jkl", "mnoňó", "pqrsřš", "tuvťúů", "wxyzýž"],
        t9_upper: [".,?!'", "ABCÁČ", "DEFĎÉĚ", "GHIÍ", "JKL", "MNOŇÓ", "PQRSŘŠ", "TUVŤÚŮ", "WXYZÝŽ"],
        language: "Čeština",
        key: "czech",
    },
    // Kana are typed as romaji through the Latin rows (and via kana.rs); the
    // "-" is the long-vowel mark there, "_" with shift.
    Info {
        name: "日本語",
        lower: ["qwertyuiop", "asdfghjkl", "zxcvbnm-"],
        upper: ["QWERTYUIOP", "ASDFGHJKL", "ZXCVBNM_"],
        t9_lower: T9_LATIN_LOWER,
        t9_upper: T9_LATIN_UPPER,
        language: "Japanese",
        key: "japanese",
    },
];

/// What a held key offers, the same on every Latin layout.
const VARIANTS: &[(char, &str)] = &[
    ('a', "àáâäæãåāą"), ('A', "ÀÁÂÄÆÃÅĀĄ"),
    ('c', "çćč"), ('C', "ÇĆČ"),
    ('d', "ď"), ('D', "Ď"),
    ('e', "èéêëēėęě"), ('E', "ÈÉÊËĒĖĘĚ"),
    ('i', "ìíîïīį"), ('I', "ÌÍÎÏĪĮ"),
    ('l', "ł"), ('L', "Ł"),
    ('n', "ñńň"), ('N', "ÑŃŇ"),
    ('o', "òóôöõøōœ"), ('O', "ÒÓÔÖÕØŌŒ"),
    ('r', "ř"), ('R', "Ř"),
    ('s', "ßśš"), ('S', "ŚŠ"),
    ('t', "ť"), ('T', "Ť"),
    ('u', "ùúûüūů"), ('U', "ÙÚÛÜŪŮ"),
    ('y', "ÿý"), ('Y', "ŸÝ"),
    ('z', "žźż"), ('Z', "ŽŹŻ"),
    ('е', "ё"), ('Е', "Ё"),
];

impl Layout {
    pub const COUNT: usize = 11;
    pub const ALL: [Layout; Self::COUNT] = [
        Self::English, Self::Italian, Self::German, Self::Spanish, Self::French, Self::Russian,
        Self::Dutch, Self::Polish, Self::Portuguese, Self::Czech, Self::Japanese,
    ];

    fn info(self) -> &'static Info {
        &INFO[self as usize]
    }

    /// Named in its own language, not a translation tag.
    pub fn name(self) -> &'static str {
        self.info().name
    }

    /// The config name ("german").
    pub fn key(self) -> &'static str {
        self.info().key
    }

    pub fn from_key(key: &str) -> Option<Layout> {
        Self::ALL.into_iter().find(|l| l.key() == key)
    }

    /// The layout an interface language types in; English otherwise.
    pub fn for_language(language: &str) -> Layout {
        Self::ALL.into_iter().find(|l| l.info().language == language).unwrap_or(Self::English)
    }

    fn row(self, row: usize, upper: bool) -> &'static str {
        let i = self.info();
        (if upper { i.upper } else { i.lower }).get(row).copied().unwrap_or("")
    }

    /// Letters in row `row` (0..3).
    pub fn row_len(self, row: usize) -> usize {
        self.row(row, false).chars().count()
    }

    pub fn letter(self, row: usize, index: usize, upper: bool) -> Option<char> {
        self.row(row, upper).chars().nth(index)
    }

    fn t9(self, key: usize, upper: bool) -> &'static str {
        let i = self.info();
        (if upper { i.t9_upper } else { i.t9_lower }).get(key).copied().unwrap_or("")
    }

    pub fn t9_len(self, key: usize) -> usize {
        self.t9(key, false).chars().count()
    }

    pub fn t9_letter(self, key: usize, index: usize, upper: bool) -> Option<char> {
        self.t9(key, upper).chars().nth(index)
    }
}

/// The letters a held key `key` offers, "" for none.
pub fn variants(key: char) -> &'static str {
    VARIANTS.iter().find(|v| v.0 == key).map_or("", |v| v.1)
}

/// The two lists: in use (the first is the default, the rest are on the
/// "123" key's long press) and the others. At least one is always in use.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LayoutLists {
    in_use: Vec<Layout>,
    others: Vec<Layout>,
}

const SECTION: &str = "keyboard";

fn parse_list(saved: &str, placed: &mut [bool; Layout::COUNT]) -> Vec<Layout> {
    let mut out = Vec::new();
    for name in saved.split(',').map(|s| s.trim_matches(' ')) {
        if let Some(l) = Layout::from_key(name) {
            if !placed[l as usize] {
                placed[l as usize] = true;
                out.push(l);
            }
        }
    }
    out
}

impl LayoutLists {
    /// From `[keyboard] layouts / layouts_off`. Layouts missing from both
    /// (nothing saved, or added since) go to the others -- except, when
    /// nothing is in use, the interface language's own, which goes first.
    pub fn load(cfg: &ConfigStore, language: &str) -> Self {
        let mut placed = [false; Layout::COUNT];
        let mut in_use = parse_list(cfg.get_or(SECTION, "layouts", ""), &mut placed);
        let mut others = parse_list(cfg.get_or(SECTION, "layouts_off", ""), &mut placed);
        let mine = Layout::for_language(language);
        if !placed[mine as usize] && in_use.is_empty() {
            placed[mine as usize] = true;
            in_use.push(mine);
        }
        others.extend(Layout::ALL.into_iter().filter(|l| !placed[*l as usize]));
        // A hand-edited file that emptied the first list: something has to be typeable.
        if in_use.is_empty() && !others.is_empty() {
            in_use.push(others.remove(0));
        }
        Self { in_use, others }
    }

    /// True once the settings page has stored a choice; until then a change of
    /// interface language should `load` the lists again.
    pub fn has_saved_choice(cfg: &ConfigStore) -> bool {
        !cfg.get_or(SECTION, "layouts", "").is_empty() || !cfg.get_or(SECTION, "layouts_off", "").is_empty()
    }

    pub fn in_use(&self) -> &[Layout] {
        &self.in_use
    }

    pub fn others(&self) -> &[Layout] {
        &self.others
    }

    pub fn default_layout(&self) -> Layout {
        self.in_use.first().copied().unwrap_or(Layout::English)
    }

    pub fn is_in_use(&self, l: Layout) -> bool {
        self.in_use.contains(&l)
    }

    fn take(&mut self, l: Layout) {
        self.in_use.retain(|&x| x != l);
        self.others.retain(|&x| x != l);
    }

    fn save(&self, cfg: &mut ConfigStore) {
        let join = |v: &[Layout]| v.iter().map(|l| l.key()).collect::<Vec<_>>().join(",");
        cfg.set(SECTION, "layouts", &join(&self.in_use));
        cfg.set(SECTION, "layouts_off", &join(&self.others));
        cfg.save();
    }

    /// Puts `l` into use at `position` (end if out of range) and saves.
    pub fn move_in_use(&mut self, l: Layout, position: usize, cfg: &mut ConfigStore) {
        self.take(l);
        let at = position.min(self.in_use.len());
        self.in_use.insert(at, l);
        self.save(cfg);
    }

    /// Takes `l` out of use (refused for the last one in use) and saves.
    pub fn move_others(&mut self, l: Layout, position: usize, cfg: &mut ConfigStore) {
        if self.is_in_use(l) && self.in_use.len() <= 1 {
            return;
        }
        self.take(l);
        let at = position.min(self.others.len());
        self.others.insert(at, l);
        self.save(cfg);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn letters_and_rows() {
        for l in Layout::ALL {
            for row in 0..ROWS {
                // Both cases have the same shape, and nothing exceeds MAX_KEYS.
                assert_eq!(l.row(row, false).chars().count(), l.row(row, true).chars().count(), "{l:?}");
            }
            assert!((0..ROWS).map(|r| l.row_len(r)).sum::<usize>() <= MAX_KEYS);
            for k in 0..T9_KEYS {
                assert_eq!(l.t9(k, false).chars().count(), l.t9(k, true).chars().count(), "{l:?} t9 {k}");
            }
        }
        assert_eq!(Layout::Russian.row_len(0) + Layout::Russian.row_len(1) + Layout::Russian.row_len(2), 32);
        assert_eq!(Layout::German.letter(0, 5, false), Some('z'));
        assert_eq!(Layout::German.letter(1, 10, true), Some('Ä'));
        assert_eq!(Layout::Japanese.letter(2, 7, true), Some('_'));
        assert_eq!(Layout::English.letter(2, 7, false), None);
        assert_eq!(Layout::English.letter(5, 0, false), None);
        assert_eq!(Layout::Czech.t9_letter(2, 5, true), Some('Ě'));
        assert_eq!(Layout::Czech.t9_len(2), 6);
        assert_eq!(Layout::Russian.name(), "Русский");
    }

    #[test]
    fn held_keys() {
        assert_eq!(variants('a').chars().count(), MAX_VARIANTS);
        assert_eq!(variants('S'), "ŚŠ");
        assert_eq!(variants('е'), "ё");
        assert_eq!(variants('q'), "");
        assert!(VARIANTS.iter().all(|v| v.1.chars().count() <= MAX_VARIANTS));
    }

    #[test]
    fn first_start_follows_the_language() {
        let cfg = ConfigStore::new("t", 8);
        let l = LayoutLists::load(&cfg, "Deutsch");
        assert_eq!(l.in_use(), [Layout::German]);
        assert_eq!(l.others().len(), Layout::COUNT - 1);
        assert_eq!(LayoutLists::load(&cfg, "Klingon").default_layout(), Layout::English);
        assert!(!LayoutLists::has_saved_choice(&cfg));
    }

    #[test]
    fn saved_lists_and_moves() {
        let mut cfg = ConfigStore::new("t", 8);
        cfg.load_str("[keyboard]\nlayouts = french, bogus ,german,french\nlayouts_off = czech\n");
        let mut l = LayoutLists::load(&cfg, "Deutsch");
        assert_eq!(l.in_use(), [Layout::French, Layout::German]);
        assert_eq!(l.others()[0], Layout::Czech);
        assert_eq!(l.in_use().len() + l.others().len(), Layout::COUNT);

        l.move_in_use(Layout::Czech, 0, &mut cfg);
        assert_eq!(l.default_layout(), Layout::Czech);
        l.move_others(Layout::French, 99, &mut cfg);
        l.move_others(Layout::German, 0, &mut cfg);
        assert_eq!(l.in_use(), [Layout::Czech]);
        l.move_others(Layout::Czech, 0, &mut cfg); // the last one stays
        assert_eq!(l.in_use(), [Layout::Czech]);
        assert_eq!(cfg.get("keyboard", "layouts"), Some("czech"));
        assert!(LayoutLists::has_saved_choice(&cfg));
        assert_eq!(LayoutLists::load(&cfg, "English"), l);
    }

    #[test]
    fn emptied_first_list_drafts_one() {
        let mut cfg = ConfigStore::new("t", 8);
        let all: Vec<_> = Layout::ALL.iter().map(|l| l.key()).collect();
        cfg.set("keyboard", "layouts_off", &all.join(","));
        let l = LayoutLists::load(&cfg, "English");
        assert_eq!(l.in_use(), [Layout::English]);
        assert_eq!(l.others().len(), Layout::COUNT - 1);
    }
}
