//! Grading one validation question (B8 T12, from P8 T12; B8-2, B8-5, R13):
//!
//! 1. **Answer** through the release's knowledge ([`Answerer`]; live: [`KnowledgeAnswerer`] = B3
//!    `knowledge::kinds::search` with `DesignOf::Release(id)` over the kinds of the question's activity stage, every
//!    kind when the question names no activity or its stage has none) → `response` + `cited`.
//! 2. **Citation check first**: no citation → `rejected / missing_citation`; citations but none of the reference's
//!    document → `rejected / wrong_citation`. The judge is not asked then.
//! 3. **Judge** ([`Judge`]; the tenant's `decision_model` service: [`LayaJudge`] for `systemone_jev`, one choice
//!    question "same answer?", or [`OpenAiJudge`] for a chat format; when `decision_model` is Laya, validation uses
//!    the tenant's `llm_small` chat service ([`OpenAiJudge`]) instead, falling back to Laya if it cannot serve):
//!    `yes` → `pass`, `no` → `rejected / incorrect`; `partly`, a confidence below [`MIN_CONFIDENCE`], an unbound
//!    judge or any judge error → `pending` (needs a person), never `pass`.
//!
//! [`grade`] runs the questions with a concurrency, a per-question timeout and an optional total budget: a question
//! not started inside the budget is [`Outcome::NotReached`] (its row stays as it was; a re-run fills it).
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures_util::future::BoxFuture;
use futures_util::stream::{self, StreamExt};
use serde_json::{Value, json};
use sqlx::PgConnection;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use uuid::Uuid;

use crate::design::{self, DesignOf, JobRef};
use crate::error::{ApiError, ApiResult};
use crate::knowledge::kinds;
use crate::knowledge::stores::LeafSetAnswer;
use crate::netguard;
use crate::providers::llm::{self, Kind, ResolvedLlm, Use};
use crate::runtime::runner::builtin::MIN_HIT_SCORE;
use crate::state::AppState;
use crate::strata::rag::{Hit, QueryReq};
use crate::usage::LlmUsage;

/// A cut run's question concurrency (B8-5).
pub const CONCURRENCY: usize = 8;
/// Kinds searched concurrently inside one question. Kept at 1: with [`CONCURRENCY`] questions in flight a grid
/// runs at most [`STRATA_QUERY_LIMIT`] strata `/api/query` calls at once. Strata's licence introspect pool and
/// per-tenant query concurrency are both 8; the previous per-question `join_all` over 9–10 kinds burst ~48 calls
/// for a 5-question grid and answered 503/429. Sequential kinds fit [`PER_QUESTION`] (observed ~2–3 s per search,
/// ≤ 10 kinds) while all questions of a request still run in parallel inside [`REQUEST_BUDGET`].
pub const KIND_CONCURRENCY: usize = 1;
/// Most concurrent strata `/api/query` calls one grid run may issue (`CONCURRENCY * KIND_CONCURRENCY`).
pub const STRATA_QUERY_LIMIT: usize = 8;
/// One question's budget: answer + judge (B8-5). A live answer from the RAG plane plus the Laya judge takes
/// 10–15 s in production, but a question searches its activity's stage kinds and `*` kinds sequentially
/// (`KIND_CONCURRENCY` 1) and a real grid run measured ~55 s (2026-12-20); 60 s timed out three-question
/// grids at exactly the limit. 120 s covers that while the request path still honours [`REQUEST_BUDGET`].
pub const PER_QUESTION: Duration = Duration::from_secs(120);
/// A request's total budget (B8-5: Cloudflare cuts at ~100 s). The approve-triggered grid has none (no request
/// waits for it, T12a).
pub const REQUEST_BUDGET: Duration = Duration::from_secs(85);
/// Below this the judge's answer is not trusted: `pending`.
pub const MIN_CONFIDENCE: f64 = 0.6;
/// Hits an answer is built from.
const TOP_HITS: usize = 3;
/// A stored response's length cap (0172 CHECK is 8000).
const MAX_RESPONSE: usize = 4000;

/// One question as graded.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Question {
    pub id: Uuid,
    pub question: String,
    pub expected: String,
    pub reference: String,
    /// `stage:activity`, or empty.
    pub activity: String,
    /// `expected` describes a reply's behaviour (draft validation scenarios) instead of the reference answer to a
    /// knowledge question (cut validation). The judge then grades whether the reply does what the expected
    /// behaviour describes, not whether it repeats the reference answer.
    pub behavior: bool,
}

/// What the release's knowledge answered.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Answer {
    pub response: String,
    pub cited: Vec<String>,
}

/// What the judge said.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Says {
    Same,
    Partly,
    Different,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Judged {
    pub says: Says,
    pub confidence: f64,
    /// The call's usage (metered as `validation` / `judge`).
    pub usage: Option<LlmUsage>,
}

/// Why a judge gave no answer (the verdict stays `pending`); the usage of a call that was made.
#[derive(Clone, Debug, PartialEq)]
pub struct JudgeFailed {
    pub code: &'static str,
    pub usage: Option<LlmUsage>,
}

pub trait Answerer: Send + Sync {
    fn answer<'a>(&'a self, q: &'a Question) -> BoxFuture<'a, Result<Answer, &'static str>>;
}

pub trait Judge: Send + Sync {
    fn judge<'a>(
        &'a self,
        q: &'a Question,
        response: &'a str,
    ) -> BoxFuture<'a, Result<Judged, JudgeFailed>>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    Pass,
    Rejected,
    Pending,
}

impl Verdict {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pass => "pass",
            Self::Rejected => "rejected",
            Self::Pending => "pending",
        }
    }
}

/// A graded question.
#[derive(Clone, Debug, PartialEq)]
pub struct Graded {
    pub response: String,
    pub cited: Vec<String>,
    pub verdict: Verdict,
    /// `missing_citation` | `wrong_citation` | `incorrect` (rejected only).
    pub reason: Option<&'static str>,
    pub usage: Option<LlmUsage>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Outcome {
    Graded(Graded),
    /// The answer failed (code) or the question timed out: nothing stored for it.
    Failed(&'static str),
    /// Not started inside the total budget.
    NotReached,
}

/// How a run is bounded.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    pub concurrency: usize,
    pub per_question: Duration,
    pub budget: Option<Duration>,
}

impl Limits {
    /// A request (`runValidationCut`): B8-5.
    pub fn request() -> Self {
        Self {
            concurrency: CONCURRENCY,
            per_question: PER_QUESTION,
            budget: Some(REQUEST_BUDGET),
        }
    }

