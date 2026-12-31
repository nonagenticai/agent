//! Route table: `binding_id` → the owning product's internal base URL.
//!
//! Phase 1 loads the table from a mounted JSON file (`INGRESS_ROUTES_FILE`) and re-reads it on a timer. `RouteRegistry`
//! is the seam a Phase 2 database-backed registry replaces; the HTTP layer only calls [`RouteRegistry::lookup`].
//!
//! File schema (an object with `routes`, or a bare array):
//!
//! ```json
//! {"routes": [
//!   {"binding_id": "…", "kind": "telegram", "product": "agent",
//!    "target_url": "http://agent-edge.agent:8099", "enabled": true}
//! ]}
//! ```
//!
//! `target_url` is the product's base URL (scheme + host + optional base path); the ingress appends the product's
//! inbound path (`crate::proxy::upstream_url`). `enabled` defaults to `true`; a disabled entry is treated exactly like
//! an unknown binding (200 no-op). An unknown binding is never an existence oracle for Telegram.
use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, PoisonError, RwLock};
use std::time::Duration;

use anyhow::Context;
use serde::Deserialize;

/// The channel kinds this ingress serves in Phase 1.
pub const SUPPORTED_KINDS: [&str; 1] = ["telegram"];

/// The product that owns a binding and receives its forwarded updates.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Product {
    Agent,
    Conveyor,
    Carebus,
}

impl Product {
    pub fn as_str(self) -> &'static str {
        match self {
            Product::Agent => "agent",
            Product::Conveyor => "conveyor",
            Product::Carebus => "carebus",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        [Product::Agent, Product::Conveyor, Product::Carebus]
            .into_iter()
            .find(|p| p.as_str() == s)
    }
}

/// One enabled-or-disabled route. `target_url` has no trailing slash and no query/fragment.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Route {
    pub binding_id: String,
    pub kind: String,
    pub product: Product,
    pub target_url: String,
    pub enabled: bool,
}

#[derive(Clone, Debug, Default)]
pub struct RouteTable {
    by_id: HashMap<String, Route>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RouteInput {
    binding_id: String,
    kind: String,
    product: String,
    target_url: String,
    #[serde(default = "yes")]
    enabled: bool,
}

fn yes() -> bool {
    true
}

#[derive(Deserialize)]
#[serde(untagged)]
enum FileShape {
    List(Vec<RouteInput>),
    Object { routes: Vec<RouteInput> },
}

impl RouteTable {
    /// Parse the JSON route file (object `{routes: [...]}` or bare array).
    pub fn parse(bytes: &[u8]) -> Result<Self, String> {
        let shape: FileShape =
            serde_json::from_slice(bytes).map_err(|e| format!("invalid routes JSON: {e}"))?;
        let inputs = match shape {
            FileShape::List(v) | FileShape::Object { routes: v } => v,
        };
        let mut routes = Vec::with_capacity(inputs.len());
        for input in inputs {
            let product = Product::parse(&input.product).ok_or_else(|| {
                format!(
                    "route '{}': unknown product '{}' (expected agent, conveyor or carebus)",
                    input.binding_id, input.product
                )
            })?;
            routes.push(Route {
                binding_id: input.binding_id,
                kind: input.kind,
                product,
                target_url: input.target_url,
                enabled: input.enabled,
            });
        }
        Self::from_routes(routes)
    }

    /// Validate and build a table from routes already in memory (tests, and the Phase 2 registry's adapter).
    pub fn from_routes(routes: Vec<Route>) -> Result<Self, String> {
        let mut by_id = HashMap::with_capacity(routes.len());
        for mut route in routes {
            if !valid_binding_id(&route.binding_id) {
                return Err(format!(
                    "route '{}': binding_id must be 1..=128 characters of A-Z a-z 0-9 . _ -",
                    route.binding_id
                ));
            }
            if !SUPPORTED_KINDS.contains(&route.kind.as_str()) {
                return Err(format!(
                    "route '{}': unsupported kind '{}' (supported: {})",
                    route.binding_id,
                    route.kind,
                    SUPPORTED_KINDS.join(", ")
                ));
            }
            route.target_url = validate_target_url(&route.target_url)
                .map_err(|e| format!("route '{}': {e}", route.binding_id))?;
            if by_id.contains_key(&route.binding_id) {
                return Err(format!("duplicate binding_id '{}'", route.binding_id));
            }
            by_id.insert(route.binding_id.clone(), route);
        }
        Ok(Self { by_id })
    }

    /// The enabled route for `binding_id`; a disabled entry answers `None` (the same as an unknown one).
    pub fn get(&self, binding_id: &str) -> Option<&Route> {
        self.by_id.get(binding_id).filter(|r| r.enabled)
    }

    /// All entries in the file, enabled or disabled.
    pub fn len(&self) -> usize {
        self.by_id.len()
    }

