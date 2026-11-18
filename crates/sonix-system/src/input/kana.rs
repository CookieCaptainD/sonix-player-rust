//! Port of `src/system/input/kana.c`: romaji to hiragana one key at a time,
//! the ten-key kana pad with its cycles and flicks, and the dakuten key.
//! No LVGL: the text field is reached through [`Sink`].
//!
//! Katakana is the same kana 0x60 higher ([`to_katakana`]). No kanji
//! conversion here; that is `jpdict`.

/// Every romaji that makes kana, in the spellings an IME accepts. A rule that
/// ends in a vowel is complete as soon as it matches. "n" and the doubled
/// consonant are handled in code.
const RULES: &[(&str, &str)] = &[
    ("a", "あ"), ("i", "い"), ("u", "う"), ("e", "え"), ("o", "お"),
    ("ka", "か"), ("ki", "き"), ("ku", "く"), ("ke", "け"), ("ko", "こ"),
    ("sa", "さ"), ("shi", "し"), ("si", "し"), ("su", "す"), ("se", "せ"), ("so", "そ"),
    ("ta", "た"), ("chi", "ち"), ("ti", "ち"), ("tsu", "つ"), ("tu", "つ"), ("te", "て"), ("to", "と"),
    ("na", "な"), ("ni", "に"), ("nu", "ぬ"), ("ne", "ね"), ("no", "の"),
    ("ha", "は"), ("hi", "ひ"), ("fu", "ふ"), ("hu", "ふ"), ("he", "へ"), ("ho", "ほ"),
    ("ma", "ま"), ("mi", "み"), ("mu", "む"), ("me", "め"), ("mo", "も"),
    ("ya", "や"), ("yu", "ゆ"), ("yo", "よ"),
    ("ra", "ら"), ("ri", "り"), ("ru", "る"), ("re", "れ"), ("ro", "ろ"),
    ("wa", "わ"), ("wo", "を"),
    ("ga", "が"), ("gi", "ぎ"), ("gu", "ぐ"), ("ge", "げ"), ("go", "ご"),
    ("za", "ざ"), ("ji", "じ"), ("zi", "じ"), ("zu", "ず"), ("ze", "ぜ"), ("zo", "ぞ"),
    ("da", "だ"), ("di", "ぢ"), ("du", "づ"), ("de", "で"), ("do", "ど"),
    ("ba", "ば"), ("bi", "び"), ("bu", "ぶ"), ("be", "べ"), ("bo", "ぼ"),
    ("pa", "ぱ"), ("pi", "ぴ"), ("pu", "ぷ"), ("pe", "ぺ"), ("po", "ぽ"),
    ("kya", "きゃ"), ("kyu", "きゅ"), ("kyo", "きょ"), ("gya", "ぎゃ"), ("gyu", "ぎゅ"), ("gyo", "ぎょ"),
    ("sha", "しゃ"), ("shu", "しゅ"), ("she", "しぇ"), ("sho", "しょ"), ("sya", "しゃ"), ("syu", "しゅ"), ("syo", "しょ"),
    ("ja", "じゃ"), ("ju", "じゅ"), ("je", "じぇ"), ("jo", "じょ"), ("jya", "じゃ"), ("jyu", "じゅ"), ("jyo", "じょ"),
    ("zya", "じゃ"), ("zyu", "じゅ"), ("zyo", "じょ"),
    ("cha", "ちゃ"), ("chu", "ちゅ"), ("che", "ちぇ"), ("cho", "ちょ"), ("tya", "ちゃ"), ("tyu", "ちゅ"), ("tyo", "ちょ"),
    ("dya", "ぢゃ"), ("dyu", "ぢゅ"), ("dyo", "ぢょ"),
    ("nya", "にゃ"), ("nyu", "にゅ"), ("nyo", "にょ"), ("hya", "ひゃ"), ("hyu", "ひゅ"), ("hyo", "ひょ"),
    ("bya", "びゃ"), ("byu", "びゅ"), ("byo", "びょ"), ("pya", "ぴゃ"), ("pyu", "ぴゅ"), ("pyo", "ぴょ"),
    ("mya", "みゃ"), ("myu", "みゅ"), ("myo", "みょ"), ("rya", "りゃ"), ("ryu", "りゅ"), ("ryo", "りょ"),
    ("fa", "ふぁ"), ("fi", "ふぃ"), ("fe", "ふぇ"), ("fo", "ふぉ"),
    ("va", "ゔぁ"), ("vi", "ゔぃ"), ("vu", "ゔ"), ("ve", "ゔぇ"), ("vo", "ゔぉ"),
    // Small kana, typed with x or l in front.
    ("xa", "ぁ"), ("xi", "ぃ"), ("xu", "ぅ"), ("xe", "ぇ"), ("xo", "ぉ"),
    ("la", "ぁ"), ("li", "ぃ"), ("lu", "ぅ"), ("le", "ぇ"), ("lo", "ぉ"),
    ("xya", "ゃ"), ("xyu", "ゅ"), ("xyo", "ょ"), ("lya", "ゃ"), ("lyu", "ゅ"), ("lyo", "ょ"),
    ("xtu", "っ"), ("xtsu", "っ"), ("ltu", "っ"), ("ltsu", "っ"), ("xwa", "ゎ"), ("lwa", "ゎ"),
];

