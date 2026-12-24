use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::path::Path;
use std::time::Instant;

use anyhow::{anyhow, Context, Result};
use serde::{Deserialize, Serialize};

/// Operating mode of this daemon instance.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Mode {
    #[default]
    Node,
    Subscribe,
    NodeSubscribe,
}

/// Least `requestTimeoutMs` a service may have: a new tunnel's setup is
/// bounded by it too, and takes a few round trips.
pub const MIN_REQUEST_TIMEOUT_MS: u64 = 10;

/// A single service exposed by a node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Service {
    pub name: String,
    pub node_id: String,
    pub node_port: u16,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub domains: Vec<String>,
    /// Relative share of new connections this instance receives among all
    /// instances of the same service. `0` drains it (no new connections).
    #[serde(default = "default_weight", skip_serializing_if = "is_default_weight")]
    pub weight: u32,
    /// Maximum concurrent connections each subscriber opens to this instance.
    /// When every instance is at its limit, new connections are rejected
    /// rather than queued. `None` means unlimited.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_connections: Option<u32>,
    /// How subscribers proxy this service. A service is proxied as HTTP only
    /// when every instance says `http`.
    #[serde(default, skip_serializing_if = "Protocol::is_tcp")]
    pub protocol: Protocol,
    /// HTTP only: time allowed for this instance to send response headers
    /// (at least [`MIN_REQUEST_TIMEOUT_MS`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_timeout_ms: Option<u64>,
    /// Path the hosting node GETs to health-check this instance; any non-2xx
    /// status counts as a failure. Unset: a TCP connect check only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub health_path: Option<String>,
    /// Free-form key/value labels that routes select instances by
    /// (e.g. `version: v2`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub labels: BTreeMap<String, String>,
    /// Free-form key/value metadata for integrations, kept as-is and served
    /// by the subscribe REST API (e.g. `traefik.scheme: h2c` for the Traefik
    /// plugin). Stouter itself does not interpret it.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub meta: BTreeMap<String, String>,
    /// Fixed `127.0.0.1` port subscribers open this service's proxy on,
    /// instead of a random one. Every instance that sets it must agree.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_port: Option<u16>,
}

/// True if `labels` include every key/value in `selector`.
pub fn labels_match(labels: &BTreeMap<String, String>, selector: &BTreeMap<String, String>) -> bool {
    selector.iter().all(|(k, v)| labels.get(k) == Some(v))
}

/// An L7 routing rule for an `http` service.
///
/// A service's routes are tried in order; the first whose `match` fits the
/// request decides which instances may serve it. Requests matching no route
/// go to all instances.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Route {
    /// Optional name, shown in access logs and metrics.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Service this route applies to.
    pub service: String,
    /// Conditions a request must meet; all must hold. Empty matches all.
    #[serde(default, rename = "match")]
    pub matches: RouteMatch,
    /// Instance subsets to send matching requests to, split by weight.
    pub backends: Vec<RouteBackend>,
}

impl Route {
    /// Label for logs and metrics: the name, or the route's position.
    pub fn label(&self, index: usize) -> String {
        self.name.clone().unwrap_or_else(|| format!("#{index}"))
    }
}

/// Request conditions for a [`Route`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RouteMatch {
    /// Path prefix, matched on segment boundaries: `/v2` matches `/v2` and
    /// `/v2/users` but not `/v20`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path_prefix: Option<String>,
    /// Exact request method, e.g. `GET`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub method: Option<String>,
    /// Headers that must be present with exactly these values (names are
    /// case-insensitive).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub headers: BTreeMap<String, String>,
}

impl RouteMatch {
    /// Whether a request with this method, path and headers matches.
    /// `header` looks up a header value by (lowercase) name.
    pub fn matches<'a>(
        &self,
        method: &str,
        path: &str,
        header: impl Fn(&str) -> Option<&'a str>,
    ) -> bool {
        if let Some(prefix) = &self.path_prefix {
            if !path_has_prefix(path, prefix) {
                return false;
            }
        }
        if let Some(m) = &self.method {
            if m != method {
                return false;
            }
        }
        self.headers
            .iter()
            .all(|(name, value)| header(&name.to_ascii_lowercase()) == Some(value.as_str()))
    }
}

/// Segment-aware prefix match: `/v2` matches `/v2` and `/v2/x`, not `/v20`.
fn path_has_prefix(path: &str, prefix: &str) -> bool {
    match path.strip_prefix(prefix) {
        Some(rest) => rest.is_empty() || prefix.ends_with('/') || rest.starts_with('/'),
        None => false,
    }
}

/// One weighted instance subset of a [`Route`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RouteBackend {
    /// Instances carrying all of these labels form the subset. Empty selects
    /// every instance.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub labels: BTreeMap<String, String>,
    /// Share of matching requests sent to this subset.
    #[serde(default = "default_weight", skip_serializing_if = "is_default_weight")]
    pub weight: u32,
}

/// Check a service's route list for mistakes that would make it misbehave.
pub fn validate_routes(service: &str, routes: &[Route]) -> std::result::Result<(), String> {
    for (i, route) in routes.iter().enumerate() {
        let at = format!("route {} of service '{service}'", route.label(i));
        if route.service != service {
            return Err(format!("{at} names service '{}'", route.service));
        }
        if route.backends.is_empty() {
            return Err(format!("{at} has no backends"));
        }
        if route.backends.iter().all(|b| b.weight == 0) {
            return Err(format!("{at} has no backend with a non-zero weight"));
        }
        if let Some(prefix) = &route.matches.path_prefix {
            if !prefix.starts_with('/') {
                return Err(format!("{at}: pathPrefix '{prefix}' must start with '/'"));
            }
        }
        if let Some(method) = &route.matches.method {
            if method.is_empty() || !method.bytes().all(|b| b.is_ascii_uppercase()) {
                return Err(format!("{at}: method '{method}' must be an uppercase token like GET"));
            }
        }
        for name in route.matches.headers.keys() {
            if http::HeaderName::from_bytes(name.as_bytes()).is_err() {
                return Err(format!("{at}: '{name}' is not a valid header name"));
            }
        }
    }
    Ok(())
}

/// Check that `path` can be sent verbatim as an HTTP request target.
pub fn validate_health_path(path: &str) -> std::result::Result<(), String> {
    if !path.starts_with('/') {
        return Err(format!("healthPath '{path}' must start with '/'"));
    }
    if path.bytes().any(|b| b.is_ascii_whitespace() || b.is_ascii_control() || !b.is_ascii()) {
        return Err(format!("healthPath '{path}' may not contain whitespace, control or non-ASCII characters"));
    }
    Ok(())
}

/// Wire protocol a service speaks, which decides how subscribers proxy it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "camelCase")]
pub enum Protocol {
    /// Opaque byte stream: one backend per client connection.
    #[default]
    Tcp,
    /// HTTP/1.1: requests are balanced, timed, retried and logged individually.
    Http,
}

impl Protocol {
    pub fn is_tcp(&self) -> bool {
        *self == Protocol::Tcp
    }
}

/// Weight assigned to a service instance when none is configured.
pub const DEFAULT_WEIGHT: u32 = 1;

pub(crate) fn default_weight() -> u32 {
    DEFAULT_WEIGHT
}

fn is_default_weight(w: &u32) -> bool {
    *w == DEFAULT_WEIGHT
}

/// A named collection of services.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServiceGroup {
    pub name: String,
    pub services: Vec<Service>,
}

/// Optional filter limiting which services a subscribe node will proxy.
///
/// If both lists are empty the filter has no effect (all services allowed).
/// Otherwise a service is allowed if its group name is in `service_groups`
/// OR its bare service name is in `services`.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct SubscribeFilter {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub service_groups: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub services: Vec<String>,
}

impl SubscribeFilter {
    pub fn is_empty(&self) -> bool {
        self.service_groups.is_empty() && self.services.is_empty()
    }

    pub fn allows(&self, group_name: &str, service_name: &str) -> bool {
        self.service_groups.iter().any(|g| g == group_name)
            || self.services.iter().any(|s| s == service_name)
    }
}

/// Largest encoded config (signature included) accepted as a change: a
/// quarter of a gossip message, leaving the rest for the node list.
pub const MAX_CONFIG_BYTES: usize = 2 * 1024 * 1024;

/// Versioned, gossip-replicated configuration shared across the cluster.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DynamicConfig {
    pub version: u64,
    pub service_groups: Vec<ServiceGroup>,
    /// L7 routing rules for `http` services, in evaluation order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub routes: Vec<Route>,
    /// Node (or CLI host) that made this version. Settles which of two
    /// different changes made at the same version wins, the same way on
    /// every node (see [`DynamicConfig::supersedes`]).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub changed_by: String,
    /// Which nodes may open tunnels to which services (see `crate::authz`).
    /// A service with no policy is open to every node in the cluster.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub policies: Vec<Policy>,
    /// Certificates no node accepts any more, for anything: connections,
    /// node records and beats, config signatures (see
    /// `crate::tls::Revocations`).
    #[serde(default, skip_serializing_if = "Revoked::is_empty")]
    pub revoked: Revoked,
    /// When an admin signed this config (Unix seconds), as part of what was
    /// signed: the signer's certificate is checked as of then (see
    /// `crate::signing::verify`). Absent from configs signed by older
    /// versions, and from unsigned ones.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signed_at: Option<u64>,
    /// An admin's signature over this config, when it has one. Nodes with
    /// `requireSignedConfig` accept a change only if it is signed (see
    /// `crate::signing`); everyone else keeps and relays it as is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signature: Option<ConfigSignature>,
}

/// Who may reach a service (see [`DynamicConfig::policies`]).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Policy {
    /// The service, by name (all its instances).
    pub service: String,
    /// Node names (certificate CNs) that may open tunnels to it, besides
    /// each node hosting it. Empty: none.
    #[serde(default)]
    pub allow: Vec<String>,
}

/// Revoked certificates (see [`DynamicConfig::revoked`]).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Revoked {
    /// Names (certificate CNs) no certificate is accepted for, whoever
    /// issued it when: for a node removed for good.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub nodes: Vec<String>,
    /// SHA-256 fingerprints (lowercase hex) of single certificates: for a
    /// key that leaked. The node can be issued a new certificate.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub certs: Vec<String>,
}

impl Revoked {
    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty() && self.certs.is_empty()
    }

    /// Whether `certs` lists the certificate fingerprint `fingerprint`
    /// (lowercase hex, as [`normalize_fingerprint`] gives it), however the
    /// entry is written: with colons or in uppercase it is revoked all the
    /// same (see `tls::Revocations::set`).
    pub fn lists_cert(&self, fingerprint: &str) -> bool {
        self.certs.iter().any(|c| c == fingerprint || normalize_fingerprint(c).is_ok_and(|c| c == fingerprint))
    }
}

/// `text` as a certificate fingerprint: 64 hex digits, any case, with or
/// without `:` between bytes (as `openssl x509 -fingerprint -sha256`
/// prints them). Returns it in lowercase without separators.
pub fn normalize_fingerprint(text: &str) -> std::result::Result<String, String> {
    let hex: String = text.chars().filter(|c| *c != ':').collect::<String>().to_ascii_lowercase();
    if hex.len() != 64 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(format!("'{text}' is not a SHA-256 certificate fingerprint (64 hex digits)"));
    }
    Ok(hex)
}

/// An admin's signature over a [`DynamicConfig`].
///
/// It carries the exact JSON text that was signed, so it verifies no matter
/// how the config was re-encoded on the way (an older node may drop fields
/// it doesn't know). A verified config is always decoded from that text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConfigSignature {
    /// The signed config (with no `signature`), as JSON text.
    pub config_json: String,
    /// The signer's certificate (DER, hex). It must chain to the cluster CA
    /// and name an admin (`adminCns`).
    pub signer_cert: String,
    /// ECDSA P-256/SHA-256 signature (DER, hex) over a fixed prefix and
    /// `config_json`.
    pub signature: String,
}

/// Failure modes for in-memory mutations of `DynamicConfig`.
///
/// Used by the local CLI mutation path and by the remote admin RPC handler so
/// both report identical errors.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MutateErr {
    GroupNotFound { group: String },
    ServiceNotFound { group: String, node: String, name: String },
    DuplicateService { group: String, node: String, name: String },
    Invalid(String),
    /// Not signed (validly, by an admin) where a signature is required.
    Unauthorized(String),
    /// A pushed config was made to an older version than `current`.
    Conflict { current: u64 },
}

impl fmt::Display for MutateErr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            MutateErr::GroupNotFound { group } => write!(f, "group '{group}' not found"),
            MutateErr::ServiceNotFound { group, node, name } => write!(
                f,
                "service '{name}' on node '{node}' not found in group '{group}'"
            ),
            MutateErr::DuplicateService { group, node, name } => write!(
                f,
                "service '{name}' already exists on node '{node}' in group '{group}'"
            ),
            MutateErr::Invalid(msg) | MutateErr::Unauthorized(msg) => write!(f, "{msg}"),
            MutateErr::Conflict { current } => {
                write!(f, "the config changed (now version {current}) since this change was made to it")
            }
        }
    }
}

impl std::error::Error for MutateErr {}

/// How far past the version a node holds a config it is offered may be.
/// Every change adds one, so a cluster's configs never come near it. What it
/// stops is a config at a version so high (`u64::MAX`) that no change could
/// follow, which would take a hand edit on every node to undo: from version
/// 0, getting there would take 2^36 configs adopted one after the other.
pub const MAX_VERSION_STEP: u64 = 1 << 28;

/// Highest version a node holding no config yet (version 0) takes: it has
/// nothing to measure a step from, and a cluster's version may be far past
/// [`MAX_VERSION_STEP`] (set by hand, say, to a date). Far enough below
/// `u64::MAX` that changes can always follow.
pub const MAX_FIRST_VERSION: u64 = 1 << 62;

/// Why `incoming` mustn't replace `held`: its version is more than
/// [`MAX_VERSION_STEP`] past `held`'s, or, for a node holding no config yet,
/// above [`MAX_FIRST_VERSION`].
pub fn too_far_ahead(incoming: &DynamicConfig, held: &DynamicConfig) -> Option<String> {
    if held.version == 0 {
        return (incoming.version > MAX_FIRST_VERSION).then(|| {
            format!(
                "config version {} is above {MAX_FIRST_VERSION}, too close to the last version there is for changes \
                 to follow it",
                incoming.version
            )
        });
    }
    (incoming.version.saturating_sub(held.version) > MAX_VERSION_STEP).then(|| {
        format!(
            "config version {} is more than {MAX_VERSION_STEP} versions past the one held here ({}), \
             and each change adds only one",
            incoming.version, held.version
        )
    })
}

impl DynamicConfig {
    /// The version the next change to this config gets.
    pub fn next_version(&self) -> Result<u64, MutateErr> {
        self.version.checked_add(1).ok_or_else(|| {
            MutateErr::Invalid(format!(
                "the config is at the highest version there is ({}), so no change can follow it: \
                 set a lower version by hand in every node's config file",
                self.version
            ))
        })
    }

    /// Whether `self` and `other` say the same (services, routes, policies,
    /// revocations, every setting), whatever their version, author, signing
    /// time and signature.
    pub fn same_settings(&self, other: &DynamicConfig) -> bool {
        let bare = |dc: &DynamicConfig| DynamicConfig {
            version: 0,
            changed_by: String::new(),
            signed_at: None,
            signature: None,
            ..dc.clone()
        };
        bare(self) == bare(other)
    }

    /// Whether this config should replace `current`: it has a higher
    /// version, or the same version with different content that wins the
    /// tie-break (more revocations, then higher `changedBy`, then the longer
    /// serialized form, then the larger one).
    ///
    /// Revocations come first so that a change made at the same version as
    /// a revocation (on a node that hadn't seen it, or one lying about its
    /// config to an admin) can't settle the tie by dropping it, whoever made
    /// it: of two configs, the one revoking more wins, on every node.
    ///
    /// Before all that, an incoming config whose signer's certificate has
    /// expired never wins a tie: a running node refuses it (see
    /// `crate::signing::admit`) in any case. Only the incoming one is judged
    /// so: the config a node holds isn't demoted because its own signer's
    /// certificate expired since it won, or a member replaying the loser
    /// could then undo the winner's revocations. Between configs whose
    /// signers are valid, the order is total, so nodes settle on one
    /// whatever order they meet them in.
    ///
    /// Without the tie-break, two nodes changing the config at once both
    /// make version N+1, each node keeps whichever arrived first, and the
    /// cluster stays split until the next change. Comparing `changedBy`
    /// first also keeps a newer node's config from losing to the copy an
    /// older node relays without the fields it doesn't know (and without
    /// `changedBy`). Then the longer form: one change, as made, against a
    /// copy of it relayed by a node that dropped fields it doesn't know (a
    /// signature, a newer setting). The fuller copy must win, or a rolling
    /// upgrade would erase what the newer nodes added, cluster-wide.
    pub fn supersedes(&self, current: &DynamicConfig) -> bool {
        if self.version != current.version {
            return self.version > current.version;
        }
        if self == current {
            return false;
        }
        if crate::signing::expired_signer(self).is_some() {
            return false;
        }
        let key = |dc: &DynamicConfig| {
            let bytes = serde_json::to_vec(dc).unwrap_or_default();
            (dc.revoked.nodes.len() + dc.revoked.certs.len(), dc.changed_by.clone(), bytes.len(), bytes)
        };
        key(self) > key(current)
    }

