//! Platform integrated-mode environment-driven configuration and validation.
#![forbid(unsafe_code)]
use crate::{Error, Result, resolve};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fmt,
    io::Read,
    path::{Path, PathBuf},
    sync::Arc,
};

pub const EXECUTION_READ_SCOPE: &str = "magicrunner.operations.runtime-execution.read";
pub const MQTT_AUTH_EXECUTE_SCOPE: &str = "magicrunner.operations.mqtt-auth.execute";
pub const GATEWAY_BRIDGE_SCOPE: &str = "magicdatahub.bridge.gateway.connect";
pub const DEFAULT_RESOURCE_AUDIENCE: &str = "api://magicdatahub";
pub const DEFAULT_GATEWAY_AUDIENCE: &str = "api://magicrunner";
pub const MAX_SECRET_BYTES: usize = 16 * 1024;
pub const MAX_TLS_FILE_BYTES: usize = 256 * 1024;

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    #[default]
    Standalone,
    Integrated,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PlatformConfig {
    pub default_namespace: Option<String>,
    pub oauth_issuer: Option<String>,
    pub oauth_client_id: Option<String>,
    pub cas_service_endpoint: Option<String>,
    pub cas_jwks_url: Option<String>,
    pub cas_token_url: Option<String>,
    pub resource_audience: Option<String>,
    pub gateway_audience: Option<String>,
    pub gateway_endpoint: Option<String>,
    pub mqtt_auth_endpoint: Option<String>,
    pub workload_auth_secret_dir: Option<PathBuf>,
    pub pgwire_tls_cert_file: Option<PathBuf>,
    pub pgwire_tls_key_file: Option<PathBuf>,
    pub pgwire_host_port: Option<u16>,
    pub mqtt_host_port: Option<u16>,
    pub mqtt_state_file: Option<PathBuf>,
    pub sql_templates_file: Option<PathBuf>,
    pub namespace_scope: Option<String>,
}

impl PlatformConfig {
    pub fn has_any_setting(&self) -> bool {
        self.default_namespace.is_some()
            || self.oauth_issuer.is_some()
            || self.oauth_client_id.is_some()
            || self.cas_service_endpoint.is_some()
            || self.cas_jwks_url.is_some()
            || self.cas_token_url.is_some()
            || self.resource_audience.is_some()
            || self.gateway_audience.is_some()
            || self.gateway_endpoint.is_some()
            || self.mqtt_auth_endpoint.is_some()
            || self.workload_auth_secret_dir.is_some()
            || self.pgwire_tls_cert_file.is_some()
            || self.pgwire_tls_key_file.is_some()
            || self.pgwire_host_port.is_some()
            || self.mqtt_host_port.is_some()
            || self.mqtt_state_file.is_some()
            || self.sql_templates_file.is_some()
            || self.namespace_scope.is_some()
    }

    pub fn apply_process_env(&mut self, mode: &mut Mode) -> Result<()> {
        self.apply_env_overrides(mode, |key| std::env::var(key).ok())
    }

