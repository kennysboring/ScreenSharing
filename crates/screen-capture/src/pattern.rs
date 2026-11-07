//! The tearing test pattern: a frame counter N drawn so that a captured (or decoded) picture
//! tells which N it shows, whether all of it shows the same N, and where it changes if not.
//!
//! - Three bands (top, middle, bottom), each a row of 48 blocks of 32x32: guards 1 0, then 44
//!   payload bits (N mod 2^28, an 8-bit geometry generation, the band's id, a CRC-6), then
//!   guards 0 1. A
//!   second row of blocks below holds the complement, so each bit is read by comparing the two
//!   rows (no brightness threshold: it survives the VPP, H.264 and colour shifts).
//! - A strip on the left where every row holds a code of its own in 8 px cells: guards, the low
//!   8 bits of N, their complement, a CRC-4, guards. In a torn picture it shows the rows where
//!   N changes.
//! - Grey everywhere else. Every pixel is written on every frame.
//!
//! The geometry generation changes whenever the generator's window changes size, so a checker
//! knows its layout is stale instead of mistaking a resize for tearing. Any read that fails a
//! guard, a complement or a CRC is "no code", never "torn": tearing is only two valid codes of
//! the same generation that disagree.
//!
//! The generator (spikes/tearing-pattern) draws it with [`draw`] and checks its own buffer with
//! [`verify_drawn`]; the checkers find it with [`locate`] and read it with [`check_frame`].

pub const BLOCK: u32 = 32;
/// N (28 bits), geometry generation (8), band id (2), CRC-6
const PAYLOAD_BITS: usize = 28 + 8 + 2 + 6;
const BAND_BLOCKS: u32 = 2 + PAYLOAD_BITS as u32 + 2;
pub const BAND_WIDTH: u32 = BAND_BLOCKS * BLOCK;
pub const BAND_HEIGHT: u32 = 2 * BLOCK;
const STRIP_CELL: u32 = 8;
/// guards 1 0, 8 bits, 8 complement bits, CRC-4, guards 0 1
const STRIP_CELLS: u32 = 2 + 8 + 8 + 4 + 2;
pub const STRIP_WIDTH: u32 = STRIP_CELLS * STRIP_CELL;
/// Space between the strip and the bands
const STRIP_GAP: u32 = BLOCK;
/// Smallest difference between a block and its complement to read the bit
const MIN_CONTRAST: u8 = 64;
/// Cells and blocks read as black below this and as white above `255 - LEVEL_MARGIN`
const LEVEL_MARGIN: u8 = 96;
const WHITE: u8 = 255;
const BLACK: u8 = 0;
const GREY: u8 = 128;
/// N is drawn modulo 2^28 (52 days of frames at 60 fps)
pub const N_MASK: u32 = (1 << 28) - 1;

/// Where the pattern lies, in pixels of the picture that holds it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Layout {
    /// Left edge of the three bands
    pub band_x: u32,
    /// Top edge of the top, middle and bottom bands
    pub band_y: [u32; 3],
    /// Left edge of the strip
    pub strip_x: u32,
}

impl Layout {
    /// The layout the generator draws in a `width` x `height` buffer; `None` if it does not fit.
    pub fn for_size(width: u32, height: u32) -> Option<Self> {
        let band_x = BLOCK + STRIP_WIDTH + STRIP_GAP;
        let fits_width = width >= band_x + BAND_WIDTH + BLOCK;
        let fits_height = height >= 3 * BAND_HEIGHT + 4 * BLOCK;
        (fits_width && fits_height).then(|| Self {
            band_x,
            band_y: [BLOCK, height / 2 - BLOCK, height - BLOCK - BAND_HEIGHT],
            strip_x: BLOCK,
        })
    }

    /// Smallest buffer the pattern fits in.
    pub fn min_size() -> (u32, u32) {
        (
            BLOCK + STRIP_WIDTH + STRIP_GAP + BAND_WIDTH + BLOCK,
            3 * BAND_HEIGHT + 4 * BLOCK,
        )
    }

    /// Rows the strip covers (from the top band to the bottom of the bottom band).
    pub fn strip_rows(&self) -> std::ops::Range<u32> {
        self.band_y[0]..self.band_y[2] + BAND_HEIGHT
    }
}

/// What one band holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BandCode {
    pub n: u32,
    pub generation: u8,
    pub band: u8,
}

