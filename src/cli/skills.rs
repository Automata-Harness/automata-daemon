//! `replen skills`: list, show, validate, install and remove the `SKILL.toml`
//! catalog.
//!
//! Five verbs: `list` prints the active skills discovery found, `show` prints
//! one active declaration and its instructions, and `validate` reads every layer
//! again and reports every refusal with its file and its key. `install <path>`
//! copies a validated package into the workspace's `skills/<name>` directory
//! under the marker and asks the lifecycle to promote it; `remove <name>` asks
//! the lifecycle to deprecate an active skill and deletes the package directory
//! from the layer.
//!
//! The last two are the lifecycle's two doors, not a second policy. `install`
//! takes the promotion decision from [`Lifecycle::promote`]: the record must be
//! `reviewed`, its trust material must still match the bytes, and the
//! project-local first activation must carry user approval - which the install
//! invocation supplies, with the operator as actor. When the decision refuses,
//! the copied directory is removed, so no half-installed skill is left behind.
//! `remove` records [`replen_base::replen_skills::Deprecation::Removed`], leaves every earlier
//! line in the journal, and deletes the package; a later observation of the same
//! name starts a new life under it.
//!
//! `list` and `show` read the lifecycle as well as the catalog: only a skill
//! whose stage is `active` is reported, so a removed, quarantined or drafted
//! skill is neither listed nor shown even while its declaration parses. `list`
//! still counts the declarations the catalog refused, because a malformed file
//! that disappears from the table with no line explaining it is the same defect
//! one layer down.
//!
//! [`SUBVERBS`] is the refusal table, and it is empty in this build: every verb
//! this module names is wired. It stays because [`usage`] renders a "not
//! implemented" line for any row a later item adds, [`main`] answers such a row
//! as unimplemented, and the stale-owner check in `crate::cli::main` walks it beside
//! the top-level verb table. A verb that printed "installed" and changed nothing
//! would be evidence for work that did not happen, which is the rule
//! [`crate::cli::run`] states for every verb.
//!
//! # The layers
//!
//! `--root` is the workspace root, so the workspace layer is the marker's
//! `skills/`. The global layer is `$XDG_CONFIG_HOME/replen/skills`, falling back
//! to `~/.config/replen/skills`, and it is the only thing this module reads from
//! the environment: the tests in `tests/cli.rs` run the binary with both
//! variables pointed at a scratch directory, so what they assert does not
//! depend on the machine.
//!
//! # What a refusal costs
//!
//! A malformed declaration is dropped from the catalog and reported, so `list`
//! prints the skills that installed and one line saying how many were refused,
//! and `validate` prints every refusal and exits 1. Neither one hides the other:
//! a broken skill is not installed, and an operator who cannot see it in `list`
//! needs the line that says so.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{SystemTime, UNIX_EPOCH};

use replen_base::replen_events::{Actor, Timestamp};
use replen_base::replen_skills::{
    Approval, Catalog, INSTRUCTION_LINE_BOUND, Layer, Layers, Lifecycle, LifecycleError, MANIFEST,
    PromotionRequest, Skill, SkillError, Target, skills_dir,
};

use crate::cli::options;
use crate::cli::output;

/// The verbs this build cannot do, and the item that owns each.
///
/// The shape is the top-level `VERBS` table's: a word, and the item that will
/// implement it. Three readers take it and nothing else spells it out -
/// [`usage`] renders the "not implemented" lines from it, [`main`] answers any
/// word in it as unimplemented, and the stale-owner check in `crate::cli::main` walks
/// it beside `VERBS`, so a subverb whose owner closes reds the suite exactly as a
/// top-level verb does.
///
/// It is empty because `install` and `remove` are wired: a later item that
/// answers a subverb with a refusal rather than a verb adds a row here and gets
/// the usage line, the dispatch and the stale-owner check without a second edit.
pub const SUBVERBS: &[(&str, &str)] = &[];

/// The column the usage text puts a subverb's description in, after the indent.
const SUBVERB_COLUMN: usize = 21;

/// The usage text, with the verbs this build cannot do rendered from
/// [`SUBVERBS`].
///
/// The wired verbs are written here because they are the words this module
/// dispatches; a refused subverb's line is rendered, so its owner is written
/// once, in the table the stale-owner check reads, and the text cannot name an
/// item the code does not.
#[must_use]
pub fn usage() -> String {
    let mut text = String::from(
        "usage: replen skills <verb> [options]

verbs:
  list                 the active skills discovery found, one line each
  show <name>          one active skill in full: its declaration and instructions
  validate             parse every skill and report every refusal
  install <path>       copy a validated package into the workspace's
                       skills/<name> and promote it through the lifecycle
  remove <name>        deprecate an active skill, delete its package, keep its
                       history
",
    );

    for (subverb, owner) in SUBVERBS {
        let _ = writeln!(
            text,
            "  {subverb:<SUBVERB_COLUMN$}not implemented: {owner} decides where an installed skill"
        );
        let _ = writeln!(text, "  {:SUBVERB_COLUMN$}lives", "");
    }

    text.push_str(
        "
options:
  --root <dir>         the workspace root (default: the current directory)
  -h, --help           this text

exit codes:
  0  the verb did what was asked
  1  a skill is malformed, the lifecycle refused, or `show` named a skill that
     exists and was refused
  2  the command could not run: a usage error, a verb this build does not
     implement, or a layer that cannot be read
",
    );

    text
}

/// The verb did what was asked.
const OK: u8 = 0;

/// A skill was refused.
const REFUSED: u8 = 1;

/// The command could not run.
const CANNOT_RUN: u8 = 2;

/// The column the layer name occupies in `list`.
const LAYER_WIDTH: usize = 9;

/// The column the field names occupy in `show`.
const LABEL_WIDTH: usize = 13;

