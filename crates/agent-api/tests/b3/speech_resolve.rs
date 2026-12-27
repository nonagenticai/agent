//! B3 T4d (D101/D102): a voice turn's speech and an interaction's model resolve from the tenant's own
//! tenant-services registrations — `asr`, `tts` (crate::voice::ProviderSpeech) and `llm_small`
//! (crate::interaction::ProviderBackend). A fake gateway on 127.0.0.1 records every call; the
//! destination policy admits its loopback port through the test-only hook.
use crate::common;

use std::collections::HashMap;
use std::io::Write;
use std::sync::{Arc, Mutex, OnceLock};

use crate::common::{TestEnv, insert_user, person, send};
use agent_api::connectors::transport::Transport;
use agent_api::interaction::{
    BackendError, BackendEvent, InteractionBackend, InteractionRequest, Message, ProviderBackend,
    ProviderDeps, Role, Scope, Usage, collect,
};
use agent_api::netguard::Policy;
use agent_api::state::AppState;
use agent_api::voice::provider_clients;
use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::http::{HeaderMap, Request, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use base64::Engine as _;
use futures_util::StreamExt;
use futures_util::stream::{self, BoxStream};
use serde_json::{Value, json};
use uuid::Uuid;

const TRANSCRIPT: &str = "where is my order";
const FAKE_WAV: &[u8] = b"RIFF\x24\x00\x00\x00WAVEfmt fake";
const SSE: &str = "data: {\"choices\":[{\"delta\":{\"content\":\"Hel\"}}]}\n\n\
    data: {\"choices\":[{\"delta\":{\"content\":\"lo\"}}]}\n\n\
    data: [DONE]\n\n";

fn with_keys(vars: &mut HashMap<String, String>) {
    common::services::with_keys(vars);
}

// ---- the fake gateway -----------------------------------------------------------------------------------------------

/// One call the fake saw.
#[derive(Clone, Debug)]
struct Hit {
    path: String,
    auth: Option<String>,
    /// `X-Effective-Tenant-Id` (agent#71): only a platform-funded model ever sends it.
    effective_tenant: Option<String>,
    body: Vec<u8>,
}

#[derive(Clone, Default)]
struct Hits(Arc<Mutex<Vec<Hit>>>);

impl Hits {
    fn all(&self) -> Vec<Hit> {
        self.0.lock().unwrap().clone()
    }
    fn at(&self, suffix: &str) -> Vec<Hit> {
        self.all()
            .into_iter()
            .filter(|h| h.path.ends_with(suffix))
            .collect()
    }
}

/// Answers by path suffix, under any prefix: ASR (`/v1/audio/transcriptions`, `/audio/transcriptions`) → `{text}`,
/// TTS (`/api/tts/synthesize`, `/audio/speech`) → WAV bytes (a path under `/broken` → 500 echoing the bearer),
/// chat completions → a "Hello" stream.
async fn gateway(State(h): State<Hits>, uri: Uri, headers: HeaderMap, body: Bytes) -> Response {
    let path = uri.path().to_string();
    let auth = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let effective_tenant = headers
        .get("x-effective-tenant-id")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    h.0.lock().unwrap().push(Hit {
        path: path.clone(),
        auth: auth.clone(),
        effective_tenant,
        body: body.to_vec(),
    });
    if path.ends_with("/api/transcribe") || path.ends_with("/audio/transcriptions") {
        return axum::Json(json!({ "text": TRANSCRIPT })).into_response();
    }
    if path.ends_with("/api/tts/synthesize") || path.ends_with("/audio/speech") {
        if path.contains("/broken") {
            let echo = format!("bad request from {}", auth.unwrap_or_default());
            return (StatusCode::INTERNAL_SERVER_ERROR, echo).into_response();
        }
        return ([("content-type", "audio/wav")], FAKE_WAV.to_vec()).into_response();
    }
    if path.ends_with("/chat/completions") {
        return ([("content-type", "text/event-stream")], SSE).into_response();
    }
    StatusCode::NOT_FOUND.into_response()
}

struct Fake {
    /// `http://127.0.0.1:<port>`.
    base: String,
    hits: Hits,
}

async fn fake() -> Fake {
    let hits = Hits::default();
    let app = Router::new().fallback(gateway).with_state(hits.clone());
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    Fake {
        base: format!("http://{addr}"),
        hits,
    }
}

/// "Hel", "lo", done: the interaction backend of a voice turn when the test is about speech.
struct Hello;

impl InteractionBackend for Hello {
    fn respond(
        &self,
        _req: InteractionRequest,
    ) -> BoxStream<'static, Result<BackendEvent, BackendError>> {
        stream::iter(vec![
            Ok(BackendEvent::Delta("Hel".into())),
            Ok(BackendEvent::Delta("lo".into())),
            Ok(BackendEvent::Done {
                usage: Some(Usage {
                    input_tokens: 1,
                    output_tokens: 1,
                }),
                citations: Vec::new(),
                retry_after_s: None,
            }),
        ])
        .boxed()
    }
}

