//! Unified composable Web management gateway without business library dependencies.
#![forbid(unsafe_code)]
use async_trait::async_trait;
use axum::{
    Json, Router,
    body::Body,
    extract::State,
    http::{HeaderMap, HeaderValue, Method, Request, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Redirect, Response},
    routing::get,
};
use datahub_app::{Composition, Demand, Endpoint, Result, invalid};
use datahub_config::{Mode, PlatformRuntime, namespace_scope_allows, read_secret_file};
use modorch::{
    ComponentConfig, ComponentDescriptor, ComponentRef, FrameworkError, FrameworkResult, Initiator,
    InitiatorFactory, Lifecycle, RuntimeContext, SetupContext, ShutdownContext,
};
use serde::Serialize;
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{
    net::SocketAddr,
    path::PathBuf,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
};
use tokio::net::TcpSocket;
use tokio_util::sync::CancellationToken;

pub const MANAGEMENT_WEB_ID: &str = "management-web";

pub type RouterSlot = Arc<Mutex<Option<Router>>>;
pub type RouterBuilder = Arc<dyn Fn(&RuntimeContext) -> Router + Send + Sync>;
pub type RouterWrapper = Arc<dyn Fn(Router) -> Router + Send + Sync>;

/// Service module plugged into the unified Web console.
#[derive(Clone)]
pub struct WebContribution {
    pub service: &'static str,
    pub requires: Vec<ComponentRef>,
    pub slot: Option<RouterSlot>,
    pub builder: Option<RouterBuilder>,
    pub wrapper: Option<RouterWrapper>,
}

/// Shared read-only listener status for observation.
#[derive(Default)]
pub struct WebListenerStatus {
    address: Mutex<Option<SocketAddr>>,
}
impl WebListenerStatus {
    pub fn address(&self) -> Option<SocketAddr> {
        *self.address.lock().unwrap()
    }
}

pub struct WebGatewayPlan {
    listen: SocketAddr,
    bearer_token_env: Option<String>,
    bearer_token_file: Option<PathBuf>,
    platform: Option<PlatformRuntime>,
    application_name: String,
    contributions: Vec<WebContribution>,
}

impl WebGatewayPlan {
    pub fn new(
        listen: SocketAddr,
        bearer_token_env: Option<String>,
        application_name: String,
        contributions: Vec<WebContribution>,
    ) -> Result<Self> {
        if contributions.is_empty() {
            return Err(invalid(
                "unified Web gateway requires at least one service contribution",
            ));
        }
        Ok(Self {
            listen,
            bearer_token_env,
            bearer_token_file: None,
            platform: None,
            application_name,
            contributions,
        })
    }

    pub fn with_bearer_token_file(mut self, file: Option<PathBuf>) -> Self {
        self.bearer_token_file = file;
        self
    }

    pub fn with_platform(mut self, platform: Option<PlatformRuntime>) -> Self {
        self.platform = platform;
        self
    }

    pub fn register(self, composition: &mut Composition) -> Result<Arc<WebListenerStatus>> {
        composition.require(Demand {
            tasks: 4,
            timers: 0,
            owner_tasks: 4,
            ..Default::default()
        })?;
        composition.endpoint("management", self.listen);
        let status = Arc::new(WebListenerStatus::default());
        let services: Vec<&'static str> = self.contributions.iter().map(|c| c.service).collect();
        let factory = WebGatewayFactory {
            listen: self.listen,
            bearer_token_env: self.bearer_token_env,
            bearer_token_file: self.bearer_token_file,
            platform: self.platform,
            application_name: self.application_name,
            services,
            contributions: self.contributions,
            status: Arc::clone(&status),
        };
        composition.builder().register_initiator(factory)?;
        composition.enable_initiator(MANAGEMENT_WEB_ID);
        let observed = Arc::clone(&status);
        composition.observe(move |app| {
            if !app.health().ready {
                return Err(invalid("management web gateway not Ready"));
            }
            let address = observed
                .address()
                .ok_or_else(|| invalid("management web listener address missing"))?;
            Ok(vec![Endpoint {
                protocol: "management",
                address,
            }])
        });
        Ok(status)
    }
}

