//! `replen trust`: the shell surface for the checkout decision.
//!
//! A workspace or project workflow, a skill with a `tools` section, a prompt
//! and a workspace `<marker>/lsp.toml` entry are refused until a person accepts
//! them. The TUI asks the same question as a modal; this verb is the answer for
//! a shell, and it is the command every headless refusal names.
//!
//! - `replen trust list` prints every executable artifact the checkout carries and
//!   what the record says about it.
//! - `replen trust accept <artifact>...` pins the current bytes.
//! - `replen trust decline <artifact>...` remembers a no for the current bytes.
//!
//! The record is `~/.config/replen/trust.toml`; this verb resolves it from
//! `$XDG_CONFIG_HOME`/`$HOME` and has no option that names another path. A path
//! inside the workspace is refused by the library, so a checkout cannot own the
//! decision about itself.

use std::fmt::Write as _;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::{SystemTime, UNIX_EPOCH};

use replen_base::replen_config::{
    ArtifactId, TrustError, TrustGate, default_trust_path, inventory,
};
use replen_base::replen_core::WORKSPACE_MARKER;

use crate::cli::output;

/// The usage text.
pub fn usage() -> String {
    format!("\
usage: replen trust <verb> [artifact...]

verbs:
  list                 print the checkout's artifacts and the record's answer
  accept <artifact>... pin the current bytes of each artifact
  decline <artifact>... remember a no for the current bytes

artifacts:
  workflow:<name>, skill:<name>, prompt:<name>, repl-tool:<name>
  lsp:<name>@{WORKSPACE_MARKER}/lsp.toml   a server entry in the workspace's `{WORKSPACE_MARKER}/lsp.toml`

options:
  --root <dir>         the workspace root (default: the current directory)
  -h, --help           this text
")
}

/// What the command was asked to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    /// Print the inventory and the record.
    List,
    /// Accept each artifact.
    Accept {
        /// The artifact identities.
        artifacts: Vec<String>,
    },
    /// Decline each artifact.
    Decline {
        /// The artifact identities.
        artifacts: Vec<String>,
    },
    /// Print the usage text.
    Help,
}

/// Why the command line did not parse.
#[derive(Debug, PartialEq, Eq)]
pub struct UsageError(
    /// What to tell the operator.
    pub String,
);

impl std::fmt::Display for UsageError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// The parsed invocation.
#[derive(Debug, Clone)]
pub struct Invocation {
    /// The verb.
    pub command: Command,
    /// The workspace root.
    pub root: PathBuf,
}

/// Parse the arguments after `replen trust`.
pub fn parse<I, S>(args: I) -> Result<Invocation, UsageError>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut args = args.into_iter();
    let verb = args.next().map(|arg| arg.as_ref().to_owned());
    let mut root: Option<PathBuf> = None;
    let mut positional: Vec<String> = Vec::new();
    while let Some(arg) = args.next() {
        let arg = arg.as_ref();
        match arg {
            "-h" | "--help" => {
                return Ok(Invocation {
                    command: Command::Help,
                    root: root.unwrap_or_else(current_dir),
                });
            }
            "--root" => {
                let value = args
                    .next()
                    .ok_or_else(|| UsageError("--root needs a directory".to_owned()))?;
                root = Some(PathBuf::from(value.as_ref()));
            }
            other if other.starts_with("--") => {
                return Err(UsageError(format!("unknown option `{other}`")));
            }
            other => positional.push(other.to_owned()),
        }
    }
    let command = match verb.as_deref() {
        Some("list") => {
            if !positional.is_empty() {
                return Err(UsageError(
                    "list takes no artifact; it lists what the checkout carries".to_owned(),
                ));
            }
            Command::List
        }
        Some("accept") => {
            if positional.is_empty() {
                return Err(UsageError(
                    "accept needs an artifact, for example `workflow:board`".to_owned(),
                ));
            }
            Command::Accept {
                artifacts: positional,
            }
        }
        Some("decline") => {
            if positional.is_empty() {
                return Err(UsageError(
                    "decline needs an artifact, for example `prompt:reviewer`".to_owned(),
                ));
            }
            Command::Decline {
                artifacts: positional,
            }
        }
        Some("-h" | "--help") => Command::Help,
        Some(other) => return Err(UsageError(format!("unknown verb `{other}`"))),
        None => {
            return Err(UsageError(
                "trust needs a verb: `replen trust list`, `replen trust accept <artifact>` or `replen trust \
                 decline <artifact>`"
                    .to_owned(),
            ));
        }
    };
    Ok(Invocation {
        command,
        root: root.unwrap_or_else(current_dir),
    })
}

