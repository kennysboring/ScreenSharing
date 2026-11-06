//! Debug dump of one captured frame: the NV12 the VPP wrote, converted back to RGB on the CPU
//! and saved as PNG, to check by eye that the real screen arrived right (colour, orientation,
//! nothing missing). Pure code; the PNG writer is minimal (uncompressed deflate), enough for a
//! one-off file.

use std::{
    fs,
    io::{self, Write},
    path::Path,
};

/// One NV12 picture as a mapped VA image lays it out.
pub struct Nv12<'a> {
    pub data: &'a [u8],
    pub width: usize,
    pub height: usize,
    /// Luma and chroma row pitches
    pub pitches: [usize; 2],
    /// Where the luma and chroma planes start in `data`
    pub offsets: [usize; 2],
}

/// R'G'B' (full range, 8 bits) of a BT.709 limited-range Y'CbCr pixel: the inverse of what the
/// VPP does.
pub fn bt709_limited_to_rgb(y: u8, cb: u8, cr: u8) -> [u8; 3] {
    let y = (f64::from(y) - 16.0) / 219.0;
    let cb = (f64::from(cb) - 128.0) / 224.0;
    let cr = (f64::from(cr) - 128.0) / 224.0;
    let r = y + 1.5748 * cr;
    let g = y - 0.187_324 * cb - 0.468_124 * cr;
    let b = y + 1.8556 * cb;
    [r, g, b].map(|c| (c.clamp(0.0, 1.0) * 255.0).round() as u8)
}

/// Packed RGB rows (3 bytes per pixel) of an NV12 picture; each 2x2 block shares its chroma.
/// `None` if the planes do not fit in `data`.
pub fn nv12_to_rgb(picture: &Nv12) -> Option<Vec<u8>> {
    let Nv12 {
        data,
        width,
        height,
        pitches,
        offsets,
    } = *picture;
    let luma_end = offsets[0] + pitches[0].checked_mul(height.checked_sub(1)?)? + width;
    let chroma_end = offsets[1] + pitches[1] * (height.div_ceil(2) - 1) + width.next_multiple_of(2);
    if pitches[0] < width || pitches[1] < width || luma_end > data.len() || chroma_end > data.len()
    {
        return None;
    }
    let mut rgb = Vec::with_capacity(width * height * 3);
    for row in 0..height {
        let luma = &data[offsets[0] + row * pitches[0]..][..width];
        let chroma = &data[offsets[1] + (row / 2) * pitches[1]..];
        for (col, &y) in luma.iter().enumerate() {
            let c = (col / 2) * 2;
            rgb.extend(bt709_limited_to_rgb(y, chroma[c], chroma[c + 1]));
        }
    }
    Some(rgb)
}

/// Hash of the picture's pixels (both planes, without the row padding), to tell whether two
/// frames are identical. `None` if the planes do not fit in `data`. Diagnostics only.
#[cfg(any(test, feature = "diagnostics"))]
pub fn hash_nv12(picture: &Nv12) -> Option<u64> {
    use std::hash::Hasher;
    let Nv12 {
        data,
        width,
        height,
        pitches,
        offsets,
    } = *picture;
    let chroma_rows = height.div_ceil(2);
    let chroma_width = width.next_multiple_of(2);
    let luma_end = offsets[0] + pitches[0] * height.checked_sub(1)? + width;
    let chroma_end = offsets[1] + pitches[1] * (chroma_rows - 1) + chroma_width;
    if pitches[0] < width
        || pitches[1] < chroma_width
        || luma_end > data.len()
        || chroma_end > data.len()
    {
        return None;
    }
    // Fixed keys: the same pixels give the same hash for the whole run
    let mut hasher = std::hash::DefaultHasher::new();
    for row in 0..height {
        hasher.write(&data[offsets[0] + row * pitches[0]..][..width]);
    }
    for row in 0..chroma_rows {
        hasher.write(&data[offsets[1] + row * pitches[1]..][..chroma_width]);
    }
    Some(hasher.finish())
}