struct WebGatewayFactory {
    listen: SocketAddr,
    bearer_token_env: Option<String>,
    bearer_token_file: Option<PathBuf>,
    platform: Option<PlatformRuntime>,
    application_name: String,
    services: Vec<&'static str>,
    contributions: Vec<WebContribution>,
    status: Arc<WebListenerStatus>,
}

impl WebGatewayFactory {
    fn descriptor(&self) -> ComponentDescriptor {
        let mut d = ComponentDescriptor::new(ComponentRef::initiator(MANAGEMENT_WEB_ID));
        for c in &self.contributions {
            d.requires.extend(c.requires.iter().cloned());
        }
        d
    }
}

impl InitiatorFactory for WebGatewayFactory {
    fn descriptor(&self) -> ComponentDescriptor {
        self.descriptor()
    }
    fn create(&self, _: &ComponentConfig) -> FrameworkResult<Box<dyn Initiator>> {
        Ok(Box::new(WebGatewayInitiator {
            listen: self.listen,
            bearer_token_env: self.bearer_token_env.clone(),
            bearer_token_file: self.bearer_token_file.clone(),
            platform: self.platform.clone(),
            application_name: self.application_name.clone(),
            services: self.services.clone(),
            contributions: self.contributions.clone(),
            status: Arc::clone(&self.status),
            socket: None,
            token_sha256: None,
            ready: Arc::new(AtomicBool::new(false)),
            stop: CancellationToken::new(),
        }))
    }
}

struct WebGatewayInitiator {
    listen: SocketAddr,
    bearer_token_env: Option<String>,
    bearer_token_file: Option<PathBuf>,
    platform: Option<PlatformRuntime>,
    application_name: String,
    services: Vec<&'static str>,
    contributions: Vec<WebContribution>,
    status: Arc<WebListenerStatus>,
    socket: Option<TcpSocket>,
    token_sha256: Option<[u8; 32]>,
    ready: Arc<AtomicBool>,
    stop: CancellationToken,
}

#[async_trait]
impl Lifecycle for WebGatewayInitiator {
    async fn setup(&mut self, _: &SetupContext) -> FrameworkResult<()> {
        if let Some(platform) = &self.platform {
            self.token_sha256 = Some(platform.control_secret.sha256());
        } else if let Some(path) = &self.bearer_token_file {
            let secret =
                read_secret_file(path).map_err(|e| FrameworkError::InvalidConfig(e.to_string()))?;
            if secret.as_str().len() > 256 {
                return Err(FrameworkError::InvalidConfig(
                    "management bearer token file must be <= 256 bytes".into(),
                ));
            }
            self.token_sha256 = Some(secret.sha256());
        } else if let Some(env_name) = &self.bearer_token_env {
            let value = std::env::var(env_name).map_err(|_| {
                FrameworkError::InvalidConfig(format!(
                    "missing management bearer token environment variable: {env_name}"
                ))
            })?;
            if value.len() < 16
                || value.len() > 256
                || !value.bytes().all(|b| (0x21..=0x7e).contains(&b))
            {
                return Err(FrameworkError::InvalidConfig(
                    "management bearer token must be 16..=256 printable ASCII bytes without whitespace"
                        .into(),
                ));
            }
            let digest: [u8; 32] = Sha256::digest(value.as_bytes()).into();
            self.token_sha256 = Some(digest);
        }
        let socket = if self.listen.is_ipv4() {
            TcpSocket::new_v4()
        } else {
            TcpSocket::new_v6()
        }
        .map_err(|e| {
            FrameworkError::InvalidConfig(format!("cannot create management web socket: {e}"))
        })?;
        socket.set_reuseaddr(true).map_err(|e| {
            FrameworkError::InvalidConfig(format!("cannot configure management web socket: {e}"))
        })?;
        socket.bind(self.listen).map_err(|e| {
            FrameworkError::InvalidConfig(format!("cannot bind management web socket: {e}"))
        })?;
        let bound = socket.local_addr().map_err(|_| {
            FrameworkError::InvalidConfig("cannot read management web listener address".into())
        })?;
        *self.status.address.lock().unwrap() = Some(bound);
        self.socket = Some(socket);
        Ok(())
    }

