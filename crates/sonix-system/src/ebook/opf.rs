//! `epub_opf.c`: what the book says it is. container.xml -> the package
//! document (title, author, language, manifest, spine, cover) -> the table of
//! contents (the EPUB 3 nav, else the EPUB 2 NCX). Read once at open.

use super::xml::{unescape, Event, Xml};
use super::{Book, TocEntry, MAX_OPF, MAX_SPINE, MAX_TOC};

const MANIFEST_MAX: usize = 8192;

/// `href` against `base` (a folder ending in '/' or ""), "." and ".."
/// collapsed, "#fragment" cut. None when empty or too deep.
pub fn resolve_path(base: &str, href: &[u8]) -> Option<String> {
    let href = &href[..href.iter().position(|&c| c == b'#').unwrap_or(href.len())];
    if href.is_empty() {
        return None;
    }
    let (base, href) = if href[0] == b'/' { ("", &href[1..]) } else { (base, href) };
    let joined = format!("{base}{}", String::from_utf8_lossy(href));
    if joined.len() >= 1024 {
        return None;
    }
    let mut segs: Vec<&str> = Vec::new();
    for s in joined.split('/') {
        match s {
            "." | "" => {}
            ".." => {
                segs.pop();
            }
            s => {
                if segs.len() >= 64 {
                    return None;
                }
                segs.push(s);
            }
        }
    }
    let out = segs.join("/");
    (!out.is_empty()).then_some(out)
}

/// The text up to the element's close, unescaped and trimmed; at most 511
/// bytes, as the C buffer.
fn element_text(x: &mut Xml) -> Option<String> {
    let mut buf = Vec::new();
    let mut depth = 1;
    while depth > 0 && x.next() {
        match x.event {
            Event::Open if !x.self_closing => depth += 1,
            Event::Close => depth -= 1,
            Event::Text if buf.len() < 511 => buf.extend_from_slice(&unescape(x.text())),
            _ => {}
        }
    }
    buf.truncate(511);
    let s = String::from_utf8_lossy(&buf);
    let t = s.trim_matches(|c| matches!(c, ' ' | '\n' | '\r' | '\t'));
    (!t.is_empty()).then(|| t.to_string())
}

fn folder_of(path: &str) -> String {
    path.rfind('/').map_or(String::new(), |i| path[..=i].to_string())
}

fn attr_has_word(x: &Xml, attr: &str, word: &str) -> bool {
    x.attr(attr).is_some_and(|v| v.split(|&c| c == b' ').any(|w| w == word.as_bytes()))
}

struct Item<'a> {
    id: &'a [u8],
    href: &'a [u8],
    nav: bool,
    cover: bool,
    ncx: bool,
}

impl Book {
    fn spine_of_path(&self, path: &str) -> Option<usize> {
        self.spine.iter().position(|p| p == path)
    }

    fn toc_add(&mut self, label: Option<String>, path: &str, depth: i32) {
        let Some(label) = label.filter(|l| !l.is_empty()) else { return };
        if self.toc.len() >= MAX_TOC {
            return;
        }
        if let Some(spine) = self.spine_of_path(path) {
            self.toc.push(TocEntry { label, spine: spine as u32, depth: depth.clamp(0, 255) as u8 });
        }
    }

    /// EPUB 2: navPoints nested in navPoints.
    fn read_ncx(&mut self, doc: &[u8], base: &str) {
        let mut x = Xml::new(doc);
        let mut depth = -1;
        let mut label = String::new();
        let mut target = String::new();
        while x.next() {
            if x.event == Event::Open && x.is("navpoint") {
                depth += 1;
                label.clear();
                target.clear();
            } else if x.event == Event::Close && x.is("navpoint") {
                if depth >= 0 {
                    depth -= 1;
                }
            } else if x.event == Event::Open && x.is("text") {
                if let Some(got) = element_text(&mut x) {
                    if label.is_empty() {
                        label = got;
                    }
                }
            } else if x.event == Event::Open && x.is("content") {
                if let Some(t) = x.attr("src").and_then(|v| resolve_path(base, v)) {
                    target = t;
                }
                // The label comes before the content in an NCX.
                if !label.is_empty() && !target.is_empty() {
                    let (l, t) = (std::mem::take(&mut label), std::mem::take(&mut target));
                    self.toc_add(Some(l), &t, depth);
                }
            }
        }
    }

    /// EPUB 3: the first <nav>, nested <ol>s.
    fn read_nav(&mut self, doc: &[u8], base: &str) {
        let mut x = Xml::new(doc);
        let mut inside = false;
        let mut depth = -1;
        while x.next() {
            if x.event == Event::Open && x.is("nav") {
                inside = self.toc.is_empty();
            } else if x.event == Event::Close && x.is("nav") {
                inside = false;
            } else if !inside {
                continue;
            } else if x.event == Event::Open && x.is("ol") {
                depth += 1;
            } else if x.event == Event::Close && x.is("ol") {
                if depth >= 0 {
                    depth -= 1;
                }
            } else if x.event == Event::Open && x.is("a") {
                let target = x.attr("href").and_then(|v| resolve_path(base, v));
                let label = element_text(&mut x);
                if let Some(t) = target {
                    self.toc_add(label, &t, depth);
                }
            }
        }
    }

