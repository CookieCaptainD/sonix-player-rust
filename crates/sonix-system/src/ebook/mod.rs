//! `src/system/ebook`: an EPUB, opened one chapter at a time. The book keeps
//! its metadata, spine and table of contents (a few tens of KB); the chapter
//! holds the text of the one chapter being read and is dropped whole at every
//! chapter change -- nothing holds the whole book. The C arenas become owned
//! buffers: dropping them returns large blocks to the kernel the same way
//! (glibc maps anything past its threshold).
//!
//! No LVGL here: blocks of styled text out, pagination in the GUI. EPUB 2
//! and 3 reflowable, paragraphs, headings, emphasis, lists, quotes, images,
//! the visible bits of CSS, the TOC. Not embedded fonts, JS, fixed layout, DRM.

pub mod bookmarks;
pub mod css;
pub mod opf;
pub mod xhtml;
pub mod xml;
pub mod zip;

use zip::Zip;

/// Ceilings, so a damaged file asks for bounded memory.
pub const MAX_SPINE: usize = 4096;
pub const MAX_TOC: usize = 2048;
pub const MAX_OPF: u32 = 4 * 1024 * 1024;
pub const MAX_CHAPTER: u32 = 8 * 1024 * 1024;
pub const MAX_COVER: u32 = 8 * 1024 * 1024;
/// An illustration is not entitled to a cover's size.
pub const MAX_IMAGE: u32 = 4 * 1024 * 1024;
pub const MAX_STYLESHEET: u32 = 512 * 1024;

pub const STYLE_BOLD: u8 = 0x01;
pub const STYLE_ITALIC: u8 = 0x02;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u8)]
pub enum BlockType {
    #[default]
    Paragraph = 0,
    /// `level` says which.
    Heading,
    Quote,
    /// The bullet or number already in the text.
    ListItem,
    /// A line, no text.
    Rule,
    /// The span text is the path inside the ZIP.
    Image,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u8)]
pub enum Align {
    #[default]
    Default = 0,
    Centre,
    Right,
}

/// A run of text in one style, in the chapter's text pool.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Span {
    pub offset: u32,
    pub length: u32,
    pub style: u8,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Block {
    pub first_span: u32,
    pub span_count: u32,
    pub kind: BlockType,
    /// 1..6 for a heading.
    pub level: u8,
    /// Nesting of lists and quotes.
    pub indent: u8,
    pub align: Align,
}

/// Where the reader is.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Position {
    pub spine: u32,
    pub block: u32,
    pub offset: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TocEntry {
    pub label: String,
    pub spine: u32,
    /// 0 for a top-level entry.
    pub depth: u8,
}

/// One chapter: blocks of spans over one text pool.
#[derive(Default)]
pub struct Chapter {
    pub blocks: Vec<Block>,
    pub spans: Vec<Span>,
    pub text: Vec<u8>,
}

impl Chapter {
    /// The text of one span.
    pub fn span_text(&self, s: &Span) -> &[u8] {
        let a = s.offset as usize;
        self.text.get(a..a + s.length as usize).unwrap_or(&[])
    }

    fn bytes(&self) -> usize {
        self.blocks.capacity() * std::mem::size_of::<Block>() + self.spans.capacity() * std::mem::size_of::<Span>() + self.text.capacity()
    }
}

pub struct Book {
    zip: Zip,
    path: String,
    title: Option<String>,
    author: Option<String>,
    language: Option<String>,
    /// The spine runs right to left.
    rtl: bool,
    /// What hrefs in the OPF are relative to.
    opf_dir: String,
    /// The folder the current chapter is in.
    chapter_dir: String,
    spine: Vec<String>,
    weights: Option<(Vec<u32>, u64)>,
    toc: Vec<TocEntry>,
    cover_path: Option<String>,
    cover: Option<Vec<u8>>,
    chapter: Option<Chapter>,
    chapter_index: u32,
}

impl Book {
    /// container.xml, the OPF and the TOC read; no chapter loaded.
    pub fn open(path: &str) -> Option<Book> {
        if path.is_empty() {
            return None;
        }
        let zip = Zip::open(path)?;
        let mut b = Book {
            zip,
            path: path.to_string(),
            title: None,
            author: None,
            language: None,
            rtl: false,
            opf_dir: String::new(),
            chapter_dir: String::new(),
            spine: Vec::new(),
            weights: None,
            toc: Vec::new(),
            cover_path: None,
            cover: None,
            chapter: None,
            chapter_index: 0,
        };
        if !b.read_structure() {
            return None;
        }
        if b.title.is_none() {
            // Shelved under its file name.
            b.title = Some(path.rsplit('/').next().unwrap_or(path).to_string());
        }
        Some(b)
    }

    pub fn title(&self) -> &str {
        self.title.as_deref().unwrap_or("")
    }

    pub fn author(&self) -> &str {
        self.author.as_deref().unwrap_or("")
    }

