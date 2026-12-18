pub(crate) mod workers;

use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::time::Duration;
use toml::Value;
const DEFAULT_MAX_AGENT_STEPS: usize = 999;

pub(crate) const DEFAULT_MODEL_REQUEST_TIMEOUT: Duration = Duration::from_secs(600);
const DEFAULT_WORKER_RUN_TIMEOUT: Duration = Duration::from_secs(6 * 60 * 60);

#[derive(Deserialize, Debug, Clone)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct ModelRegistry {
    pub(crate) default_provider: String,
    pub(crate) default_model: String,
    pub(crate) providers: HashMap<String, ProviderConfig>,
}

#[derive(Deserialize, Clone)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct ProviderConfig {
    pub(crate) base_url: String,
    pub(crate) api: ApiProtocol,
    pub(crate) api_key: String,
    #[serde(default = "default_usage_calibration")]
    pub(crate) usage_calibration: bool,
    pub(crate) models: Vec<ModelSpec>,
}

fn default_usage_calibration() -> bool {
    true
}

impl std::fmt::Debug for ProviderConfig {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ProviderConfig")
            .field("base_url", &self.base_url)
            .field("api", &self.api)
            .field("api_key", &"[REDACTED]")
            .field("usage_calibration", &self.usage_calibration)
            .field("models", &self.models)
            .finish()
    }
}

#[derive(Deserialize, Debug, Clone)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct ModelSpec {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) context_window: u64,
    pub(crate) max_input_tokens: u64,
    pub(crate) max_output_tokens: u64,
    pub(crate) thinking_budget_tokens: Option<u64>,
    #[serde(default)]
    pub(crate) supported_efforts: Vec<String>,
    pub(crate) default_effort: Option<String>,
    pub(crate) thinking_mode: Option<ThinkingMode>,
}

#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ThinkingMode {
    Adaptive,
    Enabled,
    Disabled,
}

pub(crate) fn validate_model_options(
    api: ApiProtocol,
    supported_efforts: &[String],
    effort: Option<&str>,
    thinking_mode: Option<ThinkingMode>,
    budget: Option<u64>,
    max_output_tokens: u64,
) -> Result<(), ConfigError> {
    let allowed: &[&str] = match api {
        ApiProtocol::Responses => &["none", "minimal", "low", "medium", "high", "xhigh", "max"],
        ApiProtocol::AnthropicMessages => &["low", "medium", "high", "xhigh", "max"],
    };
    let mut seen = HashSet::new();
    for value in supported_efforts {
        if !allowed.contains(&value.as_str()) || !seen.insert(value.as_str()) {
            return Err(ConfigError(format!(
                "supportedEfforts contains invalid or duplicate effort `{value}` for {api:?}"
            )));
        }
    }
    if let Some(effort) = effort
        && !supported_efforts.iter().any(|value| value == effort)
    {
        return Err(ConfigError(format!(
            "effort `{effort}` must be in supportedEfforts"
        )));
    }
    if api == ApiProtocol::Responses && (thinking_mode.is_some() || budget.is_some()) {
        return Err(ConfigError(
            "Responses models cannot configure thinkingMode or thinkingBudgetTokens".into(),
        ));
    }
    match thinking_mode {
        Some(ThinkingMode::Adaptive | ThinkingMode::Disabled) if budget.is_some() => {
            return Err(ConfigError(
                "adaptive or disabled thinkingMode cannot configure thinkingBudgetTokens".into(),
            ));
        }
        Some(ThinkingMode::Enabled) if budget.is_none() => {
            return Err(ConfigError(
                "enabled thinkingMode requires thinkingBudgetTokens".into(),
            ));
        }
        _ => {}
    }
    validate_thinking_budget(budget, max_output_tokens)?;
    Ok(())
}

/// Config's own error type (M2 K8): configuration parsing and
/// resolution are configuration failures, not model failures. The
/// error carries exactly the message string the old
/// ModelError::Configuration carried — converted at the model boundary
/// by `From`, so nothing a user reads changes.
#[derive(Debug)]
pub(crate) struct ConfigError(pub(crate) String);

impl std::fmt::Display for ConfigError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for ConfigError {}

