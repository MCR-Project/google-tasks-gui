pub mod keyring;

use serde::Deserialize;
use std::env;
use std::fmt;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use rand::RngCore;
use sha2::{Digest, Sha256};

const OAUTH_TIMEOUT: Duration = Duration::from_secs(180);

/// OAuth 2.0 token payload returned by Google's token endpoint.
///
/// Implements a redacted [`fmt::Debug`] so bearer and refresh tokens never leak into logs.
#[derive(Deserialize)]
pub struct TokenResponse {
    pub access_token: String,
    pub expires_in: u64,
    pub refresh_token: Option<String>,
    pub token_type: String,
}

impl fmt::Debug for TokenResponse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TokenResponse")
            .field("access_token", &"[REDACTED]")
            .field("expires_in", &self.expires_in)
            .field("refresh_token", &self.refresh_token.as_ref().map(|_| "[REDACTED]"))
            .field("token_type", &self.token_type)
            .finish()
    }
}

/// Generated PKCE verifier/challenge pair and CSRF `state` token.
pub struct PkceChallenge {
    pub code_verifier: String,
    pub code_challenge: String,
    pub state: String,
}

/// Configuration for Google OAuth 2.0 Authorization Code Flow with PKCE.
///
/// Implements a redacted [`fmt::Debug`] so `client_secret` never leaks into logs.
#[derive(Clone)]
pub struct OAuthConfig {
    pub client_id: String,
    pub client_secret: String,
    pub redirect_port: Option<u16>,
}

impl fmt::Debug for OAuthConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OAuthConfig")
            .field("client_id", &self.client_id)
            .field("client_secret", &"[REDACTED]")
            .field("redirect_port", &self.redirect_port)
            .finish()
    }
}

impl OAuthConfig {
    /// Loads `GOOGLE_CLIENT_ID` and `GOOGLE_CLIENT_SECRET` from compile-time env or runtime environment.
    pub fn from_env() -> crate::Result<Self> {
        let (client_id, client_secret) = resolve_client_credentials()?;
        Ok(Self {
            client_id,
            client_secret,
            redirect_port: None,
        })
    }
}

fn resolve_client_credentials() -> crate::Result<(String, String)> {
    let client_id = match option_env!("GOOGLE_CLIENT_ID") {
        Some(val) if !val.is_empty() => val.to_string(),
        _ => env::var("GOOGLE_CLIENT_ID").map_err(|_| {
            crate::GTasksError::Auth(
                "GOOGLE_CLIENT_ID must be set at compile-time or in environment".to_string(),
            )
        })?,
    };
    let client_secret = match option_env!("GOOGLE_CLIENT_SECRET") {
        Some(val) if !val.is_empty() => val.to_string(),
        _ => env::var("GOOGLE_CLIENT_SECRET").map_err(|_| {
            crate::GTasksError::Auth(
                "GOOGLE_CLIENT_SECRET must be set at compile-time or in environment".to_string(),
            )
        })?,
    };
    Ok((client_id, client_secret))
}

fn oauth_http_client() -> crate::Result<reqwest::Client> {
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(30))
        .build()
        .map_err(Into::into)
}

/// Generates a random 32-byte PKCE S256 verifier/challenge pair and CSRF state.
pub fn generate_pkce() -> PkceChallenge {
    let mut bytes = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut bytes);
    let code_verifier = URL_SAFE_NO_PAD.encode(bytes);

    let hash = Sha256::digest(code_verifier.as_bytes());
    let code_challenge = URL_SAFE_NO_PAD.encode(hash);

    let mut bytes = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut bytes);
    let state = URL_SAFE_NO_PAD.encode(bytes);

    PkceChallenge {
        code_verifier,
        code_challenge,
        state,
    }
}

