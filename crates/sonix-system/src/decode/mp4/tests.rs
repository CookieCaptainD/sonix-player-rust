use super::*;

fn bx(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let mut v = ((body.len() + 8) as u32).to_be_bytes().to_vec();
    v.extend_from_slice(kind);
    v.extend_from_slice(body);
    v
}

/// A FullBox, version 0.
fn full(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let mut b = vec![0u8; 4];
    b.extend_from_slice(body);
    bx(kind, &b)
}

fn u32s(v: &[u32]) -> Vec<u8> {
    v.iter().flat_map(|x| x.to_be_bytes()).collect()
}

fn cat(parts: &[Vec<u8>]) -> Vec<u8> {
    parts.concat()
}

fn data(kind: u32, payload: &[u8]) -> Vec<u8> {
    let mut b = u32s(&[kind, 0]);
    b.extend_from_slice(payload);
    bx(b"data", &b)
}

const SIZES: [u32; 5] = [10, 20, 30, 40, 50];
const PNG: &[u8] = b"\x89PNG fake image";

/// ftyp, mdat (five AAC frames and two chapter titles), moov.
fn book() -> Vec<u8> {
    let ftyp = bx(b"ftyp", b"M4A \0\0\0\0M4A ");
    let mut payload = Vec::new();
    for (i, &s) in SIZES.iter().enumerate() {
        payload.extend(std::iter::repeat(i as u8 + 1).take(s as usize));
    }
    let titles_at = payload.len();
    payload.extend_from_slice(b"\0\x05Intro\0\x04Main");
    let mdat_body = ftyp.len() as u32 + 8;
    let mdat = bx(b"mdat", &payload);

    let mvhd = full(b"mvhd", &u32s(&[0, 0, 1000, 116, 0x10000]));
    let mut entry = vec![0u8; 28];
    entry[16..18].copy_from_slice(&2u16.to_be_bytes());
    entry[24..28].copy_from_slice(&(44100u32 << 16).to_be_bytes());
    let mut esds = vec![0x03, 22, 0, 1, 0];
    esds.extend_from_slice(&[0x04, 15, 0x40, 0x15, 0, 0, 0]);
    esds.extend_from_slice(&u32s(&[128_000, 128_000]));
    esds.extend_from_slice(&[0x05, 2, 0x12, 0x10]);
    entry.extend(full(b"esds", &esds));
    let stsd = full(b"stsd", &cat(&[u32s(&[1]), bx(b"mp4a", &entry)]));

    let audio_stbl = bx(
        b"stbl",
        &cat(&[
            stsd,
            full(b"stts", &u32s(&[1, 5, 1024])),
            full(b"stsc", &u32s(&[2, 1, 2, 1, 2, 3, 1])),
            full(b"stsz", &u32s(&[0, 5, 10, 20, 30, 40, 50])),
            full(b"stco", &u32s(&[2, mdat_body, mdat_body + 30])),
        ]),
    );
    let audio = bx(
        b"trak",
        &cat(&[
            full(b"tkhd", &u32s(&[0, 0, 1, 0, 0])),
            bx(b"edts", &full(b"elst", &u32s(&[1, 116, 2112, 0x10000]))),
            bx(b"tref", &bx(b"chap", &u32s(&[2]))),
            bx(
                b"mdia",
                &cat(&[
                    full(b"mdhd", &u32s(&[0, 0, 44100, 5120, 0])),
                    full(b"hdlr", &cat(&[u32s(&[0]), b"soun".to_vec(), vec![0; 12]])),
                    bx(b"minf", &audio_stbl),
                ]),
            ),
        ]),
    );
    let text_stbl = bx(
        b"stbl",
        &cat(&[
            full(b"stsd", &u32s(&[0])),
            full(b"stts", &u32s(&[1, 2, 50])),
            full(b"stsc", &u32s(&[1, 1, 2, 1])),
            full(b"stsz", &u32s(&[0, 2, 7, 6])),
            full(b"stco", &u32s(&[1, mdat_body + titles_at as u32])),
        ]),
    );
    let text = bx(
        b"trak",
        &cat(&[
            full(b"tkhd", &u32s(&[0, 0, 2, 0, 0])),
            bx(
                b"mdia",
                &cat(&[
                    full(b"mdhd", &u32s(&[0, 0, 1000, 100, 0])),
                    full(b"hdlr", &cat(&[u32s(&[0]), b"text".to_vec(), vec![0; 12]])),
                    bx(b"minf", &text_stbl),
                ]),
            ),
        ]),
    );
    let freeform = |name: &str, value: &str| {
        bx(
            b"----",
            &cat(&[full(b"mean", b"com.apple.iTunes"), full(b"name", name.as_bytes()), data(1, value.as_bytes())]),
        )
    };
    let ilst = bx(
        b"ilst",
        &cat(&[
            bx(b"\xA9nam", &data(1, b"Book")),
            bx(b"trkn", &data(0, &[0, 0, 0, 3, 0, 9, 0, 0])),
            bx(b"gnre", &data(0, &[0, 9])),
            bx(b"\xA9day", &data(1, b"2019-05-01")),
            bx(b"desc", &data(1, b"short")),
            bx(b"ldes", &data(1, b"the long one")),
            freeform("iTunSMPB", " 00000000 00000840 000001CA 0000000000001000"),
            freeform("replaygain_track_gain", "-6.5 dB"),
            bx(b"covr", &data(14, PNG)),
        ]),
    );
    let meta = full(b"meta", &cat(&[full(b"hdlr", &cat(&[u32s(&[0]), b"mdir".to_vec(), vec![0; 12]])), ilst]));
    let moov = bx(b"moov", &cat(&[mvhd, audio, text, bx(b"udta", &meta)]));
    cat(&[ftyp, mdat, moov])
}

