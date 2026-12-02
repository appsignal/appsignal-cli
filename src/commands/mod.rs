pub mod about;
pub mod apps;
pub mod auth;
pub mod dashboards;
pub mod feedback;
mod incident_enrichment;
pub mod incidents;
pub mod logs;
pub mod project;
pub mod skill;
pub mod traces;
pub mod triggers;

use crate::api::AppSignalClient;
use crate::config::Config;
use crate::error::CliError;
use crate::oauth;
use anyhow::Result;

/// Resolve the organization slug: use explicit --org if given, fall back to config.
pub fn resolve_org(explicit: Option<&str>, config: &Config) -> Result<String> {
    if let Some(org) = explicit {
        return Ok(org.to_string());
    }
    config
        .org
        .as_deref()
        .filter(|o| !o.is_empty())
        .map(|o| o.to_string())
        .ok_or_else(|| {
            CliError::msg(
                "No organization configured. Run `appsignal-cli apps list` first, \
                 or set it with `appsignal-cli apps set-org --org <slug>`.",
            )
            .into()
        })
}

/// Create an authenticated [`AppSignalClient`] from the current config.
///
/// If OAuth credentials are present and the access token has expired, this
/// function automatically refreshes the token and persists the updated
/// credentials before returning the client.
pub async fn authenticated_client(config: &mut Config) -> Result<AppSignalClient> {
    let endpoint = config.endpoint_base_url()?;
    let rest_endpoint = config.rest_endpoint_base_url()?;

    refresh_oauth_if_needed(config, endpoint.as_deref()).await?;

    let auth = config.auth_method()?;
    Ok(AppSignalClient::with_auth_endpoints(
        auth,
        endpoint.as_deref(),
        rest_endpoint.as_deref(),
    ))
}

/// Refresh expired OAuth credentials in the current config, if possible.
pub async fn refresh_oauth_if_needed(config: &mut Config, endpoint: Option<&str>) -> Result<()> {
    if config.oauth.is_some() && config.oauth_token_expired() {
        let oauth = config.oauth.as_ref().unwrap();
        if let Some(ref refresh_token) = oauth.refresh_token {
            let new_creds =
                oauth::refresh_access_token(endpoint, config.oauth_client_id(), refresh_token)
                    .await?;
            config.oauth = Some(new_creds);
            config.save()?;
        } else {
            anyhow::bail!(CliError::msg(
                "OAuth access token has expired and no refresh token is available.\n\
                 Please re-authenticate with `appsignal-cli auth login`."
            ));
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::OAuthCredentials;
    use std::fs;
    use tempfile::TempDir;

    async fn mock_token_endpoint() -> wiremock::MockServer {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/oauth/token"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "access_token": "refreshed-access",
                    "refresh_token": "refreshed-refresh",
                    "expires_in": 7200,
                    "token_type": "Bearer"
                })),
            )
            .mount(&server)
            .await;
        server
    }

    fn expired_credentials() -> OAuthCredentials {
        OAuthCredentials {
            access_token: "expired-access".to_string(),
            refresh_token: Some("old-refresh".to_string()),
            expires_at: Some(0),
        }
    }

    #[cfg(unix)]
    fn file_mode(path: &std::path::Path) -> u32 {
        use std::os::unix::fs::PermissionsExt;
        fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[tokio::test]
    async fn test_refresh_persists_private_global_credentials() {
        let server = mock_token_endpoint().await;
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(&path, "org = \"org\"\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        }

        let mut config = Config {
            oauth: Some(expired_credentials()),
            active_path: Some(path.clone()),
            ..Config::default()
        };
        refresh_oauth_if_needed(&mut config, Some(&server.uri()))
            .await
            .unwrap();

        let contents = fs::read_to_string(&path).unwrap();
        assert!(contents.contains("refreshed-access"));
        #[cfg(unix)]
        assert_eq!(file_mode(&path), 0o600);
    }

    #[tokio::test]
    async fn test_refresh_keeps_project_tokens_out_of_project_file() {
        let server = mock_token_endpoint().await;
        let project = TempDir::new().unwrap();
        let credentials = TempDir::new().unwrap();
        let local_path = project.path().join(".appsignal.toml");
        let credentials_path = credentials.path().join("project.toml");

        let mut config = Config {
            org: Some("project-org".to_string()),
            oauth: Some(expired_credentials()),
            active_path: Some(local_path.clone()),
            credentials_path: Some(credentials_path.clone()),
            ..Config::default()
        };
        refresh_oauth_if_needed(&mut config, Some(&server.uri()))
            .await
            .unwrap();

        let project_file = fs::read_to_string(&local_path).unwrap();
        assert!(project_file.contains("project-org"));
        assert!(!project_file.contains("refreshed"));
        let credentials_file = fs::read_to_string(&credentials_path).unwrap();
        assert!(credentials_file.contains("refreshed-access"));
        assert!(credentials_file.contains("refreshed-refresh"));
        #[cfg(unix)]
        assert_eq!(file_mode(&credentials_path), 0o600);
    }

    #[test]
    fn test_resolve_org_explicit() {
        let config = Config::default();
        let result = resolve_org(Some("explicit-org"), &config).unwrap();
        assert_eq!(result, "explicit-org");
    }

    #[test]
    fn test_resolve_org_explicit_overrides_config() {
        let config = Config {
            org: Some("config-org".to_string()),
            ..Config::default()
        };
        let result = resolve_org(Some("explicit-org"), &config).unwrap();
        assert_eq!(result, "explicit-org");
    }

    #[test]
    fn test_resolve_org_from_config() {
        let config = Config {
            org: Some("config-org".to_string()),
            ..Config::default()
        };
        let result = resolve_org(None, &config).unwrap();
        assert_eq!(result, "config-org");
    }

    #[test]
    fn test_resolve_org_empty_config() {
        let config = Config {
            org: Some("".to_string()),
            ..Config::default()
        };
        let err = resolve_org(None, &config).unwrap_err();
        assert!(err.to_string().contains("No organization configured"));
        assert!(err.to_string().contains("appsignal-cli apps list"));
    }

    #[test]
    fn test_resolve_org_none() {
        let config = Config::default();
        let err = resolve_org(None, &config).unwrap_err();
        assert!(err.to_string().contains("No organization configured"));
        assert!(err.to_string().contains("appsignal-cli apps list"));
    }
}
