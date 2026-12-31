// SPDX-License-Identifier: MIT OR Apache-2.0
//! OAuth login, refresh and logout flows for `automata auth`.
//!
//! Login runs either the RFC 8252 loopback callback with PKCE S256 or the RFC
//! 8628 device-code flow. Tokens are written to the owner-only credentials
//! store (or OS keyring with `--keyring`) and refresh metadata lives in a
//! sibling 0600 file; output names providers, tail and sources, never token
//! values. HTTP requests go through `automata-net` so host policy, TLS and
//! response caps apply and form bodies never appear in argv or logs.

use std::io::{Read as _, Write as _};
use std::net::TcpListener;
use std::process::ExitCode;
use std::time::{SystemTime, UNIX_EPOCH};

use automata_net::{AllowRule, Client, IpPolicy, Method, NetworkMode, Policy, Request, Target};
use automata_secrets::oauth::{self, FormPoster, HttpReply, OAuthConfig, OAuthError, TokenSet};
use automata_secrets::{CredentialsFile, PROVIDER_NAME_RULE, Secret, SystemKeyring, auth};

use crate::output;

/// Options parsed for `auth login`.
#[derive(Debug)]
struct LoginOptions {
    provider: String,
    client_id: String,
    authorize_url: String,
    token_url: String,
    revoke_url: Option<String>,
    device_url: Option<String>,
    redirect_uri: String,
    scopes: Vec<String>,
    device: bool,
    keyring: bool,
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_secs())
}

fn metadata_file() -> Result<CredentialsFile, String> {
    let credentials = crate::auth::credentials_file()?;
    let directory = credentials
        .path()
        .parent()
        .ok_or_else(|| "credentials file has no parent directory".to_owned())?;
    Ok(CredentialsFile::at(directory.join("oauth-tokens.toml")))
}

fn parse_login(args: &[String]) -> Result<Option<LoginOptions>, String> {
    let mut provider: Option<String> = None;
    let mut client_id = None;
    let mut authorize_url = None;
    let mut token_url = None;
    let mut revoke_url = None;
    let mut device_url = None;
    let mut redirect_uri = None;
    let mut scopes = Vec::new();
    let mut device = false;
    let mut keyring = false;
    let mut index = 0;
    while index < args.len() {
        let arg = args[index].as_str();
        match arg {
            "-h" | "--help" => return Ok(None),
            "--device" => {
                device = true;
                index += 1;
            }
            "--keyring" => {
                keyring = true;
                index += 1;
            }
            "--client-id" | "--authorize-url" | "--token-url" | "--revoke-url" | "--device-url"
            | "--redirect-uri" | "--scope" => {
                let value = args
                    .get(index + 1)
                    .filter(|value| !value.is_empty())
                    .ok_or_else(|| format!("automata auth login: {arg} needs a value"))?
                    .clone();
                match arg {
                    "--client-id" => client_id = Some(value),
                    "--authorize-url" => authorize_url = Some(value),
                    "--token-url" => token_url = Some(value),
                    "--revoke-url" => revoke_url = Some(value),
                    "--device-url" => device_url = Some(value),
                    "--redirect-uri" => redirect_uri = Some(value),
                    "--scope" => scopes.push(value),
                    _ => {}
                }
                index += 2;
            }
            _ if arg.starts_with('-') => {
                return Err(format!(
                    "automata auth login: unknown option `{arg}`; use --help"
                ));
            }
            _ if provider.is_none() => {
                provider = Some(arg.to_owned());
                index += 1;
            }
            _ => {
                return Err("automata auth login: unexpected extra argument".to_owned());
            }
        }
    }
    let provider =
        provider.ok_or_else(|| "automata auth login: a provider is required".to_owned())?;
    if !automata_secrets::valid_provider_name(&provider) {
        return Err(format!("automata auth login: {PROVIDER_NAME_RULE}"));
    }
    let client_id =
        client_id.ok_or_else(|| "automata auth login: --client-id is required".to_owned())?;
    let authorize_url = authorize_url
        .ok_or_else(|| "automata auth login: --authorize-url is required".to_owned())?;
    let token_url =
        token_url.ok_or_else(|| "automata auth login: --token-url is required".to_owned())?;
    Ok(Some(LoginOptions {
        provider,
        client_id,
        authorize_url,
        token_url,
        revoke_url,
        device_url,
        redirect_uri: redirect_uri.unwrap_or_else(|| "http://127.0.0.1:0/callback".to_owned()),
        scopes,
        device,
        keyring,
    }))
}

