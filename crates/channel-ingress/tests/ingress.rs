//! End-to-end tests for `channel-ingress`: a real axum ingress server forwarding to real mock upstream servers over
//! HTTP. Covers routing, unknown/disabled bindings, body cap, rate limits, dedupe, header forwarding, the optional
//! IP allow-list and every upstream response mapping.
use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::State as AxState;
use axum::http::header::{HeaderName, HeaderValue};
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::Response;
use channel_ingress::cidr::TrustedCidrs;
use channel_ingress::config::{Config, LogFormat};
use channel_ingress::limits::RateConfig;
use channel_ingress::routes::{FileRouteRegistry, Product, Route, RouteTable};
use channel_ingress::{AppState, router};

const BIND_A: &str = "6f1c2a3b-4d5e-4f60-8a7b-9c0d1e2f3a4b";
const BIND_B: &str = "00000000-0000-4000-8000-000000000001";
const UNKNOWN: &str = "00000000-0000-4000-8000-0000000000ff";

#[derive(Clone, Debug)]
struct Captured {
    method: String,
    path: String,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

impl Captured {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).map(String::as_str)
    }
}

#[derive(Clone)]
struct MockReply {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl MockReply {
    fn new(status: u16) -> Self {
        Self {
            status,
            headers: Vec::new(),
            body: Vec::new(),
        }
    }
    fn json(status: u16, body: &str) -> Self {
        Self::new(status)
            .header("content-type", "application/json")
            .body(body)
    }
    fn header(mut self, k: &str, v: &str) -> Self {
        self.headers.push((k.to_string(), v.to_string()));
        self
    }
    fn body(mut self, b: &str) -> Self {
        self.body = b.as_bytes().to_vec();
        self
    }
}

type Responder = Arc<dyn Fn(&Captured, usize) -> MockReply + Send + Sync>;

#[derive(Clone)]
struct MockState {
    responder: Responder,
    captured: Arc<Mutex<Vec<Captured>>>,
}

async fn mock_handler(
    AxState(st): AxState<MockState>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let mut map = HashMap::new();
    for (name, value) in headers.iter() {
        let entry = map
            .entry(name.as_str().to_string())
            .or_insert_with(String::new);
        if !entry.is_empty() {
            entry.push(',');
        }
        entry.push_str(value.to_str().unwrap_or_default());
    }
    let captured = Captured {
        method: method.to_string(),
        path: uri.path().to_string(),
        headers: map,
        body: body.to_vec(),
    };
    let idx = {
        let mut g = st.captured.lock().unwrap();
        g.push(captured.clone());
        g.len() - 1
    };
    let reply = (st.responder)(&captured, idx);
    let mut builder = Response::builder().status(StatusCode::from_u16(reply.status).unwrap());
    for (k, v) in reply.headers {
        if let Ok(name) = HeaderName::from_bytes(k.as_bytes())
            && let Ok(val) = HeaderValue::from_str(&v)
        {
            builder = builder.header(name, val);
        }
    }
    builder.body(Body::from(reply.body)).unwrap()
}

async fn spawn_upstream(
    responder: impl Fn(&Captured, usize) -> MockReply + Send + Sync + 'static,
) -> (String, Arc<Mutex<Vec<Captured>>>) {
    let captured = Arc::new(Mutex::new(Vec::new()));
    let state = MockState {
        responder: Arc::new(responder),
        captured: captured.clone(),
    };
    let app = Router::<MockState>::new()
        .fallback(mock_handler)
        .with_state(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (format!("http://{addr}"), captured)
}

async fn spawn_ingress(st: AppState) -> String {
    let app = router(st);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await;
    });
    format!("http://{addr}")
}

fn generous() -> RateConfig {
    RateConfig {
        ip_burst: 10_000,
        ip_per_sec: 10_000.0,
        binding_burst: 10_000,
        binding_per_sec: 10_000.0,
    }
}

fn cfg(rate: RateConfig, trusted: TrustedCidrs) -> Config {
    Config {
        bind: "127.0.0.1:0".into(),
        routes_file: PathBuf::from("/unused"),
        routes_reload: None,
        trusted_cidrs: trusted,
        rate,
        dedupe_ttl: Duration::from_secs(3600),
        dedupe_max: 10_000,
        upstream_timeout: Duration::from_secs(5),
        log_format: LogFormat::Json,
    }
}

fn route(id: &str, product: Product, base: &str) -> Route {
    Route {
        binding_id: id.into(),
        kind: "telegram".into(),
        product,
        target_url: base.into(),
        enabled: true,
    }
}

