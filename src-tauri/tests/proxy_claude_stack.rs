//! Claude stack mode through a real proxy server: which upstream gets a request,
//! with which model and which credential.

use std::sync::{Arc, Mutex};

use axum::{
    extract::State,
    http::HeaderMap,
    response::{IntoResponse, Response},
    routing::post,
    Json, Router,
};
use cc_switch_lib::{Database, Provider, ProviderMeta, ProxyService};
use serde_json::{json, Value};
use serial_test::serial;

/// (model, bearer token) of every request an upstream received.
type Seen = Arc<Mutex<Vec<(String, String)>>>;

async fn upstream(
    State(seen): State<Seen>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let model = body["model"].as_str().unwrap_or_default().to_string();
    let token = headers
        .get("authorization")
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_string();
    seen.lock().unwrap().push((model.clone(), token));
    let message = json!({
        "id": "msg_1", "type": "message", "role": "assistant", "model": model,
        "content": [{ "type": "text", "text": "ok" }], "stop_reason": "end_turn",
        "usage": { "input_tokens": 1, "output_tokens": 1 }
    });
    if body["stream"] == json!(true) {
        let start = json!({ "type": "message_start", "message": message });
        let text = format!(
            "event: message_start\ndata: {start}\n\nevent: message_stop\ndata: {{\"type\":\"message_stop\"}}\n\n"
        );
        return ([("content-type", "text/event-stream")], text).into_response();
    }
    Json(message).into_response()
}

