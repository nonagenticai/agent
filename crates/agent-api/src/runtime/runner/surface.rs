//! `surface.show` (web presence): the built-in that gives the A2UI wire a producer.
//!
//! One authored, catalog-validated template ([`crate::interaction::surface_template`]) is rendered with the model's
//! typed values and published on the conversation's own customer stream through
//! [`crate::conversations::webchat_stream::published_surface`], which stores the surface before it ships the frame —
//! so a reconnect replays it and an inbound action is validated against it. The model never writes markup and never
//! chooses a URL: the template fixes the components, the slot schema fixes the values.
use serde_json::{Map, Value, json};

use super::Runner;
use super::ops::{OpOutcome, OpState, failed, outcome};
use crate::channels::webchat::CHANNEL;
use crate::conversations::{store, webchat_stream};
use crate::design::JobRef;
use crate::interaction::Scope;
use crate::interaction::surface_template::{self, Refusal, SurfaceTemplate};
use crate::runtime::design::RuntimeDesign;
use crate::runtime::domain::OpCall;

impl Runner {
    /// `surface.show {template, params}`: validate, render, persist, publish. An undeclared template, values the
    /// schema refuses, or a conversation that is not a web chat are the three declared refusals; each publishes
    /// nothing and stores nothing.
    pub(super) async fn surface_show(
        &self,
        job: &JobRef,
        design: &RuntimeDesign,
        call: &OpCall,
        input: &Map<String, Value>,
    ) -> OpOutcome {
        let Some(key) = input
            .get("template")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|k| !k.is_empty())
        else {
            return failed("invalid_input", "surface.show needs a template key.");
        };
        let Some(template) = SurfaceTemplate::find(&design.surfaces, key) else {
            return failed(
                "unknown_template",
                format!("{key} is not a surface template of this job."),
            );
        };
        let params = match input.get("params") {
            None | Some(Value::Null) => Map::new(),
            Some(Value::Object(m)) => m.clone(),
            Some(_) => {
                return failed(
                    "invalid_input",
                    "params is an object of the template's slots.",
                );
            }
        };
        let data = match surface_template::data_model(template, &params) {
            Ok(d) => d,
            Err(Refusal::Template(m) | Refusal::Params(m)) => return failed("invalid_input", m),
        };
        let payload = template.payload(data);
        // the conversation's own channel: a surface is a customer-stream frame, never a Telegram message
        let cref = {
            let (mut tx, _) = match self.begin().await {
                Ok(x) => x,
                Err(e) => {
                    return failed(
                        "upstream_unavailable",
                        format!("the conversation could not be read: {e:#}"),
                    );
                }
            };
            let cref = match store::customer_ref(&mut tx, &call.conversation_id).await {
                Ok(c) => c,
                Err(e) => {
                    return failed(
                        "upstream_unavailable",
                        format!("the conversation could not be read: {e}"),
                    );
                }
            };
            if let Err(e) = tx.commit().await {
                return failed("upstream_unavailable", format!("{e:#}"));
            }
            cref
        };
        let Some((cref, _)) = cref.filter(|(c, _)| c.channel == CHANNEL) else {
            return failed(
                "unsupported_channel",
                "A surface is shown on a web chat conversation's own stream.",
            );
        };
        let scope = Scope {
            tenant: self.scope.tenant,
            job_id: job.id,
            job_key: job.key.clone(),
        };
        webchat_stream::published_surface(
            &self.st,
            &scope,
            &call.conversation_id,
            &cref,
            &template.key,
            &payload,
            "",
        )
        .await;
        let mut out = Map::new();
        out.insert("surface_id".into(), json!(template.key));
        out.insert("status".into(), json!("shown"));
        outcome(OpState::Ok, None, None, out)
    }
}
