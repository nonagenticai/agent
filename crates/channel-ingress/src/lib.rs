#![forbid(unsafe_code)]
//! `channel-ingress`: the shared public channel webhook ingress (`channels.nonagentic.ai`).
//!
//! One hardened surface for provider webhooks, routed per binding to the product that owns it
//! (`docs/channel-ingress.md`, owner decisions 2026-12-31):
//!
//! ```text
//! POST /api/{kind}/webhook/{binding_id}  (kind = telegram in Phase 1)
//!   kind supported? → optional IP allow-list → per-IP token bucket → route table lookup
//!   → per-binding token bucket → 256 KiB body cap → update_id dedupe
//!   → forward raw body + Content-Type + X-* headers to the owning product's inbound path
//!   → relay 2xx / map upstream failures so Telegram retries (never 200 on a non-2xx)
//! ```
//!
//! The binding id is a routing key, not a secret: each product keeps its own authentication, allow-lists, command
//! grammar and persisted idempotency. Unknown, disabled or invalid bindings are a uniform 200 no-op (no existence
//! oracle for Telegram). The route table comes from a mounted JSON file (`INGRESS_ROUTES_FILE`) and hot-reloads;
//! `RouteRegistry` is the seam a Phase 2 database-backed registry replaces.
pub mod cidr;
pub mod config;
pub mod dedupe;
pub mod limits;
pub mod proxy;
pub mod routes;
pub mod server;

pub use config::Config;
pub use routes::{FileRouteRegistry, Product, Route, RouteRegistry, RouteTable, TableRegistry};
pub use server::{AppState, router};
