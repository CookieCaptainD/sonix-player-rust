//! Port of `src/system/input/jpdict.c`: hiragana readings to kanji
//! candidates, from the default dictionary of lv_ime_jp_lite
//! (`jpdict_data.rs`, generated from the C data; GPL-3.0, see its notice).
//!
//! The matching follows lv_ime_jp_lite.c (https://github.com/fukuen/lvgl),
//! Copyright (c) 2026 fukuen, GPL-3.0: a key exactly, or a verb/adjective
//! stem plus one kana of its okurigana.
//!
//! Difference from C: candidates come back as `String`s, so there is no
//! `JPDICT_CAND_MAX` buffer limit.

use super::jpdict_data::{ENTRIES, HEADS, KEYS, VALS};

/// The most kana that may follow the okurigana as an ending ("tabenai").
pub const TAIL_MAX: usize = 3;

/// The kana an okurigana consonant stands for, by letter: the key
/// "<kana>k" is that kana followed by one of the k row.
const OKURI: [&str; 26] = [
    "あ", "ばびぶべぼ", "", "だぢづでど", "え", "", "がぎぐげご", "はひふへほ", "い", "", "かきくけこ", "", "まみむめも",
    "なにぬねの", "お", "ぱぴぷぺぽ", "", "らりるれろ", "さしすせそ", "たちつてとっ", "う", "", "わ", "", "やゆよ", "ざじずぜぞ",
];

/// What a reading matched.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hit {
    stem: Option<&'static str>,  // candidates of the verb/adjective entry, "/" between
    exact: Option<&'static str>, // candidates of the entry whose key is the reading
    /// The kana of the reading after the stem, as typed.
    pub okuri: String,
    /// The ending after the okurigana, as typed (see [`lookup_before`]).
    pub tail: String,
    pub stem_count: usize,
    /// All candidates, the stem's first.
    pub count: usize,
}

fn nul_terminated(blob: &'static str, at: u16) -> &'static str {
    let s = &blob[at as usize..];
    &s[..s.find('\0').unwrap_or(s.len())]
}

fn is_hiragana(c: char) -> bool {
    ('\u{3041}'..='\u{3096}').contains(&c)
}

/// Looks up a whole reading in hiragana. `None` when nothing matches.
/// Stem candidates (with the okurigana put back) come before exact ones.
pub fn lookup(reading: &str) -> Option<Hit> {
    let r = reading.as_bytes();
    let first = reading.chars().next()?;
    if r.len() < 3 || first.len_utf8() != 3 {
        return None;
    }
    let head = HEADS.binary_search_by_key(&(first as u32), |h| h.0 as u32).ok().map(|i| HEADS[i])?;
    let (mut stem, mut exact, mut okuri) = (None, None, String::new());

    // From the last entry back: where two entries of one kind match, the later wins.
    for &(k, v) in ENTRIES[head.1 as usize..(head.1 + head.2) as usize].iter().rev() {
        let key = nul_terminated(KEYS, k).as_bytes();
        let last = *key.last()?;
        if r.len() == key.len() {
            if exact.is_none() && r == key {
                exact = Some(nul_terminated(VALS, v));
            }
        } else if stem.is_none() && r.len() == key.len() + 2 && last.is_ascii_lowercase() {
            // The key's last letter is a consonant: 3 bytes of kana in the
            // reading take the place of its 1 byte.
            let (body, kana) = (&r[..key.len() - 1], &r[key.len() - 1..]);
            let set = OKURI[(last - b'a') as usize].as_bytes();
            if body == &key[..key.len() - 1] && set.chunks(3).any(|c| c == kana) {
                stem = Some(nul_terminated(VALS, v));
                okuri = String::from_utf8(kana.to_vec()).ok()?;
            }
        }
    }
    if stem.is_none() && exact.is_none() {
        return None;
    }
    let count = |s: Option<&str>| s.map_or(0, |s| s.split('/').count());
    let stem_count = count(stem);
    Some(Hit { stem, exact, okuri, tail: String::new(), stem_count, count: stem_count + count(exact) })
}

impl Hit {
    /// Candidate `index` (0..count), standing for the whole reading: a stem
    /// candidate gets its okurigana and ending put back.
    pub fn candidate(&self, index: usize) -> Option<String> {
        if index >= self.count {
            return None;
        }
        if index < self.stem_count {
            let base = self.stem?.split('/').nth(index)?;
            Some(format!("{base}{}{}", self.okuri, self.tail))
        } else {
            self.exact?.split('/').nth(index - self.stem_count).map(str::to_owned)
        }
    }

    pub fn candidates(&self) -> impl Iterator<Item = String> + '_ {
        (0..self.count).filter_map(|i| self.candidate(i))
    }
}