fn temp(name: &str, data: &[u8]) -> String {
    let p = std::env::temp_dir().join(format!("sonix-mp4-{}-{name}", std::process::id()));
    std::fs::write(&p, data).unwrap();
    p.to_string_lossy().into_owned()
}

#[test]
fn audio_track_and_frames() {
    let p = temp("a.m4b", &book());
    assert!(probe(&p));
    let mut m = Mp4::open(&p).unwrap();
    assert_eq!(m.codec(), Codec::Aac);
    assert_eq!(m.audio_config(), &[0x12, 0x10]);
    assert_eq!((m.sample_rate(), m.channels(), m.frame_count()), (44100, 2, 5));
    assert_eq!(m.bitrate_kbps(), 128);
    assert!(!m.has_video());
    assert!((m.duration_seconds() - 5120.0 / 44100.0).abs() < 1e-9);

    // In order (the carried-forward path) and out of order (the chunk walk).
    let mut buf = [0u8; 64];
    for i in [0u32, 1, 2, 3, 4, 3, 0, 4] {
        let n = m.read_frame(i, &mut buf).unwrap();
        assert_eq!(n, SIZES[i as usize] as usize);
        assert!(buf[..n].iter().all(|&b| b == i as u8 + 1), "frame {i}");
    }
    assert_eq!(m.read_frame(4, &mut buf[..10]), Err(Some(50)));
    assert_eq!(m.read_frame(5, &mut buf), Err(None));

    assert!((m.frame_time(2) - 2048.0 / 44100.0).abs() < 1e-9);
    assert_eq!(m.frame_at_time(0.0), 0);
    assert_eq!(m.frame_at_time(2100.0 / 44100.0), 2);
    assert_eq!(m.frame_at_time(10.0), 4);
    // iTunSMPB wins over the edit list.
    assert_eq!(m.gapless(), Some((0x840, 0x1000, 44100)));
    std::fs::remove_file(&p).unwrap();
}

#[test]
fn chapters_and_tags() {
    let p = temp("b.m4b", &book());
    let m = Mp4::open(&p).unwrap();
    assert_eq!(
        m.chapters(),
        &[Chapter { start: 0.0, title: "Intro".into() }, Chapter { start: 0.05, title: "Main".into() }]
    );
    assert_eq!(m.chapter_at_time(0.01), Some(0));
    assert_eq!(m.chapter_at_time(0.06), Some(1));

    assert_eq!(m.title(), "Book");
    assert_eq!(m.track_number(), 3);
    assert_eq!(m.genre(), "Jazz");
    assert_eq!(m.year(), 2019);
    assert_eq!(m.description(), Some(("the long one", 3)));
    assert_eq!(m.freeform("REPLAYGAIN_TRACK_GAIN"), Some("-6.5 dB"));
    assert_eq!(m.freeform("iTunSMPB"), None); // kept apart, for gapless
    let (off, size, png) = m.cover_art().unwrap();
    assert!(png);
    let data = book();
    assert_eq!(&data[off as usize..off as usize + size as usize], PNG);
    std::fs::remove_file(&p).unwrap();
}

#[test]
fn text_is_cut_like_the_c_fields() {
    assert_eq!(text(b"abc\0def", 10), "abc");
    assert_eq!(text(b"abcdef", 4), "abc");
    // Not in the middle of a character.
    assert_eq!(text("aé".as_bytes(), 3), "a");
}

#[test]
fn not_an_mp4() {
    let p = temp("c.m4a", b"ID3\x04\0\0\0\0\0\0 not mp4");
    assert!(!probe(&p));
    assert!(Mp4::open(&p).is_none());
    assert!(!file_has_video(&p));
    std::fs::remove_file(&p).unwrap();
}
