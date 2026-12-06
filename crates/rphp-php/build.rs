//! build.rs — locates the PHP embed SAPI (`libphp.so` + headers), generates
//! raw FFI bindings with bindgen, and compiles the tiny C bailout shim.

use std::env;
use std::path::PathBuf;
use std::process::exit;

const PHP_SUBDIRS: [&str; 5] = ["main", "Zend", "TSRM", "ext", "sapi/embed"];

fn fail(msg: &str) -> ! {
    eprintln!("rphp-php build error: {msg}");
    eprintln!("hint: set RPHP_PHP_PREFIX (or have php-config on PATH); see docs/SETUP.md");
    exit(1);
}

fn php_prefix() -> PathBuf {
    if let Ok(p) = env::var("RPHP_PHP_PREFIX") {
        if !p.is_empty() {
            return PathBuf::from(p);
        }
    }
    match std::process::Command::new("php-config")
        .arg("--prefix")
        .output()
    {
        Ok(o) if o.status.success() => {
            let s = String::from_utf8_lossy(&o.stdout);
            let p = s.trim();
            if !p.is_empty() {
                return PathBuf::from(p);
            }
            fail("php-config returned an empty prefix");
        }
        _ => fail("neither RPHP_PHP_PREFIX nor php-config found"),
    }
}

fn main() {
    println!("cargo:rerun-if-env-changed=RPHP_PHP_PREFIX");
    println!("cargo:rerun-if-changed=cshim/rphp_shim.c");

    let prefix = php_prefix();
    let inc_root = prefix.join("include/php");
    let lib_dir = prefix.join("lib");

    if !inc_root.join("main/php.h").is_file() {
        fail(&format!(
            "PHP headers not found under {}",
            inc_root.display()
        ));
    }
    if !lib_dir.join("libphp.so").is_file() {
        fail(&format!("libphp.so not found under {}", lib_dir.display()));
    }

    println!("cargo:rustc-link-search=native={}", lib_dir.display());
    println!("cargo:rustc-link-lib=dylib=php");
    // Keep the shared library findable at runtime for tests and binaries
    // linked against this crate (Linux only; equivalent to exporting
    // LD_LIBRARY_PATH=<prefix>/lib).
    println!("cargo:rustc-link-arg=-Wl,-rpath,{}", lib_dir.display());

    let mut b = bindgen::Builder::default()
        .header(inc_root.join("sapi/embed/php_embed.h").to_string_lossy())
        .allowlist_type("zend_string")
        .layout_tests(false)
        .clang_arg("-DZTS")
        .clang_arg(format!("-I{}", inc_root.display()));
    const ALLOWED_VARS: [&str; 17] = [
        "E_ERROR",
        "E_WARNING",
        "E_PARSE",
        "E_NOTICE",
        "E_CORE_ERROR",
        "E_CORE_WARNING",
        "E_COMPILE_ERROR",
        "E_COMPILE_WARNING",
        "E_USER_ERROR",
        "E_USER_WARNING",
        "E_USER_NOTICE",
        "E_STRICT",
        "E_RECOVERABLE_ERROR",
        "E_DEPRECATED",
        "E_USER_DEPRECATED",
        "E_DONT_BAIL",
        "E_ALL",
    ];
    for v in ALLOWED_VARS {
        b = b.allowlist_var(v);
    }
    for d in &PHP_SUBDIRS {
        b = b.clang_arg(format!("-I{}", inc_root.join(d).display()));
    }

    let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap_or_else(|_| fail("OUT_DIR unset")));
    let bindings = b
        .generate()
        .unwrap_or_else(|e| fail(&format!("bindgen: {e}")));
    bindings
        .write_to_file(out_dir.join("bindings.rs"))
        .unwrap_or_else(|e| fail(&format!("write bindings: {e}")));

    let mut cc = cc::Build::new();
    cc.file("cshim/rphp_shim.c")
        .define("ZTS", None)
        .define("ZEND_SIGNALS", None)
        .define("ZEND_MAX_EXECUTION_TIMERS", None)
        .define("_REENTRANT", None)
        .flag_if_supported("-pthread")
        .warnings(false)
        .include(&inc_root);
    for d in &PHP_SUBDIRS {
        cc.include(inc_root.join(d));
    }
    cc.compile("rphp_shim");
}
