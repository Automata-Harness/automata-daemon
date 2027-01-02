//! Whether a provider's key is present, from the tree's one resolver.
//!
//! `budget.get` reports a [`KeyPresence`] for every provider in the catalogue.
//! The answer is resolved here, by [`replen_base::replen_secrets::Broker`] - the same reader
//! `replen run` uses - and never by a second reader in this crate or in the
//! client. The client renders the answer; it does not probe a file.
//!
//! # The answer is presence
//!
//! A value does not travel on this method. That is a rule the daemon keeps, and
//! not a shape the type forbids: [`KeyPresence::Unknown`]'s `reason` is a
//! `String`, and a daemon that put a key in it would compile. What keeps the
//! value out is [`SecretError`]'s `Display`: it renders the provider, the path,
//! the mode, the owner and the line number, and never the value.
//! `Resolved::expose` is never called on this path, so the value reaches no
//! frame, an event or a log. The line is held by tests, not by the type:
//! `a_locked_store_is_unknown_with_a_reason_not_absent` plants a canary in a
//! refused credentials file and asserts it reaches neither the answer's JSON
//! nor its `Debug`, and `redaction_covers_all_paths` in
//! `replen-base/src/replen-secrets/tests/canary.rs` proves the `Display` half.
//!
//! # Absence and refusal are different answers
//!
//! [`SecretError::Missing`] is the resolver saying every source answered "not
//! here": that is [`KeyPresence::Absent`]. Every other refusal - a loose file
//! mode, a foreign owner, an unreadable or malformed file, an empty value - is
//! [`KeyPresence::Unknown`], because absence was not proved and an operator must
//! not be told to add a key that exists.
//!
//! An unavailable keyring is *not* a refusal in `replen-secrets`: the crate treats
//! it as "this source cannot be asked, move on", and the credentials file is the
//! documented fallback. So a miss with no keyring backend compiled in is still
//! `Absent`; it is the file and the declared environment variable that decide.

use replen_base::replen_proto::method::{KeyPresence, KeySource};
use replen_base::replen_secrets::{Broker, SecretError, Source};

/// Resolve `provider` through `broker` and answer presence only.
#[cfg(test)]
pub fn presence(broker: &Broker, provider: &str) -> KeyPresence {
    presence_with_entry(broker, provider, None)
}

