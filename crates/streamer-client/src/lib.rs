//! The streamer's parts that are pure logic, shared by the binary (`main.rs`) and the rate
//! simulator (`rate_sim`, `examples/rate-sim.rs`): no clock, no I/O.

pub mod proactive_idr;
pub mod rate_adapt;
pub mod rate_sim;
pub mod resend_rules;
pub mod send_pacer;
mod wifi_session;