/// HTTP form poster using the bounded `automata-net` client.
struct NetOAuthPoster;

impl FormPoster for NetOAuthPoster {
    fn post_form(&self, url: &str, form: &str) -> Result<HttpReply, OAuthError> {
        let target =
            Target::parse(url).map_err(|error| OAuthError::Transport(error.to_string()))?;
        let rule = AllowRule::host(target.host())
            .map_err(|error| OAuthError::Transport(error.to_string()))?
            .port(target.port());
        let mut policy = Policy::deny_all().allow(rule).allow_method(Method::Post);
        if target.scheme() == "http" {
            policy = policy.allow_http();
        }
        let directory = std::env::temp_dir().join(format!("automata-oauth-{}", std::process::id()));
        let mut client = Client::new(policy, NetworkMode::On, &directory)
            .map_err(|error| OAuthError::Transport(error.to_string()))?;
        if matches!(target.host(), "127.0.0.1" | "localhost" | "::1") {
            client = client.with_ip_policy(IpPolicy::with_loopback());
        }
        let request = Request::new(Method::Post, url)
            .header("Content-Type", "application/x-www-form-urlencoded")
            .header("Accept", "application/json")
            .body(form.as_bytes().to_vec());
        let response = client
            .send(&request)
            .map_err(|error| OAuthError::Transport(error.to_string()))?;
        let status = response.status();
        let retry_after_seconds = response
            .headers()
            .get("retry-after")
            .and_then(|value| value.trim().parse::<u64>().ok());
        let path = response.body().path().to_path_buf();
        let body = std::fs::read(&path)
            .map_err(|error| OAuthError::Transport(format!("cannot read OAuth reply: {error}")))?;
        let _ = std::fs::remove_file(&path);
        Ok(HttpReply {
            status,
            retry_after_seconds,
            body,
        })
    }
}

/// Entry point for `login`, `refresh` and `logout`.
pub fn main(verb: &str, args: &[String]) -> ExitCode {
    match verb {
        "login" => login(args),
        "refresh" => refresh(args),
        "logout" => logout(args),
        _ => ExitCode::from(2),
    }
}

#[derive(Debug)]
struct StoredOAuth {
    config: OAuthConfig,
    device_url: Option<String>,
    storage: String,
    refresh_token: Option<Secret>,
    expires_at: Option<u64>,
}

#[derive(Clone, Copy)]
enum TokenStorage {
    Keyring,
    File,
}

fn store_access_token(
    storage: TokenStorage,
    provider: &str,
    access_token: &str,
) -> Result<(), String> {
    if matches!(storage, TokenStorage::Keyring) {
        auth::set_keyring(
            &SystemKeyring,
            "automata",
            provider,
            access_token.as_bytes(),
        )
        .map(|_| ())
        .map_err(|error| error.to_string())
    } else {
        let file = crate::auth::credentials_file()?;
        auth::set(&file, provider, access_token.as_bytes())
            .map(|_| ())
            .map_err(|error| error.to_string())
    }
}

