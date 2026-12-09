//! Account-scoped model discovery for the CLI host.
use super::*;
use jimu_ai::oauth::CodexCatalogModel;

const DEFAULT_CACHE_TTL_SECS: u64 = 3_600;
const CLIENT_VERSION: &str = "0.172.0";

#[derive(Deserialize, Serialize)]
struct Snapshot {
    fetched_at: u64,
    models: Vec<CodexCatalogModel>,
}

struct Subscription {
    base_url: String,
    account: String,
    credentials: CodexCredentials,
}

impl Subscription {
    fn cache_path(&self, home: &Path) -> PathBuf {
        let key = jimu_ai::short_hash(&format!(
            "openai-codex\n{}\n{}",
            self.base_url, self.account
        ));
        home.join("cache").join(format!("models-{key}.json"))
    }
}

/// A workspace owns its refresh; closing or replacing it stops the pending request.
#[must_use]
pub struct CatalogRefresh {
    cancel: CancelToken,
    task: tokio::task::JoinHandle<()>,
}

impl CatalogRefresh {
    pub(crate) fn is_finished(&self) -> bool {
        self.task.is_finished()
    }
}

impl Drop for CatalogRefresh {
    fn drop(&mut self) {
        self.cancel.cancel();
        self.task.abort();
    }
}

impl ProviderStore {
    pub fn refresh_in_background(self: &Arc<Self>, http: Arc<dyn HttpTransport>) -> CatalogRefresh {
        let store = self.clone();
        let cancel = CancelToken::new();
        let token = cancel.clone();
        let task = tokio::spawn(async move { store.refresh_catalog(&*http, token).await });
        CatalogRefresh { cancel, task }
    }

    fn subscription(&self, routes: &BTreeMap<String, ResolvedRoute>) -> Option<Subscription> {
        let route = routes.get("openai-codex");
        if route.is_some_and(|r| {
            r.disabled || !r.discover_models || r.api != ApiKind::OpenaiCodexResponses
        }) || self.config.provider_override
        {
            return None;
        }
        let base = route.map_or(oauth::CODEX_DEFAULT_BASE_URL, |r| r.base_url.as_str());
        let base = if self.cli_matches_provider("openai-codex") {
            self.config.base_url.as_deref().unwrap_or(base)
        } else {
            base
        };
        if !same_origin(base, oauth::CODEX_DEFAULT_BASE_URL) {
            return None;
        }
        let credentials = usable_codex(&self.secrets(), &self.config.env)?;
        let account = credentials
            .account_id
            .clone()
            .or_else(|| oauth::extract_account_id(&credentials.access_token))?;
        Some(Subscription {
            base_url: base.trim_end_matches('/').into(),
            account,
            credentials,
        })
    }

    pub(super) fn merge_cached_catalog(&self, routes: &mut BTreeMap<String, ResolvedRoute>) {
        let Some(sub) = self.subscription(routes) else {
            return;
        };
        let Ok(Some(cache)) = read_optional::<Snapshot>(&sub.cache_path(&self.config.jimu_home))
        else {
            return;
        };
        let route = routes
            .entry("openai-codex".into())
            .or_insert_with(|| ResolvedRoute {
                api: ApiKind::OpenaiCodexResponses,
                base_url: sub.base_url,
                api_key_env: None,
                models: Vec::new(),
                server_tools: Vec::new(),
                headers: BTreeMap::new(),
                disabled: false,
                discover_models: true,
                model_cache_ttl_secs: None,
            });
        for m in cache.models {
            if m.visibility.as_deref().is_some_and(|v| v != "list") {
                continue;
            }
            let levels = m
                .reasoning_levels
                .iter()
                .filter_map(|l| l.parse().ok())
                .collect::<Vec<_>>();
            let discovered = CustomModel::Spec {
                id: m.id,
                name: m.display_name,
                context_window: m.context_window,
                max_output_tokens: m.max_output_tokens,
                supports_images: Some(m.supports_images),
                supports_reasoning: None,
                thinking_levels: (!levels.is_empty()).then_some(levels),
                cost: None,
                compat: None,
                headers: BTreeMap::new(),
            };
            if let Some(manual) = route
                .models
                .iter_mut()
                .find(|old| old.id() == discovered.id())
            {
                manual.fill_from_catalog(discovered);
            } else {
                route.models.push(discovered);
            }
        }
    }

    /// A failed catalog request leaves both the login and the previous snapshot usable.
    pub async fn refresh_catalog(&self, http: &dyn HttpTransport, cancel: CancelToken) {
        if self
            .config
            .provider
            .as_deref()
            .is_some_and(|id| id != "openai-codex")
        {
            return;
        }
        let _guard = tokio::select! { g = self.catalog_refresh.lock() => g, () = cancel.cancelled() => return };
        let routes = self.load_routes_with_warnings().0;
        let Some(mut sub) = self.subscription(&routes) else {
            return;
        };
        let ttl = routes
            .get("openai-codex")
            .and_then(|route| route.model_cache_ttl_secs)
            .unwrap_or(DEFAULT_CACHE_TTL_SECS)
            .saturating_mul(1000);
        let path = sub.cache_path(&self.config.jimu_home);
        if read_optional::<Snapshot>(&path)
            .ok()
            .flatten()
            .is_some_and(|s| now_ms().saturating_sub(s.fetched_at) < ttl)
        {
            return;
        }
        if sub.credentials.is_expiring_within(now_ms(), 60_000) {
            let model = Model::new(
                "",
                "openai-codex",
                ApiKind::OpenaiCodexResponses,
                &sub.base_url,
            );
            if self.api_key(&model, http, &cancel).await.is_none() {
                return;
            }
            let Some(current) = self.subscription(&routes) else {
                return;
            };
            if current.account != sub.account {
                return;
            }
            sub = current;
        }
        let started = now_ms();
        let fetch = oauth::fetch_codex_models(
            http,
            Some(&sub.base_url),
            &sub.credentials,
            CLIENT_VERSION,
            cancel.clone(),
        );
        let Ok(Ok(mut models)) = tokio::time::timeout(Duration::from_secs(10), fetch).await else {
            return;
        };
        models.sort_by_key(|model| model.priority.unwrap_or(i64::MAX));
        let home = self.config.jimu_home.clone();
        let Ok(Ok(_lock)) = tokio::task::spawn_blocking(move || lock_credentials(&home)).await
        else {
            return;
        };
        if cancel.is_cancelled()
            || read_optional::<Snapshot>(&path)
                .ok()
                .flatten()
                .is_some_and(|s| s.fetched_at > started)
        {
            return;
        }
        let _ = save(
            &path,
            &Snapshot {
                fetched_at: started,
                models,
            },
        );
    }
}

impl CustomModel {
    fn fill_from_catalog(&mut self, discovered: Self) {
        if let (
            Self::Spec {
                name,
                context_window,
                max_output_tokens,
                supports_images,
                thinking_levels,
                ..
            },
            Self::Spec {
                name: n,
                context_window: cw,
                max_output_tokens: mo,
                supports_images: image,
                thinking_levels: levels,
                ..
            },
        ) = (&mut *self, &discovered)
        {
            if name.is_none() {
                name.clone_from(n);
            }
            if context_window.is_none() {
                *context_window = *cw;
            }
            if max_output_tokens.is_none() {
                *max_output_tokens = *mo;
            }
            if supports_images.is_none() {
                *supports_images = *image;
            }
            if thinking_levels.is_none() {
                thinking_levels.clone_from(levels);
            }
        } else {
            *self = discovered;
        }
    }
}