/// Which configured model an agent is bound to (M2 K8: configuration
/// identity, owned by config — the model crate consumes it). Pure data
/// plus display formatting, no behavior.
#[derive(Debug, Clone)]
pub(crate) struct ModelIdentity {
    pub(crate) provider_id: String,
    pub(crate) model_id: String,
    pub(crate) api: ApiProtocol,
    pub(crate) effort: Option<String>,
}
impl ModelIdentity {
    pub(crate) fn display_with_effort(&self) -> String {
        match &self.effort {
            Some(effort) => format!("{} ({effort})", self.display_name()),
            None => format!("{} (unspecified)", self.display_name()),
        }
    }

    pub(crate) fn display_name(&self) -> String {
        format!("{}/{}", self.provider_id, self.model_id)
    }
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
pub(crate) enum ApiProtocol {
    #[serde(rename = "responses")]
    Responses,
    #[serde(rename = "anthropic_messages")]
    AnthropicMessages,
}

impl ApiProtocol {
    /// The wire/disk spelling of the protocol — byte-identical to the
    /// serde rename, the one place the literal is allowed to exist
    /// (M2 K6). Request manifests, usage records and templates compare
    /// and store this name.
    pub(crate) fn wire_name(self) -> &'static str {
        match self {
            Self::Responses => "responses",
            Self::AnthropicMessages => "anthropic_messages",
        }
    }
}

impl ApiProtocol {
    /// The protocol default fraction of the local estimate, used only while
    /// no valid usage sample exists for the active configuration. Responses
    /// requests carry `encrypted_content` and other fields whose local JSON
    /// bytes have no fixed relation to counted tokens, so a local/3 reading
    /// overshoots; the developer set the Responses default at 35% of local.
    /// It is the starting ratio ONLY: once a valid paired usage sample
    /// exists, that sample's actual/local ratio decides, never this default
    /// again within the same configuration. Anthropic Messages has no
    /// default (None) and relies entirely on usage samples.
    pub(crate) fn fixed_estimate_percent(self) -> Option<u64> {
        match self {
            Self::Responses => Some(35),
            Self::AnthropicMessages => None,
        }
    }

    fn endpoint(self, base_url: &str) -> Result<String, ConfigError> {
        let mut url = reqwest::Url::parse(base_url.trim())
            .map_err(|error| ConfigError(format!("invalid provider baseUrl: {error}")))?;

        if !matches!(url.scheme(), "http" | "https")
            || url.host_str().is_none()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
        {
            return Err(ConfigError(String::from(
                "baseUrl must be an HTTP(S) URL with a host, \
                 without credentials, query or fragment",
            )));
        }

        let base_path = url.path().trim_end_matches('/');
        let resource = match self {
            Self::Responses => "responses",
            Self::AnthropicMessages => "v1/messages",
        };
        let path = if self == Self::AnthropicMessages && base_path.ends_with("/v1") {
            format!("{base_path}/messages")
        } else {
            format!("{base_path}/{resource}")
        };
        url.set_path(&path);

        Ok(url.to_string())
    }
}

impl ModelRegistry {
    pub(crate) fn resolve_model(
        &self,
        provider_id: &str,
        model_id: &str,
    ) -> Result<(ModelConfig, ModelIdentity), ConfigError> {
        let provider = self
            .providers
            .get(provider_id)
            .ok_or_else(|| ConfigError(format!("provider `{provider_id}` is not registered")))?;
        let model = provider
            .models
            .iter()
            .find(|model| model.id == model_id)
            .ok_or_else(|| {
                ConfigError(format!(
                    "model `{model_id}` is not registered in provider `{provider_id}`"
                ))
            })?;
        validate_model_options(
            provider.api,
            &model.supported_efforts,
            model.default_effort.as_deref(),
            model.thinking_mode,
            model.thinking_budget_tokens,
            model.max_output_tokens,
        )?;
        let endpoint = provider.api.endpoint(&provider.base_url)?;
        let api_key = provider.api_key.trim();
        if api_key.is_empty() {
            return Err(ConfigError(format!(
                "API key for provider `{provider_id}` is empty"
            )));
        }
        Ok((
            ModelConfig {
                provider_id: provider_id.to_owned(),
                usage_calibration: provider.usage_calibration,
                endpoint,
                api_key: api_key.to_owned(),
                model: model.id.clone(),
                api: provider.api,
                context_window: model.context_window,
                max_input_tokens: model.max_input_tokens,
                max_output_tokens: model.max_output_tokens,
                thinking_budget_tokens: model.thinking_budget_tokens,
                supported_efforts: model.supported_efforts.clone(),
                effort: model.default_effort.clone(),
                thinking_mode: model.thinking_mode,
            },
            ModelIdentity {
                provider_id: provider_id.to_owned(),
                model_id: model.id.clone(),
                api: provider.api,
                effort: model.default_effort.clone(),
            },
        ))
    }

