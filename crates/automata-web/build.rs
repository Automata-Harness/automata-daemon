// SPDX-License-Identifier: MIT OR Apache-2.0
//! Stage embedded Web assets without requiring a pre-generated static bundle.

use std::env;
use std::error::Error;
use std::fs;
use std::path::{Path, PathBuf};

const STATIC_ASSETS: [&str; 5] = [
    "index.html",
    "styles.css",
    "app.js",
    "boot.js",
    "app_bg.wasm",
];

fn main() -> Result<(), Box<dyn Error>> {
    let manifest = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").ok_or("missing manifest dir")?);
    let out = PathBuf::from(env::var_os("OUT_DIR").ok_or("missing out dir")?);
    let static_dir = manifest.join("static");
    let source_web = manifest.join("../automata-ui-web");
    println!("cargo:rerun-if-changed={}", static_dir.display());
    for asset in STATIC_ASSETS {
        println!(
            "cargo:rerun-if-changed={}",
            static_dir.join(asset).display()
        );
    }
    for source in ["index.html", "styles.css", "boot.js"] {
        println!(
            "cargo:rerun-if-changed={}",
            source_web.join(source).display()
        );
    }
    for asset in STATIC_ASSETS {
        let built = static_dir.join(asset);
        let bytes = if built.is_file() {
            fs::read(&built)?
        } else {
            fallback_asset(&source_web, asset)?
        };
        fs::write(out.join(asset), bytes)?;
    }
    Ok(())
}

fn fallback_asset(source_web: &Path, asset: &str) -> Result<Vec<u8>, Box<dyn Error>> {
    match asset {
        "index.html" | "styles.css" | "boot.js" => {
            let path = source_web.join(asset);
            if path.is_file() {
                return Ok(fs::read(path)?);
            }
        }
        "app.js" => {
            return Ok(
                b"// Generated placeholder: run scripts/build-web.sh for the full Web bundle.\n"
                    .to_vec(),
            );
        }
        "app_bg.wasm" => return Ok(Vec::new()),
        _ => {}
    }
    Ok(format!("<!-- placeholder asset: {asset} -->\n").into_bytes())
}