    pub fn apply_env_overrides(
        &mut self,
        mode: &mut Mode,
        lookup: impl Fn(&str) -> Option<String>,
    ) -> Result<()> {
        let non_empty = |key: &str| {
            lookup(key)
                .map(|v| v.trim().to_owned())
                .filter(|v| !v.is_empty())
        };
        if let Some(raw_mode) = non_empty("MAGICDATAHUB_MODE") {
            *mode = match raw_mode.to_ascii_lowercase().as_str() {
                "standalone" => Mode::Standalone,
                "integrated" => Mode::Integrated,
                _ => return Err(Error::Invalid("invalid MAGICDATAHUB_MODE value")),
            };
        }
        if let Some(v) = non_empty("DEFAULT_NAMESPACE") {
            self.default_namespace = Some(v);
        }
        if let Some(v) = non_empty("OAUTH_ISSUER") {
            self.oauth_issuer = Some(v);
        }
        if let Some(v) = non_empty("OAUTH_CLIENT_ID") {
            self.oauth_client_id = Some(v);
        }
        if let Some(v) = non_empty("CAS_SERVICE_ENDPOINT") {
            self.cas_service_endpoint = Some(v);
        }
        if let Some(v) = non_empty("CAS_JWKS_URL") {
            self.cas_jwks_url = Some(v);
        }
        if let Some(v) = non_empty("CAS_TOKEN_URL") {
            self.cas_token_url = Some(v);
        }
        if let Some(v) = non_empty("RESOURCE_AUDIENCE") {
            self.resource_audience = Some(v);
        }
        if let Some(v) = non_empty("GATEWAY_AUDIENCE") {
            self.gateway_audience = Some(v);
        }
        if let Some(v) = non_empty("MAGICGATEWAY_ENDPOINT") {
            self.gateway_endpoint = Some(v);
        }
        if let Some(v) = non_empty("MQTT_AUTH_ENDPOINT") {
            self.mqtt_auth_endpoint = Some(v);
        }
        if let Some(v) = non_empty("WORKLOAD_AUTH_SECRET_DIR") {
            self.workload_auth_secret_dir = Some(PathBuf::from(v));
        }
        if let Some(v) = non_empty("PGWIRE_TLS_CERT_FILE") {
            self.pgwire_tls_cert_file = Some(PathBuf::from(v));
        }
        if let Some(v) = non_empty("PGWIRE_TLS_KEY_FILE") {
            self.pgwire_tls_key_file = Some(PathBuf::from(v));
        }
        if let Some(v) = lookup("PGWIRE_HOST_PORT") {
            self.pgwire_host_port = parse_optional_host_port(&v)?;
        }
        if let Some(v) = lookup("MQTT_HOST_PORT") {
            self.mqtt_host_port = parse_optional_host_port(&v)?;
        }
        if let Some(v) = non_empty("MQTT_STATE_FILE") {
            self.mqtt_state_file = Some(PathBuf::from(v));
        }
        if let Some(v) = non_empty("SQL_TEMPLATES_FILE") {
            self.sql_templates_file = Some(PathBuf::from(v));
        }
        if let Some(v) = non_empty("NAMESPACE_SCOPE") {
            self.namespace_scope = Some(v);
        }
        Ok(())
    }

    pub fn resolve_paths(&mut self, base: &Path) -> Result<()> {
        for path in [
            &mut self.workload_auth_secret_dir,
            &mut self.pgwire_tls_cert_file,
            &mut self.pgwire_tls_key_file,
            &mut self.mqtt_state_file,
            &mut self.sql_templates_file,
        ]
        .into_iter()
        .flatten()
        {
            *path = resolve(base, path)?;
        }
        Ok(())
    }