    pub(crate) fn effort_options(
        &self,
        provider: &str,
        model: &str,
    ) -> Result<Vec<Option<String>>, ConfigError> {
        let provider_config = self
            .providers
            .get(provider)
            .ok_or_else(|| ConfigError(format!("provider `{provider}` is not registered")))?;
        let spec = provider_config
            .models
            .iter()
            .find(|spec| spec.id == model)
            .ok_or_else(|| {
                ConfigError(format!(
                    "model `{model}` is not registered in provider `{provider}`"
                ))
            })?;
        validate_model_options(
            provider_config.api,
            &spec.supported_efforts,
            spec.default_effort.as_deref(),
            spec.thinking_mode,
            spec.thinking_budget_tokens,
            spec.max_output_tokens,
        )?;
        Ok(std::iter::once(None)
            .chain(spec.supported_efforts.iter().cloned().map(Some))
            .collect())
    }

    pub(crate) fn list_models(&self) -> Vec<ModelOption> {
        let mut options = self
            .providers
            .iter()
            .flat_map(|(provider_id, provider)| {
                provider.models.iter().map(move |model| ModelOption {
                    provider_id: provider_id.clone(),
                    model_id: model.id.clone(),
                    name: model.name.clone(),
                    context_window: model.context_window,
                    max_output_tokens: model.max_output_tokens,
                    thinking_budget_tokens: model.thinking_budget_tokens,
                    default_effort: model.default_effort.clone(),
                })
            })
            .collect::<Vec<_>>();
        options.sort_by(|a, b| (&a.provider_id, &a.model_id).cmp(&(&b.provider_id, &b.model_id)));
        options
    }

    pub(crate) fn from_toml(value: &Value) -> Result<Self, ConfigError> {
        let allowed = [
            "defaultProvider",
            "defaultModel",
            "providers",
            "model",
            "modelRequestTimeoutSecs",
            "workerRunTimeoutSecs",
            "maxAgentSteps",
            "traceFilePath",
            "workers",
            "tui",
        ];
        let table = value
            .as_table()
            .ok_or_else(|| ConfigError("configuration root must be a TOML table".into()))?;
        if let Some(unknown) = table.keys().find(|key| !allowed.contains(&key.as_str())) {
            return Err(ConfigError(format!(
                "unknown configuration key `{unknown}`"
            )));
        }
        let mut registry_value = value.clone();
        let registry_table = registry_value.as_table_mut().expect("validated table");
        for key in [
            "model",
            "modelRequestTimeoutSecs",
            "workerRunTimeoutSecs",
            "maxAgentSteps",
            "traceFilePath",
            "workers",
            "tui",
        ] {
            registry_table.remove(key);
        }
        let json = serde_json::to_value(registry_value)
            .map_err(|error| ConfigError(format!("cannot convert TOML config: {error}")))?;
        let raw = serde_json::to_string(&json).map_err(|error| ConfigError(error.to_string()))?;
        Self::from_json(&raw)
    }