    async fn begin_shutdown(&mut self, _: &ShutdownContext) -> FrameworkResult<()> {
        self.ready.store(false, Ordering::Release);
        self.stop.cancel();
        Ok(())
    }

    async fn teardown(&mut self, _: &ShutdownContext) -> FrameworkResult<()> {
        self.ready.store(false, Ordering::Release);
        self.socket.take();
        *self.status.address.lock().unwrap() = None;
        Ok(())
    }
}

#[derive(Clone)]
struct SecurityState {
    token_sha256: Option<[u8; 32]>,
    mode: Mode,
    super_console_enabled: bool,
    namespace_scope: Option<String>,
}

#[derive(Clone, Serialize)]
struct Capabilities {
    services: Vec<&'static str>,
    auth_required: bool,
    application: String,
    mode: &'static str,
    super_console_enabled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    instance_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    namespace_scope: Option<String>,
}

#[derive(Clone)]
struct HealthState {
    ready: Arc<AtomicBool>,
    stop: CancellationToken,
    mode: &'static str,
}

async fn health_ready(State(state): State<HealthState>) -> Response {
    if state.ready.load(Ordering::Acquire) && !state.stop.is_cancelled() {
        (
            StatusCode::OK,
            Json(json!({ "ready": true, "mode": state.mode })),
        )
            .into_response()
    } else {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "ready": false })),
        )
            .into_response()
    }
}

#[async_trait]
impl Initiator for WebGatewayInitiator {
    fn descriptor(&self) -> ComponentDescriptor {
        let mut d = ComponentDescriptor::new(ComponentRef::initiator(MANAGEMENT_WEB_ID));
        for c in &self.contributions {
            d.requires.extend(c.requires.iter().cloned());
        }
        d
    }

