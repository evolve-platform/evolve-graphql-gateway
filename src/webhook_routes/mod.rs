//! The `webhook_routes` plugin: forwards webhook deliveries to the service that
//! owns them, byte for byte.
//!
//! A provider such as Contentful signs its delivery over the method, the path,
//! a set of headers and the raw body, and the receiving service checks that
//! signature itself. So a matching POST is sent upstream with its full original
//! path and query string, its headers and its body unchanged, and the upstream
//! response comes back unchanged too. GraphQL handling, persisted documents and
//! the other plugins never see these requests.

use std::sync::Arc;
use std::time::Duration;

use hive_router::{
    config::{
        log::LoggingConfig,
        telemetry::{tracing::TracingPropagationConfig, ClientIpHeaderConfig},
    },
    http::{self, header, HeaderName, Method, StatusCode},
    humantime_serde,
    ntex::{
        http::{header::HeaderValue, HeaderMap, Payload, Response},
        web::{HttpRequest, WebRequest},
    },
    plugins::{
        hooks::{
            on_http_request::{OnHttpRequestHookFuture, OnHttpRequestHookPayload},
            on_plugin_init::{OnPluginInitPayload, OnPluginInitResult},
        },
        plugin_trait::{RouterPlugin, StartHookPayload},
    },
    telemetry::{
        traces::spans::http_request::HttpServerRequestSpan, utils::RequestRoutePattern,
        HeaderExtractor, TelemetryContext,
    },
    tracing::{warn, Instrument},
};
use serde::Deserialize;
use tracing_opentelemetry::OpenTelemetrySpanExt;

#[cfg(test)]
mod tests;

/// The router's own default request body limit, which a webhook payload has no
/// reason to exceed.
const DEFAULT_MAX_BODY_SIZE: usize = 2 * 1024 * 1024;

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);

/// Connection-level headers, which describe one hop and never travel past it.
/// `host` names the gateway and `content-length` is set again from the body.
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
    "host",
    "content-length",
];

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WebhookRoutesConfig {
    /// The routes to forward; none forwards nothing.
    #[serde(default)]
    pub routes: Vec<WebhookRouteConfig>,
    /// The largest request body accepted, in bytes. A larger one gets a 413.
    #[serde(default = "default_max_body_size")]
    pub max_body_size: usize,
    /// How long the upstream has to answer before the sender gets a 504.
    #[serde(default = "default_timeout", with = "humantime_serde")]
    pub timeout: Duration,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WebhookRouteConfig {
    /// The path the deliveries arrive under, such as `/webhooks/contentful`.
    /// It matches that path and everything below it.
    pub path_prefix: String,
    /// Where they go: a scheme, host and optional port, with no path.
    pub origin: String,
}

fn default_max_body_size() -> usize {
    DEFAULT_MAX_BODY_SIZE
}

fn default_timeout() -> Duration {
    DEFAULT_TIMEOUT
}

struct Route {
    prefix: String,
    origin: String,
    /// The prefix as the `http.route` span attribute, which takes a `'static`.
    pattern: &'static str,
}

impl Route {
    fn matches(&self, path: &str) -> bool {
        path.strip_prefix(self.prefix.as_str())
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
    }
}

pub struct WebhookRoutesPlugin {
    /// Longest prefix first, so a nested route wins over its parent.
    routes: Vec<Route>,
    max_body_size: usize,
    client: reqwest::Client,
    telemetry: Arc<TelemetryContext>,
    client_ip_header: Option<ClientIpHeaderConfig>,
    /// The incoming trace headers that injecting the gateway's own span replaces.
    trace_headers: Vec<&'static str>,
}

impl RouterPlugin for WebhookRoutesPlugin {
    type Config = WebhookRoutesConfig;

    fn plugin_name() -> &'static str {
        "webhook_routes"
    }

    fn on_plugin_init(payload: OnPluginInitPayload<Self>) -> OnPluginInitResult<Self> {
        let config = payload.config()?;
        let router_config = payload.router_config();
        let plugin = Self::new(
            config,
            router_config.graphql_path(),
            &router_config.telemetry.tracing.propagation,
            &router_config.log,
            router_config
                .telemetry
                .client_identification
                .ip_header
                .clone(),
        )?;
        payload.initialize_plugin(plugin)
    }

    fn on_http_request<'req>(
        &'req self,
        payload: OnHttpRequestHookPayload<'req>,
    ) -> OnHttpRequestHookFuture<'req> {
        Box::pin(async move {
            let Some(route) = self.route_for(payload.router_http_request.path()) else {
                return payload.proceed();
            };

            let OnHttpRequestHookPayload {
                router_http_request,
                context,
                request_context,
            } = payload;
            let (request, body, ()) = router_http_request.into_parts();
            let response = self.handle(route, &request, body).await;

            OnHttpRequestHookPayload {
                router_http_request: WebRequest::from_parts(request, Payload::None, ()),
                context,
                request_context,
            }
            .end_with_response(response)
        })
    }
}

