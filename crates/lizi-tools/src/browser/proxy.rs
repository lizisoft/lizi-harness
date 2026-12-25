use super::BrowserRequest;
use anyhow::{bail, Context, Result};
use axum::{
    body::{to_bytes, Body},
    extract::{Request, State},
    http::{header, HeaderMap, Method, Response, StatusCode},
    Router,
};
use lizi_sandbox::SandboxPolicy;
use percent_encoding::percent_decode_str;
use reqwest::{Client, Url};
use std::{
    net::{IpAddr, Ipv4Addr, SocketAddr},
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::{net::TcpListener, task::JoinHandle};

const STATIC_ORIGIN: &str = "http://lizi-preview.invalid/";
const MAX_BODY: usize = 20 * 1024 * 1024;
const PREVIEW_CSP: &str = "sandbox allow-scripts allow-same-origin allow-forms allow-modals; default-src 'self' data: blob: 'unsafe-inline' 'unsafe-eval'; connect-src 'self'; frame-src 'self'; form-action 'self'; object-src 'none'; base-uri 'self'";
const PREVIEW_PERMISSIONS: &str = "camera=(), microphone=(), geolocation=(), display-capture=(), usb=(), serial=(), hid=(), bluetooth=(), payment=()";

#[derive(Clone)]
pub(crate) struct Target {
    origin: Url,
    initial: Url,
    source: Source,
}

#[derive(Clone)]
enum Source {
    Static(SandboxPolicy),
    Preview(Client),
}

impl Target {
    pub async fn new(policy: &SandboxPolicy, request: &BrowserRequest) -> Result<Self> {
        if let Some(url) = &request.url {
            let initial = preview_url(url)?;
            let origin = initial.join("/")?;
            let port = initial
                .port()
                .context("preview requires an explicit port")?;
            if port == 7860 {
                bail!("the Lizi Studio control port is unavailable to browser checks");
            }
            let client = Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .timeout(Duration::from_secs(10))
                .resolve("localhost", SocketAddr::from(([127, 0, 0, 1], port)))
                .build()?;
            // Detect Lizi instances on a different port as well. No credential or
            // browser state is used for this local health probe.
            let health = client
                .get(origin.join("api/health")?)
                .send()
                .await
                .context("local preview did not respond")?;
            if health.status().is_success() {
                let bytes = bounded_response(health, 64 * 1024)
                    .await
                    .unwrap_or_default();
                if serde_json::from_slice::<serde_json::Value>(&bytes)
                    .ok()
                    .is_some_and(|v| v["service"] == "lizi-studio")
                {
                    bail!("Lizi Studio itself is unavailable to browser checks");
                }
            }
            Ok(Self {
                origin,
                initial,
                source: Source::Preview(client),
            })
        } else {
            let origin = Url::parse(STATIC_ORIGIN)?;
            let initial = static_url(&origin, request.path.as_deref().unwrap_or("index.html"))?;
            let file = static_file(policy, &initial)?;
            if !matches!(
                file.extension()
                    .and_then(|ext| ext.to_str())
                    .map(str::to_ascii_lowercase)
                    .as_deref(),
                Some("html" | "htm")
            ) {
                bail!("static browser entry must be an HTML file");
            }
            Ok(Self {
                origin,
                initial,
                source: Source::Static(policy.clone()),
            })
        }
    }

    pub fn page_url(&self, path: Option<&str>) -> Result<String> {
        let Some(path) = path else {
            return Ok(self.initial.to_string());
        };
        let url = match &self.source {
            Source::Static(policy) => {
                let url = static_url(&self.origin, path)?;
                static_file(policy, &url)?;
                url
            }
            Source::Preview(_) => {
                if path.starts_with("//") || path.contains('\\') || path.contains("://") {
                    bail!("open requires a relative page path");
                }
                self.origin.join(path)?
            }
        };
        if !self.allows(&url) {
            bail!("page path is outside the permitted browser origin");
        }
        Ok(url.to_string())
    }

    pub fn allows(&self, url: &Url) -> bool {
        url.origin() == self.origin.origin()
            && url.username().is_empty()
            && url.password().is_none()
            && safe_path(url.path()).is_ok()
            && !control_path(url.path())
    }

    pub fn allows_request(&self, url: &Url, method: &str, document: bool) -> bool {
        if !document && method == "GET" && matches!(url.scheme(), "blob" | "data") {
            return true;
        }
        self.allows(url)
            && match &self.source {
                Source::Static(_) => matches!(method, "GET" | "HEAD"),
                Source::Preview(_) => matches!(
                    method,
                    "GET" | "HEAD" | "OPTIONS" | "POST" | "PUT" | "PATCH" | "DELETE"
                ),
            }
    }
}

fn preview_url(raw: &str) -> Result<Url> {
    let url = Url::parse(raw).context("invalid preview URL")?;
    let loopback = url.host_str().is_some_and(|host| {
        host == "localhost"
            || host
                .trim_matches(['[', ']'])
                .parse::<IpAddr>()
                .ok()
                .is_some_and(|ip| {
                    ip == IpAddr::V4(Ipv4Addr::LOCALHOST)
                        || ip == IpAddr::V6(std::net::Ipv6Addr::LOCALHOST)
                })
    });
    if url.scheme() != "http"
        || !loopback
        || url.port().is_none_or(|port| port < 1024)
        || !url.username().is_empty()
        || url.password().is_some()
        || safe_path(url.path()).is_err()
        || control_path(url.path())
    {
        bail!("preview must be an HTTP localhost, 127.0.0.1 or [::1] URL with an explicit non-privileged port and ordinary project path");
    }
    Ok(url)
}

fn safe_path(path: &str) -> Result<String> {
    let decoded = percent_decode_str(path)
        .decode_utf8()
        .context("invalid resource path encoding")?
        .into_owned();
    if decoded.contains(['\\', ':', '\0', '%'])
        || decoded.split('/').any(|segment| segment.starts_with('.'))
    {
        bail!("private or unsafe resource path");
    }
    Ok(decoded)
}

fn control_path(path: &str) -> bool {
    let decoded = percent_decode_str(path)
        .decode_utf8_lossy()
        .to_ascii_lowercase();
    [
        "/api/config",
        "/api/channels",
        "/api/jobs",
        "/api/execution",
        "/api/browser",
        "/api/office",
        "/api/library",
        "/api/remote",
        "/api/engineering",
        "/api/mcp/status",
        "/api/projects",
        "/api/memories",
        "/api/processes",
        "/api/sessions",
        "/api/uploads",
        "/api/chat/stream",
        "/api/git/diff",
    ]
    .iter()
    .any(|prefix| decoded == *prefix || decoded.starts_with(&format!("{prefix}/")))
}

fn static_url(origin: &Url, path: &str) -> Result<Url> {
    let path = path.replace('\\', "/");
    if path.starts_with('/')
        || path.contains([':', '\0', '%'])
        || path.split('/').any(|segment| segment.starts_with('.'))
    {
        bail!("static page path must be a safe workspace-relative path");
    }
    let mut url = origin.clone();
    url.path_segments_mut()
        .map_err(|_| anyhow::anyhow!("invalid static origin"))?
        .clear()
        .extend(path.split('/'));
    Ok(url)
}

fn static_file(policy: &SandboxPolicy, url: &Url) -> Result<PathBuf> {
    let decoded = safe_path(url.path())?;
    let relative = decoded.trim_start_matches('/');
    let mut path = policy.resolve_workspace_path(relative)?;
    if path.is_dir() {
        path = policy.resolve_workspace_path(path.join("index.html"))?;
    }
    if lizi_sandbox::has_multiple_links(&path)? {
        bail!("linked project resources are not available to browser checks");
    }
    if !path.is_file() {
        bail!("project resource does not exist");
    }
    Ok(path)
}

pub(crate) struct Gate {
    pub address: SocketAddr,
    task: JoinHandle<()>,
}

impl Gate {
    pub async fn start(target: Target) -> Result<Self> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let address = listener.local_addr()?;
        let app = Router::new().fallback(handle).with_state(target);
        let task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        Ok(Self { address, task })
    }
}