    /// The edit made from `base` to `edited`, made again on top of `self`
    /// (a newer config, say the cluster's): `None` if `self` changed
    /// something the edit changed too, differently (or the edit changed
    /// what this can't tell apart). Compared piece by piece: each service
    /// instance (group, node, name), each service's routes and policy, and
    /// each revocation. The result keeps `self`'s version and author; if
    /// it has the same settings as `self`, the edit is already in it.
    pub fn rebase_edit(&self, base: &DynamicConfig, edited: &DynamicConfig) -> Option<DynamicConfig> {
        use std::collections::BTreeMap;
        // What the merge doesn't look at must be as `base` had it.
        let rest = |dc: &DynamicConfig| DynamicConfig {
            service_groups: vec![],
            routes: vec![],
            policies: vec![],
            revoked: Revoked::default(),
            ..dc.clone()
        };
        if !rest(edited).same_settings(&rest(base)) {
            return None;
        }
        // One piece three ways: taken from the edit where the edit changed
        // it and `self` didn't; `None` (a conflict) where both did, apart.
        fn merge<K: Ord + Clone, V: PartialEq + Clone>(
            base: &BTreeMap<K, V>,
            edited: &BTreeMap<K, V>,
            onto: &mut BTreeMap<K, V>,
        ) -> Option<()> {
            let keys: std::collections::BTreeSet<&K> = base.keys().chain(edited.keys()).collect();
            for key in keys {
                let (was, now) = (base.get(key), edited.get(key));
                if was == now {
                    continue;
                }
                let theirs = onto.get(key);
                if theirs == now {
                    continue;
                }
                if theirs != was {
                    return None;
                }
                match now {
                    Some(value) => onto.insert(key.clone(), value.clone()),
                    None => onto.remove(key),
                };
            }
            Some(())
        }
        let instances = |dc: &DynamicConfig| -> BTreeMap<(String, String, String), Service> {
            dc.service_groups
                .iter()
                .flat_map(|g| g.services.iter().map(move |s| ((g.name.clone(), s.node_id.clone(), s.name.clone()), s.clone())))
                .collect()
        };
        let routes = |dc: &DynamicConfig| -> BTreeMap<String, Vec<Route>> {
            let mut by_service: BTreeMap<String, Vec<Route>> = BTreeMap::new();
            for route in &dc.routes {
                by_service.entry(route.service.clone()).or_default().push(route.clone());
            }
            by_service
        };
        let policies = |dc: &DynamicConfig| -> BTreeMap<String, Policy> {
            dc.policies.iter().map(|p| (p.service.clone(), p.clone())).collect()
        };
        let revoked = |dc: &DynamicConfig| -> BTreeMap<(bool, String), ()> {
            dc.revoked.nodes.iter().map(|n| ((false, n.clone()), ())).chain(dc.revoked.certs.iter().map(|c| ((true, c.clone()), ()))).collect()
        };

        let mut merged_instances = instances(self);
        merge(&instances(base), &instances(edited), &mut merged_instances)?;
        let mut merged_routes = routes(self);
        merge(&routes(base), &routes(edited), &mut merged_routes)?;
        let mut merged_policies = policies(self);
        merge(&policies(base), &policies(edited), &mut merged_policies)?;
        let mut merged_revoked = revoked(self);
        merge(&revoked(base), &revoked(edited), &mut merged_revoked)?;

        // Groups in `self`'s order, then any the edit added; instances in
        // their group's order where they were already there.
        let mut out = self.clone();
        let mut groups: Vec<ServiceGroup> = Vec::new();
        let order: Vec<String> = self.service_groups.iter().chain(edited.service_groups.iter()).map(|g| g.name.clone()).collect();
        for name in order {
            if groups.iter().any(|g| g.name == name) {
                continue;
            }
            let mut services: Vec<Service> = Vec::new();
            for source in self.service_groups.iter().chain(edited.service_groups.iter()).filter(|g| g.name == name) {
                for svc in &source.services {
                    let key = (name.clone(), svc.node_id.clone(), svc.name.clone());
                    if let Some(kept) = merged_instances.get(&key) {
                        if !services.iter().any(|s| s.node_id == kept.node_id && s.name == kept.name) {
                            services.push(kept.clone());
                        }
                    }
                }
            }
            // A group the edit emptied (or removed) goes; one `self` has
            // empty anyway stays.
            let in_self = self.service_groups.iter().any(|g| g.name == name && g.services.is_empty());
            if !services.is_empty() || in_self {
                groups.push(ServiceGroup { name, services });
            }
        }
        out.service_groups = groups;
        out.routes = merged_routes.into_values().flatten().collect();
        out.policies = merged_policies.into_values().collect();
        out.revoked = Revoked {
            nodes: merged_revoked.keys().filter(|(cert, _)| !cert).map(|(_, n)| n.clone()).collect(),
            certs: merged_revoked.keys().filter(|(cert, _)| *cert).map(|(_, c)| c.clone()).collect(),
        };
        // Lists the edit didn't touch keep `self`'s own order.
        if out.revoked.nodes.iter().collect::<std::collections::HashSet<_>>() == self.revoked.nodes.iter().collect() {
            out.revoked.nodes = self.revoked.nodes.clone();
        }
        if out.revoked.certs.iter().collect::<std::collections::HashSet<_>>() == self.revoked.certs.iter().collect() {
            out.revoked.certs = self.revoked.certs.clone();
        }
        if routes(&out) == routes(self) {
            out.routes = self.routes.clone();
        }
        if policies(&out) == policies(self) {
            out.policies = self.policies.clone();
        }
        Some(out)
    }

    /// What is likely a mistake, but no reason to refuse the config, as
    /// messages (see [`Self::problems`] for what is).
    pub fn warnings(&self) -> Vec<String> {
        // The Traefik labels in an instance's metadata.
        fn traefik(svc: &Service) -> BTreeMap<&str, &str> {
            svc.meta
                .iter()
                .filter(|(key, _)| key.get(..8).is_some_and(|start| start.eq_ignore_ascii_case("traefik.")))
                .map(|(key, value)| (key.as_str(), value.as_str()))
                .collect()
        }

        let mut warnings = Vec::new();
        let mut first: BTreeMap<&str, &Service> = BTreeMap::new();
        let mut warned = HashSet::new();
        for svc in self.service_groups.iter().flat_map(|g| &g.services) {
            let other = *first.entry(svc.name.as_str()).or_insert(svc);
            let (ours, theirs) = (traefik(svc), traefik(other));
            if ours == theirs || !warned.insert(svc.name.as_str()) {
                continue;
            }
            let mut keys: Vec<&str> =
                ours.keys().chain(theirs.keys()).copied().filter(|key| ours.get(key) != theirs.get(key)).collect();
            keys.sort_unstable();
            keys.dedup();
            // Subscribers serve the metadata of the first instance they can
            // reach, so which labels Traefik gets changes as nodes come and go.
            warnings.push(format!(
                "instances of '{}' on '{}' and '{}' have different Traefik metadata ({}); subscribers use only one \
                 instance's, so give every instance the same",
                svc.name,
                other.node_id,
                svc.node_id,
                keys.join(", ")
            ));
        }
        warnings
    }

    /// Every structural problem with this config, as messages. Empty means
    /// valid. Messages are deterministic, so two configs' lists can be
    /// compared (see [`new_problem`]).
    pub fn problems(&self) -> Vec<String> {
        let mut problems: Vec<String> = Vec::new();
        let mut report = |problem: String| {
            if !problems.contains(&problem) {
                problems.push(problem);
            }
        };

        let mut group_names = HashSet::new();
        // A domain may be shared by instances of one service, but not
        // claimed by two different services.
        let mut domain_owner: std::collections::HashMap<&str, &str> = std::collections::HashMap::new();
        // Instances of one service share a group: everything else (routes,
        // proxies, the REST API, httpListen) knows a service by name only.
        let mut service_group: std::collections::HashMap<&str, &str> = std::collections::HashMap::new();

        for group in &self.service_groups {
            if !group_names.insert(group.name.as_str()) {
                report(format!("duplicate service group name: '{}'", group.name));
            }

            // The same name on several nodes is one service with several
            // instances; only the same name twice on one node is a duplicate.
            let mut instances = HashSet::new();
            for svc in &group.services {
                if !instances.insert((svc.node_id.as_str(), svc.name.as_str())) {
                    report(format!(
                        "duplicate service '{}' on node '{}' in group '{}'",
                        svc.name, svc.node_id, group.name
                    ));
                }
                match service_group.insert(svc.name.as_str(), group.name.as_str()) {
                    Some(other) if other != group.name => report(format!(
                        "service '{}' is in both group '{other}' and group '{}'; all instances of a service must be in one group",
                        svc.name, group.name
                    )),
                    _ => {}
                }
                if let Some(path) = &svc.health_path {
                    if let Err(e) = validate_health_path(path) {
                        report(format!("service '{}/{}' on node '{}': {e}", group.name, svc.name, svc.node_id));
                    }
                }
                // Each new tunnel's setup gets this long too: less than a
                // round trip, and every request fails, every node ejected.
                if svc.request_timeout_ms.is_some_and(|ms| ms < MIN_REQUEST_TIMEOUT_MS) {
                    report(format!(
                        "service '{}/{}' on node '{}': requestTimeoutMs must be at least {MIN_REQUEST_TIMEOUT_MS}",
                        group.name, svc.name, svc.node_id
                    ));
                }
                for domain in &svc.domains {
                    if domain.trim().is_empty() {
                        report(format!("service '{}/{}' on node '{}' has an empty domain", group.name, svc.name, svc.node_id));
                        continue;
                    }
                    match domain_owner.insert(domain.as_str(), svc.name.as_str()) {
                        Some(owner) if owner != svc.name => report(format!(
                            "domain '{}' is claimed by both '{}' and '{}/{}'",
                            domain, owner, group.name, svc.name
                        )),
                        _ => {}
                    }
                }
            }
        }

        let mut routed: Vec<&str> = self.routes.iter().map(|r| r.service.as_str()).collect();
        routed.sort();
        routed.dedup();
        for service in routed {
            if let Err(e) = self.validate_route_target(service) {
                report(e);
            }
            let routes: Vec<Route> = self.routes.iter().filter(|r| r.service == service).cloned().collect();
            if let Err(e) = validate_routes(service, &routes) {
                report(e);
            }
        }

        // Fixed local ports: consistent per service and distinct across
        // services. (Clashes with a daemon's own listeners depend on its
        // static config; `Config::validate` checks those.)
        let mut port_owner: std::collections::HashMap<u16, &str> = std::collections::HashMap::new();
        for name in self.service_names() {
            match self.local_port_for(name) {
                Err(e) => report(e),
                Ok(Some(0)) => report(format!("localPort of '{name}' must not be 0")),
                Ok(Some(port)) => {
                    if let Some(other) = port_owner.insert(port, name) {
                        report(format!("localPort {port} of '{name}' is already used by {other}"));
                    }
                }
                Ok(None) => {}
            }
        }

        let mut with_policy = HashSet::new();
        for policy in &self.policies {
            if policy.service.is_empty() {
                report("a policy names no service".to_string());
            } else if !with_policy.insert(policy.service.as_str()) {
                report(format!("service '{}' has two policies; merge them into one", policy.service));
            }
            for node in &policy.allow {
                if node.is_empty() || node.contains(':') {
                    report(format!("policy for '{}': '{node}' is not a node name", policy.service));
                }
            }
        }

        for node in &self.revoked.nodes {
            if node.is_empty() || node.contains(':') {
                report(format!("revoked node name '{node}' is not a node name"));
            }
        }
        for cert in &self.revoked.certs {
            match normalize_fingerprint(cert) {
                Ok(normal) if normal == *cert => {}
                Ok(normal) => report(format!("revoked certificate '{cert}' must be written as {normal}")),
                Err(e) => report(format!("revoked certificate: {e}")),
            }
        }

        // It must fit in the gossip messages that carry it (with room for
        // the node list), or it would never reach the rest of the cluster.
        let size = rmp_serde::to_vec_named(self).map_or(usize::MAX, |bytes| bytes.len());
        if size > MAX_CONFIG_BYTES {
            // No byte count: changes are refused only for problems they add
            // (see `new_problem`), and with the size in it every change to a
            // config already over the limit would read as a new problem,
            // even one that shrinks it.
            report(format!(
                "the config is too large to gossip: over the {MAX_CONFIG_BYTES}-byte limit encoded (a signed config \
                 counts its signed copy too)"
            ));
        }
        problems
    }

    /// Distinct service names, sorted.
    fn service_names(&self) -> Vec<&str> {
        let mut names: Vec<&str> = self.service_groups.iter().flat_map(|g| &g.services).map(|s| s.name.as_str()).collect();
        names.sort_unstable();
        names.dedup();
        names
    }

    /// Insert a service into `group`, or replace it in place when an entry
    /// with the same `(name, node_id)` already exists. Bumps `version` on
    /// success and returns the new version.
    pub fn upsert_service(&mut self, group: &str, service: Service) -> Result<u64, MutateErr> {
        let version = self.next_version()?;
        if let Some(g) = self.service_groups.iter_mut().find(|g| g.name == group) {
            if let Some(existing) = g
                .services
                .iter_mut()
                .find(|s| s.name == service.name && s.node_id == service.node_id)
            {
                // The same again changes nothing: no new version for it.
                if *existing == service {
                    return Err(MutateErr::Invalid(format!(
                        "service '{group}/{}' on node '{}' is already there as given: nothing to change",
                        service.name, service.node_id
                    )));
                }
                *existing = service;
            } else {
                g.services.push(service);
            }
        } else {
            self.service_groups.push(ServiceGroup {
                name: group.to_string(),
                services: vec![service],
            });
        }
        self.version = version;
        Ok(version)
    }

    /// The fixed local proxy port for `service`: the `localPort` its
    /// instances set, `None` if none set one, or an error if they disagree.
    pub fn local_port_for(&self, service: &str) -> std::result::Result<Option<u16>, String> {
        let mut ports: Vec<u16> = self
            .service_groups
            .iter()
            .flat_map(|g| &g.services)
            .filter(|s| s.name == service)
            .filter_map(|s| s.local_port)
            .collect();
        ports.sort_unstable();
        ports.dedup();
        match ports.as_slice() {
            [] => Ok(None),
            [port] => Ok(Some(*port)),
            many => Err(format!("instances of '{service}' set different localPorts: {many:?}")),
        }
    }

    /// Check that `service` can carry routes: it exists and every instance
    /// speaks HTTP.
    pub fn validate_route_target(&self, service: &str) -> std::result::Result<(), String> {
        let instances: Vec<&Service> = self
            .service_groups
            .iter()
            .flat_map(|g| &g.services)
            .filter(|s| s.name == service)
            .collect();
        if instances.is_empty() {
            return Err(format!("routes reference unknown service '{service}'"));
        }
        if instances.iter().any(|s| s.protocol != Protocol::Http) {
            return Err(format!("routes for '{service}' require every instance to have protocol: http"));
        }
        Ok(())
    }

    /// Put back `earlier`'s services, routes and policies, as a new version
    /// (bumped and returned). Revocations are left as they are: a rollback
    /// never lets a revoked certificate back in. Refused if nothing would
    /// change.
    pub fn restore(&mut self, earlier: &DynamicConfig) -> Result<u64, MutateErr> {
        let version = self.next_version()?;
        let next = DynamicConfig {
            service_groups: earlier.service_groups.clone(),
            routes: earlier.routes.clone(),
            policies: earlier.policies.clone(),
            ..self.clone()
        };
        if next.same_settings(self) {
            return Err(MutateErr::Invalid(format!(
                "version {} has the same services, routes and policies as now",
                earlier.version
            )));
        }
        *self = next;
        self.version = version;
        Ok(version)
    }