    pub fn validate(&self, mode: Mode) -> Result<()> {
        if matches!(mode, Mode::Standalone) {
            if self.has_any_setting() {
                return Err(Error::Invalid(
                    "standalone mode must not define [platform] integrated settings",
                ));
            }
            return Ok(());
        }
        if self.pgwire_tls_cert_file.is_some() != self.pgwire_tls_key_file.is_some() {
            return Err(Error::Invalid(
                "PGWIRE_TLS_CERT_FILE and PGWIRE_TLS_KEY_FILE must be provided together",
            ));
        }
        if let Some(port) = self.pgwire_host_port {
            validate_host_port(port)?;
        }
        if let Some(port) = self.mqtt_host_port {
            validate_host_port(port)?;
        }
        let default_ns = self
            .default_namespace
            .as_deref()
            .map(str::trim)
            .unwrap_or("");
        if !valid_startup_identifier(default_ns) {
            return Err(Error::Invalid(
                "integrated mode requires valid DEFAULT_NAMESPACE",
            ));
        }
        let oauth_issuer = self.oauth_issuer.as_deref().map(str::trim).unwrap_or("");
        if !valid_http_url(oauth_issuer, false) {
            return Err(Error::Invalid(
                "integrated mode requires valid OAUTH_ISSUER origin URL",
            ));
        }
        if let Some(client_id) = self.oauth_client_id.as_deref().map(str::trim)
            && !valid_oauth_client_id(client_id)
        {
            return Err(Error::Invalid("invalid OAUTH_CLIENT_ID"));
        }
        if let Some(cas) = self.cas_service_endpoint.as_deref()
            && !valid_http_url(cas, false)
        {
            return Err(Error::Invalid("invalid CAS_SERVICE_ENDPOINT URL"));
        }
        if let Some(jwks) = self.cas_jwks_url.as_deref()
            && !valid_http_url(jwks, true)
        {
            return Err(Error::Invalid("invalid CAS_JWKS_URL URL"));
        }
        if let Some(tok) = self.cas_token_url.as_deref()
            && !valid_http_url(tok, true)
        {
            return Err(Error::Invalid("invalid CAS_TOKEN_URL URL"));
        }
        if let Some(gw) = self.gateway_endpoint.as_deref()
            && !valid_http_url(gw, true)
        {
            return Err(Error::Invalid("invalid MAGICGATEWAY_ENDPOINT URL"));
        }
        if let Some(endpoint) = self.mqtt_auth_endpoint.as_deref()
            && !valid_http_url(endpoint, true)
        {
            return Err(Error::Invalid("invalid MQTT_AUTH_ENDPOINT URL"));
        }
        let scope = self.namespace_scope.as_deref().unwrap_or("*");
        if !valid_namespace_scope(scope) {
            return Err(Error::Invalid("invalid NAMESPACE_SCOPE"));
        }
        if let Some(aud) = self.resource_audience.as_deref()
            && !valid_audience(aud)
        {
            return Err(Error::Invalid("invalid RESOURCE_AUDIENCE"));
        }
        if let Some(aud) = self.gateway_audience.as_deref()
            && !valid_audience(aud)
        {
            return Err(Error::Invalid("invalid GATEWAY_AUDIENCE"));
        }
        Ok(())
    }
}

fn parse_optional_host_port(raw: &str) -> Result<Option<u16>> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed.starts_with('0') || !trimmed.bytes().all(|b| b.is_ascii_digit()) {
        return Err(Error::Invalid("host port must be a canonical integer"));
    }
    let port: u16 = trimmed
        .parse()
        .map_err(|_| Error::Invalid("host port out of range"))?;
    validate_host_port(port)?;
    Ok(Some(port))
}

fn validate_host_port(port: u16) -> Result<()> {
    if port < 1024 {
        return Err(Error::Invalid("host port must be within 1024..=65535"));
    }
    if matches!(port, 6379 | 8080 | 8443 | 9090) {
        return Err(Error::Invalid(
            "host port conflicts with reserved platform port",
        ));
    }
    Ok(())
}

fn valid_audience(value: &str) -> bool {
    let trimmed = value.trim();
    !trimmed.is_empty()
        && trimmed != "*"
        && trimmed.len() <= 256
        && !trimmed.bytes().any(|b| b <= 0x20 || b >= 0x7f || b == b',')
}

fn valid_oauth_client_id(value: &str) -> bool {
    !value.is_empty() && value.len() <= 256 && !value.bytes().any(|b| b <= 0x20 || b >= 0x7f)
}

#[derive(Clone)]
pub struct SecretMaterial {
    raw: Arc<String>,
    sha256: [u8; 32],
    prefixed_digest: String,
}

impl SecretMaterial {
    pub fn as_str(&self) -> &str {
        &self.raw
    }

    pub fn sha256(&self) -> [u8; 32] {
        self.sha256
    }

    pub fn prefixed_digest(&self) -> &str {
        &self.prefixed_digest
    }
}