/// CRC of `width` bits (polynomial `poly` without its top bit), MSB first.
fn crc(bits: &[bool], width: u32, poly: u8) -> u8 {
    let mask = (1u8 << width) - 1;
    let mut crc = 0u8;
    for &bit in bits {
        let top = (crc >> (width - 1)) & 1 == 1;
        crc = (crc << 1) & mask;
        if top != bit {
            crc ^= poly;
        }
    }
    crc
}

/// CRC-6 (x^6 + x + 1)
fn crc6(bits: &[bool]) -> u8 {
    crc(bits, 6, 0x03)
}

/// CRC-4 (x^4 + x + 1)
fn crc4(bits: &[bool]) -> u8 {
    crc(bits, 4, 0x03)
}

fn bits_of(value: u64, count: usize) -> impl Iterator<Item = bool> {
    (0..count).rev().map(move |i| (value >> i) & 1 == 1)
}

fn value_of(bits: &[bool]) -> u64 {
    bits.iter().fold(0u64, |v, &b| (v << 1) | u64::from(b))
}

/// The 48 block bits of a band.
fn band_bits(code: BandCode) -> Vec<bool> {
    let mut payload: Vec<bool> = bits_of(u64::from(code.n & N_MASK), 28)
        .chain(bits_of(u64::from(code.generation), 8))
        .chain(bits_of(u64::from(code.band), 2))
        .collect();
    let crc = crc6(&payload);
    payload.extend(bits_of(u64::from(crc), 6));
    let mut bits = vec![true, false];
    bits.extend(payload);
    bits.extend([false, true]);
    bits
}

/// The 24 cells of a strip row for frame `n`.
fn strip_bits(n: u32) -> Vec<bool> {
    let low: Vec<bool> = bits_of(u64::from(n & 0xff), 8).collect();
    let mut cells = vec![true, false];
    cells.extend(&low);
    cells.extend(low.iter().map(|b| !b));
    cells.extend(bits_of(u64::from(crc4(&low)), 4));
    cells.extend([false, true]);
    cells
}

/// Draws frame `n` of geometry `generation` into an XRGB8888 buffer (bytes B, G, R, X): every
/// pixel is written.
pub fn draw(
    frame: &mut [u8],
    stride: usize,
    width: u32,
    height: u32,
    layout: &Layout,
    n: u32,
    generation: u8,
) {
    let grey = |v: u8| [v, v, v, 0xff];
    for row in frame.chunks_mut(stride).take(height as usize) {
        for px in row[..width as usize * 4].as_chunks_mut::<4>().0 {
            *px = grey(GREY);
        }
    }
    let mut fill = |x0: u32, y0: u32, w: u32, h: u32, value: u8| {
        for y in y0..(y0 + h).min(height) {
            let row = &mut frame[y as usize * stride..];
            for x in x0..(x0 + w).min(width) {
                row[x as usize * 4..x as usize * 4 + 4].copy_from_slice(&grey(value));
            }
        }
    };
    for (band, &y) in layout.band_y.iter().enumerate() {
        let code = BandCode {
            n,
            generation,
            band: band as u8,
        };
        for (i, bit) in band_bits(code).into_iter().enumerate() {
            let x = layout.band_x + i as u32 * BLOCK;
            let (top, bottom) = if bit { (WHITE, BLACK) } else { (BLACK, WHITE) };
            fill(x, y, BLOCK, BLOCK, top);
            fill(x, y + BLOCK, BLOCK, BLOCK, bottom);
        }
    }
    let cells = strip_bits(n);
    for y in layout.strip_rows() {
        for (i, &bit) in cells.iter().enumerate() {
            let x = layout.strip_x + i as u32 * STRIP_CELL;
            fill(x, y, STRIP_CELL, 1, if bit { WHITE } else { BLACK });
        }
    }
}

/// A cell or block value that is clearly black or clearly white.
fn level(v: u8) -> Option<bool> {
    if v <= LEVEL_MARGIN {
        Some(false)
    } else if v >= 255 - LEVEL_MARGIN {
        Some(true)
    } else {
        None
    }
}

