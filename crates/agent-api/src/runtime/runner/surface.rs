//! `surface.show` (web presence): the built-in that gives the A2UI wire a producer.
//!
//! One authored, catalog-validated template ([`crate::interaction::surface_template`]) is rendered with the model's
//! typed values and published on the conversation's own stream through
//! [`crate::conversations::webchat_stream::published_surface`] (a web chat customer stream) or
//! [`crate::conversations::webchat_stream::published_staff_surface`] (the staff test chat), which stores the surface
//! before it ships the frame — so a reconnect replays it and an inbound action is validated against it. A channel
//! that cannot render a surface (Telegram, voice, an API caller) is refused with `unsupported_channel`. The model
//! never writes markup and never chooses a URL: the template fixes the components, the slot schema fixes the values.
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
        // The conversation's own channel: a surface is a stream frame for a channel that can render it — the public
        // web chat customer stream or the staff test chat's own feed, never a Telegram message. The conversation row
        // is the channel; an inbound customer ref on a channel that cannot render (e.g. Telegram) still refuses.
        let (channel, ref_channel) = {
            let (mut tx, _) = match self.begin().await {
                Ok(x) => x,
                Err(e) => {
                    return failed(
                        "upstream_unavailable",
                        format!("the conversation could not be read: {e:#}"),
                    );
                }
            };
            let conv = match store::conversation(&mut tx, &call.conversation_id).await {
                Ok(Some(c)) => c,
                Ok(None) => {
                    return failed(
                        "unsupported_channel",
                        "A surface is shown on a web chat or staff test chat conversation's own stream.",
                    );
                }
                Err(e) => {
                    return failed(
                        "upstream_unavailable",
                        format!("the conversation could not be read: {e}"),
                    );
                }
            };
            let ref_channel = match store::customer_ref(&mut tx, &call.conversation_id).await {
                Ok(c) => c.map(|(cref, _)| cref.channel),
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
            (conv.channel, ref_channel)
        };
        let renderable = (channel == CHANNEL || channel == "staff")
            && ref_channel
                .as_deref()
                .is_none_or(|c| c == CHANNEL || c == "staff");
        if !renderable {
            return failed(
                "unsupported_channel",
                "A surface is shown on a web chat or staff test chat conversation's own stream.",
            );
        }
        let scope = Scope {
            tenant: self.scope.tenant,
            job_id: job.id,
            job_key: job.key.clone(),
        };
        let published = if channel == "staff" {
            webchat_stream::published_staff_surface(
                &self.st,
                &scope,
                &call.conversation_id,
                &template.key,
                &payload,
                "",
            )
            .await
        } else {
            webchat_stream::published_surface(
                &self.st,
                &scope,
                &call.conversation_id,
                &channel,
                &template.key,
                &payload,
                "",
            )
            .await
        };
        // Stored before published: if the surface could not be persisted (or its payload was refused), the live
        // frame was not sent either, and the model sees the failure instead of a phantom "shown".
        if let Err(e) = published {
            return failed(
                "upstream_unavailable",
                format!("the surface could not be stored: {e}"),
            );
        }
        let mut out = Map::new();
        out.insert("surface_id".into(), json!(template.key));
        out.insert("status".into(), json!("shown"));
        outcome(OpState::Ok, None, None, out)
    }
}
