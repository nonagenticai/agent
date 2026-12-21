//! Default operation routes (B4 R10) behind [`RouteResolver`]: where the runner sends an operation call of a scope.
//!
//! | Operation | Target |
//! |---|---|
//! | `knowledge.search`, `knowledge.answer` | `builtin` (`knowledge`, K49) |
//! | `rule.evaluate` (any variant) | `builtin` (`rule`, K49) |
//! | `credential.verify` (plain form) | `builtin` (`credential`: the conversation's KYC identity, never a typed factor) |
//! | `case.create{handover}`, `case.create{complaint}` | `agent_cases` (the fallback case store) |
//! | `case.comment` | `agent_cases` (the agent-owned case timeline; a stored instance route overrides) |
//! | `interaction.send` | `builtin` (`interaction_send`: the conversation's own channel; a stored instance route overrides) |
//! | `drawing.vectorise` | `builtin` (`drawing`: the conversation image, vectorised through conveyor) |
//! | `image.generate` | `builtin` (`image`: a text-to-image render through conveyor, stored as a conversation attachment) |
//! //! | anything else | `not_offered` |
//!
//! B7's `operation_route` rows (0094) are consulted BEFORE these
//! defaults: the runner's [`EffectiveRoutes`] reads the job's effective routes (`connectors::routes_store::effective`,
//! R10) first and falls back to [`DefaultRoutes::default_target`].
//!
//! [`ResolvedTarget`] is B7's `connectors::runtime::ResolvedTarget` (re-exported): one type from the resolver to the
//! executor.
use std::collections::HashSet;

use futures_util::future::BoxFuture;
use sqlx::PgConnection;
use uuid::Uuid;

use super::scope::Env;
use crate::error::ApiResult;

/// An instance id the integration tests use for a stub connector instance (not read by any runtime logic).
pub const DEMO_STUB_INSTANCE: &str = "demo-retail-stub";

pub use crate::connectors::runtime::ResolvedTarget;

/// The `operation_call.route` text of a target (0062 CHECK: `agent_cases` is stored as `fallback`).
pub fn route_kind(t: &ResolvedTarget) -> &'static str {
    match t {
        ResolvedTarget::Instance { .. } => "instance",
        ResolvedTarget::Builtin { .. } => "builtin",
        ResolvedTarget::AgentCases => "fallback",
        ResolvedTarget::DeepLink { .. } => "deep_link",
        ResolvedTarget::NotOffered => "not_offered",
    }
}

/// One route question: operation `op` (`object.verb` / `object.verb{variant}`) of a scope.
#[derive(Clone, Debug)]
pub struct RouteQuery {
    pub tenant: Uuid,
    pub job_id: Uuid,
    pub job_key: String,
    pub env: Env,
    pub op: String,
}

/// Resolves an operation of a scope to its target. B7 implements it over `operation_route`; B4 ships
/// [`DefaultRoutes`]. Runs inside the caller's (tenant-scoped) transaction, never across an upstream call.
pub trait RouteResolver: Send + Sync {
    fn resolve<'a>(
        &'a self,
        c: &'a mut PgConnection,
        q: &'a RouteQuery,
    ) -> BoxFuture<'a, ApiResult<ResolvedTarget>>;

    /// The subset of `ops` this resolver offers (target other than `not_offered`). The default loops
    /// [`Self::resolve`]; database-backed resolvers should override it with one route read for the job/env.
    fn offered<'a>(
        &'a self,
        c: &'a mut PgConnection,
        q: &'a RouteQuery,
        ops: &'a [String],
    ) -> BoxFuture<'a, ApiResult<HashSet<String>>> {
        Box::pin(async move {
            let mut out = HashSet::new();
            for op in ops {
                let oq = RouteQuery {
                    op: op.clone(),
                    ..q.clone()
                };
                if !matches!(
                    self.resolve(&mut *c, &oq).await?,
                    ResolvedTarget::NotOffered
                ) {
                    out.insert(op.clone());
                }
            }
            Ok(out)
        })
    }
}

/// The R10 defaults (pure: reads no table).
#[derive(Clone, Debug)]
pub struct DefaultRoutes;

impl DefaultRoutes {
    pub fn new() -> DefaultRoutes {
        DefaultRoutes
    }

    /// The default target of `q` (R10, table in the module docs).
    pub fn default_target(&self, q: &RouteQuery) -> ResolvedTarget {
        let op = q.op.as_str();
        if let Some(detail) = builtin_family(op) {
            return ResolvedTarget::Builtin {
                detail: Some(detail.to_owned()),
            };
        }
        if op == "case.create{handover}" || op == "case.create{complaint}" {
            return ResolvedTarget::AgentCases;
        }
        // the agent's own case store answers a comment on its case (an external helpdesk is a stored instance route,
        // which wins before this default)
        if op == "case.comment" {
            return ResolvedTarget::AgentCases;
        }
        // a confirmation or change notice goes out over the conversation's own channel; a connector route overrides
        if op == "interaction.send" {
            return ResolvedTarget::Builtin {
                detail: Some("interaction_send".to_owned()),
            };
        }
        ResolvedTarget::NotOffered
    }
}

