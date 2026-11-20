//! `epub_xhtml.c`: one chapter's XHTML turned into blocks of styled text.
//! Not a DOM: one pass with a stack of the styles in force. Unknown elements
//! are transparent; <head>, <title>, <script> and ruby annotations are
//! skipped with their contents; <style> text is read as a stylesheet.
//!
//! Two counting slips of the C are not carried over: a `</style>` inside
//! `<head>` no longer ends the skipped region, and an element nested inside
//! a skipped one is counted, so its close does not end the skip early.

use super::css::{self, Css};
use super::opf::resolve_path;
use super::xml::{unescape, Event, Xml};
use super::{Align, Block, BlockType, Book, Chapter, Span, MAX_STYLESHEET, STYLE_BOLD, STYLE_ITALIC};

/// A book in one file is cut, not refused.
const MAX_BLOCKS: usize = 20000;
const MAX_SPANS: usize = 60000;
const STACK_MAX: usize = 64;

#[derive(Clone, Default)]
struct Tag {
    style: u8,
    list: u8,
    quote: u8,
    align: Align,
    hidden: bool,
    block: bool,
    skip: bool,
    /// For matching the close; at most 15 bytes, as the C buffer.
    name: Vec<u8>,
}

struct Parse<'b> {
    book: &'b mut Book,
    ch: Chapter,
    stack: Vec<Tag>,
    /// The block being filled; None between blocks.
    open_block: Option<usize>,
    open_first_span: usize,
    pending_space: bool,
    skip_depth: i32,
    css: Css,
    in_style: bool,
    hidden_depth: i32,
}

fn block_type_of(x: &Xml) -> Option<(BlockType, u8)> {
    for (i, h) in ["h1", "h2", "h3", "h4", "h5", "h6"].iter().enumerate() {
        if x.is(h) {
            return Some((BlockType::Heading, i as u8 + 1));
        }
    }
    if x.is("p") || x.is("div") || x.is("pre") {
        Some((BlockType::Paragraph, 0))
    } else if x.is("li") {
        Some((BlockType::ListItem, 0))
    } else if x.is("blockquote") {
        Some((BlockType::Quote, 0))
    } else {
        None
    }
}

fn contains_ci(hay: &[u8], needle: &str) -> bool {
    hay.windows(needle.len()).any(|w| w.eq_ignore_ascii_case(needle.as_bytes()))
}

