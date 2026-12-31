//! `automata auth`: add, list and remove provider credentials, and never print a
//! value.
//!
//! `list` prints one line per provider: the name, the last four characters of
//! the value and where the value came from. There is no field in
//! [`CredentialSummary`](automata_secrets::CredentialSummary) that could hold the value, and no path from this module
//! to one: `automata_secrets::auth::list` builds the summary from the secret and
//! drops the secret. The only way to print a value would be to call
//! `Resolved::expose`, which nothing here does - and a test greps every output
//! for a planted canary to prove it.
//!
//! `set` reads the value from standard input, or from the variable named by
//! `--from-env`, and never from the command line. A `--key` argument is refused
//! by name, because argv is world-readable in `/proc`: a key passed as an
//! argument is a key on every process list and in every shell history. On a
//! terminal the read turns echo off first; a pipe is read to its first line
//! ending. `remove` deletes one entry.
//!
//! Both writes go through `automata_secrets::auth`, so the credentials file is
//! created at `0600` by the library and this module never holds a value long
//! enough to write it anywhere else. ADR-0012 decides the target: a secret
//! belongs to the person, so the only file this verb touches is the user's
//! credential store, never a workspace file. When neither `AUTOMATA_HOME`
//! nor `HOME` names a directory the store has no absolute path, and every verb
//! refuses rather than read or write a `credentials.toml` in the working
//! directory.
//!
//! A provider name is the credentials file's key, so it is checked against the
//! file grammar before anything is read or written: a name the file could not
//! parse is refused, not stored and discovered on the next `list`.

use std::io::{IsTerminal as _, Read};
use std::process::{Command, ExitCode};

use automata_secrets::{
    CredentialsFile, PROVIDER_NAME_RULE, SystemKeyring, auth, valid_provider_name,
};

use crate::output;

/// The usage text.
pub const USAGE: &str = "\
usage: automata auth <verb> [options]

verbs:
  set <provider>       store a credential read from standard input; on a
                       terminal echo is off, and a pipe is read to its first
                       line ending
  list                 print every provider the credentials file holds, with
                       the last four characters and the source; never the value
  remove <provider>    delete one provider's credential
  migrate --to-keyring move credentials file entries into the OS keyring
  login <provider>     OAuth PKCE loopback or device-code login; stores the
                       access token and refresh metadata without printing them
  refresh <provider>   refresh an OAuth access token single-flight
  logout <provider>    revoke OAuth tokens and delete stored credentials

options:
  --from-env <VAR>     with `set`: read the value from the named environment
                       variable instead of standard input; the variable is
                       named in the output, its value never is
  --keyring            with `set`/`remove`: store in or remove from the OS
                       keyring instead of the 0600 credentials file
  --client-id <ID>     OAuth client id
  --authorize-url <U>  OAuth authorization endpoint
  --token-url <U>      OAuth token endpoint
  --revoke-url <U>     optional OAuth revocation endpoint
  --device-url <U>     optional RFC 8628 device authorization endpoint
  --redirect-uri <U>   loopback redirect URI (default 127.0.0.1:0/callback)
  --scope <SCOPE>      repeatable OAuth scope
  --device             use the device-code flow instead of loopback callback
  -h, --help           this text

A value is never accepted on the command line. `--key` is refused by name: argv
is world-readable in /proc, so a key passed as an argument is a key on every
process list and in every shell history.

The credentials file is $AUTOMATA_HOME/credentials.toml, falling back to
$HOME/.automata/credentials.toml. It must be mode 0600 and owned by this user; a
file with a looser mode is refused rather than read. With neither variable set
the store has no absolute path, so every verb refuses rather than use the
working directory. A provider name is the file's key: letters, digits, `_`, `-`
and `.` only.

exit codes:
  0  the verb did what it said
  1  `remove`: the provider had no entry
  2  a usage error, a refused value in argv, or the credential store cannot be
     read or written
";

