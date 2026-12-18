//! HTTP/1.1-aware proxying for services with `protocol: http`.
//!
//! Each request is balanced, timed and logged on its own, and travels over a
//! pooled keep-alive connection to the chosen node. Pooled connections run
//! over ordinary tunnels, so hosting nodes need no HTTP awareness. See
//! `docs/http-proxy.md` for the design and the semantics below.

use std::collections::BTreeMap;
use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::{Duration, Instant, SystemTime};

use bytes::Bytes;
use http::header::{self, HeaderMap, HeaderName, HeaderValue};
use http::{Method, Request, Response, StatusCode, Uri, Version};
use http_body_util::combinators::BoxBody;
use http_body_util::{BodyExt, Full};
use hyper::body::{Body, Incoming};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::client::legacy::connect::{Connected, Connection};
use hyper_util::client::legacy::Client;
use hyper_util::rt::{TokioExecutor, TokioIo};
use tokio::net::TcpStream;
use tracing::{debug, info, warn};

use super::balancer::{Balancer, Pick};
use super::proxy::{
    establish_tunnel, establish_tunnel_within, note_tunnel_failure, own_node, prefer_healthy, service_backends, Tunnel, MAX_TUNNEL_ATTEMPTS,
};
use crate::config::{labels_match, Route};
use crate::telemetry::{Attributes, SpanEvent, SpanKind, SpanRecord};
use crate::state::SharedState;

pub(super) type ProxyBody = BoxBody<Bytes, hyper::Error>;

/// A request body as sent upstream: the client's, read with
/// [`REQUEST_BODY_IDLE_TIMEOUT`] (see [`IdleBody`]).
type UpstreamBody = BoxBody<Bytes, BoxError>;

/// How long an idle pooled upstream connection is kept.
const POOL_IDLE_TIMEOUT: Duration = Duration::from_secs(60);

/// Response header naming why the proxy itself answered.
const ERROR_HEADER: &str = "x-stouter-error";

/// Per-service HTTP proxy state, shared by all of the service's connections.
pub(super) struct HttpProxy {
    service_name: String,
    state: Arc<SharedState>,
    balancer: Arc<Balancer>,
    /// Swapped for a fresh one (with an empty connection pool) when a node
    /// hosting the service leaves; see [`HttpProxy::reset_pool`].
    client: arc_swap::ArcSwap<Client<TunnelConnector, UpstreamBody>>,
    retry_budget: RetryBudget,
}

/// The per-service HTTP proxies of this daemon, created on first use and
/// shared by the per-service ports and the `httpListen` dispatcher.
pub(super) struct HttpProxies {
    state: Arc<SharedState>,
    map: std::sync::Mutex<std::collections::HashMap<String, Arc<HttpProxy>>>,
}

impl HttpProxies {
    pub fn new(state: Arc<SharedState>) -> Arc<Self> {
        Arc::new(Self { state, map: Default::default() })
    }

    /// The proxy for `service_name`, creating it (with a fresh balancer) if
    /// this is the first use.
    pub fn get(&self, service_name: &str) -> Arc<HttpProxy> {
        let mut map = self.map.lock().unwrap();
        map.entry(service_name.to_string())
            .or_insert_with(|| {
                HttpProxy::new(service_name.to_string(), self.state.clone(), Arc::new(Balancer::new()))
            })
            .clone()
    }

    /// Drop proxies for services no longer in the config.
    pub fn retain(&self, keep: impl Fn(&str) -> bool) {
        self.map.lock().unwrap().retain(|name, _| keep(name));
    }

    /// Close idle upstream connections of the services `affected` picks
    /// (see [`HttpProxy::reset_pool`]).
    pub fn reset_pools(&self, affected: impl Fn(&str) -> bool) {
        for (name, proxy) in self.map.lock().unwrap().iter() {
            if affected(name) {
                proxy.reset_pool();
            }
        }
    }
}

impl HttpProxy {
    /// The balancer this service's requests and connections are picked by.
    pub fn balancer(&self) -> Arc<Balancer> {
        self.balancer.clone()
    }

    pub fn new(service_name: String, state: Arc<SharedState>, balancer: Arc<Balancer>) -> Arc<Self> {
        let client = arc_swap::ArcSwap::from_pointee(build_client(&service_name, &state));
        Arc::new(Self { service_name, state, balancer, client, retry_budget: RetryBudget::new() })
    }

    /// Close the idle keep-alive connections this proxy holds to its
    /// service's nodes, by switching to a fresh client with an empty pool.
    /// Requests in progress finish on their connections, which then close
    /// rather than return to the old pool.
    ///
    /// Used when a node leaves: to that node a pooled keep-alive connection
    /// is an open tunnel like any other, so it would hold up the node's
    /// drain until the pool's idle timeout. (The other nodes' connections
    /// are just reopened on the next request.)
    pub fn reset_pool(&self) {
        self.client.store(Arc::new(build_client(&self.service_name, &self.state)));
    }

    /// Serve HTTP/1.1 on one accepted client connection. The connection
    /// counts as in-flight for a drain from this call (made at accept) until
    /// the returned future finishes.
    pub fn serve_connection(self: Arc<Self>, client: TcpStream) -> impl Future<Output = ()> + Send + 'static {
        let in_flight = self.state.in_flight.track();
        let shutdown = self.state.shutdown.clone();
        let service = service_fn(move |req| {
            let proxy = self.clone();
            async move { Ok::<_, std::convert::Infallible>(proxy.handle(req).await) }
        });
        async move {
            let _in_flight = in_flight;
            if let Err(e) = serve_http1(client, service, &shutdown).await {
                debug!("HTTP connection error: {e}");
            }
        }
    }

    pub(super) async fn handle(&self, mut req: Request<Incoming>) -> Response<ProxyBody> {
        let start = Instant::now();
        let start_wall = SystemTime::now();
        let method = req.method().clone();
        let path = req.uri().path().to_string();

        // An incoming trace keeps its sampling decision; a new one is sampled
        // at the configured ratio (always, when nothing is exported).
        let tracer = self.state.tracer.get();
        let incoming = TraceContext::from_headers(req.headers());
        let trace = incoming
            .clone()
            .unwrap_or_else(|| TraceContext::new_root(tracer.is_none_or(|t| t.sample_new_trace())));
        let upstream_trace = trace.child();

        let upgrade = is_upgrade(req.headers());
        let client_upgrade = upgrade.then(|| hyper::upgrade::on(&mut req));

        let (mut parts, body) = req.into_parts();
        strip_hop_by_hop(&mut parts.headers, upgrade);
        set_upstream_host(&parts.uri, &mut parts.headers, &self.service_name);
        parts.headers.insert(
            HeaderName::from_static("traceparent"),
            HeaderValue::from_str(&upstream_trace.to_header()).expect("traceparent is ASCII"),
        );
        let path_and_query = parts
            .uri
            .path_and_query()
            .map(|pq| pq.as_str().to_string())
            .unwrap_or_else(|| "/".to_string());

        let routes = self.state.routes.load();
        let routed = select_route(
            routes.get(&self.service_name).map(Vec::as_slice).unwrap_or_default(),
            &method,
            &path,
            &parts.headers,
        );
        let route_label = routed.as_ref().map_or_else(|| "default".to_string(), |r| r.label.clone());

        self.retry_budget.deposit();
        let mut log = AttemptLog::default();

        let outcome = match RequestBody::prepare(body).await {
            Err(e) if body_stalled(e.as_ref()) => {
                log.last_err = Some(e.to_string());
                Outcome::Error(StatusCode::REQUEST_TIMEOUT, "request_body_timeout")
            }
            Err(e) => {
                log.last_err = Some(e.to_string());
                Outcome::Error(StatusCode::BAD_REQUEST, "bad_request_body")
            }
            Ok(body) => {
                let subset = routed.as_ref().map(|r| &r.labels);
                self.attempt(&parts, &path_and_query, body, subset, &mut log)
                    .await
            }
        };

        let mut proxy_error: Option<&'static str> = None;
        let (response, node) = match outcome {
            Outcome::Response { mut resp, slot, node_id } => {
                if resp.status() == StatusCode::SWITCHING_PROTOCOLS {
                    if let Some(client_upgrade) = client_upgrade {
                        let backend_upgrade = hyper::upgrade::on(&mut resp);
                        // The HTTP connection ends at the upgrade; the
                        // upgraded stream is in-flight work of its own.
                        let in_flight = self.state.in_flight.track();
                        tokio::spawn(async move {
                            let _in_flight = in_flight;
                            let _slot = slot;
                            match tokio::try_join!(client_upgrade, backend_upgrade) {
                                Ok((client_io, backend_io)) => {
                                    let _ = crate::io::proxy_bidirectional(
                                        TokioIo::new(client_io),
                                        TokioIo::new(backend_io),
                                    )
                                    .await;
                                }
                                Err(e) => debug!("upgrade failed: {e}"),
                            }
                        });
                    }
                    (resp.map(|b| b.boxed()), Some(node_id))
                } else {
                    strip_hop_by_hop(resp.headers_mut(), false);
                    // Hold the connection slot until the body is fully sent.
                    let resp = resp.map(move |b| {
                        b.map_frame(move |frame| {
                            let _ = &slot;
                            frame
                        })
                        .boxed()
                    });
                    (resp, Some(node_id))
                }
            }
            Outcome::Kept { mut resp, node_id } => {
                strip_hop_by_hop(resp.headers_mut(), false);
                (resp, Some(node_id))
            }
            Outcome::Error(status, reason) => {
                if let Some(e) = &log.last_err {
                    debug!("{} {} for {}: {reason}: {e}", status.as_u16(), path, self.service_name);
                }
                proxy_error = Some(reason);
                let mut resp = error_response(status, reason);
                if status == StatusCode::REQUEST_TIMEOUT {
                    // The rest of the body may never come: don't wait for it.
                    resp.headers_mut().insert(header::CONNECTION, HeaderValue::from_static("close"));
                }
                (resp, log.tried.last().cloned())
            }
        };

        let status = response.status().as_u16();
        let elapsed = start.elapsed();
        metrics::counter!(
            "stouter_http_requests_total",
            "service" => self.service_name.clone(),
            "method" => method_label(&method),
            "code" => format!("{}xx", status / 100),
            "route" => route_label.clone()
        )
        .increment(1);
        metrics::histogram!("stouter_http_request_duration_seconds", "service" => self.service_name.clone())
            .record(elapsed.as_secs_f64());
        info!(
            target: "stouter::access",
            service = %self.service_name,
            method = %method,
            path = %path,
            route = %route_label,
            status,
            node = node.as_deref().unwrap_or("-"),
            attempts = log.tried.len(),
            duration_ms = elapsed.as_millis() as u64,
            trace_id = %trace.trace_id,
            "request"
        );

        if let Some(tracer) = tracer.filter(|_| trace.is_sampled()) {
            let mut attributes: Attributes = vec![
                ("http.request.method", method.as_str().into()),
                ("url.path", path.clone().into()),
                ("url.scheme", "http".into()),
                ("network.protocol.version", "1.1".into()),
                ("http.response.status_code", i64::from(status).into()),
                ("stouter.service", self.service_name.clone().into()),
                ("stouter.route", route_label.clone().into()),
                ("stouter.attempts", (log.tried.len() as i64).into()),
            ];
            if let Some(node) = &node {
                attributes.push(("server.address", node.clone().into()));
            }
            // Client spans treat 4xx as errors too (OTel HTTP conventions).
            let error_type = proxy_error.map(str::to_string).or_else(|| (status >= 400).then(|| status.to_string()));
            if let Some(error_type) = &error_type {
                attributes.push(("error.type", error_type.clone().into()));
            }
            tracer.record(SpanRecord {
                trace_id: trace.trace_id.clone(),
                // The id sent upstream in `traceparent`, so the backend's
                // server span is this span's child.
                span_id: upstream_trace.span_id.clone(),
                parent_span_id: incoming.map(|t| t.span_id),
                name: format!("{} {}", method, self.service_name),
                kind: SpanKind::Client,
                start: start_wall,
                end: start_wall + elapsed,
                attributes,
                events: log.events,
                error: error_type,
            });
        }

        response
    }
}

