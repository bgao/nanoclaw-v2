//! JavaScript behavior for code ported from TypeScript or JavaScript.
//!
//! Strings here are ordinary UTF-8. JavaScript can cut a string between two surrogates and Rust
//! cannot, so where that happens the broken half becomes U+FFFD, as `toWellFormed()` does.

pub mod date;
mod date_parse;
pub mod json;
pub mod number;
pub mod probe;
pub mod regex;
pub mod string;

pub use serde_json::{Map, Value, json};