/// The refusal for a value on the command line.
///
/// It never quotes the argument, because the argument is the secret. The reason
/// is spelled out: a person who does not know why the form is refused will try
/// it again.
const ARGV_REFUSAL: &str = "\
automata auth set: `--key` is refused: a value is never read from the command line.

argv is world-readable in /proc, so a key passed as an argument is a key on
every process list while this command runs and in every shell history after it.
Read the value from standard input instead, or name a variable:

    automata auth set <provider>
    automata auth set <provider> --from-env <VAR>
";

/// Where `set` reads the value from.
#[derive(Debug, PartialEq, Eq)]
enum ValueSource {
    /// Standard input, one line; echo is off when it is a terminal.
    Stdin,
    /// The named environment variable.
    Environment(String),
}

/// What `set` was asked to do.
#[derive(Debug, PartialEq, Eq)]
enum SetInvocation {
    /// Print the usage text.
    Help,
    /// Store one credential in the credentials file.
    Store {
        /// The provider name the value is filed under.
        provider: String,
        /// Where the value is read from.
        source: ValueSource,
    },
    /// Store one credential in the OS keyring.
    StoreKeyring {
        /// The provider name the value is filed under.
        provider: String,
        /// Where the value is read from.
        source: ValueSource,
    },
}

/// Run the verb and return the process exit code.
pub fn main<I, S>(args: I) -> ExitCode
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut args = args.into_iter();
    let verb = args.next().map(|arg| arg.as_ref().to_owned());
    let rest: Vec<String> = args.map(|arg| arg.as_ref().to_owned()).collect();

    match verb.as_deref() {
        Some("-h" | "--help") => {
            output::out(USAGE);
            ExitCode::SUCCESS
        }
        Some("list") => match rest.first().map(String::as_str) {
            None => list(),
            Some("-h" | "--help") => {
                output::out(USAGE);
                ExitCode::SUCCESS
            }
            Some(other) => {
                output::err(&format!(
                    "automata auth list: unexpected argument `{other}`\n\n{USAGE}"
                ));
                ExitCode::from(2)
            }
        },
        Some("set") => match parse_set(&rest) {
            Ok(SetInvocation::Help) => {
                output::out(USAGE);
                ExitCode::SUCCESS
            }
            Ok(invocation) => set(invocation),
            Err(message) => {
                output::err(&format!("{message}\n"));
                ExitCode::from(2)
            }
        },
        Some("remove") => remove(&rest),
        Some("migrate") => migrate(&rest),
        Some(verb @ ("login" | "refresh" | "logout")) => crate::oauth_cli::main(verb, &rest),
        Some(other) => {
            output::err(&format!("automata auth: unknown verb `{other}`\n\n{USAGE}"));
            ExitCode::from(2)
        }
        None => {
            output::err(&format!(
                "automata auth: a verb is required; `automata auth list`\n\n{USAGE}"
            ));
            ExitCode::from(2)
        }
    }
}