fn current_dir() -> PathBuf {
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

/// Run the command and return the process exit code.
pub fn main<I, S>(args: I) -> ExitCode
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let invocation = match parse(args) {
        Ok(invocation) => invocation,
        Err(error) => {
            output::err(&format!("replen trust: {error}\n\n{}", usage()));
            return ExitCode::from(2);
        }
    };
    match run(&invocation) {
        Ok(text) => {
            output::out(&text);
            ExitCode::SUCCESS
        }
        Err(error) => {
            output::err(&format!("replen trust: {error}\n"));
            ExitCode::FAILURE
        }
    }
}

/// Why the verb could not answer.
#[derive(Debug)]
pub enum TrustCommandError {
    /// No global configuration directory is known.
    NoGlobal,
    /// The record or an artifact refused.
    Trust(TrustError),
    /// An artifact the request named is not in the checkout.
    Unknown {
        /// The identity that was asked for.
        artifact: String,
        /// The checkout's artifacts.
        known: Vec<String>,
    },
    /// A short id names more than one document.
    Ambiguous {
        /// The short identity that was asked for.
        artifact: String,
        /// The canonical ids to paste instead.
        known: Vec<String>,
    },
    /// A checkout skill is refused and no answer here can unlock it.
    NotAnswerable {
        /// The canonical identity.
        artifact: String,
    },
}

impl std::fmt::Display for TrustCommandError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoGlobal => f.write_str(
                "no global configuration directory is known: set HOME or REPLEN_HOME, then \
                 accept again",
            ),
            Self::Trust(error) => write!(f, "{error}"),
            Self::Unknown { artifact, known } => {
                write!(
                    f,
                    "`{artifact}` is not a checkout artifact; this workspace carries [{}]",
                    known.join(", ")
                )
            }
            Self::Ambiguous { artifact, known } => write!(
                f,
                "`{artifact}` names {} checkout artifacts; paste one of [{}]",
                known.len(),
                known.join(", ")
            ),
            Self::NotAnswerable { artifact } => write!(
                f,
                "`{artifact}` is a checkout skill with a `tools` section; replen-skills' overlay does \
                 not read this record, so it stays refused until S5.6 and cannot be accepted or \
                 declined here"
            ),
        }
    }
}

impl std::error::Error for TrustCommandError {}

impl From<TrustError> for TrustCommandError {
    fn from(error: TrustError) -> Self {
        Self::Trust(error)
    }
}

/// Run one verb, resolving the record from the environment.
pub fn run(invocation: &Invocation) -> Result<String, TrustCommandError> {
    let path = default_trust_path().ok_or(TrustCommandError::NoGlobal)?;
    run_with(invocation, &path)
}

/// Run one verb against a named record, which is what a test passes.
pub fn run_with(
    invocation: &Invocation,
    trust_path: &std::path::Path,
) -> Result<String, TrustCommandError> {
    let mut gate = TrustGate::new(&invocation.root, trust_path)?;
    match &invocation.command {
        Command::Help => Ok(usage()),
        Command::List => list(invocation, &gate),
        Command::Accept { artifacts } => decide(invocation, &mut gate, artifacts, Decision::Accept),
        Command::Decline { artifacts } => {
            decide(invocation, &mut gate, artifacts, Decision::Decline)
        }
    }
}