/// Reads a band whose code row is sampled on row `code_y` and its complement on `complement_y`,
/// blocks starting at `x`. `strict`: each sample must be clearly black or white (the
/// generator's self-check); otherwise only the difference between a block and its complement
/// counts (captured and decoded pictures).
fn decode_band_rows(
    luma: &impl Fn(u32, u32) -> Option<u8>,
    x: u32,
    code_y: u32,
    complement_y: u32,
    strict: bool,
) -> Option<BandCode> {
    let half = BLOCK / 2;
    let mut bits = Vec::with_capacity(BAND_BLOCKS as usize);
    for i in 0..BAND_BLOCKS {
        let cx = x + i * BLOCK + half;
        let top = luma(cx, code_y)?;
        let bottom = luma(cx, complement_y)?;
        if top.abs_diff(bottom) < MIN_CONTRAST {
            return None;
        }
        if strict && (level(top)? == level(bottom)?) {
            return None;
        }
        bits.push(top > bottom);
        // Reject wrong positions early (most of a search) on the guards
        if i == 1 && bits[..] != [true, false] {
            return None;
        }
    }
    if bits[BAND_BLOCKS as usize - 2..] != [false, true] {
        return None;
    }
    let payload = &bits[2..2 + PAYLOAD_BITS];
    if u64::from(crc6(&payload[..38])) != value_of(&payload[38..]) {
        return None;
    }
    Some(BandCode {
        n: value_of(&payload[..28]) as u32,
        generation: value_of(&payload[28..36]) as u8,
        band: value_of(&payload[36..38]) as u8,
    })
}

/// Reads one band whose top-left block corner is at (`x`, `y`).
pub fn decode_band(luma: &impl Fn(u32, u32) -> Option<u8>, x: u32, y: u32) -> Option<BandCode> {
    decode_band_rows(luma, x, y + BLOCK / 2, y + BLOCK + BLOCK / 2, false)
}

/// Reads one strip row: the low 8 bits of N, or `None` if a guard, a complement or the CRC-4
/// fails.
pub fn decode_strip_row(
    luma: &impl Fn(u32, u32) -> Option<u8>,
    strip_x: u32,
    y: u32,
) -> Option<u8> {
    let half = STRIP_CELL / 2;
    let cell = |i: u32| luma(strip_x + i * STRIP_CELL + half, y).and_then(level);
    let cells: Vec<bool> = (0..STRIP_CELLS).map(cell).collect::<Option<_>>()?;
    let n = STRIP_CELLS as usize;
    if cells[..2] != [true, false] || cells[n - 2..] != [false, true] {
        return None;
    }
    let (low, complement, check) = (&cells[2..10], &cells[10..18], &cells[18..22]);
    if low.iter().zip(complement).any(|(a, b)| a == b) {
        return None;
    }
    if u64::from(crc4(low)) != value_of(check) {
        return None;
    }
    Some(value_of(low) as u8)
}

/// Checks a buffer the generator just drew, before committing it: every one of the 32 rows of
/// each band's code row (against the matching row of its complement) must read frame `n` of
/// `generation`, and every strip row must read N's low byte.
pub fn verify_drawn(
    luma: &impl Fn(u32, u32) -> Option<u8>,
    layout: &Layout,
    n: u32,
    generation: u8,
) -> Result<(), String> {
    for (band, &y) in layout.band_y.iter().enumerate() {
        let expected = BandCode {
            n: n & N_MASK,
            generation,
            band: band as u8,
        };
        for row in 0..BLOCK {
            let read = decode_band_rows(luma, layout.band_x, y + row, y + BLOCK + row, true);
            if read != Some(expected) {
                return Err(format!(
                    "band {band} row {row} reads {read:?}, expected {expected:?}"
                ));
            }
        }
    }
    for y in layout.strip_rows() {
        let read = decode_strip_row(luma, layout.strip_x, y);
        if read != Some((n & 0xff) as u8) {
            return Err(format!(
                "strip row {y} reads {read:?}, expected {}",
                n & 0xff
            ));
        }
    }
    Ok(())
}

/// Where a checker found the pattern, and which geometry generation it showed. A band that
/// was hidden when the pattern was found (behind a panel, say) is not `present`: it is not
/// read, and its `band_y` means nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Located {
    pub layout: Layout,
    pub generation: u8,
    pub present: [bool; 3],
}

