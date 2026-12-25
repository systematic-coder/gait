//! A user-defined provider reaches the URL set in config, with no
//! `{ID}_BASE_URL` environment variable anywhere.
use gait_provider::factory::load_provider_with_credential_and_params;
use gait_provider::providers::install_user_providers;
use gait_types::config::{LlmParamsConfig, ProviderConfig};
use gait_types::types::{Message, MessageContent};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

/// Serves one request, returns the request head (lowercased) and the POST body.
async fn capture_one_request(listener: TcpListener) -> (String, String) {
    let (mut sock, _) = listener.accept().await.unwrap();
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let body_start = loop {
        let n = sock.read(&mut chunk).await.unwrap();
        assert!(n > 0, "connection closed before the headers ended");
        buf.extend_from_slice(&chunk[..n]);
        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break i + 4;
        }
    };
    let head = String::from_utf8_lossy(&buf[..body_start]).to_lowercase();
    let len: usize = head
        .lines()
        .find_map(|l| l.strip_prefix("content-length:"))
        .map(|v| v.trim().parse().unwrap())
        .expect("content-length");
    while buf.len() < body_start + len {
        let n = sock.read(&mut chunk).await.unwrap();
        assert!(n > 0, "connection closed before the body ended");
        buf.extend_from_slice(&chunk[..n]);
    }
    let body = String::from_utf8(buf[body_start..body_start + len].to_vec()).unwrap();
    let sse = "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hi\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
    let resp = format!(
        "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{sse}",
        sse.len()
    );
    let _ = sock.write_all(resp.as_bytes()).await;
    (head, body)
}

#[tokio::test]
#[serial_test::serial]
async fn a_user_provider_model_reaches_the_configured_url_with_no_environment_variable() {
    assert!(
        !std::env::vars().any(|(name, _)| name.ends_with("_BASE_URL")),
        "the test must run with no base-url environment variable"
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    install_user_providers(&[ProviderConfig {
        id: "studio".into(),
        base_url: format!("http://{addr}/v1"),
        key_env: None,
        requires_key: Some(false),
    }])
    .expect("studio installs");
    let server = tokio::spawn(capture_one_request(listener));
    let params = LlmParamsConfig::default();
    let provider = load_provider_with_credential_and_params("studio/some-model", None, &params)
        .expect("studio loads without a key");
    let msgs = vec![Message::User {
        content: MessageContent::Text("hello".into()),
        id: "m1".into(),
        attribution: Vec::new(),
    }];
    let _ = provider.stream("sys", &msgs, &[], &params, None).await;
    let (head, body) = tokio::time::timeout(std::time::Duration::from_secs(10), server)
        .await
        .expect("the fake server got a request")
        .unwrap();
    assert!(
        head.starts_with("post /v1/chat/completions"),
        "head: {head}"
    );
    let body: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(body["model"], "some-model", "body: {body}");
}