impl Drop for Gate {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn handle(State(target): State<Target>, request: Request) -> Response<Body> {
    // Explicit forward-proxy requests must use an absolute URI. Never tunnel,
    // resolve arbitrary hosts, or accept direct requests to the proxy listener.
    let url = Url::parse(&request.uri().to_string()).ok();
    let Some(url) = url.filter(|url| {
        target.allows(url) && target.allows_request(url, request.method().as_str(), true)
    }) else {
        return failure(
            StatusCode::FORBIDDEN,
            "Browser resource or method outside permitted project origin",
        );
    };
    if request.method() == Method::CONNECT {
        return failure(StatusCode::FORBIDDEN, "Browser proxy tunnels are disabled");
    }
    let mut response = match &target.source {
        Source::Static(policy) => serve_static(policy, &url, request.method()).await,
        Source::Preview(client) => forward(client, url, request)
            .await
            .unwrap_or_else(|_| failure(StatusCode::BAD_GATEWAY, "Local preview request failed")),
    };
    // Additional policies are intersected with any CSP supplied by a preview.
    // Preserve local scripts, styles and forms; block cross-origin frames,
    // popups, external requests, device permissions, and browser downloads.
    response.headers_mut().append(
        header::CONTENT_SECURITY_POLICY,
        axum::http::HeaderValue::from_static(PREVIEW_CSP),
    );
    response.headers_mut().append(
        "permissions-policy",
        axum::http::HeaderValue::from_static(PREVIEW_PERMISSIONS),
    );
    response
}

fn failure(status: StatusCode, text: &str) -> Response<Body> {
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "text/plain; charset=utf-8")
        .body(Body::from(text.to_string()))
        .expect("valid response")
}