    /// The approve-triggered grid: no total budget.
    pub fn grid() -> Self {
        Self {
            concurrency: CONCURRENCY,
            per_question: PER_QUESTION,
            budget: None,
        }
    }
}

fn norm(s: &str) -> String {
    s.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

/// The document part of a reference: `policy.returns §2` → `policy.returns`.
pub fn reference_doc(reference: &str) -> String {
    norm(reference.split('§').next().unwrap_or(reference))
}

/// The citation check: `None` = the reference's document is cited.
pub fn citation_problem(reference: &str, cited: &[String]) -> Option<&'static str> {
    if cited.iter().all(|c| c.trim().is_empty()) {
        return Some("missing_citation");
    }
    let doc = reference_doc(reference);
    let hit = cited
        .iter()
        .map(|c| norm(c))
        .any(|c| !c.is_empty() && !doc.is_empty() && (c.contains(&doc) || doc.contains(&c)));
    if hit { None } else { Some("wrong_citation") }
}

/// Grade one question: answer, citation check, then the judge.
pub async fn grade_one(q: &Question, a: &dyn Answerer, j: &dyn Judge) -> Outcome {
    let answer = match a.answer(q).await {
        Ok(x) => x,
        Err(code) => return Outcome::Failed(code),
    };
    if let Some(reason) = citation_problem(&q.reference, &answer.cited) {
        return Outcome::Graded(Graded {
            response: answer.response,
            cited: answer.cited,
            verdict: Verdict::Rejected,
            reason: Some(reason),
            usage: None,
        });
    }
    let (verdict, reason, usage) = match j.judge(q, &answer.response).await {
        Ok(Judged {
            says,
            confidence,
            usage,
        }) => match says {
            _ if confidence < MIN_CONFIDENCE => (Verdict::Pending, None, usage),
            Says::Same => (Verdict::Pass, None, usage),
            Says::Different => (Verdict::Rejected, Some("incorrect"), usage),
            Says::Partly => (Verdict::Pending, None, usage),
        },
        Err(f) => (Verdict::Pending, None, f.usage),
    };
    Outcome::Graded(Graded {
        response: answer.response,
        cited: answer.cited,
        verdict,
        reason,
        usage,
    })
}

/// Grade `questions` within `limits`; one outcome per question, in input order. Each question runs on its own task
/// owning clones of the answerer, the judge and the question (a semaphore bounds the concurrency): no future here
/// borrows across a task boundary, so the caller's future stays `Send` (a spawned grid run, an axum handler).
pub async fn grade(
    questions: &[Question],
    a: Arc<dyn Answerer>,
    j: Arc<dyn Judge>,
    limits: Limits,
) -> Vec<Outcome> {
    let deadline = limits.budget.map(|b| tokio::time::Instant::now() + b);
    let sem = Arc::new(Semaphore::new(limits.concurrency.max(1)));
    let mut out: Vec<Outcome> = vec![Outcome::NotReached; questions.len()];
    let mut set: JoinSet<(usize, Outcome)> = JoinSet::new();
    for (i, q) in questions.iter().enumerate() {
        let permit = match deadline {
            None => sem.clone().acquire_owned().await.ok(),
            Some(d) => tokio::time::timeout_at(d, sem.clone().acquire_owned())
                .await
                .ok()
                .and_then(Result::ok),
        };
        let Some(permit) = permit else {
            break;
        };
        let left = match deadline {
            None => limits.per_question,
            Some(d) => {
                let now = tokio::time::Instant::now();
                if now >= d {
                    break;
                }
                limits.per_question.min(d - now)
            }
        };
        // what a task that panics leaves (its result never arrives)
        out[i] = Outcome::Failed("panic");
        let (a, j, q) = (a.clone(), j.clone(), q.clone());
        set.spawn(async move {
            let _permit = permit;
            let o = match tokio::time::timeout(left, grade_one(&q, a.as_ref(), j.as_ref())).await {
                Ok(o) => o,
                Err(_) => Outcome::Failed("timeout"),
            };
            (i, o)
        });
    }
    while let Some(done) = set.join_next().await {
        if let Ok((i, o)) = done {
            out[i] = o;
        }
    }
    out
}

// ---------------------------------------------------------------------------------------------------------------
// Live answerer and judge

/// R13: answers through the release's knowledge kinds (B3 `kinds::search`, `DesignOf::Release`).
pub struct KnowledgeAnswerer {
    pub st: AppState,
    pub tenant: Uuid,
    pub job: JobRef,
    pub release_id: String,
    /// `(stage, kind)` of every knowledge kind of the release.
    pub kinds: Vec<(String, String)>,
    /// The language the answer must be in: the job's primary served language, so a multilingual store answers
    /// in the first language instead of quoting whichever translation scores highest.
    pub language: Option<String>,
}

impl KnowledgeAnswerer {
    /// The release's knowledge kinds, read in `c` (scoped to the job's tenant).
    pub async fn kinds_of(
        c: &mut sqlx::PgConnection,
        st: &AppState,
        job: &JobRef,
        release_id: &str,
    ) -> ApiResult<Vec<(String, String)>> {
        let rows = design::values_of_kind(
            &mut *c,
            &st.design,
            job,
            &DesignOf::Release(release_id.to_string()),
            kinds::KIND,
        )
        .await?;
        Ok(rows
            .into_iter()
            .filter(|r| r.snap.is_some())
            .filter_map(|r| {
                let stage = r.r#ref.get("stage").and_then(Value::as_str)?.to_string();
                let kind = r.r#ref.get("kind").and_then(Value::as_str)?.to_string();
                Some((stage, kind))
            })
            .collect())
    }

    /// The kinds a question is answered from: its activity's stage (and `*`), else all.
    pub fn kinds_for(&self, q: &Question) -> Vec<(String, String)> {
        let stage = q.activity.split(':').next().unwrap_or("").trim();
        if !stage.is_empty() {
            let narrowed: Vec<(String, String)> = self
                .kinds
                .iter()
                .filter(|(s, _)| s == stage || s == "*")
                .cloned()
                .collect();
            if !narrowed.is_empty() {
                return narrowed;
            }
        }
        self.kinds.clone()
    }
}

impl Answerer for KnowledgeAnswerer {
    fn answer<'a>(&'a self, q: &'a Question) -> BoxFuture<'a, Result<Answer, &'static str>> {
        Box::pin(async move {
            let kinds = self.kinds_for(q);
            if kinds.is_empty() {
                return Err("no_knowledge");
            }
            let of = DesignOf::Release(self.release_id.clone());
            let req = QueryReq {
                query: q.question.clone(),
                top_k: Some(TOP_HITS),
                ..QueryReq::default()
            };
            let tenant = self.tenant;
            let st = &self.st;
            let job = &self.job;
            let of = &of;
            let req = &req;
            let searched = search_kinds(&kinds, move |stage, kind| async move {
                kinds::search(st, tenant, job, stage, kind, of, req)
                    .await
                    .map_err(|e| e.code())
            })
            .await;
            let searched = match self.language.as_deref().filter(|l| !l.is_empty()) {
                Some(lang) => match language_maps(st, tenant, job.id).await {
                    Ok((uploads, sources)) => filter_language(searched, lang, &uploads, &sources),
                    Err(e) => {
                        tracing::warn!(code = e.code(), "validation_language_maps_failed");
                        searched
                    }
                },
                None => searched,
            };
            compose_answer(searched)
        })
    }
}

/// Search each kind over the grid's shared concurrency budget: at most [`KIND_CONCURRENCY`] searches in flight for
/// one question, independent of how many kinds matched (the answers are then merged by [`compose_answer`]).
async fn search_kinds<'a, F, Fut, T>(kinds: &'a [(String, String)], mut search: F) -> Vec<T>
where
    F: FnMut(&'a str, &'a str) -> Fut,
    Fut: std::future::Future<Output = T>,
{
    let futures: Vec<Fut> = kinds
        .iter()
        .map(|(stage, kind)| search(stage.as_str(), kind.as_str()))
        .collect();
    stream::iter(futures)
        .buffer_unordered(KIND_CONCURRENCY.max(1))
        .collect()
        .await
}

/// A hit's rank across kinds, the same rule the runner's `knowledge.search` uses: rerank, else dense, else lexical.
fn hit_score(h: &Hit) -> f32 {
    h.scores
        .rerank
        .or(h.scores.dense)
        .or(h.scores.lexical)
        .unwrap_or(0.0)
}

/// The language maps the knowledge documents list uses (G5): upload id → language, source id → language.
async fn language_maps(
    st: &AppState,
    tenant: Uuid,
    job_id: Uuid,
) -> ApiResult<(HashMap<Uuid, String>, HashMap<Uuid, String>)> {
    let mut tx = super::cuts::begin_job(&st.db, tenant, job_id).await?;
    let uploads: HashMap<Uuid, String> =
        sqlx::query_as::<_, (Uuid, String)>("SELECT id, language FROM knowledge_upload")
            .fetch_all(&mut *tx)
            .await?
            .into_iter()
            .collect();
    let sources: HashMap<Uuid, String> =
        sqlx::query_as::<_, (Uuid, String)>("SELECT id, language FROM source")
            .fetch_all(&mut *tx)
            .await?
            .into_iter()
            .collect();
    tx.commit().await?;
    Ok((uploads, sources))
}