fn state(routes: Vec<Route>, rate: RateConfig, trusted: TrustedCidrs) -> AppState {
    let table = RouteTable::from_routes(routes).unwrap();
    AppState::with_table(table, &cfg(rate, trusted)).unwrap()
}

fn client() -> reqwest::Client {
    reqwest::Client::builder().no_proxy().build().unwrap()
}

fn update(id: i64) -> String {
    serde_json::json!({
        "update_id": id,
        "message": {
            "message_id": 1,
            "date": 1,
            "chat": {"id": 42, "type": "private"},
            "from": {"id": 42, "is_bot": false, "first_name": "Ada"},
            "text": "hi"
        }
    })
    .to_string()
}

async fn post_update(
    client: &reqwest::Client,
    base: &str,
    binding: &str,
    body: &str,
) -> reqwest::Response {
    client
        .post(format!("{base}/api/telegram/webhook/{binding}"))
        .header("content-type", "application/json")
        .header("x-telegram-bot-api-secret-token", "test-secret")
        .body(body.to_string())
        .send()
        .await
        .unwrap()
}

async fn post_update_ip(
    client: &reqwest::Client,
    base: &str,
    binding: &str,
    body: &str,
    ip: &str,
) -> reqwest::Response {
    client
        .post(format!("{base}/api/telegram/webhook/{binding}"))
        .header("content-type", "application/json")
        .header("x-telegram-bot-api-secret-token", "test-secret")
        .header("cf-connecting-ip", ip)
        .body(body.to_string())
        .send()
        .await
        .unwrap()
}

