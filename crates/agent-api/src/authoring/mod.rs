//! Job Authoring Assistant (docs/plans/job-authoring-assistant/DESIGN.md).
//!
//! A tenant-admin chat that analyses a request plus uploaded files, classifies the industry and
//! department with evidence, synthesises a job proposal from platform material, records open
//! doubts as blocking questions, and advises on split/combine for existing jobs.
//!
//! The assistant writes only the six `authoring_*` tables (0285). Every job-configuration change
//! happens on proposal accept through the ordinary D54 handlers (`design::track`), never here.
pub mod classify;
pub mod engine;
pub mod ingest;
pub mod llm;
pub mod portfolio;
pub mod prompts;
pub mod session;
pub mod store;
pub mod synthesis;
pub mod types;