/// Print every artifact and the record's answer.
fn list(invocation: &Invocation, gate: &TrustGate) -> Result<String, TrustCommandError> {
    let artifacts = inventory(&invocation.root)?;
    let mut out = format!("workspace {}\n", gate.canonical_workspace());
    match gate.store().path() {
        Some(path) => {
            let _ = writeln!(out, "record    {}", path.display());
        }
        None => out.push_str("record    (none)\n"),
    }
    if let Some(ignored) = gate.ignored_store() {
        let _ = writeln!(
            out,
            "record    ignored: {} is inside the workspace",
            ignored.display()
        );
    }
    if artifacts.is_empty() {
        out.push_str("artifacts (none): this checkout contributes no executable artifact\n");
        return Ok(out);
    }
    for artifact in &artifacts {
        let state = if artifact.is_answerable() {
            gate.check(artifact).as_str()
        } else {
            "refused"
        };
        let _ = write!(
            out,
            "{:<64} {:<9} {}\n    {}  {}\n",
            artifact.id().key(),
            state,
            artifact.risk(),
            artifact.path(),
            artifact.hash()
        );
    }
    Ok(out)
}

/// Accept or decline each artifact named on the command line.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Decision {
    Accept,
    Decline,
}

fn decide(
    invocation: &Invocation,
    gate: &mut TrustGate,
    names: &[String],
    decision: Decision,
) -> Result<String, TrustCommandError> {
    let artifacts = inventory(&invocation.root)?;
    let at = timestamp();
    let mut out = String::new();
    for name in names {
        let id = ArtifactId::parse(name).map_err(TrustCommandError::Trust)?;
        let artifact = resolve(&artifacts, &id)?;
        if !artifact.is_answerable() {
            return Err(TrustCommandError::NotAnswerable {
                artifact: artifact.id().key(),
            });
        }
        let outcome = if decision == Decision::Accept {
            gate.accept(artifact, &at)
        } else {
            gate.decline(artifact, &at)
        };
        outcome?;
        let _ = writeln!(
            out,
            "{} {} ({})",
            if decision == Decision::Accept {
                "accepted"
            } else {
                "declined"
            },
            artifact.id(),
            artifact.hash()
        );
    }
    Ok(out)
}

/// Resolve an id against the checkout's artifacts.
///
/// A path-qualified id is exact. A short id is a convenience: it resolves only
/// when exactly one artifact carries that kind and name, and otherwise the
/// refusal lists the canonical ids, because guessing between two `board`
/// documents would accept the one the person did not read.
fn resolve<'a>(
    artifacts: &'a [replen_base::replen_config::Artifact],
    id: &ArtifactId,
) -> Result<&'a replen_base::replen_config::Artifact, TrustCommandError> {
    if id.path().is_some() {
        return artifacts
            .iter()
            .find(|artifact| artifact.id() == id)
            .ok_or_else(|| TrustCommandError::Unknown {
                artifact: id.key(),
                known: artifacts
                    .iter()
                    .map(|artifact| artifact.id().key())
                    .collect(),
            });
    }
    let matches: Vec<&replen_base::replen_config::Artifact> = artifacts
        .iter()
        .filter(|artifact| artifact.id().kind() == id.kind() && artifact.id().name() == id.name())
        .collect();
    match matches.as_slice() {
        [one] => Ok(one),
        [] => Err(TrustCommandError::Unknown {
            artifact: id.key(),
            known: artifacts
                .iter()
                .map(|artifact| artifact.id().key())
                .collect(),
        }),
        _ => Err(TrustCommandError::Ambiguous {
            artifact: id.short_key(),
            known: matches.iter().map(|artifact| artifact.id().key()).collect(),
        }),
    }
}