impl WebhookRoutesPlugin {
    fn new(
        config: WebhookRoutesConfig,
        graphql_path: &str,
        propagation: &TracingPropagationConfig,
        log: &LoggingConfig,
        client_ip_header: Option<ClientIpHeaderConfig>,
    ) -> Result<Self, String> {
        let client = reqwest::Client::builder()
            // A redirect is the sender's to follow or not, like any other response.
            .redirect(reqwest::redirect::Policy::none())
            .timeout(config.timeout)
            .build()
            .map_err(|error| format!("webhook HTTP client: {error}"))?;

        Ok(Self {
            routes: parse_routes(config.routes, graphql_path)?,
            max_body_size: config.max_body_size,
            client,
            telemetry: Arc::new(TelemetryContext::from_propagation_config(propagation, log)),
            client_ip_header,
            trace_headers: trace_headers(
                propagation.trace_context,
                propagation.baggage,
                propagation.b3,
                propagation.jaeger,
            ),
        })
    }

    fn route_for(&self, path: &str) -> Option<&Route> {
        self.routes.iter().find(|route| route.matches(path))
    }

    async fn handle(&self, route: &Route, request: &HttpRequest, body: Payload) -> Response {
        request
            .extensions_mut()
            .insert(RequestRoutePattern(route.pattern));
        let span = HttpServerRequestSpan::from_request(request, &self.client_ip_header);
        let _ = span.set_parent(
            self.telemetry
                .extract_context(&HeaderExtractor(request.headers())),
        );

        let response = self
            .forward(route, request, body, &span)
            .instrument(span.span.clone())
            .await;
        span.record_response(&response);
        response
    }

    async fn forward(
        &self,
        route: &Route,
        request: &HttpRequest,
        body: Payload,
        span: &HttpServerRequestSpan,
    ) -> Response {
        if request.method() != Method::POST {
            let mut response = plain(StatusCode::METHOD_NOT_ALLOWED);
            response
                .headers_mut()
                .insert(header::ALLOW, HeaderValue::from_static("POST"));
            return response;
        }

        let body = match read_body(body, request.headers(), self.max_body_size).await {
            Ok(body) => body,
            Err(BodyError::TooLarge) => return plain(StatusCode::PAYLOAD_TOO_LARGE),
            Err(BodyError::Unreadable) => return plain(StatusCode::BAD_REQUEST),
        };
        span.record_body_size(body.len());

        let mut headers = forwarded_headers(request.headers());
        let mut trace = http::HeaderMap::new();
        span.in_scope(|| self.telemetry.inject_context_into_http_headers(&mut trace));
        replace_trace_headers(&mut headers, trace, &self.trace_headers);

        let url = upstream_url(&route.origin, request.path(), request.query_string());
        let upstream = match self
            .client
            .post(url)
            .headers(headers)
            .body(body)
            .send()
            .await
        {
            Ok(upstream) => upstream,
            Err(error) => return upstream_failure(route, &error),
        };

        let status = upstream.status();
        let upstream_headers = upstream.headers().clone();
        match upstream.bytes().await {
            Ok(body) => {
                let mut response = Response::builder(status).body(body.to_vec());
                copy_response_headers(&upstream_headers, response.headers_mut());
                response
            }
            Err(error) => upstream_failure(route, &error),
        }
    }
}

fn parse_routes(
    configs: Vec<WebhookRouteConfig>,
    graphql_path: &str,
) -> Result<Vec<Route>, String> {
    let mut routes = configs
        .into_iter()
        .map(|config| parse_route(config, graphql_path))
        .collect::<Result<Vec<_>, _>>()?;
    routes.sort_by_key(|route| std::cmp::Reverse(route.prefix.len()));

    if let Some(pair) = routes
        .windows(2)
        .find(|pair| pair[0].prefix == pair[1].prefix)
    {
        return Err(format!(
            "webhook route {} is declared more than once",
            pair[0].prefix
        ));
    }
    Ok(routes)
}

fn parse_route(config: WebhookRouteConfig, graphql_path: &str) -> Result<Route, String> {
    let prefix = config.path_prefix.trim_end_matches('/').to_string();
    if !config.path_prefix.starts_with('/') || prefix.is_empty() {
        return Err(format!(
            "webhook path_prefix {:?} must start with '/' and name more than the root",
            config.path_prefix
        ));
    }
    let graphql_path = graphql_path.trim_end_matches('/');
    let overlaps =
        |outer: &str, inner: &str| inner == outer || inner.starts_with(&format!("{outer}/"));
    if overlaps(&prefix, graphql_path) || overlaps(graphql_path, &prefix) {
        return Err(format!(
            "webhook path_prefix {prefix} overlaps the GraphQL endpoint {graphql_path}"
        ));
    }

    let origin = reqwest::Url::parse(&config.origin)
        .map_err(|error| format!("webhook origin {:?}: {error}", config.origin))?;
    if !matches!(origin.scheme(), "http" | "https")
        || origin.host_str().is_none()
        || origin.path() != "/"
        || origin.query().is_some()
        || origin.fragment().is_some()
    {
        return Err(format!(
            "webhook origin {:?} must be http(s)://host[:port], with no path, query or fragment",
            config.origin
        ));
    }

    Ok(Route {
        pattern: Box::leak(prefix.clone().into_boxed_str()),
        prefix,
        origin: origin.as_str().trim_end_matches('/').to_string(),
    })
}