impl HttpProxy {
    /// Send the request to up to [`MAX_TUNNEL_ATTEMPTS`] distinct nodes.
    ///
    /// Moves to another node when a connection can't be established (the
    /// request was never sent), or, for idempotent methods and within the
    /// retry budget, when a node answers 502/503/504. Only replayable bodies
    /// can be re-sent.
    async fn attempt(
        &self,
        parts: &http::request::Parts,
        path_and_query: &str,
        mut body: RequestBody,
        subset: Option<&BTreeMap<String, String>>,
        log: &mut AttemptLog,
    ) -> Outcome {
        // One this node may not reach (see `crate::authz`) is refused here,
        // at once: every hosting node would refuse it, each charged a
        // tunnel failure (and ejected) for it. The shared listener
        // (`httpListen`) has a proxy for every http service, and a
        // service's own port keeps serving until the next reconcile.
        if !crate::authz::may_reach(&self.state, &self.service_name, &self.state.config.node_id) {
            return Outcome::Error(StatusCode::FORBIDDEN, "denied_by_policy");
        }
        let all = service_backends(&self.service_name, &self.state);
        self.balancer.retain_nodes(&all);
        // A matched route narrows the candidates to its label subset; health
        // filtering then fails open within that subset, not across it.
        let candidates: Vec<_> = match subset {
            Some(labels) => all.into_iter().filter(|b| labels_match(&b.labels, labels)).collect(),
            None => all,
        };
        if candidates.is_empty() && subset.is_some() {
            return Outcome::Error(StatusCode::SERVICE_UNAVAILABLE, "no_route_backend");
        }
        let backends = prefer_healthy(candidates, &self.service_name, &self.state);
        let max_attempts = backends.len().min(MAX_TUNNEL_ATTEMPTS);
        // A retryable status from an earlier node, returned if no later
        // attempt does better.
        let mut fallback: Option<Outcome> = None;
        // Whether a connection closed under the request has been retried on
        // the same node already (see `closed_before_an_answer`).
        let mut resent_on_close = false;

        let outcome = loop {
            if log.tried.len() >= max_attempts {
                break Outcome::Error(StatusCode::BAD_GATEWAY, "no_backend_reachable");
            }
            let (idx, slot) = match self.balancer.pick(&backends, &log.tried, Instant::now()) {
                Pick::Chosen { index, slot } => (index, slot),
                Pick::AllTried => break Outcome::Error(StatusCode::BAD_GATEWAY, "no_backend_reachable"),
                Pick::AtCapacity if log.tried.is_empty() => {
                    break Outcome::Error(StatusCode::SERVICE_UNAVAILABLE, "circuit_open")
                }
                Pick::AtCapacity => break Outcome::Error(StatusCode::BAD_GATEWAY, "no_backend_reachable"),
            };
            let backend = &backends[idx];
            let node_id = backend.node.id.clone();
            log.tried.push(node_id.clone());

            let Some(uri) = node_uri(&node_id, path_and_query) else {
                break Outcome::Error(StatusCode::BAD_GATEWAY, "no_backend_reachable");
            };
            let Some(req_body) = body.for_attempt() else {
                break Outcome::Error(StatusCode::BAD_GATEWAY, "no_backend_reachable");
            };
            let mut upstream = Request::new(req_body);
            *upstream.method_mut() = parts.method.clone();
            *upstream.uri_mut() = uri;
            *upstream.version_mut() = Version::HTTP_11;
            *upstream.headers_mut() = parts.headers.clone();

            let sent = self.client.load().request(upstream);
            let result = match backend.request_timeout {
                // From when the tunnel is up: setting one up that takes
                // longer fails as a connect error (below), which charges
                // the node and moves on to another, where a timeout here
                // would answer 504 and leave the node to be picked again.
                Some(limit) => {
                    let setup = Arc::new(TunnelSetup::new(limit));
                    match answer_within(limit, &setup, TUNNEL_SETUP.scope(setup.clone(), sent)).await {
                        Some(r) => r,
                        None => break Outcome::Error(StatusCode::GATEWAY_TIMEOUT, "timeout"),
                    }
                }
                None => sent.await,
            };

            match result {
                Ok(resp) => {
                    self.balancer.record_success(&node_id);
                    let status = resp.status();
                    let outcome = Outcome::Response { resp, slot, node_id };
                    if !is_retryable_status(status)
                        || !is_idempotent(&parts.method)
                        || !body.is_replayable()
                        || log.tried.len() >= max_attempts
                    {
                        break outcome;
                    }
                    if !self.retry_budget.try_withdraw() {
                        metrics::counter!("stouter_http_retry_budget_exhausted_total", "service" => self.service_name.clone()).increment(1);
                        break outcome;
                    }
                    metrics::counter!("stouter_http_retries_total", "service" => self.service_name.clone(), "reason" => "status").increment(1);
                    debug!("{} from node {} for {}; retrying on another node", status.as_u16(), log.tried.last().unwrap(), self.service_name);
                    log.events.push(SpanEvent {
                        time: SystemTime::now(),
                        name: "attempt_failed",
                        attributes: vec![
                            ("stouter.node", log.tried.last().unwrap().clone().into()),
                            ("http.response.status_code", i64::from(status.as_u16()).into()),
                        ],
                    });
                    let Outcome::Response { resp, slot, node_id } = outcome else { unreachable!() };
                    fallback = Some(keep_as_fallback(resp, slot, node_id).await);
                }
                Err(e) if e.is_connect() => {
                    debug!("connect to node {node_id} for {} failed: {e:?}", self.service_name);
                    note_tunnel_failure(&self.balancer, &self.service_name, &node_id, &e);
                    log.events.push(SpanEvent {
                        time: SystemTime::now(),
                        name: "attempt_failed",
                        attributes: vec![
                            ("stouter.node", node_id.clone().into()),
                            ("error.type", "connect_failed".into()),
                        ],
                    });
                    log.last_err = Some(e.to_string());
                    if !body.is_replayable() {
                        break Outcome::Error(StatusCode::BAD_GATEWAY, "no_backend_reachable");
                    }
                    // The request never left, so this retry doesn't spend budget.
                    metrics::counter!("stouter_http_retries_total", "service" => self.service_name.clone(), "reason" => "connect").increment(1);
                }
                Err(e) if body_stalled(&e) => {
                    // The client's (streamed) body stopped coming: not the node's doing.
                    log.last_err = Some(e.to_string());
                    break Outcome::Error(StatusCode::REQUEST_TIMEOUT, "request_body_timeout");
                }
                Err(e) => {
                    debug!("request to node {node_id} for {} failed: {e:?}", self.service_name);
                    log.last_err = Some(e.to_string());
                    // The connection closed before any answer, most often a
                    // pooled one the backend closed as idle just as the
                    // request went out. An idempotent request is sent again
                    // (within the retry budget, as it may have arrived):
                    // once more to any node, this one included (on a new
                    // connection), then on to others.
                    let resend = closed_before_an_answer(&e)
                        && is_idempotent(&parts.method)
                        && body.is_replayable()
                        && (!resent_on_close || log.tried.len() < max_attempts)
                        && self.retry_budget.try_withdraw();
                    if !resend {
                        break Outcome::Error(StatusCode::BAD_GATEWAY, "upstream_error");
                    }
                    if !resent_on_close {
                        resent_on_close = true;
                        log.tried.pop();
                    }
                    log.events.push(SpanEvent {
                        time: SystemTime::now(),
                        name: "attempt_failed",
                        attributes: vec![
                            ("stouter.node", node_id.clone().into()),
                            ("error.type", "connection_closed".into()),
                        ],
                    });
                    metrics::counter!("stouter_http_retries_total", "service" => self.service_name.clone(), "reason" => "closed").increment(1);
                }
            }
        };

        // A real backend answer beats a proxy-generated error.
        match (outcome, fallback) {
            (Outcome::Error(..), Some(fallback)) => fallback,
            (outcome, _) => outcome,
        }
    }
}

tokio::task_local! {
    /// The tunnel setup for the request being sent (see [`TunnelSetup`]):
    /// the client calls its connector from within the request's future.
    static TUNNEL_SETUP: Arc<TunnelSetup>;
}

/// A request's `requestTimeoutMs`, as its connector sees it: setting up a
/// tunnel for the request may take that long, and the time to answer is
/// counted from when it is up.
struct TunnelSetup {
    limit: Duration,
    /// A tunnel is being set up for the request.
    setting_up: std::sync::atomic::AtomicBool,
    /// Signalled when that ends, up or failed.
    done: tokio::sync::Notify,
}

impl TunnelSetup {
    fn new(limit: Duration) -> Self {
        Self { limit, setting_up: false.into(), done: tokio::sync::Notify::new() }
    }

    fn setting_up(&self) -> bool {
        self.setting_up.load(std::sync::atomic::Ordering::Acquire)
    }

    fn set_setting_up(&self, now: bool) {
        self.setting_up.store(now, std::sync::atomic::Ordering::Release);
        if !now {
            self.done.notify_one();
        }
    }
}

/// `setting_up` (a tunnel being set up for the request `setup` belongs to)
/// to completion, with `setup` saying so while the request waits for it.
/// The client may give the request a pooled connection that came free
/// meanwhile, and finish this setup in a task of its own, for the pool:
/// polled outside the request (where [`TUNNEL_SETUP`] isn't set), it lets
/// go of the request at once, so its answer is timed from then, not
/// extended by a setup it no longer waits for.
async fn for_request<F: Future>(setup: &TunnelSetup, setting_up: F) -> F::Output {
    /// Lets go of the request once: when the setup ends, moves out of the
    /// request's task, or is dropped unfinished.
    struct Release<'a>(Option<&'a TunnelSetup>);
    impl Release<'_> {
        fn now(&mut self) {
            if let Some(setup) = self.0.take() {
                setup.set_setting_up(false);
            }
        }
    }
    impl Drop for Release<'_> {
        fn drop(&mut self) {
            self.now();
        }
    }
    tokio::pin!(setting_up);
    let mut release = Release(Some(setup));
    let result = std::future::poll_fn(|cx| {
        if TUNNEL_SETUP.try_with(|_| ()).is_err() {
            release.now();
        }
        setting_up.as_mut().poll(cx)
    })
    .await;
    release.now();
    result
}

