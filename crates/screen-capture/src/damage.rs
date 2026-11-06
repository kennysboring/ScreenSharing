//! What a frame's `SPA_META_VideoDamage` says changed since the previous frame.
//!
//! The metadata is an array of regions; producers end the list with an invalid (empty) region,
//! as `spa_meta_region_is_valid` checks, so a list that starts with one means "nothing changed".

/// One damaged rectangle, in pixels of the frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Damage {
    /// The buffer has no damage metadata
    Absent,
    /// The metadata is there and lists no region: nothing changed
    Empty,
    /// Some regions changed
    Partial,
    /// A region covers the whole frame (the producer does not track damage, or all changed)
    Full,
}

/// The regions of the list: those before the first empty one, which ends it.
pub fn valid_regions(regions: &[Rect]) -> &[Rect] {
    let end = regions
        .iter()
        .position(|r| r.width == 0 || r.height == 0)
        .unwrap_or(regions.len());
    &regions[..end]
}

/// Classifies the damage regions of a `width` x `height` frame (`None`: no metadata).
pub fn classify(regions: Option<&[Rect]>, width: u32, height: u32) -> Damage {
    let Some(regions) = regions else {
        return Damage::Absent;
    };
    let mut any = false;
    for r in valid_regions(regions) {
        any = true;
        let covers = r.x <= 0
            && r.y <= 0
            && i64::from(r.x) + i64::from(r.width) >= i64::from(width)
            && i64::from(r.y) + i64::from(r.height) >= i64::from(height);
        if covers {
            return Damage::Full;
        }
    }
    if any { Damage::Partial } else { Damage::Empty }
}

/// Frames counted by damage class.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct DamageCounts {
    pub absent: u64,
    pub empty: u64,
    pub partial: u64,
    pub full: u64,
}

impl DamageCounts {
    pub fn add(&mut self, damage: Damage) {
        *match damage {
            Damage::Absent => &mut self.absent,
            Damage::Empty => &mut self.empty,
            Damage::Partial => &mut self.partial,
            Damage::Full => &mut self.full,
        } += 1;
    }

    pub fn total(&self) -> u64 {
        self.absent + self.empty + self.partial + self.full
    }
}

impl std::fmt::Display for DamageCounts {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "no damage {}, partial {}, full {}, meta absent {}",
            self.empty, self.partial, self.full, self.absent
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const fn rect(x: i32, y: i32, width: u32, height: u32) -> Rect {
        Rect {
            x,
            y,
            width,
            height,
        }
    }

    #[test]
    fn test_classify() {
        let (w, h) = (1920, 1080);
        assert_eq!(classify(None, w, h), Damage::Absent);
        assert_eq!(classify(Some(&[]), w, h), Damage::Empty);
        assert_eq!(classify(Some(&[rect(0, 0, 0, 0)]), w, h), Damage::Empty);
        assert_eq!(
            classify(Some(&[rect(10, 10, 100, 20)]), w, h),
            Damage::Partial
        );
        assert_eq!(classify(Some(&[rect(0, 0, w, h)]), w, h), Damage::Full);
        // Larger than the frame still covers it
        assert_eq!(
            classify(Some(&[rect(-5, -5, w + 10, h + 10)]), w, h),
            Damage::Full
        );
        // Regions after the terminating empty one are not part of the list
        assert_eq!(
            classify(Some(&[rect(0, 0, 0, 0), rect(0, 0, w, h)]), w, h),
            Damage::Empty
        );
        assert_eq!(
            classify(Some(&[rect(5, 5, 10, 10), rect(0, 0, w, h)]), w, h),
            Damage::Full
        );
        // Two halves are reported as partial: only a single covering region counts as full
        assert_eq!(
            classify(Some(&[rect(0, 0, w, h / 2), rect(0, 540, w, h / 2)]), w, h),
            Damage::Partial
        );
    }

    #[test]
    fn test_valid_regions_stop_at_the_first_empty_one() {
        let a = rect(1, 2, 3, 4);
        let b = rect(5, 6, 7, 8);
        assert_eq!(valid_regions(&[a, b]), &[a, b]);
        assert_eq!(valid_regions(&[a, rect(0, 0, 0, 9), b]), &[a]);
        assert_eq!(valid_regions(&[rect(0, 0, 5, 0), a]), &[]);
        assert_eq!(valid_regions(&[]), &[]);
    }

    #[test]
    fn test_counts() {
        let mut c = DamageCounts::default();
        for d in [Damage::Empty, Damage::Empty, Damage::Full, Damage::Absent] {
            c.add(d);
        }
        assert_eq!(
            c,
            DamageCounts {
                absent: 1,
                empty: 2,
                partial: 0,
                full: 1
            }
        );
        assert_eq!(c.total(), 4);
        assert_eq!(
            c.to_string(),
            "no damage 2, partial 0, full 1, meta absent 1"
        );
    }
}
