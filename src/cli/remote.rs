// SPDX-License-Identifier: MIT OR Apache-2.0
//! Remote access configuration, bearer tokens, pairing codes and audit logs.
//!
//! Remote serving is disabled unless `<state_dir>/remote.toml` explicitly
//! enables it with a real certificate and key. Loopback is the default; a
//! non-loopback bind additionally requires `allow_remote = true`. Tokens are
//! stored as BLAKE3 hashes in a mode-0600 file and printed once when issued.
//! Audit records carry principal ids and stable reasons, never token material.

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{SystemTime, UNIX_EPOCH};

use replen_base::replen_config::Layers;
use replen_base::replen_proto::auth::{
    AuthAudit, AuthFailure, AuthGrant, Authenticator, Principal, SCOPE_ADMIN, SCOPE_READ,
    SCOPE_WRITE,
};
use serde::{Deserialize, Serialize};

use crate::cli::output;

/// Configuration file under the workspace state directory.
pub const CONFIG_FILE: &str = "remote.toml";
/// Token and pairing store under the state directory.
pub const TOKENS_FILE: &str = "remote/tokens.toml";
/// Audit log under the state directory.
pub const AUDIT_FILE: &str = "remote/audit.log";

pub const USAGE: &str = "\
usage: replen remote <verb> [options]

Manage the opt-in authenticated TLS remote protocol listener. Remote access is
disabled unless configured; loopback Unix sockets remain the safe default.

verbs:
  status                 show remote configuration and token counts
  configure              write remote.toml and explicitly enable the listener
  disable                set enabled = false in remote.toml
  issue <name>           issue a bearer token (printed once) with scopes
  list                   list token ids, names, scopes, expiry and revocation
  revoke <id>            revoke a token immediately
  rotate <id>            replace a token's secret, returning the new token once
  pair <name>            create a short-lived one-time pairing code (printed once)

options:
  --root <dir>           workspace root (default: current directory)
  --bind <addr:port>     listener address for configure (default 127.0.0.1:8788)
  --cert <pem>           TLS certificate PEM chain for configure
  --key <pem>            TLS private key PEM for configure
  --allow-remote         allow a non-loopback bind (required for 0.0.0.0 or LAN)
  --scope <scope>        repeatable scope: read, write or admin
  --ttl <seconds>        token lifetime, or pairing-code lifetime (default 600)
  --max-connections-per-minute <n>  connection limit (default 60)
  -h, --help             this text

Tokens are read from stdin only by the protocol handshake, never by this CLI.
";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemoteConfig {
    pub enabled: bool,
    pub bind: String,
    pub cert: String,
    pub key: String,
    #[serde(default)]
    pub allow_remote: bool,
    #[serde(default = "default_max_connections")]
    pub max_connections_per_minute: u32,
}

const fn default_max_connections() -> u32 {
    60
}

impl RemoteConfig {
    /// Read the remote listener configuration, or `None` when it is absent.
    ///
    /// # Errors
    ///
    /// Returns a message when the file cannot be read or parsed.
    pub fn load(state_dir: &Path) -> Result<Option<Self>, String> {
        let path = state_dir.join(CONFIG_FILE);
        match std::fs::read_to_string(&path) {
            Ok(text) => toml::from_str(&text)
                .map(Some)
                .map_err(|error| format!("cannot parse {}: {error}", path.display())),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(format!("cannot read {}: {error}", path.display())),
        }
    }

    /// Persist the remote listener configuration with private permissions.
    ///
    /// # Errors
    ///
    /// Returns a message when the directory or file cannot be written.
    pub fn save(&self, state_dir: &Path) -> Result<(), String> {
        std::fs::create_dir_all(state_dir)
            .map_err(|error| format!("cannot create {}: {error}", state_dir.display()))?;
        let text = toml::to_string_pretty(self)
            .map_err(|error| format!("cannot encode remote config: {error}"))?;
        let path = state_dir.join(CONFIG_FILE);
        write_private(&path, &text)?;
        Ok(())
    }