    /// Let `nodes` open tunnels to `service`. A service with no policy yet
    /// gets one, closing it to every other node (except those hosting it).
    /// Bumps `version` and returns the new version; refused if all of them
    /// may already.
    pub fn allow_callers(&mut self, service: &str, nodes: &[String]) -> Result<u64, MutateErr> {
        let version = self.next_version()?;
        if service.is_empty() {
            return Err(MutateErr::Invalid("name the service".into()));
        }
        if let Some(bad) = nodes.iter().find(|n| n.is_empty() || n.contains(':')) {
            return Err(MutateErr::Invalid(format!("'{bad}' is not a node name")));
        }
        let had_policy = self.policies.iter().any(|p| p.service == service);
        if !had_policy {
            self.policies.push(Policy { service: service.to_string(), allow: Vec::new() });
        }
        let policy = self.policies.iter_mut().find(|p| p.service == service).expect("just ensured");
        let mut added = !had_policy;
        for node in nodes {
            if !policy.allow.contains(node) {
                policy.allow.push(node.clone());
                added = true;
            }
        }
        if !added {
            return Err(MutateErr::Invalid(format!("every one of them may already reach '{service}'")));
        }
        self.version = version;
        Ok(version)
    }

    /// Stop `nodes` opening tunnels to `service`. The policy stays, even
    /// empty (only the nodes hosting it may then reach it): use
    /// [`Self::clear_policy`] to open the service again. Bumps `version`
    /// and returns the new version.
    pub fn deny_callers(&mut self, service: &str, nodes: &[String]) -> Result<u64, MutateErr> {
        let version = self.next_version()?;
        let Some(policy) = self.policies.iter_mut().find(|p| p.service == service) else {
            return Err(MutateErr::Invalid(format!(
                "service '{service}' has no policy, so every node may reach it: allow the ones that may instead"
            )));
        };
        let before = policy.allow.len();
        policy.allow.retain(|n| !nodes.contains(n));
        if policy.allow.len() == before {
            return Err(MutateErr::Invalid(format!("none of them may reach '{service}' now")));
        }
        self.version = version;
        Ok(version)
    }

    /// Drop `service`'s policy, opening it to every node. Bumps `version`
    /// and returns the new version.
    pub fn clear_policy(&mut self, service: &str) -> Result<u64, MutateErr> {
        let version = self.next_version()?;
        let before = self.policies.len();
        self.policies.retain(|p| p.service != service);
        if self.policies.len() == before {
            return Err(MutateErr::Invalid(format!("service '{service}' has no policy")));
        }
        self.version = version;
        Ok(version)
    }

    /// Revoke `nodes` (every certificate for those names) and `certs`
    /// (fingerprints, see [`normalize_fingerprint`]). Bumps `version` and
    /// returns the new version; refused if all were revoked already.
    pub fn revoke(&mut self, nodes: &[String], certs: &[String]) -> Result<u64, MutateErr> {
        let version = self.next_version()?;
        let certs = certs.iter().map(|c| normalize_fingerprint(c)).collect::<std::result::Result<Vec<_>, _>>().map_err(MutateErr::Invalid)?;
        let mut added = false;
        for node in nodes {
            if node.is_empty() || node.contains(':') {
                return Err(MutateErr::Invalid(format!("'{node}' is not a node name")));
            }
            if !self.revoked.nodes.contains(node) {
                self.revoked.nodes.push(node.clone());
                added = true;
            }
        }
        for cert in certs {
            if !self.revoked.lists_cert(&cert) {
                self.revoked.certs.push(cert);
                added = true;
            }
        }
        if !added {
            return Err(MutateErr::Invalid("already revoked".into()));
        }
        self.version = version;
        Ok(version)
    }

    /// Undo [`Self::revoke`] for `nodes` and `certs`. Bumps `version` and
    /// returns the new version; refused if none of them was revoked.
    pub fn unrevoke(&mut self, nodes: &[String], certs: &[String]) -> Result<u64, MutateErr> {
        let version = self.next_version()?;
        let certs = certs.iter().map(|c| normalize_fingerprint(c)).collect::<std::result::Result<Vec<_>, _>>().map_err(MutateErr::Invalid)?;
        let before = self.revoked.clone();
        self.revoked.nodes.retain(|n| !nodes.contains(n));
        self.revoked.certs.retain(|c| !certs.iter().any(|lifted| normalize_fingerprint(c).as_ref().unwrap_or(c) == lifted));
        if self.revoked == before {
            return Err(MutateErr::Invalid("not revoked".into()));
        }
        self.version = version;
        Ok(version)
    }

    /// Replace all routes for `service` with `routes` (empty clears them).
    /// Bumps `version` and returns the new version.
    pub fn set_routes(&mut self, service: &str, routes: Vec<Route>) -> Result<u64, MutateErr> {
        let version = self.next_version()?;
        // Clearing what isn't there changes nothing: say so, rather than
        // make a new version (likely a misspelled service).
        if routes.is_empty() && !self.routes.iter().any(|r| r.service == service) {
            return Err(MutateErr::Invalid(format!("service '{service}' has no routes to clear")));
        }
        if !routes.is_empty() {
            self.validate_route_target(service).map_err(MutateErr::Invalid)?;
        }
        validate_routes(service, &routes).map_err(MutateErr::Invalid)?;
        // Keep other services' routes where they were.
        let insert_at = self.routes.iter().position(|r| r.service == service);
        self.routes.retain(|r| r.service != service);
        let at = insert_at.unwrap_or(self.routes.len()).min(self.routes.len());
        self.routes.splice(at..at, routes);
        self.version = version;
        Ok(version)
    }

    /// Remove the service identified by `(group, owner_node_id, name)`.
    /// Bumps `version` on success and returns the new version.
    pub fn remove_service(
        &mut self,
        group: &str,
        owner_node_id: &str,
        name: &str,
    ) -> Result<u64, MutateErr> {
        let version = self.next_version()?;
        let g = self
            .service_groups
            .iter_mut()
            .find(|g| g.name == group)
            .ok_or_else(|| MutateErr::GroupNotFound { group: group.to_string() })?;

        let before = g.services.len();
        g.services
            .retain(|s| !(s.name == name && s.node_id == owner_node_id));
        if g.services.len() == before {
            return Err(MutateErr::ServiceNotFound {
                group: group.to_string(),
                node: owner_node_id.to_string(),
                name: name.to_string(),
            });
        }

        self.version = version;
        Ok(version)
    }

    /// Rename the service identified by `(group, owner_node_id, from)` to
    /// `to`. Bumps `version` on success and returns the new version.
    pub fn rename_service(
        &mut self,
        group: &str,
        owner_node_id: &str,
        from: &str,
        to: &str,
    ) -> Result<u64, MutateErr> {
        let version = self.next_version()?;
        let g = self
            .service_groups
            .iter_mut()
            .find(|g| g.name == group)
            .ok_or_else(|| MutateErr::GroupNotFound { group: group.to_string() })?;

        if g.services
            .iter()
            .any(|s| s.name == to && s.node_id == owner_node_id)
        {
            return Err(MutateErr::DuplicateService {
                group: group.to_string(),
                node: owner_node_id.to_string(),
                name: to.to_string(),
            });
        }

        let svc = g
            .services
            .iter_mut()
            .find(|s| s.name == from && s.node_id == owner_node_id)
            .ok_or_else(|| MutateErr::ServiceNotFound {
                group: group.to_string(),
                node: owner_node_id.to_string(),
                name: from.to_string(),
            })?;
        svc.name = to.to_string();

        self.version = version;
        Ok(version)
    }
}

/// The first problem `after` has that `before` didn't. Changes are checked
/// with this: one is refused for what it breaks, not for problems the config
/// already had (which would otherwise block every unrelated change).
pub fn new_problem(before: &DynamicConfig, after: &DynamicConfig) -> Option<String> {
    let existing = before.problems();
    after.problems().into_iter().find(|p| !existing.contains(p))
}

/// Identity and address of a known peer node.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NodeInfo {
    pub id: String,
    pub addr: String,
    /// If set, this node is behind NAT and reachable only via this relay address.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relay: Option<String>,
    /// Local-only liveness marker for load balancing: when this node was last
    /// confirmed reachable (a successful outbound gossip sync or a
    /// reverse-connection registration; for a node with no address, which
    /// can't be contacted directly, a rising `heartbeat`). Never gossiped or
    /// persisted. `None` means not yet confirmed.
    #[serde(skip)]
    pub last_seen: Option<Instant>,
    /// Health of the services this node hosts, as reported by the node itself.
    #[serde(default, skip_serializing_if = "ServiceHealth::is_unset")]
    pub health: ServiceHealth,
    /// Liveness counter only the node itself advances (its incarnation, then
    /// a counter; see `SharedState::next_heartbeat`), relayed by everyone
    /// else. A rising value proves the node is alive even to peers that
    /// can't reach it. `0`: a node too old to send one.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub heartbeat: u64,
    /// Local-only: when we last had any evidence the node is alive (direct
    /// contact or a rising `heartbeat`). A node silent for long enough is
    /// forgotten.
    #[serde(skip)]
    pub heard_at: Option<Instant>,
    /// The node's own signed account of itself, relayed as is. When present
    /// (and valid), `addr`, `heartbeat`, `health` and `relays` come from it
    /// and nothing anyone else says about the node can change them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signed: Option<SignedNode>,
    /// Local-only, from the signed record: the relays (node ids) a NAT'd
    /// node holds reverse connections to, the only ones its tunnels may go
    /// through.
    #[serde(skip)]
    pub relays: Vec<String>,
    /// Local-only: `addr` is where a relaying node reaches it (its record
    /// says only a wildcard), not what it told us itself. Such an address
    /// gives way to another relayer's while it doesn't work.
    #[serde(skip)]
    pub addr_relayed: bool,
    /// Local-only: what its signed record says of it (`NodeRecord::subscriber`).
    #[serde(skip)]
    pub subscriber: bool,
    /// Local-only: this entry was made by a reverse registration here (we
    /// relay for the node), so registrations show whether it's alive and
    /// it can expire like any other (see `gossip::expire_silent_nodes`).
    #[serde(skip)]
    pub registered_here: bool,
    /// Local-only: the version (`heartbeat`) of the signed record held.
    #[serde(skip)]
    pub record_version: u64,
    /// Local-only: the latest beat verified for a node with no address,
    /// relayed so peers that can't reach it know it's alive.
    #[serde(skip)]
    pub beat: Option<SignedBeat>,
}

/// Proof that a node (one with no address, which peers can't contact) was
/// alive at `beat`, signed by it. Much smaller than its record, which
/// changes only when something in it does.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SignedBeat {
    pub id: String,
    /// Ordered like heartbeats.
    pub beat: u64,
    /// ECDSA P-256/SHA-256 signature (DER, hex) by the key of the node's
    /// record certificate.
    pub signature: String,
}

fn is_zero(n: &u64) -> bool {
    *n == 0
}

/// What a node says about itself; see [`NodeInfo::signed`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NodeRecord {
    pub id: String,
    /// Where peers connect to it; empty for an `outboundOnly` node.
    pub addr: String,
    /// Orders records: a node's newer record always has a higher one. It
    /// changes only when the record does (or the node restarts); liveness
    /// comes from direct contact or, for a node with no address, beats.
    pub heartbeat: u64,
    #[serde(default)]
    pub health: ServiceHealth,
    /// Node ids of the relays it holds reverse connections to.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub relays: Vec<String>,
    /// The node's last record: it left the cluster. Relayed like any other,
    /// so the departure reaches nodes the leave message didn't.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub left: bool,
    /// A subscribe-mode node: it uses services, hosts none, and is often
    /// a client machine, so NAT'd nodes don't pick it as a relay (other
    /// subscribers' traffic would go through it) while there are others.
    /// Absent from older nodes' records: they may be anything.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub subscriber: bool,
}

/// A [`NodeRecord`] signed by its node: the exact JSON text, the node's
/// certificate (DER, hex) and an ECDSA P-256/SHA-256 signature (DER, hex).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SignedNode {
    pub record_json: String,
    pub cert: String,
    pub signature: String,
}

/// A caller's signature over a tunnel request (see `crate::authz`), so the
/// node hosting the service knows who asks even when a relay passes the
/// request on: the relay's own certificate is all it sees of the connection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SignedCaller {
    /// Random, so no two requests sign the same text, and a request passed
    /// on twice (a relay replaying it) is noticed.
    pub nonce: u64,
    /// The caller's certificate (DER, hex): who it is.
    pub cert: String,
    /// ECDSA P-256/SHA-256 signature (DER, hex) over a fixed prefix and the
    /// request: target node, service, timestamp and nonce.
    pub signature: String,
}

/// A node's self-reported health for the services it hosts.
///
/// Only the hosting node writes this; everyone else relays it through gossip.
/// `version` orders reports so a relayed copy never overwrites a fresher one.
/// It is ordered like heartbeats, so a restarted node's reports still
/// supersede the ones peers held from before the restart.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServiceHealth {
    pub version: u64,
    /// Names of hosted services whose backend failed its health check.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unhealthy: Vec<String>,
}

impl ServiceHealth {
    /// True if the node never reported health (nothing to gossip).
    pub fn is_unset(&self) -> bool {
        self.version == 0
    }

    pub fn is_unhealthy(&self, service_name: &str) -> bool {
        self.unhealthy.iter().any(|s| s == service_name)
    }
}

/// Top-level on-disk configuration for a stouter instance.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Config {
    pub mode: Mode,
    /// Bind address for the listener, e.g. `"0.0.0.0:8080"`.
    pub bind: String,
    /// Routable address peers should use to reach this node.
    /// Falls back to `bind` when not set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub advertise_addr: Option<String>,
    /// This node's identity (typically the hostname).
    pub node_id: String,
    /// When true, the node only makes outbound connections (behind NAT).
    #[serde(default)]
    pub outbound_only: bool,
    /// Number of idle reverse connections to maintain per relay peer (default 64).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reverse_pool_size: Option<u16>,
    /// Most tunnels one peer may have open through this node at once
    /// (default 4096): raise it for a subscriber that holds more open
    /// connections to this node's services than that.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tunnels_per_peer: Option<usize>,
    /// Peer addresses in `"host:port"` form.
    pub known_nodes: Vec<String>,
    pub dynamic_config: DynamicConfig,
    /// Limits which services a subscribe node will proxy.
    /// Absent or empty → all services are proxied.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subscribe_filter: Option<SubscribeFilter>,
    /// Directory holding `ca.crt`, `ca.key` for TLS.
    /// When set, all inter-node connections are mutually authenticated with TLS.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tls_dir: Option<String>,
    /// How long the certificates this node issues are valid, as the CA node
    /// (its `tlsDir` holds `ca.key`): renewals, `cert issue`, its own. As
    /// `30d`, `12h`, `45m` or `90s`. Default 10 years. Nodes renew theirs
    /// when a third is left (see `crate::renew`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cert_lifetime: Option<String>,
    /// Common Names allowed to issue admin RPCs against this daemon.
    /// Empty (the default) disables admin RPC entirely; clients can still
    /// query status with any cert signed by the cluster CA.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub admin_cns: Vec<String>,
    /// Port for the subscribe-mode REST API on `127.0.0.1` (default 5381).
    /// Set this to a unique value when running multiple stouter clusters
    /// on the same host.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_port: Option<u16>,
    /// OpenTelemetry span export for `http` services. Unset: no export
    /// (trace context is still propagated).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tracing: Option<TracingConfig>,
    /// Subscribe modes: one HTTP listener (e.g. `127.0.0.1:15001`) that routes
    /// each request to an `http` service by its URL host or `Host` header, so
    /// callers can use `HTTP_PROXY` instead of per-service ports.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub http_listen: Option<String>,
    /// Accept a config change (from gossip, admin RPC or this node's own
    /// config file) only if a certificate named in `adminCns` signed it, so
    /// no other node can rewrite the cluster's config. Enable it on every
    /// node once all run a version that supports it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub require_signed_config: bool,
    /// Settings this version doesn't know: most likely a typo (a
    /// `requireSignedConfg` would leave signing off without a word), or one
    /// from a newer version. Kept as they are when the file is rewritten;
    /// the daemon warns of them, and `stouter check` fails on them.
    #[serde(flatten)]
    pub unknown: BTreeMap<String, serde_json::Value>,
    /// The version of the cluster's config the changes CLI commands made in
    /// this file were made on (each raises the file's version), set by the
    /// first of them and cleared when the file next holds the cluster's
    /// config. `config push` refuses a file whose cluster has moved past
    /// it: its version alone can't say, being raised by those changes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub edited_from: Option<u64>,
    /// The directory of the file this config was loaded from, which a
    /// relative `tlsDir` is taken from (see [`Config::tls_path`]). Not a
    /// setting: never written.
    #[serde(skip)]
    pub file_dir: Option<std::path::PathBuf>,
}

