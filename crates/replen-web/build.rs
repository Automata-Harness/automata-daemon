// SPDX-License-Identifier: MIT OR Apache-2.0
//! Stage embedded Web assets, building the checkout bundle when available.

use std::env;
use std::error::Error;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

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
    let source_web = manifest.join("../replen-ui-web");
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
    let source_dir = source_web.join("src");
    if source_dir.is_dir() {
        println!("cargo:rerun-if-changed={}", source_dir.display());
    }
    for path in [
        source_web.join("Cargo.toml"),
        manifest.join("../../scripts/build-web.sh"),
    ] {
        println!("cargo:rerun-if-changed={}", path.display());
    }
    println!("cargo:rerun-if-env-changed=REPLEN_NO_AUTOBUILD");
    let web_assets = checkout_web_assets(&manifest, &out, &source_web)?;
    for asset in STATIC_ASSETS {
        let bytes = if let Some(dir) = web_assets.as_deref() {
            let generated = dir.join(asset);
            if generated.is_file() {
                fs::read(generated)?
            } else {
                let fallback = static_dir.join(asset);
                if fallback.is_file() {
                    fs::read(fallback)?
                } else {
                    fallback_asset(&source_web, asset)?
                }
            }
        } else {
            let built = static_dir.join(asset);
            if built.is_file() {
                fs::read(built)?
            } else {
                fallback_asset(&source_web, asset)?
            }
        };
        fs::write(out.join(asset), bytes)?;
    }
    Ok(())
}

fn autobuild_enabled() -> bool {
    env::var_os("REPLEN_NO_AUTOBUILD").is_none_or(|value| {
        let text = value.to_string_lossy();
        !(text == "1" || text.eq_ignore_ascii_case("true"))
    })
}

fn checkout_web_assets(
    manifest: &Path,
    out: &Path,
    source_web: &Path,
) -> Result<Option<PathBuf>, Box<dyn Error>> {
    if !autobuild_enabled() || !source_web.is_dir() {
        return Ok(None);
    }
    let script = manifest.join("../../scripts/build-web.sh");
    if !script.is_file() {
        return Ok(None);
    }
    let target_root = out
        .ancestors()
        .nth(5)
        .map_or_else(|| out.to_path_buf(), Path::to_path_buf);
    let web_target = target_root.join("web-assets-target");
    let assets = target_root.join("web-assets-out");
    let mut command = Command::new("bash");
    command
        .arg(&script)
        .arg("--out-dir")
        .arg(&assets)
        .arg("--assets-only")
        .current_dir(manifest.join("../.."))
        .env("CARGO_TARGET_DIR", &web_target)
        .env_remove("CARGO_BUILD_TARGET_DIR")
        .env_remove("CARGO_BUILD_BUILD_DIR");
    let result = command.output()?;
    if result.status.success() {
        return Ok(Some(assets));
    }
    let stderr = String::from_utf8_lossy(&result.stderr);
    let detail = stderr.trim();
    if result.status.code() == Some(2) {
        println!(
            "cargo:warning=web bundle auto-build skipped: {}",
            if detail.is_empty() {
                "toolchain unavailable"
            } else {
                detail
            }
        );
        return Ok(None);
    }
    Err(format!("scripts/build-web.sh failed: {detail}").into())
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
