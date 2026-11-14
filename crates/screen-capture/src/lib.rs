//! Screen capture through the ScreenCast portal and PipeWire, feeding the VA-API encoder.
//!
//! The pure parts always build and are tested by `cargo test`: the portal restore token
//! storage ([`token`]), the cache of imported surfaces per PipeWire buffer ([`surfaces`]) and
//! the shutdown state ([`shutdown`]) and the debug frame dump ([`dump`]). The portal and the
//! PipeWire capture thread are behind the `capture` feature, because they need libpipewire,
//! libva and libclang to build.

pub mod damage;
pub mod dump;
#[cfg(any(test, feature = "diagnostics"))]
pub mod frame_stats;
#[cfg(any(test, feature = "diagnostics"))]
pub mod idle_sweep;
pub mod pattern;
#[cfg(any(test, feature = "diagnostics"))]
pub mod pattern_check;
#[cfg(any(test, feature = "diagnostics"))]
pub mod pts_gaps;
#[cfg(any(test, feature = "diagnostics"))]
pub mod readback_bench;
pub mod shutdown;
pub mod surfaces;
pub mod token;

#[cfg(feature = "capture")]
mod params;
#[cfg(feature = "capture")]
pub mod portal;
#[cfg(feature = "capture")]
pub mod thread;

pub type Error = Box<dyn std::error::Error + Send + Sync>;
