//! build.rs — emit an rpath for `libphp.so` so test binaries and dependents
//! find it at runtime (same contract as rphp-php/build.rs).

use std::env;
use std::path::PathBuf;
use std::process::exit;

fn fail(msg: &str) -> ! {
    eprintln!("rphp-core build error: {msg}");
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
            let p = String::from_utf8_lossy(&o.stdout);
            let p = p.trim();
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
    let prefix = php_prefix();
    let lib_dir = prefix.join("lib");
    if !lib_dir.join("libphp.so").is_file() {
        fail(&format!("libphp.so not found under {}", lib_dir.display()));
    }
    println!("cargo:rustc-link-arg=-Wl,-rpath,{}", lib_dir.display());
}
