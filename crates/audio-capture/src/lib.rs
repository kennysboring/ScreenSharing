//! The sound of the programs on this PC, for the stream: a copy of what each allowed program
//! plays, mixed by PipeWire. What the person streaming hears does not change: no program is
//! moved, and neither the default output nor any volume is touched.
//!
//! - [`rules`]: which programs may be captured;
//! - [`graph`]: what PipeWire says there is, and the links to make from it;
//! - [`hold`]: the delay that keeps out the sound of a program found out late;
//! - `capture` (feature `capture`): the PipeWire client that makes them.

#[cfg(feature = "capture")]
pub mod capture;
pub mod graph;
pub mod hold;
pub mod rules;