fn save_metadata(provider: &str, stored: &StoredOAuth) -> Result<(), String> {
    let file = metadata_file()?;
    let mut credentials = file.read().map_err(|error| error.to_string())?;
    let value = serde_json::json!({
        "client_id": stored.config.client_id,
        "authorize_url": stored.config.authorization_endpoint,
        "token_url": stored.config.token_endpoint,
        "revoke_url": stored.config.revocation_endpoint,
        "device_url": stored.device_url,
        "redirect_uri": stored.config.redirect_uri,
        "scopes": stored.config.scopes,
        "storage": stored.storage,
        "refresh_token": stored.refresh_token.as_ref().map(Secret::expose),
        "expires_at": stored.expires_at,
    });
    let text = serde_json::to_string(&value).map_err(|error| error.to_string())?;
    credentials.insert(provider, Secret::new(text));
    file.write(&credentials).map_err(|error| error.to_string())
}

fn optional_text(value: &serde_json::Value, key: &str) -> Option<String> {
    value
        .get(key)
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned)
}

fn load_metadata(provider: &str) -> Result<Option<StoredOAuth>, String> {
    let file = metadata_file()?;
    let credentials = file.read().map_err(|error| error.to_string())?;
    let Some(secret) = credentials.secret_for(provider) else {
        return Ok(None);
    };
    let value: serde_json::Value = serde_json::from_str(secret.expose())
        .map_err(|_| "OAuth metadata is malformed".to_owned())?;
    let required = |key: &str| -> Result<String, String> {
        optional_text(&value, key)
            .filter(|text| !text.is_empty())
            .ok_or_else(|| format!("OAuth metadata lacks `{key}`; log in again"))
    };
    let scopes = value
        .get("scopes")
        .and_then(serde_json::Value::as_array)
        .map_or_default(|items| {
            items
                .iter()
                .filter_map(serde_json::Value::as_str)
                .map(str::to_owned)
                .collect()
        });
    let config = OAuthConfig {
        client_id: required("client_id")?,
        authorization_endpoint: optional_text(&value, "authorize_url").unwrap_or_default(),
        token_endpoint: required("token_url")?,
        revocation_endpoint: optional_text(&value, "revoke_url"),
        device_authorization_endpoint: optional_text(&value, "device_url"),
        redirect_uri: optional_text(&value, "redirect_uri").unwrap_or_default(),
        scopes,
    };
    Ok(Some(StoredOAuth {
        config,
        device_url: optional_text(&value, "device_url"),
        storage: optional_text(&value, "storage").unwrap_or_else(|| "file".to_owned()),
        refresh_token: optional_text(&value, "refresh_token").map(Secret::new),
        expires_at: value.get("expires_at").and_then(serde_json::Value::as_u64),
    }))
}

fn bind_callback(uri: &str) -> Result<(TcpListener, String), String> {
    let rest = uri
        .strip_prefix("http://")
        .ok_or_else(|| "OAuth redirect URI must be an http loopback address".to_owned())?;
    let (authority, path) = rest
        .split_once('/')
        .map_or((rest, ""), |(authority, path)| (authority, path));
    let (host, port) = authority
        .rsplit_once(':')
        .ok_or_else(|| "OAuth redirect URI needs an explicit port".to_owned())?;
    if !matches!(host, "127.0.0.1" | "localhost" | "[::1]") {
        return Err("OAuth redirect URI must be an http loopback address".to_owned());
    }
    let port = port
        .parse::<u16>()
        .map_err(|_| "invalid redirect port".to_owned())?;
    let listener = TcpListener::bind((host.trim_matches(['[', ']']), port))
        .map_err(|error| error.to_string())?;
    let actual = listener
        .local_addr()
        .map_err(|error| error.to_string())?
        .port();
    let actual_uri = format!("http://{host}:{actual}/{path}");
    Ok((listener, actual_uri))
}

