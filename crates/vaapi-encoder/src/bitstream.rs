//! H.264 bitstream pieces the encoder needs: SPS/PPS matching what Mesa's VCE backend writes,
//! the packed slice header for each frame, and splitting the coded output into NALs.
//!
//! The VCE firmware writes the real slice headers and Mesa writes its own SPS/PPS (Mesa 26.2
//! `radeon_vce.c`): `frame_num` always has 7 bits, and the PPS declares deblocking fields only
//! when the filter is disabled or has offsets. Our SPS/PPS must agree with those choices, both
//! to fill the VA parameter buffers consistently and to be a valid fallback when an IDR comes
//! back without headers. In spikes/encoder the driver's SPS/PPS were byte-identical to these.

use crate::Error;
use cros_codecs::codec::h264::{
    nalu_writer::NaluWriter,
    parser::{Level, Pps, PpsBuilder, Profile, Sps, SpsBuilder},
    synthesizer::Synthesizer,
};
use std::rc::Rc;

/// Fixed quantizer (CQP): middle of the 0..51 range.
pub const QP: u8 = 26;
/// frame_num width the VCE firmware uses (Mesa forces log2_max_frame_num_minus4 = 3).
pub const FRAME_NUM_BITS: usize = 7;
pub const MAX_FRAME_NUM: u32 = 1 << FRAME_NUM_BITS;

/// H.264 level for a frame size and rate: 4.0 covers 1080p30, 4.2 covers 1080p60.
pub fn level_for(width: u32, height: u32, fps: u32) -> Level {
    let macroblocks_per_second = width.div_ceil(16) * height.div_ceil(16) * fps;
    if macroblocks_per_second <= 245_760 {
        Level::L4
    } else {
        Level::L4_2
    }
}

/// What the SPS VUI declares.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Vui {
    /// BT.709 limited range. The VA sequence buffer has no colour fields: Mesa reads them from
    /// the packed SPS and writes them in its own SPS.
    pub bt709: bool,
    /// Frame rate as timing info (num_units_in_tick 1, time_scale 2 x fps, frame rate not
    /// fixed, since ours varies). Mesa's VA frontend takes its rate control frame rate from
    /// it, and assumes 30/1 without it.
    pub fps: Option<u32>,
}

/// SPS and PPS of the stream: Constrained Baseline, CAVLC, one reference frame, POC type 2,
/// with the VUI `vui` asks for (none if it asks for nothing).
pub fn build_headers(
    width: u32,
    height: u32,
    level: Level,
    vui: Vui,
) -> Result<(Rc<Sps>, Rc<Pps>), Error> {
    // frame_mbs_only and chroma_format must be set before resolution(), which computes the crop
    let mut sps = SpsBuilder::new()
        .seq_parameter_set_id(0)
        .profile_idc(Profile::Baseline)
        .level_idc(level)
        .chroma_format_idc(1)
        .frame_mbs_only_flag(true)
        .direct_8x8_inference_flag(true)
        .max_num_ref_frames(1)
        .max_frame_num(MAX_FRAME_NUM)
        .pic_order_cnt_type(2)
        .resolution(width, height)
        .build();
    // Constrained Baseline is Baseline (66) with constraint_set1; set0 too, as ffmpeg does
    let sps_mut = Rc::get_mut(&mut sps).ok_or("SPS is shared")?;
    sps_mut.constraint_set0_flag = true;
    sps_mut.constraint_set1_flag = true;
    if vui.bt709 || vui.fps.is_some() {
        // Only what `vui` asks for; every other part of the VUI is absent (no HRD: WebRTC does
        // not need it, and the driver only writes what our packed SPS carries)
        sps_mut.vui_parameters_present_flag = true;
        let v = &mut sps_mut.vui_parameters;
        v.aspect_ratio_info_present_flag = false;
        v.overscan_info_present_flag = false;
        v.video_signal_type_present_flag = vui.bt709;
        if vui.bt709 {
            // Limited range (16-235), BT.709 primaries, transfer and matrix (H.264 Tables
            // E-3/E-4/E-5 value 1)
            v.video_format = 5; // unspecified
            v.video_full_range_flag = false;
            v.colour_description_present_flag = true;
            v.colour_primaries = 1;
            v.transfer_characteristics = 1;
            v.matrix_coefficients = 1;
        }
        v.chroma_loc_info_present_flag = false;
        v.timing_info_present_flag = vui.fps.is_some();
        if let Some(fps) = vui.fps {
            // A frame is two field ticks: fps = time_scale / (2 x num_units_in_tick)
            v.num_units_in_tick = 1;
            v.time_scale = fps.checked_mul(2).ok_or("fps too large for the VUI")?;
            v.fixed_frame_rate_flag = false;
        }
        v.nal_hrd_parameters_present_flag = false;
        v.vcl_hrd_parameters_present_flag = false;
        v.pic_struct_present_flag = false;
        v.bitstream_restriction_flag = false;
    }
    let pps = PpsBuilder::new(Rc::clone(&sps))
        .pic_parameter_set_id(0)
        .pic_init_qp(QP)
        // With the default deblocking filter the VCE slice header has no deblocking fields
        .deblocking_filter_control_present_flag(false)
        .build();
    Ok((sps, pps))
}