    /// Validate an enabled remote listener before any socket is bound.
    ///
    /// # Errors
    ///
    /// Returns a message when the bind address, TLS files or limits are invalid.
    pub fn validate(&self) -> Result<SocketAddr, String> {
        let addr: SocketAddr = self
            .bind
            .parse()
            .map_err(|_| format!("remote bind '{}' is not an IP address and port", self.bind))?;
        if !self.enabled {
            return Ok(addr);
        }
        if !addr.ip().is_loopback() && !self.allow_remote {
            return Err(format!(
                "refusing non-loopback remote bind {addr} without allow_remote = true"
            ));
        }
        if self.cert.trim().is_empty() || self.key.trim().is_empty() {
            return Err(String::from(
                "remote access requires both cert and key (TLS is not optional)",
            ));
        }
        for (label, path) in [("cert", &self.cert), ("key", &self.key)] {
            let metadata = std::fs::metadata(path)
                .map_err(|error| format!("remote {label} {path} is not readable: {error}"))?;
            if !metadata.is_file() {
                return Err(format!("remote {label} {path} is not a regular file"));
            }
        }
        if self.max_connections_per_minute == 0 {
            return Err(String::from(
                "max_connections_per_minute must be greater than zero",
            ));
        }
        Ok(addr)
    }
}

fn write_private(path: &Path, text: &str) -> Result<(), String> {
    #[cfg(unix)]
    use std::io::Write as _;
    #[cfg(unix)]
    use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("cannot create {}: {error}", parent.display()))?;
        #[cfg(unix)]
        {
            let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
        }
    }
    if let Ok(metadata) = std::fs::symlink_metadata(path)
        && metadata.file_type().is_symlink()
    {
        return Err(format!("{} is a symbolic link", path.display()));
    }
    #[cfg(unix)]
    {
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .mode(0o600)
            .open(path)
            .map_err(|error| format!("cannot write {}: {error}", path.display()))?;
        file.write_all(text.as_bytes())
            .map_err(|error| format!("cannot write {}: {error}", path.display()))?;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
            .map_err(|error| format!("cannot set mode on {}: {error}", path.display()))?;
    }
    #[cfg(not(unix))]
    {
        std::fs::write(path, text)
            .map_err(|error| format!("cannot write {}: {error}", path.display()))?;
    }
    Ok(())
}

/// Current wall-clock seconds since the Unix epoch.
#[must_use]
pub fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_secs())
}

fn random_hex(bytes: usize) -> Result<String, String> {
    use std::io::Read as _;
    let mut raw = vec![0u8; bytes];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut file| file.read_exact(&mut raw))
        .map_err(|error| format!("cannot read OS randomness: {error}"))?;
    let mut text = String::with_capacity(bytes * 2);
    for byte in raw {
        let _ = write!(text, "{byte:02x}");
    }
    Ok(text)
}

fn hash_secret(secret: &str) -> String {
    blake3::hash(secret.as_bytes()).to_hex().to_string()
}