/// The language one hit's document was written in: an upload's language, else its metadata's, else the source
/// row's, else `und` (the same rule as the knowledge documents list, G5).
fn hit_language(
    h: &Hit,
    uploads: &HashMap<Uuid, String>,
    sources: &HashMap<Uuid, String>,
) -> String {
    let meta = h.metadata.get("language").and_then(Value::as_str);
    if let Some(sid) = h.source_id.as_deref() {
        if let Some(l) = sid
            .strip_prefix("upload:")
            .and_then(|u| Uuid::parse_str(u).ok())
            .and_then(|u| uploads.get(&u))
        {
            return l.clone();
        }
        if let Some(l) = Uuid::parse_str(sid).ok().and_then(|id| sources.get(&id)) {
            return meta.map_or_else(|| l.clone(), str::to_string);
        }
    }
    meta.unwrap_or("und").to_string()
}

/// Keep only hits written in `lang` (or an unknown `und`, and every platform pack hit) so a multilingual store
/// answers validation questions in the job's primary language.
fn filter_language(
    searched: Vec<Result<LeafSetAnswer, &'static str>>,
    lang: &str,
    uploads: &HashMap<Uuid, String>,
    sources: &HashMap<Uuid, String>,
) -> Vec<Result<LeafSetAnswer, &'static str>> {
    searched
        .into_iter()
        .map(|res| {
            res.map(|mut a| {
                a.resp.results.retain(|h| {
                    matches!(h.layer, crate::strata::rag::Layer::Platform) || {
                        let l = hit_language(h, uploads, sources);
                        l == lang || l == "und"
                    }
                });
                a
            })
        })
        .collect()
}

/// Merge every kind's hits into one answer. Hits below the runner's [`MIN_HIT_SCORE`] are not passages (the same
/// floor `knowledge.answer` applies), so a weakly matching pack chunk never enters a validation answer. The rest are
/// ranked by [`hit_score`] (highest first), deduplicated by `(text, citation)`, and the first [`TOP_HITS`] form the
/// response and its `cited` list; lower hits are neither quoted nor cited. If any kind's search failed, the last
/// failure's code is the error: an answer built from only the kinds that happened to succeed can cite the wrong
/// source for the question and must not be graded (the live runtime answers strictly the same way — one failed kind
/// fails the knowledge answer).
fn compose_answer(
    searched: Vec<Result<LeafSetAnswer, &'static str>>,
) -> Result<Answer, &'static str> {
    struct Candidate {
        score: f32,
        text: String,
        citation: String,
    }
    let mut hits: Vec<Candidate> = Vec::new();
    let mut failed: Option<&'static str> = None;
    for res in searched {
        match res {
            Ok(answer) => {
                for hit in answer.resp.results {
                    let text = hit.text.trim().to_string();
                    if text.is_empty() {
                        continue;
                    }
                    let score = hit_score(&hit);
                    // identical to the runtime `above_floor` (`score >= floor`): a NaN score is no hit, not a pass
                    if score.is_nan() || score < MIN_HIT_SCORE {
                        continue;
                    }
                    let citation = hit
                        .title
                        .filter(|t| !t.trim().is_empty())
                        .unwrap_or(hit.source);
                    let citation = citation.trim().to_string();
                    hits.push(Candidate {
                        score,
                        text,
                        citation,
                    });
                }
            }
            Err(code) => failed = Some(code),
        }
    }
    if let Some(code) = failed {
        return Err(code);
    }
    if hits.is_empty() {
        return Ok(Answer {
            response: String::new(),
            cited: Vec::new(),
        });
    }
    hits.sort_by(|a, b| b.score.total_cmp(&a.score));
    let mut top: Vec<Candidate> = Vec::new();
    for hit in hits {
        if top
            .iter()
            .any(|t| t.text == hit.text && t.citation == hit.citation)
        {
            continue;
        }
        top.push(hit);
        if top.len() == TOP_HITS {
            break;
        }
    }
    let mut cited: Vec<String> = Vec::new();
    for hit in &top {
        if !hit.citation.is_empty() && !cited.contains(&hit.citation) {
            cited.push(hit.citation.clone());
        }
    }
    let mut response = top
        .into_iter()
        .map(|h| h.text)
        .collect::<Vec<_>>()
        .join("\n\n");
    if response.chars().count() > MAX_RESPONSE {
        response = response.chars().take(MAX_RESPONSE).collect();
    }
    Ok(Answer { response, cited })
}

/// The judge's one Laya question (B8-2: "same answer?", yes / partly / no).
pub const JUDGE_KEY: &str = "same_answer";

/// The instruction and the three choice criteria of one judgement: the behaviour rubric for a draft scenario, the
/// reference-answer rubric for a cut question.
fn judge_rubric(q: &Question) -> (&'static str, &'static str, &'static str, &'static str) {
    if q.behavior {
        (
            "Does the response do what a correct reply does, as the expected reply describes it?",
            "The response does what the expected reply describes.",
            "The response does only part of what the expected reply describes, or contradicts it.",
            "The response does not do what the expected reply describes.",
        )
    } else {
        (
            "Does the response give the same answer as the expected answer to the question?",
            "The response gives the expected answer.",
            "The response gives part of the expected answer, or adds something that contradicts it.",
            "The response does not give the expected answer.",
        )
    }
}

/// The `POST /v1/systemone` body of one judgement. A knowledge question (`behavior` false) compares the response
/// with the reference answer; a behaviour question compares what the response does with what the expected reply
/// describes.
pub fn judge_request(model: &str, q: &Question, response: &str) -> Value {
    let (instructions, yes, partly, no) = judge_rubric(q);
    json!({
        "model": model,
        "state": {"question": q.question, "expected": q.expected, "response": response},
        "questions": {
            JUDGE_KEY: {
                "type": "choice",
                "instructions": instructions,
                "criteria": {"yes": yes, "partly": partly, "no": no},
            },
        },
    })
}

/// Decode a judge reply: `(says, confidence, input_tokens, output_tokens, model)`.
pub fn decode_judge(v: &Value) -> Option<(Says, f64, u64, u64, Option<String>)> {
    let a = v.get("answers")?.get(JUDGE_KEY)?;
    let says = match a.get("choice")?.as_str()? {
        "yes" => Says::Same,
        "partly" => Says::Partly,
        "no" => Says::Different,
        _ => return None,
    };
    let confidence = a
        .get("confidence")
        .and_then(Value::as_f64)
        .filter(|c| c.is_finite() && (0.0..=1.0).contains(c))?;
    let tok = |k: &str| {
        v.get("usage")
            .and_then(|u| u.get(k))
            .and_then(Value::as_u64)
            .unwrap_or(0)
    };
    Some((
        says,
        confidence,
        tok("input_tokens"),
        tok("output_tokens"),
        v.get("model").and_then(Value::as_str).map(str::to_string),
    ))
}

/// The OpenAI-compatible judge's request timeout: fits inside a draft scenario's budget (`PER_SCENARIO` 80 s) and
/// the cut run's request budget (`REQUEST_BUDGET` 85 s).
pub const OPENAI_JUDGE_TIMEOUT: Duration = Duration::from_secs(25);
/// The judge answer's token cap: the JSON is ~20 tokens; 512 leaves headroom for any reasoning the model still
/// emits, and a ceiling costs nothing when the model stops at EOS.
pub const OPENAI_JUDGE_MAX_TOKENS: u64 = 512;