/// Where and how much to export as OpenTelemetry spans.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TracingConfig {
    /// OTLP/HTTP collector base URL, e.g. `http://127.0.0.1:4318`; spans are
    /// POSTed as JSON to `{otlpEndpoint}/v1/traces`. Plain HTTP only: point it
    /// at a local OpenTelemetry Collector to reach TLS backends.
    pub otlp_endpoint: String,
    /// Fraction of new traces (requests arriving without a `traceparent`)
    /// to sample, from 0.0 to 1.0. Requests that carry a `traceparent` follow
    /// its sampled flag instead.
    #[serde(default = "default_sample_ratio")]
    pub sample_ratio: f64,
    /// `service.name` resource attribute on exported spans.
    #[serde(default = "default_tracing_service_name")]
    pub service_name: String,
}

fn default_sample_ratio() -> f64 {
    1.0
}

fn default_tracing_service_name() -> String {
    "stouter".to_string()
}

impl TracingConfig {
    pub fn validate(&self) -> std::result::Result<(), String> {
        let uri: http::Uri = self
            .otlp_endpoint
            .parse()
            .map_err(|e| format!("tracing.otlpEndpoint '{}' is not a URL: {e}", self.otlp_endpoint))?;
        match uri.scheme_str() {
            Some("http") => {}
            Some("https") => {
                return Err(format!(
                    "tracing.otlpEndpoint '{}': https is not supported; send to a local OpenTelemetry Collector over http and let it forward over TLS",
                    self.otlp_endpoint
                ))
            }
            _ => return Err(format!("tracing.otlpEndpoint '{}' must start with http://", self.otlp_endpoint)),
        }
        if uri.host().is_none() {
            return Err(format!("tracing.otlpEndpoint '{}' has no host", self.otlp_endpoint));
        }
        if !(0.0..=1.0).contains(&self.sample_ratio) {
            return Err(format!("tracing.sampleRatio {} must be between 0.0 and 1.0", self.sample_ratio));
        }
        Ok(())
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            mode: Mode::default(),
            bind: String::from("0.0.0.0:8080"),
            advertise_addr: None,
            node_id: String::new(),
            outbound_only: false,
            reverse_pool_size: None,
            max_tunnels_per_peer: None,
            known_nodes: Vec::new(),
            dynamic_config: DynamicConfig::default(),
            subscribe_filter: None,
            tls_dir: None,
            cert_lifetime: None,
            admin_cns: Vec::new(),
            api_port: None,
            tracing: None,
            http_listen: None,
            require_signed_config: false,
            unknown: BTreeMap::new(),
            edited_from: None,
            file_dir: None,
        }
    }
}

impl Config {
    /// Load configuration from a JSON file at `path`.
    pub fn load(path: &str) -> Result<Self> {
        let data = std::fs::read_to_string(path).with_context(|| format!("failed to read config file '{path}'"))?;
        let mut config: Self = serde_json::from_str(&data).with_context(|| format!("invalid JSON in '{path}'"))?;
        let parent = Path::new(path).parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
        config.file_dir = Some(std::path::absolute(parent).unwrap_or_else(|_| parent.to_path_buf()));
        Ok(config)
    }

    /// The directory `tlsDir` names: a relative one is taken from the
    /// config file's directory, not the working directory, so a daemon
    /// or CLI run from elsewhere finds the same certificates (rather than
    /// making a new CA there). `None` if `tlsDir` isn't set.
    pub fn tls_path(&self) -> Option<String> {
        // A blank one is none (as `validate_local` has it): not the current
        // directory, nor a node's file to the CLI (see `keep_pushed`).
        let dir = self.tls_dir.as_deref().filter(|dir| !dir.trim().is_empty())?;
        match &self.file_dir {
            Some(base) if !dir.trim().is_empty() && Path::new(dir).is_relative() => {
                Some(base.join(dir).to_string_lossy().into_owned())
            }
            _ => Some(dir.to_owned()),
        }
    }

    /// Load `path`, or the default config if there is no such file. A file
    /// that exists but can't be read or parsed is an error, never defaults:
    /// a command that went on and saved would replace it, settings and all.
    pub fn load_or_default(path: &str) -> Result<Self> {
        match std::fs::metadata(path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            _ => Self::load(path),
        }
    }

    /// Everything wrong with the config: [`Config::validate_local`]'s error,
    /// else the first of [`Config::config_problems`]. What `stouter check`
    /// reports.
    pub fn validate(&self) -> Result<()> {
        self.validate_local()?;
        if let Some(problem) = self.unknown_settings().into_iter().next() {
            return Err(anyhow!(problem));
        }
        match self.config_problems().into_iter().next() {
            Some(problem) => Err(anyhow!(problem)),
            None => Ok(()),
        }
    }

    /// Check this node's own settings (everything but `dynamicConfig`): a
    /// problem here is the operator's to fix, so the daemon won't start
    /// with one.
    pub fn validate_local(&self) -> Result<()> {
        let subscribes = matches!(self.mode, Mode::Subscribe | Mode::NodeSubscribe);
        if let Some(lifetime) = &self.cert_lifetime {
            crate::pki::parse_lifetime(lifetime).map_err(|e| anyhow!(e))?;
        }
        // Peers know a node by its id (its certificate's CN), and ignore one
        // that looks like an address rather than a name.
        if self.node_id.is_empty() {
            return Err(anyhow!("`nodeId` is empty: set it to this host's name (`stouter init` does)"));
        }
        if self.node_id.contains(':') || self.node_id.chars().any(|c| c.is_whitespace() || c.is_control()) {
            return Err(anyhow!(
                "`nodeId` '{}' isn't a name: no ':' (peers would take it for an address and ignore the node), \
                 spaces or control characters",
                self.node_id
            ));
        }
        if let Some(listen) = &self.http_listen {
            let addr: std::net::SocketAddr = listen
                .parse()
                .map_err(|e| anyhow!("httpListen '{listen}' is not an address like 127.0.0.1:15001: {e}"))?;
            if !subscribes {
                return Err(anyhow!("`httpListen` is only valid in subscribe or nodeSubscribe mode"));
            }
            if (addr.ip().is_loopback() || addr.ip().is_unspecified()) && addr.port() == self.api_port() {
                return Err(anyhow!("httpListen port {} is already used by the REST API (apiPort)", addr.port()));
            }
        }

        if let Some(tracing) = &self.tracing {
            tracing.validate().map_err(|e| anyhow!(e))?;
        }

        if self.max_tunnels_per_peer == Some(0) {
            return Err(anyhow!("maxTunnelsPerPeer must be at least 1"));
        }
        if usize::from(self.reverse_pool_size.unwrap_or(0)) > crate::node::relay::MAX_IDLE_REVERSE_PER_NODE {
            return Err(anyhow!(
                "reversePoolSize may be at most {}: relays refuse more idle reverse connections from one node",
                crate::node::relay::MAX_IDLE_REVERSE_PER_NODE
            ));
        }

        if self.require_signed_config && self.admin_cns.is_empty() {
            return Err(anyhow!(
                "`requireSignedConfig` needs `adminCns`: without an admin, no change could ever be signed"
            ));
        }

        if self.subscribe_filter.is_some() && !subscribes {
            return Err(anyhow!(
                "`subscribeFilter` is only valid in subscribe or nodeSubscribe mode"
            ));
        }

        // Blank counts as unset: certificates in whatever directory the
        // daemon runs from (in a container, one replaced on every deploy,
        // so a new CA each time) are worse than no start.
        if self.tls_dir.as_deref().is_none_or(|dir| dir.trim().is_empty()) {
            return Err(anyhow!(
                "`tlsDir` is not set: nodes talk only over mutual TLS, with the certificates there (`stouter init` sets it)"
            ));
        }
        // Each is dialled or bound as is: without a port, every attempt
        // fails, and only at run time.
        if !self.outbound_only && !is_host_port(&self.bind) {
            return Err(anyhow!("`bind` '{}' needs a port, like 0.0.0.0:8080", self.bind));
        }
        if let Some(addr) = self.advertise_addr.as_ref().filter(|addr| !is_host_port(addr)) {
            return Err(anyhow!("`advertiseAddr` '{addr}' needs a port, like 203.0.113.7:8080"));
        }
        if let Some(addr) = self.known_nodes.iter().find(|addr| !is_host_port(addr)) {
            return Err(anyhow!("`knownNodes` entry '{addr}' needs a port, like 10.0.0.2:8080"));
        }

        Ok(())
    }

    /// Settings this version doesn't know inside the sections of the config
    /// file at `path` (`dynamicConfig` and its services, routes and
    /// policies, `subscribeFilter`, `tracing`), as messages. Unlike those at
    /// the top level (see [`Config::unknown`]), these are dropped when the
    /// file is rewritten. Empty if the file can't be read.
    pub fn unknown_nested_settings_in(path: &str) -> Vec<String> {
        std::fs::read(path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
            .map(|raw| unknown_nested_settings(&raw))
            .unwrap_or_default()
    }

    /// Settings in the file this version doesn't know (see [`Config::unknown`]),
    /// as messages.
    pub fn unknown_settings(&self) -> Vec<String> {
        self.unknown
            .keys()
            .map(|key| format!("unknown setting '{key}' (a typo? it is ignored)"))
            .collect()
    }

    /// Problems with the dynamic config, as it stands here: its own (see
    /// [`DynamicConfig::problems`]: e.g. duplicate group, service or domain
    /// names), and fixed `localPort`s that collide with this daemon's own
    /// listeners. The dynamic config is the cluster's, so a daemon starts
    /// with these, logging them: a newer version may already fix them, and
    /// refusing to start would strand the node over someone else's change.
    pub fn config_problems(&self) -> Vec<String> {
        let mut problems = self.dynamic_config.problems();

        // Fixed local ports must stay clear of the daemon's own loopback
        // listeners.
        let mut port_owner: std::collections::HashMap<u16, &str> = std::collections::HashMap::new();
        if matches!(self.mode, Mode::Subscribe | Mode::NodeSubscribe) {
            port_owner.insert(self.api_port(), "the REST API (apiPort)");
            if let Some(Ok(addr)) = self.http_listen.as_deref().map(str::parse::<std::net::SocketAddr>) {
                if addr.ip().is_loopback() || addr.ip().is_unspecified() {
                    port_owner.insert(addr.port(), "httpListen");
                }
            }
        }
        for name in self.dynamic_config.service_names() {
            if let Ok(Some(port)) = self.dynamic_config.local_port_for(name) {
                if let Some(other) = port_owner.get(&port) {
                    problems.push(format!("localPort {port} of '{name}' is already used by {other}"));
                }
            }
        }
        problems
    }

    /// Load a config file and validate its structural invariants.
    /// Reports JSON parse errors and validation errors distinctly.
    pub fn check(path: &str) -> Result<Self> {
        let data = std::fs::read_to_string(path)
            .with_context(|| format!("failed to read config file '{path}'"))?;
        let config: Self = serde_json::from_str(&data)
            .with_context(|| format!("invalid JSON in '{path}'"))?;
        config.validate()?;
        let raw: serde_json::Value = serde_json::from_str(&data)?;
        if let Some(problem) = unknown_nested_settings(&raw).into_iter().next() {
            return Err(anyhow!(problem));
        }
        Ok(config)
    }

    /// Persist configuration as pretty-printed JSON to `path`.
    ///
    /// The file is replaced atomically (see [`write_atomic`]), so a crash, a
    /// kill or a full disk mid-write leaves the previous config in place
    /// rather than a truncated file the daemon can't start from.
    pub fn save(&self, path: &str) -> Result<()> {
        let data = serde_json::to_string_pretty(self)?;
        write_atomic(std::path::Path::new(path), data.as_bytes())?;
        Ok(())
    }

    /// Return the address that peers should use to reach this node.
    ///
    /// Uses `advertise_addr` if set, otherwise falls back to `bind`.
    pub fn peer_addr(&self) -> &str {
        self.advertise_addr.as_deref().unwrap_or(&self.bind)
    }

    /// Number of idle reverse connections to maintain per relay peer.
    pub fn pool_size(&self) -> usize {
        self.reverse_pool_size.unwrap_or(64) as usize
    }

    /// Port for the subscribe-mode REST API on `127.0.0.1`.
    pub fn api_port(&self) -> u16 {
        self.api_port.unwrap_or(5381)
    }

    /// The lifetime of the certificates this node issues (see
    /// [`Self::cert_lifetime`]; checked at startup).
    pub fn cert_lifetime(&self) -> time::Duration {
        self.cert_lifetime
            .as_deref()
            .and_then(|text| crate::pki::parse_lifetime(text).ok())
            .unwrap_or(crate::pki::DEFAULT_CERT_LIFETIME)
    }

    /// Connect target for querying *this* daemon from the local host.
    ///
    /// Wildcard bind addresses (`0.0.0.0`, `[::]`) are not valid connect
    /// targets — they're rewritten to the matching loopback so a local CLI
    /// (e.g. `stouter status`) can reach a daemon that binds on all
    /// interfaces.
    pub fn local_target(&self) -> String {
        use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
        match self.bind.parse::<SocketAddr>() {
            Ok(addr) if addr.ip().is_unspecified() => {
                let loopback = match addr.ip() {
                    IpAddr::V4(_) => IpAddr::V4(Ipv4Addr::LOCALHOST),
                    IpAddr::V6(_) => IpAddr::V6(Ipv6Addr::LOCALHOST),
                };
                SocketAddr::new(loopback, addr.port()).to_string()
            }
            _ => self.bind.clone(),
        }
    }
}

/// `base` if there is no such file, else `base.2`, `base.3`, and so on:
/// where to keep a copy without writing over an earlier one (a second
/// `config pull` used to replace the `.bak` of the first).
pub(crate) fn unused_path(base: &str) -> String {
    if !std::path::Path::new(base).exists() {
        return base.to_string();
    }
    (2u32..).map(|n| format!("{base}.{n}")).find(|path| !std::path::Path::new(path).exists()).expect("some number is free")
}

/// Copies of `path` kept beside it with names starting `path.suffix` (see
/// [`unused_path`]), newest first.
pub(crate) fn kept_copies(path: &str, suffix: &str) -> Vec<String> {
    let path = std::path::Path::new(path);
    let dir = path.parent().filter(|d| !d.as_os_str().is_empty()).unwrap_or(std::path::Path::new("."));
    let prefix = format!("{}.{suffix}", path.file_name().map(|n| n.to_string_lossy()).unwrap_or_default());
    let mut copies: Vec<(std::time::SystemTime, String)> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| entry.file_name().to_string_lossy().starts_with(&prefix))
        .map(|entry| {
            let modified = entry.metadata().and_then(|m| m.modified()).unwrap_or(std::time::UNIX_EPOCH);
            (modified, entry.path().to_string_lossy().into_owned())
        })
        .collect();
    copies.sort_by_key(|(modified, _)| std::cmp::Reverse(*modified));
    copies.into_iter().map(|(_, path)| path).collect()
}

/// Replace the contents of `path` with `data` atomically: write a temporary
/// file beside it, flush it to disk, then rename it over `path`. Readers and
/// a restarted daemon see the old contents or the new, never a partial file.
///
/// A symlinked `path` is followed, so the link survives and its target is
/// replaced. The file keeps its permissions and, where allowed, its owner,
/// so a daemon running as root doesn't take over a config a user edits.
///
/// Falls back to writing in place (not atomic, as before) where a rename
/// can't work: the directory isn't writable, or `path` is itself a mount
/// point, as with a single-file `docker run -v stouter.json:...` bind mount.
pub(crate) fn write_atomic(path: &std::path::Path, data: &[u8]) -> std::io::Result<()> {
    use std::io::ErrorKind;

    let target = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let dir = target
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| std::path::Path::new("."));
    let name = target.file_name().map(|n| n.to_string_lossy()).unwrap_or_default();
    // A rename would replace even a file we may not write to; keep refusing
    // those, as a plain write would. (Opening without truncating changes
    // nothing.)
    if target.exists() {
        std::fs::OpenOptions::new().write(true).open(&target)?;
    }
    // Random, so concurrent writers (and a leftover from a crash) don't clash.
    let tmp = dir.join(format!(".{name}.{:016x}.tmp", rand::random::<u64>()));

    let file = match std::fs::OpenOptions::new().write(true).create_new(true).open(&tmp) {
        Ok(file) => file,
        Err(_) => return std::fs::write(&target, data),
    };
    match write_then_rename(file, &tmp, &target, data) {
        Ok(()) => {
            // Make the rename itself durable; best effort (not on Windows).
            if let Ok(d) = std::fs::File::open(dir) {
                let _ = d.sync_all();
            }
            Ok(())
        }
        Err(e) => {
            let _ = std::fs::remove_file(&tmp);
            match e.kind() {
                ErrorKind::ResourceBusy | ErrorKind::CrossesDevices | ErrorKind::PermissionDenied => {
                    std::fs::write(&target, data)
                }
                _ => Err(e),
            }
        }
    }
}

