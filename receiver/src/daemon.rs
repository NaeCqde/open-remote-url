use axum::{
    body::Bytes,
    extract::State,
    http::{HeaderMap, Method, StatusCode, Uri},
    response::IntoResponse,
    routing::{get, post},
    Json, Router,
};
use base64::prelude::*;
use shared::{HeadersRef, OpenUrlRequest, PortAction, PortsRequest, ProxyRequestRef, ProxyResponseIn};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;

struct ProxyInstance {
    shutdown_tx: tokio::sync::oneshot::Sender<()>,
    id: u64,
}

struct ActiveProxies {
    map: HashMap<u16, ProxyInstance>,
}

struct ServerState {
    passphrase: Option<String>,
    allowed_schemes: Vec<String>,
    active_proxies: Arc<Mutex<ActiveProxies>>,
    next_proxy_id: std::sync::atomic::AtomicU64,
}

#[derive(Clone)]
struct ProxyState {
    port: u16,
    self_url: String,
    passphrase: Option<String>,
    // Shared across all requests for this proxy.  Built once with timeouts so
    // that a slow or unreachable sender does not hold file-descriptors forever.
    client: reqwest::Client,
}

pub async fn run() -> Result<(), Box<dyn std::error::Error>> {
    let config = shared::config::ReceiverConfig::load();
    let bind_host = config.bind_host;
    let port = config.port;
    let passphrase = config.passphrase;
    let allowed_schemes = config.allowed_schemes;

    let state = Arc::new(ServerState {
        passphrase,
        allowed_schemes,
        active_proxies: Arc::new(Mutex::new(ActiveProxies {
            map: HashMap::new(),
        })),
        next_proxy_id: std::sync::atomic::AtomicU64::new(0),
    });

    let app = Router::new()
        .route("/", get(|| async { "alive" }))
        .route("/open", post(handle_open_url))
        .route("/ports", post(handle_ports))
        .with_state(state);

    let addr: SocketAddr = format!("{}:{}", bind_host, port).parse()?;
    log::info!("Receiver Daemon listening on http://{}:{}", bind_host, port);
    let listener = match tokio::net::TcpListener::bind(addr).await {
        Ok(l) => l,
        Err(e) => {
            if e.kind() == std::io::ErrorKind::AddrInUse {
                let msg = format!(
                    "Failed to start Receiver Daemon: Port {} is already in use. Another instance is likely running.",
                    port
                );
                log::error!("{}", msg);
                println!("=== Open Remote URL Receiver Daemon Error ===\n{}", msg);
                std::process::exit(1);
            } else {
                return Err(e.into());
            }
        }
    };
    axum::serve(listener, app).await?;

    Ok(())
}

async fn handle_open_url(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    Json(payload): Json<OpenUrlRequest>,
) -> impl IntoResponse {
    if let Some(ref phrase) = state.passphrase {
        if !shared::utils::bearer_matches(
            headers.get("Authorization").map(|v| v.as_bytes()),
            phrase,
        ) {
            return (StatusCode::UNAUTHORIZED, "Unauthorized").into_response();
        }
    }

    if !shared::utils::is_openable_url(&payload.url, &state.allowed_schemes) {
        log::warn!("Rejected URL with disallowed scheme: {}", payload.url);
        return (StatusCode::BAD_REQUEST, "URL scheme is not allowed").into_response();
    }

    log::info!("Received request to open URL: {}", payload.url);

    // Opening is synchronous and can block while the OS launches the browser.
    // Run it on a dedicated thread so the tokio runtime stays free to process
    // other requests (ports updates, subsequent opens, etc.).
    let url = payload.url.clone();
    tokio::task::spawn_blocking(move || match open_in_default_app(&url) {
        Ok(_) => log::info!("Successfully opened URL on Receiver browser"),
        Err(e) => log::error!("Failed to open URL on Receiver browser: {}", e),
    });

    (StatusCode::OK, "OK").into_response()
}

/// Hands the URL to the OS without putting it on a command line.
///
/// On Windows `open::that` runs `cmd /c start "" "<url>"`: a URL that came from
/// the network can contain a quote or a newline and break out of it, running an
/// arbitrary command. `ShellExecuteExW` (behind the `shellexecute-on-windows`
/// feature) takes the URL as a plain string, so no shell parses it.
#[cfg(target_os = "windows")]
fn open_in_default_app(url: &str) -> std::io::Result<()> {
    open::that_detached(url)
}

#[cfg(not(target_os = "windows"))]
fn open_in_default_app(url: &str) -> std::io::Result<()> {
    open::that(url)
}

