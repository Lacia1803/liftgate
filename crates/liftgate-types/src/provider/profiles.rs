use super::*;

/// Persisted configuration for a single upstream provider instance.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderProfileConfig {
    pub id: ProviderId,
    pub driver: ProviderDriverKind,
    #[serde(default)]
    pub display_name: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data_dir: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub command_args: Vec<String>,
    #[serde(default)]
    pub auth: ApiKeySource,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proxy: Option<ProxyUrl>,
    #[serde(default)]
    pub force_direct_proxy: bool,
    pub default_model: ModelId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fast_model: Option<ModelId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title_model: Option<ModelId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub optimization: Option<OptimizationPolicy>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub custom_models: Vec<ProviderModelEntry>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_json::Value>,
}

impl ProviderProfileConfig {
    /// Constructs the default profile for a built-in driver and provider ID.
    #[must_use]
    pub fn builtin(id: ProviderId, driver: ProviderDriverKind) -> Self {
        let default_model = ModelId::try_new(driver.default_primary_model())
            .unwrap_or_else(|_| ModelId::fallback_primary());
        let fast_model = ModelId::try_new(driver.default_fast_model()).ok();
        let title_model = ModelId::try_new(driver.default_title_model()).ok();
        let auth = match driver.default_api_key_env() {
            Some(var) => ApiKeySource::Env {
                var: var.to_owned(),
            },
            None => ApiKeySource::None,
        };
        Self {
            id,
            driver,
            display_name: driver.display_name().to_owned(),
            enabled: true,
            endpoint: driver.default_endpoint().map(str::to_owned),
            command: None,
            data_dir: None,
            command_args: Vec::new(),
            auth,
            proxy: None,
            force_direct_proxy: false,
            default_model,
            fast_model,
            title_model,
            optimization: None,
            custom_models: Vec::new(),
            extra: BTreeMap::new(),
        }
    }

    #[must_use]
    pub fn is_builtin_default(&self) -> bool {
        self.id.as_str() == self.driver.default_instance_id_prefix()
    }

    #[must_use]
    pub fn uses_default_isolated_dir(&self) -> bool {
        self.driver.uses_isolated_state_dir() && !self.is_builtin_default()
    }

    #[must_use]
    pub fn explicit_data_dir(&self) -> Option<&Path> {
        self.data_dir
            .as_deref()
            .filter(|p| !p.as_os_str().is_empty())
    }

    #[must_use]
    pub fn capabilities(&self) -> ProviderCapabilities {
        let mut caps = ProviderCapabilities::for_driver(self.driver);
        if let Some(ep) = self.effective_endpoint() {
            let trimmed = ep.trim().trim_end_matches('/');
            match self.driver {
                ProviderDriverKind::OpenAiResponses => {
                    let builtin_loopback_mock =
                        self.id.as_str() == ProviderId::OPENAI && is_loopback_endpoint(trimmed);
                    if !is_official_openai_endpoint(trimmed) && !builtin_loopback_mock {
                        // Custom `/v1/responses` Base URLs rarely support server-side state,
                        // proprietary freeform `type: "custom"` tools, or hosted `web_search_preview`;
                        // default to pure stateless JSON `function` tools unless explicitly enabled.
                        caps.supports_custom_freeform_tools = false;
                        caps.supports_native_web_search = false;
                    }
                }
                ProviderDriverKind::AnthropicMessages => {
                    let builtin_loopback_mock =
                        self.id.as_str() == ProviderId::ANTHROPIC && is_loopback_endpoint(trimmed);
                    if !is_official_anthropic_endpoint(trimmed) && !builtin_loopback_mock {
                        caps.supports_native_web_search = false;
                    }
                }
                ProviderDriverKind::GoogleGemini => {
                    let builtin_loopback_mock =
                        self.id.as_str() == ProviderId::GEMINI && is_loopback_endpoint(trimmed);
                    if !is_official_google_gemini_endpoint(trimmed) && !builtin_loopback_mock {
                        caps.supports_native_web_search = false;
                    }
                }
                ProviderDriverKind::AgyAcp
                | ProviderDriverKind::CodexAppServer
                | ProviderDriverKind::GrokAcp => {}
            }
        }
        if let Some(v) = self
            .extra
            .get("supports_custom_freeform_tools")
            .and_then(serde_json::Value::as_bool)
        {
            caps.supports_custom_freeform_tools = v;
        }
        if let Some(v) = self
            .extra
            .get("supports_native_web_search")
            .and_then(serde_json::Value::as_bool)
        {
            caps.supports_native_web_search = v;
        }
        caps
    }