async fn serve_static(policy: &SandboxPolicy, url: &Url, method: &Method) -> Response<Body> {
    if method != Method::GET && method != Method::HEAD {
        return failure(
            StatusCode::METHOD_NOT_ALLOWED,
            "Static preview is read-only",
        );
    }
    let Ok(path) = static_file(policy, url) else {
        return failure(StatusCode::NOT_FOUND, "Project resource unavailable");
    };
    let Ok(metadata) = tokio::fs::metadata(&path).await else {
        return failure(StatusCode::NOT_FOUND, "Project resource unavailable");
    };
    if metadata.len() > MAX_BODY as u64 {
        return failure(
            StatusCode::PAYLOAD_TOO_LARGE,
            "Project resource exceeds preview size limit",
        );
    }
    let bytes = if method == Method::HEAD {
        Vec::new()
    } else {
        match tokio::fs::read(&path).await {
            Ok(bytes) if bytes.len() <= MAX_BODY => bytes,
            _ => return failure(StatusCode::NOT_FOUND, "Project resource unavailable"),
        }
    };
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, content_type(&path))
        .header(header::CONTENT_LENGTH, metadata.len())
        .header("x-content-type-options", "nosniff")
        .body(Body::from(bytes))
        .expect("valid static response")
}

fn content_type(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|extension| extension.to_str())
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("html" | "htm") => "text/html; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("js" | "mjs") => "text/javascript; charset=utf-8",
        Some("json" | "map") => "application/json",
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        Some("ico") => "image/x-icon",
        Some("woff") => "font/woff",
        Some("woff2") => "font/woff2",
        Some("ttf") => "font/ttf",
        Some("otf") => "font/otf",
        Some("wasm") => "application/wasm",
        Some("mp4") => "video/mp4",
        Some("webm") => "video/webm",
        Some("mp3") => "audio/mpeg",
        Some("wav") => "audio/wav",
        Some("txt") => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}

fn copy_headers(headers: &HeaderMap) -> HeaderMap {
    let mut filtered = HeaderMap::new();
    for (name, value) in headers {
        if !matches!(
            name.as_str(),
            "connection"
                | "proxy-connection"
                | "keep-alive"
                | "transfer-encoding"
                | "upgrade"
                | "te"
                | "trailer"
                | "proxy-authenticate"
                | "proxy-authorization"
                | "host"
                | "content-length"
        ) {
            filtered.append(name.clone(), value.clone());
        }
    }
    filtered
}

async fn bounded_response(mut response: reqwest::Response, max_size: usize) -> Result<Vec<u8>> {
    if response
        .content_length()
        .is_some_and(|length| length > max_size as u64)
    {
        bail!("response exceeds size limit");
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        if bytes.len() + chunk.len() > max_size {
            bail!("response exceeds size limit");
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

async fn forward(client: &Client, url: Url, request: Request) -> Result<Response<Body>> {
    let (parts, body) = request.into_parts();
    let body = to_bytes(body, MAX_BODY).await?;
    let response = client
        .request(parts.method, url)
        .headers(copy_headers(&parts.headers))
        .body(body)
        .send()
        .await?;
    let status = response.status();
    let headers = copy_headers(response.headers());
    let bytes = bounded_response(response, MAX_BODY).await?;
    let mut output = Response::new(Body::from(bytes));
    *output.status_mut() = status;
    *output.headers_mut() = headers;
    Ok(output)
}
