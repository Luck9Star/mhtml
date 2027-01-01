//! Built-in HTTP server (`mhtml serve`), API-compatible with mhtml-server v0.1.2.

pub mod cssfilter;
pub mod duration;
mod handlers;
pub mod renderer;
pub mod themes;

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use axum::Router;
use axum::extract::{ConnectInfo, Request, State};
use axum::http::StatusCode;
use axum::http::header::{self, HeaderName, HeaderValue};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::any;
use clap::Args;
use serde::Serialize;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use tower_http::catch_panic::CatchPanicLayer;

use self::duration::parse_go_duration;
use self::renderer::{DEFAULT_QUEUE_TIMEOUT, DEFAULT_RENDER_TIMEOUT, SubprocessRenderer};
use self::themes::ThemeManager;

pub const API_VERSION: &str = "v1";
pub const DEFAULT_MAX_MARKDOWN_BYTES: usize = 2 * 1024 * 1024;
const X_REQUEST_ID: HeaderName = HeaderName::from_static("x-request-id");

/// CLI arguments for `mhtml serve`. Flag and environment variable names match
/// `mhtml-server` v0.1.2.
#[derive(Debug, Clone, Args)]
pub struct ServeArgs {
    /// Address to listen on (env: MHTML_LISTEN)
    #[arg(long, value_name = "ADDR")]
    pub listen: Option<String>,

    /// Directory of registered CSS-only external themes (env: MHTML_THEMES_DIR)
    #[arg(long, value_name = "DIR")]
    pub themes_dir: Option<PathBuf>,

    /// Accepted for compatibility with mhtml-server and ignored (env: MHTML_CACHE_DIR)
    #[arg(long, value_name = "DIR")]
    pub cache_dir: Option<PathBuf>,

    /// Optional Bearer token for /v1/* endpoints (env: MHTML_AUTH_TOKEN)
    #[arg(long, value_name = "TOKEN")]
    pub auth_token: Option<String>,

    /// Maximum concurrent mhtml worker processes (env: MHTML_MAX_CONCURRENT)
    #[arg(long, value_name = "N")]
    pub max_concurrent: Option<usize>,

    /// Per-request mhtml render timeout, e.g. 15s (env: MHTML_RENDER_TIMEOUT)
    #[arg(long, value_name = "DURATION")]
    pub render_timeout: Option<String>,

    /// Maximum time waiting for a concurrency slot, e.g. 5s (env: MHTML_QUEUE_TIMEOUT)
    #[arg(long, value_name = "DURATION")]
    pub queue_timeout: Option<String>,

    /// Maximum Markdown input size in bytes (env: MHTML_MAX_MARKDOWN_BYTES)
    #[arg(long, value_name = "BYTES")]
    pub max_markdown_bytes: Option<usize>,

    /// Optional per-IP requests/sec limit on /v1/render; 0 disables (env: MHTML_RATE_LIMIT)
    #[arg(long, value_name = "RPS")]
    pub rate_limit: Option<f64>,

    /// Burst size for per-IP rate limiter (env: MHTML_RATE_LIMIT_BURST)
    #[arg(long, value_name = "N")]
    pub rate_limit_burst: Option<usize>,

    /// Language used when a request omits lang; auto detects the document language (env: MHTML_DEFAULT_LANG)
    #[arg(long, value_name = "LANG")]
    pub default_lang: Option<String>,
}

#[derive(Debug, Clone)]
pub struct ServerConfig {
    pub listen: String,
    pub themes_dir: Option<PathBuf>,
    pub auth_token: String,
    pub default_lang: String,
    pub max_concurrent: usize,
    pub render_timeout: Duration,
    pub queue_timeout: Duration,
    pub max_markdown_bytes: usize,
    pub rate_limit_rps: f64,
    pub rate_limit_burst: usize,
    pub server_version: String,
    pub mhtml_version: String,
    pub exe_path: PathBuf,
}

impl ServeArgs {
    pub fn resolve(self) -> Result<ServerConfig> {
        let listen = self
            .listen
            .or_else(|| non_empty_env("MHTML_LISTEN"))
            .unwrap_or_else(|| "127.0.0.1:8080".to_string());
        let themes_dir = self
            .themes_dir
            .or_else(|| non_empty_env("MHTML_THEMES_DIR").map(PathBuf::from));
        let _cache_dir = self
            .cache_dir
            .or_else(|| non_empty_env("MHTML_CACHE_DIR").map(PathBuf::from));
        let auth_token = self
            .auth_token
            .or_else(|| non_empty_env("MHTML_AUTH_TOKEN"))
            .unwrap_or_default();
        let default_lang = self
            .default_lang
            .or_else(|| non_empty_env("MHTML_DEFAULT_LANG"))
            .unwrap_or_else(|| "auto".to_string());

        if let Err(e) = validate_default_lang(&default_lang) {
            bail!("{e}");
        }

        let default_conc = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1);
        let max_concurrent = self
            .max_concurrent
            .or_else(|| non_empty_env("MHTML_MAX_CONCURRENT").and_then(|v| v.parse().ok()))
            .unwrap_or(default_conc);