#[tokio::test]
async fn healthz_and_readyz_answer_without_exposing_bindings() {
    let base = spawn_ingress(state(
        vec![route(BIND_A, Product::Agent, "http://127.0.0.1:1")],
        generous(),
        TrustedCidrs::default(),
    ))
    .await;
    let c = client();
    let r = c.get(format!("{base}/healthz")).send().await.unwrap();
    assert_eq!(r.status(), 200);
    assert_eq!(r.json::<serde_json::Value>().await.unwrap()["status"], "ok");
    let r = c.get(format!("{base}/readyz")).send().await.unwrap();
    assert_eq!(r.status(), 200);
    let body = r.text().await.unwrap();
    assert!(body.contains(r#""status":"ready""#), "{body}");
    assert!(body.contains(r#""routes":1"#), "{body}");
    assert!(
        !body.contains(BIND_A),
        "readiness must not list binding ids: {body}"
    );
}

#[tokio::test]
async fn unknown_and_disabled_bindings_are_uniform_200_noops() {
    let (up, cap) =
        spawn_upstream(|_, _| MockReply::json(200, r#"{"ok":true,"from":"upstream"}"#)).await;
    let mut disabled = route(BIND_B, Product::Agent, &up);
    disabled.enabled = false;
    let base = spawn_ingress(state(
        vec![route(BIND_A, Product::Agent, &up), disabled],
        generous(),
        TrustedCidrs::default(),
    ))
    .await;
    let c = client();

    let r = post_update(&c, &base, UNKNOWN, &update(1)).await;
    assert_eq!(r.status(), 200);
    assert_eq!(
        r.json::<serde_json::Value>().await.unwrap(),
        serde_json::json!({"ok": true})
    );

    let r = post_update(&c, &base, BIND_B, &update(2)).await;
    assert_eq!(r.status(), 200);
    assert_eq!(
        r.json::<serde_json::Value>().await.unwrap(),
        serde_json::json!({"ok": true})
    );
    assert_eq!(
        cap.lock().unwrap().len(),
        0,
        "nothing delivered for unknown or disabled"
    );

    let r = post_update(&c, &base, BIND_A, &update(3)).await;
    assert_eq!(r.status(), 200);
    assert_eq!(
        r.json::<serde_json::Value>().await.unwrap()["from"],
        "upstream"
    );
    assert_eq!(cap.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn forwards_to_each_products_inbound_path_with_secret_and_x_headers() {
    let c = client();
    for (product, expected_path) in [
        (
            Product::Agent,
            format!("/api/channels/telegram/webhook/{BIND_A}"),
        ),
        (Product::Conveyor, format!("/api/channels/{BIND_A}/inbound")),
        (Product::Carebus, "/api/telegram/webhook".to_string()),
    ] {
        let (up, cap) = spawn_upstream(|_, _| MockReply::json(200, r#"{"relayed":true}"#)).await;
        // a trailing slash on target_url is tolerated
        let base = spawn_ingress(state(
            vec![route(BIND_A, product, &format!("{up}/"))],
            generous(),
            TrustedCidrs::default(),
        ))
        .await;
        let body = update(11);
        let r = c
            .post(format!("{base}/api/telegram/webhook/{BIND_A}"))
            .header("content-type", "application/json")
            .header("x-telegram-bot-api-secret-token", "test-secret")
            .header("x-second-auth", "two")
            .header("x-forwarded-for", "203.0.113.7, 10.0.0.1")
            .header("x-real-ip", "203.0.113.8")
            .header("cf-connecting-ip", "198.51.100.9")
            .header("true-client-ip", "203.0.113.6")
            .header("forwarded", "for=203.0.113.5")
            .header("authorization", "Bearer dropped")
            .body(body.clone())
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 200, "{product:?}");
        assert_eq!(
            r.json::<serde_json::Value>().await.unwrap()["relayed"],
            true
        );
        let reqs = cap.lock().unwrap();
        assert_eq!(reqs.len(), 1, "{product:?}");
        let got = &reqs[0];
        assert_eq!(got.method, "POST");
        assert_eq!(got.path, expected_path, "{product:?}");
        assert_eq!(got.header("content-type"), Some("application/json"));
        assert_eq!(
            got.header("x-telegram-bot-api-secret-token"),
            Some("test-secret")
        );
        assert_eq!(got.header("x-second-auth"), Some("two"));
        for spoofed in [
            "cf-connecting-ip",
            "x-real-ip",
            "x-forwarded-for",
            "true-client-ip",
            "forwarded",
        ] {
            assert!(
                got.header(spoofed).is_none(),
                "{product:?}: spoofed client-IP header {spoofed} must not reach the product"
            );
        }
        assert!(
            got.header("authorization").is_none(),
            "non-X auth headers are not forwarded"
        );
        assert_eq!(got.body, body.as_bytes());
    }
}

#[tokio::test]
async fn unsupported_kind_is_404_and_not_forwarded() {
    let (up, cap) = spawn_upstream(|_, _| MockReply::json(200, "{}")).await;
    let base = spawn_ingress(state(
        vec![route(BIND_A, Product::Agent, &up)],
        generous(),
        TrustedCidrs::default(),
    ))
    .await;
    let r = client()
        .post(format!("{base}/api/slack/webhook/{BIND_A}"))
        .body(update(1))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 404);
    assert_eq!(
        r.json::<serde_json::Value>().await.unwrap()["error_code"],
        404
    );
    assert_eq!(cap.lock().unwrap().len(), 0);
}

#[tokio::test]
async fn body_over_256_kib_is_413_and_delivered_nowhere() {
    let (up, cap) = spawn_upstream(|_, _| MockReply::json(200, "{}")).await;
    let base = spawn_ingress(state(
        vec![route(BIND_A, Product::Agent, &up)],
        generous(),
        TrustedCidrs::default(),
    ))
    .await;
    let big = format!(r#"{{"update_id":5,"pad":"{}"}}"#, "a".repeat(256 * 1024));
    assert!(big.len() > 256 * 1024);
    let r = post_update(&client(), &base, BIND_A, &big).await;
    assert_eq!(r.status(), 413);
    assert_eq!(
        r.json::<serde_json::Value>().await.unwrap()["error_code"],
        413
    );
    assert_eq!(cap.lock().unwrap().len(), 0, "a 413 delivers nothing");
}

#[tokio::test]
async fn duplicate_update_id_is_200_noop_after_delivery() {
    let (up, cap) = spawn_upstream(|_, _| MockReply::json(200, r#"{"ok":true}"#)).await;
    let base = spawn_ingress(state(
        vec![route(BIND_A, Product::Agent, &up)],
        generous(),
        TrustedCidrs::default(),
    ))
    .await;
    let c = client();
    let first = update(7);
    let r = post_update(&c, &base, BIND_A, &first).await;
    assert_eq!(r.status(), 200);
    assert_eq!(cap.lock().unwrap().len(), 1);
    let r = post_update(&c, &base, BIND_A, &first).await;
    assert_eq!(r.status(), 200);
    assert_eq!(
        r.json::<serde_json::Value>().await.unwrap(),
        serde_json::json!({"ok": true})
    );
    assert_eq!(cap.lock().unwrap().len(), 1, "duplicate is not forwarded");
    let r = post_update(&c, &base, BIND_A, &update(8)).await;
    assert_eq!(r.status(), 200);
    assert_eq!(cap.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn failed_delivery_is_not_deduped_so_telegrams_retry_is_forwarded() {
    let calls = Arc::new(AtomicUsize::new(0));
    let c2 = calls.clone();
    let (up, cap) = spawn_upstream(move |_, _| {
        if c2.fetch_add(1, Ordering::SeqCst) == 0 {
            MockReply::json(503, r#"{"error":{"code":"unavailable"}}"#).header("retry-after", "3")
        } else {
            MockReply::json(200, r#"{"ok":true}"#)
        }
    })
    .await;
    let base = spawn_ingress(state(
        vec![route(BIND_A, Product::Agent, &up)],
        generous(),
        TrustedCidrs::default(),
    ))
    .await;
    let c = client();
    let body = update(9);

    let r = post_update(&c, &base, BIND_A, &body).await;
    assert_eq!(r.status(), 503);
    assert_eq!(r.headers().get("retry-after").unwrap(), "3");
    assert_eq!(
        r.json::<serde_json::Value>().await.unwrap()["parameters"]["retry_after"],
        3
    );
    assert_eq!(cap.lock().unwrap().len(), 1);

    // the same update arrives again (Telegram retry): forwarded, succeeds, and is then remembered
    let r = post_update(&c, &base, BIND_A, &body).await;
    assert_eq!(r.status(), 200);
    assert_eq!(cap.lock().unwrap().len(), 2);

    let r = post_update(&c, &base, BIND_A, &body).await;
    assert_eq!(r.status(), 200);
    assert_eq!(
        r.json::<serde_json::Value>().await.unwrap(),
        serde_json::json!({"ok": true})
    );
    assert_eq!(
        cap.lock().unwrap().len(),
        2,
        "a delivered update is deduplicated"
    );
}

#[tokio::test]
async fn upstream_auth_failure_maps_to_401_never_200() {
    for upstream_status in [401u16, 403u16] {
        let (up, cap) = spawn_upstream(move |_, _| {
            MockReply::json(upstream_status, r#"{"error":{"code":"bad_secret_token"}}"#)
        })
        .await;
        let base = spawn_ingress(state(
            vec![route(BIND_A, Product::Agent, &up)],
            generous(),
            TrustedCidrs::default(),
        ))
        .await;
        let r = post_update(&client(), &base, BIND_A, &update(1)).await;
        assert_eq!(r.status(), 401, "upstream {upstream_status}");
        let body = r.json::<serde_json::Value>().await.unwrap();
        assert_eq!(body["error_code"], 401);
        assert_eq!(body["ok"], false);
        assert_eq!(cap.lock().unwrap().len(), 1);
    }
}

async fn map_case(reply: MockReply) -> (u16, Option<String>, serde_json::Value) {
    let (up, _cap) = spawn_upstream(move |_, _| reply.clone()).await;
    let base = spawn_ingress(state(
        vec![route(BIND_A, Product::Agent, &up)],
        generous(),
        TrustedCidrs::default(),
    ))
    .await;
    let r = post_update(&client(), &base, BIND_A, &update(1)).await;
    let status = r.status().as_u16();
    let retry = r
        .headers()
        .get("retry-after")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let body = r
        .json::<serde_json::Value>()
        .await
        .unwrap_or(serde_json::Value::Null);
    (status, retry, body)
}

#[tokio::test]
async fn upstream_error_mapping_relays_retry_after_and_never_acks_200() {
    // 2xx is relayed with its status and body
    let (s, _, b) = map_case(MockReply::json(202, r#"{"accepted":true}"#)).await;
    assert_eq!((s, b["accepted"].as_bool()), (202, Some(true)));

    // 429 relays the Retry-After header
    let (s, retry, b) = map_case(
        MockReply::json(429, r#"{"error":{"code":"rate_limited"}}"#).header("retry-after", "7"),
    )
    .await;
    assert_eq!((s, retry.as_deref()), (429, Some("7")));
    assert_eq!(b["parameters"]["retry_after"], 7);

    // 429 without a header takes the JSON retry_after
    let (s, retry, b) =
        map_case(MockReply::json(429, r#"{"parameters":{"retry_after":11}}"#)).await;
    assert_eq!((s, retry.as_deref()), (429, Some("11")));
    assert_eq!(b["parameters"]["retry_after"], 11);

    // 503 relays the header; without one it defaults to 5
    let (s, retry, b) = map_case(
        MockReply::json(503, r#"{"error":{"code":"unavailable"}}"#).header("retry-after", "9"),
    )
    .await;
    assert_eq!((s, retry.as_deref()), (503, Some("9")));
    assert_eq!(b["parameters"]["retry_after"], 9);
    let (s, retry, b) = map_case(MockReply::json(503, r#"{"error":{"code":"unavailable"}}"#)).await;
    assert_eq!((s, retry.as_deref()), (503, Some("5")));
    assert_eq!(b["parameters"]["retry_after"], 5);

    // any other 5xx becomes 503 (Telegram retries)
    let (s, retry, b) = map_case(MockReply::json(500, r#"{"error":"boom"}"#)).await;
    assert_eq!((s, retry.as_deref()), (503, Some("5")));
    assert_eq!(b["error_code"], 503);

    // another 4xx is relayed unchanged (still never 200)
    let (s, _, b) = map_case(MockReply::json(
        404,
        r#"{"error":{"code":"channel_not_configured"}}"#,
    ))
    .await;
    assert_eq!(s, 404);
    assert_eq!(b["error"]["code"], "channel_not_configured");
}

#[tokio::test]
async fn unreachable_upstream_is_503_with_retry_after() {
    // a listener that was bound and dropped leaves a closed loopback port
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let dead = listener.local_addr().unwrap();
    drop(listener);
    let base = spawn_ingress(state(
        vec![route(BIND_A, Product::Agent, &format!("http://{dead}"))],
        generous(),
        TrustedCidrs::default(),
    ))
    .await;
    let r = post_update(&client(), &base, BIND_A, &update(1)).await;
    assert_eq!(r.status(), 503);
    assert_eq!(r.headers().get("retry-after").unwrap(), "5");
    assert_eq!(
        r.json::<serde_json::Value>().await.unwrap()["parameters"]["retry_after"],
        5
    );
}

#[tokio::test]
async fn per_binding_rate_limit_returns_429_with_retry_after() {
    let (up, cap) = spawn_upstream(|_, _| MockReply::json(200, r#"{"ok":true}"#)).await;
    let rate = RateConfig {
        ip_burst: 10_000,
        ip_per_sec: 10_000.0,
        binding_burst: 2,
        binding_per_sec: 0.0001,
    };
    let base = spawn_ingress(state(
        vec![route(BIND_A, Product::Agent, &up)],
        rate,
        TrustedCidrs::default(),
    ))
    .await;
    let c = client();
    assert_eq!(
        post_update(&c, &base, BIND_A, &update(1)).await.status(),
        200
    );
    assert_eq!(
        post_update(&c, &base, BIND_A, &update(2)).await.status(),
        200
    );
    let r = post_update(&c, &base, BIND_A, &update(3)).await;
    assert_eq!(r.status(), 429);
    let retry_hdr = r
        .headers()
        .get("retry-after")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    let b = r.json::<serde_json::Value>().await.unwrap();
    assert_eq!(b["error_code"], 429);
    let n = b["parameters"]["retry_after"].as_u64().unwrap();
    assert!(n >= 1, "retry_after must be a positive whole second: {b}");
    assert_eq!(retry_hdr, n.to_string());
    assert_eq!(
        cap.lock().unwrap().len(),
        2,
        "the rate-limited request is not forwarded"
    );
}

#[tokio::test]
async fn per_ip_rate_limit_spans_bindings() {
    let (up, cap) = spawn_upstream(|_, _| MockReply::json(200, r#"{"ok":true}"#)).await;
    let rate = RateConfig {
        ip_burst: 2,
        ip_per_sec: 0.0001,
        binding_burst: 10_000,
        binding_per_sec: 10_000.0,
    };
    let base = spawn_ingress(state(
        vec![
            route(BIND_A, Product::Agent, &up),
            route(BIND_B, Product::Agent, &up),
        ],
        rate,
        TrustedCidrs::default(),
    ))
    .await;
    let c = client();
    assert_eq!(
        post_update_ip(&c, &base, BIND_A, &update(1), "203.0.113.7")
            .await
            .status(),
        200
    );
    assert_eq!(
        post_update_ip(&c, &base, BIND_A, &update(2), "203.0.113.7")
            .await
            .status(),
        200
    );
    let r = post_update_ip(&c, &base, BIND_B, &update(3), "203.0.113.7").await;
    assert_eq!(r.status(), 429, "the same IP is limited across bindings");
    assert_eq!(
        r.json::<serde_json::Value>().await.unwrap()["error_code"],
        429
    );
    assert_eq!(
        post_update_ip(&c, &base, BIND_B, &update(4), "203.0.113.8")
            .await
            .status(),
        200,
        "another IP has its own bucket"
    );
    assert_eq!(cap.lock().unwrap().len(), 3);
}

#[tokio::test]
async fn trusted_cidrs_allow_list_is_enforced_only_when_configured() {
    let (up, cap) = spawn_upstream(|_, _| MockReply::json(200, r#"{"ok":true}"#)).await;
    let trusted = TrustedCidrs::parse("203.0.113.0/24").unwrap();
    let base = spawn_ingress(state(
        vec![route(BIND_A, Product::Agent, &up)],
        generous(),
        trusted.clone(),
    ))
    .await;
    let c = client();

    let r = post_update_ip(&c, &base, BIND_A, &update(1), "203.0.113.9").await;
    assert_eq!(r.status(), 200);
    assert_eq!(cap.lock().unwrap().len(), 1);

    let r = post_update_ip(&c, &base, BIND_A, &update(2), "198.51.100.2").await;
    assert_eq!(r.status(), 403);
    assert_eq!(
        cap.lock().unwrap().len(),
        1,
        "a refused IP is not forwarded"
    );

    // no CF header: the socket peer (127.0.0.1) is not in the allow-list
    let r = post_update(&c, &base, BIND_A, &update(3)).await;
    assert_eq!(r.status(), 403);
    assert_eq!(cap.lock().unwrap().len(), 1);

    // X-Forwarded-For / X-Real-IP cannot spoof the allow-list: only CF-Connecting-IP from a trusted peer counts
    let r = c
        .post(format!("{base}/api/telegram/webhook/{BIND_A}"))
        .header("content-type", "application/json")
        .header("x-telegram-bot-api-secret-token", "test-secret")
        .header("x-forwarded-for", "203.0.113.9")
        .header("x-real-ip", "203.0.113.9")
        .body(update(4))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 403);
    assert_eq!(
        cap.lock().unwrap().len(),
        1,
        "spoofed X-Forwarded-For / X-Real-IP is not forwarded"
    );

    // empty allow-list (default): off, the peer is accepted
    let base = spawn_ingress(state(
        vec![route(BIND_A, Product::Agent, &up)],
        generous(),
        TrustedCidrs::default(),
    ))
    .await;
    let r = post_update(&c, &base, BIND_A, &update(4)).await;
    assert_eq!(r.status(), 200);
    assert_eq!(cap.lock().unwrap().len(), 2);
}

fn temp_routes_path() -> PathBuf {
    use std::time::{SystemTime, UNIX_EPOCH};
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    std::env::temp_dir().join(format!(
        "channel-ingress-it-{}-{nanos}.json",
        std::process::id()
    ))
}

#[tokio::test]
async fn file_backed_registry_serves_a_reloaded_route_table() {
    let (up, cap) = spawn_upstream(|_, _| MockReply::json(200, r#"{"ok":true}"#)).await;
    let path = temp_routes_path();
    let write = |id: &str| {
        serde_json::json!({"routes": [{
            "binding_id": id, "kind": "telegram", "product": "agent", "target_url": up.clone()
        }]})
        .to_string()
    };
    std::fs::write(&path, write(BIND_A)).unwrap();
    let registry = Arc::new(FileRouteRegistry::load(&path).unwrap());
    let st = AppState::new(registry.clone(), &cfg(generous(), TrustedCidrs::default())).unwrap();
    let base = spawn_ingress(st).await;
    let c = client();

    assert_eq!(
        post_update(&c, &base, BIND_A, &update(1)).await.status(),
        200
    );
    assert_eq!(cap.lock().unwrap().len(), 1);

    std::fs::write(&path, write(BIND_B)).unwrap();
    assert!(registry.reload().unwrap());
    assert_eq!(
        post_update(&c, &base, BIND_B, &update(2)).await.status(),
        200
    );
    assert_eq!(cap.lock().unwrap().len(), 2);
    let r = post_update(&c, &base, BIND_A, &update(3)).await;
    assert_eq!(r.status(), 200);
    assert_eq!(
        r.json::<serde_json::Value>().await.unwrap(),
        serde_json::json!({"ok": true}),
        "the removed binding is a no-op again"
    );
    assert_eq!(cap.lock().unwrap().len(), 2);

    let _ = std::fs::remove_file(&path);
}