/// `sent`'s result, or `None` if the answer takes longer than `limit`
/// counted from when the request's tunnel is up (or from the start, on a
/// pooled connection). While a tunnel is being set up the connector's own
/// limit applies, so a setup that hangs fails as a connect error.
async fn answer_within<F: Future>(limit: Duration, setup: &TunnelSetup, sent: F) -> Option<F::Output> {
    tokio::pin!(sent);
    let mut deadline = tokio::time::Instant::now() + limit;
    loop {
        tokio::select! {
            biased;
            result = &mut sent => return Some(result),
            () = setup.done.notified() => deadline = tokio::time::Instant::now() + limit,
            () = tokio::time::sleep_until(deadline) => {
                if !setup.setting_up() {
                    return None;
                }
                deadline = tokio::time::Instant::now() + limit;
            }
        }
    }
}

/// A pooled HTTP/1.1 client whose connections are tunnels to `service_name`.
fn build_client(service_name: &str, state: &Arc<SharedState>) -> Client<TunnelConnector, UpstreamBody> {
    build_client_with(service_name, state, POOL_IDLE_TIMEOUT)
}

/// [`build_client`], with connections closed after `idle` unused.
fn build_client_with(service_name: &str, state: &Arc<SharedState>, idle: Duration) -> Client<TunnelConnector, UpstreamBody> {
    let connector = TunnelConnector {
        service_name: service_name.to_string(),
        state: state.clone(),
    };
    Client::builder(TokioExecutor::new())
        .pool_idle_timeout(idle)
        // Without a timer the pool only notices an idle connection expired
        // when it is next taken: idle tunnels (and the node's connections
        // to its backend behind them) lingered until something else closed
        // them, holding up a node's drain.
        .pool_timer(hyper_util::rt::TokioTimer::new())
        // The URI authority is a synthetic per-node pool key; the
        // client's own Host header is forwarded instead.
        .set_host(false)
        .build(connector)
}

/// Serve HTTP/1.1 (with upgrades) on an accepted client connection until it
/// closes. Once `shutdown` fires, the connection finishes the request it is
/// on and then closes; an idle keep-alive connection closes at once.
/// Longest a client may take to send a request's headers, the first or the
/// next on a kept-alive connection; past it the connection is closed.
pub(super) const HEADER_READ_TIMEOUT: Duration = Duration::from_secs(30);

/// Most connections one HTTP port (a service's own, or `httpListen`) holds
/// open at once; one past it is closed at once. With
/// [`HEADER_READ_TIMEOUT`], what idle or trickling clients can hold.
pub(super) const MAX_HTTP_CONNECTIONS: usize = 4096;

/// The connections an HTTP port holds open, up to a cap.
pub(super) struct ConnectionCap {
    open: Arc<tokio::sync::Semaphore>,
    max: usize,
    what: String,
    warned_at: std::sync::Mutex<Option<Instant>>,
}

impl ConnectionCap {
    pub(super) fn new(max: usize, what: impl Into<String>) -> Self {
        ConnectionCap { open: Arc::new(tokio::sync::Semaphore::new(max)), max, what: what.into(), warned_at: Default::default() }
    }

    /// A place for one more connection, held until dropped; `None` at the
    /// cap (warned of at most once a minute).
    pub(super) fn admit(&self) -> Option<tokio::sync::OwnedSemaphorePermit> {
        let admitted = self.open.clone().try_acquire_owned().ok();
        if admitted.is_none() {
            let mut warned_at = self.warned_at.lock().unwrap();
            if warned_at.is_none_or(|at| at.elapsed() >= Duration::from_secs(60)) {
                *warned_at = Some(Instant::now());
                warn!("{}: {} HTTP connections open; closing new ones until some end", self.what, self.max);
            }
        }
        admitted
    }
}

pub(super) async fn serve_http1<S>(
    client: TcpStream,
    service: S,
    shutdown: &tokio_util::sync::CancellationToken,
) -> Result<(), hyper::Error>
where
    S: hyper::service::HttpService<Incoming, ResBody = ProxyBody>,
    S::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
{
    // hyper keeps a header-read timeout only with a timer: without one, a
    // client that never finishes its request headers (or sends nothing)
    // would hold its connection, task and drain entry for ever.
    let conn = http1::Builder::new()
        .timer(hyper_util::rt::TokioTimer::new())
        .header_read_timeout(HEADER_READ_TIMEOUT)
        .serve_connection(TokioIo::new(client), service)
        .with_upgrades();
    tokio::pin!(conn);
    tokio::select! {
        result = conn.as_mut() => result,
        _ = shutdown.cancelled() => {
            conn.as_mut().graceful_shutdown();
            conn.await
        }
    }
}

/// The outcome of route selection for one request.
#[derive(Debug, PartialEq)]
struct RoutedTo {
    /// Route name (or position) for logs and metrics.
    label: String,
    /// Labels an instance must carry to serve the request.
    labels: BTreeMap<String, String>,
}

/// The `Host` the upstream request carries. A request in absolute form (sent
/// through `HTTP_PROXY` to `httpListen`) names its target in the URL, and a
/// proxy forwards that, whatever `Host` the client sent (RFC 9112 §3.2.2);
/// one with no `Host` at all gets the service's name.
fn set_upstream_host(uri: &Uri, headers: &mut HeaderMap, service_name: &str) {
    let target = uri.authority().map(|authority| match authority.port() {
        // Without any `user@` the URL may carry.
        Some(port) => format!("{}:{port}", authority.host()),
        None => authority.host().to_string(),
    });
    match target.and_then(|t| HeaderValue::from_str(&t).ok()) {
        Some(host) => {
            headers.insert(header::HOST, host);
        }
        None if !headers.contains_key(header::HOST) => {
            if let Ok(host) = HeaderValue::from_str(service_name) {
                headers.insert(header::HOST, host);
            }
        }
        None => {}
    }
}

/// Find the first route matching the request and pick one of its backend
/// subsets by weight. `None` means no route matched: use every instance.
fn select_route(routes: &[Route], method: &Method, path: &str, headers: &HeaderMap) -> Option<RoutedTo> {
    let (index, route) = routes.iter().enumerate().find(|(_, r)| {
        r.matches
            .matches(method.as_str(), path, |name| headers.get(name).and_then(|v| v.to_str().ok()))
    })?;
    let total: u64 = route.backends.iter().map(|b| u64::from(b.weight)).sum();
    // Validation guarantees a non-zero total; fall back to the first subset.
    let mut ticket = if total == 0 { 0 } else { rand::random_range(0..total) };
    let backend = route
        .backends
        .iter()
        .find(|b| {
            let w = u64::from(b.weight);
            if ticket < w {
                true
            } else {
                ticket -= w;
                false
            }
        })
        .or(route.backends.first())?;
    Some(RoutedTo { label: route.label(index), labels: backend.labels.clone() })
}

/// Request bodies up to this size (with a declared length) are buffered so
/// the request can be re-sent to another node.
const MAX_BUFFERED_BODY: u64 = 64 * 1024;

/// Longest a client may go without sending any of a request body it has
/// begun (buffered or streamed): past it the request is answered 408 (or,
/// streamed, fails upstream) and the connection closed. Without it, a
/// client that stopped partway held its connection, its place under
/// [`MAX_HTTP_CONNECTIONS`] and a drain entry for ever.
pub(super) const REQUEST_BODY_IDLE_TIMEOUT: Duration = HEADER_READ_TIMEOUT;

/// A client's request body that fails with [`BodyStalled`] when nothing of
/// it arrives for `idle`.
struct IdleBody<B = Incoming> {
    inner: B,
    idle: Duration,
    timer: Pin<Box<tokio::time::Sleep>>,
}

/// A request body stopped coming (see [`IdleBody`]).
#[derive(Debug)]
struct BodyStalled;

impl std::fmt::Display for BodyStalled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "the client sent none of the request body for {}s", REQUEST_BODY_IDLE_TIMEOUT.as_secs())
    }
}

impl std::error::Error for BodyStalled {}

impl<B> IdleBody<B> {
    fn new(inner: B, idle: Duration) -> Self {
        IdleBody { inner, idle, timer: Box::pin(tokio::time::sleep(idle)) }
    }
}