/// The headers each enabled propagator writes, so they can be replaced rather
/// than sent twice with conflicting parents.
fn trace_headers(trace_context: bool, baggage: bool, b3: bool, jaeger: bool) -> Vec<&'static str> {
    let mut names = Vec::new();
    if trace_context {
        names.extend(["traceparent", "tracestate"]);
    }
    if baggage {
        names.push("baggage");
    }
    if b3 {
        names.extend([
            "b3",
            "x-b3-traceid",
            "x-b3-spanid",
            "x-b3-parentspanid",
            "x-b3-sampled",
            "x-b3-flags",
        ]);
    }
    if jaeger {
        names.push("uber-trace-id");
    }
    names
}

/// Replace the sender's trace headers with the gateway's own span. Without a
/// span to report there is nothing to inject, and the sender's headers then go
/// upstream as they came, so its trace still reaches the upstream's.
fn replace_trace_headers(headers: &mut http::HeaderMap, trace: http::HeaderMap, replaced: &[&str]) {
    if trace.is_empty() {
        return;
    }
    for name in replaced {
        headers.remove(*name);
    }
    headers.extend(trace);
}

fn upstream_url(origin: &str, path: &str, query: &str) -> String {
    if query.is_empty() {
        format!("{origin}{path}")
    } else {
        format!("{origin}{path}?{query}")
    }
}

/// The request's end-to-end headers, values untouched.
///
/// `accept-encoding` is left out so the upstream answers uncompressed and the
/// router compresses the response for the sender like any other.
fn forwarded_headers(incoming: &HeaderMap) -> http::HeaderMap {
    let connection_named = connection_named(incoming.get(header::CONNECTION));
    let mut headers = http::HeaderMap::with_capacity(incoming.len());
    for (name, value) in incoming {
        if is_hop_by_hop(name, &connection_named) || name == header::ACCEPT_ENCODING {
            continue;
        }
        if let Ok(value) = http::HeaderValue::from_bytes(value.as_bytes()) {
            headers.append(name.clone(), value);
        }
    }
    headers
}

fn copy_response_headers(upstream: &http::HeaderMap, response: &mut HeaderMap) {
    let connection_named = connection_named(upstream.get(header::CONNECTION));
    for (name, value) in upstream {
        if is_hop_by_hop(name, &connection_named) {
            continue;
        }
        if let Ok(value) = HeaderValue::from_bytes(value.as_bytes()) {
            response.append(name.clone(), value);
        }
    }
}

/// The headers a `Connection` header marks as hop-by-hop for this message.
fn connection_named<V: AsRef<[u8]>>(connection: Option<V>) -> Vec<String> {
    connection
        .and_then(|value| std::str::from_utf8(value.as_ref()).ok().map(str::to_owned))
        .map(|value| {
            value
                .split(',')
                .map(|name| name.trim().to_ascii_lowercase())
                .filter(|name| !name.is_empty())
                .collect()
        })
        .unwrap_or_default()
}

fn is_hop_by_hop(name: &HeaderName, connection_named: &[String]) -> bool {
    HOP_BY_HOP.contains(&name.as_str())
        || connection_named.iter().any(|named| named == name.as_str())
}

enum BodyError {
    TooLarge,
    Unreadable,
}

async fn read_body(
    mut payload: Payload,
    headers: &HeaderMap,
    limit: usize,
) -> Result<Vec<u8>, BodyError> {
    let declared = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<usize>().ok());
    if declared.is_some_and(|length| length > limit) {
        return Err(BodyError::TooLarge);
    }

    let mut body = Vec::with_capacity(declared.unwrap_or(0));
    while let Some(chunk) = payload.recv().await {
        let chunk = chunk.map_err(|_| BodyError::Unreadable)?;
        if body.len() + chunk.len() > limit {
            return Err(BodyError::TooLarge);
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

fn upstream_failure(route: &Route, error: &reqwest::Error) -> Response {
    warn!(
        path_prefix = route.prefix.as_str(),
        origin = route.origin.as_str(),
        error = %error,
        "webhook upstream did not answer"
    );
    plain(if error.is_timeout() {
        StatusCode::GATEWAY_TIMEOUT
    } else {
        StatusCode::BAD_GATEWAY
    })
}

fn plain(status: StatusCode) -> Response {
    Response::builder(status)
        .content_type("text/plain; charset=utf-8")
        .body(status.canonical_reason().unwrap_or_default().to_string())
}
