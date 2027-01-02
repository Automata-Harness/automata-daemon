//! The credential store as the protocol sees it: list and set, never a value.
//!
//! `credential.list` and `credential.set` are answered by `replen_base::replen_secrets::auth`,
//! the same functions `replen auth list` and `replen auth set` call. There is no
//! second reader and no second writer here: the daemon resolves the store's
//! path from the global layer and hands the value to `auth::set`, which owns
//! the `0600` write. A value does not travel back: `CredentialSetResult` has a
//! provider and a tail and no member a value could occupy.
//!
//! # The store has no workspace path
//!
//! `CredentialsFile::default_path` answers a bare relative `credentials.toml`
//! when neither `REPLEN_HOME` nor `HOME` names a directory. For a reader
//! that is a harmless miss; for a writer it is the working directory, and
//! ADR-0012 says a credential is never a workspace file. So a write (and a list,
//! which reads the same path) refuses a path that is not absolute rather than
//! create it in the checkout. The CLI keeps the same rule; this copy is the
//! daemon's because the CLI's helper is private to the binary.
//!
//! # The refusals are the broker's
//!
//! An unknown provider, a file whose mode grants more than `0600`, another
//! owner, an unreadable or malformed file are `SecretError` values. The daemon
//! renders `SecretError`'s own `Display` and keeps its stable code in
//! `details.reason`; the TUI draws that sentence unchanged and does not invent
//! one. The only exception is the relative-path refusal above, which the CLI and
//! this module share with the same words.

use replen_base::replen_proto::error::{Code, Refusal};
use replen_base::replen_proto::method::{
    CredentialListResult, CredentialRemove, CredentialRemoveResult, CredentialSet,
    CredentialSetResult, CredentialView, KeySource,
};
use replen_base::replen_secrets::{Broker, CredentialsFile, SecretError, Source, auth};

/// List every provider the store holds.
///
/// # Errors
///
/// Returns the relative-path refusal when the store has no absolute path, and
/// the broker's own `SecretError` when the file cannot be read.
pub fn list(broker: &Broker) -> Result<CredentialListResult, Refusal> {
    let file = credential_file(broker)?;
    let summaries = auth::list(file).map_err(|error| refuse(&error))?;
    Ok(CredentialListResult {
        credentials: summaries
            .iter()
            .map(|summary| CredentialView {
                provider: summary.provider().to_owned(),
                last_four: summary.tail().to_string(),
                source: source(summary.source()),
            })
            .collect(),
        file: file.path().display().to_string(),
    })
}

/// Store one provider's value and return only its provider and tail.
///
/// # Errors
///
/// Returns the relative-path refusal when the store has no absolute path, and
/// the broker's own `SecretError` for an invalid provider, an empty value, a
/// file whose mode or owner is wrong, or a write the file refuses.
pub fn set(broker: &Broker, params: CredentialSet) -> Result<CredentialSetResult, Refusal> {
    let file = credential_file(broker)?;
    // The value is moved into a byte buffer so it can be wiped after the write
    // reads it: `auth::set` owns and zeroizes its own copy, this is the
    // caller's, and leaving it in freed memory is the cheap version of the leak
    // this method exists to prevent.
    let mut bytes = params.value.into_bytes();
    let outcome = auth::set(file, &params.provider, bytes.as_slice());
    bytes.fill(0);
    std::hint::black_box(&bytes);
    let summary = outcome.map_err(|error| refuse(&error))?;
    Ok(CredentialSetResult {
        provider: summary.provider().to_owned(),
        last_four: summary.tail().to_string(),
    })
}

/// Delete one provider's entry and say whether the store held it.
///
/// The same `replen_base::replen_secrets::auth::remove` `replen auth remove` calls, so a removal in
/// the TUI and a removal from the shell edit the same file the same way. The
/// answer names the provider and the file and nothing else: a removal has no
/// value to echo.
///
/// # Errors
///
/// Returns the relative-path refusal when the store has no absolute path, and
/// the broker's own `SecretError` for an invalid provider name, a file whose
/// mode or owner is wrong, or a write the file refuses.
pub fn remove(
    broker: &Broker,
    params: CredentialRemove,
) -> Result<CredentialRemoveResult, Refusal> {
    let file = credential_file(broker)?;
    let removed = auth::remove(file, &params.provider).map_err(|error| refuse(&error))?;
    Ok(CredentialRemoveResult {
        provider: params.provider,
        removed,
        file: file.path().display().to_string(),
    })
}

