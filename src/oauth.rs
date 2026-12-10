use anyhow::{Context, Result};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use rand::Rng;
use reqwest::Client;
use serde::Deserialize;
use serde_json::json;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::time::{timeout, Duration};

use crate::client_headers::with_appsignal_headers;
use crate::config::OAuthCredentials;
use crate::error::{extract_detail, CliError};

const DEFAULT_OAUTH_BASE: &str = "https://appsignal.com";
const PRODUCTION_CLIENT_ID: &str = "FpXP78S_vXNrjSRYQIMWQ9sREl2AXS0qD0VSWwfHST0";
const DEFAULT_REDIRECT_URI: &str = "http://127.0.0.1:9789/callback";
const SCOPES: &str = "user:read app:read app:write";

/// OAuth configuration for the AppSignal CLI application.
pub struct OAuthConfig {
    pub client_id: String,
    pub authorize_url: String,
    pub token_url: String,
    pub redirect_uri: String,
    pub scopes: String,
}

pub struct OAuthFlowResult {
    pub client_id: String,
    pub credentials: OAuthCredentials,
}

#[derive(Debug, Deserialize)]
struct AuthorizationServerMetadata {
    authorization_endpoint: Option<String>,
    token_endpoint: Option<String>,
    registration_endpoint: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RegistrationResponse {
    client_id: String,
}

impl OAuthConfig {
    pub fn new(base_url: Option<&str>, client_id: Option<&str>) -> Self {
        let base = base_url.unwrap_or(DEFAULT_OAUTH_BASE).trim_end_matches('/');
        Self {
            client_id: client_id.unwrap_or(PRODUCTION_CLIENT_ID).to_string(),
            authorize_url: format!("{}/oauth/authorize", base),
            token_url: format!("{}/oauth/token", base),
            redirect_uri: DEFAULT_REDIRECT_URI.to_string(),
            scopes: SCOPES.to_string(),
        }
    }
}

async fn discover_authorization_server_metadata(
    base_url: &str,
) -> Result<Option<AuthorizationServerMetadata>> {
    let url = format!(
        "{}/.well-known/oauth-authorization-server",
        base_url.trim_end_matches('/')
    );
    let resp = with_appsignal_headers(Client::new().get(url))
        .send()
        .await
        .context("Failed to fetch OAuth authorization server metadata")?;

    if !resp.status().is_success() {
        return Ok(None);
    }

    let metadata = resp
        .json()
        .await
        .context("Failed to parse OAuth authorization server metadata")?;
    Ok(Some(metadata))
}

async fn register_dynamic_client(
    registration_endpoint: &str,
    redirect_uri: &str,
) -> Result<String> {
    let resp = with_appsignal_headers(Client::new().post(registration_endpoint))
        .json(&json!({
            "client_name": "appsignal-cli",
            "redirect_uris": [redirect_uri],
            "grant_types": ["authorization_code", "refresh_token"],
            "token_endpoint_auth_method": "none"
        }))
        .send()
        .await
        .context("Failed to register OAuth client")?;

    let status = resp.status();
    if !status.is_success() {
        let text = resp.text().await.unwrap_or_default();
        anyhow::bail!(
            "OAuth client registration failed (HTTP {}): {}",
            status,
            text
        );
    }

    let registration: RegistrationResponse = resp
        .json()
        .await
        .context("Failed to parse OAuth client registration response")?;
    Ok(registration.client_id)
}

async fn resolve_oauth_config(
    base_url: Option<&str>,
    client_id: Option<&str>,
) -> Result<OAuthConfig> {
    let mut config = OAuthConfig::new(base_url, client_id);

    if client_id.is_some() {
        return Ok(config);
    }

    let Some(base_url) = base_url else {
        return Ok(config);
    };

    let Some(metadata) = discover_authorization_server_metadata(base_url).await? else {
        return Ok(config);
    };

    if let Some(authorization_endpoint) = metadata.authorization_endpoint {
        require_secure_endpoint(&authorization_endpoint)?;
        config.authorize_url = authorization_endpoint;
    }

    if let Some(token_endpoint) = metadata.token_endpoint {
        require_secure_endpoint(&token_endpoint)?;
        config.token_url = token_endpoint;
    }

    if let Some(registration_endpoint) = metadata.registration_endpoint {
        require_secure_endpoint(&registration_endpoint)?;
        config.client_id =
            register_dynamic_client(&registration_endpoint, &config.redirect_uri).await?;
    }

    Ok(config)
}

/// OAuth endpoints from server metadata must use HTTPS, like the configured
/// endpoint itself, so authorization codes and tokens are never sent in
/// cleartext.
fn require_secure_endpoint(endpoint: &str) -> Result<()> {
    let url = url::Url::parse(endpoint).with_context(|| {
        CliError::msg(format!(
            "Invalid OAuth endpoint in server metadata: {}",
            endpoint
        ))
    })?;
    crate::config::require_secure_url(&url)
}

/// Generate a cryptographically random code verifier for PKCE.
pub fn generate_code_verifier() -> String {
    let mut rng = rand::thread_rng();
    let bytes: Vec<u8> = (0..32).map(|_| rng.gen()).collect();
    URL_SAFE_NO_PAD.encode(&bytes)
}

/// Derive the S256 code challenge from a code verifier.
pub fn generate_code_challenge(verifier: &str) -> String {
    let digest = Sha256::digest(verifier.as_bytes());
    URL_SAFE_NO_PAD.encode(digest)
}

/// Generate a random state parameter to prevent CSRF.
pub fn generate_state() -> String {
    let mut rng = rand::thread_rng();
    let bytes: Vec<u8> = (0..16).map(|_| rng.gen()).collect();
    URL_SAFE_NO_PAD.encode(&bytes)
}

/// Build the full authorization URL for the browser.
fn build_authorize_url(config: &OAuthConfig, state: &str, code_challenge: &str) -> String {
    format!(
        "{}?response_type=code&client_id={}&redirect_uri={}&state={}&code_challenge={}&code_challenge_method=S256&scope={}",
        config.authorize_url,
        urlencoding::encode(&config.client_id),
        urlencoding::encode(&config.redirect_uri),
        urlencoding::encode(state),
        urlencoding::encode(code_challenge),
        urlencoding::encode(&config.scopes),
    )
}

fn callback_url_error(redirect_uri: &str) -> String {
    format!(
        "Invalid callback URL. Expected a URL starting with: {}",
        redirect_uri
    )
}

/// Parse the callback URL (e.g. `http://127.0.0.1:9789/callback?code=...&state=...`)
/// and extract the authorization code after validating the state parameter.
fn parse_callback_url(
    callback_url: &str,
    redirect_uri: &str,
    expected_state: &str,
) -> Result<String> {
    let url = url::Url::parse(callback_url)
        .with_context(|| CliError::msg(callback_url_error(redirect_uri)))?;
    let expected_url = url::Url::parse(redirect_uri)
        .with_context(|| CliError::msg("Invalid OAuth redirect URI configured"))?;

    if url.scheme() != expected_url.scheme()
        || url.host_str() != expected_url.host_str()
        || url.port_or_known_default() != expected_url.port_or_known_default()
        || url.path() != expected_url.path()
    {
        anyhow::bail!(CliError::msg(callback_url_error(redirect_uri)));
    }

    let params: std::collections::HashMap<String, String> =
        url.query_pairs().into_owned().collect();

    // Check for an error response from the OAuth server
    if let Some(error) = params.get("error") {
        let description = params.get("error_description").cloned().unwrap_or_default();
        anyhow::bail!(CliError::msg(format!(
            "OAuth authorization failed: {} ({})",
            error, description
        )));
    }

    // Validate state
    let state = params
        .get("state")
        .context(CliError::msg("Missing 'state' parameter in callback URL"))?;

    if state != expected_state {
        anyhow::bail!(CliError::msg(
            "OAuth state mismatch — possible CSRF attack. Please try again."
        ));
    }

    let code = params
        .get("code")
        .context(CliError::msg("Missing 'code' parameter in callback URL"))?
        .clone();

    Ok(code)
}

/// Response from the OAuth token endpoint.
#[derive(Debug, Deserialize)]
struct TokenResponse {
    access_token: String,
    refresh_token: Option<String>,
    /// Number of seconds until the access token expires.
    expires_in: Option<i64>,
    token_type: String,
}

/// Exchange an authorization code for access and refresh tokens.
async fn exchange_code(
    config: &OAuthConfig,
    code: &str,
    code_verifier: &str,
) -> Result<OAuthCredentials> {
    let client = Client::new();
    let resp = with_appsignal_headers(client.post(&config.token_url))
        .form(&[
            ("grant_type", "authorization_code"),
            ("client_id", &config.client_id),
            ("code", code),
            ("redirect_uri", config.redirect_uri.as_str()),
            ("code_verifier", code_verifier),
        ])
        .send()
        .await
        .context(CliError::NetworkUnreachable)?;

    let status = resp.status();
    if !status.is_success() {
        let text = resp.text().await.unwrap_or_default();
        anyhow::bail!(CliError::OAuthExchange(
            extract_detail(&text).unwrap_or_else(|| format!("HTTP {}", status))
        ));
    }

    let token_resp: TokenResponse = resp.json().await.context(CliError::UnexpectedResponse)?;

    if token_resp.token_type.to_lowercase() != "bearer" {
        anyhow::bail!(CliError::msg(format!(
            "Unexpected token type: {} (expected 'bearer')",
            token_resp.token_type
        )));
    }

    let expires_at = token_resp
        .expires_in
        .map(|secs| chrono::Utc::now().timestamp() + secs);

    Ok(OAuthCredentials {
        access_token: token_resp.access_token,
        refresh_token: token_resp.refresh_token,
        expires_at,
    })
}

/// Refresh an OAuth access token using a refresh token.
pub async fn refresh_access_token(
    base_url: Option<&str>,
    client_id: Option<&str>,
    refresh_token: &str,
) -> Result<OAuthCredentials> {
    let config = OAuthConfig::new(base_url, client_id);
    let client = Client::new();

    let resp = with_appsignal_headers(client.post(&config.token_url))
        .form(&[
            ("grant_type", "refresh_token"),
            ("client_id", &config.client_id),
            ("refresh_token", refresh_token),
        ])
        .send()
        .await
        .context(CliError::NetworkUnreachable)?;

    let status = resp.status();
    if !status.is_success() {
        let text = resp.text().await.unwrap_or_default();
        anyhow::bail!(CliError::OAuthRefresh(
            extract_detail(&text).unwrap_or_else(|| format!("HTTP {}", status))
        ));
    }

    let token_resp: TokenResponse = resp.json().await.context(CliError::UnexpectedResponse)?;

    let expires_at = token_resp
        .expires_in
        .map(|secs| chrono::Utc::now().timestamp() + secs);

    Ok(OAuthCredentials {
        access_token: token_resp.access_token,
        refresh_token: token_resp.refresh_token,
        expires_at,
    })
}

/// How long to wait for the browser to deliver the OAuth callback.
const CALLBACK_TIMEOUT: Duration = Duration::from_secs(300);
/// How long a single connection to the loopback listener may take to send its
/// request.
const CALLBACK_READ_TIMEOUT: Duration = Duration::from_secs(10);
/// Maximum size of the request line and headers of a callback request.
const MAX_CALLBACK_REQUEST_BYTES: usize = 8 * 1024;

/// The result of one request to the loopback listener.
enum CallbackRequest {
    /// Not a callback for this login attempt (wrong path, missing or wrong
    /// `state`, malformed request). Keep waiting for the real one.
    Ignored,
    /// The authorization server's answer for this login attempt: an
    /// authorization code or an error.
    Completed(Result<String>),
}

/// Decide whether a request to the loopback listener completes the login.
///
/// Only a request to the redirect URI path with the expected `state` ends the
/// flow. Anything else is ignored, so stray or malicious local requests (a
/// browser preconnect, a port scanner, a guess at the callback) cannot abort
/// the login.
fn classify_callback(
    callback_url: &str,
    redirect_uri: &str,
    expected_state: &str,
) -> CallbackRequest {
    let (Ok(url), Ok(expected_url)) =
        (url::Url::parse(callback_url), url::Url::parse(redirect_uri))
    else {
        return CallbackRequest::Ignored;
    };

    if url.path() != expected_url.path() {
        return CallbackRequest::Ignored;
    }

    let state_matches = url
        .query_pairs()
        .any(|(key, value)| key == "state" && value == expected_state);
    if !state_matches {
        return CallbackRequest::Ignored;
    }

    CallbackRequest::Completed(parse_callback_url(
        callback_url,
        redirect_uri,
        expected_state,
    ))
}

/// Read the request line and headers, up to `MAX_CALLBACK_REQUEST_BYTES`.
async fn read_request_head<S: AsyncReadExt + Unpin>(stream: &mut S) -> Option<String> {
    let mut request = Vec::new();
    let mut buffer = [0_u8; 1024];

    while !request.windows(4).any(|window| window == b"\r\n\r\n") {
        let bytes_read = stream.read(&mut buffer).await.ok()?;
        if bytes_read == 0 {
            break;
        }
        request.extend_from_slice(&buffer[..bytes_read]);
        if request.len() > MAX_CALLBACK_REQUEST_BYTES {
            return None;
        }
    }

    String::from_utf8(request).ok()
}

async fn respond<S: AsyncWriteExt + Unpin>(stream: &mut S, status: &str, body: &str) {
    let response = format!(
        "HTTP/1.1 {}\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        status,
        body.len(),
        body
    );
    let _ = stream.write_all(response.as_bytes()).await;
    let _ = stream.shutdown().await;
}

/// Handle one connection to the loopback listener. Returns the login result
/// if this request completes the login, `None` if it should be ignored.
async fn handle_callback_connection<S: AsyncReadExt + AsyncWriteExt + Unpin>(
    mut stream: S,
    redirect_url: &url::Url,
    expected_state: &str,
) -> Option<Result<String>> {
    let Ok(Some(request)) = timeout(CALLBACK_READ_TIMEOUT, read_request_head(&mut stream)).await
    else {
        respond(&mut stream, "400 Bad Request", "Invalid request.").await;
        return None;
    };

    let mut request_line = request
        .lines()
        .next()
        .unwrap_or_default()
        .split_whitespace();
    let (Some("GET"), Some(target)) = (request_line.next(), request_line.next()) else {
        respond(&mut stream, "400 Bad Request", "Invalid request.").await;
        return None;
    };
    if !target.starts_with('/') {
        respond(&mut stream, "400 Bad Request", "Invalid request.").await;
        return None;
    }

    let mut callback_url = redirect_url.clone();
    callback_url.set_query(None);
    let callback_url = format!("{}{}", callback_url.origin().ascii_serialization(), target);
    let redirect_uri = redirect_url.as_str();

    match classify_callback(&callback_url, redirect_uri, expected_state) {
        CallbackRequest::Ignored => {
            respond(
                &mut stream,
                "400 Bad Request",
                "This is not a valid callback for the current appsignal-cli login.",
            )
            .await;
            None
        }
        CallbackRequest::Completed(Ok(code)) => {
            respond(
                &mut stream,
                "200 OK",
                "Authentication complete. You can return to the terminal.",
            )
            .await;
            Some(Ok(code))
        }
        CallbackRequest::Completed(Err(error)) => {
            respond(
                &mut stream,
                "200 OK",
                "Authentication failed. Return to the terminal for details.",
            )
            .await;
            Some(Err(error))
        }
    }
}

/// Accept connections until one delivers the callback for this login, or
/// `deadline` passes. Each connection is handled concurrently with its own
/// read timeout, so an idle or slow connection cannot block the real
/// callback.
async fn accept_callback(
    listener: TcpListener,
    redirect_uri: &str,
    expected_state: &str,
    deadline: Duration,
) -> Result<String> {
    let redirect_url = url::Url::parse(redirect_uri)
        .with_context(|| CliError::msg("Invalid OAuth redirect URI configured"))?;
    let (sender, mut receiver) = tokio::sync::mpsc::channel::<Result<String>>(1);

    let wait = async {
        loop {
            tokio::select! {
                accepted = listener.accept() => {
                    let (stream, _) = accepted.context(CliError::OAuthLocal)?;
                    let sender = sender.clone();
                    let redirect_url = redirect_url.clone();
                    let expected_state = expected_state.to_string();
                    tokio::spawn(async move {
                        if let Some(result) =
                            handle_callback_connection(stream, &redirect_url, &expected_state).await
                        {
                            let _ = sender.send(result).await;
                        }
                    });
                }
                Some(result) = receiver.recv() => return result,
            }
        }
    };

    timeout(deadline, wait)
        .await
        .context(CliError::OAuthLocal)?
}

async fn wait_for_loopback_callback(redirect_uri: &str, expected_state: &str) -> Result<String> {
    let redirect_url = url::Url::parse(redirect_uri)
        .with_context(|| CliError::msg("Invalid OAuth redirect URI configured"))?;
    let port = redirect_url.port_or_known_default().context(CliError::msg(
        "Loopback OAuth redirect URI must include a port",
    ))?;
    let listener = TcpListener::bind(("127.0.0.1", port))
        .await
        .context(CliError::OAuthLocal)?;

    crate::status!("Waiting for OAuth callback on {} ...", redirect_uri);

    accept_callback(listener, redirect_uri, expected_state, CALLBACK_TIMEOUT).await
}

/// Run the full OAuth PKCE authorization flow.
///
/// 1. Open the browser to AppSignal's authorization page.
/// 2. After the user authorizes, the browser redirects to the configured
///    callback URL.
/// 3. The CLI receives the callback automatically on the local loopback URL.
/// 4. Exchange the authorization code for access and refresh tokens.
pub async fn perform_oauth_flow(
    base_url: Option<&str>,
    client_id: Option<&str>,
) -> Result<OAuthFlowResult> {
    let config = resolve_oauth_config(base_url, client_id).await?;

    // Step 1: PKCE parameters
    let code_verifier = generate_code_verifier();
    let code_challenge = generate_code_challenge(&code_verifier);
    let state = generate_state();

    // Step 2: Build and open the authorization URL
    let authorize_url = build_authorize_url(&config, &state, &code_challenge);

    crate::status!("Opening your browser to authenticate with AppSignal...");

    if open::that(&authorize_url).is_err() {
        crate::status!("Could not open browser automatically.");
        crate::status!("Please open the following URL in your browser:");
        crate::status!("  {}", authorize_url);
    }

    // Step 3 and 4: Wait for the callback with the expected state and take
    // the authorization code from it.
    let code = wait_for_loopback_callback(&config.redirect_uri, &state).await?;

    // Step 5: Exchange the code for tokens
    crate::status!("Exchanging authorization code for tokens...");

    let credentials = exchange_code(&config, &code, &code_verifier).await?;
    crate::status!("OK");

    Ok(OAuthFlowResult {
        client_id: config.client_id,
        credentials,
    })
}

// -- urlencoding helper (minimal, avoids another dependency) --
mod urlencoding {
    use std::fmt;

