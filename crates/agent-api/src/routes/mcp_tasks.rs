//! The job's MCP tasks and tools (crate::mcp_client): `mcpTasks`, `mcpTask`, `answerMcpTask`, `cancelMcpTask` over
//! `mcp_tasks` / `mcp_task_answers` (0240), and `mcpTools`, the MCP server's catalog for the tenant.
//!
//! `GET /api/jobs/{job}/mcp-tools` is the **server catalog**, not the job's allowed tool list: the route is
//! job-scoped only for tenancy/authorisation (the caller must be able to read that job), and the same server tools
//! come back for every job of the tenant. A job's own operations are its compiled release/design (`GET
//! /api/jobs/{job}/operations`, `.../tools`). The answer names this with `"scope": "server_catalog"`.
//!
//! Reads are any member. Answering a task's question and cancelling a task are `operator`, and only a PERSON can do
//! either: the call goes to the MCP server as the tenant's agent (`agent:<tenant>`) on behalf of that person (`sub`). No
//! agent tool, operation or runner path reaches these handlers; the runner only starts tasks and polls them.
//!
//! Without `MCP_URL` the task reads and answers still work for a task whose row names a connector system; `tools`
//! is 503 `mcp_unconfigured`.
use axum::Router;
use axum::extract::State;
use axum::response::Json;
use axum::routing::{get, post};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::error::{ApiError, ApiJson, ApiPath, ApiQuery, ApiResult};
use crate::mcp_client::store::{self, AnswerInput};
use crate::mcp_client::tasks::StaffActor;
use crate::state::AppState;
use crate::tenancy::{JobMember, JobRequires, role};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/jobs/{job}/mcp-tasks", get(list))
        .route("/api/jobs/{job}/mcp-tasks/{task_id}", get(one))
        .route("/api/jobs/{job}/mcp-tasks/{task_id}/answers", post(answer))
        .route("/api/jobs/{job}/mcp-tasks/{task_id}/cancel", post(cancel))
        .route("/api/jobs/{job}/mcp-tools", get(tools))
}

/// The most tasks one read returns.
pub const TASKS_MAX: i64 = 100;

fn unconfigured() -> ApiError {
    ApiError::Unavailable(
        "mcp_unconfigured",
        "The MCP server is not configured on this platform.".into(),
        None,
    )
}

fn mcp(st: &AppState) -> ApiResult<&crate::connectors::transport::mcp::McpTransport> {
    st.connectors.mcp().ok_or_else(unconfigured)
}

#[derive(Deserialize)]
struct ListQuery {
    /// `true` (the default): only tasks that are still running or waiting for an answer.
    open: Option<bool>,
}

async fn list(
    JobMember(j): JobMember,
    State(st): State<AppState>,
    ApiQuery(q): ApiQuery<ListQuery>,
) -> ApiResult<Json<Value>> {
    let tasks = store::list(
        &st.db,
        j.t.tenant,
        j.job_id,
        q.open.unwrap_or(true),
        TASKS_MAX,
    )
    .await?;
    Ok(Json(json!({ "tasks": tasks })))
}

async fn one(
    JobMember(j): JobMember,
    State(st): State<AppState>,
    ApiPath((_, task_id)): ApiPath<(String, String)>,
) -> ApiResult<Json<Value>> {
    let task = store::one(&st.db, j.t.tenant, j.job_id, &task_id).await?;
    Ok(Json(
        serde_json::to_value(task).map_err(|e| ApiError::Internal(e.into()))?,
    ))
}

async fn answer(
    JobRequires(j, _): JobRequires<role::Operator>,
    State(st): State<AppState>,
    ApiPath((_, task_id)): ApiPath<(String, String)>,
    ApiJson(input): ApiJson<AnswerInput>,
) -> ApiResult<Json<Value>> {
    let clients = st.task_clients();
    let actor = StaffActor {
        tenant: j.t.tenant,
        staff_user: j.t.caller.sub.clone(),
    };
    let r = store::answer(&st.db, &clients, &actor, j.job_id, &task_id, &input, &[]).await?;
    Ok(Json(
        json!({ "sent": r.sent, "already_answered": r.already_answered }),
    ))
}

async fn cancel(
    JobRequires(j, _): JobRequires<role::Operator>,
    State(st): State<AppState>,
    ApiPath((_, task_id)): ApiPath<(String, String)>,
) -> ApiResult<Json<Value>> {
    let clients = st.task_clients();
    let sent = store::cancel(&st.db, &clients, j.t.tenant, j.job_id, &task_id).await?;
    Ok(Json(json!({ "sent": sent })))
}

/// Names `mcpTools` as the MCP server's catalog, not the job's configured operations.
pub const MCP_TOOLS_SCOPE: &str = "server_catalog";

/// The `mcpTools` answer. `scope` makes explicit that this is the MCP server's catalog for the tenant (every tool
/// the server offers), not the tools this job can invoke; `job` echoes the job whose tenancy authorised the read.
fn catalog_json(job: &str, tools: Option<Vec<Value>>, reason: Option<&str>) -> Value {
    match tools {
        Some(tools) => json!({
            "scope": MCP_TOOLS_SCOPE,
            "job": job,
            "available": true,
            "tools": tools,
        }),
        None => json!({
            "scope": MCP_TOOLS_SCOPE,
            "job": job,
            "available": false,
            "tools": [],
            "reason": reason,
        }),
    }
}

/// The MCP server's tools for this tenant (name, description, `_meta.operation`); `available: false` with no tools
/// when the server cannot be asked. See [`MCP_TOOLS_SCOPE`]: this is the server catalog, scoped to the job only for
/// authorisation/tenancy.
async fn tools(JobMember(j): JobMember, State(st): State<AppState>) -> ApiResult<Json<Value>> {
    let m = mcp(&st)?;
    Ok(Json(match m.tools(j.t.tenant).await {
        Ok(tools) => catalog_json(
            &j.job_key,
            Some(
                tools
                    .iter()
                    .map(|t| {
                        json!({
                            "name": t.name, "description": t.description, "operation": t.operation,
                        })
                    })
                    .collect(),
            ),
            None,
        ),
        Err(e) => {
            tracing::warn!(code = e.code, detail = %e.detail, "mcp: tools/list failed");
            catalog_json(&j.job_key, None, Some(e.code))
        }
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mcp_tools_answer_names_the_server_catalog() {
        let tools = vec![
            json!({"name": "coding_open_pr", "description": "Open a PR", "operation": "coding.open_pr"}),
        ];
        let ok = catalog_json("book_coach", Some(tools.clone()), None);
        assert_eq!(ok["scope"], "server_catalog");
        assert_eq!(ok["job"], "book_coach");
        assert_eq!(ok["available"], true);
        assert_eq!(ok["tools"], json!(tools));
        let unavailable = catalog_json("website_chat", None, Some("upstream_unavailable"));
        assert_eq!(unavailable["scope"], "server_catalog");
        assert_eq!(unavailable["available"], false);
        assert_eq!(unavailable["tools"], json!([]));
        assert_eq!(unavailable["reason"], "upstream_unavailable");
    }
}