/// The longest romaji here is "xtsu".
pub const PENDING_MAX: usize = 4;

fn is_vowel(c: u8) -> bool {
    matches!(c, b'a' | b'i' | b'u' | b'e' | b'o')
}

fn exact(p: &str) -> Option<&'static str> {
    RULES.iter().find(|r| r.0 == p).map(|r| r.1)
}

fn has_longer(p: &str) -> bool {
    RULES.iter().any(|r| r.0.len() > p.len() && r.0.starts_with(p))
}

/// The romaji converter. `Default` is empty.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Kana {
    pending: String, // ASCII lower-case letters, at most PENDING_MAX
}

impl Kana {
    pub fn reset(&mut self) {
        self.pending.clear();
    }

    /// What is waiting, for display ("" when nothing).
    pub fn pending(&self) -> &str {
        &self.pending
    }

    /// Removes the last waiting letter; false when nothing was waiting (the
    /// keyboard then deletes from the text instead).
    pub fn backspace(&mut self) -> bool {
        self.pending.pop().is_some()
    }

    /// Turns as much of the waiting letters into kana as can be told for certain.
    fn resolve(&mut self, out: &mut String) {
        loop {
            let p = self.pending.as_bytes();
            let len = p.len();
            if len == 0 {
                return;
            }
            if p[0] == b'n' && len >= 2 {
                // "nn" is the kana n only when no vowel or y follows: in
                // "konnichi" the second n opens the "ni".
                if p[1] == b'n' {
                    if len == 2 {
                        return; // wait for the next letter
                    }
                    let drop = if is_vowel(p[2]) || p[2] == b'y' { 1 } else { 2 };
                    out.push('ん');
                    self.pending.drain(..drop);
                    continue;
                }
                if !is_vowel(p[1]) && p[1] != b'y' {
                    out.push('ん');
                    self.pending.remove(0);
                    continue;
                }
            }
            if let Some(kana) = exact(&self.pending) {
                out.push_str(kana);
                self.pending.clear();
                return;
            }
            if has_longer(&self.pending) {
                return;
            }
            // A dead end. A doubled consonant is a small tsu in front of the
            // second ("kitte"), and "tch" does the same ("matcha").
            if len >= 2 && ((p[0] == p[1] && !is_vowel(p[0]) && p[0] != b'n') || (p[0] == b't' && p[1] == b'c')) {
                out.push('っ');
                self.pending.remove(0);
                continue;
            }
            // Not romaji at all ("qz"): the first letter goes through as typed.
            out.push(self.pending.remove(0));
        }
    }