/// SPS as an Annex B NAL (start code and emulation prevention included).
pub fn sps_bytes(sps: &Sps) -> Result<Vec<u8>, Error> {
    let mut bytes = Vec::new();
    Synthesizer::<Sps, _>::synthesize(3, sps, &mut bytes, true)
        .map_err(|e| format!("SPS: {e:?}"))?;
    Ok(bytes)
}

/// PPS as an Annex B NAL (start code and emulation prevention included).
pub fn pps_bytes(pps: &Pps) -> Result<Vec<u8>, Error> {
    let mut bytes = Vec::new();
    Synthesizer::<Pps, _>::synthesize(3, pps, &mut bytes, true)
        .map_err(|e| format!("PPS: {e:?}"))?;
    Ok(bytes)
}

/// Bits of an Exp-Golomb ue(v) code.
pub fn ue_bits(value: u32) -> u32 {
    2 * (value + 1).ilog2() + 1
}

/// Bits of an Exp-Golomb se(v) code.
pub fn se_bits(value: i32) -> u32 {
    let code = if value > 0 {
        2 * value as u32 - 1
    } else {
        2 * value.unsigned_abs()
    };
    ue_bits(code)
}

/// Packed slice header matching [`build_headers`] (CAVLC, POC type 2, 7-bit frame_num, no
/// deblocking fields, no reordering, no MMCO). Returns the Annex B bytes and their length in
/// bits, without the padding of the last byte.
///
/// Mesa parses it for slice parameters and, for an IDR, needs it to emit SPS/PPS; the bytes are
/// not copied into the output, since the firmware writes the real slice header.
pub fn slice_header(idr: bool, frame_num: u32, idr_pic_id: u32) -> Result<(Vec<u8>, u32), Error> {
    let err = |e| format!("slice header: {e:?}");
    // slice_type 7 / 5: I / P, with all slices of the picture of that type
    let slice_type: u32 = if idr { 7 } else { 5 };
    let (nal_ref_idc, nal_type) = if idr { (3, 5) } else { (2, 1) };

    let mut bytes = Vec::new();
    let mut bits = (4 + 1) * 8; // start code + NAL header
    {
        let mut w = NaluWriter::new(&mut bytes, true);
        w.write_header(nal_ref_idc, nal_type).map_err(err)?;
        for value in [0, slice_type, 0] {
            // first_mb_in_slice, slice_type, pic_parameter_set_id
            w.write_ue(value).map_err(err)?;
            bits += ue_bits(value);
        }
        w.write_u(FRAME_NUM_BITS, frame_num % MAX_FRAME_NUM)
            .map_err(err)?;
        bits += FRAME_NUM_BITS as u32;
        if idr {
            w.write_ue(idr_pic_id).map_err(err)?;
            bits += ue_bits(idr_pic_id);
        } else {
            w.write_u(1, 0u32).map_err(err)?; // num_ref_idx_active_override_flag
            w.write_u(1, 0u32).map_err(err)?; // ref_pic_list_modification_flag_l0
            bits += 2;
        }
        // dec_ref_pic_marking: IDR no_output_of_prior_pics + long_term_reference; P adaptive = 0
        let marking_bits = if idr { 2 } else { 1 };
        w.write_u(marking_bits, 0u32).map_err(err)?;
        bits += marking_bits as u32;
        w.write_se(0i32).map_err(err)?; // slice_qp_delta
        bits += se_bits(0);
    } // dropping the writer flushes the last, partial byte
    Ok((bytes, bits))
}

