//! `epub_css.c`: as much CSS as a book needs. Four things that are visible
//! when missing -- italic, bold, centred/right text, display:none -- for the
//! selectors books use for them (`p`, `.c`, `p.c`, comma lists). Anything
//! with a combinator, id or pseudo-class is skipped, not half-applied.

pub const BOLD: u8 = 0x01;
pub const ITALIC: u8 = 0x02;
pub const CENTRE: u8 = 0x04;
pub const RIGHT: u8 = 0x08;
pub const HIDDEN: u8 = 0x10;
/// A later rule saying "normal" clears an earlier one.
pub const NOT_BOLD: u8 = 0x20;
pub const NOT_ITALIC: u8 = 0x40;
pub const MAX_RULES: usize = 512;

struct Rule {
    /// None for a bare class selector.
    tag: Option<Vec<u8>>,
    /// None for a bare element selector.
    class: Option<Vec<u8>>,
    flags: u8,
}

#[derive(Default)]
pub struct Css {
    rules: Vec<Rule>,
}

fn space(c: u8) -> bool {
    matches!(c, b' ' | b'\t' | b'\n' | b'\r' | 0x0c)
}

fn trim(mut s: &[u8]) -> &[u8] {
    while let [f, rest @ ..] = s {
        if !space(*f) {
            break;
        }
        s = rest;
    }
    while let [rest @ .., l] = s {
        if !space(*l) {
            break;
        }
        s = rest;
    }
    s
}

fn eq(a: &[u8], b: &str) -> bool {
    a.eq_ignore_ascii_case(b.as_bytes())
}

/// The declarations as flags; everything else is margins and ignored.
fn read_declarations(body: &[u8]) -> u8 {
    let mut flags = 0;
    for decl in body.split(|&c| c == b';') {
        let Some(colon) = decl.iter().position(|&c| c == b':') else { continue };
        let (prop, value) = (trim(&decl[..colon]), trim(&decl[colon + 1..]));
        if eq(prop, "font-style") {
            if eq(value, "italic") || eq(value, "oblique") {
                flags |= ITALIC;
            } else if eq(value, "normal") {
                flags |= NOT_ITALIC;
            }
        } else if eq(prop, "font-weight") {
            if ["bold", "bolder", "600", "700", "800", "900"].iter().any(|v| eq(value, v)) {
                flags |= BOLD;
            } else if eq(value, "normal") || eq(value, "400") {
                flags |= NOT_BOLD;
            }
        } else if eq(prop, "text-align") {
            if eq(value, "center") || eq(value, "centre") {
                flags |= CENTRE;
            } else if eq(value, "right") {
                flags |= RIGHT;
            }
        } else if eq(prop, "display") && eq(value, "none") {
            flags |= HIDDEN;
        }
    }
    flags
}

/// (tag, class) of one simple selector, None for what this does not resolve.
fn read_selector(sel: &[u8]) -> Option<(Option<Vec<u8>>, Option<Vec<u8>>)> {
    let sel = trim(sel);
    if sel.is_empty() || sel.iter().any(|&c| space(c) || matches!(c, b'>' | b'+' | b'~' | b'#' | b':' | b'[' | b'*')) {
        return None;
    }
    let Some(dot) = sel.iter().position(|&c| c == b'.') else { return Some((Some(sel.to_vec()), None)) };
    let after = &sel[dot + 1..];
    // A lone dot, or two classes at once.
    if after.is_empty() || after.contains(&b'.') {
        return None;
    }
    Some(((dot > 0).then(|| sel[..dot].to_vec()), Some(after.to_vec())))
}

impl Css {
    pub fn rule_count(&self) -> usize {
        self.rules.len()
    }

    /// One stylesheet; later rules win over earlier ones.
    pub fn add(&mut self, text: &[u8]) {
        let len = text.len();
        let mut i = 0;
        while i < len {
            if i + 1 < len && text[i] == b'/' && text[i + 1] == b'*' {
                i += 2;
                while i + 1 < len && !(text[i] == b'*' && text[i + 1] == b'/') {
                    i += 1;
                }
                i = (i + 2).min(len);
                continue;
            }
            if space(text[i]) {
                i += 1;
                continue;
            }
            // At-rules skipped whole: @media is a screen this device lacks.
            if text[i] == b'@' {
                let mut depth = 0;
                while i < len {
                    match text[i] {
                        b'{' => depth += 1,
                        b'}' => {
                            depth -= 1;
                            if depth <= 0 {
                                i += 1;
                                break;
                            }
                        }
                        b';' if depth == 0 => {
                            i += 1;
                            break;
                        }
                        _ => {}
                    }
                    i += 1;
                }
                continue;
            }
            let sel_start = i;
            while i < len && text[i] != b'{' {
                i += 1;
            }
            if i >= len {
                break; // truncated
            }
            let sel_end = i;
            i += 1;
            let body_start = i;
            while i < len && text[i] != b'}' {
                i += 1;
            }
            let body_end = i;
            if i < len {
                i += 1;
            }
            let flags = read_declarations(&text[body_start..body_end]);
            if flags == 0 {
                continue;
            }
            for sel in text[sel_start..sel_end].split(|&c| c == b',') {
                if self.rules.len() >= MAX_RULES {
                    break;
                }
                if let Some((tag, class)) = read_selector(sel) {
                    self.rules.push(Rule { tag, class, flags });
                }
            }
        }
    }

    /// What the rules say about an element with this tag and class attribute.
    pub fn lookup(&self, tag: &[u8], class_attr: Option<&[u8]>) -> u8 {
        let mut flags = 0u8;
        for r in &self.rules {
            if r.tag.as_deref().is_some_and(|t| !t.eq_ignore_ascii_case(tag)) {
                continue;
            }
            if let Some(c) = &r.class {
                let Some(attr) = class_attr.filter(|a| !a.is_empty()) else { continue };
                if !attr.split(|&b| space(b)).any(|w| !w.is_empty() && w.eq_ignore_ascii_case(c)) {
                    continue;
                }
            }
            if r.flags & NOT_BOLD != 0 {
                flags &= !BOLD;
            }
            if r.flags & NOT_ITALIC != 0 {
                flags &= !ITALIC;
            }
            if r.flags & (CENTRE | RIGHT) != 0 {
                flags &= !(CENTRE | RIGHT);
            }
            flags |= r.flags & !(NOT_BOLD | NOT_ITALIC);
        }
        flags
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rules() {
        let mut c = Css::default();
        c.add(b"/* x */ @media print { p { font-weight: bold } } @import url(a.css);\n.calibre3, P.it { font-style: italic; margin: 0 } \
                p.c { text-align: center } div p { font-weight: bold } .note { display:none } .noit { font-style: normal }");
        assert_eq!(c.rule_count(), 5);
        assert_eq!(c.lookup(b"span", Some(b"x calibre3")), ITALIC);
        assert_eq!(c.lookup(b"p", Some(b"it")), ITALIC);
        assert_eq!(c.lookup(b"p", None), 0);
        assert_eq!(c.lookup(b"p", Some(b"c")), CENTRE);
        assert_eq!(c.lookup(b"a", Some(b"note")), HIDDEN);
        assert_eq!(c.lookup(b"a", Some(b"calibre3 noit")), 0);
    }
}
