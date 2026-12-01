use futures_util::{FutureExt, future::Shared};
use jimu_ai::{
    BoxFuture, CancelToken, HttpRequest, HttpStreamResponse, HttpTransport, TransportError,
};
use jimu_http::{ProxyConfig, ReqwestTransport};
use std::{collections::BTreeMap, sync::Arc};

/// The inherited environment plus ordered settings and command-line edits.
#[derive(Clone)]
pub struct ResolvedEnv {
    inherited: Arc<BTreeMap<String, String>>,
    proxy: Option<ProxyConfig>,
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
                self.proxy = Some(ProxyConfig {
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

    pub fn get(&self, key: &str) -> Option<&str> {
        match self.changes.get(key) {
            Some(value) => value.as_deref(),
            None => self.inherited.get(key).map(String::as_str),
        }
    }

    /// Keep per-session environment edits on the host when an editor offers a remote terminal.
    pub(crate) fn requires_host_shell(&self) -> bool {
        self.changes.keys().any(|key| key != "OSC7577_TOKEN")
    }

    pub fn values(&self) -> impl Iterator<Item = (String, String)> + '_ {
        self.changes
            .iter()
            .filter_map(|(k, v)| Some((k.clone(), v.clone()?)))
    }

    pub fn removed(&self) -> impl Iterator<Item = &String> {
        self.changes
            .iter()
            .filter(|(_, v)| v.is_none())
            .map(|(k, _)| k)
    }

    pub fn transport(&self) -> impl HttpTransport + use<> {
        let proxy = self.proxy.clone();
        SessionHttp(
            async move {
                tokio::task::spawn_blocking(move || match proxy {
                    Some(proxy) => ReqwestTransport::with_proxy_config(proxy),
                    None => ReqwestTransport::new(),
                })
                .await
                .ok()
                .and_then(Result::ok)
                .map(Arc::new)
                .ok_or_else(|| {
                    TransportError::Network("Could not configure the network connection.".into())
                })
            }
            .boxed()
            .shared(),
        )
    }
}

// The workspace retains the future. Cancelling the first waiter cannot start a
// second certificate load while the blocking constructor is still running.
struct SessionHttp(Shared<BoxFuture<'static, Result<Arc<ReqwestTransport>, TransportError>>>);

impl HttpTransport for SessionHttp {
    fn send(
        &self,
        request: HttpRequest,
        cancel: CancelToken,
    ) -> BoxFuture<'_, Result<HttpStreamResponse, TransportError>> {
        Box::pin(async move {
            let client = tokio::select! {
                biased;
                () = cancel.cancelled() => return Err(TransportError::Aborted),
                client = self.0.clone() => client?,
            };
            client.send(request, cancel).await
        })
    }
}
