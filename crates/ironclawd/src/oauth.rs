use crate::private_store::{read_private_json, write_private_json};
use base64::Engine as _;
use rand::Rng;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::Mutex;

const CREDENTIAL_FILE_VERSION: u32 = 1;
const DEFAULT_TOKEN_LIFETIME_SECONDS: u64 = 3600;
const TOKEN_EXPIRY_SKEW: Duration = Duration::from_secs(60);
const LOOPBACK_TIMEOUT: Duration = Duration::from_secs(300);
const LOOPBACK_READ_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Clone, PartialEq, Eq)]
pub struct AuthConnectCommand {
    pub provider: String,
    pub credential: String,
    pub scopes: Vec<String>,
    pub client_id: String,
    pub client_secret: Option<String>,
    pub authorization_endpoint: Option<String>,
    pub token_endpoint: Option<String>,
}

impl std::fmt::Debug for AuthConnectCommand {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("AuthConnectCommand")
            .field("provider", &self.provider)
            .field("credential", &self.credential)
            .field("scopes", &self.scopes)
            .field("client_id", &self.client_id)
            .field(
                "client_secret",
                &self.client_secret.as_ref().map(|_| "<redacted>"),
            )
            .field("authorization_endpoint", &self.authorization_endpoint)
            .field("token_endpoint", &self.token_endpoint)
            .finish()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OAuthProviderEndpoints {
    pub authorization: String,
    pub token: String,
    pub provider_kind: OAuthProviderKind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OAuthProviderKind {
    Google,
    Microsoft,
    Generic,
}

pub fn provider_endpoints(command: &AuthConnectCommand) -> Result<OAuthProviderEndpoints, String> {
    let provider = command.provider.trim().to_ascii_lowercase();
    let (provider_kind, default_authorization, default_token) = match provider.as_str() {
        "google" | "gmail" => (
            OAuthProviderKind::Google,
            "https://accounts.google.com/o/oauth2/v2/auth",
            "https://oauth2.googleapis.com/token",
        ),
        "microsoft" | "msft" | "outlook" => (
            OAuthProviderKind::Microsoft,
            "https://login.microsoftonline.com/common/oauth2/v2.0/authorize",
            "https://login.microsoftonline.com/common/oauth2/v2.0/token",
        ),
        "generic" | "oauth2" => (OAuthProviderKind::Generic, "", ""),
        _ => {
            return Err(format!(
                "unknown OAuth provider {provider}; use google, microsoft, or generic"
            ))
        }
    };
    let authorization = command
        .authorization_endpoint
        .clone()
        .unwrap_or_else(|| default_authorization.to_string());
    let token = command
        .token_endpoint
        .clone()
        .unwrap_or_else(|| default_token.to_string());
    if authorization.trim().is_empty() || token.trim().is_empty() {
        return Err(
            "generic OAuth requires --authorization-endpoint and --token-endpoint".to_string(),
        );
    }
    validate_https_endpoint("authorization", &authorization)?;
    validate_https_endpoint("token", &token)?;
    Ok(OAuthProviderEndpoints {
        authorization,
        token,
        provider_kind,
    })
}

pub(crate) fn validate_https_endpoint(name: &str, endpoint: &str) -> Result<(), String> {
    let url = reqwest::Url::parse(endpoint)
        .map_err(|err| format!("OAuth {name} endpoint is invalid: {err}"))?;
    if !url.username().is_empty() || url.password().is_some() {
        return Err(format!("OAuth {name} endpoint must not embed userinfo"));
    }
    match url.scheme() {
        "https" if url.host_str().is_some() => Ok(()),
        "http" if is_loopback_url_host(&url) => Ok(()),
        "http" => Err(format!(
            "OAuth {name} endpoint may use http only on loopback"
        )),
        _ => Err(format!("OAuth {name} endpoint must use https")),
    }
}

fn validate_token_endpoint(endpoint: &str) -> Result<(), String> {
    let url = reqwest::Url::parse(endpoint)
        .map_err(|err| format!("OAuth token endpoint is invalid: {err}"))?;
    if !url.username().is_empty() || url.password().is_some() {
        return Err("OAuth token endpoint must not embed userinfo".to_string());
    }
    match url.scheme() {
        "https" if url.host_str().is_some() => Ok(()),
        "http" if is_loopback_url_host(&url) => Ok(()),
        "http" => Err("OAuth token endpoint may use http only on loopback".to_string()),
        _ => Err("OAuth token endpoint must use https".to_string()),
    }
}

fn is_loopback_url_host(url: &reqwest::Url) -> bool {
    match url.host() {
        Some(url::Host::Ipv4(address)) => address.is_loopback(),
        Some(url::Host::Ipv6(address)) => address.is_loopback(),
        Some(url::Host::Domain(domain)) => domain.eq_ignore_ascii_case("localhost"),
        _ => false,
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct PkcePair {
    pub verifier: String,
    pub challenge: String,
}

impl std::fmt::Debug for PkcePair {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PkcePair")
            .field("verifier", &"<redacted>")
            .field("challenge", &self.challenge)
            .finish()
    }
}

pub fn generate_pkce_pair() -> PkcePair {
    let mut bytes = [0u8; 48];
    rand::rng().fill_bytes(&mut bytes);
    let verifier = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes);
    let digest = Sha256::digest(verifier.as_bytes());
    let challenge = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(digest);
    PkcePair {
        verifier,
        challenge,
    }
}

pub fn generate_oauth_state() -> String {
    let mut bytes = [0u8; 24];
    rand::rng().fill_bytes(&mut bytes);
    hex::encode(bytes)
}

pub fn authorization_url(
    endpoints: &OAuthProviderEndpoints,
    client_id: &str,
    redirect_uri: &str,
    scopes: &[String],
    state: &str,
    pkce: &PkcePair,
) -> Result<String, String> {
    let mut url = reqwest::Url::parse(&endpoints.authorization)
        .map_err(|err| format!("OAuth authorization endpoint is invalid: {err}"))?;
    {
        let mut query = url.query_pairs_mut();
        query.append_pair("response_type", "code");
        query.append_pair("client_id", client_id);
        query.append_pair("redirect_uri", redirect_uri);
        query.append_pair("state", state);
        query.append_pair("code_challenge", &pkce.challenge);
        query.append_pair("code_challenge_method", "S256");
        if !scopes.is_empty() {
            query.append_pair("scope", &scopes.join(" "));
        }
        match endpoints.provider_kind {
            OAuthProviderKind::Google => {
                query.append_pair("access_type", "offline");
                query.append_pair("prompt", "consent");
            }
            OAuthProviderKind::Microsoft => {
                query.append_pair("response_mode", "query");
            }
            OAuthProviderKind::Generic => {}
        }
    }
    Ok(url.to_string())
}

pub async fn receive_loopback_code(
    listener: tokio::net::TcpListener,
    expected_state: &str,
) -> Result<String, String> {
    let accept = tokio::time::timeout(LOOPBACK_TIMEOUT, listener.accept())
        .await
        .map_err(|_| "timed out waiting for the OAuth loopback callback".to_string())?
        .map_err(|err| format!("OAuth loopback accept failed: {err}"))?;
    let (mut stream, _) = accept;
    let mut request = Vec::with_capacity(4096);
    let mut chunk = [0u8; 2048];
    while !request.windows(4).any(|window| window == b"\r\n\r\n") {
        if request.len() > 16 * 1024 {
            respond_loopback(&mut stream, 400, "OAuth callback request was too large").await;
            return Err("OAuth loopback request was too large".to_string());
        }
        let read = tokio::time::timeout(LOOPBACK_READ_TIMEOUT, stream.read(&mut chunk))
            .await
            .map_err(|_| "timed out reading the OAuth loopback callback".to_string())?
            .map_err(|err| format!("OAuth loopback read failed: {err}"))?;
        if read == 0 {
            break;
        }
        request.extend_from_slice(&chunk[..read]);
    }
    let request_text = String::from_utf8_lossy(&request);
    let Some(first_line) = request_text.lines().next() else {
        respond_loopback(&mut stream, 400, "OAuth callback was malformed").await;
        return Err("OAuth loopback request was empty".to_string());
    };
    let target = first_line
        .split_whitespace()
        .nth(1)
        .ok_or_else(|| "OAuth loopback request line was malformed".to_string());
    let target = match target {
        Ok(value) => value,
        Err(err) => {
            respond_loopback(&mut stream, 400, "OAuth callback was malformed").await;
            return Err(err);
        }
    };
    let parsed = reqwest::Url::parse(&format!("http://127.0.0.1{target}"))
        .map_err(|err| format!("OAuth loopback callback URL was malformed: {err}"));
    let parsed = match parsed {
        Ok(value) => value,
        Err(err) => {
            respond_loopback(&mut stream, 400, "OAuth callback was malformed").await;
            return Err(err);
        }
    };
    if parsed.path() != "/callback" {
        respond_loopback(&mut stream, 404, "OAuth callback path was not found").await;
        return Err(format!("unexpected OAuth callback path {}", parsed.path()));
    }
    let parameters = parsed
        .query_pairs()
        .into_owned()
        .collect::<BTreeMap<String, String>>();
    if let Some(error) = parameters.get("error") {
        respond_loopback(
            &mut stream,
            400,
            "Authorization failed; return to the terminal",
        )
        .await;
        return Err(format!("OAuth authorization returned error: {error}"));
    }
    let state = parameters.get("state").map(String::as_str).unwrap_or("");
    if state != expected_state {
        respond_loopback(&mut stream, 400, "OAuth state mismatch").await;
        return Err("OAuth loopback state mismatch".to_string());
    }
    let Some(code) = parameters.get("code").filter(|code| !code.is_empty()) else {
        respond_loopback(&mut stream, 400, "OAuth callback did not include a code").await;
        return Err("OAuth loopback callback did not include a code".to_string());
    };
    respond_loopback(
        &mut stream,
        200,
        "Ironclaw authorization complete. You can close this tab.",
    )
    .await;
    Ok(code.clone())
}

async fn respond_loopback(stream: &mut tokio::net::TcpStream, status: u16, message: &str) {
    let reason = match status {
        200 => "OK",
        404 => "Not Found",
        _ => "Bad Request",
    };
    let body = format!(
        "<!doctype html><meta charset=\"utf-8\"><title>Ironclaw OAuth</title><p>{}</p>",
        html_escape(message)
    );
    let response = format!(
        "HTTP/1.1 {status} {reason}\r\ncontent-type: text/html; charset=utf-8\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(response.as_bytes()).await;
    let _ = stream.shutdown().await;
}

pub(crate) fn html_escape(input: &str) -> String {
    input
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

#[derive(Clone, Default, Deserialize, Serialize, PartialEq, Eq)]
pub struct StoredOAuthCredential {
    pub provider: String,
    pub client_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_secret: Option<String>,
    pub authorization_endpoint: String,
    pub token_endpoint: String,
    /// Empty when the provider only hands out an access token.
    #[serde(default)]
    pub refresh_token: String,
    #[serde(default)]
    pub scopes: Vec<String>,
    /// Kept on disk only when there is no refresh token to mint one from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub access_token: Option<String>,
    /// When `access_token` stops working; unset means it does not expire.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at_ms: Option<u64>,
    /// RFC 8707 resource the tokens are bound to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resource: Option<String>,
}

impl std::fmt::Debug for StoredOAuthCredential {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("StoredOAuthCredential")
            .field("provider", &self.provider)
            .field("client_id", &self.client_id)
            .field(
                "client_secret",
                &self.client_secret.as_ref().map(|_| "<redacted>"),
            )
            .field("authorization_endpoint", &self.authorization_endpoint)
            .field("token_endpoint", &self.token_endpoint)
            .field("refresh_token", &"<redacted>")
            .field("scopes", &self.scopes)
            .field(
                "access_token",
                &self.access_token.as_ref().map(|_| "<redacted>"),
            )
            .field("expires_at_ms", &self.expires_at_ms)
            .field("resource", &self.resource)
            .finish()
    }
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
struct CredentialFile {
    #[serde(default = "credential_file_version")]
    version: u32,
    #[serde(default)]
    credentials: BTreeMap<String, StoredOAuthCredential>,
}

fn credential_file_version() -> u32 {
    CREDENTIAL_FILE_VERSION
}

#[derive(Clone)]
struct CachedAccessToken {
    access_token: String,
    expires_at_ms: u64,
    refresh_token: String,
}

#[derive(Default)]
struct BrokerState {
    file: CredentialFile,
    cache: BTreeMap<String, CachedAccessToken>,
}

fn read_credential_file(path: &Path) -> Result<CredentialFile, String> {
    let file = match read_private_json::<CredentialFile>(path)? {
        Some(file) => file,
        None => CredentialFile {
            version: CREDENTIAL_FILE_VERSION,
            credentials: BTreeMap::new(),
        },
    };
    if file.version != CREDENTIAL_FILE_VERSION {
        return Err(format!(
            "unsupported OAuth credential store version {}",
            file.version
        ));
    }
    Ok(file)
}

#[derive(Clone)]
pub struct CredentialBroker {
    path: Arc<PathBuf>,
    client: reqwest::Client,
    state: Arc<Mutex<BrokerState>>,
    expiry_skew: Duration,
}

impl CredentialBroker {
    pub fn open(path: &Path) -> Result<Self, String> {
        let file = read_credential_file(path)?;
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(30))
            .build()
            .map_err(|err| format!("OAuth HTTP client failed: {err}"))?;
        Ok(Self {
            path: Arc::new(path.to_path_buf()),
            client,
            state: Arc::new(Mutex::new(BrokerState {
                file,
                cache: BTreeMap::new(),
            })),
            expiry_skew: TOKEN_EXPIRY_SKEW,
        })
    }

    #[cfg(test)]
    fn with_expiry_skew(mut self, expiry_skew: Duration) -> Self {
        self.expiry_skew = expiry_skew;
        self
    }

    pub fn path(&self) -> &Path {
        self.path.as_ref()
    }

    /// Whether a sign-in is stored under this name. An unreadable store counts
    /// as yes, so that using it reports what is wrong.
    pub fn has_credential(&self, name: &str) -> bool {
        read_credential_file(&self.path).map_or(true, |file| file.credentials.contains_key(name))
    }

    pub async fn upsert_credential(
        &self,
        name: &str,
        credential: StoredOAuthCredential,
    ) -> Result<(), String> {
        validate_credential_name(name)?;
        validate_stored_credential(&credential)?;
        let mut state = self.state.lock().await;
        // Another process (`auth connect`) may have written since we last read.
        state.file = read_credential_file(&self.path)?;
        state.cache.remove(name);
        state.file.credentials.insert(name.to_string(), credential);
        write_private_json(&self.path, &state.file)
    }

    pub async fn remove_credential(&self, name: &str) -> Result<(), String> {
        let mut state = self.state.lock().await;
        state.file = read_credential_file(&self.path)?;
        state.cache.remove(name);
        if state.file.credentials.remove(name).is_some() {
            write_private_json(&self.path, &state.file)?;
        }
        Ok(())
    }

    /// Return a fresh access token for a logical credential, or `Ok(None)` when
    /// the store has no such credential. Refresh is serialized by the broker
    /// mutex so concurrent MCP calls do not stampede the token endpoint.
    pub async fn access_token(&self, name: &str) -> Result<Option<String>, String> {
        let mut state = self.state.lock().await;
        let now = now_ms();
        // `auth connect` can replace a credential while the daemon is running.
        // The file is small and MCP calls are infrequent, so reread it rather
        // than requiring a daemon restart. Atomic replacement means a missing
        // file is a deliberate empty store, not a partial write.
        state.file = read_credential_file(&self.path)?;
        let Some(credential) = state.file.credentials.get(name).cloned() else {
            state.cache.remove(name);
            return Ok(None);
        };
        validate_stored_credential(&credential)?;
        if credential.refresh_token.is_empty() {
            let live = credential.expires_at_ms.is_none_or(|expiry| {
                expiry > now.saturating_add(self.expiry_skew.as_millis() as u64)
            });
            return if live {
                Ok(credential.access_token)
            } else {
                Err(format!(
                    "the sign-in {name} has expired; the owner has to sign in again"
                ))
            };
        }
        if let Some(cached) = state.cache.get(name) {
            if cached.refresh_token == credential.refresh_token
                && cached.expires_at_ms > now.saturating_add(self.expiry_skew.as_millis() as u64)
            {
                return Ok(Some(cached.access_token.clone()));
            }
        }
        let minted = mint_access_token(
            &self.client,
            &credential.token_endpoint,
            &credential.client_id,
            credential.client_secret.as_deref(),
            credential.resource.as_deref(),
            &TokenMintRequest::Refresh {
                refresh_token: &credential.refresh_token,
            },
        )
        .await?;
        if let Some(refresh_token) = minted.refresh_token.as_deref() {
            if refresh_token != credential.refresh_token {
                let unchanged = state
                    .file
                    .credentials
                    .get(name)
                    .is_some_and(|current| current.refresh_token == credential.refresh_token);
                if !unchanged {
                    return Err(format!(
                        "OAuth credential {name} changed while refreshing; retry the request"
                    ));
                }
                let updated = state
                    .file
                    .credentials
                    .get_mut(name)
                    .ok_or_else(|| format!("OAuth credential {name} disappeared"))?;
                updated.refresh_token = refresh_token.to_string();
                write_private_json(&self.path, &state.file)?;
            }
        }
        let expires_in = minted.expires_in.unwrap_or(DEFAULT_TOKEN_LIFETIME_SECONDS);
        let cache_refresh_token = state
            .file
            .credentials
            .get(name)
            .map(|current| current.refresh_token.clone())
            .unwrap_or_else(|| credential.refresh_token.clone());
        state.cache.insert(
            name.to_string(),
            CachedAccessToken {
                access_token: minted.access_token.clone(),
                expires_at_ms: now.saturating_add(expires_in.saturating_mul(1000)),
                refresh_token: cache_refresh_token,
            },
        );
        Ok(Some(minted.access_token))
    }

    pub async fn invalidate_if_current(&self, name: &str, access_token: &str) {
        let mut state = self.state.lock().await;
        if state
            .cache
            .get(name)
            .is_some_and(|cached| cached.access_token == access_token)
        {
            state.cache.remove(name);
        }
    }
}

enum TokenMintRequest<'a> {
    Refresh {
        refresh_token: &'a str,
    },
    AuthorizationCode {
        code: &'a str,
        redirect_uri: &'a str,
        verifier: &'a str,
    },
}

#[derive(Debug, Deserialize)]
struct OAuthTokenResponse {
    access_token: String,
    #[serde(default)]
    expires_in: Option<u64>,
    #[serde(default)]
    refresh_token: Option<String>,
    #[serde(default)]
    token_type: Option<String>,
}

struct MintedToken {
    access_token: String,
    expires_in: Option<u64>,
    refresh_token: Option<String>,
}

async fn mint_access_token(
    client: &reqwest::Client,
    token_endpoint: &str,
    client_id: &str,
    client_secret: Option<&str>,
    resource: Option<&str>,
    request: &TokenMintRequest<'_>,
) -> Result<MintedToken, String> {
    let mut form = vec![("client_id", client_id.to_string())];
    if let Some(resource) = resource {
        form.push(("resource", resource.to_string()));
    }
    if let Some(secret) = client_secret {
        form.push(("client_secret", secret.to_string()));
    }
    match request {
        TokenMintRequest::Refresh { refresh_token } => {
            form.push(("grant_type", "refresh_token".to_string()));
            form.push(("refresh_token", (*refresh_token).to_string()));
        }
        TokenMintRequest::AuthorizationCode {
            code,
            redirect_uri,
            verifier,
        } => {
            form.push(("grant_type", "authorization_code".to_string()));
            form.push(("code", (*code).to_string()));
            form.push(("redirect_uri", (*redirect_uri).to_string()));
            form.push(("code_verifier", (*verifier).to_string()));
        }
    }
    let response = client
        .post(token_endpoint)
        .form(&form)
        .send()
        .await
        .map_err(|err| format!("OAuth token request failed: {err}"))?;
    let status = response.status();
    if !status.is_success() {
        // Deliberately do not include the response body: providers and
        // misconfigured endpoints can echo sensitive material into errors.
        return Err(format!("OAuth token endpoint returned {status}"));
    }
    let token: OAuthTokenResponse = response
        .json()
        .await
        .map_err(|err| format!("OAuth token response decode failed: {err}"))?;
    if token.access_token.trim().is_empty() {
        return Err("OAuth token response did not include an access token".to_string());
    }
    if let Some(token_type) = token.token_type.as_deref() {
        if !token_type.eq_ignore_ascii_case("bearer") {
            return Err(format!("unsupported OAuth token type {token_type}"));
        }
    }
    Ok(MintedToken {
        access_token: token.access_token,
        expires_in: token.expires_in,
        refresh_token: token.refresh_token,
    })
}

fn validate_stored_credential(credential: &StoredOAuthCredential) -> Result<(), String> {
    if credential.refresh_token.is_empty()
        && credential
            .access_token
            .as_deref()
            .is_some_and(|token| !token.trim().is_empty())
    {
        return Ok(());
    }
    if credential.client_id.trim().is_empty() {
        return Err("OAuth credential client_id must be non-empty".to_string());
    }
    if credential.refresh_token.trim().is_empty() {
        return Err("OAuth credential refresh_token must be non-empty".to_string());
    }
    validate_token_endpoint(&credential.token_endpoint)
}

fn validate_credential_name(name: &str) -> Result<(), String> {
    if name.trim().is_empty() {
        return Err("credential name must be non-empty".to_string());
    }
    if !name
        .chars()
        .all(|character| character.is_ascii_alphanumeric() || matches!(character, '.' | '_' | '-'))
    {
        return Err(
            "credential names may contain only ASCII letters, digits, '.', '_' and '-'".to_string(),
        );
    }
    Ok(())
}

pub async fn run_auth_connect(
    config: &common::config::HostConfig,
    command: AuthConnectCommand,
) -> Result<(), String> {
    validate_credential_name(&command.credential)?;
    if command.client_id.trim().is_empty() {
        return Err("--client-id must be non-empty".to_string());
    }
    let endpoints = provider_endpoints(&command)?;
    let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .await
        .map_err(|err| format!("OAuth loopback listener failed: {err}"))?;
    let port = listener
        .local_addr()
        .map_err(|err| format!("OAuth loopback address failed: {err}"))?
        .port();
    let redirect_uri = format!("http://127.0.0.1:{port}/callback");
    let pkce = generate_pkce_pair();
    let state = generate_oauth_state();
    let url = authorization_url(
        &endpoints,
        &command.client_id,
        &redirect_uri,
        &command.scopes,
        &state,
        &pkce,
    )?;
    println!("Open this URL in a browser to authorize Ironclaw:\n\n{url}\n");
    println!("Waiting for the loopback callback on {redirect_uri} ...");
    let code = receive_loopback_code(listener, &state).await?;
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(30))
        .build()
        .map_err(|err| format!("OAuth HTTP client failed: {err}"))?;
    let minted = mint_access_token(
        &client,
        &endpoints.token,
        &command.client_id,
        command.client_secret.as_deref(),
        None,
        &TokenMintRequest::AuthorizationCode {
            code: &code,
            redirect_uri: &redirect_uri,
            verifier: &pkce.verifier,
        },
    )
    .await?;
    let Some(refresh_token) = minted.refresh_token else {
        return Err(
            "OAuth provider did not return a refresh token; check offline-access scopes/settings"
                .to_string(),
        );
    };
    let broker = CredentialBroker::open(&config.credentials.store)?;
    broker
        .upsert_credential(
            &command.credential,
            StoredOAuthCredential {
                provider: command.provider.trim().to_ascii_lowercase(),
                client_id: command.client_id,
                client_secret: command.client_secret,
                authorization_endpoint: endpoints.authorization,
                token_endpoint: endpoints.token,
                refresh_token,
                scopes: command.scopes,
                ..Default::default()
            },
        )
        .await?;
    println!(
        "Stored OAuth credential `{}` in {}",
        command.credential,
        broker.path().display()
    );
    println!("The store is owner-only (0600); access tokens are minted in memory only.");
    Ok(())
}

/// A sign-in the owner approved, ready to be traded for a credential.
pub(crate) struct ApprovedSignIn<'a> {
    pub provider: &'a str,
    pub client_id: &'a str,
    pub client_secret: Option<&'a str>,
    pub authorization_endpoint: &'a str,
    pub token_endpoint: &'a str,
    pub resource: &'a str,
    pub scopes: &'a [String],
    pub code: &'a str,
    pub redirect_uri: &'a str,
    pub verifier: &'a str,
}