/// Parse `set`'s arguments.
///
/// Every argument is examined for `--key` before anything else, including a
/// missing provider: a person who passed the value should be told why the form
/// is refused, not that the provider is missing.
fn parse_set(args: &[String]) -> Result<SetInvocation, String> {
    for arg in args {
        if arg == "--key" || arg.starts_with("--key=") {
            return Err(ARGV_REFUSAL.to_owned());
        }
    }

    let mut provider: Option<String> = None;
    let mut source = ValueSource::Stdin;
    let mut keyring = false;
    let mut index = 0;
    while index < args.len() {
        let arg = &args[index];
        match arg.as_str() {
            "-h" | "--help" => return Ok(SetInvocation::Help),
            "--keyring" => {
                keyring = true;
                index += 1;
            }
            "--from-env" => {
                if source != ValueSource::Stdin {
                    return Err("automata auth set: --from-env may be given only once".to_owned());
                }
                let variable = match args.get(index + 1) {
                    Some(variable) if !variable.is_empty() && !variable.starts_with('-') => {
                        variable.clone()
                    }
                    _ => {
                        return Err(
                            "automata auth set: --from-env needs an environment variable name"
                                .to_owned(),
                        );
                    }
                };
                source = ValueSource::Environment(variable);
                index += 2;
            }
            _ if arg.starts_with('-') => {
                // Nothing is echoed, not even the part before `=`: a value
                // typed where an option belongs has exactly this shape, and
                // `--key` is only the name that was anticipated.
                return Err(format!(
                    "automata auth set: an unknown option was given; the options are \
                     `--from-env <VAR>`, `--keyring` and `-h, --help`\n\n{USAGE}"
                ));
            }
            _ if provider.is_none() => {
                provider = Some(arg.clone());
                index += 1;
            }
            _ => {
                // The extra token is not echoed: it is exactly where a value
                // would be, and this refusal must not put it on the terminal.
                return Err(
                    "automata auth set: unexpected extra argument; the value is read from standard \
                     input or --from-env <VAR>, never from the command line"
                        .to_owned(),
                );
            }
        }
    }

    match provider {
        Some(provider) => {
            if !valid_provider_name(&provider) {
                // The name is not echoed: a person can paste a value where
                // the provider name goes, and a refusal must not print one.
                return Err(format!(
                    "automata auth set: {PROVIDER_NAME_RULE}; a name the file cannot read back \
                     is never written\n\n{USAGE}"
                ));
            }
            if keyring {
                Ok(SetInvocation::StoreKeyring { provider, source })
            } else {
                Ok(SetInvocation::Store { provider, source })
            }
        }
        None => Err(format!(
            "automata auth set: a provider is required; `automata auth set <provider>`\n\n{USAGE}"
        )),
    }
}

/// The store, or the refusal when the platform names no configuration home.
///
/// [`CredentialsFile::default_path`] answers the bare relative
/// `credentials.toml` when neither `AUTOMATA_HOME` nor `HOME` names an
/// absolute directory. For a reader that is a harmless miss; for this verb it
/// would be the working directory, and ADR-0012 says a credential is never a
/// workspace file. So every verb that touches the store refuses a path that is
/// not absolute, and names the variables that would have given it one.
pub fn credentials_file() -> Result<CredentialsFile, String> {
    let path = CredentialsFile::default_path();
    if !path.is_absolute() {
        return Err(
            "the credentials file has no absolute path: `AUTOMATA_HOME` and `HOME` are \
             unset or relative. The store lives under `$AUTOMATA_HOME` or \
             `$HOME/.automata`, never in the working directory"
                .to_owned(),
        );
    }
    Ok(CredentialsFile::at(path))
}

/// Store one credential and print the same summary `list` prints.
fn set(invocation: SetInvocation) -> ExitCode {
    let (provider, source, keyring) = match invocation {
        SetInvocation::Store { provider, source } => (provider, source, false),
        SetInvocation::StoreKeyring { provider, source } => (provider, source, true),
        SetInvocation::Help => {
            output::out(USAGE);
            return ExitCode::SUCCESS;
        }
    };

    let result = if keyring {
        match &source {
            ValueSource::Stdin => store_keyring_from_stdin(&provider),
            ValueSource::Environment(variable) => {
                store_keyring_from_environment(&provider, variable)
            }
        }
    } else {
        let file = match credentials_file() {
            Ok(file) => file,
            Err(message) => {
                output::err(&format!("automata auth set: {message}\n"));
                return ExitCode::from(2);
            }
        };
        match &source {
            ValueSource::Stdin => store_from_stdin(&file, &provider),
            ValueSource::Environment(variable) => {
                store_from_environment(&file, &provider, variable)
            }
        }
    };

    match result {
        Ok(summary) => {
            if let ValueSource::Environment(variable) = &source {
                // The variable is named, its value never is.
                output::out(&format!(
                    "read {provider} from environment variable {variable}\n"
                ));
            }
            output::out(&format!("{summary}\n"));
            ExitCode::SUCCESS
        }
        Err(message) => {
            output::err(&format!("automata auth set: {message}\n"));
            ExitCode::from(2)
        }
    }
}

