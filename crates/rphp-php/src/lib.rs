//! rphp-php — the PHP embedding layer for rphp.
//!
//! This crate contains **all** of the unsafe code in the rphp workspace. It
//! links the PHP embed SAPI (`libphp.so`, built with `--enable-embed
//! --enable-zts`), boots the runtime once, executes PHP scripts and full HTTP
//! requests, and captures output plus every diagnostic (warnings, notices,
//! fatals) into Rust-owned buffers. Every `unsafe` block carries a
//! `// SAFETY:` comment.

mod capture;
mod error;
mod request;
mod runtime;
pub mod sys;

pub use error::{MessageKind, PhpError, PhpMessage, PhpOutput};
pub use request::{PhpRequest, PhpResponse};
pub use runtime::PhpRuntime;