// ---- the world ------------------------------------------------------------------------------------------------------

fn loopback() -> Policy {
    Policy {
        allow_loopback: true,
        private_targets: vec![],
    }
}

/// `st` with the loopback netguard policy (the connectors used by the test route to the fake).
fn loopback_state(st: &AppState) -> AppState {
    let mut st = st.clone();
    st.connectors = Transport::new(loopback());
    st
}

/// A member of `tenant` holding `role`; its token.
async fn member(e: &TestEnv, tenant: Uuid, role: &str) -> String {
    let sub = format!("u-{}-{}", role.replace(',', "-"), Uuid::new_v4().simple());
    insert_user(&e.owner, &sub, tenant, role).await;
    person(&sub, &[])
}

fn code(b: &Value) -> &str {
    b["error"]["code"].as_str().unwrap_or("")
}

const BOUNDARY: &str = "t4d-boundary-91c2";

/// A voice turn on `job_key` with a small recording.
fn turn(job_key: &str, tok: &str) -> Request<Body> {
    let mut body = Vec::new();
    body.extend_from_slice(
        format!(
            "--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"audio\"; filename=\"rec\"\r\n\
             Content-Type: audio/webm\r\n\r\nwebm-bytes\r\n--{BOUNDARY}--\r\n"
        )
        .as_bytes(),
    );
    Request::post(format!("/api/jobs/{job_key}/voice/turns"))
        .header(
            "content-type",
            format!("multipart/form-data; boundary={BOUNDARY}"),
        )
        .header("authorization", format!("Bearer {tok}"))
        .body(Body::from(body))
        .unwrap()
}

// ---- speech ---------------------------------------------------------------------------------------------------------

#[tokio::test]
async fn asr_tts_services_resolve_for_the_tenant() {
    let fake = fake().await;
    let e = common::env_with(with_keys).await;
    let f = crate::common::design_contract::new_job(&e).await;
    let mut st = loopback_state(&e.state);
    st.interaction = Arc::new(Hello);
    let app = agent_api::router(st.clone());
    let user = member(&e, f.tenant, "tenant_user").await;
    let scope = Scope {
        tenant: f.tenant,
        job_id: f.job.job_id,
        job_key: f.job.job_key.clone(),
    };
    let asr_key = format!("sk-asr-{}", Uuid::new_v4().simple());
    let tts_key = format!("sk-tts-{}", Uuid::new_v4().simple());

    // no rows: unconfigured, no gateway call
    let err = provider_clients(&st, &scope).await.unwrap_err();
    assert_eq!(err.code(), "unconfigured");
    let (s, b) = send(&app, turn(&scope.job_key, &user)).await;
    assert_eq!(
        (s, code(&b)),
        (StatusCode::SERVICE_UNAVAILABLE, "unconfigured"),
        "{b}"
    );
    assert!(
        fake.hits.all().is_empty(),
        "no gateway call before configuration"
    );

    // register the tenant's asr + tts services
    common::services::asr(&e, f.tenant, &fake.base, "whisper", &asr_key).await;
    common::services::tts(&e, f.tenant, &fake.base, "tts-1", &tts_key).await;
    common::services::set_settings(&e, f.tenant, "tts", json!({"voice": "nova"})).await;
    let (a, t) = provider_clients(&st, &scope)
        .await
        .unwrap()
        .expect("the tenant's registered speech services resolve");
    assert_eq!(
        (
            a.kind,
            a.asr_url.as_str(),
            a.asr_model.as_str(),
            a.token.as_str()
        ),
        (
            agent_api::config::SpeechProviderKind::OpenaiCompatible,
            fake.base.as_str(),
            "whisper",
            asr_key.as_str()
        )
    );
    assert_eq!(
        (
            t.kind,
            t.tts_url.as_str(),
            t.tts_model.as_str(),
            t.tts_voice.as_str(),
            t.token.as_str()
        ),
        (
            agent_api::config::SpeechProviderKind::W2v,
            fake.base.as_str(),
            "tts-1",
            "nova",
            tts_key.as_str()
        )
    );

    let (s, b) = send(&app, turn(&scope.job_key, &user)).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b["transcript"], TRANSCRIPT);
    assert_eq!(b["reply_text"], "Hello");
    let wav = base64::engine::general_purpose::STANDARD
        .decode(b["audio_b64"].as_str().unwrap())
        .unwrap();
    assert_eq!(wav, FAKE_WAV);
    let heard = fake.hits.at("/v1/audio/transcriptions");
    assert_eq!(heard.len(), 1, "{:?}", fake.hits.all());
    assert_eq!(heard[0].auth, Some(format!("Bearer {asr_key}")));
    let spoke = fake.hits.at("/api/tts/synthesize");
    assert_eq!(spoke.len(), 1, "{:?}", fake.hits.all());
    assert_eq!(spoke[0].auth, Some(format!("Bearer {tts_key}")));
    let sent: Value = serde_json::from_slice(&spoke[0].body).unwrap();
    assert_eq!(
        (&sent["voice"], &sent["text"]),
        (&json!("nova"), &json!("Hello"))
    );

    // another tenant is not served by this tenant's rows
    let other = Scope {
        tenant: Uuid::new_v4(),
        job_id: Uuid::new_v4(),
        job_key: "other".into(),
    };
    assert_eq!(
        provider_clients(&st, &other).await.unwrap_err().code(),
        "unconfigured"
    );
}