/// Run the verb and return the process exit code.
pub fn main<I, S>(args: I) -> ExitCode
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut args = args.into_iter();
    let verb = args.next().map(|arg| arg.as_ref().to_owned());
    let rest: Vec<String> = args.map(|arg| arg.as_ref().to_owned()).collect();

    let code = match verb.as_deref() {
        Some("-h" | "--help") => {
            output::out(&usage());
            OK
        }
        None => usage_error("replen skills: a verb is required; `replen skills list`"),
        Some("list") => list(&rest),
        Some("show") => show(&rest),
        Some("validate") => validate(&rest),
        Some("install") => install(&rest),
        Some("remove") => remove(&rest),
        // The refused subverbs are whatever [`SUBVERBS`] says they are, so a row
        // added to the table is answered here without a second edit and cannot
        // name an owner this module does not read.
        Some(other) => owner_of(other).map_or_else(
            || usage_error(&format!("replen skills: unknown verb `{other}`")),
            |owner| unimplemented(other, owner),
        ),
    };

    ExitCode::from(code)
}

/// The catalog the workspace root names, or the reason it cannot be read.
fn catalog(options: &options::Options) -> Result<Catalog, SkillError> {
    Catalog::load(&Layers::for_workspace(&options.root))
}

/// The lifecycle the workspace root names, or the reason it cannot be read.
fn lifecycle(options: &options::Options) -> Result<Lifecycle, LifecycleError> {
    Lifecycle::open(&options.root)
}

/// `replen skills list`: one line per active skill.
fn list(args: &[String]) -> u8 {
    let options = match options::parse(args, crate::cli::options::JsonSupport::Unsupported) {
        Ok(options) if options.help => {
            output::out(&usage());
            return OK;
        }
        Ok(options) => options,
        Err(error) => return usage_error(&format!("replen skills list: {error}")),
    };

    let catalog = match catalog(&options) {
        Ok(catalog) => catalog,
        Err(error) => return unreadable("list", &error),
    };
    let lifecycle = match lifecycle(&options) {
        Ok(lifecycle) => lifecycle,
        Err(error) => return lifecycle_unreadable("list", &error),
    };
    output::out(&render_list(&catalog, &lifecycle));
    OK
}

/// `replen skills show <name>`: one active skill in full.
fn show(args: &[String]) -> u8 {
    let Some((name, tail)) = args.split_first() else {
        return usage_error(
            "replen skills show: a skill name is required; `replen skills show <name>`",
        );
    };

    // `replen skills show --help` asks about the verb, not about a skill named
    // `--help`, so a leading flag is parsed as one.
    if name.starts_with('-') {
        return match options::parse(args, crate::cli::options::JsonSupport::Unsupported) {
            Ok(options) if options.help => {
                output::out(&usage());
                OK
            }
            Ok(_) => usage_error(
                "replen skills show: a skill name is required; `replen skills show <name>`",
            ),
            Err(error) => usage_error(&format!("replen skills show: {error}")),
        };
    }

    let options = match options::parse(tail, crate::cli::options::JsonSupport::Unsupported) {
        Ok(options) if options.help => {
            output::out(&usage());
            return OK;
        }
        Ok(options) => options,
        Err(error) => return usage_error(&format!("replen skills show: {error}")),
    };

    let catalog = match catalog(&options) {
        Ok(catalog) => catalog,
        Err(error) => return unreadable("show", &error),
    };
    let lifecycle = match lifecycle(&options) {
        Ok(lifecycle) => lifecycle,
        Err(error) => return lifecycle_unreadable("show", &error),
    };
    report_show(&catalog, &lifecycle, name)
}

/// `replen skills validate`: every declaration, and every refusal.
fn validate(args: &[String]) -> u8 {
    let options = match options::parse(args, crate::cli::options::JsonSupport::Unsupported) {
        Ok(options) if options.help => {
            output::out(&usage());
            return OK;
        }
        Ok(options) => options,
        Err(error) => return usage_error(&format!("replen skills validate: {error}")),
    };

    // The verdict is the shared function's, so the daemon's method and this
    // verb cannot disagree about what a valid catalog is.
    match validate_workspace(&options.root) {
        Ok(report) => {
            if report.clean {
                output::out(&report.text);
                OK
            } else {
                output::err(&report.text);
                REFUSED
            }
        }
        // A layer that cannot be read is not a verdict about a skill: the check
        // itself could not run.
        Err(error) => unreadable("validate", &error),
    }
}

/// `replen skills install <path>`: copy a validated package and promote it.
///
/// It is the lifecycle's promotion door, not a second policy: the record must be
/// `reviewed`, the trust material must still describe the bytes, and the
/// project-local first activation must carry user approval. The install
/// invocation is that approval and the operator is the actor. The copied
/// directory is removed whenever any of that refuses, because a half-installed
/// skill is worse than a refused one.
fn install(args: &[String]) -> u8 {
    let Some((source, tail)) = args.split_first() else {
        return usage_error(
            "replen skills install: a package directory is required; `replen skills install <path>`",
        );
    };

    // A leading flag asks about the verb, not about a package named `--help`.
    if source.starts_with('-') {
        return match options::parse(args, crate::cli::options::JsonSupport::Unsupported) {
            Ok(options) if options.help => {
                output::out(&usage());
                OK
            }
            Ok(_) => usage_error(
                "replen skills install: a package directory is required; `replen skills install <path>`",
            ),
            Err(error) => usage_error(&format!("replen skills install: {error}")),
        };
    }

    let options = match options::parse(tail, crate::cli::options::JsonSupport::Unsupported) {
        Ok(options) if options.help => {
            output::out(&usage());
            return OK;
        }
        Ok(options) => options,
        Err(error) => return usage_error(&format!("replen skills install: {error}")),
    };

    // The write is the shared function's, so the daemon's method copies through
    // the same promotion door this verb does and cannot drift into a second
    // policy.
    match install_workspace(&options.root, &PathBuf::from(source)) {
        Ok(installed) => {
            output::out(&format!(
                "installed {} {} into {} (project; active)\n",
                installed.name,
                installed.version,
                installed.destination.display()
            ));
            OK
        }
        Err(failure) => {
            output::err(&format!("{}\n", failure.message));
            failure.code
        }
    }
}