/// Read one line from standard input and store it.
///
/// A terminal gets no echo and a prompt on stderr; a pipe is read to its first
/// line ending, so a second line in the pipe cannot become part of the value.
fn store_from_stdin(
    file: &CredentialsFile,
    provider: &str,
) -> Result<auth::CredentialSummary, String> {
    let stdin = std::io::stdin();
    if !stdin.is_terminal() {
        return auth::set(file, provider, FirstLine::new(stdin.lock()))
            .map_err(|error| error.to_string());
    }

    // Fail closed: if echo cannot be turned off, the value is not read at all.
    let guard = EchoGuard::silenced()?;
    output::err(&format!(
        "enter the credential for {provider} (input is hidden): "
    ));
    let result = auth::set(file, provider, FirstLine::new(stdin.lock()));
    drop(guard);
    output::err("\n");
    result.map_err(|error| error.to_string())
}

/// Read the named variable and store it.
///
/// The buffer is wiped before it is freed. `automata_secrets::auth::set` owns and
/// zeroizes the copy it parses; this one is the caller's copy of the same
/// value, and leaving it in freed memory is the cheap version of the leak this
/// item exists to prevent.
fn store_from_environment(
    file: &CredentialsFile,
    provider: &str,
    variable: &str,
) -> Result<auth::CredentialSummary, String> {
    let value = match std::env::var_os(variable) {
        Some(value) => WipedValue(value.into_encoded_bytes()),
        None => {
            return Err(format!(
                "environment variable `{variable}` is not set; a value is never read from the \
                 command line"
            ));
        }
    };
    if value.0.is_empty() {
        return Err(format!("environment variable `{variable}` is empty"));
    }
    auth::set(file, provider, value.0.as_slice()).map_err(|error| error.to_string())
}

fn store_keyring_from_stdin(provider: &str) -> Result<auth::CredentialSummary, String> {
    let stdin = std::io::stdin();
    let keyring = SystemKeyring;
    if !stdin.is_terminal() {
        return auth::set_keyring(&keyring, "automata", provider, FirstLine::new(stdin.lock()))
            .map_err(|error| error.to_string());
    }
    let guard = EchoGuard::silenced()?;
    output::err(&format!(
        "enter the credential for {provider} (input is hidden): "
    ));
    let result = auth::set_keyring(&keyring, "automata", provider, FirstLine::new(stdin.lock()));
    drop(guard);
    output::err("\n");
    result.map_err(|error| error.to_string())
}

fn store_keyring_from_environment(
    provider: &str,
    variable: &str,
) -> Result<auth::CredentialSummary, String> {
    let value = match std::env::var_os(variable) {
        Some(value) => WipedValue(value.into_encoded_bytes()),
        None => {
            return Err(format!(
                "environment variable `{variable}` is not set; a value is never read from the \
                 command line"
            ));
        }
    };
    if value.0.is_empty() {
        return Err(format!("environment variable `{variable}` is empty"));
    }
    auth::set_keyring(&SystemKeyring, "automata", provider, value.0.as_slice())
        .map_err(|error| error.to_string())
}

