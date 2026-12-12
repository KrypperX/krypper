//! Optional user-level defaults for `rejentt task`.
//!
//! The file accepts top-level string assignments and TOML comments. Credentials
//! are kept in a separate per-user credential store; environment variables
//! override the stored values.
//!
//! Rejentt reads the file only from the user's own configuration location, never
//! from a task workspace, so repository contents cannot change which service
//! receives task data.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::ffi::OsString;
use std::fs::File;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

const MAX_CONFIG_BYTES: u64 = 16 * 1024;
const CONFIG_DIRECTORY: &str = "rejentt";
const CONFIG_FILE: &str = "config.toml";

/// Configuration failures retain I/O causes, but never retain TOML input or values.
#[derive(Debug)]
pub(super) enum ConfigLoadError {
    RelativeExplicitPath,
    Io {
        path: PathBuf,
        source: io::Error,
    },
    NotRegularFile {
        path: PathBuf,
    },
    TooLarge {
        path: PathBuf,
    },
    InvalidUtf8 {
        path: PathBuf,
    },
    Invalid {
        path: PathBuf,
        problem: ConfigValidationError,
    },
}

impl std::fmt::Display for ConfigLoadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::RelativeExplicitPath => f.write_str("REJENTT_CONFIG must be an absolute path"),
            Self::Io { path, source } => write!(
                f,
                "cannot read config file '{}': {}",
                path.display(),
                source.kind()
            ),
            Self::NotRegularFile { path } => {
                write!(f, "config file '{}' is not a regular file", path.display())
            }
            Self::TooLarge { path } => write!(
                f,
                "config file '{}' is larger than {MAX_CONFIG_BYTES} bytes",
                path.display()
            ),
            Self::InvalidUtf8 { path } => {
                write!(f, "config file '{}' is not valid UTF-8", path.display())
            }
            Self::Invalid { path, problem } => {
                write!(f, "invalid config file '{}': {problem}", path.display())
            }
        }
    }
}

impl std::error::Error for ConfigLoadError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            Self::Invalid { problem, .. } => Some(problem),
            _ => None,
        }
    }
}

/// Safe parse and validation details. Keys preserve existing diagnostics; values
/// and the upstream TOML error (which can include input excerpts) are discarded.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum ConfigValidationError {
    TablesUnsupported,
    ExpectedAssignment,
    DuplicateKey(String),
    ExpectedQuotedString,
    InvalidToml,
    EmptyValue(String),
    ControlCharacters(String),
    UnknownKey,
    InvalidRoutingMode,
    InvalidCrossProviderTransfer,
    InvalidFallbackBudget,
    ProviderRequiresModel,
    RoutingRequiresModel,
    AutomaticRoutingRequired,
}

impl std::fmt::Display for ConfigValidationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::TablesUnsupported => f.write_str("tables are not supported"),
            Self::ExpectedAssignment => f.write_str("expected key = \"value\""),
            Self::DuplicateKey(key) => write!(f, "duplicate key '{key}'"),
            Self::ExpectedQuotedString => f.write_str("values must be single-line, double-quoted or single-quoted strings"),
            Self::InvalidToml => f.write_str("invalid TOML syntax; values must be quoted strings"),
            Self::EmptyValue(key) => write!(f, "{key} must not be empty"),
            Self::ControlCharacters(key) => write!(f, "{key} must not contain control characters"),
            Self::UnknownKey => f.write_str("unknown key (supported keys: provider, model, routing_mode, allow_cross_provider_data_transfer, fallback_budget_micro_usd)"),
            Self::InvalidRoutingMode => f.write_str("routing_mode must be manual or automatic"),
            Self::InvalidCrossProviderTransfer => f.write_str("allow_cross_provider_data_transfer must be true or false"),
            Self::InvalidFallbackBudget => write!(f, "fallback budget must be between 1 and {MAX_FALLBACK_BUDGET_MICRO_USD} micro-USD"),
            Self::ProviderRequiresModel => f.write_str("provider requires model"),
            Self::RoutingRequiresModel => f.write_str("routing settings require a model default"),
            Self::AutomaticRoutingRequired => f.write_str("cross-provider routing and fallback require automatic routing"),
        }
    }
}

impl std::error::Error for ConfigValidationError {}