/// `replen skills remove <name>`: deprecate an active skill, keeping its history.
fn remove(args: &[String]) -> u8 {
    let Some((name, tail)) = args.split_first() else {
        return usage_error(
            "replen skills remove: a skill name is required; `replen skills remove <name>`",
        );
    };

    if name.starts_with('-') {
        return match options::parse(args, crate::cli::options::JsonSupport::Unsupported) {
            Ok(options) if options.help => {
                output::out(&usage());
                OK
            }
            Ok(_) => usage_error(
                "replen skills remove: a skill name is required; `replen skills remove <name>`",
            ),
            Err(error) => usage_error(&format!("replen skills remove: {error}")),
        };
    }

    let options = match options::parse(tail, crate::cli::options::JsonSupport::Unsupported) {
        Ok(options) if options.help => {
            output::out(&usage());
            return OK;
        }
        Ok(options) => options,
        Err(error) => return usage_error(&format!("replen skills remove: {error}")),
    };

    // The deprecation and the deletion are the shared function's, so the
    // daemon's method keeps the history through the same journal this verb
    // writes.
    match remove_workspace(&options.root, name) {
        Ok(removed) if removed.absent => {
            output::out(&format!(
                "removed {name}; the lifecycle records the cause and the package was already \
                 absent\n"
            ));
            OK
        }
        Ok(_) => {
            output::out(&format!(
                "removed {name}; the package is deleted and the lifecycle keeps the history\n"
            ));
            OK
        }
        Err(failure) => {
            output::err(&format!("{}\n", failure.message));
            failure.code
        }
    }
}

/// A refused install or remove and the exit code it earns.
///
/// The code is the CLI's own (`1` a decision, `2` the command could not run),
/// so the daemon's method can answer with the same verdict the verb prints.
pub struct SkillFailure {
    /// The CLI exit code this refusal earns.
    pub code: u8,
    /// The one sentence, already prefixed the way the verb prints it.
    pub message: String,
}

/// The report `replen skills validate` prints.
pub struct ValidateReport {
    /// Whether every declaration parsed.
    pub clean: bool,
    /// The rendered report: one line per refusal, then the arithmetic.
    pub text: String,
}

/// A package install copied into a workspace.
pub struct InstalledSkill {
    /// The manifest's skill name.
    pub name: String,
    /// The manifest's version.
    pub version: String,
    /// The directory the package was copied into.
    pub destination: PathBuf,
}

/// A skill removed from a workspace.
pub struct RemovedSkill {
    /// The skill's name.
    pub name: String,
    /// The package directory that was removed.
    pub package: PathBuf,
    /// Whether the package was already absent.
    pub absent: bool,
}

/// Validate every declaration under `root`.
///
/// A layer that cannot be read is an `Err` because the check itself could not
/// run. A conflict between layers is not an `Err`: it is a verdict, and the
/// report says the layers disagree.
///
/// # Errors
///
/// Returns [`SkillError`] when a layer cannot be read at all.
pub fn validate_workspace(root: &Path) -> Result<ValidateReport, SkillError> {
    match Catalog::load(&Layers::for_workspace(root)) {
        Ok(catalog) => Ok(ValidateReport {
            clean: catalog.validate().is_ok(),
            text: render_validate(&catalog),
        }),
        Err(error @ SkillError::Read { .. }) => Err(error),
        // A conflict is a verdict, and it refuses the whole catalog: nothing in
        // the two files decides which one is installed.
        Err(error) => Ok(ValidateReport {
            clean: false,
            text: format!(
                "replen skills validate: {error}\nskills validate: the layers disagree, so no skill \
                 is installed\n"
            ),
        }),
    }
}

/// Copy and promote one package into `root`'s workspace skills layer.
///
/// This is the lifecycle's promotion door, not a second policy: the record must
/// be `reviewed`, the trust material must still describe the bytes, and the
/// project-local first activation must carry user approval. The install
/// invocation is that approval and the operator is the actor. The copied
/// directory is removed whenever any of that refuses, because a half-installed
/// skill is worse than a refused one.
///
/// # Errors
///
/// Returns [`SkillFailure`] naming the file or rule that refused.
pub fn install_workspace(root: &Path, source: &Path) -> Result<InstalledSkill, SkillFailure> {
    if !source.is_dir() {
        return Err(SkillFailure {
            code: CANNOT_RUN,
            message: format!(
                "replen skills install: {} is not a directory; install takes the directory a \
                 SKILL.toml sits in",
                source.display()
            ),
        });
    }

    let skill = replen_base::replen_skills::parse(&source.join(MANIFEST), Layer::Workspace)
        .map_err(|error| SkillFailure {
            code: REFUSED,
            message: format!("replen skills install: {error}"),
        })?;

    let name = skill.name().clone();
    let version = skill.version().to_string();
    let destination = root.join(skills_dir()).join(name.as_str());
    if destination.exists() {
        return Err(SkillFailure {
            code: REFUSED,
            message: format!(
                "replen skills install: `{name}` is already installed at {}; install does not \
                 overwrite an existing skill",
                destination.display()
            ),
        });
    }

    if let Some(parent) = destination.parent()
        && let Err(error) = std::fs::create_dir_all(parent)
    {
        return Err(SkillFailure {
            code: CANNOT_RUN,
            message: format!(
                "replen skills install: {} could not be created: {error}",
                parent.display()
            ),
        });
    }

    if let Err(error) = copy_tree(source, &destination) {
        let (code, message) = match error {
            CopyError::Refused(message) => (REFUSED, message),
            CopyError::Io(message) => (CANNOT_RUN, message),
        };
        return Err(match remove_copy(&destination) {
            Ok(()) => SkillFailure {
                code,
                message: format!("replen skills install: {message}"),
            },
            Err(cleanup) => SkillFailure {
                code,
                message: format!(
                    "replen skills install: {message}; and the partial copy at {} could not be \
                     removed: {cleanup}",
                    destination.display()
                ),
            },
        });
    }

    match activate(root, &destination) {
        Ok(()) => Ok(InstalledSkill {
            name: name.to_string(),
            version,
            destination,
        }),
        Err(failure) => Err(match remove_copy(&destination) {
            Ok(()) => SkillFailure {
                code: failure.code,
                message: format!("replen skills install: {}", failure.message),
            },
            Err(cleanup) => SkillFailure {
                code: failure.code,
                message: format!(
                    "replen skills install: {}; and the copy at {} could not be removed: {cleanup}",
                    failure.message,
                    destination.display()
                ),
            },
        }),
    }
}

