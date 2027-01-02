// SPDX-License-Identifier: MIT OR Apache-2.0
//! replen support: write a redacted diagnostics bundle.
//!
//! A bundle is a new directory with version, environment summary (names and
//! presence only, never values), the doctor report as JSON lines, and the paths
//! of session log artifacts. Credential values and secret-shaped tokens are
//! never copied; all text passes through `redact_secrets` before writing.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{SystemTime, UNIX_EPOCH};

use replen_base::replen_config::Layers;

use crate::cli::doctor;
use crate::cli::output;

pub const USAGE: &str = "\
usage: replen support [options]

Write a redacted support bundle directory with version, environment variable
names/presence, doctor JSON findings and session log paths. Credential values
are never included.

options:
  --root <dir>  the workspace root (default: the current directory)
  --out <dir>   write the bundle at this new directory (default: under state dir)
  --json        print one JSON object describing the written bundle
  -h, --help    this text

exit codes:
  0  the bundle was written
  2  usage error or the bundle directory could not be written
";

#[derive(Debug, PartialEq, Eq)]
struct Args {
    root: PathBuf,
    out: Option<PathBuf>,
    json: bool,
    help: bool,
}

fn parse<I, S>(args: I) -> Result<Args, String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut args = args.into_iter();
    let mut parsed = Args {
        root: std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
        out: None,
        json: false,
        help: false,
    };
    while let Some(arg) = args.next() {
        match arg.as_ref() {
            "-h" | "--help" => parsed.help = true,
            "--json" => parsed.json = true,
            "--root" => {
                let value = args
                    .next()
                    .ok_or_else(|| String::from("--root needs a directory"))?;
                parsed.root = PathBuf::from(value.as_ref());
            }
            "--out" => {
                let value = args
                    .next()
                    .ok_or_else(|| String::from("--out needs a directory"))?;
                parsed.out = Some(PathBuf::from(value.as_ref()));
            }
            other => return Err(format!("unknown option '{other}'")),
        }
    }
    Ok(parsed)
}

pub fn main<I, S>(args: I) -> ExitCode
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let parsed = match parse(args) {
        Ok(parsed) => parsed,
        Err(error) => {
            output::err(&format!("replen support: {error}\n\n{USAGE}"));
            return ExitCode::from(2);
        }
    };
    if parsed.help {
        output::out(USAGE);
        return ExitCode::SUCCESS;
    }
    match write_bundle(&parsed.root, parsed.out.as_deref()) {
        Ok(report) => {
            if parsed.json {
                output::out(&format!("{}\n", report.to_json()));
            } else {
                output::out(&format!(
                    "support bundle written to {}\nfiles {}\n",
                    report.path.display(),
                    report.files.len()
                ));
            }
            ExitCode::SUCCESS
        }
        Err(error) => {
            output::err(&format!("replen support: {error}\n"));
            ExitCode::from(2)
        }
    }
}

struct BundleReport {
    path: PathBuf,
    files: Vec<(String, usize)>,
}

impl BundleReport {
    fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "path": self.path.display().to_string(),
            "files": self.files.iter().map(|(name, bytes)| serde_json::json!({"name": name, "bytes": bytes})).collect::<Vec<_>>(),
        })
    }
}

fn write_bundle(root: &Path, chosen: Option<&Path>) -> Result<BundleReport, String> {
    let out = if let Some(path) = chosen {
        path.to_path_buf()
    } else {
        let layers = Layers::discover(root, None);
        let resolved = replen_base::replen_config::resolve(&layers)
            .map_err(|error| format!("cannot resolve configuration for state dir: {error}"))?;
        let state = replen_base::replen_config::state_dir(&resolved)
            .map_err(|error| format!("cannot resolve state dir: {error}"))?;
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |duration| duration.as_secs());
        state.join("support").join(format!("bundle-{now}"))
    };
    if out.exists() {
        return Err(format!(
            "output {} already exists; choose a new --out path",
            out.display()
        ));
    }
    std::fs::create_dir_all(&out)
        .map_err(|error| format!("cannot create {}: {error}", out.display()))?;
    let files = render_files(root);
    for (name, text) in &files {
        let path = out.join(name);
        std::fs::write(&path, text)
            .map_err(|error| format!("cannot write {}: {error}", path.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).map_err(
                |error| format!("cannot set permissions on {}: {error}", path.display()),
            )?;
        }
    }
    let manifest = serde_json::json!({
        "version": env!("CARGO_PKG_VERSION"),
        "os": std::env::consts::OS,
        "arch": std::env::consts::ARCH,
        "root": root.display().to_string(),
        "files": files.iter().map(|(name, text)| serde_json::json!({"name": name, "bytes": text.len()})).collect::<Vec<_>>(),
    });
    let manifest_text = format!(
        "{}\n",
        serde_json::to_string_pretty(&manifest).unwrap_or_default()
    );
    let manifest_len = manifest_text.len();
    let manifest_path = out.join("manifest.json");
    std::fs::write(&manifest_path, manifest_text)
        .map_err(|error| format!("cannot write {}: {error}", manifest_path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&out, std::fs::Permissions::from_mode(0o700))
            .map_err(|error| format!("cannot set permissions on {}: {error}", out.display()))?;
    }
    let mut listed: Vec<(String, usize)> = files
        .into_iter()
        .map(|(name, text)| (name, text.len()))
        .collect();
    listed.push((String::from("manifest.json"), manifest_len));
    listed.sort();
    Ok(BundleReport {
        path: out,
        files: listed,
    })
}