/// Draws the outline of each rectangle (`thickness` pixels, clipped to the picture) onto packed
/// RGB rows. Diagnostics only: shows where the compositor reports damage.
#[cfg(any(test, feature = "diagnostics"))]
pub fn outline_rects(
    rgb: &mut [u8],
    width: usize,
    height: usize,
    rects: &[crate::damage::Rect],
    color: [u8; 3],
    thickness: usize,
) {
    if rgb.len() < width * height * 3 {
        return;
    }
    let mut paint = |x: i64, y: i64| {
        if (0..width as i64).contains(&x) && (0..height as i64).contains(&y) {
            let i = (y as usize * width + x as usize) * 3;
            rgb[i..i + 3].copy_from_slice(&color);
        }
    };
    let t = thickness as i64;
    for r in rects {
        let (x0, y0) = (i64::from(r.x), i64::from(r.y));
        let (x1, y1) = (x0 + i64::from(r.width) - 1, y0 + i64::from(r.height) - 1);
        for x in x0..=x1 {
            for d in 0..t {
                paint(x, y0 + d);
                paint(x, y1 - d);
            }
        }
        for y in y0..=y1 {
            for d in 0..t {
                paint(x0 + d, y);
                paint(x1 - d, y);
            }
        }
    }
}

fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = !0u32;
    for &b in bytes {
        crc ^= u32::from(b);
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0xedb8_8320 & (crc & 1).wrapping_neg());
        }
    }
    !crc
}

fn adler32(bytes: &[u8]) -> u32 {
    let (mut a, mut b) = (1u32, 0u32);
    for &x in bytes {
        a = (a + u32::from(x)) % 65_521;
        b = (b + a) % 65_521;
    }
    (b << 16) | a
}

fn chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    out.extend((data.len() as u32).to_be_bytes());
    let start = out.len();
    out.extend(kind);
    out.extend(data);
    let crc = crc32(&out[start..]);
    out.extend(crc.to_be_bytes());
}

/// A PNG (8-bit RGB, no filtering, stored deflate blocks) of `rgb` rows.
pub fn encode_png(width: u32, height: u32, rgb: &[u8]) -> Option<Vec<u8>> {
    let row = width as usize * 3;
    if width == 0 || height == 0 || rgb.len() != row * height as usize {
        return None;
    }
    // Each row: filter type 0, then the pixels
    let mut raw = Vec::with_capacity((row + 1) * height as usize);
    for line in rgb.chunks_exact(row) {
        raw.push(0);
        raw.extend(line);
    }
    // zlib: header, stored deflate blocks of at most 65535 bytes, Adler-32 of the raw data
    let mut zlib = vec![0x78, 0x01];
    let blocks = raw.chunks(65_535);
    let count = blocks.len();
    for (i, block) in blocks.enumerate() {
        zlib.push(u8::from(i + 1 == count)); // BFINAL on the last block, BTYPE 00 (stored)
        let len = block.len() as u16;
        zlib.extend(len.to_le_bytes());
        zlib.extend((!len).to_le_bytes());
        zlib.extend(block);
    }
    zlib.extend(adler32(&raw).to_be_bytes());

    let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend(width.to_be_bytes());
    ihdr.extend(height.to_be_bytes());
    ihdr.extend([8, 2, 0, 0, 0]); // 8 bits, RGB, deflate, no filter method, no interlace
    chunk(&mut png, b"IHDR", &ihdr);
    chunk(&mut png, b"IDAT", &zlib);
    chunk(&mut png, b"IEND", &[]);
    Some(png)
}

/// Checks a `--dump-frame` path before capturing: its directory must exist, the file must not
/// (nothing is overwritten), and it must not be inside a git work tree (a screenshot of the
/// desktop must never end up committed).
pub fn check_dump_path(path: &Path) -> Result<(), String> {
    let parent = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    let dir = fs::canonicalize(parent)
        .map_err(|e| format!("dump directory {}: {e}", parent.display()))?;
    if path.symlink_metadata().is_ok() {
        return Err(format!("{} already exists", path.display()));
    }
    if let Some(repo) = dir.ancestors().find(|d| d.join(".git").exists()) {
        return Err(format!(
            "{} is inside the git work tree at {}; choose a path outside it",
            path.display(),
            repo.display()
        ));
    }
    Ok(())
}