fn read_callback(listener: &TcpListener) -> Result<String, String> {
    let (mut stream, _) = listener.accept().map_err(|error| error.to_string())?;
    let mut buffer = Vec::new();
    let mut chunk = [0_u8; 2048];
    loop {
        let read = stream.read(&mut chunk).map_err(|error| error.to_string())?;
        if read == 0 {
            break;
        }
        buffer.extend_from_slice(&chunk[..read]);
        if buffer.windows(4).any(|window| window == b"\r\n\r\n") || buffer.len() > 16_384 {
            break;
        }
    }
    let request = String::from_utf8_lossy(&buffer);
    let target = request
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .unwrap_or_default();
    let query = target
        .split_once('?')
        .map_or(String::new(), |(_, query)| query.to_owned());
    let succeeded = query.contains("code=");
    let (status, body) = if succeeded {
        (
            "200 OK",
            "<html><body>Authorization complete. You may close this window.</body></html>",
        )
    } else {
        (
            "400 Bad Request",
            "<html><body>Authorization failed. Return to the terminal.</body></html>",
        )
    };
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(response.as_bytes());
    let _ = stream.flush();
    Ok(query)
}

fn loopback_login(config: &mut OAuthConfig) -> Result<TokenSet, String> {
    let (listener, redirect_uri) = bind_callback(&config.redirect_uri)?;
    config.redirect_uri = redirect_uri;
    let request =
        oauth::AuthorizationRequest::generate(config).map_err(|error| error.to_string())?;
    output::out(&format!("open this URL to authorize:\n{}\n", request.url));
    output::err("waiting for the loopback callback...\n");
    let query = read_callback(&listener)?;
    let code = oauth::parse_callback(&request.state, &query)
        .map_err(|error| format!("{} ({})", error, error.code()))?;
    oauth::exchange_authorization_code(
        config,
        &NetOAuthPoster,
        &code,
        request.pkce.verifier(),
        now_unix(),
    )
    .map_err(|error| format!("{} ({})", error, error.code()))
}

fn device_login(config: &OAuthConfig) -> Result<TokenSet, String> {
    let device = oauth::request_device_authorization(config, &NetOAuthPoster)
        .map_err(|error| error.to_string())?;
    output::out(&format!(
        "open {} and enter code {} (expires in {}s)\n",
        device.verification_uri(),
        device.user_code(),
        device.expires_in()
    ));
    let mut interval = device.interval();
    loop {
        match oauth::poll_device_token(config, &NetOAuthPoster, device.device_code(), now_unix())
            .map_err(|error| error.to_string())?
        {
            oauth::DevicePollOutcome::Token(tokens) => return Ok(tokens),
            oauth::DevicePollOutcome::Pending => {}
            oauth::DevicePollOutcome::SlowDown { interval_seconds } => {
                interval = interval_seconds;
            }
            oauth::DevicePollOutcome::Expired => {
                return Err("device code expired; run auth login again".to_owned());
            }
            oauth::DevicePollOutcome::Denied => {
                return Err("authorization was denied".to_owned());
            }
        }
        std::thread::sleep(std::time::Duration::from_secs(interval.max(1)));
    }
}

fn login(args: &[String]) -> ExitCode {
    let options = match parse_login(args) {
        Ok(Some(options)) => options,
        Ok(None) => {
            output::out(crate::auth::USAGE);
            return ExitCode::SUCCESS;
        }
        Err(message) => {
            output::err(&format!("{message}\n"));
            return ExitCode::from(2);
        }
    };
    let mut config = OAuthConfig {
        client_id: options.client_id.clone(),
        authorization_endpoint: options.authorize_url.clone(),
        token_endpoint: options.token_url.clone(),
        revocation_endpoint: options.revoke_url.clone(),
        device_authorization_endpoint: options.device_url.clone(),
        redirect_uri: options.redirect_uri.clone(),
        scopes: options.scopes.clone(),
    };
    let tokens = if options.device {
        device_login(&config)
    } else {
        loopback_login(&mut config)
    };
    let tokens = match tokens {
        Ok(tokens) => tokens,
        Err(message) => {
            output::err(&format!("automata auth login: {message}\n"));
            return ExitCode::from(2);
        }
    };
    let stored = StoredOAuth {
        config,
        device_url: options.device_url.clone(),
        storage: if options.keyring { "keyring" } else { "file" }.to_owned(),
        refresh_token: tokens
            .refresh_token()
            .map(|token| Secret::new(token.expose())),
        expires_at: tokens.expires_at(),
    };
    if let Err(message) = store_access_token(
        if options.keyring {
            TokenStorage::Keyring
        } else {
            TokenStorage::File
        },
        &options.provider,
        tokens.access_token(),
    ) {
        output::err(&format!("automata auth login: {message}\n"));
        return ExitCode::from(2);
    }
    if let Err(message) = save_metadata(&options.provider, &stored) {
        output::err(&format!("automata auth login: {message}\n"));
        return ExitCode::from(2);
    }
    output::out(&format!(
        "logged in {} ({})\n",
        options.provider,
        if options.keyring {
            "OS keyring"
        } else {
            "credentials file"
        }
    ));
    ExitCode::SUCCESS
}

