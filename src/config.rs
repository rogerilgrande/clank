//! Configuration and secrets, resolved from the process environment.
//!
//! Resolution is **tri-state**: a variable that is unset falls back to a documented
//! default, but a variable that is *set* yet unreadable (not valid UTF-8) or malformed
//! (fails to parse) is a hard error, never a silent fallback, so a typo in
//! `CLANK_MAX_TOKENS` surfaces immediately instead of masquerading as the default.
//!
//! The [`Env`] seam abstracts the environment so resolution is unit-testable without
//! mutating the process-global (and, in edition 2024, `unsafe`-to-set) real
//! environment.

use std::fmt;
use std::path::PathBuf;
use std::str::FromStr;

use thiserror::Error;

/// Default base URL for the Anthropic Messages API.
pub const DEFAULT_BASE_URL: &str = "https://api.anthropic.com";
/// Default model id.
pub const DEFAULT_MODEL: &str = "claude-opus-4-8";
/// Default per-request output-token budget.
pub const DEFAULT_MAX_TOKENS: u64 = 16_000;

/// A read-only view of environment variables.
///
/// Abstracted so [`Config::from_env`] and friends can be exercised in tests against a
/// fixed map rather than the real, process-global environment.
pub trait Env {
    /// Look up `key`: `Ok(None)` when unset, `Ok(Some(_))` when present and valid
    /// UTF-8, and `Err(ConfigError::EnvNotUnicode)` when present but not valid UTF-8.
    fn get(&self, key: &str) -> Result<Option<String>, ConfigError>;
}

/// The real process environment, backed by [`std::env::var`].
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemEnv;

impl Env for SystemEnv {
    fn get(&self, key: &str) -> Result<Option<String>, ConfigError> {
        classify_var(key, std::env::var(key))
    }
}

/// Map a raw [`std::env::var`] outcome onto the tri-state contract of [`Env::get`].
///
/// Split out from [`SystemEnv`] so the non-UTF-8 branch (awkward to trigger through
/// the real environment without `unsafe`) is directly unit-testable.
fn classify_var(
    key: &str,
    result: Result<String, std::env::VarError>,
) -> Result<Option<String>, ConfigError> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(std::env::VarError::NotUnicode(_)) => Err(ConfigError::EnvNotUnicode {
            key: key.to_string(),
        }),
    }
}

/// Read a variable as an owned `String` (tri-state: unset → `None`, present → `Some`,
/// non-UTF-8 → `Err`).
pub fn env_str(env: &impl Env, key: &str) -> Result<Option<String>, ConfigError> {
    env.get(key)
}

/// Read and parse a variable, tri-state like [`env_str`] but additionally failing when
/// the value is present yet cannot be parsed as `T`.
pub fn env_parsed<T>(env: &impl Env, key: &str) -> Result<Option<T>, ConfigError>
where
    T: FromStr,
    T::Err: fmt::Display,
{
    match env.get(key)? {
        None => Ok(None),
        Some(raw) => raw
            .parse::<T>()
            .map(Some)
            .map_err(|err| ConfigError::EnvParse {
                key: key.to_string(),
                value: raw,
                reason: err.to_string(),
            }),
    }
}

/// An Anthropic API key that never leaks through `Debug`, `Display`, or `Serialize`.
///
/// The raw secret is reachable only through the single, greppable [`ApiKey::expose`].
#[derive(Clone)]
pub struct ApiKey(String);

impl ApiKey {
    /// Wrap a raw key string.
    pub fn new(raw: impl Into<String>) -> Self {
        Self(raw.into())
    }

    /// Borrow the raw secret. This is the only way to read it; keep call sites few and
    /// obvious so an audit for key handling is a grep for `expose`.
    pub fn expose(&self) -> &str {
        &self.0
    }
}

/// Redacts the secret. There is deliberately no `Display` or `Serialize` impl.
impl fmt::Debug for ApiKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ApiKey(***)")
    }
}