    /// Returns the merged model catalog (custom entries override built-in entries of the same ID).
    #[must_use]
    pub fn effective_models(&self) -> Vec<ProviderModelEntry> {
        let mut out = self.custom_models.clone();
        for builtin in builtin_models_for_driver(self.driver) {
            if !out.iter().any(|m| m.id.eq_ignore_ascii_case(&builtin.id)) {
                out.push(builtin);
            }
        }
        if let Some(pos) = out
            .iter()
            .position(|m| m.id.eq_ignore_ascii_case(self.default_model.as_str()))
        {
            if pos > 0 {
                let default_entry = out.remove(pos);
                out.insert(0, default_entry);
            }
        } else {
            let (win, compact) =
                context_limits_for_driver(self.default_model.as_str(), self.driver);
            out.insert(
                0,
                ProviderModelEntry {
                    id: self.default_model.as_str().to_owned(),
                    display_name: self.default_model.as_str().to_owned(),
                    context_window_tokens: win,
                    auto_compact_token_limit: compact,
                    max_output_tokens: 65_536,
                    supports_reasoning: true,
                    supports_vision: true,
                    harness_context_window_tokens: None,
                    harness_auto_compact_token_limit: None,
                },
            );
        }
        out
    }

    /// Merges a live model list with the profile: custom entries, then the default model, then
    /// discovered models (curated metadata wins for known ids; unknown ids get driver limits).
    /// Curated entries the endpoint does not list are dropped. Without a discovered list this is
    /// [`Self::effective_models`].
    #[must_use]
    pub fn merged_models(
        &self,
        discovered: Option<&[ProviderModelEntry]>,
    ) -> Vec<ProviderModelEntry> {
        let Some(live) = discovered.filter(|d| !d.is_empty()) else {
            return self.effective_models();
        };
        let curated = builtin_models_for_driver(self.driver);
        let same = |a: &str, b: &str| a.eq_ignore_ascii_case(b);
        let mut out: Vec<ProviderModelEntry> = self.custom_models.clone();
        let push = |entry: ProviderModelEntry, out: &mut Vec<ProviderModelEntry>| {
            if !out.iter().any(|m| same(&m.id, &entry.id)) {
                out.push(entry);
            }
        };
        let default_id = self.default_model.as_str();
        if let Some(entry) = live.iter().find(|m| same(&m.id, default_id)) {
            let meta = curated.iter().find(|c| same(&c.id, default_id)).cloned();
            push(meta.unwrap_or_else(|| entry.clone()), &mut out);
        } else if !out.iter().any(|m| same(&m.id, default_id)) {
            let (win, compact) = context_limits_for_driver(default_id, self.driver);
            out.insert(
                0,
                ProviderModelEntry {
                    id: default_id.to_owned(),
                    display_name: default_id.to_owned(),
                    context_window_tokens: win,
                    auto_compact_token_limit: compact,
                    max_output_tokens: default_max_output_tokens(),
                    supports_reasoning: true,
                    supports_vision: true,
                    harness_context_window_tokens: None,
                    harness_auto_compact_token_limit: None,
                },
            );
        }
        for known in &curated {
            if live.iter().any(|m| same(&m.id, &known.id)) {
                push(known.clone(), &mut out);
            }
        }
        let mut rest: Vec<&ProviderModelEntry> = live.iter().collect();
        rest.sort_by(|a, b| a.id.cmp(&b.id));
        for entry in rest {
            push(entry.clone(), &mut out);
        }
        if let Some(pos) = out.iter().position(|m| same(&m.id, default_id))
            && pos > 0
        {
            let entry = out.remove(pos);
            out.insert(0, entry);
        }
        out
    }