async fn handle_ports(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    Json(payload): Json<PortsRequest>,
) -> impl IntoResponse {
    if let Some(ref phrase) = state.passphrase {
        if !shared::utils::bearer_matches(
            headers.get("Authorization").map(|v| v.as_bytes()),
            phrase,
        ) {
            return (StatusCode::UNAUTHORIZED, "Unauthorized").into_response();
        }
    }

    log::info!(
        "Received ports request: action={:?}, ports={:?}, self_url={}",
        payload.action,
        payload.ports,
        payload.self_url
    );

    match payload.action {
        PortAction::Add => {
            for &port in &payload.ports {
                start_proxy(port, payload.self_url.clone(), state.clone()).await;
            }
        }
        PortAction::Delete => {
            let mut lock = state.active_proxies.lock().await;
            for &port in &payload.ports {
                if let Some(instance) = lock.map.remove(&port) {
                    log::info!("Removing proxy for port {} due to delete request.", port);
                    let _ = instance.shutdown_tx.send(());
                }
            }
        }
    }

    (StatusCode::OK, "OK").into_response()
}

/// Binds the temporary proxy's loopback port WITHOUT `SO_REUSEADDR`.
///
/// `tokio::net::TcpListener::bind` sets `SO_REUSEADDR` on Unix. On macOS/BSD
/// that lets `127.0.0.1:PORT` coexist with another program already listening on
/// `0.0.0.0:PORT` and then win every `localhost` connection -- the proxy would
/// silently take over a local service's port (it did: Sunshine's 47989/47990).
/// Without the option the bind fails with `AddrInUse` instead, so the proxy
/// never shadows a port that is in use.
///
/// A port freed only moments ago can still be in TIME_WAIT and refuse a bind
/// without `SO_REUSEADDR`, so `AddrInUse` is retried briefly before giving up.
async fn bind_proxy_listener(addr: SocketAddr) -> std::io::Result<tokio::net::TcpListener> {
    bind_exclusive(addr, 10).await
}

async fn bind_exclusive(
    addr: SocketAddr,
    attempts: u32,
) -> std::io::Result<tokio::net::TcpListener> {
    let mut attempt = 1;
    loop {
        let result = tokio::net::TcpSocket::new_v4()
            .and_then(|socket| socket.bind(addr).map(|_| socket))
            .and_then(|socket| socket.listen(1024));
        match result {
            Err(e) if e.kind() == std::io::ErrorKind::AddrInUse && attempt < attempts => {
                attempt += 1;
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
            other => return other,
        }
    }
}

async fn start_proxy(port: u16, self_url: String, state: Arc<ServerState>) {
    let mut lock = state.active_proxies.lock().await;
    if lock.map.contains_key(&port) {
        log::info!("Proxy for port {} already active. Reusing existing.", port);
        return;
    }

    let proxy_id = state
        .next_proxy_id
        .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
    lock.map.insert(
        port,
        ProxyInstance {
            shutdown_tx,
            id: proxy_id,
        },
    );

    let active_proxies_clone = state.active_proxies.clone();
    let passphrase_clone = state.passphrase.clone();
    let self_url_clone = self_url.clone();
    let relay_client = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(30))
        .build()
        .unwrap_or_else(|_| reqwest::Client::new());

    tokio::spawn(async move {
        log::info!("Starting temporary proxy server on 127.0.0.1:{}", port);
        let app = Router::new()
            .fallback(handle_proxy_fallback)
            .with_state(ProxyState {
                port,
                self_url: self_url_clone,
                passphrase: passphrase_clone,
                client: relay_client,
            });

        // Use 127.0.0.1 to avoid runtime panic with 127.0.0.1 parse
        let addr: SocketAddr = format!("127.0.0.1:{}", port).parse().unwrap();
        let listener = match bind_proxy_listener(addr).await {
            Ok(l) => l,
            Err(e) => {
                log::error!("Failed to bind proxy to port {}: {}", port, e);
                let mut lk = active_proxies_clone.lock().await;
                if let Some(instance) = lk.map.get(&port) {
                    if instance.id == proxy_id {
                        lk.map.remove(&port);
                    }
                }
                return;
            }
        };

        let server = axum::serve(listener, app).with_graceful_shutdown(async move {
            let _ = shutdown_rx.await;
            log::info!("Shutting down proxy server on port {}", port);
        });

        if let Err(e) = server.await {
            log::error!("Proxy server error on port {}: {}", port, e);
        }
    });

    // Spawn a timeout task to close this proxy after 5 minutes
    let active_proxies_clone = state.active_proxies.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(300)).await;
        let mut lock = active_proxies_clone.lock().await;
        if let Some(instance) = lock.map.get(&port) {
            if instance.id == proxy_id {
                if let Some(removed_instance) = lock.map.remove(&port) {
                    log::info!(
                        "Timeout reached (5 minutes) for port {}. Shutting down proxy.",
                        port
                    );
                    let _ = removed_instance.shutdown_tx.send(());
                }
            }
        }
    });
}

