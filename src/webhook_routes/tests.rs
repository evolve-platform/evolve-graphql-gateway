use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use hive_router::ntex::{
    self,
    util::Bytes,
    web::{self, test, App, HttpRequest as UpstreamRequest, HttpResponse},
};
use hmac::{Hmac, Mac};
use sha2::Sha256;

use super::*;

/// A delivery as the upstream received it.
#[derive(Clone, Debug)]
struct Received {
    method: String,
    path_and_query: String,
    headers: Vec<(String, Vec<u8>)>,
    body: Vec<u8>,
}

impl Received {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| std::str::from_utf8(value).unwrap())
    }
}

/// A service standing in for the subgraph a webhook belongs to. It records
/// every request and answers with the status named in `x-respond-status`.
struct Upstream {
    server: test::TestServer,
    received: Arc<Mutex<Vec<Received>>>,
}

impl Upstream {
    fn start() -> Self {
        let received = Arc::new(Mutex::new(Vec::new()));
        let recorder = received.clone();
        let server = test::server(async move |_| {
            let recorder = recorder.clone();
            App::new().default_service(web::to(move |request: UpstreamRequest, body: Bytes| {
                let recorder = recorder.clone();
                async move { record(&recorder, &request, &body) }
            }))
        });
        Self { server, received }
    }

    fn origin(&self) -> String {
        format!("http://{}", self.server.addr())
    }

    fn received(&self) -> Vec<Received> {
        self.received.lock().unwrap().clone()
    }

    fn only(&self) -> Received {
        let received = self.received();
        assert_eq!(
            received.len(),
            1,
            "expected exactly one delivery: {received:?}"
        );
        received.into_iter().next().unwrap()
    }
}

fn record(
    recorder: &Mutex<Vec<Received>>,
    request: &UpstreamRequest,
    body: &Bytes,
) -> HttpResponse {
    let received = Received {
        method: request.method().to_string(),
        path_and_query: request.uri().path_and_query().to_string(),
        headers: request
            .headers()
            .iter()
            .map(|(name, value)| (name.as_str().to_string(), value.as_bytes().to_vec()))
            .collect(),
        body: body.to_vec(),
    };

    let status = received
        .header("x-respond-status")
        .map(|status| status.parse::<u16>().unwrap())
        .unwrap_or(200);
    let verified = match received.header("x-test-secret") {
        Some(secret) => is_signed_by_contentful(secret, &received).to_string(),
        None => "unchecked".to_string(),
    };
    recorder.lock().unwrap().push(received);

    HttpResponse::builder(StatusCode::from_u16(status).unwrap())
        .content_type("application/json")
        .header("x-upstream", "yes")
        .header("x-signature-verified", verified)
        .body(format!(r#"{{"upstream":{status}}}"#))
}

/// The plugin as `on_plugin_init` builds it, with the router's default
/// telemetry: no span is reported, so trace headers pass through.
fn plugin(origin: &str) -> WebhookRoutesPlugin {
    // The router installs the TLS crypto provider at startup, before any plugin.
    static CRYPTO: std::sync::Once = std::sync::Once::new();
    CRYPTO.call_once(hive_router::init_rustls_crypto_provider);

    WebhookRoutesPlugin::new(
        WebhookRoutesConfig {
            routes: vec![
                route("/webhooks/contentful", origin),
                route("/webhooks/payments/", origin),
            ],
            max_body_size: 1024,
            timeout: Duration::from_secs(2),
        },
        "/graphql",
        &TracingPropagationConfig::default(),
        &LoggingConfig::default(),
        None,
    )
    .unwrap()
}

/// What the router's request hook does with a request: `None` when no route
/// matches and the request proceeds to the rest of the router.
async fn deliver(plugin: &WebhookRoutesPlugin, request: test::TestRequest) -> Option<Delivered> {
    let (request, body, ()) = request.to_http_parts();
    let route = plugin.route_for(request.path())?;
    let response = plugin.handle(route, &request, body).await;
    let headers = response.headers().clone();
    let status = response.status();
    let body = test::read_body(response).await;
    Some(Delivered {
        status,
        headers,
        body: String::from_utf8(body.to_vec()).unwrap(),
    })
}

struct Delivered {
    status: StatusCode,
    headers: HeaderMap,
    body: String,
}

impl Delivered {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).map(|value| value.to_str().unwrap())
    }
}

fn post(uri: &str) -> test::TestRequest {
    test::TestRequest::with_uri(uri).method(Method::POST)
}