async fn start_upstream() -> (Seen, String) {
    let seen = Seen::default();
    let app = Router::new()
        .route("/v1/messages", post(upstream))
        .with_state(seen.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (seen, url)
}

fn provider(id: &str, url: &str, env: Value, stack_models: Value) -> Provider {
    let mut settings = json!({ "env": env });
    settings["env"]["ANTHROPIC_BASE_URL"] = json!(url);
    settings["env"]["ANTHROPIC_AUTH_TOKEN"] = json!(format!("sk-{id}"));
    let mut provider = Provider::with_id(id.to_string(), id.to_string(), settings, None);
    provider.meta = Some(ProviderMeta {
        stack_models: serde_json::from_value(stack_models).unwrap(),
        ..Default::default()
    });
    provider
}

/// This binary holds a single test, so its environment is not shared.
#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn stack_requests_reach_the_right_upstream() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join(".cc-switch");
    std::fs::create_dir_all(&config).unwrap();
    std::env::set_var("HOME", dir.path());
    std::env::set_var("CC_SWITCH_CONFIG_DIR", &config);
    std::env::set_var("CLAUDE_CONFIG_DIR", dir.path().join(".claude"));

    let (seen_a, url_a) = start_upstream().await;
    let (seen_b, url_b) = start_upstream().await;
    let db = Arc::new(Database::memory().unwrap());
    let tiers = json!({
        "ANTHROPIC_DEFAULT_HAIKU_MODEL": "claude-haiku-5-5",
        "ANTHROPIC_DEFAULT_SONNET_MODEL": "claude-sonnet-5-6",
        "ANTHROPIC_DEFAULT_OPUS_MODEL": "claude-opus-5-6",
        "ANTHROPIC_DEFAULT_FABLE_MODEL": "claude-fable-5-2"
    });
    db.save_provider("claude", &provider("prov-a", &url_a, tiers, Value::Null))
        .unwrap();
    let models = json!([
        { "model": "z-ai/glm-5.4", "oneM": true },
        { "model": "deepseek/deepseek-v4.1-flash-1214", "oneM": true }
    ]);
    // Tiers of its own: an aggregated id must not be mapped through them.
    let own = json!({ "ANTHROPIC_MODEL": "wrong", "ANTHROPIC_DEFAULT_SONNET_MODEL": "wrong" });
    db.save_provider("claude", &provider("prov-b", &url_b, own, models))
        .unwrap();
    // The direct pointer is the other provider: stack mode follows the route.
    db.set_current_provider("claude", "prov-b").unwrap();
    let state = json!({ "version": 1, "apps": { "claude": {
        "mode": "proxy", "attached": true, "proxy_route": "prov-a",
        "stack": { "enabled": true, "members": ["prov-a", "prov-b"],
                   "keys": { "a": "prov-a", "b": "prov-b", "gone": "deleted" } }
    }}});
    std::fs::write(config.join("live-state.json"), state.to_string()).unwrap();

    let service = ProxyService::new(db.clone());
    let mut proxy_config = service.get_config().await.unwrap();
    proxy_config.listen_port = 0;
    let info = service
        .start_with_runtime_config(proxy_config)
        .await
        .unwrap();
    let base = format!("http://127.0.0.1:{}", info.port);
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let ask = |model: &str, stream: bool| {
        let body = json!({ "model": model, "max_tokens": 8, "stream": stream,
                           "messages": [{ "role": "user", "content": "hi" }] });
        client
            .post(format!("{base}/v1/messages"))
            .json(&body)
            .send()
    };
    let take = |seen: &Seen| std::mem::take(&mut *seen.lock().unwrap());
    let to = |model: &str, id: &str| vec![(model.to_string(), format!("Bearer sk-{id}"))];

    for stream in [false, true] {
        for (id, upstream_model) in [
            ("ccs-claude-b--z-ai/glm-5.4[1m]", "z-ai/glm-5.4"),
            (
                "ccs-claude-b--deepseek/deepseek-v4.1-flash-1214[1m]",
                "deepseek/deepseek-v4.1-flash-1214",
            ),
        ] {
            let response = ask(id, stream).await.unwrap();
            assert_eq!(response.status(), 200, "{id}");
            // The client sees the id it asked for.
            assert!(response.text().await.unwrap().contains(id), "{id}");
            assert_eq!(take(&seen_b), to(upstream_model, "prov-b"), "{id}");
            assert!(take(&seen_a).is_empty(), "{id}");
        }
        for (id, upstream_model) in [
            ("claude-sonnet-5", "claude-sonnet-5-6"),
            ("claude-haiku-4-5", "claude-haiku-5-5"),
            ("claude-opus-5", "claude-opus-5-6"),
            ("claude-fable-5", "claude-fable-5-2"),
            ("ccs-claude-a--claude-opus-5-6", "claude-opus-5-6"),
        ] {
            let response = ask(id, stream).await.unwrap();
            assert_eq!(response.status(), 200, "{id}");
            response.bytes().await.unwrap();
            assert_eq!(take(&seen_a), to(upstream_model, "prov-a"), "{id}");
            assert!(take(&seen_b).is_empty(), "{id}");
        }
        for id in ["ccs-claude-nobody--m", "ccs-claude-gone--m", "ccs-claude-b"] {
            let response = ask(id, stream).await.unwrap();
            assert_eq!(response.status(), 400, "{id}");
            let body: Value = response.json().await.unwrap();
            assert_eq!(body["type"], "error", "{id}");
            assert_eq!(body["error"]["type"], "invalid_request_error", "{id}");
            assert!(take(&seen_a).is_empty() && take(&seen_b).is_empty(), "{id}");
        }
    }

    let listed: Value = client
        .get(format!("{base}/v1/models?limit=1000"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let ids: Vec<&str> = listed["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|model| model["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids.len(), 6, "{ids:?}");
    assert!(ids.contains(&"ccs-claude-b--z-ai/glm-5.4[1m]"), "{ids:?}");
    // Codex asks without the Anthropic markers and still gets its own catalog.
    let codex: Value = client
        .get(format!("{base}/v1/models?client_version=1"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(codex.get("models").is_some());

    // A stacked request does not move the direct pointer.
    assert_eq!(
        db.get_current_provider("claude").unwrap().as_deref(),
        Some("prov-b")
    );

    // A route provider that is gone is an error: never the direct provider instead.
    let missing = state
        .to_string()
        .replace("\"proxy_route\":\"prov-a\"", "\"proxy_route\":\"nobody\"");
    assert!(missing.contains("nobody"));
    std::fs::write(config.join("live-state.json"), missing).unwrap();
    let response = ask("claude-sonnet-5", false).await.unwrap();
    assert!(!response.status().is_success());
    assert!(take(&seen_a).is_empty() && take(&seen_b).is_empty());
    service.stop().await.unwrap();
}
