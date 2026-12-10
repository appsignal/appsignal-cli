use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use crate::error::CliError;

const LOCAL_CONFIG_FILE_NAME: &str = ".appsignal.toml";
const CREDENTIALS_DIR_NAME: &str = "credentials";

/// Describes how the CLI authenticates with the AppSignal API.
#[derive(Debug, Clone, PartialEq)]
pub enum AuthMethod {
    /// OAuth access token sent as a Bearer header, with optional refresh support.
    OAuth {
        access_token: String,
        refresh_token: Option<String>,
        /// Seconds since UNIX epoch when the access token expires.
        expires_at: Option<i64>,
    },
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct Config {
    pub org: Option<String>,
    pub endpoint: Option<String>,
    /// Optional REST/public API base URL. Falls back to `endpoint` when unset.
    pub rest_endpoint: Option<String>,
    /// Optional contact email used when submitting CLI feedback.
    pub feedback_email: Option<String>,
    /// OAuth client ID used for login and token refresh. Defaults to the production
    /// client when unset.
    pub oauth_client_id: Option<String>,
    /// OAuth credentials for the active config.
    ///
    /// For the global config these are stored in the config file itself. For a
    /// project-local config they are stored outside the project, in the file at
    /// `credentials_path`, so tokens never end up in a project directory.
    pub oauth: Option<OAuthCredentials>,
    #[serde(skip)]
    pub(crate) active_path: Option<PathBuf>,
    /// Where a project-local config keeps its OAuth credentials.
    #[serde(skip)]
    pub(crate) credentials_path: Option<PathBuf>,
}

/// OAuth credentials for a project-local config, stored in the user's config
/// directory instead of the project.
#[derive(Debug, Serialize, Deserialize)]
struct ProjectCredentials {
    /// The project config these credentials belong to. Informational only.
    config_path: String,
    oauth: OAuthCredentials,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct OAuthCredentials {
    pub access_token: String,
    pub refresh_token: Option<String>,
    /// Seconds since UNIX epoch when the access token expires.
    pub expires_at: Option<i64>,
}

impl Config {
    /// Returns the AppSignal config directory: ~/.config/appsignal
    fn default_dir() -> Result<PathBuf> {
        Ok(dirs::config_dir()
            .context(CliError::ConfigIo)?
            .join("appsignal"))
    }

    /// Returns the default path to the config file: ~/.config/appsignal/config.toml
    fn default_path() -> Result<PathBuf> {
        Ok(Self::default_dir()?.join("config.toml"))
    }

    /// Returns the directory with credentials for project-local configs:
    /// ~/.config/appsignal/credentials
    fn credentials_dir() -> Result<PathBuf> {
        Ok(Self::default_dir()?.join(CREDENTIALS_DIR_NAME))
    }

    /// Returns the nearest project-local config override, if one exists.
    fn local_override_path() -> Result<Option<PathBuf>> {
        let current_dir = std::env::current_dir().context(CliError::ConfigIo)?;
        Ok(Self::local_override_path_from(&current_dir))
    }

    fn local_override_path_from(start_dir: &Path) -> Option<PathBuf> {
        let project_root = Self::project_root_from(start_dir);
        Self::local_override_path_with_project_root(start_dir, project_root.as_deref())
    }

    fn local_override_path_with_project_root(
        start_dir: &Path,
        project_root: Option<&Path>,
    ) -> Option<PathBuf> {
        for dir in start_dir.ancestors() {
            let path = dir.join(LOCAL_CONFIG_FILE_NAME);
            if path.exists() {
                return Some(path);
            }

            if project_root == Some(dir) || project_root.is_none() {
                break;
            }
        }

        None
    }

    fn project_root_from(start_dir: &Path) -> Option<PathBuf> {
        start_dir
            .ancestors()
            .find(|dir| dir.join(".git").exists())
            .map(Path::to_path_buf)
    }

    fn local_override_target_path() -> Result<PathBuf> {
        let current_dir = std::env::current_dir().context(CliError::ConfigIo)?;
        Ok(Self::local_override_target_path_from(&current_dir))
    }

    fn local_override_target_path_from(start_dir: &Path) -> PathBuf {
        let project_root = Self::project_root_from(start_dir);
        Self::local_override_target_path_with_project_root(start_dir, project_root.as_deref())
    }

    fn local_override_target_path_with_project_root(
        start_dir: &Path,
        project_root: Option<&Path>,
    ) -> PathBuf {
        if let Some(path) = Self::local_override_path_with_project_root(start_dir, project_root) {
            path
        } else if let Some(project_root) = project_root {
            project_root.join(LOCAL_CONFIG_FILE_NAME)
        } else {
            start_dir.join(LOCAL_CONFIG_FILE_NAME)
        }
    }

