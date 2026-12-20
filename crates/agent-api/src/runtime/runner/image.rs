//! `image.generate` (K49 built-in): text-to-image through the conveyor's Jeveration action
//! (`media.jeveration_text_to_image`).
//!
//! The rendered PNG is stored as a conversation attachment through the one attachment store
//! ([`crate::attachments::store`]): artifact_service holds the bytes (scanned by ClamAV, the same gate as every
//! upload) and `conversation_attachment` holds the metadata; the attachment is linked to an `agent` message of the
//! conversation so the web chat history, the AG-UI result and the staff transcript all carry it as an
//! [`AttachmentRef`]. After the commit the frame is published on the conversation's own stream: the web chat customer
//! stream ([`crate::conversations::webchat_stream::published_with_attachments`]) or the staff test chat's feed
//! ([`crate::conversations::staff::publish`]).
//!
//! The runner's `agent_runtime` role cannot open the tenant's stored licence: the artifact upload presents a minted
//! per-tenant [`App::Agent`](crate::tenants::app_licence::App::Agent) bearer
//! ([`crate::conveyor::artifacts_licence`]), exactly as the download of `drawing.vectorise` does. The conveyor call
//! itself uses the tenant's [`App::Conveyor`](crate::tenants::app_licence::App::Conveyor) licence bearer.
//!
//! The model's view of the answer is metadata and the attachment reference only: the rendered bytes, the conveyor's
//! passthrough `image_b64` and the host's `cuda` detail never enter the operation output.
use serde_json::{Map, Value, json};

use super::Runner;
use super::ops::{OpOutcome, OpState, failed, outcome};
use crate::attachments::AttachmentRef;
use crate::attachments::store::{Direction, NewAttachment, PgAttachmentStore, link_to_message};
use crate::channels::webchat::CHANNEL;
use crate::conversations::edge_link::DeliverKind;
use crate::conversations::{staff, store, webchat_stream};
use crate::interaction::Scope;
use crate::runtime::domain::OpCall;

