# VCE rate control: what Mesa does with our buffers

Read from Mesa 26.3.1, the version installed (tag `mesa-26.3.1`, commit fec8830), and from
cros-libva at the pinned rev 59384456. Paths are relative to Mesa's `src/gallium/`. Mesa does
not implement the rate control algorithm for the VCE: it fills a command for the firmware, which
is closed. Anything about what the firmware does is marked **hypothesis**.

The data that started this (2026-12-15, `probe-rate-steps.sh`, VBR, two runs):
(a) with a peak of 2000k or less the stream stayed at 3.0-3.7 Mbit/s, QP ~41, max 42 (our
ceiling); (b) at 4000k, in the last 11 s, 5.0-6.3 Mbit/s at QP 36.2, 37% over the 4M peak, while
the 5 s steps at 4000k earlier gave 3.3-4.5M at QP 39-42; the VBV check said "lowest level 0
kbit".

## 1. From our buffers to the firmware

**Mode.** `frontends/va/config.c` (`vlVaCreateConfig`, ~line 742) maps `VA_RC_CBR` to
`PIPE_H2645_ENC_RATE_CONTROL_METHOD_CONSTANT` (3) and `VA_RC_VBR` to `..._VARIABLE` (4)
(`include/pipe/p_video_state.h:205`). `drivers/radeonsi/mm/radeon_vce.c`
(`get_rate_control_param`, line 45) copies that number straight into the firmware's
`rc_method`, with no translation (the VCN encoders have one; the VCE does not). **Hypothesis:**
the pipe enum was written to match the VCE firmware's numbering, so 3 is its CBR and 4 its
(peak-constrained) VBR.

**RateControl buffer** (`frontends/va/picture_h264_enc.c`,
`vlVaHandleVAEncMiscParameterTypeRateControlH264`, line 361):
- CBR: `target_bitrate = bits_per_second`. VBR: `target_bitrate = bits_per_second x
  (target_percentage / 100.0)`. In both, `peak_bitrate = bits_per_second`.
- `vbv_buffer_size` is reset on every RateControl buffer: one second of the target in CBR, and
  in VBR also one second of the target, or `min(2.75 x target, 2 Mbit)` if the target is under
  2 Mbit/s.
- `min_qp` and `max_qp` are copied every time (more in section 2).
- `fill_data_enable = !disable_bit_stuffing`; frame skipping is forced off.
- `window_size` and `initial_qp` are never read.

**HRD buffer** (`vlVaHandleVAEncMiscParameterTypeHRDH264`, line 910): `vbv_buffer_size =
buffer_size`, and `vbv_buf_lv = initial_buffer_fullness x 64 / buffer_size`, the initial level
in 64ths. We send `initial_buffer_fullness = buffer_size` (`rate.rs`, `RcParams`), so the level
is 64: a full buffer. Because the RateControl buffer resets the size, HRD has to come after it,
which our encoder does (`MiscSet::kinds`).

**Defaults** before any buffer (`frontends/va/context.c`, ~line 336): VBV 20 Mbit, level 64,
filler on, `enforce_hrd = 1`, `max_qp = 51`, 30/1 fps. `enforce_hrd` stays 1: no VA buffer
changes it.

**What reaches the firmware** (`radeon_vce.c`, `rate_control`, line 515): method, target, peak,
frame rate, `gop_size` (section 3), the fixed QPs, VBV size and level, `max_au_size`,
`qp_initial_mode`, `target_bits_picture = target / fps`, `peak_bits_picture` (integer and
fraction), min/max QP, skip, filler, `enforce_hrd`, `rc_reinit_disable`, and on firmware 50+ two
LCVBR flags. `qp_initial_mode`, `rc_reinit_disable` and the LCVBR flags are never assigned: they
are 0, since the encoder is allocated with `CALLOC_STRUCT` (line 1045).

**When it reaches the firmware.** Mesa builds that block on every frame, but only sends it from
`rvce_begin_frame` (line 754):
- when the session is created (the first frame);
- when `need_rate_control` (line 761) is true: the method, `quant_i/p/b_frames`, the target or
  the frame rate differ from the previous frame's. Then it sends `session`, `task_info` with
  operation 2, and the whole `config` (line 660: rate control, config extension, motion
  estimation, RDO, picture control).

Min/max QP, the peak, the VBV size and level are not in that comparison: on their own they never
reach the firmware.

### What a rate step does (our SetRate)

`Encoder::set_rate_control` marks the rate changed; the next P-frame carries RateControl then
HRD (`MiscSet::RateAndHrd`). The target changes, so Mesa sends a new config: the new target and
peak, our VBV (0.5 s of the new peak) at level 64 (full), and `rc_reinit_disable = 0`. Our IDRs
send RateControl, HRD and FrameRate again, but with the same target, so nothing new reaches the
firmware (the `rate::reaches_firmware` function holds that rule, with tests).

Does a step zero or keep the VBV state? Mesa keeps no VBV state; the firmware does.
**Hypothesis:** with `rc_reinit_disable = 0` the firmware reinitialises its rate control on that
config and starts the buffer at `vbv_buf_lv`, which we always send as full. So each step would
start from a full buffer and forget the deficit built up before it (at 2000k the encoder ran
far over its target at QP 42).