fn normalize_scopes(scopes: &[String]) -> Result<Vec<String>, String> {
    if scopes.is_empty() {
        return Err(String::from(
            "at least one --scope is required (read, write or admin)",
        ));
    }
    let mut set = BTreeSet::new();
    for scope in scopes {
        match scope.as_str() {
            value if value == SCOPE_READ || value == SCOPE_WRITE || value == SCOPE_ADMIN => {
                set.insert(scope.clone());
            }
            other => return Err(format!("unknown scope '{other}'; use read, write or admin")),
        }
    }
    Ok(set.into_iter().collect())
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TokenFile {
    #[serde(default = "default_schema")]
    pub schema_version: u32,
    #[serde(default)]
    pub tokens: Vec<TokenRecord>,
    #[serde(default)]
    pub pairing: Vec<PairingRecord>,
}

const fn default_schema() -> u32 {
    1
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TokenRecord {
    pub id: String,
    pub name: String,
    pub hash: String,
    pub scopes: Vec<String>,
    pub created_unix: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_unix: Option<u64>,
    #[serde(default)]
    pub revoked: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PairingRecord {
    pub id: String,
    pub name: String,
    pub hash: String,
    pub scopes: Vec<String>,
    pub expires_unix: u64,
    #[serde(default)]
    pub used: bool,
}

impl TokenFile {
    /// Read the token and pairing store, or an empty store when it is absent.
    ///
    /// # Errors
    ///
    /// Returns a message when the file cannot be read or parsed.
    pub fn load(state_dir: &Path) -> Result<Self, String> {
        let path = state_dir.join(TOKENS_FILE);
        match std::fs::read_to_string(&path) {
            Ok(text) => toml::from_str(&text)
                .map_err(|error| format!("cannot parse {}: {error}", path.display())),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Self {
                schema_version: 1,
                tokens: Vec::new(),
                pairing: Vec::new(),
            }),
            Err(error) => Err(format!("cannot read {}: {error}", path.display())),
        }
    }

    fn save(&self, state_dir: &Path) -> Result<(), String> {
        let text = toml::to_string_pretty(self)
            .map_err(|error| format!("cannot encode token store: {error}"))?;
        write_private(&state_dir.join(TOKENS_FILE), &text)
    }

    /// Issue a bearer token and return its record and one-time secret.
    ///
    /// # Errors
    ///
    /// Returns a message when randomness cannot be read or the store cannot be saved.
    pub fn issue(
        &mut self,
        state_dir: &Path,
        name: &str,
        scopes: Vec<String>,
        ttl: Option<u64>,
        now: u64,
    ) -> Result<(TokenRecord, String), String> {
        let raw = format!("atm_{}", random_hex(32)?);
        let id = format!("tok_{}", random_hex(6)?);
        let record = TokenRecord {
            id,
            name: name.to_owned(),
            hash: hash_secret(&raw),
            scopes,
            created_unix: now,
            expires_unix: ttl.map(|ttl| now.saturating_add(ttl)),
            revoked: false,
        };
        self.tokens.push(record.clone());
        self.save(state_dir)?;
        Ok((record, raw))
    }

    /// Replace an existing token's secret and return its record and new secret.
    ///
    /// # Errors
    ///
    /// Returns a message when the id is unknown, randomness cannot be read or the
    /// store cannot be saved.
    pub fn rotate(
        &mut self,
        state_dir: &Path,
        id: &str,
        scopes: Option<Vec<String>>,
        ttl: Option<u64>,
        now: u64,
    ) -> Result<(TokenRecord, String), String> {
        let raw = format!("atm_{}", random_hex(32)?);
        let Some(record) = self.tokens.iter_mut().find(|token| token.id == id) else {
            return Err(format!("no token with id '{id}'"));
        };
        record.hash = hash_secret(&raw);
        if let Some(scopes) = scopes {
            record.scopes = scopes;
        }
        record.created_unix = now;
        record.expires_unix = ttl.map(|ttl| now.saturating_add(ttl));
        record.revoked = false;
        let summary = record.clone();
        self.save(state_dir)?;
        Ok((summary, raw))
    }

    /// Mark an existing token as revoked.
    ///
    /// # Errors
    ///
    /// Returns a message when the id is unknown or the store cannot be saved.
    pub fn revoke(&mut self, state_dir: &Path, id: &str) -> Result<(), String> {
        let Some(record) = self.tokens.iter_mut().find(|token| token.id == id) else {
            return Err(format!("no token with id '{id}'"));
        };
        record.revoked = true;
        self.save(state_dir)
    }

    /// Create a short-lived one-time pairing code and return it once.
    ///
    /// # Errors
    ///
    /// Returns a message when randomness cannot be read or the store cannot be saved.
    pub fn pair(
        &mut self,
        state_dir: &Path,
        name: &str,
        scopes: Vec<String>,
        ttl: u64,
        now: u64,
    ) -> Result<String, String> {
        let code = format!("pair_{}", random_hex(16)?);
        let id = format!("pair_{}", random_hex(5)?);
        self.pairing.push(PairingRecord {
            id,
            name: name.to_owned(),
            hash: hash_secret(&code),
            scopes,
            expires_unix: now.saturating_add(ttl),
            used: false,
        });
        self.save(state_dir)?;
        Ok(code)
    }

    /// Authenticate one bearer token or exchange a single-use pairing code.
    ///
    /// # Errors
    ///
    /// Returns the refusal when the token or pairing code is invalid, revoked,
    /// replayed, expired or cannot be generated.
    pub fn authenticate(&mut self, token: &str, now: u64) -> Result<AuthGrant, AuthFailure> {
        let hash = hash_secret(token);
        if token.starts_with("pair_") {
            let Some(index) = self.pairing.iter().position(|record| record.hash == hash) else {
                return Err(AuthFailure::Invalid);
            };
            if self.pairing[index].used {
                return Err(AuthFailure::Replayed);
            }
            if self.pairing[index].expires_unix <= now {
                return Err(AuthFailure::Expired);
            }
            self.pairing[index].used = true;
            let name = self.pairing[index].name.clone();
            let scopes = self.pairing[index].scopes.clone();
            let raw = format!("atm_{}", random_hex(32).map_err(|_| AuthFailure::Invalid)?);
            let id = format!("tok_{}", random_hex(6).map_err(|_| AuthFailure::Invalid)?);
            let record = TokenRecord {
                id: id.clone(),
                name,
                hash: hash_secret(&raw),
                scopes: scopes.clone(),
                created_unix: now,
                expires_unix: None,
                revoked: false,
            };
            self.tokens.push(record);
            return Ok(AuthGrant {
                principal: Principal::new(id, scopes),
                issued_token: Some(raw),
            });
        }
        let Some(record) = self.tokens.iter().find(|record| record.hash == hash) else {
            return Err(AuthFailure::Invalid);
        };
        if record.revoked {
            return Err(AuthFailure::Revoked);
        }
        if record.expires_unix.is_some_and(|expires| expires <= now) {
            return Err(AuthFailure::Expired);
        }
        Ok(AuthGrant::new(Principal::new(
            record.id.clone(),
            record.scopes.clone(),
        )))
    }

    /// Persist state after an authenticator mutated it (pairing exchange).
    ///
    /// # Errors
    ///
    /// Returns the authentication refusal, or an invalid refusal when the store
    /// cannot be saved.
    pub fn authenticate_and_save(
        &mut self,
        state_dir: &Path,
        token: &str,
        now: u64,
    ) -> Result<AuthGrant, AuthFailure> {
        let grant = self.authenticate(token, now)?;
        self.save(state_dir).map_err(|_| AuthFailure::Invalid)?;
        Ok(grant)
    }
}

/// Authenticator backed by the state directory's token store and audit log.
#[derive(Clone, Debug)]
pub struct RemoteAuthenticator {
    state_dir: PathBuf,
}

impl RemoteAuthenticator {
    #[must_use]
    pub const fn new(state_dir: PathBuf) -> Self {
        Self { state_dir }
    }

    fn append_audit(&self, event: AuthAudit<'_>) {
        let path = self.state_dir.join(AUDIT_FILE);
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
            }
        }
        let line = serde_json::json!({
            "ts_unix": now_unix(),
            "action": event.action,
            "principal": event.principal,
            "outcome": event.outcome,
            "reason": event.reason,
        });
        let mut text = line.to_string();
        text.push('\n');
        #[cfg(unix)]
        {
            use std::io::Write as _;
            use std::os::unix::fs::OpenOptionsExt as _;
            if let Ok(mut file) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .mode(0o600)
                .open(&path)
            {
                let _ = file.write_all(text.as_bytes());
            }
        }
        #[cfg(not(unix))]
        {
            use std::io::Write as _;
            if let Ok(mut file) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&path)
            {
                let _ = file.write_all(text.as_bytes());
            }
        }
    }
}