/// Trade an authorization code for a storable credential. Providers without
/// refresh tokens leave an access token that lasts until it expires. Also
/// returns the first access token.
pub(crate) async fn redeem_sign_in(
    client: &reqwest::Client,
    approved: ApprovedSignIn<'_>,
) -> Result<(StoredOAuthCredential, String), String> {
    let minted = mint_access_token(
        client,
        approved.token_endpoint,
        approved.client_id,
        approved.client_secret,
        Some(approved.resource),
        &TokenMintRequest::AuthorizationCode {
            code: approved.code,
            redirect_uri: approved.redirect_uri,
            verifier: approved.verifier,
        },
    )
    .await?;
    let refresh_token = minted.refresh_token.unwrap_or_default();
    let keep_access_token = refresh_token.is_empty();
    let access_token = minted.access_token;
    let credential = StoredOAuthCredential {
        provider: approved.provider.to_string(),
        client_id: approved.client_id.to_string(),
        client_secret: approved.client_secret.map(str::to_string),
        authorization_endpoint: approved.authorization_endpoint.to_string(),
        token_endpoint: approved.token_endpoint.to_string(),
        refresh_token,
        scopes: approved.scopes.to_vec(),
        expires_at_ms: minted
            .expires_in
            .filter(|_| keep_access_token)
            .map(|seconds| now_ms().saturating_add(seconds.saturating_mul(1000))),
        access_token: keep_access_token.then(|| access_token.clone()),
        resource: Some(approved.resource.to_string()),
    };
    Ok((credential, access_token))
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Bytes;
    use axum::extract::State;
    use axum::routing::post;
    use axum::{Json, Router};
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn pkce_generation_uses_s256_and_urlsafe_verifier() {
        let pair = generate_pkce_pair();
        assert!(pair.verifier.len() >= 43);
        assert!(pair.verifier.len() <= 128);
        assert!(pair
            .verifier
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || matches!(character, '-' | '_')));
        assert_ne!(pair.verifier, pair.challenge);
        let expected = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(Sha256::digest(pair.verifier.as_bytes()));
        assert_eq!(pair.challenge, expected);
    }

    #[test]
    fn google_authorization_url_requests_offline_access() {
        let command = AuthConnectCommand {
            provider: "google".to_string(),
            credential: "gmail".to_string(),
            scopes: vec!["scope.one".to_string(), "scope.two".to_string()],
            client_id: "client".to_string(),
            client_secret: None,
            authorization_endpoint: None,
            token_endpoint: None,
        };
        let endpoints = provider_endpoints(&command).expect("endpoints");
        let pkce = generate_pkce_pair();
        let url = authorization_url(
            &endpoints,
            "client",
            "http://127.0.0.1:9999/callback",
            &command.scopes,
            "state",
            &pkce,
        )
        .expect("authorization url");
        let parsed = reqwest::Url::parse(&url).expect("parse");
        let parameters = parsed
            .query_pairs()
            .into_owned()
            .collect::<BTreeMap<_, _>>();
        assert_eq!(
            parameters.get("access_type").map(String::as_str),
            Some("offline")
        );
        assert_eq!(
            parameters.get("scope").map(String::as_str),
            Some("scope.one scope.two")
        );
        assert_eq!(
            parameters.get("code_challenge").map(String::as_str),
            Some(pkce.challenge.as_str())
        );
        assert!(!parameters.contains_key("code_verifier"));
    }

    #[test]
    fn sensitive_oauth_debug_output_is_redacted() {
        let command = AuthConnectCommand {
            provider: "google".to_string(),
            credential: "gmail".to_string(),
            scopes: vec![],
            client_id: "client".to_string(),
            client_secret: Some("super-secret-client-value".to_string()),
            authorization_endpoint: None,
            token_endpoint: None,
        };
        let rendered = format!("{command:?}");
        assert!(!rendered.contains("super-secret-client-value"));
        assert!(rendered.contains("<redacted>"));

        let pkce = generate_pkce_pair();
        let rendered = format!("{pkce:?}");
        assert!(!rendered.contains(&pkce.verifier));
        assert!(rendered.contains("<redacted>"));
    }

    async fn run_loopback_callback(query: &str) -> Result<String, String> {
        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("bind loopback");
        let address = listener.local_addr().expect("loopback address");
        let task = tokio::spawn(receive_loopback_code(listener, "expected-state"));
        let mut stream = tokio::net::TcpStream::connect(address)
            .await
            .expect("connect loopback");
        stream
            .write_all(
                format!("GET /callback?{query} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n")
                    .as_bytes(),
            )
            .await
            .expect("write callback");
        task.await.expect("loopback task")
    }

    #[tokio::test]
    async fn loopback_callback_requires_the_expected_state() {
        let error = run_loopback_callback("code=auth-code&state=wrong-state")
            .await
            .expect_err("state mismatch must be rejected");
        assert!(error.contains("state mismatch"));

        let code = run_loopback_callback("code=auth-code&state=expected-state")
            .await
            .expect("matching state");
        assert_eq!(code, "auth-code");
    }

    #[derive(Clone)]
    struct MockTokenState {
        hits: Arc<AtomicUsize>,
        expires_in: u64,
    }

    async fn mock_token(
        State(state): State<MockTokenState>,
        body: Bytes,
    ) -> Json<serde_json::Value> {
        let body = String::from_utf8_lossy(&body);
        assert!(body.contains("grant_type=refresh_token"));
        assert!(body.contains("refresh_token=refresh-initial"));
        let hit = state.hits.fetch_add(1, Ordering::SeqCst) + 1;
        Json(json!({
            "access_token": format!("access-{hit}"),
            "token_type": "Bearer",
            "expires_in": state.expires_in,
        }))
    }

    async fn spawn_token_endpoint(expires_in: u64) -> (String, Arc<AtomicUsize>) {
        let hits = Arc::new(AtomicUsize::new(0));
        let state = MockTokenState {
            hits: hits.clone(),
            expires_in,
        };
        let app = Router::new()
            .route("/token", post(mock_token))
            .with_state(state);
        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("bind mock token endpoint");
        let address = listener.local_addr().expect("local addr");
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (format!("http://{address}/token"), hits)
    }

    async fn broker_with_credential(
        token_endpoint: &str,
    ) -> (CredentialBroker, tempfile::TempDir, PathBuf) {
        let directory = tempfile::tempdir().expect("tempdir");
        let path = directory.path().join("oauth.json");
        let broker = CredentialBroker::open(&path).expect("open broker");
        broker
            .upsert_credential(
                "gmail",
                StoredOAuthCredential {
                    provider: "google".to_string(),
                    client_id: "client".to_string(),
                    client_secret: None,
                    authorization_endpoint: "https://accounts.google.com/o/oauth2/v2/auth"
                        .to_string(),
                    token_endpoint: token_endpoint.to_string(),
                    refresh_token: "refresh-initial".to_string(),
                    scopes: vec![],
                    ..Default::default()
                },
            )
            .await
            .expect("store credential");
        (broker, directory, path)
    }

    #[tokio::test]
    async fn access_tokens_are_cached_until_near_expiry() {
        let (endpoint, hits) = spawn_token_endpoint(3600).await;
        let (broker, _directory, _path) = broker_with_credential(&endpoint).await;
        assert_eq!(
            broker.access_token("gmail").await.expect("token"),
            Some("access-1".to_string())
        );
        assert_eq!(
            broker.access_token("gmail").await.expect("cached token"),
            Some("access-1".to_string())
        );
        assert_eq!(hits.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn expired_access_tokens_are_refreshed() {
        let (endpoint, hits) = spawn_token_endpoint(0).await;
        let (broker, _directory, _path) = broker_with_credential(&endpoint).await;
        assert_eq!(
            broker.access_token("gmail").await.expect("token"),
            Some("access-1".to_string())
        );
        assert_eq!(
            broker.access_token("gmail").await.expect("refreshed token"),
            Some("access-2".to_string())
        );
        assert_eq!(hits.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn tokens_inside_the_expiry_skew_are_refreshed() {
        let (endpoint, hits) = spawn_token_endpoint(30).await;
        let (broker, _directory, _path) = broker_with_credential(&endpoint).await;
        let broker = broker.with_expiry_skew(Duration::from_secs(60));
        assert_eq!(
            broker.access_token("gmail").await.expect("token"),
            Some("access-1".to_string())
        );
        assert_eq!(
            broker.access_token("gmail").await.expect("refreshed token"),
            Some("access-2".to_string())
        );
        assert_eq!(hits.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn generic_provider_allows_https_or_loopback_endpoints() {
        let mut command = AuthConnectCommand {
            provider: "generic".to_string(),
            credential: "local".to_string(),
            scopes: vec![],
            client_id: "client".to_string(),
            client_secret: None,
            authorization_endpoint: Some("http://127.0.0.1:8080/authorize".to_string()),
            token_endpoint: Some("http://127.0.0.1:8080/token".to_string()),
        };
        assert!(provider_endpoints(&command).is_ok());
        command.authorization_endpoint = Some("http://auth.example.com/authorize".to_string());
        assert!(provider_endpoints(&command)
            .expect_err("remote http authorization endpoint rejected")
            .contains("loopback"));
    }

    #[test]
    fn token_endpoint_must_be_https_or_loopback_http() {
        assert!(validate_token_endpoint("https://oauth2.googleapis.com/token").is_ok());
        assert!(validate_token_endpoint("http://127.0.0.1:8080/token").is_ok());
        assert!(validate_token_endpoint("http://[::1]:8080/token").is_ok());
        assert!(validate_token_endpoint("http://oauth.example.com/token")
            .expect_err("remote http rejected")
            .contains("loopback"));
        assert!(validate_token_endpoint("http://127.0.0.1.evil.example/token").is_err());
        assert!(validate_token_endpoint("http://user@127.0.0.1:8080/token")
            .expect_err("userinfo rejected")
            .contains("userinfo"));
    }

    #[derive(Clone)]
    struct RotatingTokenState {
        hits: Arc<AtomicUsize>,
    }

    async fn mock_rotating_token(
        State(state): State<RotatingTokenState>,
        body: Bytes,
    ) -> Json<serde_json::Value> {
        let body = String::from_utf8_lossy(&body);
        let hit = state.hits.fetch_add(1, Ordering::SeqCst) + 1;
        let expected_refresh = if hit == 1 {
            "refresh-initial"
        } else {
            "refresh-rotated"
        };
        assert!(body.contains(&format!("refresh_token={expected_refresh}")));
        if hit == 1 {
            Json(json!({
                "access_token": "access-1",
                "token_type": "Bearer",
                "expires_in": 0,
                "refresh_token": "refresh-rotated"
            }))
        } else {
            Json(json!({
                "access_token": "access-2",
                "token_type": "Bearer",
                "expires_in": 3600
            }))
        }
    }

    #[tokio::test]
    async fn rotated_refresh_tokens_are_persisted() {
        let hits = Arc::new(AtomicUsize::new(0));
        let app = Router::new()
            .route("/token", post(mock_rotating_token))
            .with_state(RotatingTokenState { hits: hits.clone() });
        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("bind rotating token endpoint");
        let address = listener.local_addr().expect("local addr");
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let endpoint = format!("http://{address}/token");
        let (broker, _directory, path) = broker_with_credential(&endpoint).await;
        assert_eq!(
            broker.access_token("gmail").await.expect("first token"),
            Some("access-1".to_string())
        );
        assert_eq!(
            broker.access_token("gmail").await.expect("rotated token"),
            Some("access-2".to_string())
        );
        assert_eq!(hits.load(Ordering::SeqCst), 2);
        let raw: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).expect("read credential store"))
                .expect("decode credential store");
        assert_eq!(
            raw["credentials"]["gmail"]["refresh_token"],
            "refresh-rotated"
        );
    }

    async fn redirect_capture(State(hits): State<Arc<AtomicUsize>>) -> Json<serde_json::Value> {
        hits.fetch_add(1, Ordering::SeqCst);
        Json(json!({
            "access_token": "redirected-access",
            "token_type": "Bearer",
            "expires_in": 3600
        }))
    }

    #[tokio::test]
    async fn token_requests_do_not_follow_redirects() {
        let hits = Arc::new(AtomicUsize::new(0));
        let app = Router::new()
            .route(
                "/redirect",
                post(|| async { axum::response::Redirect::temporary("/capture") }),
            )
            .route("/capture", post(redirect_capture))
            .with_state(hits.clone());
        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("bind redirect endpoint");
        let address = listener.local_addr().expect("local addr");
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let endpoint = format!("http://{address}/redirect");
        let (broker, _directory, _path) = broker_with_credential(&endpoint).await;
        let error = broker
            .access_token("gmail")
            .await
            .expect_err("redirect must not be followed");
        assert!(error.contains("307"));
        assert_eq!(hits.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn credential_file_is_owner_only() {
        let (endpoint, _hits) = spawn_token_endpoint(3600).await;
        let (_broker, _directory, path) = broker_with_credential(&endpoint).await;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
    }
}