/// Splits Annex B data into NAL payloads without their 3- or 4-byte start codes.
pub fn split_nals(data: &[u8]) -> Vec<&[u8]> {
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 3 <= data.len() {
        if data[i..i + 3] == [0, 0, 1] {
            starts.push(i + 3);
            i += 3;
        } else {
            i += 1;
        }
    }
    starts
        .iter()
        .enumerate()
        .map(|(k, &start)| {
            let mut end = starts.get(k + 1).map_or(data.len(), |&next| next - 3);
            // A 4-byte start code leaves a zero byte before the next 00 00 01
            if k + 1 < starts.len() && end > start && data[end - 1] == 0 {
                end -= 1;
            }
            &data[start..end]
        })
        .collect()
}

/// NAL unit type of a NAL without start code.
pub fn nal_type(nal: &[u8]) -> Option<u8> {
    nal.first().map(|b| b & 0x1f)
}

/// pic_init_qp of the PPS [`build_headers`] makes (and Mesa writes, byte for byte): the base of
/// every slice's QP.
pub const PIC_INIT_QP: i32 = QP as i32;

/// The first `max` bytes of a NAL's payload as RBSP: emulation prevention bytes (the 03 after
/// two zero bytes) removed.
fn rbsp(nal: &[u8], max: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(max.min(nal.len()));
    let mut zeros = 0;
    for &byte in nal {
        if out.len() >= max {
            break;
        }
        if zeros >= 2 && byte == 3 {
            zeros = 0;
            continue;
        }
        zeros = if byte == 0 { zeros + 1 } else { 0 };
        out.push(byte);
    }
    out
}

/// Reads bits MSB first; `None` past the end.
struct Bits<'a> {
    data: &'a [u8],
    pos: usize,
}

impl Bits<'_> {
    fn bit(&mut self) -> Option<u32> {
        let byte = self.data.get(self.pos / 8)?;
        let bit = (byte >> (7 - self.pos % 8)) & 1;
        self.pos += 1;
        Some(u32::from(bit))
    }

    fn u(&mut self, bits: u32) -> Option<u32> {
        (0..bits).try_fold(0, |value, _| Some((value << 1) | self.bit()?))
    }

    /// Exp-Golomb ue(v).
    fn ue(&mut self) -> Option<u32> {
        let mut zeros = 0;
        while self.bit()? == 0 {
            zeros += 1;
            if zeros > 31 {
                return None;
            }
        }
        Some((1u32 << zeros) - 1 + self.u(zeros)?)
    }

    /// Exp-Golomb se(v).
    fn se(&mut self) -> Option<i32> {
        let code = self.ue()?;
        let magnitude = code.div_ceil(2) as i32;
        Some(if code % 2 == 1 { magnitude } else { -magnitude })
    }
}

