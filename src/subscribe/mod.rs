mod api;
mod balancer;
mod http;
mod listener;
mod proxy;

pub(crate) use proxy::tunnel_route;

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use metrics_exporter_prometheus::PrometheusHandle;
use tokio::net::TcpListener;
use tokio::sync::RwLock;
use tracing::info;

use crate::gossip;
use crate::state::{Backoff, SharedState};

/// Port and metadata for a locally proxied service.
pub(crate) struct ServiceInfo {
    pub port: u16,
    pub domains: Vec<String>,
    /// Integration metadata from the service config (e.g. `traefik.scheme`).
    pub meta: std::collections::BTreeMap<String, String>,
}

/// A service a proxy should be running for, as of the current config.
struct DesiredService {
    name: String,
    domains: Vec<String>,
    meta: std::collections::BTreeMap<String, String>,
    local_port: Option<u16>,
}

/// A running local proxy for a single service.
struct ProxyHandle {
    /// The bare service name, used as the key in `service_ports`.
    service_name: String,
    /// The configured `localPort` this proxy was started for (`None`: random).
    requested_port: Option<u16>,
    abort: tokio::task::AbortHandle,
}

/// Run the subscribe daemon.
///
/// Starts the gossip sync loop, REST API, local proxy manager, and a TCP
/// listener that accepts inbound connections.
pub async fn run_subscribe(state: Arc<SharedState>, metrics_handle: PrometheusHandle) -> Result<()> {
    state.spawn_essential("gossip", gossip::run_sync_loop(state.clone()));
    state.spawn_essential("the membership log", gossip::run_member_log(state.clone()));
    state.spawn_essential("the config poll", gossip::run_config_poll_loop(state.clone()));
    if matches!(state.config.mode, crate::config::Mode::NodeSubscribe) {
        state.spawn_essential("health checks", crate::health::run_health_checks(state.clone()));
    }

    let service_ports: Arc<RwLock<HashMap<String, ServiceInfo>>> =
        Arc::new(RwLock::new(HashMap::new()));

    let api_ports = service_ports.clone();
    let api_state = state.clone();
    let api_port = state.config.api_port();
    tokio::spawn(async move {
        if let Err(e) = api::run_api(api_ports, api_state, metrics_handle, api_port).await {
            tracing::error!("REST API server exited: {e}");
        }
    });

    let http_proxies = http::HttpProxies::new(state.clone());
    state.spawn_essential("the proxy manager", manage_proxies(state.clone(), service_ports, http_proxies.clone()));
    if let Some(addr) = state.config.http_listen.clone() {
        let (state, proxies) = (state.clone(), http_proxies.clone());
        tokio::spawn(async move {
            if let Err(e) = listener::run_http_listener(addr, state, proxies).await {
                tracing::error!("HTTP listener exited: {e:#}");
            }
        });
    }
    state.spawn_essential("the tunnel pool", fill_tunnel_pool(state.clone()));
    state.spawn_essential("mux sessions", maintain_mux_sessions(state.clone()));

    if state.config.outbound_only {
        info!(
            "Subscribe daemon running in outbound-only mode (NAT'd), node_id={}",
            state.config.node_id
        );
        // Reverse connections are how tunnels reach a NAT'd node's services.
        // A plain subscriber hosts none, so it holds none: it would
        // otherwise keep `reversePoolSize` idle connections at each relay
        // for nothing.
        if matches!(state.config.mode, crate::config::Mode::NodeSubscribe) {
            crate::node::reverse::run_reverse_pool_loop(state).await;
        } else {
            state.shutdown.cancelled().await;
        }
    } else {
        let listener = TcpListener::bind(&state.config.bind)
            .await
            .with_context(|| format!("bind gossip listener to {}", state.config.bind))?;

        info!("Subscribe daemon listening on {}", state.config.bind);
        crate::node::serve_mesh(listener, state, "subscribe listener").await;
    }

    Ok(())
}

