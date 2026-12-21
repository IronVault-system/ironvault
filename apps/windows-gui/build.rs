use std::path::PathBuf;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=ironvault.manifest");
    println!("cargo:rerun-if-changed=ironvault.rc");

    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    let out_dir = PathBuf::from(std::env::var("OUT_DIR").expect("OUT_DIR"));
    let obj = out_dir.join("ironvault.resource.o");
    let windres = std::env::var("WINDRES").unwrap_or_else(|_| "x86_64-w64-mingw32-windres".into());
    let status = Command::new(&windres)
        .arg("-i")
        .arg("ironvault.rc")
        .arg("-o")
        .arg(&obj)
        .status();
    match status {
        Ok(s) if s.success() => {
            println!("cargo:rustc-link-arg={}", obj.display());
        }
        Ok(s) => {
            println!(
                "cargo:warning=windres failed with status {s}; building GUI without visual styles manifest"
            );
        }
        Err(e) => {
            println!(
                "cargo:warning=windres not available ({e}); building GUI without visual styles manifest"
            );
        }
    }
}
