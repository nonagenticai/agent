//! Job Authoring Assistant — shared wire and row types (docs/plans/job-authoring-assistant/DESIGN.md).
//!
//! These types are the contract between the authoring slices (S1–S6) and the web area
//! (`web/src/lib/api/types/authoring.ts` mirrors them). Row structs map 1:1 to the 0287 tables.
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

/// `authoring_session.scope`: a new-job conversation or a review of existing jobs.
pub const SCOPES: [&str; 2] = ["create", "review"];
/// `authoring_question.state`.
pub const QUESTION_STATES: [&str; 3] = ["asked", "answered", "waived"];
/// `authoring_artifact.state`: `ingesting`/`stored` are inline-document states; `queued` is a media
/// file waiting for an OCR/vision/transcribe slot (no ingest job is created).
pub const ARTIFACT_STATES: [&str; 4] = ["ingesting", "stored", "queued", "failed"];
/// `authoring_proposal.state`.
pub const PROPOSAL_STATES: [&str; 3] = ["open", "accepted", "dismissed"];
/// `authoring_proposal.kind`.
pub const PROPOSAL_KINDS: [&str; 4] =
    ["create_job", "selection", "knowledge_kind", "journey_draft"];
/// `authoring_recommendation.kind`.
pub const RECOMMENDATION_KINDS: [&str; 4] = [
    "combine",
    "split",
    "unbound_knowledge",
    "low_volume_duplicate",
];
/// Media extensions that are recorded `queued`, not ingested inline. `knowledge::runs::INGESTIBLE`
/// is the source of truth for the union (28 = 21 inline + 7 queued).
pub const MEDIA_EXTENSIONS: [&str; 7] = ["mp3", "wav", "flac", "ogg", "m4a", "mp4", "webm"];
/// Where a suggested configuration value came from (`authoring_proposal.payload`).
pub const SOURCE_PLATFORM_DEFAULT: &str = "platform_default";
pub const SOURCE_TENANT_EVIDENCE: &str = "tenant_evidence";

/// One row of `authoring_session`.
#[derive(Clone, Debug, Serialize, Deserialize, sqlx::FromRow)]
pub struct AuthoringSession {
    pub id: Uuid,
    pub tenant_id: Uuid,
    pub created_by: String,
    pub title: String,
    pub scope: String,
    pub leaf_store_id: Option<Uuid>,
    pub provider: Option<Value>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// One row of `authoring_turn`.
#[derive(Clone, Debug, Serialize, Deserialize, sqlx::FromRow)]
pub struct AuthoringTurn {
    pub id: Uuid,
    pub tenant_id: Uuid,
    pub session_id: Uuid,
    pub ord: i32,
    pub role: String,
    pub text: String,
    pub attachments: Vec<Uuid>,
    pub tool_calls: Value,
    /// Structured classification candidates produced in this turn (`classify_industry`), for the
    /// admin's candidate cards and pick control; `[]` on admin turns and turns without classification.
    pub candidates: Value,
    pub tokens_in: i32,
    pub tokens_out: i32,
    pub provider: Option<String>,
    pub model: Option<String>,
    pub funding: Option<String>,
    pub created_at: DateTime<Utc>,
}

/// One row of `authoring_question`: the owner's "asks where it has doubt", made auditable.
#[derive(Clone, Debug, Serialize, Deserialize, sqlx::FromRow)]
pub struct AuthoringQuestion {
    pub id: Uuid,
    pub tenant_id: Uuid,
    pub session_id: Uuid,
    pub field: String,
    pub prompt: String,
    pub blocking: bool,
    pub state: String,
    pub answer: Option<String>,
    pub answered_by: Option<String>,
    pub answered_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
}

/// One row of `authoring_artifact`: an uploaded chat file.
#[derive(Clone, Debug, Serialize, Deserialize, sqlx::FromRow)]
pub struct AuthoringArtifact {
    pub id: Uuid,
    pub tenant_id: Uuid,
    pub session_id: Uuid,
    pub file_name: String,
    pub ext: String,
    pub bytes: i64,
    pub content_type: Option<String>,
    pub state: String,
    pub strata_ingest_job_id: Option<Uuid>,
    pub leaf_store_id: Option<Uuid>,
    pub document_ids: Vec<Uuid>,
    pub topic_keys: Vec<String>,
    pub passages: Value,
    pub error: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// One row of `authoring_proposal`. Accepting it calls the ordinary D54 handler; the assistant
/// never writes job configuration itself.
#[derive(Clone, Debug, Serialize, Deserialize, sqlx::FromRow)]
pub struct AuthoringProposal {
    pub id: Uuid,
    pub tenant_id: Uuid,
    pub session_id: Uuid,
    pub job_id: Option<Uuid>,
    pub kind: String,
    pub area: String,
    pub page: String,
    pub target_kind: String,
    /// Blocking questions of the proposal's session still `asked` (derived from `authoring_question`);
    /// non-empty means the proposal is not complete and cannot be accepted (`409 open_questions`).
    #[serde(default)]
    #[sqlx(default)]
    pub open_question_ids: Vec<Uuid>,
    /// Questions of the proposal's session the admin waived (`state = 'waived'`, derived from
    /// `authoring_question`); named here, never silently dropped.
    #[serde(default)]
    #[sqlx(default)]
    pub waived_question_ids: Vec<Uuid>,
    pub payload: Value,
    pub state: String,
    pub accepted_by: Option<String>,
    pub accepted_at: Option<DateTime<Utc>>,
    /// The `draft_ledger.id` row the accepted write produced (`None` for a created job).
    pub ledger_id: Option<i64>,
    /// What accepting the proposal produced (`{}` until accepted; e.g. `{"run_id", "job_key"}` for an
    /// accepted `journey_draft`).
    #[serde(default)]
    pub result: Value,
    pub created_at: DateTime<Utc>,
}

/// One row of `authoring_recommendation`: read-only portfolio advice.
#[derive(Clone, Debug, Serialize, Deserialize, sqlx::FromRow)]
pub struct AuthoringRecommendation {
    pub id: Uuid,
    pub tenant_id: Uuid,
    pub kind: String,
    pub job_ids: Vec<Uuid>,
    pub evidence: Value,
    pub status: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// A quoted piece of evidence for a classification or suggestion.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Evidence {
    /// `passage`, `layer_key`, `axis_value`, `template_tag`, `platform_pack`, `knowledge_kind`, ...
    pub kind: String,
    /// The evidence itself (a document quote, a layer key, an axis rule, ...).
    pub quote: String,
    /// The artifact / layer row / pack key the evidence came from, when there is one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
}

/// One fired business-model axis value.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct AxisHit {
    pub axis: String,
    pub value: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub why: Option<String>,
}

/// A ranked industry/department candidate (S3).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Candidate {
    pub industry: String,
    pub department: String,
    /// Layer keys that matched (`industry/<i>`, `industry_dept/<i>/<d>`, ...).
    pub layer_keys: Vec<String>,
    /// Business-model axis values that fired.
    pub axis_values: Vec<AxisHit>,
    /// Quoted evidence from the request and the uploaded document passages.
    pub evidence: Vec<Evidence>,
    pub confidence: f32,
    /// True when the candidate agrees with `tenants.industry`; false is allowed but flagged
    /// (`industry_mismatch` is the downstream 422 code).
    pub prior_match: bool,
}

