//! Telegram worker-side connector (issue #275): handovers on a job with an enabled `telegram` worker binding open a
//! forum topic in the binding's supergroup (`settings.chat_id`), post the handover card into it, and route a staff
//! reply in that topic back through core's staff seam. One bot can serve several jobs in one supergroup: the bot's
//! webhook names one BYO binding, and a staff reply is resolved to its binding by the worker thread ref through
//! core (`GET /api/internal/channel/worker-binding`, crate::conversations::internal).
//!
//! - Binding: kind `telegram`, side `worker`, `external_id` = the bot id; credential `{bot_token, webhook_secret}`
//!   (the same shape as the customer connector, checked by the same rules); settings `chat_id` (the forum
//!   supergroup, a non-zero integer) and `staff` (an object of 1 to [`MAX_STAFF`] entries, `"<telegram user id>":
//!   "<agent member email>"`: the Telegram user ids that may answer and the member email each answers as; an
//!   object rather than `{user_id, email}` rows because a settings key may not contain `email`).
//! - `notify_worker` (the unbound connector, binding by `target.binding_id`): `createForumTopic` in `chat_id` (named
//!   after who the chat is with, [`topic_name`], at most [`MAX_TOPIC_NAME_CHARS`] characters), then `sendMessage` of
//!   the handover card ([`card_markdown`], one format for every channel) into the topic. The thread is
//!   `{chat}:{thread}` with route `{chat_id, message_thread_id, binding_id}`.
//! - Ingress (the bound connector, `for_binding`): a message in `chat_id` from a `staff` user id inside a forum topic
//!   (`is_topic_message` + `message_thread_id`) is `Ingress::Staff` with `in_thread = true`. Any other message in that
//!   group (an unknown user, the General topic, a service message, a bot) is acked and dropped: it never reaches the
//!   customer path. A message in another chat is not a staff call. A staff message whose whole trimmed text is a
//!   command (`/close`, `/auto`, `/block`; issue #303) is a [`StaffCommand`] instead of a reply: its text is dropped
//!   here so it can never be delivered to the visitor.
//! - [`ChannelConnector::close_thread`] (issue #303): after `/close` resolves the handover, `deleteForumTopic` removes
//!   the topic when the bot may (best effort; a refusal never undoes the close).
//! - `deliver`: the fixed confirmation text into the topic (`sendMessage`, HTML); `staff_email`: the mapped email.
//! - `worker_note`: an internal note into the topic (the visitor/assistant mirror of an open handover, `POST
//!   /internal/worker-note`): markdown rendered to Telegram HTML and chunked like every other worker text. Telegram
//!   has no lookup of a topic's messages, so `worker_note_exists` keeps the default (`Unsupported`).
//!
//! Message text is customer data: never in a log line, a metric label or an error. The bot token is part of every
//! Bot API URL, so no transport error is ever formatted and no URL is ever logged.
use std::collections::BTreeMap;
use std::sync::Arc;

use anyhow::{Context, Result};
use axum::http::Method;
use futures_util::future::BoxFuture;
use ring::hmac;
use serde_json::{Value, json};
use uuid::Uuid;

use super::bindings::{Binding, BindingStore};
use super::connector::{
    ChannelConnector, ChannelError, ChannelKind, ChannelStatus, ConversationRef, DeliveryReceipt,
    EdgeReply, Ingress, IngressAuth, IngressRequest, Outbound, Side, StaffInbound, outbound_text,
};
use super::core::{StaffCommand, VisitorCard, WorkerItem, WorkerTarget};
use super::telegram::{
    self, API_TIMEOUT, MAX_TEXT_CHARS, SECRET_HEADER, THREAD_KEY, TelegramConfig,
};
use super::{telegram_html, workers};

/// The most staff entries one binding's `settings.staff` holds.
pub const MAX_STAFF: usize = 20;
/// A forum topic name's limit (Telegram: 1 to 128 characters).
pub const MAX_TOPIC_NAME_CHARS: usize = 128;
/// The fixed label the webhook secret is MACed under, so a candidate is compared in constant time.
const SECRET_LABEL: &[u8] = b"agent-edge:telegram-worker:webhook-secret:v1";
/// How long the relay of a non-staff update to the binding's forward URL may take before the webhook gives up
/// (the webhook still acks Telegram; the relay is best effort).
const FORWARD_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
/// The longest `settings.forward_url` accepted.
pub const MAX_FORWARD_URL: usize = 512;

/// The bot's other consumer's webhook (issue #295): chat-bridge owns the bot's signup Approve/Reject buttons (and
/// its early-access buttons); this binding's webhook displaced chat-bridge's, so every update that is not a staff
/// reply here is relayed to that URL with that consumer's secret. `Debug` shows no secret.
#[derive(Clone)]
struct Forward {
    url: String,
    secret: String,
}

/// `settings.forward_url` + `credential.forward_secret`: the relay target. Both are required — a partial pair is no
/// relay. An `https://` URL of at most [`MAX_FORWARD_URL`] characters and a valid webhook secret (the same shape the
/// Bot API accepts for `secret_token`, sent as `X-Telegram-Bot-Api-Secret-Token`).
fn forward_of(binding: &Binding) -> Option<Forward> {
    let url = binding
        .settings
        .get("forward_url")?
        .as_str()?
        .trim()
        .to_string();
    if !url.starts_with("https://") || url.len() > MAX_FORWARD_URL {
        return None;
    }
    let secret = binding
        .credential
        .as_ref()?
        .get("forward_secret")?
        .trim()
        .to_string();
    if !telegram::valid_webhook_secret(&secret) {
        return None;
    }
    Some(Forward { url, secret })
}

/// One worker binding's bot credential, supergroup and staff map. `Debug` shows no secret.
#[derive(Clone)]
struct WorkerBot {
    /// The binding's `external_id` (the bot id).
    bot_id: String,
    token: String,
    secret_key: hmac::Key,
    secret_tag: Vec<u8>,
    /// `settings.chat_id`, canonical decimal string.
    chat_id: String,
    /// Telegram user id → the agent member email that user answers as.
    staff: BTreeMap<i64, String>,
    /// The bot's other consumer's webhook, when the binding names one (`settings.forward_url` +
    /// `credential.forward_secret`): every update that is not a staff reply here is relayed there.
    forward: Option<Forward>,
}

impl std::fmt::Debug for WorkerBot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WorkerBot")
            .field("bot_id", &self.bot_id)
            .field("staff", &self.staff.len())
            .field("forward", &self.forward.is_some())
            .finish_non_exhaustive()
    }
}

/// A staff command typed as the whole trimmed text of a message in a handover topic (issue #303). Only the exact
/// command token matches: text that merely starts with a slash (`/hello`, `/close please`) stays a reply.
pub fn parse_command(text: &str) -> Option<StaffCommand> {
    match text.trim() {
        "/close" => Some(StaffCommand::Close),
        "/auto" => Some(StaffCommand::Auto),
        "/block" => Some(StaffCommand::Block),
        _ => None,
    }
}

/// `settings.chat_id`: a non-zero integer (or its decimal string), canonicalised.
pub fn chat_id_of(settings: &Value) -> Option<String> {
    let v = settings.get("chat_id")?;
    let n = v
        .as_i64()
        .or_else(|| v.as_str()?.trim().parse().ok())
        .filter(|n| *n != 0)?;
    let s = n.to_string();
    telegram::valid_chat_id(&s).then_some(s)
}

/// `settings.staff`: the valid `"<telegram user id>": "<member email>"` entries; an invalid entry is skipped here
/// (the API's `check_settings` refuses it on write).
pub fn staff_of(settings: &Value) -> BTreeMap<i64, String> {
    settings
        .get("staff")
        .and_then(Value::as_object)
        .map(|m| {
            m.iter()
                .take(MAX_STAFF)
                .filter_map(|(k, v)| {
                    let id = k.trim().parse::<i64>().ok().filter(|n| *n > 0)?;
                    let email = workers::email_like(v.as_str()?)?;
                    Some((id, email))
                })
                .collect()
        })
        .unwrap_or_default()
}

impl WorkerBot {
    fn from_binding(binding: &Binding) -> Option<Self> {
        if binding.kind != ChannelKind::Telegram || binding.side != Side::Worker {
            return None;
        }
        let (token, secret) = telegram::bot_credential(binding)?;
        let chat_id = chat_id_of(&binding.settings)?;
        let staff = staff_of(&binding.settings);
        if staff.is_empty() {
            return None;
        }
        let secret_key = hmac::Key::new(hmac::HMAC_SHA256, SECRET_LABEL);
        let secret_tag = hmac::sign(&secret_key, secret.as_bytes()).as_ref().to_vec();
        Some(Self {
            bot_id: binding.external_id.clone(),
            token,
            secret_key,
            secret_tag,
            chat_id,
            staff,
            forward: forward_of(binding),
        })
    }
}

/// The Telegram worker-side connector. The registered one has no bot and no bound binding: it serves `notify_worker`
/// (the binding is looked up by the target's id) and `status`; [`ChannelConnector::for_binding`] binds it to one
/// binding for the webhook path (staff replies and confirmations).
#[derive(Clone)]
pub struct TelegramWorker {
    cfg: TelegramConfig,
    http: reqwest::Client,
    bindings: Arc<BindingStore>,
    bot: Option<Arc<WorkerBot>>,
}