#[ntex::test]
async fn forwards_the_full_path_query_headers_and_body_unchanged() {
    let upstream = Upstream::start();
    let plugin = plugin(&upstream.origin());

    let path = "/webhooks/contentful/entries/publish?space=abc&name=a%20b%2Fc&flag";
    let body = b"{\"title\":\"H\xc3\xa9llo  w\xc3\xb6rld\"}\n\x00\xff".to_vec();
    let delivered = deliver(
        &plugin,
        post(path)
            .header(
                "content-type",
                "application/vnd.contentful.management.v1+json",
            )
            .header("x-contentful-topic", "ContentManagement.Entry.publish")
            .header("x-contentful-webhook-name", "Site   rebuild;  \"quoted\"")
            .header("x-custom", "one")
            .header("connection", "x-hop")
            .header("x-hop", "dropped")
            .payload(body.clone()),
    )
    .await
    .unwrap();

    assert_eq!(delivered.status, 200);
    assert_eq!(delivered.header("x-upstream"), Some("yes"));
    assert_eq!(delivered.body, r#"{"upstream":200}"#);

    let received = upstream.only();
    assert_eq!(received.method, "POST");
    assert_eq!(received.path_and_query, path);
    assert_eq!(received.body, body);
    assert_eq!(
        received.header("content-type"),
        Some("application/vnd.contentful.management.v1+json")
    );
    assert_eq!(
        received.header("x-contentful-topic"),
        Some("ContentManagement.Entry.publish")
    );
    assert_eq!(
        received.header("x-contentful-webhook-name"),
        Some("Site   rebuild;  \"quoted\"")
    );
    assert_eq!(received.header("x-custom"), Some("one"));
    assert_eq!(received.header("x-hop"), None);
    assert_eq!(
        received.header("content-length"),
        Some(body.len().to_string().as_str())
    );
}

#[ntex::test]
async fn matches_a_prefix_declared_with_a_trailing_slash() {
    let upstream = Upstream::start();
    let plugin = plugin(&upstream.origin());

    let delivered = deliver(&plugin, post("/webhooks/payments/adyen").payload("{}"))
        .await
        .unwrap();

    assert_eq!(delivered.status, 200);
    assert_eq!(upstream.only().path_and_query, "/webhooks/payments/adyen");
}

#[ntex::test]
async fn passes_upstream_client_and_server_errors_through_unchanged() {
    let upstream = Upstream::start();
    let plugin = plugin(&upstream.origin());

    for status in [401_u16, 422, 500, 503] {
        let delivered = deliver(
            &plugin,
            post("/webhooks/contentful")
                .header("x-respond-status", status.to_string())
                .payload("{}"),
        )
        .await
        .unwrap();

        assert_eq!(delivered.status.as_u16(), status);
        assert_eq!(delivered.header("x-upstream"), Some("yes"));
        assert_eq!(delivered.body, format!(r#"{{"upstream":{status}}}"#));
    }
    assert_eq!(upstream.received().len(), 4);
}

#[ntex::test]
async fn a_contentful_signature_verifies_at_the_upstream() {
    let upstream = Upstream::start();
    let plugin = plugin(&upstream.origin());

    let delivery = contentful_delivery();
    let mut request = post(delivery.url)
        .header("x-test-secret", CONTENTFUL_SECRET)
        .header("x-contentful-signature", contentful_signature(&delivery))
        .payload(delivery.body);
    for (name, value) in &delivery.headers {
        request = request.header(*name, *value);
    }
    let delivered = deliver(&plugin, request).await.unwrap();

    assert_eq!(delivered.status, 200);
    assert_eq!(delivered.header("x-signature-verified"), Some("true"));
}

#[ntex::test]
async fn refuses_a_body_over_the_limit_without_calling_the_upstream() {
    let upstream = Upstream::start();
    let plugin = plugin(&upstream.origin());

    let delivered = deliver(
        &plugin,
        post("/webhooks/contentful").payload(vec![b'x'; 1025]),
    )
    .await
    .unwrap();

    assert_eq!(delivered.status, 413);
    assert!(upstream.received().is_empty());
}

#[ntex::test]
async fn answers_only_post_on_a_webhook_route() {
    let upstream = Upstream::start();
    let plugin = plugin(&upstream.origin());

    let delivered = deliver(
        &plugin,
        test::TestRequest::with_uri("/webhooks/contentful").method(Method::GET),
    )
    .await
    .unwrap();

    assert_eq!(delivered.status, 405);
    assert_eq!(delivered.header("allow"), Some("POST"));
    assert!(upstream.received().is_empty());
}

#[ntex::test]
async fn leaves_paths_that_only_share_a_prefix_alone() {
    let upstream = Upstream::start();
    let plugin = plugin(&upstream.origin());

    assert!(deliver(&plugin, post("/webhooks/contentful-other"))
        .await
        .is_none());
    assert!(deliver(&plugin, post("/graphql")).await.is_none());
    assert!(upstream.received().is_empty());
}

#[ntex::test]
async fn answers_502_when_the_upstream_is_unreachable() {
    let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let origin = format!("http://{}", closed.local_addr().unwrap());
    drop(closed);
    let plugin = plugin(&origin);

    let delivered = deliver(&plugin, post("/webhooks/contentful").payload("{}"))
        .await
        .unwrap();

    assert_eq!(delivered.status, 502);
}

#[ntex::test]
async fn passes_the_senders_trace_headers_through_when_no_span_is_reported() {
    let upstream = Upstream::start();
    let plugin = plugin(&upstream.origin());

    let traceparent = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01";
    let delivered = deliver(
        &plugin,
        post("/webhooks/contentful")
            .header("traceparent", traceparent)
            .payload("{}"),
    )
    .await
    .unwrap();
    assert_eq!(delivered.status, 200);

    assert_eq!(upstream.only().header("traceparent"), Some(traceparent));
}

#[test]
fn replaces_the_senders_trace_headers_with_the_gateways_span() {
    let mut headers = http::HeaderMap::new();
    headers.insert(
        "x-b3-traceid",
        http::HeaderValue::from_static("sender-trace"),
    );
    headers.insert("x-b3-spanid", http::HeaderValue::from_static("sender-span"));
    headers.insert("x-b3-sampled", http::HeaderValue::from_static("1"));
    headers.insert("x-custom", http::HeaderValue::from_static("kept"));

    let mut trace = http::HeaderMap::new();
    trace.insert(
        "x-b3-traceid",
        http::HeaderValue::from_static("sender-trace"),
    );
    trace.insert(
        "x-b3-spanid",
        http::HeaderValue::from_static("gateway-span"),
    );
    replace_trace_headers(
        &mut headers,
        trace,
        &trace_headers(false, false, true, false),
    );

    assert_eq!(headers["x-b3-traceid"], "sender-trace");
    assert_eq!(headers.get_all("x-b3-spanid").iter().count(), 1);
    assert_eq!(headers["x-b3-spanid"], "gateway-span");
    assert!(headers.get("x-b3-sampled").is_none());
    assert_eq!(headers["x-custom"], "kept");
}

#[test]
fn keeps_the_senders_trace_headers_when_there_is_nothing_to_inject() {
    let mut headers = http::HeaderMap::new();
    headers.insert("traceparent", http::HeaderValue::from_static("sender"));

    replace_trace_headers(
        &mut headers,
        http::HeaderMap::new(),
        &trace_headers(true, false, false, false),
    );

    assert_eq!(headers["traceparent"], "sender");
}

// Contentful request verification, ported from the framework's
// `isSignedByContentful` and pinned to a vector that implementation accepts.

const CONTENTFUL_SECRET: &str = "contentful-webhook-secret";

struct ContentfulDelivery {
    url: &'static str,
    headers: Vec<(&'static str, &'static str)>,
    body: &'static str,
}

fn contentful_delivery() -> ContentfulDelivery {
    ContentfulDelivery {
        url: "/webhooks/contentful/publish?space=abc&environment=master",
        headers: vec![
            ("content-type", "application/vnd.contentful.management.v1+json"),
            ("x-contentful-topic", "ContentManagement.Entry.publish"),
            ("x-contentful-webhook-name", "Site  rebuild"),
            ("x-contentful-timestamp", "1767225600000"),
            (
                "x-contentful-signed-headers",
                "content-type,x-contentful-topic,x-contentful-webhook-name,x-contentful-timestamp,x-contentful-signed-headers",
            ),
        ],
        body: r#"{"sys":{"id":"entry-1","type":"Entry"},"fields":{"title":{"en-US":"Héllo  wörld"}}}"#,
    }
}

fn contentful_signature(delivery: &ContentfulDelivery) -> String {
    let request = Received {
        method: "POST".to_string(),
        path_and_query: delivery.url.to_string(),
        headers: delivery
            .headers
            .iter()
            .map(|(name, value)| (name.to_string(), value.as_bytes().to_vec()))
            .collect(),
        body: delivery.body.as_bytes().to_vec(),
    };
    sign(CONTENTFUL_SECRET, &canonical_request(&request).unwrap())
}

#[test]
fn the_contentful_port_matches_the_framework_implementation() {
    assert_eq!(
        contentful_signature(&contentful_delivery()),
        "c5fdcb842f557179cef50335429a1541720c6261dbc34335965ee732212236fb"
    );
}

fn is_signed_by_contentful(secret: &str, request: &Received) -> bool {
    let Some(signature) = request.header("x-contentful-signature") else {
        return false;
    };
    canonical_request(request).is_some_and(|canonical| sign(secret, &canonical) == signature)
}

fn canonical_request(request: &Received) -> Option<String> {
    let names = request.header("x-contentful-signed-headers")?;
    let mut signed: BTreeMap<String, String> = names
        .split(',')
        .filter_map(|name| {
            let name = name.trim().to_ascii_lowercase();
            let value = request.header(&name)?.trim().to_string();
            Some((name, value))
        })
        .collect();
    signed.insert(
        "x-contentful-timestamp".to_string(),
        request.header("x-contentful-timestamp")?.trim().to_string(),
    );
    let mut names: Vec<&str> = signed.keys().map(String::as_str).collect();
    names.push("x-contentful-signed-headers");
    names.sort_unstable();
    names.dedup();
    let signed_names = names.join(",");
    signed.insert("x-contentful-signed-headers".to_string(), signed_names);

    let headers = signed
        .iter()
        .map(|(name, value)| format!("{name}:{value}"))
        .collect::<Vec<_>>()
        .join(";");
    Some(format!(
        "{}\n{}\n{}\n{}",
        request.method,
        canonical_path(&request.path_and_query),
        headers,
        std::str::from_utf8(&request.body).ok()?
    ))
}

fn sign(secret: &str, canonical: &str) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).unwrap();
    mac.update(canonical.as_bytes());
    hex::encode(mac.finalize().into_bytes())
}

/// The query escaped as one component, then the whole URI-encoded, as Contentful
/// does before signing.
fn canonical_path(url: &str) -> String {
    let encoded = match url.split_once('?') {
        Some((path, query)) => format!("{path}?{}", percent_encode(query, "-_.!~*'()")),
        None => url.to_string(),
    };
    percent_encode(&encoded, "-_.!~*'();,/?:@&=+$#")
}

fn percent_encode(value: &str, keep: &str) -> String {
    value
        .bytes()
        .map(|byte| {
            if byte.is_ascii_alphanumeric() || keep.as_bytes().contains(&byte) {
                (byte as char).to_string()
            } else {
                format!("%{byte:02X}")
            }
        })
        .collect()
}

fn route(path_prefix: &str, origin: &str) -> WebhookRouteConfig {
    WebhookRouteConfig {
        path_prefix: path_prefix.to_string(),
        origin: origin.to_string(),
    }
}

#[test]
fn orders_routes_longest_prefix_first() {
    let routes = parse_routes(
        vec![
            route("/webhooks", "http://a:1"),
            route("/webhooks/contentful/", "https://b"),
        ],
        "/graphql",
    )
    .unwrap();

    assert_eq!(routes[0].prefix, "/webhooks/contentful");
    assert_eq!(routes[0].origin, "https://b");
    assert_eq!(routes[1].origin, "http://a:1");
}

#[test]
fn a_prefix_matches_itself_and_the_paths_below_it() {
    let routes = parse_routes(vec![route("/webhooks/cms", "http://a")], "/graphql").unwrap();

    assert!(routes[0].matches("/webhooks/cms"));
    assert!(routes[0].matches("/webhooks/cms/"));
    assert!(routes[0].matches("/webhooks/cms/entry"));
    assert!(!routes[0].matches("/webhooks/cmsx"));
    assert!(!routes[0].matches("/webhooks"));
}

#[test]
fn rejects_route_configs_that_would_misroute() {
    let rejected = [
        route("webhooks", "http://a"),
        route("/", "http://a"),
        route("/graphql", "http://a"),
        route("/graphql/auth", "http://a"),
        route("/webhooks", "http://a/path"),
        route("/webhooks", "http://a?x=1"),
        route("/webhooks", "ftp://a"),
        route("/webhooks", "not a url"),
    ];
    for config in rejected {
        let described = format!("{config:?}");
        assert!(
            parse_routes(vec![config], "/graphql").is_err(),
            "{described}"
        );
    }

    assert!(parse_routes(
        vec![
            route("/webhooks", "http://a"),
            route("/webhooks/", "http://b")
        ],
        "/graphql"
    )
    .is_err());
}

#[test]
fn rejoins_the_query_string_only_when_there_is_one() {
    assert_eq!(upstream_url("http://a", "/w", ""), "http://a/w");
    assert_eq!(upstream_url("http://a", "/w", "x=1&y"), "http://a/w?x=1&y");
}