impl Authenticator for RemoteAuthenticator {
    fn authenticate(&self, token: &str) -> Result<AuthGrant, AuthFailure> {
        let mut store = TokenFile::load(&self.state_dir).map_err(|_| AuthFailure::Invalid)?;
        store.authenticate_and_save(&self.state_dir, token, now_unix())
    }

    fn audit(&self, event: AuthAudit<'_>) {
        self.append_audit(event);
    }
}

fn state_dir_for(root: &Path) -> Result<PathBuf, String> {
    let layers = Layers::discover(root, None);
    let resolved = replen_base::replen_config::resolve(&layers)
        .map_err(|error| format!("cannot resolve configuration: {error}"))?;
    replen_base::replen_config::state_dir(&resolved)
        .map_err(|error| format!("cannot resolve state dir: {error}"))
}

#[derive(Debug)]
struct CliArgs {
    verb: Option<String>,
    positional: Option<String>,
    root: PathBuf,
    bind: String,
    cert: String,
    key: String,
    allow_remote: bool,
    scopes: Vec<String>,
    ttl: Option<u64>,
    max_connections: Option<u32>,
    help: bool,
}

fn parse_args<I, S>(args: I) -> Result<CliArgs, String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut parsed = CliArgs {
        verb: None,
        positional: None,
        root: std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
        bind: String::from("127.0.0.1:8788"),
        cert: String::new(),
        key: String::new(),
        allow_remote: false,
        scopes: Vec::new(),
        ttl: None,
        max_connections: None,
        help: false,
    };
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        let arg = arg.as_ref();
        let mut next = |option: &str| -> Result<String, String> {
            args.next()
                .map(|value| value.as_ref().to_owned())
                .ok_or_else(|| format!("{option} needs a value"))
        };
        match arg {
            "-h" | "--help" => parsed.help = true,
            "--root" => parsed.root = PathBuf::from(next("--root")?),
            "--bind" => parsed.bind = next("--bind")?,
            "--cert" => parsed.cert = next("--cert")?,
            "--key" => parsed.key = next("--key")?,
            "--allow-remote" => parsed.allow_remote = true,
            "--scope" => parsed.scopes.push(next("--scope")?),
            "--ttl" => {
                let value = next("--ttl")?;
                parsed.ttl = Some(
                    value
                        .parse()
                        .map_err(|_| format!("--ttl value '{value}' is not a number"))?,
                );
            }
            "--max-connections-per-minute" => {
                let value = next("--max-connections-per-minute")?;
                parsed.max_connections = Some(value.parse().map_err(|_| {
                    format!("--max-connections-per-minute value '{value}' is not a number")
                })?);
            }
            option if option.starts_with('-') => {
                return Err(format!("unknown option '{option}'"));
            }
            word => {
                if parsed.verb.is_none() {
                    parsed.verb = Some(word.to_owned());
                } else if parsed.positional.is_none() {
                    parsed.positional = Some(word.to_owned());
                } else {
                    return Err(format!("unexpected argument '{word}'"));
                }
            }
        }
    }
    Ok(parsed)
}