impl<B> Body for IdleBody<B>
where
    B: Body<Data = Bytes> + Unpin,
    B::Error: Into<BoxError>,
{
    type Data = Bytes;
    type Error = BoxError;

    fn poll_frame(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Result<hyper::body::Frame<Bytes>, BoxError>>> {
        let this = &mut *self;
        match Pin::new(&mut this.inner).poll_frame(cx) {
            Poll::Ready(frame) => {
                let next = tokio::time::Instant::now() + this.idle;
                this.timer.as_mut().reset(next);
                Poll::Ready(frame.map(|frame| frame.map_err(Into::into)))
            }
            Poll::Pending => match this.timer.as_mut().poll(cx) {
                Poll::Ready(()) => Poll::Ready(Some(Err(BodyStalled.into()))),
                Poll::Pending => Poll::Pending,
            },
        }
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> hyper::body::SizeHint {
        self.inner.size_hint()
    }
}

/// Whether `e`, or what caused it, is [`BodyStalled`].
fn body_stalled(e: &(dyn std::error::Error + 'static)) -> bool {
    let mut source = Some(e);
    while let Some(err) = source {
        if err.is::<BodyStalled>() {
            return true;
        }
        source = err.source();
    }
    false
}

/// A request body, buffered if it is small enough to be re-sent.
enum RequestBody {
    /// Fully buffered (possibly empty); can be sent any number of times.
    Replayable(Bytes),
    /// Streamed from the client; can be sent once.
    Stream(Option<IdleBody>),
}

impl RequestBody {
    async fn prepare(body: Incoming) -> Result<Self, BoxError> {
        if body.is_end_stream() {
            return Ok(Self::Replayable(Bytes::new()));
        }
        let body = IdleBody::new(body, REQUEST_BODY_IDLE_TIMEOUT);
        if body.size_hint().upper().is_some_and(|n| n <= MAX_BUFFERED_BODY) {
            return Ok(Self::Replayable(body.collect().await?.to_bytes()));
        }
        Ok(Self::Stream(Some(body)))
    }

    fn is_replayable(&self) -> bool {
        matches!(self, Self::Replayable(_))
    }

    /// The body to send on the next attempt, or `None` if a streamed body
    /// has already been used.
    fn for_attempt(&mut self) -> Option<UpstreamBody> {
        match self {
            Self::Replayable(bytes) => {
                Some(Full::new(bytes.clone()).map_err(|never| match never {}).boxed())
            }
            Self::Stream(body) => body.take().map(|b| b.boxed()),
        }
    }
}

/// Statuses that mean "this node couldn't serve it, another might".
fn is_retryable_status(status: StatusCode) -> bool {
    matches!(
        status,
        StatusCode::BAD_GATEWAY | StatusCode::SERVICE_UNAVAILABLE | StatusCode::GATEWAY_TIMEOUT
    )
}

/// Whether `e` says the connection closed (or was reset) before the backend
/// answered anything: a request on it may be sent again, if idempotent.
fn closed_before_an_answer(e: &hyper_util::client::legacy::Error) -> bool {
    let mut source: Option<&(dyn std::error::Error + 'static)> = std::error::Error::source(e);
    while let Some(err) = source {
        if let Some(hyper_err) = err.downcast_ref::<hyper::Error>() {
            if hyper_err.is_incomplete_message() {
                return true;
            }
        }
        if let Some(io_err) = err.downcast_ref::<io::Error>() {
            if matches!(
                io_err.kind(),
                io::ErrorKind::ConnectionReset | io::ErrorKind::ConnectionAborted | io::ErrorKind::BrokenPipe | io::ErrorKind::UnexpectedEof
            ) {
                return true;
            }
        }
        source = err.source();
    }
    false
}

/// Methods that are safe to send twice (RFC 9110 §9.2.2).
fn is_idempotent(method: &Method) -> bool {
    matches!(
        *method,
        Method::GET | Method::HEAD | Method::OPTIONS | Method::PUT | Method::DELETE | Method::TRACE
    )
}

/// Fraction of a retry each request earns.
const RETRY_BUDGET_RATIO: f64 = 0.2;

/// Most retries that can be banked; the budget starts full so a quiet
/// service can still retry its first failures.
const RETRY_BUDGET_MAX: f64 = 20.0;

/// Caps status-driven retries at about [`RETRY_BUDGET_RATIO`] of request
/// volume (plus a burst of [`RETRY_BUDGET_MAX`]), so retries can't multiply
/// load on a backend that is already failing.
struct RetryBudget {
    tokens: std::sync::Mutex<f64>,
}

impl RetryBudget {
    fn new() -> Self {
        Self { tokens: std::sync::Mutex::new(RETRY_BUDGET_MAX) }
    }

    /// Credit one request.
    fn deposit(&self) {
        let mut t = self.tokens.lock().unwrap();
        *t = (*t + RETRY_BUDGET_RATIO).min(RETRY_BUDGET_MAX);
    }

    /// Spend one retry, if the budget allows.
    fn try_withdraw(&self) -> bool {
        let mut t = self.tokens.lock().unwrap();
        if *t >= 1.0 {
            *t -= 1.0;
            true
        } else {
            false
        }
    }
}

/// What happened across a request's attempts, for errors, logs and spans.
#[derive(Default)]
struct AttemptLog {
    /// Node ids tried, in order.
    tried: Vec<String>,
    /// The most recent failure, for debug logging.
    last_err: Option<String>,
    /// One `attempt_failed` event per failed attempt.
    events: Vec<SpanEvent>,
}

enum Outcome {
    Response {
        resp: Response<Incoming>,
        slot: super::balancer::Slot,
        node_id: String,
    },
    /// A node's answer read in full (see [`keep_as_fallback`]): it holds
    /// neither the node's slot nor its connection.
    Kept {
        resp: Response<ProxyBody>,
        node_id: String,
    },
    Error(StatusCode, &'static str),
}

/// Most of a retried-away answer's body kept, to return if no other node
/// does better; past it (or [`FALLBACK_BODY_WITHIN`]) the body is dropped.
const MAX_FALLBACK_BODY: usize = 64 * 1024;

/// How long a retried-away answer's body is read for.
const FALLBACK_BODY_WITHIN: Duration = Duration::from_secs(1);

/// `resp`, a retryable answer from node `node_id`, read in full to return
/// if no other node does better, so its slot (`maxConnections`) and its
/// connection are free while the request is retried elsewhere: held until
/// then, the node refused other requests (`circuit_open`) though idle.
async fn keep_as_fallback(resp: Response<Incoming>, slot: super::balancer::Slot, node_id: String) -> Outcome {
    let (mut parts, body) = resp.into_parts();
    let limited = http_body_util::Limited::new(body, MAX_FALLBACK_BODY);
    let body = match tokio::time::timeout(FALLBACK_BODY_WITHIN, limited.collect()).await {
        Ok(Ok(collected)) => collected.to_bytes(),
        _ => Bytes::new(),
    };
    drop(slot);
    parts.headers.remove(header::TRANSFER_ENCODING);
    parts.headers.insert(header::CONTENT_LENGTH, HeaderValue::from(body.len()));
    let resp = Response::from_parts(parts, Full::new(body).map_err(|never| match never {}).boxed());
    Outcome::Kept { resp, node_id }
}

pub(super) fn error_response(status: StatusCode, reason: &'static str) -> Response<ProxyBody> {
    let mut resp = Response::new(
        Full::new(Bytes::from(format!("{reason}\n")))
            .map_err(|never| match never {})
            .boxed(),
    );
    *resp.status_mut() = status;
    resp.headers_mut()
        .insert(ERROR_HEADER, HeaderValue::from_static(reason));
    resp.headers_mut()
        .insert(header::CONTENT_TYPE, HeaderValue::from_static("text/plain"));
    resp
}

/// Bounded label for a request method, so arbitrary methods can't blow up
/// metric cardinality.
fn method_label(method: &Method) -> &'static str {
    match *method {
        Method::GET => "GET",
        Method::POST => "POST",
        Method::PUT => "PUT",
        Method::DELETE => "DELETE",
        Method::PATCH => "PATCH",
        Method::HEAD => "HEAD",
        Method::OPTIONS => "OPTIONS",
        _ => "OTHER",
    }
}

// ---------------------------------------------------------------------------
// Headers
// ---------------------------------------------------------------------------

/// Headers that describe a single hop, never forwarded (RFC 9110 §7.6.1).
const HOP_BY_HOP: &[&str] = &[
    "connection",
    "keep-alive",
    "proxy-connection",
    "proxy-authenticate",
    "proxy-authorization",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
];

/// True if the request asks to switch protocols (e.g. WebSocket).
fn is_upgrade(headers: &HeaderMap) -> bool {
    headers.contains_key(header::UPGRADE) && connection_tokens(headers).any(|t| t == "upgrade")
}

fn connection_tokens(headers: &HeaderMap) -> impl Iterator<Item = String> + '_ {
    headers
        .get_all(header::CONNECTION)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .map(|t| t.trim().to_ascii_lowercase())
        .filter(|t| !t.is_empty())
}

/// Remove hop-by-hop headers, including any named in `Connection`. For an
/// upgrade, `Upgrade` is kept and `Connection: upgrade` re-added.
fn strip_hop_by_hop(headers: &mut HeaderMap, keep_upgrade: bool) {
    let named: Vec<String> = connection_tokens(headers).collect();
    let upgrade = headers.get(header::UPGRADE).cloned();
    for name in HOP_BY_HOP.iter().copied().map(str::to_string).chain(named) {
        headers.remove(name.as_str());
    }
    if keep_upgrade {
        if let Some(value) = upgrade {
            headers.insert(header::UPGRADE, value);
            headers.insert(header::CONNECTION, HeaderValue::from_static("upgrade"));
        }
    }
}

// ---------------------------------------------------------------------------
// W3C trace context
// ---------------------------------------------------------------------------

/// The parts of a W3C `traceparent` header the proxy carries forward.
#[derive(Debug, Clone, PartialEq, Eq)]
struct TraceContext {
    trace_id: String,
    span_id: String,
    flags: String,
}

impl TraceContext {
    /// Parse a version-00-compatible `traceparent`, or `None` if absent or
    /// invalid (in which case a new trace is started, per the spec).
    fn from_headers(headers: &HeaderMap) -> Option<Self> {
        let value = headers.get("traceparent")?.to_str().ok()?.trim();
        let mut parts = value.split('-');
        let (version, trace_id, span_id, flags) =
            (parts.next()?, parts.next()?, parts.next()?, parts.next()?);
        // Future versions may append fields; version 00 has exactly four.
        if version == "00" && parts.next().is_some() {
            return None;
        }
        let is_hex = |s: &str, len: usize| {
            s.len() == len && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        };
        let valid = is_hex(version, 2)
            && version != "ff"
            && is_hex(trace_id, 32)
            && trace_id.bytes().any(|b| b != b'0')
            && is_hex(span_id, 16)
            && span_id.bytes().any(|b| b != b'0')
            && is_hex(flags, 2);
        valid.then(|| Self {
            trace_id: trace_id.to_string(),
            span_id: span_id.to_string(),
            flags: flags.to_string(),
        })
    }

    /// Start a new trace, flagged sampled or not.
    fn new_root(sampled: bool) -> Self {
        Self {
            trace_id: random_hex(16),
            span_id: random_hex(8),
            flags: if sampled { "01" } else { "00" }.to_string(),
        }
    }

    /// The W3C `sampled` flag (bit 0 of trace-flags).
    fn is_sampled(&self) -> bool {
        u8::from_str_radix(&self.flags, 16).is_ok_and(|f| f & 1 == 1)
    }

    /// Same trace, new span id: the proxy's hop to the upstream.
    fn child(&self) -> Self {
        Self { span_id: random_hex(8), ..self.clone() }
    }

    fn to_header(&self) -> String {
        format!("00-{}-{}-{}", self.trace_id, self.span_id, self.flags)
    }
}

/// `bytes` random bytes as lowercase hex, never all zeros.
fn random_hex(bytes: usize) -> String {
    loop {
        let raw: Vec<u8> = (0..bytes).map(|_| rand::random::<u8>()).collect();
        if raw.iter().any(|&b| b != 0) {
            return raw.iter().map(|b| format!("{b:02x}")).collect();
        }
    }
}

// ---------------------------------------------------------------------------
// Upstream connections over tunnels
// ---------------------------------------------------------------------------

/// Suffix of the synthetic per-node authority used as the pool key.
const NODE_HOST_SUFFIX: &str = "stouter";

/// Upstream URI addressing `node_id`. The authority only keys the connection
/// pool (one pool per node); it is never resolved. The node id is hex-encoded
/// (split into DNS-sized labels) so any id makes a valid authority.
fn node_uri(node_id: &str, path_and_query: &str) -> Option<Uri> {
    let hex: String = node_id.bytes().map(|b| format!("{b:02x}")).collect();
    let labels: Vec<&str> = hex
        .as_bytes()
        .chunks(62)
        .map(|c| std::str::from_utf8(c).expect("hex is ASCII"))
        .collect();
    format!("http://{}.{NODE_HOST_SUFFIX}{path_and_query}", labels.join("."))
        .parse()
        .ok()
}

/// Inverse of the authority encoding in [`node_uri`].
fn node_id_from_uri(uri: &Uri) -> Option<String> {
    let host = uri.host()?.strip_suffix(NODE_HOST_SUFFIX)?.strip_suffix('.')?;
    let hex: String = host.split('.').collect();
    if !hex.len().is_multiple_of(2) {
        return None;
    }
    let bytes = (0..hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).ok())
        .collect::<Option<Vec<u8>>>()?;
    String::from_utf8(bytes).ok()
}

/// Connects the HTTP client to a node by opening a tunnel to the service.
#[derive(Clone)]
struct TunnelConnector {
    service_name: String,
    state: Arc<SharedState>,
}

type BoxError = Box<dyn std::error::Error + Send + Sync>;

impl tower_service::Service<Uri> for TunnelConnector {
    type Response = TunnelIo;
    type Error = BoxError;
    type Future = Pin<Box<dyn Future<Output = Result<TunnelIo, BoxError>> + Send>>;

    fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, uri: Uri) -> Self::Future {
        let service_name = self.service_name.clone();
        let state = self.state.clone();
        // The request this connection is made for, with its limit (none:
        // no requestTimeoutMs, or a connection made for the pool).
        let setup = TUNNEL_SETUP.try_with(Arc::clone).ok();
        if let Some(setup) = &setup {
            setup.set_setting_up(true);
        }
        Box::pin(async move {
            let node_id = node_id_from_uri(&uri).ok_or("invalid upstream node address")?;
            let node = state
                .known_nodes
                .load()
                .get(&node_id)
                .map(|n| (**n).clone())
                .or_else(|| own_node(&state).filter(|own| own.id == node_id))
                .ok_or_else(|| format!("unknown node {node_id}"))?;
            let tunnel = match &setup {
                Some(setup) => {
                    // Within the request's limit, a NAT'd node's relays
                    // share it, so a dead one still leaves time for the next.
                    let limit = setup.limit;
                    for_request(setup, establish_tunnel_within(&node, service_name, &state, limit)).await?
                }
                None => establish_tunnel(&node, service_name, &state).await?,
            };
            Ok(TunnelIo(TokioIo::new(tunnel)))
        })
    }
}

/// A tunnel adapted to hyper's I/O traits.
struct TunnelIo(TokioIo<Tunnel>);

impl hyper::rt::Read for TunnelIo {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: hyper::rt::ReadBufCursor<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().0).poll_read(cx, buf)
    }
}