/// Delete one entry, and say whether there was one.
fn remove(args: &[String]) -> ExitCode {
    let mut provider: Option<String> = None;
    let mut keyring = false;
    for arg in args {
        match arg.as_str() {
            "-h" | "--help" => {
                output::out(USAGE);
                return ExitCode::SUCCESS;
            }
            "--keyring" => keyring = true,
            _ if arg.starts_with('-') => {
                // The token is not echoed: `-sk-...` is exactly what a value
                // typed in the wrong place looks like.
                output::err(&format!(
                    "automata auth remove: an unknown option was given; `-h` prints the usage\n\n\
                     {USAGE}"
                ));
                return ExitCode::from(2);
            }
            _ if provider.is_none() => provider = Some(arg.clone()),
            _ => {
                output::err(
                    "automata auth remove: unexpected extra argument; `automata auth remove <provider>`\n",
                );
                return ExitCode::from(2);
            }
        }
    }

    let Some(provider) = provider else {
        output::err(&format!(
            "automata auth remove: a provider is required; `automata auth remove <provider>`\n\n{USAGE}"
        ));
        return ExitCode::from(2);
    };

    if keyring {
        return match auth::remove_keyring(&SystemKeyring, "automata", &provider) {
            Ok(true) => {
                output::out(&format!("removed {provider} from the OS keyring\n"));
                ExitCode::SUCCESS
            }
            Ok(false) => {
                output::out(&format!("no credential for {provider} in the OS keyring\n"));
                ExitCode::from(1)
            }
            Err(error) => {
                output::err(&format!("automata auth remove: {error}\n"));
                ExitCode::from(2)
            }
        };
    }
    let file = match credentials_file() {
        Ok(file) => file,
        Err(message) => {
            output::err(&format!("automata auth remove: {message}\n"));
            return ExitCode::from(2);
        }
    };
    match auth::remove(&file, &provider) {
        Ok(true) => {
            output::out(&format!(
                "removed {provider} from {}\n",
                file.path().display()
            ));
            ExitCode::SUCCESS
        }
        Ok(false) => {
            output::out(&format!(
                "no credential for {provider} in {}\n",
                file.path().display()
            ));
            // 1, not 0: a script asks this verb whether there was anything to
            // remove, and "there was not" is the answer.
            ExitCode::from(1)
        }
        Err(error) => {
            output::err(&format!("automata auth remove: {error}\n"));
            ExitCode::from(2)
        }
    }
}

fn migrate(args: &[String]) -> ExitCode {
    let mut to_keyring = false;
    for arg in args {
        match arg.as_str() {
            "-h" | "--help" => {
                output::out(USAGE);
                return ExitCode::SUCCESS;
            }
            "--to-keyring" => to_keyring = true,
            _ => {
                output::err("automata auth migrate: use `automata auth migrate --to-keyring`\n");
                return ExitCode::from(2);
            }
        }
    }
    if !to_keyring {
        output::err("automata auth migrate: name the destination with `--to-keyring`\n");
        return ExitCode::from(2);
    }
    let file = match credentials_file() {
        Ok(file) => file,
        Err(message) => {
            output::err(&format!("automata auth migrate: {message}\n"));
            return ExitCode::from(2);
        }
    };
    match auth::migrate_to_keyring(&file, &SystemKeyring, "automata") {
        Ok(migrated) if migrated.is_empty() => {
            output::out("no credentials to migrate\n");
            ExitCode::SUCCESS
        }
        Ok(migrated) => {
            output::out(&format!(
                "migrated {} credential(s) to the OS keyring: {}\n",
                migrated.len(),
                migrated.join(", ")
            ));
            ExitCode::SUCCESS
        }
        Err(error) => {
            output::err(&format!("automata auth migrate: {error}\n"));
            ExitCode::from(2)
        }
    }
}

/// Print every provider, and nothing else.
fn list() -> ExitCode {
    let file = match credentials_file() {
        Ok(file) => file,
        Err(message) => {
            output::err(&format!("automata auth list: {message}\n"));
            return ExitCode::from(2);
        }
    };

    let summaries = match auth::list(&file) {
        Ok(summaries) => summaries,
        Err(error) => {
            output::err(&format!(
                "automata auth list: cannot read {}: {error}\n",
                file.path().display()
            ));
            return ExitCode::from(2);
        }
    };

    if summaries.is_empty() {
        output::out(&format!(
            "no credentials in {}; provider keys may still come from the keyring or the \
             environment\n",
            file.path().display()
        ));
        return ExitCode::SUCCESS;
    }

    let mut text = String::new();
    for summary in &summaries {
        text.push_str(&summary.to_string());
        text.push('\n');
    }
    output::out(&text);
    ExitCode::SUCCESS
}

