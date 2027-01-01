//! The addon registry as the protocol sees it: list, install, remove, doctor.
//!
//! The four methods are answered by `crate::cli::addons`, the same functions
//! `replen addons list`, `replen addons install`, `replen addons remove` and
//! `replen addons doctor` run. There is no second copy rule and no second pin here:
//! the daemon hands the workspace root and the source path to the shared
//! function, and the function owns the copy, the pin, the refusal and the
//! delete.
//!
//! # The daemon writes, the client does not
//!
//! The client sends a path or an id and gets a report back. It never names a
//! destination: an install always lands under the workspace's own
//! `<marker>/addons/<id>`, and a remove always deletes that same directory. A
//! client cannot redirect either through the protocol.
//!
//! # A refusal keeps the function's sentence
//!
//! `AddonFailure` carries the verb's own message, which names the file, the
//! rule, or the addon that requires the one being removed. The protocol's
//! message is bounded, so a long path is clipped rather than refused for
//! length; the stable code follows the CLI's exit: a decision about an addon is
//! `invalid_params`, a command that could not run is `tool.failed`.

use std::path::Path;

use crate::cli::addons::{
    AddonFailure, AddonFinding, AddonRow, doctor_workspace, install_workspace, list_workspace,
    remove_workspace,
};
use replen_base::replen_proto::error::{Code, Refusal};
use replen_base::replen_proto::method::{
    AddonFindingView, AddonRowView, AddonsDoctorResult, AddonsInstall, AddonsInstallResult,
    AddonsListResult, AddonsRemove, AddonsRemoveResult,
};

/// The longest message a refusal may carry, from `docs/errors.md`.
const MAX_MESSAGE: usize = 240;

/// List every installed addon: its state, digest and load order.
///
/// # Errors
///
/// Returns `tool.failed` when the registry cannot be loaded at all: that is the
/// read failing to run, not a verdict about an addon.
pub fn list(root: &Path) -> Result<AddonsListResult, Refusal> {
    let rows = list_workspace(root).map_err(|error| refuse(&error))?;
    Ok(AddonsListResult {
        addons: rows.into_iter().map(row_view).collect(),
    })
}

/// Report one doctor finding per addon, in the CLI's vocabulary.
///
/// # Errors
///
/// Returns the shared function's refusal when the registry cannot be loaded.
pub fn doctor(root: &Path) -> Result<AddonsDoctorResult, Refusal> {
    let report = doctor_workspace(root).map_err(|error| refuse(&error))?;
    Ok(AddonsDoctorResult {
        findings: report.findings.into_iter().map(finding_view).collect(),
        failed: report.failed,
    })
}

/// Copy the addon at `params.path` into `root` and pin it.
///
/// # Errors
///
/// Returns the shared function's refusal, keeping its sentence and mapping the
/// CLI's exit code to the protocol's code.
pub fn install(root: &Path, params: &AddonsInstall) -> Result<AddonsInstallResult, Refusal> {
    let installed =
        install_workspace(root, Path::new(&params.path)).map_err(|error| refuse(&error))?;
    Ok(AddonsInstallResult {
        id: installed.id,
        version: installed.version,
        state: installed.state,
        digest: installed.digest,
    })
}

/// Unpin `params.id` and delete its files.
///
/// # Errors
///
/// Returns the shared function's refusal. When another active addon requires
/// it, the sentence names that addon.
pub fn remove(root: &Path, params: &AddonsRemove) -> Result<AddonsRemoveResult, Refusal> {
    let removed = remove_workspace(root, &params.id).map_err(|error| refuse(&error))?;
    Ok(AddonsRemoveResult {
        id: removed.id,
        remaining: removed.remaining,
    })
}

/// A shared-function row in the protocol's shape.
fn row_view(row: AddonRow) -> AddonRowView {
    AddonRowView {
        id: row.id,
        version: row.version,
        kind: row.kind,
        state: row.state,
        order: row.order,
        digest: row.digest,
        capabilities: row.capabilities,
        requires: row.requires,
    }
}