/// Background task that reconciles running proxies with the current set of
/// known services.
///
/// Every 2 seconds it computes the desired set of services from
/// `state.dynamic_config` and `state.known_nodes`, starts proxies for new
/// services, and aborts proxies for services that have disappeared. Each
/// proxy handles all nodes for its service via round-robin routing.
async fn manage_proxies(
    state: Arc<SharedState>,
    service_ports: Arc<RwLock<HashMap<String, ServiceInfo>>>,
    http_proxies: Arc<http::HttpProxies>,
) {
    let mut proxies: HashMap<String, ProxyHandle> = HashMap::new();
    // Last start error per service key, so a port stuck in use is reported
    // once rather than on every pass.
    let mut start_errors: HashMap<String, String> = HashMap::new();
    // Last localPort conflict per service key, likewise reported once.
    let mut port_conflicts: HashMap<String, String> = HashMap::new();
    let mut interval = tokio::time::interval(Duration::from_secs(2));
    // Known node ids as of the previous pass, to notice nodes leaving.
    let mut prev_nodes: HashSet<String> = HashSet::new();
    // The relay each NAT'd node's tunnels went through as of the previous
    // pass (NAT'd node id -> relay id), to notice relays leaving.
    let mut prev_relays: HashMap<String, String> = HashMap::new();
    // Service keys skipped because their name is taken by another group,
    // so each conflict is reported once.
    let mut name_conflicts: HashSet<String> = HashSet::new();
    // Services skipped because their policy doesn't let this node reach
    // them, so each is reported once.
    let mut policy_skipped: HashSet<String> = HashSet::new();

    loop {
        tokio::select! {
            _ = interval.tick() => {}
            _ = state.shutdown.cancelled() => break,
        }

        // Snapshot current desired state.
        let dc = crate::config::DynamicConfig::clone(&state.config_now.load());
        let nodes = state.known_nodes.load_full();

        // A node that left may still be draining, and our idle HTTP
        // keep-alive connections to it look like open tunnels to it: close
        // them, so its drain doesn't wait out the pool's idle timeout. The
        // same for NAT'd nodes whose tunnels now go another way (see
        // [`nodes_to_unpool`]); the pools are keyed by service, so they
        // would never be closed otherwise.
        let relays_now: HashMap<String, String> = nodes
            .values()
            .filter(|node| node.addr.is_empty())
            .filter_map(|node| Some((node.id.clone(), proxy::tunnel_route(node, &state)?.1?)))
            .collect();
        let unpool = nodes_to_unpool(&prev_nodes, &prev_relays, &nodes, &relays_now);
        if !unpool.is_empty() {
            let index = state.service_index.load();
            let hosted: HashSet<&str> =
                index.keys().filter(|(node, _)| unpool.contains(node.as_str())).map(|(_, svc)| svc.as_str()).collect();
            http_proxies.reset_pools(|name| hosted.contains(name));
        }
        prev_nodes = nodes.keys().cloned().collect();
        prev_relays = relays_now;

        // Build the desired set: "group/service" keys where at least one
        // node is reachable, with what proxy setup and the REST API need.
        let mut desired: HashMap<String, DesiredService> = HashMap::new();
        let mut seen_svc_keys: HashSet<String> = HashSet::new();
        // Service name -> the first group (in config order) proxying it. A
        // proxy, the REST API and httpListen know a service by name only.
        let mut name_owner: HashMap<String, String> = HashMap::new();
        for group in &dc.service_groups {
            for svc in &group.services {
                // In nodeSubscribe mode, services this node owns are already running
                // locally — tunneling to self would be a pointless double-hop.
                if matches!(state.config.mode, crate::config::Mode::NodeSubscribe)
                    && svc.node_id == state.config.node_id
                {
                    continue;
                }
                if let Some(filter) = &state.config.subscribe_filter {
                    if !filter.is_empty() && !filter.allows(&group.name, &svc.name) {
                        continue;
                    }
                }
                // One this node may not reach (see `crate::authz`): no
                // proxy, so local callers are refused at once rather than
                // cut off by the node hosting it.
                if !crate::authz::may_reach(&state, &svc.name, &state.config.node_id) {
                    if policy_skipped.insert(svc.name.clone()) {
                        tracing::info!("not proxying '{}': its policy doesn't let this node reach it", svc.name);
                    }
                    continue;
                }
                policy_skipped.remove(&svc.name);
                let key = format!("{}/{}", group.name, svc.name);
                match name_owner.get(&svc.name) {
                    Some(owner) if *owner != group.name => {
                        if name_conflicts.insert(key.clone()) {
                            tracing::warn!(
                                "service name '{}' is in groups '{owner}' and '{}'; proxying the one in '{owner}' (first in the config)",
                                svc.name, group.name
                            );
                        }
                        continue;
                    }
                    Some(_) => {}
                    None => {
                        name_owner.insert(svc.name.clone(), group.name.clone());
                    }
                }
                if nodes.contains_key(&svc.node_id) && seen_svc_keys.insert(key.clone()) {
                    let local_port = match dc.local_port_for(&svc.name) {
                        Ok(port) => {
                            port_conflicts.remove(&key);
                            port
                        }
                        Err(e) => {
                            if port_conflicts.insert(key.clone(), e.clone()).as_ref() != Some(&e) {
                                tracing::warn!("{e}; using a random port for {key}");
                            }
                            None
                        }
                    };
                    desired.insert(
                        key,
                        DesiredService {
                            name: svc.name.clone(),
                            domains: svc.domains.clone(),
                            meta: svc.meta.clone(),
                            local_port,
                        },
                    );
                }
            }
        }

        // A proxy whose task ended on its own (it shouldn't: it waits out
        // accept errors) is forgotten here, so it is started again below
        // rather than left advertised on a port nothing listens on.
        let ended: Vec<String> =
            proxies.iter().filter(|(_, handle)| handle.abort.is_finished()).map(|(key, _)| key.clone()).collect();
        for key in ended {
            if let Some(handle) = proxies.remove(&key) {
                service_ports.write().await.remove(&handle.service_name);
                tracing::warn!("proxy for {key} stopped; starting it again");
            }
        }

        // Abort proxies for services that are no longer desired, or whose
        // configured localPort changed (a listener can't move ports).
        let removed: Vec<String> = proxies
            .iter()
            .filter(|(key, handle)| {
                desired.get(*key).is_none_or(|d| d.local_port != handle.requested_port)
            })
            .map(|(key, _)| key.clone())
            .collect();

        for key in removed {
            if let Some(handle) = proxies.remove(&key) {
                handle.abort.abort();
                service_ports.write().await.remove(&handle.service_name);
                info!("Stopped proxy for {key}");
            }
        }

        let configured: HashSet<&str> =
            dc.service_groups.iter().flat_map(|g| &g.services).map(|s| s.name.as_str()).collect();
        http_proxies.retain(|name| configured.contains(name));

        // Start proxies for newly desired services.
        for (key, DesiredService { name: svc_name, domains: svc_domains, meta: svc_meta, local_port: requested_port }) in desired {
            if let Some(handle) = proxies.get(&key) {
                // Keep the API's view current when a running service's
                // domains or meta change, without restarting its proxy.
                let mut ports = service_ports.write().await;
                if let Some(info) = ports.get_mut(&handle.service_name) {
                    info.domains = svc_domains;
                    info.meta = svc_meta;
                }
                continue;
            }

            // The API can only serve one port per bare service name. If another
            // proxy already owns this name, skip to avoid inconsistency.
            {
                let ports = service_ports.read().await;
                if ports.contains_key(&svc_name) {
                    tracing::warn!(
                        "service name '{}' already proxied, skipping {key}",
                        svc_name
                    );
                    continue;
                }
            }

            let (port_tx, port_rx) = tokio::sync::oneshot::channel();
            let join_handle = tokio::spawn(proxy::run_proxy(
                svc_name.clone(),
                state.clone(),
                http_proxies.clone(),
                requested_port,
                port_tx,
            ));
            let abort = join_handle.abort_handle();

            match port_rx.await {
                Ok(Ok(local_port)) => {
                    start_errors.remove(&key);
                    service_ports.write().await.insert(svc_name.clone(), ServiceInfo { port: local_port, domains: svc_domains, meta: svc_meta });
                    proxies.insert(key.clone(), ProxyHandle { service_name: svc_name, requested_port, abort });
                    info!("Started proxy for {key} on 127.0.0.1:{local_port}");
                }
                Ok(Err(e)) => {
                    abort.abort();
                    // Retried every pass; reported once per distinct error.
                    if start_errors.insert(key.clone(), e.clone()).as_ref() != Some(&e) {
                        tracing::warn!("Proxy for {key} failed to start: {e}; retrying");
                    }
                }
                Err(_) => {
                    abort.abort();
                    tracing::warn!("Proxy for {key} failed to start");
                }
            }
        }
    }
}

