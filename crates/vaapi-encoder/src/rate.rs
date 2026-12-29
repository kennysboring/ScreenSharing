//! Rate control: what the encoder asks the driver for, as plain values, so they are tested
//! without a GPU. [`crate::vaapi`] turns them into the VA config attribute and the RateControl,
//! HRD and FrameRate misc buffers.
//!
//! How Mesa (radeonsi, VCE) reads them, from its source (checked again on 26.3.1; the details,
//! with files and functions, are in `RATE_CONTROL.md` at the crate's root):
//! - CBR: `target = peak = bits_per_second`. VBR: `target = bits_per_second x
//!   target_percentage / 100`, `peak = bits_per_second`.
//! - The RateControl buffer sets the VBV to one second of the target; an HRD buffer after it
//!   replaces that size and sets the initial fullness. So HRD must come after RateControl.
//! - Filler data is on unless `disable_bit_stuffing` is set. Frame skipping is always off.
//! - The firmware only gets a new rate control config when the target (or the frame rate, the
//!   mode, the fixed QPs) changes: min/max QP, peak and VBV ride along with it, and a change
//!   of those alone stays in Mesa ([`reaches_firmware`]).
//! - Mesa tells the firmware of a "rate control GOP" of [`mesa_rc_gop_frames`] frames, counted
//!   over every picture of the VA context, whatever IDRs we actually send.

use crate::Error;
use std::time::Duration;

/// Highest rate accepted: level 4 Constrained Baseline allows 20 Mbit/s (VCL).
pub const MAX_BITS_PER_SECOND: u32 = 20_000_000;
/// Lowest rate accepted. Below this a 1080p screen is unreadable.
pub const MIN_BITS_PER_SECOND: u32 = 100_000;
/// VBV (decoder buffer) size, as time at the peak rate. Large enough for a ~130 KB IDR at
/// 4 Mbit/s; a smaller one squeezes the IDR, a larger one makes bigger bursts.
pub const VBV: Duration = Duration::from_millis(500);
/// QP range for screen content: the floor stops a still screen from spending bits on an ever
/// lower QP, the ceiling keeps text readable while things move. With a floor of 20 a still
/// screen took ~2-2.3 Mbit/s in CBR and VBR at 4 Mbit/s, held at 20; 26 is the fixed QP the
/// CQP mode used.
pub const MIN_QP: u32 = 26;
pub const MAX_QP: u32 = 42;
/// The highest QP H.264 has.
pub const H264_MAX_QP: u32 = 51;

/// A QP ceiling other than [`MAX_QP`] (the capture probe's measurements: whether the firmware
/// keeps to a new one while it runs, and what each costs): from [`MIN_QP`] to [`H264_MAX_QP`].
pub fn validate_max_qp(max_qp: u32) -> Result<(), Error> {
    if (MIN_QP..=H264_MAX_QP).contains(&max_qp) {
        Ok(())
    } else {
        Err(format!("max QP {max_qp} is outside {MIN_QP}..={H264_MAX_QP}").into())
    }
}
/// VBR target as a percentage of the peak.
pub const VBR_TARGET_PERCENT: u32 = 70;

/// How the encoder controls its rate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RateControl {
    /// Fixed QP ([`crate::bitstream::QP`]): the size follows the content.
    Cqp,
    /// Constant bit rate: the encoder aims at `bits_per_second` all the time, a still screen
    /// included (with a lower QP, down to [`MIN_QP`]).
    Cbr { bits_per_second: u32 },
    /// Variable bit rate with a ceiling of `peak_bits_per_second` and a target of
    /// [`VBR_TARGET_PERCENT`] of it.
    Vbr { peak_bits_per_second: u32 },
}

/// The mode the VA config attribute asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Cqp,
    Cbr,
    Vbr,
}