impl TelegramWorker {
    pub fn new(cfg: TelegramConfig, bindings: Arc<BindingStore>) -> Result<Self> {
        let http = reqwest::Client::builder()
            .timeout(API_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .context("telegram worker: building the Bot API client")?;
        Ok(Self {
            cfg,
            http,
            bindings,
            bot: None,
        })
    }

    /// This connector with one worker binding's bot; `None` unless the binding is a complete telegram worker binding.
    pub fn with_binding(&self, binding: &Binding) -> Option<Self> {
        let bot = WorkerBot::from_binding(binding)?;
        Some(Self {
            cfg: self.cfg.clone(),
            http: self.http.clone(),
            bindings: self.bindings.clone(),
            bot: Some(Arc::new(bot)),
        })
    }

    fn bot(&self) -> Result<&WorkerBot, ChannelError> {
        self.bot
            .as_deref()
            .ok_or(ChannelError::Unauthenticated("binding_not_configured"))
    }

    /// The enabled worker binding `id` in the store (complete credential and settings).
    fn binding_of(&self, id: Uuid) -> Option<Binding> {
        self.bindings
            .by_id(id)
            .filter(|b| WorkerBot::from_binding(b).is_some())
    }

    async fn call(
        &self,
        bot: &WorkerBot,
        method: &str,
        payload: &Value,
    ) -> Result<Value, ChannelError> {
        telegram::bot_api(&self.http, &self.cfg.api_base, &bot.token, method, payload).await
    }

    /// Send `text` (markdown, rendered to Telegram HTML and split into sendable parts) into `chat` / `thread`.
    async fn send_text(
        &self,
        bot: &WorkerBot,
        chat: &str,
        thread: Option<i64>,
        text: &str,
    ) -> Result<(), ChannelError> {
        for part in telegram_html::html_parts(text, MAX_TEXT_CHARS) {
            let body = telegram::TelegramConnector::send_message_body(chat, thread, &part);
            self.call(bot, "sendMessage", &body).await?;
        }
        Ok(())
    }

    /// Relay one update that is not this binding's staff reply to the bot's other consumer
    /// ([`Forward`]). Best effort: a failed or refused relay is logged (status only, never the body or the secret)
    /// and the webhook still acks Telegram, which is what makes it retry-safe.
    async fn forward(&self, fwd: &Forward, body: &[u8]) {
        let sent = self
            .http
            .post(&fwd.url)
            .header(SECRET_HEADER, fwd.secret.as_str())
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .timeout(FORWARD_TIMEOUT)
            .body(body.to_vec())
            .send()
            .await;
        match sent {
            Ok(r) if r.status().is_success() => {}
            Ok(r) => tracing::warn!(
                status = r.status().as_u16(),
                "telegram_worker_forward_refused"
            ),
            Err(e) => tracing::warn!(timeout = e.is_timeout(), "telegram_worker_forward_failed"),
        }
    }

    /// `POST` with the binding's secret header (constant time).
    fn check(&self, req: &IngressRequest) -> Result<(), ChannelError> {
        if req.method != Method::POST {
            return Err(ChannelError::Invalid("method_not_allowed"));
        }
        let bot = self.bot()?;
        let got = req
            .header(SECRET_HEADER)
            .ok_or(ChannelError::Unauthenticated("bad_secret_token"))?;
        hmac::verify(&bot.secret_key, got.as_bytes(), &bot.secret_tag)
            .map_err(|_| ChannelError::Unauthenticated("bad_secret_token"))
    }

    /// One authenticated update as a staff call (see the module doc). The unbound connector never classifies (it has
    /// no chat id or staff map): it answers `Reply(ok)` so the customer connector handles a customer webhook.
    fn parse_staff(&self, body: &[u8]) -> Result<Ingress, ChannelError> {
        let Some(bot) = self.bot.as_deref() else {
            return Ok(Ingress::Reply(EdgeReply::ok()));
        };
        let v: Value =
            serde_json::from_slice(body).map_err(|_| ChannelError::Invalid("bad_payload"))?;
        let update_id = v
            .get("update_id")
            .and_then(Value::as_i64)
            .ok_or(ChannelError::Invalid("bad_payload"))?;
        let ack = EdgeReply::ok();
        let dropped = || Ingress::Staff {
            ack: ack.clone(),
            staff: Vec::new(),
        };
        let Some(m) = v.get("message") else {
            return Ok(dropped());
        };
        let Some(chat_id) = m.pointer("/chat/id").and_then(Value::as_i64) else {
            return Ok(dropped());
        };
        if chat_id.to_string() != bot.chat_id {
            // another chat on the same bot: not this worker binding's group
            return Ok(Ingress::Reply(EdgeReply::ok()));
        }
        let Some(from) = m.get("from") else {
            return Ok(dropped());
        };
        if from.get("is_bot").and_then(Value::as_bool) == Some(true) {
            return Ok(dropped());
        }
        let Some(user_id) = from.get("id").and_then(Value::as_i64) else {
            return Ok(dropped());
        };
        let Some(email) = bot.staff.get(&user_id) else {
            tracing::info!(channel = "telegram", bot_id = %bot.bot_id, "channel_worker_update_not_allowed");
            return Ok(dropped());
        };
        let Some(text) = m
            .get("text")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|t| !t.is_empty())
        else {
            return Ok(dropped());
        };
        // only a message inside a forum topic is a reply in a worker thread; the General topic and a plain group
        // message are staff chatter: acked and dropped, never the customer path
        let Some(thread) = m
            .get("message_thread_id")
            .and_then(Value::as_i64)
            .filter(|t| *t > 0 && m.get("is_topic_message").and_then(Value::as_bool) == Some(true))
        else {
            return Ok(dropped());
        };
        let chat = bot.chat_id.clone();
        let id = format!("{chat}:{thread}");
        let conv = ConversationRef {
            channel: ChannelKind::Telegram.as_str().to_string(),
            id,
            route: BTreeMap::from([
                ("chat_id".to_string(), chat.clone()),
                (THREAD_KEY.to_string(), thread.to_string()),
            ]),
        };
        let name = [
            from.get("first_name").and_then(Value::as_str),
            from.get("last_name").and_then(Value::as_str),
        ]
        .into_iter()
        .flatten()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
        let staff_name = Some(name).filter(|n| !n.is_empty()).or_else(|| {
            from.get("username")
                .and_then(Value::as_str)
                .filter(|u| !u.trim().is_empty())
                .map(str::to_string)
        });
        let command = parse_command(text);
        Ok(Ingress::Staff {
            ack,
            staff: vec![StaffInbound {
                external_id: update_id.to_string(),
                target: chat,
                workspace: Some(bot.bot_id.clone()),
                thread: conv.clone(),
                reply_to: conv,
                staff_id: user_id.to_string(),
                staff_external_id: user_id.to_string(),
                staff_name,
                staff_email: Some(email.clone()),
                // a command is never a visitor reply: its text is dropped here, the typed command travels instead
                text: if command.is_some() {
                    String::new()
                } else {
                    text.to_string()
                },
                command,
                in_thread: true,
            }],
        })
    }
}

/// The rich note's character budget (legacy care-bus `OPENING_MAX`): the oldest transcript lines drop first.
const OPENING_MAX: usize = 3_500;
/// The most transcript lines a rich card shows (legacy `TRANSCRIPT_MAX`).
const TRANSCRIPT_MAX: usize = 40;
/// The most characters one transcript line carries (with "…" when clipped): one long message cannot consume the
/// whole card.
const TRANSCRIPT_LINE_MAX: usize = 800;
/// The transcript / footer separator (legacy care-bus `SEPARATOR`).
const SEPARATOR: &str = "——————————";
/// The operator's commands, in the first thing they read in a new topic (legacy `FOOTER`). Every command named here
/// is handled by the worker ingest (issue #303): `/auto` and `/close`; `/block` has no backing mechanism yet and is
/// deliberately not advertised.
const FOOTER: &str = "Reply here to take over (the LLM pauses automatically). /auto hands it back · /close finishes and deletes this topic.";
/// [`FOOTER`] for a channel with no way back to the customer (`api`, `voice`): a reply is stored and pauses the LLM,
/// but nothing delivers it (crate::conversations::staff).
const FOOTER_NO_WAY_BACK: &str = "A reply here pauses the LLM and is saved, but this channel cannot send it to the customer. /auto hands it back · /close finishes and deletes this topic.";
/// What a one-time download link is replaced with (chat-bridge `redactSecrets`).
const REDACTED_LINK: &str = "[download link shown in the chat]";

/// The most characters of a customer's name in the card and the topic name.
const LABEL_MAX: usize = 100;

/// `s` on one line.
fn flat(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// A customer value a person can read: not empty and not one of our own keys (`wc:…`, `tg:…`, a uuid).
fn readable(customer: &str) -> Option<String> {
    let c = flat(&redact_token_urls(customer));
    let first = c.split(' ').next().unwrap_or_default();
    let key = first.contains(':') || Uuid::parse_str(&c).is_ok();
    (!c.is_empty() && !key).then(|| clip_chars(&c, LABEL_MAX))
}

/// The customer's email, when known.
fn email_of(item: &WorkerItem) -> Option<String> {
    item.customer_email
        .as_deref()
        .map(flat)
        .filter(|e| !e.is_empty())
}

/// Who the card is about: the web-chat visitor's label, else the customer's name or email, else `Visitor HH:MM`.
fn label_of(item: &WorkerItem) -> String {
    if let Some(v) = item.visitor.as_ref() {
        let label = flat(&v.label);
        return if label.is_empty() {
            "Visitor".into()
        } else {
            label
        };
    }
    readable(&item.customer)
        .or_else(|| email_of(item))
        .unwrap_or_else(|| flat(&format!("Visitor {}", item.started)))
}

/// The topic name of a handover item: `💬 <label> <#v fingerprint>`, or the item id when there is no fingerprint;
/// `🧪 Test chat — <label> <id>` for a staff member's test. One line, at most [`MAX_TOPIC_NAME_CHARS`].
pub fn topic_name(item: &WorkerItem) -> String {
    let label = label_of(item);
    let key = item
        .visitor
        .as_ref()
        .map(|v| flat(&v.fingerprint))
        .filter(|f| !f.is_empty())
        .unwrap_or_else(|| flat(&item.id));
    let icon = if item.staff_test {
        "🧪 Test chat —"
    } else {
        "💬"
    };
    workers::clip(&format!("{icon} {label} {key}"), MAX_TOPIC_NAME_CHARS)
}

/// The facts a web chat's visitor lines do not carry, for an item without them: the item id, the channel when it is
/// not the web chat, and a priority that is not normal.
fn item_line(item: &WorkerItem) -> String {
    let mut parts = vec![flat(&item.id)];
    match item.channel.trim() {
        "" | "web_chat" => {}
        "staff" if item.staff_test => {}
        "staff" => parts.push("employee chat".into()),
        "telegram" => parts.push("via Telegram".into()),
        "api" => parts.push("via the API".into()),
        other => parts.push(format!("via {}", flat(other))),
    }
    match item.priority.trim() {
        "" | "normal" => {}
        p => parts.push(format!("{} priority", flat(p))),
    }
    parts.retain(|p| !p.is_empty());
    format!("🎫 {}", parts.join(" · "))
}

/// The footer of `item`'s card: [`FOOTER`], except on a channel that cannot carry a reply back.
fn footer(item: &WorkerItem) -> &'static str {
    match item.channel.trim() {
        "api" | "voice" => FOOTER_NO_WAY_BACK,
        _ => FOOTER,
    }
}