/// The `POST {base}/chat/completions` body of one OpenAI-compatible judgement: the same rubric as
/// [`judge_request`], JSON mode, temperature 0, and (on the platform's own model) Qwen3 thinking off.
pub fn openai_judge_request(model: &str, q: &Question, response: &str, local_gpu: bool) -> Value {
    let (instructions, yes, partly, no) = judge_rubric(q);
    // A read-only draft probe records a write instead of executing it; the scenario judges the expected outcome,
    // so the write call the probe would make counts as the action the expected reply describes.
    let probe_note = if q.behavior {
        " A response of the form \"The assistant would call: <operation>.\" records that the assistant \
         invoked that operation (a probe does not execute writes). When the expected behaviour is that \
         this operation happens, count it as doing the expected action even though the confirmation \
         sentence is not shown. A different operation does not satisfy the expected behaviour."
    } else {
        ""
    };
    let system = format!(
        "You are a strict grader. {instructions} Answer with a JSON object only: \
         {{\"choice\": \"yes\" | \"partly\" | \"no\", \"confidence\": <number from 0 to 1>}}. \
         Criteria: yes: {yes} partly: {partly} no: {no}.{probe_note}"
    );
    let user = format!(
        "Question:\n{}\n\nExpected:\n{}\n\nResponse:\n{}",
        q.question, q.expected, response
    );
    let mut body = json!({
        "model": model,
        "messages": [
            {"role": "system", "content": system},
            {"role": "user", "content": user},
        ],
        "temperature": 0,
        "response_format": {"type": "json_object"},
        "max_tokens": OPENAI_JUDGE_MAX_TOKENS,
    });
    if local_gpu {
        body["chat_template_kwargs"] = json!({"enable_thinking": false});
    }
    body
}

/// The outermost JSON object of a judge reply, tolerating a ```json fence or surrounding text.
fn judge_json_slice(content: &str) -> Option<&str> {
    let mut s = content.trim();
    if let Some(rest) = s.strip_prefix("```") {
        let rest = rest
            .strip_prefix("json")
            .or_else(|| rest.strip_prefix("JSON"))
            .unwrap_or(rest);
        s = rest.trim_start();
        if let Some(stripped) = s.strip_suffix("```") {
            s = stripped.trim_end();
        }
    }
    let start = s.find('{')?;
    let end = s.rfind('}')?;
    if end < start {
        return None;
    }
    s.get(start..=end)
}

/// Decode an OpenAI-compatible judge reply's content: `{"choice": "yes"|"partly"|"no", "confidence": 0..1}`.
pub fn decode_openai_judge_content(content: &str) -> Option<(Says, f64)> {
    let raw = judge_json_slice(content)?;
    let v: Value = serde_json::from_str(raw).ok()?;
    let choice = v.get("choice")?.as_str()?.trim().to_ascii_lowercase();
    let says = match choice.as_str() {
        "yes" => Says::Same,
        "partly" => Says::Partly,
        "no" => Says::Different,
        _ => return None,
    };
    let confidence = v
        .get("confidence")
        .and_then(Value::as_f64)
        .filter(|c| c.is_finite())
        .map(|c| c.clamp(0.0, 1.0))?;
    Some((says, confidence))
}

/// A judge call's usage (metered as `validation` / `judge`).
fn call_usage(
    provider_id: &str,
    model: Option<String>,
    fallback_model: &str,
    funding: &'static str,
    tin: u64,
    tout: u64,
    ms: u128,
) -> LlmUsage {
    LlmUsage {
        provider_id: provider_id.to_owned(),
        model: model.unwrap_or_else(|| fallback_model.to_owned()),
        funding: funding.to_owned(),
        tokens_in: i64::try_from(tin).unwrap_or(i64::MAX),
        tokens_out: i64::try_from(tout).unwrap_or(i64::MAX),
        latency_ms: i64::try_from(ms).unwrap_or(i64::MAX),
    }
}

/// The Laya judge on a resolved `gates` provider (B5's network rules: the internal provider on a plain client
/// without redirects, a tenant's own only through netguard). No URL, key or body is ever logged or returned.
pub struct LayaJudge {
    http: reqwest::Client,
    url: String,
    model: String,
    key: Option<String>,
    provider_id: String,
    funding: &'static str,
    api_format: String,
}

impl LayaJudge {
    /// `None` when the client cannot be built (the judge is then unavailable: `pending`).
    pub async fn for_resolved(
        r: &ResolvedLlm,
        _policy: &netguard::Policy,
        _tenant: Uuid,
    ) -> Option<Self> {
        let (http, _url, _reason) =
            crate::services::policy::pinned_client(&r.base_url, PER_QUESTION)
                .await
                .ok()?;
        let api_format = if r.api_format.is_empty() {
            "systemone_jev".to_string()
        } else {
            r.api_format.clone()
        };
        let url = if api_format == "systemone_jev" {
            crate::services::formats::join_url(
                &r.base_url,
                crate::job_design::gates::laya::SYSTEMONE_PATH,
            )
        } else {
            crate::services::formats::chat_url(&r.base_url, &api_format, &r.model)?
        };
        Some(Self {
            http,
            url,
            model: r.model.clone(),
            key: r.key.as_ref().map(|k| k.expose().to_owned()),
            provider_id: r
                .provider_id
                .map(|p| p.to_string())
                .unwrap_or_else(|| r.service.clone()),
            funding: r.funding,
            api_format,
        })
    }

    fn usage(&self, model: Option<String>, tin: u64, tout: u64, ms: u128) -> LlmUsage {
        call_usage(
            &self.provider_id,
            model,
            &self.model,
            self.funding,
            tin,
            tout,
            ms,
        )
    }
}

impl Judge for LayaJudge {
    fn judge<'a>(
        &'a self,
        q: &'a Question,
        response: &'a str,
    ) -> BoxFuture<'a, Result<Judged, JudgeFailed>> {
        Box::pin(async move {
            let started = Instant::now();
            let fail = |code: &'static str| JudgeFailed { code, usage: None };
            let chat = self.api_format != "systemone_jev";
            let payload = if chat {
                crate::services::formats::encode_chat_body(
                    &self.api_format,
                    &json!({
                        "model": self.model,
                        "messages": [
                            {"role": "system", "content": "You grade whether an answer matches what is expected. Reply with JSON only: {\"says\": \"same\"|\"partly\"|\"different\", \"confidence\": <0..1>}."},
                            {"role": "user", "content": json!({"question": q.question, "expected": q.expected, "response": response}).to_string()},
                        ],
                        "temperature": 0,
                        "max_tokens": 512,
                        "response_format": {"type": "json_object"},
                    }),
                )
            } else {
                serde_json::to_value(judge_request(&self.model, q, response)).unwrap_or(Value::Null)
            };
            let mut req = self
                .http
                .post(&self.url)
                .timeout(PER_QUESTION)
                .json(&payload);
            if chat {
                req = crate::services::formats::apply_auth(
                    req,
                    &self.api_format,
                    self.key.as_deref(),
                );
            } else if let Some(k) = &self.key {
                req = req.bearer_auth(k);
            }
            let resp = req.send().await.map_err(|e| {
                fail(if e.is_timeout() {
                    "timeout"
                } else {
                    "unreachable"
                })
            })?;
            if !resp.status().is_success() {
                return Err(fail("status"));
            }
            let raw: Value = resp.json().await.map_err(|_| fail("bad_body"))?;
            let ms = started.elapsed().as_millis();
            if chat {
                let v = crate::services::formats::decode_chat_response(&self.api_format, raw);
                let content = v["choices"][0]["message"]["content"]
                    .as_str()
                    .unwrap_or_default();
                let Ok(parsed) = serde_json::from_str::<Value>(content.trim()) else {
                    return Err(JudgeFailed {
                        code: "bad_body",
                        usage: Some(self.usage(None, 0, 0, ms)),
                    });
                };
                let says = match parsed.get("says").and_then(Value::as_str) {
                    Some("same") => Says::Same,
                    Some("partly") => Says::Partly,
                    Some("different") => Says::Different,
                    _ => {
                        return Err(JudgeFailed {
                            code: "bad_body",
                            usage: Some(self.usage(None, 0, 0, ms)),
                        });
                    }
                };
                let confidence = parsed
                    .get("confidence")
                    .and_then(Value::as_f64)
                    .unwrap_or(0.0)
                    .clamp(0.0, 1.0);
                let tin = v["usage"]["prompt_tokens"].as_u64().unwrap_or(0);
                let tout = v["usage"]["completion_tokens"].as_u64().unwrap_or(0);
                return Ok(Judged {
                    says,
                    confidence,
                    usage: Some(self.usage(None, tin, tout, ms)),
                });
            }
            match decode_judge(&raw) {
                Some((says, confidence, tin, tout, model)) => Ok(Judged {
                    says,
                    confidence,
                    usage: Some(self.usage(model, tin, tout, ms)),
                }),
                None => Err(JudgeFailed {
                    code: "bad_body",
                    usage: Some(self.usage(None, 0, 0, ms)),
                }),
            }
        })
    }
}

