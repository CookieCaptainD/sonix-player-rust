//! The reader's arithmetic, free of LVGL: position keys, the text tweaks, the
//! vertical-writing tables and the page-count bookkeeping.

/// A place in a chapter: which block, and how many bytes into it. Ordered the
/// way the text runs.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug, Default)]
pub struct Pos {
    pub block: u32,
    pub offset: u32,
}

impl Pos {
    pub const fn new(block: u32, offset: u32) -> Pos {
        Pos { block, offset }
    }
}

/// A book is remembered by its path, turned into a key short enough to be a
/// config key (FNV-1a). Two books with the same hash would share a position,
/// which costs a page of scrolling once in several billion books.
pub fn position_key(path: &str) -> String {
    let mut h: u64 = 1469598103934665603;
    for &c in path.as_bytes() {
        h ^= c as u64;
        h = h.wrapping_mul(1099511628211);
    }
    format!("pos_{:08x}{:08x}", (h >> 32) as u32, h as u32)
}

/// "spine:block:offset", as position_save() writes it.
pub fn parse_position(v: &str) -> Option<(u32, u32, u32)> {
    let mut it = v.trim().splitn(3, ':').map(|p| p.trim().parse::<u32>().ok());
    Some((it.next()??, it.next()??, it.next()??))
}

/// U+2009 THIN SPACE: a fifth of an em, a sensible step for word spacing.
pub const THIN_SPACE: &[u8] = "\u{2009}".as_bytes();
/// U+00A0: for a face without a thin space; coarse but never a missing glyph.
pub const NBSP_SPACE: &[u8] = "\u{a0}".as_bytes();

/// `src` with `word` copies of `gap` after every space. LVGL styles the space
/// between letters and between lines but not between words, so wider word
/// spacing is done in the text itself.
pub fn widen_spaces(src: &[u8], word: i32, gap: &[u8]) -> Vec<u8> {
    if word <= 0 {
        return src.to_vec();
    }
    let spaces = src.iter().filter(|&&c| c == b' ').count();
    let mut out = Vec::with_capacity(src.len() + spaces * gap.len() * word as usize);
    for &c in src {
        out.push(c);
        if c == b' ' {
            for _ in 0..word {
                out.extend_from_slice(gap);
            }
        }
    }
    out
}

/// One UTF-8 character of `text` at `*at`, which is moved past it. A broken
/// sequence reads as one byte, so the walk always moves forward.
pub fn utf8_take(text: &[u8], at: &mut usize) -> u32 {
    let s = &text[*at..];
    let left = s.len();
    let mut cp = s[0] as u32;
    let mut n = 1;
    if cp >= 0xF0 && left >= 4 {
        cp = ((cp & 0x07) << 18) | ((s[1] as u32 & 0x3F) << 12) | ((s[2] as u32 & 0x3F) << 6) | (s[3] as u32 & 0x3F);
        n = 4;
    } else if cp >= 0xE0 && left >= 3 {
        cp = ((cp & 0x0F) << 12) | ((s[1] as u32 & 0x3F) << 6) | (s[2] as u32 & 0x3F);
        n = 3;
    } else if cp >= 0xC0 && left >= 2 {
        cp = ((cp & 0x1F) << 6) | (s[1] as u32 & 0x3F);
        n = 2;
    }
    *at += n;
    cp
}

/// The presentation form a bracket takes in a column, or 0.
pub fn vertical_form(cp: u32) -> u32 {
    match cp {
        0x300C => 0xFE41, // 「
        0x300D => 0xFE42, // 」
        0x300E => 0xFE43, // 『
        0x300F => 0xFE44, // 』
        0xFF08 => 0xFE35, // （
        0xFF09 => 0xFE36, // ）
        0xFF5B => 0xFE37, // ｛
        0xFF5D => 0xFE38, // ｝
        0x3014 => 0xFE39, // 〔
        0x3015 => 0xFE3A, // 〕
        0x3010 => 0xFE3B, // 【
        0x3011 => 0xFE3C, // 】
        0x300A => 0xFE3D, // 《
        0x300B => 0xFE3E, // 》
        0x3008 => 0xFE3F, // 〈
        0x3009 => 0xFE40, // 〉
        0xFF3B => 0xFE47, // ［
        0xFF3D => 0xFE48, // ］
        _ => 0,
    }
}

/// Drawn on its side: Western text, and the marks that run along a line.
pub fn turns_sideways(cp: u32) -> bool {
    cp < 0x2000
        || matches!(
            cp,
            0x2010..=0x2015 // the dashes
                | 0x2025 | 0x2026 // ‥ …
                | 0x2E3A | 0x2E3B // two- and three-em dash
                | 0x301C | 0x3030 | 0x30FC // 〜 〰 ー
                | 0xFF0D | 0xFF1A | 0xFF1B | 0xFF1C | 0xFF1D | 0xFF1E | 0xFF3F | 0xFF5E
        )
}