    pub(crate) fn from_json(raw: &str) -> Result<Self, ConfigError> {
        let value: serde_json::Value = serde_json::from_str(raw)
            .map_err(|error| ConfigError(format!("invalid model registry JSON: {error}")))?;
        if value["providers"].as_object().is_some_and(|providers| {
            providers.values().any(|provider| {
                provider.get("countSupport").is_some() || provider.get("count_support").is_some()
            })
        }) {
            return Err(ConfigError(
                "countSupport was removed; use provider usageCalibration to calibrate local estimates".into(),
            ));
        }
        let registry: Self = serde_json::from_str(raw)
            .map_err(|error| ConfigError(format!("invalid model registry JSON: {error}")))?;

        for (provider_id, provider) in &registry.providers {
            if provider_id.trim().is_empty()
                || provider.base_url.trim().is_empty()
                || provider.api_key.trim().is_empty()
                || provider.models.is_empty()
            {
                return Err(ConfigError(format!(
                    "provider `{provider_id}` requires a non-empty id, baseUrl, apiKey and models"
                )));
            }
            let mut seen_ids = HashSet::new();

            for model in &provider.models {
                if model.id.trim().is_empty() || model.name.trim().is_empty() {
                    return Err(ConfigError(format!(
                        "model in provider `{provider_id}` requires a non-empty id and name"
                    )));
                }
                if !seen_ids.insert(model.id.as_str()) {
                    return Err(ConfigError(format!(
                        "duplicate model id `{}` in provider `{provider_id}`",
                        model.id
                    )));
                }
                if model.context_window == 0
                    || model.max_input_tokens == 0
                    || model.max_output_tokens == 0
                    || model.max_input_tokens > model.context_window
                    || model.max_output_tokens >= model.context_window
                {
                    return Err(ConfigError(format!(
                        "model `{}` in provider `{provider_id}` requires positive token limits; \
                         input and output limits must not exceed contextWindow",
                        model.id
                    )));
                }
                validate_model_options(
                    provider.api,
                    &model.supported_efforts,
                    model.default_effort.as_deref(),
                    model.thinking_mode,
                    model.thinking_budget_tokens,
                    model.max_output_tokens,
                )
                .map_err(|error| {
                    ConfigError(format!(
                        "model `{}` in provider `{provider_id}`: {error}",
                        model.id
                    ))
                })?;
            }
        }
        registry.selected_model()?;
        Ok(registry)
    }

    pub(crate) fn selected_model(&self) -> Result<(&ProviderConfig, &ModelSpec), ConfigError> {
        let provider = self.providers.get(&self.default_provider).ok_or_else(|| {
            ConfigError(format!(
                "default provider `{}` is not registered",
                self.default_provider
            ))
        })?;
        let model = provider
            .models
            .iter()
            .find(|model| model.id == self.default_model)
            .ok_or_else(|| {
                ConfigError(format!(
                    "default model `{}` is not registered in provider `{}`",
                    self.default_model, self.default_provider
                ))
            })?;
        Ok((provider, model))
    }

    pub(crate) fn resolve(&self) -> Result<ModelConfig, ConfigError> {
        let (provider, model) = self.selected_model()?;
        validate_model_options(
            provider.api,
            &model.supported_efforts,
            model.default_effort.as_deref(),
            model.thinking_mode,
            model.thinking_budget_tokens,
            model.max_output_tokens,
        )?;
        let endpoint = provider.api.endpoint(&provider.base_url)?;
        let api_key = provider.api_key.trim();
        if api_key.is_empty() {
            return Err(ConfigError(format!(
                "API key for provider `{}` is empty",
                self.default_provider
            )));
        }
        Ok(ModelConfig {
            provider_id: self.default_provider.clone(),
            usage_calibration: provider.usage_calibration,
            endpoint,
            api_key: api_key.to_string(),
            model: model.id.clone(),
            api: provider.api,
            context_window: model.context_window,
            max_input_tokens: model.max_input_tokens,
            max_output_tokens: model.max_output_tokens,
            thinking_budget_tokens: model.thinking_budget_tokens,
            supported_efforts: model.supported_efforts.clone(),
            effort: model.default_effort.clone(),
            thinking_mode: model.thinking_mode,
        })
    }
}

pub(crate) fn validate_thinking_budget(
    budget: Option<u64>,
    max_output_tokens: u64,
) -> Result<Option<u64>, ConfigError> {
    if let Some(budget) = budget
        && (budget < 1024 || budget >= max_output_tokens)
    {
        return Err(ConfigError(format!(
            "thinkingBudgetTokens ({budget}) must be at least 1024 and strictly less than maxOutputTokens ({max_output_tokens})"
        )));
    }
    Ok(budget)
}

#[derive(Debug, Clone)]
pub(crate) struct ModelOption {
    pub(crate) provider_id: String,
    pub(crate) model_id: String,
    pub(crate) name: String,
    pub(crate) context_window: u64,
    pub(crate) max_output_tokens: u64,
    pub(crate) thinking_budget_tokens: Option<u64>,
    pub(crate) default_effort: Option<String>,
}