/// Deprecate one skill and delete its package, keeping the journal.
///
/// # Errors
///
/// Returns [`SkillFailure`] when the name is not a skill name, the lifecycle
/// cannot be read, or the package cannot be removed.
pub fn remove_workspace(root: &Path, name: &str) -> Result<RemovedSkill, SkillFailure> {
    let mut lifecycle = Lifecycle::open(root).map_err(|error| SkillFailure {
        code: CANNOT_RUN,
        message: format!("replen skills remove: {error}"),
    })?;
    lifecycle
        .remove(name, now(), Actor::User)
        .map_err(|error| SkillFailure {
            code: lifecycle_code(&error),
            message: format!("replen skills remove: {error}"),
        })?;
    let package = root.join(skills_dir()).join(name);
    match std::fs::remove_dir_all(&package) {
        Ok(()) => Ok(RemovedSkill {
            name: name.to_owned(),
            package,
            absent: false,
        }),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(RemovedSkill {
            name: name.to_owned(),
            package,
            absent: true,
        }),
        Err(error) => Err(SkillFailure {
            code: CANNOT_RUN,
            message: format!(
                "replen skills remove: `{name}` is deprecated, but {} could not be removed: \
                 {error}",
                package.display()
            ),
        }),
    }
}

/// Ask the lifecycle to promote the copied package.
///
/// The copy is re-read from the destination before the decision, so the trust
/// material vouches for the bytes that landed and not for the ones offered.
fn activate(root: &Path, destination: &Path) -> Result<(), SkillFailure> {
    let skill = replen_base::replen_skills::parse(&destination.join(MANIFEST), Layer::Workspace)
        .map_err(|error| SkillFailure {
            code: CANNOT_RUN,
            message: format!("the copied package no longer parses: {error}"),
        })?;
    let mut lifecycle = Lifecycle::open(root).map_err(|error| SkillFailure {
        code: CANNOT_RUN,
        message: error.to_string(),
    })?;
    let request = PromotionRequest::new(Target::Project).approved(Approval::User);
    lifecycle
        .promote(&skill, &request, now(), Actor::User)
        .map_err(|error| SkillFailure {
            code: lifecycle_code(&error),
            message: error.to_string(),
        })
        .map(|_| ())
}

/// The exit code a lifecycle refusal earns: a decision is `1`, a failure to run
/// is `2`.
const fn lifecycle_code(error: &LifecycleError) -> u8 {
    match error {
        LifecycleError::Name { .. }
        | LifecycleError::Read { .. }
        | LifecycleError::Write { .. }
        | LifecycleError::Corrupt { .. } => CANNOT_RUN,
        _ => REFUSED,
    }
}

/// Report a lifecycle whose journal cannot be read at all.
fn lifecycle_unreadable(verb: &str, error: &LifecycleError) -> u8 {
    output::err(&format!("replen skills {verb}: {error}\n"));
    CANNOT_RUN
}

/// The operator's clock, in milliseconds.
fn now() -> Timestamp {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis());
    Timestamp::from_millis(i64::try_from(millis).unwrap_or(i64::MAX))
}

/// Copy a package directory, refusing links and special files.
///
/// A skill is vendored and pinned, so a link is refused for the same reason
/// [`replen_base::replen_skills::trust`] refuses one: the bytes a reviewer approved are files.
fn copy_tree(source: &Path, destination: &Path) -> Result<(), CopyError> {
    std::fs::create_dir(destination).map_err(|error| {
        if error.kind() == std::io::ErrorKind::AlreadyExists {
            CopyError::Refused(format!(
                "{} already exists; install does not overwrite an existing skill",
                destination.display()
            ))
        } else {
            CopyError::Io(format!(
                "{} could not be created: {error}",
                destination.display()
            ))
        }
    })?;
    let entries = std::fs::read_dir(source).map_err(|error| {
        CopyError::Io(format!("{} could not be read: {error}", source.display()))
    })?;
    for entry in entries {
        let entry = entry.map_err(|error| {
            CopyError::Io(format!("{} could not be read: {error}", source.display()))
        })?;
        let path = entry.path();
        let target = destination.join(entry.file_name());
        let kind = entry.file_type().map_err(|error| {
            CopyError::Io(format!("{} could not be read: {error}", path.display()))
        })?;
        if kind.is_symlink() {
            return Err(CopyError::Refused(format!(
                "{} is a symbolic link; a skill ships vendored files, not links",
                path.display()
            )));
        }
        if kind.is_dir() {
            copy_tree(&path, &target)?;
        } else if kind.is_file() {
            std::fs::copy(&path, &target).map_err(|error| {
                CopyError::Io(format!("{} could not be copied: {error}", path.display()))
            })?;
        } else {
            return Err(CopyError::Refused(format!(
                "{} is not a regular file or directory; a skill ships files",
                path.display()
            )));
        }
    }
    Ok(())
}

/// Why a package could not be copied.
///
/// The split is the exit code's: a package whose content is a link or a special
/// file is malformed and is refused (`1`); a filesystem that cannot carry out the
/// copy is the command failing to run (`2`).
enum CopyError {
    /// The package's content is refused.
    Refused(String),
    /// The filesystem could not carry out the copy.
    Io(String),
}