    pub struct Encoded<'a>(pub &'a str);

    impl<'a> fmt::Display for Encoded<'a> {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            for byte in self.0.bytes() {
                match byte {
                    b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                        write!(f, "{}", byte as char)?;
                    }
                    _ => {
                        write!(f, "%{:02X}", byte)?;
                    }
                }
            }
            Ok(())
        }
    }

    pub fn encode(input: &str) -> Encoded<'_> {
        Encoded(input)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client_headers::{CLIENT_NAME, CLIENT_VERSION, USER_AGENT_VALUE};

    #[test]
    fn test_code_verifier_length() {
        let verifier = generate_code_verifier();
        // 32 bytes base64url-encoded ≈ 43 chars
        assert!(verifier.len() >= 32);
    }

    #[test]
    fn test_code_verifier_is_url_safe() {
        let verifier = generate_code_verifier();
        for c in verifier.chars() {
            assert!(
                c.is_ascii_alphanumeric() || c == '-' || c == '_',
                "Invalid character in code verifier: {}",
                c
            );
        }
    }

    #[test]
    fn test_code_challenge_deterministic() {
        let verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
        let challenge = generate_code_challenge(verifier);
        let challenge2 = generate_code_challenge(verifier);
        assert_eq!(challenge, challenge2);
    }

    #[test]
    fn test_code_challenge_differs_from_verifier() {
        let verifier = generate_code_verifier();
        let challenge = generate_code_challenge(&verifier);
        assert_ne!(verifier, challenge);
    }

    #[test]
    fn test_state_is_unique() {
        let state1 = generate_state();
        let state2 = generate_state();
        assert_ne!(state1, state2);
    }

    #[test]
    fn test_state_is_url_safe() {
        let state = generate_state();
        for c in state.chars() {
            assert!(
                c.is_ascii_alphanumeric() || c == '-' || c == '_',
                "Invalid character in state: {}",
                c
            );
        }
    }

    #[test]
    fn test_build_authorize_url() {
        let config = OAuthConfig::new(Some("https://test.appsignal.com"), None);
        let url = build_authorize_url(&config, "mystate", "mychallenge");

        assert!(url.starts_with("https://test.appsignal.com/oauth/authorize?"));
        assert!(url.contains("response_type=code"));
        assert!(url.contains(&format!("client_id={}", PRODUCTION_CLIENT_ID)));
        assert!(url.contains("redirect_uri=http%3A%2F%2F127.0.0.1%3A9789%2Fcallback"));
        assert!(url.contains("state=mystate"));
        assert!(url.contains("code_challenge=mychallenge"));
        assert!(url.contains("code_challenge_method=S256"));
        assert!(url.contains("scope=user%3Aread%20app%3Aread%20app%3Awrite"));
    }

    #[test]
    fn test_oauth_config_default_urls() {
        let config = OAuthConfig::new(None, None);
        assert_eq!(
            config.authorize_url,
            "https://appsignal.com/oauth/authorize"
        );
        assert_eq!(config.token_url, "https://appsignal.com/oauth/token");
        assert_eq!(config.client_id, PRODUCTION_CLIENT_ID);
        assert_eq!(config.redirect_uri, "http://127.0.0.1:9789/callback");
        assert_eq!(config.scopes, "user:read app:read app:write");
    }

    #[test]
    fn test_oauth_config_custom_base() {
        let config = OAuthConfig::new(Some("https://staging.lol"), None);
        assert_eq!(config.authorize_url, "https://staging.lol/oauth/authorize");
        assert_eq!(config.token_url, "https://staging.lol/oauth/token");
        // redirect_uri and client_id are the same regardless of base
        assert_eq!(config.redirect_uri, "http://127.0.0.1:9789/callback");
        assert_eq!(config.client_id, PRODUCTION_CLIENT_ID);
    }

    #[test]
    fn test_oauth_config_custom_client_id_override() {
        let config = OAuthConfig::new(Some("https://staging.lol"), Some("staging-client-id"));
        assert_eq!(config.client_id, "staging-client-id");
    }

    #[tokio::test]
    async fn test_resolve_oauth_config_uses_dynamic_client_registration() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/.well-known/oauth-authorization-server",
            ))
            .and(wiremock::matchers::header("user-agent", USER_AGENT_VALUE))
            .and(wiremock::matchers::header(
                "x-appsignal-client",
                CLIENT_NAME,
            ))
            .and(wiremock::matchers::header(
                "x-appsignal-client-version",
                CLIENT_VERSION,
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "authorization_endpoint": format!("{}/oauth/authorize", server.uri()),
                    "token_endpoint": format!("{}/oauth/token", server.uri()),
                    "registration_endpoint": format!("{}/oauth/register", server.uri())
                })),
            )
            .mount(&server)
            .await;

        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/oauth/register"))
            .respond_with(
                wiremock::ResponseTemplate::new(201).set_body_json(serde_json::json!({
                    "client_id": "dynamic-client-id"
                })),
            )
            .mount(&server)
            .await;

        let config = resolve_oauth_config(Some(&server.uri()), None)
            .await
            .unwrap();

        assert_eq!(config.client_id, "dynamic-client-id");
        assert_eq!(
            config.authorize_url,
            format!("{}/oauth/authorize", server.uri())
        );
        assert_eq!(config.token_url, format!("{}/oauth/token", server.uri()));
    }

    #[tokio::test]
    async fn test_resolve_oauth_config_rejects_cleartext_metadata_endpoints() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/.well-known/oauth-authorization-server",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "authorization_endpoint": format!("{}/oauth/authorize", server.uri()),
                    "token_endpoint": "http://attacker.example/oauth/token"
                })),
            )
            .mount(&server)
            .await;

        let err = resolve_oauth_config(Some(&server.uri()), None)
            .await
            .err()
            .expect("cleartext token endpoint should be rejected");
        assert!(err.to_string().contains("must use `https://`"));
    }

    #[tokio::test]
    async fn test_resolve_oauth_config_falls_back_when_metadata_missing() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/.well-known/oauth-authorization-server",
            ))
            .respond_with(wiremock::ResponseTemplate::new(404))
            .mount(&server)
            .await;

        let config = resolve_oauth_config(Some(&server.uri()), None)
            .await
            .unwrap();

        assert_eq!(config.client_id, PRODUCTION_CLIENT_ID);
        assert_eq!(
            config.authorize_url,
            format!("{}/oauth/authorize", server.uri())
        );
        assert_eq!(config.token_url, format!("{}/oauth/token", server.uri()));
    }

    #[tokio::test]
    async fn test_refresh_access_token_without_client_id_uses_default_client_id() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/oauth/token"))
            .and(wiremock::matchers::body_string_contains(format!(
                "client_id={}",
                PRODUCTION_CLIENT_ID
            )))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "access_token": "refreshed-token",
                    "refresh_token": "new-refresh",
                    "expires_in": 7200,
                    "token_type": "Bearer"
                })),
            )
            .mount(&server)
            .await;

        let creds = refresh_access_token(Some(&server.uri()), None, "old-refresh")
            .await
            .unwrap();
        assert_eq!(creds.access_token, "refreshed-token");
    }

    #[test]
    fn test_parse_callback_url_success() {
        let url = "http://127.0.0.1:9789/callback?code=abc123&state=mystate";
        let code = parse_callback_url(url, DEFAULT_REDIRECT_URI, "mystate").unwrap();
        assert_eq!(code, "abc123");
    }

    #[test]
    fn test_parse_callback_url_state_mismatch() {
        let url = "http://127.0.0.1:9789/callback?code=abc123&state=wrong";
        let result = parse_callback_url(url, DEFAULT_REDIRECT_URI, "mystate");
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("state mismatch"));
    }

    #[test]
    fn test_parse_callback_url_error_response() {
        let url =
            "http://127.0.0.1:9789/callback?error=access_denied&error_description=User+denied";
        let result = parse_callback_url(url, DEFAULT_REDIRECT_URI, "mystate");
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("access_denied"));
    }

    #[test]
    fn test_parse_callback_url_missing_code() {
        let url = "http://127.0.0.1:9789/callback?state=mystate";
        let result = parse_callback_url(url, DEFAULT_REDIRECT_URI, "mystate");
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("Missing 'code'"));
    }

    #[test]
    fn test_parse_callback_url_missing_state() {
        let url = "http://127.0.0.1:9789/callback?code=abc123";
        let result = parse_callback_url(url, DEFAULT_REDIRECT_URI, "mystate");
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("Missing 'state'"));
    }

    #[test]
    fn test_parse_callback_url_invalid_url() {
        let result = parse_callback_url("not a url", DEFAULT_REDIRECT_URI, "mystate");
        assert!(result.is_err());
    }

    #[test]
    fn test_parse_callback_url_rejects_wrong_redirect_uri() {
        let url = "appsignal://callback?code=abc123&state=mystate";
        let result = parse_callback_url(url, DEFAULT_REDIRECT_URI, "mystate");
        assert!(result.is_err());
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("Expected a URL starting with"));
    }

    #[test]
    fn test_urlencoding_basic() {
        let encoded = format!("{}", urlencoding::encode("hello world"));
        assert_eq!(encoded, "hello%20world");
    }

    #[test]
    fn test_urlencoding_special_chars() {
        let encoded = format!("{}", urlencoding::encode("a=b&c=d"));
        assert_eq!(encoded, "a%3Db%26c%3Dd");
    }

    #[test]
    fn test_urlencoding_safe_chars_preserved() {
        let encoded = format!("{}", urlencoding::encode("abc-123_test.value~ok"));
        assert_eq!(encoded, "abc-123_test.value~ok");
    }

    #[tokio::test]
    async fn test_exchange_code_success() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/oauth/token"))
            .and(wiremock::matchers::header("user-agent", USER_AGENT_VALUE))
            .and(wiremock::matchers::header(
                "x-appsignal-client",
                CLIENT_NAME,
            ))
            .and(wiremock::matchers::header(
                "x-appsignal-client-version",
                CLIENT_VERSION,
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "access_token": "new-access-token",
                    "refresh_token": "new-refresh-token",
                    "expires_in": 3600,
                    "token_type": "Bearer"
                })),
            )
            .mount(&server)
            .await;

        let config = OAuthConfig::new(Some(&server.uri()), None);
        let result = exchange_code(&config, "auth-code", "verifier").await;

        let creds = result.unwrap();
        assert_eq!(creds.access_token, "new-access-token");
        assert_eq!(creds.refresh_token, Some("new-refresh-token".to_string()));
        assert!(creds.expires_at.is_some());
    }

    #[tokio::test]
    async fn test_exchange_code_failure() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/oauth/token"))
            .respond_with(wiremock::ResponseTemplate::new(400).set_body_string("invalid_grant"))
            .mount(&server)
            .await;

        let config = OAuthConfig::new(Some(&server.uri()), None);
        let result = exchange_code(&config, "bad-code", "verifier").await;

        assert!(result.is_err());
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("OAuth token exchange failed"));
    }

    #[tokio::test]
    async fn test_refresh_access_token_success() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/oauth/token"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "access_token": "refreshed-token",
                    "refresh_token": "new-refresh",
                    "expires_in": 7200,
                    "token_type": "Bearer"
                })),
            )
            .mount(&server)
            .await;

        let creds = refresh_access_token(Some(&server.uri()), None, "old-refresh")
            .await
            .unwrap();
        assert_eq!(creds.access_token, "refreshed-token");
        assert_eq!(creds.refresh_token, Some("new-refresh".to_string()));
    }

    #[tokio::test]
    async fn test_refresh_access_token_failure() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/oauth/token"))
            .respond_with(wiremock::ResponseTemplate::new(401).set_body_string("invalid_token"))
            .mount(&server)
            .await;

        let result = refresh_access_token(Some(&server.uri()), None, "bad-refresh").await;
        assert!(result.is_err());
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("OAuth token refresh failed"));
    }

    #[tokio::test]
    async fn test_refresh_access_token_uses_custom_client_id() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/oauth/token"))
            .and(wiremock::matchers::body_string_contains(
                "client_id=staging-client-id",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "access_token": "refreshed-token",
                    "refresh_token": "new-refresh",
                    "expires_in": 7200,
                    "token_type": "Bearer"
                })),
            )
            .mount(&server)
            .await;

        let creds = refresh_access_token(
            Some(&server.uri()),
            Some("staging-client-id"),
            "old-refresh",
        )
        .await
        .unwrap();
        assert_eq!(creds.access_token, "refreshed-token");
    }

    // -- loopback callback listener --

    async fn bind_test_listener() -> (TcpListener, String) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        (listener, format!("http://127.0.0.1:{}/callback", port))
    }

    fn port_of(redirect_uri: &str) -> u16 {
        url::Url::parse(redirect_uri).unwrap().port().unwrap()
    }

    /// Send raw bytes to the listener and return the HTTP response.
    async fn send_raw(port: u16, request: &[u8]) -> String {
        let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .unwrap();
        stream.write_all(request).await.unwrap();
        let mut response = String::new();
        let _ = timeout(Duration::from_secs(5), stream.read_to_string(&mut response)).await;
        response
    }

    async fn send_get(port: u16, target: &str) -> String {
        send_raw(
            port,
            format!("GET {} HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n", target).as_bytes(),
        )
        .await
    }

    #[tokio::test]
    async fn test_callback_listener_returns_code_for_valid_callback() {
        let (listener, redirect_uri) = bind_test_listener().await;
        let port = port_of(&redirect_uri);
        let waiting = tokio::spawn(async move {
            accept_callback(listener, &redirect_uri, "xyz", Duration::from_secs(5)).await
        });

        let response = send_get(port, "/callback?code=abc&state=xyz").await;

        assert!(response.starts_with("HTTP/1.1 200 OK"));
        assert_eq!(waiting.await.unwrap().unwrap(), "abc");
    }

    #[tokio::test]
    async fn test_callback_listener_is_not_blocked_by_idle_connection() {
        let (listener, redirect_uri) = bind_test_listener().await;
        let port = port_of(&redirect_uri);
        let waiting = tokio::spawn(async move {
            accept_callback(listener, &redirect_uri, "xyz", Duration::from_secs(5)).await
        });

        // Like a browser preconnect: connect, send nothing, keep it open.
        let _idle = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .unwrap();

        let started = std::time::Instant::now();
        let response = send_get(port, "/callback?code=abc&state=xyz").await;

        assert!(response.starts_with("HTTP/1.1 200 OK"));
        assert_eq!(waiting.await.unwrap().unwrap(), "abc");
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[tokio::test]
    async fn test_callback_listener_ignores_invalid_requests() {
        let (listener, redirect_uri) = bind_test_listener().await;
        let port = port_of(&redirect_uri);
        let waiting = tokio::spawn(async move {
            accept_callback(listener, &redirect_uri, "xyz", Duration::from_secs(10)).await
        });

        for target in [
            "/favicon.ico",
            "/callback",
            "/callback?code=abc",
            "/callback?code=evil&state=wrong",
            "/callback?error=access_denied&state=wrong",
            "/other?code=abc&state=xyz",
        ] {
            let response = send_get(port, target).await;
            assert!(
                response.starts_with("HTTP/1.1 400"),
                "{} should be rejected, got: {}",
                target,
                response
            );
        }
        for raw in [
            b"garbage\r\n\r\n".as_slice(),
            b"POST /callback?code=abc&state=xyz HTTP/1.1\r\n\r\n".as_slice(),
            b"\xff\xfe\r\n\r\n".as_slice(),
        ] {
            assert!(send_raw(port, raw).await.starts_with("HTTP/1.1 400"));
        }

        assert!(!waiting.is_finished());

        let response = send_get(port, "/callback?code=real&state=xyz").await;
        assert!(response.starts_with("HTTP/1.1 200 OK"));
        assert_eq!(waiting.await.unwrap().unwrap(), "real");
    }

    #[tokio::test]
    async fn test_callback_listener_rejects_oversized_request() {
        let (listener, redirect_uri) = bind_test_listener().await;
        let port = port_of(&redirect_uri);
        let waiting = tokio::spawn(async move {
            accept_callback(listener, &redirect_uri, "xyz", Duration::from_secs(10)).await
        });

        let mut oversized = b"GET /callback?code=abc&state=xyz HTTP/1.1\r\n".to_vec();
        oversized.extend(std::iter::repeat_n(b'a', MAX_CALLBACK_REQUEST_BYTES + 1));
        assert!(send_raw(port, &oversized).await.starts_with("HTTP/1.1 400"));
        assert!(!waiting.is_finished());

        send_get(port, "/callback?code=abc&state=xyz").await;
        assert_eq!(waiting.await.unwrap().unwrap(), "abc");
    }

    #[tokio::test]
    async fn test_callback_listener_reports_error_with_matching_state() {
        let (listener, redirect_uri) = bind_test_listener().await;
        let port = port_of(&redirect_uri);
        let waiting = tokio::spawn(async move {
            accept_callback(listener, &redirect_uri, "xyz", Duration::from_secs(5)).await
        });

        send_get(
            port,
            "/callback?error=access_denied&error_description=denied&state=xyz",
        )
        .await;

        let err = waiting.await.unwrap().unwrap_err();
        assert!(err.to_string().contains("access_denied"));
    }

    #[tokio::test]
    async fn test_callback_listener_times_out() {
        let (listener, redirect_uri) = bind_test_listener().await;
        let port = port_of(&redirect_uri);
        let waiting = tokio::spawn(async move {
            accept_callback(listener, &redirect_uri, "xyz", Duration::from_millis(300)).await
        });

        send_get(port, "/callback?code=abc&state=wrong").await;

        assert!(waiting.await.unwrap().is_err());
    }
}
