use super::*;
use serde_json::json;

fn handshake(name: &str) -> SessionState {
    SessionState::new(
        serde_json::from_value(json!({
            "protocolVersion":"2025-03-26",
            "clientInfo":{"name":name, "version":"1"},
            "capabilities":{}
        }))
        .unwrap(),
    )
}

fn row(store: &Recovery, id: &str) -> usize {
    let payload = json!({"content":[{"type":"text","text":"{\"result\":[1]}"}]}).to_string();
    store.dedup.process(Some(id), "tool|repo", &payload).1
}

fn recovery(max_saved: usize) -> Arc<Recovery> {
    Recovery::new(
        SessionSettings {
            max_saved,
            idle_sec: 1,
            retention_sec: 30,
            ..Default::default()
        },
        Arc::new(SessionDedup::new(true)),
        Arc::default(),
    )
    .unwrap()
}

#[tokio::test]
async fn delete_revokes_recovery_and_prevents_late_history_writes() {
    let s = recovery(3);
    for id in ["A", "B"] {
        s.store(id, &handshake(id)).await.unwrap();
        assert_eq!(row(&s, id), 0);
    }
    assert_eq!(s.dedup.stats().0, 2);
    s.delete("A").await.unwrap();
    s.delete("A").await.unwrap();
    assert!(s.load("A").await.unwrap().is_none());
    assert_eq!(row(&s, "A"), 0);
    assert_eq!(row(&s, "A"), 0);
    assert_eq!(s.dedup.stats().0, 1);
    assert_eq!(row(&s, "B"), 1);
    assert_eq!(s.dedup.reset_all(), 1);
    assert!(s.load("B").await.unwrap().is_some());
    assert_eq!(row(&s, "B"), 0);
    assert_eq!(row(&s, "B"), 1);
}

#[tokio::test]
async fn restored_handshake_preserves_parameters_and_history() {
    let s = recovery(2);
    let params = handshake("client");
    s.store("a", &params).await.unwrap();
    assert_eq!(row(&s, "a"), 0);
    let restored = s.load("a").await.unwrap().unwrap();
    assert_eq!(
        serde_json::to_value(restored).unwrap(),
        serde_json::to_value(params).unwrap()
    );
    assert_eq!(row(&s, "a"), 1);
    assert!(s.load("unknown").await.unwrap().is_none());
    s.delete("a").await.unwrap();
    assert_eq!(s.stats()["bytes"], 0);
}

#[tokio::test]
async fn restored_session_keeps_update_reminder_until_handshake_is_dropped() {
    use crate::daemon_core::ipc::UpdateStatus;
    let s = recovery(1);
    let release = UpdateStatus::Available {
        checked_at: "now".into(),
        latest_version: "999.0.0".into(),
        release_url: String::new(),
        index_data_version: None,
        raises_index_data_version: None,
    };
    s.notices.observe_for(Some(&release), "1.0.0", 1);
    let notice = s.notices.pending().unwrap();
    let now = std::time::Instant::now();
    s.store("a", &handshake("a")).await.unwrap();
    assert!(s.notices.claim(Some("a"), &notice, now));
    // A cold worker restored from the saved handshake is the same session.
    assert!(s.load("a").await.unwrap().is_some());
    assert!(!s.notices.is_due(Some("a"), &notice, now));
    // Eviction drops the record together with the handshake.
    s.store("b", &handshake("b")).await.unwrap();
    assert!(s.notices.is_due(Some("a"), &notice, now));
    assert!(s.notices.claim(Some("b"), &notice, now));
    s.delete("b").await.unwrap();
    assert!(s.notices.is_due(Some("b"), &notice, now));
}

#[tokio::test]
async fn oldest_saved_only_is_evicted_after_activity() {
    let s = recovery(2);
    for id in ["a", "b"] {
        s.store(id, &handshake(id)).await.unwrap();
        row(&s, id);
    }
    s.touch("a");
    s.store("c", &handshake("c")).await.unwrap();
    assert_eq!(s.stats()["evicted"], 1);
    assert_eq!(s.stats()["saved"], 2);
    assert!(s.load("b").await.unwrap().is_none());
    assert_eq!(row(&s, "a"), 1);
    assert_eq!(row(&s, "b"), 0);
    assert_eq!(s.dedup.stats().0, 1);
}