/// The QP of a coded slice of this stream: `pic_init_qp` (the PPS's) plus the slice header's
/// slice_qp_delta, as the VCE firmware wrote it. `nal`: a slice NAL (type 1 or 5) without its
/// start code. The header is read as the SPS/PPS of [`build_headers`] lay it out (7-bit
/// frame_num, POC type 2, frame pictures only, CAVLC, no weighted prediction, no redundant
/// pictures), with whatever the firmware chose for the optional parts: a reference count
/// override, list modifications, adaptive marking. `None` for another NAL, a B or SI slice, a
/// header cut short, or a QP outside 0..=51.
pub fn slice_qp(nal: &[u8], pic_init_qp: i32) -> Option<u8> {
    let (&header, payload) = nal.split_first()?;
    let nal_ref_idc = (header >> 5) & 3;
    let idr = match header & 0x1f {
        5 => true,
        1 => false,
        _ => return None,
    };
    // A slice header of this stream is well under 64 bytes
    let data = rbsp(payload, 64);
    let mut b = Bits {
        data: &data,
        pos: 0,
    };
    b.ue()?; // first_mb_in_slice
    // slice_type: P 0/5, I 2/7; B, SP, SI do not occur in Constrained Baseline here
    let p_slice = match b.ue()? % 5 {
        0 => true,
        2 => false,
        _ => return None,
    };
    b.ue()?; // pic_parameter_set_id
    b.u(FRAME_NUM_BITS as u32)?; // frame_num
    if idr {
        b.ue()?; // idr_pic_id
    }
    if p_slice {
        if b.u(1)? == 1 {
            b.ue()?; // num_ref_idx_l0_active_minus1
        }
        // ref_pic_list_modification_flag_l0, then the list until idc 3
        if b.u(1)? == 1 {
            loop {
                match b.ue()? {
                    3 => break,
                    0..=2 => {
                        b.ue()?; // abs_diff_pic_num_minus1 or long_term_pic_num
                    }
                    _ => return None,
                }
            }
        }
    }
    if nal_ref_idc != 0 {
        if idr {
            b.u(2)?; // no_output_of_prior_pics_flag, long_term_reference_flag
        } else if b.u(1)? == 1 {
            // adaptive_ref_pic_marking_mode_flag: operations until 0
            loop {
                let operation = b.ue()?;
                match operation {
                    0 => break,
                    1 | 2 | 6 | 4 => {
                        b.ue()?;
                    }
                    3 => {
                        b.ue()?;
                        b.ue()?;
                    }
                    5 => {}
                    _ => return None,
                }
            }
        }
    }
    let qp = pic_init_qp + b.se()?;
    u8::try_from(qp).ok().filter(|&qp| qp <= 51)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_split_nals_handles_3_and_4_byte_start_codes() {
        let data = [
            0, 0, 0, 1, 0x67, 0xaa, 0, 0, 1, 0x68, 0xbb, 0, 0, 0, 1, 0x65, 0xcc, 0xdd,
        ];
        assert_eq!(
            split_nals(&data),
            [&[0x67, 0xaa][..], &[0x68, 0xbb], &[0x65, 0xcc, 0xdd]]
        );
    }

    #[test]
    fn test_slice_header_bits_fit_the_written_bytes() {
        for (idr, frame_num, idr_pic_id) in
            [(true, 0, 0), (true, 0, 5), (false, 1, 0), (false, 59, 0)]
        {
            let (bytes, bits) = slice_header(idr, frame_num, idr_pic_id).unwrap();
            // The last byte is padded with zeros, so the bits round up to the byte count
            assert_eq!(bits.div_ceil(8) as usize, bytes.len());
            assert_eq!(&bytes[..4], &[0, 0, 0, 1]);
            assert_eq!(bytes[4] & 0x1f, if idr { 5 } else { 1 });
        }
    }

    #[test]
    fn test_headers_match_the_vce_spike_output() {
        // SPS/PPS that Mesa's VCE backend returned in spikes/encoder for 1920x1080 at level 4.0
        let (sps, pps) = build_headers(1920, 1080, Level::L4, Vui::default()).unwrap();
        let mut headers = sps_bytes(&sps).unwrap();
        headers.extend(pps_bytes(&pps).unwrap());
        assert_eq!(
            headers,
            [
                0, 0, 0, 1, 0x67, 0x42, 0xc0, 0x28, 0x91, 0xa0, 0x1e, 0x00, 0x89, 0xf9, 0x50, 0, 0,
                0, 1, 0x68, 0xce, 0x38, 0x80
            ]
        );
    }

    #[test]
    fn test_bt709_vui_headers_match_the_driver_output() {
        // SPS/PPS Mesa's VCE backend wrote in spikes/encoder --encode-vpp (out-vpp.h264): it
        // parses the VUI from the packed SPS and writes the same bytes
        let vui = Vui {
            bt709: true,
            fps: None,
        };
        let (sps, pps) = build_headers(1920, 1080, Level::L4, vui).unwrap();
        let mut headers = sps_bytes(&sps).unwrap();
        headers.extend(pps_bytes(&pps).unwrap());
        assert_eq!(
            headers,
            [
                0, 0, 0, 1, 0x67, 0x42, 0xc0, 0x28, 0x91, 0xa0, 0x1e, 0x00, 0x89, 0xf9, 0x66, 0xa0,
                0x20, 0x20, 0x20, 0x40, 0, 0, 0, 1, 0x68, 0xce, 0x38, 0x80
            ]
        );
    }

    /// The SPS written for `vui`, parsed back.
    fn parsed_sps(vui: Vui) -> Rc<cros_codecs::codec::h264::parser::Sps> {
        use cros_codecs::codec::h264::parser::{Nalu, Parser};
        let (sps, _) = build_headers(1920, 1080, Level::L4, vui).unwrap();
        let bytes = sps_bytes(&sps).unwrap();
        let nalu = Nalu::next(&mut std::io::Cursor::new(&bytes[..])).unwrap();
        let mut parser = Parser::default();
        Rc::clone(parser.parse_sps(&nalu).unwrap())
    }

    #[test]
    fn test_timing_info_round_trips_with_and_without_bt709() {
        for bt709 in [false, true] {
            let sps = parsed_sps(Vui {
                bt709,
                fps: Some(30),
            });
            assert!(sps.vui_parameters_present_flag);
            let v = &sps.vui_parameters;
            assert!(v.timing_info_present_flag);
            assert_eq!((v.num_units_in_tick, v.time_scale), (1, 60), "30 fps");
            assert!(!v.fixed_frame_rate_flag, "our frame rate varies");
            assert_eq!(v.video_signal_type_present_flag, bt709);
            if bt709 {
                assert_eq!(
                    (
                        v.colour_primaries,
                        v.transfer_characteristics,
                        v.matrix_coefficients
                    ),
                    (1, 1, 1)
                );
                assert!(!v.video_full_range_flag);
            }
            assert!(!v.nal_hrd_parameters_present_flag && !v.vcl_hrd_parameters_present_flag);
            // The picture itself is unchanged: 1920x1088 coded, cropped to 1080 rows
            assert_eq!((sps.width(), sps.height()), (1920, 1088));
            assert!(sps.frame_cropping_flag);
            assert_eq!(sps.frame_crop_bottom_offset, 4);
        }
        assert!(!parsed_sps(Vui::default()).vui_parameters_present_flag);
    }

    #[test]
    fn test_the_sps_shows_the_size_sent() {
        use cros_codecs::codec::h264::parser::{Nalu, Parser};
        // 720p is whole macroblocks high; the others are cropped, 1280x536 and 1366 wide too
        for (width, height) in [
            (1280, 720),
            (1152, 720),
            (1280, 536),
            (720, 1280),
            (1366, 768),
            // 900 rows are 56.25 macroblocks: 912 coded. And screens that are not 16:9 there
            (1600, 900),
            (1440, 900),
            (1126, 900),
            (1600, 676),
            (1600, 670),
            (900, 1600),
        ] {
            let (sps, _) = build_headers(width, height, Level::L4, Vui::default()).unwrap();
            let bytes = sps_bytes(&sps).unwrap();
            let nalu = Nalu::next(&mut std::io::Cursor::new(&bytes[..])).unwrap();
            let parsed = Rc::clone(Parser::default().parse_sps(&nalu).unwrap());
            assert_eq!(parsed.width(), width.next_multiple_of(16));
            assert_eq!(parsed.height(), height.next_multiple_of(16));
            let shown = parsed.visible_rectangle();
            assert_eq!((shown.min.x, shown.min.y), (0, 0));
            assert_eq!((shown.max.x, shown.max.y), (width, height));
        }
    }

    #[test]
    fn test_900_rows_are_912_coded_and_12_cropped() {
        let (sps, _) = build_headers(1600, 900, Level::L4, Vui::default()).unwrap();
        assert_eq!((sps.width(), sps.height()), (1600, 912));
        assert!(sps.frame_cropping_flag);
        // In units of 2 rows (4:2:0, frames only)
        assert_eq!(sps.frame_crop_bottom_offset, 6);
        let others = [
            sps.frame_crop_top_offset,
            sps.frame_crop_left_offset,
            sps.frame_crop_right_offset,
        ];
        assert_eq!(others, [0; 3]);
    }

    #[test]
    fn test_level_for() {
        assert_eq!(level_for(1920, 1080, 30) as u8, Level::L4 as u8);
        assert_eq!(level_for(1920, 1080, 60) as u8, Level::L4_2 as u8);
        assert_eq!(level_for(1280, 720, 60) as u8, Level::L4 as u8);
        assert_eq!(level_for(1600, 900, 30) as u8, Level::L4 as u8);
    }
    /// A slice NAL (no start code) as the firmware might write it: `idr` or P, with an
    /// override, list modifications ((idc, value) before the closing 3), adaptive marking
    /// operations ((op, values)), and `delta` as slice_qp_delta.
    fn slice(
        nal_ref_idc: u8,
        idr: bool,
        frame_num: u32,
        override_refs: Option<u32>,
        modifications: &[(u32, u32)],
        marking: Option<&[(u32, &[u32])]>,
        delta: i32,
    ) -> Vec<u8> {
        let mut bytes = Vec::new();
        {
            let mut w = NaluWriter::new(&mut bytes, true);
            w.write_header(nal_ref_idc, if idr { 5 } else { 1 })
                .unwrap();
            w.write_ue(0u32).unwrap(); // first_mb_in_slice
            w.write_ue(if idr { 7u32 } else { 5 }).unwrap();
            w.write_ue(0u32).unwrap();
            w.write_u(FRAME_NUM_BITS, frame_num).unwrap();
            if idr {
                w.write_ue(3u32).unwrap(); // idr_pic_id
            } else {
                match override_refs {
                    Some(n) => {
                        w.write_u(1, 1u32).unwrap();
                        w.write_ue(n).unwrap();
                    }
                    None => {
                        w.write_u(1, 0u32).unwrap();
                    }
                }
                w.write_u(1, u32::from(!modifications.is_empty())).unwrap();
                if !modifications.is_empty() {
                    for &(idc, value) in modifications {
                        w.write_ue(idc).unwrap();
                        w.write_ue(value).unwrap();
                    }
                    w.write_ue(3u32).unwrap();
                }
            }
            if nal_ref_idc != 0 {
                if idr {
                    w.write_u(2, 0u32).unwrap();
                } else {
                    match marking {
                        Some(ops) => {
                            w.write_u(1, 1u32).unwrap();
                            for &(op, values) in ops {
                                w.write_ue(op).unwrap();
                                for &v in values {
                                    w.write_ue(v).unwrap();
                                }
                            }
                            w.write_ue(0u32).unwrap();
                        }
                        None => {
                            w.write_u(1, 0u32).unwrap();
                        }
                    }
                }
            }
            w.write_se(delta).unwrap();
            // Some slice data after the header
            w.write_u(8, 0xa5u32).unwrap();
            w.write_u(8, 0x5au32).unwrap();
        }
        // The writer puts a 4-byte start code first
        assert_eq!(&bytes[..4], [0, 0, 0, 1]);
        bytes.split_off(4)
    }

    #[test]
    fn test_slice_qp_of_our_own_packed_headers() {
        // slice_header() writes slice_qp_delta 0: the PPS's QP
        for idr in [true, false] {
            let (bytes, _) = slice_header(idr, 5, 1).unwrap();
            assert_eq!(slice_qp(&bytes[4..], PIC_INIT_QP), Some(26), "idr {idr}");
        }
    }

    #[test]
    fn test_slice_qp_of_idr_and_p_slices() {
        assert_eq!(
            slice_qp(&slice(3, true, 0, None, &[], None, -5), PIC_INIT_QP),
            Some(21)
        );
        assert_eq!(
            slice_qp(&slice(2, false, 17, None, &[], None, 16), PIC_INIT_QP),
            Some(42)
        );
        // With the optional parts the firmware might use
        let busy = slice(
            2,
            false,
            127,
            Some(0),
            &[(0, 2), (1, 0), (2, 4)],
            Some(&[(1, &[0]), (3, &[1, 2]), (5, &[]), (6, &[1])]),
            3,
        );
        assert_eq!(slice_qp(&busy, PIC_INIT_QP), Some(29));
        // A non-reference P slice has no marking
        assert_eq!(
            slice_qp(&slice(0, false, 3, None, &[], None, 2), PIC_INIT_QP),
            Some(28)
        );
        // Another base QP
        assert_eq!(
            slice_qp(&slice(2, false, 3, None, &[], None, 0), 30),
            Some(30)
        );
    }

    #[test]
    fn test_slice_qp_refuses_what_is_not_a_slice_or_out_of_range() {
        assert_eq!(slice_qp(&[0x67, 0x42, 0x00], PIC_INIT_QP), None, "an SPS");
        assert_eq!(slice_qp(&[], PIC_INIT_QP), None);
        assert_eq!(
            slice_qp(&slice(2, false, 3, None, &[], None, 40), PIC_INIT_QP),
            None,
            "QP 66"
        );
        let cut = slice(3, true, 0, None, &[], None, 1);
        assert_eq!(slice_qp(&cut[..2], PIC_INIT_QP), None, "cut short");
        // A B slice (type 1 / 6)
        let mut bytes = Vec::new();
        {
            let mut w = NaluWriter::new(&mut bytes, true);
            w.write_header(2, 1).unwrap();
            w.write_ue(0u32).unwrap();
            w.write_ue(6u32).unwrap();
            w.write_u(8, 0xffu32).unwrap();
        }
        assert_eq!(slice_qp(&bytes[4..], PIC_INIT_QP), None);
    }

    #[test]
    fn test_rbsp_removes_emulation_prevention_bytes() {
        assert_eq!(
            rbsp(&[0, 0, 3, 1, 0, 0, 3, 0, 7, 0, 3], 64),
            [0, 0, 1, 0, 0, 0, 7, 0, 3]
        );
        assert_eq!(rbsp(&[1, 2, 3, 4], 2), [1, 2]);
        // A header whose raw bits hold 00 00 03 (frame_num 0, then idr_pic_id 2^21 - 1 as
        // ue(v), 21 leading zeros): the writer inserts an emulation prevention byte, the reader
        // drops it
        let mut bytes = Vec::new();
        {
            let mut w = NaluWriter::new(&mut bytes, true);
            w.write_header(3, 5).unwrap();
            w.write_ue(0u32).unwrap();
            w.write_ue(7u32).unwrap();
            w.write_ue(0u32).unwrap();
            w.write_u(FRAME_NUM_BITS, 0u32).unwrap();
            w.write_ue(2_097_151u32).unwrap();
            w.write_u(2, 0u32).unwrap();
            w.write_se(-1i32).unwrap();
            w.write_u(8, 0xa5u32).unwrap();
        }
        let tricky = &bytes[4..];
        assert!(
            tricky.windows(3).any(|w| w == [0, 0, 3]),
            "an emulation prevention byte: {tricky:02x?}"
        );
        assert_eq!(slice_qp(tricky, PIC_INIT_QP), Some(25));
    }
}
