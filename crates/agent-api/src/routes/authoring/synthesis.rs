//! Slice S4 — proposal accept route (owned by slice S4).
use axum::Router;

use crate::state::AppState;

pub fn routes() -> Router<AppState> {
    Router::new()
}