/// Ids of the nodes hosting a service this daemon proxies (by name, as a
/// proxy routes: see `proxy::service_backends`), other than itself.
fn proxied_nodes(
    dc: &crate::config::DynamicConfig,
    config: &crate::config::Config,
    may_reach: impl Fn(&str) -> bool,
) -> HashSet<String> {
    let filter = config.subscribe_filter.as_ref().filter(|f| !f.is_empty());
    let services = || dc.service_groups.iter().flat_map(|g| g.services.iter().map(move |s| (g, s)));
    let names: HashSet<&str> = services()
        .filter(|(g, s)| filter.is_none_or(|f| f.allows(&g.name, &s.name)))
        // Not one its policy keeps this node from: there is no proxy for it.
        .filter(|(_, s)| may_reach(&s.name))
        .map(|(_, s)| s.name.as_str())
        .collect();
    services()
        .filter(|(_, s)| names.contains(s.name.as_str()) && s.node_id != config.node_id)
        .map(|(_, s)| s.node_id.clone())
        .collect()
}

/// The nodes whose services' idle HTTP keep-alive connections should be
/// closed, given the known nodes and the relay each NAT'd node's tunnels go
/// through (NAT'd node id -> relay id), as of the previous pass and now:
/// nodes that left, NAT'd nodes behind a relay that left, and NAT'd nodes
/// whose tunnels now go through another relay (the one before stopped
/// answering, say). A pooled connection through a relay that vanished
/// would hold each request sent on it until TCP gave up.
fn nodes_to_unpool(
    prev_nodes: &HashSet<String>,
    prev_relays: &HashMap<String, String>,
    nodes: &HashMap<String, std::sync::Arc<crate::config::NodeInfo>>,
    relays_now: &HashMap<String, String>,
) -> HashSet<String> {
    let gone: HashSet<&str> = prev_nodes.iter().map(String::as_str).filter(|id| !nodes.contains_key(*id)).collect();
    let rerouted = prev_relays
        .iter()
        .filter(|(natd, relay)| gone.contains(relay.as_str()) || relays_now.get(*natd).is_some_and(|now| now != *relay))
        .map(|(natd, _)| natd.as_str());
    gone.iter().copied().chain(rerouted).map(str::to_string).collect()
}

