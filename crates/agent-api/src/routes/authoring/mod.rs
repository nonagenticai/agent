//! Job Authoring Assistant routes — unversioned `/api/authoring/...` (DESIGN.md §5.5):
//!
//! - sessions/messages/questions: `sessions.rs` (slice S1)
//! - chat attachments: `files.rs` (slice S2)
//! - proposal accept: `synthesis.rs` (slice S4)
//! - portfolio analyse: `portfolio.rs` (slice S5)
use axum::Router;

use crate::state::AppState;

pub mod files;
pub mod portfolio;
pub mod sessions;
pub mod synthesis;

pub fn routes() -> Router<AppState> {
    Router::new()
        .merge(sessions::routes())
        .merge(files::routes())
        .merge(synthesis::routes())
        .merge(portfolio::routes())
}
