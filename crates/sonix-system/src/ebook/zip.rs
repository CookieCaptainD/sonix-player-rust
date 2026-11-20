//! `epub_zip.c`: just enough ZIP to read an EPUB. The central directory is
//! read once; members are found by name and inflated whole (stored or
//! deflate) with the player's own tinfl.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};

const EOCD_SIGNATURE: u32 = 0x06054b50;
const EOCD_MIN: usize = 22;
/// 22 bytes plus a comment of up to 64 KB.
const EOCD_SEARCH: usize = 66 * 1024;
const CDH_SIGNATURE: u32 = 0x02014b50;
const CDH_MIN: usize = 46;
const LFH_SIGNATURE: u32 = 0x04034b50;
const LFH_MIN: usize = 30;
/// Bounds a damaged file's demands.
const ZIP_MAX_ENTRIES: u32 = 8192;
const ZIP_MAX_DIRECTORY: u32 = 4 * 1024 * 1024;

fn r16(p: &[u8]) -> u16 {
    u16::from_le_bytes([p[0], p[1]])
}

fn r32(p: &[u8]) -> u32 {
    u32::from_le_bytes([p[0], p[1], p[2], p[3]])
}

struct Entry {
    name: String,
    local_offset: u32,
    comp_size: u32,
    uncomp_size: u32,
    method: u16,
}

pub struct Zip {
    file: File,
    entries: Vec<Entry>,
}

fn read_at(f: &mut File, offset: u64, into: &mut [u8]) -> bool {
    f.seek(SeekFrom::Start(offset)).is_ok() && f.read_exact(into).is_ok()
}

/// Scanned backwards: a stored file could hold the signature too.
fn find_eocd(f: &mut File, size: u64) -> Option<(u32, u32, u32)> {
    let window = (size as usize).min(EOCD_SEARCH);
    if window < EOCD_MIN {
        return None;
    }
    let mut tail = vec![0u8; window];
    if !read_at(f, size - window as u64, &mut tail) {
        return None;
    }
    (EOCD_MIN..=window).map(|back| &tail[window - back..]).find(|p| r32(p) == EOCD_SIGNATURE).map(|p| (r16(&p[10..]) as u32, r32(&p[12..]), r32(&p[16..])))
}

impl Zip {
    pub fn open(path: &str) -> Option<Zip> {
        let mut file = File::open(path).ok()?;
        let size = file.seek(SeekFrom::End(0)).ok()?;
        if size < EOCD_MIN as u64 {
            return None;
        }
        let (count, dir_size, dir_offset) = find_eocd(&mut file, size)?;
        if count == 0 || count > ZIP_MAX_ENTRIES || dir_size > ZIP_MAX_DIRECTORY || dir_offset as u64 + dir_size as u64 > size {
            return None;
        }
        // The whole directory at once: one read, not a seek per entry.
        let mut dir = vec![0u8; dir_size as usize];
        if !read_at(&mut file, dir_offset as u64, &mut dir) {
            return None;
        }
        let mut entries = Vec::new();
        let mut at = 0usize;
        for _ in 0..count {
            if at + CDH_MIN > dir.len() {
                break;
            }
            let h = &dir[at..];
            if r32(h) != CDH_SIGNATURE {
                break;
            }
            let method = r16(&h[10..]);
            let name_len = r16(&h[28..]) as usize;
            let record = CDH_MIN + name_len + r16(&h[30..]) as usize + r16(&h[32..]) as usize;
            if at + record > dir.len() {
                break;
            }
            // Directories and methods this cannot inflate are skipped.
            if name_len > 0 && h[CDH_MIN + name_len - 1] != b'/' && (method == 0 || method == 8) {
                entries.push(Entry {
                    name: String::from_utf8_lossy(&h[CDH_MIN..CDH_MIN + name_len]).into_owned(),
                    local_offset: r32(&h[42..]),
                    comp_size: r32(&h[20..]),
                    uncomp_size: r32(&h[24..]),
                    method,
                });
            }
            at += record;
        }
        (!entries.is_empty()).then_some(Zip { file, entries })
    }

    pub fn count(&self) -> usize {
        self.entries.len()
    }

    pub fn name(&self, index: usize) -> Option<&str> {
        self.entries.get(index).map(|e| e.name.as_str())
    }

    pub fn find(&self, name: &str) -> Option<usize> {
        self.entries.iter().position(|e| e.name == name)
    }

    pub fn size(&self, index: usize) -> u32 {
        self.entries.get(index).map_or(0, |e| e.uncomp_size)
    }

