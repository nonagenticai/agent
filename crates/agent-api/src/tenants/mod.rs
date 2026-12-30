//! Tenant lifecycle (B1 T13): create / import, suspend / resume, offboard ([`lifecycle`]); the routes are
//! crate::routes::tenants. [`offboarder`]: who may call the offboard route. [`app_licence`]: a tenant's own licence
//! token for each platform app (strata-rag, strata-ingest; inference-router only for a tenant that was granted it).
pub mod app_licence;
pub mod erase;
pub mod lifecycle;
pub mod offboarder;