fn render_files(root: &Path) -> BTreeMap<String, String> {
    let mut files = BTreeMap::new();
    let version = replen_base::replen_core::cli_version_line();
    files.insert(
        String::from("version.txt"),
        redact_secrets(&format!(
            "{version}\nos {}\narch {}\n",
            std::env::consts::OS,
            std::env::consts::ARCH
        )),
    );
    let mut env = String::new();
    let _ = writeln!(env, "root {}", root.display());
    let _ = writeln!(
        env,
        "executable {}",
        std::env::current_exe().map_or_else(
            |_| String::from("unknown"),
            |path| path.display().to_string()
        )
    );
    for name in [
        "REPLEN_HOME",
        "REPLEN_STATE_DIR",
        "XDG_STATE_HOME",
        "XDG_CONFIG_HOME",
        "REPLEN_SANDBOX_EXEC",
        "REPLEN_PYTHON_PATH",
        "REPLEN_UPDATE_FEED",
    ] {
        let state = if std::env::var_os(name).is_some() {
            "set"
        } else {
            "unset"
        };
        let _ = writeln!(env, "env {name} {state}");
    }
    files.insert(String::from("environment.txt"), redact_secrets(&env));

    let mut doctor_lines = String::new();
    for finding in doctor::report(root) {
        let _ = writeln!(doctor_lines, "{}", finding.to_json());
    }
    files.insert(String::from("doctor.jsonl"), redact_secrets(&doctor_lines));

    let logs = session_log_files(root);
    let mut paths = String::new();
    for path in logs {
        let bytes = std::fs::metadata(&path).map_or(0, |meta| meta.len());
        let _ = writeln!(paths, "{}\t{bytes}", path.display());
    }
    files.insert(String::from("log-paths.txt"), redact_secrets(&paths));
    files
}

fn session_log_files(root: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let start = root
        .join(replen_base::replen_core::WORKSPACE_MARKER)
        .join("sessions");
    let mut stack = vec![start];
    while let Some(directory) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&directory) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_dir() {
                stack.push(path);
            } else if kind.is_file()
                && path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.contains(".stderr.log") || name == "events.sqlite")
            {
                found.push(path);
            }
        }
    }
    found.sort();
    found
}

pub fn redact_secrets(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut token = String::new();
    let mut bearer = false;
    for character in text.chars() {
        if character.is_whitespace() {
            flush_token(&mut out, &mut token, &mut bearer);
            out.push(character);
        } else {
            token.push(character);
        }
    }
    flush_token(&mut out, &mut token, &mut bearer);
    out
}

fn flush_token(out: &mut String, token: &mut String, bearer: &mut bool) {
    if token.is_empty() {
        return;
    }
    let is_secret = *bearer
        || token.contains("sk-")
        || token.contains("ghp_")
        || token.contains("github_pat_")
        || token.contains("xoxb-");
    if is_secret {
        out.push_str("[REDACTED]");
    } else {
        out.push_str(token);
    }
    *bearer = token.eq_ignore_ascii_case("Bearer");
    token.clear();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redact_secrets_removes_common_token_shapes_and_bearer_values() {
        let text = "key sk-canary-123456\nAuthorization: Bearer abc.def.ghi\nnormal value";
        let redacted = redact_secrets(text);
        assert!(!redacted.contains("sk-canary-123456"), "{redacted}");
        assert!(!redacted.contains("abc.def.ghi"), "{redacted}");
        assert!(redacted.contains("[REDACTED]"), "{redacted}");
        assert!(redacted.contains("normal value"), "{redacted}");
    }

    #[test]
    fn support_bundle_is_new_directory_with_redacted_summary() -> Result<(), String> {
        let root = replen_base::replen_testkit::TempDir::new("support-bundle")
            .map_err(|error| error.to_string())?;
        std::fs::create_dir_all(root.path().join(replen_base::replen_core::WORKSPACE_MARKER))
            .map_err(|error| error.to_string())?;
        let out = root.path().join("bundle-out");
        let report = write_bundle(root.path(), Some(&out))?;
        assert_eq!(report.path, out);
        assert!(out.join("manifest.json").is_file());
        assert!(out.join("doctor.jsonl").is_file());
        assert!(out.join("environment.txt").is_file());
        assert!(out.join("log-paths.txt").is_file());
        let text =
            std::fs::read_to_string(out.join("environment.txt")).map_err(|e| e.to_string())?;
        assert!(text.contains("REPLEN_HOME"), "{text}");
        assert!(
            write_bundle(root.path(), Some(&out)).is_err(),
            "existing output is refused"
        );
        Ok(())
    }
}