/// A shared-function finding in the protocol's shape.
fn finding_view(finding: AddonFinding) -> AddonFindingView {
    AddonFindingView {
        id: finding.id,
        status: finding.status,
        detail: finding.detail,
        version: finding.version,
        state: finding.state,
        digest: finding.digest,
    }
}

/// A shared-function refusal in the protocol's words.
fn refuse(failure: &AddonFailure) -> Refusal {
    let code = if failure.code == 1 {
        Code::InvalidParams
    } else {
        Code::ToolFailed
    };
    Refusal::new(code, bounded(&failure.message))
}

/// Bound a message to the protocol's maximum, on an ASCII boundary.
fn bounded(message: &str) -> String {
    if message.len() <= MAX_MESSAGE {
        return message.to_owned();
    }
    let cut = MAX_MESSAGE.saturating_sub(3);
    let mut end = cut;
    while end > 0 && !message.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}...", &message[..end])
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::path::Path;

    use crate::cli::addons::install_workspace;
    use replen_base::replen_testkit::TempDir;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    const MANIFEST: &str = "addon.toml";

    fn temp_dir(name: &str) -> TempDir {
        match TempDir::new(name) {
            Ok(directory) => directory,
            Err(error) => panic!("the fixture directory must be creatable: {error}"),
        }
    }

    fn installed_dir(root: &Path, id: &str) -> std::path::PathBuf {
        root.join(replen_base::replen_core::WORKSPACE_MARKER)
            .join("addons")
            .join(id)
    }

    fn registry_path(root: &Path) -> std::path::PathBuf {
        root.join(replen_base::replen_core::WORKSPACE_MARKER)
            .join("addons.toml")
    }

    /// An addon source directory under `root/vendor/<id>`.
    fn write_addon(root: &Path, id: &str, requires: &[&str]) -> TestResult {
        let directory = root.join("vendor").join(id);
        std::fs::create_dir_all(&directory)?;
        let requires = requires
            .iter()
            .map(|id| format!("\"{id}\""))
            .collect::<Vec<_>>()
            .join(", ");
        let requires = if requires.is_empty() {
            String::new()
        } else {
            format!("requires = [{requires}]\n")
        };
        std::fs::write(
            directory.join(MANIFEST),
            format!(
                "id = \"{id}\"\n\
                 version = \"0.1.0\"\n\
                 api = \"1.0\"\n\
                 kind = \"config\"\n\
                 entry = \"config.toml\"\n\
                 {requires}\
                 capabilities = [\"ui:pane\"]\n"
            ),
        )?;
        std::fs::write(directory.join("config.toml"), "[ui]\ntheme = \"paper\"\n")?;
        Ok(())
    }

    fn source(root: &Path, id: &str) -> String {
        root.join("vendor").join(id).display().to_string()
    }

    #[test]
    fn addon_install_writes_the_directory_and_the_pin() -> TestResult {
        let dir = temp_dir("daemon-addon-install");
        let root = dir.path();
        write_addon(root, "alpha", &[])?;

        let result = install(
            root,
            &AddonsInstall {
                path: source(root, "alpha"),
            },
        )?;

        assert_eq!(result.id, "alpha");
        assert_eq!(result.state, "enabled");
        assert!(
            installed_dir(root, "alpha").join(MANIFEST).is_file(),
            "the addon directory is on disk at {}",
            installed_dir(root, "alpha").display()
        );
        let pin = std::fs::read_to_string(registry_path(root))?;
        assert!(
            pin.contains("alpha") && pin.contains("0.1.0"),
            "the pin journal does not name the addon and its version: {pin}"
        );
        Ok(())
    }

    #[test]
    fn addon_remove_deletes_the_directory_and_the_pin() -> TestResult {
        let dir = temp_dir("daemon-addon-remove");
        let root = dir.path();
        write_addon(root, "alpha", &[])?;
        install_workspace(root, &root.join("vendor").join("alpha"))?;

        let result = remove(
            root,
            &AddonsRemove {
                id: String::from("alpha"),
            },
        )?;

        assert_eq!(result.id, "alpha");
        assert_eq!(result.remaining, 0);
        assert!(
            !installed_dir(root, "alpha").exists(),
            "the addon directory must be gone"
        );
        let pin = std::fs::read_to_string(registry_path(root))?;
        assert!(
            !pin.contains("alpha"),
            "the pin journal still names the removed addon: {pin}"
        );
        Ok(())
    }

    #[test]
    fn addon_remove_refusal_names_the_requiring_addon() -> TestResult {
        let dir = temp_dir("daemon-addon-required-by");
        let root = dir.path();
        write_addon(root, "alpha", &[])?;
        write_addon(root, "beta", &["alpha"])?;
        install_workspace(root, &root.join("vendor").join("alpha"))?;
        install_workspace(root, &root.join("vendor").join("beta"))?;

        let error = remove(
            root,
            &AddonsRemove {
                id: String::from("alpha"),
            },
        )
        .err()
        .ok_or("a required addon must not be removable")?;

        assert_eq!(error.code, Code::InvalidParams, "{}", error.message);
        assert!(
            error.message.contains("beta"),
            "the refusal does not name the addon that requires it: {}",
            error.message
        );
        assert!(
            installed_dir(root, "alpha").join(MANIFEST).is_file(),
            "a refused removal deleted the addon directory"
        );
        Ok(())
    }

    #[test]
    fn addon_list_reports_state_digest_and_order() -> TestResult {
        let dir = temp_dir("daemon-addon-list");
        let root = dir.path();
        write_addon(root, "alpha", &[])?;
        install_workspace(root, &root.join("vendor").join("alpha"))?;

        let result = list(root)?;

        assert_eq!(result.addons.len(), 1);
        let row = &result.addons[0];
        assert_eq!(row.id, "alpha");
        assert_eq!(row.state, "enabled");
        assert_eq!(row.version, "0.1.0");
        assert_eq!(row.order, Some(0));
        assert!(!row.digest.is_empty(), "the digest is missing");
        Ok(())
    }

    #[test]
    fn addon_doctor_reports_one_finding_per_addon() -> TestResult {
        let dir = temp_dir("daemon-addon-doctor");
        let root = dir.path();
        write_addon(root, "alpha", &[])?;
        write_addon(root, "beta", &[])?;
        install_workspace(root, &root.join("vendor").join("alpha"))?;
        install_workspace(root, &root.join("vendor").join("beta"))?;

        // Turn `beta` off by editing its pin's state, which is the file a
        // `set_state` would write: the digest pins the manifest bytes, not the
        // state, so the registry still loads.
        let path = registry_path(root);
        let pin = std::fs::read_to_string(&path)?;
        let at = pin.find("[addon.beta]").ok_or("beta has no pin section")?;
        let tail = pin[at..].replacen("state = \"enabled\"", "state = \"disabled\"", 1);
        assert_ne!(tail, &pin[at..], "beta has no enabled state to flip");
        std::fs::write(&path, format!("{}{tail}", &pin[..at]))?;

        let result = doctor(root)?;

        assert_eq!(result.findings.len(), 2, "one finding per addon");
        assert!(!result.failed, "a disabled addon is not a failure");
        let alpha = result
            .findings
            .iter()
            .find(|finding| finding.id == "alpha")
            .ok_or("alpha has no finding")?;
        let beta = result
            .findings
            .iter()
            .find(|finding| finding.id == "beta")
            .ok_or("beta has no finding")?;
        assert_eq!(alpha.status, "ok");
        assert_eq!(beta.status, "skip");
        Ok(())
    }

    #[test]
    fn bounded_clips_a_long_addon_message_at_the_protocol_limit() {
        let long = "x".repeat(MAX_MESSAGE + 20);
        let clipped = bounded(&long);
        assert!(clipped.len() <= MAX_MESSAGE, "{}", clipped.len());
        assert!(clipped.ends_with("..."), "{clipped}");
        assert_eq!(bounded("short"), "short");
    }
}
