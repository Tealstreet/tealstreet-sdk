//! Spike triggers (TEAL-750, `docs/plans/SPIKE_TRIGGERS_v1.md` in the monorepo): rules that act when
//! a symbol's last traded price moves more than a threshold within a window. One engine for every
//! host: the page and the CLI drive it through the wasm, the DELEGATED resident natively. Pure, like
//! the rest of the crate: no clock, threads or I/O.

pub mod engine;
pub mod messages;
pub mod plan;
pub mod rules;
pub mod window;

#[cfg(test)]
mod engine_tests;