/// The handover card posted into the new topic, one format for every channel: header, identity, reason, presence,
/// intel, transcript and footer (the legacy chat-bridge / care-bus note). A line whose fact is unknown is left out;
/// an item without web-chat visitor facts says its email, id, channel and priority instead ([`item_line`]).
pub fn card_markdown(item: &WorkerItem) -> String {
    let unknown = VisitorCard::default();
    let v = item.visitor.as_ref().unwrap_or(&unknown);
    let footer = footer(item);
    let mut head = String::new();
    let label = label_of(item);
    let title = if item.staff_test {
        "🧪 Test chat"
    } else {
        "🆕 New chat"
    };
    head.push_str(&format!("{title} — {label}"));
    if item.visitor.is_none() {
        if let Some(email) = email_of(item).filter(|e| *e != label) {
            head.push_str(&format!("\n✉️ {email}"));
        }
        head.push('\n');
        head.push_str(&item_line(item));
    }
    let fp = v.fingerprint.trim();
    if !fp.is_empty() {
        head.push('\n');
        head.push_str(&identity_block(fp, v.prior_sessions, v.prior_topics));
    }
    head.push('\n');
    head.push_str(&format!(
        "Reason: {}",
        redact_token_urls(&reason_text(item))
    ));
    let presence = v.presence.trim();
    if !presence.is_empty() {
        head.push('\n');
        head.push_str(presence);
    }
    let intel = v.intel.trim();
    if !intel.is_empty() {
        head.push('\n');
        head.push_str(intel);
    } else if let Some(ip) = v.ip.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        head.push_str(&format!("\nIP: {ip}"));
    }

    let mut lines: Vec<String> = item
        .excerpt
        .iter()
        .filter_map(|l| transcript_line(&l.role, &l.text))
        .collect();
    let total = lines.len();
    if lines.len() > TRANSCRIPT_MAX {
        lines = lines.split_off(lines.len() - TRANSCRIPT_MAX);
    }
    if lines.is_empty() {
        return fit_card(&head, &format!("\n{SEPARATOR}\n{footer}"));
    }
    let capped = total > lines.len();
    // The tail carries the warning (when trimmed), the transcript lines, both separators and the footer; the head
    // is fitted around it so the operator footer always survives and the card never exceeds OPENING_MAX.
    let build_tail = |shown: usize, trimmed: bool| -> String {
        let mut t = String::new();
        if trimmed {
            t.push_str(&format!(
                "\n⚠️ Showing the last {shown} messages — {} earlier ones did not fit.",
                total - shown
            ));
        }
        t.push('\n');
        t.push_str(SEPARATOR);
        for line in &lines[lines.len() - shown..] {
            t.push('\n');
            t.push_str(line);
        }
        t.push('\n');
        t.push_str(SEPARATOR);
        t.push('\n');
        t.push_str(footer);
        t
    };
    let mut shown = lines.len();
    let mut trimmed = capped;
    loop {
        let tail = build_tail(shown, trimmed);
        if shown == 1 || head.chars().count() + tail.chars().count() <= OPENING_MAX {
            return fit_card(&head, &tail);
        }
        shown -= 1;
        trimmed = true;
    }
}

/// `s` clipped to at most `max` characters (on a char boundary), ending in "…" when clipped.
fn clip_chars(s: &str, max: usize) -> String {
    if max == 0 {
        return String::new();
    }
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max - 1).collect();
    out.push('…');
    out
}

/// Join `head` and `tail` within [`OPENING_MAX`] characters: the tail (footer and separators) stays intact and the
/// head is clipped on a char boundary when it alone would push the card over the budget.
fn fit_card(head: &str, tail: &str) -> String {
    let room = OPENING_MAX.saturating_sub(tail.chars().count());
    let mut note = clip_chars(head, room);
    note.push_str(tail);
    note
}

/// The 🔑 identity block (chat-bridge `buildVisitorIdentityBlock`). `None` counts print the fingerprint alone:
/// degrading a failed count to "first session" would print a confident falsehood for a returning visitor.
fn identity_block(
    fingerprint: &str,
    prior_sessions: Option<u32>,
    prior_topics: Option<u32>,
) -> String {
    match prior_sessions {
        None => format!("🔑 {fingerprint}"),
        Some(0) => format!("🔑 {fingerprint} · first session from this network"),
        Some(n) => {
            let sessions = format!(
                "{n} earlier session{} from this network",
                if n == 1 { "" } else { "s" }
            );
            let topics = match prior_topics {
                Some(t) if t > 0 => format!(", {t} with a topic"),
                _ => String::new(),
            };
            format!(
                "🔑 {fingerprint} · {sessions}{topics}\nℹ️ Same network — NOT proof of the same person. An office, a household, or one phone switching 4G↔wifi all look like this. Search {fingerprint} in this group for the other threads."
            )
        }
    }
}

/// The `Reason:` text: the handover's reason code plus its subject when that adds something, never empty.
fn reason_text(item: &WorkerItem) -> String {
    let reason = item.reason.trim();
    let subject = item.subject.trim();
    let text = if reason.is_empty() {
        subject.to_string()
    } else if subject.is_empty() || subject.eq_ignore_ascii_case(reason) {
        reason.to_string()
    } else {
        format!("{reason} — {subject}")
    };
    if text.is_empty() {
        "handover".to_string()
    } else {
        text
    }
}

/// One transcript line with the legacy role prefix: 💬 the visitor, 🤖 the assistant, a person bare; other roles
/// are skipped. The one-time download link is redacted on every line and the line is clipped to
/// [`TRANSCRIPT_LINE_MAX`] characters so one long message cannot consume the card.
fn transcript_line(role: &str, text: &str) -> Option<String> {
    let text = redact_token_urls(text.trim());
    if text.is_empty() {
        return None;
    }
    let prefix = match role.trim() {
        "customer" => "💬 ",
        "agent" => "🤖 ",
        "staff" | "human" => "",
        _ => return None,
    };
    let room = TRANSCRIPT_LINE_MAX.saturating_sub(prefix.chars().count());
    Some(format!("{prefix}{}", clip_chars(&text, room)))
}

/// Every URL carrying a `token` query parameter (the one-time book download's shape) is replaced with
/// [`REDACTED_LINK`]: the note is a Telegram message, so it must never carry a link the visitor was given once.
pub fn redact_token_urls(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = find_url_start(rest) {
        out.push_str(&rest[..start]);
        let url_rest = &rest[start..];
        let end = url_rest
            .find(|c: char| c.is_whitespace() || matches!(c, '<' | '>' | '"' | '\''))
            .unwrap_or(url_rest.len());
        let url = &url_rest[..end];
        if is_token_url(url) {
            out.push_str(REDACTED_LINK);
        } else {
            out.push_str(url);
        }
        rest = &url_rest[end..];
    }
    out.push_str(rest);
    out
}

/// The start of the first `http://` / `https://` at a word boundary.
fn find_url_start(s: &str) -> Option<usize> {
    let mut prev_word = false;
    for (i, c) in s.char_indices() {
        if !prev_word && (s[i..].starts_with("http://") || s[i..].starts_with("https://")) {
            return Some(i);
        }
        prev_word = c.is_alphanumeric() || c == '_';
    }
    None
}

fn is_token_url(url: &str) -> bool {
    ["?token=", "&token="].into_iter().any(|marker| {
        url.find(marker)
            .is_some_and(|pos| !url[pos + marker.len()..].is_empty())
    })
}

impl ChannelConnector for TelegramWorker {
    fn kind(&self) -> ChannelKind {
        ChannelKind::Telegram
    }

    fn side(&self) -> Side {
        Side::Worker
    }