    async fn activate_ingress(&mut self, ctx: &RuntimeContext) -> FrameworkResult<()> {
        let listener = self.socket.take().unwrap().listen(1024).map_err(|e| {
            FrameworkError::InvalidConfig(format!("cannot listen on management web socket: {e}"))
        })?;
        let mode = if self.platform.is_some() {
            Mode::Integrated
        } else {
            Mode::Standalone
        };
        let mode_str = match mode {
            Mode::Integrated => "integrated",
            Mode::Standalone => "standalone",
        };
        let super_console_enabled = self
            .platform
            .as_ref()
            .is_none_or(|p| p.super_console_enabled);
        let caps = Capabilities {
            services: self.services.clone(),
            auth_required: self.token_sha256.is_some(),
            application: self.application_name.clone(),
            mode: mode_str,
            super_console_enabled,
            instance_id: self
                .platform
                .as_ref()
                .map(|p| p.startup.instance_id.clone()),
            namespace_scope: self
                .platform
                .as_ref()
                .map(|p| p.startup.namespace_scope.clone()),
        };
        let health_state = HealthState {
            ready: Arc::clone(&self.ready),
            stop: self.stop.clone(),
            mode: mode_str,
        };
        let mut router = Router::new()
            .route(
                "/health/ready",
                get({
                    let health_state = health_state.clone();
                    move || health_ready(State(health_state.clone()))
                }),
            )
            .route("/", get(web_index_root))
            .route("/manage", get(|| async { Redirect::to("manage/") }))
            .route("/manage/", get(web_index_manage))
            .route("/manage/shell.js", get(web_shell_js))
            .route("/manage/style.css", get(web_style_css))
            .route(
                "/api/v1/capabilities",
                get({
                    let caps = caps.clone();
                    move || async move { Json(caps) }
                }),
            )
            .route(
                "/api/v1/auth/verify",
                get(|| async { Json(json!({ "ok": true })) }),
            );

        for contribution in &self.contributions {
            let mut contribution_router = Router::new();
            let mut has_routes = false;
            if let Some(slot) = &contribution.slot {
                let sub = slot.lock().unwrap().take().ok_or_else(|| {
                    FrameworkError::InvalidConfig(format!(
                        "management sub-router slot for {} was not initialized",
                        contribution.service
                    ))
                })?;
                contribution_router = contribution_router.merge(sub);
                has_routes = true;
            }
            if let Some(builder) = &contribution.builder {
                contribution_router = contribution_router.merge(builder(ctx));
                has_routes = true;
            }
            if has_routes {
                if let Some(wrapper) = &contribution.wrapper {
                    contribution_router = wrapper(contribution_router);
                }
                router = router.merge(contribution_router);
            }
        }

        let sec_state = SecurityState {
            token_sha256: self.token_sha256,
            mode,
            super_console_enabled,
            namespace_scope: self
                .platform
                .as_ref()
                .map(|p| p.startup.namespace_scope.clone()),
        };
        let router = router.layer(middleware::from_fn_with_state(sec_state, security_guard));
        let stop = self.stop.clone();
        self.ready.store(true, Ordering::Release);
        tracing::info!(
            listen = %self.listen,
            services = ?self.services,
            mode = mode_str,
            super_console_enabled,
            auth_required = self.token_sha256.is_some(),
            "unified management web gateway listening"
        );
        ctx.tasks.spawn(move |shutdown| async move {
            axum::serve(listener, router)
                .with_graceful_shutdown(async move {
                    tokio::select! { _ = stop.cancelled() => {}, _ = shutdown.cancelled() => {} }
                })
                .await
                .map_err(|_| {
                    FrameworkError::InvalidConfig("unified management web server failed".into())
                })?;
            Ok(())
        })?;
        Ok(())
    }
}

async fn security_guard(
    State(state): State<SecurityState>,
    request: Request<Body>,
    next: Next,
) -> Response {
    let path = request.uri().path().to_owned();
    if path == "/health/ready" {
        return next.run(request).await;
    }
    if matches!(state.mode, Mode::Integrated)
        && !state.super_console_enabled
        && (path == "/" || path == "/manage" || path.starts_with("/manage/"))
    {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "super console disabled", "code": "NOT_FOUND" })),
        )
            .into_response();
    }
    let public_caps = path == "/api/v1/capabilities"
        && (matches!(state.mode, Mode::Standalone) || state.super_console_enabled);
    if path.starts_with("/api/v1/") && !public_caps {
        if let Some(expected) = state.token_sha256 {
            let provided = request
                .headers()
                .get(header::AUTHORIZATION)
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.strip_prefix("Bearer "));
            let authorized = provided.is_some_and(|token| {
                let actual: [u8; 32] = Sha256::digest(token.as_bytes()).into();
                constant_time_eq(&expected, &actual)
            });
            if !authorized {
                return (
                    StatusCode::UNAUTHORIZED,
                    Json(json!({
                        "error": "管理口令无效或未提供",
                        "code": "UNAUTHORIZED"
                    })),
                )
                    .into_response();
            }
        }
        let method = request.method().clone();
        if method != Method::GET && method != Method::HEAD && !same_origin(request.headers()) {
            return (
                StatusCode::FORBIDDEN,
                Json(json!({"error": "cross-origin management writes are not allowed"})),
            )
                .into_response();
        }
        if matches!(state.mode, Mode::Integrated)
            && let Some(rest) = path.strip_prefix("/api/v1/namespaces/")
        {
            let ns = rest.split('/').next().unwrap_or("");
            if !state
                .namespace_scope
                .as_deref()
                .is_some_and(|scope| namespace_scope_allows(scope, ns))
            {
                return (
                    StatusCode::FORBIDDEN,
                    Json(json!({
                        "error": "namespace is outside instance namespaceScope",
                        "code": "NAMESPACE_OUT_OF_SCOPE"
                    })),
                )
                    .into_response();
            }
            if let Some(verified_ns) = request.headers().get("x-magic-verified-namespace")
                && verified_ns.to_str().ok() != Some(ns)
            {
                return (
                    StatusCode::FORBIDDEN,
                    Json(json!({
                        "error": "verified namespace header mismatch",
                        "code": "NAMESPACE_MISMATCH"
                    })),
                )
                    .into_response();
            }
            if method != Method::GET && method != Method::HEAD {
                let subject = request
                    .headers()
                    .get("x-magic-verified-subject")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("control-plane");
                let account_id = request
                    .headers()
                    .get("x-magic-verified-account-id")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("-");
                tracing::info!(
                    namespace = ns,
                    method = %method,
                    path = %path,
                    subject,
                    account_id,
                    "integrated tenant management mutation"
                );
            }
        }
    }
    next.run(request).await
}