    /// Load the effective config from disk.
    ///
    /// When the current directory (or one of its parents) contains
    /// `.appsignal.toml`, that file becomes the active config for the project.
    /// Otherwise the CLI falls back to `~/.config/appsignal/config.toml`.
    pub fn load() -> Result<Self> {
        if let Some(local_path) = Self::local_override_path()? {
            Self::load_local_only_at(&local_path, &Self::credentials_dir()?)
        } else {
            let global_path = Self::default_path()?;
            let mut config = Self::load_from_path(&global_path)?;
            config.active_path = Some(global_path);
            Ok(config)
        }
    }

    fn load_from_path(path: &Path) -> Result<Self> {
        if !path.exists() {
            return Ok(Self::default());
        }
        let contents = fs::read_to_string(path).context(CliError::ConfigIo)?;
        let mut config: Config = toml::from_str(&contents).context(CliError::ConfigIo)?;
        config.active_path = None;
        config.credentials_path = None;
        if config.oauth.is_some() {
            restrict_permissions(path);
        }
        Ok(config)
    }

    pub(crate) fn load_local_only() -> Result<Self> {
        let path = Self::local_override_target_path()?;
        Self::load_local_only_at(&path, &Self::credentials_dir()?)
    }

    /// Load a project-local config and its credentials.
    ///
    /// Older versions stored OAuth tokens in the project file itself. Those
    /// tokens are moved to the private credentials directory on load, and the
    /// project file is rewritten without them.
    fn load_local_only_at(path: &Path, credentials_dir: &Path) -> Result<Self> {
        let mut config = Self::load_from_path(path)?;
        let credentials_path = project_credentials_path(path, credentials_dir);
        config.active_path = Some(path.to_path_buf());
        config.credentials_path = Some(credentials_path.clone());

        if config.oauth.is_some() {
            match config.save() {
                Ok(()) => crate::status!(
                    "Moved OAuth credentials out of {} to {}.\n\
                     If {} was ever committed, shared, or readable by other users, \
                     revoke the tokens in your AppSignal account settings (OAuth Tokens) \
                     and run `appsignal-cli auth login` again.",
                    path.display(),
                    credentials_path.display(),
                    path.display()
                ),
                Err(_) => crate::status!(
                    "Warning: {} contains OAuth credentials, but they could not be moved to {}. \
                     Run `appsignal-cli auth logout` and `appsignal-cli auth login` to store them safely.",
                    path.display(),
                    credentials_path.display()
                ),
            }
        } else {
            config.oauth = load_project_credentials(&credentials_path)?;
        }

        Ok(config)
    }

    /// Persist the config to the active config file.
    ///
    /// Config loaded through `Config::load()` is saved back to the active
    /// project config when one exists, otherwise to the global config file.
    /// Project configs never store OAuth tokens in the project file; those
    /// are written to the private credentials file instead.
    pub fn save(&self) -> Result<()> {
        let path = match &self.active_path {
            Some(path) => path.clone(),
            None => Self::default_path()?,
        };

        match &self.credentials_path {
            Some(credentials_path) => {
                // Write the credentials first so a failure part-way through
                // never drops them.
                self.save_project_credentials(credentials_path, &path)?;
                let project_config = Config {
                    oauth: None,
                    ..self.clone()
                };
                project_config.save_to(&path)
            }
            None => self.save_to(&path),
        }
    }