/// Finds the pattern in a `width` x `height` picture: searches every band on an 8 px grid,
/// then centres each hit. Needs at least two bands of one generation that line up; a third,
/// hidden band is left out (`present`). A band partly covered by another window may read
/// only near a few positions and centre off, so the common left edge is the median of the
/// bands (or the two must agree), and each band's row is centred again on it.
pub fn locate(luma: &impl Fn(u32, u32) -> Option<u8>, width: u32, height: u32) -> Option<Located> {
    const STEP: u32 = 8;
    let mut found: [Option<(u32, u32, u8)>; 3] = [None; 3];
    'search: for y in (0..height.saturating_sub(BAND_HEIGHT)).step_by(STEP as usize) {
        for x in (0..width.saturating_sub(BAND_WIDTH)).step_by(STEP as usize) {
            if let Some(code) = decode_band(luma, x, y)
                && let Some(slot) = found.get_mut(code.band as usize)
                && slot.is_none()
            {
                let (cx, cy) = centre(luma, x, y);
                *slot = Some((cx, cy, code.generation));
                if found.iter().all(Option::is_some) {
                    break 'search;
                }
            }
        }
    }
    // The generation most bands show; the others are left out
    let generation = {
        let gens: Vec<u8> = found.iter().flatten().map(|f| f.2).collect();
        *gens
            .iter()
            .max_by_key(|g| gens.iter().filter(|h| h == g).count())?
    };
    let present = found.map(|f| f.is_some_and(|f| f.2 == generation));
    let mut xs: Vec<u32> = found
        .iter()
        .zip(present)
        .filter_map(|(f, p)| if p { f.map(|f| f.0) } else { None })
        .collect();
    xs.sort_unstable();
    let band_x = match xs.as_slice() {
        [a, b] if a.abs_diff(*b) <= 2 => *a,
        [lo, mid, hi] if lo.abs_diff(*mid) <= 2 || hi.abs_diff(*mid) <= 2 => *mid,
        _ => return None,
    };
    let row = |i: usize| {
        let Some((_, y, _)) = found[i].filter(|_| present[i]) else {
            return 0;
        };
        if decode_band(luma, band_x, y).is_some() {
            span_middle(&|y| decode_band(luma, band_x, y).is_some(), y)
        } else {
            y
        }
    };
    Some(Located {
        layout: Layout {
            band_x,
            band_y: [row(0), row(1), row(2)],
            strip_x: band_x.checked_sub(STRIP_GAP + STRIP_WIDTH)?,
        },
        generation,
        present,
    })
}

/// The middle of the run of positions around `from` (up to a block each way) where
/// `reads_at` holds, rounded up.
fn span_middle(reads_at: &dyn Fn(u32) -> bool, from: u32) -> u32 {
    let mut lo = from;
    while lo > 0 && from - lo < BLOCK && reads_at(lo - 1) {
        lo -= 1;
    }
    let mut hi = from;
    while hi - from < BLOCK && reads_at(hi + 1) {
        hi += 1;
    }
    (lo + hi).div_ceil(2)
}

/// The middle of the positions around a hit where the band still reads, per axis: a hit on
/// the 8 px grid may sample near block edges. A clean band reads from 16 px before its true
/// position to 15 px after, so the rounded-up middle is the true position.
fn centre(luma: &impl Fn(u32, u32) -> Option<u8>, x: u32, y: u32) -> (u32, u32) {
    let cx = span_middle(&|x| decode_band(luma, x, y).is_some(), x);
    let cy = span_middle(&|y| decode_band(luma, cx, y).is_some(), y);
    (cx, cy)
}

/// Where a torn picture changes N.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TornKind {
    /// Two bands read different N
    Bands,
    /// The bands agree, but strip rows read another N
    StripOnly,
}

/// What one picture shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// All three bands read the same N, and the strip agrees
    Consistent(u32),
    /// The bands that read agree (and the strip between them), but some do not read
    Partial(u32),
    /// Valid codes of the same generation disagree
    Torn(TornKind),
    /// Bands of different geometry generations in one picture (a resize in progress)
    MixedGeometry,
    /// The bands read a generation other than the located one: the layout is stale
    StaleLayout,
    /// No band reads
    NoCode,
}

/// The bands and strip of one picture.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FrameCheck {
    pub verdict: Verdict,
    pub bands: [Option<BandCode>; 3],
    /// Runs of strip rows with the same low byte of N: (first row, last row, value)
    pub strip_runs: Vec<(u32, u32, u8)>,
}