    pub fn path(&self) -> &str {
        &self.path
    }

    /// dc:language "ja", "ja-JP": set in the Japanese face.
    pub fn is_japanese(&self) -> bool {
        let l = self.language.as_deref().unwrap_or("").as_bytes();
        l.len() >= 2 && l[..2].eq_ignore_ascii_case(b"ja") && matches!(l.get(2), None | Some(b'-') | Some(b'_'))
    }

    /// dc:language "ko", "ko-KR": used to guide ebook font selection.
    pub fn is_korean(&self) -> bool {
        let l = self.language.as_deref().unwrap_or("").as_bytes();
        l.len() >= 2 && l[..2].eq_ignore_ascii_case(b"ko") && matches!(l.get(2), None | Some(b'-') | Some(b'_'))
    }

    /// Japanese with a right-to-left spine: vertical columns.
    pub fn is_vertical(&self) -> bool {
        self.rtl && self.is_japanese()
    }

    pub fn spine_count(&self) -> u32 {
        self.spine.len() as u32
    }

    pub fn toc(&self) -> &[TocEntry] {
        &self.toc
    }

    fn weights(&mut self) -> &(Vec<u32>, u64) {
        if self.weights.is_none() {
            let w: Vec<u32> = self.spine.iter().map(|p| self.zip.find(p).map_or(0, |i| self.zip.size(i))).collect();
            let total = w.iter().map(|&x| x as u64).sum();
            self.weights = Some((w, total));
        }
        self.weights.as_ref().unwrap()
    }

    /// The chapter's unpacked size: a weight for "how far in".
    pub fn chapter_weight(&mut self, spine: u32) -> u32 {
        self.weights().0.get(spine as usize).copied().unwrap_or(0)
    }

    pub fn weight_before(&mut self, spine: u32) -> u64 {
        let w = &self.weights().0;
        w[..(spine as usize).min(w.len())].iter().map(|&x| x as u64).sum()
    }

    pub fn book_weight(&mut self) -> u64 {
        self.weights().1
    }

    /// The cover as it sits in the EPUB, undecoded; kept with the book.
    pub fn cover_bytes(&mut self) -> Option<&[u8]> {
        if self.cover.is_none() {
            let path = self.cover_path.clone()?;
            let i = self.zip.find(&path)?;
            self.cover = self.zip.extract(i, MAX_COVER);
        }
        self.cover.as_deref()
    }

    /// One image an Image block names, for whoever decodes it.
    pub fn load_image(&mut self, zip_path: &str) -> Option<Vec<u8>> {
        let i = self.zip.find(zip_path)?;
        self.zip.extract(i, MAX_IMAGE).filter(|b| !b.is_empty())
    }

    /// Drops the chapter loaded and loads this one; the old one is gone
    /// either way.
    pub fn open_chapter(&mut self, spine: u32) -> bool {
        if spine as usize >= self.spine.len() {
            return false;
        }
        self.close_chapter();
        let path = self.spine[spine as usize].clone();
        let Some(i) = self.zip.find(&path) else { return false };
        let Some(doc) = self.zip.extract(i, MAX_CHAPTER) else { return false };
        // Its own hrefs resolve against its folder.
        self.chapter_dir = path.rfind('/').map_or(String::new(), |s| path[..=s].to_string());
        self.chapter_dir.truncate(511);
        let ch = xhtml::parse_chapter(self, &doc);
        self.chapter = Some(ch);
        self.chapter_index = spine;
        true
    }

    pub fn close_chapter(&mut self) {
        self.chapter = None;
    }

    pub fn chapter_index(&self) -> u32 {
        self.chapter_index
    }

    pub fn chapter(&self) -> Option<&Chapter> {
        self.chapter.as_ref()
    }

    pub fn book_bytes(&self) -> usize {
        self.spine.iter().map(|s| s.capacity()).sum::<usize>() + self.toc.iter().map(|t| t.label.capacity() + std::mem::size_of::<TocEntry>()).sum::<usize>() + self.cover.as_ref().map_or(0, |c| c.capacity())
    }

    pub fn chapter_bytes(&self) -> usize {
        self.chapter.as_ref().map_or(0, Chapter::bytes)
    }

    pub fn log_memory(&self, when: &str) {
        let (b, c) = (self.book_bytes(), self.chapter_bytes());
        crate::log_err!("ebook memory ({when}): book {} KB, chapter {} KB, total {} KB", b / 1024, c / 1024, (b + c) / 1024);
    }
}

/// For the shelf: the cover and the title without keeping the book.
pub fn peek_cover(path: &str) -> Option<(Vec<u8>, String)> {
    let mut b = Book::open(path)?;
    let title = b.title().to_string();
    let cover = b.cover_bytes().map(<[u8]>::to_vec).unwrap_or_default();
    Some((cover, title))
}

#[cfg(test)]
mod tests {
    use super::*;