/// The longest run of hiragana (at most `max_chars`) ending at the caret
/// that the dictionary knows, trying the whole run first and then without
/// its first characters. A verb or adjective with an ending ("たべない") is
/// matched as stem + okurigana with the ending kept as typed.
///
/// `cursor` counts characters. Returns the hit, the reading it was found
/// for, and how many characters before the caret it covers.
pub fn lookup_before(text: &str, cursor: usize, max_chars: usize) -> Option<(Hit, String, usize)> {
    if max_chars == 0 {
        return None;
    }
    let at = match text.char_indices().nth(cursor) {
        Some((i, _)) => i,
        None if text.chars().count() == cursor => text.len(),
        None => return None, // the caret is past the end
    };
    let before = &text[..at];
    let run = before.chars().rev().take(max_chars).take_while(|&c| is_hiragana(c)).count();

    for n in (1..=run).rev() {
        let reading = &before[at - 3 * n..];
        if let Some(hit) = lookup(reading) {
            return Some((hit, reading.to_owned(), n));
        }
        for t in (1..=TAIL_MAX).take_while(|&t| t < n) {
            let cut = 3 * (n - t);
            if let Some(mut hit) = lookup(&reading[..cut]).filter(|h| h.stem_count > 0) {
                hit.exact = None; // a noun with kana after it is not a word
                hit.count = hit.stem_count;
                hit.tail = reading[cut..].to_owned();
                return Some((hit, reading.to_owned(), n));
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn data_is_consistent() {
        assert!(HEADS.windows(2).all(|w| w[0].0 < w[1].0), "heads sorted");
        let mut next = 0;
        for h in HEADS {
            assert_eq!(h.1, next, "heads cover the entries in order");
            next += h.2;
        }
        assert_eq!(next as usize, ENTRIES.len());
        for (k, v) in ENTRIES {
            assert!(KEYS.is_char_boundary(k as usize) && VALS.is_char_boundary(v as usize));
        }
    }

    #[test]
    fn exact_reading() {
        let hit = lookup("にほん").unwrap();
        assert!(hit.candidates().any(|c| c == "日本"), "{:?}", hit.candidates().collect::<Vec<_>>());
        assert_eq!(hit.candidates().count(), hit.count);
        assert_eq!(hit.candidate(hit.count), None);
    }

    #[test]
    fn stem_and_okurigana() {
        let hit = lookup("かく").unwrap();
        assert!(hit.stem_count > 0);
        assert_eq!(hit.okuri, "く");
        let first: Vec<_> = (0..hit.stem_count).map(|i| hit.candidate(i).unwrap()).collect();
        assert!(first.iter().all(|c| c.ends_with('く')), "{first:?}");
        assert!(first.iter().any(|c| c == "書く"), "{first:?}");
    }

    #[test]
    fn misses() {
        assert_eq!(lookup(""), None);
        assert_eq!(lookup("a"), None);
        assert_eq!(lookup("ゔゔゔゔ"), None);
    }

    #[test]
    fn before_the_caret() {
        // "xにほん|" : the run before the caret is にほん.
        let (hit, reading, n) = lookup_before("xにほん", 4, 8).unwrap();
        assert_eq!((reading.as_str(), n), ("にほん", 3));
        assert!(hit.candidates().any(|c| c == "日本"));
        // With an ending: かきます -> stem か + き, ending ます kept.
        let (hit, reading, n) = lookup_before("かきます", 4, 8).unwrap();
        assert_eq!((reading.as_str(), n), ("かきます", 4));
        assert_eq!(hit.tail, "ます");
        assert!(hit.candidates().all(|c| c.ends_with("きます")), "{:?}", hit.candidates().collect::<Vec<_>>());
        assert_eq!(lookup_before("abc", 3, 8), None);
        assert_eq!(lookup_before("に", 5, 8), None);
        assert_eq!(lookup_before("にほん", 3, 0), None);
    }
}