#[derive(Clone)]
pub(crate) struct ModelConfig {
    pub(crate) provider_id: String,
    pub(crate) usage_calibration: bool,
    pub(crate) endpoint: String,
    pub(crate) api_key: String,
    pub(crate) model: String,
    pub(crate) api: ApiProtocol,
    pub(crate) context_window: u64,
    pub(crate) max_input_tokens: u64,
    pub(crate) max_output_tokens: u64,
    pub(crate) thinking_budget_tokens: Option<u64>,
    pub(crate) supported_efforts: Vec<String>,
    pub(crate) effort: Option<String>,
    pub(crate) thinking_mode: Option<ThinkingMode>,
}

impl std::fmt::Debug for ModelConfig {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ModelConfig")
            .field("provider_id", &self.provider_id)
            .field("usage_calibration", &self.usage_calibration)
            .field("endpoint", &self.endpoint)
            .field("api_key", &"[REDACTED]")
            .field("model", &self.model)
            .field("api", &self.api)
            .field("max_input_tokens", &self.max_input_tokens)
            .field("max_output_tokens", &self.max_output_tokens)
            .field("thinking_budget_tokens", &self.thinking_budget_tokens)
            .field("supported_efforts", &self.supported_efforts)
            .field("effort", &self.effort)
            .field("thinking_mode", &self.thinking_mode)
            .finish()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub(crate) enum ThemeChoice {
    #[default]
    Auto,
    Light,
    Dark,
    /// Terminal-native background and transparency: adaptive ANSI.
    Terminal,
}

impl ThemeChoice {
    pub(crate) fn parse(text: &str) -> Option<Self> {
        match text {
            "auto" => Some(Self::Auto),
            "light" => Some(Self::Light),
            "dark" => Some(Self::Dark),
            "terminal" => Some(Self::Terminal),
            _ => None,
        }
    }
}

/// `[tui]` — terminal-local preferences. Strictly parsed: a malformed
/// table is a configuration error, never silently ignored.
#[derive(Clone, Debug)]
pub(crate) struct TuiConfig {
    pub(crate) theme: crate::config::ThemeChoice,
    pub(crate) mouse: bool,
}

impl Default for TuiConfig {
    fn default() -> Self {
        Self {
            theme: crate::config::ThemeChoice::Auto,
            mouse: true,
        }
    }
}

impl TuiConfig {
    pub(crate) fn from_toml(value: Option<&Value>) -> Result<Self, ConfigError> {
        let mut config = Self::default();
        let Some(value) = value else {
            return Ok(config);
        };
        let table = value
            .as_table()
            .ok_or_else(|| ConfigError("`tui` must be a TOML table".into()))?;
        for (key, item) in table {
            match key.as_str() {
                "theme" => {
                    let text = item
                        .as_str()
                        .ok_or_else(|| ConfigError("`tui.theme` must be a string".into()))?;
                    config.theme = crate::config::ThemeChoice::parse(text).ok_or_else(|| {
                        ConfigError("`tui.theme` must be one of auto/light/dark/terminal".into())
                    })?;
                }
                "mouse" => {
                    config.mouse = item
                        .as_bool()
                        .ok_or_else(|| ConfigError("`tui.mouse` must be a boolean".into()))?;
                }
                other => {
                    return Err(ConfigError(format!(
                        "unknown configuration key `tui.{other}`"
                    )));
                }
            }
        }
        Ok(config)
    }
}

pub(crate) struct AppConfig {
    pub(crate) registry: ModelRegistry,
    pub(crate) model_selection: String,
    pub(crate) model_request_timeout: Duration,
    pub(crate) worker_run_timeout: Duration,
    pub(crate) workers: crate::config::workers::WorkersConfig,
    pub(crate) max_agent_steps: usize,
    /// `None` when unconfigured: the trace then goes to the session
    /// directory (`sessions/<id>/trace.jsonl`), resolved in bootstrap.
    pub(crate) trace_file_path: Option<String>,
    pub(crate) tui: TuiConfig,
    pub(crate) sources: Vec<String>,
}

impl AppConfig {
    pub(crate) fn load(
        global_path: &Path,
        project_config_path: &Path,
        cli_args: &[String],
    ) -> Result<Self, ConfigError> {
        let mut effective = toml::Value::Table(toml::map::Map::new());
        let mut sources = vec!["built-in defaults".to_owned()];
        set_default(
            &mut effective,
            "modelRequestTimeoutSecs",
            toml::Value::Integer(DEFAULT_MODEL_REQUEST_TIMEOUT.as_secs() as i64),
        );
        set_default(
            &mut effective,
            "workerRunTimeoutSecs",
            toml::Value::Integer(DEFAULT_WORKER_RUN_TIMEOUT.as_secs() as i64),
        );
        set_default(
            &mut effective,
            "maxAgentSteps",
            toml::Value::Integer(DEFAULT_MAX_AGENT_STEPS as i64),
        );
        merge_config_file_user(&mut effective, global_path, &mut sources)?;
        merge_config_file(&mut effective, project_config_path, &mut sources)?;
        let mut cli = cli_args.iter();
        while let Some(argument) = cli.next() {
            let key = match argument.as_str() {
                "--model" => "model",
                "--max-steps" => "maxAgentSteps",
                "--request-timeout" => "modelRequestTimeoutSecs",
                "--worker-timeout" => "workerRunTimeoutSecs",
                "--trace-file" => "traceFilePath",
                _ => continue,
            };
            let value = cli
                .next()
                .ok_or_else(|| ConfigError(format!("{argument} requires a value")))?;
            let value = if key == "traceFilePath" || key == "model" {
                toml::Value::String(value.clone())
            } else {
                toml::Value::Integer(
                    value
                        .parse::<i64>()
                        .map_err(|_| ConfigError(format!("{argument} requires an integer")))?,
                )
            };
            effective
                .as_table_mut()
                .expect("effective configuration is a table")
                .insert(key.into(), value);
            sources.push(format!("command line: {argument}"));
        }
        let registry = ModelRegistry::from_toml(&effective)?;
        let workers = crate::config::workers::WorkersConfig::from_toml(effective.get("workers"))?;
        let model_selection = effective
            .get("model")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .unwrap_or_else(|| format!("{}/{}", registry.default_provider, registry.default_model));
        if !model_selection
            .split_once('/')
            .is_some_and(|(provider, model)| !provider.is_empty() && !model.is_empty())
        {
            return Err(ConfigError("model must use provider/model syntax".into()));
        }
        let max_agent_steps = positive_usize(effective.get("maxAgentSteps"), "maxAgentSteps")?;
        let trace_file_path = match effective.get("traceFilePath") {
            None => None,
            Some(value) => Some(
                value
                    .as_str()
                    .ok_or_else(|| ConfigError("traceFilePath must be a string".into()))?
                    .to_owned(),
            ),
        };
        let model_request_timeout =
            parse_model_request_timeout(&integer_config(&effective, "modelRequestTimeoutSecs")?)?;
        let worker_run_timeout =
            parse_worker_run_timeout(&integer_config(&effective, "workerRunTimeoutSecs")?)?;
        let tui = TuiConfig::from_toml(effective.get("tui"))?;
        Ok(Self {
            registry,
            model_selection,
            model_request_timeout,
            worker_run_timeout,
            workers,
            max_agent_steps,
            trace_file_path,
            tui,
            sources,
        })
    }
}

/// The user-level config merge. Daemon-private sections (`[apns]`) are
/// stripped BEFORE merging: they are read directly from the user file by
/// the daemon's notification channel and never enter the model/app
/// configuration — so they neither trip the unknown-key validation nor
/// leak into project-visible state. Project configs merge through
/// `merge_config_file` unchanged: a project-level `[apns]` is still an
/// unknown key there and fails loudly — a project can neither configure
/// nor override what reaches the daemon owner's devices.
fn merge_config_file_user(
    target: &mut Value,
    path: &Path,
    sources: &mut Vec<String>,
) -> Result<(), ConfigError> {
    if !path.exists() {
        return Ok(());
    }
    let text = std::fs::read_to_string(path).map_err(|_| {
        // No path, no io detail: this error text can travel to paired
        // remote devices inside project/config — the user's home path
        // and io specifics are not theirs to know (Codex errata round 4).
        ConfigError("cannot read the user configuration".to_owned())
    })?;
    let mut value: Value = toml::from_str(&text).map_err(|error| {
        // The TOML parser's message embeds the OFFENDING LINE VERBATIM —
        // a malformed `apiKey = "sk-…` line would leak the secret into
        // every error surface, including remote responses. Only the
        // problem class plus line/column ever leaves this crate.
        let (line, column) = error
            .span()
            .map(|span| toml_line_column(&text, span.start))
            .unwrap_or((0, 0));
        ConfigError(format!(
            "invalid TOML in the user configuration at line {}, column {}",
            line + 1,
            column + 1
        ))
    })?;
    if let Value::Table(table) = &mut value {
        table.remove("apns");
    }
    merge_toml(target, value);
    sources.push(path.display().to_string());
    Ok(())
}

/// Line/column (0-based) of a byte offset — for secret-free parse error
/// positions. Position math only; never echoes the line itself.
fn toml_line_column(text: &str, offset: usize) -> (usize, usize) {
    let mut line = 0usize;
    let mut column = 0usize;
    for (index, ch) in text.char_indices() {
        if index >= offset {
            break;
        }
        if ch == '\n' {
            line += 1;
            column = 0;
        } else {
            column += 1;
        }
    }
    (line, column)
}

fn merge_config_file(
    target: &mut Value,
    path: &Path,
    sources: &mut Vec<String>,
) -> Result<(), ConfigError> {
    if !path.exists() {
        return Ok(());
    }
    let text = std::fs::read_to_string(path).map_err(|_| {
        // Same secrecy rules as the user file: the path can leak home
        // layout and project roots are deliberately hidden from remote
        // devices, so neither travels in the error.
        ConfigError("cannot read a project configuration file".to_owned())
    })?;
    let mut value: Value = toml::from_str(&text).map_err(|error| {
        // No parser echo here either: a malformed line in the project
        // file could carry secret-looking content verbatim.
        let (line, column) = error
            .span()
            .map(|span| toml_line_column(&text, span.start))
            .unwrap_or((0, 0));
        ConfigError(format!(
            "invalid TOML in the project configuration at line {}, column {}",
            line + 1,
            column + 1
        ))
    })?;
    merge_toml(target, value);
    sources.push(path.display().to_string());
    Ok(())
}
fn merge_toml(target: &mut Value, source: Value) {
    match source {
        Value::Table(source_table) => {
            if let Value::Table(target_table) = target {
                for (key, value) in source_table {
                    if let Some(existing) = target_table.get_mut(&key) {
                        merge_toml(existing, value);
                    } else {
                        target_table.insert(key, value);
                    }
                }
            } else {
                *target = Value::Table(source_table);
            }
        }
        value => *target = value,
    }
}
fn set_default(value: &mut Value, key: &str, default: Value) {
    value
        .as_table_mut()
        .expect("configuration is a table")
        .insert(key.into(), default);
}
fn integer_config(value: &Value, key: &str) -> Result<String, ConfigError> {
    value
        .get(key)
        .and_then(Value::as_integer)
        .map(|value| value.to_string())
        .ok_or_else(|| ConfigError(format!("{key} must be an integer")))
}
fn positive_usize(value: Option<&Value>, key: &str) -> Result<usize, ConfigError> {
    value
        .and_then(Value::as_integer)
        .and_then(|value| usize::try_from(value).ok())
        .filter(|value| *value > 0)
        .ok_or_else(|| ConfigError(format!("{key} must be a positive integer")))
}

fn parse_model_request_timeout(value: &str) -> Result<Duration, ConfigError> {
    let seconds = value.trim().parse::<u64>().ok();
    match seconds {
        Some(seconds @ 1..=86_400) => Ok(Duration::from_secs(seconds)),
        _ => Err(ConfigError(String::from(
            "modelRequestTimeoutSecs must be an integer between 1 and 86400",
        ))),
    }
}

#[cfg(test)]
#[test]
fn removed_remote_count_configuration_is_not_silently_ignored() {
    for key in ["countSupport", "count_support"] {
        let value = serde_json::json!({"providers":{"public-test":{key:"none"}}});
        let error = ModelRegistry::from_json(&value.to_string()).err().unwrap();
        assert!(error.to_string().contains("countSupport was removed"));
    }
}

fn parse_worker_run_timeout(value: &str) -> Result<Duration, ConfigError> {
    let seconds = value.trim().parse::<u64>().ok();
    match seconds {
        Some(seconds @ 1..=604_800) => Ok(Duration::from_secs(seconds)),
        _ => Err(ConfigError(String::from(
            "workerRunTimeoutSecs must be an integer between 1 and 604800",
        ))),
    }
}

#[cfg(test)]
mod trace_config_tests {
    use super::AppConfig;

