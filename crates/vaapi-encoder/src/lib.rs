//! H.264 Constrained Baseline encoding through VA-API, as validated in `spikes/encoder` on an
//! RX 580 (Mesa radeonsi, VCE).
//!
//! The GPU-free parts (bitstream headers, IDR scheduling, frame pacing, the size to send,
//! synthetic frames, which card encodes, the kernel lock) always build and are tested by `cargo test`. The encoder
//! ([`vaapi`]) and the RGB to NV12 conversion of capture buffers ([`vpp`]) are behind the `vaapi`
//! feature, because they need libva and libclang to build.

pub mod bitstream;
pub mod gpu;
pub mod kernel;
pub mod pacer;
pub mod rate;
pub mod scale;
pub mod schedule;
pub mod synthetic;

#[cfg(feature = "vaapi")]
pub mod vaapi;
#[cfg(feature = "vaapi")]
pub mod vpp;

/// The VA-API bindings the encoder and the VPP use, for callers that hand them surfaces.
#[cfg(feature = "vaapi")]
pub use libva;

pub type Error = Box<dyn std::error::Error + Send + Sync>;

/// One NAL unit without its start code. `last_in_frame` marks the NAL that completes a picture
/// (the slice; SPS and PPS come before it), where the RTP marker goes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Nal {
    pub data: Vec<u8>,
    pub last_in_frame: bool,
}