/// A reader that reports end of input at the first line ending.
///
/// `auth::set` reads its reader to the end and trims the trailing newline, so
/// ending the input at the first `\n` is how a pipe is read to its first line:
/// a second line in the pipe is not part of the value. The bytes past the
/// newline are consumed and dropped; they were never the credential.
struct FirstLine<R> {
    inner: R,
    done: bool,
}

impl<R> FirstLine<R> {
    /// Wrap a reader.
    const fn new(inner: R) -> Self {
        Self { inner, done: false }
    }
}

impl<R: Read> Read for FirstLine<R> {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        if self.done || buffer.is_empty() {
            return Ok(0);
        }
        let read = self.inner.read(buffer)?;
        if read == 0 {
            self.done = true;
            return Ok(0);
        }
        match buffer[..read].iter().position(|byte| *byte == b'\n') {
            Some(position) => {
                self.done = true;
                Ok(position + 1)
            }
            None => Ok(read),
        }
    }
}

/// The terminal's echo switch, restored when the guard drops.
///
/// `stty` rather than a terminal crate: `automata-cli` declares no terminal
/// dependency, and adding one is a plan amendment rather than an implementer's
/// decision. The child inherits this process's stdin, which is the terminal the
/// value is about to be typed on.
struct EchoGuard;

impl EchoGuard {
    /// Turn echo off, or answer why it could not.
    #[cfg(unix)]
    fn silenced() -> Result<Self, String> {
        let status = Command::new("stty")
            .arg("-echo")
            .status()
            .map_err(|error| format!("cannot run `stty -echo`: {error}"))?;
        if !status.success() {
            return Err(format!(
                "`stty -echo` failed with {status}; no value was read"
            ));
        }
        Ok(Self)
    }

    /// A platform with no portable echo switch refuses the terminal path
    /// rather than echoing the value on screen.
    #[cfg(not(unix))]
    fn silenced() -> Result<Self, String> {
        Err(
            "this platform cannot turn terminal echo off; pipe the value in or use \
             --from-env <VAR>"
                .to_owned(),
        )
    }
}

impl Drop for EchoGuard {
    fn drop(&mut self) {
        let _ = Command::new("stty").arg("echo").status();
    }
}

/// A byte buffer that is overwritten before it is freed.
struct WipedValue(Vec<u8>);

