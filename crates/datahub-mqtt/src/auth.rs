//! Platform integrated MQTT authentication, mountpoint binding and model-agnostic ACL.
#![forbid(unsafe_code)]
use bytes::Bytes;
use datahub_config::{
    PlatformRuntime, SecretMaterial, read_non_symlink, sha256_hex, valid_startup_identifier,
};
use http_body_util::{BodyExt, Full};
use hyper::{Method, Request, StatusCode, header};
use hyper_util::rt::TokioIo;
use modorch::{
    ComponentConfig, ComponentDescriptor, ComponentRef, Destination, FrameworkResult,
    HandlerContext, HandlerRegistration, HandlerReply, Lifecycle, MessageEnvelope, MessageKind,
    Module, ModuleFactory, SubscriptionSpec, async_trait,
};
use modorch_mqtt::{
    AUTH_TOPIC, AuthDecision, AuthError, AuthRequest, AuthResult, Authenticate, AuthorizeSubscribe,
    Principal, PrincipalKey, PublishAuthContext, PublishGrant, PublishKind, unix_time_ms,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs,
    io::Write,
    path::PathBuf,
    sync::{Arc, RwLock},
    time::Duration,
};

pub(crate) const AUTH_COMPONENT_ID: &str = "platform-mqtt-auth";
pub(crate) const GATEWAY_USERNAME: &str = "$magic-gateway";
pub(crate) const GATEWAY_DOMAIN: &str = "platform-gateway";
const DEFAULT_EXPIRY_SECS: u64 = 3600;
const GATEWAY_EXPIRY_SECS: u64 = 24 * 3600;
const AUTH_HTTP_TIMEOUT: Duration = Duration::from_secs(4);
const MAX_AUTH_RESPONSE_BYTES: usize = 16 * 1024;
const MAX_STATE_FILE_BYTES: usize = 4 * 1024 * 1024;

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CredentialRole {
    #[default]
    Device,
    Publisher,
    ReadOnly,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TenantMqttCredential {
    pub username: String,
    pub password_sha256: String,
    #[serde(default)]
    pub role: CredentialRole,
    #[serde(default = "yes")]
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowed_protocols: Option<Vec<u8>>,
}

#[derive(Clone, Debug, Serialize)]
pub struct TenantMqttCredentialView {
    pub username: String,
    pub role: CredentialRole,
    pub enabled: bool,
    pub allowed_protocols: Option<Vec<String>>,
}

impl From<&TenantMqttCredential> for TenantMqttCredentialView {
    fn from(c: &TenantMqttCredential) -> Self {
        Self {
            username: c.username.clone(),
            role: c.role,
            enabled: c.enabled,
            allowed_protocols: c
                .allowed_protocols
                .as_ref()
                .map(|list| protocol_labels(list)),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TenantMqttDomain {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_protocols")]
    pub allowed_protocols: Vec<u8>,
    #[serde(default)]
    pub credentials: BTreeMap<String, TenantMqttCredential>,
}

impl Default for TenantMqttDomain {
    fn default() -> Self {
        Self {
            enabled: false,
            allowed_protocols: default_protocols(),
            credentials: BTreeMap::new(),
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct TenantMqttDomainView {
    pub namespace: String,
    pub enabled: bool,
    pub allowed_protocols: Vec<String>,
    pub credential_count: usize,
}

fn yes() -> bool {
    true
}

fn default_protocols() -> Vec<u8> {
    vec![4, 5]
}

pub fn parse_protocol_labels(labels: &[String]) -> std::result::Result<Vec<u8>, &'static str> {
    if labels.is_empty() || labels.len() > 2 {
        return Err("allowed_protocols must contain 1 or 2 protocol versions (3.1.1 / 5.0)");
    }
    let mut out = Vec::with_capacity(labels.len());
    for label in labels {
        let code = match label.as_str() {
            "3.1.1" => 4,
            "5.0" => 5,
            _ => return Err("unsupported MQTT protocol version; expected 3.1.1 or 5.0"),
        };
        if out.contains(&code) {
            return Err("duplicate protocol version in allowed_protocols");
        }
        out.push(code);
    }
    out.sort_unstable();
    Ok(out)
}

pub fn protocol_labels(levels: &[u8]) -> Vec<String> {
    levels
        .iter()
        .filter_map(|&code| match code {
            4 => Some("3.1.1".into()),
            5 => Some("5.0".into()),
            _ => None,
        })
        .collect()
}

fn intersect_protocols(base: &[u8], specific: Option<&[u8]>) -> Vec<u8> {
    match specific {
        Some(list) => base
            .iter()
            .copied()
            .filter(|code| list.contains(code))
            .collect(),
        None => base.to_vec(),
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct PersistedRegistry {
    #[serde(default)]
    policy_version: u64,
    #[serde(default)]
    domains: BTreeMap<String, TenantMqttDomain>,
}

pub(crate) struct UpsertCredential<'a> {
    pub username: &'a str,
    pub password: Option<&'a str>,
    pub role: CredentialRole,
    pub enabled: bool,
    pub allowed_protocols: Option<Vec<u8>>,
}

pub(crate) struct TenantMqttRegistry {
    platform: PlatformRuntime,
    state_file: Option<PathBuf>,
    state: RwLock<PersistedRegistry>,
}

impl TenantMqttRegistry {
    pub(crate) fn load(platform: PlatformRuntime) -> crate::Result<Self> {
        let state_file = platform.mqtt_state_file.clone();
        let initial = if let Some(path) = &state_file {
            if path.exists() {
                let bytes = read_non_symlink(path, MAX_STATE_FILE_BYTES)?;
                let loaded: PersistedRegistry = serde_json::from_slice(&bytes)
                    .map_err(|_| crate::invalid("invalid integrated MQTT auth state file"))?;
                for ns in loaded.domains.keys() {
                    if !platform.allows_namespace(ns) {
                        return Err(crate::invalid(
                            "persisted MQTT domain namespace is outside platform namespaceScope",
                        ));
                    }
                }
                loaded
            } else {
                PersistedRegistry {
                    policy_version: 1,
                    domains: BTreeMap::new(),
                }
            }
        } else {
            PersistedRegistry {
                policy_version: 1,
                domains: BTreeMap::new(),
            }
        };
        Ok(Self {
            platform,
            state_file,
            state: RwLock::new(initial),
        })
    }

    pub(crate) fn platform(&self) -> &PlatformRuntime {
        &self.platform
    }

    pub(crate) fn get_domain(&self, ns: &str) -> TenantMqttDomainView {
        let guard = self.state.read().unwrap();
        match guard.domains.get(ns) {
            Some(domain) => TenantMqttDomainView {
                namespace: ns.to_owned(),
                enabled: domain.enabled,
                allowed_protocols: protocol_labels(&domain.allowed_protocols),
                credential_count: domain.credentials.len(),
            },
            None => TenantMqttDomainView {
                namespace: ns.to_owned(),
                enabled: false,
                allowed_protocols: protocol_labels(&default_protocols()),
                credential_count: 0,
            },
        }
    }

    pub(crate) fn set_domain(
        &self,
        ns: &str,
        enabled: bool,
        allowed_protocols: Option<Vec<u8>>,
    ) -> std::result::Result<TenantMqttDomainView, String> {
        if !self.platform.allows_namespace(ns) {
            return Err("namespace outside platform scope".into());
        }
        let mut guard = self.state.write().unwrap();
        let mut next = guard.clone();
        next.policy_version = next.policy_version.saturating_add(1).max(1);
        let domain = next.domains.entry(ns.to_owned()).or_default();
        domain.enabled = enabled;
        if let Some(protocols) = allowed_protocols {
            domain.allowed_protocols = protocols;
        }
        let view = TenantMqttDomainView {
            namespace: ns.to_owned(),
            enabled: domain.enabled,
            allowed_protocols: protocol_labels(&domain.allowed_protocols),
            credential_count: domain.credentials.len(),
        };
        self.persist_locked(&next)?;
        *guard = next;
        Ok(view)
    }

    pub(crate) fn list_credentials(&self, ns: &str) -> Vec<TenantMqttCredentialView> {
        let guard = self.state.read().unwrap();
        guard
            .domains
            .get(ns)
            .map(|d| d.credentials.values().map(Into::into).collect())
            .unwrap_or_default()
    }

    pub(crate) fn upsert_credential(
        &self,
        ns: &str,
        input: UpsertCredential<'_>,
    ) -> std::result::Result<TenantMqttCredentialView, String> {
        let UpsertCredential {
            username,
            password,
            role,
            enabled,
            allowed_protocols,
        } = input;
        if !self.platform.allows_namespace(ns) {
            return Err("namespace outside platform scope".into());
        }
        if !valid_credential_username(username) {
            return Err("invalid MQTT credential username".into());
        }
        let mut guard = self.state.write().unwrap();
        let mut next = guard.clone();
        next.policy_version = next.policy_version.saturating_add(1).max(1);
        let domain = next.domains.entry(ns.to_owned()).or_default();
        let existing = domain.credentials.get(username);
        let password_sha256 = match password {
            Some(pw) => {
                if pw.len() < 8 || pw.len() > 256 || pw.chars().any(char::is_control) {
                    return Err("password must be 8..=256 non-control UTF-8 characters".into());
                }
                sha256_hex(pw.as_bytes())
            }
            None => existing.map(|c| c.password_sha256.clone()).ok_or_else(|| {
                "password is required when creating a new MQTT credential".to_owned()
            })?,
        };
        let cred = TenantMqttCredential {
            username: username.to_owned(),
            password_sha256,
            role,
            enabled,
            allowed_protocols,
        };
        let view = TenantMqttCredentialView::from(&cred);
        domain.credentials.insert(username.to_owned(), cred);
        self.persist_locked(&next)?;
        *guard = next;
        Ok(view)
    }

    pub(crate) fn delete_credential(
        &self,
        ns: &str,
        username: &str,
    ) -> std::result::Result<bool, String> {
        let mut guard = self.state.write().unwrap();
        let mut next = guard.clone();
        let removed = next
            .domains
            .get_mut(ns)
            .and_then(|d| d.credentials.remove(username))
            .is_some();
        if removed {
            next.policy_version = next.policy_version.saturating_add(1).max(1);
            self.persist_locked(&next)?;
            *guard = next;
        }
        Ok(removed)
    }

    fn persist_locked(&self, state: &PersistedRegistry) -> std::result::Result<(), String> {
        let Some(path) = &self.state_file else {
            return Ok(());
        };
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("failed to prepare MQTT state directory: {e}"))?;
        }
        let encoded = serde_json::to_vec_pretty(state)
            .map_err(|e| format!("failed to encode MQTT state: {e}"))?;
        let tmp = path.with_extension("json.tmp");
        let mut file = fs::File::create(&tmp)
            .map_err(|e| format!("failed to write MQTT state temp file: {e}"))?;
        file.write_all(&encoded)
            .and_then(|_| file.sync_all())
            .map_err(|e| format!("failed to flush MQTT state file: {e}"))?;
        fs::rename(&tmp, path).map_err(|e| format!("failed to persist MQTT state file: {e}"))?;
        Ok(())
    }
}

fn valid_credential_username(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && !name.starts_with('$')
        && !name.contains([':', '\0', '/', '+', '#'])
        && !name.chars().any(|c| c.is_control() || c.is_whitespace())
}

fn constant_time_eq_bytes(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct HttpAuthResponse {
    allowed: bool,
    #[serde(default)]
    subject: String,
    #[serde(default)]
    namespace: String,
    #[serde(default)]
    endpoint_id: Option<String>,
    #[serde(default)]
    allowed_protocols: Option<Vec<String>>,
    #[serde(default)]
    expires_in_secs: Option<u64>,
}

async fn call_auth_endpoint(
    endpoint: &str,
    control_secret: &SecretMaterial,
    namespace: &str,
    raw_user: &str,
    password: &str,
    auth: &Authenticate,
) -> std::result::Result<HttpAuthResponse, AuthError> {
    let rest = endpoint.strip_prefix("http://").ok_or_else(|| {
        tracing::warn!("unsupported mqtt_auth_endpoint scheme (requires http://)");
        AuthError::Unavailable
    })?;
    let (authority, path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, "/"),
    };
    let payload = serde_json::json!({
        "namespace": namespace,
        "username": raw_user,
        "password": password,
        "clientId": auth.client_id,
        "protocolLevel": auth.protocol_level,
        "peerIp": auth.peer_ip.to_string(),
    });
    let body_bytes = serde_json::to_vec(&payload).map_err(|_| AuthError::Unavailable)?;
    let req = Request::builder()
        .method(Method::POST)
        .uri(path)
        .header(header::HOST, authority)
        .header(header::CONTENT_TYPE, "application/json")
        .header(
            header::AUTHORIZATION,
            format!("Bearer {}", control_secret.as_str()),
        )
        .header(header::CONNECTION, "close")
        .body(Full::new(Bytes::from(body_bytes)))
        .map_err(|_| AuthError::Unavailable)?;

    let run = async {
        let stream = tokio::net::TcpStream::connect(authority)
            .await
            .map_err(|_| AuthError::Unavailable)?;
        let io = TokioIo::new(stream);
        let (mut sender, mut conn) = hyper::client::conn::http1::handshake(io)
            .await
            .map_err(|_| AuthError::Unavailable)?;
        let mut send = Box::pin(sender.send_request(req));
        let response = loop {
            tokio::select! {
                res = &mut conn => {
                    if res.is_err() {
                        return Err(AuthError::Unavailable);
                    }
                }
                resp = &mut send => {
                    break resp.map_err(|_| AuthError::Unavailable)?;
                }
            }
        };
        let status = response.status();
        let mut resp_body = response.into_body();
        let mut raw = Vec::new();
        loop {
            tokio::select! {
                res = &mut conn => {
                    if res.is_err() && raw.is_empty() {
                        return Err(AuthError::Unavailable);
                    }
                }
                frame = resp_body.frame() => {
                    match frame {
                        Some(Ok(frame)) => {
                            if let Some(chunk) = frame.data_ref() {
                                if raw.len() + chunk.len() > MAX_AUTH_RESPONSE_BYTES {
                                    return Err(AuthError::Unavailable);
                                }
                                raw.extend_from_slice(chunk);
                            }
                        }
                        Some(Err(_)) => return Err(AuthError::Unavailable),
                        None => break,
                    }
                }
            }
        }
        if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
            return Err(AuthError::Denied);
        }
        if !status.is_success() {
            return Err(AuthError::Unavailable);
        }
        serde_json::from_slice::<HttpAuthResponse>(&raw).map_err(|_| AuthError::Unavailable)
    };
    tokio::time::timeout(AUTH_HTTP_TIMEOUT, run)
        .await
        .map_err(|_| AuthError::Unavailable)?
}

pub(crate) struct PlatformAuthModuleFactory {
    registry: Arc<TenantMqttRegistry>,
}

const MAX_AUTH_IN_FLIGHT: usize = 32;

impl PlatformAuthModuleFactory {
    pub(crate) fn new(registry: Arc<TenantMqttRegistry>) -> Self {
        Self { registry }
    }

    fn descriptor_spec() -> ComponentDescriptor {
        let mut d = ComponentDescriptor::new(ComponentRef::module(AUTH_COMPONENT_ID));
        d.queue_capacity = 256;
        d.execution = modorch::ExecutionPolicy::Concurrent {
            max_in_flight: std::num::NonZero::new(MAX_AUTH_IN_FLIGHT).unwrap(),
        };
        d
    }
}

impl ModuleFactory for PlatformAuthModuleFactory {
    fn descriptor(&self) -> ComponentDescriptor {
        Self::descriptor_spec()
    }

    fn create(&self, _: &ComponentConfig) -> FrameworkResult<Box<dyn Module>> {
        Ok(Box::new(PlatformAuthModule {
            registry: Arc::clone(&self.registry),
        }))
    }
}

struct PlatformAuthModule {
    registry: Arc<TenantMqttRegistry>,
}

#[async_trait]
impl Lifecycle for PlatformAuthModule {}

impl Module for PlatformAuthModule {
    fn descriptor(&self) -> ComponentDescriptor {
        PlatformAuthModuleFactory::descriptor_spec()
    }

    fn handlers(&mut self) -> FrameworkResult<Option<HandlerRegistration>> {
        Ok(Some(HandlerRegistration::Concurrent {
            handler: Arc::new(PlatformAuthHandler {
                registry: Arc::clone(&self.registry),
            }),
            subscriptions: vec![SubscriptionSpec::new(
                1900,
                ComponentRef::module(AUTH_COMPONENT_ID),
                AUTH_TOPIC,
            )],
            max_in_flight: std::num::NonZero::new(MAX_AUTH_IN_FLIGHT).unwrap(),
        }))
    }
}

#[derive(Clone)]
struct PlatformAuthHandler {
    registry: Arc<TenantMqttRegistry>,
}

#[async_trait]
impl modorch::ConcurrentHandler for PlatformAuthHandler {
    async fn handle(
        &self,
        _ctx: &HandlerContext,
        message: MessageEnvelope,
    ) -> FrameworkResult<HandlerReply> {
        if message.kind != MessageKind::Request
            || message.destination
                != Destination::Component(ComponentRef::module(AUTH_COMPONENT_ID))
        {
            return Ok(Arc::new(Err::<AuthDecision, _>(AuthError::Denied)));
        }
        let req = message.payload::<AuthRequest>()?;
        let decision: AuthResult = match req.as_ref() {
            AuthRequest::Authenticate(auth) => self.authenticate(auth).await,
            AuthRequest::SessionAttach(attach) => self.session_attach(attach),
            AuthRequest::Subscribe(sub) => self.authorize_subscribe(sub),
            AuthRequest::Publish(pub_ctx) => self.authorize_publish(pub_ctx),
        };
        Ok(Arc::new(decision))
    }
}

impl PlatformAuthHandler {
    async fn authenticate(&self, auth: &Authenticate) -> AuthResult {
        let username = auth.username.as_deref().ok_or(AuthError::Denied)?;
        let password = auth.password.as_ref().ok_or(AuthError::Denied)?;
        let platform = self.registry.platform();

        if username == GATEWAY_USERNAME {
            let expected = platform
                .mqtt_gateway_secret
                .as_ref()
                .ok_or(AuthError::Denied)?;
            let actual: [u8; 32] = Sha256::digest(password.as_ref()).into();
            if !constant_time_eq_bytes(&expected.sha256(), &actual) {
                return Err(AuthError::Denied);
            }
            return Ok(AuthDecision::Principal(Principal {
                key: PrincipalKey {
                    domain: GATEWAY_DOMAIN.into(),
                    subject: "magic-gateway".into(),
                },
                policy_version: self.registry.state.read().unwrap().policy_version.max(1),
                expires_at_ms: unix_time_ms().saturating_add(GATEWAY_EXPIRY_SECS * 1000),
                mountpoint: None,
                endpoint_id: Some("magic-gateway".into()),
                allowed_protocols: Some(vec![5]),
            }));
        }

        let (ns, raw_user) = username.split_once(':').ok_or(AuthError::Denied)?;
        if !valid_startup_identifier(ns)
            || !platform.allows_namespace(ns)
            || !valid_credential_username(raw_user)
        {
            return Err(AuthError::Denied);
        }

        let (policy_version, domain_protocols, local_cred) = {
            let guard = self.registry.state.read().unwrap();
            let domain = guard.domains.get(ns).ok_or(AuthError::Denied)?;
            if !domain.enabled {
                return Err(AuthError::Denied);
            }
            (
                guard.policy_version.max(1),
                domain.allowed_protocols.clone(),
                domain.credentials.get(raw_user).cloned(),
            )
        };

        if let Some(cred) = local_cred {
            if !cred.enabled {
                return Err(AuthError::Denied);
            }
            let actual_hex = sha256_hex(password.as_ref());
            if !constant_time_eq_bytes(cred.password_sha256.as_bytes(), actual_hex.as_bytes()) {
                return Err(AuthError::Denied);
            }
            let effective =
                intersect_protocols(&domain_protocols, cred.allowed_protocols.as_deref());
            if effective.is_empty() {
                return Err(AuthError::Denied);
            }
            return Ok(AuthDecision::Principal(Principal {
                key: PrincipalKey {
                    domain: ns.to_owned(),
                    subject: raw_user.to_owned(),
                },
                policy_version,
                expires_at_ms: unix_time_ms().saturating_add(DEFAULT_EXPIRY_SECS * 1000),
                mountpoint: Some(format!("{ns}/")),
                endpoint_id: None,
                allowed_protocols: Some(effective),
            }));
        }

        let Some(endpoint) = platform.mqtt_auth_endpoint.as_deref() else {
            return Err(AuthError::Denied);
        };
        let password_str = std::str::from_utf8(password.as_ref()).map_err(|_| AuthError::Denied)?;
        let resp = call_auth_endpoint(
            endpoint,
            &platform.control_secret,
            ns,
            raw_user,
            password_str,
            auth,
        )
        .await?;
        if !resp.allowed
            || resp.namespace != ns
            || !platform.allows_namespace(&resp.namespace)
            || resp.subject.is_empty()
            || resp.subject.len() > 256
            || resp.subject.chars().any(char::is_control)
        {
            return Err(AuthError::Denied);
        }
        let requested_protocols = match resp.allowed_protocols.as_deref() {
            Some(labels) => Some(parse_protocol_labels(labels).map_err(|_| AuthError::Denied)?),
            None => None,
        };
        let effective = intersect_protocols(&domain_protocols, requested_protocols.as_deref());
        if effective.is_empty() {
            return Err(AuthError::Denied);
        }
        let ttl = resp
            .expires_in_secs
            .unwrap_or(DEFAULT_EXPIRY_SECS)
            .clamp(30, 86400);
        Ok(AuthDecision::Principal(Principal {
            key: PrincipalKey {
                domain: ns.to_owned(),
                subject: resp.subject,
            },
            policy_version,
            expires_at_ms: unix_time_ms().saturating_add(ttl * 1000),
            mountpoint: Some(format!("{ns}/")),
            endpoint_id: resp.endpoint_id,
            allowed_protocols: Some(effective),
        }))
    }

    fn session_attach(&self, attach: &modorch_mqtt::AuthorizeSessionAttach) -> AuthResult {
        if !attach.principal.is_valid() {
            return Err(AuthError::Denied);
        }
        if attach
            .existing_owner
            .as_ref()
            .is_some_and(|owner| owner != &attach.principal.key)
        {
            return Err(AuthError::Denied);
        }
        if attach.principal.key.domain == GATEWAY_DOMAIN && attach.principal.mountpoint.is_none() {
            return Ok(AuthDecision::Allowed);
        }
        let ns = &attach.principal.key.domain;
        if !self.registry.platform().allows_namespace(ns)
            || attach.principal.mountpoint.as_deref() != Some(&format!("{ns}/"))
        {
            return Err(AuthError::Denied);
        }
        let guard = self.registry.state.read().unwrap();
        if !guard.domains.get(ns).is_some_and(|d| d.enabled) {
            return Err(AuthError::Denied);
        }
        Ok(AuthDecision::Allowed)
    }

    fn authorize_subscribe(&self, sub: &AuthorizeSubscribe) -> AuthResult {
        if !sub.principal.is_valid() {
            return Err(AuthError::Denied);
        }
        let platform = self.registry.platform();
        if sub.principal.key.domain == GATEWAY_DOMAIN && sub.principal.mountpoint.is_none() {
            let filter = sub.filter.as_str();
            let scoped = if let Some(rest) = filter.strip_prefix("$share/") {
                let Some((group, target)) = rest.split_once('/') else {
                    return Err(AuthError::Denied);
                };
                if group.is_empty() || group.contains(['+', '#', '$']) {
                    return Err(AuthError::Denied);
                }
                target
            } else {
                filter
            };
            let Some((ns, rel)) = scoped.split_once('/') else {
                return Err(AuthError::Denied);
            };
            if rel.is_empty()
                || rel.starts_with('$')
                || !platform.allows_namespace(ns)
                || !self.domain_enabled(ns)
            {
                return Err(AuthError::Denied);
            }
            return Ok(AuthDecision::Allowed);
        }

        let ns = &sub.principal.key.domain;
        let prefix = format!("{ns}/");
        let Some(rel) = sub.filter.strip_prefix(&prefix) else {
            return Err(AuthError::Denied);
        };
        if !self.domain_enabled(ns) {
            return Err(AuthError::Denied);
        }
        if !tenant_subscribe_allowed(rel, &sub.client_id) {
            return Err(AuthError::Denied);
        }
        Ok(AuthDecision::Allowed)
    }

    fn authorize_publish(&self, pub_ctx: &PublishAuthContext) -> AuthResult {
        if pub_ctx.kind == PublishKind::InternalPublish && pub_ctx.principal.is_none() {
            return Ok(AuthDecision::Publish(PublishGrant {
                context: pub_ctx.clone(),
                policy_version: 0,
            }));
        }
        let Some(principal) = &pub_ctx.principal else {
            return Err(AuthError::Denied);
        };
        if !principal.is_valid() {
            return Err(AuthError::Denied);
        }
        let platform = self.registry.platform();
        if principal.key.domain == GATEWAY_DOMAIN && principal.mountpoint.is_none() {
            let Some((ns, rel)) = pub_ctx.topic.split_once('/') else {
                return Err(AuthError::Denied);
            };
            if rel.is_empty()
                || rel.starts_with('$')
                || !platform.allows_namespace(ns)
                || !self.domain_enabled(ns)
            {
                return Err(AuthError::Denied);
            }
            return Ok(AuthDecision::Publish(PublishGrant {
                context: pub_ctx.clone(),
                policy_version: principal.policy_version,
            }));
        }

        let ns = &principal.key.domain;
        let prefix = format!("{ns}/");
        let Some(rel) = pub_ctx.topic.strip_prefix(&prefix) else {
            return Err(AuthError::Denied);
        };
        {
            let guard = self.registry.state.read().unwrap();
            let Some(domain) = guard.domains.get(ns) else {
                return Err(AuthError::Denied);
            };
            if !domain.enabled {
                return Err(AuthError::Denied);
            }
            if domain
                .credentials
                .get(&principal.key.subject)
                .is_some_and(|c| c.role == CredentialRole::ReadOnly)
            {
                return Err(AuthError::Denied);
            }
        }
        let resp_rel = match pub_ctx.response_topic.as_deref() {
            Some(rt) => Some(rt.strip_prefix(&prefix).ok_or(AuthError::Denied)?),
            None => None,
        };
        let client_id = pub_ctx.client_id.as_deref().unwrap_or("");
        if !tenant_publish_allowed(rel, resp_rel, client_id) {
            return Err(AuthError::Denied);
        }
        Ok(AuthDecision::Publish(PublishGrant {
            context: pub_ctx.clone(),
            policy_version: principal.policy_version,
        }))
    }

    fn domain_enabled(&self, ns: &str) -> bool {
        self.registry.platform().allows_namespace(ns)
            && self
                .registry
                .state
                .read()
                .unwrap()
                .domains
                .get(ns)
                .is_some_and(|d| d.enabled)
    }
}

pub(crate) fn tenant_subscribe_allowed(rel: &str, client_id: &str) -> bool {
    if rel.is_empty() || rel.starts_with('$') || rel == "#" || rel == "+" {
        return false;
    }
    let segments: Vec<&str> = rel.split('/').collect();
    if segments.iter().any(|s| s.starts_with('$')) {
        return false;
    }
    if segments.first().copied() == Some("replies") {
        return !client_id.is_empty()
            && segments.len() >= 2
            && segments[1] == client_id
            && !client_id.contains(['+', '#']);
    }
    let last = *segments.last().unwrap_or(&"");
    if matches!(last, "create" | "update" | "delete" | "get" | "query") {
        return false;
    }
    if segments.len() >= 2 && segments[segments.len() - 2] == "action" {
        return false;
    }
    true
}

pub(crate) fn tenant_publish_allowed(
    rel: &str,
    response_topic_rel: Option<&str>,
    client_id: &str,
) -> bool {
    if rel.is_empty() || rel.starts_with('$') {
        return false;
    }
    let segments: Vec<&str> = rel.split('/').collect();
    if segments.iter().any(|s| s.starts_with('$')) {
        return false;
    }
    if segments.first().copied() == Some("replies") {
        return false;
    }
    let last = *segments.last().unwrap_or(&"");
    if matches!(last, "created" | "updated" | "deleted") {
        return false;
    }
    if segments.len() >= 2 && segments[segments.len() - 2] == "acted" {
        return false;
    }
    if let Some(rt) = response_topic_rel {
        if client_id.is_empty() || rt.contains(['+', '#']) || rt.starts_with('$') {
            return false;
        }
        let exact = format!("replies/{client_id}");
        let prefix = format!("replies/{client_id}/");
        if rt != exact && !rt.starts_with(&prefix) {
            return false;
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tenant_mqtt_acl_blocks_forging_cross_client_replies_and_inbound_snooping() {
        assert!(!tenant_subscribe_allowed("#", "sensor-01"));
        assert!(!tenant_subscribe_allowed("+", "sensor-01"));
        assert!(!tenant_subscribe_allowed("$SYS/#", "sensor-01"));
        assert!(!tenant_subscribe_allowed("replies/#", "sensor-01"));
        assert!(!tenant_subscribe_allowed("replies/sensor-02", "sensor-01"));
        assert!(tenant_subscribe_allowed("replies/sensor-01", "sensor-01"));
        assert!(tenant_subscribe_allowed(
            "replies/sensor-01/v1",
            "sensor-01"
        ));
        assert!(!tenant_subscribe_allowed(
            "dev1/example/telemetry/create",
            "sensor-01"
        ));
        assert!(!tenant_subscribe_allowed(
            "dev1/example/device/action/reboot",
            "sensor-01"
        ));
        assert!(!tenant_subscribe_allowed(
            "dev1/example/device/action/+",
            "sensor-01"
        ));
        assert!(tenant_subscribe_allowed(
            "dev1/example/telemetry/created",
            "sensor-01"
        ));
        assert!(tenant_subscribe_allowed("sensors/#", "sensor-01"));

        assert!(!tenant_publish_allowed(
            "replies/sensor-01",
            None,
            "sensor-01"
        ));
        assert!(!tenant_publish_allowed(
            "dev1/example/telemetry/created",
            None,
            "sensor-01"
        ));
        assert!(!tenant_publish_allowed(
            "dev1/example/device/acted/reboot",
            None,
            "sensor-01"
        ));
        assert!(!tenant_publish_allowed(
            "dev1/example/telemetry/create",
            Some("replies/sensor-02"),
            "sensor-01"
        ));
        assert!(tenant_publish_allowed(
            "dev1/example/telemetry/create",
            Some("replies/sensor-01"),
            "sensor-01"
        ));
        assert!(tenant_publish_allowed(
            "dev1/example/device/action/reboot",
            Some("replies/sensor-01/reboot"),
            "sensor-01"
        ));
    }
}