fn percent_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(val) = u8::from_str_radix(hex, 16) {
                    out.push(val);
                    i += 3;
                    continue;
                }
            }
        }
        if bytes[i] == b'+' {
            out.push(b' ');
        } else {
            out.push(bytes[i]);
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[derive(Debug, PartialEq, Eq)]
enum CallbackParse {
    Valid { code: String, state: String },
    OAuthError(String),
    IgnorePath,
    Malformed,
}

fn parse_callback_request(request: &str) -> CallbackParse {
    let Some(request_line) = request.lines().next() else {
        return CallbackParse::Malformed;
    };
    let mut parts = request_line.split_whitespace();
    let Some(method) = parts.next() else {
        return CallbackParse::Malformed;
    };
    let Some(target) = parts.next() else {
        return CallbackParse::Malformed;
    };

    if method != "GET" {
        return CallbackParse::IgnorePath;
    }

    let (path, query) = match target.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (target, None),
    };

    if path != "/callback" {
        return CallbackParse::IgnorePath;
    }

    let Some(query) = query else {
        return CallbackParse::Malformed;
    };

    let mut code: Option<String> = None;
    let mut state: Option<String> = None;
    let mut error: Option<String> = None;

    for pair in query.split('&') {
        if let Some((raw_k, raw_v)) = pair.split_once('=') {
            let k = percent_decode(raw_k);
            let v = percent_decode(raw_v);
            match k.as_str() {
                "code" => code = Some(v),
                "state" => state = Some(v),
                "error" => error = Some(v),
                _ => {}
            }
        }
    }

    if let Some(err) = error {
        return CallbackParse::OAuthError(err);
    }

    match (code, state) {
        (Some(c), Some(s)) if !c.is_empty() && !s.is_empty() => {
            CallbackParse::Valid { code: c, state: s }
        }
        _ => CallbackParse::Malformed,
    }
}

/// Runs the OAuth 2.0 PKCE browser authorization flow using a custom URL opener `url_handler`.
pub async fn authenticate_with_handler<F>(
    config: &OAuthConfig,
    url_handler: F,
) -> crate::Result<TokenResponse>
where
    F: FnOnce(&str) -> Result<(), Box<dyn std::error::Error + Send + Sync>>,
{
    let port = config.redirect_port.unwrap_or(8080);
    let listener = match TcpListener::bind(format!("127.0.0.1:{port}")).await {
        Ok(l) => l,
        Err(_) => TcpListener::bind("127.0.0.1:0").await?,
    };
    let local_port = listener.local_addr()?.port();
    let redirect_uri = format!("http://127.0.0.1:{local_port}/callback");
    let scope = "https://www.googleapis.com/auth/tasks";

    let pkce = generate_pkce();

    let auth_url = format!(
        "https://accounts.google.com/o/oauth2/v2/auth?client_id={}&redirect_uri={}&response_type=code&scope={}&access_type=offline&prompt=consent&code_challenge={}&code_challenge_method=S256&state={}",
        percent_encode(&config.client_id),
        percent_encode(&redirect_uri),
        percent_encode(scope),
        percent_encode(&pkce.code_challenge),
        percent_encode(&pkce.state),
    );

    url_handler(&auth_url).map_err(|e| crate::GTasksError::Auth(e.to_string()))?;
    tracing::info!("Listening for OAuth callback on {}...", redirect_uri);

    let (code, returned_state) = tokio::time::timeout(OAUTH_TIMEOUT, async {
        loop {
            let (mut socket, _) = listener.accept().await?;
            let mut buffer = [0u8; 4096];
            let n = socket.read(&mut buffer).await?;
            let request_str = String::from_utf8_lossy(&buffer[..n]);

            match parse_callback_request(&request_str) {
                CallbackParse::IgnorePath => {
                    let _ = socket
                        .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                        .await;
                    continue;
                }
                CallbackParse::OAuthError(err) => {
                    let _ = socket
                        .write_all(b"HTTP/1.1 400 Bad Request\r\nContent-Type: text/html\r\nConnection: close\r\n\r\n<html><body><h1>Authentication denied or cancelled.</h1></body></html>")
                        .await;
                    return Err(crate::GTasksError::Auth(format!("OAuth provider returned error: {err}")));
                }
                CallbackParse::Malformed => {
                    let _ = socket
                        .write_all(b"HTTP/1.1 400 Bad Request\r\nContent-Type: text/html\r\nConnection: close\r\n\r\n<html><body><h1>Invalid OAuth callback request.</h1></body></html>")
                        .await;
                    return Err(crate::GTasksError::Auth(
                        "Failed to extract authorization code from browser callback".to_string(),
                    ));
                }
                CallbackParse::Valid { code, state } => {
                    if state != pkce.state {
                        let _ = socket
                            .write_all(b"HTTP/1.1 400 Bad Request\r\nContent-Type: text/html\r\nConnection: close\r\n\r\n<html><body><h1>OAuth state mismatch.</h1></body></html>")
                            .await;
                        return Err(crate::GTasksError::Auth("OAuth State mismatch".to_string()));
                    }
                    let http_response = "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nConnection: close\r\n\r\n<html><body><h1>Authentication successful! You can close this window.</h1></body></html>";
                    socket.write_all(http_response.as_bytes()).await?;
                    return Ok((code, state));
                }
            }
        }
    })
    .await
    .map_err(|_| crate::GTasksError::Auth("Timed out waiting for OAuth callback".to_string()))??;

    let _ = returned_state;

    tracing::info!("Exchanging authorization code for access token...");
    let client = oauth_http_client()?;
    let token_response = client
        .post("https://oauth2.googleapis.com/token")
        .form(&[
            ("client_id", config.client_id.as_str()),
            ("client_secret", config.client_secret.as_str()),
            ("redirect_uri", redirect_uri.as_str()),
            ("grant_type", "authorization_code"),
            ("code", code.as_str()),
            ("code_verifier", pkce.code_verifier.as_str()),
        ])
        .send()
        .await?
        .error_for_status()?
        .json::<TokenResponse>()
        .await?;
    Ok(token_response)
}