/// Writes `bytes` to a new file at `path` (never replacing one).
pub fn write_new(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)?;
    file.write_all(bytes)?;
    file.sync_all()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    #[test]
    fn test_bt709_limited_reference_colours_back_to_rgb() {
        // The Y'CbCr the VPP gives for white, black, red and blue (see vaapi-encoder synthetic)
        assert_eq!(bt709_limited_to_rgb(235, 128, 128), [255, 255, 255]);
        assert_eq!(bt709_limited_to_rgb(16, 128, 128), [0, 0, 0]);
        let close =
            |got: [u8; 3], want: [u8; 3]| got.iter().zip(want).all(|(&g, w)| g.abs_diff(w) <= 2);
        assert!(close(bt709_limited_to_rgb(63, 102, 240), [255, 0, 0]));
        assert!(close(bt709_limited_to_rgb(32, 240, 118), [0, 0, 255]));
        // Out of range values clamp instead of wrapping
        assert_eq!(bt709_limited_to_rgb(255, 128, 128), [255, 255, 255]);
        assert_eq!(bt709_limited_to_rgb(0, 128, 128), [0, 0, 0]);
    }

    #[test]
    fn test_nv12_to_rgb_respects_pitches_and_offsets() {
        // 4x2 picture, pitch 6; left half white, right half black; chroma plane at offset 16
        let mut data = vec![0xee; 16 + 6];
        for row in 0..2 {
            data[row * 6..row * 6 + 4].copy_from_slice(&[235, 235, 16, 16]);
        }
        data[16..20].copy_from_slice(&[128, 128, 128, 128]);
        let picture = Nv12 {
            data: &data,
            width: 4,
            height: 2,
            pitches: [6, 6],
            offsets: [0, 16],
        };
        let rgb = nv12_to_rgb(&picture).unwrap();
        let white_black = [255, 255, 255, 255, 255, 255, 0, 0, 0, 0, 0, 0];
        assert_eq!(rgb[..12], white_black);
        assert_eq!(rgb[12..], white_black);
    }

    #[test]
    fn test_nv12_to_rgb_rejects_planes_outside_the_data() {
        // The chroma row of a 4x2 picture at offset 16 ends at byte 20: one byte short
        let data = vec![0; 19];
        let picture = Nv12 {
            data: &data,
            width: 4,
            height: 2,
            pitches: [6, 6],
            offsets: [0, 16],
        };
        assert!(nv12_to_rgb(&picture).is_none());
    }

    #[test]
    fn test_hash_ignores_padding_and_sees_pixel_changes() {
        // 4x2 picture, pitch 6: the 2 padding bytes per row must not affect the hash
        let mut a = vec![0u8; 16 + 6];
        a[..4].copy_from_slice(&[1, 2, 3, 4]);
        a[16..20].copy_from_slice(&[128, 128, 128, 128]);
        let mut b = a.clone();
        b[4] = 0xee; // padding of row 0
        b[21] = 0xee; // padding of the chroma row
        let picture = |data| Nv12 {
            data,
            width: 4,
            height: 2,
            pitches: [6, 6],
            offsets: [0, 16],
        };
        assert_eq!(hash_nv12(&picture(&a)), hash_nv12(&picture(&b)));
        let mut c = a.clone();
        c[7] = 9; // a luma pixel of row 1
        assert_ne!(hash_nv12(&picture(&a)), hash_nv12(&picture(&c)));
        let mut d = a.clone();
        d[17] = 129; // a chroma sample
        assert_ne!(hash_nv12(&picture(&a)), hash_nv12(&picture(&d)));
        assert_eq!(hash_nv12(&picture(&a[..19])), None);
    }

    #[test]
    fn test_outline_rects_draws_only_the_border_and_clips() {
        use crate::damage::Rect;
        let (w, h) = (6, 5);
        let mut rgb = vec![0u8; w * h * 3];
        let rects = [
            Rect {
                x: 1,
                y: 1,
                width: 4,
                height: 3,
            },
            // Partly outside the picture: clipped, no panic
            Rect {
                x: 5,
                y: -2,
                width: 10,
                height: 3,
            },
        ];
        outline_rects(&mut rgb, w, h, &rects, [255, 0, 255], 1);
        let lit = |x: usize, y: usize| rgb[(y * w + x) * 3] == 255;
        let picture: Vec<String> = (0..h)
            .map(|y| (0..w).map(|x| if lit(x, y) { '#' } else { '.' }).collect())
            .collect();
        assert_eq!(
            picture,
            // The second one only reaches row 0 inside the picture, at column 5
            [".....#", ".####.", ".#..#.", ".####.", "......"],
            "{picture:#?}"
        );
    }

    #[test]
    fn test_checksums() {
        assert_eq!(crc32(b"IEND"), 0xae42_6082);
        assert_eq!(crc32(b"123456789"), 0xcbf4_3926);
        assert_eq!(adler32(b"Wikipedia"), 0x11e6_0398);
    }

    /// Reads back what [`encode_png`] wrote: chunk CRCs, IHDR, and the stored deflate blocks.
    fn decode_stored_png(png: &[u8]) -> (u32, u32, Vec<u8>) {
        assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n");
        let mut pos = 8;
        let (mut size, mut zlib) = ((0, 0), Vec::new());
        while pos < png.len() {
            let len = u32::from_be_bytes(png[pos..pos + 4].try_into().unwrap()) as usize;
            let body = &png[pos + 4..pos + 8 + len];
            let crc = u32::from_be_bytes(png[pos + 8 + len..pos + 12 + len].try_into().unwrap());
            assert_eq!(crc32(body), crc, "chunk CRC");
            match &body[..4] {
                b"IHDR" => {
                    let w = u32::from_be_bytes(body[4..8].try_into().unwrap());
                    let h = u32::from_be_bytes(body[8..12].try_into().unwrap());
                    assert_eq!(&body[12..17], &[8, 2, 0, 0, 0]);
                    size = (w, h);
                }
                b"IDAT" => zlib.extend(&body[4..]),
                b"IEND" => assert_eq!(len, 0),
                other => panic!("unexpected chunk {other:?}"),
            }
            pos += 12 + len;
        }
        assert_eq!(&zlib[..2], &[0x78, 0x01]);
        let (mut i, mut raw) = (2, Vec::new());
        loop {
            let last = zlib[i] & 1 == 1;
            let len = u16::from_le_bytes([zlib[i + 1], zlib[i + 2]]);
            let nlen = u16::from_le_bytes([zlib[i + 3], zlib[i + 4]]);
            assert_eq!(nlen, !len);
            raw.extend(&zlib[i + 5..i + 5 + len as usize]);
            i += 5 + len as usize;
            if last {
                break;
            }
        }
        let adler = u32::from_be_bytes(zlib[i..i + 4].try_into().unwrap());
        assert_eq!(adler32(&raw), adler);
        (size.0, size.1, raw)
    }

    #[test]
    fn test_png_round_trip_with_several_deflate_blocks() {
        // 200x120 RGB: 72 120 bytes of rows, more than one 65 535-byte stored block
        let (w, h) = (200u32, 120u32);
        let rgb: Vec<u8> = (0..w * h * 3).map(|i| (i * 7 % 251) as u8).collect();
        let png = encode_png(w, h, &rgb).unwrap();
        let (dw, dh, raw) = decode_stored_png(&png);
        assert_eq!((dw, dh), (w, h));
        let rows: Vec<u8> = raw
            .chunks_exact(w as usize * 3 + 1)
            .flat_map(|r| {
                assert_eq!(r[0], 0, "filter type");
                r[1..].to_vec()
            })
            .collect();
        assert_eq!(rows, rgb);
    }

    #[test]
    fn test_png_rejects_a_wrong_buffer_size() {
        assert!(encode_png(2, 2, &[0; 11]).is_none());
        assert!(encode_png(0, 2, &[]).is_none());
    }

    struct TestDir(std::path::PathBuf);

    impl TestDir {
        fn new() -> Self {
            static NEXT: AtomicU32 = AtomicU32::new(0);
            let path = std::env::temp_dir().join(format!(
                "screen-capture-dump-test-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn test_dump_path_checks() {
        let dir = TestDir::new();
        let ok = dir.0.join("frame.png");
        assert_eq!(check_dump_path(&ok), Ok(()));

        fs::write(&ok, b"x").unwrap();
        assert!(check_dump_path(&ok).unwrap_err().contains("already exists"));
        assert!(write_new(&ok, b"y").is_err(), "never overwrites");

        assert!(check_dump_path(&dir.0.join("missing/frame.png")).is_err());

        // Inside a work tree, however deep
        fs::create_dir_all(dir.0.join("repo/.git")).unwrap();
        fs::create_dir_all(dir.0.join("repo/a/b")).unwrap();
        let inside = dir.0.join("repo/a/b/frame.png");
        assert!(
            check_dump_path(&inside)
                .unwrap_err()
                .contains("git work tree")
        );
    }

    #[test]
    fn test_this_repository_is_refused() {
        let inside = Path::new(env!("CARGO_MANIFEST_DIR")).join("frame.png");
        assert!(check_dump_path(&inside).is_err());
    }
}