/// The values of the misc buffers for a bit rate mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RcParams {
    /// RateControl: the peak in VBR, the rate in CBR
    pub bits_per_second: u32,
    pub target_percentage: u32,
    pub min_qp: u32,
    pub max_qp: u32,
    /// RateControl flag: no filler data NALs (they only take bandwidth)
    pub disable_bit_stuffing: bool,
    /// HRD: buffer size in bits
    pub vbv_bits: u32,
    /// HRD: initial fullness in bits (the buffer starts full, so the first IDR fits)
    pub initial_fullness_bits: u32,
    /// FrameRate: frames per second (denominator 1)
    pub framerate: u32,
}

impl RcParams {
    /// The same with `max_qp` as the QP ceiling instead, if given.
    pub fn with_max_qp(self, max_qp: Option<u32>) -> Self {
        Self {
            max_qp: max_qp.unwrap_or(self.max_qp),
            ..self
        }
    }
}

impl RateControl {
    pub fn mode(&self) -> Mode {
        match self {
            Self::Cqp => Mode::Cqp,
            Self::Cbr { .. } => Mode::Cbr,
            Self::Vbr { .. } => Mode::Vbr,
        }
    }

    /// The peak rate, or `None` for CQP.
    pub fn peak_bits_per_second(&self) -> Option<u32> {
        match *self {
            Self::Cqp => None,
            Self::Cbr { bits_per_second } => Some(bits_per_second),
            Self::Vbr {
                peak_bits_per_second,
            } => Some(peak_bits_per_second),
        }
    }

    pub fn validate(&self) -> Result<(), Error> {
        match self.peak_bits_per_second() {
            Some(bps) if !(MIN_BITS_PER_SECOND..=MAX_BITS_PER_SECOND).contains(&bps) => {
                Err(format!(
                    "bit rate {bps} bit/s is outside {MIN_BITS_PER_SECOND}..={MAX_BITS_PER_SECOND}"
                )
                .into())
            }
            _ => Ok(()),
        }
    }

    /// The same mode at another rate (the CBR rate or the VBR peak): the mode is fixed when the
    /// encoder opens, the rate can change while it runs. `None` for CQP, which has no rate.
    pub fn with_peak(&self, bits_per_second: u32) -> Option<Self> {
        match self {
            Self::Cqp => None,
            Self::Cbr { .. } => Some(Self::Cbr { bits_per_second }),
            Self::Vbr { .. } => Some(Self::Vbr {
                peak_bits_per_second: bits_per_second,
            }),
        }
    }

    /// The misc buffer values at `fps`, or `None` for CQP (which sends none).
    pub fn params(&self, fps: u32) -> Option<RcParams> {
        let bits_per_second = self.peak_bits_per_second()?;
        let target_percentage = match self.mode() {
            Mode::Vbr => VBR_TARGET_PERCENT,
            _ => 100,
        };
        let vbv_bits = (u64::from(bits_per_second) * VBV.as_millis() as u64 / 1000) as u32;
        Some(RcParams {
            bits_per_second,
            target_percentage,
            min_qp: MIN_QP,
            max_qp: MAX_QP,
            disable_bit_stuffing: true,
            vbv_bits,
            initial_fullness_bits: vbv_bits,
            framerate: fps,
        })
    }
}

impl RcParams {
    /// The target Mesa computes from the RateControl buffer (`picture_h264_enc.c`,
    /// `vlVaHandleVAEncMiscParameterTypeRateControlH264`): the rate in CBR, `bits_per_second x
    /// (target_percentage / 100.0)` truncated in VBR. CBR's `target_percentage` is 100, so one
    /// formula covers both.
    pub fn mesa_target_bits_per_second(&self) -> u32 {
        (f64::from(self.bits_per_second) * (f64::from(self.target_percentage) / 100.0)) as u32
    }
}

/// Whether going from `before` to `after` (the same mode and frame rate) sends the firmware a
/// new rate control config: Mesa's `rvce_begin_frame` (`radeon_vce.c`) compares the method, the
/// fixed QPs, the target and the frame rate, not min/max QP, peak or VBV. Those reach the
/// firmware only together with a new target.
pub fn reaches_firmware(before: &RcParams, after: &RcParams) -> bool {
    before.mesa_target_bits_per_second() != after.mesa_target_bits_per_second()
        || before.framerate != after.framerate
}