/// Remove a copy the install made, treating an absent copy as removed.
fn remove_copy(destination: &Path) -> std::io::Result<()> {
    match std::fs::remove_dir_all(destination) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

/// Print one active skill, or the reason the lifecycle does not offer it.
fn report_show(catalog: &Catalog, lifecycle: &Lifecycle, name: &str) -> u8 {
    let declared = catalog.show(name);
    let stage = match lifecycle.stage(name) {
        Ok(stage) => stage,
        Err(error) => {
            output::err(&format!("replen skills show: {error}\n"));
            return CANNOT_RUN;
        }
    };

    match (declared, stage) {
        (Some(skill), Some(stage)) if stage.is_active() => {
            output::out(&render_show(skill));
            OK
        }
        (Some(_), Some(stage)) => {
            output::err(&format!(
                "replen skills show: `{name}` is `{stage}`, not `active`; the lifecycle does not \
                 offer it\n"
            ));
            REFUSED
        }
        (Some(_), None) => {
            output::err(&format!(
                "replen skills show: `{name}` has no lifecycle record, so it is not active\n"
            ));
            REFUSED
        }
        (None, Some(stage)) => {
            output::err(&format!(
                "replen skills show: `{name}` is `{stage}`, not `active`, and no layer declares it; \
                 the lifecycle does not offer it\n"
            ));
            REFUSED
        }
        (None, None) => report_missing(catalog, name),
    }
}

/// Report a name no layer declares and the lifecycle has never seen.
fn report_missing(catalog: &Catalog, name: &str) -> u8 {
    // A name that is not installed may still be a name the layers declare: the
    // declaration was refused, and the operator asking about it gets the reason
    // rather than "no such skill".
    let refused: Vec<&SkillError> = catalog
        .rejected()
        .iter()
        .filter(|error| declares(error, name))
        .collect();
    if refused.is_empty() {
        output::err(&format!(
            "replen skills show: no skill named `{name}` is installed\n  `replen skills list` shows the \
             ones that are, and `replen skills validate` reports the ones that were refused\n"
        ));
        return CANNOT_RUN;
    }

    let mut text = String::new();
    for error in refused {
        let _ = writeln!(text, "replen skills show: {error}");
    }
    output::err(&text);
    REFUSED
}

/// Print the validation report, and answer whether the catalog is clean.
///
/// Kept for the module's tests: the verb now answers through
/// [`validate_workspace`], and the daemon reads the same function.
#[cfg(test)]
fn report_validate(catalog: &Catalog) -> u8 {
    let text = render_validate(catalog);
    if catalog.validate().is_ok() {
        output::out(&text);
        OK
    } else {
        output::err(&text);
        REFUSED
    }
}

/// The item that owns `subverb`, when this build cannot do it.
fn owner_of(subverb: &str) -> Option<&'static str> {
    SUBVERBS
        .iter()
        .find(|(name, _)| *name == subverb)
        .map(|(_, owner)| *owner)
}

/// Answer a verb this item did not wire, naming the item that owns it.
fn unimplemented(verb: &str, owner: &str) -> u8 {
    output::err(&format!(
        "replen skills {verb}: not implemented; writing a skill into a layer is a decision about \
         where it lives and whether it is trusted, and the catalog has no storage policy to \
         implement it against\n  it lands with {owner}, which owns promotion between layers.\n"
    ));
    CANNOT_RUN
}

/// Report a usage error and the usage text.
fn usage_error(message: &str) -> u8 {
    output::err(&format!("{message}\n\n{}", usage()));
    CANNOT_RUN
}

/// Report a catalog that could not be read at all.
fn unreadable(verb: &str, error: &SkillError) -> u8 {
    output::err(&format!("replen skills {verb}: {error}\n"));
    CANNOT_RUN
}

/// Whether a refusal came from the skill directory `name` names.
fn declares(error: &SkillError, name: &str) -> bool {
    error
        .path()
        .and_then(std::path::Path::parent)
        .and_then(std::path::Path::file_name)
        .is_some_and(|directory| directory.to_string_lossy() == name)
}

/// The `list` table: name, layer and the one-line description of every active
/// skill.
fn render_list(catalog: &Catalog, lifecycle: &Lifecycle) -> String {
    let skills = lifecycle.catalog(catalog);
    let width = skills
        .iter()
        .map(|skill| skill.name().as_str().chars().count())
        .max()
        .unwrap_or(0)
        .max("name".len());

    let mut text = format!(
        "{:<width$}  {:<LAYER_WIDTH$}  {}\n",
        "name", "layer", "description"
    );
    for skill in &skills {
        let _ = writeln!(
            text,
            "{:<width$}  {:<LAYER_WIDTH$}  {}",
            skill.name().as_str(),
            skill.layer().as_str(),
            skill.description()
        );
    }

    let _ = writeln!(
        text,
        "skills list: {} active in {}",
        skills.len(),
        read_layers(catalog)
    );
    let refused = catalog.rejected().len();
    if refused > 0 {
        let _ = writeln!(
            text,
            "skills list: {refused} refused; `replen skills validate` names each file and key"
        );
    }
    text
}

/// The `validate` report: every refusal, then one line of arithmetic.
fn render_validate(catalog: &Catalog) -> String {
    let mut text = String::new();
    for error in catalog.rejected() {
        let _ = writeln!(text, "replen skills validate: {error}");
    }

    if catalog.rejected().is_empty() {
        let _ = writeln!(
            text,
            "skills validate: {} installed in {}, every declaration valid",
            catalog.len(),
            read_layers(catalog)
        );
    } else {
        let _ = writeln!(
            text,
            "skills validate: {} installed in {}, {} refused",
            catalog.len(),
            read_layers(catalog),
            catalog.rejected().len()
        );
    }
    text
}

/// The directories a catalog read, as one line.
///
/// A catalog that read nothing says so rather than printing an empty string: an
/// absent layer is not an error, and "0 installed in no skills directory" is the
/// difference between "there are none" and "I looked nowhere".
fn read_layers(catalog: &Catalog) -> String {
    let read = catalog.layers();
    if read.is_empty() {
        return "no skills directory".to_owned();
    }
    read.iter()
        .map(|(layer, path)| format!("{layer} {}", path.display()))
        .collect::<Vec<String>>()
        .join(", ")
}

