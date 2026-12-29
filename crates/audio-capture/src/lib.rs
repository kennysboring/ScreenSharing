//! The sound of the programs on this PC, for the stream: a copy of what each allowed program
//! plays, mixed by PipeWire. What the person streaming hears does not change: no program is
//! moved, and neither the default output nor any volume is touched.
//!
//! - [`rules`]: which programs may be captured;
//! - [`choices`]: what the person streaming chose, which the rules ask;
//! - [`graph`]: what PipeWire says there is, and the links to make from it;
//! - [`hold`]: the delay that keeps out the sound of a program found out late;
//! - `capture` (feature `capture`): the PipeWire client that makes them;
//! - [`frames`]: the sound cut into frames of 20 ms, with silence where there is none;
//! - [`limiter`]: the volume turned down where several programs add up to too much;
//! - `encoder` (feature `opus`): the two above, then Opus.

#[cfg(feature = "capture")]
pub mod capture;
pub mod choices;
#[cfg(feature = "opus")]
pub mod encoder;
pub mod frames;
pub mod graph;
pub mod hold;
pub mod limiter;
pub mod rules;
