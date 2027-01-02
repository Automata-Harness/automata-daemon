// SPDX-License-Identifier: MIT OR Apache-2.0
//! replen update: report version and run an opt-in update check.
//!
//! No background download runs by default. The local command prints version,
//! executable path and rollback guidance; --check fetches a small JSON feed
//! only when `REPLEN_UPDATE_FEED` names an https URL. A check never installs
//! or downloads an update: it prints the latest version and URL for an
//! operator to approve.

use std::fmt::Write as _;
use std::process::ExitCode;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::cli::output;

pub const USAGE: &str = "\
usage: replen update [options]

Report the installed version, executable path and rollback guidance. Update
download is opt-in and never automatic.

options:
  --check       fetch the JSON feed named by REPLEN_UPDATE_FEED (https only)
                and compare its version field with this binary; no install
  --json        emit one JSON object
  -h, --help    this text

exit codes:
  0  version reported, or check reached a definitive answer
  2  the check was requested without an opted-in feed or the feed failed
";

const FEED_ENV: &str = "REPLEN_UPDATE_FEED";
const MAX_FEED_BYTES: u64 = 64 * 1024;

#[derive(Debug, Default, PartialEq, Eq)]
struct Args {
    check: bool,
    json: bool,
    help: bool,
}

fn parse<I, S>(args: I) -> Result<Args, String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut parsed = Args::default();
    for arg in args {
        match arg.as_ref() {
            "-h" | "--help" => parsed.help = true,
            "--check" => parsed.check = true,
            "--json" => parsed.json = true,
            other => return Err(format!("unknown option `{other}`")),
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
            output::err(&format!("replen update: {error}\n\n{USAGE}"));
            return ExitCode::from(2);
        }
    };
    if parsed.help {
        output::out(USAGE);
        return ExitCode::SUCCESS;
    }
    if parsed.check {
        return check(if parsed.json {
            output::OutputFormat::Json
        } else {
            output::OutputFormat::Text
        });
    }
    let report = local_report();
    output::out(&if parsed.json {
        report.json()
    } else {
        report.text()
    });
    ExitCode::SUCCESS
}

struct Report {
    current: String,
    latest: Option<String>,
    update_available: Option<bool>,
    url: Option<String>,
    notes: Option<String>,
}

impl Report {
    fn local() -> Self {
        Self {
            current: String::from(env!("CARGO_PKG_VERSION")),
            latest: None,
            update_available: None,
            url: None,
            notes: None,
        }
    }

    fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "current": self.current,
            "latest": self.latest,
            "update_available": self.update_available,
            "url": self.url,
            "notes": self.notes,
        })
    }

    fn json(&self) -> String {
        format!("{}\n", self.to_json())
    }

    fn text(&self) -> String {
        let mut out = format!(
            "version   {}\nexecutable {}\nupdate_download disabled (opt-in only, no background install)\n",
            self.current,
            std::env::current_exe().map_or_else(
                |_| String::from("unknown"),
                |path| path.display().to_string()
            )
        );
        if let Some(latest) = &self.latest {
            let state = if self.update_available == Some(true) {
                "update available"
            } else {
                "up to date"
            };
            let _ = writeln!(out, "latest    {latest} ({state})");
            if let Some(url) = &self.url {
                let _ = writeln!(out, "release   {url}");
            }
            if let Some(notes) = &self.notes {
                let _ = writeln!(out, "notes     {notes}");
            }
        } else {
            let _ = writeln!(
                out,
                "update_check opt-in: set {FEED_ENV} to an https JSON feed and run replen update --check"
            );
        }
        out.push_str(
            "rollback  restore the previous binary and its state snapshot; see docs/compatibility.md\n",
        );
        out
    }
}

fn local_report() -> Report {
    Report::local()
}

fn check(format: output::OutputFormat) -> ExitCode {
    let feed = match opt_in_feed() {
        Ok(feed) => feed,
        Err(error) => {
            output::err(&format!("replen update: {error}\n"));
            return ExitCode::from(2);
        }
    };
    match fetch_feed(&feed) {
        Ok(mut report) => {
            report.current = String::from(env!("CARGO_PKG_VERSION"));
            if let Some(latest) = &report.latest {
                report.update_available = Some(is_newer(latest, &report.current));
            }
            output::out(&if format == output::OutputFormat::Json {
                report.json()
            } else {
                report.text()
            });
            ExitCode::SUCCESS
        }
        Err(error) => {
            output::err(&format!("replen update: {error}\n"));
            ExitCode::from(2)
        }
    }
}

fn opt_in_feed() -> Result<String, String> {
    let feed = std::env::var(FEED_ENV).map_err(|_| {
        format!(
            "update check is opt-in: set {FEED_ENV} to an https JSON feed for {{version, url, notes}} and rerun replen update --check"
        )
    })?;
    validate_feed(&feed)
}