/// The OpenAI-compatible judge on a resolved tenant `decision_model` service: JSON-mode chat completion with the
/// same rubric as [`judge_request`]. No URL, key or body is ever logged or returned.
pub struct OpenAiJudge {
    http: reqwest::Client,
    url: String,
    model: String,
    key: Option<String>,
    provider_id: String,
    funding: &'static str,
    local_gpu: bool,
    api_format: String,
    effective_tenant: Option<Uuid>,
    actor: Option<Uuid>,
}

impl OpenAiJudge {
    /// `None` when the destination client cannot be built or the service format has no chat path (the judge is then
    /// unavailable: `pending`). The service destination passes the tenant-services destination policy.
    pub async fn for_resolved(
        r: &ResolvedLlm,
        _policy: &netguard::Policy,
        _tenant: Uuid,
    ) -> Option<Self> {
        let api_format = if r.api_format.is_empty() {
            "openai_chat".to_string()
        } else {
            r.api_format.clone()
        };
        let url = crate::services::formats::chat_url(&r.base_url, &api_format, &r.model)?;
        let (http, _url, _reason) =
            crate::services::policy::pinned_client(&r.base_url, OPENAI_JUDGE_TIMEOUT)
                .await
                .ok()?;
        Some(Self {
            http,
            url,
            model: r.model.clone(),
            key: r.key.as_ref().map(|k| k.expose().to_owned()),
            provider_id: r
                .provider_id
                .map(|p| p.to_string())
                .unwrap_or_else(|| r.service.clone()),
            funding: r.funding,
            local_gpu: r.funding == "local_gpu",
            api_format,
            effective_tenant: r.effective_tenant,
            actor: r.actor,
        })
    }

    fn usage(&self, model: Option<String>, tin: u64, tout: u64, ms: u128) -> LlmUsage {
        call_usage(
            &self.provider_id,
            model,
            &self.model,
            self.funding,
            tin,
            tout,
            ms,
        )
    }

    /// One judge POST, retrying a transient 429/5xx ([`llm::send_with_transient_retry`]) inside the judge's overall
    /// 25 s deadline. No URL, key or body is logged.
    async fn send(
        &self,
        body: &Value,
        token: Option<&str>,
        deadline: tokio::time::Instant,
    ) -> Result<reqwest::Response, &'static str> {
        let sent = tokio::time::timeout_at(
            deadline,
            llm::send_with_transient_retry(|| {
                let mut req = self.http.post(&self.url).json(body);
                req = crate::services::formats::apply_auth(req, &self.api_format, token);
                if let Some(t) = self.effective_tenant {
                    for (k, v) in llm::router_identity_headers(t, self.actor) {
                        req = req.header(k, v);
                    }
                }
                req.send()
            }),
        )
        .await;
        match sent {
            Err(_) => Err("timeout"),
            Ok(Err(e)) if e.is_timeout() => Err("timeout"),
            Ok(Err(_)) => Err("unreachable"),
            Ok(Ok(r)) => Ok(r),
        }
    }
}

impl Judge for OpenAiJudge {
    fn judge<'a>(
        &'a self,
        q: &'a Question,
        response: &'a str,
    ) -> BoxFuture<'a, Result<Judged, JudgeFailed>> {
        Box::pin(async move {
            let started = Instant::now();
            let deadline = tokio::time::Instant::now() + OPENAI_JUDGE_TIMEOUT;
            let body = crate::services::formats::encode_chat_body(
                &self.api_format,
                &openai_judge_request(&self.model, q, response, self.local_gpu),
            );
            let fail = |code: &'static str| JudgeFailed { code, usage: None };
            let resp = match self.send(&body, self.key.as_deref(), deadline).await {
                Ok(r) => r,
                Err(code) => return Err(fail(code)),
            };
            if !resp.status().is_success() {
                return Err(fail("status"));
            }
            let raw: Value = resp.json().await.map_err(|_| fail("bad_body"))?;
            let ms = started.elapsed().as_millis();
            let v = crate::services::formats::decode_chat_response(&self.api_format, raw);
            let tok = |k: &str| v["usage"][k].as_u64().unwrap_or(0);
            let model = v["model"].as_str().map(str::to_string);
            let content = v["choices"][0]["message"]["content"]
                .as_str()
                .unwrap_or_default();
            let usage = self.usage(model, tok("prompt_tokens"), tok("completion_tokens"), ms);
            match decode_openai_judge_content(content) {
                Some((says, confidence)) => Ok(Judged {
                    says,
                    confidence,
                    usage: Some(usage),
                }),
                None => Err(JudgeFailed {
                    code: "bad_body",
                    usage: Some(usage),
                }),
            }
        })
    }
}

/// The services that can judge validation questions, resolved in the caller's transaction:
/// - `gates`: the tenant's `decision_model` (its resolution error, e.g. `unconfigured`, is the route's response);
/// - `chat`: the tenant's `llm_small` chat service when `decision_model` is Laya (`systemone_jev`): an
///   instruction model grades a behaviour rubric more reliably than the Laya classifier. An `llm_small` that is
///   unconfigured, has no token or cannot be read is simply absent here; `decision_model` stays the fallback.
pub struct JudgeChoice {
    pub chat: Option<ResolvedLlm>,
    pub gates: Option<ResolvedLlm>,
}

/// Resolve [`JudgeChoice`]: `decision_model` first (a chat format is the judge; a Laya model prefers the tenant's
/// `llm_small` chat service and keeps Laya as the fallback).
pub async fn resolve_judge_models(
    c: &mut PgConnection,
    st: &AppState,
    tenant: Uuid,
    job: &JobRef,
    of: &DesignOf,
    actor: Option<&str>,
) -> ApiResult<JudgeChoice> {
    let gates = llm::resolve(&mut *c, st, tenant, job, Use::Gates, of)
        .await?
        .map(|r| r.acting_for(actor));
    if gates
        .as_ref()
        .is_some_and(|r| crate::services::formats::is_chat_format(&r.api_format))
    {
        return Ok(JudgeChoice { chat: None, gates });
    }
    let chat = match llm::resolve(&mut *c, st, tenant, job, Use::Qualify, of).await {
        Ok(Some(r)) if crate::services::formats::is_chat_format(&r.api_format) => {
            Some(r.acting_for(actor))
        }
        Ok(_) => None,
        Err(ApiError::Unavailable(..) | ApiError::Unprocessable(..) | ApiError::Conflict(..)) => {
            None
        }
        Err(e) => return Err(e),
    };
    Ok(JudgeChoice { chat, gates })
}