/// Model selection defaults loaded from a configuration file.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct ModelDefaults {
    pub(crate) model: String,
    pub(crate) provider: Option<String>,
    pub(crate) routing_mode: RoutingMode,
    pub(crate) allow_cross_provider_data_transfer: bool,
    /// A configured ceiling enables bounded fallback; `None` keeps it disabled.
    pub(crate) fallback_budget_micro_usd: Option<u64>,
    pub(crate) path: PathBuf,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) enum RoutingMode {
    #[default]
    Manual,
    Automatic,
}

impl RoutingMode {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Manual => "manual",
            Self::Automatic => "automatic",
        }
    }
}

pub(super) fn validate_route_settings(
    routing_mode: RoutingMode,
    allow_cross_provider_data_transfer: bool,
    fallback_budget_micro_usd: Option<u64>,
) -> Result<(), &'static str> {
    if routing_mode == RoutingMode::Manual
        && (allow_cross_provider_data_transfer || fallback_budget_micro_usd.is_some())
    {
        Err("cross-provider routing and fallback require automatic routing")
    } else {
        Ok(())
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
struct ParsedConfig {
    provider: Option<String>,
    model: Option<String>,
    routing_mode: Option<RoutingMode>,
    allow_cross_provider_data_transfer: Option<bool>,
    fallback_budget_micro_usd: Option<u64>,
}

/// Chooses the configuration file location.
///
/// `REJENTT_CONFIG` wins, then `XDG_CONFIG_HOME`, then `HOME/.config`. Every
/// location must be an absolute path; empty values are treated as unset, and a
/// relative `XDG_CONFIG_HOME` or `HOME` is ignored as the XDG specification
/// requires. A relative explicit config path is rejected so a typo cannot silently
/// select a different file.
pub(super) fn config_path(
    explicit: Option<OsString>,
    xdg_config_home: Option<OsString>,
    home: Option<OsString>,
) -> Result<Option<PathBuf>, ConfigLoadError> {
    if let Some(explicit) = explicit.filter(|value| !value.is_empty()) {
        let path = PathBuf::from(explicit);
        if !path.is_absolute() {
            return Err(ConfigLoadError::RelativeExplicitPath);
        }
        return Ok(Some(path));
    }
    Ok(ordinary_config_path(xdg_config_home, home))
}

pub(super) fn ordinary_config_path(
    xdg_config_home: Option<OsString>,
    home: Option<OsString>,
) -> Option<PathBuf> {
    if let Some(base) = absolute_directory(xdg_config_home) {
        return Some(base.join(CONFIG_DIRECTORY).join(CONFIG_FILE));
    }
    absolute_directory(home).map(|base| {
        base.join(".config")
            .join(CONFIG_DIRECTORY)
            .join(CONFIG_FILE)
    })
}

fn absolute_directory(value: Option<OsString>) -> Option<PathBuf> {
    value
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
}

/// Loads model defaults from `path`.
///
/// Returns `Ok(None)` when the file does not exist or sets neither key. Any
/// other problem is reported so a broken file never silently changes where task
/// data goes.
pub(super) fn load_model_defaults(path: &Path) -> Result<Option<ModelDefaults>, ConfigLoadError> {
    let Some(text) = read_config_text(path)? else {
        return Ok(None);
    };
    let parsed = parse_config(&text).map_err(|problem| ConfigLoadError::Invalid {
        path: path.to_path_buf(),
        problem,
    })?;
    let has_routing_settings = parsed.routing_mode.is_some()
        || parsed.allow_cross_provider_data_transfer.is_some()
        || parsed.fallback_budget_micro_usd.is_some();
    let Some(model) = parsed.model else {
        if parsed.provider.is_some() {
            return Err(ConfigLoadError::Invalid {
                path: path.to_path_buf(),
                problem: ConfigValidationError::ProviderRequiresModel,
            });
        }
        if has_routing_settings {
            return Err(ConfigLoadError::Invalid {
                path: path.to_path_buf(),
                problem: ConfigValidationError::RoutingRequiresModel,
            });
        }
        return Ok(None);
    };
    let routing_mode = parsed.routing_mode.unwrap_or_default();
    let allow_cross_provider_data_transfer =
        parsed.allow_cross_provider_data_transfer.unwrap_or(false);
    let fallback_budget_micro_usd = parsed.fallback_budget_micro_usd;
    validate_route_settings(
        routing_mode,
        allow_cross_provider_data_transfer,
        fallback_budget_micro_usd,
    )
    .map_err(|_| ConfigLoadError::Invalid {
        path: path.to_path_buf(),
        problem: ConfigValidationError::AutomaticRoutingRequired,
    })?;
    Ok(Some(ModelDefaults {
        model,
        provider: parsed.provider,
        routing_mode,
        allow_cross_provider_data_transfer,
        fallback_budget_micro_usd,
        path: path.to_path_buf(),
    }))
}

fn read_config_text(path: &Path) -> Result<Option<String>, ConfigLoadError> {
    let io_error = |source| ConfigLoadError::Io {
        path: path.to_path_buf(),
        source,
    };
    let file = match File::open(path) {
        Ok(file) => file,
        Err(cause) if cause.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(cause) => return Err(io_error(cause)),
    };
    let metadata = file.metadata().map_err(io_error)?;
    if !metadata.is_file() {
        return Err(ConfigLoadError::NotRegularFile {
            path: path.to_path_buf(),
        });
    }
    let mut bytes = Vec::new();
    file.take(MAX_CONFIG_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(io_error)?;
    if bytes.len() as u64 > MAX_CONFIG_BYTES {
        return Err(ConfigLoadError::TooLarge {
            path: path.to_path_buf(),
        });
    }
    String::from_utf8(bytes)
        .map(Some)
        .map_err(|_| ConfigLoadError::InvalidUtf8 {
            path: path.to_path_buf(),
        })
}

fn parse_config(text: &str) -> Result<ParsedConfig, ConfigValidationError> {
    let mut seen = BTreeSet::new();
    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') {
            return Err(ConfigValidationError::TablesUnsupported);
        }
        let Some((key, value)) = line.split_once('=') else {
            return Err(ConfigValidationError::ExpectedAssignment);
        };
        let key = key.trim();
        if !seen.insert(key) {
            return Err(ConfigValidationError::DuplicateKey(key.to_owned()));
        }
        if !is_single_line_quoted_string(value) {
            return Err(ConfigValidationError::ExpectedQuotedString);
        }
    }
    let values = toml::from_str::<BTreeMap<String, String>>(text)
        .map_err(|_| ConfigValidationError::InvalidToml)?;
    let mut parsed = ParsedConfig::default();
    for (key, value) in values {
        if value.is_empty() {
            return Err(ConfigValidationError::EmptyValue(key));
        }
        if value.chars().any(char::is_control) {
            return Err(ConfigValidationError::ControlCharacters(key));
        }
        match key.as_str() {
            "provider" => parsed.provider = Some(value),
            "model" => parsed.model = Some(value),
            "routing_mode" => {
                let mode = match value.as_str() {
                    "manual" => RoutingMode::Manual,
                    "automatic" => RoutingMode::Automatic,
                    _ => return Err(ConfigValidationError::InvalidRoutingMode),
                };
                parsed.routing_mode = Some(mode);
            }
            "allow_cross_provider_data_transfer" => {
                let enabled = match value.as_str() {
                    "true" => true,
                    "false" => false,
                    _ => return Err(ConfigValidationError::InvalidCrossProviderTransfer),
                };
                parsed.allow_cross_provider_data_transfer = Some(enabled);
            }
            "fallback_budget_micro_usd" => {
                let budget = value
                    .parse::<u64>()
                    .ok()
                    .filter(|budget| *budget > 0 && *budget <= MAX_FALLBACK_BUDGET_MICRO_USD)
                    .ok_or(ConfigValidationError::InvalidFallbackBudget)?;
                parsed.fallback_budget_micro_usd = Some(budget);
            }
            _ => {
                return Err(ConfigValidationError::UnknownKey);
            }
        }
    }
    Ok(parsed)
}

