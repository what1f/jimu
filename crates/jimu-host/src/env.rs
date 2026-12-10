//! Inherited environment plus ordered settings/CLI overrides and neutral proxy settings.

use std::{collections::BTreeMap, sync::Arc};

/// Transport-agnostic proxy overrides captured from environment modifications.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProxySettings {
    pub http_proxy: Option<String>,
    pub https_proxy: Option<String>,
    pub all_proxy: Option<String>,
    pub no_proxy: Option<String>,
}

/// The inherited environment plus ordered settings and command-line edits.
#[derive(Clone)]
pub struct ResolvedEnv {
    inherited: Arc<BTreeMap<String, String>>,
    proxy: Option<ProxySettings>,
    changes: BTreeMap<String, Option<String>>,
}

impl Default for ResolvedEnv {
    fn default() -> Self {
        Self {
            proxy: None,
            inherited: Arc::new(
                std::env::vars_os()
                    .filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)))
                    .collect(),
            ),
            changes: BTreeMap::from([("OSC7577_TOKEN".into(), None)]),
        }
    }
}

impl ResolvedEnv {
    /// Apply an environment variable addition/override (`Some`) or removal (`None`).
    pub fn set(&mut self, key: &str, value: Option<String>) -> Result<(), String> {
        if key.is_empty()
            || key.contains(['=', '\0'])
            || value.as_deref().is_some_and(|s| s.contains('\0'))
        {
            return Err("invalid environment variable".into());
        }
        let name = key.to_ascii_uppercase();
        if matches!(
            name.as_str(),
            "HTTP_PROXY" | "HTTPS_PROXY" | "ALL_PROXY" | "NO_PROXY"
        ) {
            if self.proxy.is_none() {
                let inherited = |key: &str| {
                    self.get(key)
                        .or_else(|| self.get(&key.to_ascii_lowercase()))
                        .filter(|v| !v.is_empty())
                        .map(str::to_owned)
                };
                self.proxy = Some(ProxySettings {
                    http_proxy: inherited("HTTP_PROXY"),
                    https_proxy: inherited("HTTPS_PROXY"),
                    all_proxy: inherited("ALL_PROXY"),
                    no_proxy: inherited("NO_PROXY"),
                });
            }
            if let Some(proxy) = &mut self.proxy {
                let slot = match name.as_str() {
                    "HTTP_PROXY" => &mut proxy.http_proxy,
                    "HTTPS_PROXY" => &mut proxy.https_proxy,
                    "ALL_PROXY" => &mut proxy.all_proxy,
                    _ => &mut proxy.no_proxy,
                };
                *slot = value.clone().filter(|v| !v.is_empty());
            }
        }
        if !key.eq_ignore_ascii_case("OSC7577_TOKEN") {
            self.changes.insert(key.to_string(), value);
        }
        Ok(())
    }

    /// Look up an effective environment variable value.
    pub fn get(&self, key: &str) -> Option<&str> {
        match self.changes.get(key) {
            Some(value) => value.as_deref(),
            None => self.inherited.get(key).map(String::as_str),
        }
    }

    /// Return explicit proxy settings if any proxy environment variable was modified.
    pub fn proxy_settings(&self) -> Option<&ProxySettings> {
        self.proxy.as_ref()
    }

    /// Keep per-session environment edits on the host when an editor offers a remote terminal.
    pub fn requires_host_shell(&self) -> bool {
        self.changes.keys().any(|key| key != "OSC7577_TOKEN")
    }

    /// Iterate over all explicitly set/overridden `(key, value)` pairs.
    pub fn values(&self) -> impl Iterator<Item = (String, String)> + '_ {
        self.changes
            .iter()
            .filter_map(|(k, v)| Some((k.clone(), v.clone()?)))
    }

    /// Iterate over all explicitly removed variable names (always includes `OSC7577_TOKEN`).
    pub fn removed(&self) -> impl Iterator<Item = &String> {
        self.changes
            .iter()
            .filter(|(_, v)| v.is_none())
            .map(|(k, _)| k)
    }
}