    /// Finishes what is waiting: a lone "n" (or "nn") becomes ん, other
    /// leftovers stay as typed.
    pub fn flush(&mut self) -> String {
        let out = if self.pending == "n" || self.pending == "nn" { "ん".to_owned() } else { self.pending.clone() };
        self.pending.clear();
        out
    }

    /// One typed character; returns the text that is now final (maybe "").
    /// Letters build kana, "-" is the long-vowel mark, "n'" is ん, anything
    /// else passes through after finishing what was waiting.
    pub fn feed(&mut self, c: char) -> String {
        let mut out = String::new();
        if c.is_ascii_alphabetic() {
            if self.pending.len() >= PENDING_MAX {
                self.pending.clear(); // cannot happen: resolve keeps it short
            }
            self.pending.push(c.to_ascii_lowercase());
            self.resolve(&mut out);
            return out;
        }
        if c == '\'' && self.pending == "n" {
            self.pending.clear();
            return "ん".to_owned();
        }
        out = self.flush();
        if c == '-' {
            out.push('ー');
        } else if c.is_ascii() && c != '\0' {
            out.push(c);
        }
        out
    }

    /// One letter typed into a field: the waiting letters (written into the
    /// field as typed) are taken back, then what the letter settles is
    /// written, then what is still waiting.
    pub fn edit_key(&mut self, katakana: bool, c: char, sink: &mut impl Sink) {
        if !self.pending.is_empty() {
            sink.erase(self.pending.len());
        }
        let out = self.feed(c);
        write_out(&out, katakana, sink);
        if !self.pending.is_empty() {
            sink.insert(&self.pending);
        }
    }

    /// Settles what is waiting and writes it.
    pub fn edit_flush(&mut self, katakana: bool, sink: &mut impl Sink) {
        if self.pending.is_empty() {
            return;
        }
        sink.erase(self.pending.len());
        let out = self.flush();
        write_out(&out, katakana, sink);
    }

    /// Delete key: true when it took back a waiting letter, false when the
    /// field should delete a character as usual.
    pub fn edit_backspace(&mut self, sink: &mut impl Sink) -> bool {
        if !self.backspace() {
            return false;
        }
        sink.erase(1);
        true
    }
}

/// The text field the converter types into.
pub trait Sink {
    /// Delete `count` characters before the caret.
    fn erase(&mut self, count: usize);
    fn insert(&mut self, text: &str);
}

fn write_out(kana: &str, katakana: bool, sink: &mut impl Sink) {
    if kana.is_empty() {
        return;
    }
    if katakana {
        sink.insert(&to_katakana(kana));
    } else {
        sink.insert(kana);
    }
}

/// Hiragana to katakana, every other character unchanged.
pub fn to_katakana(s: &str) -> String {
    s.chars()
        .map(|c| match c as u32 {
            cp @ 0x3041..=0x3096 => char::from_u32(cp + 0x60).unwrap(),
            _ => c,
        })
        .collect()
}

// ---------------------------------------------------------------------------
// The dakuten key
// ---------------------------------------------------------------------------

/// The character before the caret; `cursor` counts characters, as
/// lv_textarea_get_cursor_pos() does. `None` at the start or past the end.
pub fn prev_char(text: &str, cursor: usize) -> Option<char> {
    cursor.checked_sub(1).and_then(|i| text.chars().nth(i))
}

/// Each string one cycle of hiragana, the plain letter first.
const MARK_CYCLES: &[&str] = &[
    "かが", "きぎ", "くぐ", "けげ", "こご", "さざ", "しじ", "すず", "せぜ", "そぞ", "ただ", "ちぢ", "つっづ", "てで", "とど",
    "はばぱ", "ひびぴ", "ふぶぷ", "へべぺ", "ほぼぽ", "あぁ", "いぃ", "うぅゔ", "えぇ", "おぉ", "やゃ", "ゆゅ", "よょ", "わゎ",
];