    fn read_toc(&mut self, items: &[Item], ncx_id: Option<&[u8]>) {
        for pass in 0..2 {
            if !self.toc.is_empty() {
                break;
            }
            for it in items {
                let want = if pass == 0 { it.nav } else { it.ncx || ncx_id == Some(it.id) };
                if !want {
                    continue;
                }
                let Some(path) = resolve_path(&self.opf_dir, it.href) else { continue };
                let Some(index) = self.zip.find(&path) else { continue };
                let Some(doc) = self.zip.extract(index, MAX_OPF) else { continue };
                // Links in a table of contents are relative to it.
                let base = folder_of(&path);
                if pass == 0 {
                    self.read_nav(&doc, &base);
                } else {
                    self.read_ncx(&doc, &base);
                }
                break;
            }
        }
    }

    fn find_opf_path(&mut self) -> Option<String> {
        let index = self.zip.find("META-INF/container.xml")?;
        let doc = self.zip.extract(index, MAX_OPF)?;
        let mut x = Xml::new(&doc);
        while x.next() {
            if x.event == Event::Open && x.is("rootfile") {
                if let Some(p) = x.attr_str("full-path") {
                    return Some(p);
                }
            }
        }
        None
    }

    /// Fills title, author, language, opf_dir, spine, toc and cover_path.
    /// False without a readable spine.
    pub(super) fn read_structure(&mut self) -> bool {
        let Some(opf_path) = self.find_opf_path() else { return false };
        self.opf_dir = folder_of(&opf_path);
        let Some(index) = self.zip.find(&opf_path) else { return false };
        let Some(opf) = self.zip.extract(index, MAX_OPF) else { return false };

        let mut items: Vec<Item> = Vec::new();
        let mut ncx_id: Option<Vec<u8>> = None;
        let mut order: Vec<&[u8]> = Vec::new();
        let mut cover_id: Option<Vec<u8>> = None;
        let mut x = Xml::new(&opf);
        while x.next() {
            if x.event != Event::Open {
                continue;
            }
            if x.is("title") && self.title.is_none() {
                self.title = element_text(&mut x);
            } else if x.is("creator") && self.author.is_none() {
                self.author = element_text(&mut x);
            } else if x.is("language") && self.language.is_none() {
                self.language = element_text(&mut x);
            } else if x.is("meta") {
                if x.attr("name") == Some(b"cover") {
                    if let Some(c) = x.attr("content") {
                        cover_id = Some(c.to_vec());
                    }
                }
            } else if x.is("item") && items.len() < MANIFEST_MAX {
                let (Some(id), Some(href)) = (x.attr("id"), x.attr("href")) else { continue };
                items.push(Item {
                    id,
                    href,
                    nav: attr_has_word(&x, "properties", "nav"),
                    cover: attr_has_word(&x, "properties", "cover-image"),
                    ncx: x.attr("media-type") == Some(b"application/x-dtbncx+xml"),
                });
            } else if x.is("spine") {
                if let Some(v) = x.attr("toc").filter(|v| v.len() < 128) {
                    ncx_id = Some(v.to_vec());
                }
                self.rtl = x.attr("page-progression-direction") == Some(b"rtl");
            } else if x.is("itemref") && order.len() < MAX_SPINE {
                if let Some(v) = x.attr("idref") {
                    order.push(v);
                }
            }
        }

        // Spine ids to ZIP paths; a chapter not in the archive is dropped.
        for id in &order {
            let Some(it) = items.iter().find(|it| it.id == *id) else { continue };
            if let Some(p) = resolve_path(&self.opf_dir, it.href).filter(|p| self.zip.find(p).is_some()) {
                self.spine.push(p);
            }
        }
        // The cover: an EPUB 3 property or an EPUB 2 <meta>.
        for it in &items {
            if self.cover_path.is_some() {
                break;
            }
            if it.cover || cover_id.as_deref() == Some(it.id) {
                self.cover_path = resolve_path(&self.opf_dir, it.href);
            }
        }
        if !self.spine.is_empty() {
            self.read_toc(&items, ncx_id.as_deref());
        }
        !self.spine.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths() {
        assert_eq!(resolve_path("OEBPS/text/", b"../images/x.jpg#f").as_deref(), Some("OEBPS/images/x.jpg"));
        assert_eq!(resolve_path("OEBPS/", b"/a/./b.html").as_deref(), Some("a/b.html"));
        assert_eq!(resolve_path("OEBPS/", b"#only"), None);
        assert_eq!(resolve_path("", b"../../x").as_deref(), Some("x"));
    }
}