/// The judge for a resolved [`JudgeChoice`]: the chat model when one was chosen and its client can be built,
/// else the `decision_model` judge (Laya or a chat format), else [`NoJudge`].
pub async fn judge_from_choice(
    st: &AppState,
    choice: &JudgeChoice,
    tenant: Uuid,
) -> Arc<dyn Judge> {
    if let Some(r) = choice.chat.as_ref() {
        if let Some(j) = OpenAiJudge::for_resolved(r, &st.cfg.connector_policy, tenant).await {
            return Arc::new(j);
        }
        tracing::warn!(tenant = %tenant, "validation_chat_judge_unusable; using decision_model");
    }
    match choice.gates.as_ref() {
        Some(r) => judge_from_resolved(st, r, tenant).await,
        None => Arc::new(NoJudge),
    }
}

/// The judge of one resolved provider: Laya → [`LayaJudge`], OpenAI-compatible → [`OpenAiJudge`], a speech kind or
/// a client that cannot be built → [`NoJudge`] (every judgement `pending`).
pub async fn judge_from_resolved(st: &AppState, r: &ResolvedLlm, tenant: Uuid) -> Arc<dyn Judge> {
    match r.kind {
        Kind::Laya => match LayaJudge::for_resolved(r, &st.cfg.connector_policy, tenant).await {
            Some(j) => Arc::new(j),
            None => Arc::new(NoJudge),
        },
        Kind::Openai => {
            match OpenAiJudge::for_resolved(r, &st.cfg.connector_policy, tenant).await {
                Some(j) => Arc::new(j),
                None => Arc::new(NoJudge),
            }
        }
        Kind::W2v => Arc::new(NoJudge),
    }
}

/// No `gates` binding (or one that cannot serve): every judgement is `pending` (B8-2).
pub struct NoJudge;