impl hyper::rt::Write for TunnelIo {
    fn poll_write(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.get_mut().0).poll_write(cx, buf)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().0).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().0).poll_shutdown(cx)
    }
}

impl Connection for TunnelIo {
    fn connected(&self) -> Connected {
        Connected::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A request whose own tunnel is still being set up when a pooled
    /// connection comes free: the client sends it on that one and finishes
    /// the setup in a task of its own. The request's answer is timed from
    /// then, not stretched by a setup it no longer waits for.
    #[tokio::test(start_paused = true)]
    async fn a_request_on_a_pooled_connection_isnt_stretched_by_a_setup_it_left() {
        let limit = Duration::from_millis(100);
        let setup = Arc::new(TunnelSetup::new(limit));
        let started = tokio::time::Instant::now();
        // What the client does: race the setup against the pool, and when
        // the pool wins, finish the setup in the background.
        let request = {
            let setup = setup.clone();
            async move {
                setup.set_setting_up(true);
                let connecting = Box::pin({
                    let setup = setup.clone();
                    async move { for_request(&setup, tokio::time::sleep(Duration::from_secs(1))).await }
                });
                let checkout = tokio::time::sleep(Duration::from_millis(50));
                tokio::pin!(checkout);
                let mut connecting = connecting;
                tokio::select! {
                    () = &mut connecting => {}
                    () = &mut checkout => {
                        tokio::spawn(connecting);
                    }
                }
                // The answer, on the pooled connection, takes 300 ms.
                tokio::time::sleep(Duration::from_millis(300)).await;
            }
        };
        let answered = answer_within(limit, &setup, TUNNEL_SETUP.scope(setup.clone(), request)).await;
        assert!(answered.is_none(), "timed out");
        let took = started.elapsed();
        assert!(took < Duration::from_millis(200), "within 100 ms of getting the pooled connection: {took:?}");
    }

    /// `policy deny` (here: a policy that leaves "sub" out) reaches a
    /// subscriber's pooled HTTP keep-alive tunnel, set up before the change:
    /// the hosting node closes it. Before, it kept carrying new requests to
    /// the service (5 of 5 answered), as long as one came every 60 s.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_denied_subscriber_loses_its_pooled_tunnel() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let dir = std::env::temp_dir().join(format!("stouter_policy_pooled_{}_{}", std::process::id(), rand::random::<u64>()));
        // The service: answers every request on a connection.
        let backend = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = backend.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((mut tcp, _)) = backend.accept().await {
                tokio::spawn(async move {
                    let mut buf = vec![0; 8192];
                    let mut got = 0;
                    loop {
                        match tcp.read(&mut buf[got..]).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => got += n,
                        }
                        if buf[..got].windows(4).any(|w| w == b"\r\n\r\n") {
                            got = 0;
                            let _ = tcp.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nok").await;
                        }
                    }
                });
            }
        });
        let open: crate::config::DynamicConfig = serde_json::from_value(serde_json::json!({
            "version": 1, "serviceGroups": [{"name": "g", "services": [
                {"name": "api", "nodeId": "n", "nodePort": port, "protocol": "http"}
            ]}],
        }))
        .unwrap();
        let closed: crate::config::DynamicConfig = serde_json::from_value(serde_json::json!({
            "version": 2, "serviceGroups": [{"name": "g", "services": [
                {"name": "api", "nodeId": "n", "nodePort": port, "protocol": "http"}
            ]}],
            "policies": [{"service": "api", "allow": ["someone-else"]}],
        }))
        .unwrap();
        // The real hosting node, serving tunnels.
        let node = crate::state::test_support::tls_state_with(
            &dir,
            crate::config::Config { node_id: "n".into(), dynamic_config: open.clone(), ..Default::default() },
            String::new(),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        {
            let node = node.clone();
            tokio::spawn(async move {
                loop {
                    let (tcp, from) = listener.accept().await.unwrap();
                    let node = node.clone();
                    tokio::spawn(async move {
                        if let Ok(mesh) = node.tls_accept(tcp).await {
                            crate::gossip::dispatch_connection(mesh, from.to_string(), node).await;
                        }
                    });
                }
            });
        }
        let sub = crate::state::test_support::tls_state_with(
            &dir,
            crate::config::Config { node_id: "sub".into(), mode: crate::config::Mode::Subscribe, dynamic_config: open, ..Default::default() },
            String::new(),
        );
        sub.update_known_nodes(|kn| {
            kn.insert("n".into(), crate::config::NodeInfo { id: "n".into(), addr: addr.clone(), last_seen: Some(Instant::now()), ..Default::default() });
        })
        .await;
        let proxy = HttpProxy::new("api".into(), sub.clone(), Arc::new(Balancer::new()));
        assert_eq!(get_through(proxy.clone()).await, 200, "allowed before the policy");

        // The policy arrives on both (as by gossip).
        for state in [&node, &sub] {
            state.index_config(&closed);
            *state.dynamic_config.write().await = closed.clone();
        }
        assert!(!crate::authz::may_reach(&sub, "api", "sub"), "sub is no longer allowed");
        let fresh = HttpProxy::new("api".into(), sub.clone(), Arc::new(Balancer::new()));
        assert_ne!(get_through(fresh).await, 200, "a new tunnel is refused");
        let mut answered = 0;
        for _ in 0..5 {
            if get_through(proxy.clone()).await == 200 {
                answered += 1;
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(answered, 0, "requests from a denied subscriber still reach the service on its pooled tunnel");
    }

    /// A request for a service this subscriber's policy keeps it from (as
    /// through `httpListen`, which proxies every http service) is refused
    /// at once, with no node asked: before, each of up to 3 hosting nodes
    /// refused it, was charged a tunnel failure, and the client got 502.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_service_the_policy_denies_is_refused_without_asking_a_node() {
        let dir = std::env::temp_dir().join(format!("stouter_policy_local_{}_{}", std::process::id(), rand::random::<u64>()));
        // Three hosting "nodes", counting the connections they get.
        let asked = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut services = Vec::new();
        let mut nodes = Vec::new();
        for id in ["n1", "n2", "n3"] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap().to_string();
            let asked = asked.clone();
            tokio::spawn(async move {
                while let Ok((tcp, _)) = listener.accept().await {
                    asked.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    drop(tcp);
                }
            });
            services.push(serde_json::json!({"name": "api", "nodeId": id, "nodePort": 1, "protocol": "http"}));
            nodes.push((id, addr));
        }
        let dc: crate::config::DynamicConfig = serde_json::from_value(serde_json::json!({
            "version": 1, "serviceGroups": [{"name": "g", "services": services}],
            "policies": [{"service": "api", "allow": ["someone-else"]}],
        }))
        .unwrap();
        let sub = crate::state::test_support::tls_state_with(
            &dir,
            crate::config::Config { node_id: "sub".into(), mode: crate::config::Mode::Subscribe, dynamic_config: dc, ..Default::default() },
            String::new(),
        );
        sub.update_known_nodes(|kn| {
            for (id, addr) in &nodes {
                kn.insert((*id).into(), crate::config::NodeInfo { id: (*id).into(), addr: addr.clone(), last_seen: Some(Instant::now()), ..Default::default() });
            }
        })
        .await;
        let proxy = HttpProxy::new("api".into(), sub.clone(), Arc::new(Balancer::new()));
        assert_eq!(get_through(proxy).await, 403);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(asked.load(std::sync::atomic::Ordering::SeqCst), 0, "no hosting node asked (nor charged)");
    }

    fn headers(pairs: &[(&str, &str)]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for (k, v) in pairs {
            h.append(HeaderName::from_bytes(k.as_bytes()).unwrap(), HeaderValue::from_str(v).unwrap());
        }
        h
    }

    #[test]
    fn the_upstream_host_is_the_requests_target() {
        let host_for = |uri: &str, client_host: Option<&str>| {
            let mut h = HeaderMap::new();
            if let Some(v) = client_host {
                h.insert(header::HOST, HeaderValue::from_str(v).unwrap());
            }
            set_upstream_host(&uri.parse().unwrap(), &mut h, "web1");
            h.get(header::HOST).map(|v| v.to_str().unwrap().to_string())
        };
        // Through HTTP_PROXY: the URL's host, whatever Host says.
        assert_eq!(host_for("http://web1/x", Some("elsewhere")).as_deref(), Some("web1"));
        assert_eq!(host_for("http://user@web1:8080/x", None).as_deref(), Some("web1:8080"));
        // At the service's own port: the client's Host, or the service's name.
        assert_eq!(host_for("/x", Some("api.example.com")).as_deref(), Some("api.example.com"));
        assert_eq!(host_for("/x", None).as_deref(), Some("web1"));
    }

    #[test]
    fn node_uri_round_trips_any_node_id() {
        for id in ["n1", "host-2.example.com", "a_b", &"x".repeat(100), "ünïcode"] {
            let uri = node_uri(id, "/a/b?c=d").expect("valid uri");
            assert_eq!(uri.path_and_query().unwrap().as_str(), "/a/b?c=d");
            assert_eq!(node_id_from_uri(&uri).as_deref(), Some(id));
        }
    }

    #[test]
    fn strips_hop_by_hop_and_connection_named_headers() {
        let mut h = headers(&[
            ("connection", "keep-alive, x-secret"),
            ("keep-alive", "timeout=5"),
            ("x-secret", "1"),
            ("transfer-encoding", "chunked"),
            ("host", "api"),
            ("x-keep", "1"),
        ]);
        strip_hop_by_hop(&mut h, false);
        let mut names: Vec<&str> = h.keys().map(|k| k.as_str()).collect();
        names.sort();
        assert_eq!(names, ["host", "x-keep"]);
    }

    #[test]
    fn upgrade_requests_keep_upgrade_headers() {
        let mut h = headers(&[("connection", "Upgrade"), ("upgrade", "websocket"), ("te", "x")]);
        assert!(is_upgrade(&h));
        strip_hop_by_hop(&mut h, true);
        assert_eq!(h["upgrade"], "websocket");
        assert_eq!(h["connection"], "upgrade");
        assert!(!h.contains_key("te"));
    }

    #[test]
    fn not_an_upgrade_without_connection_token() {
        assert!(!is_upgrade(&headers(&[("upgrade", "websocket")])));
    }

    #[test]
    fn traceparent_parse_and_propagate() {
        let h = headers(&[("traceparent", "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01")]);
        let tc = TraceContext::from_headers(&h).unwrap();
        assert_eq!(tc.trace_id, "4bf92f3577b34da6a3ce929d0e0e4736");
        let child = tc.child();
        assert_eq!(child.trace_id, tc.trace_id);
        assert_eq!(child.flags, "01");
        assert_ne!(child.span_id, tc.span_id);
        let header = child.to_header();
        assert!(header.starts_with("00-4bf92f3577b34da6a3ce929d0e0e4736-"));
        assert!(header.ends_with("-01"));
        assert_eq!(header.len(), 55);
    }

    #[test]
    fn invalid_traceparent_rejected() {
        for bad in [
            "00-00000000000000000000000000000000-00f067aa0ba902b7-01",
            "00-4bf92f3577b34da6a3ce929d0e0e4736-0000000000000000-01",
            "ff-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01",
            "00-4BF92F3577B34DA6A3CE929D0E0E4736-00f067aa0ba902b7-01",
            "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01-extra",
            "00-4bf92f-00f067aa0ba902b7-01",
            "garbage",
        ] {
            let h = headers(&[("traceparent", bad)]);
            assert!(TraceContext::from_headers(&h).is_none(), "{bad}");
        }
        // A future version may carry extra fields.
        let h = headers(&[("traceparent", "01-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01-extra")]);
        assert!(TraceContext::from_headers(&h).is_some());
    }

    #[test]
    fn retry_budget_caps_retries_at_ratio_after_burst() {
        let budget = RetryBudget::new();
        // The initial burst allowance.
        let burst = (0..100).take_while(|_| budget.try_withdraw()).count();
        assert_eq!(burst, RETRY_BUDGET_MAX as usize);
        // Then about one retry per 1/RATIO requests.
        let mut retries = 0;
        for _ in 0..1000 {
            budget.deposit();
            if budget.try_withdraw() {
                retries += 1;
            }
        }
        assert!((199..=200).contains(&retries), "{retries}");
    }

    #[test]
    fn retry_budget_banks_at_most_max() {
        let budget = RetryBudget::new();
        for _ in 0..10_000 {
            budget.deposit();
        }
        let banked = (0..1000).take_while(|_| budget.try_withdraw()).count();
        assert_eq!(banked, RETRY_BUDGET_MAX as usize);
    }

    #[test]
    fn only_idempotent_methods_and_gateway_statuses_retry() {
        assert!(is_idempotent(&Method::GET));
        assert!(is_idempotent(&Method::PUT));
        assert!(!is_idempotent(&Method::POST));
        assert!(!is_idempotent(&Method::PATCH));
        assert!(is_retryable_status(StatusCode::SERVICE_UNAVAILABLE));
        assert!(!is_retryable_status(StatusCode::INTERNAL_SERVER_ERROR));
        assert!(!is_retryable_status(StatusCode::NOT_FOUND));
    }

    fn routes(json: serde_json::Value) -> Vec<Route> {
        serde_json::from_value(json).unwrap()
    }

    /// A route with nowhere to send a request (in a config from elsewhere:
    /// changes made here are checked) is left out, not a crash.
    #[test]
    fn a_route_with_no_backends_is_left_out() {
        let empty = routes(serde_json::json!([{"service": "api", "match": {"pathPrefix": "/v2"}, "backends": []}]));
        assert!(select_route(&empty, &Method::GET, "/v2/x", &HeaderMap::new()).is_none());
        let dc = crate::config::DynamicConfig { routes: empty, ..Default::default() };
        let state = SharedState::new(
            crate::config::Config { dynamic_config: dc, ..Default::default() },
            String::new(),
            tokio_util::sync::CancellationToken::new(),
            None,
        );
        assert!(state.routes.load().get("api").is_none());
    }

    #[test]
    fn first_matching_route_wins_and_unmatched_uses_default() {
        let rs = routes(serde_json::json!([
            {"name": "canary", "service": "api", "match": {"headers": {"x-canary": "true"}},
             "backends": [{"labels": {"version": "v2"}}]},
            {"name": "v2-path", "service": "api", "match": {"pathPrefix": "/v2"},
             "backends": [{"labels": {"version": "v2"}}]},
            {"name": "v1-path", "service": "api", "match": {"pathPrefix": "/v2/legacy"},
             "backends": [{"labels": {"version": "v1"}}]},
        ]));
        let get = Method::GET;
        let canary = headers(&[("x-canary", "true")]);
        assert_eq!(select_route(&rs, &get, "/x", &canary).unwrap().label, "canary");
        let none = HeaderMap::new();
        assert_eq!(select_route(&rs, &get, "/v2/legacy/a", &none).unwrap().label, "v2-path");
        assert!(select_route(&rs, &get, "/other", &none).is_none());
    }

    #[test]
    fn route_backends_split_by_weight() {
        let rs = routes(serde_json::json!([
            {"service": "api", "backends": [
                {"labels": {"version": "v1"}, "weight": 9},
                {"labels": {"version": "v2"}, "weight": 1},
                {"labels": {"version": "v3"}, "weight": 0}
            ]}
        ]));
        let mut v2 = 0;
        for _ in 0..10_000 {
            let picked = select_route(&rs, &Method::GET, "/", &HeaderMap::new()).unwrap();
            assert_eq!(picked.label, "#0");
            match picked.labels["version"].as_str() {
                "v2" => v2 += 1,
                "v1" => {}
                other => panic!("weight-0 subset {other} picked"),
            }
        }
        assert!((800..1200).contains(&v2), "{v2}");
    }

    #[test]
    fn sampled_flag_follows_trace_flags() {
        assert!(TraceContext::new_root(true).is_sampled());
        let unsampled = TraceContext::new_root(false);
        assert!(!unsampled.is_sampled());
        assert!(unsampled.to_header().ends_with("-00"));
        // Other flag bits don't affect sampling; children keep the decision.
        let tc = TraceContext { flags: "03".into(), ..unsampled.clone() };
        assert!(tc.is_sampled());
        assert!(!unsampled.child().is_sampled());
    }

    #[test]
    fn registry_shares_one_proxy_and_balancer_per_service() {
        let state = SharedState::new(
            crate::config::Config::default(),
            String::new(),
            tokio_util::sync::CancellationToken::new(),
            None,
        );
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        // The hyper client needs a runtime context to be built.
        let _guard = rt.enter();
        let proxies = HttpProxies::new(state);
        let (a, b) = (proxies.get("api"), proxies.get("api"));
        assert!(Arc::ptr_eq(&a, &b));
        assert!(Arc::ptr_eq(&a.balancer(), &b.balancer()));
        assert!(!Arc::ptr_eq(&a, &proxies.get("web")));
        proxies.retain(|name| name == "web");
        assert!(!Arc::ptr_eq(&a, &proxies.get("api")), "a dropped service gets a fresh proxy");

        // Resetting a service's pool swaps in a fresh client (empty pool)
        // for that service only.
        let (api, web) = (proxies.get("api"), proxies.get("web"));
        let (api_client, web_client) = (api.client.load_full(), web.client.load_full());
        proxies.reset_pools(|name| name == "api");
        assert!(!Arc::ptr_eq(&api_client, &api.client.load_full()));
        assert!(Arc::ptr_eq(&web_client, &web.client.load_full()));
    }

    /// A node stand-in for tunnels: it waits `setup` before its TLS
    /// handshake, takes the tunnel request, then answers each HTTP request
    /// `answer` after it arrives. Returns its address.
    async fn fake_node(dir: &std::path::Path, id: &str, setup: Duration, answer: Duration) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let node = crate::state::test_support::tls_state(dir, id);
        tokio::spawn(async move {
            loop {
                let Ok((tcp, _)) = listener.accept().await else { return };
                let node = node.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(setup).await;
                    let Ok(mut stream) = node.tls_accept(tcp).await else { return };
                    let Ok(crate::gossip::messages::Message::TunnelRequest { .. }) =
                        crate::gossip::recv_message(&mut stream).await
                    else {
                        return;
                    };
                    stream.write_all(&[0]).await.unwrap();
                    let mut buf = vec![0; 8192];
                    let mut got = 0;
                    loop {
                        match stream.read(&mut buf[got..]).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => got += n,
                        }
                        if buf[..got].windows(4).any(|w| w == b"\r\n\r\n") {
                            got = 0;
                            tokio::time::sleep(answer).await;
                            let _ = stream.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nok").await;
                        }
                    }
                });
            }
        });
        addr
    }

    /// One GET through `proxy`: the response's status.
    async fn get_through(proxy: Arc<HttpProxy>) -> u16 {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            proxy.serve_connection(tcp).await;
        });
        let mut client = tokio::net::TcpStream::connect(addr).await.unwrap();
        client.write_all(b"GET / HTTP/1.1\r\nhost: api\r\nconnection: close\r\n\r\n").await.unwrap();
        let mut response = String::new();
        client.read_to_string(&mut response).await.unwrap();
        response.get(9..12).and_then(|code| code.parse().ok()).unwrap_or(0)
    }

    /// requestTimeoutMs counts from when the tunnel is up. A tunnel whose
    /// setup takes longer is a failed connection: the node is charged and
    /// the request goes to another, rather than answering 504.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_request_timeout_starts_once_the_tunnel_is_up() {
        let dir = std::env::temp_dir().join(format!("stouter_reqtimeout_{}_{}", std::process::id(), rand::random::<u64>()));
        let ms = Duration::from_millis;
        let nodes = [
            ("hung", fake_node(&dir, "hung", Duration::from_secs(30), ms(0)).await),
            ("slow-setup", fake_node(&dir, "slow-setup", ms(200), ms(200)).await),
            ("slow-answer", fake_node(&dir, "slow-answer", ms(0), ms(600)).await),
            ("prompt", fake_node(&dir, "prompt", ms(0), ms(0)).await),
        ];
        // Each case is its own service (own pool, own balancer).
        let cases = [("a", vec!["hung"]), ("b", vec!["hung", "prompt"]), ("c", vec!["slow-setup"]), ("d", vec!["slow-answer"])];
        let services: Vec<_> = cases
            .iter()
            .flat_map(|(service, on)| on.iter().map(move |node| serde_json::json!({
                "name": service, "nodeId": node, "nodePort": 80, "protocol": "http", "requestTimeoutMs": 300,
            })))
            .collect();
        let cfg = crate::config::Config {
            node_id: "sub".into(),
            mode: crate::config::Mode::Subscribe,
            dynamic_config: serde_json::from_value(serde_json::json!({
                "version": 1, "serviceGroups": [{"name": "g", "services": services}],
            }))
            .unwrap(),
            ..Default::default()
        };
        let sub = crate::state::test_support::tls_state_with(&dir, cfg, String::new());
        sub.update_known_nodes(|kn| {
            for (id, addr) in &nodes {
                kn.insert(
                    id.to_string(),
                    crate::config::NodeInfo { id: id.to_string(), addr: addr.clone(), last_seen: Some(Instant::now()), ..Default::default() },
                );
            }
        })
        .await;
        sub.rebuild_service_index().await;
        let proxy = |service: &str| HttpProxy::new(service.into(), sub.clone(), Arc::new(Balancer::new()));

        // Setup never finishes: a connect failure (502 once no node is
        // left), not a 504, and within about the timeout.
        let started = Instant::now();
        assert_eq!(get_through(proxy("a")).await, 502);
        assert!(started.elapsed() < Duration::from_secs(2), "{:?}", started.elapsed());
        // With another node to go to, every request gets through.
        let b = proxy("b");
        for _ in 0..4 {
            assert_eq!(get_through(b.clone()).await, 200);
        }
        // 200 ms to set up and 200 ms to answer: within a 300 ms timeout.
        assert_eq!(get_through(proxy("c")).await, 200);
        // But an answer slower than the timeout still times out.
        assert_eq!(get_through(proxy("d")).await, 504);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An idle pooled connection is closed after the pool's idle timeout
    /// (1 s here), and with it the tunnel and what the node holds for it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn idle_pooled_connections_are_closed() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let dir = std::env::temp_dir().join(format!("stouter_idle_{}_{}", std::process::id(), rand::random::<u64>()));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let node = crate::state::test_support::tls_state(&dir, "n");
        let open = Arc::new(AtomicUsize::new(0));
        {
            let open = open.clone();
            tokio::spawn(async move {
                loop {
                    let Ok((tcp, _)) = listener.accept().await else { return };
                    let (node, open) = (node.clone(), open.clone());
                    tokio::spawn(async move {
                        let Ok(mut stream) = node.tls_accept(tcp).await else { return };
                        let Ok(crate::gossip::messages::Message::TunnelRequest { .. }) =
                            crate::gossip::recv_message(&mut stream).await
                        else {
                            return;
                        };
                        stream.write_all(&[0]).await.unwrap();
                        open.fetch_add(1, Ordering::SeqCst);
                        let mut buf = vec![0; 8192];
                        let mut got = 0;
                        loop {
                            match stream.read(&mut buf[got..]).await {
                                Ok(0) | Err(_) => break,
                                Ok(n) => got += n,
                            }
                            if buf[..got].windows(4).any(|w| w == b"\r\n\r\n") {
                                got = 0;
                                let _ = stream.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nok").await;
                            }
                        }
                        open.fetch_sub(1, Ordering::SeqCst);
                    });
                }
            });
        }
        let cfg = crate::config::Config {
            node_id: "sub".into(),
            mode: crate::config::Mode::Subscribe,
            dynamic_config: serde_json::from_value(serde_json::json!({
                "version": 1, "serviceGroups": [{"name": "g", "services": [
                    {"name": "api", "nodeId": "n", "nodePort": 80, "protocol": "http"}
                ]}],
            }))
            .unwrap(),
            ..Default::default()
        };
        let sub = crate::state::test_support::tls_state_with(&dir, cfg, String::new());
        sub.update_known_nodes(|kn| {
            kn.insert(
                "n".into(),
                crate::config::NodeInfo { id: "n".into(), addr: addr.clone(), last_seen: Some(Instant::now()), ..Default::default() },
            );
        })
        .await;
        sub.rebuild_service_index().await;
        let proxy = HttpProxy::new("api".into(), sub.clone(), Arc::new(Balancer::new()));
        proxy.client.store(Arc::new(build_client_with("api", &sub, Duration::from_secs(1))));
        assert_eq!(get_through(proxy.clone()).await, 200);
        assert_eq!(open.load(Ordering::SeqCst), 1, "kept for the next request");
        tokio::time::sleep(Duration::from_secs(4)).await;
        assert_eq!(open.load(Ordering::SeqCst), 0, "closed once idle");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn new_root_is_valid() {
        let tc = TraceContext::new_root(true);
        let h = headers(&[("traceparent", &tc.to_header())]);
        assert_eq!(TraceContext::from_headers(&h), Some(tc));
    }

    // -----------------------------------------------------------------------
    // Seventh review repros (data plane, HTTP proxy). Each asserts the
    // correct behaviour, so it fails while the bug is there.
    // -----------------------------------------------------------------------

    /// A node stand-in (node + backend in one) whose answers follow
    /// `script(request number on this tunnel, request number at the node)`:
    /// `Some((delay, status))` answers with a keep-alive response after
    /// `delay`; `None` drops the tunnel without answering (what a backend
    /// closing an idle keep-alive connection looks like to a request that
    /// raced it).
    type Script = Arc<dyn Fn(usize, usize) -> Option<(Duration, u16)> + Send + Sync>;

    async fn scripted_node(dir: &std::path::Path, id: &str, script: Script) -> String {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let node = crate::state::test_support::tls_state(dir, id);
        let total = Arc::new(AtomicUsize::new(0));
        tokio::spawn(async move {
            loop {
                let Ok((tcp, _)) = listener.accept().await else { return };
                crate::io::configure_stream(&tcp);
                let (node, script, total) = (node.clone(), script.clone(), total.clone());
                tokio::spawn(async move {
                    let Ok(mut stream) = node.tls_accept(tcp).await else { return };
                    let Ok(crate::gossip::messages::Message::TunnelRequest { .. }) =
                        crate::gossip::recv_message(&mut stream).await
                    else {
                        return;
                    };
                    stream.write_all(&[0]).await.unwrap();
                    let mut buf = vec![0; 8192];
                    let (mut got, mut on_conn) = (0, 0);
                    loop {
                        match stream.read(&mut buf[got..]).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => got += n,
                        }
                        if buf[..got].windows(4).any(|w| w == b"\r\n\r\n") {
                            got = 0;
                            let at_node = total.fetch_add(1, Ordering::SeqCst);
                            let Some((delay, status)) = script(on_conn, at_node) else { return };
                            on_conn += 1;
                            tokio::time::sleep(delay).await;
                            let resp = format!("HTTP/1.1 {status} X\r\ncontent-length: 2\r\n\r\nok");
                            if stream.write_all(resp.as_bytes()).await.is_err() {
                                return;
                            }
                        }
                    }
                });
            }
        });
        addr
    }

    /// A subscriber for `service` hosted on `nodes` (id, addr), each
    /// instance with `max_connections`.
    async fn subscriber_of(dir: &std::path::Path, service: &str, nodes: &[(&str, String)], max_connections: Option<u32>) -> Arc<SharedState> {
        let services: Vec<_> = nodes
            .iter()
            .map(|(id, _)| serde_json::json!({"name": service, "nodeId": id, "nodePort": 80, "protocol": "http", "maxConnections": max_connections}))
            .collect();
        let cfg = crate::config::Config {
            node_id: "sub".into(),
            mode: crate::config::Mode::Subscribe,
            dynamic_config: serde_json::from_value(serde_json::json!({
                "version": 1, "serviceGroups": [{"name": "g", "services": services}],
            }))
            .unwrap(),
            ..Default::default()
        };
        let sub = crate::state::test_support::tls_state_with(dir, cfg, String::new());
        sub.update_known_nodes(|kn| {
            for (id, addr) in nodes {
                kn.insert(
                    id.to_string(),
                    crate::config::NodeInfo { id: id.to_string(), addr: addr.clone(), last_seen: Some(Instant::now()), ..Default::default() },
                );
            }
        })
        .await;
        sub.rebuild_service_index().await;
        sub
    }

    /// An HTTP port holds at most so many connections; one past the cap is
    /// refused until one ends.
    #[test]
    fn an_http_port_holds_only_so_many_connections() {
        let cap = ConnectionCap::new(2, "test");
        let (first, second) = (cap.admit(), cap.admit());
        assert!(first.is_some() && second.is_some());
        assert!(cap.admit().is_none(), "a third connection was admitted");
        drop(first);
        assert!(cap.admit().is_some(), "a place freed wasn't taken up");
    }

    /// The HTTP ports (a service's own and `httpListen`, both through
    /// `serve_http1`) close a connection whose request headers don't arrive
    /// within HEADER_READ_TIMEOUT: a slow-loris client (request line, then a
    /// header byte every 5 s) and clients that send nothing. Without a timer
    /// on the builder hyper dropped its timeout, and they were all still
    /// connected, each holding a task and a drain entry, after 10 minutes.
    #[tokio::test(start_paused = true)]
    async fn an_http_port_disconnects_a_client_that_never_finishes_its_headers() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let state = SharedState::new(
            crate::config::Config::default(),
            String::new(),
            tokio_util::sync::CancellationToken::new(),
            None,
        );
        let proxy = HttpProxy::new("api".into(), state.clone(), Arc::new(Balancer::new()));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            // As `run_proxy` / `run_http_listener` do: one task each.
            while let Ok((tcp, _)) = listener.accept().await {
                tokio::spawn(proxy.clone().serve_connection(tcp));
            }
        });
        // 50 clients that connect and send nothing.
        let mut silent = Vec::new();
        for _ in 0..50 {
            silent.push(tokio::net::TcpStream::connect(addr).await.unwrap());
        }
        let mut loris = tokio::net::TcpStream::connect(addr).await.unwrap();
        loris.write_all(b"GET / HTTP/1.1\r\nx-a: ").await.unwrap();
        let started = tokio::time::Instant::now();
        let mut closed_after = None;
        let mut buf = [0u8; 512];
        for _ in 0..120 {
            tokio::time::sleep(Duration::from_secs(5)).await;
            let wrote = loris.write_all(b"a").await;
            let read = tokio::time::timeout(Duration::from_millis(50), loris.read(&mut buf)).await;
            // EOF, a reset, or any answer (such as 408) ends it.
            if wrote.is_err() || matches!(read, Ok(Ok(_)) | Ok(Err(_))) {
                closed_after = Some(started.elapsed());
                break;
            }
        }
        let held = state.in_flight.current();
        let mut silent_open = 0;
        for s in &mut silent {
            if tokio::time::timeout(Duration::from_millis(10), s.read(&mut buf)).await.is_err() {
                silent_open += 1;
            }
        }
        assert!(
            closed_after.is_some_and(|d| d <= Duration::from_secs(60)),
            "a client trickling its request headers is still connected after {:?} (no header-read timeout); {silent_open}/50 silent clients open, {held} connections in flight",
            started.elapsed()
        );
        assert_eq!(silent_open, 0, "clients that never sent a request are still connected after 10 min");
    }

    /// A GET on a pooled keep-alive connection that the far side closes
    /// without answering (as when a backend's keep-alive timeout races the
    /// request) is sent again, on a new connection to the only node; a POST
    /// isn't (it may have been acted on). The GET answered 502
    /// `upstream_error`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_get_on_a_pooled_connection_closed_by_the_far_side_is_sent_again() {
        let dir = std::env::temp_dir().join(format!("stouter_r7_keepalive_{}_{}", std::process::id(), rand::random::<u64>()));
        // Every tunnel answers its first request, then closes (without an
        // answer) when the next request arrives on it.
        let script: Script = Arc::new(|on_conn, _| (on_conn == 0).then_some((Duration::ZERO, 200)));
        let addr = scripted_node(&dir, "n1", script).await;
        let sub = subscriber_of(&dir, "api", &[("n1", addr)], None).await;
        let proxy = HttpProxy::new("api".into(), sub.clone(), Arc::new(Balancer::new()));
        assert_eq!(get_through(proxy.clone()).await, 200, "first request, on a new connection");
        // The connection is now pooled; the next GET is sent on it.
        let second = get_with_error(proxy.clone()).await;
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(second.0, 200, "an idempotent GET whose pooled connection was closed by the far side got {second:?} instead of a retry");

        let dir = std::env::temp_dir().join(format!("stouter_keepalive_post_{}_{}", std::process::id(), rand::random::<u64>()));
        let addr = scripted_node(&dir, "n1", Arc::new(|on_conn, _| (on_conn == 0).then_some((Duration::ZERO, 200)))).await;
        let sub = subscriber_of(&dir, "api", &[("n1", addr)], None).await;
        let proxy = HttpProxy::new("api".into(), sub.clone(), Arc::new(Balancer::new()));
        assert_eq!(request_with_error(proxy.clone(), "POST").await.0, 200);
        let second = request_with_error(proxy.clone(), "POST").await;
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(second, (502, Some("upstream_error".into())), "a POST was sent again");
    }

    /// With two nodes, `a`'s pooled connection closed under a GET and `b`
    /// healthy, the GET is answered (by either). It answered 502.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_get_on_a_closed_keepalive_is_answered_with_another_node_up() {
        let dir = std::env::temp_dir().join(format!("stouter_r7_keepalive2_{}_{}", std::process::id(), rand::random::<u64>()));
        let a = scripted_node(&dir, "a", Arc::new(|on_conn, _| (on_conn == 0).then_some((Duration::ZERO, 200)))).await;
        let b = scripted_node(&dir, "b", Arc::new(|_, _| Some((Duration::ZERO, 200)))).await;
        let sub = subscriber_of(&dir, "api", &[("a", a), ("b", b)], None).await;
        let proxy = HttpProxy::new("api".into(), sub.clone(), Arc::new(Balancer::new()));
        // Round robin: a pooled connection to `a`, then one to `b`.
        assert_eq!(get_through(proxy.clone()).await, 200);
        assert_eq!(get_through(proxy.clone()).await, 200);
        // `a`'s turn again, on its pooled connection, which closes under it.
        let third = get_with_error(proxy.clone()).await;
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(third.0, 200, "a GET whose pooled connection to a was closed, with b healthy, got {third:?}");
    }

    /// A status retry frees the first node's `maxConnections` slot (and its
    /// pooled connection) while it goes on. Nodes `a` and `b`,
    /// `maxConnections: 1` each. Request 1 gets 503 from `a` and is retried
    /// on `b`, which takes 1 s. Meanwhile `a` is idle and answers request 2;
    /// it was refused 503 `circuit_open`, `a`'s slot held by request 1's
    /// discarded 503 until its retry ended.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_status_retry_frees_the_first_nodes_slot() {
        let dir = std::env::temp_dir().join(format!("stouter_r7_slot_{}_{}", std::process::id(), rand::random::<u64>()));
        // `a`: 503 to its first request, 200 after. `b`: 200 after 1 s.
        let a = scripted_node(&dir, "a", Arc::new(|_, n| Some((Duration::ZERO, if n == 0 { 503 } else { 200 })))).await;
        let b = scripted_node(&dir, "b", Arc::new(|_, _| Some((Duration::from_secs(1), 200)))).await;
        let sub = subscriber_of(&dir, "api", &[("a", a), ("b", b)], Some(1)).await;
        let proxy = HttpProxy::new("api".into(), sub.clone(), Arc::new(Balancer::new()));
        let first = tokio::spawn(get_through(proxy.clone()));
        // Request 1 has had its 503 from `a` and is waiting on `b`.
        tokio::time::sleep(Duration::from_millis(400)).await;
        let second = get_with_error(proxy.clone()).await;
        let first = first.await.unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(first, 200, "request 1, retried on b");
        assert_eq!(second.0, 200, "request 2 found node a's slot still held by request 1's retried-away 503: {second:?}");
    }

    /// When every node answers 503, the client gets the last real answer,
    /// body and all, from the copy kept while the request was retried.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn when_every_node_fails_the_client_gets_a_real_answer_whole() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let dir = std::env::temp_dir().join(format!("stouter_fallback_{}_{}", std::process::id(), rand::random::<u64>()));
        let a = scripted_node(&dir, "a", Arc::new(|_, _| Some((Duration::ZERO, 503)))).await;
        let b = scripted_node(&dir, "b", Arc::new(|_, _| Some((Duration::ZERO, 503)))).await;
        let sub = subscriber_of(&dir, "api", &[("a", a), ("b", b)], None).await;
        let proxy = HttpProxy::new("api".into(), sub.clone(), Arc::new(Balancer::new()));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            proxy.serve_connection(tcp).await;
        });
        let mut client = tokio::net::TcpStream::connect(addr).await.unwrap();
        client.write_all(b"GET / HTTP/1.1\r\nhost: api\r\nconnection: close\r\n\r\n").await.unwrap();
        let mut response = String::new();
        client.read_to_string(&mut response).await.unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(response.starts_with("HTTP/1.1 503"), "{response}");
        assert!(response.to_ascii_lowercase().contains("content-length: 2\r\n") && response.ends_with("\r\n\r\nok"), "{response}");
    }

    /// One GET through `proxy`: the status and any `x-stouter-error`.
    async fn get_with_error(proxy: Arc<HttpProxy>) -> (u16, Option<String>) {
        request_with_error(proxy, "GET").await
    }

    /// One `method` request (no body) through `proxy`: the status and any
    /// `x-stouter-error`.
    async fn request_with_error(proxy: Arc<HttpProxy>, method: &str) -> (u16, Option<String>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            proxy.serve_connection(tcp).await;
        });
        let mut client = tokio::net::TcpStream::connect(addr).await.unwrap();
        client.write_all(format!("{method} / HTTP/1.1\r\nhost: api\r\ncontent-length: 0\r\nconnection: close\r\n\r\n").as_bytes()).await.unwrap();
        let mut response = String::new();
        client.read_to_string(&mut response).await.unwrap();
        let status = response.get(9..12).and_then(|code| code.parse().ok()).unwrap_or(0);
        let error = response
            .lines()
            .find_map(|l| l.strip_prefix("x-stouter-error: "))
            .map(str::to_string);
        (status, error)
    }

    // -----------------------------------------------------------------------
    // Eighth review repros (data plane). Each asserts the correct
    // behaviour, so it fails while the bug is there.
    // -----------------------------------------------------------------------

    /// A client that sends its request headers, declaring a small body
    /// (buffered before any node is picked), then stops sending, is answered
    /// 408 and disconnected within REQUEST_BODY_IDLE_TIMEOUT or so. Nothing
    /// timed the body (#114's timeout ends at the headers): it held its
    /// place under MAX_HTTP_CONNECTIONS, its task and a drain entry for
    /// ever, so 4096 such clients locked everyone else out of the port.
    #[tokio::test(start_paused = true)]
    async fn a_client_that_stops_sending_its_declared_body_is_disconnected() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let state = SharedState::new(
            crate::config::Config::default(),
            String::new(),
            tokio_util::sync::CancellationToken::new(),
            None,
        );
        let proxy = HttpProxy::new("api".into(), state.clone(), Arc::new(Balancer::new()));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((tcp, _)) = listener.accept().await {
                tokio::spawn(proxy.clone().serve_connection(tcp));
            }
        });
        let mut client = tokio::net::TcpStream::connect(addr).await.unwrap();
        // Headers in full, then 2 of the 10 body bytes declared, then nothing.
        client.write_all(b"POST / HTTP/1.1\r\nhost: api\r\ncontent-length: 10\r\n\r\nab").await.unwrap();
        // Checked every 5 s (paused clock): the answer, then the close.
        let started = tokio::time::Instant::now();
        let (mut response, mut buf, mut closed_after) = (Vec::new(), [0u8; 512], None);
        for _ in 0..120 {
            tokio::time::sleep(Duration::from_secs(5)).await;
            while let Ok(read) = tokio::time::timeout(Duration::from_millis(50), client.read(&mut buf)).await {
                match read {
                    Ok(n) if n > 0 => response.extend_from_slice(&buf[..n]),
                    _ => {
                        closed_after = Some(started.elapsed());
                        break;
                    }
                }
            }
            if closed_after.is_some() {
                break;
            }
        }
        let took = started.elapsed();
        assert!(
            closed_after.is_some_and(|d| d <= REQUEST_BODY_IDLE_TIMEOUT + Duration::from_secs(10)),
            "a client that stopped sending its request body is still connected after {took:?}, {} connection(s) in flight",
            state.in_flight.current()
        );
        let response = String::from_utf8_lossy(&response);
        assert!(response.starts_with("HTTP/1.1 408") && response.contains("request_body_timeout"), "{response}");
        tokio::time::sleep(Duration::from_millis(10)).await;
        assert_eq!(state.in_flight.current(), 0, "the connection is still in flight");
    }

    /// A streamed request body (chunked, or over 64 KiB) that stops coming
    /// fails after REQUEST_BODY_IDLE_TIMEOUT of silence, however long it
    /// has been flowing: it was sent on to the node with no limit at all.
    #[tokio::test(start_paused = true)]
    async fn a_request_body_that_stops_coming_fails_only_when_idle() {
        use http_body_util::StreamBody;
        let (tx, rx) = futures::channel::mpsc::unbounded::<Result<hyper::body::Frame<Bytes>, std::convert::Infallible>>();
        let body = IdleBody::new(StreamBody::new(rx), REQUEST_BODY_IDLE_TIMEOUT);
        // A frame every 20 s for 100 s: slow, but never idle long enough.
        tokio::spawn(async move {
            for _ in 0..5 {
                tx.unbounded_send(Ok(hyper::body::Frame::data(Bytes::from_static(b"x")))).unwrap();
                tokio::time::sleep(Duration::from_secs(20)).await;
            }
            // Then nothing, the sender kept open.
            tokio::time::sleep(Duration::from_secs(3600)).await;
            drop(tx);
        });
        let started = tokio::time::Instant::now();
        let err = body.collect().await.expect_err("a body that stopped coming");
        let took = started.elapsed();
        assert!(body_stalled(err.as_ref()), "{err}");
        assert!(took >= Duration::from_secs(80 + 30) && took < Duration::from_secs(80 + 31), "failed after {took:?}");
    }
}
