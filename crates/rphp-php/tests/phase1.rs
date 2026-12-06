//! Phase 1 acceptance tests: embed PHP, execute files, capture output, and
//! surface fatal errors as Rust errors instead of crashes.

use rphp_php::{MessageKind, PhpError, PhpRuntime};
use std::path::PathBuf;
use std::sync::OnceLock;

fn fixtures(name: &str) -> PathBuf {
    PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/../../php/fixtures")).join(name)
}

/// One runtime per test process: PHP module startup is process-global.
fn runtime() -> &'static PhpRuntime {
    static RT: OnceLock<PhpRuntime> = OnceLock::new();
    RT.get_or_init(|| PhpRuntime::new().expect("PHP runtime must bootstrap"))
}

#[test]
fn executes_hello_and_captures_stdout() {
    let out = runtime()
        .execute_file(fixtures("hello.php"))
        .expect("hello.php should execute cleanly");

    assert_eq!(
        out.stdout, "Hello, World!\n",
        "stdout should be captured verbatim"
    );
    assert!(
        out.messages.is_empty(),
        "no diagnostics expected: {:?}",
        out.messages
    );
}

#[test]
fn captures_warnings_out_of_band() {
    let out = runtime()
        .execute_file(fixtures("warn.php"))
        .expect("warn.php should execute (warning is non-fatal)");

    assert_eq!(
        out.stdout, "after warning\n",
        "script continues past a warning"
    );

    let warn = out
        .messages
        .iter()
        .find(|m| m.kind == MessageKind::Warning)
        .expect("the undefined-variable warning must be captured");
    assert!(
        warn.message.contains("Undefined variable"),
        "warning text should mention the variable: {}",
        warn.message
    );
}

#[test]
fn fatal_error_is_a_rust_error_not_a_crash() {
    let result = runtime().execute_file(fixtures("fatal.php"));

    match result {
        Err(PhpError::Fatal(msg)) => {
            assert!(
                msg.contains("undefined_function_xyz"),
                "fatal message should name the undefined function: {msg}"
            );
        }
        other => panic!("expected PhpError::Fatal, got {other:?}"),
    }
}

#[test]
fn parse_error_is_a_rust_error() {
    let result = runtime().execute_file(fixtures("syntax.php"));

    match result {
        Err(PhpError::Fatal(msg)) => {
            assert!(
                msg.contains("syntax error"),
                "parse errors are fatal: {msg}"
            );
        }
        other => panic!("expected PhpError::Fatal, got {other:?}"),
    }
}

#[test]
fn runtime_recovers_after_a_fatal_error() {
    assert!(runtime().execute_file(fixtures("fatal.php")).is_err());

    let out = runtime()
        .execute_file(fixtures("hello.php"))
        .expect("the interpreter must be reusable after a fatal error");
    assert_eq!(out.stdout, "Hello, World!\n");
}

#[test]
fn runtime_is_reusable_across_requests() {
    for i in 0..10 {
        let out = runtime()
            .execute_file(fixtures("hello.php"))
            .unwrap_or_else(|e| panic!("request {i} failed: {e}"));
        assert_eq!(out.stdout, "Hello, World!\n");
    }
}

#[test]
fn missing_file_is_a_clean_error() {
    match runtime().execute_file(fixtures("does-not-exist.php")) {
        Err(PhpError::NotFound(_)) => {}
        other => panic!("expected PhpError::NotFound, got {other:?}"),
    }
}

#[test]
fn double_runtime_is_rejected() {
    assert!(
        matches!(PhpRuntime::new(), Err(PhpError::AlreadyInitialized)),
        "a second PhpRuntime must be rejected"
    );
}