fn single_provider(verb: &str, args: &[String]) -> Result<Option<String>, String> {
    let mut provider = None;
    for arg in args {
        match arg.as_str() {
            "-h" | "--help" => return Ok(None),
            _ if arg.starts_with('-') => {
                return Err(format!("automata auth {verb}: unknown option `{arg}`"));
            }
            _ if provider.is_none() => provider = Some(arg.clone()),
            _ => return Err(format!("automata auth {verb}: unexpected extra argument")),
        }
    }
    provider
        .map(Some)
        .ok_or_else(|| format!("automata auth {verb}: a provider is required"))
}

fn refresh(args: &[String]) -> ExitCode {
    let provider = match single_provider("refresh", args) {
        Ok(Some(provider)) => provider,
        Ok(None) => {
            output::out(crate::auth::USAGE);
            return ExitCode::SUCCESS;
        }
        Err(message) => {
            output::err(&format!("{message}\n"));
            return ExitCode::from(2);
        }
    };
    let mut stored = match load_metadata(&provider) {
        Ok(Some(stored)) => stored,
        Ok(None) => {
            output::err(&format!(
                "automata auth refresh: no OAuth session for {provider}; run `automata auth login {provider}`\n"
            ));
            return ExitCode::from(1);
        }
        Err(message) => {
            output::err(&format!("automata auth refresh: {message}\n"));
            return ExitCode::from(2);
        }
    };
    let Some(refresh_token) = stored.refresh_token.as_ref() else {
        output::err(&format!(
            "automata auth refresh: {provider} has no refresh token\n"
        ));
        return ExitCode::from(1);
    };
    let refreshed = match oauth::refresh_access_token(
        &stored.config,
        &NetOAuthPoster,
        refresh_token,
        now_unix(),
    ) {
        Ok(tokens) => tokens,
        Err(error) => {
            output::err(&format!(
                "automata auth refresh: {} ({})\n",
                error,
                error.code()
            ));
            return ExitCode::from(2);
        }
    };
    let storage = if stored.storage == "keyring" {
        TokenStorage::Keyring
    } else {
        TokenStorage::File
    };
    if let Err(message) = store_access_token(storage, &provider, refreshed.access_token()) {
        output::err(&format!("automata auth refresh: {message}\n"));
        return ExitCode::from(2);
    }
    if let Some(new_token) = refreshed.refresh_token() {
        stored.refresh_token = Some(Secret::new(new_token.expose()));
    }
    stored.expires_at = refreshed.expires_at();
    if let Err(message) = save_metadata(&provider, &stored) {
        output::err(&format!("automata auth refresh: {message}\n"));
        return ExitCode::from(2);
    }
    output::out(&format!("refreshed {provider}\n"));
    ExitCode::SUCCESS
}