        let render_timeout = match self.render_timeout {
            Some(s) => parse_go_duration(&s)
                .map_err(|e| anyhow::anyhow!("invalid --render-timeout: {e}"))?,
            None => non_empty_env("MHTML_RENDER_TIMEOUT")
                .and_then(|v| parse_go_duration(&v).ok())
                .unwrap_or(DEFAULT_RENDER_TIMEOUT),
        };
        let queue_timeout = match self.queue_timeout {
            Some(s) => parse_go_duration(&s)
                .map_err(|e| anyhow::anyhow!("invalid --queue-timeout: {e}"))?,
            None => non_empty_env("MHTML_QUEUE_TIMEOUT")
                .and_then(|v| parse_go_duration(&v).ok())
                .unwrap_or(DEFAULT_QUEUE_TIMEOUT),
        };
        let max_markdown_bytes = self
            .max_markdown_bytes
            .or_else(|| non_empty_env("MHTML_MAX_MARKDOWN_BYTES").and_then(|v| v.parse().ok()))
            .unwrap_or(DEFAULT_MAX_MARKDOWN_BYTES);
        let rate_limit_rps = self
            .rate_limit
            .or_else(|| non_empty_env("MHTML_RATE_LIMIT").and_then(|v| v.parse().ok()))
            .unwrap_or(0.0);
        let rate_limit_burst = self
            .rate_limit_burst
            .or_else(|| non_empty_env("MHTML_RATE_LIMIT_BURST").and_then(|v| v.parse().ok()))
            .unwrap_or(10);

        let pkg_ver = env!("CARGO_PKG_VERSION").to_string();
        let upstream_ver = pkg_ver.split('-').next().unwrap_or(&pkg_ver).to_string();
        let exe_path = std::env::current_exe().context("resolve current executable path")?;

        Ok(ServerConfig {
            listen,
            themes_dir,
            auth_token,
            default_lang,
            max_concurrent,
            render_timeout,
            queue_timeout,
            max_markdown_bytes: if max_markdown_bytes == 0 {
                DEFAULT_MAX_MARKDOWN_BYTES
            } else {
                max_markdown_bytes
            },
            rate_limit_rps,
            rate_limit_burst,
            server_version: pkg_ver,
            mhtml_version: upstream_ver,
            exe_path,
        })
    }
}

fn non_empty_env(key: &str) -> Option<String> {
    std::env::var(key).ok().filter(|v| !v.is_empty())
}

#[derive(Clone)]
pub(crate) struct RequestId(pub String);

#[derive(Clone)]
pub struct AppState {
    pub(crate) server_version: String,
    pub(crate) mhtml_version: String,
    pub(crate) exe_path: PathBuf,
    pub(crate) exe_sha256: String,
    pub(crate) auth_token: String,
    pub(crate) default_lang: String,
    pub(crate) max_markdown_bytes: usize,
    pub(crate) themes: Arc<ThemeManager>,
    pub(crate) renderer: Arc<SubprocessRenderer>,
    pub(crate) limiter: Option<Arc<IpRateLimiter>>,
}

#[derive(Debug, Clone, Serialize)]
pub struct FieldError {
    pub field: String,
    pub message: String,
}

#[derive(Debug, Serialize)]
struct ProblemDetail<'a> {
    #[serde(rename = "type")]
    problem_type: &'static str,
    title: &'a str,
    status: u16,
    #[serde(skip_serializing_if = "str::is_empty")]
    detail: &'a str,
    #[serde(skip_serializing_if = "str::is_empty")]
    instance: &'a str,
    #[serde(skip_serializing_if = "str::is_empty")]
    request_id: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    errors: Option<Vec<FieldError>>,
}

pub(crate) fn problem_response(
    status: StatusCode,
    title: &str,
    detail: &str,
    instance: &str,
    request_id: &str,
    errors: Option<Vec<FieldError>>,
) -> Response {
    let payload = ProblemDetail {
        problem_type: "about:blank",
        title,
        status: status.as_u16(),
        detail,
        instance,
        request_id,
        errors,
    };
    let body = serde_json::to_vec(&payload).unwrap_or_else(|_| b"{}".to_vec());
    let mut resp = (status, body).into_response();
    resp.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/problem+json; charset=utf-8"),
    );
    resp
}

