//! Slice S1 — session, message, question routes (owned by slice S1).
use axum::Router;

use crate::state::AppState;

pub fn routes() -> Router<AppState> {
    Router::new()
}