/// One skill in full: its declaration, then its instructions.
fn render_show(skill: &Skill) -> String {
    let mut text = format!("{} {}\n", skill.name(), skill.version());
    field(&mut text, "layer", skill.layer().as_str());
    field(&mut text, "manifest", skill.path().display());
    field(&mut text, "description", skill.description());
    field(&mut text, "category", skill.category());
    field(&mut text, "visibility", skill.visibility().as_str());
    field(&mut text, "activation", skill.activation().as_str());

    if !skill.triggers().is_empty() {
        field(&mut text, "triggers", skill.triggers().join("; "));
    }
    if let Some(license) = skill.license() {
        field(&mut text, "license", license);
    }
    if !skill.dependencies().is_empty() {
        let dependencies: Vec<String> = skill
            .dependencies()
            .iter()
            .map(ToString::to_string)
            .collect();
        field(&mut text, "dependencies", dependencies.join(", "));
    }
    if skill.overrides() {
        field(&mut text, "override", "true");
    }

    if let Some(python) = skill.python() {
        let purity = if python.pure() { "pure" } else { "not pure" };
        let mut value = format!("{} ({purity})", python.module());
        if !python.requirements().is_empty() {
            let _ = write!(value, ", requires {}", python.requirements().join(", "));
        }
        field(&mut text, "python", value);
    }

    for tool in skill.tools().values() {
        field(
            &mut text,
            "tool",
            format!(
                "{} -> {}: {}",
                tool.name(),
                tool.entry(),
                tool.description()
            ),
        );
    }

    for server in skill.mcp() {
        let endpoint = server
            .command()
            .or_else(|| server.url())
            .unwrap_or("no endpoint");
        let mut value = format!(
            "{} ({}) {endpoint}",
            server.name(),
            server.transport().as_str()
        );
        if !server.args().is_empty() {
            let _ = write!(value, " {}", server.args().join(" "));
        }
        field(&mut text, "mcp", value);
    }

    let permissions = skill.permissions();
    if permissions.is_empty() {
        field(&mut text, "permissions", "none declared");
    } else {
        let mut parts = Vec::new();
        if !permissions.filesystem().is_empty() {
            let grants: Vec<String> = permissions
                .filesystem()
                .iter()
                .map(ToString::to_string)
                .collect();
            parts.push(format!("filesystem: {}", grants.join(", ")));
        }
        parts.push(format!(
            "network: {}",
            if permissions.network() { "yes" } else { "no" }
        ));
        parts.push(format!(
            "subprocess: {}",
            if permissions.subprocess() {
                "yes"
            } else {
                "no"
            }
        ));
        field(&mut text, "permissions", parts.join("; "));
    }

    let _ = write!(
        text,
        "\n  instructions ({} lines, under the bound of {INSTRUCTION_LINE_BOUND}):\n",
        skill.instructions_line_count()
    );
    for line in skill.instructions().trim().lines() {
        if !line.is_empty() {
            text.push_str("    ");
            text.push_str(line);
        }
        text.push('\n');
    }
    text
}

