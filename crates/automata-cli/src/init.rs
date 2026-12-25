//! `automata init`: create a workspace.
//!
//! # What it creates, and why only that
//!
//! A workspace is a directory with the marker directory in it (`SPEC.md`
//! section 3), and the vault inside it is the durable knowledge base
//! (ADR-0006). This verb creates both, and nothing else: no note, no index, no
//! marker file, no settings file with defaults that would then shadow the
//! compiled-in ones.
//!
//! That restraint is the point. A file this verb invented would be a file the
//! layered configuration resolver then has to layer over, and a default written
//! by `init` is a default nobody can tell from a decision. `doctor` names every
//! file that is missing and the command that fixes it; `init` creates the two
//! that no other command can.
//!
//! # It is idempotent, on purpose
//!
//! Running it twice is not an error. A workspace whose vault was partly deleted
//! is repaired by the same command that created it: a folder removed by a `rm`,
//! or a checkout that lost the empty directories because git does not store
//! them. Refusing on the second run would leave the operator with a broken
//! workspace and a command that says "already done".
//!
//! # What it never does
//!
//! It never writes inside the vault beyond the three folders, and it never
//! overwrites a note. `Vault::init` creates directories; nothing here opens a
//! note for writing.

use std::path::Path;
use std::process::ExitCode;

use automata_vault::Vault;

use crate::options;
use crate::output;

/// The usage text.
pub const USAGE: &str = "\
usage: automata init [options]

Create a workspace: the marker directory and the vault layout inside it
(`vault/public/`, `vault/internal/`, `vault/_meta/`, all under the marker).

Nothing else is created. In particular no note is written and no settings file
is invented, so every default stays visible as a default. Running the command
again repairs a workspace whose folders are missing and changes nothing else.

options:
  --root <dir>  the workspace root (default: the current directory)
  -h, --help    this text

exit codes:
  0  the workspace is there
  1  the workspace could not be created
  2  the command could not run
";

/// Run the verb and return the process exit code.
pub fn main<I, S>(args: I) -> ExitCode
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let options = match options::parse(args, false) {
        Ok(options) => options,
        Err(error) => {
            output::err(&format!("automata init: {error}\n\n{USAGE}"));
            return ExitCode::from(2);
        }
    };

    if options.help {
        output::out(USAGE);
        return ExitCode::SUCCESS;
    }

    run(&options.root)
}

/// Create the workspace and report what is there.
fn run(root: &Path) -> ExitCode {
    let workspace = root.join(automata_vault::layout::AI_DIR);
    let existed = workspace.is_dir();

    if let Err(error) = std::fs::create_dir_all(&workspace) {
        output::err(&format!(
            "automata init: cannot create {}: {error}\n",
            workspace.display()
        ));
        return ExitCode::from(1);
    }

    match automata_config::ensure_startup_for(root) {
        Ok(report) => {
            for path in &report.created {
                output::out(&format!("created {}\n", path.display()));
            }
            for path in &report.migrated {
                output::out(&format!("migrated {}\n", path.display()));
            }
        }
        Err(error) => {
            output::err(&format!(
                "automata init: config bootstrap failed: {error}\n"
            ));
            return ExitCode::from(1);
        }
    }

    let vault = match Vault::init(root) {
        Ok(vault) => vault,
        Err(error) => {
            output::err(&format!("automata init: {error}\n"));
            return ExitCode::from(1);
        }
    };

    output::out(&format!(
        "{} {}\nvault {}\n",
        if existed { "workspace" } else { "created" },
        workspace.display(),
        vault.root().display()
    ));
    for visibility in automata_vault::Visibility::ALL {
        output::out(&format!(
            "  {:<10} {}\n",
            visibility.folder(),
            vault.root().join(visibility.folder()).display()
        ));
    }
    output::out(&format!(
        "\nnext (optional):\n  automata auth set <provider> --from-env <VAR>\n  automata doctor --root {}\n  automata run \"say hi\" --provider mock --root {}\n",
        root.display(),
        root.display()
    ));

    ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_usage_names_the_three_folders() {
        for folder in ["public", "internal", "_meta"] {
            assert!(USAGE.contains(folder), "the usage omits {folder}");
        }
    }
}
