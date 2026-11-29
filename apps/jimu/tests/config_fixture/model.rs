use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::TcpListener,
    task::JoinHandle,
};

pub(crate) fn tool(id: &str, name: &str, args: Value) -> Vec<Value> {
    vec![json!({"tool_calls":[{"index":0,"id":id,"type":"function",
        "function":{"name":name,"arguments":args.to_string()}}]})]
}
pub(crate) fn text(text: &str) -> Vec<Value> {
    vec![json!({"content":text})]
}

pub(crate) struct ModelFixture {
    pub(crate) url: String,
    requests: Arc<Mutex<Vec<Value>>>,
    server: JoinHandle<()>,
}

impl ModelFixture {
    pub(crate) async fn start(replies: Vec<Vec<Value>>) -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let url = format!("http://{}/v1", listener.local_addr().unwrap());
        let requests = Arc::new(Mutex::new(Vec::new()));
        let log = requests.clone();
        let server = tokio::spawn(async move {
            for deltas in replies {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut reader = BufReader::new(&mut stream);
                let mut line = String::new();
                assert!(reader.read_line(&mut line).await.unwrap() > 0);
                let get = line.starts_with("GET ");
                let mut length = None;
                loop {
                    let mut line = String::new();
                    assert!(reader.read_line(&mut line).await.unwrap() > 0);
                    if line == "\r\n" {
                        break;
                    }
                    if let Some((header, value)) = line.split_once(':')
                        && header.eq_ignore_ascii_case("content-length")
                    {
                        length = Some(value.trim().parse().unwrap());
                    }
                }
                let mut body = vec![0; if get { 0 } else { length.unwrap() }];
                reader.read_exact(&mut body).await.unwrap();
                log.lock().unwrap().push(if get {
                    Value::Null
                } else {
                    serde_json::from_slice(&body).unwrap()
                });

                let has_tool = deltas.iter().any(|delta| delta.get("tool_calls").is_some());
                let mut body = String::new();
                for delta in deltas {
                    body += &format!(
                        "data: {}\n\n",
                        json!({"id":"fixture","choices":[{"index":0,"delta":delta}]})
                    );
                }
                body += &format!(
                    "data: {}\n\ndata: [DONE]\n\n",
                    json!({
                        "id":"fixture",
                        "choices":[{"index":0,"delta":{},"finish_reason":if has_tool {"tool_calls"} else {"stop"}}],
                        "usage":{"prompt_tokens":42,"completion_tokens":8,"total_tokens":50}
                    })
                );
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes()).await;
            }
        });
        Self {
            url,
            requests,
            server,
        }
    }

    pub(crate) async fn finish(self) -> Vec<Value> {
        self.server.await.unwrap();
        Arc::try_unwrap(self.requests)
            .unwrap()
            .into_inner()
            .unwrap()
    }
}