/// The record's time, as one opaque token.
///
/// The field is the caller's words; a date formatter is not worth a dependency,
/// and the pin is what the decision is about.
fn timestamp() -> String {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis());
    format!("unix-ms:{millis}")
}

#[cfg(test)]
mod tests {
    use super::*;

    use replen_base::replen_core::WORKSPACE_MARKER;
    use replen_base::replen_testkit::TempDir;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn temp(name: &str) -> TempDir {
        match TempDir::new(name) {
            Ok(directory) => directory,
            Err(error) => panic!("the fixture must be creatable: {error}"),
        }
    }

    fn write(root: &std::path::Path, relative: &str, text: &str) -> TestResult {
        let path = root.join(relative);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(path, text)?;
        Ok(())
    }

    /// The usage is what a person reads to learn what `accept` takes, so it has
    /// to name every kind `ArtifactId::parse` accepts. It omitted `lsp` after
    /// A6.20c added the workspace `<marker>/lsp.toml` entry, and the form matters:
    /// an lsp entry is accepted only by its path, in the spelling the refusal
    /// prints, so the usage prints the same pasteable form.
    #[test]
    fn the_usage_names_every_artifact_kind() {
        for kind in ["workflow", "skill", "prompt", "lsp", "repl-tool"] {
            assert!(
                usage().contains(&format!("{kind}:<name>")),
                "the usage must name `{kind}:<name>`: {}",
                usage()
            );
        }
        assert!(
            usage().contains(&format!("lsp:<name>@{WORKSPACE_MARKER}/lsp.toml")),
            "an lsp entry has no short form; the usage must print the pasteable \
             `lsp:<name>@{WORKSPACE_MARKER}/lsp.toml` the refusal prints: {}",
            usage()
        );
    }

    #[test]
    fn the_verb_parses_its_three_shapes() {
        assert_eq!(
            parse(["list"]).map(|value| value.command),
            Ok(Command::List)
        );
        assert_eq!(
            parse(["accept", "workflow:board", "prompt:reviewer"]).map(|value| value.command),
            Ok(Command::Accept {
                artifacts: vec!["workflow:board".to_owned(), "prompt:reviewer".to_owned()]
            })
        );
        assert!(parse(["accept"]).is_err());
        assert!(parse(["decline"]).is_err());
        assert!(parse(["frobnicate"]).is_err());
        assert!(parse(["list", "workflow:board"]).is_err());
    }

    #[test]
    fn an_unknown_artifact_lists_what_the_checkout_carries() -> TestResult {
        let root = temp("cli-trust-unknown");
        write(
            root.path(),
            &format!("{WORKSPACE_MARKER}/prompts/reviewer.md"),
            "# reviewer\n",
        )?;
        let invocation = Invocation {
            command: Command::Accept {
                artifacts: vec!["prompt:missing".to_owned()],
            },
            root: root.path().to_path_buf(),
        };
        let store = temp("cli-trust-unknown-store");
        let error = run_with(&invocation, &store.path().join("trust.toml"))
            .err()
            .ok_or("an unknown artifact must refuse")?;
        let rendered = error.to_string();
        assert!(rendered.contains("prompt:missing"), "{rendered}");
        assert!(rendered.contains("prompt:reviewer"), "{rendered}");
        Ok(())
    }