    pub fn is_empty(&self) -> bool {
        self.by_id.is_empty()
    }
}

/// A binding id is a routing key, not a secret: 1..=128 characters of `A-Z a-z 0-9 . _ -`. Anything else in a path
/// can never name a route (and is answered like an unknown binding).
pub fn valid_binding_id(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// `target_url` must be an http(s) URL with a host and no query or fragment; a trailing slash is trimmed.
fn validate_target_url(s: &str) -> Result<String, String> {
    let parsed = reqwest::Url::parse(s).map_err(|e| format!("invalid target_url: {e}"))?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
        return Err("target_url must be an http(s) URL with a host".into());
    }
    if parsed.query().is_some() || parsed.fragment().is_some() {
        return Err("target_url must not carry a query or fragment".into());
    }
    Ok(s.trim_end_matches('/').to_string())
}

/// Phase 2 seam: anything that resolves a `binding_id` to its owning product route. The HTTP layer only awaits
/// `lookup`; a database-backed registry (or a cache refreshed from the products) implements the same trait.
pub trait RouteRegistry: Send + Sync {
    fn lookup<'a>(
        &'a self,
        binding_id: &'a str,
    ) -> Pin<Box<dyn Future<Output = Option<Route>> + Send + 'a>>;
    /// Number of entries loaded (enabled or disabled), for `/readyz`.
    fn count(&self) -> usize;
}

/// A fixed in-memory table (tests, and any non-file caller).
pub struct TableRegistry(pub Arc<RouteTable>);

impl RouteRegistry for TableRegistry {
    fn lookup<'a>(
        &'a self,
        binding_id: &'a str,
    ) -> Pin<Box<dyn Future<Output = Option<Route>> + Send + 'a>> {
        let route = self.0.get(binding_id).cloned();
        Box::pin(async move { route })
    }

    fn count(&self) -> usize {
        self.0.len()
    }
}

/// A route table read from a JSON file and hot-reloaded when the file's bytes change. A reload that fails to parse
/// keeps the last good table.
pub struct FileRouteRegistry {
    path: PathBuf,
    state: RwLock<FileState>,
}

struct FileState {
    table: Arc<RouteTable>,
    bytes: Vec<u8>,
}

impl FileRouteRegistry {
    /// Read and validate the file at `path`; a missing or invalid file is a boot error naming the path.
    pub fn load(path: impl Into<PathBuf>) -> anyhow::Result<Self> {
        let path = path.into();
        let bytes = std::fs::read(&path)
            .with_context(|| format!("reading routes file {}", path.display()))?;
        let table = RouteTable::parse(&bytes)
            .map_err(|e| anyhow::anyhow!("routes file {}: {e}", path.display()))?;
        Ok(Self {
            path,
            state: RwLock::new(FileState {
                table: Arc::new(table),
                bytes,
            }),
        })
    }

    /// Re-read the file. `Ok(true)` = changed and swapped; `Ok(false)` = unchanged; `Err` = read/parse failure, the
    /// previous table stays in service.
    pub fn reload(&self) -> Result<bool, String> {
        let bytes = std::fs::read(&self.path)
            .map_err(|e| format!("reading routes file {}: {e}", self.path.display()))?;
        {
            let st = self.state.read().unwrap_or_else(PoisonError::into_inner);
            if st.bytes == bytes {
                return Ok(false);
            }
        }
        let table = RouteTable::parse(&bytes)
            .map_err(|e| format!("routes file {}: {e}", self.path.display()))?;
        let mut st = self.state.write().unwrap_or_else(PoisonError::into_inner);
        st.table = Arc::new(table);
        st.bytes = bytes;
        Ok(true)
    }

    pub fn snapshot(&self) -> Arc<RouteTable> {
        self.state
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .table
            .clone()
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Spawn the periodic re-read task; the first tick is skipped (the file was just loaded).
    pub fn spawn_reload(registry: Arc<Self>, every: Duration) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(every);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            tick.tick().await;
            loop {
                tick.tick().await;
                match registry.reload() {
                    Ok(true) => {
                        tracing::info!(routes = registry.count(), "channel_ingress_routes_reloaded")
                    }
                    Ok(false) => {}
                    Err(e) => tracing::warn!(error = %e, "channel_ingress_routes_reload_failed"),
                }
            }
        })
    }
}