/// The steps of [`write_atomic`] after the temporary file is created.
fn write_then_rename(
    mut file: std::fs::File,
    tmp: &std::path::Path,
    target: &std::path::Path,
    data: &[u8],
) -> std::io::Result<()> {
    use std::io::Write;
    if let Ok(meta) = std::fs::metadata(target) {
        file.set_permissions(meta.permissions())?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            // Only root may give a file to someone else; otherwise it's ours anyway.
            let _ = std::os::unix::fs::fchown(&file, Some(meta.uid()), Some(meta.gid()));
        }
    }
    file.write_all(data)?;
    file.sync_all()?;
    drop(file);
    std::fs::rename(tmp, target)
}

/// Retrieve the system hostname via syscall, falling back to `"unknown"` on error.
pub fn get_hostname() -> String {
    hostname::get()
        .ok()
        .and_then(|name| name.into_string().ok())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| String::from("unknown"))
}

/// Whether `addr` is `host:port` (a name or an IPv4 address, or an IPv6
/// address in brackets), as binding and dialling it need.
fn is_host_port(addr: &str) -> bool {
    if addr.parse::<std::net::SocketAddr>().is_ok() {
        return true;
    }
    addr.rsplit_once(':')
        .is_some_and(|(host, port)| !host.is_empty() && !host.contains(':') && port.parse::<u16>().is_ok())
}

/// Settings `raw` (a config file's JSON) holds inside its sections that this
/// version doesn't know, as messages naming where they are. A misspelled
/// one (a service's `maxConection`, `tracing.sampleRation`) would otherwise
/// be ignored without a word, and dropped when the file is rewritten.
pub fn unknown_nested_settings(raw: &serde_json::Value) -> Vec<String> {
    let mut found = Vec::new();
    if let Some(dc) = raw.get("dynamicConfig") {
        unknown_in_dynamic_config(dc, "dynamicConfig", &mut found);
    }
    if let Some(filter) = raw.get("subscribeFilter") {
        unknown_keys::<SubscribeFilter>(filter, "subscribeFilter", &mut found);
    }
    if let Some(tracing) = raw.get("tracing") {
        unknown_keys::<TracingConfig>(tracing, "tracing", &mut found);
    }
    found
        .into_iter()
        .map(|at| format!("unknown setting '{at}' (a typo? it is ignored, and dropped when the file is rewritten)"))
        .collect()
}

fn unknown_in_dynamic_config(dc: &serde_json::Value, at: &str, found: &mut Vec<String>) {
    let Some(dc) = unknown_keys::<DynamicConfig>(dc, at, found) else { return };
    let each = |key: &str| dc.get(key).and_then(|v| v.as_array()).into_iter().flatten().enumerate();
    for (i, group) in each("serviceGroups") {
        let at = format!("{at}.serviceGroups[{i}]");
        if let Some(group) = unknown_keys::<ServiceGroup>(group, &at, found) {
            for (j, service) in group.get("services").and_then(|v| v.as_array()).into_iter().flatten().enumerate() {
                unknown_keys::<Service>(service, &format!("{at}.services[{j}]"), found);
            }
        }
    }
    for (i, route) in each("routes") {
        let at = format!("{at}.routes[{i}]");
        if let Some(route) = unknown_keys::<Route>(route, &at, found) {
            if let Some(matches) = route.get("match") {
                unknown_keys::<RouteMatch>(matches, &format!("{at}.match"), found);
            }
            for (j, backend) in route.get("backends").and_then(|v| v.as_array()).into_iter().flatten().enumerate() {
                unknown_keys::<RouteBackend>(backend, &format!("{at}.backends[{j}]"), found);
            }
        }
    }
    for (i, policy) in each("policies") {
        unknown_keys::<Policy>(policy, &format!("{at}.policies[{i}]"), found);
    }
    if let Some(revoked) = dc.get("revoked") {
        unknown_keys::<Revoked>(revoked, &format!("{at}.revoked"), found);
    }
    if let Some(signature) = dc.get("signature") {
        unknown_keys::<ConfigSignature>(signature, &format!("{at}.signature"), found);
    }
}

/// Note in `found` each key of the object `value` (at `at`) that `T` doesn't
/// read. Returns the object, to look inside.
fn unknown_keys<'v, T: serde::de::DeserializeOwned>(
    value: &'v serde_json::Value,
    at: &str,
    found: &mut Vec<String>,
) -> Option<&'v serde_json::Map<String, serde_json::Value>> {
    let object = value.as_object()?;
    let known = field_names::<T>();
    found.extend(object.keys().filter(|key| !known.contains(&key.as_str())).map(|key| format!("{at}.{key}")));
    Some(object)
}