impl fmt::Debug for SecretMaterial {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

#[derive(Clone, Debug)]
pub struct PlatformRuntime {
    pub default_namespace: String,
    pub oauth_issuer: String,
    pub oauth_client_id: Option<String>,
    pub cas_service_endpoint: Option<String>,
    pub cas_jwks_url: String,
    pub cas_token_url: String,
    pub resource_audience: String,
    pub gateway_audience: String,
    pub gateway_endpoint: Option<String>,
    pub mqtt_auth_endpoint: Option<String>,
    pub workload_auth_secret_dir: Option<PathBuf>,
    pub pgwire_tls_cert_file: Option<PathBuf>,
    pub pgwire_tls_key_file: Option<PathBuf>,
    pub pgwire_host_port: Option<u16>,
    pub mqtt_host_port: Option<u16>,
    pub mqtt_state_file: Option<PathBuf>,
    pub sql_templates_file: Option<PathBuf>,
    pub namespace_scope: String,
}

impl PlatformRuntime {
    pub fn load(config: &PlatformConfig) -> Result<Self> {
        config.validate(Mode::Integrated)?;
        let default_namespace = config
            .default_namespace
            .as_deref()
            .unwrap()
            .trim()
            .to_owned();
        let oauth_issuer = config
            .oauth_issuer
            .as_deref()
            .unwrap()
            .trim()
            .trim_end_matches('/')
            .to_owned();
        let cas_service_endpoint = config
            .cas_service_endpoint
            .as_deref()
            .map(|s| s.trim().trim_end_matches('/').to_owned())
            .filter(|s| !s.is_empty());
        let cas_origin = cas_service_endpoint.as_deref().unwrap_or(&oauth_issuer);
        let cas_jwks_url = config
            .cas_jwks_url
            .clone()
            .unwrap_or_else(|| format!("{cas_origin}/oauth/jwks"));
        let cas_token_url = config
            .cas_token_url
            .clone()
            .unwrap_or_else(|| format!("{cas_origin}/oauth/token"));
        let gateway_endpoint = config
            .gateway_endpoint
            .as_deref()
            .map(|s| s.trim().trim_end_matches('/').to_owned())
            .filter(|s| !s.is_empty());
        let mqtt_auth_endpoint = config.mqtt_auth_endpoint.clone().or_else(|| {
            gateway_endpoint
                .as_deref()
                .map(|gw| format!("{gw}/api/v1/internal/mqtt/auth"))
        });

        if let (Some(cert), Some(key)) = (
            config.pgwire_tls_cert_file.as_ref(),
            config.pgwire_tls_key_file.as_ref(),
        ) {
            let _ = read_non_symlink(cert, MAX_TLS_FILE_BYTES)?;
            let _ = read_non_symlink(key, MAX_TLS_FILE_BYTES)?;
        }

        let oauth_client_id = config
            .oauth_client_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        Ok(Self {
            default_namespace,
            oauth_issuer,
            oauth_client_id,
            cas_service_endpoint,
            cas_jwks_url,
            cas_token_url,
            resource_audience: config
                .resource_audience
                .clone()
                .unwrap_or_else(|| DEFAULT_RESOURCE_AUDIENCE.to_owned()),
            gateway_audience: config
                .gateway_audience
                .clone()
                .unwrap_or_else(|| DEFAULT_GATEWAY_AUDIENCE.to_owned()),
            gateway_endpoint,
            mqtt_auth_endpoint,
            workload_auth_secret_dir: config.workload_auth_secret_dir.clone(),
            pgwire_tls_cert_file: config.pgwire_tls_cert_file.clone(),
            pgwire_tls_key_file: config.pgwire_tls_key_file.clone(),
            pgwire_host_port: config.pgwire_host_port,
            mqtt_host_port: config.mqtt_host_port,
            mqtt_state_file: config.mqtt_state_file.clone(),
            sql_templates_file: config.sql_templates_file.clone(),
            namespace_scope: config
                .namespace_scope
                .clone()
                .unwrap_or_else(|| "*".to_owned()),
        })
    }

    pub fn allows_namespace(&self, ns: &str) -> bool {
        namespace_scope_allows(&self.namespace_scope, ns)
    }

    pub fn namespace_scope(&self) -> &str {
        &self.namespace_scope
    }

