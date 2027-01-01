//! The options every verb shares.
//!
//! `--root` is on every verb that reads the workspace, because a check that
//! only works from the directory it was started in cannot be tested, and an
//! untested check is a sentence with an exit code bolted on. `--json` is on
//! every verb whose output a program consumes.
//!
//! A verb that does not have a `--json` mode says so by refusing the flag:
//! accepting an option and ignoring it would report a machine-readable answer
//! that is really prose.

use std::path::PathBuf;

/// What the command line contributed, for the verbs that share these options.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Options {
    /// The workspace root.
    pub root: PathBuf,
    /// Whether to write one JSON object per line.
    pub json: bool,
    /// Whether `-h` or `--help` was asked for.
    pub help: bool,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            root: std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
            json: false,
            help: false,
        }
    }
}

/// Whether a verb offers a machine-readable `--json` mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JsonSupport {
    /// The verb refuses `--json`.
    Unsupported,
    /// The verb accepts `--json`.
    Supported,
}

/// Parse the shared options.
///
/// `json` is the verb's answer to "do I have a machine-readable mode"; a flag
/// that is not on offer is an unknown option rather than a silently ignored
/// one. Anything positional is refused, because the verbs that take a
/// positional argument parse it themselves.
pub fn parse<I, S>(args: I, json: JsonSupport) -> Result<Options, String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut args = args.into_iter();
    let mut options = Options::default();

    while let Some(arg) = args.next() {
        let arg = arg.as_ref();
        match arg {
            "-h" | "--help" => options.help = true,
            "--json" if json == JsonSupport::Supported => options.json = true,
            "--root" => {
                let value = args
                    .next()
                    .ok_or_else(|| "--root needs a directory".to_owned())?;
                options.root = PathBuf::from(value.as_ref());
            }
            other if other.starts_with('-') => {
                return Err(format!("unknown option `{other}`"));
            }
            other => {
                return Err(format!("unexpected argument `{other}`"));
            }
        }
    }

    Ok(options)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_args(args: &[&str], json: JsonSupport) -> Result<Options, String> {
        parse(args.iter().copied(), json)
    }

    #[test]
    fn a_root_is_taken_from_the_command_line() -> Result<(), String> {
        let options = parse_args(&["--root", "/tmp/example"], JsonSupport::Unsupported)?;
        assert_eq!(options.root, PathBuf::from("/tmp/example"));
        assert!(!options.json);
        Ok(())
    }

    #[test]
    fn json_is_refused_where_the_verb_does_not_have_it() {
        let Err(error) = parse_args(&["--json"], JsonSupport::Unsupported) else {
            panic!("a verb without a JSON mode must refuse the flag");
        };
        assert!(error.contains("--json"), "{error}");
    }

    #[test]
    fn json_is_accepted_where_the_verb_has_it() -> Result<(), String> {
        let options = parse_args(&["--json"], JsonSupport::Supported)?;
        assert!(options.json);
        Ok(())
    }

    #[test]
    fn a_root_without_a_value_is_an_error() {
        let Err(error) = parse_args(&["--root"], JsonSupport::Unsupported) else {
            panic!("a bare --root must fail");
        };
        assert!(error.contains("needs a directory"), "{error}");
    }

    #[test]
    fn a_positional_argument_is_refused() {
        let Err(error) = parse_args(&["fixture"], JsonSupport::Unsupported) else {
            panic!("a positional argument must fail");
        };
        assert!(error.contains("unexpected argument"), "{error}");
    }
}