## 2. Changing min_qp/max_qp while encoding

- **libva / cros-libva:** yes. `EncMiscParameterRateControl::new` (cros-libva
  `lib/src/buffer/enc_misc.rs:114`) takes `min_qp` and `max_qp`, and a RateControl buffer can go
  with any frame.
- **Mesa frontend:** copies both on every RateControl buffer (`picture_h264_enc.c:399-400`).
  `app_requested_qp_range` is set too, but the VCE never reads it.
- **radeonsi VCE:** `get_rate_control_param` (`radeon_vce.c:56-57`) copies them into the command
  on every frame (`max_qp` 0 becomes 51). They only reach the firmware inside `rate_control()`,
  that is, at session creation or when `need_rate_control` is true.

So a new max_qp is applied when it comes together with a new target, which every rate step
brings. A max_qp change alone, at the same rate, stays in Mesa until the next target change.
(Changing the rate by 1 bit/s would force it through: **hypothesis**, not tried.)

Does the firmware respect them? At session creation, yes: in (a) the QP never went past 42, our
`MAX_QP`. Whether a max_qp sent mid-stream in a new config is respected has not been measured.
The probe now prints, for each step, the QP range sent and whether Mesa handed it to the
firmware, and the QP of each second, so a future per-step max_qp can be checked against them.

## 3. Mesa's "rate control GOP"

`vlVaHandleVAEncSequenceParameterBufferTypeH264` (`picture_h264_enc.c:289`) turns our
`intra_idr_period` into `gop_size = intra_idr_period x gop_coeff`. `gop_coeff` is the even
number at or above `ceil(1024 / period)`, capped at 16 (`VL_VA_ENC_GOP_COEFF`, `va_private.h:61`).
That gives 960 pictures for the probe's 60-frame GOP and 1200 for the streamer's 120. Every
picture increments `gop_cnt` (`vlVaHandleVAEncPictureParameterBufferTypeH264`, lines 50-53 and
157-160), and only the wrap resets it, never an IDR. With each picture the firmware gets
`i_remain` (16 at the GOP's start, minus one after each IDR) and `p_remain`, and the rate control
config carries `gop_size`. `rate::mesa_rc_gop_frames` computes the length, with tests.

**Hypothesis:** the firmware spreads its bit budget over this 960-picture "GOP" and starts over
at its boundary. In the probe the counting starts at the warm-up encode, half a second before
the viewer's IDR. At 30 fps the boundary comes ~32 s after that IDR, about 35 s into the run:
inside the last 4000k step of the short sequence, which starts at 33 s.

## 4. Where (b) may come from

Facts first. Over 11 s, a buffer of 2 Mbit filled at 4 Mbit/s lets out at most 46 Mbit. The
stream sent ~55-69 Mbit, and our VBV check hit 0. So in VBR the firmware did not hold the peak
as the VBV we sent describes it, whatever `enforce_hrd` means to it. In the same 11 s it chose
QP ~36 where the 5 s steps at the same rate stayed at 39-42: something in its state was
different in that stretch.

Hypotheses that fit, and what the new probe output tells apart:

1. **Time spent at the rate:** every step reinitialises the firmware's rate control from a full
   buffer (section 1), and its VBR then lowers the QP slowly. 5 s was not enough to get there,
   11 s was. *Check:* the QP of each second within the 12 s steps of `--sequence long`. A QP
   that keeps falling through the step, in both 4000k steps, points here.
2. **History:** the firmware keeps something across steps (the opposite of 1). *Check:* in
   `--sequence long` the two 4000k steps come after different rates (2000k, then 1000k). If they
   behave differently from the same point in the step, the history counts.
3. **Mesa's rate control GOP boundary** (section 3), which fell inside the stretch in both runs.
   *Check:* in `--sequence long` the boundary falls inside the 1000k step (27-39 s). A jump in
   rate or QP at the reported restart, in the middle of a step, points here.
4. **More frames than declared:** the firmware budgets per frame at 30 fps
   (`target_bits_picture`, `peak_bits_picture`), so 41 fps would give exactly +37%. *Check:* the
   frames of each second, now printed. Around 30 rules it out.
5. **VBR is not peak-limited in this firmware** (or reads the VBV differently). *Check:* the same
   sequences in `--rate-mode cbr`, where target = peak. If CBR stays within its rate where VBR
   does not, the VBR itself is the cause.

These are not exclusive. None changes what we send until the measurements are in.

## 5. Why the probe has an IDR every 2 s

`capture-probe` has its own `GOP_FRAMES = 2 x MAX_FPS` = 60 frames, 2 s at 30 fps. The 4 s GOP
is the streamer's (`SCREEN_GOP_SECONDS = 4`, `crates/streamer-client/src/screen.rs`), and the
two have differed since both were written on 2026-11-06 (cc689cb, b2553a8). 21 IDRs in 42 s
without requests is that GOP. The IDR scheduler counts encoded frames, not seconds
(`schedule.rs`, `IdrScheduler`), so 2 s holds while the cap gives 30 fps. The GOP also sets the
probe's rate control GOP at 960 pictures (the streamer's is 1200), so changing it would move the
boundary in section 3.
