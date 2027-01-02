// SPDX-License-Identifier: MIT OR Apache-2.0
//! Stage embedded Web assets, building the sibling Web bundle when available.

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
    let source_web = locate_source_web(&manifest);
    let explicit = env::var_os("REPLEN_WEB_STATIC").map(PathBuf::from);
    println!("cargo:rerun-if-env-changed=REPLEN_WEB_STATIC");
    println!("cargo:rerun-if-env-changed=REPLEN_NO_AUTOBUILD");
    if let Some(dir) = source_web.as_deref() {
        println!("cargo:rerun-if-changed={}", dir.display());
        for name in [
            "index.html",
            "styles.css",
            "boot.js",
            "scripts/build-web.sh",
        ] {
            let path = dir.join(name);
            if path.exists() {
                println!("cargo:rerun-if-changed={}", path.display());
            }
        }
    }
    let built = if explicit.as_ref().is_some_and(|dir| dir.is_dir()) {
        explicit
    } else {
        source_web
            .as_deref()
            .and_then(|dir| checkout_web_assets(&manifest, &out, dir).ok().flatten())
    };
    for asset in STATIC_ASSETS {
        let bytes = if let Some(dir) = built.as_deref() {
            let path = dir.join(asset);
            if path.is_file() {
                fs::read(path)?
            } else {
                fallback_asset(&manifest, source_web.as_deref(), asset)?
            }
        } else {
            fallback_asset(&manifest, source_web.as_deref(), asset)?
        };
        fs::write(out.join(asset), bytes)?;
    }
    Ok(())
}

fn locate_source_web(manifest: &Path) -> Option<PathBuf> {
    let mut candidates = Vec::new();
    if let Some(parent) = manifest.parent() {
        candidates.push(parent.join("replen-ui-web"));
    }
    candidates.push(manifest.join("components/replen-ui-web"));
    if let Some(parent) = manifest.parent().and_then(Path::parent) {
        candidates.push(parent.join("replen-ui-web"));
    }
    candidates.into_iter().find(|path| path.is_dir())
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
    if !autobuild_enabled() {
        return Ok(existing_assets(source_web));
    }
    let script = source_web.join("scripts/build-web.sh");
    if !script.is_file() {
        return Ok(existing_assets(source_web));
    }
    let target_root = out
        .ancestors()
        .find(|path| path.file_name().is_some_and(|name| name == "target"))
        .or_else(|| out.ancestors().nth(5))
        .map_or_else(|| out.to_path_buf(), Path::to_path_buf);
    let web_target = target_root.join("web-assets-target");
    let assets = target_root.join("web-assets-out");
    let mut command = Command::new("bash");
    command
        .arg(&script)
        .arg("--out-dir")
        .arg(&assets)
        .arg("--assets-only")
        .current_dir(source_web)
        .env("CARGO_TARGET_DIR", &web_target)
        .env_remove("CARGO_BUILD_TARGET_DIR")
        .env_remove("CARGO_BUILD_BUILD_DIR");
    let result = command.output()?;
    if result.status.success() {
        return Ok(Some(assets));
    }
    let stderr = String::from_utf8_lossy(&result.stderr);
    let detail = stderr.trim();
    println!(
        "cargo:warning=web bundle auto-build skipped: {}",
        if detail.is_empty() {
            "toolchain unavailable"
        } else {
            detail
        }
    );
    let _ = manifest;
    Ok(existing_assets(source_web))
}

fn existing_assets(source_web: &Path) -> Option<PathBuf> {
    for name in ["dist", "static"] {
        let path = source_web.join(name);
        if path.join("app.js").is_file() && path.join("app_bg.wasm").is_file() {
            return Some(path);
        }
    }
    None
}

fn fallback_asset(
    manifest: &Path,
    source_web: Option<&Path>,
    asset: &str,
) -> Result<Vec<u8>, Box<dyn Error>> {
    if let Some(source) = source_web {
        let root_file = source.join(asset);
        if root_file.is_file() {
            return Ok(fs::read(root_file)?);
        }
    }
    let local = manifest.join("web-placeholder").join(asset);
    if local.is_file() {
        return Ok(fs::read(local)?);
    }
    match asset {
        "index.html" => Ok(
            b"<!doctype html><meta charset=\"utf-8\"><title>Replen</title><p>Replen web UI assets were not built. Run scripts/build-web.sh in replen-ui-web or set REPLEN_WEB_STATIC.</p>\n".to_vec(),
        ),
        "styles.css" => Ok(b"/* placeholder stylesheet */\n".to_vec()),
        "boot.js" => Ok(b"// placeholder boot script\n".to_vec()),
        "app.js" => Ok(
            b"// Generated placeholder: run scripts/build-web.sh for the full Web bundle.\n".to_vec(),
        ),
        "app_bg.wasm" => Ok(Vec::new()),
        _ => Ok(format!("<!-- placeholder asset: {asset} -->\n").into_bytes()),
    }
}