async fn handle_proxy_fallback(
    State(state): State<ProxyState>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> impl IntoResponse {
    log::info!(
        "[Proxy:{}] Received request on Receiver: {} {}",
        state.port,
        method,
        uri
    );

    // the request is written from the parts that came in: only the Base64 text of the body is new
    let body_base64 = BASE64_STANDARD.encode(&body);
    let proxy_req = ProxyRequestRef {
        port: state.port,
        method: method.as_str(),
        path_and_query: uri.path_and_query().map(|pq| pq.as_str()).unwrap_or("/"),
        headers: HeadersRef(&headers),
        body: &body_base64,
    };

    let mut post_req = state
        .client
        .post(format!("{}/proxy", state.self_url))
        .json(&proxy_req);
    if let Some(ref phrase) = state.passphrase {
        post_req = post_req.header("Authorization", format!("Bearer {}", phrase));
    }

    match post_req.send().await {
        Ok(resp) => {
            let relay_status = resp.status();
            if relay_status.is_success() {
                // read in place from the received bytes (no second copy of the Base64 body)
                let received = resp.bytes().await.unwrap_or_default();
                match serde_json::from_slice::<ProxyResponseIn>(&received) {
                    Ok(proxy_resp) => {
                        let mut response_builder =
                            axum::response::Response::builder().status(proxy_resp.status);

                        for (k, v) in &proxy_resp.headers {
                            if !k.eq_ignore_ascii_case("content-length")
                                && !k.eq_ignore_ascii_case("transfer-encoding")
                            {
                                if let Ok(hname) = axum::http::HeaderName::from_bytes(k.as_bytes())
                                {
                                    if let Ok(hval) = axum::http::HeaderValue::from_str(v) {
                                        response_builder = response_builder.header(hname, hval);
                                    }
                                }
                            }
                        }

                        let body_bytes =
                            BASE64_STANDARD.decode(proxy_resp.body.as_bytes()).unwrap_or_default();
                        return response_builder
                            .body(axum::body::Body::from(body_bytes))
                            .unwrap_or_else(|_| {
                                (
                                    StatusCode::INTERNAL_SERVER_ERROR,
                                    "Failed to build response body",
                                )
                                    .into_response()
                            });
                    }
                    Err(e) => {
                        log::error!(
                            "[Proxy:{}] Failed to parse sender response as ProxyResponse: {}",
                            state.port,
                            e
                        );
                        return (
                            StatusCode::BAD_GATEWAY,
                            format!("Sender response parse error: {}", e),
                        )
                            .into_response();
                    }
                }
            }
            // Sender itself returned a non-2xx status (e.g. local server unreachable).
            let body = resp.text().await.unwrap_or_default();
            log::error!(
                "[Proxy:{}] Sender relay returned {}: {}",
                state.port,
                relay_status,
                body
            );
            (
                StatusCode::BAD_GATEWAY,
                format!("Sender relay error {}: {}", relay_status, body),
            )
                .into_response()
        }
        Err(e) => {
            log::error!(
                "[Proxy:{}] Failed to connect to Sender relay: {}",
                state.port,
                e
            );
            (
                StatusCode::BAD_GATEWAY,
                format!("Failed to connect to Sender relay: {}", e),
            )
                .into_response()
        }
    }
}

#[cfg(test)]
mod bind_tests {
    use super::*;

    /// Another program listening on 0.0.0.0:PORT (std sets SO_REUSEADDR on Unix,
    /// like most servers do) must not be shadowed by a 127.0.0.1:PORT proxy.
    #[tokio::test]
    async fn proxy_does_not_shadow_a_wildcard_listener() {
        let other = std::net::TcpListener::bind("0.0.0.0:0").unwrap();
        let port = other.local_addr().unwrap().port();
        let addr: SocketAddr = format!("127.0.0.1:{}", port).parse().unwrap();
        let err = bind_exclusive(addr, 1).await.unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::AddrInUse);
    }

    #[tokio::test]
    async fn proxy_binds_a_free_port() {
        let addr: SocketAddr = "127.0.0.1:0".parse().unwrap();
        assert!(bind_exclusive(addr, 1).await.is_ok());
    }
}
