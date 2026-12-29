//! The size a picture is sent at: the captured one made smaller to fit a [`Bounds`], in the same
//! proportion and with even sides (NV12 has one chroma sample for each 2x2 pixels), and never
//! larger. The VPP does the scaling ([`crate::vpp`]); this is only the arithmetic.

/// The largest picture to send, whichever way it is turned: its longer side at most `long`, its
/// shorter one at most `short`. Both even.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Bounds {
    pub long: u32,
    pub short: u32,
}

/// 1280x720, or 720x1280 for a screen on its side.
pub const HD: Bounds = Bounds {
    long: 1280,
    short: 720,
};
/// 1600x900, or 900x1600 for a screen on its side.
pub const HD_PLUS: Bounds = Bounds {
    long: 1600,
    short: 900,
};
/// 1920x1080, or 1080x1920 for a screen on its side.
pub const FULL_HD: Bounds = Bounds {
    long: 1920,
    short: 1080,
};

impl Bounds {
    /// The size to send a `width` x `height` picture at. One that already fits keeps its size
    /// (an odd side loses its last pixel); otherwise one side goes to its bound and the other
    /// follows, to the nearest even number: at most one pixel away from the exact proportion.
    pub fn fit(self, width: u32, height: u32) -> (u32, u32) {
        let (long, short) = (width.max(height), width.min(height));
        let (long, short) = if long <= self.long && short <= self.short {
            (long & !1, short & !1)
        } else if u64::from(long) * u64::from(self.short) >= u64::from(short) * u64::from(self.long)
        {
            (self.long, scaled(short, self.long, long).min(self.short))
        } else {
            (scaled(long, self.short, short).min(self.long), self.short)
        };
        // A sliver of a picture still has a chroma sample
        let (long, short) = (long.max(2), short.max(2));
        if width >= height {
            (long, short)
        } else {
            (short, long)
        }
    }
}

/// `side` x `to` / `from`, to the nearest even number.
fn scaled(side: u32, to: u32, from: u32) -> u32 {
    let (product, from) = (u64::from(side) * u64::from(to), u64::from(from));
    // At most `side`, since `to` < `from`
    (2 * ((product + from) / (2 * from))) as u32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_common_screens() {
        for (screen, hd, full_hd) in [
            ((1920, 1080), (1280, 720), (1920, 1080)),
            ((2560, 1440), (1280, 720), (1920, 1080)),
            ((3840, 2160), (1280, 720), (1920, 1080)),
            ((1920, 1200), (1152, 720), (1728, 1080)),
            ((3440, 1440), (1280, 536), (1920, 804)),
            ((1366, 768), (1280, 720), (1366, 768)),
            // On its side, and smaller than either: never made larger
            ((1080, 1920), (720, 1280), (1080, 1920)),
            ((1280, 720), (1280, 720), (1280, 720)),
            ((800, 600), (800, 600), (800, 600)),
        ] {
            assert_eq!(HD.fit(screen.0, screen.1), hd, "{screen:?}");
            assert_eq!(FULL_HD.fit(screen.0, screen.1), full_hd, "{screen:?}");
        }
    }

    #[test]
    fn test_common_screens_at_900_rows() {
        for (screen, sent) in [
            ((1920, 1080), (1600, 900)),
            ((2560, 1440), (1600, 900)),
            ((3840, 2160), (1600, 900)),
            // 16:10, 4:3, 21:9 and 32:9
            ((1920, 1200), (1440, 900)),
            ((1600, 1200), (1200, 900)),
            ((2560, 1080), (1600, 676)),
            ((3440, 1440), (1600, 670)),
            ((5120, 1440), (1600, 450)),
            ((1080, 1920), (900, 1600)),
            // Never made larger
            ((1600, 900), (1600, 900)),
            ((1366, 768), (1366, 768)),
            ((1280, 1024), (1126, 900)),
            ((1280, 720), (1280, 720)),
            ((800, 600), (800, 600)),
        ] {
            assert_eq!(HD_PLUS.fit(screen.0, screen.1), sent, "{screen:?}");
        }
    }

    #[test]
    fn test_every_size_is_even_within_bounds_in_proportion_and_not_larger() {
        for bounds in [HD, HD_PLUS, FULL_HD] {
            for width in (2..8192).step_by(37) {
                for height in (2..8192).step_by(41) {
                    let (w, h) = bounds.fit(width, height);
                    let at = format!("{width}x{height} -> {w}x{h}");
                    assert!(w % 2 == 0 && h % 2 == 0 && w > 0 && h > 0, "{at}");
                    assert!(w <= width && h <= height, "{at}");
                    assert!(w.max(h) <= bounds.long && w.min(h) <= bounds.short, "{at}");
                    let (long, short) = (width.max(height), width.min(height));
                    let scale = (f64::from(bounds.long) / f64::from(long))
                        .min(f64::from(bounds.short) / f64::from(short))
                        .min(1.0);
                    for (side, sent) in [(width, w), (height, h)] {
                        let off = (f64::from(side) * scale - f64::from(sent)).abs();
                        assert!(off <= 1.0 || sent == 2, "{at}: {off} from the proportion");
                    }
                }
            }
        }
    }
}