/// The store, or the refusal when the platform names no configuration home.
fn credential_file(broker: &Broker) -> Result<&CredentialsFile, Refusal> {
    let file = broker.file();
    if !file.path().is_absolute() {
        return Err(relative_path_refusal());
    }
    Ok(file)
}

/// The one sentence the CLI and the daemon both give a relative store.
fn relative_path_refusal() -> Refusal {
    Refusal::new(
        Code::ToolFailed,
        "the credentials file has no absolute path: `REPLEN_HOME` and `HOME` are \
         unset or relative. The store lives under `$REPLEN_HOME` or \
         `$HOME/.replen`, never in the working directory",
    )
}

/// The wire source for a resolver source. The path is deliberately dropped: the
/// answer says *which* of the three places, not where on disk.
fn source(source: &Source) -> KeySource {
    match source {
        Source::Keyring => KeySource::Keyring,
        Source::File { .. } => KeySource::CredentialsFile,
        Source::Environment { variable } => KeySource::Environment {
            variable: variable.clone(),
        },
    }
}

/// A broker refusal in the protocol's words.
///
/// The message is `SecretError`'s own `Display`, which names the provider, the
/// path, the mode, the owner or the line and never the value. The stable
/// `secret.*` code goes in `details.reason` so a client can branch on it
/// without reading prose.
fn refuse(error: &SecretError) -> Refusal {
    let code = match &error {
        SecretError::InvalidProvider | SecretError::Empty { .. } => Code::InvalidParams,
        _ => Code::ToolFailed,
    };
    Refusal::new(code, error.to_string()).with_details(
        replen_base::replen_proto::serde_json::json!({
            "reason": error.code(),
        }),
    )
}

#[cfg(test)]
mod tests {
    use std::error::Error;
    use std::fs;
    use std::os::unix::fs::PermissionsExt as _;

    use replen_base::replen_proto::error::Code as RefusalCode;

    use super::*;

    /// A canary long enough to be a real value and distinctive enough that a
    /// frame carrying any fragment of it is a failure.
    const CANARY: &str = "sk-canary-0123456789abcdef";

    fn broker_at(path: &std::path::Path) -> Broker {
        Broker::new().with_file(CredentialsFile::at(path))
    }

    fn write_private(path: &std::path::Path, body: &str) -> Result<(), Box<dyn Error>> {
        fs::write(path, body)?;
        set_mode(path, 0o600)
    }

    fn set_mode(path: &std::path::Path, mode: u32) -> Result<(), Box<dyn Error>> {
        let mut permissions = fs::metadata(path)?.permissions();
        permissions.set_mode(mode);
        fs::set_permissions(path, permissions)?;
        Ok(())
    }

    /// The value must appear in no rendering of an answer. A failure names the
    /// rendering, never the rendered value.
    fn assert_no_value(json: String, debug: String) -> Result<(), Box<dyn Error>> {
        for (rendering, rendered) in [("JSON", json), ("Debug", debug)] {
            assert!(
                !rendered.contains(CANARY),
                "the value reached the answer's {rendering} rendering"
            );
            assert!(
                !rendered.contains("sk-canary"),
                "a fragment of the value reached the answer's {rendering} rendering"
            );
        }
        Ok(())
    }

    #[test]
    fn a_credential_set_through_the_daemon_lists_with_provider_tail_and_source()
    -> Result<(), Box<dyn Error>> {
        let directory = replen_base::replen_testkit::TempDir::new("daemon-credential-roundtrip")?;
        let path = directory.join("credentials.toml");
        let broker = broker_at(&path);

        let written = set(
            &broker,
            CredentialSet {
                provider: "synthetic".to_owned(),
                value: CANARY.to_owned(),
            },
        )?;
        assert_eq!(written.provider, "synthetic");
        assert_eq!(written.last_four, "****cdef", "the tail is the last four");
        assert_no_value(
            replen_base::replen_proto::serde_json::to_string(&written)?,
            format!("{written:?}"),
        )?;

        let listed = list(&broker)?;
        assert_eq!(listed.credentials.len(), 1, "{listed:?}");
        assert_eq!(listed.credentials[0].provider, "synthetic");
        assert_eq!(listed.credentials[0].last_four, "****cdef");
        assert_eq!(listed.credentials[0].source, KeySource::CredentialsFile);
        assert_no_value(
            replen_base::replen_proto::serde_json::to_string(&listed)?,
            format!("{listed:?}"),
        )?;

        // The shared broker wrote the file at `0600`, the same as `replen auth`.
        assert_eq!(fs::metadata(&path)?.permissions().mode() & 0o777, 0o600);
        Ok(())
    }

