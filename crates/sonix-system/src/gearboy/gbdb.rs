//! `gbdb.c`: the Game Boy ROM catalogue. Which ROMs are in Games/GB and
//! Games/GBC, and what they are really called -- from the clrmamepro
//! databases (GB-Database.dat, GBC-Database.dat) by CRC32. CRCs are cached in
//! <sd>/.local/gearboy-cache/index.tsv against size and mtime.

use std::io::{BufRead, Read, Write};
use std::sync::Mutex;

const DIR_GB: &str = "Games/GB";
const DIR_GBC: &str = "Games/GBC";
const DIR_SAVES: &str = "Games/Saves";
const CACHE_DIR: &str = ".local/gearboy-cache";
const CACHE_FILE: &str = "index.tsv";
/// A cartridge is 32 KB to 8 MB; anything else is not read for its CRC.
const ROM_MIN_SIZE: u64 = 32 * 1024;
const ROM_MAX_SIZE: u64 = 8 * 1024 * 1024;
const CRC_CHUNK: usize = 32 * 1024;
pub const PATH_MAX: usize = 512;
pub const NAME_MAX: usize = 128;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Rom {
    pub path: String,
    /// From the database, or the cleaned-up file name.
    pub name: String,
    pub file: String,
    pub crc: u32,
    pub from_db: bool,
    /// In Games/GBC or ending in .gbc.
    pub color: bool,
}

static ROOT: Mutex<String> = Mutex::new(String::new());

fn root() -> Option<String> {
    Some(ROOT.lock().unwrap_or_else(|e| e.into_inner()).clone()).filter(|r| !r.is_empty())
}

pub fn set_root(sd_root: &str) {
    *ROOT.lock().unwrap_or_else(|e| e.into_inner()) = sd_root.to_string();
}

/// <card>/Games/Saves, "" without a card.
pub fn saves_dir() -> String {
    root().map_or(String::new(), |r| format!("{r}/{DIR_SAVES}"))
}

/// <card>/Games/Bios, "" without a card.
pub fn bios_dir() -> String {
    root().map_or(String::new(), |r| format!("{r}/Games/Bios"))
}

/// Where the databases live; SONIX_GBDB_DIR moves it.
pub fn db_dir() -> String {
    std::env::var("SONIX_GBDB_DIR").ok().filter(|d| !d.is_empty()).unwrap_or_else(|| format!("{}/components", crate::core::respath::SONIX_RESOURCE_DIR))
}

/// PKZIP/PNG CRC32, as the databases carry.
pub fn crc32(mut crc: u32, data: &[u8]) -> u32 {
    static TABLE: std::sync::OnceLock<[u32; 256]> = std::sync::OnceLock::new();
    let t = TABLE.get_or_init(|| {
        let mut t = [0u32; 256];
        for (i, e) in t.iter_mut().enumerate() {
            let mut c = i as u32;
            for _ in 0..8 {
                c = if c & 1 != 0 { 0xEDB88320 ^ (c >> 1) } else { c >> 1 };
            }
            *e = c;
        }
        t
    });
    crc = !crc;
    for &b in data {
        crc = t[((crc ^ b as u32) & 0xFF) as usize] ^ (crc >> 8);
    }
    !crc
}