/// One labelled line of `show`.
fn field(text: &mut String, label: &str, value: impl std::fmt::Display) {
    let _ = writeln!(text, "  {label:<LABEL_WIDTH$}  {value}");
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::path::Path;

    use replen_base::replen_testkit::TempDir;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    /// A description every generated manifest can share.
    const DESCRIPTION: &str = "Triage a failing build log and name the first actionable error.";

    /// A fresh directory for one test, removed when the test ends.
    fn temp_dir(name: &str) -> TempDir {
        match TempDir::new(name) {
            Ok(directory) => directory,
            Err(error) => panic!("the fixture directory must be creatable: {error}"),
        }
    }

    /// A manifest that validates, with the description the test chose.
    fn manifest_named(name: &str, description: &str) -> String {
        format!(
            "[skill]\n\
             name = \"{name}\"\n\
             version = \"0.1.0\"\n\
             description = \"{description}\"\n\
             category = \"build\"\n\
             visibility = \"internal\"\n\
             activation = \"manual\"\n\
             instructions = \"\"\"\n\
             Read the log and report the first actionable error.\n\
             \"\"\"\n"
        )
    }

    /// A manifest that validates with the shared description.
    fn manifest(name: &str) -> String {
        manifest_named(name, DESCRIPTION)
    }

    /// Write `<root>/<name>/SKILL.toml`.
    fn write_skill(root: &Path, name: &str, body: &str) -> TestResult {
        let directory = root.join(name);
        std::fs::create_dir_all(&directory)?;
        std::fs::write(directory.join("SKILL.toml"), body)?;
        Ok(())
    }

    /// The catalog a fixture workspace layer holds.
    ///
    /// `Layers::new()` reads no environment variable, so a test here sees
    /// exactly the directory it wrote and never this machine's global layer.
    fn catalog_of(root: &Path) -> Result<Catalog, Box<dyn std::error::Error>> {
        Ok(Catalog::load(&Layers::new().with_workspace(root))?)
    }

    /// A lifecycle rooted at `life_root` with `names` active in `root`'s catalog.
    ///
    /// The lifecycle does not read the layer: it keys by name and hashes each
    /// skill's directory, so a test may root it anywhere and still ask the
    /// question the CLI asks.
    fn activated(life_root: &Path, root: &Path, names: &[&str]) -> TestResult {
        let catalog = catalog_of(root)?;
        let mut life = Lifecycle::open(life_root)?;
        let at = Timestamp::from_millis(1_700_000_000_000);
        for name in names {
            let skill = catalog
                .show(name)
                .ok_or_else(|| format!("`{name}` must be installed"))?;
            life.observe(skill, at, Actor::User)?;
            for stage in [
                replen_base::replen_skills::Stage::Candidate,
                replen_base::replen_skills::Stage::Distilling,
                replen_base::replen_skills::Stage::Draft,
            ] {
                life.advance(name, stage, at, Actor::User)?;
            }
            life.record_test(
                name,
                replen_base::replen_skills::CleanRoom::Passed,
                at,
                Actor::User,
            )?;
            life.review(
                name,
                Approval::reviewer(Actor::Model {
                    model: String::from("reviewer"),
                }),
                None,
                at,
                Actor::User,
            )?;
            life.promote(
                skill,
                &PromotionRequest::new(Target::Project).approved(Approval::User),
                at,
                Actor::User,
            )?;
        }
        Ok(())
    }

    #[test]
    fn a_flag_the_verb_does_not_have_is_refused() {
        let Err(error) = options::parse(["--json"], crate::cli::options::JsonSupport::Unsupported)
        else {
            panic!("`list` has no JSON mode, so the flag must be refused");
        };
        assert!(error.contains("--json"), "{error}");
    }

    #[test]
    fn list_is_a_table_of_names_layers_and_descriptions() -> TestResult {
        let dir = temp_dir("skills-list");
        let root = dir.join("skills");
        write_skill(&root, "build-log-triage", &manifest("build-log-triage"))?;
        write_skill(&root, "changelog-guard", &manifest("changelog-guard"))?;
        activated(dir.path(), &root, &["build-log-triage", "changelog-guard"])?;

        let rendered = render_list(&catalog_of(&root)?, &Lifecycle::open(dir.path())?);

        assert!(rendered.starts_with("name "), "{rendered}");
        assert!(rendered.contains("build-log-triage"), "{rendered}");
        assert!(rendered.contains("changelog-guard"), "{rendered}");
        assert!(rendered.contains("workspace"), "{rendered}");
        assert!(rendered.contains(DESCRIPTION), "{rendered}");
        assert!(
            rendered.contains("skills list: 2 active in workspace"),
            "{rendered}"
        );
        assert!(!rendered.contains("refused"), "{rendered}");
        Ok(())
    }

    #[test]
    fn list_reports_only_active_skills() -> TestResult {
        let dir = temp_dir("skills-list-active");
        let root = dir.join("skills");
        write_skill(&root, "active-one", &manifest("active-one"))?;
        write_skill(&root, "unobserved", &manifest("unobserved"))?;
        activated(dir.path(), &root, &["active-one"])?;

        let rendered = render_list(&catalog_of(&root)?, &Lifecycle::open(dir.path())?);

        assert!(rendered.contains("active-one"), "{rendered}");
        assert!(
            !rendered.contains("unobserved"),
            "a skill the lifecycle has not activated is not reported:\n{rendered}"
        );
        assert!(
            rendered.contains("skills list: 1 active in workspace"),
            "{rendered}"
        );
        Ok(())
    }

    #[test]
    fn list_says_how_many_declarations_were_refused() -> TestResult {
        let dir = temp_dir("skills-list-refused");
        let root = dir.join("skills");
        write_skill(&root, "whole", &manifest("whole"))?;
        let mut broken = manifest("broken");
        broken.push_str("categry = \"build\"\n");
        write_skill(&root, "broken", &broken)?;
        activated(dir.path(), &root, &["whole"])?;

        let rendered = render_list(&catalog_of(&root)?, &Lifecycle::open(dir.path())?);

        // The malformed skill is not installed, and the line that says so is
        // the only thing that keeps its absence from reading as "no such file".
        assert!(!rendered.contains("broken "), "{rendered}");
        assert!(rendered.contains("skills list: 1 active"), "{rendered}");
        assert!(rendered.contains("1 refused"), "{rendered}");
        Ok(())
    }

    #[test]
    fn validate_exits_zero_on_a_clean_catalog() -> TestResult {
        let dir = temp_dir("skills-validate-clean");
        let root = dir.join("skills");
        write_skill(&root, "whole", &manifest("whole"))?;

        let catalog = catalog_of(&root)?;
        assert_eq!(report_validate(&catalog), OK);
        assert!(
            render_validate(&catalog).contains("every declaration valid"),
            "{}",
            render_validate(&catalog)
        );
        Ok(())
    }

    #[test]
    fn validate_names_every_refusal_with_its_file_and_key() -> TestResult {
        let dir = temp_dir("skills-validate-broken");
        let root = dir.join("skills");
        let mut typo = manifest("typo");
        typo.push_str("categry = \"build\"\n");
        write_skill(&root, "typo", &typo)?;
        let mut extra = manifest("extra");
        extra.push_str("extra = 1\n");
        write_skill(&root, "extra", &extra)?;

        let catalog = catalog_of(&root)?;
        let rendered = render_validate(&catalog);

        for name in ["typo", "extra"] {
            let path = root.join(name).join("SKILL.toml");
            assert!(rendered.contains(&path.display().to_string()), "{rendered}");
        }
        assert!(rendered.contains("`skill.categry`"), "{rendered}");
        assert!(rendered.contains("`skill.extra`"), "{rendered}");
        assert!(rendered.contains("2 refused"), "{rendered}");
        assert_eq!(report_validate(&catalog), REFUSED);
        Ok(())
    }

    #[test]
    fn show_prints_the_declaration_and_the_instructions() -> TestResult {
        let dir = temp_dir("skills-show");
        let root = dir.join("skills");
        std::fs::create_dir_all(root.join("build-log-triage"))?;
        std::fs::write(
            root.join("build-log-triage").join("build_log_triage.py"),
            "def triage(args):\n    return args\n",
        )?;
        let body = format!(
            "[skill]\n\
             name = \"build-log-triage\"\n\
             version = \"0.2.1\"\n\
             description = \"{DESCRIPTION}\"\n\
             category = \"build\"\n\
             visibility = \"public\"\n\
             activation = \"auto\"\n\
             triggers = [\"build failed\", \"triage the log\"]\n\
             license = \"MIT\"\n\
             instructions = \"\"\"\n\
             Report the first actionable error.\n\
             \n\
             Do not edit a source file to make the build pass.\n\
             \"\"\"\n\
             [python]\n\
             module = \"build_log_triage\"\n\
             pure = false\n\
             [tools.triage]\n\
             entry = \"build_log_triage:triage\"\n\
             description = \"Group build failures by target.\"\n\
             [permissions]\n\
             filesystem = [\"read:.\"]\n"
        );
        write_skill(&root, "build-log-triage", &body)?;
        activated(dir.path(), &root, &["build-log-triage"])?;

        let catalog = catalog_of(&root)?;
        let Some(skill) = catalog.show("build-log-triage") else {
            return Err("the fixture skill must install".into());
        };
        let rendered = render_show(skill);
        let manifest = root.join("build-log-triage").join("SKILL.toml");

        assert!(
            rendered.starts_with("build-log-triage 0.2.1\n"),
            "{rendered}"
        );
        assert!(rendered.contains("workspace"), "{rendered}");
        assert!(
            rendered.contains(&manifest.display().to_string()),
            "{rendered}"
        );
        assert!(rendered.contains("public"), "{rendered}");
        assert!(
            rendered.contains("build failed; triage the log"),
            "{rendered}"
        );
        assert!(rendered.contains("MIT"), "{rendered}");
        assert!(
            rendered.contains("build_log_triage (not pure)"),
            "{rendered}"
        );
        assert!(
            rendered.contains("triage -> build_log_triage:triage: Group build failures"),
            "{rendered}"
        );
        assert!(rendered.contains("filesystem: read:."), "{rendered}");
        assert!(rendered.contains("network: no"), "{rendered}");
        assert!(
            rendered.contains("instructions (3 lines, under the bound of 500)"),
            "{rendered}"
        );
        assert!(
            rendered.contains("    Report the first actionable error."),
            "{rendered}"
        );
        assert!(
            rendered.contains("    Do not edit a source file to make the build pass."),
            "{rendered}"
        );
        assert_eq!(
            report_show(&catalog, &Lifecycle::open(dir.path())?, "build-log-triage"),
            OK
        );
        Ok(())
    }

    #[test]
    fn show_of_a_skill_with_no_permissions_says_so() -> TestResult {
        let dir = temp_dir("skills-show-minimal");
        let root = dir.join("skills");
        write_skill(&root, "plain", &manifest("plain"))?;
        activated(dir.path(), &root, &["plain"])?;

        let catalog = catalog_of(&root)?;
        let Some(skill) = catalog.show("plain") else {
            return Err("the fixture skill must install".into());
        };
        let rendered = render_show(skill);
        assert!(rendered.contains("none declared"), "{rendered}");
        assert!(!rendered.contains("python"), "{rendered}");
        Ok(())
    }

    #[test]
    fn show_of_a_declared_skill_that_is_not_active_is_refused() -> TestResult {
        let dir = temp_dir("skills-show-inactive");
        let root = dir.join("skills");
        write_skill(&root, "plain", &manifest("plain"))?;

        let catalog = catalog_of(&root)?;
        let life = Lifecycle::open(dir.path())?;
        assert_eq!(report_show(&catalog, &life, "plain"), REFUSED);
        Ok(())
    }

    #[test]
    fn a_skill_in_a_non_active_stage_is_not_listed_or_shown() -> TestResult {
        let dir = temp_dir("skills-draft-stage");
        let root = dir.join("skills");
        write_skill(&root, "plain", &manifest("plain"))?;

        let catalog = catalog_of(&root)?;
        let skill = catalog
            .show("plain")
            .ok_or("the fixture skill must install")?;
        let at = Timestamp::from_millis(1_700_000_000_000);
        let mut life = Lifecycle::open(dir.path())?;
        life.observe(skill, at, Actor::User)?;
        for stage in [
            replen_base::replen_skills::Stage::Candidate,
            replen_base::replen_skills::Stage::Distilling,
            replen_base::replen_skills::Stage::Draft,
        ] {
            life.advance("plain", stage, at, Actor::User)?;
        }
        assert_eq!(
            life.stage("plain")?,
            Some(replen_base::replen_skills::Stage::Draft)
        );

        // A stage that exists and is not `active` is the arm the guard owns:
        // the unobserved test above exercises `None`, not this one.
        let rendered = render_list(&catalog, &life);
        assert!(
            !rendered.contains("plain"),
            "a draft is not listed:\n{rendered}"
        );
        assert_eq!(report_show(&catalog, &life, "plain"), REFUSED);
        Ok(())
    }

    #[test]
    fn show_of_a_refused_skill_exits_one_and_names_the_key() -> TestResult {
        let dir = temp_dir("skills-show-refused");
        let root = dir.join("skills");
        let mut broken = manifest("broken");
        broken.push_str("categry = \"build\"\n");
        write_skill(&root, "broken", &broken)?;

        let catalog = catalog_of(&root)?;
        let life = Lifecycle::open(dir.path())?;
        assert_eq!(report_show(&catalog, &life, "broken"), REFUSED);
        assert_eq!(report_show(&catalog, &life, "nowhere"), CANNOT_RUN);
        Ok(())
    }

    #[test]
    fn a_bare_show_is_a_usage_error() {
        assert_eq!(show(&[]), CANNOT_RUN);
        assert_eq!(show(&["--help".to_owned()]), OK);
    }

    #[test]
    fn install_and_remove_are_refused_rather_than_pretending() {
        // The refusal table is empty because both verbs are wired. Every row it
        // does carry still answers with its owner, so the mechanism a later
        // stub relies on is live.
        for (subverb, owner) in SUBVERBS {
            assert_eq!(owner_of(subverb), Some(*owner), "`{subverb}` has no row");
            assert_eq!(unimplemented(subverb, owner), CANNOT_RUN);
        }
        assert_eq!(owner_of("install"), None, "install is wired");
        assert_eq!(owner_of("remove"), None, "remove is wired");

        // A wired verb with no argument still refuses rather than pretending to
        // have done the work, and `--help` asks about the verb.
        assert_eq!(install(&[]), CANNOT_RUN);
        assert_eq!(remove(&[]), CANNOT_RUN);
        assert_eq!(install(&["--help".to_owned()]), OK);
        assert_eq!(remove(&["--help".to_owned()]), OK);
    }

    #[test]
    fn the_usage_renders_every_subverb_from_the_table() {
        let text = usage();

        // Both wired verbs are named as implemented, not as refusals.
        for verb in ["install <path>", "remove <name>"] {
            assert!(
                text.lines().any(|line| line.contains(verb)),
                "the usage omits `{verb}`:\n{text}"
            );
        }
        assert!(
            !text.contains("not implemented: S5.6"),
            "a wired verb is still described as unimplemented:\n{text}"
        );

        for (subverb, owner) in SUBVERBS {
            assert!(
                text.lines()
                    .any(|line| line.trim_start().starts_with(&format!("{subverb} "))),
                "the usage omits `{subverb}`:\n{text}"
            );
            assert!(
                text.contains(&format!("not implemented: {owner}")),
                "the usage does not name {owner} for `{subverb}`:\n{text}"
            );
        }

        // One rendered row per table row, and no other: a hand-written line
        // beside the rendered ones would drift the moment the table changed.
        assert_eq!(
            text.matches("not implemented:").count(),
            SUBVERBS.len(),
            "the usage has one row per subverb and no other:\n{text}"
        );
    }
}