    /// The member's bytes, None when bigger than `limit` or damaged.
    pub fn extract(&mut self, index: usize, limit: u32) -> Option<Vec<u8>> {
        let e = self.entries.get(index)?;
        if e.uncomp_size > limit {
            return None;
        }
        let (local, comp, uncomp, method) = (e.local_offset as u64, e.comp_size, e.uncomp_size, e.method);
        // The local header's own lengths count: writers differ in the extra field.
        let mut lfh = [0u8; LFH_MIN];
        if !read_at(&mut self.file, local, &mut lfh) || r32(&lfh) != LFH_SIGNATURE {
            return None;
        }
        let data_at = local + LFH_MIN as u64 + r16(&lfh[26..]) as u64 + r16(&lfh[28..]) as u64;
        let mut out = vec![0u8; uncomp as usize];
        if method == 0 {
            if comp != uncomp || !read_at(&mut self.file, data_at, &mut out) {
                return None;
            }
            return Some(out);
        }
        let mut packed = vec![0u8; comp as usize];
        if !read_at(&mut self.file, data_at, &mut packed) {
            return None;
        }
        (inflate_raw(&packed, &mut out) == Some(out.len())).then_some(out)
    }
}

/// A raw deflate stream (no zlib header) into a buffer of the known size.
#[cfg(unix)]
fn inflate_raw(src: &[u8], out: &mut [u8]) -> Option<usize> {
    use sonix_ffi::tinfl::*;
    let n = unsafe { tinfl_decompress_mem_to_mem(out.as_mut_ptr().cast(), out.len(), src.as_ptr().cast(), src.len(), TINFL_FLAG_USING_NON_WRAPPING_OUTPUT_BUF) };
    (n != TINFL_DECOMPRESS_MEM_TO_MEM_FAILED).then_some(n)
}

#[cfg(not(unix))]
fn inflate_raw(_: &[u8], _: &mut [u8]) -> Option<usize> {
    None
}

/// Builds a stored-only ZIP in memory, for tests elsewhere in the module.
#[cfg(test)]
pub fn build_stored(files: &[(&str, &[u8])]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut dir = Vec::new();
    for (name, data) in files {
        let offset = out.len() as u32;
        let crc = 0u32;
        let mut lfh = Vec::new();
        lfh.extend_from_slice(&LFH_SIGNATURE.to_le_bytes());
        lfh.extend_from_slice(&[20, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        lfh.extend_from_slice(&crc.to_le_bytes());
        lfh.extend_from_slice(&(data.len() as u32).to_le_bytes());
        lfh.extend_from_slice(&(data.len() as u32).to_le_bytes());
        lfh.extend_from_slice(&(name.len() as u16).to_le_bytes());
        lfh.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&lfh);
        out.extend_from_slice(name.as_bytes());
        out.extend_from_slice(data);
        dir.extend_from_slice(&CDH_SIGNATURE.to_le_bytes());
        dir.extend_from_slice(&[20, 0, 20, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        dir.extend_from_slice(&crc.to_le_bytes());
        dir.extend_from_slice(&(data.len() as u32).to_le_bytes());
        dir.extend_from_slice(&(data.len() as u32).to_le_bytes());
        dir.extend_from_slice(&(name.len() as u16).to_le_bytes());
        dir.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        dir.extend_from_slice(&offset.to_le_bytes());
        dir.extend_from_slice(name.as_bytes());
    }
    let dir_offset = out.len() as u32;
    out.extend_from_slice(&dir);
    out.extend_from_slice(&EOCD_SIGNATURE.to_le_bytes());
    out.extend_from_slice(&[0, 0, 0, 0]);
    out.extend_from_slice(&(files.len() as u16).to_le_bytes());
    out.extend_from_slice(&(files.len() as u16).to_le_bytes());
    out.extend_from_slice(&(dir.len() as u32).to_le_bytes());
    out.extend_from_slice(&dir_offset.to_le_bytes());
    out.extend_from_slice(&[0, 0]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stored_members() {
        let path = std::env::temp_dir().join(format!("sonix-zip-{}.zip", std::process::id()));
        std::fs::write(&path, build_stored(&[("a/", b""), ("a/b.txt", b"hello"), ("c", b"")])).unwrap();
        let mut z = Zip::open(&path.to_string_lossy()).unwrap();
        assert_eq!(z.count(), 2); // the directory entry is skipped
        let i = z.find("a/b.txt").unwrap();
        assert_eq!(z.size(i), 5);
        assert_eq!(z.extract(i, 100).as_deref(), Some(&b"hello"[..]));
        assert_eq!(z.extract(i, 4), None);
        let _ = std::fs::remove_file(path);
    }
}