fn logout(args: &[String]) -> ExitCode {
    let provider = match single_provider("logout", args) {
        Ok(Some(provider)) => provider,
        Ok(None) => {
            output::out(crate::auth::USAGE);
            return ExitCode::SUCCESS;
        }
        Err(message) => {
            output::err(&format!("{message}\n"));
            return ExitCode::from(2);
        }
    };
    let stored = match load_metadata(&provider) {
        Ok(stored) => stored,
        Err(message) => {
            output::err(&format!("automata auth logout: {message}\n"));
            return ExitCode::from(2);
        }
    };
    let mut keyring = false;
    if let Some(stored) = &stored {
        keyring = stored.storage == "keyring";
        if stored.config.revocation_endpoint.is_some()
            && let Some(refresh_token) = stored.refresh_token.as_ref()
            && let Err(error) = oauth::revoke_token(
                &stored.config,
                &NetOAuthPoster,
                refresh_token,
                "refresh_token",
            )
        {
            output::err(&format!(
                "automata auth logout: revocation failed: {} ({})\n",
                error,
                error.code()
            ));
            return ExitCode::from(2);
        }
    }
    if keyring {
        let _ = auth::remove_keyring(&SystemKeyring, "automata", &provider);
    } else if let Ok(file) = crate::auth::credentials_file() {
        let _ = auth::remove(&file, &provider);
    }
    if stored.is_some()
        && let Ok(file) = metadata_file()
        && let Err(error) = auth::remove(&file, &provider)
    {
        output::err(&format!("automata auth logout: {error}\n"));
        return ExitCode::from(2);
    }
    output::out(&format!("logged out {provider}\n"));
    ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| (*item).to_owned()).collect()
    }

    #[test]
    fn login_parser_requires_endpoints_and_accepts_scopes() -> Result<(), Box<dyn std::error::Error>>
    {
        let parsed = parse_login(&args(&[
            "demo",
            "--client-id",
            "client-1",
            "--authorize-url",
            "https://auth.example/authorize",
            "--token-url",
            "https://auth.example/token",
            "--scope",
            "openid",
            "--scope",
            "offline_access",
            "--redirect-uri",
            "http://127.0.0.1:0/callback",
        ]))?
        .ok_or("parse login options")?;
        assert_eq!(parsed.provider, "demo");
        assert_eq!(parsed.scopes, vec!["openid", "offline_access"]);
        assert!(!parsed.device && !parsed.keyring);
        assert!(
            parse_login(&args(&["demo", "--client-id", "c"]))
                .err()
                .ok_or("missing endpoints")?
                .contains("--authorize-url")
        );
        assert!(parse_login(&args(&["--help"]))?.is_none());
        Ok(())
    }

    #[test]
    fn metadata_round_trip_never_prints_tokens() {
        let stored = StoredOAuth {
            config: OAuthConfig {
                client_id: "client".to_owned(),
                authorization_endpoint: "https://auth.example/authorize".to_owned(),
                token_endpoint: "https://auth.example/token".to_owned(),
                revocation_endpoint: Some("https://auth.example/revoke".to_owned()),
                device_authorization_endpoint: None,
                redirect_uri: "http://127.0.0.1:8080/callback".to_owned(),
                scopes: vec!["openid".to_owned()],
            },
            device_url: None,
            storage: "file".to_owned(),
            refresh_token: Some(Secret::new("refresh-secret-0123456789")),
            expires_at: Some(42),
        };
        let value = serde_json::json!({
            "client_id": stored.config.client_id,
            "authorize_url": stored.config.authorization_endpoint,
            "token_url": stored.config.token_endpoint,
            "revoke_url": stored.config.revocation_endpoint,
            "redirect_uri": stored.config.redirect_uri,
            "scopes": stored.config.scopes,
            "storage": stored.storage,
            "refresh_token": stored.refresh_token.as_ref().map(Secret::expose),
            "expires_at": stored.expires_at,
        });
        let secret = Secret::new(value.to_string());
        assert!(!format!("{secret:?}").contains("refresh-secret"));
        assert!(!format!("{stored:?}").contains("refresh-secret"));
    }
}