/// Largest multiplier of Mesa's rate control GOP (`VL_VA_ENC_GOP_COEFF`, `va_private.h`).
const MESA_GOP_COEFF_MAX: u32 = 16;
/// Mesa's IDR period when the sequence buffer gives 0 (`PIPE_DEFAULT_INTRA_IDR_PERIOD`).
const MESA_DEFAULT_IDR_PERIOD: u32 = 30;

/// Length in frames of the "rate control GOP" Mesa describes to the VCE firmware
/// (`vlVaHandleVAEncSequenceParameterBufferTypeH264`, `picture_h264_enc.c`): the IDR period
/// times an even multiplier that brings it near 1024 frames, at most 16. Mesa counts every
/// picture of the VA context in it (`gop_cnt`, never reset by an IDR) and sends the firmware,
/// with each picture, how many I and P pictures remain in it (`i_remain`, `p_remain`). What
/// the firmware does at its boundary is not visible in Mesa.
pub fn mesa_rc_gop_frames(intra_idr_period: u32) -> u32 {
    let period = if intra_idr_period == 0 {
        MESA_DEFAULT_IDR_PERIOD
    } else {
        intra_idr_period
    };
    // Mesa: ((1024 + period - 1) / period + 1) / 2 * 2, the even number at or above it
    let coeff = 1024u32.div_ceil(period).div_ceil(2) * 2;
    period * coeff.min(MESA_GOP_COEFF_MAX)
}

/// The misc buffers a frame carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MiscSet {
    None,
    /// RateControl then HRD: a new rate on a P-frame. Mesa's RateControl handler resets the VBV
    /// size (to one second of the target), so HRD must follow it to put ours back; the driver
    /// sends the firmware a new rate control config on that frame because the target changed
    /// (`need_rate_control` in radeon_vce.c), without an IDR. FrameRate is not needed: only the
    /// sequence buffer, sent on IDRs, resets it.
    RateAndHrd,
    /// RateControl, HRD, FrameRate: every IDR, after the sequence buffer that resets the rate
    /// control frame rate.
    All,
}

/// One misc buffer of the rate control.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MiscKind {
    RateControl,
    Hrd,
    FrameRate,
}

impl MiscSet {
    /// The buffers, in the order they must be sent: Mesa applies them in that order, and
    /// RateControl resets what HRD then sets.
    pub fn kinds(self) -> &'static [MiscKind] {
        match self {
            MiscSet::None => &[],
            MiscSet::RateAndHrd => &[MiscKind::RateControl, MiscKind::Hrd],
            MiscSet::All => &[MiscKind::RateControl, MiscKind::Hrd, MiscKind::FrameRate],
        }
    }
}

/// The misc buffers for the next frame: everything on an IDR, the rate on the first P-frame
/// after it changed, nothing otherwise; never any in CQP.
pub fn misc_for_frame(mode: Mode, idr: bool, rate_changed: bool) -> MiscSet {
    match (mode, idr, rate_changed) {
        (Mode::Cqp, _, _) => MiscSet::None,
        (_, true, _) => MiscSet::All,
        (_, false, true) => MiscSet::RateAndHrd,
        (_, false, false) => MiscSet::None,
    }
}