/// Run the `replen remote` verb.
pub fn main<I, S>(args: I) -> ExitCode
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let parsed = match parse_args(args) {
        Ok(parsed) => parsed,
        Err(error) => {
            output::err(&format!("replen remote: {error}\n\n{USAGE}"));
            return ExitCode::from(2);
        }
    };
    if parsed.help || parsed.verb.is_none() {
        output::out(USAGE);
        return if parsed.help {
            ExitCode::SUCCESS
        } else {
            ExitCode::from(2)
        };
    }
    let verb = parsed.verb.as_deref().unwrap_or_default();
    let state_dir = match state_dir_for(&parsed.root) {
        Ok(state_dir) => state_dir,
        Err(error) => {
            output::err(&format!("replen remote: {error}\n"));
            return ExitCode::from(2);
        }
    };
    let result = run_verb(&parsed, verb, &state_dir);
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            output::err(&format!("replen remote: {error}\n"));
            ExitCode::from(2)
        }
    }
}

fn show_status(state_dir: &Path) -> Result<(), String> {
    let config = RemoteConfig::load(state_dir)?;
    let store = TokenFile::load(state_dir)?;
    match config {
        Some(config) => output::out(&format!(
            "remote {} bind={} cert={} key={} allow_remote={} tokens={} revoked={} pairing={}\n",
            if config.enabled {
                "enabled"
            } else {
                "disabled"
            },
            config.bind,
            config.cert,
            config.key,
            config.allow_remote,
            store.tokens.len(),
            store.tokens.iter().filter(|token| token.revoked).count(),
            store.pairing.len(),
        )),
        None => output::out(&format!(
            "remote disabled (no {}); default loopback Unix socket only\n",
            state_dir.join(CONFIG_FILE).display()
        )),
    }
    Ok(())
}

fn configure_remote(parsed: &CliArgs, state_dir: &Path) -> Result<(), String> {
    if parsed.cert.is_empty() || parsed.key.is_empty() {
        return Err(String::from(
            "configure requires --cert <pem> and --key <pem>; TLS is required",
        ));
    }
    let config = RemoteConfig {
        enabled: true,
        bind: parsed.bind.clone(),
        cert: parsed.cert.clone(),
        key: parsed.key.clone(),
        allow_remote: parsed.allow_remote,
        max_connections_per_minute: parsed.max_connections.unwrap_or(60),
    };
    let addr = config.validate()?;
    config.save(state_dir)?;
    output::out(&format!(
        "remote enabled bind={addr} tls=required allow_remote={} max_connections_per_minute={}; restart replend serve to listen\n",
        config.allow_remote, config.max_connections_per_minute
    ));
    Ok(())
}