impl Runner {
    /// `image.generate {prompt, seed?}`: validate (prompt 1..=4000 characters, seed a non-negative integer), render
    /// through the conveyor, store the PNG as a conversation attachment linked to an agent message, publish the
    /// conversation's frame, and answer the attachment reference and render metadata. A busy/cooldown host is
    /// `image_throttled` (a clear retryable message, never retried here).
    pub(super) async fn image_generate(
        &self,
        call: &OpCall,
        input: &Map<String, Value>,
    ) -> OpOutcome {
        // 1. Input: the prompt (1..=4000 characters, the host's cap) and an optional non-negative integer seed.
        let Some(prompt) = input.get("prompt").and_then(Value::as_str) else {
            return failed("invalid_input", "image.generate needs a prompt.");
        };
        let prompt = prompt.trim();
        if prompt.is_empty() {
            return failed("invalid_input", "image.generate needs a prompt.");
        }
        let chars = prompt.chars().count();
        if chars > crate::conveyor::PROMPT_MAX_CHARS {
            return failed(
                "invalid_input",
                format!(
                    "the prompt is {chars} characters; at most {} are accepted.",
                    crate::conveyor::PROMPT_MAX_CHARS
                ),
            );
        }
        let seed = match input.get("seed") {
            None | Some(Value::Null) => None,
            Some(v) => match v.as_u64() {
                Some(s) => Some(s),
                None => return failed("invalid_input", "seed must be a non-negative integer."),
            },
        };
        // 2. The conveyor (the tenant's App::Conveyor licence bearer): the action renders and stores the PNG as a
        //    tenant document; the client fetches the bytes from that document.
        let conveyor =
            match crate::conveyor::ConveyorClient::for_tenant(&self.st, self.scope.tenant).await {
                Ok(c) => c,
                Err(e) => return failed(e.code(), e.to_string()),
            };
        let image = match conveyor.jeveration_text_to_image(prompt, seed).await {
            Ok(i) => i,
            Err(e) => return failed(e.code(), e.to_string()),
        };
        let crate::conveyor::GeneratedImage {
            bytes,
            document,
            width: host_width,
            height: host_height,
            seed: host_seed,
            elapsed_ms,
        } = image;
        // 3. The one safe gate for untrusted bytes (magic bytes, size cap, metadata-stripping re-encode): CPU-bound,
        //    so on the blocking pool.
        let accepted = match tokio::task::spawn_blocking(move || {
            crate::attachments::validate::accept(&bytes, "generated.png")
        })
        .await
        {
            Ok(Ok(a)) => a,
            Ok(Err(r)) => {
                return failed(
                    "image_refused",
                    format!("the generated image was refused: {}", r.0),
                );
            }
            Err(e) => {
                return failed(
                    "image_refused",
                    format!("the generated image could not be checked: {e}"),
                );
            }
        };
        // 4. The artifact bearer (minted per call, never stored or logged) and the job-scoped transaction that stores
        //    the attachment row and the agent message that carries it.
        let lic = match crate::conveyor::artifacts_licence(&self.st, self.scope.tenant).await {
            Ok(l) => l,
            Err(e) => return failed(e.code(), e.to_string()),
        };
        let (mut tx, job) = match self.begin().await {
            Ok(x) => x,
            Err(e) => {
                return failed(
                    "upstream_unavailable",
                    format!("the conversation could not be read: {e:#}"),
                );
            }
        };
        let attachments = PgAttachmentStore::for_state(&self.st);
        let meta = match attachments
            .put_with(
                &mut tx,
                &lic,
                NewAttachment {
                    conversation_id: &call.conversation_id,
                    direction: Direction::Agent,
                    created_by: "agent",
                    accepted: &accepted,
                },
            )
            .await
        {
            Ok(m) => m,
            Err(e) => return failed(e.code(), e.to_string()),
        };
        // The agent message the image is sent with (an empty text carrying the attachment: the customer reads the
        // image, not a caption the model did not write). History, AG-UI and the staff transcript read it by message.
        let stored = match store::append(
            &mut tx,
            store::NewMessage {
                job_id: job.id,
                conversation_id: &call.conversation_id,
                role: "agent",
                author: "agent",
                text: "",
                case_id: Some(&call.case_id),
                external_id: None,
            },
        )
        .await
        {
            Ok(Some(s)) => s,
            Ok(None) => {
                drop(tx);
                attachments
                    .abandon_upload_with(&lic, meta.id, meta.artifact_id)
                    .await;
                return failed(
                    "upstream_unavailable",
                    "the image message could not be stored.",
                );
            }
            Err(e) => {
                drop(tx);
                attachments
                    .abandon_upload_with(&lic, meta.id, meta.artifact_id)
                    .await;
                return failed(
                    "upstream_unavailable",
                    format!("the image message could not be stored: {e}"),
                );
            }
        };
        if let Err(e) = link_to_message(
            &mut tx,
            &call.conversation_id,
            stored.message_id,
            &[meta.id],
        )
        .await
        {
            drop(tx);
            attachments
                .abandon_upload_with(&lic, meta.id, meta.artifact_id)
                .await;
            return failed(
                "upstream_unavailable",
                format!("the image could not be attached to its message: {e}"),
            );
        }
        // What the feed frames need, read inside the same transaction (the rows are uncommitted but visible).
        let channel = match store::conversation(&mut tx, &call.conversation_id).await {
            Ok(Some(c)) => c.channel,
            Ok(None) => {
                drop(tx);
                attachments
                    .abandon_upload_with(&lic, meta.id, meta.artifact_id)
                    .await;
                return failed(
                    "upstream_unavailable",
                    "the conversation could not be read.",
                );
            }
            Err(e) => {
                drop(tx);
                attachments
                    .abandon_upload_with(&lic, meta.id, meta.artifact_id)
                    .await;
                return failed(
                    "upstream_unavailable",
                    format!("the conversation could not be read: {e}"),
                );
            }
        };
        let cref = match store::customer_ref(&mut tx, &call.conversation_id).await {
            Ok(c) => c.map(|(c, _)| c),
            Err(e) => {
                drop(tx);
                attachments
                    .abandon_upload_with(&lic, meta.id, meta.artifact_id)
                    .await;
                return failed(
                    "upstream_unavailable",
                    format!("the conversation could not be read: {e}"),
                );
            }
        };
        let view = match store::message_view(&mut tx, stored.message_id).await {
            Ok(v) => v,
            Err(e) => {
                drop(tx);
                attachments
                    .abandon_upload_with(&lic, meta.id, meta.artifact_id)
                    .await;
                return failed(
                    "upstream_unavailable",
                    format!("the image message could not be read: {e}"),
                );
            }
        };
        if let Err(e) = tx.commit().await {
            attachments
                .abandon_upload_with(&lic, meta.id, meta.artifact_id)
                .await;
            return failed(
                "upstream_unavailable",
                format!("the image message could not be stored: {e:#}"),
            );
        }
        // 5. Publish on the conversation's own stream (after the commit, like the other producers): the web chat
        //    customer stream or the staff test chat's feed. Other channels carry the stored attachment in the
        //    transcript and its download routes; they get no image frame here.
        let scope = Scope {
            tenant: self.scope.tenant,
            job_id: job.id,
            job_key: job.key.clone(),
        };
        let frame_id = stored.message_id.to_string();
        let refs = vec![AttachmentRef::from(&meta)];
        if channel == CHANNEL
            && let Some(cref) = cref.as_ref().filter(|c| c.channel == CHANNEL)
        {
            webchat_stream::published_with_attachments(
                &self.st,
                &scope,
                &call.conversation_id,
                cref,
                DeliverKind::Text,
                "",
                None,
                &frame_id,
                &refs,
                None,
            )
            .await;
        } else if channel == "staff" {
            let frame = staff::message_frame(&call.conversation_id, &view, "agent", stored.at_ms);
            staff::publish(&self.st, &scope, &call.conversation_id, "message", frame).await;
        }
        // 6. The model's view: metadata and the attachment reference only — never the image bytes, `image_b64` or
        //    the host's `cuda` detail.
        let mut out = Map::new();
        out.insert("attachment".into(), json!(AttachmentRef::from(&meta)));
        out.insert("document".into(), json!(document.to_string()));
        out.insert("message_id".into(), json!(stored.message_id.to_string()));
        if let Some(w) = accepted.width.or(host_width) {
            out.insert("width".into(), json!(w));
        }
        if let Some(h) = accepted.height.or(host_height) {
            out.insert("height".into(), json!(h));
        }
        if let Some(s) = host_seed.or(seed) {
            out.insert("seed".into(), json!(s));
        }
        if let Some(ms) = elapsed_ms {
            out.insert("elapsed_ms".into(), json!(ms));
        }
        outcome(OpState::Ok, None, None, out)
    }
}
