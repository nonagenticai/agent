//! Slice S2 — chat attachment upload route (owned by slice S2).
use axum::Router;

use crate::state::AppState;

pub fn routes() -> Router<AppState> {
    Router::new()
}