fn validate_feed(feed: &str) -> Result<String, String> {
    let trimmed = feed.trim();
    if trimmed.is_empty() {
        return Err(format!("{FEED_ENV} is empty; set an https URL"));
    }
    let target = replen_base::replen_net::Target::parse(trimmed)
        .map_err(|error| format!("{FEED_ENV} is not a usable URL: {error}"))?;
    if target.scheme() != "https" {
        return Err(format!(
            "{FEED_ENV} must be an https URL, not `{}`",
            target.scheme()
        ));
    }
    Ok(trimmed.to_owned())
}

fn fetch_feed(feed: &str) -> Result<Report, String> {
    let target = replen_base::replen_net::Target::parse(feed)
        .map_err(|error| format!("update feed URL: {error}"))?;
    let rule = replen_base::replen_net::AllowRule::host(target.host())
        .map_err(|error| format!("update feed host: {error}"))?
        .port(target.port());
    let policy = replen_base::replen_net::Policy::deny_all()
        .allow_method(replen_base::replen_net::Method::Get)
        .allow(rule)
        .with_max_response_bytes(MAX_FEED_BYTES);
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_nanos());
    let artifacts =
        std::env::temp_dir().join(format!("replen-update-{}-{nonce}", std::process::id()));
    std::fs::create_dir_all(&artifacts)
        .map_err(|error| format!("cannot create the update artifact directory: {error}"))?;
    let result = (|| -> Result<Report, String> {
        let client = replen_base::replen_net::Client::new(
            policy,
            replen_base::replen_net::NetworkMode::On,
            &artifacts,
        )
        .map_err(|error| format!("cannot build the update client: {error}"))?;
        let response = client
            .send(&replen_base::replen_net::Request::get(feed))
            .map_err(|error| format!("update feed request failed: {error}"))?;
        if response.status() != 200 {
            return Err(format!(
                "update feed returned HTTP {} instead of 200",
                response.status()
            ));
        }
        let text = std::fs::read_to_string(response.body().path())
            .map_err(|error| format!("cannot read the update feed body: {error}"))?;
        parse_feed(&text)
    })();
    let _ = std::fs::remove_dir_all(artifacts);
    result
}

fn parse_feed(text: &str) -> Result<Report, String> {
    let value: serde_json::Value =
        serde_json::from_str(text).map_err(|error| format!("update feed is not JSON: {error}"))?;
    let latest = value
        .get("version")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or("update feed has no version string")?;
    let _ = version_key(latest)?;
    Ok(Report {
        current: String::new(),
        latest: Some(latest.to_owned()),
        update_available: None,
        url: value
            .get("url")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned),
        notes: value
            .get("notes")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned),
    })
}

fn is_newer(latest: &str, current: &str) -> bool {
    match (version_key(latest), version_key(current)) {
        (Ok(latest), Ok(current)) => latest > current,
        _ => false,
    }
}

fn version_key(text: &str) -> Result<(u64, u64, u64), String> {
    let trimmed = text.trim().trim_start_matches(['v', 'V']);
    let core = trimmed.split(['-', '+']).next().unwrap_or("");
    let mut parts = core.split('.');
    let major = parts
        .next()
        .ok_or_else(|| format!("not a version: `{text}`"))?
        .parse::<u64>()
        .map_err(|_| format!("not a version: `{text}`"))?;
    let minor = parts
        .next()
        .unwrap_or("0")
        .parse::<u64>()
        .map_err(|_| format!("not a version: `{text}`"))?;
    let patch = parts
        .next()
        .unwrap_or("0")
        .parse::<u64>()
        .map_err(|_| format!("not a version: `{text}`"))?;
    if parts.next().is_some() {
        return Err(format!("not a version: `{text}`"));
    }
    Ok((major, minor, patch))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_report_names_opt_in_and_rollback() {
        let text = local_report().text();
        assert!(text.contains("update_download disabled"), "{text}");
        assert!(text.contains(FEED_ENV), "{text}");
        assert!(text.contains("rollback"), "{text}");
    }

    #[test]
    fn update_check_requires_an_https_feed() -> Result<(), String> {
        let error = validate_feed("http://updates.example/v1.json")
            .err()
            .ok_or("http must fail")?;
        assert!(error.contains("https"), "{error}");
        assert!(validate_feed("https://updates.example/v1.json").is_ok());
        assert!(validate_feed("   ").is_err());
        Ok(())
    }

    #[test]
    fn feed_version_comparison_is_three_part_semver() -> Result<(), String> {
        assert!(is_newer("0.2.0", "0.1.0"));
        assert!(!is_newer("0.1.0", "0.1.0"));
        assert!(!is_newer("0.0.9", "0.1.0"));
        assert!(is_newer("v1.2.3-beta", "1.2.2"));
        assert!(!is_newer("not-a-version", "0.1.0"));
        let report = parse_feed(
            r#"{"version":"0.2.0","url":"https://example.test/v0.2.0","notes":"fixes"}"#,
        )?;
        assert_eq!(report.latest.as_deref(), Some("0.2.0"));
        assert_eq!(report.url.as_deref(), Some("https://example.test/v0.2.0"));
        Ok(())
    }
}