impl RouteRegistry for FileRouteRegistry {
    fn lookup<'a>(
        &'a self,
        binding_id: &'a str,
    ) -> Pin<Box<dyn Future<Output = Option<Route>> + Send + 'a>> {
        let route = self.snapshot().get(binding_id).cloned();
        Box::pin(async move { route })
    }

    fn count(&self) -> usize {
        self.snapshot().len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BIND: &str = "6f1c2a3b-4d5e-4f60-8a7b-9c0d1e2f3a4b";

    fn route(binding_id: &str, product: Product, target_url: &str) -> Route {
        Route {
            binding_id: binding_id.into(),
            kind: "telegram".into(),
            product,
            target_url: target_url.into(),
            enabled: true,
        }
    }

    #[test]
    fn parses_both_file_shapes_and_trims_the_target_slash() {
        let obj = serde_json::json!({"routes": [
            {"binding_id": BIND, "kind": "telegram", "product": "conveyor",
             "target_url": "http://conveyor.conveyor:8930/"}
        ]});
        let t = RouteTable::parse(obj.to_string().as_bytes()).unwrap();
        let r = t.get(BIND).unwrap();
        assert_eq!(r.product, Product::Conveyor);
        assert_eq!(r.target_url, "http://conveyor.conveyor:8930");
        assert!(r.enabled);

        let list = serde_json::json!([
            {"binding_id": "carebus-1", "kind": "telegram", "product": "carebus",
             "target_url": "http://carebus.care-bus:8100", "enabled": false}
        ]);
        let t = RouteTable::parse(list.to_string().as_bytes()).unwrap();
        assert_eq!(t.len(), 1);
        assert!(
            t.get("carebus-1").is_none(),
            "disabled entry is no-op like unknown"
        );
    }

    #[test]
    fn invalid_entries_are_refused_with_the_binding_named() {
        let bad = [
            (
                "bad product",
                serde_json::json!({"binding_id": BIND, "kind": "telegram", "product": "nope", "target_url": "http://x:1"}),
                "unknown product",
            ),
            (
                "bad kind",
                serde_json::json!({"binding_id": BIND, "kind": "slack", "product": "agent", "target_url": "http://x:1"}),
                "unsupported kind",
            ),
            (
                "bad url",
                serde_json::json!({"binding_id": BIND, "kind": "telegram", "product": "agent", "target_url": "ftp://x/1"}),
                "http(s)",
            ),
            (
                "query",
                serde_json::json!({"binding_id": BIND, "kind": "telegram", "product": "agent", "target_url": "http://x:1/?a=1"}),
                "query",
            ),
            (
                "fragment",
                serde_json::json!({"binding_id": BIND, "kind": "telegram", "product": "agent", "target_url": "http://x:1/#f"}),
                "query or fragment",
            ),
            (
                "binding id",
                serde_json::json!({"binding_id": "bad/id", "kind": "telegram", "product": "agent", "target_url": "http://x:1"}),
                "binding_id",
            ),
            (
                "unknown field",
                serde_json::json!({"binding_id": BIND, "kind": "telegram", "product": "agent", "target_url": "http://x:1", "extra": 1}),
                "invalid routes JSON",
            ),
        ];
        for (name, entry, want) in bad {
            let body = serde_json::json!({"routes": [entry]});
            let err = RouteTable::parse(body.to_string().as_bytes()).unwrap_err();
            assert!(err.contains(want), "{name}: {err}");
        }
    }

    #[test]
    fn duplicate_binding_ids_are_refused() {
        let r = route(BIND, Product::Agent, "http://a:1");
        let err = RouteTable::from_routes(vec![r.clone(), r]).unwrap_err();
        assert!(err.contains("duplicate binding_id"), "{err}");
    }

    #[test]
    fn binding_id_validation_is_bounded_and_safe() {
        assert!(valid_binding_id(BIND));
        assert!(valid_binding_id("carebus_default.1"));
        assert!(!valid_binding_id(""));
        assert!(!valid_binding_id("a/b"));
        assert!(!valid_binding_id(&"a".repeat(129)));
        assert!(valid_binding_id(&"a".repeat(128)));
    }

    fn temp_path(tag: &str) -> PathBuf {
        use std::time::{SystemTime, UNIX_EPOCH};
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!(
            "channel-ingress-{tag}-{}-{nanos}.json",
            std::process::id()
        ))
    }

    #[test]
    fn file_registry_reloads_changed_routes_and_keeps_the_last_good_table() {
        let path = temp_path("routes");
        let doc = |entries: &str| format!(r#"{{"routes":{entries}}}"#);
        let a =
            r#"[{"binding_id":"a","kind":"telegram","product":"agent","target_url":"http://a:1"}]"#;
        let b = r#"[{"binding_id":"b","kind":"telegram","product":"carebus","target_url":"http://b:2"}]"#;
        std::fs::write(&path, doc(a)).unwrap();
        let reg = FileRouteRegistry::load(&path).unwrap();
        assert!(reg.snapshot().get("a").is_some());
        assert!(reg.snapshot().get("b").is_none());
        assert_eq!(reg.count(), 1);

        // same bytes: no swap reported
        assert!(!reg.reload().unwrap());

        std::fs::write(&path, doc(b)).unwrap();
        assert!(reg.reload().unwrap());
        let snap = reg.snapshot();
        assert!(snap.get("a").is_none());
        assert_eq!(snap.get("b").unwrap().product, Product::Carebus);

        // broken JSON keeps the last good table
        std::fs::write(&path, b"{not json").unwrap();
        assert!(reg.reload().is_err());
        assert!(reg.snapshot().get("b").is_some());

        // missing file is a boot error naming the path
        let err = FileRouteRegistry::load(temp_path("missing")).err().unwrap();
        assert!(err.to_string().contains("reading routes file"), "{err}");
        let _ = std::fs::remove_file(&path);
    }
}