fn constant_time_eq(a: &[u8; 32], b: &[u8; 32]) -> bool {
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn same_origin(headers: &HeaderMap) -> bool {
    if headers
        .get("sec-fetch-site")
        .is_some_and(|site| site == "cross-site")
    {
        return false;
    }
    let Some(origin) = headers.get(header::ORIGIN) else {
        return true;
    };
    let Some(host) = headers.get(header::HOST).and_then(|v| v.to_str().ok()) else {
        return false;
    };
    origin.to_str().is_ok_and(|origin| {
        ["http://", "https://"]
            .iter()
            .any(|scheme| origin.strip_prefix(scheme) == Some(host))
    })
}

pub fn asset_response(content_type: &'static str, body: &'static str) -> Response {
    let mut headers = HeaderMap::new();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(
            "default-src 'none'; script-src 'self'; style-src 'self'; connect-src 'self'; img-src 'self'; base-uri 'none'; frame-ancestors 'none'; form-action 'self'",
        ),
    );
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    (StatusCode::OK, headers, body).into_response()
}

async fn web_index_manage() -> Response {
    asset_response(
        "text/html; charset=utf-8",
        include_str!("../web/index.html"),
    )
}

async fn web_index_root() -> Response {
    static ROOT_HTML: OnceLock<String> = OnceLock::new();
    let html = ROOT_HTML.get_or_init(|| {
        include_str!("../web/index.html")
            .replace("./style.css", "./manage/style.css")
            .replace("./shell.js", "./manage/shell.js")
            .replace("href=\"./\"", "href=\"./manage/\"")
    });
    asset_response("text/html; charset=utf-8", html)
}

async fn web_shell_js() -> Response {
    asset_response(
        "text/javascript; charset=utf-8",
        include_str!("../web/shell.js"),
    )
}

async fn web_style_css() -> Response {
    asset_response("text/css; charset=utf-8", include_str!("../web/style.css"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn constant_time_compare_and_same_origin_enforced() {
        let a: [u8; 32] = Sha256::digest(b"secret-token-123456").into();
        let b: [u8; 32] = Sha256::digest(b"secret-token-123456").into();
        let c: [u8; 32] = Sha256::digest(b"other-token-1234567").into();
        assert!(constant_time_eq(&a, &b));
        assert!(!constant_time_eq(&a, &c));

        let mut headers = HeaderMap::new();
        headers.insert(
            header::HOST,
            HeaderValue::from_static("192.168.11.247:25433"),
        );
        headers.insert(
            header::ORIGIN,
            HeaderValue::from_static("http://192.168.11.247:25433"),
        );
        assert!(same_origin(&headers));

        headers.insert(
            header::ORIGIN,
            HeaderValue::from_static("http://evil.example"),
        );
        assert!(!same_origin(&headers));
    }
}