    #[test]
    fn accept_and_decline_write_the_record_and_list_reads_it() -> TestResult {
        let root = temp("cli-trust-decide");
        let store = temp("cli-trust-decide-store");
        write(
            root.path(),
            &format!("{WORKSPACE_MARKER}/prompts/reviewer.md"),
            "# reviewer\n",
        )?;
        write(
            root.path(),
            &format!("{WORKSPACE_MARKER}/workflows/board.toml"),
            "version = 1\nname = \"board\"\nsealed = true\nentry = \"run\"\n\
             [nodes.run]\nkind = \"script\"\ncommand = \"dispatch.py start {id}\"\n\
             on_enter = [{ command = \"dispatch.py start {id}\", output = \"start\" }]\n\
             [[edges]]\nfrom = \"run\"\nto = \"run\"\nname = \"always\"\n",
        )?;
        let trust = store.path().join("trust.toml");
        let root_path = root.path().to_path_buf();

        let list = run_with(
            &Invocation {
                command: Command::List,
                root: root_path.clone(),
            },
            &trust,
        )?;
        assert!(list.contains("workflow:board"), "{list}");
        assert!(list.contains("prompt:reviewer"), "{list}");
        assert!(list.contains("pending"), "{list}");

        let accepted = run_with(
            &Invocation {
                command: Command::Accept {
                    artifacts: vec!["workflow:board".to_owned()],
                },
                root: root_path.clone(),
            },
            &trust,
        )?;
        assert!(accepted.contains("accepted workflow:board"), "{accepted}");
        let declined = run_with(
            &Invocation {
                command: Command::Decline {
                    artifacts: vec!["prompt:reviewer".to_owned()],
                },
                root: root_path.clone(),
            },
            &trust,
        )?;
        assert!(declined.contains("declined prompt:reviewer"), "{declined}");

        let list = run_with(
            &Invocation {
                command: Command::List,
                root: root_path.clone(),
            },
            &trust,
        )?;
        assert!(
            list.contains("workflow:board") && list.contains("accepted"),
            "{list}"
        );
        assert!(
            list.contains("prompt:reviewer") && list.contains("declined"),
            "{list}"
        );

        // The record is keyed by the canonical workspace path, and the file is
        // the global layer's, outside the checkout.
        let store = replen_base::replen_config::TrustStore::load(&trust)?;
        let canonical = replen_base::replen_config::canonical_workspace(&root_path)?;
        assert!(
            store.workspace(&canonical).is_some(),
            "the record is keyed by the workspace"
        );
        assert!(trust.is_file(), "the record was written");

        // Accepting through a record inside the workspace is refused: the
        // checkout never owns the decision about itself.
        let inside = root.path().join(WORKSPACE_MARKER).join("trust.toml");
        let error = run_with(
            &Invocation {
                command: Command::Accept {
                    artifacts: vec!["workflow:board".to_owned()],
                },
                root: root_path,
            },
            &inside,
        )
        .err()
        .ok_or("a record inside the workspace must be refused")?;
        assert!(
            error.to_string().contains("inside the workspace"),
            "{error}"
        );
        assert!(!inside.is_file(), "the refused write left no file");
        Ok(())
    }