/// Fully resolved runtime configuration.
///
/// Built once via [`Config::from_env`]. The API key is optional here; only the
/// commands that actually call the API require it, via [`Config::require_api_key`].
#[derive(Debug)]
pub struct Config {
    /// The API key, if `ANTHROPIC_API_KEY` was set.
    pub api_key: Option<ApiKey>,
    /// The Messages API base URL (`ANTHROPIC_BASE_URL`, default [`DEFAULT_BASE_URL`]).
    pub base_url: String,
    /// The model id (`CLANK_MODEL`, default [`DEFAULT_MODEL`]).
    pub model: String,
    /// The per-request output-token budget (`CLANK_MAX_TOKENS`, default
    /// [`DEFAULT_MAX_TOKENS`]).
    pub max_tokens: u64,
    /// The state directory holding logs and sessions (`CLANK_HOME`, default `~/.clank`).
    pub state_dir: PathBuf,
}

impl Config {
    /// Resolve configuration from the real process environment.
    pub fn from_env() -> Result<Self, ConfigError> {
        Self::resolve(&SystemEnv)
    }

    /// Resolve configuration from an arbitrary [`Env`]. The testable core of
    /// [`Config::from_env`].
    fn resolve(env: &impl Env) -> Result<Self, ConfigError> {
        let api_key = env_str(env, "ANTHROPIC_API_KEY")?.map(ApiKey::new);
        let base_url =
            env_str(env, "ANTHROPIC_BASE_URL")?.unwrap_or_else(|| DEFAULT_BASE_URL.to_string());
        let model = env_str(env, "CLANK_MODEL")?.unwrap_or_else(|| DEFAULT_MODEL.to_string());
        let max_tokens = env_parsed::<u64>(env, "CLANK_MAX_TOKENS")?.unwrap_or(DEFAULT_MAX_TOKENS);
        let state_dir = resolve_state_dir(env)?;
        Ok(Self {
            api_key,
            base_url,
            model,
            max_tokens,
            state_dir,
        })
    }

    /// Borrow the API key, or return a [`ConfigError`] carrying a fix-it hint when it
    /// was not set. Used by the commands that talk to the API.
    pub fn require_api_key(&self) -> Result<&ApiKey, ConfigError> {
        self.api_key.as_ref().ok_or(ConfigError::MissingApiKey)
    }
}

/// Resolve the state directory: `CLANK_HOME` if set, else `~/.clank` derived from
/// `HOME`. Failing to locate a home directory is a hard error with a fix-it hint.
fn resolve_state_dir(env: &impl Env) -> Result<PathBuf, ConfigError> {
    if let Some(dir) = env_str(env, "CLANK_HOME")? {
        return Ok(PathBuf::from(dir));
    }
    let home = env_str(env, "HOME")?.ok_or(ConfigError::HomeUnresolved)?;
    Ok(PathBuf::from(home).join(".clank"))
}

/// Errors from resolving configuration out of the environment.
///
/// Each variant offers a one-line [`ConfigError::help`] hint that
/// [`crate::errors::display_error`] surfaces as `hint: …`.
#[derive(Debug, Error)]
pub enum ConfigError {
    /// An API key was required but `ANTHROPIC_API_KEY` was not set.
    #[error("ANTHROPIC_API_KEY is not set")]
    MissingApiKey,

    /// An environment variable held bytes that were not valid UTF-8.
    #[error("environment variable {key} is not valid UTF-8")]
    EnvNotUnicode {
        /// The offending variable's name.
        key: String,
    },

    /// An environment variable was set but could not be parsed into the expected type.
    #[error("environment variable {key} has an invalid value {value:?}: {reason}")]
    EnvParse {
        /// The offending variable's name.
        key: String,
        /// The raw (unparseable) value.
        value: String,
        /// The underlying parser's error, rendered. Named `reason` (not `source`) so
        /// `thiserror` does not treat it as an [`std::error::Error`] source.
        reason: String,
    },

    /// No home directory could be determined and `CLANK_HOME` was unset.
    #[error("cannot determine a home directory for clank's state")]
    HomeUnresolved,
}