/// Where this daemon's tunnels go: the connect address (see
/// `proxy::tunnel_route`) of each node hosting a service it proxies,
/// without duplicates, as several NAT'd nodes can share a relay. Only these
/// get warm connections and mux sessions, so a subscriber's idle
/// connections grow with what it proxies, not with the cluster.
async fn tunnel_addrs(state: &SharedState) -> HashSet<String> {
    let wanted = proxied_nodes(&state.config_now.load(), &state.config, |service| {
        crate::authz::may_reach(state, service, &state.config.node_id)
    });
    let known = state.known_nodes.load();
    wanted
        .iter()
        .filter_map(|id| known.get(id))
        .filter_map(|node| proxy::tunnel_route(node, state))
        .map(|(addr, _)| addr)
        .collect()
}

/// Background task that maintains warm TCP connections to the nodes this
/// daemon's tunnels go to (see [`tunnel_addrs`]).
///
/// These pre-established connections eliminate TCP handshake latency on
/// the proxy hot path. Each address is refilled on its own, one connection
/// at a time: a slow address (one that times out) doesn't hold up the
/// others. One that can't be reached is retried with exponential backoff,
/// rather than as fast as the loop spins.
async fn fill_tunnel_pool(state: Arc<SharedState>) {
    /// Target number of warm connections per node address.
    const POOL_TARGET: usize = 8;
    let mut backoff = Backoff::new(Duration::from_secs(1), Duration::from_secs(60));
    let mut attempts = futures::stream::FuturesUnordered::new();
    let mut connecting: HashSet<String> = HashSet::new();

    loop {
        let known = tunnel_addrs(&state).await;
        backoff.retain(|addr| known.contains(addr));
        // Tunnels no longer go there (the service moved, the node left, or
        // its relay changed): close what is warm for them.
        let dropped = state.tunnel_pool.retain_keys(|addr| known.contains(addr));
        if dropped > 0 {
            tracing::debug!("closed {dropped} warm connection(s) no tunnel needs");
        }
        let now = tokio::time::Instant::now();
        for addr in known {
            if !connecting.contains(&addr) && state.tunnel_pool.count(&addr) < POOL_TARGET && backoff.ready(&addr, now) {
                connecting.insert(addr.clone());
                let state = state.clone();
                attempts.push(async move {
                    let result = state.connect_mesh(&addr, state.node_at(&addr).as_deref()).await;
                    (addr, result)
                });
            }
        }

        // The next attempt to finish (then refill that address again at
        // once), or a second's wait to look again.
        tokio::select! {
            Some((addr, result)) = futures::StreamExt::next(&mut attempts), if !attempts.is_empty() => {
                connecting.remove(&addr);
                match result {
                    Ok(stream) => {
                        backoff.succeeded(&addr);
                        state.tunnel_pool.push(addr, stream);
                    }
                    Err(e) => {
                        let wait = backoff.failed(&addr, tokio::time::Instant::now());
                        tracing::debug!("warm connection to {addr} failed, retrying in {}s: {e:#}", wait.as_secs());
                    }
                }
            }
            _ = tokio::time::sleep(Duration::from_secs(1)) => {}
            _ = state.shutdown.cancelled() => break,
        }
    }
}
/// Background task that maintains yamux multiplexed sessions to the nodes
/// this daemon's tunnels go to (see [`tunnel_addrs`]).
///
/// Looks every 5 seconds (and whenever a session attempt finishes) for nodes
/// without a live mux session and starts establishing one, each on its own
/// so a slow address doesn't hold up the others, with backoff for ones that
/// keep failing. Ended sessions are dropped by `MuxPool::contains` and the
/// pool sweeper, so they are replaced within a round.
async fn maintain_mux_sessions(state: Arc<SharedState>) {
    let mut backoff = Backoff::new(Duration::from_secs(5), Duration::from_secs(60));
    let mut attempts = futures::stream::FuturesUnordered::new();
    let mut connecting: HashSet<String> = HashSet::new();
    loop {
        let known = tunnel_addrs(&state).await;
        backoff.retain(|addr| known.contains(addr));
        let dropped = state.mux_pool.retain(|addr| known.contains(addr));
        if dropped > 0 {
            info!("closing {dropped} mux session(s) no tunnel needs");
        }
        let now = tokio::time::Instant::now();
        for addr in known {
            if !connecting.contains(&addr) && !state.mux_pool.contains(&addr) && backoff.ready(&addr, now) {
                connecting.insert(addr.clone());
                let state = state.clone();
                attempts.push(async move {
                    let result = crate::mux::establish_mux_session(&addr, &state).await;
                    (addr, result)
                });
            }
        }

        tokio::select! {
            Some((addr, result)) = futures::StreamExt::next(&mut attempts), if !attempts.is_empty() => {
                connecting.remove(&addr);
                match result {
                    Ok(handle) => {
                        info!("mux session established to {addr}");
                        backoff.succeeded(&addr);
                        state.mux_pool.insert(addr, handle);
                    }
                    Err(e) => {
                        let wait = backoff.failed(&addr, tokio::time::Instant::now());
                        tracing::debug!("failed to establish mux to {addr}, retrying in {}s: {e:#}", wait.as_secs());
                    }
                }
            }
            _ = tokio::time::sleep(Duration::from_secs(5)) => {}
            _ = state.shutdown.cancelled() => break,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Config, DynamicConfig, SubscribeFilter};

    fn dc() -> DynamicConfig {
        serde_json::from_value(serde_json::json!({
            "version": 1,
            "serviceGroups": [
                {"name": "web", "services": [
                    {"name": "api", "nodeId": "a", "nodePort": 1},
                    {"name": "api", "nodeId": "b", "nodePort": 1},
                    {"name": "ui", "nodeId": "c", "nodePort": 1},
                ]},
                {"name": "batch", "services": [
                    {"name": "jobs", "nodeId": "d", "nodePort": 1},
                    {"name": "api", "nodeId": "e", "nodePort": 1},
                    {"name": "own", "nodeId": "me", "nodePort": 1},
                ]},
            ],
        }))
        .unwrap()
    }

    fn sorted(ids: HashSet<String>) -> Vec<String> {
        let mut ids: Vec<String> = ids.into_iter().collect();
        ids.sort();
        ids
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_slow_address_doesnt_hold_up_warm_connections_to_others() {
        use crate::state::test_support::{tls_state, tls_state_with};
        let dir = std::env::temp_dir().join(format!("stouter_fill_{}_{}", std::process::id(), rand::random::<u64>()));
        // "good" answers handshakes; "slow" takes connections and says nothing.
        let good = tls_state(&dir, "good");
        let good_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let good_addr = good_listener.local_addr().unwrap().to_string();
        tokio::spawn(async move {
            let mut held = Vec::new();
            loop {
                let (tcp, _) = good_listener.accept().await.unwrap();
                if let Ok(mesh) = good.tls_accept(tcp).await {
                    held.push(mesh);
                }
            }
        });
        let slow_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let slow_addr = slow_listener.local_addr().unwrap().to_string();
        tokio::spawn(async move {
            let mut held = Vec::new();
            loop {
                held.push(slow_listener.accept().await.unwrap().0);
            }
        });

        let cfg = Config {
            node_id: "sub".into(),
            mode: crate::config::Mode::Subscribe,
            dynamic_config: serde_json::from_value(serde_json::json!({"version": 1, "serviceGroups": [{"name": "g", "services": [
                {"name": "a", "nodeId": "good", "nodePort": 1},
                {"name": "b", "nodeId": "slow", "nodePort": 1},
            ]}]}))
            .unwrap(),
            ..Config::default()
        };
        let sub = tls_state_with(&dir, cfg, String::new());
        sub.update_known_nodes(|kn| {
            for (id, addr) in [("good", &good_addr), ("slow", &slow_addr)] {
                kn.insert(id.into(), crate::config::NodeInfo { id: id.into(), addr: addr.clone(), ..Default::default() });
            }
        })
        .await;
        tokio::spawn(fill_tunnel_pool(sub.clone()));
        // Well inside the 10s a handshake to "slow" waits before giving up.
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert_eq!(sub.tunnel_pool.count(&good_addr), 8);
        assert_eq!(sub.tunnel_pool.count(&slow_addr), 0);
        sub.shutdown.cancel();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn warm_connections_go_only_to_nodes_hosting_proxied_services() {
        let all = Config { node_id: "me".into(), ..Config::default() };
        // No filter: every service's nodes, but never ourselves.
        assert_eq!(sorted(proxied_nodes(&dc(), &all, |_| true)), ["a", "b", "c", "d", "e"]);

        // A filter limits them to what it lets through; a proxy routes by
        // service name, so that's "api" in any group (e is in "batch").
        let filtered = Config {
            subscribe_filter: Some(SubscribeFilter { services: vec!["api".into()], ..Default::default() }),
            ..all.clone()
        };
        assert_eq!(sorted(proxied_nodes(&dc(), &filtered, |_| true)), ["a", "b", "e"]);

        let by_group = Config {
            subscribe_filter: Some(SubscribeFilter { service_groups: vec!["batch".into()], ..Default::default() }),
            ..all.clone()
        };
        assert_eq!(sorted(proxied_nodes(&dc(), &by_group, |_| true)), ["a", "b", "d", "e"]);

        // Nor to nodes hosting only services its policy keeps this node
        // from (c hosts only "ui"): it has no proxy for them.
        assert_eq!(sorted(proxied_nodes(&dc(), &all, |service| service != "ui")), ["a", "b", "d", "e"]);
    }
    #[test]
    fn keep_alives_are_closed_to_nodes_that_left_or_now_go_another_way() {
        let ids = |list: &[&str]| -> HashSet<String> { list.iter().map(|s| s.to_string()).collect() };
        let map = |pairs: &[(&str, &str)]| -> HashMap<String, String> {
            pairs.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect()
        };
        let known = |list: &[&str]| -> HashMap<String, std::sync::Arc<crate::config::NodeInfo>> {
            list.iter().map(|id| (id.to_string(), std::sync::Arc::new(crate::config::NodeInfo { id: id.to_string(), ..Default::default() }))).collect()
        };
        let before = ids(&["a", "r1", "r2", "x", "y"]);
        let relays_before = map(&[("x", "r1"), ("y", "r2")]);

        // Nothing changed.
        let none = nodes_to_unpool(&before, &relays_before, &known(&["a", "r1", "r2", "x", "y"]), &relays_before);
        assert!(none.is_empty());
        // a left; so did r2, which y went through (y now has no route).
        let left = nodes_to_unpool(&before, &relays_before, &known(&["r1", "x", "y"]), &map(&[("x", "r1")]));
        assert_eq!(left, ids(&["a", "r2", "y"]));
        // r1 stopped answering (still known, not live): x's tunnels moved to r2.
        let moved = nodes_to_unpool(&before, &relays_before, &known(&["a", "r1", "r2", "x", "y"]), &map(&[("x", "r2"), ("y", "r2")]));
        assert_eq!(moved, ids(&["x"]));
    }
}