impl Judge for NoJudge {
    fn judge<'a>(
        &'a self,
        _q: &'a Question,
        _response: &'a str,
    ) -> BoxFuture<'a, Result<Judged, JudgeFailed>> {
        Box::pin(async {
            Err(JudgeFailed {
                code: "gates_provider_missing",
                usage: None,
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn hit(id: u128, text: &str, title: &str, dense: f32) -> Hit {
        serde_json::from_value(json!({
            "chunk_id": Uuid::from_u128(id),
            "document_id": Uuid::from_u128(id + 1000),
            "text": text,
            "source": "upload",
            "title": title,
            "scores": {"dense": dense},
        }))
        .expect("Hit")
    }

    fn hit_with_rerank(id: u128, text: &str, title: &str, dense: f32, rerank: f32) -> Hit {
        serde_json::from_value(json!({
            "chunk_id": Uuid::from_u128(id),
            "document_id": Uuid::from_u128(id + 1000),
            "text": text,
            "source": "upload",
            "title": title,
            "scores": {"dense": dense, "rerank": rerank},
        }))
        .expect("Hit")
    }

    fn leaf_answer(hits: Vec<Hit>) -> Result<LeafSetAnswer, &'static str> {
        Ok(LeafSetAnswer {
            resp: crate::strata::rag::QueryResp {
                results: hits,
                ..Default::default()
            },
            ..Default::default()
        })
    }

    fn q(n: u128) -> Question {
        Question {
            id: Uuid::from_u128(n),
            question: "How long do I have to return?".into(),
            expected: "30 days".into(),
            reference: "policy.returns §2".into(),
            activity: "after_sales:return_item".into(),
            behavior: false,
        }
    }

    struct FixedAnswer(Vec<String>, Duration);
    impl Answerer for FixedAnswer {
        fn answer<'a>(&'a self, _q: &'a Question) -> BoxFuture<'a, Result<Answer, &'static str>> {
            Box::pin(async move {
                tokio::time::sleep(self.1).await;
                Ok(Answer {
                    response: "You have 30 days.".into(),
                    cited: self.0.clone(),
                })
            })
        }
    }

    struct Counting(AtomicUsize, Result<(Says, f64), &'static str>);
    impl Judge for Counting {
        fn judge<'a>(
            &'a self,
            _q: &'a Question,
            _r: &'a str,
        ) -> BoxFuture<'a, Result<Judged, JudgeFailed>> {
            self.0.fetch_add(1, Ordering::SeqCst);
            let r = self.1;
            Box::pin(async move {
                match r {
                    Ok((says, confidence)) => Ok(Judged {
                        says,
                        confidence,
                        usage: None,
                    }),
                    Err(code) => Err(JudgeFailed { code, usage: None }),
                }
            })
        }
    }

    fn verdict(o: &Outcome) -> (Verdict, Option<&'static str>) {
        match o {
            Outcome::Graded(g) => (g.verdict, g.reason),
            other => panic!("not graded: {other:?}"),
        }
    }

    #[tokio::test]
    async fn citation_check_runs_before_judge() {
        let j = Counting(AtomicUsize::new(0), Ok((Says::Same, 0.99)));
        let none = FixedAnswer(vec![], Duration::ZERO);
        let o = grade_one(&q(1), &none, &j).await;
        assert_eq!(verdict(&o), (Verdict::Rejected, Some("missing_citation")));
        let wrong = FixedAnswer(vec!["policy.shipping".into()], Duration::ZERO);
        let o = grade_one(&q(1), &wrong, &j).await;
        assert_eq!(verdict(&o), (Verdict::Rejected, Some("wrong_citation")));
        assert_eq!(j.0.load(Ordering::SeqCst), 0, "the judge is never asked");
        let right = FixedAnswer(vec!["Policy.Returns".into()], Duration::ZERO);
        let o = grade_one(&q(1), &right, &j).await;
        assert_eq!(verdict(&o), (Verdict::Pass, None));
        assert_eq!(j.0.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn laya_down_is_pending_not_pass() {
        let a = FixedAnswer(vec!["policy.returns".into()], Duration::ZERO);
        for j in [
            Counting(AtomicUsize::new(0), Err("unreachable")),
            Counting(AtomicUsize::new(0), Ok((Says::Partly, 0.9))),
            Counting(AtomicUsize::new(0), Ok((Says::Same, 0.3))),
        ] {
            assert_eq!(
                verdict(&grade_one(&q(1), &a, &j).await),
                (Verdict::Pending, None)
            );
        }
        assert_eq!(
            verdict(&grade_one(&q(1), &a, &NoJudge).await),
            (Verdict::Pending, None)
        );
        let no = Counting(AtomicUsize::new(0), Ok((Says::Different, 0.9)));
        assert_eq!(
            verdict(&grade_one(&q(1), &a, &no).await),
            (Verdict::Rejected, Some("incorrect"))
        );
    }

    #[tokio::test]
    async fn budget_leaves_rest_pending() {
        let a = Arc::new(FixedAnswer(
            vec!["policy.returns".into()],
            Duration::from_millis(150),
        ));
        let j = Arc::new(Counting(AtomicUsize::new(0), Ok((Says::Same, 0.9))));
        let qs: Vec<Question> = (0..6).map(q).collect();
        let limits = Limits {
            concurrency: 2,
            per_question: Duration::from_secs(5),
            budget: Some(Duration::from_millis(200)),
        };
        let out = grade(&qs, a, j, limits).await;
        assert_eq!(out.len(), 6);
        let graded = out
            .iter()
            .filter(|o| matches!(o, Outcome::Graded(_)))
            .count();
        let unreached = out
            .iter()
            .filter(|o| matches!(o, Outcome::NotReached))
            .count();
        assert!(graded >= 2 && unreached >= 1, "{out:?}");
    }

    #[test]
    fn ranking_puts_high_score_tenant_hits_first_and_cites_only_top_hits() {
        let base1 = hit(
            1,
            "Base accessibility guidance",
            "guide.accessibility",
            0.42,
        );
        let base2 = hit(2, "Base opening hours", "base.hours", 0.55);
        let web1 = hit(
            3,
            "Our website returns policy: 30 days.",
            "Website returns",
            0.93,
        );
        let web2 = hit(4, "Website delivery costs", "Website delivery", 0.88);
        let web3 = hit(5, "Website contact page", "Website contact", 0.80);
        let low = hit(6, "Low score document", "Other doc", 0.20);
        let answer = compose_answer(vec![
            leaf_answer(vec![base1, base2]),
            leaf_answer(vec![web1, web2, web3, low]),
        ])
        .expect("answer");
        let lines: Vec<&str> = answer.response.split("\n\n").collect();
        assert_eq!(lines.len(), TOP_HITS, "{lines:?}");
        assert_eq!(lines[0], "Our website returns policy: 30 days.");
        assert_eq!(lines[1], "Website delivery costs");
        assert_eq!(lines[2], "Website contact page");
        assert_eq!(
            answer.cited,
            ["Website returns", "Website delivery", "Website contact"],
            "cited names only the documents of the top hits, never every hit"
        );
    }

    #[test]
    fn rerank_score_wins_over_dense_when_ranking_across_kinds() {
        // rerank 0.40 lowers the first hit below the dense-only second (0.50) while staying above the runtime
        // floor; rerank is the ranking score
        let reranked_low = hit_with_rerank(1, "First", "First doc", 0.95, 0.40);
        let dense_only = hit(2, "Second", "Second doc", 0.50);
        let answer = compose_answer(vec![leaf_answer(vec![reranked_low, dense_only])]).unwrap();
        assert!(answer.response.starts_with("Second"), "{}", answer.response);
        assert_eq!(answer.cited[0], "Second doc");
    }

    #[test]
    fn a_nan_score_is_dropped_like_the_runtime_floor() {
        let mut nan = hit(1, "NaN scored passage", "NaN doc", 0.0);
        nan.scores.dense = Some(f32::NAN);
        assert_eq!(
            compose_answer(vec![leaf_answer(vec![nan])]).unwrap(),
            Answer {
                response: String::new(),
                cited: Vec::new()
            }
        );
    }

    #[test]
    fn hits_below_the_runtime_floor_are_not_passages() {
        let weak = hit(1, "Weakly matching pack guidance", "Guide", 0.20);
        let negative = hit(2, "Unrelated pack", "Pack", -0.05);
        assert_eq!(
            compose_answer(vec![leaf_answer(vec![weak.clone(), negative.clone()])]).unwrap(),
            Answer {
                response: String::new(),
                cited: Vec::new()
            }
        );
        let strong = hit(3, "Returns take 30 days.", "Returns policy", 0.85);
        let answer = compose_answer(vec![leaf_answer(vec![weak, negative, strong])]).unwrap();
        assert_eq!(answer.response, "Returns take 30 days.");
        assert_eq!(answer.cited, ["Returns policy"]);
    }

    #[test]
    fn duplicate_hits_across_kinds_are_quoted_and_cited_once() {
        let a = hit(1, "Returns take 30 days.", "Returns policy", 0.9);
        let b = hit(2, "Returns take 30 days.", "Returns policy", 0.85);
        let c = hit(3, "Other policy", "Other", 0.7);
        let answer = compose_answer(vec![leaf_answer(vec![a]), leaf_answer(vec![b, c])]).unwrap();
        assert_eq!(
            answer.response.matches("Returns take 30 days.").count(),
            1,
            "{}",
            answer.response
        );
        assert_eq!(answer.cited, ["Returns policy", "Other"]);
    }

    #[test]
    fn any_failed_kind_fails_the_answer() {
        let web = hit(1, "Returns take 30 days.", "Returns policy", 0.9);
        // a partial answer over the kinds that succeeded can cite the wrong source: never answer with it
        assert_eq!(
            compose_answer(vec![Err("rate_limited"), leaf_answer(vec![web])]).unwrap_err(),
            "rate_limited"
        );
        assert_eq!(
            compose_answer(vec![Err("rate_limited"), Err("unavailable")]).unwrap_err(),
            "unavailable"
        );
        let empty: Vec<Result<LeafSetAnswer, &'static str>> = Vec::new();
        assert_eq!(
            compose_answer(empty).unwrap(),
            Answer {
                response: String::new(),
                cited: Vec::new()
            }
        );
    }

    #[tokio::test]
    async fn kind_searches_stay_within_the_strata_concurrency_budget() {
        const {
            assert!(
                CONCURRENCY * KIND_CONCURRENCY <= STRATA_QUERY_LIMIT,
                "a grid may issue at most STRATA_QUERY_LIMIT concurrent strata queries"
            );
        }
        let kinds: Vec<(String, String)> = (0..8)
            .map(|i| ("support".to_string(), format!("k{i}")))
            .collect();
        let active = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let out = search_kinds(&kinds, |_stage, _kind| {
            let active = Arc::clone(&active);
            let peak = Arc::clone(&peak);
            async move {
                let now = active.fetch_add(1, Ordering::SeqCst) + 1;
                peak.fetch_max(now, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(10)).await;
                active.fetch_sub(1, Ordering::SeqCst);
                now
            }
        })
        .await;
        assert_eq!(out.len(), 8);
        assert!(
            peak.load(Ordering::SeqCst) <= KIND_CONCURRENCY,
            "peak in-flight kind searches {} exceeds {KIND_CONCURRENCY}",
            peak.load(Ordering::SeqCst)
        );
    }

    #[test]
    fn multilingual_hits_are_filtered_to_the_job_language() {
        let en_src = Uuid::from_u128(11);
        let fr_src = Uuid::from_u128(12);
        let mut sources: HashMap<Uuid, String> = HashMap::new();
        sources.insert(en_src, "en".into());
        sources.insert(fr_src, "fr".into());
        let en: Hit = serde_json::from_value(json!({
            "chunk_id": Uuid::from_u128(1), "document_id": Uuid::from_u128(1001),
            "text": "Merqi runs your revenue motion.", "source": "website",
            "title": "Merqi", "scores": {"dense": 0.8}, "source_id": en_src.to_string(),
        }))
        .unwrap();
        let fr: Hit = serde_json::from_value(json!({
            "chunk_id": Uuid::from_u128(2), "document_id": Uuid::from_u128(1002),
            "text": "Merqi pilote votre moteur de revenus.", "source": "website",
            "title": "Merqi", "scores": {"dense": 0.9}, "source_id": fr_src.to_string(),
        }))
        .unwrap();
        let pack: Hit = serde_json::from_value(json!({
            "chunk_id": Uuid::from_u128(3), "document_id": Uuid::from_u128(1003),
            "text": "Policy text.", "source": "pack", "title": "base/policy@1",
            "scores": {"dense": 0.7}, "layer": "platform", "pack": "base/policy@1",
        }))
        .unwrap();
        let upload = Uuid::from_u128(5);
        let mut uploads: HashMap<Uuid, String> = HashMap::new();
        uploads.insert(upload, "nl".into());
        let nl: Hit = serde_json::from_value(json!({
            "chunk_id": Uuid::from_u128(4), "document_id": Uuid::from_u128(1004),
            "text": "Merqi stuurt je omzet.", "source": "upload",
            "title": "Merqi", "scores": {"dense": 0.6},
            "source_id": format!("upload:{upload}"),
        }))
        .unwrap();
        let out = filter_language(
            vec![leaf_answer(vec![en, fr, pack, nl])],
            "en",
            &uploads,
            &sources,
        );
        let hits = &out[0].as_ref().unwrap().resp.results;
        let texts: Vec<&str> = hits.iter().map(|h| h.text.as_str()).collect();
        assert_eq!(texts, ["Merqi runs your revenue motion.", "Policy text."]);
    }

    #[test]
    fn judge_reply_decodes() {
        let v = json!({"model": "laya-x-1", "answers": {JUDGE_KEY: {"choice": "yes", "confidence": 0.8}},
                       "usage": {"input_tokens": 12, "output_tokens": 3}});
        let (says, c, i, o, m) = decode_judge(&v).unwrap();
        assert_eq!((says, i, o), (Says::Same, 12, 3));
        assert!((c - 0.8).abs() < 1e-9);
        assert_eq!(m.as_deref(), Some("laya-x-1"));
        assert!(decode_judge(&json!({"answers": {}})).is_none());
        let body = judge_request("m", &q(1), "r");
        assert_eq!(body["questions"][JUDGE_KEY]["type"], "choice");
        assert!(
            body["questions"][JUDGE_KEY]["instructions"]
                .as_str()
                .unwrap()
                .contains("same answer")
        );
        let behavioral = Question {
            behavior: true,
            ..q(2)
        };
        let body = judge_request("m", &behavioral, "r");
        assert!(
            body["questions"][JUDGE_KEY]["instructions"]
                .as_str()
                .unwrap()
                .contains("what a correct reply does")
        );
    }

    #[test]
    fn openai_judge_request_carries_the_rubric_json_mode_and_internal_thinking_off() {
        let behavioral = Question {
            behavior: true,
            ..q(3)
        };
        let body = openai_judge_request("tier-flash", &behavioral, "the reply", true);
        assert_eq!(body["model"], json!("tier-flash"));
        assert_eq!(body["temperature"], json!(0));
        assert_eq!(body["response_format"], json!({"type": "json_object"}));
        assert_eq!(body["max_tokens"], json!(OPENAI_JUDGE_MAX_TOKENS));
        assert_eq!(
            body["chat_template_kwargs"],
            json!({"enable_thinking": false})
        );
        assert_eq!(body["messages"][0]["role"], json!("system"));
        assert_eq!(body["messages"][1]["role"], json!("user"));
        let system = body["messages"][0]["content"].as_str().unwrap();
        assert!(system.contains("what a correct reply does"), "{system}");
        assert!(system.contains("assistant would call"), "{system}");
        let user = body["messages"][1]["content"].as_str().unwrap();
        assert!(user.contains("How long do I have to return?"), "{user}");
        assert!(user.contains("30 days"), "{user}");
        assert!(user.contains("the reply"), "{user}");
        let plain = openai_judge_request("m", &q(4), "r", false);
        assert!(plain.get("chat_template_kwargs").is_none());
        assert!(
            plain["messages"][0]["content"]
                .as_str()
                .unwrap()
                .contains("same answer")
        );
        assert!(
            !plain["messages"][0]["content"]
                .as_str()
                .unwrap()
                .contains("assistant would call")
        );
    }

    #[test]
    fn openai_judge_content_decodes_choices_fences_and_rejects_garbage() {
        for (content, says, confidence) in [
            (r#"{"choice":"yes","confidence":0.9}"#, Says::Same, 0.9),
            (
                r#"{"choice": "partly", "confidence": 0.5}"#,
                Says::Partly,
                0.5,
            ),
            (r#"{"choice":"no","confidence":1}"#, Says::Different, 1.0),
            (
                "```json\n{\"choice\":\"yes\",\"confidence\":0.7}\n```",
                Says::Same,
                0.7,
            ),
            (
                "Sure:\n{\"choice\":\"no\",\"confidence\":0.8}\nThanks",
                Says::Different,
                0.8,
            ),
        ] {
            let (s, c) = decode_openai_judge_content(content).expect(content);
            assert_eq!(s, says, "{content}");
            assert!((c - confidence).abs() < 1e-9, "{content}: {c}");
        }
        for bad in [
            "not json",
            "{\"choice\":\"maybe\",\"confidence\":0.5}",
            "{\"choice\":\"yes\"}",
            "{}",
        ] {
            assert!(decode_openai_judge_content(bad).is_none(), "{bad}");
        }
        for (content, expected) in [
            ("{\"choice\":\"yes\",\"confidence\":1.5}", 1.0),
            ("{\"choice\":\"yes\",\"confidence\":-0.1}", 0.0),
            ("{\"choice\":\"yes\",\"confidence\":42}", 1.0),
        ] {
            let (says, confidence) = decode_openai_judge_content(content).expect(content);
            assert_eq!(says, Says::Same, "{content}");
            assert!(
                (confidence - expected).abs() < 1e-9,
                "{content}: {confidence}"
            );
        }
    }

    #[tokio::test]
    async fn openai_judge_posts_json_mode_to_chat_completions_and_meters_usage() {
        let seen: Arc<std::sync::Mutex<Vec<(axum::http::HeaderMap, Value)>>> = Arc::default();
        let seen2 = seen.clone();
        let app = axum::Router::new().route(
            "/v1/chat/completions",
            axum::routing::post(
                move |headers: axum::http::HeaderMap, axum::Json(body): axum::Json<Value>| {
                    let seen = seen2.clone();
                    async move {
                        seen.lock().unwrap().push((headers, body));
                        axum::Json(json!({
                            "model": "tier-flash",
                            "choices": [{"message": {"role": "assistant", "content":
                                "{\"choice\":\"partly\",\"confidence\":0.42}"}}],
                            "usage": {"prompt_tokens": 41, "completion_tokens": 7},
                        }))
                    }
                },
            ),
        );
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
        crate::services::policy::allow_test_loopback_port(addr.port());
        let tenant = Uuid::new_v4();
        let provider_id = Uuid::new_v4();
        let r = ResolvedLlm {
            provider_id: Some(provider_id),
            base_url: format!("http://{addr}/v1"),
            model: "tier-flash".into(),
            kind: Kind::Openai,
            funding: "tenant_byo",
            key: Some(llm::LlmKey::new("judge-token")),
            voice: None,
            effective_tenant: None,
            actor: None,
            tenant_licence: None,
            api_format: "openai_chat".into(),
            service: "decision_model".into(),
        };
        let judge = OpenAiJudge::for_resolved(&r, &netguard::Policy::default(), tenant)
            .await
            .expect("client builds");
        let behavior = Question {
            behavior: true,
            ..q(5)
        };
        let got = judge
            .judge(&behavior, "You have 30 days.")
            .await
            .expect("judged");
        assert_eq!(got.says, Says::Partly);
        assert!((got.confidence - 0.42).abs() < 1e-9);
        let u = got.usage.expect("usage");
        assert_eq!(u.provider_id, provider_id.to_string());
        assert_eq!(u.model, "tier-flash");
        assert_eq!(u.funding, "tenant_byo");
        assert_eq!((u.tokens_in, u.tokens_out), (41, 7));
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        let hdr = |k: &str| {
            seen[0]
                .0
                .get(k)
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned)
        };
        assert_eq!(hdr("authorization").as_deref(), Some("Bearer judge-token"));
        assert!(
            hdr("x-effective-tenant-id").is_none(),
            "a BYO service never receives platform identity headers"
        );
        let body = &seen[0].1;
        assert_eq!(body["model"], json!("tier-flash"));
        assert_eq!(body["temperature"], json!(0));
        assert_eq!(body["response_format"], json!({"type": "json_object"}));
        assert!(body.get("chat_template_kwargs").is_none());
        assert!(
            body["messages"][1]["content"]
                .as_str()
                .unwrap()
                .contains("How long do I have to return?")
        );
    }
}
