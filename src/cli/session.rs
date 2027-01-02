//! The session id spelling the CLI's verbs share.
//!
//! `replen run` writes `sessions/<id>/` under the marker and `replen replay` reads
//! it, so the two verbs must resolve an identifier to the same path component. The rule lives
//! here once rather than in either verb: a second copy is a second spelling.
//!
//! A **full identifier** has more than one accepted spelling:
//! [`SessionId::parse`] takes an uppercased prefix or body and Crockford's `I`
//! and `L` aliases for `1` and `O` for `0`, because an identifier copied out of
//! a log or a shell should still resolve. The daemon spells its directory with
//! `SessionId`'s `to_string`, so a verb that kept the text it was given wrote
//! `SESS_...` where the daemon wrote `sess_...`, in the same `sessions/`
//! directory; for
//! `replen run` that also meant `run.lock` was a different file in each, which is
//! two writers over one session.
//!
//! A **short name** is not an identifier: `docs/protocol.md` makes its
//! directory the name itself, because `headless` is what a person can find.
//! Such a name is returned unchanged; only an argument that parses as a
//! [`SessionId`] is re-rendered.

use replen_base::replen_core::SessionId;

/// The path component a session is spelled with.
pub fn session_component(name: &str) -> String {
    SessionId::parse(name).map_or_else(|_| name.to_owned(), |session| session.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_identifier_alias_is_its_canonical_spelling() -> Result<(), String> {
        let canonical = SessionId::parse("sess_0000000000000000000000000a")
            .map_err(|error| error.to_string())?
            .to_string();
        let aliased = canonical.to_uppercase();
        assert_ne!(aliased, canonical, "the alias spelling must differ");
        assert_eq!(session_component(&aliased), canonical);
        assert_eq!(session_component(&canonical), canonical);
        Ok(())
    }

    #[test]
    fn a_short_name_is_kept_as_given() {
        for name in ["fixture", "headless", "run-2.1"] {
            assert_eq!(session_component(name), name);
        }
    }
}