    fn save_project_credentials(&self, credentials_path: &Path, config_path: &Path) -> Result<()> {
        match &self.oauth {
            Some(oauth) => {
                let credentials = ProjectCredentials {
                    config_path: config_path.display().to_string(),
                    oauth: oauth.clone(),
                };
                let contents = toml::to_string_pretty(&credentials).context(CliError::ConfigIo)?;
                if let Some(dir) = credentials_path.parent() {
                    create_private_dir(dir)?;
                }
                write_private_file(credentials_path, &contents)
            }
            None => match fs::remove_file(credentials_path) {
                Ok(()) => Ok(()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(e) => Err(e).context(CliError::ConfigIo),
            },
        }
    }

    /// Clear auth credentials from the active config scope.
    pub fn clear_credentials(&mut self) {
        self.oauth_client_id = None;
        self.oauth = None;
    }

    /// Returns the config file path currently in use.
    pub fn active_path(&self) -> Option<&Path> {
        self.active_path.as_deref()
    }

    /// Returns where a project-local config stores its OAuth credentials.
    pub fn credentials_path(&self) -> Option<&Path> {
        self.credentials_path.as_deref()
    }

    /// Persist the config to a specific path.
    ///
    /// The file is only ever readable and writable by the current user; see
    /// [`write_private_file`].
    pub fn save_to(&self, path: &Path) -> Result<()> {
        let contents = toml::to_string_pretty(self).context(CliError::ConfigIo)?;
        write_private_file(path, &contents)
    }

    /// Determine the authentication method to use.
    pub fn auth_method(&self) -> Result<AuthMethod> {
        if let Some(ref oauth) = self.oauth {
            return Ok(AuthMethod::OAuth {
                access_token: oauth.access_token.clone(),
                refresh_token: oauth.refresh_token.clone(),
                expires_at: oauth.expires_at,
            });
        }

        Err(CliError::msg("Not authenticated. Run `appsignal-cli auth login` first.").into())
    }

    /// Return the configured OAuth client ID, if present and non-empty.
    pub fn oauth_client_id(&self) -> Option<&str> {
        self.oauth_client_id
            .as_deref()
            .filter(|client_id| !client_id.is_empty())
    }

    /// Return the configured AppSignal base URL, if present.
    ///
    /// The `endpoint` config must be a base URL without a path, for example
    /// `https://staging.lol`.
    pub fn endpoint_base_url(&self) -> Result<Option<String>> {
        self.endpoint
            .as_deref()
            .filter(|endpoint| !endpoint.is_empty())
            .map(normalize_base_url)
            .transpose()
    }

    /// Return the configured AppSignal REST base URL, if present.
    ///
    /// When unset, falls back to `endpoint` so existing configurations keep
    /// using a single base URL for both GraphQL and REST.
    pub fn rest_endpoint_base_url(&self) -> Result<Option<String>> {
        self.rest_endpoint
            .as_deref()
            .filter(|endpoint| !endpoint.is_empty())
            .or(self
                .endpoint
                .as_deref()
                .filter(|endpoint| !endpoint.is_empty()))
            .map(normalize_base_url)
            .transpose()
    }

    /// Returns true if the stored OAuth access token has expired (or will expire within 60 s).
    pub fn oauth_token_expired(&self) -> bool {
        if let Some(ref oauth) = self.oauth {
            if let Some(expires_at) = oauth.expires_at {
                let now = chrono::Utc::now().timestamp();
                return now >= expires_at - 60; // 60 s grace window
            }
        }
        false
    }
}

impl PartialEq for Config {
    fn eq(&self, other: &Self) -> bool {
        self.org == other.org
            && self.endpoint == other.endpoint
            && self.rest_endpoint == other.rest_endpoint
            && self.feedback_email == other.feedback_email
            && self.oauth_client_id == other.oauth_client_id
            && self.oauth == other.oauth
    }
}

/// Returns the credentials file for a project-local config at `config_path`.
///
/// The file name is a hash of the project config's absolute path, so every
/// project keeps its own credentials, as it did when they were stored in the
/// project file.
fn project_credentials_path(config_path: &Path, credentials_dir: &Path) -> PathBuf {
    let absolute = config_path
        .parent()
        .and_then(|dir| fs::canonicalize(dir).ok())
        .zip(config_path.file_name())
        .map(|(dir, name)| dir.join(name))
        .unwrap_or_else(|| config_path.to_path_buf());
    let digest = Sha256::digest(absolute.to_string_lossy().as_bytes());
    let hex: String = digest.iter().map(|byte| format!("{:02x}", byte)).collect();
    credentials_dir.join(format!("project-{}.toml", hex))
}

fn load_project_credentials(path: &Path) -> Result<Option<OAuthCredentials>> {
    if !path.exists() {
        return Ok(None);
    }
    restrict_permissions(path);
    let contents = fs::read_to_string(path).context(CliError::ConfigIo)?;
    let credentials: ProjectCredentials = toml::from_str(&contents).context(CliError::ConfigIo)?;
    Ok(Some(credentials.oauth))
}

/// Create a directory (and parents) that only the current user can access.
fn create_private_dir(dir: &Path) -> Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(dir).context(CliError::ConfigIo)
}

/// Write `contents` to `path` so the file is only readable by the current user.
///
/// The data is written to a new temporary file in the same directory, which
/// is created with mode 0600 before any data is written, and then renamed
/// over `path`. The resulting file is never readable by other users, whatever
/// the umask or the permissions of a previous file at `path`.
///
/// If `path` is a symlink, the file it points to is replaced, so a symlinked
/// config (for example from a dotfiles repository) keeps working.
fn write_private_file(path: &Path, contents: &str) -> Result<()> {
    let target = resolve_symlink(path);
    let dir = match target.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir.to_path_buf(),
        _ => PathBuf::from("."),
    };
    fs::create_dir_all(&dir).context(CliError::ConfigIo)?;

    // `tempfile` creates the file with O_EXCL and mode 0600 on Unix.
    let mut file = tempfile::Builder::new()
        .prefix(".appsignal-config-")
        .suffix(".tmp")
        .tempfile_in(&dir)
        .context(CliError::ConfigIo)?;
    file.write_all(contents.as_bytes())
        .context(CliError::ConfigIo)?;
    file.as_file().sync_all().context(CliError::ConfigIo)?;
    file.persist(&target)
        .map_err(|e| e.error)
        .context(CliError::ConfigIo)?;
    Ok(())
}

fn resolve_symlink(path: &Path) -> PathBuf {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
        }
        _ => path.to_path_buf(),
    }
}

/// Remove group and other permissions from an existing file that holds
/// credentials. Files written by older versions could be world-readable.
fn restrict_permissions(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(metadata) = fs::metadata(path) {
            let mode = metadata.permissions().mode();
            if mode & 0o077 != 0 {
                let _ = fs::set_permissions(path, fs::Permissions::from_mode(mode & 0o600));
            }
        }
    }
    #[cfg(not(unix))]
    let _ = path;
}

