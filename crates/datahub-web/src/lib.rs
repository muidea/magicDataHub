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
use datahub_app::{
    Composition, Demand, Endpoint, Result,
    cas_auth::{CasAuthError, CasPrincipal, CasRuntimeAuth},
    invalid,
};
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

const SCOPE_IDENTITY_READ: &str = "magicdatahub.usage.identity.read";
const SCOPE_SOURCES_READ: &str = "magicdatahub.usage.sources.read";
const SCOPE_SOURCES_WRITE: &str = "magicdatahub.usage.sources.write";
const SCOPE_DATABASES_READ: &str = "magicdatahub.usage.databases.read";
const SCOPE_SQL_QUERY: &str = "magicdatahub.usage.sql.query";
const SCOPE_MQTT_READ: &str = "magicdatahub.usage.mqtt.read";
const SCOPE_MQTT_WRITE: &str = "magicdatahub.usage.mqtt.write";
const SCOPE_ADMIN_READ: &str = "magicdatahub.management.admin.read";
const SCOPE_ADMIN_WRITE: &str = "magicdatahub.management.admin.write";

const HUMAN_OAUTH_SCOPES: &[&str] = &[
    "openid",
    SCOPE_IDENTITY_READ,
    SCOPE_SOURCES_READ,
    SCOPE_SOURCES_WRITE,
    SCOPE_DATABASES_READ,
    SCOPE_SQL_QUERY,
    SCOPE_MQTT_READ,
    SCOPE_MQTT_WRITE,
    SCOPE_ADMIN_READ,
    SCOPE_ADMIN_WRITE,
];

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
    cas_auth: Option<CasRuntimeAuth>,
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
            cas_auth: None,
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

    pub fn with_cas_auth(mut self, cas_auth: Option<CasRuntimeAuth>) -> Self {
        self.cas_auth = cas_auth;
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
            cas_auth: self.cas_auth,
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
    cas_auth: Option<CasRuntimeAuth>,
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
            cas_auth: self.cas_auth.clone(),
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
    cas_auth: Option<CasRuntimeAuth>,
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
        if self.platform.is_some() {
            if self.cas_auth.is_none() {
                return Err(FrameworkError::InvalidConfig(
                    "integrated web gateway requires CAS JWKS verifier".into(),
                ));
            }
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
    cas_auth: Option<CasRuntimeAuth>,
    resource_audience: String,
    namespace_scope: Option<String>,
}

#[derive(Clone, Serialize)]
struct Capabilities {
    services: Vec<&'static str>,
    auth_required: bool,
    application: String,
    mode: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    default_namespace: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    oauth_issuer: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    namespace_scope: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pgwire_host_port: Option<u16>,
    pgwire_tls_required: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    mqtt_host_port: Option<u16>,
    sso_enabled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    oauth_client_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    oauth_client_namespace: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    oauth_authorize_path: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    oauth_token_path: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    oauth_scopes: Option<Vec<&'static str>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    resource_audience: Option<String>,
}

#[derive(Clone)]
struct ConnectionGuide {
    default_namespace: Option<String>,
    pgwire_host_port: Option<u16>,
    pgwire_tls_required: bool,
    mqtt_host_port: Option<u16>,
}

#[derive(Clone)]
struct AuthMeState {
    mode: Mode,
    guide: ConnectionGuide,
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

async fn auth_me(State(state): State<AuthMeState>, request: Request<Body>) -> Response {
    let guide = json!({
        "defaultNamespace": state.guide.default_namespace,
        "pgwireHostPort": state.guide.pgwire_host_port,
        "pgwireTlsRequired": state.guide.pgwire_tls_required,
        "mqttHostPort": state.guide.mqtt_host_port,
        "mqttWsPath": "/mqtt",
    });
    if matches!(state.mode, Mode::Standalone) {
        return (
            StatusCode::OK,
            Json(json!({
                "mode": "standalone",
                "subject": "standalone-admin",
                "namespace": "default",
                "activeNamespace": "default",
                "namespaceScope": "*",
                "scopes": [],
                "isPlatformAdmin": true,
                "availableNamespaces": ["default"],
                "capabilities": {
                    "sourcesRead": true,
                    "sourcesWrite": true,
                    "databasesRead": true,
                    "sqlQuery": true,
                    "mqttRead": true,
                    "mqttWrite": true,
                    "adminRead": true,
                    "adminWrite": true
                },
                "connectionGuide": guide
            })),
        )
            .into_response();
    }
    let Some(principal) = request.extensions().get::<CasPrincipal>() else {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": "unauthenticated", "code": "UNAUTHORIZED" })),
        )
            .into_response();
    };
    let admin_read =
        principal.has_scope(SCOPE_ADMIN_READ) || principal.has_scope(SCOPE_ADMIN_WRITE);
    let admin_write = principal.has_scope(SCOPE_ADMIN_WRITE);
    let mut available_namespaces = Vec::new();
    if !principal.active_namespace.is_empty() {
        available_namespaces.push(principal.active_namespace.clone());
    }
    if !principal.namespace.is_empty()
        && !available_namespaces
            .iter()
            .any(|ns| ns == &principal.namespace)
    {
        available_namespaces.push(principal.namespace.clone());
    }
    if principal.namespace_scope != "*" && !principal.namespace_scope.is_empty() {
        for part in principal.namespace_scope.split(',') {
            let trimmed = part.trim();
            if !trimmed.is_empty() && !available_namespaces.iter().any(|ns| ns == trimmed) {
                available_namespaces.push(trimmed.to_owned());
            }
        }
    }
    (
        StatusCode::OK,
        Json(json!({
            "mode": "integrated",
            "subject": principal.subject,
            "namespace": principal.namespace,
            "activeNamespace": principal.active_namespace,
            "namespaceScope": principal.namespace_scope,
            "scopes": principal.scopes,
            "isPlatformAdmin": admin_read,
            "availableNamespaces": available_namespaces,
            "capabilities": {
                "sourcesRead": admin_read || principal.has_scope(SCOPE_SOURCES_READ) || principal.has_scope(SCOPE_SOURCES_WRITE),
                "sourcesWrite": admin_write || principal.has_scope(SCOPE_SOURCES_WRITE),
                "databasesRead": admin_read || principal.has_scope(SCOPE_DATABASES_READ) || principal.has_scope(SCOPE_SOURCES_READ),
                "sqlQuery": admin_read || principal.has_scope(SCOPE_SQL_QUERY),
                "mqttRead": admin_read || principal.has_scope(SCOPE_MQTT_READ) || principal.has_scope(SCOPE_MQTT_WRITE),
                "mqttWrite": admin_write || principal.has_scope(SCOPE_MQTT_WRITE),
                "adminRead": admin_read,
                "adminWrite": admin_write
            },
            "connectionGuide": guide
        })),
    )
        .into_response()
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
        let sso_client_id = if matches!(mode, Mode::Integrated) {
            self.platform
                .as_ref()
                .and_then(|p| p.oauth_client_id.as_deref())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        } else {
            None
        };
        let sso_enabled = sso_client_id.is_some();
        let caps = Capabilities {
            services: self.services.clone(),
            auth_required: matches!(mode, Mode::Integrated) || self.token_sha256.is_some(),
            application: self.application_name.clone(),
            mode: mode_str,
            default_namespace: self.platform.as_ref().map(|p| p.default_namespace.clone()),
            oauth_issuer: self.platform.as_ref().map(|p| p.oauth_issuer.clone()),
            namespace_scope: self.platform.as_ref().map(|p| p.namespace_scope.clone()),
            pgwire_host_port: self.platform.as_ref().and_then(|p| p.pgwire_host_port),
            pgwire_tls_required: self
                .platform
                .as_ref()
                .is_some_and(PlatformRuntime::pgwire_tls_required),
            mqtt_host_port: self.platform.as_ref().and_then(|p| p.mqtt_host_port),
            sso_enabled,
            oauth_client_id: sso_client_id,
            oauth_client_namespace: sso_enabled
                .then(|| self.platform.as_ref().map(|p| p.default_namespace.clone()))
                .flatten(),
            oauth_authorize_path: sso_enabled.then_some("/oauth/authorize"),
            oauth_token_path: sso_enabled.then_some("/oauth/token"),
            oauth_scopes: sso_enabled.then(|| HUMAN_OAUTH_SCOPES.to_vec()),
            resource_audience: sso_enabled
                .then(|| self.platform.as_ref().map(|p| p.resource_audience.clone()))
                .flatten(),
        };
        let auth_me_state = AuthMeState {
            mode,
            guide: ConnectionGuide {
                default_namespace: self.platform.as_ref().map(|p| p.default_namespace.clone()),
                pgwire_host_port: self.platform.as_ref().and_then(|p| p.pgwire_host_port),
                pgwire_tls_required: self
                    .platform
                    .as_ref()
                    .is_some_and(PlatformRuntime::pgwire_tls_required),
                mqtt_host_port: self.platform.as_ref().and_then(|p| p.mqtt_host_port),
            },
        };
        let health_state = HealthState {
            ready: Arc::clone(&self.ready),
            stop: self.stop.clone(),
            mode: mode_str,
        };
        let mut app_router = Router::new()
            .route("/", get(web_index_root))
            .route("/manage", get(|| async { Redirect::to("manage/") }))
            .route("/manage/", get(web_index_manage))
            .route("/manage/shell.js", get(web_shell_js))
            .route("/manage/style.css", get(web_style_css))
            .route("/shell.js", get(web_shell_js))
            .route("/style.css", get(web_style_css))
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
            )
            .route("/api/v1/auth/me", get(auth_me).with_state(auth_me_state));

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
                app_router = app_router.merge(contribution_router);
            }
        }

        let sec_state = SecurityState {
            token_sha256: self.token_sha256,
            mode,
            cas_auth: self.cas_auth.clone(),
            resource_audience: self
                .platform
                .as_ref()
                .map(|p| p.resource_audience.clone())
                .unwrap_or_else(|| datahub_config::DEFAULT_RESOURCE_AUDIENCE.to_owned()),
            namespace_scope: self.platform.as_ref().map(|p| p.namespace_scope.clone()),
        };

        let router = Router::new()
            .route(
                "/health/ready",
                get({
                    let health_state = health_state.clone();
                    move || health_ready(State(health_state.clone()))
                }),
            )
            .merge(app_router.clone())
            .route("/datahub/", get(web_index_root))
            .nest("/datahub", app_router)
            .layer(middleware::from_fn_with_state(sec_state, security_guard));

        let stop = self.stop.clone();
        self.ready.store(true, Ordering::Release);
        tracing::info!(
            listen = %self.listen,
            services = ?self.services,
            mode = mode_str,
            auth_required = matches!(mode, Mode::Integrated) || self.token_sha256.is_some(),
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

fn normalized_app_path(path: &str) -> &str {
    if path == "/datahub" {
        return "/";
    }
    if let Some(rest) = path.strip_prefix("/datahub/") {
        let stripped = &path["/datahub".len()..];
        if rest.is_empty() { "/" } else { stripped }
    } else {
        path
    }
}

fn authorize_integrated_request(
    principal: &CasPrincipal,
    path: &str,
    method: &Method,
    instance_scope: Option<&str>,
) -> std::result::Result<(), (StatusCode, &'static str, &'static str)> {
    let is_read = *method == Method::GET || *method == Method::HEAD;
    let admin_read =
        principal.has_scope(SCOPE_ADMIN_READ) || principal.has_scope(SCOPE_ADMIN_WRITE);
    let admin_write = principal.has_scope(SCOPE_ADMIN_WRITE);

    if path == "/api/v1/auth/me" || path == "/api/v1/auth/verify" {
        if admin_read || principal.has_scope(SCOPE_IDENTITY_READ) {
            return Ok(());
        }
        return Err((
            StatusCode::FORBIDDEN,
            "FORBIDDEN",
            "missing identity.read scope",
        ));
    }

    if let Some(rest) = path.strip_prefix("/api/v1/namespaces/") {
        let mut segments = rest.split('/');
        let ns = segments.next().unwrap_or("");
        let section = segments.next().unwrap_or("");
        if !instance_scope.is_some_and(|scope| namespace_scope_allows(scope, ns)) {
            return Err((
                StatusCode::FORBIDDEN,
                "NAMESPACE_OUT_OF_SCOPE",
                "namespace is outside instance namespaceScope",
            ));
        }
        let tenant_allowed = principal.active_namespace == ns || principal.namespace == ns;
        let admin_allowed = if is_read { admin_read } else { admin_write };
        if !admin_allowed && !tenant_allowed {
            return Err((
                StatusCode::FORBIDDEN,
                "NAMESPACE_FORBIDDEN",
                "token is not authorized for target namespace",
            ));
        }
        if admin_allowed {
            return Ok(());
        }
        let scope_ok = match section {
            "mqtt" => {
                if is_read {
                    principal.has_scope(SCOPE_MQTT_READ) || principal.has_scope(SCOPE_MQTT_WRITE)
                } else {
                    principal.has_scope(SCOPE_MQTT_WRITE)
                }
            }
            "sql-templates" => {
                if is_read {
                    principal.has_scope(SCOPE_SQL_QUERY)
                        || principal.has_scope(SCOPE_SOURCES_READ)
                        || principal.has_scope(SCOPE_SOURCES_WRITE)
                } else {
                    principal.has_scope(SCOPE_SOURCES_WRITE)
                }
            }
            "sql" | "query" => principal.has_scope(SCOPE_SQL_QUERY),
            "virtual-databases" | "databases" | "catalog" | "schemas" | "principals" => {
                if is_read {
                    principal.has_scope(SCOPE_DATABASES_READ)
                        || principal.has_scope(SCOPE_SOURCES_READ)
                        || principal.has_scope(SCOPE_SOURCES_WRITE)
                } else {
                    principal.has_scope(SCOPE_SOURCES_WRITE)
                }
            }
            "operations" => {
                if is_read {
                    principal.has_scope(SCOPE_SOURCES_READ)
                        || principal.has_scope(SCOPE_DATABASES_READ)
                        || principal.has_scope(SCOPE_SOURCES_WRITE)
                } else {
                    principal.has_scope(SCOPE_SOURCES_WRITE)
                }
            }
            _ => {
                if is_read {
                    principal.has_scope(SCOPE_SOURCES_READ)
                        || principal.has_scope(SCOPE_SOURCES_WRITE)
                } else {
                    principal.has_scope(SCOPE_SOURCES_WRITE)
                }
            }
        };
        if !scope_ok {
            return Err((
                StatusCode::FORBIDDEN,
                "INSUFFICIENT_SCOPE",
                "token lacks required scope for this operation",
            ));
        }
        return Ok(());
    }

    if (is_read && admin_read) || (!is_read && admin_write) {
        Ok(())
    } else {
        Err((
            StatusCode::FORBIDDEN,
            "ADMIN_SCOPE_REQUIRED",
            "platform admin scope is required for global routes",
        ))
    }
}

async fn security_guard(
    State(state): State<SecurityState>,
    mut request: Request<Body>,
    next: Next,
) -> Response {
    let raw_path = request.uri().path().to_owned();
    if raw_path == "/health/ready" {
        return next.run(request).await;
    }
    if raw_path == "/datahub" && matches!(*request.method(), Method::GET | Method::HEAD) {
        return Redirect::to("datahub/").into_response();
    }
    let path = normalized_app_path(&raw_path).to_owned();
    let method = request.method().clone();

    if path.starts_with("/api/v1/") && path != "/api/v1/capabilities" {
        match state.mode {
            Mode::Integrated => {
                let Some(token) = request
                    .headers()
                    .get(header::AUTHORIZATION)
                    .and_then(|v| v.to_str().ok())
                    .and_then(|v| v.strip_prefix("Bearer "))
                    .map(str::trim)
                    .filter(|t| !t.is_empty())
                else {
                    return (
                        StatusCode::UNAUTHORIZED,
                        Json(json!({ "error": "缺少 Bearer JWT 令牌", "code": "UNAUTHORIZED" })),
                    )
                        .into_response();
                };
                let Some(cas_auth) = &state.cas_auth else {
                    return (
                        StatusCode::SERVICE_UNAVAILABLE,
                        Json(json!({ "error": "CAS JWKS verifier unavailable", "code": "UNAVAILABLE" })),
                    )
                        .into_response();
                };
                let principal = match cas_auth
                    .verifier
                    .verify_token(token, Some(&[state.resource_audience.as_str()]))
                    .await
                {
                    Ok(p) => p,
                    Err(err) => {
                        tracing::warn!(
                            error = %err,
                            path = %path,
                            "CAS bearer token verification failed"
                        );
                        return match err {
                            CasAuthError::Unavailable(_) => (
                                StatusCode::SERVICE_UNAVAILABLE,
                                Json(json!({
                                    "error": "CAS 认证校验服务暂不可用，请稍后重试",
                                    "code": "UNAVAILABLE"
                                })),
                            )
                                .into_response(),
                            CasAuthError::InvalidToken(_) | CasAuthError::InvalidConfig(_) => (
                                StatusCode::UNAUTHORIZED,
                                Json(json!({
                                    "error": "CAS 令牌无效或已过期",
                                    "code": "UNAUTHORIZED"
                                })),
                            )
                                .into_response(),
                        };
                    }
                };
                if method != Method::GET
                    && method != Method::HEAD
                    && !same_origin(request.headers())
                {
                    return (
                        StatusCode::FORBIDDEN,
                        Json(json!({ "error": "cross-origin management writes are not allowed" })),
                    )
                        .into_response();
                }
                if let Err((status, code, msg)) = authorize_integrated_request(
                    &principal,
                    &path,
                    &method,
                    state.namespace_scope.as_deref(),
                ) {
                    return (status, Json(json!({ "error": msg, "code": code }))).into_response();
                }
                if method != Method::GET && method != Method::HEAD {
                    tracing::info!(
                        path = %path,
                        method = %method,
                        subject = %principal.subject,
                        namespace = %principal.active_namespace,
                        "integrated management mutation"
                    );
                }
                request.extensions_mut().insert(principal);
            }
            Mode::Standalone => {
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
                if method != Method::GET
                    && method != Method::HEAD
                    && !same_origin(request.headers())
                {
                    return (
                        StatusCode::FORBIDDEN,
                        Json(json!({"error": "cross-origin management writes are not allowed"})),
                    )
                        .into_response();
                }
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
            "default-src 'none'; script-src 'self'; style-src 'self'; connect-src 'self'; img-src 'self'; base-uri 'none'; frame-ancestors 'self'; form-action 'self'",
        ),
    );
    headers.insert(
        header::X_FRAME_OPTIONS,
        HeaderValue::from_static("SAMEORIGIN"),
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

    #[test]
    fn integrated_scope_and_namespace_matrix_enforced() {
        let tenant = CasPrincipal {
            subject: "account:7".into(),
            issuer: "https://t001.local.vpc".into(),
            namespace: "t001".into(),
            active_namespace: "t001".into(),
            namespace_scope: "t001".into(),
            endpoint_id: 0,
            account_id: 7,
            client_id: String::new(),
            scopes: vec![
                SCOPE_IDENTITY_READ.into(),
                SCOPE_SOURCES_READ.into(),
                SCOPE_SQL_QUERY.into(),
            ],
            audiences: vec!["api://magicdatahub".into()],
        };
        assert!(
            authorize_integrated_request(&tenant, "/api/v1/auth/me", &Method::GET, Some("*"))
                .is_ok()
        );
        assert!(
            authorize_integrated_request(
                &tenant,
                "/api/v1/namespaces/t001/sources",
                &Method::GET,
                Some("*")
            )
            .is_ok()
        );
        assert!(
            authorize_integrated_request(
                &tenant,
                "/api/v1/namespaces/t001/sources",
                &Method::POST,
                Some("*")
            )
            .is_err()
        );
        assert!(
            authorize_integrated_request(
                &tenant,
                "/api/v1/namespaces/t002/sources",
                &Method::GET,
                Some("*")
            )
            .is_err()
        );
        assert!(
            authorize_integrated_request(
                &tenant,
                "/api/v1/namespaces/t001/sql-templates",
                &Method::GET,
                Some("*")
            )
            .is_ok()
        );
        assert!(
            authorize_integrated_request(
                &tenant,
                "/api/v1/namespaces/t001/mqtt/stats",
                &Method::GET,
                Some("*")
            )
            .is_err()
        );
        assert!(
            authorize_integrated_request(&tenant, "/api/v1/mqtt/stats", &Method::GET, Some("*"))
                .is_err()
        );

        let admin = CasPrincipal {
            scopes: vec![SCOPE_IDENTITY_READ.into(), SCOPE_ADMIN_READ.into()],
            ..tenant
        };
        assert!(
            authorize_integrated_request(
                &admin,
                "/api/v1/namespaces/t002/mqtt/stats",
                &Method::GET,
                Some("*")
            )
            .is_ok()
        );
        assert!(
            authorize_integrated_request(&admin, "/api/v1/mqtt/stats", &Method::GET, Some("*"))
                .is_ok()
        );
        assert!(
            authorize_integrated_request(
                &admin,
                "/api/v1/namespaces/t002/sources",
                &Method::POST,
                Some("*")
            )
            .is_err()
        );
        assert_eq!(
            normalized_app_path("/datahub/api/v1/auth/me"),
            "/api/v1/auth/me"
        );
        assert_eq!(normalized_app_path("/datahub"), "/");
    }
}
