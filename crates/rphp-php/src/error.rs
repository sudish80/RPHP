//! Error and output types exposed by the rphp-php crate.

use thiserror::Error;

/// Classification of a PHP diagnostic captured from the engine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MessageKind {
    /// A fatal error (E_ERROR, E_CORE_ERROR, E_COMPILE_ERROR, E_PARSE,
    /// E_USER_ERROR, E_RECOVERABLE_ERROR).
    Fatal,
    /// A warning (E_WARNING, E_CORE_WARNING, E_COMPILE_WARNING,
    /// E_USER_WARNING).
    Warning,
    /// A notice (E_NOTICE, E_USER_NOTICE).
    Notice,
    /// A deprecation (E_DEPRECATED, E_USER_DEPRECATED).
    Deprecated,
    /// E_STRICT.
    Strict,
    /// Any other classification.
    Other,
}

/// A single diagnostic emitted by the PHP engine during a request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PhpMessage {
    pub kind: MessageKind,
    pub message: String,
}

/// The result of executing one PHP file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PhpOutput {
    /// Everything the script printed (`echo`, `print`, ...) in order.
    pub stdout: String,
    /// Non-fatal diagnostics captured while the script was running.
    pub messages: Vec<PhpMessage>,
}

/// Errors from the embedded PHP layer.
#[derive(Debug, Error)]
pub enum PhpError {
    /// `PhpRuntime::new()` was called more than once in this process.
    #[error("PHP runtime is already initialized in this process")]
    AlreadyInitialized,

    /// The embed SAPI failed to boot (`sapi_startup` / `php_module_startup`).
    #[error("failed to bootstrap embedded PHP: {0}")]
    Bootstrap(String),

    /// `php_request_startup()` failed.
    #[error("failed to start a PHP request: {0}")]
    Request(String),

    /// The script failed with a PHP fatal error (details from the engine).
    #[error("PHP fatal error: {0}")]
    Fatal(String),

    /// The requested file does not exist or is not a regular file.
    #[error("PHP file not found: {0}")]
    NotFound(String),

    /// The path cannot be passed to PHP (not valid UTF-8 or contains NUL).
    #[error("path is not usable by PHP: {0}")]
    InvalidPath(String),

    /// The interpreter lock was poisoned by a panic.
    #[error("PHP interpreter lock poisoned")]
    Poisoned,
}