    #[must_use]
    pub fn effective_endpoint(&self) -> Option<&str> {
        self.endpoint
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| self.driver.default_endpoint())
    }
}

/// Returns built-in provider profiles shipped out-of-the-box.
#[must_use]
pub fn builtin_provider_profiles() -> Vec<ProviderProfileConfig> {
    vec![
        ProviderProfileConfig::builtin(ProviderId::agy(), ProviderDriverKind::AgyAcp),
        ProviderProfileConfig::builtin(ProviderId::openai(), ProviderDriverKind::OpenAiResponses),
        ProviderProfileConfig::builtin(
            ProviderId::anthropic(),
            ProviderDriverKind::AnthropicMessages,
        ),
        ProviderProfileConfig::builtin(ProviderId::gemini(), ProviderDriverKind::GoogleGemini),
        ProviderProfileConfig::builtin(
            ProviderId::codex_app_server(),
            ProviderDriverKind::CodexAppServer,
        ),
        ProviderProfileConfig::builtin(ProviderId::grok_acp(), ProviderDriverKind::GrokAcp),
    ]
}

/// Top-level multi-provider configuration persisted in `~/.liftgate/providers.json`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderRegistryConfig {
    #[serde(default)]
    pub active_provider: ProviderId,
    #[serde(default)]
    pub optimization: OptimizationPolicy,
    #[serde(default)]
    pub providers: Vec<ProviderProfileConfig>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_json::Value>,
}

impl Default for ProviderRegistryConfig {
    fn default() -> Self {
        Self {
            active_provider: ProviderId::agy(),
            optimization: OptimizationPolicy::optimized(),
            providers: builtin_provider_profiles(),
            extra: BTreeMap::new(),
        }
    }
}

impl ProviderRegistryConfig {
    /// Ensures all built-in providers are present while preserving user customizations and order.
    pub fn normalized(mut self) -> Self {
        for builtin in builtin_provider_profiles() {
            if !self.providers.iter().any(|p| p.id == builtin.id) {
                self.providers.push(builtin);
            }
        }
        for profile in &mut self.providers {
            // Before 0.3.1 the built-in `grok-acp` profile required `XAI_API_KEY`, which hid the
            // `grok` CLI's own login. The child still inherits an exported `XAI_API_KEY`, so
            // switching that exact old default to CLI login changes nothing but readiness.
            if profile.driver == ProviderDriverKind::GrokAcp
                && matches!(&profile.auth, ApiKeySource::Env { var } if var == "XAI_API_KEY")
            {
                profile.auth = ApiKeySource::None;
            }
            if profile.driver == ProviderDriverKind::GrokAcp {
                let replace_fast = profile.fast_model.as_ref().is_some_and(|m| {
                    m.as_str().starts_with("grok-4-1-fast") || m.as_str() == "grok-3-mini"
                });
                if replace_fast && let Ok(fast) = ModelId::try_new("grok-4.7-build-fast") {
                    profile.fast_model = Some(fast);
                }
                let replace_title = profile.title_model.as_ref().is_some_and(|m| {
                    m.as_str().starts_with("grok-4-1-fast") || m.as_str() == "grok-3-mini"
                });
                if replace_title && let Ok(tm) = ModelId::try_new("grok-4.7-build-fast") {
                    profile.title_model = Some(tm);
                }
            }
        }
        if !self.providers.iter().any(|p| p.id == self.active_provider) {
            self.active_provider = ProviderId::agy();
        }
        self
    }

    #[must_use]
    pub fn get(&self, id: &ProviderId) -> Option<&ProviderProfileConfig> {
        self.providers.iter().find(|p| &p.id == id)
    }

    pub fn get_mut(&mut self, id: &ProviderId) -> Option<&mut ProviderProfileConfig> {
        self.providers.iter_mut().find(|p| &p.id == id)
    }

    #[must_use]
    pub fn active(&self) -> Option<&ProviderProfileConfig> {
        self.get(&self.active_provider)
    }

    pub fn upsert(&mut self, profile: ProviderProfileConfig) {
        if let Some(existing) = self.get_mut(&profile.id) {
            *existing = profile;
        } else {
            self.providers.push(profile);
        }
    }
}