/// The built-in family (`knowledge`, `rule`, `credential`, `drawing`, `image`, `surface`) of operation `op`, if it
/// is a built-in: `knowledge.search`, `knowledge.answer`, `rule.evaluate` (any variant, the rule id), the plain
/// `credential.verify` (the conversation's KYC identity satisfies it; it never asks for a typed factor, owner KYC
/// ruling 2026-10-26), `drawing.vectorise` (the customer's image → SVG, through the conveyor),
/// `image.generate` (a text-to-image render through the conveyor, stored as a conversation attachment) and
/// `surface.show` (one authored surface template on the conversation's own stream).
pub fn builtin_family(op: &str) -> Option<&'static str> {
    let family = op.split('.').next().unwrap_or_default();
    let verb_part = op.split_once('.').map_or("", |(_, v)| v);
    let verb = verb_part.split('{').next().unwrap_or_default();
    let builtin = match (family, verb) {
        ("knowledge", "search" | "answer") => Some("knowledge"),
        ("rule", "evaluate") => Some("rule"),
        ("credential", "verify") => Some("credential"),
        // the customer's image in this conversation → SVG, through the conveyor (crate::conveyor)
        ("drawing", "vectorise") => Some("drawing"),
        // text-to-image through the conveyor's Jeveration action, stored as a conversation attachment
        ("image", "generate") => Some("image"),
        // web presence: one authored surface template rendered on the conversation's own stream
        ("surface", "show") => Some("surface"),
        _ => None,
    };
    builtin.filter(|_| verb_part == verb || family == "rule")
}

impl Default for DefaultRoutes {
    fn default() -> Self {
        Self::new()
    }
}

impl RouteResolver for DefaultRoutes {
    fn resolve<'a>(
        &'a self,
        _c: &'a mut PgConnection,
        q: &'a RouteQuery,
    ) -> BoxFuture<'a, ApiResult<ResolvedTarget>> {
        let target = self.default_target(q);
        Box::pin(async move { Ok(target) })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn q(op: &str, env: Env) -> RouteQuery {
        RouteQuery {
            tenant: Uuid::from_u128(1),
            job_id: Uuid::from_u128(2),
            job_key: "customer_care_agent".into(),
            env,
            op: op.into(),
        }
    }

    #[test]
    fn r10_defaults() {
        let r = DefaultRoutes::new();
        let builtin = |d: &str| ResolvedTarget::Builtin {
            detail: Some(d.into()),
        };
        assert_eq!(
            r.default_target(&q("knowledge.search", Env::Prod)),
            builtin("knowledge")
        );
        assert_eq!(
            r.default_target(&q("rule.evaluate{RET-01}", Env::Test)),
            builtin("rule")
        );
        assert_eq!(
            r.default_target(&q("case.create{handover}", Env::Test)),
            ResolvedTarget::AgentCases
        );
        // K49: the identity check runs in agent, so it needs no route and never asks for a typed factor
        assert_eq!(
            r.default_target(&q("credential.verify", Env::Prod)),
            builtin("credential")
        );
        // the agent's own case store answers a comment; an external helpdesk is a stored instance route
        assert_eq!(
            r.default_target(&q("case.comment", Env::Prod)),
            ResolvedTarget::AgentCases
        );
        // a confirmation or notice goes out over the conversation's own channel
        assert_eq!(
            r.default_target(&q("interaction.send", Env::Prod)),
            builtin("interaction_send")
        );
        // the conversation image is vectorised by agent itself, through conveyor
        assert_eq!(
            r.default_target(&q("drawing.vectorise", Env::Prod)),
            builtin("drawing")
        );
        // a text-to-image render runs in agent itself, through conveyor
        assert_eq!(
            r.default_target(&q("image.generate", Env::Prod)),
            builtin("image")
        );
        // a variant of a built-in is not a built-in
        assert_eq!(
            r.default_target(&q("credential.verify{x}", Env::Test)),
            ResolvedTarget::NotOffered
        );
        assert_eq!(
            r.default_target(&q("drawing.vectorise{x}", Env::Test)),
            ResolvedTarget::NotOffered
        );
        assert_eq!(
            r.default_target(&q("image.generate{x}", Env::Test)),
            ResolvedTarget::NotOffered
        );
        // anything else is not offered by default
        assert_eq!(
            r.default_target(&q("order.read", Env::Test)),
            ResolvedTarget::NotOffered
        );
        assert_eq!(
            r.default_target(&q("knowledge.search{x}", Env::Test)),
            ResolvedTarget::NotOffered
        );
    }
}