/// The next form of a kana: か→が→か, は→ば→ぱ→は, つ→っ→づ→つ, the same in
/// katakana. `None` for a letter that has none.
pub fn cycle_mark(prev: char) -> Option<char> {
    let cp = prev as u32;
    let katakana = (0x30A1..=0x30F6).contains(&cp);
    let key = if katakana { char::from_u32(cp - 0x60)? } else { prev };
    for cycle in MARK_CYCLES {
        let chars: Vec<char> = cycle.chars().collect();
        if let Some(at) = chars.iter().position(|&c| c == key) {
            let next = chars[(at + 1) % chars.len()];
            return if katakana { char::from_u32(next as u32 + 0x60) } else { Some(next) };
        }
    }
    None
}

// ---------------------------------------------------------------------------
// The ten-key kana pad
//
//     a   ka  sa  delete             keys 0  1  2
//     ta  na  ha  123                keys 3  4  5
//     ma  ya  ra  space              keys 6  7  8
//     marks  wa  mode  punct  search keys 10 11 .  9  .
// ---------------------------------------------------------------------------

pub const KEY_COUNT: usize = 12;
/// The dakuten / small-kana key: changes the kana before the caret.
pub const KEY_MARK: usize = 10;
const KEY_PUNCT: usize = 9;
const KEY_YA: usize = 7;

const KEY_ROWS: [&str; KEY_COUNT] = [
    "あいうえお", "かきくけこ", "さしすせそ", "たちつてと", "なにぬねの", "はひふへほ", "まみむめも", "やゆよ", "らりるれろ",
    "、。?!・", "", "わをんー",
];

/// Steps in key `key`'s cycle: 0 for the mark key and a bad index.
pub fn key_len(key: usize) -> usize {
    KEY_ROWS.get(key).map_or(0, |r| r.chars().count())
}

/// Step `tap` of a key's cycle, "" past its end.
pub fn key_step(key: usize, tap: usize, katakana: bool) -> String {
    let Some(c) = KEY_ROWS.get(key).and_then(|r| r.chars().nth(tap)) else { return String::new() };
    let s = c.to_string();
    if katakana {
        to_katakana(&s)
    } else {
        s
    }
}

/// The key's label: its first kana, or the first two marks for punctuation.
pub fn key_cap(key: usize, katakana: bool) -> String {
    if key == KEY_PUNCT {
        return KEY_ROWS[KEY_PUNCT].chars().take(2).collect();
    }
    key_step(key, 0, katakana)
}

/// Flick directions, in the order of a row (a: centre, i: left, u: up,
/// e: right, o: down).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Dir {
    Center = 0,
    Left,
    Up,
    Right,
    Down,
}

/// The direction of a drag (y grows downwards): the longer axis wins,
/// vertical on a tie; shorter than `threshold` on both is `Center`.
pub fn flick_dir(dx: i32, dy: i32, threshold: i32) -> Dir {
    let (ax, ay) = (dx.unsigned_abs(), dy.unsigned_abs());
    if (ax == 0 && ay == 0) || ((ax as i64) < threshold as i64 && (ay as i64) < threshold as i64) {
        return Dir::Center;
    }
    if ax > ay {
        if dx < 0 { Dir::Left } else { Dir::Right }
    } else if dy < 0 {
        Dir::Up
    } else {
        Dir::Down
    }
}