/// Validates a BCP-47 tag matching `^[A-Za-z]{2,3}(-[A-Za-z0-9]{2,8})*$`.
pub fn validate_lang(lang: &str) -> bool {
    let mut parts = lang.split('-');
    let Some(first) = parts.next() else {
        return false;
    };
    if !(2..=3).contains(&first.len()) || !first.bytes().all(|b| b.is_ascii_alphabetic()) {
        return false;
    }
    for sub in parts {
        if !(2..=8).contains(&sub.len()) || !sub.bytes().all(|b| b.is_ascii_alphanumeric()) {
            return false;
        }
    }
    true
}

/// Validates the server-level `--default-lang` value (`auto` or valid BCP-47).
pub fn validate_default_lang(lang: &str) -> Result<(), String> {
    if lang.is_empty() || lang.eq_ignore_ascii_case("auto") || validate_lang(lang) {
        return Ok(());
    }
    Err(format!(
        "invalid default language {lang:?}: use auto or a language tag such as zh-CN or en"
    ))
}

fn is_valid_request_id(id: &str) -> bool {
    let bytes = id.as_bytes();
    if bytes.is_empty() || bytes.len() > 64 {
        return false;
    }
    bytes
        .iter()
        .all(|&b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

fn new_request_id() -> String {
    let mut buf = [0u8; 16];
    let _ = getrandom::fill(&mut buf);
    hex::encode(buf)
}

fn file_sha256(path: &PathBuf) -> Result<String> {
    let bytes = std::fs::read(path).with_context(|| format!("read {}", path.display()))?;
    let mut hasher = Sha256::new();
    hasher.update(&bytes);
    Ok(hex::encode(hasher.finalize()))
}

pub fn build_router(cfg: ServerConfig) -> Result<Router> {
    if let Err(e) = validate_default_lang(&cfg.default_lang) {
        bail!("{e}");
    }
    let themes =
        Arc::new(ThemeManager::new(cfg.themes_dir.as_deref()).map_err(|e| anyhow::anyhow!("{e}"))?);
    themes.check_ready().map_err(|e| anyhow::anyhow!("{e}"))?;

    let exe_sha256 = file_sha256(&cfg.exe_path)?;
    let renderer = Arc::new(SubprocessRenderer::new(
        cfg.exe_path.clone(),
        cfg.mhtml_version.clone(),
        Arc::clone(&themes),
        cfg.max_concurrent,
        cfg.render_timeout,
        cfg.queue_timeout,
    ));

    let limiter = if cfg.rate_limit_rps > 0.0 {
        let burst = if cfg.rate_limit_burst == 0 {
            (cfg.rate_limit_rps as usize).max(1)
        } else {
            cfg.rate_limit_burst
        };
        Some(Arc::new(IpRateLimiter::new(cfg.rate_limit_rps, burst)))
    } else {
        None
    };

    let state = AppState {
        server_version: cfg.server_version,
        mhtml_version: cfg.mhtml_version,
        exe_path: cfg.exe_path,
        exe_sha256,
        auth_token: cfg.auth_token,
        default_lang: cfg.default_lang,
        max_markdown_bytes: cfg.max_markdown_bytes,
        themes,
        renderer,
        limiter,
    };

    let render_route = Router::new()
        .route("/v1/render", any(handlers::handle_render))
        // The handler reads the body itself with the configured limit
        // (max_markdown_bytes + CSS + overhead). Axum's Multipart extractor would
        // otherwise re-apply its default 2 MiB limit to the rebuilt request.
        .layer(axum::extract::DefaultBodyLimit::disable())
        .layer(middleware::from_fn_with_state(
            state.clone(),
            rate_limit_middleware,
        ));

    let v1_routes = Router::new()
        .route("/v1/version", any(handlers::handle_version))
        .route("/v1/themes", any(handlers::handle_themes))
        .merge(render_route)
        .layer(middleware::from_fn_with_state(
            state.clone(),
            auth_middleware,
        ));

    let app = Router::new()
        .route("/healthz", any(handlers::handle_healthz))
        .route("/readyz", any(handlers::handle_readyz))
        .merge(v1_routes)
        .fallback(handlers::handle_not_found)
        .with_state(state)
        .layer(CatchPanicLayer::new())
        .layer(middleware::from_fn(request_id_middleware));

    Ok(app)
}

async fn request_id_middleware(mut req: Request, next: Next) -> Response {
    let req_id = req
        .headers()
        .get(&X_REQUEST_ID)
        .and_then(|v| v.to_str().ok())
        .filter(|s| is_valid_request_id(s))
        .map(str::to_string)
        .unwrap_or_else(new_request_id);

    req.extensions_mut().insert(RequestId(req_id.clone()));
    let mut resp = next.run(req).await;
    if let Ok(hv) = HeaderValue::from_str(&req_id) {
        resp.headers_mut().insert(X_REQUEST_ID, hv);
    }
    resp
}

async fn auth_middleware(State(state): State<AppState>, req: Request, next: Next) -> Response {
    if !state.auth_token.is_empty() {
        let req_id = req
            .extensions()
            .get::<RequestId>()
            .map(|r| r.0.clone())
            .unwrap_or_default();
        let path = req.uri().path().to_string();
        let auth = req
            .headers()
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        let Some(got) = auth.strip_prefix("Bearer ") else {
            let mut resp = problem_response(
                StatusCode::UNAUTHORIZED,
                "Unauthorized",
                "missing or invalid Bearer token",
                &path,
                &req_id,
                None,
            );
            resp.headers_mut().insert(
                header::WWW_AUTHENTICATE,
                HeaderValue::from_static("Bearer realm=\"mhtml-server\""),
            );
            return resp;
        };
        let eq: bool = got.as_bytes().ct_eq(state.auth_token.as_bytes()).into();
        if !eq {
            let mut resp = problem_response(
                StatusCode::UNAUTHORIZED,
                "Unauthorized",
                "invalid Bearer token",
                &path,
                &req_id,
                None,
            );
            resp.headers_mut().insert(
                header::WWW_AUTHENTICATE,
                HeaderValue::from_static("Bearer realm=\"mhtml-server\""),
            );
            return resp;
        }
    }
    next.run(req).await
}

async fn rate_limit_middleware(
    State(state): State<AppState>,
    req: Request,
    next: Next,
) -> Response {
    if let Some(limiter) = &state.limiter {
        let ip = req
            .extensions()
            .get::<ConnectInfo<SocketAddr>>()
            .map(|ci| ci.0.ip())
            .unwrap_or_else(|| IpAddr::from([127, 0, 0, 1]));
        if !limiter.allow(ip) {
            let req_id = req
                .extensions()
                .get::<RequestId>()
                .map(|r| r.0.clone())
                .unwrap_or_default();
            let path = req.uri().path().to_string();
            let mut resp = problem_response(
                StatusCode::TOO_MANY_REQUESTS,
                "Too Many Requests",
                "rate limit exceeded",
                &path,
                &req_id,
                None,
            );
            resp.headers_mut()
                .insert(header::RETRY_AFTER, HeaderValue::from_static("1"));
            return resp;
        }
    }
    next.run(req).await
}

struct TokenBucket {
    tokens: f64,
    last_seen: Instant,
}

pub(crate) struct IpRateLimiter {
    rps: f64,
    burst: f64,
    buckets: Mutex<HashMap<IpAddr, TokenBucket>>,
}

impl IpRateLimiter {
    fn new(rps: f64, burst: usize) -> Self {
        Self {
            rps,
            burst: burst as f64,
            buckets: Mutex::new(HashMap::new()),
        }
    }

    fn allow(&self, ip: IpAddr) -> bool {
        let mut guard = self.buckets.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        if guard.len() > 4096 {
            guard.retain(|_, b| {
                now.saturating_duration_since(b.last_seen) <= Duration::from_secs(300)
            });
        }
        let b = guard.entry(ip).or_insert_with(|| TokenBucket {
            tokens: self.burst,
            last_seen: now,
        });
        let elapsed = now.saturating_duration_since(b.last_seen).as_secs_f64();
        b.last_seen = now;
        b.tokens = (b.tokens + elapsed * self.rps).min(self.burst);
        if b.tokens < 1.0 {
            return false;
        }
        b.tokens -= 1.0;
        true
    }
}

/// Entry point for `mhtml serve`.
pub fn run(args: ServeArgs) -> Result<()> {
    let cfg = args.resolve()?;
    let listen_addr = cfg.listen.clone();
    let auth_enabled = !cfg.auth_token.is_empty();
    let max_conc = cfg.max_concurrent;
    let themes_dir = cfg
        .themes_dir
        .as_ref()
        .map(|p| p.display().to_string())
        .unwrap_or_default();
    let router = build_router(cfg)?;

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("create tokio runtime")?;

    rt.block_on(async move {
        let listener = tokio::net::TcpListener::bind(&listen_addr)
            .await
            .with_context(|| format!("bind {listen_addr}"))?;
        eprintln!(
            "mhtml serve listening on {listen_addr} (auth_enabled={auth_enabled}, max_concurrent={max_conc}, themes_dir={themes_dir:?})"
        );
        axum::serve(
            listener,
            router.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .with_graceful_shutdown(shutdown_signal())
        .await
        .context("HTTP server error")
    })
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut sig) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            sig.recv().await;
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
    eprintln!("shutting down gracefully...");
}
