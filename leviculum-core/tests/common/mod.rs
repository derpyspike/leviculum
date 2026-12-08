//! Helpers shared by more than one integration test binary of this crate.
//! A directory with a `mod.rs` and no `main.rs` is not a test target of its
//! own; each binary that wants it says `mod common;`.

pub mod alloc_instrument;