/// The names a struct's derived `Deserialize` reads, as they appear in the
/// file (renamed). Taken from the derive itself, so they never fall behind.
fn field_names<T: serde::de::DeserializeOwned>() -> &'static [&'static str] {
    struct Fields<'a>(&'a mut &'static [&'static str]);
    impl<'de> serde::Deserializer<'de> for Fields<'_> {
        type Error = serde::de::value::Error;
        fn deserialize_struct<V: serde::de::Visitor<'de>>(
            self,
            _name: &'static str,
            fields: &'static [&'static str],
            _visitor: V,
        ) -> std::result::Result<V::Value, Self::Error> {
            *self.0 = fields;
            Err(serde::de::Error::custom("only the field names were wanted"))
        }
        fn deserialize_any<V: serde::de::Visitor<'de>>(self, _visitor: V) -> std::result::Result<V::Value, Self::Error> {
            Err(serde::de::Error::custom("not a struct"))
        }
        serde::forward_to_deserialize_any! {
            bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string bytes byte_buf option unit
            unit_struct newtype_struct seq tuple tuple_struct map enum identifier ignored_any
        }
    }
    let mut fields: &'static [&'static str] = &[];
    let _ = T::deserialize(Fields(&mut fields));
    fields
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_change_follows_the_last_version() {
        let mut dc = DynamicConfig { version: u64::MAX - 1, ..DynamicConfig::default() };
        assert_eq!(dc.upsert_service("g", instance("api", "n1", &[])), Ok(u64::MAX));
        let before = dc.clone();
        assert!(matches!(dc.upsert_service("g", instance("web", "n1", &[])), Err(MutateErr::Invalid(_))));
        assert!(dc.remove_service("g", "n1", "api").is_err());
        assert!(dc.revoke(&["x".into()], &[]).is_err());
        assert!(dc.restore(&DynamicConfig::default()).is_err());
        assert_eq!(dc, before, "refused before anything changed");

        let held = DynamicConfig { version: 7, ..DynamicConfig::default() };
        let at = |version| DynamicConfig { version, ..DynamicConfig::default() };
        assert!(too_far_ahead(&at(7 + MAX_VERSION_STEP), &held).is_none());
        assert!(too_far_ahead(&at(8 + MAX_VERSION_STEP), &held).is_some());
        assert!(too_far_ahead(&at(u64::MAX), &held).is_some());
        assert!(too_far_ahead(&at(0), &held).is_none(), "older is for supersedes to say");
        // A node holding nothing yet takes a cluster's config at any version
        // changes can follow, however far past the step.
        let empty = DynamicConfig::default();
        assert!(too_far_ahead(&at(1_764_000_000), &empty).is_none(), "a date set by hand");
        assert!(too_far_ahead(&at(MAX_FIRST_VERSION), &empty).is_none());
        assert!(too_far_ahead(&at(MAX_FIRST_VERSION + 1), &empty).is_some());
        assert!(too_far_ahead(&at(u64::MAX), &empty).is_some());
    }

    /// The default config, for a node with a name (as every node has).
    fn named() -> Config {
        Config { node_id: "n1".into(), tls_dir: Some("tls".into()), ..Config::default() }
    }

    #[test]
    fn config_default_values() {
        let cfg = Config::default();
        assert_eq!(cfg.bind, "0.0.0.0:8080");
        assert!(cfg.advertise_addr.is_none());
        assert!(cfg.known_nodes.is_empty());
        assert_eq!(cfg.dynamic_config.version, 0);
        assert!(cfg.dynamic_config.service_groups.is_empty());
    }

    #[test]
    fn peer_addr_falls_back_to_bind() {
        let cfg = Config {
            bind: "10.0.0.1:9090".into(),
            advertise_addr: None,
            ..named()
        };
        assert_eq!(cfg.peer_addr(), "10.0.0.1:9090");
    }

    #[test]
    fn peer_addr_uses_advertise_when_set() {
        let cfg = Config {
            bind: "0.0.0.0:8080".into(),
            advertise_addr: Some("1.2.3.4:9090".into()),
            ..named()
        };
        assert_eq!(cfg.peer_addr(), "1.2.3.4:9090");
    }

    #[test]
    fn config_serde_round_trip() {
        let cfg = Config {
            node_id: "node1".into(),
            bind: "10.0.0.1:8080".into(),
            advertise_addr: Some("external:8080".into()),
            known_nodes: vec!["peer1:8080".into()],
            ..named()
        };
        let json = serde_json::to_string(&cfg).unwrap();
        let restored: Config = serde_json::from_str(&json).unwrap();
        assert_eq!(restored.node_id, "node1");
        assert_eq!(restored.advertise_addr.as_deref(), Some("external:8080"));
        assert_eq!(restored.known_nodes, vec!["peer1:8080"]);
    }

    #[test]
    fn config_serde_omits_advertise_addr_when_none() {
        let cfg = Config::default();
        let json = serde_json::to_string(&cfg).unwrap();
        assert!(!json.contains("advertiseAddr"));
    }

    #[test]
    fn subscribe_filter_is_empty() {
        let f = SubscribeFilter::default();
        assert!(f.is_empty());

        let f = SubscribeFilter {
            service_groups: vec!["web".into()],
            services: vec![],
        };
        assert!(!f.is_empty());

        let f = SubscribeFilter {
            service_groups: vec![],
            services: vec!["api".into()],
        };
        assert!(!f.is_empty());
    }

    #[test]
    fn subscribe_filter_allows() {
        let f = SubscribeFilter {
            service_groups: vec!["web".into()],
            services: vec!["auth".into()],
        };

        assert!(f.allows("web", "anything"));
        assert!(f.allows("other", "auth"));
        assert!(!f.allows("other", "api"));
        assert!(f.allows("web", "auth"));
    }

    #[test]
    fn subscribe_filter_invalid_on_node_mode() {
        let cfg = Config {
            mode: Mode::Node,
            subscribe_filter: Some(SubscribeFilter {
                service_groups: vec!["web".into()],
                services: vec![],
            }),
            ..named()
        };
        assert!(cfg.validate().is_err());
    }

    fn group_of(services: Vec<Service>) -> Config {
        Config {
            dynamic_config: DynamicConfig {
                version: 1,
                routes: vec![],
                service_groups: vec![ServiceGroup { name: "web".into(), services }],
                ..Default::default()
            },
            ..named()
        }
    }

    fn instance(name: &str, node: &str, domains: &[&str]) -> Service {
        let json = serde_json::json!({
            "name": name, "nodeId": node, "nodePort": 3000, "domains": domains,
        });
        serde_json::from_value(json).unwrap()
    }

    #[test]
    fn validate_accepts_multi_instance_services_sharing_a_domain() {
        let cfg = group_of(vec![
            instance("api", "n1", &["api.example.com"]),
            instance("api", "n2", &["api.example.com"]),
        ]);
        cfg.validate().unwrap();
    }

    /// Subscribers serve one instance's metadata, so Traefik labels that
    /// differ between instances are worth a warning, but not refusing.
    #[test]
    fn differing_traefik_metadata_is_warned_about() {
        let with = |node: &str, meta: &[(&str, &str)]| {
            let mut svc = instance("api", node, &[]);
            svc.meta = meta.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
            svc
        };
        let warnings = |services| {
            let cfg = group_of(services);
            cfg.validate().unwrap();
            cfg.dynamic_config.warnings()
        };
        let (rule, scheme) = ("traefik.http.routers.api.rule", "traefik.scheme");

        assert!(warnings(vec![with("n1", &[(rule, "x")]), with("n2", &[(rule, "x")])]).is_empty());
        // Other metadata may well be about the instance.
        assert!(warnings(vec![with("n1", &[("rack", "1")]), with("n2", &[("rack", "2"), ("é", "x")])]).is_empty());

        // One for the service, however many instances differ.
        let found = warnings(vec![
            with("n1", &[(rule, "x"), (scheme, "h2c")]),
            with("n2", &[(rule, "y"), (scheme, "h2c")]),
            with("n3", &[]),
        ]);
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].contains("'n1' and 'n2'") && found[0].contains(&format!("({rule})")), "{found:?}");

        // Set on one only, in either order.
        for services in [vec![with("n1", &[]), with("n2", &[(scheme, "h2c")])], vec![with("n1", &[("Traefik.enable", "true")]), with("n2", &[])]] {
            assert_eq!(warnings(services).len(), 1);
        }
    }

    fn on_port(mut svc: Service, port: u16) -> Service {
        svc.local_port = Some(port);
        svc
    }

    #[test]
    fn local_port_resolves_across_instances() {
        let cfg = group_of(vec![
            on_port(instance("api", "n1", &[]), 15002),
            instance("api", "n2", &[]),
            on_port(instance("api", "n3", &[]), 15002),
        ]);
        assert_eq!(cfg.dynamic_config.local_port_for("api"), Ok(Some(15002)));
        assert_eq!(cfg.dynamic_config.local_port_for("other"), Ok(None));
        cfg.validate().unwrap();

        let cfg = group_of(vec![on_port(instance("api", "n1", &[]), 15002), on_port(instance("api", "n2", &[]), 15003)]);
        assert!(cfg.dynamic_config.local_port_for("api").is_err());
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn local_ports_must_not_collide() {
        let two_services = group_of(vec![on_port(instance("api", "n1", &[]), 15002), on_port(instance("web", "n1", &[]), 15002)]);
        assert!(two_services.validate().is_err());

        let subscriber = |svc| Config { mode: Mode::Subscribe, ..group_of(vec![svc]) };
        let with_api = Config { api_port: Some(15002), ..subscriber(on_port(instance("api", "n1", &[]), 15002)) };
        assert!(with_api.validate().is_err());
        // The API's default port counts too, but only where the API runs.
        assert!(subscriber(on_port(instance("api", "n1", &[]), 5381)).validate().is_err());
        assert!(group_of(vec![on_port(instance("api", "n1", &[]), 5381)]).validate().is_ok());

        let with_listener = Config {
            mode: Mode::Subscribe,
            http_listen: Some("127.0.0.1:15002".into()),
            ..group_of(vec![on_port(instance("api", "n1", &[]), 15002)])
        };
        assert!(with_listener.validate().is_err());

        assert!(group_of(vec![on_port(instance("api", "n1", &[]), 0)]).validate().is_err());
    }

    #[test]
    fn http_listen_validation() {
        let ok = Config { mode: Mode::NodeSubscribe, http_listen: Some("127.0.0.1:15001".into()), ..named() };
        ok.validate().unwrap();
        let node_mode = Config { mode: Mode::Node, http_listen: Some("127.0.0.1:15001".into()), ..named() };
        assert!(node_mode.validate().is_err());
        let bad = Config { mode: Mode::Subscribe, http_listen: Some("localhost".into()), ..named() };
        assert!(bad.validate().is_err());
    }

    fn http_instance(name: &str, node: &str, labels: &[(&str, &str)]) -> Service {
        let mut svc = instance(name, node, &[]);
        svc.protocol = Protocol::Http;
        svc.labels = labels.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        svc
    }

    fn route(json: serde_json::Value) -> Route {
        serde_json::from_value(json).unwrap()
    }

    #[test]
    fn route_json_schema() {
        let r = route(serde_json::json!({
            "name": "canary",
            "service": "api",
            "match": {"pathPrefix": "/v2", "method": "GET", "headers": {"X-Canary": "true"}},
            "backends": [{"labels": {"version": "v2"}, "weight": 9}, {"labels": {"version": "v1"}}]
        }));
        assert_eq!(r.matches.path_prefix.as_deref(), Some("/v2"));
        assert_eq!(r.backends[1].weight, DEFAULT_WEIGHT);
        let json = serde_json::to_string(&r).unwrap();
        assert!(json.contains("\"match\":{"), "{json}");
        assert_eq!(route(serde_json::from_str(&json).unwrap()), r);
        // Routes are omitted from config JSON when there are none.
        assert!(!serde_json::to_string(&DynamicConfig::default()).unwrap().contains("routes"));
    }

    #[test]
    fn path_prefix_matches_on_segment_boundaries() {
        assert!(path_has_prefix("/v2", "/v2"));
        assert!(path_has_prefix("/v2/users", "/v2"));
        assert!(!path_has_prefix("/v20", "/v2"));
        assert!(path_has_prefix("/v2/users", "/v2/"));
        assert!(!path_has_prefix("/v2", "/v2/"));
        assert!(path_has_prefix("/anything", "/"));
    }

    #[test]
    fn route_match_requires_all_conditions() {
        let m = RouteMatch {
            path_prefix: Some("/api".into()),
            method: Some("POST".into()),
            headers: [("X-Canary".to_string(), "true".to_string())].into(),
        };
        let canary = |name: &str| (name == "x-canary").then_some("true");
        let none = |_: &str| None;
        assert!(m.matches("POST", "/api/x", canary));
        assert!(!m.matches("GET", "/api/x", canary));
        assert!(!m.matches("POST", "/other", canary));
        assert!(!m.matches("POST", "/api/x", none));
        assert!(RouteMatch::default().matches("GET", "/", none));
    }

    #[test]
    fn route_validation_errors() {
        let ok = serde_json::json!({"service": "api", "backends": [{"labels": {"v": "1"}}]});
        assert!(validate_routes("api", &[route(ok.clone())]).is_ok());
        let cases = [
            serde_json::json!({"service": "web", "backends": [{}]}),
            serde_json::json!({"service": "api", "backends": []}),
            serde_json::json!({"service": "api", "backends": [{"weight": 0}]}),
            serde_json::json!({"service": "api", "match": {"pathPrefix": "v2"}, "backends": [{}]}),
            serde_json::json!({"service": "api", "match": {"method": "get"}, "backends": [{}]}),
            serde_json::json!({"service": "api", "match": {"headers": {"bad header": "x"}}, "backends": [{}]}),
        ];
        for case in cases {
            assert!(validate_routes("api", &[route(case.clone())]).is_err(), "{case}");
        }
    }

    #[test]
    fn set_routes_replaces_one_service_in_place() {
        let mut dc = DynamicConfig::default();
        for name in ["api", "web"] {
            dc.upsert_service("g", http_instance(name, "n1", &[])).unwrap();
        }
        let r = |svc: &str, name: &str| route(serde_json::json!({"name": name, "service": svc, "backends": [{}]}));
        dc.set_routes("api", vec![r("api", "a1"), r("api", "a2")]).unwrap();
        dc.set_routes("web", vec![r("web", "w1")]).unwrap();
        dc.set_routes("api", vec![r("api", "a3")]).unwrap();
        let names: Vec<_> = dc.routes.iter().map(|r| r.name.clone().unwrap()).collect();
        assert_eq!(names, ["a3", "w1"]);
        dc.set_routes("api", vec![]).unwrap();
        assert_eq!(dc.routes.len(), 1);
    }

    #[test]
    fn an_empty_domain_is_a_problem() {
        let dc = group_of(vec![instance("api", "n1", &["", "a.example"]), instance("web", "n1", &[" "])]).dynamic_config;
        let problems = dc.problems();
        assert_eq!(problems.iter().filter(|p| p.contains("empty domain")).count(), 2, "{problems:?}");
        assert!(!problems.iter().any(|p| p.contains("claimed by both")), "empties don't clash: {problems:?}");
    }

    #[test]
    fn an_edit_is_made_again_on_a_newer_config_unless_they_clash() {
        let base = group_of(vec![instance("api", "n1", &[]), instance("db", "n1", &[])]).dynamic_config;
        // The edit: web added, db removed, x revoked, a policy for api.
        let mut edited = base.clone();
        edited.upsert_service("web", instance("web", "n1", &[])).unwrap();
        edited.service_groups[0].services.retain(|s| s.name != "db");
        edited.revoked.nodes.push("x".into());
        edited.policies.push(Policy { service: "api".into(), allow: vec!["n2".into()] });
        // The cluster meanwhile: cache added, y revoked.
        let mut theirs = base.clone();
        theirs.version = 9;
        theirs.upsert_service("web", instance("cache", "n2", &[])).unwrap();
        theirs.revoked.nodes.push("y".into());
        let merged = theirs.rebase_edit(&base, &edited).expect("no clash");
        let names: Vec<&str> = merged.service_groups[0].services.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["api", "cache", "web"]);
        assert_eq!(merged.revoked.nodes, ["x", "y"]);
        assert_eq!(merged.policies.len(), 1);
        assert_eq!(merged.version, theirs.version);
        // Already in it: the same settings as theirs.
        let has_it = merged.clone();
        assert!(has_it.rebase_edit(&base, &edited).unwrap().same_settings(&has_it));
        // Both changed api, apart: a clash.
        let mut edited_api = base.clone();
        edited_api.service_groups[0].services[0].node_port = 1111;
        let mut theirs_api = theirs.clone();
        theirs_api.service_groups[0].services[0].node_port = 2222;
        assert!(theirs_api.rebase_edit(&base, &edited_api).is_none());
        // The same change on both sides is no clash.
        theirs_api.service_groups[0].services[0].node_port = 1111;
        assert!(theirs_api.rebase_edit(&base, &edited_api).is_some());
    }

    #[test]
    fn adding_a_service_exactly_as_it_is_changes_nothing() {
        let mut dc = DynamicConfig::default();
        let v = dc.upsert_service("g", instance("api", "n1", &["a.example"])).unwrap();
        let err = dc.upsert_service("g", instance("api", "n1", &["a.example"])).unwrap_err();
        assert!(matches!(&err, MutateErr::Invalid(why) if why.contains("nothing to change")), "{err}");
        assert_eq!(dc.version, v, "no new version");
        // A change to it is one.
        assert_eq!(dc.upsert_service("g", instance("api", "n1", &["b.example"])).unwrap(), v + 1);
    }

    #[test]
    fn a_request_timeout_too_short_for_any_request_is_a_problem() {
        let with = |ms: u64| {
            let svc = Service { request_timeout_ms: Some(ms), ..instance("api", "n1", &[]) };
            group_of(vec![svc]).dynamic_config.problems()
        };
        assert!(with(0).iter().any(|p| p.contains("requestTimeoutMs must be at least 10")), "{:?}", with(0));
        assert!(with(MIN_REQUEST_TIMEOUT_MS - 1).iter().any(|p| p.contains("requestTimeoutMs")));
        assert!(with(MIN_REQUEST_TIMEOUT_MS).is_empty(), "{:?}", with(MIN_REQUEST_TIMEOUT_MS));
    }

    #[test]
    fn routes_require_existing_http_service() {
        let mut dc = DynamicConfig::default();
        dc.upsert_service("g", instance("tcp-svc", "n1", &[])).unwrap();
        let r = |svc: &str| route(serde_json::json!({"service": svc, "backends": [{}]}));
        assert!(matches!(dc.set_routes("missing", vec![r("missing")]), Err(MutateErr::Invalid(_))));
        assert!(matches!(dc.set_routes("tcp-svc", vec![r("tcp-svc")]), Err(MutateErr::Invalid(_))));
        // Clearing never needs the service to exist (its routes may be left
        // over), but there must be routes to clear.
        assert!(matches!(dc.set_routes("missing", vec![]), Err(MutateErr::Invalid(_))));
        dc.routes.push(r("gone"));
        assert!(dc.set_routes("gone", vec![]).is_ok());
        assert!(dc.routes.is_empty());

        let mut cfg = group_of(vec![http_instance("api", "n1", &[]), instance("api", "n2", &[])]);
        cfg.dynamic_config.routes = vec![r("api")];
        assert!(cfg.validate().is_err(), "a tcp instance must reject routes");
        cfg.dynamic_config.service_groups[0].services[1].protocol = Protocol::Http;
        cfg.validate().unwrap();
    }

    #[test]
    fn labels_match_requires_every_selector_pair() {
        let have: BTreeMap<String, String> = [("version", "v2"), ("zone", "a")]
            .into_iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        let want = |pairs: &[(&str, &str)]| -> BTreeMap<String, String> {
            pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
        };
        assert!(labels_match(&have, &want(&[])));
        assert!(labels_match(&have, &want(&[("version", "v2")])));
        assert!(!labels_match(&have, &want(&[("version", "v1")])));
        assert!(!labels_match(&have, &want(&[("version", "v2"), ("tier", "x")])));
    }

    #[test]
    fn tracing_config_defaults_and_validation() {
        let tc: TracingConfig = serde_json::from_str(r#"{"otlpEndpoint": "http://127.0.0.1:4318"}"#).unwrap();
        assert_eq!(tc.sample_ratio, 1.0);
        assert_eq!(tc.service_name, "stouter");
        tc.validate().unwrap();
        for (endpoint, ratio) in [
            ("https://collector:4318", 1.0),
            ("127.0.0.1:4318", 1.0),
            ("not a url", 1.0),
            ("http://127.0.0.1:4318", 1.5),
            ("http://127.0.0.1:4318", -0.1),
        ] {
            let bad = TracingConfig { otlp_endpoint: endpoint.into(), sample_ratio: ratio, ..tc.clone() };
            assert!(bad.validate().is_err(), "{endpoint} {ratio}");
        }
        let cfg = Config { tracing: Some(TracingConfig { sample_ratio: 2.0, ..tc }), ..named() };
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn service_meta_parses_and_is_omitted_when_empty() {
        let svc: Service = serde_json::from_str(
            r#"{"name":"wp-grpc","nodeId":"min1","nodePort":9000,"domains":["wp-grpc.pecka.cloud"],"meta":{"traefik.scheme":"h2c"}}"#,
        )
        .unwrap();
        assert_eq!(svc.meta["traefik.scheme"], "h2c");
        assert!(serde_json::to_string(&svc).unwrap().contains(r#""meta":{"traefik.scheme":"h2c"}"#));

        let plain: Service = serde_json::from_str(r#"{"name":"a","nodeId":"n1","nodePort":1}"#).unwrap();
        assert!(plain.meta.is_empty());
        assert!(!serde_json::to_string(&plain).unwrap().contains("meta"));
    }

    #[test]
    fn health_path_validation() {
        assert!(validate_health_path("/healthz?full=1").is_ok());
        for bad in ["healthz", "/a b", "/a\r\nHost: x", "/ü", ""] {
            assert!(validate_health_path(bad).is_err(), "{bad:?}");
        }
        let mut svc = instance("api", "n1", &[]);
        svc.health_path = Some("/x y".into());
        assert!(group_of(vec![svc]).validate().is_err());
    }

    #[test]
    fn validate_rejects_same_service_twice_on_one_node() {
        let cfg = group_of(vec![instance("api", "n1", &[]), instance("api", "n1", &[])]);
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn the_fuller_copy_of_a_change_wins_the_tie_break() {
        // One change, and a copy relayed by a node that drops a field it
        // doesn't know (here localPort): same version, same author.
        let svc: Service =
            serde_json::from_value(serde_json::json!({"name": "api", "nodeId": "n1", "nodePort": 3000, "localPort": 15002}))
                .unwrap();
        let full = DynamicConfig {
            version: 5,
            changed_by: "n1".into(),
            service_groups: vec![ServiceGroup { name: "g".into(), services: vec![svc] }],
            ..Default::default()
        };
        let mut stripped = full.clone();
        stripped.service_groups[0].services[0].local_port = None;
        assert!(full.supersedes(&stripped));
        assert!(!stripped.supersedes(&full));

        // Likewise a signed config against a copy without its signature.
        let signed = DynamicConfig {
            signature: Some(ConfigSignature {
                config_json: serde_json::to_string(&full).unwrap(),
                signer_cert: "00".into(),
                signature: "00".into(),
            }),
            ..full.clone()
        };
        assert!(signed.supersedes(&full));
        assert!(!full.supersedes(&signed));
    }

    #[test]
    fn unknown_settings_are_reported_and_kept() {
        let text = r#"{"mode": "node", "bind": "127.0.0.1:1", "nodeId": "n1", "knownNodes": [], "tlsDir": "tls",
            "requireSignedConfg": true, "dynamicConfig": {"version": 1, "serviceGroups": []}}"#;
        let cfg: Config = serde_json::from_str(text).unwrap();
        // The typo leaves signing off: say so, and fail `stouter check`.
        assert!(!cfg.require_signed_config);
        assert_eq!(cfg.unknown_settings().len(), 1);
        assert!(cfg.unknown_settings()[0].contains("requireSignedConfg"));
        assert!(cfg.validate().is_err());
        cfg.validate_local().unwrap();
        // And a rewrite of the file keeps it (it may be a newer version's).
        let saved = serde_json::to_value(&cfg).unwrap();
        assert_eq!(saved["requireSignedConfg"], serde_json::json!(true));
    }

    /// What the daemon would refuse, or misread, `check` refuses too: no
    /// tlsDir, addresses without a port, a misspelled setting anywhere.
    #[test]
    fn check_refuses_what_the_daemon_cant_use() {
        let without = |f: fn(&mut Config)| {
            let mut cfg = named();
            f(&mut cfg);
            cfg.validate_local()
        };
        assert!(without(|_| {}).is_ok());
        assert!(without(|c| c.tls_dir = None).unwrap_err().to_string().contains("tlsDir"));
        assert!(without(|c| c.tls_dir = Some(String::new())).unwrap_err().to_string().contains("tlsDir"));
        assert!(without(|c| c.tls_dir = Some("  ".into())).is_err());
        assert!(without(|c| c.bind = "0.0.0.0".into()).unwrap_err().to_string().contains("bind"));
        assert!(without(|c| c.known_nodes = vec!["10.0.0.2:8080".into(), "10.0.0.3".into()]).is_err());
        assert!(without(|c| c.advertise_addr = Some("203.0.113.7".into())).is_err());
        assert!(without(|c| c.known_nodes = vec!["peer.example.com:8080".into(), "[::1]:8080".into()]).is_ok());
        assert!(without(|c| c.known_nodes = vec!["::1".into()]).is_err());
        // An outboundOnly node binds nothing.
        assert!(without(|c| {
            c.outbound_only = true;
            c.bind = String::new();
        })
        .is_ok());

        let raw = serde_json::json!({
            "nodeId": "n1",
            "dynamicConfig": {
                "version": 1,
                "polices": [],
                "serviceGroups": [{"name": "g", "services": [{"name": "api", "nodeId": "n1", "nodePort": 1, "maxConection": 5}]}],
                "routes": [{"service": "api", "match": {"pathPrefx": "/"}, "backends": [{"weight": 1, "labls": {}}]}],
                "revoked": {"nodes": [], "cert": []},
            },
            "subscribeFilter": {"serviceGroup": ["g"]},
            "tracing": {"otlpEndpoint": "http://x:4318", "sampleRation": 0.5},
        });
        let found = unknown_nested_settings(&raw);
        for at in [
            "dynamicConfig.polices",
            "dynamicConfig.serviceGroups[0].services[0].maxConection",
            "dynamicConfig.routes[0].match.pathPrefx",
            "dynamicConfig.routes[0].backends[0].labls",
            "dynamicConfig.revoked.cert",
            "subscribeFilter.serviceGroup",
            "tracing.sampleRation",
        ] {
            assert!(found.iter().any(|f| f.contains(&format!("'{at}'"))), "{at} not in {found:?}");
        }
        assert_eq!(found.len(), 7, "{found:?}");
        // A real config, every setting spelled right: nothing.
        let good = serde_json::to_value(Config {
            dynamic_config: serde_json::from_value(raw["dynamicConfig"].clone()).unwrap(),
            subscribe_filter: Some(SubscribeFilter { service_groups: vec!["g".into()], services: vec![] }),
            ..named()
        })
        .unwrap();
        assert!(unknown_nested_settings(&good).is_empty(), "{:?}", unknown_nested_settings(&good));
        // Labels and metadata are free-form.
        let free = serde_json::json!({"dynamicConfig": {"version": 1, "serviceGroups": [{"name": "g", "services": [
            {"name": "api", "nodeId": "n1", "nodePort": 1, "labels": {"anything": "x"}, "meta": {"goes": "y"}}]}]}});
        assert!(unknown_nested_settings(&free).is_empty());
    }

    /// A change made at the same version as a revocation, by someone who
    /// hadn't seen it, loses the tie-break whoever made it: on every node.
    #[test]
    fn a_tie_never_drops_a_revocation() {
        let base = DynamicConfig { version: 10, ..DynamicConfig::default() };
        let mut revoking = DynamicConfig { changed_by: "alice".into(), ..base.clone() };
        revoking.revoked.nodes.push("x".into());
        let mut other = DynamicConfig { changed_by: "zoe".into(), ..base.clone() };
        other.policies.push(Policy { service: "api".into(), allow: vec!["n2".into()] });
        assert!(revoking.supersedes(&other) && !other.supersedes(&revoking));
        // Equal revocations: changedBy, as before.
        other.revoked.certs.push("ab".into());
        assert!(other.supersedes(&revoking) && !revoking.supersedes(&other));
    }

    /// Signed more than the clock slack apart, the later-signed config wins
    /// a tie, whatever else: nodes holding it would refuse the earlier one
    /// as signed too early, so it winning would leave the cluster split.
    #[test]
    fn a_tie_goes_against_an_expired_signer_then_to_more_revocations() {
        // A signer certificate, expired or not (only its validity and CN
        // are read here).
        let cert = |expired: bool| {
            let key = rcgen::KeyPair::generate().unwrap();
            let mut params = rcgen::CertificateParams::new(vec![]).unwrap();
            params.distinguished_name.push(rcgen::DnType::CommonName, "admin");
            let now = time::OffsetDateTime::now_utc();
            let day = time::Duration::days(1);
            (params.not_before, params.not_after) = if expired { (now - day * 2, now - day) } else { (now - day, now + day) };
            params.self_signed(&key).unwrap().der().iter().map(|b| format!("{b:02x}")).collect::<String>()
        };
        let at = |signed_at: u64, revoke: bool, expired: bool| {
            let signature = ConfigSignature { config_json: String::new(), signer_cert: cert(expired), signature: String::new() };
            let mut dc = DynamicConfig {
                version: 10,
                signed_at: Some(signed_at),
                signature: Some(signature),
                changed_by: "a".into(),
                ..DynamicConfig::default()
            };
            if revoke {
                dc.revoked.nodes.push("x".into());
            }
            dc
        };
        let hours = |n: u64| 1_000_000 + n * 3600;
        // Signed hours apart, both signers valid: revocations, as for any
        // tie (nodes take either, so whichever wins, all settle on it).
        let (earlier, later) = (at(hours(0), true, false), at(hours(3), false, false));
        assert!(earlier.supersedes(&later) && !later.supersedes(&earlier));
        // An incoming one whose signer expired never wins (running nodes
        // refuse it).
        let (expired, valid) = (at(hours(0), true, true), at(hours(3), false, false));
        assert!(!expired.supersedes(&valid));
        // Nor is a held one demoted when its own signer expires: the config
        // revoking more, held, stays, whatever a member replays.
        assert!(!valid.supersedes(&expired), "the winner's revocation stays");
        // Three configs at one version (signers valid) settle on one, met in
        // any order.
        let three = [at(hours(0), false, false), at(hours(1), true, false), at(hours(2), false, false)];
        let beaten: Vec<usize> = three.iter().map(|a| three.iter().filter(|b| a.supersedes(b)).count()).collect();
        let mut sorted = beaten.clone();
        sorted.sort_unstable();
        assert_eq!(sorted, [0, 1, 2], "a total order: {beaten:?}");
        assert_eq!(beaten[1], 2, "the one revoking more wins");
    }

    #[test]
    fn a_node_id_must_be_a_name() {
        for bad in ["", "10.0.0.5:8080", "my node", "node\t1"] {
            let cfg = Config { node_id: bad.into(), ..named() };
            assert!(cfg.validate_local().is_err(), "{bad:?}");
        }
        for good in ["n1", "host-2.example.com", "node_3"] {
            Config { node_id: good.into(), ..named() }.validate_local().unwrap();
        }
    }

    #[test]
    fn a_kept_copy_never_replaces_an_earlier_one() {
        let dir = std::env::temp_dir().join(format!("stouter_copies_{}_{}", std::process::id(), rand::random::<u64>()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("stouter.json").to_str().unwrap().to_string();
        let base = format!("{path}.bak");
        assert_eq!(unused_path(&base), base);
        std::fs::write(&base, "first").unwrap();
        assert_eq!(unused_path(&base), format!("{base}.2"));
        std::fs::write(format!("{base}.2"), "second").unwrap();
        assert_eq!(unused_path(&base), format!("{base}.3"));
        assert_eq!(kept_copies(&path, "bak").len(), 2);
        assert!(kept_copies(&path, "unapplied").is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_config_file_that_doesnt_parse_is_never_replaced_by_defaults() {
        let dir = std::env::temp_dir().join(format!("stouter_load_{}_{}", std::process::id(), rand::random::<u64>()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("stouter.json");
        let path_str = path.to_str().unwrap();
        // No file yet: start from defaults (`init`, a first `service add`).
        assert_eq!(Config::load_or_default(path_str).unwrap().node_id, "");
        // A typo: an error, so nothing goes on to save over the file.
        let broken = r#"{"nodeId": "n1", "requireSignedConfig": true, "adminCns": ["admin"],}"#;
        std::fs::write(&path, broken).unwrap();
        let err = Config::load_or_default(path_str).expect_err("refused");
        assert!(format!("{err:#}").contains("invalid JSON"), "{err:#}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), broken);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn only_a_nodes_own_settings_stop_it_starting() {
        // A problem in the cluster's config: reported, but not the node's
        // to fix, so it starts.
        let dup = group_of(vec![instance("api", "n1", &[]), instance("api", "n1", &[])]);
        dup.validate_local().unwrap();
        assert_eq!(dup.config_problems().len(), 1, "{:?}", dup.config_problems());
        assert!(dup.validate().is_err(), "`stouter check` still reports it");

        // A fixed localPort on a port this daemon itself listens on: a
        // problem with the config here, so likewise.
        let mut taken = group_of(vec![on_port(instance("api", "n1", &[]), 5381)]);
        taken.mode = Mode::Subscribe;
        taken.validate_local().unwrap();
        assert!(taken.config_problems()[0].contains("apiPort"), "{:?}", taken.config_problems());

        // The node's own settings: refused.
        let mut pool = group_of(vec![]);
        pool.reverse_pool_size = Some(u16::MAX);
        assert!(pool.validate_local().is_err());
        let mut listen = group_of(vec![]);
        listen.mode = Mode::Subscribe;
        listen.http_listen = Some("not an address".into());
        assert!(listen.validate_local().is_err());
        listen.http_listen = Some(format!("127.0.0.1:{}", listen.api_port()));
        assert!(listen.validate_local().is_err(), "httpListen on the API's port");
        listen.http_listen = Some("127.0.0.1:15001".into());
        listen.validate_local().unwrap();
    }

    #[test]
    fn validate_rejects_domain_claimed_by_two_services() {
        let cfg = group_of(vec![
            instance("api", "n1", &["x.example.com"]),
            instance("web", "n2", &["x.example.com"]),
        ]);
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn subscribe_filter_valid_on_subscribe_mode() {
        let cfg = Config {
            mode: Mode::Subscribe,
            subscribe_filter: Some(SubscribeFilter {
                service_groups: vec!["web".into()],
                services: vec![],
            }),
            ..named()
        };
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn nodesubscribe_mode_serde_round_trip() {
        let cfg = Config {
            mode: Mode::NodeSubscribe,
            ..named()
        };
        let json = serde_json::to_string(&cfg).unwrap();
        assert!(json.contains("\"nodeSubscribe\""));
        let restored: Config = serde_json::from_str(&json).unwrap();
        assert!(matches!(restored.mode, Mode::NodeSubscribe));
    }

    #[test]
    fn subscribe_filter_valid_on_node_subscribe_mode() {
        let cfg = Config {
            mode: Mode::NodeSubscribe,
            subscribe_filter: Some(SubscribeFilter {
                service_groups: vec!["web".into()],
                services: vec![],
            }),
            ..named()
        };
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn outbound_only_accepted_on_node_subscribe_mode() {
        let cfg = Config {
            mode: Mode::NodeSubscribe,
            outbound_only: true,
            ..named()
        };
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn subscribe_filter_serde_omits_empty_lists() {
        let f = SubscribeFilter {
            service_groups: vec!["web".into()],
            services: vec![],
        };
        let json = serde_json::to_string(&f).unwrap();
        assert!(json.contains("serviceGroups"));
        assert!(!json.contains("services"));
    }

    #[test]
    fn a_rollback_puts_back_settings_but_never_unrevokes() {
        let earlier: DynamicConfig = serde_json::from_value(serde_json::json!({
            "version": 3, "changedBy": "n1",
            "serviceGroups": [{"name": "g", "services": [{"name": "api", "nodeId": "n1", "nodePort": 80}]}],
        }))
        .unwrap();
        let mut now: DynamicConfig = serde_json::from_value(serde_json::json!({
            "version": 9, "changedBy": "n2",
            "serviceGroups": [{"name": "g", "services": [{"name": "api", "nodeId": "n1", "nodePort": 81}]}],
            "policies": [{"service": "api", "allow": ["nobody"]}],
            "revoked": {"nodes": ["stolen"]},
        }))
        .unwrap();
        assert_eq!(now.restore(&earlier).unwrap(), 10, "a new version, not the old number");
        assert_eq!(now.service_groups, earlier.service_groups);
        assert!(now.policies.is_empty());
        assert_eq!(now.revoked.nodes, ["stolen"], "revocations stay");
        assert!(now.restore(&earlier).is_err(), "nothing left to change");
        assert_eq!(now.version, 10);
    }

    #[test]
    fn policies_are_config_edits_that_older_nodes_hash_alike() {
        let mut dc = DynamicConfig { version: 1, ..Default::default() };
        assert!(!serde_json::to_string(&dc).unwrap().contains("policies"), "none: encoded as before");
        let names = |list: &[&str]| -> Vec<String> { list.iter().map(|s| s.to_string()).collect() };

        // The first allow closes the service to everyone else.
        assert_eq!(dc.allow_callers("db", &names(&["api-1"])).unwrap(), 2);
        assert_eq!(dc.policies, vec![Policy { service: "db".into(), allow: names(&["api-1"]) }]);
        assert_eq!(dc.allow_callers("db", &names(&["api-1", "api-2"])).unwrap(), 3);
        assert!(dc.allow_callers("db", &names(&["api-2"])).is_err(), "already allowed");
        assert!(dc.allow_callers("db", &names(&["bad:name"])).is_err());
        assert!(dc.allow_callers("", &names(&["api-1"])).is_err());

        // Denying everyone leaves it closed; clearing opens it again.
        assert_eq!(dc.deny_callers("db", &names(&["api-1", "api-2"])).unwrap(), 4);
        assert_eq!(dc.policies, vec![Policy { service: "db".into(), allow: vec![] }]);
        assert!(dc.deny_callers("db", &names(&["api-1"])).is_err(), "none of them allowed");
        assert!(dc.deny_callers("web", &names(&["api-1"])).is_err(), "no policy to deny from");
        assert_eq!(dc.clear_policy("db").unwrap(), 5);
        assert!(dc.clear_policy("db").is_err());
        assert_eq!(dc.version, 5, "refused edits change nothing");

        // Hand-written policies are checked.
        let hand: DynamicConfig = serde_json::from_value(serde_json::json!({
            "version": 1, "serviceGroups": [],
            "policies": [{"service": "db", "allow": ["a:b"]}, {"service": "db"}, {"service": "", "allow": []}],
        }))
        .unwrap();
        let problems = hand.problems();
        assert_eq!(problems.len(), 3, "{problems:?}");
    }

    #[test]
    fn revocations_are_config_edits_that_older_nodes_hash_alike() {
        let fp = "ab".repeat(32);
        let mut dc = DynamicConfig { version: 3, ..Default::default() };
        // Nothing revoked: encoded exactly as before the field existed, so
        // the config hashes the same on nodes that don't know it.
        assert!(!serde_json::to_string(&dc).unwrap().contains("revoked"));

        assert_eq!(dc.revoke(&["n1".into()], &[fp.to_uppercase()]).unwrap(), 4);
        assert_eq!(dc.revoked, Revoked { nodes: vec!["n1".into()], certs: vec![fp.clone()] }, "fingerprints normalized");
        assert!(dc.revoke(&["n1".into()], std::slice::from_ref(&fp)).is_err(), "already revoked");
        assert!(dc.revoke(&["bad:name".into()], &[]).is_err());
        assert!(dc.revoke(&[], &["not-hex".into()]).is_err());
        assert_eq!(dc.version, 4, "refused edits change nothing");
        let json = serde_json::to_value(&dc).unwrap();
        assert_eq!(json["revoked"], serde_json::json!({"nodes": ["n1"], "certs": [fp]}));

        assert_eq!(dc.unrevoke(&["n1".into()], &[]).unwrap(), 5);
        assert!(dc.unrevoke(&["n1".into()], &[]).is_err(), "not revoked");
        assert_eq!(dc.unrevoke(&[], std::slice::from_ref(&fp)).unwrap(), 6);
        assert!(dc.revoked.is_empty());

        // Hand-written entries are checked.
        let hand: DynamicConfig = serde_json::from_value(serde_json::json!({
            "version": 1, "serviceGroups": [], "revoked": {"nodes": ["a:b"], "certs": [fp.to_uppercase(), "xyz"]},
        }))
        .unwrap();
        let problems = hand.problems();
        assert_eq!(problems.len(), 3, "{problems:?}");
    }

    #[test]
    fn upsert_service_creates_group_when_missing() {
        let mut dc = DynamicConfig::default();
        let v = dc.upsert_service(
            "web",
            Service {
                name: "api".into(),
                node_id: "n1".into(),
                node_port: 3000,
                domains: vec![],
                weight: 1,
                max_connections: None,
                protocol: crate::config::Protocol::Tcp,
                request_timeout_ms: None,
                health_path: None,
                labels: Default::default(),
                meta: Default::default(),
                local_port: None,
            },
        ).unwrap();
        assert_eq!(v, 1);
        assert_eq!(dc.version, 1);
        assert_eq!(dc.service_groups.len(), 1);
        assert_eq!(dc.service_groups[0].name, "web");
        assert_eq!(dc.service_groups[0].services.len(), 1);
    }

    #[test]
    fn upsert_service_appends_to_existing_group() {
        let mut dc = DynamicConfig::default();
        dc.upsert_service(
            "web",
            Service { name: "api".into(), node_id: "n1".into(), node_port: 3000, domains: vec![], weight: 1, max_connections: None, protocol: Protocol::Tcp, request_timeout_ms: None, health_path: None, labels: Default::default(), meta: Default::default(), local_port: None },
        ).unwrap();
        let v = dc.upsert_service(
            "web",
            Service { name: "ui".into(), node_id: "n1".into(), node_port: 3001, domains: vec![], weight: 1, max_connections: None, protocol: Protocol::Tcp, request_timeout_ms: None, health_path: None, labels: Default::default(), meta: Default::default(), local_port: None },
        ).unwrap();
        assert_eq!(v, 2);
        assert_eq!(dc.service_groups.len(), 1);
        assert_eq!(dc.service_groups[0].services.len(), 2);
    }

    #[test]
    fn upsert_service_replaces_existing_match_by_name_and_node() {
        let mut dc = DynamicConfig::default();
        dc.upsert_service(
            "web",
            Service { name: "api".into(), node_id: "n1".into(), node_port: 3000, domains: vec![], weight: 1, max_connections: None, protocol: Protocol::Tcp, request_timeout_ms: None, health_path: None, labels: Default::default(), meta: Default::default(), local_port: None },
        ).unwrap();
        let v = dc.upsert_service(
            "web",
            Service {
                name: "api".into(),
                node_id: "n1".into(),
                node_port: 9999,
                domains: vec!["x.example".into()],
                weight: 9,
                max_connections: Some(5),
                protocol: crate::config::Protocol::Http,
                request_timeout_ms: Some(100),
                health_path: Some("/h".into()),
                labels: [("version".to_string(), "v2".to_string())].into(),
                meta: [("traefik.scheme".to_string(), "h2c".to_string())].into(),
                local_port: None,
            },
        ).unwrap();
        assert_eq!(v, 2);
        assert_eq!(dc.service_groups[0].services.len(), 1);
        let svc = &dc.service_groups[0].services[0];
        assert_eq!(svc.node_port, 9999);
        assert_eq!(svc.domains, vec!["x.example".to_string()]);
        // Every field is replaced, not just port and domains.
        assert_eq!(svc.weight, 9);
        assert_eq!(svc.max_connections, Some(5));
        assert_eq!(svc.protocol, Protocol::Http);
        assert_eq!(svc.request_timeout_ms, Some(100));
        assert_eq!(svc.health_path.as_deref(), Some("/h"));
        assert_eq!(svc.labels["version"], "v2");
        assert_eq!(svc.meta["traefik.scheme"], "h2c");
    }

    #[test]
    fn upsert_service_keeps_same_name_on_different_nodes() {
        let mut dc = DynamicConfig::default();
        dc.upsert_service(
            "web",
            Service { name: "api".into(), node_id: "n1".into(), node_port: 3000, domains: vec![], weight: 1, max_connections: None, protocol: Protocol::Tcp, request_timeout_ms: None, health_path: None, labels: Default::default(), meta: Default::default(), local_port: None },
        ).unwrap();
        dc.upsert_service(
            "web",
            Service { name: "api".into(), node_id: "n2".into(), node_port: 3000, domains: vec![], weight: 1, max_connections: None, protocol: Protocol::Tcp, request_timeout_ms: None, health_path: None, labels: Default::default(), meta: Default::default(), local_port: None },
        ).unwrap();
        assert_eq!(dc.service_groups[0].services.len(), 2);
    }

    #[test]
    fn remove_service_success_bumps_version() {
        let mut dc = DynamicConfig::default();
        dc.upsert_service(
            "web",
            Service { name: "api".into(), node_id: "n1".into(), node_port: 3000, domains: vec![], weight: 1, max_connections: None, protocol: Protocol::Tcp, request_timeout_ms: None, health_path: None, labels: Default::default(), meta: Default::default(), local_port: None },
        ).unwrap();
        let v = dc.remove_service("web", "n1", "api").unwrap();
        assert_eq!(v, 2);
        assert!(dc.service_groups[0].services.is_empty());
    }

    #[test]
    fn remove_service_missing_group_returns_err() {
        let mut dc = DynamicConfig::default();
        let err = dc.remove_service("nope", "n1", "api").unwrap_err();
        assert!(matches!(err, MutateErr::GroupNotFound { .. }));
    }

    #[test]
    fn remove_service_missing_service_returns_err() {
        let mut dc = DynamicConfig::default();
        dc.upsert_service(
            "web",
            Service { name: "ui".into(), node_id: "n1".into(), node_port: 3000, domains: vec![], weight: 1, max_connections: None, protocol: Protocol::Tcp, request_timeout_ms: None, health_path: None, labels: Default::default(), meta: Default::default(), local_port: None },
        ).unwrap();
        let err = dc.remove_service("web", "n1", "api").unwrap_err();
        assert!(matches!(err, MutateErr::ServiceNotFound { .. }));
    }

    #[test]
    fn remove_service_leaves_other_services_alone() {
        let mut dc = DynamicConfig::default();
        dc.upsert_service(
            "web",
            Service { name: "api".into(), node_id: "n1".into(), node_port: 3000, domains: vec![], weight: 1, max_connections: None, protocol: Protocol::Tcp, request_timeout_ms: None, health_path: None, labels: Default::default(), meta: Default::default(), local_port: None },
        ).unwrap();
        dc.upsert_service(
            "web",
            Service { name: "api".into(), node_id: "n2".into(), node_port: 3000, domains: vec![], weight: 1, max_connections: None, protocol: Protocol::Tcp, request_timeout_ms: None, health_path: None, labels: Default::default(), meta: Default::default(), local_port: None },
        ).unwrap();
        dc.remove_service("web", "n1", "api").unwrap();
        assert_eq!(dc.service_groups[0].services.len(), 1);
        assert_eq!(dc.service_groups[0].services[0].node_id, "n2");
    }

    #[test]
    fn rename_service_success_bumps_version() {
        let mut dc = DynamicConfig::default();
        dc.upsert_service(
            "web",
            Service { name: "api".into(), node_id: "n1".into(), node_port: 3000, domains: vec![], weight: 1, max_connections: None, protocol: Protocol::Tcp, request_timeout_ms: None, health_path: None, labels: Default::default(), meta: Default::default(), local_port: None },
        ).unwrap();
        let v = dc.rename_service("web", "n1", "api", "api2").unwrap();
        assert_eq!(v, 2);
        assert_eq!(dc.service_groups[0].services[0].name, "api2");
    }

    #[test]
    fn rename_service_missing_group_returns_err() {
        let mut dc = DynamicConfig::default();
        let err = dc.rename_service("nope", "n1", "api", "api2").unwrap_err();
        assert!(matches!(err, MutateErr::GroupNotFound { .. }));
    }

    #[test]
    fn rename_service_missing_source_returns_err() {
        let mut dc = DynamicConfig::default();
        dc.upsert_service(
            "web",
            Service { name: "ui".into(), node_id: "n1".into(), node_port: 3000, domains: vec![], weight: 1, max_connections: None, protocol: Protocol::Tcp, request_timeout_ms: None, health_path: None, labels: Default::default(), meta: Default::default(), local_port: None },
        ).unwrap();
        let err = dc.rename_service("web", "n1", "api", "api2").unwrap_err();
        assert!(matches!(err, MutateErr::ServiceNotFound { .. }));
    }

    #[test]
    fn rename_service_conflicts_on_destination() {
        let mut dc = DynamicConfig::default();
        dc.upsert_service(
            "web",
            Service { name: "api".into(), node_id: "n1".into(), node_port: 3000, domains: vec![], weight: 1, max_connections: None, protocol: Protocol::Tcp, request_timeout_ms: None, health_path: None, labels: Default::default(), meta: Default::default(), local_port: None },
        ).unwrap();
        dc.upsert_service(
            "web",
            Service { name: "api2".into(), node_id: "n1".into(), node_port: 3001, domains: vec![], weight: 1, max_connections: None, protocol: Protocol::Tcp, request_timeout_ms: None, health_path: None, labels: Default::default(), meta: Default::default(), local_port: None },
        ).unwrap();
        let err = dc.rename_service("web", "n1", "api", "api2").unwrap_err();
        assert!(matches!(err, MutateErr::DuplicateService { .. }));
    }

    #[test]
    fn admin_cns_round_trips_and_omitted_when_empty() {
        let cfg = Config::default();
        let json = serde_json::to_string(&cfg).unwrap();
        assert!(!json.contains("adminCns"));

        let cfg = Config { admin_cns: vec!["admin-cli".into()], ..named() };
        let json = serde_json::to_string(&cfg).unwrap();
        assert!(json.contains("\"adminCns\":[\"admin-cli\"]"));
        let restored: Config = serde_json::from_str(&json).unwrap();
        assert_eq!(restored.admin_cns, vec!["admin-cli".to_string()]);
    }

    #[test]
    fn service_weight_defaults_and_omitted_when_default() {
        let svc: Service =
            serde_json::from_str(r#"{"name":"api","nodeId":"n1","nodePort":3000}"#).unwrap();
        assert_eq!(svc.weight, DEFAULT_WEIGHT);
        assert!(!serde_json::to_string(&svc).unwrap().contains("weight"));

        let svc = Service { weight: 0, ..svc };
        let json = serde_json::to_string(&svc).unwrap();
        assert!(json.contains("\"weight\":0"));
        let restored: Service = serde_json::from_str(&json).unwrap();
        assert_eq!(restored.weight, 0);
    }

    #[test]
    fn local_target_rewrites_wildcard_v4() {
        let cfg = Config { bind: "0.0.0.0:60001".into(), ..named() };
        assert_eq!(cfg.local_target(), "127.0.0.1:60001");
    }

    #[test]
    fn local_target_rewrites_wildcard_v6() {
        let cfg = Config { bind: "[::]:60001".into(), ..named() };
        assert_eq!(cfg.local_target(), "[::1]:60001");
    }

    #[test]
    fn local_target_preserves_specific_address() {
        let cfg = Config { bind: "10.0.0.5:60001".into(), ..named() };
        assert_eq!(cfg.local_target(), "10.0.0.5:60001");
    }

    #[test]
    fn local_target_preserves_unparseable_bind() {
        let cfg = Config { bind: "myhost:60001".into(), ..named() };
        assert_eq!(cfg.local_target(), "myhost:60001");
    }

    #[test]
    fn config_save_and_load() {
        let path = std::env::temp_dir().join(format!("stouter_test_{}.json", std::process::id()));
        let path_str = path.to_str().unwrap();

        let cfg = Config {
            node_id: "host1".into(),
            dynamic_config: DynamicConfig {
                version: 5,
                routes: vec![],
                service_groups: vec![ServiceGroup {
                    name: "web".into(),
                    services: vec![Service {
                        name: "api".into(),
                        node_id: "host1".into(),
                        node_port: 3000,
                        domains: vec!["api.example.com".into(), "www.api.example.com".into()],
                        weight: 1,
                        max_connections: None,
                        protocol: crate::config::Protocol::Tcp,
                        request_timeout_ms: None,
                        health_path: None,
                        labels: Default::default(),
                        meta: [("traefik.scheme".to_string(), "h2c".to_string())].into(),
                        local_port: None,
                    }],
                }],
                ..Default::default()
            },
            ..named()
        };
        cfg.save(path_str).unwrap();
        let loaded = Config::load(path_str).unwrap();
        assert_eq!(loaded.dynamic_config.version, 5);
        assert_eq!(loaded.dynamic_config.service_groups[0].services[0].name, "api");
        assert_eq!(loaded.dynamic_config.service_groups[0].services[0].meta["traefik.scheme"], "h2c");

        let _ = std::fs::remove_file(&path);
    }

    /// A relative tlsDir is the config file's directory's, wherever the
    /// daemon runs from; saving the config keeps it relative.
    #[test]
    fn a_relative_tls_dir_is_taken_from_the_config_files_directory() {
        let dir = std::env::temp_dir().join(format!("stouter_tlsdir_{}_{}", std::process::id(), rand::random::<u64>()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("stouter.json");
        let path = path.to_str().unwrap();
        named().save(path).unwrap(); // tlsDir "tls"
        let loaded = Config::load(path).unwrap();
        assert_eq!(loaded.tls_path().unwrap(), dir.join("tls").to_str().unwrap());
        loaded.save(path).unwrap();
        assert_eq!(Config::load(path).unwrap().tls_dir.as_deref(), Some("tls"), "written as it was");
        // An absolute one is as written; a config not from a file, too.
        let elsewhere = std::env::temp_dir().join("stouter-tls");
        let absolute = Config { tls_dir: Some(elsewhere.to_str().unwrap().into()), ..loaded };
        assert_eq!(absolute.tls_path().unwrap(), elsewhere.to_str().unwrap());
        assert_eq!(named().tls_path().unwrap(), "tls");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn save_replaces_through_a_symlink_keeping_mode_and_leaving_no_temp_files() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("stouter_save_{}_{}", std::process::id(), rand::random::<u64>()));
        std::fs::create_dir_all(&dir).unwrap();
        let real = dir.join("real.json");
        let link = dir.join("stouter.json");
        Config { node_id: "before".into(), ..named() }.save(real.to_str().unwrap()).unwrap();
        std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o640)).unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();

        Config { node_id: "after".into(), ..named() }.save(link.to_str().unwrap()).unwrap();

        assert!(std::fs::symlink_metadata(&link).unwrap().file_type().is_symlink(), "link kept");
        assert_eq!(Config::load(real.to_str().unwrap()).unwrap().node_id, "after");
        assert_eq!(std::fs::metadata(&real).unwrap().permissions().mode() & 0o777, 0o640);
        let mut names: Vec<String> =
            std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
        names.sort();
        assert_eq!(names, ["real.json", "stouter.json"], "no temp file left behind");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_creates_a_missing_file() {
        let dir = std::env::temp_dir().join(format!("stouter_new_{}_{}", std::process::id(), rand::random::<u64>()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("stouter.json");
        Config { node_id: "n1".into(), ..named() }.save(path.to_str().unwrap()).unwrap();
        assert_eq!(Config::load(path.to_str().unwrap()).unwrap().node_id, "n1");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn equal_versions_resolve_to_the_same_winner_everywhere() {
        let mut a = DynamicConfig::default();
        a.upsert_service("g", instance("from-a", "n1", &[])).unwrap();
        a.changed_by = "node-a".into();
        let mut b = DynamicConfig::default();
        b.upsert_service("g", instance("from-b", "n1", &[])).unwrap();
        b.changed_by = "node-b".into();
        assert_eq!(a.version, b.version);
        // Exactly one wins, whichever a node holds first.
        assert!(b.supersedes(&a) && !a.supersedes(&b));
        assert!(!a.supersedes(&a.clone()), "identical configs never replace each other");
        // A higher version always wins.
        let mut older_b = b.clone();
        older_b.version -= 1;
        assert!(a.supersedes(&older_b));
        // The copy an older node relays (no changedBy) never beats the
        // newer node's original.
        let stripped = DynamicConfig { changed_by: String::new(), ..b.clone() };
        assert!(!stripped.supersedes(&b) && b.supersedes(&stripped));
    }

    #[test]
    fn a_service_may_not_span_two_groups() {
        let mut dc = DynamicConfig::default();
        dc.upsert_service("web", instance("api", "n1", &[])).unwrap();
        dc.upsert_service("ops", instance("api", "n2", &[])).unwrap();
        let problems = dc.problems();
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert!(problems[0].contains("both group 'web' and group 'ops'"), "{problems:?}");
    }

    #[test]
    fn changes_are_refused_only_for_problems_they_introduce() {
        let mut before = DynamicConfig::default();
        before.upsert_service("g", http_instance("api", "n1", &[])).unwrap();
        before.set_routes("api", vec![route(serde_json::json!({"service": "api", "backends": [{}]}))]).unwrap();
        assert!(before.problems().is_empty());

        // Removing the only instance of a routed service leaves routes behind.
        let mut after = before.clone();
        after.remove_service("g", "n1", "api").unwrap();
        assert!(new_problem(&before, &after).unwrap().contains("unknown service 'api'"));

        // So does making it TCP.
        let mut after = before.clone();
        after.upsert_service("g", instance("api", "n1", &[])).unwrap();
        assert!(new_problem(&before, &after).unwrap().contains("protocol: http"));

        // Claiming another service's domain.
        let mut with_domain = before.clone();
        with_domain.upsert_service("g", instance("web", "n1", &["x.example.com"])).unwrap();
        let mut after = with_domain.clone();
        after.upsert_service("g", instance("other", "n2", &["x.example.com"])).unwrap();
        assert!(new_problem(&with_domain, &after).unwrap().contains("x.example.com"));

        // A config that's already broken still accepts unrelated changes.
        let broken = after.clone();
        let mut fixed_elsewhere = broken.clone();
        fixed_elsewhere.upsert_service("g", instance("unrelated", "n3", &[])).unwrap();
        assert_eq!(new_problem(&broken, &fixed_elsewhere), None);
    }

    #[test]
    fn signed_config_requires_an_admin() {
        let cfg = Config { require_signed_config: true, ..named() };
        assert!(cfg.validate().unwrap_err().to_string().contains("adminCns"));
        let cfg = Config { admin_cns: vec!["admin".into()], ..cfg };
        cfg.validate().unwrap();
        // Off by default, and omitted from JSON unless on.
        assert!(!serde_json::to_string(&Config::default()).unwrap().contains("requireSignedConfig"));
    }

    #[test]
    fn configs_too_large_to_gossip_and_oversized_pools_are_refused() {
        let mut dc = DynamicConfig::default();
        dc.upsert_service("g", instance("api", "n1", &[])).unwrap();
        assert!(dc.problems().is_empty());
        let mut huge = dc.clone();
        huge.service_groups[0].services[0].meta.insert("blob".into(), "x".repeat(MAX_CONFIG_BYTES));
        let problem = new_problem(&dc, &huge).expect("refused");
        assert!(problem.contains("too large to gossip"), "{problem}");
        // A config already over the limit (an older node brought it in) can
        // still be changed, so it can be brought back under it.
        let mut smaller = huge.clone();
        smaller.service_groups[0].services[0].meta.insert("blob".into(), "x".repeat(MAX_CONFIG_BYTES - 10));
        assert_eq!(new_problem(&huge, &smaller), None);

        let cfg = Config { reverse_pool_size: Some(5000), ..named() };
        assert!(cfg.validate().unwrap_err().to_string().contains("reversePoolSize"));
    }
}

/// Certificate fingerprints in `revoked.certs` count however they are
/// written (with colons, in uppercase), as `tls::Revocations::set` takes
/// them.
#[cfg(test)]
mod fingerprint_spelling {
    use super::*;

    /// A fingerprint in `revoked.certs` written with colons or uppercase (a
    /// hand edit, or a config from an older version) can be lifted with
    /// `cert unrevoke`, however it is given; it was "not revoked".
    #[test]
    fn unrevoke_lifts_a_fingerprint_however_it_is_written() {
        let lower = "ab".repeat(32);
        let colons = vec!["AB"; 32].join(":");
        let mut dc = DynamicConfig { version: 1, ..Default::default() };
        dc.revoked.certs.push(colons.clone());
        let result = dc.unrevoke(&[], std::slice::from_ref(&colons));
        assert!(result.is_ok(), "unrevoke {colons}: {result:?}");
        assert!(dc.unrevoke(&[], &[lower]).is_err() || dc.revoked.certs.is_empty());
    }
}