fn is_single_line_quoted_string(value: &str) -> bool {
    let value = value.trim_start();
    let Some(quote) = value
        .chars()
        .next()
        .filter(|quote| matches!(quote, '"' | '\''))
    else {
        return false;
    };
    if value.starts_with(&quote.to_string().repeat(3)) {
        return false;
    }

    let mut escaped = false;
    let mut closing_quote = None;
    for (index, character) in value[1..].char_indices() {
        if quote == '"' && escaped {
            escaped = false;
        } else if quote == '"' && character == '\\' {
            escaped = true;
        } else if character == quote {
            closing_quote = Some(index);
            break;
        }
    }
    let Some(closing_quote) = closing_quote else {
        return false;
    };
    let trailing = value[closing_quote + 2..].trim();
    trailing.is_empty() || trailing.starts_with('#')
}

pub(super) const MAX_FALLBACK_BUDGET_MICRO_USD: u64 = 1_000_000_000;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::TempDir;

    fn os(value: &str) -> Option<OsString> {
        Some(OsString::from(value))
    }

    #[test]
    fn validation_categories_preserve_exact_diagnostics() {
        use ConfigValidationError::*;
        for (text, expected, message) in [
            ("[model]", TablesUnsupported, "tables are not supported"),
            ("model", ExpectedAssignment, "expected key = \"value\""),
            ("model = 'a'\nmodel = 'b'", DuplicateKey("model".into()), "duplicate key 'model'"),
            ("model = unquoted", ExpectedQuotedString, "values must be single-line, double-quoted or single-quoted strings"),
            (r#"model = "bad\q""#, InvalidToml, "invalid TOML syntax; values must be quoted strings"),
            ("model = ''", EmptyValue("model".into()), "model must not be empty"),
            (r#"model = "a\nb""#, ControlCharacters("model".into()), "model must not contain control characters"),
            ("unsupported = 'value'", UnknownKey, "unknown key (supported keys: provider, model, routing_mode, allow_cross_provider_data_transfer, fallback_budget_micro_usd)"),
            ("routing_mode = 'other'", InvalidRoutingMode, "routing_mode must be manual or automatic"),
            ("allow_cross_provider_data_transfer = 'other'", InvalidCrossProviderTransfer, "allow_cross_provider_data_transfer must be true or false"),
            ("fallback_budget_micro_usd = '0'", InvalidFallbackBudget, "fallback budget must be between 1 and 1000000000 micro-USD"),
            ("fallback_budget_micro_usd = '1000000001'", InvalidFallbackBudget, "fallback budget must be between 1 and 1000000000 micro-USD"),
            ("fallback_budget_micro_usd = 'invalid'", InvalidFallbackBudget, "fallback budget must be between 1 and 1000000000 micro-USD"),
        ] {
            let actual = parse_config(text).unwrap_err();
            assert_eq!(actual, expected);
            assert_eq!(actual.to_string(), message);
        }
    }

    #[test]
    fn missing_model_and_routing_conflicts_remain_distinct() {
        use ConfigValidationError::*;
        let directory = TempDir::new();
        for (text, expected, message) in [
            (
                "provider = 'openai'",
                ProviderRequiresModel,
                "provider requires model",
            ),
            (
                "routing_mode = 'manual'",
                RoutingRequiresModel,
                "routing settings require a model default",
            ),
            (
                "model = 'm'\nallow_cross_provider_data_transfer = 'true'",
                AutomaticRoutingRequired,
                "cross-provider routing and fallback require automatic routing",
            ),
        ] {
            let path = directory.write_file("config.toml", text.as_bytes());
            let actual = load_model_defaults(&path).unwrap_err();
            assert_eq!(
                actual.to_string(),
                format!("invalid config file '{}': {message}", path.display())
            );
            assert!(
                matches!(actual, ConfigLoadError::Invalid { path: actual_path, problem } if actual_path == path && problem == expected)
            );
        }
    }

    #[test]
    fn file_failures_have_typed_categories_and_preserve_messages() {
        let directory = TempDir::new();
        let path = directory.write_file("config.toml", &vec![b'#'; MAX_CONFIG_BYTES as usize + 1]);
        let actual = read_config_text(&path).unwrap_err();
        assert_eq!(
            actual.to_string(),
            format!(
                "config file '{}' is larger than 16384 bytes",
                path.display()
            )
        );
        assert!(matches!(actual, ConfigLoadError::TooLarge { .. }));
        let path = directory.write_file("config.toml", &[0xff]);
        let actual = read_config_text(&path).unwrap_err();
        assert_eq!(
            actual.to_string(),
            format!("config file '{}' is not valid UTF-8", path.display())
        );
        assert!(matches!(actual, ConfigLoadError::InvalidUtf8 { .. }));
        // Unix permits opening a directory before metadata rejects its type.
        #[cfg(unix)]
        {
            let actual = read_config_text(directory.path()).unwrap_err();
            assert_eq!(
                actual.to_string(),
                format!(
                    "config file '{}' is not a regular file",
                    directory.path().display()
                )
            );
            assert!(matches!(actual, ConfigLoadError::NotRegularFile { .. }));
        }
        let actual = config_path(os("relative.toml"), None, None).unwrap_err();
        assert!(matches!(actual, ConfigLoadError::RelativeExplicitPath));
        assert_eq!(
            actual.to_string(),
            "REJENTT_CONFIG must be an absolute path"
        );
    }

    #[test]
    fn io_failure_preserves_original_source_and_kind() {
        use std::error::Error;
        let directory = TempDir::new();
        let parent = directory.write_file("ordinary-file", b"not a directory");
        let path = parent.join("config.toml");
        let expected = File::open(&path).unwrap_err();
        assert_ne!(expected.kind(), io::ErrorKind::NotFound);
        let actual = read_config_text(&path).unwrap_err();
        let source = actual
            .source()
            .unwrap()
            .downcast_ref::<io::Error>()
            .unwrap();
        assert_eq!(source.kind(), expected.kind());
        assert_eq!(source.raw_os_error(), expected.raw_os_error());
        assert_eq!(
            actual.to_string(),
            format!(
                "cannot read config file '{}': {}",
                path.display(),
                expected.kind()
            )
        );
        assert!(matches!(actual, ConfigLoadError::Io { .. }));
    }

    #[test]
    fn errors_discard_values_and_toml_input_through_the_source_chain() {
        use std::error::Error;
        let directory = TempDir::new();
        for text in [
            r#"model = "private-value\q""#,
            "api_key = 'private-value'",
            "routing_mode = 'private-value'",
            "allow_cross_provider_data_transfer = 'private-value'",
            "fallback_budget_micro_usd = 'private-value'",
            r#"model = "private-value\n""#,
            "model = 'private-value'\nmodel = 'private-value'",
        ] {
            let path = directory.write_file("config.toml", text.as_bytes());
            let actual = load_model_defaults(&path).unwrap_err();
            let mut current: Option<&(dyn Error + 'static)> = Some(&actual);
            while let Some(error) = current {
                for rendered in [error.to_string(), format!("{error:?}")] {
                    assert!(!rendered.contains("private-value"), "{rendered}");
                    assert!(!rendered.contains(text), "{rendered}");
                }
                assert!(!error.is::<toml::de::Error>());
                current = error.source();
            }
        }
    }

    #[test]
    fn path_prefers_explicit_then_xdg_then_home() {
        assert_eq!(
            config_path(os("/etc/k.toml"), os("/xdg"), os("/home/u")).unwrap(),
            Some(PathBuf::from("/etc/k.toml"))
        );
        assert_eq!(
            config_path(None, os("/xdg"), os("/home/u")).unwrap(),
            Some(PathBuf::from("/xdg/rejentt/config.toml"))
        );
        assert_eq!(
            config_path(None, None, os("/home/u")).unwrap(),
            Some(PathBuf::from("/home/u/.config/rejentt/config.toml"))
        );
    }

    #[test]
    fn path_ignores_empty_and_relative_base_directories() {
        assert_eq!(
            config_path(os(""), os(""), os("/home/u")).unwrap(),
            Some(PathBuf::from("/home/u/.config/rejentt/config.toml"))
        );
        assert_eq!(
            config_path(None, os("relative"), os("/home/u")).unwrap(),
            Some(PathBuf::from("/home/u/.config/rejentt/config.toml"))
        );
        assert_eq!(
            config_path(None, os("relative"), os("also/relative")).unwrap(),
            None
        );
        assert_eq!(config_path(None, None, None).unwrap(), None);
    }

    #[test]
    fn path_rejects_a_relative_explicit_override() {
        assert!(config_path(os("config.toml"), None, os("/home/u")).is_err());
    }

    #[test]
    fn parses_quoted_values_comments_and_blank_lines() {
        let parsed = parse_config(
            "# defaults\n\nprovider = \"gemini\" # hosted\n  model=\"gemini-2.5-flash\"\n",
        )
        .unwrap();
        assert_eq!(parsed.provider.as_deref(), Some("gemini"));
        assert_eq!(parsed.model.as_deref(), Some("gemini-2.5-flash"));
    }

    #[test]
    fn accepts_single_quoted_toml_strings() {
        let parsed = parse_config("model = 'qwen3'\n").unwrap();

        assert_eq!(parsed.model.as_deref(), Some("qwen3"));
    }

    #[test]
    fn rejects_unsupported_or_malformed_lines() {
        for (text, fragment) in [
            ("[model]\n", "tables"),
            ("model\n", "expected key"),
            ("model = qwen3\n", "double-quoted"),
            ("model = \"\"\"qwen3\"\"\"\n", "double-quoted"),
            ("model = \"qwen3\n", "double-quoted"),
            ("model = \"qwen3\" extra\n", "double-quoted"),
            ("model = \"\"\n", "must not be empty"),
            ("model = \"a\\nb\"\n", "control characters"),
            ("api_key = \"secret\"\n", "unknown key"),
            ("model = \"a\"\nmodel = \"b\"\n", "duplicate"),
        ] {
            let error = parse_config(text).unwrap_err();
            assert!(error.to_string().contains(fragment), "{text:?} -> {error}");
        }
    }

    #[test]
    fn errors_never_echo_secret_looking_values() {
        let error = parse_config("api_key = \"sk-very-secret\"\n").unwrap_err();
        assert!(!error.to_string().contains("sk-very-secret"), "{error}");
    }

    #[test]
    fn missing_file_and_empty_file_yield_no_defaults() {
        let directory = TempDir::new();
        assert_eq!(
            load_model_defaults(&directory.path().join("absent.toml")).unwrap(),
            None
        );
        let path = directory.write_file("config.toml", b"# nothing here\n");
        assert_eq!(load_model_defaults(&path).unwrap(), None);
    }

    #[test]
    fn loads_model_with_optional_provider() {
        let directory = TempDir::new();
        let path = directory.write_file("config.toml", b"model = \"qwen3\"\n");
        let defaults = load_model_defaults(&path).unwrap().unwrap();
        assert_eq!(defaults.model, "qwen3");
        assert_eq!(defaults.provider, None);
        assert_eq!(defaults.path, path);

        let path = directory.write_file("config.toml", b"provider = \"openai\"\nmodel = \"m\"\n");
        let defaults = load_model_defaults(&path).unwrap().unwrap();
        assert_eq!(defaults.provider.as_deref(), Some("openai"));
    }

    #[test]
    fn loads_automatic_routing_preferences_without_changing_manual_defaults() {
        let directory = TempDir::new();
        let path = directory.write_file(
            "config.toml",
            b"provider = \"openai\"\nmodel = \"gpt-4.1\"\nrouting_mode = \"automatic\"\nallow_cross_provider_data_transfer = \"true\"\nfallback_budget_micro_usd = \"2500000\"\n",
        );
        let defaults = load_model_defaults(&path).unwrap().unwrap();
        assert_eq!(defaults.routing_mode, RoutingMode::Automatic);
        assert!(defaults.allow_cross_provider_data_transfer);
        assert_eq!(defaults.fallback_budget_micro_usd, Some(2_500_000));

        let path = directory.write_file(
            "config.toml",
            b"provider = \"openai\"\nmodel = \"gpt-4.1\"\n",
        );
        let defaults = load_model_defaults(&path).unwrap().unwrap();
        assert_eq!(defaults.routing_mode, RoutingMode::Manual);
        assert!(!defaults.allow_cross_provider_data_transfer);
        assert_eq!(defaults.fallback_budget_micro_usd, None);
    }

    #[test]
    fn rejects_fallback_settings_without_automatic_routing() {
        let directory = TempDir::new();
        let path = directory.write_file(
            "config.toml",
            b"provider = \"openai\"\nmodel = \"gpt-4.1\"\nfallback_budget_micro_usd = \"1000000\"\n",
        );
        assert!(load_model_defaults(&path)
            .unwrap_err()
            .to_string()
            .contains("require automatic routing"));
    }

    #[test]
    fn provider_without_model_is_rejected() {
        let directory = TempDir::new();
        let path = directory.write_file("config.toml", b"provider = \"openai\"\n");
        let error = load_model_defaults(&path).unwrap_err();
        assert!(
            error.to_string().contains("provider requires model"),
            "{error}"
        );
    }

    #[test]
    fn rejects_oversized_non_utf8_and_non_regular_files() {
        let directory = TempDir::new();
        let oversized =
            directory.write_file("config.toml", &vec![b'#'; MAX_CONFIG_BYTES as usize + 1]);
        assert!(load_model_defaults(&oversized)
            .unwrap_err()
            .to_string()
            .contains("larger than"));

        let invalid = directory.write_file("config.toml", &[0xff, 0xfe, b'\n']);
        assert!(load_model_defaults(&invalid)
            .unwrap_err()
            .to_string()
            .contains("UTF-8"));

        assert!(load_model_defaults(directory.path())
            .unwrap_err()
            .to_string()
            .contains("not a regular file"));
    }

    #[test]
    fn accepts_a_file_exactly_at_the_size_limit() {
        let directory = TempDir::new();
        let path = directory.write_file("config.toml", &vec![b'#'; MAX_CONFIG_BYTES as usize]);
        assert_eq!(load_model_defaults(&path).unwrap(), None);
    }
}