/// Whether `nal` (without start code) is filler data (type 12). Bit stuffing is turned off,
/// but if the driver writes filler anyway it is dropped before sending.
pub fn is_filler(nal: &[u8]) -> bool {
    nal.first().is_some_and(|b| b & 0x1f == 12)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_what_a_6_mbit_peak_asks_of_the_driver() {
        let vbr = RateControl::Vbr {
            peak_bits_per_second: 6_000_000,
        };
        let p = vbr.params(30).unwrap();
        assert_eq!(p.bits_per_second, 6_000_000);
        assert_eq!(p.mesa_target_bits_per_second(), 4_200_000);
        assert_eq!(p.vbv_bits, 3_000_000);
        assert_eq!((p.min_qp, p.max_qp), (MIN_QP, MAX_QP));
    }

    #[test]
    fn test_a_qp_ceiling_other_than_42() {
        assert!(validate_max_qp(26).is_ok());
        assert!(validate_max_qp(51).is_ok());
        assert!(validate_max_qp(25).is_err());
        assert!(validate_max_qp(52).is_err());
        let p = RateControl::Vbr {
            peak_bits_per_second: 2_000_000,
        }
        .params(30)
        .expect("a bit rate mode");
        assert_eq!(p.max_qp, MAX_QP);
        assert_eq!(p.with_max_qp(None), p);
        let capped = p.with_max_qp(Some(46));
        assert_eq!(capped.max_qp, 46);
        assert_eq!(
            RcParams {
                max_qp: MAX_QP,
                ..capped
            },
            p
        );
        // A new ceiling alone is not a new target: Mesa keeps it (see `reaches_firmware`)
        assert!(!reaches_firmware(&p, &capped));
    }

    #[test]
    fn test_with_peak_keeps_the_mode() {
        let vbr = RateControl::Vbr {
            peak_bits_per_second: 4_000_000,
        };
        assert_eq!(
            vbr.with_peak(1_000_000),
            Some(RateControl::Vbr {
                peak_bits_per_second: 1_000_000
            })
        );
        let cbr = RateControl::Cbr {
            bits_per_second: 4_000_000,
        };
        assert_eq!(
            cbr.with_peak(2_500_000),
            Some(RateControl::Cbr {
                bits_per_second: 2_500_000
            })
        );
        assert_eq!(RateControl::Cqp.with_peak(1_000_000), None);
    }

    #[test]
    fn test_misc_for_frame() {
        for mode in [Mode::Cbr, Mode::Vbr] {
            assert_eq!(misc_for_frame(mode, true, false), MiscSet::All);
            assert_eq!(
                misc_for_frame(mode, true, true),
                MiscSet::All,
                "the IDR carries it"
            );
            assert_eq!(misc_for_frame(mode, false, true), MiscSet::RateAndHrd);
            assert_eq!(misc_for_frame(mode, false, false), MiscSet::None);
        }
        for (idr, changed) in [(true, true), (false, true), (true, false)] {
            assert_eq!(misc_for_frame(Mode::Cqp, idr, changed), MiscSet::None);
        }
    }

    #[test]
    fn test_hrd_always_follows_rate_control() {
        use MiscKind::*;
        assert_eq!(MiscSet::RateAndHrd.kinds(), [RateControl, Hrd]);
        assert_eq!(MiscSet::All.kinds(), [RateControl, Hrd, FrameRate]);
        assert!(MiscSet::None.kinds().is_empty());
    }

    #[test]
    fn test_a_new_peak_brings_its_own_vbv() {
        // 500 ms of the new peak, starting full: the HRD that follows the RateControl
        let p = RateControl::Vbr {
            peak_bits_per_second: 1_000_000,
        }
        .params(30)
        .expect("params");
        assert_eq!((p.bits_per_second, p.vbv_bits), (1_000_000, 500_000));
        assert_eq!(p.initial_fullness_bits, p.vbv_bits);
    }

    #[test]
    fn test_cqp_sends_no_misc_buffers() {
        assert_eq!(RateControl::Cqp.mode(), Mode::Cqp);
        assert_eq!(RateControl::Cqp.params(30), None);
        assert!(RateControl::Cqp.validate().is_ok());
    }

    #[test]
    fn test_cbr_params() {
        let rc = RateControl::Cbr {
            bits_per_second: 4_000_000,
        };
        assert_eq!(rc.mode(), Mode::Cbr);
        assert_eq!(
            rc.params(30),
            Some(RcParams {
                bits_per_second: 4_000_000,
                target_percentage: 100,
                min_qp: 26,
                max_qp: 42,
                disable_bit_stuffing: true,
                vbv_bits: 2_000_000,
                initial_fullness_bits: 2_000_000,
                framerate: 30,
            })
        );
    }

    #[test]
    fn test_vbr_params() {
        let rc = RateControl::Vbr {
            peak_bits_per_second: 4_000_000,
        };
        assert_eq!(rc.mode(), Mode::Vbr);
        let p = rc.params(60).unwrap();
        assert_eq!(p.bits_per_second, 4_000_000);
        assert_eq!(p.target_percentage, 70);
        // The VBV follows the peak, not the target
        assert_eq!(p.vbv_bits, 2_000_000);
        assert_eq!(p.framerate, 60);
    }

    #[test]
    fn test_hrd_fullness_in_64ths_does_not_overflow_at_the_maximum() {
        // Mesa computes vbv_buf_lv = (initial_fullness << 6) / buffer_size in 32 bits
        let p = RateControl::Cbr {
            bits_per_second: MAX_BITS_PER_SECOND,
        }
        .params(30)
        .unwrap();
        let shifted = p.initial_fullness_bits.checked_mul(64).unwrap();
        assert_eq!(shifted / p.vbv_bits, 64);
    }

    #[test]
    fn test_rejects_rates_outside_the_range() {
        for bps in [0, MIN_BITS_PER_SECOND - 1, MAX_BITS_PER_SECOND + 1] {
            assert!(
                RateControl::Cbr {
                    bits_per_second: bps
                }
                .validate()
                .is_err()
            );
            assert!(
                RateControl::Vbr {
                    peak_bits_per_second: bps
                }
                .validate()
                .is_err()
            );
        }
        for bps in [MIN_BITS_PER_SECOND, 4_000_000, MAX_BITS_PER_SECOND] {
            assert!(
                RateControl::Cbr {
                    bits_per_second: bps
                }
                .validate()
                .is_ok()
            );
        }
    }

    #[test]
    fn test_is_filler() {
        assert!(is_filler(&[0x0c, 0xff, 0xff, 0x80]));
        // nal_ref_idc bits do not matter
        assert!(is_filler(&[0x6c]));
        assert!(!is_filler(&[0x65, 0x88])); // IDR
        assert!(!is_filler(&[0x67])); // SPS
        assert!(!is_filler(&[]));
    }

    #[test]
    fn test_mesa_target() {
        let vbr = RateControl::Vbr {
            peak_bits_per_second: 4_000_000,
        };
        assert_eq!(
            vbr.params(30).unwrap().mesa_target_bits_per_second(),
            2_800_000
        );
        let cbr = RateControl::Cbr {
            bits_per_second: 1_000_000,
        };
        assert_eq!(
            cbr.params(30).unwrap().mesa_target_bits_per_second(),
            1_000_000
        );
    }

    #[test]
    fn test_only_a_new_target_reaches_the_firmware() {
        let at = |bps| {
            RateControl::Vbr {
                peak_bits_per_second: bps,
            }
            .params(30)
            .unwrap()
        };
        assert!(reaches_firmware(&at(4_000_000), &at(1_000_000)));
        assert!(!reaches_firmware(&at(4_000_000), &at(4_000_000)));
        // A new max QP alone stays in Mesa
        let mut tighter = at(4_000_000);
        tighter.max_qp = 36;
        assert!(!reaches_firmware(&at(4_000_000), &tighter));
        // With a new target it goes along
        tighter.bits_per_second = 2_000_000;
        assert!(reaches_firmware(&at(4_000_000), &tighter));
        // So does a new frame rate
        let mut faster = at(4_000_000);
        faster.framerate = 60;
        assert!(reaches_firmware(&at(4_000_000), &faster));
    }

    #[test]
    fn test_mesa_rc_gop() {
        // The probe's GOP (60 frames, 2 s at 30 fps): 18 rounds to 16
        assert_eq!(mesa_rc_gop_frames(60), 960);
        // The streamer's screen GOP (120 frames, 4 s): (9 + 1) / 2 * 2 = 10
        assert_eq!(mesa_rc_gop_frames(120), 1200);
        // The test source's (60 frames) and Mesa's default
        assert_eq!(mesa_rc_gop_frames(30), 480);
        assert_eq!(mesa_rc_gop_frames(0), 480);
        assert_eq!(mesa_rc_gop_frames(128), 1024);
        assert_eq!(mesa_rc_gop_frames(1024), 2048);
    }
}