impl ConfigError {
    /// A one-line, actionable hint for fixing this error, or `None`.
    pub fn help(&self) -> Option<String> {
        match self {
            Self::MissingApiKey => {
                Some("set ANTHROPIC_API_KEY to your Anthropic API key".to_string())
            }
            Self::EnvNotUnicode { key } => Some(format!("ensure {key} is valid UTF-8 text")),
            Self::EnvParse { key, .. } => Some(format!("check the value of {key}")),
            Self::HomeUnresolved => {
                Some("set CLANK_HOME to a writable directory for clank's state".to_string())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use pretty_assertions::assert_eq;

    use super::*;

    /// An [`Env`] backed by a fixed map; never touches the real environment.
    #[derive(Default)]
    struct MapEnv(HashMap<String, String>);

    impl MapEnv {
        fn with(mut self, key: &str, value: &str) -> Self {
            self.0.insert(key.to_string(), value.to_string());
            self
        }
    }

    impl Env for MapEnv {
        fn get(&self, key: &str) -> Result<Option<String>, ConfigError> {
            Ok(self.0.get(key).cloned())
        }
    }

    #[test]
    fn env_parsed_is_tri_state() {
        // unset → None
        assert_eq!(env_parsed::<u64>(&MapEnv::default(), "K").unwrap(), None);
        // present and valid → Some
        assert_eq!(
            env_parsed::<u64>(&MapEnv::default().with("K", "42"), "K").unwrap(),
            Some(42)
        );
        // present but malformed → Err, not a silent default
        let err = env_parsed::<u64>(&MapEnv::default().with("K", "abc"), "K").unwrap_err();
        assert!(matches!(err, ConfigError::EnvParse { .. }));
    }

    #[test]
    fn classify_var_covers_all_three_states() {
        assert_eq!(
            classify_var("K", Ok("v".to_string())).unwrap(),
            Some("v".to_string())
        );
        assert_eq!(
            classify_var("K", Err(std::env::VarError::NotPresent)).unwrap(),
            None
        );

        #[cfg(unix)]
        {
            use std::ffi::OsString;
            use std::os::unix::ffi::OsStringExt;
            let non_utf8 = OsString::from_vec(vec![0xff, 0xfe]);
            let err = classify_var("K", Err(std::env::VarError::NotUnicode(non_utf8))).unwrap_err();
            assert!(matches!(err, ConfigError::EnvNotUnicode { .. }));
        }
    }

    #[test]
    fn config_uses_defaults_when_unset() {
        // CLANK_HOME set so state-dir resolution never consults the real HOME.
        let env = MapEnv::default().with("CLANK_HOME", "/tmp/clank-under-test");
        let config = Config::resolve(&env).unwrap();

        assert_eq!(config.base_url, DEFAULT_BASE_URL);
        assert_eq!(config.model, DEFAULT_MODEL);
        assert_eq!(config.max_tokens, DEFAULT_MAX_TOKENS);
        assert_eq!(config.state_dir, PathBuf::from("/tmp/clank-under-test"));
        assert!(config.api_key.is_none());
    }

    #[test]
    fn config_reads_overrides() {
        let env = MapEnv::default()
            .with("ANTHROPIC_API_KEY", "sk-test")
            .with("ANTHROPIC_BASE_URL", "https://example.test")
            .with("CLANK_MODEL", "claude-sonnet-5")
            .with("CLANK_MAX_TOKENS", "1234")
            .with("CLANK_HOME", "/var/clank");
        let config = Config::resolve(&env).unwrap();

        assert_eq!(config.base_url, "https://example.test");
        assert_eq!(config.model, "claude-sonnet-5");
        assert_eq!(config.max_tokens, 1234);
        assert_eq!(config.state_dir, PathBuf::from("/var/clank"));
        assert_eq!(config.require_api_key().unwrap().expose(), "sk-test");
    }

    #[test]
    fn malformed_max_tokens_fails_loudly() {
        let env = MapEnv::default()
            .with("CLANK_HOME", "/tmp/x")
            .with("CLANK_MAX_TOKENS", "lots");
        let err = Config::resolve(&env).unwrap_err();
        assert!(matches!(err, ConfigError::EnvParse { .. }));
        assert!(err.help().is_some());
    }

    #[test]
    fn require_api_key_hints_when_missing() {
        let env = MapEnv::default().with("CLANK_HOME", "/tmp/x");
        let config = Config::resolve(&env).unwrap();
        let err = config.require_api_key().unwrap_err();
        assert!(matches!(err, ConfigError::MissingApiKey));
        assert_eq!(
            err.help().as_deref(),
            Some("set ANTHROPIC_API_KEY to your Anthropic API key")
        );
    }

    #[test]
    fn api_key_debug_is_redacted() {
        let key = ApiKey::new("sk-super-secret-value");
        let rendered = format!("{key:?}");
        assert_eq!(rendered, "ApiKey(***)");
        assert!(!rendered.contains("secret"));
        assert_eq!(key.expose(), "sk-super-secret-value");
    }
}