/// What a flick writes on key `key`; "" when the key has nothing that way.
/// The ya key's three kana take centre, up and down.
pub fn flick_step(key: usize, dir: Dir, katakana: bool) -> String {
    const YA_ROW: [Option<usize>; 5] = [Some(0), None, Some(1), None, Some(2)];
    let tap = if key == KEY_YA { YA_ROW[dir as usize] } else { Some(dir as usize) };
    tap.map_or_else(String::new, |t| key_step(key, t, katakana))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn type_all(s: &str) -> String {
        let mut k = Kana::default();
        let mut out: String = s.chars().map(|c| k.feed(c)).collect();
        out += &k.flush();
        out
    }

    #[test]
    fn romaji() {
        assert_eq!(type_all("konnichiha"), "こんにちは");
        assert_eq!(type_all("kannji"), "かんじ");
        assert_eq!(type_all("kitte"), "きって");
        assert_eq!(type_all("matcha"), "まっちゃ");
        assert_eq!(type_all("hon'ya"), "ほんや");
        assert_eq!(type_all("honya"), "ほにゃ");
        assert_eq!(type_all("ra-men"), "らーめん");
        assert_eq!(type_all("xtsu"), "っ");
        assert_eq!(type_all("TOKYO"), "ときょ");
        assert_eq!(type_all("qz"), "qz");
        assert_eq!(type_all("k"), "k");
        assert_eq!(type_all("a b"), "あ b");
    }

    #[test]
    fn pending_and_backspace() {
        let mut k = Kana::default();
        assert_eq!(k.feed('s'), "");
        assert_eq!(k.feed('h'), "");
        assert_eq!(k.pending(), "sh");
        assert!(k.backspace());
        assert_eq!(k.feed('a'), "さ");
        assert!(!k.backspace());
    }

    struct Field(String);
    impl Sink for Field {
        fn erase(&mut self, n: usize) {
            for _ in 0..n {
                self.0.pop();
            }
        }
        fn insert(&mut self, t: &str) {
            self.0.push_str(t);
        }
    }

    #[test]
    fn typing_into_a_field() {
        let mut k = Kana::default();
        let mut f = Field("x".into());
        for c in "kak".chars() {
            k.edit_key(true, c, &mut f);
        }
        assert_eq!(f.0, "xカk");
        assert!(k.edit_backspace(&mut f));
        assert_eq!(f.0, "xカ");
        assert!(!k.edit_backspace(&mut f));
        k.edit_key(false, 'n', &mut f);
        assert_eq!(f.0, "xカn");
        k.edit_flush(false, &mut f);
        assert_eq!(f.0, "xカん");
    }

    #[test]
    fn katakana_and_marks() {
        assert_eq!(to_katakana("ひらがな・ー abc"), "ヒラガナ・ー abc");
        assert_eq!(cycle_mark('か'), Some('が'));
        assert_eq!(cycle_mark('が'), Some('か'));
        assert_eq!(cycle_mark('は'), Some('ば'));
        assert_eq!(cycle_mark('ぱ'), Some('は'));
        assert_eq!(cycle_mark('つ'), Some('っ'));
        assert_eq!(cycle_mark('ツ'), Some('ッ'));
        assert_eq!(cycle_mark('ヅ'), Some('ツ'));
        assert_eq!(cycle_mark('ん'), None);
        assert_eq!(cycle_mark('a'), None);
        assert_eq!(prev_char("aかb", 2), Some('か'));
        assert_eq!(prev_char("a", 0), None);
        assert_eq!(prev_char("a", 2), None);
    }

    #[test]
    fn pad() {
        assert_eq!(key_len(0), 5);
        assert_eq!(key_len(KEY_YA), 3);
        assert_eq!(key_len(KEY_MARK), 0);
        assert_eq!(key_len(99), 0);
        assert_eq!(key_step(1, 2, false), "く");
        assert_eq!(key_step(1, 2, true), "ク");
        assert_eq!(key_step(1, 5, false), "");
        assert_eq!(key_cap(9, false), "、。");
        assert_eq!(key_cap(11, true), "ワ");
        assert_eq!(flick_dir(0, 0, 10), Dir::Center);
        assert_eq!(flick_dir(5, -5, 10), Dir::Center);
        assert_eq!(flick_dir(-20, 3, 10), Dir::Left);
        assert_eq!(flick_dir(15, 15, 10), Dir::Down); // tie: vertical
        assert_eq!(flick_dir(0, -12, 10), Dir::Up);
        assert_eq!(flick_step(0, Dir::Left, false), "い");
        assert_eq!(flick_step(KEY_YA, Dir::Up, false), "ゆ");
        assert_eq!(flick_step(KEY_YA, Dir::Left, false), "");
        assert_eq!(flick_step(11, Dir::Down, false), "");
        assert_eq!(flick_step(11, Dir::Right, true), "ー");
        assert_eq!(flick_step(KEY_MARK, Dir::Center, false), "");
    }
}
