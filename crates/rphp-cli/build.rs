use std::env;
use std::path::PathBuf;
use std::process::exit;

fn fail(msg: &str) -> ! {
    eprintln!("rphp-cli build error: {msg}");
    eprintln!("hint: set RPHP_PHP_PREFIX (or have php-config on PATH); see docs/SETUP.md");
    exit(1);
}

fn main() {
    println!("cargo:rerun-if-env-changed=RPHP_PHP_PREFIX");
    let prefix = if let Ok(p) = env::var("RPHP_PHP_PREFIX") {
        if p.is_empty() {
            fail("RPHP_PHP_PREFIX is empty");
        }
        PathBuf::from(p)
    } else {
        match std::process::Command::new("php-config")
            .arg("--prefix")
            .output()
        {
            Ok(o) if o.status.success() => {
                let p = String::from_utf8_lossy(&o.stdout);
                PathBuf::from(p.trim())
            }
            _ => fail("neither RPHP_PHP_PREFIX nor php-config found"),
        }
    };
    let lib_dir = prefix.join("lib");
    if !lib_dir.join("libphp.so").is_file() {
        fail(&format!("libphp.so not found under {}", lib_dir.display()));
    }
    println!("cargo:rustc-link-arg=-Wl,-rpath,{}", lib_dir.display());
}