/// Where in its cell a letter moves, in thousandths of an em from where the
/// horizontal glyph sits: Rodin's own vertical forms.
pub fn corner_shift(cp: u32) -> Option<(i32, i32)> {
    match cp {
        0x3001 | 0x3002 => Some((650, -680)), // 、。
        0xFF0C | 0xFF0E => Some((760, -690)), // ，．
        // the small kana
        0x3041 | 0x3043 | 0x3045 | 0x3047 | 0x3049 | 0x3063 | 0x3083 | 0x3085 | 0x3087 | 0x308E | 0x3095 | 0x3096
        | 0x30A1 | 0x30A3 | 0x30A5 | 0x30A7 | 0x30A9 | 0x30C3 | 0x30E3 | 0x30E5 | 0x30E7 | 0x30EE | 0x30F5
        | 0x30F6 => Some((70, -70)),
        _ => None,
    }
}

/// May hang below the last cell of a column: a column never begins with these.
pub fn hangs(cp: u32) -> bool {
    matches!(cp, 0x3001 | 0x3002 | 0xFF0C | 0xFF0E | 0x300D | 0x300F | 0xFF09)
}

/// Never the last letter of a column: an opening bracket goes with what it opens.
pub fn opens(cp: u32) -> bool {
    matches!(cp, 0x300C | 0x300E | 0xFF08 | 0x3010 | 0x3008 | 0x300A | 0x3014 | 0xFF3B | 0xFF5B)
}

/// A cut `low` characters past `from` into a block (whose spans' texts are
/// `spans`), backed up so a page never ends mid-word: to after a space or a
/// newline, or after a kana or kanji (which have no spaces between them), and
/// never inside a character's bytes.
pub fn break_back(spans: &[&[u8]], from: u32, mut low: u32, available: u32) -> u32 {
    if low == 0 || low >= available {
        return low;
    }
    let mut seen = 0u32;
    for t in spans {
        let len = t.len() as u32;
        if seen + len <= from + low {
            seen += len;
            continue;
        }
        let mut within = from + low - seen;
        for k in (1..=within).rev() {
            let ku = k as usize;
            if t[ku - 1] == b' ' || t[ku - 1] == b'\n' {
                return low - (within - k);
            }
            if k < len && (t[ku] & 0xC0) == 0x80 {
                continue; // inside a character
            }
            let mut lead = ku - 1;
            while lead > 0 && (t[lead] & 0xC0) == 0x80 {
                lead -= 1;
            }
            if t[lead] >= 0xE3 {
                return low - (within - k); // after a CJK character
            }
        }
        // No place to break: at least not inside a character.
        while within > 0 && within < len && (t[within as usize] & 0xC0) == 0x80 {
            within -= 1;
            low -= 1;
        }
        break;
    }
    low
}

/// How many of `starts` (page starts, in order) begin before `p`; `inclusive`
/// counts one at `p` too.
pub fn starts_before(starts: &[Pos], p: Pos, inclusive: bool) -> usize {
    starts.iter().take_while(|&&s| s < p || (inclusive && s == p)).count()
}

/// How far into the whole book a place is. Chapters are weighed by the size
/// of their files, so a two-page preface is worth two pages and not a whole
/// chapter; a book that cannot be weighed counts its chapters equal.
pub fn book_percent(total: u64, before: u64, mine: u32, chapter: u32, chapters: u32, chapter_percent: i32) -> i32 {
    let cp = chapter_percent.max(0) as u64;
    if total > 0 {
        let into = mine as u64 * cp / 100;
        return ((before + into) * 100 / total) as i32;
    }
    if chapters > 0 {
        ((chapter as u64 * 100 + cp) / chapters as u64) as i32
    } else {
        0
    }
}

/// The pages before this chapter, guessed from how densely this chapter fills
/// its pages and how many bytes the chapters before it hold.
pub fn pages_before_guess(before: u64, mine: u32, pages_in_chapter: i32) -> i32 {
    if mine > 0 && pages_in_chapter > 0 {
        (before * pages_in_chapter as u64 / mine as u64) as i32
    } else {
        0
    }
}

/// Text for the bookmark list: at most `max - 1` bytes, cut on a character
/// boundary, newlines flattened (a one-line row).
pub fn snippet(text: &[u8], skip: usize, max: usize) -> String {
    let skip = if skip < text.len() { skip } else { 0 };
    let mut t = &text[skip..];
    if t.len() > max.saturating_sub(1) {
        let mut n = max.saturating_sub(1);
        while n > 0 && (t[n] & 0xC0) == 0x80 {
            n -= 1;
        }
        t = &t[..n];
    }
    String::from_utf8_lossy(t).replace(['\n', '\r'], " ")
}
