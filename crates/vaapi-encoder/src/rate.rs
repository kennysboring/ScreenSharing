//! Rate control: what the encoder asks the driver for, as plain values, so they are tested
//! without a GPU. [`crate::vaapi`] turns them into the VA config attribute and the RateControl,
//! HRD and FrameRate misc buffers.
//!
//! How Mesa (radeonsi, VCE) reads them, from its source (26.2.5):
//! - CBR: `target = peak = bits_per_second`. VBR: `target = bits_per_second x
//!   target_percentage / 100`, `peak = bits_per_second`.
//! - The RateControl buffer sets the VBV to one second of the target; an HRD buffer after it
//!   replaces that size and sets the initial fullness. So HRD must come after RateControl.
//! - Filler data is on unless `disable_bit_stuffing` is set. Frame skipping is always off.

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

/// Whether `nal` (without start code) is filler data (type 12). Bit stuffing is turned off,
/// but if the driver writes filler anyway it is dropped before sending.
pub fn is_filler(nal: &[u8]) -> bool {
    nal.first().is_some_and(|b| b & 0x1f == 12)
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
