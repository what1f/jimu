use futures_util::{FutureExt, StreamExt};
use jimu::session::{HostConfig, HostConnections};
use jimu_ai::{
    BoxFuture, CancelToken, HttpRequest, HttpStreamResponse, HttpTransport, TransportError,
};
use std::sync::Arc;

struct PendingCatalog(tokio::sync::mpsc::UnboundedSender<(String, CancelToken)>);
impl HttpTransport for PendingCatalog {
    fn send(
        &self,
        request: HttpRequest,
        cancel: CancelToken,
    ) -> BoxFuture<'_, Result<HttpStreamResponse, TransportError>> {
        let catalog = request.method == "GET";
        self.0.send((request.method, cancel)).unwrap();
        Box::pin(async move {
            if catalog {
                std::future::pending().await
            } else {
                Err(TransportError::HttpStatus {
                    status: 400,
                    headers: Vec::new(),
                    body: "fixture".into(),
                })
            }
        })
    }
}

#[tokio::test]
async fn local_model_ready_while_catalog_is_pending() {
    let home = tempfile::tempdir().unwrap();
    std::fs::write(
        home.path().join("auth.json"),
        r#"{"codex":{"access_token":"test","account_id":"a"}}"#,
    )
    .unwrap();
    let (tx, mut requests) = tokio::sync::mpsc::unbounded_channel();
    let host = HostConfig {
        jimu_home: home.path().into(),
        explicit_model: Some("openai-codex/local".into()),
        transport_override: Some(Arc::new(PendingCatalog(tx))),
        ..Default::default()
    };
    let (connections, _) = HostConnections::open(host, CancelToken::new())
        .now_or_never()
        .expect("opening with no MCP must not wait for discovery")
        .unwrap();
    let (method, cancel) = requests.recv().await.unwrap();
    assert_eq!(method, "GET");
    let model = connections.provider_store.startup_model().unwrap();
    assert_eq!(model.id, "local");
    let context = jimu_ai::TranscriptContext::new("test", vec![], vec![]);
    connections
        .provider
        .stream(&model, &context, Default::default())
        .collect::<Vec<_>>()
        .await;
    assert_eq!(requests.try_recv().unwrap().0, "POST");
    drop(connections);
    assert!(cancel.is_cancelled());
}
