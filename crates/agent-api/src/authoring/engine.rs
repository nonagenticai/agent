//! Slice S1 — authoring turn engine: bounded tool loop, model call through the tenant's
//! `generator` provider (`Use::Generator`), tool-call parsing and input filtering, SSE/JSON turn
//! result, metering with `usage_event.source = 'authoring'`.