/// A file's CRC32, 0 when unreadable.
pub fn crc32_file(path: &str) -> u32 {
    let Ok(mut f) = std::fs::File::open(path) else { return 0 };
    let mut buf = vec![0u8; CRC_CHUNK];
    let mut crc = 0;
    loop {
        match f.read(&mut buf) {
            Ok(0) | Err(_) => return crc,
            Ok(n) => crc = crc32(crc, &buf[..n]),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct CacheEntry {
    crc: u32,
    size: i64,
    mtime: i64,
    path: String,
    name: String,
}

fn cache_path(root: &str) -> String {
    format!("{root}/{CACHE_DIR}/{CACHE_FILE}")
}

/// crc, size, mtime, path, name; tab-separated, empty fields kept.
fn parse_cache(text: &str) -> Vec<CacheEntry> {
    text.lines()
        .filter_map(|line| {
            let f: Vec<&str> = line.splitn(5, '\t').collect();
            if f.len() < 5 || f[3].is_empty() {
                return None;
            }
            Some(CacheEntry {
                crc: u32::from_str_radix(f[0].trim(), 16).unwrap_or(0),
                size: f[1].trim().parse().unwrap_or(0),
                mtime: f[2].trim().parse().unwrap_or(0),
                path: f[3].to_string(),
                name: f[4].to_string(),
            })
        })
        .collect()
}

/// Written to a temporary file and renamed: a power loss leaves the old one.
fn cache_save(entries: &[CacheEntry], root: &str) {
    let _ = std::fs::create_dir(format!("{root}/.local"));
    let _ = std::fs::create_dir(format!("{root}/{CACHE_DIR}"));
    let path = cache_path(root);
    let tmp = format!("{path}.new");
    let mut text = String::new();
    for e in entries {
        text.push_str(&format!("{:08X}\t{}\t{}\t{}\t{}\n", e.crc, e.size, e.mtime, e.path, e.name));
    }
    if let Err(e) = std::fs::File::create(&tmp).and_then(|mut f| f.write_all(text.as_bytes())) {
        crate::log_err!("gbdb: the cache cannot be written ({tmp}): {e}");
        return;
    }
    if let Err(e) = std::fs::rename(&tmp, &path) {
        crate::log_err!("gbdb: the cache cannot be renamed: {e}");
        let _ = std::fs::remove_file(&tmp);
    }
}

/// `name "..."` on its own line (not the `rom ( name ...` one).
fn parse_quoted_name(line: &str) -> Option<String> {
    let p = line.trim_start_matches([' ', '\t']).strip_prefix("name ")?;
    let start = p.find('"')? + 1;
    let end = p.rfind('"')?;
    (end > start).then(|| {
        let s = &p[start..end];
        let mut n = s.len().min(NAME_MAX - 1);
        while !s.is_char_boundary(n) {
            n -= 1;
        }
        s[..n].to_string()
    })
}

/// One pass over a .dat, naming the CRCs looked for.
fn scan_dat(reader: impl BufRead, wanted: &mut [(u32, Option<String>)]) {
    let mut game = String::new();
    for line in reader.split(b'\n').map_while(Result::ok) {
        let line = String::from_utf8_lossy(&line);
        if let Some(n) = parse_quoted_name(&line) {
            game = n;
            continue;
        }
        let Some(at) = line.find(" crc ") else { continue };
        if game.is_empty() {
            continue;
        }
        let hex: String = line[at + 5..].trim_start().chars().take_while(char::is_ascii_hexdigit).collect();
        let crc = u32::from_str_radix(&hex, 16).unwrap_or(0);
        for w in wanted.iter_mut().filter(|w| w.1.is_none() && w.0 == crc) {
            w.1 = Some(game.clone());
        }
    }
}

fn resolve_names(wanted: &mut [(u32, Option<String>)]) {
    let dir = db_dir();
    // Collections ship either spelling.
    for name in ["GB-Database.dat", "GBDatabase.dat", "GBC-Database.dat", "GBCDatabase.dat"] {
        if let Ok(f) = std::fs::File::open(format!("{dir}/{name}")) {
            scan_dat(std::io::BufReader::new(f), wanted);
        }
    }
}

/// `pkmn_red-uv.gb` -> `pkmn red-uv`.
pub fn name_from_file(file: &str) -> String {
    let stem = match file.rfind('.') {
        Some(d) if d > 0 => &file[..d],
        _ => file,
    };
    stem.replace(['_', '.'], " ")
}

fn has_ext(name: &str, ext: &str) -> bool {
    name.len() > ext.len() && name.as_bytes()[name.len() - ext.len()..].eq_ignore_ascii_case(ext.as_bytes())
}

fn stat(path: &str) -> Option<(i64, i64)> {
    let m = std::fs::metadata(path).ok()?;
    let mtime = m.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0, |d| d.as_secs() as i64);
    Some((m.len() as i64, mtime))
}

fn collect_dir(list: &mut Vec<Rom>, root: &str, subdir: &str, color_dir: bool) {
    let dir = format!("{root}/{subdir}");
    let Ok(rd) = std::fs::read_dir(&dir) else { return };
    for de in rd.flatten() {
        let name = de.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') {
            continue;
        }
        let (gb, gbc) = (has_ext(&name, ".gb"), has_ext(&name, ".gbc"));
        if !gb && !gbc {
            continue;
        }
        let path = format!("{dir}/{name}");
        // An impossible size is rejected before reading 8 MB for nothing.
        match std::fs::metadata(&path) {
            Ok(m) if m.is_file() && (ROM_MIN_SIZE..=ROM_MAX_SIZE).contains(&m.len()) => {}
            _ => continue,
        }
        list.push(Rom { path, file: name, color: gbc || color_dir, ..Default::default() });
    }
}

/// Scans, computes missing CRCs, resolves names; sorted by name. None
/// without a card. `progress(done, total)` returning false stops the scan.
/// Not on the UI thread: the first time it reads every ROM.
pub fn scan(mut progress: Option<&mut dyn FnMut(usize, usize) -> bool>) -> Option<Vec<Rom>> {
    let root = root()?;
    let mut list = Vec::new();
    collect_dir(&mut list, &root, DIR_GB, false);
    collect_dir(&mut list, &root, DIR_GBC, true);
    crate::log_err!("gbdb: {root}/{DIR_GB} + {root}/{DIR_GBC} -> {} ROM", list.len());
    if list.is_empty() {
        return Some(list);
    }
    let cache = std::fs::read_to_string(cache_path(&root)).map(|t| parse_cache(&t)).unwrap_or_default();
    let total = list.len();
    let mut stopped = false;
    let mut wanted: Vec<(u32, Option<String>)> = Vec::new();
    for i in 0..total {
        let r = &mut list[i];
        let Some((size, mtime)) = stat(&r.path) else { continue };
        if let Some(hit) = cache.iter().find(|e| e.size == size && e.mtime == mtime && e.path == r.path) {
            r.crc = hit.crc;
            if !hit.name.is_empty() {
                r.name = hit.name.clone();
                r.from_db = true;
            }
            continue;
        }
        if let Some(p) = progress.as_mut() {
            if !p(i, total) {
                stopped = true;
                break;
            }
        }
        r.crc = crc32_file(&r.path);
        if r.crc != 0 {
            wanted.push((r.crc, None));
        }
    }
    // One sweep of the databases for every new CRC; none from the second launch.
    if !wanted.is_empty() {
        resolve_names(&mut wanted);
        for r in list.iter_mut().filter(|r| !r.from_db && r.crc != 0) {
            if let Some(n) = wanted.iter().find(|w| w.0 == r.crc).and_then(|w| w.1.clone()) {
                r.name = n;
                r.from_db = true;
            }
        }
    }
    for r in list.iter_mut().filter(|r| r.name.is_empty()) {
        r.name = name_from_file(&r.file);
    }
    // Rewritten from the fresh list: deleted ROMs drop out.
    let fresh: Vec<CacheEntry> = list
        .iter()
        .filter(|r| r.crc != 0)
        .filter_map(|r| stat(&r.path).map(|(size, mtime)| CacheEntry { crc: r.crc, size, mtime, path: r.path.clone(), name: if r.from_db { r.name.clone() } else { String::new() } }))
        .collect();
    cache_save(&fresh, &root);
    list.sort_by(|a, b| a.name.to_ascii_lowercase().cmp(&b.name.to_ascii_lowercase()).then_with(|| a.path.cmp(&b.path)));
    if let Some(p) = progress.as_mut().filter(|_| !stopped) {
        p(total, total);
    }
    Some(list)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc_and_names() {
        assert_eq!(crc32(0, b"123456789"), 0xCBF43926);
        assert_eq!(name_from_file("pkmn_red-uv.gb"), "pkmn red-uv");
        assert_eq!(name_from_file(".gb"), " gb");
        let dat = "game (\n\tname \"Tetris (World)\"\n\trom ( name \"Tetris.gb\" size 32768 crc 46DF91AD md5 x )\n)\n";
        let mut wanted = vec![(0x46DF91AD, None), (1, None)];
        scan_dat(dat.as_bytes(), &mut wanted);
        assert_eq!(wanted[0].1.as_deref(), Some("Tetris (World)"));
        assert_eq!(wanted[1].1, None);
        let c = parse_cache("0000ABCD\t32768\t5\t/x/a.gb\t\nbad line\n");
        assert_eq!(c, vec![CacheEntry { crc: 0xABCD, size: 32768, mtime: 5, path: "/x/a.gb".into(), name: String::new() }]);
    }

    #[test]
    fn scan_with_cache() {
        let dir = std::env::temp_dir().join(format!("sonix-gbdb-{}", std::process::id()));
        let root = dir.to_string_lossy().into_owned();
        std::fs::create_dir_all(dir.join("Games/GBC")).unwrap();
        std::fs::write(dir.join("Games/GBC/zelda_dx.gb"), vec![1u8; 32 * 1024]).unwrap();
        std::fs::write(dir.join("Games/GBC/tiny.gb"), b"x").unwrap();
        set_root(&root);
        let mut calls = 0;
        let mut p = |_d: usize, _t: usize| {
            calls += 1;
            true
        };
        let roms = scan(Some(&mut p)).unwrap();
        assert_eq!(roms.len(), 1);
        assert_eq!((roms[0].name.as_str(), roms[0].color, roms[0].from_db), ("zelda dx", true, false));
        assert_eq!(calls, 2);
        assert!(std::fs::read_to_string(cache_path(&root)).unwrap().contains("zelda_dx.gb"));
        set_root("");
        assert!(scan(None).is_none());
        let _ = std::fs::remove_dir_all(dir);
    }
}