fn normalize_base_url(endpoint: &str) -> Result<String> {
    let mut url = url::Url::parse(endpoint)
        .with_context(|| CliError::msg(format!("Invalid endpoint URL: {}", endpoint)))?;

    if !matches!(url.path(), "" | "/") {
        anyhow::bail!(CliError::msg(format!(
            "Invalid endpoint URL: {}. `endpoint` must be a base URL without a path, for example `https://staging.lol`.",
            endpoint
        )));
    }

    url.set_path("");
    url.set_query(None);
    url.set_fragment(None);
    Ok(url.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn config_path(dir: &TempDir) -> PathBuf {
        dir.path().join("config.toml")
    }

    fn local_config_path(dir: &TempDir) -> PathBuf {
        dir.path().join(LOCAL_CONFIG_FILE_NAME)
    }

    #[test]
    fn test_default_config() {
        let config = Config::default();
        assert_eq!(config.org, None);
    }

    #[test]
    fn test_serde_round_trip() {
        let config = Config {
            org: Some("my-org".to_string()),
            ..Config::default()
        };
        let serialized = toml::to_string_pretty(&config).unwrap();
        let deserialized: Config = toml::from_str(&serialized).unwrap();
        assert_eq!(config, deserialized);
    }

    #[test]
    fn test_serde_round_trip_empty() {
        let config = Config::default();
        let serialized = toml::to_string_pretty(&config).unwrap();
        let deserialized: Config = toml::from_str(&serialized).unwrap();
        assert_eq!(config, deserialized);
    }

    #[test]
    fn test_load_from_missing_file() {
        let dir = TempDir::new().unwrap();
        let path = config_path(&dir);
        let config = Config::load_from_path(&path).unwrap();
        assert_eq!(config, Config::default());
    }

    #[test]
    fn test_save_and_load() {
        let dir = TempDir::new().unwrap();
        let path = config_path(&dir);

        let config = Config {
            org: Some("test-org".to_string()),
            oauth: Some(OAuthCredentials {
                access_token: "test-access-token".to_string(),
                refresh_token: Some("test-refresh-token".to_string()),
                expires_at: Some(1_700_000_000),
            }),
            ..Config::default()
        };
        config.save_to(&path).unwrap();

        let loaded = Config::load_from_path(&path).unwrap();
        assert_eq!(loaded, config);
    }

    #[test]
    fn test_save_creates_parent_dirs() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("nested").join("dir").join("config.toml");

        let config = Config {
            org: Some("test-org".to_string()),
            ..Config::default()
        };
        config.save_to(&path).unwrap();
        assert!(path.exists());
    }

    #[test]
    fn test_delete_existing_file() {
        let dir = TempDir::new().unwrap();
        let path = config_path(&dir);

        let config = Config {
            org: Some("test-org".to_string()),
            ..Config::default()
        };
        config.save_to(&path).unwrap();
        assert!(path.exists());

        fs::remove_file(&path).unwrap();
        assert!(!path.exists());
    }

    #[test]
    fn test_delete_missing_file_is_ok() {
        let dir = TempDir::new().unwrap();
        let path = config_path(&dir);
        // Should not error when file doesn't exist
        if path.exists() {
            fs::remove_file(&path).unwrap();
        }
    }

    #[test]
    fn test_load_partial_config() {
        let dir = TempDir::new().unwrap();
        let path = config_path(&dir);
        fs::write(&path, "org = \"only-org\"\n").unwrap();

        let config = Config::load_from_path(&path).unwrap();
        assert_eq!(config.org, Some("only-org".to_string()));
        assert_eq!(config.oauth, None);
    }

    #[test]
    fn test_load_partial_config_with_rest_endpoint() {
        let dir = TempDir::new().unwrap();
        let path = config_path(&dir);
        fs::write(&path, "rest_endpoint = \"https://public-api.lol\"\n").unwrap();

        let config = Config::load_from_path(&path).unwrap();
        assert_eq!(
            config.rest_endpoint,
            Some("https://public-api.lol".to_string())
        );
    }

    #[test]
    fn test_local_override_path_from_finds_nearest_project_config() {
        let dir = TempDir::new().unwrap();
        let project_root = dir.path().join("project");
        let nested_dir = project_root.join("src").join("bin");
        fs::create_dir_all(&nested_dir).unwrap();

        let local_path = project_root.join(LOCAL_CONFIG_FILE_NAME);
        fs::write(&local_path, "endpoint = \"https://staging.lol\"\n").unwrap();

        assert_eq!(
            Config::local_override_path_with_project_root(&nested_dir, Some(&project_root)),
            Some(local_path)
        );
    }

    #[test]
    fn test_load_local_config_does_not_inherit_missing_global_values() {
        let _global_dir = TempDir::new().unwrap();
        let local_dir = TempDir::new().unwrap();
        let local_path = local_config_path(&local_dir);

        fs::write(
            &local_path,
            concat!(
                "org = \"local-org\"\n",
                "endpoint = \"https://staging.lol\"\n"
            ),
        )
        .unwrap();

        let credentials_dir = TempDir::new().unwrap();
        let config = Config::load_local_only_at(&local_path, credentials_dir.path()).unwrap();

        assert_eq!(config.org, Some("local-org".to_string()));
        assert_eq!(
            config.endpoint_base_url().unwrap(),
            Some("https://staging.lol/".to_string())
        );
        assert_eq!(
            config.rest_endpoint_base_url().unwrap(),
            Some("https://staging.lol/".to_string())
        );
        assert_eq!(config.oauth_client_id(), None);
        assert_eq!(config.oauth, None);
    }

    #[test]
    fn test_load_local_only_at_does_not_copy_global_credentials() {
        let local_dir = TempDir::new().unwrap();
        let local_path = local_config_path(&local_dir);

        let credentials_dir = TempDir::new().unwrap();
        let config = Config::load_local_only_at(&local_path, credentials_dir.path()).unwrap();

        assert_eq!(config.oauth, None);
        assert_eq!(config.active_path(), Some(local_path.as_path()));
    }

    #[test]
    fn test_local_override_target_path_from_prefers_existing_override() {
        let dir = TempDir::new().unwrap();
        let project_root = dir.path().join("project");
        let nested_dir = project_root.join("src").join("bin");
        fs::create_dir_all(&nested_dir).unwrap();

        let local_path = project_root.join(LOCAL_CONFIG_FILE_NAME);
        fs::write(&local_path, "org = \"test-org\"\n").unwrap();

        assert_eq!(
            Config::local_override_target_path_with_project_root(&nested_dir, Some(&project_root)),
            local_path
        );
    }

    #[test]
    fn test_local_override_target_path_from_uses_git_root_when_no_override_exists() {
        let dir = TempDir::new().unwrap();
        let project_root = dir.path().join("project");
        let nested_dir = project_root.join("src").join("bin");
        fs::create_dir_all(project_root.join(".git")).unwrap();
        fs::create_dir_all(&nested_dir).unwrap();

        assert_eq!(
            Config::local_override_target_path_with_project_root(&nested_dir, Some(&project_root)),
            project_root.join(LOCAL_CONFIG_FILE_NAME)
        );
    }

    #[test]
    fn test_local_override_target_path_from_falls_back_to_current_dir() {
        let dir = TempDir::new().unwrap();
        let nested_dir = dir.path().join("scratch");
        fs::create_dir_all(&nested_dir).unwrap();

        assert_eq!(
            Config::local_override_target_path_with_project_root(&nested_dir, None),
            nested_dir.join(LOCAL_CONFIG_FILE_NAME)
        );
    }

    #[test]
    fn test_local_override_path_from_does_not_escape_current_dir_outside_git() {
        let dir = TempDir::new().unwrap();
        let nested_dir = dir.path().join("scratch");
        fs::create_dir_all(&nested_dir).unwrap();
        fs::write(local_config_path(&dir), "org = \"temp-root\"\n").unwrap();

        assert_eq!(
            Config::local_override_path_with_project_root(&nested_dir, None),
            None
        );
    }

    fn sample_credentials(access_token: &str) -> OAuthCredentials {
        OAuthCredentials {
            access_token: access_token.to_string(),
            refresh_token: Some(format!("{}-refresh", access_token)),
            expires_at: Some(1_700_000_000),
        }
    }

    #[cfg(unix)]
    fn file_mode(path: &Path) -> u32 {
        use std::os::unix::fs::PermissionsExt;
        fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    /// Serializes tests that change the process-wide umask.
    #[cfg(unix)]
    static UMASK_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[cfg(unix)]
    fn with_umask<T>(mask: libc::mode_t, f: impl FnOnce() -> T) -> T {
        let _guard = UMASK_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        // SAFETY: umask has no memory-safety preconditions.
        let previous = unsafe { libc::umask(mask) };
        let result = f();
        unsafe { libc::umask(previous) };
        result
    }

    #[test]
    fn test_save_persists_to_local_override_when_active() {
        let local_dir = TempDir::new().unwrap();
        let credentials_dir = TempDir::new().unwrap();
        let local_path = local_config_path(&local_dir);

        fs::write(&local_path, "endpoint = \"https://staging.lol\"\n").unwrap();

        let mut config = Config::load_local_only_at(&local_path, credentials_dir.path()).unwrap();
        config.oauth = Some(sample_credentials("local-access-token"));
        config.save().unwrap();

        let reloaded = Config::load_local_only_at(&local_path, credentials_dir.path()).unwrap();
        assert_eq!(
            reloaded.oauth,
            Some(sample_credentials("local-access-token"))
        );
        assert_eq!(reloaded.endpoint, Some("https://staging.lol".to_string()));
        assert_eq!(reloaded.rest_endpoint, None);
    }

    #[test]
    fn test_project_config_never_stores_tokens_in_project_dir() {
        let local_dir = TempDir::new().unwrap();
        let credentials_dir = TempDir::new().unwrap();
        let local_path = local_config_path(&local_dir);

        let mut config = Config::load_local_only_at(&local_path, credentials_dir.path()).unwrap();
        config.org = Some("project-org".to_string());
        config.oauth = Some(sample_credentials("secret-access-token"));
        config.save().unwrap();

        let project_file = fs::read_to_string(&local_path).unwrap();
        assert!(project_file.contains("project-org"));
        assert!(!project_file.contains("secret-access-token"));
        assert!(!project_file.contains("[oauth]"));

        let credentials_path = config.credentials_path.clone().unwrap();
        assert!(credentials_path.starts_with(credentials_dir.path()));
        let credentials_file = fs::read_to_string(&credentials_path).unwrap();
        assert!(credentials_file.contains("secret-access-token"));

        #[cfg(unix)]
        {
            assert_eq!(file_mode(&credentials_path), 0o600);
            assert_eq!(file_mode(&local_path), 0o600);
        }
    }

    #[test]
    fn test_project_credentials_are_separate_per_project() {
        let project_a = TempDir::new().unwrap();
        let project_b = TempDir::new().unwrap();
        let credentials_dir = TempDir::new().unwrap();

        let mut a =
            Config::load_local_only_at(&local_config_path(&project_a), credentials_dir.path())
                .unwrap();
        a.oauth = Some(sample_credentials("token-a"));
        a.save().unwrap();

        let b = Config::load_local_only_at(&local_config_path(&project_b), credentials_dir.path())
            .unwrap();
        assert_eq!(b.oauth, None);
        assert_ne!(a.credentials_path, b.credentials_path);
    }

    #[test]
    fn test_legacy_project_tokens_are_moved_out_of_project_file() {
        let local_dir = TempDir::new().unwrap();
        let credentials_dir = TempDir::new().unwrap();
        let local_path = local_config_path(&local_dir);
        fs::write(
            &local_path,
            concat!(
                "org = \"legacy-org\"\n",
                "oauth_client_id = \"client-id\"\n",
                "\n[oauth]\n",
                "access_token = \"legacy-access\"\n",
                "refresh_token = \"legacy-refresh\"\n",
                "expires_at = 1700000000\n"
            ),
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&local_path, fs::Permissions::from_mode(0o644)).unwrap();
        }

        let config = Config::load_local_only_at(&local_path, credentials_dir.path()).unwrap();
        let expected = OAuthCredentials {
            access_token: "legacy-access".to_string(),
            refresh_token: Some("legacy-refresh".to_string()),
            expires_at: Some(1_700_000_000),
        };
        assert_eq!(config.oauth, Some(expected.clone()));

        let project_file = fs::read_to_string(&local_path).unwrap();
        assert!(!project_file.contains("legacy-access"));
        assert!(!project_file.contains("legacy-refresh"));
        assert!(project_file.contains("legacy-org"));
        assert!(project_file.contains("client-id"));

        let reloaded = Config::load_local_only_at(&local_path, credentials_dir.path()).unwrap();
        assert_eq!(reloaded.oauth, Some(expected));

        #[cfg(unix)]
        {
            assert_eq!(file_mode(&local_path), 0o600);
            assert_eq!(
                file_mode(config.credentials_path.as_deref().unwrap()),
                0o600
            );
        }
    }

    #[test]
    fn test_project_logout_removes_credentials_file() {
        let local_dir = TempDir::new().unwrap();
        let credentials_dir = TempDir::new().unwrap();
        let local_path = local_config_path(&local_dir);

        let mut config = Config::load_local_only_at(&local_path, credentials_dir.path()).unwrap();
        config.oauth_client_id = Some("client-id".to_string());
        config.oauth = Some(sample_credentials("logout-token"));
        config.save().unwrap();
        let credentials_path = config.credentials_path.clone().unwrap();
        assert!(credentials_path.exists());

        config.clear_credentials();
        config.save().unwrap();

        assert!(!credentials_path.exists());
        let reloaded = Config::load_local_only_at(&local_path, credentials_dir.path()).unwrap();
        assert_eq!(reloaded.oauth, None);
        assert_eq!(reloaded.oauth_client_id, None);
    }

    #[test]
    fn test_global_logout_removes_tokens_from_file() {
        let dir = TempDir::new().unwrap();
        let path = config_path(&dir);

        let mut config = Config {
            org: Some("org".to_string()),
            oauth: Some(sample_credentials("global-logout-token")),
            active_path: Some(path.clone()),
            ..Config::default()
        };
        config.save().unwrap();
        assert!(fs::read_to_string(&path)
            .unwrap()
            .contains("global-logout-token"));

        config.clear_credentials();
        config.save().unwrap();

        let contents = fs::read_to_string(&path).unwrap();
        assert!(!contents.contains("global-logout-token"));
        assert!(contents.contains("org"));
    }

    #[cfg(unix)]
    #[test]
    fn test_new_config_file_is_private_under_umask_022() {
        let dir = TempDir::new().unwrap();
        let path = config_path(&dir);
        let config = Config {
            oauth: Some(sample_credentials("umask-token")),
            ..Config::default()
        };

        with_umask(0o022, || config.save_to(&path).unwrap());

        assert_eq!(file_mode(&path), 0o600);
    }

    #[cfg(unix)]
    #[test]
    fn test_new_config_file_is_private_under_umask_000() {
        let dir = TempDir::new().unwrap();
        let path = config_path(&dir);
        let config = Config {
            oauth: Some(sample_credentials("umask-token")),
            ..Config::default()
        };

        with_umask(0o000, || config.save_to(&path).unwrap());

        assert_eq!(file_mode(&path), 0o600);
    }

    #[cfg(unix)]
    #[test]
    fn test_overwriting_permissive_config_makes_it_private() {
        use std::os::unix::fs::PermissionsExt;
        let dir = TempDir::new().unwrap();
        let path = config_path(&dir);
        fs::write(&path, "org = \"old\"\n").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o666)).unwrap();

        let config = Config {
            oauth: Some(sample_credentials("overwrite-token")),
            ..Config::default()
        };
        config.save_to(&path).unwrap();

        assert_eq!(file_mode(&path), 0o600);
        assert_eq!(Config::load_from_path(&path).unwrap(), config);
    }

    #[cfg(unix)]
    #[test]
    fn test_loading_permissive_config_with_tokens_restricts_it() {
        use std::os::unix::fs::PermissionsExt;
        let dir = TempDir::new().unwrap();
        let path = config_path(&dir);
        fs::write(
            &path,
            "[oauth]\naccess_token = \"tok\"\nexpires_at = 1700000000\n",
        )
        .unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();

        Config::load_from_path(&path).unwrap();

        assert_eq!(file_mode(&path), 0o600);
    }

    #[cfg(unix)]
    #[test]
    fn test_save_through_symlink_updates_target() {
        let dir = TempDir::new().unwrap();
        let target = dir.path().join("dotfiles-config.toml");
        let link = config_path(&dir);
        fs::write(&target, "org = \"old\"\n").unwrap();
        std::os::unix::fs::symlink(&target, &link).unwrap();

        let config = Config {
            org: Some("new".to_string()),
            ..Config::default()
        };
        config.save_to(&link).unwrap();

        assert!(fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(Config::load_from_path(&target).unwrap(), config);
        assert_eq!(file_mode(&target), 0o600);
    }

    #[test]
    fn test_save_leaves_no_temporary_files() {
        let dir = TempDir::new().unwrap();
        let path = config_path(&dir);
        Config::default().save_to(&path).unwrap();
        Config::default().save_to(&path).unwrap();

        let entries: Vec<_> = fs::read_dir(dir.path()).unwrap().collect();
        assert_eq!(entries.len(), 1);
    }

    #[test]
    fn test_clear_credentials_clears_active_config_auth() {
        let dir = TempDir::new().unwrap();
        let local_path = local_config_path(&dir);

        let mut config = Config {
            oauth_client_id: Some("registered-client-id".to_string()),
            oauth: Some(OAuthCredentials {
                access_token: "oauth-access".to_string(),
                refresh_token: Some("oauth-refresh".to_string()),
                expires_at: Some(1_700_000_000),
            }),
            active_path: Some(local_path),
            ..Config::default()
        };

        config.clear_credentials();

        assert_eq!(config.oauth_client_id, None);
        assert_eq!(config.oauth, None);
    }

    #[test]
    fn test_save_overwrites_existing() {
        let dir = TempDir::new().unwrap();
        let path = config_path(&dir);

        let config1 = Config {
            org: Some("first-org".to_string()),
            ..Config::default()
        };
        config1.save_to(&path).unwrap();

        let config2 = Config {
            org: Some("new-org".to_string()),
            oauth: Some(OAuthCredentials {
                access_token: "second-access-token".to_string(),
                refresh_token: None,
                expires_at: Some(1_700_000_000),
            }),
            ..Config::default()
        };
        config2.save_to(&path).unwrap();

        let loaded = Config::load_from_path(&path).unwrap();
        assert_eq!(loaded, config2);
    }

    #[test]
    fn test_auth_method_oauth() {
        let config = Config {
            oauth: Some(OAuthCredentials {
                access_token: "oauth-access".to_string(),
                refresh_token: Some("oauth-refresh".to_string()),
                expires_at: Some(9999999999),
            }),
            ..Config::default()
        };
        let method = config.auth_method().unwrap();
        assert_eq!(
            method,
            AuthMethod::OAuth {
                access_token: "oauth-access".to_string(),
                refresh_token: Some("oauth-refresh".to_string()),
                expires_at: Some(9999999999),
            }
        );
    }

    #[test]
    fn test_auth_method_no_credentials() {
        let config = Config::default();
        let err = config.auth_method().unwrap_err();
        assert!(err.to_string().contains("Not authenticated"));
    }

    #[test]
    fn test_oauth_credentials_serde_round_trip() {
        let config = Config {
            org: Some("my-org".to_string()),
            endpoint: None,
            oauth_client_id: None,
            oauth: Some(OAuthCredentials {
                access_token: "access-tok".to_string(),
                refresh_token: Some("refresh-tok".to_string()),
                expires_at: Some(1700000000),
            }),
            ..Config::default()
        };
        let serialized = toml::to_string_pretty(&config).unwrap();
        let deserialized: Config = toml::from_str(&serialized).unwrap();
        assert_eq!(config, deserialized);
    }

    #[test]
    fn test_oauth_token_expired_when_expired() {
        let config = Config {
            oauth: Some(OAuthCredentials {
                access_token: "tok".to_string(),
                refresh_token: None,
                expires_at: Some(0), // epoch = long expired
            }),
            ..Config::default()
        };
        assert!(config.oauth_token_expired());
    }

    #[test]
    fn test_oauth_token_not_expired_when_future() {
        let config = Config {
            oauth: Some(OAuthCredentials {
                access_token: "tok".to_string(),
                refresh_token: None,
                expires_at: Some(9999999999),
            }),
            ..Config::default()
        };
        assert!(!config.oauth_token_expired());
    }

    #[test]
    fn test_oauth_token_expired_no_oauth() {
        let config = Config::default();
        assert!(!config.oauth_token_expired());
    }

    #[test]
    fn test_save_and_load_oauth_credentials() {
        let dir = TempDir::new().unwrap();
        let path = config_path(&dir);

        let config = Config {
            org: Some("test-org".to_string()),
            endpoint: None,
            oauth_client_id: None,
            oauth: Some(OAuthCredentials {
                access_token: "acc-tok".to_string(),
                refresh_token: Some("ref-tok".to_string()),
                expires_at: Some(1700000000),
            }),
            ..Config::default()
        };
        config.save_to(&path).unwrap();

        let loaded = Config::load_from_path(&path).unwrap();
        assert_eq!(loaded, config);
    }

    #[test]
    fn test_load_legacy_token_config_ignores_unsupported_token() {
        let dir = TempDir::new().unwrap();
        let path = config_path(&dir);
        fs::write(&path, "token = \"legacy-token\"\norg = \"legacy-org\"\n").unwrap();

        let config = Config::load_from_path(&path).unwrap();

        assert_eq!(config.org, Some("legacy-org".to_string()));
        assert_eq!(config.oauth, None);
    }

    #[test]
    fn test_oauth_client_id_override_returns_none_when_missing() {
        let config = Config::default();
        assert_eq!(config.oauth_client_id(), None);
    }

    #[test]
    fn test_oauth_client_id_override_returns_none_when_empty() {
        let config = Config {
            oauth_client_id: Some(String::new()),
            ..Config::default()
        };
        assert_eq!(config.oauth_client_id(), None);
    }

    #[test]
    fn test_oauth_client_id_override_returns_value_when_present() {
        let config = Config {
            oauth_client_id: Some("staging-client-id".to_string()),
            ..Config::default()
        };
        assert_eq!(config.oauth_client_id(), Some("staging-client-id"));
    }

    #[test]
    fn test_endpoint_base_url_returns_none_when_missing() {
        let config = Config::default();
        assert_eq!(config.endpoint_base_url().unwrap(), None);
    }

    #[test]
    fn test_endpoint_base_url_returns_base_url_when_valid() {
        let config = Config {
            endpoint: Some("https://staging.lol".to_string()),
            ..Config::default()
        };
        assert_eq!(
            config.endpoint_base_url().unwrap(),
            Some("https://staging.lol/".to_string())
        );
    }

    #[test]
    fn test_endpoint_base_url_rejects_graphql_path() {
        let config = Config {
            endpoint: Some("https://staging.lol/graphql".to_string()),
            ..Config::default()
        };
        let err = config.endpoint_base_url().unwrap_err();
        assert!(err
            .to_string()
            .contains("must be a base URL without a path"));
    }

    #[test]
    fn test_rest_endpoint_base_url_uses_rest_endpoint_override() {
        let config = Config {
            endpoint: Some("https://staging.lol".to_string()),
            rest_endpoint: Some("https://public-api.lol".to_string()),
            ..Config::default()
        };
        assert_eq!(
            config.rest_endpoint_base_url().unwrap(),
            Some("https://public-api.lol/".to_string())
        );
    }

    #[test]
    fn test_rest_endpoint_base_url_falls_back_to_endpoint() {
        let config = Config {
            endpoint: Some("https://staging.lol".to_string()),
            ..Config::default()
        };
        assert_eq!(
            config.rest_endpoint_base_url().unwrap(),
            Some("https://staging.lol/".to_string())
        );
    }

    #[test]
    fn test_rest_endpoint_base_url_rejects_non_base_url() {
        let config = Config {
            rest_endpoint: Some("https://public-api.lol/api/v2".to_string()),
            ..Config::default()
        };
        let err = config.rest_endpoint_base_url().unwrap_err();
        assert!(err
            .to_string()
            .contains("must be a base URL without a path"));
    }
}
