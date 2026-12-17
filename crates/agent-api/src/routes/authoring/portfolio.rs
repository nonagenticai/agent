//! Slice S5 — portfolio analyse route (owned by slice S5).
use axum::Router;

use crate::state::AppState;

pub fn routes() -> Router<AppState> {
    Router::new()
}