    pub fn pgwire_tls_required(&self) -> bool {
        self.pgwire_tls_cert_file.is_some() && self.pgwire_tls_key_file.is_some()
    }
}

pub fn read_secret_file(path: &Path) -> Result<SecretMaterial> {
    let bytes = read_non_symlink(path, MAX_SECRET_BYTES)?;
    if !(16..=MAX_SECRET_BYTES).contains(&bytes.len())
        || !bytes.iter().all(|b| (0x21..=0x7e).contains(b))
    {
        return Err(Error::Invalid(
            "secret file must contain 16..=16384 printable ASCII bytes without whitespace",
        ));
    }
    let text =
        String::from_utf8(bytes).map_err(|_| Error::Invalid("secret file must be valid UTF-8"))?;
    let sha256: [u8; 32] = Sha256::digest(text.as_bytes()).into();
    let prefixed_digest = format!("sha256:{}", hex_lower(&sha256));
    Ok(SecretMaterial {
        raw: Arc::new(text),
        sha256,
        prefixed_digest,
    })
}

pub fn read_non_symlink(path: &Path, limit: usize) -> Result<Vec<u8>> {
    let meta = std::fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(Error::Invalid(
            "platform runtime/secret file must be a regular non-symlink file",
        ));
    }
    let mut bytes = Vec::new();
    std::fs::File::open(path)?
        .take(limit as u64 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > limit {
        return Err(Error::Invalid(
            "platform runtime/secret file exceeds size limit",
        ));
    }
    Ok(bytes)
}

pub fn valid_startup_identifier(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value.as_bytes()[0].is_ascii_alphanumeric()
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

pub fn valid_namespace_scope(scope: &str) -> bool {
    if scope == "*" {
        return true;
    }
    if scope.is_empty() || scope.len() > 128 {
        return false;
    }
    let parts: Vec<&str> = scope.split(',').collect();
    if parts.len() > 128 {
        return false;
    }
    for (idx, part) in parts.iter().enumerate() {
        if !valid_startup_identifier(part) || (idx > 0 && parts[idx - 1] >= *part) {
            return false;
        }
    }
    true
}

pub fn namespace_scope_allows(scope: &str, namespace: &str) -> bool {
    if !valid_namespace_scope(scope) || !valid_startup_identifier(namespace) {
        return false;
    }
    if scope == "*" {
        return true;
    }
    scope.split(',').any(|part| part == namespace)
}

pub fn valid_http_url(raw: &str, allow_path: bool) -> bool {
    if raw.is_empty()
        || raw.len() > 2048
        || raw.trim() != raw
        || raw.bytes().any(|b| b <= 0x20 || b >= 0x7f)
        || raw.contains(['?', '#', '@'])
    {
        return false;
    }
    let rest = if let Some(r) = raw.strip_prefix("http://") {
        r
    } else if let Some(r) = raw.strip_prefix("https://") {
        r
    } else {
        return false;
    };
    let (authority, path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, ""),
    };
    if authority.is_empty() || authority.ends_with(':') {
        return false;
    }
    if !allow_path && !path.is_empty() && path != "/" {
        return false;
    }
    let (host, port) = if let Some(inner) = authority.strip_prefix('[') {
        let Some((addr, after)) = inner.split_once(']') else {
            return false;
        };
        if addr.is_empty() {
            return false;
        }
        if after.is_empty() {
            (addr, None)
        } else if let Some(p) = after.strip_prefix(':') {
            (addr, Some(p))
        } else {
            return false;
        }
    } else if let Some((h, p)) = authority.rsplit_once(':') {
        (h, Some(p))
    } else {
        (authority, None)
    };
    if host.is_empty() {
        return false;
    }
    if let Some(port) = port {
        let Ok(number) = port.parse::<u16>() else {
            return false;
        };
        if number == 0 {
            return false;
        }
    }
    true
}

pub fn sha256_hex(data: &[u8]) -> String {
    let sum: [u8; 32] = Sha256::digest(data).into();
    hex_lower(&sum)
}

fn hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        collections::HashMap,
        sync::atomic::{AtomicU64, Ordering},
    };

    struct TempDir(PathBuf);
    impl TempDir {
        fn new() -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let dir = std::env::temp_dir().join(format!(
                "mdh-platform-cfg-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn env_overrides_derive_defaults_and_validate_boundaries() {
        let mut mode = Mode::Standalone;
        let mut cfg = PlatformConfig::default();
        let vars: HashMap<&str, &str> = HashMap::from([
            ("MAGICDATAHUB_MODE", "integrated"),
            ("DEFAULT_NAMESPACE", "panel"),
            ("OAUTH_ISSUER", "https://panel.local.vpc"),
            ("OAUTH_CLIENT_ID", "pub_datahub_1"),
            ("CAS_SERVICE_ENDPOINT", "http://magiccas:8080"),
            ("MAGICGATEWAY_ENDPOINT", "http://magicgateway:8080"),
            ("PGWIRE_HOST_PORT", "5432"),
            ("MQTT_HOST_PORT", ""),
        ]);
        cfg.apply_env_overrides(&mut mode, |k| vars.get(k).map(|v| (*v).to_owned()))
            .unwrap();
        assert_eq!(mode, Mode::Integrated);
        let rt = PlatformRuntime::load(&cfg).unwrap();
        assert_eq!(rt.resource_audience, "api://magicdatahub");
        assert_eq!(rt.oauth_client_id.as_deref(), Some("pub_datahub_1"));
        assert_eq!(rt.gateway_audience, "api://magicrunner");
        assert_eq!(rt.namespace_scope, "*");
        assert_eq!(rt.cas_jwks_url, "http://magiccas:8080/oauth/jwks");
        assert_eq!(rt.cas_token_url, "http://magiccas:8080/oauth/token");
        assert_eq!(
            rt.mqtt_auth_endpoint.as_deref(),
            Some("http://magicgateway:8080/api/v1/internal/mqtt/auth")
        );
        assert_eq!(rt.pgwire_host_port, Some(5432));
        assert_eq!(rt.mqtt_host_port, None);
        assert!(!rt.pgwire_tls_required());

        // Reserved port rejected.
        let mut bad_port = Mode::Integrated;
        let mut bad_cfg = PlatformConfig::default();
        assert!(
            bad_cfg
                .apply_env_overrides(&mut bad_port, |k| {
                    (k == "MQTT_HOST_PORT").then(|| "8080".to_owned())
                })
                .is_err()
        );

        // Standalone rejects integrated fields.
        assert!(cfg.validate(Mode::Standalone).is_err());

        // Namespace scope checks.
        assert!(namespace_scope_allows("*", "t999"));
        assert!(namespace_scope_allows("t001,t002", "t001"));
        assert!(!namespace_scope_allows("t001,t002", "t003"));
        assert!(!valid_namespace_scope("t002,t001"));
    }

    #[test]
    fn rejects_half_paired_and_symlinked_pgwire_tls_files() {
        let tmp = TempDir::new();
        let cert = tmp.0.join("tls.crt");
        let key = tmp.0.join("tls.key");
        std::fs::write(&cert, "cert-data").unwrap();
        std::fs::write(&key, "key-data").unwrap();

        let base = PlatformConfig {
            default_namespace: Some("panel".into()),
            oauth_issuer: Some("https://panel.local.vpc".into()),
            pgwire_tls_cert_file: Some(cert.clone()),
            ..Default::default()
        };
        assert!(PlatformRuntime::load(&base).is_err());

        let paired = PlatformConfig {
            pgwire_tls_key_file: Some(key.clone()),
            ..base.clone()
        };
        let rt = PlatformRuntime::load(&paired).unwrap();
        assert!(rt.pgwire_tls_required());

        #[cfg(unix)]
        {
            let link = tmp.0.join("link.key");
            std::os::unix::fs::symlink(&key, &link).unwrap();
            let symlinked = PlatformConfig {
                pgwire_tls_key_file: Some(link),
                ..base
            };
            assert!(PlatformRuntime::load(&symlinked).is_err());
        }
    }
}