#[tokio::test]
async fn expiration_is_sliding_and_checked_even_between_sweeps() {
    let s = recovery(3);
    for id in ["stale", "used"] {
        s.store(id, &handshake(id)).await.unwrap();
        row(&s, id);
    }
    // Shift both records back just short of expiry, then refresh only one.
    for e in s.lock().entries.values_mut() {
        e.last_used -= s.retention - Duration::from_secs(1);
    }
    s.touch("used");
    s.lock().entries.get_mut("stale").unwrap().last_used -= Duration::from_secs(2);
    assert!(s.load("stale").await.unwrap().is_none());
    assert!(s.load("used").await.unwrap().is_some());
    assert_eq!(row(&s, "used"), 1);
    assert_eq!(s.dedup.stats().0, 1);
    assert_eq!(s.stats()["expired"], 1);
}

#[tokio::test]
async fn cleanup_drops_expired_records_without_a_request() {
    let s = recovery(2);
    s.store("id", &handshake("abc")).await.unwrap();
    row(&s, "id");
    s.lock().entries.get_mut("id").unwrap().last_used -= s.retention;
    s.start_cleanup(1);
    tokio::time::timeout(Duration::from_secs(5), async {
        while s.stats()["saved"] != 0 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(s.dedup.stats().0, 0);
    assert_eq!(s.stats()["bytes"], 0);
}

#[tokio::test]
async fn oversized_init_never_displaces_valid_handshake() {
    let s = recovery(1);
    s.store("ok", &handshake("ok")).await.unwrap();
    s.store("huge", &handshake(&"x".repeat(MAX_HANDSHAKE)))
        .await
        .unwrap();
    assert!(s.load("ok").await.unwrap().is_some());
    assert!(s.load("huge").await.unwrap().is_none());
    assert_eq!(s.stats()["oversized"], 1);
    assert_eq!(s.stats()["evicted"], 0);
}

#[test]
fn config_defaults_and_validation() {
    use crate::daemon_core::config::McpSection;
    let c: McpSection = toml::from_str("[sessions]\nidle_sec=10").unwrap();
    assert_eq!(c.sessions.idle_sec, 10);
    assert_eq!(c.sessions.retention_sec, 604800);
    assert_eq!(c.sessions.cleanup_sec, 900);
    assert_eq!(c.sessions.max_saved, 1_000);
    for settings in [
        "idle_sec=0",
        "retention_sec=10",
        "cleanup_sec=0",
        "max_saved=0",
    ] {
        let c: SessionSettings = toml::from_str(settings).unwrap();
        assert!(Recovery::new(c, Arc::new(SessionDedup::new(false)), Arc::default()).is_err());
    }
}

// Exercise the pinned rmcp transport, including the first actual request
// after the old worker has gone. This needs no daemon or index.
#[tokio::test]
async fn http_restores_cold_session_once_then_honors_delete() {
    use rmcp::transport::streamable_http_server::{
        session::local::LocalSessionManager, StreamableHttpServerConfig, StreamableHttpService,
    };
    #[derive(Clone)]
    struct Probe;
    impl rmcp::ServerHandler for Probe {}

    let store = recovery(5);
    let mut manager = LocalSessionManager::default();
    manager.session_config.keep_alive = Some(Duration::from_secs(1));
    let manager = Arc::new(manager);
    let mut config = StreamableHttpServerConfig::default();
    config.session_store = Some(store.clone());
    let service = StreamableHttpService::new(|| Ok(Probe), manager.clone(), config);
    let app = axum::Router::new()
        .nest_service("/mcp", service)
        .route_layer(axum::middleware::from_fn_with_state(store.clone(), track));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/mcp", listener.local_addr().unwrap());
    let handle = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(6))
        .build()
        .unwrap();
    let post = |msg: serde_json::Value| {
        client
            .post(&url)
            .header("Accept", "application/json, text/event-stream")
            .json(&msg)
    };
    let response = post(json!({
        "jsonrpc":"2.0","id":1,"method":"initialize","params":handshake("test").initialize_params
    }))
    .send()
    .await
    .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let id = response.headers()["mcp-session-id"]
        .to_str()
        .unwrap()
        .to_owned();
    assert!(response.text().await.unwrap().contains("serverInfo"));
    let notify = post(json!({"jsonrpc":"2.0","method":"notifications/initialized"}))
        .header("mcp-session-id", &id)
        .send()
        .await
        .unwrap();
    assert_eq!(notify.status(), StatusCode::ACCEPTED);
    assert_eq!(row(&store, &id), 0);
    tokio::time::timeout(Duration::from_secs(6), async {
        while !manager.sessions.read().await.is_empty() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    let ping = |i: u32| {
        post(json!({"jsonrpc":"2.0","id":i,"method":"ping"})).header("mcp-session-id", &id)
    };
    let (a, b) = tokio::join!(ping(2).send(), ping(3).send());
    for r in [a, b] {
        let r = r.unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        assert!(r.text().await.unwrap().contains("\"result\""));
    }
    assert_eq!(store.stats()["loads"], 1);
    assert_eq!(row(&store, &id), 1);
    let deleted = client
        .delete(&url)
        .header("mcp-session-id", &id)
        .send()
        .await
        .unwrap();
    assert_eq!(deleted.status(), StatusCode::ACCEPTED);
    assert_eq!(store.stats()["saved"], 0);
    assert_eq!(store.dedup.stats().0, 0);
    let refused = ping(4).send().await.unwrap();
    assert_eq!(refused.status(), StatusCode::NOT_FOUND);
    assert!(refused.text().await.unwrap().contains("initialize"));
    handle.abort();
}

#[tokio::test]
async fn byte_budget_evicts_oldest_without_exceeding_limit() {
    let store = recovery(10_000);
    let params = handshake(&"x".repeat(63 * 1024));
    for n in 0..525 {
        store.store(&n.to_string(), &params).await.unwrap();
    }
    assert!(store.lock().bytes <= MAX_BYTES);
    assert!(store.load("0").await.unwrap().is_none());
    assert!(store.load("524").await.unwrap().is_some());
    assert_eq!(store.lock().oversized, 0);
}

#[tokio::test]
async fn default_capacity_keeps_one_thousand_most_recent_sessions() {
    let store = Recovery::new(
        SessionSettings::default(),
        Arc::new(SessionDedup::new(true)),
        Arc::default(),
    )
    .unwrap();
    let params = handshake("test");
    for i in 0..1000 {
        store.store(&i.to_string(), &params).await.unwrap();
    }
    assert_eq!(store.stats()["saved"], 1000);
    store.touch("0");
    store.store("1000", &params).await.unwrap();
    assert_eq!(store.stats()["saved"], 1000);
    assert_eq!(store.stats()["evicted"], 1);
    assert!(store.load("1").await.unwrap().is_none());
    assert!(store.load("0").await.unwrap().is_some());
    assert!(store.load("1000").await.unwrap().is_some());
    for i in 0..=1000 {
        store.delete(&i.to_string()).await.unwrap();
    }
    assert_eq!(store.stats()["saved"], 0);
    assert_eq!(store.stats()["bytes"], 0);
}

#[tokio::test]
async fn delete_waits_for_the_accepted_response_body_but_not_for_other_ids() {
    use axum::{body::Body, http::Request as HttpRequest, routing::post};
    use tower::ServiceExt;
    let store = recovery(2);
    for id in ["a", "b"] {
        store.store(id, &handshake(id)).await.unwrap();
    }
    let app = axum::Router::new()
        .route(
            "/mcp",
            post(|| async { "reply" }).delete(|| async { StatusCode::ACCEPTED }),
        )
        .route_layer(axum::middleware::from_fn_with_state(store, track));
    let req = |method, id: &str| {
        HttpRequest::builder()
            .method(method)
            .uri("/mcp")
            .header("mcp-session-id", id)
            .body(Body::empty())
            .unwrap()
    };
    let response = app.clone().oneshot(req(Method::POST, "a")).await.unwrap();
    let delete = app.clone().oneshot(req(Method::DELETE, "a"));
    tokio::pin!(delete);
    assert!(tokio::time::timeout(Duration::from_millis(30), &mut delete)
        .await
        .is_err());
    let other = app.oneshot(req(Method::DELETE, "b")).await.unwrap();
    assert_eq!(other.status(), StatusCode::ACCEPTED);
    assert_eq!(
        axum::body::to_bytes(response.into_body(), 1024)
            .await
            .unwrap(),
        "reply"
    );
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(1), delete)
            .await
            .unwrap()
            .unwrap()
            .status(),
        StatusCode::ACCEPTED
    );
}
