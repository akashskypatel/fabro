//! Local Anthropic Messages credential checks. The fixture authenticates
//! against one generated key and echoes arbitrary text, independent of the
//! probe prompt. It records status codes only.
use std::net::Ipv4Addr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::{Json, Router, routing};
use fabro_config::LlmLayer;
use fabro_http::{HttpClientBuilder, ProxyPolicy};
use lithos_llm::catalog::builtin;
use lithos_llm::client::ProbeOutcome;
use lithos_llm::types::ErrorKind;
use serde_json::{Value, json};
use tokio::net::TcpListener;

use super::{ClientOptions, KeyProbe, ModelTestStatus};

#[derive(Clone)]
struct Endpoint {
    key: String,
    responses: Arc<Mutex<Vec<StatusCode>>>,
}

async fn messages(
    State(endpoint): State<Endpoint>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> (StatusCode, Json<Value>) {
    let (status, response) = if headers.get("x-api-key").and_then(|h| h.to_str().ok())
        != Some(endpoint.key.as_str())
    {
        (
            StatusCode::UNAUTHORIZED,
            json!({
                "type":"error","error":{"type":"authentication_error","message":"invalid x-api-key"}
            }),
        )
    } else if !headers.contains_key("anthropic-version")
        || !body["model"].is_string()
        || !body["max_tokens"].as_u64().is_some_and(|n| n > 0)
        || !body["messages"].as_array().is_some_and(|m| !m.is_empty())
    {
        (
            StatusCode::BAD_REQUEST,
            json!({
                "type":"error","error":{"type":"invalid_request_error","message":"invalid Messages request"}
            }),
        )
    } else {
        let input = &body["messages"][0]["content"];
        let text = input
            .as_str()
            .or_else(|| input[0]["text"].as_str())
            .unwrap_or_default();
        (
            StatusCode::OK,
            json!({
                "id":format!("msg_{:x}", rand::random::<u128>()),
                "type":"message","role":"assistant","model":body["model"],
                "content":[{"type":"text","text":text}],
                "stop_reason":"end_turn","stop_sequence":null,
                "usage":{"input_tokens":1,"output_tokens":1}
            }),
        )
    };
    endpoint.responses.lock().unwrap().push(status);
    (status, Json(response))
}

fn disposable_key() -> String {
    format!("local-{:032x}", rand::random::<u128>())
}

async fn probe(port: u16, key: String) -> ProbeOutcome {
    assert_ne!(port, 0);
    let url = format!("http://127.0.0.1:{port}");
    let overlay = LlmLayer::from_providers([(
        "anthropic".into(),
        toml::Table::from_iter([("base_url".into(), toml::Value::String(url.clone()))]),
    )]);
    let catalog = crate::build_catalog(&overlay, &|_| None).unwrap();
    assert_eq!(
        catalog.enabled_provider("anthropic").unwrap().base_url(),
        url
    );
    let mut options = ClientOptions::standard().with_retry(None);
    options.http = Some(
        HttpClientBuilder::new()
            .proxy_policy(ProxyPolicy::Disabled)
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap(),
    );
    match super::probe_with_options(
        catalog,
        &builtin::anthropic(),
        key,
        Duration::from_secs(15),
        options,
    )
    .await
    .expect("local probe setup")
    {
        KeyProbe::Response(outcome) => outcome,
        KeyProbe::CredentialIssue(_) => panic!("credential failed before HTTP"),
    }
}

async fn check_credentials(port: u16, key: String) {
    let accepted = probe(port, key).await;
    assert!(
        matches!(accepted, ProbeOutcome::Passed),
        "local key was not accepted"
    );
    assert_eq!(super::project_outcome(accepted).status, ModelTestStatus::Ok);
    let rejected = probe(port, disposable_key()).await;
    assert!(
        matches!(&rejected, ProbeOutcome::Failed(e)
        if e.status == Some(401) && e.kind == ErrorKind::Authentication),
        "unknown key must produce HTTP 401 and an authentication failure"
    );
    assert_eq!(
        super::project_outcome(rejected).status,
        ModelTestStatus::Error
    );
}

#[tokio::test]
async fn local_credentials() {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let key = disposable_key();
    let responses = Arc::new(Mutex::new(Vec::new()));
    let app = Router::new()
        .route("/v1/messages", routing::post(messages))
        .with_state(Endpoint {
            key: key.clone(),
            responses: responses.clone(),
        });
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    check_credentials(port, key).await;
    server.abort();
    let _ = server.await;
    assert_eq!(
        *responses.lock().unwrap(),
        [StatusCode::OK, StatusCode::UNAUTHORIZED]
    );
    if let Some((port, key)) = operator_endpoint() {
        check_credentials(port, key).await;
    }
}

#[tokio::test]
async fn disconnect_is_not_authentication_rejection() {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        drop(stream);
    });
    let outcome = probe(port, disposable_key()).await;
    assert!(matches!(&outcome, ProbeOutcome::Failed(e)
        if e.status.is_none() && e.kind == ErrorKind::Network));
    server.await.unwrap();
    assert_eq!(
        super::project_outcome(outcome).status,
        ModelTestStatus::Error
    );
}

#[expect(
    clippy::disallowed_methods,
    reason = "test-only loopback configuration"
)]
fn operator_endpoint() -> Option<(u16, String)> {
    let port = std::env::var_os("FABRO_TEST_LOCAL_ANTHROPIC_PORT");
    let key = std::env::var_os("FABRO_TEST_LOCAL_ANTHROPIC_KEY");
    if port.is_none() && key.is_none() {
        return None;
    }
    let port = port
        .and_then(|p| p.to_str()?.parse::<u16>().ok())
        .filter(|p| *p != 0)
        .expect("nonzero local TCP port required");
    let key = key
        .and_then(|k| k.into_string().ok())
        .expect("local-only key required");
    assert!(
        key.starts_with("local-") && key.len() > 6,
        "use a disposable local- key"
    );
    Some((port, key))
}
