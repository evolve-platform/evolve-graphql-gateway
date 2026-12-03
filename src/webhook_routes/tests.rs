use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use axum::{body::Body, http::Request, response::Response as AxumResponse};
use e2e::testkit::{Started, TestRouter, TestRouterBuilder};
use hive_router::ntex;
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
    origin: String,
    received: Arc<Mutex<Vec<Received>>>,
}

impl Upstream {
    fn start() -> Self {
        let received = Arc::new(Mutex::new(Vec::new()));
        let recorder = received.clone();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());

        // Its own runtime, so it serves independently of the router's.
        std::thread::spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(async move {
                    let listener = tokio::net::TcpListener::from_std(listener).unwrap();
                    let app = axum::Router::new().fallback(move |request: Request<Body>| {
                        let recorder = recorder.clone();
                        async move { record(recorder, request).await }
                    });
                    axum::serve(listener, app).await.unwrap();
                });
        });

        Self { origin, received }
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

async fn record(recorder: Arc<Mutex<Vec<Received>>>, request: Request<Body>) -> AxumResponse {
    let (parts, body) = request.into_parts();
    let body = axum::body::to_bytes(body, usize::MAX)
        .await
        .unwrap()
        .to_vec();
    let received = Received {
        method: parts.method.to_string(),
        path_and_query: parts
            .uri
            .path_and_query()
            .map(|value| value.as_str().to_string())
            .unwrap_or_default(),
        headers: parts
            .headers
            .iter()
            .map(|(name, value)| (name.as_str().to_string(), value.as_bytes().to_vec()))
            .collect(),
        body,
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

    AxumResponse::builder()
        .status(status)
        .header("content-type", "application/json")
        .header("x-upstream", "yes")
        .header("x-signature-verified", verified)
        .body(Body::from(format!(r#"{{"upstream":{status}}}"#)))
        .unwrap()
}

const SUPERGRAPH: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/examples/supergraph.graphql");

async fn router_for(origin: &str, manifest: &tempfile::NamedTempFile) -> TestRouter<Started> {
    router_with(origin, manifest, "").build().start().await
}

/// The router with the plugin registered, and persisted documents required so
/// a request that reached the GraphQL pipeline would be refused.
fn router_with(
    origin: &str,
    manifest: &tempfile::NamedTempFile,
    telemetry: &str,
) -> TestRouterBuilder {
    TestRouter::builder()
        .inline_config(format!(
            r#"
supergraph:
  source: file
  path: "{SUPERGRAPH}"
persisted_documents:
  enabled: true
  require_id: true
  storage:
    type: file
    path: "{manifest}"
{telemetry}
plugins:
  webhook_routes:
    enabled: true
    config:
      max_body_size: 1024
      timeout: 2s
      routes:
        - path_prefix: /webhooks/contentful
          origin: "{origin}"
        - path_prefix: /webhooks/payments/
          origin: "{origin}"
"#,
            manifest = manifest.path().display(),
        ))
        .register_plugin::<WebhookRoutesPlugin>()
}

fn manifest() -> tempfile::NamedTempFile {
    let file = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(file.path(), r#"{"sha256:abc":"{ __typename }"}"#).unwrap();
    file
}

fn client() -> reqwest::Client {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap()
}

#[ntex::test]
async fn forwards_the_full_path_query_headers_and_body_unchanged() {
    let upstream = Upstream::start();
    let manifest = manifest();
    let router = router_for(&upstream.origin, &manifest).await;

    let path = "/webhooks/contentful/entries/publish?space=abc&name=a%20b%2Fc&flag";
    let body = b"{\"title\":\"H\xc3\xa9llo  w\xc3\xb6rld\"}\n\x00\xff".to_vec();
    let response = client()
        .post(router.serv().url(path))
        .header(
            "content-type",
            "application/vnd.contentful.management.v1+json",
        )
        .header("x-contentful-topic", "ContentManagement.Entry.publish")
        .header("x-contentful-webhook-name", "Site   rebuild;  \"quoted\"")
        .header("x-custom", "one")
        .body(body.clone())
        .send()
        .await
        .unwrap();

    assert_eq!(response.status(), 200);
    assert_eq!(response.headers()["x-upstream"], "yes");
    assert_eq!(response.text().await.unwrap(), r#"{"upstream":200}"#);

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
    assert_eq!(
        received.header("content-length"),
        Some(body.len().to_string().as_str())
    );

    // The GraphQL endpoint still requires a persisted document, so the delivery
    // above cannot have gone through it.
    let graphql = client()
        .post(router.serv().url("/graphql"))
        .header("content-type", "application/json")
        .body(r#"{"query":"{ __typename }"}"#)
        .send()
        .await
        .unwrap();
    assert!(
        graphql.text().await.unwrap().contains("PERSISTED_DOCUMENT"),
        "the GraphQL endpoint should refuse an operation without a document id"
    );
}

#[ntex::test]
async fn matches_a_prefix_declared_with_a_trailing_slash() {
    let upstream = Upstream::start();
    let manifest = manifest();
    let router = router_for(&upstream.origin, &manifest).await;

    let response = client()
        .post(router.serv().url("/webhooks/payments/adyen"))
        .body("{}")
        .send()
        .await
        .unwrap();

    assert_eq!(response.status(), 200);
    assert_eq!(upstream.only().path_and_query, "/webhooks/payments/adyen");
}

#[ntex::test]
async fn passes_upstream_client_and_server_errors_through_unchanged() {
    let upstream = Upstream::start();
    let manifest = manifest();
    let router = router_for(&upstream.origin, &manifest).await;

    for status in [401_u16, 422, 500, 503] {
        let response = client()
            .post(router.serv().url("/webhooks/contentful"))
            .header("x-respond-status", status.to_string())
            .body("{}")
            .send()
            .await
            .unwrap();

        assert_eq!(response.status().as_u16(), status);
        assert_eq!(response.headers()["x-upstream"], "yes");
        assert_eq!(
            response.text().await.unwrap(),
            format!(r#"{{"upstream":{status}}}"#)
        );
    }
    assert_eq!(upstream.received().len(), 4);
}

#[ntex::test]
async fn a_contentful_signature_verifies_at_the_upstream() {
    let upstream = Upstream::start();
    let manifest = manifest();
    let router = router_for(&upstream.origin, &manifest).await;

    let delivery = contentful_delivery();
    let mut request = client()
        .post(router.serv().url(delivery.url))
        .header("x-test-secret", CONTENTFUL_SECRET)
        .header("x-contentful-signature", contentful_signature(&delivery))
        .body(delivery.body);
    for (name, value) in &delivery.headers {
        request = request.header(*name, *value);
    }
    let response = request.send().await.unwrap();

    assert_eq!(response.status(), 200);
    assert_eq!(response.headers()["x-signature-verified"], "true");
}

#[ntex::test]
async fn refuses_a_body_over_the_limit_without_calling_the_upstream() {
    let upstream = Upstream::start();
    let manifest = manifest();
    let router = router_for(&upstream.origin, &manifest).await;

    let response = client()
        .post(router.serv().url("/webhooks/contentful"))
        .body(vec![b'x'; 1025])
        .send()
        .await
        .unwrap();

    assert_eq!(response.status(), 413);
    assert!(upstream.received().is_empty());
}

#[ntex::test]
async fn answers_only_post_on_a_webhook_route() {
    let upstream = Upstream::start();
    let manifest = manifest();
    let router = router_for(&upstream.origin, &manifest).await;

    let response = client()
        .get(router.serv().url("/webhooks/contentful"))
        .send()
        .await
        .unwrap();

    assert_eq!(response.status(), 405);
    assert_eq!(response.headers()["allow"], "POST");
    assert!(upstream.received().is_empty());
}

#[ntex::test]
async fn leaves_paths_that_only_share_a_prefix_alone() {
    let upstream = Upstream::start();
    let manifest = manifest();
    let router = router_for(&upstream.origin, &manifest).await;

    let response = client()
        .post(router.serv().url("/webhooks/contentful-other"))
        .body("{}")
        .send()
        .await
        .unwrap();

    assert!(response.headers().get("x-upstream").is_none());
    assert!(upstream.received().is_empty());
}

#[ntex::test]
async fn answers_502_when_the_upstream_is_unreachable() {
    let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let origin = format!("http://{}", closed.local_addr().unwrap());
    drop(closed);
    let manifest = manifest();
    let router = router_for(&origin, &manifest).await;

    let response = client()
        .post(router.serv().url("/webhooks/contentful"))
        .body("{}")
        .send()
        .await
        .unwrap();

    assert_eq!(response.status(), 502);
}

#[ntex::test]
async fn continues_the_senders_b3_trace_upstream() {
    let upstream = Upstream::start();
    let manifest = manifest();
    let router = router_with(
        &upstream.origin,
        &manifest,
        r#"
telemetry:
  tracing:
    propagation:
      trace_context: false
      b3: true
    exporters:
      - kind: otlp
        enabled: true
        endpoint: http://127.0.0.1:9/v1/traces
        protocol: http
"#,
    )
    .build()
    .start()
    .await;

    let trace_id = "463ac35c9f6413ad48485a3953bb6124";
    let span_id = "a2fb4a1d1a96d312";
    let response = client()
        .post(router.serv().url("/webhooks/contentful"))
        .header("x-b3-traceid", trace_id)
        .header("x-b3-spanid", span_id)
        .header("x-b3-sampled", "1")
        .body("{}")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);

    let received = upstream.only();
    assert_eq!(received.header("x-b3-traceid"), Some(trace_id));
    let span_ids: Vec<_> = received
        .headers
        .iter()
        .filter(|(name, _)| name == "x-b3-spanid")
        .collect();
    assert_eq!(span_ids.len(), 1, "{span_ids:?}");
    assert_ne!(
        received.header("x-b3-spanid"),
        Some(span_id),
        "the upstream's parent is the gateway's span, not the sender's"
    );
}

#[ntex::test]
async fn passes_the_senders_trace_headers_through_when_no_span_is_reported() {
    let upstream = Upstream::start();
    let manifest = manifest();
    let router = router_for(&upstream.origin, &manifest).await;

    let traceparent = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01";
    let response = client()
        .post(router.serv().url("/webhooks/contentful"))
        .header("traceparent", traceparent)
        .body("{}")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);

    assert_eq!(upstream.only().header("traceparent"), Some(traceparent));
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
