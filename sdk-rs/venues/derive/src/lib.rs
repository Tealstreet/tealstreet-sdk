//! Derive (formerly Lyra) v3 perpetuals: public data, the private account and action signing.
mod account;
mod auth;
pub mod public_data;
mod venue;
pub use venue::{Derive, Options, Pending};
pub mod sign;

pub const REFERRAL_CODE: &str = "0x79a52a6658c23cF7e7Fe4fE43Ff91c5195Eb86Ca";