fn list_tokens(state_dir: &Path) -> Result<(), String> {
    let store = TokenFile::load(state_dir)?;
    for token in &store.tokens {
        output::out(&format!(
            "{} name={} scopes={} created={} expires={} revoked={}\n",
            token.id,
            token.name,
            token.scopes.join(","),
            token.created_unix,
            token
                .expires_unix
                .map_or_else(|| String::from("never"), |value| value.to_string()),
            token.revoked
        ));
    }
    for pairing in &store.pairing {
        output::out(&format!(
            "{} name={} scopes={} pairing_expires={} used={}\n",
            pairing.id,
            pairing.name,
            pairing.scopes.join(","),
            pairing.expires_unix,
            pairing.used
        ));
    }
    Ok(())
}

fn run_verb(parsed: &CliArgs, verb: &str, state_dir: &Path) -> Result<(), String> {
    let now = now_unix();
    match verb {
        "status" => show_status(state_dir)?,
        "configure" => configure_remote(parsed, state_dir)?,
        "disable" => {
            let mut config = RemoteConfig::load(state_dir)?.unwrap_or_else(|| RemoteConfig {
                enabled: false,
                bind: String::from("127.0.0.1:8788"),
                cert: String::new(),
                key: String::new(),
                allow_remote: false,
                max_connections_per_minute: 60,
            });
            config.enabled = false;
            config.save(state_dir)?;
            output::out("remote disabled; restart replend serve to stop the listener\n");
        }
        "issue" => {
            let name = parsed
                .positional
                .as_deref()
                .ok_or_else(|| String::from("issue needs a token name"))?;
            let scopes = normalize_scopes(&parsed.scopes)?;
            let mut store = TokenFile::load(state_dir)?;
            let (record, raw) = store.issue(state_dir, name, scopes, parsed.ttl, now)?;
            output::out(&format!(
                "issued token id={} name={} scopes={} expires={}\n{raw}\n",
                record.id,
                record.name,
                record.scopes.join(","),
                record
                    .expires_unix
                    .map_or_else(|| String::from("never"), |value| value.to_string())
            ));
        }
        "rotate" => {
            let id = parsed
                .positional
                .as_deref()
                .ok_or_else(|| String::from("rotate needs a token id"))?;
            let scopes = if parsed.scopes.is_empty() {
                None
            } else {
                Some(normalize_scopes(&parsed.scopes)?)
            };
            let mut store = TokenFile::load(state_dir)?;
            let (record, raw) = store.rotate(state_dir, id, scopes, parsed.ttl, now)?;
            output::out(&format!(
                "rotated token id={} name={} scopes={} expires={}; old secret is now invalid\n{raw}\n",
                record.id,
                record.name,
                record.scopes.join(","),
                record
                    .expires_unix
                    .map_or_else(|| String::from("never"), |value| value.to_string())
            ));
        }
        "revoke" => {
            let id = parsed
                .positional
                .as_deref()
                .ok_or_else(|| String::from("revoke needs a token id"))?;
            let mut store = TokenFile::load(state_dir)?;
            store.revoke(state_dir, id)?;
            output::out(&format!("revoked token id={id}\n"));
        }
        "list" => list_tokens(state_dir)?,
        "pair" => {
            let name = parsed
                .positional
                .as_deref()
                .ok_or_else(|| String::from("pair needs a client name"))?;
            let scopes = normalize_scopes(&parsed.scopes)?;
            let ttl = parsed.ttl.unwrap_or(600);
            let mut store = TokenFile::load(state_dir)?;
            let code = store.pair(state_dir, name, scopes, ttl, now)?;
            output::out(&format!(
                "pairing code for {name} valid for {ttl}s; exchange once in hello.auth and store the returned token:\n{code}\n"
            ));
        }
        other => return Err(format!("unknown remote verb '{other}'\n\n{USAGE}")),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_issue_rotate_revoke_and_expiry_are_enforced() -> Result<(), String> {
        let dir = replen_base::replen_testkit::TempDir::new("remote-tokens")
            .map_err(|error| error.to_string())?;
        let state = dir.path();
        let mut store = TokenFile::default();
        let (record, raw) = store.issue(state, "laptop", vec![String::from("read")], None, 100)?;
        assert_eq!(
            store
                .authenticate(&raw, 100)
                .map(|grant| grant.principal.id),
            Ok(record.id.clone())
        );
        let (_, rotated) = store.rotate(
            state,
            &record.id,
            Some(vec![String::from("read")]),
            None,
            101,
        )?;
        let old = store
            .authenticate(&raw, 102)
            .err()
            .ok_or_else(|| String::from("old token must fail"))?;
        assert_eq!(old, AuthFailure::Invalid);
        assert!(store.authenticate(&rotated, 102).is_ok());
        store.revoke(state, &record.id)?;
        let revoked = store
            .authenticate(&rotated, 103)
            .err()
            .ok_or_else(|| String::from("revoked must fail"))?;
        assert_eq!(revoked, AuthFailure::Revoked);

        let (short, short_raw) =
            store.issue(state, "short", vec![String::from("read")], Some(10), 200)?;
        assert!(store.authenticate(&short_raw, 209).is_ok());
        let expired = store
            .authenticate(&short_raw, 210)
            .err()
            .ok_or_else(|| String::from("expiry must fail"))?;
        assert_eq!(expired, AuthFailure::Expired);
        assert_eq!(short.expires_unix, Some(210));
        Ok(())
    }

    #[test]
    fn pairing_code_exchanges_once_and_audit_never_contains_token() -> Result<(), String> {
        let dir = replen_base::replen_testkit::TempDir::new("remote-pair")
            .map_err(|error| error.to_string())?;
        let state = dir.path();
        let mut store = TokenFile::default();
        let code = store.pair(state, "browser", vec![String::from("read")], 60, 100)?;
        let first = store
            .authenticate(&code, 110)
            .map_err(|error| format!("pairing code accepted: {error:?}"))?;
        let issued = first
            .issued_token
            .ok_or_else(|| String::from("durable token issued"))?;
        assert!(
            store.authenticate(&code, 111).is_err(),
            "pairing replay must fail"
        );
        assert!(store.authenticate(&issued, 112).is_ok());

        let auth = RemoteAuthenticator::new(state.to_path_buf());
        auth.audit(AuthAudit {
            action: "handshake",
            principal: Some(&first.principal.id),
            outcome: "ok",
            reason: "authenticated",
        });
        auth.audit(AuthAudit {
            action: "reauth",
            principal: Some(&first.principal.id),
            outcome: "denied",
            reason: "revoked_token",
        });
        let audit =
            std::fs::read_to_string(state.join(AUDIT_FILE)).map_err(|error| error.to_string())?;
        assert!(audit.contains(&first.principal.id), "{audit}");
        assert!(audit.contains("revoked_token"), "{audit}");
        assert!(!audit.contains(&issued), "audit leaked durable token");
        assert!(!audit.contains(&code), "audit leaked pairing code");
        Ok(())
    }

    #[test]
    fn remote_config_refuses_non_loopback_without_explicit_allow_and_requires_tls()
    -> Result<(), String> {
        let dir = replen_base::replen_testkit::TempDir::new("remote-config")
            .map_err(|error| error.to_string())?;
        let cert = dir.path().join("cert.pem");
        let key = dir.path().join("key.pem");
        std::fs::write(&cert, "cert").map_err(|e| e.to_string())?;
        std::fs::write(&key, "key").map_err(|e| e.to_string())?;
        let mut config = RemoteConfig {
            enabled: true,
            bind: String::from("0.0.0.0:8788"),
            cert: cert.display().to_string(),
            key: key.display().to_string(),
            allow_remote: false,
            max_connections_per_minute: 60,
        };
        let error = config
            .validate()
            .err()
            .ok_or_else(|| String::from("non-loopback must be refused"))?;
        assert!(error.contains("allow_remote"), "{error}");
        config.allow_remote = true;
        assert!(config.validate().is_ok());
        config.cert = String::new();
        let error = config
            .validate()
            .err()
            .ok_or_else(|| String::from("missing cert must be refused"))?;
        assert!(error.contains("cert and key"), "{error}");
        Ok(())
    }
}