    const CONTAINER: &[u8] = br#"<?xml version="1.0"?><container><rootfiles><rootfile full-path="OEBPS/content.opf" media-type="application/oebps-package+xml"/></rootfiles></container>"#;
    const OPF: &[u8] = br#"<package><metadata><dc:title> Il libro </dc:title><dc:creator>Dante</dc:creator><dc:language>ja-JP</dc:language><meta name="cover" content="cov"/></metadata>
<manifest><item id="c1" href="text/ch1.xhtml" media-type="application/xhtml+xml"/><item id="c2" href="text/missing.xhtml"/><item id="nav" href="nav.xhtml" properties="nav"/><item id="cov" href="img/cover.jpg"/><item id="css" href="style.css"/></manifest>
<spine page-progression-direction="rtl"><itemref idref="c1"/><itemref idref="c2"/></spine></package>"#;
    const NAV: &[u8] = br#"<html><body><nav epub:type="toc"><ol><li><a href="text/ch1.xhtml#x">Capitolo &amp; uno</a><ol><li><a href="text/ch1.xhtml">Sub</a></li></ol></li></ol></nav><nav><ol><li><a href="text/ch1.xhtml">Landmark</a></li></ol></nav></body></html>"#;
    const CH1: &[u8] = br#"<html><head><title>NO</title><link rel="stylesheet" href="../style.css"/><style>.c{text-align:center}</style><title>NO2</title></head>
<body>loose <h2>Head</h2><p class="c">Hello   <i>wide</i> <span class="b">world</span><br/>next</p><p></p><blockquote><p>Quoted</p></blockquote><hr/><img src="../img/a.png"/><p class="hide">secret<b>x</b></p><ul><li>one</li></ul><ruby>kan<rt>reading</rt></ruby></body></html>"#;

    #[test]
    fn whole_book() {
        let path = std::env::temp_dir().join(format!("sonix-book-{}.epub", std::process::id()));
        let zipped = zip::build_stored(&[
            ("META-INF/container.xml", CONTAINER),
            ("OEBPS/content.opf", OPF),
            ("OEBPS/nav.xhtml", NAV),
            ("OEBPS/text/ch1.xhtml", CH1),
            ("OEBPS/style.css", b".b { font-weight: bold } .hide { display: none }"),
            ("OEBPS/img/cover.jpg", b"\xff\xd8jpeg"),
        ]);
        std::fs::write(&path, zipped).unwrap();
        let mut b = Book::open(&path.to_string_lossy()).unwrap();
        assert_eq!((b.title(), b.author()), ("Il libro", "Dante"));
        assert!(b.is_japanese() && b.is_vertical());
        assert_eq!(b.spine_count(), 1); // the missing chapter is dropped
        assert_eq!(b.toc().len(), 2);
        assert_eq!((b.toc()[0].label.as_str(), b.toc()[0].depth, b.toc()[1].depth), ("Capitolo & uno", 0, 1));
        assert_eq!(b.cover_bytes(), Some(&b"\xff\xd8jpeg"[..]));
        assert_eq!(b.book_weight(), CH1.len() as u64);
        assert!(b.open_chapter(0));
        let ch = b.chapter().unwrap();
        let texts: Vec<(BlockType, String)> = ch
            .blocks
            .iter()
            .map(|bl| {
                let t: Vec<u8> = (bl.first_span..bl.first_span + bl.span_count).flat_map(|i| ch.span_text(&ch.spans[i as usize]).to_vec()).collect();
                (bl.kind, String::from_utf8_lossy(&t).into_owned())
            })
            .collect();
        assert_eq!(
            texts,
            vec![
                (BlockType::Paragraph, "loose".into()),
                (BlockType::Heading, "Head".into()),
                (BlockType::Paragraph, "Hello wide world\nnext".into()),
                (BlockType::Quote, "Quoted".into()),
                (BlockType::Rule, "".into()),
                (BlockType::Image, "OEBPS/img/a.png".into()),
                (BlockType::ListItem, "one".into()),
                (BlockType::Paragraph, "kan".into()),
            ]
        );
        assert_eq!(ch.blocks[2].align, Align::Centre);
        let styles: Vec<u8> = (ch.blocks[2].first_span..ch.blocks[2].first_span + ch.blocks[2].span_count).map(|i| ch.spans[i as usize].style).collect();
        // The space owed before a word takes the word's style.
        assert_eq!(styles, vec![0, STYLE_ITALIC, STYLE_BOLD, 0]);
        // Out of range is refused before anything is dropped.
        assert!(!b.open_chapter(5));
        assert!(b.chapter().is_some());
        b.close_chapter();
        assert_eq!(b.chapter_bytes(), 0);
        assert_eq!(peek_cover(&path.to_string_lossy()).map(|c| c.1), Some("Il libro".to_string()));
        let _ = std::fs::remove_file(path);
    }
}