/// Resolve presence using the provider catalogue's declared env/keyring
/// reference, never deriving an environment variable from the provider name.
pub fn presence_with_entry(
    broker: &Broker,
    provider: &str,
    entry: Option<&replen_base::replen_config::ProviderEntry>,
) -> KeyPresence {
    let secret_entry = crate::cli::credential_entry(provider, entry);
    match broker.resolve(&secret_entry) {
        Ok(resolved) => KeyPresence::Present {
            source: source(resolved.source()),
        },
        Err(SecretError::Missing { .. }) => KeyPresence::Absent,
        Err(error) => KeyPresence::Unknown {
            reason: error.to_string(),
        },
    }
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

#[cfg(test)]
mod tests {
    use std::error::Error;
    use std::io::Write as _;
    use std::os::unix::fs::PermissionsExt as _;

    use replen_base::replen_secrets::{CredentialsFile, Keyring, KeyringOutcome, Secret};

    use super::*;

    /// A canary that is long enough to be registered by the redaction filter and
    /// that no frame, event or log may ever carry.
    const CANARY: &str = "sk-canary-0123456789abcdef0123456789abcdef";

    /// A broker reading one fixture file, with no keyring backend and no
    /// environment.
    fn broker_at(path: &std::path::Path) -> Broker {
        Broker::new().with_file(CredentialsFile::at(path))
    }

    /// Write a credentials file at `0600`; `body` is the raw text.
    fn write_private(path: &std::path::Path, body: &str) -> Result<(), Box<dyn Error>> {
        let mut file = std::fs::File::create(path)?;
        file.write_all(body.as_bytes())?;
        set_mode(path, 0o600)
    }

    /// Set a file's mode.
    fn set_mode(path: &std::path::Path, mode: u32) -> Result<(), Box<dyn Error>> {
        let mut permissions = std::fs::metadata(path)?.permissions();
        permissions.set_mode(mode);
        std::fs::set_permissions(path, permissions)?;
        Ok(())
    }

    /// The value must not ride the answer: not in the type, its `Debug`, or the
    /// JSON that goes on the wire. A failure names the rendering that leaked,
    /// never the rendered value: the canary is not printed even in a failure
    /// message.
    fn assert_no_value(presence: &KeyPresence) -> Result<(), Box<dyn Error>> {
        let json = replen_base::replen_proto::serde_json::to_string(presence)?;
        let debug = format!("{presence:?}");
        for (rendering, rendered) in [("JSON", json), ("Debug", debug)] {
            assert!(
                !rendered.contains(CANARY),
                "the key's value reached the answer's {rendering} rendering"
            );
            for fragment in ["sk-canary", "0123456789abcdef"] {
                assert!(
                    !rendered.contains(fragment),
                    "a fragment of the key reached the answer's {rendering} rendering"
                );
            }
        }
        Ok(())
    }

    #[test]
    fn a_stored_key_is_present_and_names_the_file() -> Result<(), Box<dyn Error>> {
        let directory = replen_base::replen_testkit::TempDir::new("key-presence-present")?;
        let path = directory.join("credentials.toml");
        write_private(&path, &format!("synthetic = \"{CANARY}\"\n"))?;

        let answer = presence(&broker_at(&path), "synthetic");
        assert_eq!(
            answer,
            KeyPresence::Present {
                source: KeySource::CredentialsFile
            }
        );
        assert_no_value(&answer)
    }

    #[test]
    fn a_provider_with_no_source_is_absent() -> Result<(), Box<dyn Error>> {
        let directory = replen_base::replen_testkit::TempDir::new("key-presence-absent")?;
        let path = directory.join("credentials.toml");
        write_private(&path, "other = \"some-other-key\"\n")?;

        assert_eq!(
            presence(&broker_at(&path), "synthetic"),
            KeyPresence::Absent
        );
        Ok(())
    }

    #[test]
    fn a_file_with_no_credentials_is_absent() -> Result<(), Box<dyn Error>> {
        let directory = replen_base::replen_testkit::TempDir::new("key-presence-no-file")?;
        let path = directory.join("credentials.toml");

        assert_eq!(
            presence(&broker_at(&path), "synthetic"),
            KeyPresence::Absent
        );
        Ok(())
    }

    #[test]
    fn a_locked_store_is_unknown_with_a_reason_not_absent() -> Result<(), Box<dyn Error>> {
        let directory = replen_base::replen_testkit::TempDir::new("key-presence-locked")?;
        let path = directory.join("credentials.toml");
        write_private(&path, &format!("synthetic = \"{CANARY}\"\n"))?;
        // A file that grants more than `0600` is refused, not skipped: falling
        // through would answer from a weaker source while the operator believed
        // the file was the answer.
        set_mode(&path, 0o644)?;

        let answer = presence(&broker_at(&path), "synthetic");
        match &answer {
            KeyPresence::Unknown { reason } => {
                assert!(
                    reason.contains("mode") && reason.contains("0600"),
                    "the reason must name the refusal: {reason}"
                );
            }
            other => panic!("a locked store must be unknown, got {other:?}"),
        }
        assert_no_value(&answer)
    }

    #[test]
    fn a_keyring_key_is_present_and_names_the_keyring() -> Result<(), Box<dyn Error>> {
        struct FixedKeyring;

        impl Keyring for FixedKeyring {
            fn get(&self, _service: &str, _account: &str) -> KeyringOutcome {
                KeyringOutcome::Found(Secret::new(CANARY))
            }
        }

        let broker = Broker::new().with_keyring(Box::new(FixedKeyring));
        let answer = presence(&broker, "synthetic");
        assert_eq!(
            answer,
            KeyPresence::Present {
                source: KeySource::Keyring
            }
        );
        assert_no_value(&answer)
    }

    #[test]
    fn every_source_maps_to_its_wire_word() {
        assert_eq!(source(&Source::Keyring), KeySource::Keyring);
        assert_eq!(
            source(&Source::File {
                path: std::path::PathBuf::from("/home/u/.config/replen/credentials.toml")
            }),
            KeySource::CredentialsFile
        );
        assert_eq!(
            source(&Source::Environment {
                variable: "OPENAI_API_KEY".to_owned()
            }),
            KeySource::Environment {
                variable: "OPENAI_API_KEY".to_owned()
            }
        );
        assert_eq!(
            KeySource::Environment {
                variable: "OPENAI_API_KEY".to_owned()
            }
            .to_string(),
            "env:OPENAI_API_KEY"
        );
        assert_eq!(KeySource::Keyring.to_string(), "keyring");
        assert_eq!(KeySource::CredentialsFile.to_string(), "credentials.toml");
    }

    /// The daemon test the module doc names: it plants a canary in a refused
    /// credentials file and asserts no part of it reaches the answer.
    ///
    /// The name is written once, here, and the guard builds its needle from
    /// this constant. That is not tidiness: a literal `fn <name>` written
    /// inside the assertion would sit in the file the assertion reads, so the
    /// file would always contain the name it looks for and deleting the test
    /// would leave the guard green - which is what this line did before.
    const DAEMON_TEST: &str = "a_locked_store_is_unknown_with_a_reason_not_absent";

    /// The secrets test the module doc names for the `Display` half.
    const SECRETS_TEST: &str = "redaction_covers_all_paths";

    /// The helper the daemon test calls, and the two helpers the secrets test
    /// calls. Only the names are here; what each one asserts is pinned below,
    /// because a name is not evidence.
    const NO_VALUE_CHECK: &str = "assert_no_value";
    const ASSERT_CLEAN: &str = "assert_clean";
    const ASSERT_REDACTED: &str = "assert_redacted";

    /// The module doc, byte for byte, as rustdoc renders it.
    ///
    /// The comparison is an **equality**, not a search for forbidden words.
    /// Three rounds of word lists - a `STRUCTURAL` blacklist, a `THE_TYPE` list
    /// and a `PREVENTION` list - each produced a falsehood the next phrasing
    /// carried past them: "A key is prevented from travelling on this method",
    /// "`KeyPresence` is a value-free answer", "There is nowhere in
    /// `KeyPresence` for a value", and, worst, a sentence *appended* to the
    /// paragraph ("A value does travel on this method when the daemon chooses to
    /// put one there") that reversed the guarantee while every deletion still
    /// red. Every one was a claim nobody pictured, which is what a string
    /// matcher policing English cannot catch.
    ///
    /// A pinned text has no phrasing left to defeat it, because the test does
    /// not read the sentence at all. The trade is deliberate and it is the
    /// owner's ruling for this defect class: an edit here has to update this
    /// string, in the open, and say why. The claim - a value does not travel on
    /// this method, and that is the daemon's rule held by tests rather than the
    /// type's shape - should not be reworded casually, and the friction is the
    /// guard working.
    ///
    /// The whole doc is pinned rather than the guarantee paragraph alone, so an
    /// added sentence anywhere in it reds - including the opening paragraph's
    /// "never by a second reader in this crate or in the client", which flips
    /// green under a phrase list.
    ///
    /// The text is what [`module_doc`] returns: the markers are gone and the
    /// line breaks are kept. Markers are not pinned because they are not what a
    /// reader of the documentation page sees. Every form in canonical token
    /// spelling is read - `//!`, `/*! ... */`, a second block,
    /// `#![doc = "..."]` - and an inner attribute that begins with `#![` and is
    /// not understood refuses the file instead of being skipped, because a
    /// skipped attribute is how a claim reached the page with this guard green.
    /// A token-spaced `# ! [doc = "..."]` is not recognised and ends the doc
    /// run; rustfmt refuses the spacing, so the format step closes that path.
    const EXPECTED_DOC: &str = r#"Whether a provider's key is present, from the tree's one resolver.

`budget.get` reports a [`KeyPresence`] for every provider in the catalogue.
The answer is resolved here, by [`replen_base::replen_secrets::Broker`] - the same reader
`replen run` uses - and never by a second reader in this crate or in the
client. The client renders the answer; it does not probe a file.

# The answer is presence

A value does not travel on this method. That is a rule the daemon keeps, and
not a shape the type forbids: [`KeyPresence::Unknown`]'s `reason` is a
`String`, and a daemon that put a key in it would compile. What keeps the
value out is [`SecretError`]'s `Display`: it renders the provider, the path,
the mode, the owner and the line number, and never the value.
`Resolved::expose` is never called on this path, so the value reaches no
frame, an event or a log. The line is held by tests, not by the type:
`a_locked_store_is_unknown_with_a_reason_not_absent` plants a canary in a
refused credentials file and asserts it reaches neither the answer's JSON
nor its `Debug`, and `redaction_covers_all_paths` in
`replen-base/src/replen-secrets/tests/canary.rs` proves the `Display` half.

# Absence and refusal are different answers

[`SecretError::Missing`] is the resolver saying every source answered "not
here": that is [`KeyPresence::Absent`]. Every other refusal - a loose file
mode, a foreign owner, an unreadable or malformed file, an empty value - is
[`KeyPresence::Unknown`], because absence was not proved and an operator must
not be told to add a key that exists.

An unavailable keyring is *not* a refusal in `replen-secrets`: the crate treats
it as "this source cannot be asked, move on", and the credentials file is the
documented fallback. So a miss with no keyring backend compiled in is still
`Absent`; it is the file and the declared environment variable that decide."#;

    /// The body of the daemon test the module doc names, byte for byte.
    ///
    /// Round 9's ruling, applied for the third time: **pin the test body
    /// verbatim, and delete every check that reads a body and decides what it
    /// means.** Eight rounds of the other approach each closed the shape that
    /// had been named and let the next one through, because the guard was
    /// reading Rust and guessing at intent:
    ///
    /// - round 5 accepted the identifier `CANARY` anywhere in the helper;
    /// - round 6 accepted a call written inside a string literal;
    /// - round 7 accepted `CANARY` in a non-containment position;
    /// - round 8 accepted a receiver whose *name* ends in `json` (`fake_json`,
    ///   checking nothing), a negation over `path` instead of the haystack, and
    ///   a `doc /* c */ = "..."` that was skipped unread.
    ///
    /// Each of those is impossible against an equality: a pinned body cannot be
    /// a different body. The trade is the same one [`EXPECTED_DOC`] already
    /// carries and the owner has accepted three times - **a legitimate refactor
    /// of a pinned body reds**, and the fix is to update the expected text in
    /// the open and say why. The claim is worth that friction.
    const EXPECTED_DAEMON_TEST: &str = r#"fn a_locked_store_is_unknown_with_a_reason_not_absent() -> Result<(), Box<dyn Error>> {
        let directory = replen_base::replen_testkit::TempDir::new("key-presence-locked")?;
        let path = directory.join("credentials.toml");
        write_private(&path, &format!("synthetic = \"{CANARY}\"\n"))?;
        // A file that grants more than `0600` is refused, not skipped: falling
        // through would answer from a weaker source while the operator believed
        // the file was the answer.
        set_mode(&path, 0o644)?;

        let answer = presence(&broker_at(&path), "synthetic");
        match &answer {
            KeyPresence::Unknown { reason } => {
                assert!(
                    reason.contains("mode") && reason.contains("0600"),
                    "the reason must name the refusal: {reason}"
                );
            }
            other => panic!("a locked store must be unknown, got {other:?}"),
        }
        assert_no_value(&answer)
    }"#;

    /// The body of `assert_no_value`, byte for byte.
    ///
    /// This is what makes `fake_json` impossible. The daemon test's body above
    /// pins the *call*; this pins what the call does, so a helper that computes
    /// `json` and `debug` and then asserts over bindings named `fake_json` and
    /// `fake_debug` - checking neither - is a different body and reds. Both
    /// renderings the module doc promises are in the loop, so narrowing it to
    /// one is an edit to this text.
    ///
    /// A twin is not a body. Round 12 copied this text byte for byte into a
    /// `#[cfg(any())]`-gated function above the real helper and emptied the
    /// helper; the pin read the twin and passed. [`pinned_body`] now refuses a
    /// second mention of the signature or an attribute above the one definition,
    /// so the dead copy is not a candidate and the gutted helper reds.
    ///
    /// The failure messages name the rendering - JSON or `Debug` - and never
    /// the rendered value: `replen-base/src/replen-secrets/tests/canary.rs` says the canary
    /// is never printed, not even in a failure message, and this helper is the
    /// daemon half of the same rule.
    const EXPECTED_NO_VALUE: &str = r#"fn assert_no_value(presence: &KeyPresence) -> Result<(), Box<dyn Error>> {
        let json = replen_base::replen_proto::serde_json::to_string(presence)?;
        let debug = format!("{presence:?}");
        for (rendering, rendered) in [("JSON", json), ("Debug", debug)] {
            assert!(
                !rendered.contains(CANARY),
                "the key's value reached the answer's {rendering} rendering"
            );
            for fragment in ["sk-canary", "0123456789abcdef"] {
                assert!(
                    !rendered.contains(fragment),
                    "a fragment of the key reached the answer's {rendering} rendering"
                );
            }
        }
        Ok(())
    }"#;

    /// The body of the secrets test the module doc names, byte for byte.
    ///
    /// The bodies live in `replen-base/src/replen-secrets/tests/canary.rs` and are pinned
    /// *here*, in the module whose documentation cites them: the claim this item
    /// fixes is this module's, and the `Display` half it promises is only
    /// checkable where that promise is written. **The other crate's test file is
    /// therefore read and never written** - nothing in this item edits it - and
    /// the walk to it is asserted to resolve in [`read`] rather than trusted, so
    /// a crate that moves reds here instead of pinning a path that is not there.
    ///
    /// Round 8 reduced the body to `{ let _ = CANARY; Ok(()) }` and the guard
    /// stayed green, because the guard read the body and decided a name in it was
    /// a check. An equality has nothing to decide.
    const EXPECTED_SECRETS_TEST: &str = r#"fn redaction_covers_all_paths() -> TestResult {
    let dir = TempDir::new("canary")?;
    let path = dir.join("credentials.toml");
    write_private(&path, &format!("openai = \"{CANARY}\"\n"))?;
    let file = CredentialsFile::at(&path).with_expected_owner(owner_of(&path));

    // The plant: a registered secret, and a resolved one. The filter has to
    // work for both, because a value can reach a string without having been
    // resolved in this process.
    let registered = Secret::new(CANARY);
    let mut redactor = Redactor::new();
    assert!(
        redactor.register(&registered),
        "a canary of this length must be registrable"
    );

    let broker = Broker::new().with_file(file.clone());
    let entry = ProviderEntry::new("openai").with_env("REPLEN_CANARY_KEY");
    let resolved = broker.resolve(&entry)?;
    assert!(
        resolved.expose() == CANARY,
        "the credentials file did not resolve"
    );

    // 1. A log line. The value is interpolated the way a log record would.
    let log_line = format!(
        "resolved credential provider={} source={} value={}",
        resolved.provider(),
        resolved.source(),
        resolved.expose()
    );
    assert_redacted(&redactor.redact(&log_line), "log line");

    // 2. An error message. A malformed line that happens to carry the canary
    // must be refused by name and position, never by echoing the content.
    let malformed = dir.join("broken.toml");
    write_private(
        &malformed,
        &format!("openai = \"{CANARY}\"\ngarbage {CANARY}\n"),
    )?;
    let malformed_file = CredentialsFile::at(&malformed).with_expected_owner(owner_of(&malformed));
    let Err(error) = malformed_file.read() else {
        panic!("a malformed credentials file must be refused");
    };
    let message = error.to_string();
    assert_clean(&message, "error message");
    assert_clean(&redactor.redact(&message), "redacted error message");
    assert!(
        matches!(error, SecretError::Malformed { line: 2, .. }),
        "the refusal must name the line it could not read"
    );

    // A miss names the provider and the sources it tried, and nothing else.
    let miss = match broker.resolve(&ProviderEntry::new("absent")) {
        Ok(_) => panic!("a provider with no credential must not resolve"),
        Err(error) => error.to_string(),
    };
    assert_clean(&miss, "missing-credential error");

    // 3. An event payload: the shape the append-only log stores.
    let event = format!(
        "{{\"type\":\"secret.used\",\"provider\":\"{}\",\"value\":\"{}\"}}",
        resolved.provider(),
        resolved.expose()
    );
    assert_redacted(&redactor.redact(&event), "event payload");

    // 4. An artifact write: the redacted text is what lands on disk, and the
    // file is read back rather than trusted.
    let artifact = dir.join("artifact.log");
    let redacted = redactor.redact(&format!("{log_line}\n{event}\n"));
    std::fs::write(&artifact, &redacted)?;
    let on_disk = std::fs::read_to_string(&artifact)?;
    assert_redacted(&on_disk, "artifact");

    // 5. The redacted output itself, both through a registered value and
    // through the patterns that carry one.
    assert_redacted(&redactor.redact(CANARY), "bare redacted value");
    // The pattern filter has no registry, so it catches only shapes. A value
    // that has no credential shape is the documented gap: that is why every
    // egress path carries a `Redactor` rather than calling the pattern
    // function alone.
    assert_redacted(&pattern_redact(SHAPED), "sk-shaped pattern filter");
    assert_redacted(
        &pattern_redact(&format!("?key={SHAPED}")),
        "param pattern filter",
    );
    // The header and the parameter are proven on the pattern filter, not on
    // the registry: with the canary registered, the value would be caught
    // before either rule ran.
    assert_redacted(
        &pattern_redact(&format!("Authorization: Bearer {SHAPED}")),
        "authorization header",
    );
    assert_redacted(
        &pattern_redact(&format!("GET /v1?token={SHAPED}&other=1")),
        "query parameter",
    );

    // The types that hold a secret must not print it either: a debug-printed
    // struct is the most common leak in a log line that never mentioned the
    // value at all.
    assert_clean(&format!("{registered:?}"), "Secret debug");
    assert_clean(&format!("{resolved:?}"), "Resolved debug");
    assert_clean(&format!("{redactor:?}"), "Redactor debug");
    assert_clean(&format!("{file:?}"), "CredentialsFile debug");

    // The `auth list` surface: provider, tail and source, never the value.
    let summary = resolved.summary();
    assert_clean(&summary.to_string(), "auth list line");
    assert_clean(&format!("{summary:?}"), "auth list debug");

    // The audit record says that a credential was used, never what it was.
    assert_clean(&resolved.audit().to_string(), "audit record");

    Ok(())
}"#;

    /// The body of `assert_clean`, byte for byte.
    ///
    /// Round 8 rewrote it to negate over `path` - the path *label*, not the
    /// haystack - and the guard stayed green because it took any negated
    /// containment anywhere as the check. The pin is the fix: this body is the
    /// display half, and it is this text or a red.
    const EXPECTED_ASSERT_CLEAN: &str = r#"fn assert_clean(haystack: &str, path: &str) {
    assert!(
        !haystack.contains(CANARY),
        "the canary reached the {path} path"
    );
}"#;

    /// The body of `assert_redacted`, byte for byte.
    ///
    /// A filter that was never applied and a filter that worked both look
    /// clean, so this helper proves the marker is there and then proves the
    /// canary is not. Emptying it to `let _ = (haystack, path);` was green in
    /// round 8; it is a different body now.
    const EXPECTED_ASSERT_REDACTED: &str = r#"fn assert_redacted(haystack: &str, path: &str) {
    assert!(
        haystack.contains(replen_base::replen_secrets::redact::MARKER),
        "the {path} path was not filtered"
    );
    assert_clean(haystack, path);
}"#;

    /// Assert that `actual` is `expected`, byte for byte.
    ///
    /// A failure names the first differing position and the text on either side
    /// of it, so a reader who did not mean to touch the claim can see what they
    /// changed.
    fn assert_pinned(site: &str, expected: &str, actual: &str) {
        if expected == actual {
            return;
        }
        let mut characters = 0;
        let mut at = 0;
        for (want, got) in expected.chars().zip(actual.chars()) {
            if want != got {
                break;
            }
            characters += 1;
            at += want.len_utf8();
        }
        let line = 1 + actual[..at].matches('\n').count();
        let column = 1 + actual[..at].rsplit('\n').next().map_or(0, str::len);
        panic!(
            "{site} is not the text it is pinned to: the first difference is at line \
             {line}, column {column} (character {characters}). The pinned text has \
             {:?}; the site has {:?}. This text is pinned verbatim, so an edit to it \
             is an edit to the expected string - on purpose, or not at all.",
            window(expected, at),
            window(actual, at),
        );
    }

    /// The next few characters of `text` from `at`, for a failure message.
    fn window(text: &str, at: usize) -> String {
        const WINDOW: usize = 48;
        match text.get(at..) {
            Some(rest) if !rest.is_empty() => rest.chars().take(WINDOW).collect(),
            _ => String::from("<end of text>"),
        }
    }

    /// A `/*! ... */` block's content, one rendered line per source line.
    ///
    /// Leading whitespace is indentation and goes. A `*` is the block's
    /// decoration only when nothing follows it but whitespace: rustdoc strips
    /// `* text` to `text` and leaves `*text` alone. That is the one rule of
    /// the block spelling worth measuring rather than assuming, and it was
    /// measured against `cargo doc`.
    fn block_lines(block: &str) -> Vec<String> {
        let content = block.find("*/").map_or(block, |end| &block[..end]);
        content
            .lines()
            .map(|line| {
                let trimmed = line.trim_start();
                trimmed.strip_prefix('*').map_or_else(
                    || trimmed.to_owned(),
                    |rest| {
                        if rest.is_empty() || rest.starts_with(char::is_whitespace) {
                            rest.trim_start().to_owned()
                        } else {
                            trimmed.to_owned()
                        }
                    },
                )
            })
            .collect()
    }

    /// The text of the string literal at the start of `text`, and the number of
    /// bytes it occupies.
    ///
    /// A plain literal and a raw literal with any number of hashes are read.
    /// `None` means the text does not begin with one, so the caller can refuse
    /// a form this reader does not understand rather than silently stand an
    /// empty string in for it.
    fn string_literal(text: &str) -> Option<(String, usize)> {
        let (opening, hashes) = text.strip_prefix('r').map_or((0, 0), |raw| {
            let hashes = raw.bytes().take_while(|byte| *byte == b'#').count();
            (1 + hashes, hashes)
        });
        let literal = text.get(opening..)?.strip_prefix('"')?;
        let closing = format!("\"{}", "#".repeat(hashes));
        let end = literal.rfind(&closing)?;
        Some((literal[..end].to_owned(), opening + 1 + end + closing.len()))
    }

    /// The text of a `#![doc = "..."]` attribute, as rustdoc renders it.
    ///
    /// A plain or a raw string literal is read, and nothing else is. Every
    /// other inner attribute in the doc run - `#![cfg_attr(..)]`, a comment
    /// between `doc` and `=`, a payload that is not a literal - **refuses the
    /// file**, because an attribute this reader skips unread is how a claim
    /// reached the module page with the guard green:
    ///
    /// - round 8's `#![cfg_attr(all(), doc = "KeyPresence has no member that
    ///   can hold a key.")]` was dropped by a catch-all `#![` arm while
    ///   `cargo doc` rendered it;
    /// - round 8's `doc /* see below */ = "..."` was dropped by the peel's own
    ///   `strip_prefix('=')`, one comment out.
    ///
    /// A refusal is a red, and a red is the right direction: the pin already
    /// reds on a legitimate reword, and an attribute nobody pictured should
    /// stop the file rather than pass it.
    fn doc_attribute(attribute: &str) -> String {
        let attribute = attribute.trim();
        let refuse = || -> ! {
            panic!(
                "the module doc run carries the inner attribute `{attribute}`, and this \
                 reader understands only `#![doc = \"a string literal\"]`. An attribute \
                 that is skipped unread is how a claim reached the module page with this \
                 guard green, so the file is refused instead: read the attribute, or \
                 write the documentation where the reader reads it."
            )
        };
        let Some(rest) = attribute.strip_prefix("#![doc") else {
            refuse();
        };
        let Some(value) = rest.trim_start().strip_prefix('=') else {
            refuse();
        };
        let Some(value) = value.trim().strip_suffix(']') else {
            refuse();
        };
        let value = value.trim();
        let Some((text, consumed)) = string_literal(value) else {
            refuse();
        };
        if consumed != value.len() {
            refuse();
        }
        text
    }

    /// The whole text of the inner attribute that starts at `lines[index]`, and
    /// the index of the line after it.
    ///
    /// An attribute may span lines, and a reader that took only its first line
    /// would push an empty string for `#![doc =` and let the payload line end
    /// the doc run: the same silent skip, one line lower. Brackets are counted
    /// outside string literals, so a `]` inside the attribute's own string
    /// cannot close it early. `None` means the attribute is never closed, which
    /// the caller refuses.
    fn inner_attribute(lines: &[&str], index: usize) -> Option<(String, usize)> {
        let mut text = String::new();
        let mut at = index;
        while at < lines.len() {
            if !text.is_empty() {
                text.push('\n');
            }
            text.push_str(lines[at]);
            at += 1;
            if brackets_balanced(&text) {
                return Some((text, at));
            }
        }
        None
    }

    /// Whether every `[` in `text` is closed by a `]`, outside string literals.
    ///
    /// A `]` written inside the attribute's own string literal does not close
    /// the attribute: `#![doc = "a ] b"]` ends at the final bracket, and a
    /// reader that counted raw characters would end it at the one inside the
    /// string and pin a truncated doc.
    fn brackets_balanced(text: &str) -> bool {
        let mut open = 0i64;
        let mut quoted = false;
        let mut escaped = false;
        let mut characters = text.chars().peekable();
        while let Some(character) = characters.next() {
            if escaped {
                escaped = false;
                continue;
            }
            match character {
                '\\' if quoted => escaped = true,
                '"' => quoted = !quoted,
                '[' if !quoted => open += 1,
                ']' if !quoted => open -= 1,
                '/' if !quoted && characters.peek() == Some(&'/') => {
                    for next in characters.by_ref() {
                        if next == '\n' {
                            break;
                        }
                    }
                }
                _ => {}
            }
        }
        open == 0
    }

    /// The module's documentation, as rustdoc renders it.
    ///
    /// Every documentation form in canonical token spelling is read, not only
    /// the first `//!` block: the leading `//!` lines, a `/*! ... */` block, a
    /// second `//!` block after a blank line, a `#![doc = "..."]` attribute,
    /// and any other inner attribute that begins with `#![` **refused** rather
    /// than skipped. The prologue rule is H8.131's
    /// (`replen-base/src/replen-telemetry/src/projection.rs`): skip the lines that are not
    /// documentation, and end only at something that is an item.
    ///
    /// A reader that stopped at the first non-`//!` line pinned a doc it never
    /// read: the old claim appended as a second block - either spelling - left
    /// this guard green while `cargo doc` rendered it. Markers are stripped and
    /// line breaks kept, because a re-wrap is a reworded text and updates the
    /// pin like any other edit.
    ///
    /// Measured against `cargo doc`, two more lines continue the module doc
    /// rather than ending it, so they are skipped rather than treated as the
    /// end: a plain `//` or `/* */` comment. A reader that ended on a copyright
    /// header would stop reading a doc that renders. An inner attribute in the
    /// canonical `#![...]` spelling is not skipped: [`doc_attribute`] reads
    /// `#![doc = "..."]` and refuses every other one, because skipping an
    /// attribute it could not parse is exactly how a `cfg_attr`-wrapped claim
    /// reached the page with this guard green. A token-spaced spelling this
    /// reader does not recognise, `# ! [doc = "..."]`, ends the doc run here
    /// instead; rustdoc renders it, but `rustfmt --check` refuses the spacing,
    /// so the format step closes the path before it can be committed.
    fn module_doc(source: &str) -> String {
        let lines: Vec<&str> = source.lines().collect();
        let mut rendered: Vec<String> = Vec::new();
        let mut index = 0;
        while index < lines.len() {
            let trimmed = lines[index].trim_start();
            if trimmed.is_empty() {
                index += 1;
                continue;
            }
            if let Some(text) = trimmed.strip_prefix("//!") {
                rendered.push(text.trim_start().to_owned());
                index += 1;
                continue;
            }
            if let Some(rest) = trimmed.strip_prefix("/*!") {
                let mut block = rest.to_owned();
                index += 1;
                while !block.contains("*/") && index < lines.len() {
                    block.push('\n');
                    block.push_str(lines[index]);
                    index += 1;
                }
                rendered.extend(block_lines(&block));
                continue;
            }
            if trimmed.starts_with("#![") {
                let Some((attribute, after)) = inner_attribute(&lines, index) else {
                    panic!(
                        "the module doc run opens an inner attribute at line {} that is \
                         never closed, so the text rustdoc renders cannot be read",
                        index + 1
                    );
                };
                rendered.extend(doc_attribute(&attribute).lines().map(str::to_owned));
                index = after;
                continue;
            }
            if trimmed.starts_with("//") {
                index += 1;
                continue;
            }
            if let Some(rest) = trimmed.strip_prefix("/*") {
                let mut block = rest.to_owned();
                index += 1;
                while !block.contains("*/") && index < lines.len() {
                    block.push('\n');
                    block.push_str(lines[index]);
                    index += 1;
                }
                continue;
            }
            break;
        }
        assert!(!rendered.is_empty(), "the module has no documentation");
        while rendered.first().is_some_and(String::is_empty) {
            rendered.remove(0);
        }
        while rendered.last().is_some_and(String::is_empty) {
            rendered.pop();
        }
        rendered.join("\n")
    }

    /// Blank `mask[from..to]` to spaces, keeping the line breaks.
    ///
    /// Spaces and not deletion: the offsets of everything after the range have
    /// to stay where they were, because the caller slices the original source at
    /// an offset this mask produced.
    fn blank(mask: &mut [u8], from: usize, to: usize) {
        for byte in &mut mask[from..to] {
            if *byte != b'\n' {
                *byte = b' ';
            }
        }
    }

    /// The source with every string literal and comment blanked to spaces.
    ///
    /// The offsets and the line breaks are kept, so a byte range of this text is
    /// the same byte range of the source. This is a locator and not a reader: it
    /// answers *where* the code is and never what the code means, because the
    /// pins decide meaning by equality and nothing may second-guess them.
    ///
    /// It is load-bearing, and round 11 measured it: a byte-for-byte copy of
    /// [`EXPECTED_NO_VALUE`] in a column-0 `/* ... */` comment starts a line and
    /// spells the signature the locator looks for, so without this mask the pin
    /// compares the comment to the constant while the gutted helper stays green.
    /// A copy inside a raw-string decoy is the same shape and the same answer.
    /// A definition is code, or it is not a definition.
    fn code_mask(source: &str) -> String {
        let bytes = source.as_bytes();
        let mut mask = bytes.to_vec();
        let mut at = 0;
        while at < bytes.len() {
            if bytes[at] == b'r' {
                let mut hashes = 0;
                while bytes.get(at + 1 + hashes) == Some(&b'#') {
                    hashes += 1;
                }
                if bytes.get(at + 1 + hashes) == Some(&b'"') {
                    let opening = at + 2 + hashes;
                    let closing = format!("\"{}", "#".repeat(hashes));
                    let end = source[opening..]
                        .find(&closing)
                        .map_or(bytes.len(), |found| opening + found + closing.len());
                    blank(&mut mask, at, end);
                    at = end;
                    continue;
                }
            }
            match bytes[at] {
                b'"' => {
                    let mut end = at + 1;
                    let mut escaped = false;
                    while end < bytes.len() {
                        let byte = bytes[end];
                        end += 1;
                        if escaped {
                            escaped = false;
                        } else if byte == b'\\' {
                            escaped = true;
                        } else if byte == b'"' {
                            break;
                        }
                    }
                    blank(&mut mask, at, end);
                    at = end;
                }
                b'/' if bytes.get(at + 1) == Some(&b'/') => {
                    let end = source[at..]
                        .find('\n')
                        .map_or(bytes.len(), |found| at + found);
                    blank(&mut mask, at, end);
                    at = end;
                }
                b'/' if bytes.get(at + 1) == Some(&b'*') => {
                    let mut depth = 0usize;
                    let mut end = at;
                    while end < bytes.len() {
                        if bytes[end] == b'/' && bytes.get(end + 1) == Some(&b'*') {
                            depth += 1;
                            end += 2;
                        } else if bytes[end] == b'*' && bytes.get(end + 1) == Some(&b'/') {
                            depth -= 1;
                            end += 2;
                            if depth == 0 {
                                break;
                            }
                        } else {
                            end += 1;
                        }
                    }
                    blank(&mut mask, at, end);
                    at = end;
                }
                // A char literal, not a lifetime: `'` + one character (or an
                // escape) + `'`. A lifetime's quote is followed by an
                // identifier and then by something that is not a quote, so it
                // is left alone. This arm exists because this file writes
                // `'"'` - a quote character - and a reader that took that inner
                // quote for the start of a string blanked the rest of the file.
                b'\'' => {
                    let mut end = at + 1;
                    if bytes.get(end) == Some(&b'\\') {
                        end += 1;
                    }
                    let width = source
                        .get(end..)
                        .and_then(|rest| rest.chars().next())
                        .map_or(0, char::len_utf8);
                    end += width;
                    if width > 0 && bytes.get(end) == Some(&b'\'') {
                        blank(&mut mask, at, end + 1);
                        at = end + 1;
                    } else {
                        at += 1;
                    }
                }
                _ => at += 1,
            }
        }
        String::from_utf8(mask).unwrap_or_else(|_| {
            panic!("masking the source must keep it valid UTF-8: every blanked byte is a space")
        })
    }

    /// The byte offsets of every line of masked `source` that begins `fn name(`.
    ///
    /// The input must already be [`code_mask`]'d: a signature in a string, a
    /// comment or a multi-line literal is not a definition, and a search over
    /// the raw source finds one. This is the line-start rule alone, kept
    /// separate from [`definition`] so a pin can count every candidate rather
    /// than take the first ([`pinned_definition`]).
    fn definitions(mask: &str, name: &str) -> Vec<usize> {
        let needle = format!("fn {name}(");
        let mut found = Vec::new();
        let mut line_start = 0;
        for line in mask.split_inclusive('\n') {
            let trimmed = line.trim_start();
            if trimmed.starts_with(&needle) {
                found.push(line_start + (line.len() - trimmed.len()));
            }
            line_start += line.len();
        }
        found
    }

    /// The byte offset of the first definition of `fn name(`, or `None`.
    ///
    /// The definition starts a line of **code**: [`code_mask`] has blanked the
    /// string literals and the comments with the offsets and the line breaks
    /// kept, so a copy of the signature inside a pinned body, a block comment or
    /// a multi-line literal is not a candidate. The line-start rule alone was
    /// not enough: a copy inside a column-0 `/* ... */` comment starts a line
    /// too, and with its closing brace included it is the pinned body byte for
    /// byte, so the pin compared the comment to the constant while the gutted
    /// helper stayed green. Round 9 took the first textual match instead, and a
    /// pure declaration reorder that moved a constant above its function made
    /// the same comparison.
    ///
    /// This decides *where* a definition is and never what it means: the pins
    /// still decide meaning by equality, and nothing here reads a body. It takes
    /// the first candidate; a pin reads through [`pinned_definition`], which
    /// refuses a second candidate instead of ranking them.
    fn definition(source: &str, name: &str) -> Option<usize> {
        let mask = code_mask(source);
        definitions(&mask, name).first().copied()
    }

    /// Whether `byte` can be part of an identifier this scanner reads.
    fn is_ident_byte(byte: u8) -> bool {
        byte.is_ascii_alphanumeric() || byte == b'_'
    }

    /// The brace depth at `offset` in masked `source`.
    ///
    /// The input must already be [`code_mask`]'d: a brace in a string, a
    /// comment or a pinned body would move the count, and the count is what says
    /// which item encloses a definition. A block that closes before it opens is
    /// a source this reader does not understand, so it refuses instead of
    /// answering a depth.
    fn brace_depth(mask: &str, offset: usize) -> usize {
        let mut depth = 0i64;
        for byte in mask.as_bytes().get(..offset).unwrap_or_default() {
            match byte {
                b'{' => depth += 1,
                b'}' => depth -= 1,
                _ => {}
            }
        }
        usize::try_from(depth).unwrap_or_else(|_| {
            panic!(
                "the masked source closes a brace it never opens before byte {offset}, so \
                 the item a definition sits in cannot be counted"
            )
        })
    }

    /// The byte offsets of every `mod <name>` declaration in masked `source`.
    ///
    /// The input must already be [`code_mask`]'d, so a `mod tests` written in a
    /// comment, in a string or in a pinned body is not a declaration. The
    /// keyword and the name are read as tokens: `mod tests_extra` is a different
    /// name, and `mod  tests` - or a comment between the words, blanked to
    /// spaces - is the same declaration. Counting *declarations*, not only
    /// braced blocks, is deliberate: a second `mod tests;` is the same trap as a
    /// second `mod tests { ... }`.
    fn module_declarations(mask: &str, name: &str) -> Vec<usize> {
        let bytes = mask.as_bytes();
        let mut found = Vec::new();
        let mut at = 0;
        while at + 3 <= bytes.len() {
            if &bytes[at..at + 3] == b"mod"
                && (at == 0 || !is_ident_byte(bytes[at - 1]))
                && bytes.get(at + 3).is_some_and(u8::is_ascii_whitespace)
            {
                let mut name_start = at + 3;
                while bytes.get(name_start).is_some_and(u8::is_ascii_whitespace) {
                    name_start += 1;
                }
                let mut name_end = name_start;
                while bytes.get(name_end).is_some_and(|byte| is_ident_byte(*byte)) {
                    name_end += 1;
                }
                if &mask[name_start..name_end] == name {
                    found.push(at);
                }
                at = name_end.max(at + 3);
                continue;
            }
            at += 1;
        }
        found
    }

    /// The byte offset of the brace that closes the block opened at `open`, or
    /// `None` when the block is never closed.
    fn matching_brace(mask: &str, open: usize) -> Option<usize> {
        let mut depth = 0usize;
        for (at, byte) in mask.as_bytes().iter().enumerate().skip(open) {
            match byte {
                b'{' => depth += 1,
                b'}' => {
                    depth = depth.checked_sub(1)?;
                    if depth == 0 {
                        return Some(at);
                    }
                }
                _ => {}
            }
        }
        None
    }

    /// The 1-based line number of `offset` in `source`, for a refusal message.
    fn line_of(source: &str, offset: usize) -> usize {
        1 + source[..offset].matches('\n').count()
    }

    /// The 1-based line numbers of `offsets` in `source`, for a refusal message.
    fn lines_of(source: &str, offsets: &[usize]) -> String {
        offsets
            .iter()
            .map(|offset| line_of(source, *offset).to_string())
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// The attribute lines immediately above `start` in `source`.
    ///
    /// Only the contiguous run of `#[...]` lines is collected, so a doc comment
    /// above the attributes is not part of the answer and a blank line ends the
    /// run. `start` points at the first byte of the item; the slice before it
    /// ends inside the indented line the item sits on, whose partial content is
    /// whitespace and is dropped so the run can begin.
    fn attributes_above_at(source: &str, start: usize) -> Vec<&str> {
        let above = source[..start]
            .rsplit_once('\n')
            .map_or("", |(rest, _)| rest);
        above
            .lines()
            .rev()
            .map(str::trim)
            .take_while(|line| line.starts_with("#["))
            .collect()
    }

    /// The attribute lines immediately above `fn name(`, or `None` when the
    /// function is not in `source`.
    fn attributes_above<'a>(source: &'a str, name: &str) -> Option<Vec<&'a str>> {
        let start = definition(source, name)?;
        Some(attributes_above_at(source, start))
    }

    /// Refuse a pinned helper that carries any attribute above it.
    ///
    /// `#[cfg(any())]` is the shape that compiles the function away while the
    /// pin reads its body, and a pinned helper must be unconditional. The
    /// attribute run is exact: a doc comment above the helper is not an
    /// attribute and does not count, and any attribute above the helper is a
    /// different block.
    fn helper_attributes(source: &str, site: &str, name: &str, start: usize) {
        let above = attributes_above_at(source, start);
        assert!(
            above.is_empty(),
            "{site} has {above:?} above `fn {name}(`, and a pinned helper must carry no \
             attribute - no more, no less: an attribute can gate the function away while the \
             pin reads its body. Remove the attribute, or write the definition where the guard \
             reads it."
        );
    }

    /// Refuse a `use` item that binds a pinned name.
    ///
    /// A pin reads a definition, and [`unit_test_module`] reads where it sits,
    /// but a call resolves by name. Round 14 measured the shape this refuses:
    /// the real `assert_no_value` deleted, a byte-identical dead module twin
    /// left as the only `fn assert_no_value(`, and `use self::noop as
    /// assert_no_value;` added to the live test module. The pin compared the
    /// twin, every daemon test called the no-op, and the suite was green. The
    /// binding can also sit inside a block, where a placement check on items
    /// never sees it, so the name is refused in any `use` item of the file,
    /// wherever it appears. A pinned function is an item this pin reads, never
    /// a name imported from somewhere else.
    fn refuse_import(mask: &str, site: &str, name: &str) {
        let bytes = mask.as_bytes();
        let mut at = 0;
        while at + 3 <= bytes.len() {
            if &bytes[at..at + 3] == b"use"
                && (at == 0 || !is_ident_byte(bytes[at - 1]))
                && bytes.get(at + 3).is_none_or(|byte| !is_ident_byte(*byte))
            {
                let end = mask[at..].find(';').map_or(bytes.len(), |found| at + found);
                let item = &mask[at..end];
                assert!(
                    !mentions_token(item, name),
                    "{site} binds `{name}` in a `use` item (`{}`), and a pinned function must \
                     be the item of this file that runs, never a name imported from somewhere \
                     else: an alias can leave the pinned definition byte-identical while every \
                     call reaches another function. Remove the import, or pin the function it \
                     names.",
                    item.split_whitespace().collect::<Vec<_>>().join(" ")
                );
                at = end;
                continue;
            }
            at += 1;
        }
    }

    /// Whether `text` contains `name` as a whole identifier.
    fn mentions_token(text: &str, name: &str) -> bool {
        let bytes = text.as_bytes();
        let needle = name.as_bytes();
        let mut at = 0;
        while at + needle.len() <= bytes.len() {
            if &bytes[at..at + needle.len()] == needle
                && (at == 0 || !is_ident_byte(bytes[at - 1]))
                && bytes
                    .get(at + needle.len())
                    .is_none_or(|byte| !is_ident_byte(*byte))
            {
                return true;
            }
            at += 1;
        }
        false
    }

    /// Where a pinned function has to sit for the pin to read the one that runs.
    #[derive(Clone, Copy)]
    enum Pinned {
        /// A helper directly inside the live `#[cfg(test)] mod tests`, with no
        /// attributes above it and no `use` item binding its name.
        UnitHelper,
        /// A helper at the top level of its integration test crate, with no
        /// attributes above it and no `use` item binding its name.
        IntegrationHelper,
        /// A unit test directly inside the live `#[cfg(test)] mod tests`.
        UnitTest,
        /// An integration test at the top level of its own test crate.
        IntegrationTest,
    }

    /// The braces around the body of the `mod <name>` declaration at
    /// `declaration`, or `None` when it is a `mod <name>;` declaration.
    ///
    /// The input must already be [`code_mask`]'d. `None` is a declaration that
    /// puts the module in another file, which this pin never reads.
    fn module_body(mask: &str, declaration: usize) -> Option<(usize, usize)> {
        let bytes = mask.as_bytes();
        let mut at = declaration + "mod".len();
        while bytes.get(at).is_some_and(u8::is_ascii_whitespace) {
            at += 1;
        }
        while bytes.get(at).is_some_and(|byte| is_ident_byte(*byte)) {
            at += 1;
        }
        while bytes.get(at).is_some_and(u8::is_ascii_whitespace) {
            at += 1;
        }
        if bytes.get(at) != Some(&b'{') {
            return None;
        }
        matching_brace(mask, at).map(|close| (at, close))
    }

    /// Refuse a pinned item that is not directly inside the file's live
    /// `#[cfg(test)] mod tests`.
    ///
    /// Round 13 measured the shape this refuses: the real
    /// `a_locked_store_is_unknown_with_a_reason_not_absent` deleted and left as
    /// a byte-identical `#[test]` function inside a top-level
    /// `#[cfg(any())] mod disabled`. [`pinned_definition`] saw one definition,
    /// [`is_test`] read the twin's `["#[test]"]`, and the body pin compared the
    /// twin - six tests ran, exit 0, while the module doc named a seventh that
    /// did not. The pin reads one item of the module this file compiles as its
    /// test module; a definition with the same name elsewhere is a different
    /// item, and refusing it is the point.
    ///
    /// The checks are structural and exact:
    ///
    /// - the pinned item is **inside** the braced body of the `mod tests`
    ///   declaration that encloses it, so a `mod tests;` declaration - which
    ///   puts the module in another file this pin never reads - is refused;
    /// - that declaration is at the file's **top level**. The pin requires the
    ///   declaration at the file's top level even though a nested live module's
    ///   tests run: it is exact about the item it reads, not a ranking of
    ///   positions, and a module under a gate is compiled away with it;
    /// - its contiguous attribute run is **exactly `["#[cfg(test)]"]`**, so a
    ///   `#[cfg(any())]` beside or instead of `#[cfg(test)]` is refused;
    /// - the pinned item is at **depth one** relative to the file, so it is a
    ///   direct item of the module and no nested module, `impl` or block sits
    ///   between the module and it.
    ///
    /// The declaration count is deliberately not pinned. Two live top-level
    /// `mod tests` cannot compile (E0428), and a pinned item in a second
    /// declaration is refused by the attribute, top-level and depth checks
    /// above. A second declaration the pin does not read - a nested
    /// `mod tests {}` inside the live module - is harmless, and those checks
    /// accept the live module it sits in. The count would have refused that
    /// compiling shape, so it is gone rather than described as a guard: a
    /// structural check that rejects a shape the pin accepts is not a guard.
    ///
    /// A shape that disables the whole `mod tests` turns this guard off with the
    /// module, and no source reader can see a guard that never compiles: it is
    /// the documented self-compilation limit of this test, not a gap this check
    /// can close.
    fn unit_test_module(source: &str, mask: &str, site: &str, noun: &str, start: usize) {
        let enclosing = module_declarations(mask, "tests")
            .into_iter()
            .find_map(|module| {
                module_body(mask, module)
                    .filter(|(open, close)| *open < start && start < *close)
                    .map(|(open, close)| (module, open, close))
            });
        let Some((module, _, _)) = enclosing else {
            panic!(
                "{site}: the pinned {noun} is not inside the braced body of the `mod tests` \
                 declaration that encloses it. A pinned item deleted from the live module and \
                 left elsewhere - a `#[cfg(any())]` module twin, a second module, or a \
                 top-level copy - is a definition outside the live test module this pin \
                 requires. A `mod tests;` declaration puts the module in another file this pin \
                 never reads."
            );
        };
        assert!(
            brace_depth(mask, module) == 0,
            "{site}'s `mod tests` is nested inside another item, and this pin requires the \
             declaration at the file's top level even though a nested live module's tests run: \
             the pin is exact about the item it reads, not a ranking of positions."
        );
        let above = attributes_above_at(source, module);
        assert!(
            above.as_slice() == ["#[cfg(test)]"],
            "{site} has {above:?} above `mod tests`, and the live test module must carry \
             exactly [\"#[cfg(test)]\"]: an attribute beside `#[cfg(test)]` can compile the \
             whole module away while this pin reads its body."
        );
        assert!(
            brace_depth(mask, start) == 1,
            "{site}: the pinned {noun} is not directly inside `mod tests`: another module, an \
             `impl` or a block sits between the module and it, and a definition nested in one \
             of those is not an item of this module."
        );
    }

    /// Refuse a pinned item that is not a top-level item of its own test crate.
    ///
    /// An integration test's file is its crate root, so the live position is
    /// depth zero. The pin is exact rather than a claim that every nested test
    /// is dead: an item nested in a module - in particular the same
    /// `#[cfg(any())] mod disabled` twin that round 13 refuses in the daemon
    /// module - is an item of that module, and a gate on the module compiles the
    /// definition away while its body stays byte-identical. Refusing the nesting
    /// means the pin never has to decide which position runs. The same rule
    /// holds for the integration-test helpers: they are top-level functions of
    /// the crate root, and a helper inside a module is not the one the test
    /// calls without a `use` item that [`refuse_import`] refuses.
    fn top_level_item(site: &str, noun: &str, mask: &str, start: usize) {
        assert!(
            brace_depth(mask, start) == 0,
            "{site}: a pinned {noun} must be a top-level item of its test crate, and this \
             definition is nested inside a module, an `impl` or a block. A `#[cfg(any())]` \
             module twin is the shape that compiles the whole definition away while its body \
             stays byte-identical."
        );
    }

    /// The byte offset of the one definition a pin may read, refusing a twin.
    ///
    /// [`definition`] answers *where a definition starts*, and a
    /// `#[cfg(any())]`-gated function is a definition: round 12 measured a
    /// byte-identical dead twin above the gutted real helper leaving every pin
    /// green, because the pin read the twin while the helper the tests called
    /// had been emptied. Round 13 measured the same shape one item out: the real
    /// test deleted and a `#[cfg(any())] mod disabled` twin left as the only
    /// definition, with the name count and the attribute block both reading the
    /// twin. Round 14 measured the alias one step further out: the real helper
    /// deleted, the byte-identical twin left in a disabled module, and
    /// `use self::noop as assert_no_value;` binding the name every test calls.
    /// A definition that does not run is still code, so the pin requires more
    /// than a line start:
    ///
    /// - **one mention** of `fn name(` in [`code_mask`], and it must start a
    ///   line. A second copy - cfg-gated, inside a disabled module, nested in a
    ///   block - is a candidate that could be read instead of the definition
    ///   that runs, and is refused rather than ranked. Counting mentions as well
    ///   as line starts catches a twin whose real definition was qualified
    ///   (`pub fn ...`), which the line-start rule alone cannot see.
    /// - **the live container**: a pinned *unit test* or daemon *helper* must
    ///   lie directly inside the file's live top-level `#[cfg(test)] mod tests`,
    ///   whose contiguous attribute run is exactly that; an *integration test*
    ///   or integration *helper* must be a top-level item of its test crate. A
    ///   `#[cfg(any())]` module twin, a differently named module, or an item
    ///   nested in another item is refused. Round 13 is why: the dead module
    ///   twin kept the count at one, `is_test` reading `["#[test]"]`, and the
    ///   body pin comparing the twin, so six tests ran while the module doc
    ///   named a seventh that did not.
    /// - **no attribute above a helper** ([`Pinned::UnitHelper`] and
    ///   [`Pinned::IntegrationHelper`]): `#[cfg(any())]` is the shape that
    ///   compiles away, and a pinned helper must be unconditional.
    /// - **no `use` item binds the pinned name** ([`refuse_import`]): an alias
    ///   such as `use self::noop as assert_no_value;` leaves the pinned
    ///   definition byte-identical while every call reaches another function.
    ///
    /// None of these is a claim about every way Rust can leave a function unrun;
    /// they are claims about the items the text describes. A twin must be
    /// deleted, not ranked.
    fn pinned_definition(source: &str, site: &str, name: &str, pinned: Pinned) -> usize {
        let mask = code_mask(source);
        refuse_import(&mask, site, name);
        let needle = format!("fn {name}(");
        let mentions = mask.match_indices(&needle).count();
        let found = definitions(&mask, name);
        assert!(
            !found.is_empty(),
            "{site} defines no line-start, unqualified `fn {name}(` in code, and its body is \
             pinned: a deleted definition leaves nothing to pin, and a definition qualified on \
             its line (`pub fn {name}(`) is a mention this pin cannot place at a line start."
        );
        let count = found.len();
        let lines = lines_of(source, &found);
        assert!(
            mentions == 1 && count == 1,
            "{site} spells `fn {name}(` {mentions} time(s) in code, and {count} at a line \
             start (line(s) {lines}). A pinned definition must be the only one: a dead twin - \
             `#[cfg(any())]`-gated, inside a disabled module, or nested - is still code, \
             and the pin would compare the twin to the constant while the definition that \
             runs stays gutted. Delete the twin; this pin reads one function."
        );
        match pinned {
            Pinned::UnitHelper => {
                helper_attributes(source, site, name, found[0]);
                unit_test_module(source, &mask, site, "helper", found[0]);
            }
            Pinned::IntegrationHelper => {
                helper_attributes(source, site, name, found[0]);
                top_level_item(site, "helper", &mask, found[0]);
            }
            Pinned::UnitTest => unit_test_module(source, &mask, site, "test", found[0]),
            Pinned::IntegrationTest => top_level_item(site, "integration test", &mask, found[0]),
        }
        found[0]
    }

    /// Whether `name` still carries `#[test]` and **nothing else**, not only the
    /// name.
    ///
    /// A function that lost the attribute is not a test and holds nothing, and
    /// the module doc says the guarantee is held by *tests*. The body pins say
    /// what each test does; this says it is still run.
    ///
    /// The attribute block is pinned the way a body is, because reading only the
    /// last line above `fn` let two shapes through: `#[ignore]` above `#[test]`
    /// leaves `#[test]` as the last line and the test never runs, and
    /// `#[cfg(any())]` above it leaves `#[test]` there and the test is never
    /// compiled. Both were measured green. An equality over the whole block has
    /// nothing to walk past: an attribute **directly above the function** that
    /// gates or skips it is a different block, and the edit that gates it has to
    /// say so here. A gate on an enclosing module is not in this block, and
    /// [`pinned_definition`] is where a pinned test's module is pinned: it
    /// requires the file's live top-level `#[cfg(test)] mod tests` and the test
    /// directly inside it, so a `#[cfg(any())] mod disabled` around the function
    /// is refused there rather than read here. This check is exact for the
    /// attribute run above the function; it is not a claim about every way Rust
    /// can leave a test unrun.
    fn is_test(source: &str, name: &str) -> bool {
        attributes_above(source, name).is_some_and(|attributes| attributes == ["#[test]"])
    }

    /// The text of the one pinned definition of `fn name(...)`, from its
    /// signature to its closing brace.
    ///
    /// The definition is located by [`pinned_definition`]: exactly one
    /// `fn name(` mention in code, at a line start; a pinned helper carries no
    /// attribute above it and sits in its live container, a pinned unit test
    /// lies directly inside the file's live `#[cfg(test)] mod tests`, a pinned
    /// integration test is a top-level item of its test crate, and no `use` item
    /// binds any pinned name. Round 12 is why the first candidate is
    /// not enough: a `#[cfg(any())]` dead twin built from the pinned text above
    /// the gutted helper was what this function returned, so every pin passed
    /// while every test asserted nothing. Round 13 is the same twin one item
    /// out: a module holding the test body keeps the name count at one, so the
    /// container is pinned too. Round 9 used `source.find`, the first textual
    /// match, and this file's own pinned bodies spell the signature the search
    /// looks for: a pure declaration reorder that put `EXPECTED_NO_VALUE` above
    /// the helper made the pin compare that constant to itself, and a gutted
    /// helper stayed green. A deleted function leaves nothing to find, and a
    /// copy written mid-line, in a comment or in a multi-line literal is not a
    /// candidate.
    ///
    /// What the located function does is pinned by the caller, byte for byte.
    fn pinned_body<'a>(source: &'a str, site: &str, name: &str, pinned: Pinned) -> &'a str {
        let start = pinned_definition(source, site, name, pinned);
        let open = start
            + source[start..]
                .find('{')
                .unwrap_or_else(|| panic!("{site}: `fn {name}(` has no opening brace"));
        let mut depth = 0usize;
        let mut quoted = false;
        let mut escaped = false;
        for (offset, character) in source[open..].char_indices() {
            if escaped {
                escaped = false;
                continue;
            }
            match character {
                '\\' if quoted => escaped = true,
                '"' => quoted = !quoted,
                '{' if !quoted => depth += 1,
                '}' if !quoted => {
                    depth -= 1;
                    if depth == 0 {
                        return &source[start..=open + offset];
                    }
                }
                _ => {}
            }
        }
        panic!("{site}: `fn {name}(` has no closing brace in the source")
    }

    /// Refuse a file that defines a macro, because a pinned body inside one is
    /// not the body that runs.
    ///
    /// The guard reads one file's text, and a `macro_rules!` arm is text it
    /// cannot follow to the function the arm emits: a definition written there
    /// can be pinned while the function that runs is somewhere this reader never
    /// looks. Refusing is [`doc_attribute`]'s idiom, and the direction is the
    /// right one - a red asks the author to write the body where the pin reads
    /// it, while a skip is how a claim reached the module page with this guard
    /// green.
    ///
    /// The search runs over [`code_mask`], so this comment and the message below
    /// do not refuse the file they live in, and a macro named in a comment or a
    /// string is not a definition. A real one is refused wherever it starts:
    /// indented, at a line start, or with space between the tokens. Both
    /// directions are measured - a macro in the test module reds, and this
    /// comment does not.
    fn refuse_macro(source: &str, site: &str) {
        assert!(
            !code_mask(source).contains("macro_rules"),
            "{site} defines a macro, and this guard reads one file's text: a pinned \
             body written inside a macro arm is a body the reader cannot follow to \
             the function that runs. Write the pinned function where the guard reads \
             it, or update this refusal."
        );
    }

    /// One file of this repository, read from the crate root.
    ///
    /// The walk is asserted, not trusted: the cross-crate paths join from the
    /// package root or the sibling `replen-base`, and a walk that resolved to
    /// nothing would make a cross-crate pin read a path that does not exist
    /// rather than red on the text it was written for. A missing file panics
    /// with the crate root, every component and the path it built.
    fn read(relative: &[&str]) -> String {
        let root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let mut path = relative
            .iter()
            .fold(root.clone(), |path, part| path.join(part));
        if !path.is_file()
            && let Some(tail_start) = relative.iter().position(|part| *part != "..")
        {
            let tail: std::path::PathBuf = relative[tail_start..]
                .iter()
                .fold(std::path::PathBuf::new(), |p, part| p.join(part));
            for ancestor in root.ancestors() {
                let mut found = None;
                for candidate in [
                    ancestor.join("replen-base").join(&tail),
                    ancestor.join("base").join(&tail),
                    ancestor.join("components/base").join(&tail),
                    ancestor.join("components/replen-base").join(&tail),
                ] {
                    if candidate.is_file() {
                        found = Some(candidate);
                        break;
                    }
                }
                if let Some(candidate) = found {
                    path = candidate;
                    break;
                }
            }
        }
        assert!(
            path.is_file(),
            "`{}` does not resolve to a file, walking {relative:?} from the crate root \
             `{}`: the cross-crate pins read replen-base from here, so a crate \
             that moved has to update this walk",
            path.display(),
            root.display()
        );
        std::fs::read_to_string(&path)
            .unwrap_or_else(|error| panic!("{} should read: {error}", path.display()))
    }

    /// The module doc states the presence guarantee as the daemon's rule, names
    /// the tests that hold it, and says why the type is not what holds it.
    ///
    /// The sentence this item removed - "`KeyPresence` has no member that can
    /// hold a key" - is false: `Unknown`'s `reason` is a `String` and the daemon
    /// fills it. The doc is pinned byte for byte, so a restatement, a deletion
    /// and an appended sentence all red: an equality has no phrasing to defeat.
    ///
    /// The tests the doc names are pinned too - their bodies, not their names -
    /// because a name is not evidence and eight rounds of reading a body to
    /// decide what it meant produced a green for every shape nobody pictured.
    /// A pinned body cannot be a different body, so `fake_json`, a negation over
    /// `path`, a gutted helper and a call after an early `return` are all edits
    /// to the pinned text.
    ///
    /// The definition itself is pinned to be the one that runs:
    /// [`pinned_body`] refuses a second mention of the signature, a pinned
    /// helper with any attribute above it, an item outside the live container,
    /// and a `use` item that binds a pinned name. A `#[cfg(any())]`-gated copy
    /// of the pinned text is still code, and a pin that reads it reads a dead
    /// twin - whether the twin is a function, a module holding one, or a no-op
    /// the call reaches through an alias.
    #[test]
    fn the_module_doc_states_the_guarantee_as_procedural_and_names_its_tests()
    -> Result<(), Box<dyn Error>> {
        let source = read(&["src", "server", "key_presence.rs"]);
        refuse_macro(&source, "src/server/key_presence.rs");
        assert_pinned(
            "the module doc of `src/server/key_presence.rs`",
            EXPECTED_DOC,
            &module_doc(&source),
        );

        assert!(
            is_test(&source, DAEMON_TEST),
            "`{DAEMON_TEST}` has to carry `#[test]`: a function that is not run holds \
             nothing, and the module doc says the guarantee is held by tests"
        );
        assert_pinned(
            "the body of `a_locked_store_is_unknown_with_a_reason_not_absent` in \
             src/server/key_presence.rs",
            EXPECTED_DAEMON_TEST,
            pinned_body(
                &source,
                "src/server/key_presence.rs",
                DAEMON_TEST,
                Pinned::UnitTest,
            ),
        );
        assert_pinned(
            "the body of `assert_no_value` in src/server/key_presence.rs",
            EXPECTED_NO_VALUE,
            pinned_body(
                &source,
                "src/server/key_presence.rs",
                NO_VALUE_CHECK,
                Pinned::UnitHelper,
            ),
        );

        let canary = read(&[
            "..",
            "replen-base",
            "src",
            "replen-secrets",
            "tests",
            "canary.rs",
        ]);
        refuse_macro(&canary, "replen-base/src/replen-secrets/tests/canary.rs");
        assert!(
            is_test(&canary, SECRETS_TEST),
            "`{SECRETS_TEST}` in replen-base/src/replen-secrets/tests/canary.rs has to carry `#[test]`"
        );
        assert_pinned(
            "the body of `redaction_covers_all_paths` in replen-base/src/replen-secrets/tests/canary.rs",
            EXPECTED_SECRETS_TEST,
            pinned_body(
                &canary,
                "replen-base/src/replen-secrets/tests/canary.rs",
                SECRETS_TEST,
                Pinned::IntegrationTest,
            ),
        );
        assert_pinned(
            "the body of `assert_clean` in replen-base/src/replen-secrets/tests/canary.rs",
            EXPECTED_ASSERT_CLEAN,
            pinned_body(
                &canary,
                "replen-base/src/replen-secrets/tests/canary.rs",
                ASSERT_CLEAN,
                Pinned::IntegrationHelper,
            ),
        );
        assert_pinned(
            "the body of `assert_redacted` in replen-base/src/replen-secrets/tests/canary.rs",
            EXPECTED_ASSERT_REDACTED,
            pinned_body(
                &canary,
                "replen-base/src/replen-secrets/tests/canary.rs",
                ASSERT_REDACTED,
                Pinned::IntegrationHelper,
            ),
        );

        Ok(())
    }
}