impl FrameCheck {
    /// N if the picture shows a single one.
    pub fn n(&self) -> Option<u32> {
        match self.verdict {
            Verdict::Consistent(n) | Verdict::Partial(n) => Some(n),
            _ => None,
        }
    }

    /// Where the strip changes value first: the last row of the first run and the first row
    /// of the next (the cut lies between them).
    pub fn cut(&self) -> Option<(u32, u32)> {
        let [first, second, ..] = self.strip_runs.as_slice() else {
            return None;
        };
        Some((first.1, second.0))
    }
}

/// Reads the pattern at `located`. The strip is sampled every `strip_step` rows, only between
/// the first and last bands that read (outside them a stale layout may land on other content).
pub fn check_frame(
    luma: &impl Fn(u32, u32) -> Option<u8>,
    located: &Located,
    strip_step: u32,
) -> FrameCheck {
    let layout = &located.layout;
    let mut bands = [None; 3];
    for (i, band) in bands.iter_mut().enumerate() {
        if located.present[i] {
            *band = decode_band(luma, layout.band_x, layout.band_y[i]);
        }
    }
    let read: Vec<(usize, BandCode)> = bands
        .iter()
        .enumerate()
        .filter_map(|(i, b)| Some((i, (*b)?)))
        .collect();
    let mut strip_runs: Vec<(u32, u32, u8)> = Vec::new();
    let verdict = match read.as_slice() {
        [] => Verdict::NoCode,
        [(_, first), rest @ ..] if rest.iter().any(|(_, c)| c.generation != first.generation) => {
            Verdict::MixedGeometry
        }
        [(_, first), ..] if first.generation != located.generation => Verdict::StaleLayout,
        [(_, first), rest @ ..] if rest.iter().any(|(_, c)| c.n != first.n) => {
            strip_runs =
                strip_runs_between(luma, layout, read[0].0, read[read.len() - 1].0, strip_step);
            Verdict::Torn(TornKind::Bands)
        }
        [(_, first), ..] => {
            let n = first.n;
            strip_runs =
                strip_runs_between(luma, layout, read[0].0, read[read.len() - 1].0, strip_step);
            if strip_runs.iter().any(|run| run.2 != (n & 0xff) as u8) {
                Verdict::Torn(TornKind::StripOnly)
            } else if read.len() == 3 && located.present.iter().all(|&p| p) {
                Verdict::Consistent(n)
            } else {
                Verdict::Partial(n)
            }
        }
    };
    FrameCheck {
        verdict,
        bands,
        strip_runs,
    }
}

/// Strip runs on the rows from band `from`'s top to band `to`'s bottom.
fn strip_runs_between(
    luma: &impl Fn(u32, u32) -> Option<u8>,
    layout: &Layout,
    from: usize,
    to: usize,
    step: u32,
) -> Vec<(u32, u32, u8)> {
    let rows = layout.band_y[from]..layout.band_y[to] + BAND_HEIGHT;
    let mut runs: Vec<(u32, u32, u8)> = Vec::new();
    for y in rows.step_by(step.max(1) as usize) {
        let Some(value) = decode_strip_row(luma, layout.strip_x, y) else {
            continue;
        };
        match runs.last_mut() {
            Some(run) if run.2 == value => run.1 = y,
            _ => runs.push((y, y, value)),
        }
    }
    runs
}

#[cfg(test)]
mod tests {
    use super::*;

    const W: u32 = 1920;
    const H: u32 = 1080;

    fn frame_of(n: u32, generation: u8, w: u32, h: u32) -> (Vec<u8>, Layout) {
        let layout = Layout::for_size(w, h).unwrap();
        let mut buf = vec![0u8; (w * h * 4) as usize];
        draw(&mut buf, w as usize * 4, w, h, &layout, n, generation);
        (buf, layout)
    }

    fn frame(n: u32) -> (Vec<u8>, Layout) {
        frame_of(n, 0, W, H)
    }