    fn authenticate<'a>(
        &'a self,
        req: &'a IngressRequest,
    ) -> BoxFuture<'a, Result<IngressAuth, ChannelError>> {
        Box::pin(async move { self.check(req).map(|()| IngressAuth::default()) })
    }

    fn ingest<'a>(
        &'a self,
        req: &'a IngressRequest,
        _auth: &'a IngressAuth,
    ) -> BoxFuture<'a, Result<Ingress, ChannelError>> {
        Box::pin(async move { self.parse_staff(&req.body) })
    }

    /// The edge's hand-off of an update the staff seam did not consume (a `callback_query` such as a signup
    /// Approve/Reject button, a message in another chat, a non-staff message): relay it to the bot's other consumer
    /// ([`Forward`]) when the binding names one (issue #295). A staff reply the edge handled never reaches this.
    fn relay_unhandled<'a>(&'a self, req: &'a IngressRequest) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            if let Some(bot) = self.bot.as_deref()
                && let Some(fwd) = bot.forward.as_ref()
            {
                self.forward(fwd, &req.body).await;
            }
        })
    }

    /// The fixed confirmation text into the topic the reply was posted in. Without a bound binding nothing is sent.
    fn deliver<'a>(
        &'a self,
        conv: &'a ConversationRef,
        msg: Outbound,
    ) -> BoxFuture<'a, Result<DeliveryReceipt, ChannelError>> {
        Box::pin(async move {
            let Some(bot) = self.bot.as_deref() else {
                return Ok(DeliveryReceipt::default());
            };
            if matches!(msg, Outbound::Typing) {
                return Ok(DeliveryReceipt::default());
            }
            let Some(text) = outbound_text(&msg) else {
                return Ok(DeliveryReceipt::default());
            };
            let (chat, thread) =
                telegram::route_target(conv).ok_or(ChannelError::Invalid("missing_route"))?;
            self.send_text(bot, &chat, thread, &text).await?;
            Ok(DeliveryReceipt::default())
        })
    }

    /// An internal note posted into the worker topic `thread` (`{chat}:{thread}` with its route): the visitor and
    /// assistant lines mirrored into an open handover's topic (issue #275 follow-up), and any other internal note.
    /// The bot is the bound binding's (`for_binding`); without one nothing is sent.
    fn worker_note<'a>(
        &'a self,
        thread: &'a ConversationRef,
        text: &'a str,
    ) -> BoxFuture<'a, Result<(), ChannelError>> {
        Box::pin(async move {
            let bot = self.bot()?;
            let (chat, forum) =
                telegram::route_target(thread).ok_or(ChannelError::Invalid("missing_route"))?;
            if chat != bot.chat_id {
                // a thread route naming another chat must never post into a chat this binding does not own
                return Err(ChannelError::Invalid("thread_not_this_binding"));
            }
            self.send_text(bot, &chat, forum, text).await
        })
    }

    /// `/close` (issue #303): delete the forum topic of `thread` (`deleteForumTopic`) when the bot may; a failure is
    /// returned so the caller can log it, never undoing the close.
    fn close_thread<'a>(
        &'a self,
        thread: &'a ConversationRef,
    ) -> BoxFuture<'a, Result<(), ChannelError>> {
        Box::pin(async move {
            let bot = self.bot()?;
            let (chat, forum) =
                telegram::route_target(thread).ok_or(ChannelError::Invalid("missing_route"))?;
            if chat != bot.chat_id {
                // a thread route naming another chat must never touch a chat this binding does not own
                return Err(ChannelError::Invalid("thread_not_this_binding"));
            }
            let thread_id = forum.ok_or(ChannelError::Invalid("missing_route"))?;
            self.call(
                bot,
                "deleteForumTopic",
                &json!({
                    "chat_id": telegram::chat_value(&chat),
                    "message_thread_id": thread_id,
                }),
            )
            .await
            .map(|_| ())
        })
    }

    /// The member email a staff user id answers as (`settings.staff`); `None` for an unmapped user.
    fn staff_email<'a>(&'a self, m: &'a StaffInbound) -> BoxFuture<'a, Option<String>> {
        Box::pin(async move {
            let bot = self.bot.as_deref()?;
            let id = m.staff_external_id.trim().parse::<i64>().ok()?;
            bot.staff.get(&id).cloned()
        })
    }

    fn for_binding(&self, binding: &Binding) -> Option<Arc<dyn ChannelConnector>> {
        if binding.kind != ChannelKind::Telegram || binding.side != Side::Worker {
            return None;
        }
        match self.with_binding(binding) {
            Some(c) => Some(Arc::new(c)),
            None => {
                tracing::warn!(binding_id = ?binding.id, "telegram_worker_binding_credential_incomplete");
                None
            }
        }
    }

    fn status(&self) -> ChannelStatus {
        ChannelStatus {
            kind: ChannelKind::Telegram,
            side: Side::Worker,
            bindings: self
                .bindings
                .of_kind(ChannelKind::Telegram, Side::Worker)
                .len(),
        }
    }

    /// Open a forum topic for the item and post the handover card into it; the thread is `{chat}:{thread}`.
    fn notify_worker<'a>(
        &'a self,
        target: &'a WorkerTarget,
        item: &'a WorkerItem,
    ) -> BoxFuture<'a, Result<Option<ConversationRef>, ChannelError>> {
        Box::pin(async move {
            let b = self
                .binding_of(target.binding_id)
                .ok_or(ChannelError::Invalid("binding_not_loaded"))?;
            let bot = WorkerBot::from_binding(&b)
                .ok_or(ChannelError::Invalid("binding_not_configured"))?;
            let r = self
                .call(
                    &bot,
                    "createForumTopic",
                    &json!({"chat_id": telegram::chat_value(&bot.chat_id), "name": topic_name(item)}),
                )
                .await?;
            let thread = r
                .get("message_thread_id")
                .and_then(Value::as_i64)
                .filter(|t| *t > 0)
                .ok_or_else(|| ChannelError::Upstream("topic_thread_missing".into()))?;
            self.send_text(&bot, &bot.chat_id, Some(thread), &card_markdown(item))
                .await?;
            let mut route = BTreeMap::new();
            route.insert("chat_id".to_string(), bot.chat_id.clone());
            route.insert(THREAD_KEY.to_string(), thread.to_string());
            route.insert("binding_id".to_string(), target.binding_id.to_string());
            Ok(Some(ConversationRef {
                channel: ChannelKind::Telegram.as_str().to_string(),
                id: format!("{}:{thread}", bot.chat_id),
                route,
            }))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::channels::core::{CoreLink, ExcerptLine, InternalKey};
    use crate::channels::edge::staff_via_core;
    use crate::interaction::model::Scope;
    use std::sync::{Arc, Mutex};

    const CORE_KEY: &str = "edge-internal-key-for-the-tg-command-tests-0001";

    const TOKEN: &str = "123456789:test-not-a-real-bot-token-000000";
    const SECRET: &str = "test-webhook-secret-0001";
    const CHAT: &str = "-1004368404922";
    const STAFF_ID: i64 = 7619636015;

    fn binding(id: u128, staff_email: &str) -> Binding {
        Binding {
            id: Some(Uuid::from_u128(id)),
            kind: ChannelKind::Telegram,
            side: Side::Worker,
            external_id: "123456789".into(),
            scope: Scope {
                tenant: Uuid::from_u128(id),
                job_id: Uuid::from_u128(id + 100),
                job_key: "website_chat".into(),
            },
            env: "prod".into(),
            settings: json!({
                "chat_id": CHAT,
                "staff": { (STAFF_ID.to_string()): staff_email },
            }),
            credential: Some(BTreeMap::from([
                ("bot_token".to_string(), TOKEN.to_string()),
                ("webhook_secret".to_string(), SECRET.to_string()),
            ])),
        }
    }

    fn item() -> WorkerItem {
        WorkerItem {
            id: "HO-57".into(),
            subject: "Refund <order> 42 & more".into(),
            customer: "Ada".into(),
            channel: "web_chat".into(),
            reason: "customer_asked".into(),
            priority: "high".into(),
            excerpt: vec![ExcerptLine {
                role: "customer".into(),
                text: "I want to talk with George".into(),
            }],
            customer_email: Some("ada@shop.example".into()),
            visitor: None,
            started: "09:23".into(),
            staff_test: false,
        }
    }

    fn visitor_card() -> VisitorCard {
        VisitorCard {
            label: "Visitor 18:22".into(),
            fingerprint: "#v4e9642f6".into(),
            prior_sessions: Some(224),
            prior_topics: Some(4),
            presence: "🟢 On the page right now — reply and they will see it live.".into(),
            intel: "🌍 77.236.10.28 — Wroclaw, Lower Silesian Voivodeship, Poland (cf: PL)\n\
                    🏢 P4 Sp. z o.o. · AS9141\n\
                    📍 51.1028565, 17.0300577 · https://maps.google.com/?q=51.1028565,17.0300577\n\
                    💻 macOS · Chrome 131\n\
                    ℹ️ Location is approximate — often the carrier/ISP hub (e.g. a cell tower), not the visitor's address."
                .into(),
            ip: Some("77.236.10.28".into()),
        }
    }

    fn rich_item() -> WorkerItem {
        WorkerItem {
            id: "HO-66".into(),
            subject: "Handover from the website chat".into(),
            customer: "wc:dc78591d-0000".into(),
            channel: "web_chat".into(),
            reason: "customer_asked".into(),
            priority: "normal".into(),
            excerpt: vec![
                ExcerptLine {
                    role: "agent".into(),
                    text: "Hi — I'm George's assistant.".into(),
                },
                ExcerptLine {
                    role: "customer".into(),
                    text: "What is the difference between an analogy and a model?".into(),
                },
                ExcerptLine {
                    role: "staff".into(),
                    text: "I'll take this one.".into(),
                },
                ExcerptLine {
                    role: "system".into(),
                    text: "ignored role".into(),
                },
            ],
            customer_email: None,
            visitor: Some(visitor_card()),
            started: "18:22".into(),
            staff_test: false,
        }
    }

    fn worker(store: Arc<BindingStore>) -> TelegramWorker {
        TelegramWorker::new(TelegramConfig::default(), store).unwrap()
    }

    fn bound(b: &Binding) -> TelegramWorker {
        let store = Arc::new(BindingStore::default());
        store.replace_core(vec![b.clone()]);
        worker(store).with_binding(b).unwrap()
    }

    fn req(secret: Option<&str>, body: Value) -> IngressRequest {
        let mut headers = axum::http::HeaderMap::new();
        if let Some(s) = secret {
            headers.insert(SECRET_HEADER, s.parse().unwrap());
        }
        IngressRequest {
            method: Method::POST,
            headers,
            query: None,
            body: axum::body::Bytes::from(body.to_string()),
            binding: None,
        }
    }

    /// A message in the worker supergroup; `thread` = Some(t) makes it a forum topic message.
    fn group_update(update_id: i64, from: i64, thread: Option<i64>, text: &str) -> Value {
        let mut m = json!({"message_id": 7, "date": 1,
            "from": {"id": from, "is_bot": false, "first_name": "George"},
            "chat": {"id": CHAT.parse::<i64>().unwrap(), "type": "supergroup", "is_forum": true},
            "text": text});
        if let Some(t) = thread {
            m["message_thread_id"] = json!(t);
            m["is_topic_message"] = json!(true);
        }
        json!({"update_id": update_id, "message": m})
    }

    /// A fake Bot API: records every call; answers createForumTopic with a thread id.
    async fn fake_bot() -> (String, Arc<Mutex<Vec<(String, Value)>>>) {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let seen = calls.clone();
        let app = axum::Router::new().route(
            "/{bot}/{method}",
            axum::routing::post(
                move |axum::extract::Path((_bot, method)): axum::extract::Path<(
                    String,
                    String,
                )>,
                      axum::Json(body): axum::Json<Value>| {
                    let seen = seen.clone();
                    async move {
                        let result = if method == "createForumTopic" {
                            json!({"message_thread_id": 77, "name": "HO-57"})
                        } else {
                            json!({"message_id": 5})
                        };
                        seen.lock().unwrap().push((method, body));
                        axum::Json(json!({"ok": true, "result": result}))
                    }
                },
            ),
        );
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
        (format!("http://{addr}"), calls)
    }

    #[test]
    fn settings_parse_chat_id_and_staff_leniently() {
        assert_eq!(
            chat_id_of(&json!({"chat_id": -1004368404922_i64})).as_deref(),
            Some(CHAT)
        );
        assert_eq!(chat_id_of(&json!({"chat_id": CHAT})).as_deref(), Some(CHAT));
        for bad in [
            json!({}),
            json!({"chat_id": 0}),
            json!({"chat_id": "x"}),
            json!({"chat_id": true}),
        ] {
            assert_eq!(chat_id_of(&bad), None, "{bad}");
        }
        let s = staff_of(&json!({"staff": {
            "42": "a@b.co",
            " 43 ": "c@d.co",
            "bad": "e@f.co",
            "44": "not-an-email",
            "-1": "g@h.co",
            "45": 7
        }}));
        assert_eq!(s.len(), 2);
        assert_eq!(s.get(&42).map(String::as_str), Some("a@b.co"));
        assert_eq!(s.get(&43).map(String::as_str), Some("c@d.co"));
    }

    #[test]
    fn secret_header_is_checked_in_constant_time() {
        let b = binding(1, "site-admin@nonagentic.ai");
        let c = bound(&b);
        let u = group_update(1, STAFF_ID, Some(77), "hello");
        assert_eq!(c.check(&req(Some(SECRET), u.clone())), Ok(()));
        for bad in [None, Some("wrong"), Some("test-webhook-secret-0002")] {
            assert_eq!(
                c.check(&req(bad, u.clone())),
                Err(ChannelError::Unauthenticated("bad_secret_token")),
                "{bad:?}"
            );
        }
        let mut get = req(Some(SECRET), u);
        get.method = Method::GET;
        assert_eq!(
            c.check(&get),
            Err(ChannelError::Invalid("method_not_allowed"))
        );
        // the registered connector has no bot and refuses
        let bare = worker(Arc::new(BindingStore::default()));
        assert_eq!(
            bare.check(&req(Some(SECRET), group_update(2, STAFF_ID, Some(77), "x"))),
            Err(ChannelError::Unauthenticated("binding_not_configured"))
        );
    }

    #[tokio::test]
    async fn a_topic_reply_from_a_staff_user_is_one_staff_message() {
        let b = binding(1, "site-admin@nonagentic.ai");
        let c = bound(&b);
        let r = req(
            Some(SECRET),
            group_update(9001, STAFF_ID, Some(77), "  On it.  "),
        );
        let auth = c.authenticate(&r).await.unwrap();
        let Ingress::Staff { ack, staff } = c.ingest(&r, &auth).await.unwrap() else {
            panic!("not staff");
        };
        assert_eq!(ack, EdgeReply::ok());
        assert_eq!(staff.len(), 1);
        let m = &staff[0];
        assert_eq!(m.external_id, "9001");
        assert_eq!(m.target, CHAT);
        assert_eq!(m.workspace.as_deref(), Some("123456789"));
        assert_eq!(
            (m.thread.channel.as_str(), m.thread.id.as_str()),
            ("telegram", "-1004368404922:77")
        );
        assert_eq!(m.thread.route["chat_id"], CHAT);
        assert_eq!(m.thread.route[THREAD_KEY], "77");
        assert_eq!(m.reply_to, m.thread);
        assert_eq!(m.staff_id, STAFF_ID.to_string());
        assert_eq!(m.staff_email.as_deref(), Some("site-admin@nonagentic.ai"));
        assert_eq!(m.text, "On it.");
        assert!(m.in_thread);
        assert_eq!(
            c.staff_email(m).await.as_deref(),
            Some("site-admin@nonagentic.ai")
        );
    }

    #[tokio::test]
    async fn unknown_users_the_general_topic_and_other_chats_never_reach_the_customer() {
        let b = binding(1, "site-admin@nonagentic.ai");
        let c = bound(&b);
        let auth = IngressAuth::default();
        // an unknown user in a topic: acked, no staff message
        let r = req(Some(SECRET), group_update(1, 7, Some(77), "hi"));
        match c.ingest(&r, &auth).await.unwrap() {
            Ingress::Staff { staff, .. } => assert!(staff.is_empty()),
            other => panic!("{other:?}"),
        }
        // an allowed user in the General topic (no thread): dropped
        let r = req(Some(SECRET), group_update(2, STAFF_ID, None, "hi"));
        match c.ingest(&r, &auth).await.unwrap() {
            Ingress::Staff { staff, .. } => assert!(staff.is_empty()),
            other => panic!("{other:?}"),
        }
        // a message in a private chat on the same bot: not a staff call (the customer connector owns it)
        let mut private = group_update(3, STAFF_ID, None, "hi");
        private["message"]["chat"] = json!({"id": STAFF_ID, "type": "private"});
        assert_eq!(
            c.ingest(&req(Some(SECRET), private), &auth).await.unwrap(),
            Ingress::Reply(EdgeReply::ok())
        );
        // the unbound connector never classifies: a customer webhook passes through
        let bare = worker(Arc::new(BindingStore::default()));
        assert_eq!(
            bare.ingest(&req(None, group_update(4, STAFF_ID, Some(77), "x")), &auth)
                .await
                .unwrap(),
            Ingress::Reply(EdgeReply::ok())
        );
        // a staff user id that is not mapped: no email, no message
        let mut b2 = binding(1, "site-admin@nonagentic.ai");
        b2.settings = json!({"chat_id": CHAT, "staff": {"5": "other@x.co"}});
        let c2 = bound(&b2);
        let r = req(Some(SECRET), group_update(5, STAFF_ID, Some(77), "hi"));
        match c2.ingest(&r, &auth).await.unwrap() {
            Ingress::Staff { staff, .. } => assert!(staff.is_empty()),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn commands_parse_only_as_the_whole_trimmed_text() {
        assert_eq!(parse_command(" /close "), Some(StaffCommand::Close));
        assert_eq!(parse_command("/auto"), Some(StaffCommand::Auto));
        assert_eq!(parse_command("/block"), Some(StaffCommand::Block));
        for t in [
            "/closer",
            "/close please",
            "/auto now",
            "/auto@bot",
            "/CLOSE",
            "close",
            "/",
            "",
        ] {
            assert_eq!(parse_command(t), None, "{t}");
        }
    }

    #[test]
    fn the_footer_names_only_commands_the_ingest_handles() {
        for footer in [FOOTER, FOOTER_NO_WAY_BACK] {
            for token in footer.split(|c: char| c.is_whitespace() || "·.".contains(c)) {
                if token.starts_with('/') {
                    assert!(
                        parse_command(token).is_some(),
                        "the footer names an unhandled command: {token}"
                    );
                }
            }
            assert!(!footer.contains("/block"), "{footer}");
            assert!(
                footer.contains("/auto") && footer.contains("/close"),
                "{footer}"
            );
        }
    }

    #[tokio::test]
    async fn a_staff_command_in_a_topic_is_a_command_not_a_reply() {
        let b = binding(1, "site-admin@nonagentic.ai");
        let c = bound(&b);
        let auth = IngressAuth::default();
        for (i, (text, want)) in [
            ("  /close  ", StaffCommand::Close),
            ("/auto", StaffCommand::Auto),
            ("/block", StaffCommand::Block),
        ]
        .into_iter()
        .enumerate()
        {
            let r = req(
                Some(SECRET),
                group_update(9400 + i as i64, STAFF_ID, Some(77), text),
            );
            let Ingress::Staff { staff, .. } = c.ingest(&r, &auth).await.unwrap() else {
                panic!("{text}: not staff")
            };
            assert_eq!(staff.len(), 1, "{text}");
            assert_eq!(staff[0].command, Some(want), "{text}");
            // the command text itself never travels as reply text
            assert_eq!(staff[0].text, "", "{text}");
            assert_eq!(staff[0].thread.id, "-1004368404922:77", "{text}");
        }
    }

    #[tokio::test]
    async fn a_command_from_an_unknown_user_is_dropped() {
        let b = binding(1, "site-admin@nonagentic.ai");
        let c = bound(&b);
        let auth = IngressAuth::default();
        for (i, text) in ["/close", "/auto", "/block"].into_iter().enumerate() {
            let r = req(
                Some(SECRET),
                group_update(9500 + i as i64, 7, Some(77), text),
            );
            match c.ingest(&r, &auth).await.unwrap() {
                Ingress::Staff { staff, .. } => assert!(staff.is_empty(), "{text}"),
                other => panic!("{text}: {other:?}"),
            }
        }
    }

    #[tokio::test]
    async fn slash_text_that_is_not_a_command_still_goes_as_a_reply() {
        let b = binding(1, "site-admin@nonagentic.ai");
        let c = bound(&b);
        let auth = IngressAuth::default();
        for (i, text) in ["/closer", "/close please", "/hello", "/"]
            .into_iter()
            .enumerate()
        {
            let r = req(
                Some(SECRET),
                group_update(9600 + i as i64, STAFF_ID, Some(77), text),
            );
            let Ingress::Staff { staff, .. } = c.ingest(&r, &auth).await.unwrap() else {
                panic!("{text}: not staff")
            };
            assert_eq!(staff.len(), 1, "{text}");
            assert_eq!(staff[0].command, None, "{text}");
            assert_eq!(staff[0].text, text, "{text}");
        }
    }

    /// A fake agent-api `staff` door: records every request body and answers `status` (or 422
    /// `unsupported_command` for `"unsupported"`).
    async fn fake_core(status: &'static str) -> (String, Arc<Mutex<Vec<Value>>>) {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        let app = axum::Router::new().route(
            "/api/internal/channel/staff",
            axum::routing::post(move |axum::Json(body): axum::Json<Value>| {
                let log = log.clone();
                async move {
                    log.lock().unwrap().push(body);
                    if status == "unsupported" {
                        return (
                            axum::http::StatusCode::UNPROCESSABLE_ENTITY,
                            axum::Json(
                                json!({"error": {"code": "unsupported_command", "message": "no"}}),
                            ),
                        );
                    }
                    (
                        axum::http::StatusCode::OK,
                        axum::Json(json!({"status": status, "item_id": "HO-57"})),
                    )
                }
            }),
        );
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
        (format!("http://{addr}"), seen)
    }

    #[tokio::test]
    async fn a_close_command_goes_through_the_core_door_and_deletes_the_topic() {
        let (bot_base, bot_calls) = fake_bot().await;
        let (core_base, core_calls) = fake_core("closed").await;
        let b = binding(1, "site-admin@nonagentic.ai");
        let store = Arc::new(BindingStore::default());
        store.replace_core(vec![b.clone()]);
        let c = TelegramWorker::new(TelegramConfig { api_base: bot_base }, store)
            .unwrap()
            .with_binding(&b)
            .unwrap();
        let r = req(
            Some(SECRET),
            group_update(9100, STAFF_ID, Some(77), " /close "),
        );
        let auth = c.authenticate(&r).await.unwrap();
        let Ingress::Staff { staff, .. } = c.ingest(&r, &auth).await.unwrap() else {
            panic!("not staff")
        };
        let m = staff[0].clone();
        assert_eq!(m.command, Some(StaffCommand::Close));
        assert_eq!(m.text, "");
        let core = CoreLink::new(core_base, InternalKey::new(CORE_KEY).unwrap()).unwrap();
        let worker: Arc<dyn ChannelConnector> = Arc::new(c);
        staff_via_core(&core, worker, m, b.clone(), b.id.unwrap()).await;
        let reqs = core_calls.lock().unwrap().clone();
        assert_eq!(reqs.len(), 1);
        assert_eq!(reqs[0]["command"], json!("close"));
        assert_eq!(reqs[0]["text"], json!(""));
        assert_eq!(reqs[0]["kind"], json!("telegram"));
        assert_eq!(reqs[0]["thread"]["id"], json!("-1004368404922:77"));
        assert_eq!(reqs[0]["staff"]["email"], json!("site-admin@nonagentic.ai"));
        assert_eq!(reqs[0]["binding_id"], json!(b.id.unwrap().to_string()));
        let calls = bot_calls.lock().unwrap().clone();
        let methods: Vec<&str> = calls.iter().map(|(m, _)| m.as_str()).collect();
        assert_eq!(methods, ["sendMessage", "deleteForumTopic"]);
        assert_eq!(calls[0].1["text"], json!(workers::CLOSED));
        assert_eq!(calls[0].1["message_thread_id"], json!(77));
        assert_eq!(
            calls[1].1,
            json!({"chat_id": CHAT.parse::<i64>().unwrap(), "message_thread_id": 77})
        );
        // the command text itself is never sent anywhere
        assert!(
            !calls
                .iter()
                .any(|(_, body)| body.to_string().contains("/close"))
        );
    }

    #[tokio::test]
    async fn an_auto_command_hands_back_through_the_core_door() {
        let (bot_base, bot_calls) = fake_bot().await;
        let (core_base, core_calls) = fake_core("handed_back").await;
        let b = binding(1, "site-admin@nonagentic.ai");
        let store = Arc::new(BindingStore::default());
        store.replace_core(vec![b.clone()]);
        let c = TelegramWorker::new(TelegramConfig { api_base: bot_base }, store)
            .unwrap()
            .with_binding(&b)
            .unwrap();
        let r = req(
            Some(SECRET),
            group_update(9200, STAFF_ID, Some(77), "/auto"),
        );
        let auth = c.authenticate(&r).await.unwrap();
        let Ingress::Staff { staff, .. } = c.ingest(&r, &auth).await.unwrap() else {
            panic!("not staff")
        };
        let m = staff[0].clone();
        assert_eq!(m.command, Some(StaffCommand::Auto));
        assert_eq!(m.text, "");
        let core = CoreLink::new(core_base, InternalKey::new(CORE_KEY).unwrap()).unwrap();
        let worker: Arc<dyn ChannelConnector> = Arc::new(c);
        staff_via_core(&core, worker, m, b.clone(), b.id.unwrap()).await;
        let reqs = core_calls.lock().unwrap().clone();
        assert_eq!(reqs.len(), 1);
        assert_eq!(reqs[0]["command"], json!("auto"));
        assert_eq!(reqs[0]["text"], json!(""));
        let calls = bot_calls.lock().unwrap().clone();
        let methods: Vec<&str> = calls.iter().map(|(m, _)| m.as_str()).collect();
        assert_eq!(methods, ["sendMessage"]);
        assert_eq!(calls[0].1["text"], json!(workers::HANDED_BACK));
        assert_eq!(calls[0].1["message_thread_id"], json!(77));
    }

    #[tokio::test]
    async fn a_block_command_is_refused_and_never_sent_as_a_reply() {
        let (bot_base, bot_calls) = fake_bot().await;
        let (core_base, core_calls) = fake_core("unsupported").await;
        let b = binding(1, "site-admin@nonagentic.ai");
        let store = Arc::new(BindingStore::default());
        store.replace_core(vec![b.clone()]);
        let c = TelegramWorker::new(TelegramConfig { api_base: bot_base }, store)
            .unwrap()
            .with_binding(&b)
            .unwrap();
        let r = req(
            Some(SECRET),
            group_update(9300, STAFF_ID, Some(77), "/block"),
        );
        let auth = c.authenticate(&r).await.unwrap();
        let Ingress::Staff { staff, .. } = c.ingest(&r, &auth).await.unwrap() else {
            panic!("not staff")
        };
        let m = staff[0].clone();
        assert_eq!(m.command, Some(StaffCommand::Block));
        assert_eq!(m.text, "");
        let core = CoreLink::new(core_base, InternalKey::new(CORE_KEY).unwrap()).unwrap();
        let worker: Arc<dyn ChannelConnector> = Arc::new(c);
        staff_via_core(&core, worker, m, b.clone(), b.id.unwrap()).await;
        let reqs = core_calls.lock().unwrap().clone();
        assert_eq!(reqs.len(), 1);
        assert_eq!(reqs[0]["command"], json!("block"));
        assert_eq!(reqs[0]["text"], json!(""));
        let calls = bot_calls.lock().unwrap().clone();
        let methods: Vec<&str> = calls.iter().map(|(m, _)| m.as_str()).collect();
        assert_eq!(methods, ["sendMessage"]);
        assert_eq!(calls[0].1["text"], json!(workers::BLOCK_UNSUPPORTED));
        assert!(
            !calls
                .iter()
                .any(|(_, body)| body.to_string().contains("/block"))
        );
    }

    #[tokio::test]
    async fn a_failed_topic_delete_still_confirms_the_close() {
        // a Bot API whose deleteForumTopic refuses: the close confirmation is still posted, nothing panics
        let calls = Arc::new(Mutex::new(Vec::new()));
        let seen = calls.clone();
        let app = axum::Router::new().route(
            "/{bot}/{method}",
            axum::routing::post(
                move |axum::extract::Path((_bot, method)): axum::extract::Path<(
                    String,
                    String,
                )>,
                      axum::Json(body): axum::Json<Value>| {
                    let seen = seen.clone();
                    async move {
                        seen.lock().unwrap().push((method.clone(), body));
                        if method == "deleteForumTopic" {
                            return (
                                axum::http::StatusCode::BAD_REQUEST,
                                axum::Json(json!({"ok": false, "error_code": 400})),
                            );
                        }
                        (
                            axum::http::StatusCode::OK,
                            axum::Json(json!({"ok": true, "result": {"message_id": 5}})),
                        )
                    }
                },
            ),
        );
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
        let (core_base, _) = fake_core("closed").await;
        let b = binding(1, "site-admin@nonagentic.ai");
        let store = Arc::new(BindingStore::default());
        store.replace_core(vec![b.clone()]);
        let c = TelegramWorker::new(
            TelegramConfig {
                api_base: format!("http://{addr}"),
            },
            store,
        )
        .unwrap()
        .with_binding(&b)
        .unwrap();
        let r = req(
            Some(SECRET),
            group_update(9400, STAFF_ID, Some(77), "/close"),
        );
        let auth = c.authenticate(&r).await.unwrap();
        let Ingress::Staff { staff, .. } = c.ingest(&r, &auth).await.unwrap() else {
            panic!("not staff")
        };
        let core = CoreLink::new(core_base, InternalKey::new(CORE_KEY).unwrap()).unwrap();
        let worker: Arc<dyn ChannelConnector> = Arc::new(c);
        staff_via_core(&core, worker, staff[0].clone(), b.clone(), b.id.unwrap()).await;
        let calls = calls.lock().unwrap().clone();
        let methods: Vec<&str> = calls.iter().map(|(m, _)| m.as_str()).collect();
        assert_eq!(methods, ["sendMessage", "deleteForumTopic"]);
        assert_eq!(calls[0].1["text"], json!(workers::CLOSED));
    }

    /// @verify=CHAT-CARD-1: a staff test chat is handed over
    /// CHAT-CARD-1: a staff member's test chat has the one format and cannot be mistaken for a visitor.
    #[test]
    fn a_staff_test_chat_is_marked_in_the_one_format() {
        let it = WorkerItem {
            id: "HO-29".into(),
            subject: "it_services:faq:site_faq".into(),
            customer: "tester@example.com".into(),
            channel: "staff".into(),
            reason: "success_criteria_unmet".into(),
            priority: "normal".into(),
            excerpt: vec![ExcerptLine {
                role: "customer".into(),
                text: "Ile to kosztuje?".into(),
            }],
            customer_email: Some("tester@example.com".into()),
            visitor: None,
            started: "09:23".into(),
            staff_test: true,
        };
        assert_eq!(topic_name(&it), "🧪 Test chat — tester@example.com HO-29");
        assert_eq!(
            card_markdown(&it),
            "🧪 Test chat — tester@example.com\n\
             🎫 HO-29\n\
             Reason: success_criteria_unmet — it_services:faq:site_faq\n\
             ——————————\n\
             💬 Ile to kosztuje?\n\
             ——————————\n\
             Reply here to take over (the LLM pauses automatically). /auto hands it back · /close finishes and deletes this topic."
        );
        // an employee's chat with an employees job is a real one
        let employee = WorkerItem {
            staff_test: false,
            ..it
        };
        assert!(
            card_markdown(&employee).starts_with(
                "🆕 New chat — tester@example.com\n🎫 HO-29 · employee chat\nReason: "
            ),
            "{}",
            card_markdown(&employee)
        );
    }

    /// @verify=CHAT-CARD-2: a handover from another channel
    /// CHAT-CARD-2: another channel's item keeps the facts only the plain card had.
    #[test]
    fn an_item_of_another_channel_says_its_email_channel_and_priority() {
        let mut it = item();
        it.channel = "email".into();
        assert_eq!(topic_name(&it), "💬 Ada HO-57");
        assert_eq!(
            card_markdown(&it),
            "🆕 New chat — Ada\n\
             ✉️ ada@shop.example\n\
             🎫 HO-57 · via email · high priority\n\
             Reason: customer_asked — Refund <order> 42 & more\n\
             ——————————\n\
             💬 I want to talk with George\n\
             ——————————\n\
             Reply here to take over (the LLM pauses automatically). /auto hands it back · /close finishes and deletes this topic."
        );
        // rendered to Telegram HTML the angle brackets are escaped, never markup
        let html = telegram_html::html_parts(&card_markdown(&it), MAX_TEXT_CHARS).join("");
        assert!(html.contains("&lt;order&gt;"), "{html}");
        assert!(!html.contains("<order>"), "{html}");
        // no way back to the customer: the footer does not promise one
        for channel in ["api", "voice"] {
            it.channel = channel.into();
            let card = card_markdown(&it);
            assert!(card.ends_with(FOOTER_NO_WAY_BACK), "{card}");
            assert!(!card.contains("Reply here to take over"), "{card}");
        }
    }

    /// @verify=CHAT-CARD-3: a website chat without visitor facts
    /// CHAT-CARD-3: a web chat whose session row is gone gets the same card, with nothing empty or invented.
    #[test]
    fn a_web_chat_without_visitor_facts_leaves_their_lines_out() {
        let mut it = rich_item();
        it.visitor = None;
        assert_eq!(topic_name(&it), "💬 Visitor 18:22 HO-66");
        assert_eq!(
            card_markdown(&it),
            "🆕 New chat — Visitor 18:22\n\
             🎫 HO-66\n\
             Reason: customer_asked — Handover from the website chat\n\
             ——————————\n\
             🤖 Hi — I'm George's assistant.\n\
             💬 What is the difference between an analogy and a model?\n\
             I'll take this one.\n\
             ——————————\n\
             Reply here to take over (the LLM pauses automatically). /auto hands it back · /close finishes and deletes this topic."
        );
        // neither a time nor a readable customer: no invented one
        it.started.clear();
        it.customer = Uuid::nil().to_string();
        assert!(card_markdown(&it).starts_with("🆕 New chat — Visitor\n🎫 HO-66\n"));
    }

    /// @verify=CHAT-CARD-1: a staff test chat is handed over
    #[test]
    fn a_topic_name_is_one_clipped_line() {
        let mut it = item();
        it.customer = format!("{}\nsecond line", "x".repeat(200));
        let n = topic_name(&it);
        assert!(n.chars().count() <= MAX_TOPIC_NAME_CHARS, "{n}");
        assert!(!n.contains('\n'), "{n}");
        assert!(n.ends_with("… HO-57"), "the id survives the clip: {n}");
    }

    #[test]
    fn rich_topic_name_and_card_follow_the_legacy_shape() {
        let it = rich_item();
        assert_eq!(topic_name(&it), "💬 Visitor 18:22 #v4e9642f6");
        let card = card_markdown(&it);
        let expected_head = "🆕 New chat — Visitor 18:22\n\
            🔑 #v4e9642f6 · 224 earlier sessions from this network, 4 with a topic\n\
            ℹ️ Same network — NOT proof of the same person. An office, a household, or one phone switching 4G↔wifi all look like this. Search #v4e9642f6 in this group for the other threads.\n\
            Reason: customer_asked — Handover from the website chat\n\
            🟢 On the page right now — reply and they will see it live.\n\
            🌍 77.236.10.28 — Wroclaw, Lower Silesian Voivodeship, Poland (cf: PL)\n\
            🏢 P4 Sp. z o.o. · AS9141\n\
            📍 51.1028565, 17.0300577 · https://maps.google.com/?q=51.1028565,17.0300577\n\
            💻 macOS · Chrome 131\n\
            ℹ️ Location is approximate — often the carrier/ISP hub (e.g. a cell tower), not the visitor's address.";
        assert!(card.starts_with(expected_head), "{card}");
        assert!(
            card.contains(&format!("\n{SEPARATOR}\n🤖 Hi — I'm George's assistant.\n")),
            "{card}"
        );
        assert!(
            card.contains("💬 What is the difference between an analogy and a model?"),
            "{card}"
        );
        assert!(
            card.contains("\nI'll take this one.\n"),
            "staff line is bare: {card}"
        );
        assert!(
            !card.contains("ignored role"),
            "other roles are skipped: {card}"
        );
        assert!(card.ends_with(&format!("{SEPARATOR}\n{FOOTER}")), "{card}");
        assert!(
            !card.contains("\nIP: "),
            "the geo block already carries the IP: {card}"
        );
    }

    #[test]
    fn rich_card_identity_wording_covers_first_session_and_unknown_counts() {
        let mut it = rich_item();
        it.visitor.as_mut().unwrap().prior_sessions = Some(0);
        let card = card_markdown(&it);
        assert!(
            card.contains("🔑 #v4e9642f6 · first session from this network\nReason: "),
            "{card}"
        );
        assert!(!card.contains("Same network — NOT proof"), "{card}");
        it.visitor.as_mut().unwrap().prior_sessions = None;
        let card = card_markdown(&it);
        assert!(card.contains("🔑 #v4e9642f6\nReason: "), "{card}");
        assert!(!card.contains("earlier session"), "{card}");
        // one earlier session, no topics: singular wording, no topic clause
        it.visitor.as_mut().unwrap().prior_sessions = Some(1);
        it.visitor.as_mut().unwrap().prior_topics = Some(0);
        let card = card_markdown(&it);
        assert!(
            card.contains("🔑 #v4e9642f6 · 1 earlier session from this network\nℹ️"),
            "{card}"
        );
    }

    #[test]
    fn rich_card_redacts_one_time_download_links_in_transcript_and_reason() {
        let mut it = rich_item();
        it.reason = "customer_asked".into();
        it.subject = "see https://nonagentic.ai/book/download?token=abc123 now".into();
        it.excerpt = vec![ExcerptLine {
            role: "customer".into(),
            text: "here https://nonagentic.ai/book/download?x=1&token=secret99 thanks".into(),
        }];
        let card = card_markdown(&it);
        assert!(card.contains("[download link shown in the chat]"), "{card}");
        assert!(!card.contains("token=abc123"), "{card}");
        assert!(!card.contains("token=secret99"), "{card}");
        assert_eq!(
            redact_token_urls("see https://nonagentic.ai/book/download?token=abc123 now"),
            "see [download link shown in the chat] now"
        );
        // a URL without a token parameter is untouched (the map link stays)
        assert_eq!(
            redact_token_urls("https://maps.google.com/?q=1,2"),
            "https://maps.google.com/?q=1,2"
        );
        // not a word boundary before http: untouched
        assert_eq!(
            redact_token_urls("xhttps://a.test/?token=1"),
            "xhttps://a.test/?token=1"
        );
    }

    #[test]
    fn rich_card_trims_oldest_transcript_lines_with_the_warning() {
        let mut it = rich_item();
        it.excerpt = (0..80)
            .map(|i| ExcerptLine {
                role: "customer".into(),
                text: format!("message {i} {}", "x".repeat(80)),
            })
            .collect();
        let card = card_markdown(&it);
        assert!(
            card.chars().count() <= OPENING_MAX,
            "{}",
            card.chars().count()
        );
        assert!(card.contains("⚠️ Showing the last "), "{card}");
        assert!(card.contains("earlier ones did not fit."), "{card}");
        assert!(card.contains("message 79"), "the tail is kept: {card}");
        assert!(
            !card.contains("💬 message 0 "),
            "the oldest line is dropped: {card}"
        );
        assert!(
            card.ends_with("/close finishes and deletes this topic."),
            "{card}"
        );
        assert!(
            !card.contains("/block"),
            "the footer never advertises /block: {card}"
        );
    }

    #[test]
    fn rich_card_without_transcript_keeps_the_separator_and_footer() {
        let mut it = rich_item();
        it.excerpt.clear();
        let card = card_markdown(&it);
        assert!(card.ends_with(&format!("{SEPARATOR}\n{FOOTER}")), "{card}");
        assert!(!card.contains("\n💬"), "{card}");
    }

    #[test]
    fn rich_card_clips_a_single_long_line_and_keeps_the_footer() {
        let mut it = rich_item();
        // a 10,000-char multibyte message (the clip must stay on a char boundary)
        let long = "é".repeat(10_000);
        it.excerpt = vec![ExcerptLine {
            role: "customer".into(),
            text: long.clone(),
        }];
        let card = card_markdown(&it);
        assert!(
            card.chars().count() <= OPENING_MAX,
            "{}",
            card.chars().count()
        );
        assert!(card.ends_with(&format!("{SEPARATOR}\n{FOOTER}")), "{card}");
        let line = card
            .lines()
            .find(|l| l.starts_with("💬 "))
            .expect("the clipped transcript line is present");
        assert!(
            line.chars().count() <= TRANSCRIPT_LINE_MAX,
            "{}",
            line.chars().count()
        );
        assert!(line.ends_with('…'), "{line}");
        assert!(
            !card.contains(long.as_str()),
            "the full message is not sent"
        );
    }

    #[test]
    fn rich_card_clips_a_huge_head_and_keeps_the_footer() {
        let mut it = rich_item();
        it.visitor.as_mut().unwrap().intel = "x".repeat(6_000);
        let card = card_markdown(&it);
        assert!(
            card.chars().count() <= OPENING_MAX,
            "{}",
            card.chars().count()
        );
        assert!(card.starts_with("🆕 New chat — "), "{card}");
        assert!(card.ends_with(&format!("{SEPARATOR}\n{FOOTER}")), "{card}");
    }

    #[test]
    fn rich_card_without_intel_falls_back_to_the_ip_line() {
        let mut it = rich_item();
        let v = it.visitor.as_mut().unwrap();
        v.intel.clear();
        v.ip = Some("203.0.113.7".into());
        let card = card_markdown(&it);
        assert!(card.contains("\nIP: 203.0.113.7\n"), "{card}");
        assert!(!card.contains("🌍"), "{card}");
    }

    #[tokio::test]
    async fn notify_worker_creates_a_topic_posts_the_rich_card_and_returns_the_thread() {
        let (base, calls) = fake_bot().await;
        let b = binding(1, "site-admin@nonagentic.ai");
        let store = Arc::new(BindingStore::default());
        store.replace_core(vec![b.clone()]);
        let c = TelegramWorker::new(
            TelegramConfig {
                api_base: base.clone(),
            },
            store,
        )
        .unwrap();
        let target = WorkerTarget {
            binding_id: b.id.unwrap(),
            kind: "telegram".into(),
            settings: b.settings.clone(),
        };
        let thread = c
            .notify_worker(&target, &rich_item())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(thread.id, "-1004368404922:77");
        let calls = calls.lock().unwrap().clone();
        let methods: Vec<&str> = calls.iter().map(|(m, _)| m.as_str()).collect();
        assert_eq!(methods, ["createForumTopic", "sendMessage"]);
        assert_eq!(
            calls[0].1,
            json!({"chat_id": CHAT.parse::<i64>().unwrap(), "name": "💬 Visitor 18:22 #v4e9642f6"})
        );
        assert_eq!(calls[1].1["parse_mode"], json!("HTML"));
        let text = calls[1].1["text"].as_str().unwrap();
        assert!(text.contains("🆕 New chat — Visitor 18:22"), "{text}");
        assert!(text.contains("Reply here to take over"), "{text}");
    }

    #[tokio::test]
    async fn notify_worker_creates_a_topic_posts_the_card_and_returns_the_thread() {
        let (base, calls) = fake_bot().await;
        let b = binding(1, "site-admin@nonagentic.ai");
        let store = Arc::new(BindingStore::default());
        store.replace_core(vec![b.clone()]);
        let c = TelegramWorker::new(
            TelegramConfig {
                api_base: base.clone(),
            },
            store,
        )
        .unwrap();
        let target = WorkerTarget {
            binding_id: b.id.unwrap(),
            kind: "telegram".into(),
            settings: b.settings.clone(),
        };
        let thread = c.notify_worker(&target, &item()).await.unwrap().unwrap();
        assert_eq!(thread.channel, "telegram");
        assert_eq!(thread.id, "-1004368404922:77");
        assert_eq!(thread.route["chat_id"], CHAT);
        assert_eq!(thread.route[THREAD_KEY], "77");
        assert_eq!(thread.route["binding_id"], b.id.unwrap().to_string());
        let calls = calls.lock().unwrap().clone();
        let methods: Vec<&str> = calls.iter().map(|(m, _)| m.as_str()).collect();
        assert_eq!(methods, ["createForumTopic", "sendMessage"]);
        assert_eq!(
            calls[0].1,
            json!({"chat_id": CHAT.parse::<i64>().unwrap(), "name": "💬 Ada HO-57"})
        );
        assert_eq!(calls[1].1["chat_id"], json!(CHAT.parse::<i64>().unwrap()));
        assert_eq!(calls[1].1["message_thread_id"], json!(77));
        assert_eq!(calls[1].1["parse_mode"], json!("HTML"));
        assert!(
            calls[1].1["text"]
                .as_str()
                .unwrap()
                .contains("&lt;order&gt;")
        );
        assert!(!calls[0].1.to_string().contains(TOKEN));
        // a target whose binding is not a complete worker binding: typed refusal, no Bot API call
        let bad = WorkerTarget {
            binding_id: Uuid::from_u128(999),
            kind: "telegram".into(),
            settings: json!({}),
        };
        assert_eq!(
            c.notify_worker(&bad, &item()).await,
            Err(ChannelError::Invalid("binding_not_loaded"))
        );
    }

    #[tokio::test]
    async fn worker_note_posts_the_text_into_the_topic() {
        let (base, calls) = fake_bot().await;
        let b = binding(1, "site-admin@nonagentic.ai");
        let store = Arc::new(BindingStore::default());
        store.replace_core(vec![b.clone()]);
        let c = TelegramWorker::new(TelegramConfig { api_base: base }, store)
            .unwrap()
            .with_binding(&b)
            .unwrap();
        let conv = ConversationRef {
            channel: "telegram".into(),
            id: "-1004368404922:77".into(),
            route: BTreeMap::from([
                ("chat_id".to_string(), CHAT.to_string()),
                (THREAD_KEY.to_string(), "77".to_string()),
            ]),
        };
        c.worker_note(&conv, "💬 hi <there> & *welcome*")
            .await
            .unwrap();
        let calls = calls.lock().unwrap().clone();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, "sendMessage");
        assert_eq!(calls[0].1["chat_id"], json!(CHAT.parse::<i64>().unwrap()));
        assert_eq!(calls[0].1["message_thread_id"], json!(77));
        assert_eq!(calls[0].1["parse_mode"], json!("HTML"));
        let text = calls[0].1["text"].as_str().unwrap();
        assert!(
            text.contains("💬 hi &lt;there&gt; &amp; <i>welcome</i>"),
            "{text}"
        );
        assert!(!calls[0].1.to_string().contains(TOKEN));
        // no bound binding: a typed refusal, no Bot API call
        let bare = worker(Arc::new(BindingStore::default()));
        assert_eq!(
            bare.worker_note(&conv, "x").await,
            Err(ChannelError::Unauthenticated("binding_not_configured"))
        );
        // a thread whose route names no valid chat: a typed refusal
        let bad = ConversationRef {
            channel: "telegram".into(),
            id: "x".into(),
            route: BTreeMap::from([("chat_id".to_string(), "nope".to_string())]),
        };
        assert_eq!(
            c.worker_note(&bad, "x").await,
            Err(ChannelError::Invalid("missing_route"))
        );
    }

    #[tokio::test]
    async fn worker_note_refuses_a_thread_in_another_chat() {
        let (base, calls) = fake_bot().await;
        let b = binding(1, "site-admin@nonagentic.ai");
        let store = Arc::new(BindingStore::default());
        store.replace_core(vec![b.clone()]);
        let c = TelegramWorker::new(TelegramConfig { api_base: base }, store)
            .unwrap()
            .with_binding(&b)
            .unwrap();
        let other_chat = "-1009999999999";
        assert_ne!(other_chat, CHAT);
        let other = ConversationRef {
            channel: "telegram".into(),
            id: format!("{other_chat}:77"),
            route: BTreeMap::from([
                ("chat_id".to_string(), other_chat.to_string()),
                (THREAD_KEY.to_string(), "77".to_string()),
            ]),
        };
        assert_eq!(
            c.worker_note(&other, "x").await,
            Err(ChannelError::Invalid("thread_not_this_binding"))
        );
        assert!(
            calls.lock().unwrap().is_empty(),
            "no Bot API call for another chat"
        );
    }

    #[tokio::test]
    async fn deliver_posts_the_confirmation_into_the_topic() {
        let (base, calls) = fake_bot().await;
        let b = binding(1, "site-admin@nonagentic.ai");
        let store = Arc::new(BindingStore::default());
        store.replace_core(vec![b.clone()]);
        let c = TelegramWorker::new(TelegramConfig { api_base: base }, store)
            .unwrap()
            .with_binding(&b)
            .unwrap();
        let conv = ConversationRef {
            channel: "telegram".into(),
            id: "-1004368404922:77".into(),
            route: BTreeMap::from([
                ("chat_id".to_string(), CHAT.to_string()),
                (THREAD_KEY.to_string(), "77".to_string()),
            ]),
        };
        c.deliver(&conv, Outbound::Text(workers::SENT.into()))
            .await
            .unwrap();
        let calls = calls.lock().unwrap().clone();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, "sendMessage");
        assert_eq!(calls[0].1["message_thread_id"], json!(77));
        assert_eq!(calls[0].1["text"], json!(workers::SENT));
    }

    /// A fake relay endpoint: records every POST's secret header and JSON body.
    async fn fake_forward() -> (String, Arc<Mutex<Vec<(Option<String>, Value)>>>) {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        let app = axum::Router::new().route(
            "/hook",
            axum::routing::post(
                move |headers: axum::http::HeaderMap, axum::Json(body): axum::Json<Value>| {
                    let log = log.clone();
                    async move {
                        let secret = headers
                            .get(SECRET_HEADER)
                            .and_then(|v| v.to_str().ok())
                            .map(str::to_string);
                        log.lock().unwrap().push((secret, body));
                        axum::Json(json!({"ok": true}))
                    }
                },
            ),
        );
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
        (format!("http://{addr}"), seen)
    }

    /// A bound connector whose bot relays to `url` with `secret` (the binding's own forward config is tested by
    /// `forward_settings_need_an_https_url_and_a_valid_secret`).
    fn with_forward(b: &Binding, url: &str, secret: &str) -> TelegramWorker {
        let mut c = bound(b);
        let bot = WorkerBot::from_binding(b).unwrap();
        c.bot = Some(Arc::new(WorkerBot {
            forward: Some(Forward {
                url: url.into(),
                secret: secret.into(),
            }),
            ..bot
        }));
        c
    }

    #[test]
    fn forward_settings_need_an_https_url_and_a_valid_secret() {
        let mut b = binding(1, "a@b.co");
        b.settings["forward_url"] = json!("https://web-chat.example/api/telegram/webhook");
        assert!(forward_of(&b).is_none(), "no forward_secret: no relay");
        b.credential
            .as_mut()
            .unwrap()
            .insert("forward_secret".into(), "forward-secret-0001".into());
        let f = forward_of(&b).expect("both present");
        assert_eq!(f.url, "https://web-chat.example/api/telegram/webhook");
        b.settings["forward_url"] = json!("http://web-chat.example/hook");
        assert!(forward_of(&b).is_none(), "https only");
        b.settings["forward_url"] = json!("https://web-chat.example/hook");
        b.credential
            .as_mut()
            .unwrap()
            .insert("forward_secret".into(), "short".into());
        assert!(forward_of(&b).is_none(), "secret shape");
    }

    #[tokio::test]
    async fn a_relayed_update_reaches_the_forward_url_verbatim_with_the_secret() {
        let (url, seen) = fake_forward().await;
        let b = binding(1, "site-admin@nonagentic.ai");
        let c = with_forward(&b, &format!("{url}/hook"), "forward-secret-0001");
        let auth = IngressAuth::default();
        // a callback_query (a signup Approve/Reject button press) is not a staff reply: the edge hands it to the
        // connector's relay, which posts it verbatim with the forward secret
        let cq = json!({
            "update_id": 9,
            "callback_query": {"id": "q1", "from": {"id": STAFF_ID}, "data": "signup:approve:1"}
        });
        let out = c
            .ingest(&req(Some(SECRET), cq.clone()), &auth)
            .await
            .unwrap();
        assert!(matches!(out, Ingress::Staff { staff, .. } if staff.is_empty()));
        c.relay_unhandled(&req(Some(SECRET), cq.clone())).await;
        // a message in another chat is not this binding's staff reply either: relayed
        let mut other = group_update(11, STAFF_ID, None, "hello");
        other["message"]["chat"]["id"] = json!(-100999);
        c.relay_unhandled(&req(Some(SECRET), other.clone())).await;
        // a staff reply inside a forum topic is the connector's own staff call: the edge consumes it and never
        // hands it to the relay (ingest still classifies it as one staff message)
        let reply = group_update(10, STAFF_ID, Some(77), "taking this one");
        let out = c
            .ingest(&req(Some(SECRET), reply.clone()), &auth)
            .await
            .unwrap();
        assert!(matches!(out, Ingress::Staff { staff, .. } if staff.len() == 1));
        let seen = seen.lock().unwrap().clone();
        assert_eq!(seen.len(), 2, "{seen:?}");
        assert_eq!(seen[0].0.as_deref(), Some("forward-secret-0001"));
        assert_eq!(seen[0].1, cq);
        assert_eq!(seen[1].1, other);
    }

    #[tokio::test]
    async fn a_binding_without_a_forward_url_never_relays() {
        let (url, seen) = fake_forward().await;
        let b = binding(1, "site-admin@nonagentic.ai");
        let mut c = bound(&b);
        let bot = WorkerBot::from_binding(&b).unwrap();
        assert!(bot.forward.is_none(), "no forward_url: no relay");
        c.bot = Some(Arc::new(bot));
        let cq = json!({"update_id": 9, "callback_query": {"id": "q1", "from": {"id": STAFF_ID}, "data": "x"}});
        c.relay_unhandled(&req(Some(SECRET), cq)).await;
        assert!(seen.lock().unwrap().is_empty());
        let _ = url;
    }
}