    fn config_dir() -> std::path::PathBuf {
        let root = std::env::temp_dir().join(format!("ruagent-trace-cfg-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    fn minimal_config() -> &'static str {
        r#"
defaultProvider = "test"
defaultModel = "m"
[providers.test]
baseUrl = "https://example.com"
api = "anthropic_messages"
apiKey = "k"
[[providers.test.models]]
id = "m"
name = "M"
contextWindow = 100000
maxInputTokens = 80000
maxOutputTokens = 8000

"#
    }

    fn load_with(global_toml: &str, cli: &[&str]) -> AppConfig {
        let root = config_dir();
        let global = root.join("config.toml");
        // Root-level keys must precede the first table header in TOML,
        // so the tested key goes before the provider sections.
        let mut text = global_toml.to_owned();
        text.push_str(minimal_config());
        std::fs::write(&global, text).unwrap();
        let project = root.join("missing-project.toml");
        let args: Vec<String> = cli.iter().map(|arg| arg.to_string()).collect();
        AppConfig::load(&global, &project, &args).unwrap()
    }

    #[test]
    fn tui_config_defaults_when_absent() {
        let config = load_with("", &[]);
        assert_eq!(config.tui.theme, crate::config::ThemeChoice::Auto);
        assert!(config.tui.mouse);
    }

    fn load_with_tui_trailing(tui_toml: &str) -> Result<AppConfig, super::ConfigError> {
        // [tui] is a TABLE: it must come after the root keys in TOML,
        // otherwise the provider keys would land inside it.
        let root = config_dir();
        let global = root.join("config.toml");
        let mut text = minimal_config().to_owned();
        text.push_str(tui_toml);
        std::fs::write(&global, text).unwrap();
        let project = root.join("missing-project.toml");
        AppConfig::load(&global, &project, &[])
    }

    #[test]
    fn tui_config_parses_theme_and_mouse() {
        let config = load_with_tui_trailing("\n[tui]\ntheme = 'light'\nmouse = false\n").unwrap();
        assert_eq!(config.tui.theme, crate::config::ThemeChoice::Light);
        assert!(!config.tui.mouse);
        // The terminal escape hatch parses here (B2=A): /theme
        // switches the session only and never writes this file;
        // persistence is this manual edit, nothing else.
        let config = load_with_tui_trailing("\n[tui]\ntheme = 'terminal'\n").unwrap();
        assert_eq!(config.tui.theme, crate::config::ThemeChoice::Terminal);
    }

    #[test]
    fn tui_config_rejects_unknown_key_and_bad_theme() {
        for text in ["\n[tui]\ntheme = 'neon'\n", "\n[tui]\nunknown_key = true\n"] {
            assert!(
                load_with_tui_trailing(text).is_err(),
                "malformed [tui] must be a hard configuration error: {text}"
            );
        }
    }

    #[test]
    fn unconfigured_trace_is_none() {
        assert_eq!(load_with("", &[]).trace_file_path, None);
    }

    #[test]
    fn explicit_trace_value_is_some() {
        let config = load_with("traceFilePath = \".agent_trace.jsonl\"\n", &[]);
        assert_eq!(
            config.trace_file_path.as_deref(),
            Some(".agent_trace.jsonl")
        );
    }

    #[test]
    fn cli_trace_file_overrides() {
        let config = load_with("", &["--trace-file", "/tmp/x.jsonl"]);
        assert_eq!(config.trace_file_path.as_deref(), Some("/tmp/x.jsonl"));
    }

    #[test]
    fn non_string_trace_value_is_an_error() {
        let root = config_dir();
        let global = root.join("config.toml");
        std::fs::write(
            &global,
            format!("{}\ntraceFilePath = 3\n", minimal_config()),
        )
        .unwrap();
        let project = root.join("missing-project.toml");
        assert!(AppConfig::load(&global, &project, &[]).is_err());
    }
}