/// One suggested job-configuration value, with its provenance (S4, `authoring_proposal.payload`).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Suggestion {
    pub field: String,
    pub value: Value,
    /// `platform_default` or `tenant_evidence`.
    pub source: String,
    #[serde(default)]
    pub evidence: Vec<Evidence>,
    pub confidence: f32,
}

/// `GET /api/authoring/sessions/{id}` payload.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SessionView {
    pub session: AuthoringSession,
    pub turns: Vec<AuthoringTurn>,
    pub questions: Vec<AuthoringQuestion>,
    pub artifacts: Vec<AuthoringArtifact>,
    pub proposals: Vec<AuthoringProposal>,
    /// True exactly when at least one proposal exists and no blocking question is `asked`.
    pub complete: bool,
    pub open_question_ids: Vec<Uuid>,
    pub waived_question_ids: Vec<Uuid>,
}

/// `POST /api/authoring/sessions`.
#[derive(Clone, Debug, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct CreateSession {
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub scope: Option<String>,
}

/// `POST /api/authoring/sessions/{id}/messages`.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SendMessage {
    pub text: String,
    #[serde(default)]
    pub attachments: Vec<Uuid>,
    #[serde(default)]
    pub stream: bool,
}

/// `POST /api/authoring/sessions/{id}/proposals` body: the admin picked one classification
/// candidate; synthesis drafts the proposal for that exact `(industry, department)` pair without
/// calling the classifier again. A `review` session targets an existing `job` and may omit the
/// pair (derived from that job's current selection).
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DraftProposalRequest {
    #[serde(default)]
    pub industry: Option<String>,
    #[serde(default)]
    pub department: Option<String>,
    /// The job key a `review`-scope session targets (required there); ignored in a `create` session.
    #[serde(default)]
    pub job: Option<String>,
}

/// `POST /api/authoring/sessions/{id}/questions/{q}/answer`. `{waive: true}` records the doubt as
/// `waived` (never silently dropped); otherwise `answer` must be non-empty.
#[derive(Clone, Debug, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct AnswerQuestion {
    #[serde(default)]
    pub answer: Option<String>,
    #[serde(default)]
    pub waive: bool,
}

/// One assistant tool call, persisted on `authoring_turn.tool_calls`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct ToolCallRecord {
    pub tool: String,
    #[serde(default)]
    pub args: Value,
    /// `ok`, `refused`, or `error`.
    pub status: String,
    #[serde(default)]
    pub note: Option<String>,
}
