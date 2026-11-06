//! Screen capture through the ScreenCast portal and PipeWire, feeding the VA-API encoder.
//!
//! The pure parts always build and are tested by `cargo test`: the portal restore token
//! storage ([`token`]), the cache of imported surfaces per PipeWire buffer ([`surfaces`]) and
//! the shutdown state ([`shutdown`]). The portal and PipeWire code is behind the `capture`
//! feature, because it needs libpipewire and libclang to build.

pub mod shutdown;
pub mod surfaces;
pub mod token;