#[tokio::test]
async fn unbound_tenant_voice_is_503_unconfigured() {
    let fake = fake().await;
    let e = common::env_with(with_keys).await;
    let f = crate::common::design_contract::new_job(&e).await;
    let mut st = loopback_state(&e.state);
    st.interaction = Arc::new(Hello);
    let app = agent_api::router(st.clone());
    let user = member(&e, f.tenant, "tenant_user").await;
    let scope = Scope {
        tenant: f.tenant,
        job_id: f.job.job_id,
        job_key: f.job.job_key.clone(),
    };

    // nothing registered
    let (s, b) = send(&app, turn(&scope.job_key, &user)).await;
    assert_eq!(
        (s, code(&b)),
        (StatusCode::SERVICE_UNAVAILABLE, "unconfigured"),
        "{b}"
    );

    // only asr registered: still unconfigured, and no gateway is called
    common::services::asr(&e, f.tenant, &fake.base, "whisper", "sk-ears-only-1").await;
    assert_eq!(
        provider_clients(&st, &scope).await.unwrap_err().code(),
        "unconfigured"
    );
    let (s, b) = send(&app, turn(&scope.job_key, &user)).await;
    assert_eq!(
        (s, code(&b)),
        (StatusCode::SERVICE_UNAVAILABLE, "unconfigured"),
        "{b}"
    );
    assert!(fake.hits.all().is_empty(), "{:?}", fake.hits.all());
}

// ---- the interaction backend ----------------------------------------------------------------------------------------

#[tokio::test]
async fn interaction_backend_resolves_qualify_service() {
    let fake = fake().await;
    let e = common::env_with(with_keys).await;
    let f = crate::common::design_contract::new_job(&e).await;
    let key = format!("sk-llm-{}", Uuid::new_v4().simple());
    let backend = ProviderBackend::new(
        &e.state.cfg,
        ProviderDeps {
            db: e.state.db.clone(),
            design: e.state.design.clone(),
            keyring: e.state.provider_keyring.clone(),
            policy: loopback(),
            minter: e.state.bundle_minter.clone(),
        },
        None,
    );
    let mine = Scope {
        tenant: f.tenant,
        job_id: f.job.job_id,
        job_key: f.job.job_key.clone(),
    };
    let ask = |s: &Scope| InteractionRequest::new(s, vec![Message::text(Role::User, "hi")]);

    // no llm_small row: unconfigured
    let r = collect(backend.respond(ask(&mine))).await;
    assert!(matches!(r, Err(BackendError::Unconfigured(_))), "{r:?}");
    assert!(fake.hits.all().is_empty());

    // register the tenant's qualify service
    common::services::llm_small(
        &e,
        f.tenant,
        &format!("{}/llm/v1", fake.base),
        "gpt-x",
        &key,
    )
    .await;
    let r = collect(backend.respond(ask(&mine))).await.unwrap();
    assert_eq!(r.text, "Hello");
    let chat = fake.hits.at("/llm/v1/chat/completions");
    assert_eq!(chat.len(), 1, "{:?}", fake.hits.all());
    assert_eq!(chat[0].auth, Some(format!("Bearer {key}")));
    assert_eq!(chat[0].effective_tenant, None, "{:?}", chat[0]);
    let body: Value = serde_json::from_slice(&chat[0].body).unwrap();
    assert_eq!(body["model"], "gpt-x");
    assert_eq!(body["stream"], true);

    // another tenant has no row
    let other = Scope {
        tenant: Uuid::new_v4(),
        job_id: Uuid::new_v4(),
        job_key: "other".into(),
    };
    let r = collect(backend.respond(ask(&other))).await;
    assert!(matches!(r, Err(BackendError::Unconfigured(_))), "{r:?}");
    assert!(fake.hits.all().len() == 1);
}

