//! The VA-API encoder (feature `vaapi`): H.264 Constrained Baseline, IPPP with one reference,
//! CQP, CBR or VBR ([`RateControl`]), packed SPS/PPS/slice headers so the driver writes SPS/PPS
//! in front of every IDR.
//!
//! Only runs on an accepted kernel (see [`crate::kernel`]): on 7.2.2+ H.264 encode hangs the
//! RX 580's VCE.

use crate::{
    Error, Nal,
    bitstream::{
        MAX_FRAME_NUM, QP, Vui, build_headers, level_for, nal_type, pps_bytes, slice_header,
        split_nals, sps_bytes,
    },
    kernel,
    pacer::{FramePacer, KEEPALIVE},
    rate::{MiscKind, MiscSet, Mode, RateControl, is_filler, misc_for_frame},
    schedule::{IdrReason, IdrRequests, IdrScheduler},
    synthetic,
};
use cros_codecs::codec::h264::parser::{Pps, Sps};
use libva::{
    BufferType, Config as VaConfig, Context, Display, EncCodedBuffer, EncMiscParameter,
    EncMiscParameterFrameRate, EncMiscParameterHRD, EncMiscParameterRateControl,
    EncPackedHeaderParameter, EncPackedHeaderType, EncPictureParameter,
    EncPictureParameterBufferH264, EncSequenceParameter, EncSequenceParameterBufferH264,
    EncSliceParameter, EncSliceParameterBufferH264, H264EncFrameCropOffsets, H264EncPicFields,
    H264EncSeqFields, H264VuiFields, Image, MappedCodedBuffer, Picture, PictureH264, RcFlags,
    Surface, UsageHint, VAConfigAttrib, VAConfigAttribType, VAEntrypoint, VAImageFormat, VAProfile,
};
use std::{
    rc::Rc,
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

const PROFILE: VAProfile::Type = VAProfile::VAProfileH264ConstrainedBaseline;
const ENTRYPOINT: VAEntrypoint::Type = VAEntrypoint::VAEntrypointEncSlice;
const PACKED_HEADERS: u32 = libva::VA_ENC_PACKED_HEADER_SEQUENCE
    | libva::VA_ENC_PACKED_HEADER_PICTURE
    | libva::VA_ENC_PACKED_HEADER_SLICE;
const SLICE_TYPE_P: u8 = 0;
const SLICE_TYPE_I: u8 = 2;

#[derive(Debug, Clone)]
pub struct Config {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    /// Periodic IDR every this many frames; at most [`MAX_FRAME_NUM`] so frame_num never wraps
    /// inside a GOP (that case was not tested on the VCE).
    pub gop_frames: u32,
    /// Requested IDRs closer than this to the previous IDR wait until it has passed.
    pub min_forced_idr_interval: Duration,
    /// Declare BT.709 limited range in the SPS VUI: what the VPP writes from a capture. Without
    /// it the colour space is unspecified and each browser guesses.
    pub bt709_vui: bool,
    pub rate_control: RateControl,
    /// A QP ceiling other than [`rate::MAX_QP`](crate::rate::MAX_QP), in the RateControl
    /// buffer with the rate (the capture probe's `--max-qp`); `None`: the usual one
    pub max_qp: Option<u32>,
    /// Encode on a kernel that is not accepted (the caller's explicit override; the VCE may
    /// hang)
    pub allow_unsafe_kernel: bool,
}

impl Config {
    fn validate(&self) -> Result<(), Error> {
        if self.width == 0 || self.height == 0 || self.fps == 0 {
            return Err("width, height and fps must be > 0".into());
        }
        if !(1..=MAX_FRAME_NUM).contains(&self.gop_frames) {
            return Err(format!("gop_frames must be 1..={MAX_FRAME_NUM}").into());
        }
        if let Some(max_qp) = self.max_qp {
            crate::rate::validate_max_qp(max_qp)?;
        }
        self.rate_control.validate()
    }
}

fn va_rate_control(mode: Mode) -> u32 {
    match mode {
        Mode::Cqp => libva::VA_RC_CQP,
        Mode::Cbr => libva::VA_RC_CBR,
        Mode::Vbr => libva::VA_RC_VBR,
    }
}

fn invalid_pic() -> PictureH264 {
    PictureH264::new(
        libva::VA_INVALID_ID,
        0,
        libva::VA_PICTURE_H264_INVALID,
        0,
        0,
    )
}

fn reference_pic(surface: &Surface<()>, frame_num: u32) -> PictureH264 {
    let poc = 2 * frame_num as i32; // POC type 2: derived from frame_num
    PictureH264::new(
        surface.id(),
        frame_num,
        libva::VA_PICTURE_H264_SHORT_TERM_REFERENCE,
        poc,
        poc,
    )
}

/// An open VA-API H.264 encoder. Not `Send` (libva handles are reference counted with `Rc`):
/// create and use it on one thread.
pub struct Encoder {
    config: Config,
    _va_config: VaConfig,
    context: Rc<Context>,
    /// [0] input, at the picture size: the VPP writes the whole capture there, scaled if this is
    /// smaller (1080 or 720 rows, say).
    /// [1] and [2] reconstructions that alternate (current and reference), at the 16-aligned
    /// coded size like the context; the SPS crops the difference.
    surfaces: Vec<Surface<()>>,
    coded: EncCodedBuffer,
    nv12: VAImageFormat,
    sps: Rc<Sps>,
    pps: Rc<Pps>,
    mb_w: u32,
    mb_h: u32,
    recon_index: usize,
    frame_num: u32,
    idr_pic_id: u32,
    encoded_idrs: u32,
    /// Our SPS/PPS as NALs, used only if the driver returns an IDR without them
    fallback_headers: Vec<Vec<u8>>,
    /// Filler data NALs the driver wrote despite bit stuffing being off, dropped
    filler_dropped: u64,
    /// The rate changed ([`Encoder::set_rate_control`]) and no frame has carried it yet
    rate_changed: bool,
    display: Rc<Display>,
}

impl Encoder {
    pub fn open(config: &Config) -> Result<Self, Error> {
        config.validate()?;
        let release = kernel::running_release()?;
        if !config.allow_unsafe_kernel && !kernel::encode_allowed(&release) {
            return Err(format!(
                "kernel {release}: VA-API encode only runs on the kernels where it was tested \
                 (accepted: {})",
                kernel::accepted_list()
            )
            .into());
        }

        let display = Display::open().ok_or("could not open a VA-API display")?;
        if !display.query_config_profiles()?.contains(&PROFILE)
            || !display
                .query_config_entrypoints(PROFILE)?
                .contains(&ENTRYPOINT)
        {
            return Err("the driver has no H.264 Constrained Baseline encoder".into());
        }
        let mut attrs = [
            VAConfigAttrib {
                type_: VAConfigAttribType::VAConfigAttribRateControl,
                value: 0,
            },
            VAConfigAttrib {
                type_: VAConfigAttribType::VAConfigAttribEncPackedHeaders,
                value: 0,
            },
        ];
        display.get_config_attributes(PROFILE, ENTRYPOINT, &mut attrs)?;
        let va_rc = va_rate_control(config.rate_control.mode());
        if attrs[0].value == libva::VA_ATTRIB_NOT_SUPPORTED || attrs[0].value & va_rc == 0 {
            return Err(format!(
                "the driver does not offer {:?} rate control",
                config.rate_control.mode()
            )
            .into());
        }
        if attrs[1].value == libva::VA_ATTRIB_NOT_SUPPORTED
            || attrs[1].value & PACKED_HEADERS != PACKED_HEADERS
        {
            return Err("the driver does not accept packed SPS/PPS/slice headers".into());
        }

        let (mb_w, mb_h) = (config.width.div_ceil(16), config.height.div_ceil(16));
        let (coded_w, coded_h) = (mb_w * 16, mb_h * 16);
        let level = level_for(config.width, config.height, config.fps);
        let vui = Vui {
            bt709: config.bt709_vui,
            fps: Some(config.fps),
        };
        let (sps, pps) = build_headers(config.width, config.height, level, vui)?;

        let va_config = display.create_config(
            vec![
                VAConfigAttrib {
                    type_: VAConfigAttribType::VAConfigAttribRTFormat,
                    value: libva::VA_RT_FORMAT_YUV420,
                },
                VAConfigAttrib {
                    type_: VAConfigAttribType::VAConfigAttribRateControl,
                    value: va_rc,
                },
                VAConfigAttrib {
                    type_: VAConfigAttribType::VAConfigAttribEncPackedHeaders,
                    value: PACKED_HEADERS,
                },
            ],
            PROFILE,
            ENTRYPOINT,
        )?;
        let mut surfaces = display.create_surfaces(
            libva::VA_RT_FORMAT_YUV420,
            Some(libva::VA_FOURCC_NV12),
            config.width,
            config.height,
            Some(UsageHint::USAGE_HINT_ENCODER | UsageHint::USAGE_HINT_VPP_WRITE),
            vec![()],
        )?;
        surfaces.extend(display.create_surfaces(
            libva::VA_RT_FORMAT_YUV420,
            Some(libva::VA_FOURCC_NV12),
            coded_w,
            coded_h,
            Some(UsageHint::USAGE_HINT_ENCODER),
            vec![(), ()],
        )?);
        let context =
            display.create_context(&va_config, coded_w, coded_h, Some(&surfaces), true)?;
        let coded = context.create_enc_coded((coded_w * coded_h * 3 / 2) as usize)?;
        let nv12 = display
            .query_image_formats()?
            .into_iter()
            .find(|f| f.fourcc == libva::VA_FOURCC_NV12)
            .ok_or("the driver has no NV12 image format")?;

        let mut headers = sps_bytes(&sps)?;
        headers.extend(pps_bytes(&pps)?);
        let fallback_headers = split_nals(&headers)
            .into_iter()
            .map(<[u8]>::to_vec)
            .collect();

        Ok(Self {
            config: config.clone(),
            _va_config: va_config,
            context,
            surfaces,
            coded,
            nv12,
            sps,
            pps,
            mb_w,
            mb_h,
            recon_index: 1,
            frame_num: 0,
            idr_pic_id: 0,
            encoded_idrs: 0,
            fallback_headers,
            filler_dropped: 0,
            rate_changed: false,
            display,
        })
    }

    /// Encodes the input surface as an IDR and discards the output; returns how long it took.
    ///
    /// An encode after the encoder sat idle for ~1 s or more costs ~112 ms instead of ~11 ms
    /// (measured with `capture-probe --idle-sweep`; likely the VCE powering down). Called
    /// when a viewer is about to join an idle encoder, the cost is paid before its first frame.
    ///
    /// Only while nobody receives the stream: the next real frame must be an IDR, since the
    /// P-frames after this one would refer to a picture nobody got. A pacer resuming from
    /// idle starts with an IDR. Only `idr_pic_id` moves on.
    pub fn warm_up(&mut self) -> Result<Duration, Error> {
        let start = Instant::now();
        self.encode(0, true)?;
        Ok(start.elapsed())
    }

    /// A new rate, in the mode the encoder was opened with (the VA config fixes the mode). The
    /// next frame carries it: an IDR as always, a P-frame as RateControl then HRD, which the
    /// driver hands the firmware without an IDR. Out-of-range rates are refused.
    pub fn set_rate_control(&mut self, rate_control: RateControl) -> Result<(), Error> {
        self.set_rate_control_with_max_qp(rate_control, None)
    }

    /// [`Self::set_rate_control`] with a QP ceiling (`None`: the usual one), in the same
    /// RateControl buffer. Mesa hands the firmware a new config only when the target changes:
    /// a new ceiling alone stays in Mesa (`RATE_CONTROL.md`).
    pub fn set_rate_control_with_max_qp(
        &mut self,
        rate_control: RateControl,
        max_qp: Option<u32>,
    ) -> Result<(), Error> {
        if let Some(max_qp) = max_qp {
            crate::rate::validate_max_qp(max_qp)?;
        }
        if max_qp != self.config.max_qp {
            self.config.max_qp = max_qp;
            self.rate_changed = true;
        }
        if rate_control.mode() != self.config.rate_control.mode() {
            return Err(format!(
                "the encoder runs {:?}; it cannot switch to {:?} without reopening",
                self.config.rate_control.mode(),
                rate_control.mode()
            )
            .into());
        }
        rate_control.validate()?;
        if rate_control != self.config.rate_control {
            self.config.rate_control = rate_control;
            self.rate_changed = true;
        }
        Ok(())
    }

    /// The rate control now (the last one set).
    pub fn rate_control(&self) -> RateControl {
        self.config.rate_control
    }

    /// Filler data NALs dropped so far (expected 0: bit stuffing is turned off).
    pub fn filler_dropped(&self) -> u64 {
        self.filler_dropped
    }

    /// The VA display the encoder was opened on: the VPP and imported capture buffers must use
    /// it to write into [`Self::input_surface`].
    pub fn display(&self) -> &Rc<Display> {
        &self.display
    }

    /// The NV12 surface [`Self::encode`] reads, `width` x `height`. It keeps its content between
    /// frames, so encoding it again repeats the last picture (keepalive, IDR on a still screen).
    pub fn input_surface(&self) -> &Surface<()> {
        &self.surfaces[0]
    }

    /// Writes synthetic frame `index` into the input surface.
    pub fn upload_synthetic(&mut self, index: u32) -> Result<(), Error> {
        let (width, height) = (self.config.width, self.config.height);
        let input = &self.surfaces[0];
        {
            let mut image = Image::create_from(input, self.nv12, (width, height), (width, height))?;
            let va_image = *image.image();
            synthetic::fill_nv12(
                image.as_mut(),
                [va_image.pitches[0] as usize, va_image.pitches[1] as usize],
                [va_image.offsets[0] as usize, va_image.offsets[1] as usize],
                width as usize,
                height as usize,
                index as usize,
            );
        } // dropping the Image writes it back when it was not derived
        input.sync()?;
        Ok(())
    }

    fn seq_param(&self) -> EncSequenceParameterBufferH264 {
        let sps = &self.sps;
        let seq_fields = H264EncSeqFields::new(
            u32::from(sps.chroma_format_idc),
            u32::from(sps.frame_mbs_only_flag),
            0,
            0,
            u32::from(sps.direct_8x8_inference_flag),
            u32::from(sps.log2_max_frame_num_minus4),
            u32::from(sps.pic_order_cnt_type),
            u32::from(sps.log2_max_pic_order_cnt_lsb_minus4),
            0,
        );
        // Of the VUI flags VA has, only timing info is set, as in the packed SPS: Mesa takes the
        // rate control frame rate from it (30/1 without it). The colour description VA lacks
        // travels in the packed SPS.
        let vui = sps.vui_parameters_present_flag.then(|| {
            H264VuiFields::new(
                0,
                u32::from(sps.vui_parameters.timing_info_present_flag),
                0,
                0,
                0,
                u32::from(sps.vui_parameters.fixed_frame_rate_flag),
                0,
                0,
            )
        });
        let (num_units_in_tick, time_scale) = if sps.vui_parameters.timing_info_present_flag {
            (
                sps.vui_parameters.num_units_in_tick,
                sps.vui_parameters.time_scale,
            )
        } else {
            (0, 0)
        };
        let crop = sps.frame_cropping_flag.then(|| {
            H264EncFrameCropOffsets::new(
                sps.frame_crop_left_offset,
                sps.frame_crop_right_offset,
                sps.frame_crop_top_offset,
                sps.frame_crop_bottom_offset,
            )
        });
        EncSequenceParameterBufferH264::new(
            sps.seq_parameter_set_id,
            sps.level_idc as u8,
            self.config.gop_frames, // intra_period
            self.config.gop_frames, // intra_idr_period
            1,                      // ip_period: no B-frames
            // Mesa ignores it (the RateControl misc buffer sets the rate); kept coherent
            self.config.rate_control.peak_bits_per_second().unwrap_or(0),
            u32::from(sps.max_num_ref_frames),
            self.mb_w as u16,
            self.mb_h as u16,
            &seq_fields,
            0,
            0,
            0,
            0,
            0,
            [0; 256],
            crop,
            vui,
            0,
            0,
            0,
            num_units_in_tick,
            time_scale,
        )
    }

    /// RateControl, HRD and FrameRate misc buffers, in that order (the first two alone carry a
    /// rate change on a P-frame, see [`MiscSet`]): Mesa applies them in the
    /// order given, RateControl sets the VBV to one second of the target and HRD then replaces
    /// it; the sequence buffer before them resets the frame rate from the VUI.
    fn rate_control_buffers(&self, set: MiscSet) -> Vec<EncMiscParameter> {
        let Some(p) = self
            .config
            .rate_control
            .params(self.config.fps)
            .map(|p| p.with_max_qp(self.config.max_qp))
        else {
            return Vec::new();
        };
        let flags = || RcFlags::new(0, 0, u32::from(p.disable_bit_stuffing), 0, 0, 0, 0, 0, 0);
        set.kinds()
            .iter()
            .map(|kind| match kind {
                MiscKind::RateControl => {
                    EncMiscParameter::RateControl(EncMiscParameterRateControl::new(
                        p.bits_per_second,
                        p.target_percentage,
                        0, // window_size: unused by Mesa
                        0, // initial_qp: unused by Mesa
                        p.min_qp,
                        0, // basic_unit_size
                        flags(),
                        0,
                        p.max_qp,
                        0,
                        0,
                    ))
                }
                MiscKind::Hrd => EncMiscParameter::HRD(EncMiscParameterHRD::new(
                    p.initial_fullness_bits,
                    p.vbv_bits,
                )),
                MiscKind::FrameRate => {
                    EncMiscParameter::FrameRate(EncMiscParameterFrameRate::new(p.framerate, 0))
                }
            })
            .collect()
    }

    /// Encodes the frame in the input surface. P-frames refer to the previous frame's
    /// reconstruction. Returns its NALs without start codes, SPS and PPS first for an IDR.
    pub fn encode(&mut self, index: u32, idr: bool) -> Result<Vec<Nal>, Error> {
        if idr {
            self.frame_num = 0;
            if self.encoded_idrs > 0 {
                self.idr_pic_id = (self.idr_pic_id + 1) % 65536;
            }
            self.encoded_idrs += 1;
        } else {
            self.frame_num = (self.frame_num + 1) % MAX_FRAME_NUM;
        }
        let reference_index = 3 - self.recon_index;
        let (recon, reference) = (
            &self.surfaces[self.recon_index],
            &self.surfaces[reference_index],
        );
        let (sps, pps) = (&self.sps, &self.pps);
        let poc = 2 * self.frame_num as i32;
        let reference_frame_num = (self.frame_num + MAX_FRAME_NUM - 1) % MAX_FRAME_NUM;

        let mut reference_frames: [PictureH264; 16] = std::array::from_fn(|_| invalid_pic());
        let mut ref_list_0: [PictureH264; 32] = std::array::from_fn(|_| invalid_pic());
        if !idr {
            reference_frames[0] = reference_pic(reference, reference_frame_num);
            ref_list_0[0] = reference_pic(reference, reference_frame_num);
        }
        let pic_fields = H264EncPicFields::new(
            u32::from(idr),
            1, // every frame is the reference of the next one
            u32::from(pps.entropy_coding_mode_flag),
            0,
            0,
            0,
            0,
            u32::from(pps.deblocking_filter_control_present_flag),
            0,
            0,
            0,
        );
        let pic = EncPictureParameterBufferH264::new(
            PictureH264::new(recon.id(), self.frame_num, 0, poc, poc),
            reference_frames,
            self.coded.id(),
            pps.pic_parameter_set_id,
            pps.seq_parameter_set_id,
            0, // last_picture: the stream does not end
            self.frame_num as u16,
            QP,
            pps.num_ref_idx_l0_default_active_minus1,
            pps.num_ref_idx_l1_default_active_minus1,
            pps.chroma_qp_index_offset,
            pps.second_chroma_qp_index_offset,
            &pic_fields,
        );
        let slice = EncSliceParameterBufferH264::new(
            0,
            self.mb_w * self.mb_h,
            libva::VA_INVALID_ID,
            if idr { SLICE_TYPE_I } else { SLICE_TYPE_P },
            pps.pic_parameter_set_id,
            self.idr_pic_id as u16,
            0,
            0,
            [0; 2],
            0,
            0,
            0,
            0,
            ref_list_0,
            std::array::from_fn(|_| invalid_pic()),
            0,
            0,
            0,
            [0; 32],
            [0; 32],
            0,
            [[0; 2]; 32],
            [[0; 2]; 32],
            0,
            [0; 32],
            [0; 32],
            0,
            [[0; 2]; 32],
            [[0; 2]; 32],
            0, // cabac_init_idc
            0, // slice_qp_delta
            0, // disable_deblocking_filter_idc
            0,
            0,
        );

        let context = &self.context;
        let mut picture = Picture::new(u64::from(index), Rc::clone(context), &self.surfaces[0]);
        if idr {
            // Sent again on every IDR: the sequence buffer resets the rate control frame rate
            picture.add_buffer(context.create_buffer(BufferType::EncSequenceParameter(
                EncSequenceParameter::H264(self.seq_param()),
            ))?);
        }
        let set = misc_for_frame(self.config.rate_control.mode(), idr, self.rate_changed);
        for misc in self.rate_control_buffers(set) {
            picture.add_buffer(context.create_buffer(BufferType::EncMiscParameter(misc))?);
        }
        picture.add_buffer(context.create_buffer(BufferType::EncPictureParameter(
            EncPictureParameter::H264(pic),
        ))?);
        let mut packed = Vec::new();
        if idr {
            packed.push((EncPackedHeaderType::Sequence, sps_bytes(sps)?, None));
            packed.push((EncPackedHeaderType::Picture, pps_bytes(pps)?, None));
        }
        let (header, header_bits) = slice_header(idr, self.frame_num, self.idr_pic_id)?;
        packed.push((EncPackedHeaderType::Slice, header, Some(header_bits)));
        for (kind, bytes, bits) in packed {
            let bits = bits.unwrap_or(bytes.len() as u32 * 8);
            picture.add_buffer(context.create_buffer(BufferType::EncPackedHeaderParameter(
                EncPackedHeaderParameter::new(kind, bits, true),
            ))?);
            picture.add_buffer(context.create_buffer(BufferType::EncPackedHeaderData(bytes))?);
        }
        picture.add_buffer(context.create_buffer(BufferType::EncSliceParameter(
            EncSliceParameter::H264(slice),
        ))?);

        let picture = picture.begin()?.render()?.end()?;
        // Submitted: the driver has the new rate (if any)
        self.rate_changed = false;
        let picture = picture.sync().map_err(|(e, _)| e)?;

        let mut nals: Vec<Nal> = Vec::new();
        {
            let mapped = MappedCodedBuffer::new(&self.coded)?;
            for segment in mapped.segments() {
                for nal in split_nals(segment.buf) {
                    if is_filler(nal) {
                        if self.filler_dropped == 0 {
                            eprintln!("vaapi: the driver wrote filler data; dropping it");
                        }
                        self.filler_dropped += 1;
                        continue;
                    }
                    nals.push(Nal {
                        data: nal.to_vec(),
                        // One slice per picture: the slice ends it
                        last_in_frame: matches!(nal_type(nal), Some(1) | Some(5)),
                    });
                }
            }
        } // unmaps the coded buffer
        drop(picture);
        self.recon_index = reference_index;

        // An IDR must start with SPS and PPS; if the driver ever stops writing them, add ours
        if idr
            && !nals
                .iter()
                .map(|n| nal_type(&n.data))
                .eq([Some(7), Some(8), Some(5)])
        {
            eprintln!("vaapi: frame {index}: IDR came without SPS/PPS, prepending ours");
            let mut with_headers: Vec<Nal> = self
                .fallback_headers
                .iter()
                .map(|h| Nal {
                    data: h.clone(),
                    last_in_frame: false,
                })
                .collect();
            with_headers.extend(
                nals.into_iter()
                    .filter(|n| !matches!(nal_type(&n.data), Some(7) | Some(8))),
            );
            nals = with_headers;
        }
        Ok(nals)
    }
}

/// Starts a thread that encodes synthetic frames at `config.fps` and calls `publish` with each
/// NAL and the pts of its picture (time since `start`, taken when the frame is
/// produced, so a frame delayed by a stall gets the time it really has).
/// A message on `keyframe_requests` asks for an IDR, rate limited by
/// `config.min_forced_idr_interval`. While `has_receivers` says nobody listens, nothing is
/// produced or encoded; the first frame after that is an IDR (see [`FramePacer`]).
/// Ends within a frame of `stop` saying so.
/// Returns once the encoder is open, or with the error that prevented opening it.
pub fn spawn_test_source(
    config: Config,
    start: Instant,
    keyframe_requests: mpsc::Receiver<IdrReason>,
    has_receivers: impl Fn() -> bool + Send + 'static,
    stop: impl Fn() -> bool + Send + 'static,
    mut publish: impl FnMut(Nal, Duration) + Send + 'static,
) -> Result<thread::JoinHandle<()>, Error> {
    let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<(), String>>(1);
    let handle = thread::Builder::new()
        .name("vaapi-encoder".to_owned())
        .spawn(move || {
            let mut encoder = match Encoder::open(&config) {
                Ok(encoder) => {
                    let _ = ready_tx.send(Ok(()));
                    encoder
                }
                Err(e) => {
                    let _ = ready_tx.send(Err(e.to_string()));
                    return;
                }
            };
            // The loop below paces the frames; the pacer's cap is only a guard against bursts,
            // above fps so a tick on time after a late one is not held back
            let mut pacer = FramePacer::new(
                2 * config.fps,
                KEEPALIVE,
                IdrScheduler::new(config.gop_frames, config.min_forced_idr_interval)
                    .with_first_idr_exempt(),
            );
            let period = Duration::from_secs(1) / config.fps;
            let mut next = Instant::now();
            // For one log line per IDR that serves requests
            let mut requests = IdrRequests::default();
            for index in 0u32.. {
                if stop() {
                    return;
                }
                // Requests from the sessions: subscribing, PLI/FIR, falling behind
                while let Ok(reason) = keyframe_requests.try_recv() {
                    requests.record(reason, Instant::now());
                    pacer.request_keyframe();
                }
                let was_idle = pacer.is_idle();
                pacer.set_receivers(has_receivers());
                if was_idle && !pacer.is_idle() {
                    requests.record(IdrReason::Join, Instant::now());
                }
                if pacer.is_idle() != was_idle {
                    eprintln!(
                        "vaapi: {}",
                        if was_idle {
                            "a receiver joined, resuming with an IDR"
                        } else {
                            "no receivers, encoder idle"
                        }
                    );
                }
                let now = start.elapsed();
                let result = (|| {
                    if !pacer.is_idle() {
                        encoder.upload_synthetic(index)?;
                        pacer.frame_arrived(now);
                    }
                    let Some(frame) = pacer.poll(now) else {
                        return Ok(());
                    };
                    let nals = encoder.encode(index, frame.idr)?;
                    if let Some(cause) = frame.idr_cause
                        && let Some(line) =
                            requests.served(cause, Instant::now(), std::time::SystemTime::now())
                    {
                        eprintln!("vaapi: {line}");
                    }
                    nals.into_iter().for_each(|nal| publish(nal, frame.pts));
                    Ok::<(), Error>(())
                })();
                if let Err(e) = result {
                    eprintln!("vaapi: encoding frame {index} failed: {e}; stopping");
                    return;
                }

                // Fixed rate from the start time; after a stall, resynchronize instead of
                // sending a burst of frames to catch up
                next += period;
                let now = Instant::now();
                if next > now {
                    thread::sleep(next - now);
                } else if now - next > period {
                    next = now;
                }
            }
        })?;

    match ready_rx.recv() {
        Ok(Ok(())) => Ok(handle),
        Ok(Err(e)) => Err(e.into()),
        Err(_) => Err("the encoder thread ended before opening the encoder".into()),
    }
}