    #[test]
    fn a_provider_name_the_file_cannot_parse_is_refused_with_the_brokers_message()
    -> Result<(), Box<dyn Error>> {
        let directory = replen_base::replen_testkit::TempDir::new("daemon-credential-name")?;
        let path = directory.join("credentials.toml");
        let refusal = set(
            &broker_at(&path),
            CredentialSet {
                provider: "bad name".to_owned(),
                value: CANARY.to_owned(),
            },
        )
        .err()
        .ok_or("an invalid provider name was accepted")?;
        assert_eq!(refusal.code, RefusalCode::InvalidParams);
        assert!(
            refusal.message.contains("letters, digits"),
            "the refusal was not the broker's: {}",
            refusal.message
        );
        assert!(
            !refusal.message.contains(CANARY),
            "the refusal echoed the value"
        );
        assert!(!path.exists(), "a refused name created the store");
        Ok(())
    }

    #[test]
    fn a_store_whose_mode_is_not_0600_is_refused_with_its_own_message() -> Result<(), Box<dyn Error>>
    {
        let directory = replen_base::replen_testkit::TempDir::new("daemon-credential-mode")?;
        let path = directory.join("credentials.toml");
        write_private(&path, &format!("synthetic = \"{CANARY}\"\n"))?;
        set_mode(&path, 0o644)?;

        let refusal = set(
            &broker_at(&path),
            CredentialSet {
                provider: "other".to_owned(),
                value: "another-value".to_owned(),
            },
        )
        .err()
        .ok_or("a loose-mode store was written")?;
        assert_eq!(refusal.code, RefusalCode::ToolFailed);
        assert!(
            refusal.message.contains("mode 0644") && refusal.message.contains("0600"),
            "the refusal must be the broker's mode sentence: {}",
            refusal.message
        );
        let rendered = replen_base::replen_proto::serde_json::to_string(&refusal)?;
        assert!(
            !rendered.contains(CANARY),
            "the refusal carried the stored value"
        );
        assert_eq!(fs::metadata(&path)?.permissions().mode() & 0o777, 0o644);
        Ok(())
    }

    #[test]
    fn a_store_with_no_absolute_path_is_refused_rather_than_written_in_the_checkout()
    -> Result<(), Box<dyn Error>> {
        let broker = broker_at(std::path::Path::new("credentials.toml"));
        let refusal = set(
            &broker,
            CredentialSet {
                provider: "synthetic".to_owned(),
                value: CANARY.to_owned(),
            },
        )
        .err()
        .ok_or("a relative store was written")?;
        assert!(
            refusal.message.contains("no absolute path"),
            "the refusal must name the missing global layer: {}",
            refusal.message
        );
        Ok(())
    }

    #[test]
    fn listing_refuses_the_same_relative_path() -> Result<(), Box<dyn Error>> {
        let broker = broker_at(std::path::Path::new("credentials.toml"));
        let refusal = list(&broker).err().ok_or("a relative store was listed")?;
        assert!(refusal.message.contains("no absolute path"));
        Ok(())
    }