// ---- secrets --------------------------------------------------------------------------------------------------------

/// A writer the log capture appends to.
#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<u8>>>);

impl Write for Captured {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Captured {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
    }
}

/// Every `agent_api` log line of this binary, at every level (one global subscriber, installed once; see
/// tests/observability.rs for why it is global).
fn capture() -> Captured {
    static CAPTURE: OnceLock<Captured> = OnceLock::new();
    CAPTURE
        .get_or_init(|| {
            let buf = Captured::default();
            let w = buf.clone();
            let sub = tracing_subscriber::fmt()
                .with_env_filter(tracing_subscriber::EnvFilter::new("agent_api=trace"))
                .with_ansi(false)
                .with_writer(move || w.clone())
                .finish();
            tracing::subscriber::set_global_default(sub)
                .expect("the only global subscriber of this binary");
            buf
        })
        .clone()
}

#[tokio::test]
async fn speech_key_never_in_logs() {
    let logs = capture();
    let fake = fake().await;
    let e = common::env_with(with_keys).await;
    let f = crate::common::design_contract::new_job(&e).await;
    let mut st = loopback_state(&e.state);
    st.interaction = Arc::new(Hello);
    let app = agent_api::router(st.clone());
    let admin = member(&e, f.tenant, "tenant_admin").await;
    let user = member(&e, f.tenant, "tenant_user").await;
    let key = format!("sk-voice-secret-{}", Uuid::new_v4().simple());
    // TTS under /broken answers 500 echoing the bearer
    common::services::asr(&e, f.tenant, &fake.base, "kokoro", &key).await;
    common::services::tts(
        &e,
        f.tenant,
        &format!("{}/broken", fake.base),
        "kokoro",
        &key,
    )
    .await;
    common::services::set_settings(&e, f.tenant, "tts", json!({"voice": "af_heart"})).await;
    let scope = Scope {
        tenant: f.tenant,
        job_id: f.job.job_id,
        job_key: f.job.job_key.clone(),
    };

    let (s, b) = send(&app, turn(&scope.job_key, &user)).await;
    assert_eq!(
        (s, code(&b)),
        (StatusCode::BAD_GATEWAY, "voice_upstream_error"),
        "{b}"
    );
    assert!(!b.to_string().contains(&key), "{b}");
    // the key did go out, to the gateway only
    let spoke = fake.hits.at("/broken/api/tts/synthesize");
    assert_eq!(spoke.len(), 1, "{:?}", fake.hits.all());
    assert_eq!(spoke[0].auth, Some(format!("Bearer {key}")));

    // Debug of the clients, the service view, audit, ledger and snapshots never carry it
    let (a, t) = provider_clients(&st, &scope).await.unwrap().unwrap();
    for d in [format!("{a:?}"), format!("{t:?}")] {
        assert!(!d.contains(&key), "{d}");
        assert!(d.contains("[redacted]"), "{d}");
    }
    let (s, v) = send(&app, common::get("/api/services", Some(&admin))).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert!(!v.to_string().contains(&key));
    for sql in [
        "SELECT coalesce(string_agg(details::text, ' '), '') FROM audit_event WHERE tenant_id = $1",
        "SELECT coalesce(string_agg(after::text, ' '), '') FROM draft_ledger WHERE tenant_id = $1",
        "SELECT coalesce(string_agg(snap::text, ' '), '') FROM release_snapshot WHERE tenant_id = $1",
    ] {
        let all: String = sqlx::query_scalar(sql)
            .bind(f.tenant)
            .fetch_one(&e.owner)
            .await
            .unwrap();
        assert!(!all.contains(&key), "{sql}");
    }

    // the logs saw the failure (the capture works), never the key
    let text = logs.text();
    assert!(text.contains("voice_tts_status"), "the capture is live");
    assert!(!text.contains(&key), "a speech key reached a log line");
}