    #[test]
    fn shadowed_names_are_accepted_by_their_canonical_paths() -> TestResult {
        let root = temp("cli-trust-shadowed");
        let store = temp("cli-trust-shadowed-store");
        write(
            root.path(),
            &format!("{WORKSPACE_MARKER}/workflows/board.toml"),
            "version = 1\nname = \"board\"\nsealed = true\nentry = \"run\"\n\
             [nodes.run]\nkind = \"script\"\ncommand = \"dispatch.py start {id}\"\n\
             on_enter = [{ command = \"dispatch.py start {id}\", output = \"start\" }]\n",
        )?;
        write(
            root.path(),
            &format!("{WORKSPACE_MARKER}/projects/demo/workflows/board.toml"),
            "version = 1\nname = \"board\"\nsealed = true\nentry = \"run\"\n\
             [nodes.run]\nkind = \"script\"\ncommand = \"dispatch.py status\"\n\
             on_enter = [{ command = \"dispatch.py status\", output = \"status\" }]\n",
        )?;
        let trust = store.path().join("trust.toml");
        let root_path = root.path().to_path_buf();
        let workspace_id = format!("workflow:board@{WORKSPACE_MARKER}/workflows/board.toml");
        let project_id =
            format!("workflow:board@{WORKSPACE_MARKER}/projects/demo/workflows/board.toml");

        let list = run_with(
            &Invocation {
                command: Command::List,
                root: root_path.clone(),
            },
            &trust,
        )?;
        assert_eq!(list.matches("workflow:board@").count(), 2, "{list}");
        assert!(list.contains(&workspace_id), "{list}");
        assert!(list.contains(&project_id), "{list}");

        // A short name is ambiguous between two documents and refuses with
        // both canonical ids; it never guesses.
        let error = run_with(
            &Invocation {
                command: Command::Accept {
                    artifacts: vec!["workflow:board".to_owned()],
                },
                root: root_path.clone(),
            },
            &trust,
        )
        .err()
        .ok_or("a shadowed short id must refuse")?;
        assert!(
            matches!(error, TrustCommandError::Ambiguous { .. }),
            "{error}"
        );
        assert!(error.to_string().contains(&workspace_id), "{error}");
        assert!(error.to_string().contains(&project_id), "{error}");

        run_with(
            &Invocation {
                command: Command::Accept {
                    artifacts: vec![workspace_id.clone()],
                },
                root: root_path.clone(),
            },
            &trust,
        )?;
        let list = run_with(
            &Invocation {
                command: Command::List,
                root: root_path.clone(),
            },
            &trust,
        )?;
        let workspace_line = list
            .lines()
            .find(|line| line.contains(&workspace_id))
            .ok_or("the workspace row")?;
        let project_line = list
            .lines()
            .find(|line| line.contains(&project_id))
            .ok_or("the project row")?;
        assert!(workspace_line.contains("accepted"), "{workspace_line}");
        assert!(project_line.contains("pending"), "{project_line}");

        run_with(
            &Invocation {
                command: Command::Accept {
                    artifacts: vec![project_id.clone()],
                },
                root: root_path,
            },
            &trust,
        )?;
        let store = replen_base::replen_config::TrustStore::load(&trust)?;
        let canonical = replen_base::replen_config::canonical_workspace(root.path())?;
        assert_eq!(
            store.workspace(&canonical).ok_or("record")?.accepted.len(),
            2,
            "both shadowed documents are their own entry"
        );
        Ok(())
    }

    #[test]
    fn a_tool_skill_is_listed_refused_and_cannot_be_accepted() -> TestResult {
        let root = temp("cli-trust-skill");
        let store = temp("cli-trust-skill-store");
        write(
            root.path(),
            &format!("{WORKSPACE_MARKER}/skills/pdf-tools/SKILL.toml"),
            "[skill]\nname = \"pdf-tools\"\nversion = \"1.0.0\"\n\
             description = \"Read PDFs.\"\n\n[python]\nrequires = []\n\n\
             [tools.extract]\nentry = \"module:extract\"\ndescription = \"Extract.\"\n",
        )?;
        let trust = store.path().join("trust.toml");
        let root_path = root.path().to_path_buf();
        let id = format!("skill:pdf-tools@{WORKSPACE_MARKER}/skills/pdf-tools/SKILL.toml");
        let list = run_with(
            &Invocation {
                command: Command::List,
                root: root_path.clone(),
            },
            &trust,
        )?;
        assert!(list.contains(&id), "{list}");
        assert!(list.contains("refused"), "{list}");
        assert!(list.contains("S5.6"), "{list}");

        for command in [
            Command::Accept {
                artifacts: vec![id.clone()],
            },
            Command::Decline {
                artifacts: vec![id],
            },
        ] {
            let error = run_with(
                &Invocation {
                    command,
                    root: root_path.clone(),
                },
                &trust,
            )
            .err()
            .ok_or("a tool skill is not an answerable artifact")?;
            assert!(
                matches!(error, TrustCommandError::NotAnswerable { .. }),
                "{error}"
            );
            assert!(error.to_string().contains("S5.6"), "{error}");
        }
        assert!(!trust.exists(), "a refused decision writes no record");
        Ok(())
    }
}