    /// Luma of an XRGB8888 buffer: the green byte (the pattern is grey).
    fn luma_of(buf: &[u8], width: u32, height: u32) -> impl Fn(u32, u32) -> Option<u8> + '_ {
        move |x, y| (x < width && y < height).then(|| buf[((y * width + x) * 4 + 1) as usize])
    }

    fn located(layout: Layout) -> Located {
        Located {
            layout,
            generation: 0,
            present: [true; 3],
        }
    }

    /// Rows `0..cut` from `a`, the rest from `b`.
    fn torn_at(a: &[u8], b: &[u8], cut: u32) -> Vec<u8> {
        let at = (cut * W * 4) as usize;
        [&a[..at], &b[at..]].concat()
    }

    /// Deterministic noise for the negative controls.
    struct XorShift(u64);

    impl XorShift {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
    }

    #[test]
    fn test_layout_needs_room() {
        let (w, h) = Layout::min_size();
        assert_eq!((w, h), (1824, 320));
        assert!(Layout::for_size(1920, 1080).is_some());
        assert!(Layout::for_size(w, h).is_some());
        assert!(Layout::for_size(w - 1, 1080).is_none());
        assert!(Layout::for_size(1920, h - 1).is_none());
    }

    #[test]
    fn test_every_pixel_is_written() {
        let layout = Layout::for_size(W, H).unwrap();
        let mut buf = vec![7u8; (W * H * 4) as usize];
        draw(&mut buf, W as usize * 4, W, H, &layout, 5, 0);
        assert!(buf.as_chunks::<4>().0.iter().all(|px| px[3] == 0xff));
    }

    #[test]
    fn test_round_trip_through_locate_and_check() {
        for (n, generation) in [(0, 0), (1, 3), (0x0ead_beef, 200), (N_MASK, 255)] {
            let (buf, layout) = frame_of(n, generation, W, H);
            let luma = luma_of(&buf, W, H);
            let found = locate(&luma, W, H);
            let expected = Located {
                layout,
                generation,
                present: [true; 3],
            };
            assert_eq!(found, Some(expected), "n {n:#x}");
            let check = check_frame(&luma, &found.unwrap(), 1);
            assert_eq!(check.verdict, Verdict::Consistent(n));
            assert_eq!(check.strip_runs.len(), 1);
            assert_eq!(check.strip_runs[0].2, (n & 0xff) as u8);
        }
    }

    #[test]
    fn test_verify_drawn_accepts_a_good_buffer_and_catches_one_bad_row() {
        let (mut buf, layout) = frame_of(1234, 2, W, H);
        assert_eq!(verify_drawn(&luma_of(&buf, W, H), &layout, 1234, 2), Ok(()));
        assert!(verify_drawn(&luma_of(&buf, W, H), &layout, 1235, 2).is_err());
        assert!(verify_drawn(&luma_of(&buf, W, H), &layout, 1234, 3).is_err());
        // One row of the middle band's code row goes grey: caught, though the block centre
        // (row 16) still reads
        let y = (layout.band_y[1] + 3) as usize;
        let row = W as usize * 4;
        buf[y * row..(y + 1) * row].fill(128);
        let err = verify_drawn(&luma_of(&buf, W, H), &layout, 1234, 2).unwrap_err();
        assert!(err.contains("band 1 row 3"), "{err}");
    }

    #[test]
    fn test_locate_finds_a_window_anywhere() {
        // A 1850x600 pattern drawn at (31, 237) inside a black 1920x1080 picture
        let (w, h, ox, oy) = (1850u32, 600u32, 31u32, 237u32);
        let (window, layout) = frame_of(42, 9, w, h);
        let mut screen = vec![0u8; (W * H * 4) as usize];
        for y in 0..h {
            let src = &window[(y * w * 4) as usize..][..(w * 4) as usize];
            let dst = (((y + oy) * W + ox) * 4) as usize;
            screen[dst..dst + src.len()].copy_from_slice(src);
        }
        let luma = luma_of(&screen, W, H);
        let found = locate(&luma, W, H).unwrap();
        assert_eq!(found.generation, 9);
        assert_eq!(found.layout.band_x, layout.band_x + ox);
        assert_eq!(found.layout.band_y, layout.band_y.map(|y| y + oy));
        assert_eq!(
            check_frame(&luma, &found, 1).verdict,
            Verdict::Consistent(42)
        );
    }

    /// The negative control: torn pictures with known cuts are caught, on the right rows.
    #[test]
    fn test_torn_pictures_are_caught_at_the_cut() {
        let (a, layout) = frame(1000);
        let (b, _) = frame(1001);
        let at = located(layout);
        // Top band rows 32..96, middle 508..572, bottom 984..1048
        let cases = [
            // (cut row, expected kind, bands from)
            (40, TornKind::StripOnly, [1001, 1001, 1001]), // inside the top band, above its samples
            (100, TornKind::Bands, [1000, 1001, 1001]),    // between top and middle
            (300, TornKind::Bands, [1000, 1001, 1001]),
            (700, TornKind::Bands, [1000, 1000, 1001]), // between middle and bottom
            (1040, TornKind::StripOnly, [1000, 1000, 1000]), // inside the bottom band, below its samples
        ];
        for (cut, kind, bands) in cases {
            for step in [1, 2] {
                let torn = torn_at(&a, &b, cut);
                let check = check_frame(&luma_of(&torn, W, H), &at, step);
                assert_eq!(check.verdict, Verdict::Torn(kind), "cut {cut}");
                assert_eq!(check.bands.map(|c| c.unwrap().n), bands, "cut {cut}");
                let (last_before, first_after) = check.cut().expect("a cut in the strip");
                assert!(
                    last_before < cut && first_after >= cut && first_after - last_before <= step,
                    "cut {cut}, step {step}: strip says {last_before}..{first_after}"
                );
            }
        }
    }

    #[test]
    fn test_locate_survives_a_band_partly_covered() {
        // The scenario (iii) case: a dark window over the lower rows of the top band's
        // complement, on part of its width. The band reads only off its true row, and its own
        // centring lands off the common left edge; the others put it right
        let (mut buf, layout) = frame(1408);
        let top = layout.band_y[0];
        for y in top + BLOCK + 14..top + BAND_HEIGHT {
            let row = &mut buf[(y * W * 4) as usize..];
            for x in 700..1200u32 {
                row[(x * 4) as usize..(x * 4 + 4) as usize].fill(0);
            }
        }
        let luma = luma_of(&buf, W, H);
        assert_eq!(
            decode_band(&luma, layout.band_x, top),
            None,
            "unreadable at its true row"
        );
        let found = locate(&luma, W, H).expect("located despite the covered band");
        assert_eq!(found.layout.band_x, layout.band_x);
        assert_eq!(&found.layout.band_y[1..], &layout.band_y[1..]);
        assert!(found.layout.band_y[0].abs_diff(top) < BLOCK / 2);
        let verdict = check_frame(&luma, &found, 1).verdict;
        assert!(
            matches!(verdict, Verdict::Consistent(1408) | Verdict::Partial(1408)),
            "{verdict:?}"
        );
    }

    #[test]
    fn test_locate_with_a_hidden_band() {
        // The bottom band behind a panel: located by the other two, read as partial
        let (mut buf, layout) = frame_of(900, 42, W, H);
        let hide = |buf: &mut Vec<u8>, y: u32| {
            let rows = &mut buf[(y * W * 4) as usize..((y + BAND_HEIGHT) * W * 4) as usize];
            for px in rows.as_chunks_mut::<4>().0 {
                *px = [30, 30, 30, 255];
            }
        };
        hide(&mut buf, layout.band_y[2]);
        {
            let luma = luma_of(&buf, W, H);
            let found = locate(&luma, W, H).expect("two bands are enough");
            assert_eq!(found.present, [true, true, false]);
            assert_eq!(found.generation, 42);
            assert_eq!(&found.layout.band_y[..2], &layout.band_y[..2]);
            assert_eq!(check_frame(&luma, &found, 1).verdict, Verdict::Partial(900));
        }
        // One band alone is not enough
        hide(&mut buf, layout.band_y[1]);
        assert_eq!(locate(&luma_of(&buf, W, H), W, H), None);
    }

    #[test]
    fn test_noise_is_never_torn() {
        // Random black/white blocks of several sizes over the whole picture, with a stale
        // layout: whatever reads, it must not be "torn"
        let layout = Layout::for_size(W, H).unwrap();
        let mut rng = XorShift(0x9e37_79b9_7f4a_7c15);
        for size in [4u32, 8, 16, 32] {
            let mut buf = vec![0u8; (W * H * 4) as usize];
            for by in (0..H).step_by(size as usize) {
                for bx in (0..W).step_by(size as usize) {
                    let v = if rng.next() & 1 == 1 { 255 } else { 0 };
                    for y in by..(by + size).min(H) {
                        let row = &mut buf[(y * W * 4) as usize..];
                        for x in bx..(bx + size).min(W) {
                            row[(x * 4) as usize..(x * 4 + 4) as usize].fill(v);
                        }
                    }
                }
            }
            let verdict = check_frame(&luma_of(&buf, W, H), &located(layout), 1).verdict;
            assert!(
                !matches!(verdict, Verdict::Torn(_)),
                "size {size}: {verdict:?}"
            );
        }
    }

    #[test]
    fn test_a_pattern_with_noise_below_it_is_not_torn() {
        // The scenario (iii) artefact: the layout of a 1080-row window, then the window
        // becomes 1012 rows with content below it. The top band still reads, now with a new
        // generation: stale layout, never torn
        let (tall, tall_layout) = frame_of(500, 1, W, H);
        let tall_located = locate(&luma_of(&tall, W, H), W, H).unwrap();
        assert_eq!(tall_located.layout, tall_layout);
        let (short, _) = frame_of(501, 2, W, 1012);
        let mut screen = vec![0u8; (W * H * 4) as usize];
        screen[..short.len()].copy_from_slice(&short);
        let mut rng = XorShift(7);
        for px in screen[short.len()..].as_chunks_mut::<4>().0 {
            *px = [(rng.next() & 0xff) as u8; 4];
        }
        let check = check_frame(&luma_of(&screen, W, H), &tall_located, 1);
        assert_eq!(check.verdict, Verdict::StaleLayout);
    }

    #[test]
    fn test_mixed_generations_are_not_torn() {
        let (a, layout) = frame_of(10, 4, W, H);
        let (b, _) = frame_of(11, 5, W, H);
        let mixed = torn_at(&a, &b, 300);
        let check = check_frame(
            &luma_of(&mixed, W, H),
            &Located {
                layout,
                generation: 4,
                present: [true; 3],
            },
            1,
        );
        assert_eq!(check.verdict, Verdict::MixedGeometry);
    }

    #[test]
    fn test_covered_bands_and_no_code() {
        let (mut buf, layout) = frame(77);
        // A window over the middle band: only two bands read
        let row = W as usize * 4;
        let y = layout.band_y[1] as usize;
        for line in buf[y * row..(y + BAND_HEIGHT as usize) * row].chunks_mut(row) {
            line.fill(200);
        }
        let check = check_frame(&luma_of(&buf, W, H), &located(layout), 1);
        assert_eq!(check.verdict, Verdict::Partial(77));

        let grey = vec![128u8; (W * H * 4) as usize];
        let luma = luma_of(&grey, W, H);
        assert_eq!(
            check_frame(&luma, &located(layout), 1).verdict,
            Verdict::NoCode
        );
        assert_eq!(locate(&luma, W, H), None);
    }

    #[test]
    fn test_reads_despite_limited_range_and_noise() {
        // What a decoder gives back: 16-235 luma with some noise
        let (buf, layout) = frame_of(0x0234_5678, 6, W, H);
        let squeezed: Vec<u8> = buf
            .iter()
            .enumerate()
            .map(|(i, &v)| {
                let noise = (i * 2_654_435_761 % 13) as i32 - 6;
                (16 + i32::from(v) * 219 / 255 + noise).clamp(0, 255) as u8
            })
            .collect();
        let luma = luma_of(&squeezed, W, H);
        let found = locate(&luma, W, H).unwrap();
        assert_eq!(found.layout, layout);
        assert_eq!(
            check_frame(&luma, &found, 4).verdict,
            Verdict::Consistent(0x0234_5678)
        );
    }

    #[test]
    fn test_checksums_catch_a_flipped_bit() {
        let bits = band_bits(BandCode {
            n: 99,
            generation: 3,
            band: 1,
        });
        let payload = &bits[2..2 + PAYLOAD_BITS];
        assert_eq!(u64::from(crc6(&payload[..38])), value_of(&payload[38..]));
        for i in 0..38 {
            let mut flipped = payload.to_vec();
            flipped[i] = !flipped[i];
            assert_ne!(
                u64::from(crc6(&flipped[..38])),
                value_of(&flipped[38..]),
                "bit {i}"
            );
        }
        let cells = strip_bits(0xa5);
        let low = &cells[2..10];
        for i in 0..8 {
            let mut flipped = low.to_vec();
            flipped[i] = !flipped[i];
            assert_ne!(crc4(&flipped), crc4(low), "strip bit {i}");
        }
    }
}