/// Opens the system browser to complete the OAuth 2.0 PKCE authentication flow.
pub async fn authenticate() -> crate::Result<TokenResponse> {
    let config = OAuthConfig::from_env()?;
    authenticate_with_handler(&config, |url| {
        tracing::info!("Please open the following URL in your browser to authenticate:");
        let _ = open::that(url);
        Ok(())
    })
    .await
}

/// Exchanges a saved `refresh_token` for a fresh access token using `config`.
pub async fn refresh_access_token_with_config(
    config: &OAuthConfig,
    refresh_token: &str,
) -> crate::Result<TokenResponse> {
    let client = oauth_http_client()?;
    let token_response = client
        .post("https://oauth2.googleapis.com/token")
        .form(&[
            ("client_id", config.client_id.as_str()),
            ("client_secret", config.client_secret.as_str()),
            ("refresh_token", refresh_token),
            ("grant_type", "refresh_token"),
        ])
        .send()
        .await?
        .error_for_status()?
        .json::<TokenResponse>()
        .await?;
    Ok(token_response)
}

/// Exchanges a saved `refresh_token` for a fresh access token using environment OAuth credentials.
pub async fn refresh_access_token(refresh_token: &str) -> crate::Result<TokenResponse> {
    let config = OAuthConfig::from_env()?;
    refresh_access_token_with_config(&config, refresh_token).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_generate_pkce_s256() {
        let pkce = generate_pkce();
        assert!(!pkce.code_verifier.is_empty());
        assert!(!pkce.state.is_empty());
        let expected = URL_SAFE_NO_PAD.encode(Sha256::digest(pkce.code_verifier.as_bytes()));
        assert_eq!(pkce.code_challenge, expected);
    }

    #[test]
    fn test_callback_parsing_url_decodes_code() {
        let req = "GET /callback?code=4%2F0AfJohXm&state=xyz123 HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n";
        assert_eq!(
            parse_callback_request(req),
            CallbackParse::Valid {
                code: "4/0AfJohXm".to_string(),
                state: "xyz123".to_string(),
            }
        );
    }

    #[test]
    fn test_callback_ignores_favicon() {
        let req = "GET /favicon.ico HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n";
        assert_eq!(parse_callback_request(req), CallbackParse::IgnorePath);
    }

    #[test]
    fn test_callback_detects_oauth_error() {
        let req = "GET /callback?error=access_denied&state=xyz123 HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n";
        assert_eq!(
            parse_callback_request(req),
            CallbackParse::OAuthError("access_denied".to_string())
        );
    }

    #[test]
    fn test_debug_redacts_secrets() {
        let token = TokenResponse {
            access_token: "ya29.super-secret-access".to_string(),
            expires_in: 3600,
            refresh_token: Some("1//0g-super-secret-refresh".to_string()),
            token_type: "Bearer".to_string(),
        };
        let token_dbg = format!("{token:?}");
        assert!(!token_dbg.contains("super-secret"));
        assert!(token_dbg.contains("[REDACTED]"));

        let cfg = OAuthConfig {
            client_id: "client-123".to_string(),
            client_secret: "GOCSPX-top-secret".to_string(),
            redirect_port: Some(8080),
        };
        let cfg_dbg = format!("{cfg:?}");
        assert!(!cfg_dbg.contains("GOCSPX-top-secret"));
        assert!(cfg_dbg.contains("[REDACTED]"));
        assert!(cfg_dbg.contains("client-123"));
    }
}