    #[test]
    fn a_credential_remove_deletes_the_entry_and_names_the_file_it_edited()
    -> Result<(), Box<dyn Error>> {
        let directory = replen_base::replen_testkit::TempDir::new("daemon-credential-remove")?;
        let path = directory.join("credentials.toml");
        let broker = broker_at(&path);
        set(
            &broker,
            CredentialSet {
                provider: "synthetic".to_owned(),
                value: CANARY.to_owned(),
            },
        )?;

        let removed = remove(
            &broker,
            CredentialRemove {
                provider: "synthetic".to_owned(),
            },
        )?;
        assert_eq!(removed.provider, "synthetic");
        assert!(removed.removed, "the entry was present");
        assert_eq!(
            removed.file,
            path.display().to_string(),
            "the answer names the file the removal edited"
        );
        assert!(
            !replen_base::replen_proto::serde_json::to_string(&removed)?.contains(CANARY),
            "the remove answer carried a value"
        );
        assert!(
            list(&broker)?.credentials.is_empty(),
            "the removal left the entry behind"
        );

        let again = remove(
            &broker,
            CredentialRemove {
                provider: "synthetic".to_owned(),
            },
        )?;
        assert!(
            !again.removed,
            "a second removal says there was nothing to remove"
        );
        Ok(())
    }

    #[test]
    fn a_credential_remove_with_no_absolute_store_is_refused_rather_than_touching_the_checkout()
    -> Result<(), Box<dyn Error>> {
        let broker = broker_at(std::path::Path::new("credentials.toml"));
        let refusal = remove(
            &broker,
            CredentialRemove {
                provider: "synthetic".to_owned(),
            },
        )
        .err()
        .ok_or("a relative store was removed from")?;
        assert!(
            refusal.message.contains("no absolute path"),
            "the refusal must name the missing global layer: {}",
            refusal.message
        );
        Ok(())
    }

    #[test]
    fn the_credential_protocol_methods_round_trip_over_the_socket() -> Result<(), Box<dyn Error>> {
        use std::sync::Arc;

        use replen_base::replen_proto::method::{
            CredentialList, CredentialRemove, CredentialSet, Method,
        };
        use replen_base::replen_proto::server::Backend;

        use crate::server::test_support::{connect, hello, listen, scratch, socket_in};

        let directory = scratch("credential-socket")?;
        let store = directory.path().join("credentials.toml");
        let broker = Broker::new().with_file(CredentialsFile::at(&store));
        let backend: Arc<dyn Backend> = Arc::new(
            crate::server::turn::Registry::with_layers(
                Arc::new(crate::server::test_support::NoKernels),
                directory.path(),
                replen_base::replen_config::Layers::new(),
            )
            .with_secrets(broker),
        );
        let socket = socket_in(directory.path());
        let acceptor = listen(&socket, backend, 1)?;
        let mut client = connect(&socket)?;
        hello(&mut client)?;

        let empty: replen_base::replen_proto::method::CredentialListResult =
            client.call(Method::CredentialList, &CredentialList {})?;
        assert!(empty.credentials.is_empty(), "{empty:?}");

        let written: replen_base::replen_proto::method::CredentialSetResult = client.call(
            Method::CredentialSet,
            &CredentialSet {
                provider: "synthetic".to_owned(),
                value: CANARY.to_owned(),
            },
        )?;
        assert_eq!(written.provider, "synthetic");
        assert_eq!(written.last_four, "****cdef");

        let listed: replen_base::replen_proto::method::CredentialListResult =
            client.call(Method::CredentialList, &CredentialList {})?;
        assert_eq!(listed.credentials.len(), 1);
        assert_eq!(listed.credentials[0].provider, "synthetic");
        assert_eq!(listed.credentials[0].last_four, "****cdef");
        let answer = replen_base::replen_proto::serde_json::to_string(&listed)?;
        assert!(
            !answer.contains(CANARY) && !answer.contains("sk-canary"),
            "the value reached the list answer: {answer}"
        );
        assert_eq!(listed.file, store.display().to_string());

        let removed: replen_base::replen_proto::method::CredentialRemoveResult = client.call(
            Method::CredentialRemove,
            &CredentialRemove {
                provider: "synthetic".to_owned(),
            },
        )?;
        assert_eq!(removed.provider, "synthetic");
        assert!(removed.removed);
        assert_eq!(removed.file, store.display().to_string());
        let after: replen_base::replen_proto::method::CredentialListResult =
            client.call(Method::CredentialList, &CredentialList {})?;
        assert!(after.credentials.is_empty(), "{after:?}");
        acceptor.join().map_err(|_| "the accept thread panicked")?;
        Ok(())
    }
}