impl Drop for WipedValue {
    fn drop(&mut self) {
        self.0.fill(0);
        // A plain fill on a buffer that is about to be freed is a dead store
        // the optimiser may remove. `black_box` keeps it observable, and the
        // workspace forbids the pointer writes the alternative would need.
        std::hint::black_box(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn args(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| (*item).to_owned()).collect()
    }

    #[test]
    fn set_keyring_flag_selects_the_os_keyring() {
        assert_eq!(
            parse_set(&args(&["groq", "--keyring", "--from-env", "GROQ_API_KEY"])),
            Ok(SetInvocation::StoreKeyring {
                provider: "groq".to_owned(),
                source: ValueSource::Environment("GROQ_API_KEY".to_owned()),
            })
        );
    }

    #[test]
    fn set_defaults_to_standard_input() {
        assert_eq!(
            parse_set(&args(&["groq"])),
            Ok(SetInvocation::Store {
                provider: "groq".to_owned(),
                source: ValueSource::Stdin,
            })
        );
    }

    #[test]
    fn set_reads_the_variable_named_by_from_env() {
        assert_eq!(
            parse_set(&args(&["groq", "--from-env", "GROQ_API_KEY"])),
            Ok(SetInvocation::Store {
                provider: "groq".to_owned(),
                source: ValueSource::Environment("GROQ_API_KEY".to_owned()),
            })
        );
    }

    #[test]
    fn a_key_argument_is_refused_by_name_and_not_echoed() {
        let Err(message) = parse_set(&args(&["groq", "--key", "sk-canary-9f3c2b7d"])) else {
            panic!("a value on the command line must be refused");
        };
        assert!(
            message.contains("--key"),
            "the refusal must name the option"
        );
        assert!(message.contains("/proc"), "the refusal must name /proc");
        assert!(
            message.contains("world-readable"),
            "the refusal must say argv is world-readable"
        );
        assert!(
            message.contains("every process list"),
            "the refusal must say where the value is visible"
        );
        assert!(
            message.contains("shell history"),
            "the refusal must name the shell history"
        );
        assert!(
            !message.contains("sk-canary"),
            "the refusal echoed the value"
        );
    }

    #[test]
    fn the_equals_form_of_key_is_refused_too() {
        let Err(message) = parse_set(&args(&["groq", "--key=sk-canary-9f3c2b7d"])) else {
            panic!("a value on the command line must be refused");
        };
        assert!(message.contains("--key"));
        assert!(
            !message.contains("sk-canary"),
            "the refusal echoed the value"
        );
    }

    #[test]
    fn an_extra_positional_is_a_refusal_that_does_not_echo_it() {
        let Err(message) = parse_set(&args(&["groq", "sk-canary-9f3c2b7d"])) else {
            panic!("a bare value must be refused");
        };
        assert!(message.contains("standard input"));
        assert!(
            !message.contains("sk-canary"),
            "the refusal echoed the value"
        );
    }

    #[test]
    fn a_missing_provider_is_a_usage_error() {
        match parse_set(&args(&[])) {
            Ok(_) => panic!("a provider is required"),
            Err(message) => assert!(message.contains("provider is required")),
        }
    }

    #[test]
    fn a_provider_name_the_file_cannot_parse_is_a_usage_error() {
        match parse_set(&args(&["bad name"])) {
            Ok(_) => panic!("a name the file cannot read back must be refused"),
            Err(message) => {
                assert!(message.contains("letters, digits"), "{message}");
                assert!(
                    !message.contains("bad name"),
                    "the refusal echoed the name: {message}"
                );
            }
        }
    }

    #[test]
    fn an_unknown_option_is_refused_without_echoing_the_token() {
        // `-sk-...` is what a value typed where an option belongs looks like,
        // so the refusal must not quote it. The value here is a fixture.
        match parse_set(&args(&["groq", "-sk-canary-9f3c2b7d"])) {
            Ok(_) => panic!("an unknown option must be refused"),
            Err(message) => {
                assert!(message.contains("unknown option"), "{message}");
                assert!(
                    !message.contains("sk-canary"),
                    "the refusal echoed the token: {message}"
                );
            }
        }
    }

    #[test]
    fn from_env_may_be_given_once() {
        match parse_set(&args(&["groq", "--from-env", "ONE", "--from-env", "TWO"])) {
            Ok(_) => panic!("a second --from-env must be refused"),
            Err(message) => assert!(message.contains("only once")),
        }
    }

    #[test]
    fn the_first_line_reader_stops_at_the_line_ending() {
        let mut reader = FirstLine::new(Cursor::new(b"one\ntwo\n".as_slice()));
        let mut text = String::new();
        match reader.read_to_string(&mut text) {
            Ok(_) => {}
            Err(error) => panic!("the fixture must be readable: {error}"),
        }
        assert_eq!(text, "one\n");
    }

    #[test]
    fn the_first_line_reader_passes_input_without_a_line_ending_through() {
        let mut reader = FirstLine::new(Cursor::new(b"one".as_slice()));
        let mut text = String::new();
        match reader.read_to_string(&mut text) {
            Ok(_) => {}
            Err(error) => panic!("the fixture must be readable: {error}"),
        }
        assert_eq!(text, "one");
    }
}
