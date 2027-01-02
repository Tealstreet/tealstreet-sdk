//! The shared runtime for server-side algos (chaser, TWAP, exec).
//!
//! Every algo of an account runs on that account's `LocalSet`, so state is
//! `!Send` and per-account work is serial by construction. The server adapts its
//! account handle to [`AccountPort`]; algos see only this crate's surface.

#[cfg(not(target_arch = "wasm32"))]
pub mod cleanup;
#[cfg(feature = "late-decisions")]
pub mod decisions;
pub mod executor;
#[cfg(feature = "host-executor")]
pub mod host_executor;
mod port;
pub mod projection;
mod registry;
mod scope;
mod store;

#[cfg(not(target_arch = "wasm32"))]
pub use port::Sent;
pub use port::{
    AccountPort, Change, CommandFuture, amend_command, base_quantity_units, cancel_command,
};
#[cfg(not(target_arch = "wasm32"))]
pub use port::{AuthorityGuard, CommandAuthority};
pub use registry::{AlgoFactory, Registry};
#[cfg(not(target_arch = "wasm32"))]
pub use safe_cex_engine::price_state::PriceState;
pub use scope::{AlgoCx, Scope};
#[cfg(not(target_arch = "wasm32"))]
pub use store::PriceLink;
#[cfg(feature = "product-semantics")]
pub use store::option_refusal;
pub use store::{AlgoStore, PrivateSocketHealth};
/// The channels a port subscribes algos and completes their commands with.
pub use tokio::sync::{mpsc, oneshot};