impl Parse<'_> {
    fn close_block(&mut self) {
        let Some(b) = self.open_block.take() else { return };
        let count = self.ch.spans.len() - self.open_first_span;
        self.ch.blocks[b].span_count = count as u32;
        // Empty blocks are dropped: converters emit <p></p> by the dozen.
        if count == 0 && self.ch.blocks[b].kind != BlockType::Rule {
            self.ch.blocks.pop();
        }
        self.pending_space = false;
    }

    fn start_block(&mut self, mut kind: BlockType, level: u8) -> bool {
        self.close_block();
        if self.ch.blocks.len() >= MAX_BLOCKS {
            return false;
        }
        let mut indent = 0;
        let mut align = Align::Default;
        if let Some(top) = self.stack.last() {
            indent = top.list + top.quote;
            // A paragraph inside a blockquote IS the quote.
            if kind == BlockType::Paragraph && top.quote > 0 {
                kind = BlockType::Quote;
            }
            align = top.align;
        }
        self.ch.blocks.push(Block { first_span: self.ch.spans.len() as u32, span_count: 0, kind, level, indent: indent.min(6), align });
        self.open_block = Some(self.ch.blocks.len() - 1);
        self.open_first_span = self.ch.spans.len();
        true
    }

    /// Text outside any block still goes somewhere.
    fn ensure_block(&mut self) -> bool {
        self.open_block.is_some() || self.start_block(BlockType::Paragraph, 0)
    }

    fn style(&self) -> u8 {
        self.stack.last().map_or(0, |t| t.style)
    }

    /// One run in the style in force, joined to the previous span when the
    /// style is the same.
    fn add_text(&mut self, data: &[u8]) -> bool {
        if data.is_empty() {
            return true;
        }
        if !self.ensure_block() {
            return false;
        }
        let style = self.style();
        let at = self.ch.text.len() as u32;
        self.ch.text.extend_from_slice(data);
        if self.ch.spans.len() > self.open_first_span {
            let last = self.ch.spans.last_mut().unwrap();
            if last.style == style && last.offset + last.length == at {
                last.length += data.len() as u32;
                return true;
            }
        }
        if self.ch.spans.len() >= MAX_SPANS {
            return false;
        }
        self.ch.spans.push(Span { offset: at, length: data.len() as u32, style });
        true
    }

    /// Any whitespace run is one space, none at a block's start.
    fn add_run(&mut self, decoded: &[u8]) -> bool {
        let ws = |c: u8| matches!(c, b' ' | b'\t' | b'\n' | b'\r');
        let mut i = 0;
        while i < decoded.len() {
            if ws(decoded[i]) {
                self.pending_space = true;
                i += 1;
                continue;
            }
            let start = i;
            while i < decoded.len() && !ws(decoded[i]) {
                i += 1;
            }
            if std::mem::take(&mut self.pending_space) && self.open_block.is_some() && self.ch.spans.len() > self.open_first_span && !self.add_text(b" ") {
                return false;
            }
            if !self.add_text(&decoded[start..i]) {
                return false;
            }
        }
        true
    }

    #[allow(clippy::too_many_arguments)]
    fn push(&mut self, x: &Xml, add_style: u8, block: bool, list: bool, quote: bool, skip: bool, align: Align, hidden: bool) {
        if self.stack.len() >= STACK_MAX {
            return;
        }
        let below = self.stack.last().cloned().unwrap_or_default();
        let name = x.name();
        self.stack.push(Tag {
            style: below.style | add_style,
            // Inherited: a centred <div> centres what is inside it.
            align: if align != Align::Default { align } else { below.align },
            hidden: hidden || below.hidden,
            list: below.list + list as u8,
            quote: below.quote + quote as u8,
            block,
            skip,
            name: name[..name.len().min(15)].to_vec(),
        });
    }

    fn load_linked_sheet(&mut self, x: &Xml) {
        let Some(href) = x.attr("href").filter(|h| !h.is_empty()) else { return };
        // Either mark is enough.
        let sheet = x.attr("rel").is_some_and(|r| contains_ci(r, "stylesheet")) || x.attr("type").is_some_and(|t| contains_ci(t, "text/css"));
        if !sheet {
            return;
        }
        let Some(path) = resolve_path(&self.book.chapter_dir, href).filter(|p| p.len() < 512) else { return };
        let Some(index) = self.book.zip.find(&path) else { return };
        if let Some(text) = self.book.zip.extract(index, MAX_STYLESHEET).filter(|t| !t.is_empty()) {
            self.css.add(&text);
        }
    }

    /// A picture: its own block, the ZIP path as its text. <image> too, for
    /// the SVG cover pages.
    fn add_image(&mut self, x: &Xml) {
        let Some(href) = x.attr("src").or_else(|| x.attr("href")).filter(|h| !h.is_empty()) else { return };
        let Some(path) = resolve_path(&self.book.chapter_dir, href).filter(|p| p.len() < 512) else { return };
        self.close_block();
        if !self.start_block(BlockType::Image, 0) {
            return;
        }
        self.add_text(path.as_bytes());
        self.close_block();
    }

    fn open(&mut self, x: &Xml) {
        // Stylesheets before anything they style: <link> is in <head>.
        if x.is("link") {
            self.load_linked_sheet(x);
            if !x.self_closing {
                self.push(x, 0, false, false, false, false, Align::Default, false);
            }
            return;
        }
        if x.is("style") {
            if !x.self_closing {
                self.in_style = true;
                self.push(x, 0, false, false, false, false, Align::Default, false);
            }
            return;
        }
        let skip = ["script", "head", "title", "rt", "rp", "rtc"].iter().any(|t| x.is(t));
        if (skip || self.skip_depth > 0) && !x.self_closing {
            self.skip_depth += 1;
            self.push(x, 0, false, false, false, true, Align::Default, false);
            return;
        }
        if self.skip_depth > 0 {
            return;
        }
        let class = x.attr("class");
        let flags = self.css.lookup(x.name(), class);
        let hidden = flags & css::HIDDEN != 0;
        let align = if flags & css::CENTRE != 0 {
            Align::Centre
        } else if flags & css::RIGHT != 0 {
            Align::Right
        } else {
            Align::Default
        };
        if hidden || self.hidden_depth > 0 {
            if !x.self_closing {
                self.hidden_depth += 1;
                self.push(x, 0, false, false, false, false, align, true);
            }
            return;
        }
        if x.is("img") || x.is("image") {
            self.add_image(x);
            if !x.self_closing {
                self.push(x, 0, false, false, false, false, align, false);
            }
            return;
        }
        if x.is("br") {
            // A real newline; a space before a break is not a space.
            self.pending_space = false;
            if self.ensure_block() {
                self.add_text(b"\n");
            }
            if !x.self_closing {
                self.push(x, 0, false, false, false, false, align, false);
            }
            return;
        }
        if x.is("hr") {
            self.close_block();
            if self.start_block(BlockType::Rule, 0) {
                self.close_block();
            }
            if !x.self_closing {
                self.push(x, 0, false, false, false, false, align, false);
            }
            return;
        }
        let mut add = 0;
        if x.is("b") || x.is("strong") || flags & css::BOLD != 0 {
            add |= STYLE_BOLD;
        }
        if x.is("i") || x.is("em") || x.is("cite") || flags & css::ITALIC != 0 {
            add |= STYLE_ITALIC;
        }
        let list = x.is("ul") || x.is("ol");
        let quote = x.is("blockquote");
        let block = block_type_of(x);
        if !x.self_closing {
            self.push(x, add, block.is_some(), list, quote, false, align, false);
        }
        if let Some((kind, level)) = block {
            self.start_block(kind, level);
            // A self-closing block never got pushed: told its alignment again.
            if let Some(b) = self.open_block.filter(|_| align != Align::Default) {
                self.ch.blocks[b].align = align;
            }
        } else if list || quote {
            self.close_block();
        }
    }

    /// Unwinds to the matching open tag: an unclosed <i> must not italicise
    /// the rest of the book.
    fn close(&mut self, x: &Xml) {
        if self.in_style && x.is("style") {
            self.in_style = false;
        }
        let name = x.name();
        let Some(found) = self.stack.iter().rposition(|t| t.name == name) else { return };
        while self.stack.len() > found {
            let t = self.stack.pop().unwrap();
            if t.skip && self.skip_depth > 0 {
                self.skip_depth -= 1;
            }
            if t.hidden && self.hidden_depth > 0 {
                self.hidden_depth -= 1;
            }
            if t.block {
                self.close_block();
            }
        }
    }
}

/// Parses into `book`'s chapter; the document is not kept.
pub fn parse_chapter(book: &mut Book, xhtml: &[u8]) -> Chapter {
    let mut p = Parse {
        book,
        ch: Chapter::default(),
        stack: Vec::new(),
        open_block: None,
        open_first_span: 0,
        pending_space: false,
        skip_depth: 0,
        css: Css::default(),
        in_style: false,
        hidden_depth: 0,
    };
    let mut x = Xml::new(xhtml);
    while x.next() {
        match x.event {
            Event::Text => {
                if p.in_style {
                    p.css.add(x.text());
                    continue;
                }
                if p.skip_depth > 0 || p.hidden_depth > 0 {
                    continue;
                }
                if !p.add_run(&unescape(x.text())) {
                    break;
                }
            }
            Event::Open => p.open(&x),
            Event::Close => p.close(&x),
        }
    }
    p.close_block();
    p.ch
}
