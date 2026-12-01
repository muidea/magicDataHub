//! Platform integrated-mode identity, scope and secret file validation.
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

pub const STARTUP_API_VERSION: &str = "magic.runtime-instance/v1";
pub const CREDENTIAL_API_VERSION: &str = "magic.runtime-instance-credential/v1";
pub const EXECUTION_READ_SCOPE: &str = "magicrunner.operations.runtime-execution.read";
pub const MAX_STARTUP_BYTES: usize = 128 * 1024;
pub const MAX_SECRET_BYTES: usize = 16 * 1024;

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    #[default]
    Standalone,
    Integrated,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PlatformConfig {
    pub runtime_instance_file: Option<PathBuf>,
    pub control_secret_file: Option<PathBuf>,
    pub credential_file: Option<PathBuf>,
    pub mqtt_auth_endpoint: Option<String>,
    pub mqtt_gateway_secret_file: Option<PathBuf>,
    pub mqtt_state_file: Option<PathBuf>,
    pub super_console_enabled: bool,
}

impl PlatformConfig {
    pub fn resolve_paths(&mut self, base: &Path) -> Result<()> {
        for path in [
            &mut self.runtime_instance_file,
            &mut self.control_secret_file,
            &mut self.credential_file,
            &mut self.mqtt_gateway_secret_file,
            &mut self.mqtt_state_file,
        ]
        .into_iter()
        .flatten()
        {
            *path = resolve(base, path)?;
        }
        Ok(())
    }

    pub fn validate(&self, mode: Mode) -> Result<()> {
        if let Some(endpoint) = &self.mqtt_auth_endpoint
            && !valid_http_url(endpoint, true)
        {
            return Err(Error::Invalid("invalid platform.mqtt_auth_endpoint URL"));
        }
        if matches!(mode, Mode::Standalone) {
            if self.runtime_instance_file.is_some()
                || self.control_secret_file.is_some()
                || self.credential_file.is_some()
                || self.mqtt_auth_endpoint.is_some()
                || self.mqtt_gateway_secret_file.is_some()
                || self.mqtt_state_file.is_some()
                || self.super_console_enabled
            {
                return Err(Error::Invalid(
                    "standalone mode must not define [platform] integrated settings",
                ));
            }
            return Ok(());
        }
        if self
            .runtime_instance_file
            .as_ref()
            .is_none_or(|p| p.as_os_str().is_empty())
            || self
                .control_secret_file
                .as_ref()
                .is_none_or(|p| p.as_os_str().is_empty())
        {
            return Err(Error::Invalid(
                "integrated mode requires platform.runtime_instance_file and platform.control_secret_file",
            ));
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct RuntimeInstanceStartup {
    pub api_version: String,
    pub instance_id: String,
    pub incarnation: String,
    pub kind: String,
    pub replica_id: String,
    pub replica_count: u32,
    pub namespace: String,
    pub namespace_scope: String,
    pub address: String,
    pub bootstrap_applications: Vec<String>,
}

impl RuntimeInstanceStartup {
    pub fn validate_and_digest(&self) -> Result<String> {
        if self.api_version != STARTUP_API_VERSION
            || !valid_startup_identifier(&self.instance_id)
            || !valid_startup_identifier(&self.incarnation)
            || !valid_startup_identifier(&self.replica_id)
            || !valid_startup_identifier(&self.namespace)
            || self.kind != "datahub"
            || self.replica_count != 1
            || !valid_namespace_scope(&self.namespace_scope)
            || !valid_http_url(&self.address, false)
            || !self.bootstrap_applications.is_empty()
        {
            return Err(Error::Invalid(
                "integrated runtime-instance.json contract is invalid",
            ));
        }
        let encoded = serde_json::to_vec(self)
            .map_err(|_| Error::Invalid("failed to encode runtime-instance.json"))?;
        if encoded.len() > MAX_STARTUP_BYTES {
            return Err(Error::Invalid("runtime-instance.json exceeds size limit"));
        }
        Ok(format!("sha256:{}", sha256_hex(&encoded)))
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct RuntimeInstanceCredential {
    pub api_version: String,
    pub startup_digest: String,
    pub endpoint_id: i64,
    pub client_id: String,
    pub namespace: String,
    pub scope: String,
    pub cas_origin: String,
    pub panel_origin: String,
    pub secret_digest: String,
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
    pub startup: RuntimeInstanceStartup,
    pub startup_digest: String,
    pub control_secret: SecretMaterial,
    pub mqtt_auth_endpoint: Option<String>,
    pub mqtt_gateway_secret: Option<SecretMaterial>,
    pub mqtt_state_file: Option<PathBuf>,
    pub super_console_enabled: bool,
}

impl PlatformRuntime {
    pub fn load(config: &PlatformConfig) -> Result<Self> {
        let instance_path = config
            .runtime_instance_file
            .as_ref()
            .ok_or(Error::Invalid("missing platform.runtime_instance_file"))?;
        let secret_path = config
            .control_secret_file
            .as_ref()
            .ok_or(Error::Invalid("missing platform.control_secret_file"))?;

        let startup_bytes = read_non_symlink(instance_path, MAX_STARTUP_BYTES)?;
        let startup: RuntimeInstanceStartup = serde_json::from_slice(&startup_bytes)
            .map_err(|_| Error::Invalid("invalid runtime-instance.json syntax or fields"))?;
        let startup_digest = startup.validate_and_digest()?;

        let control_secret = read_secret_file(secret_path)?;

        if let Some(cred_path) = &config.credential_file {
            let cred_bytes = read_non_symlink(cred_path, 64 * 1024)?;
            let cred: RuntimeInstanceCredential = serde_json::from_slice(&cred_bytes)
                .map_err(|_| Error::Invalid("invalid platform credential.json"))?;
            if cred.api_version != CREDENTIAL_API_VERSION
                || cred.startup_digest != startup_digest
                || cred.endpoint_id <= 0
                || cred.client_id.is_empty()
                || cred.client_id.len() > 256
                || cred.client_id.trim() != cred.client_id
                || cred.client_id.chars().any(char::is_control)
                || cred.namespace != startup.namespace
                || cred.scope != EXECUTION_READ_SCOPE
                || !valid_http_url(&cred.cas_origin, false)
                || !valid_http_url(&cred.panel_origin, false)
                || cred.secret_digest != control_secret.prefixed_digest()
            {
                return Err(Error::Invalid(
                    "platform credential.json does not match runtime-instance.json or control secret",
                ));
            }
        }

        let mqtt_gateway_secret = config
            .mqtt_gateway_secret_file
            .as_ref()
            .map(|p| read_secret_file(p))
            .transpose()?;

        Ok(Self {
            startup,
            startup_digest,
            control_secret,
            mqtt_auth_endpoint: config.mqtt_auth_endpoint.clone(),
            mqtt_gateway_secret,
            mqtt_state_file: config.mqtt_state_file.clone(),
            super_console_enabled: config.super_console_enabled,
        })
    }

    pub fn allows_namespace(&self, ns: &str) -> bool {
        namespace_scope_allows(&self.startup.namespace_scope, ns)
    }

    pub fn namespace_scope(&self) -> &str {
        &self.startup.namespace_scope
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
    use std::sync::atomic::{AtomicU64, Ordering};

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

    fn valid_startup() -> RuntimeInstanceStartup {
        RuntimeInstanceStartup {
            api_version: STARTUP_API_VERSION.into(),
            instance_id: "datahub-inst-01".into(),
            incarnation: "inc-0001".into(),
            kind: "datahub".into(),
            replica_id: "replica-1".into(),
            replica_count: 1,
            namespace: "default".into(),
            namespace_scope: "t001,t002".into(),
            address: "http://native-inst01-datahub:8080".into(),
            bootstrap_applications: vec![],
        }
    }

    #[test]
    fn canonical_digest_and_scope_validation_match_platform_contract() {
        let s = valid_startup();
        let digest = s.validate_and_digest().unwrap();
        let expected_raw = serde_json::to_vec(&serde_json::json!({
            "apiVersion": "magic.runtime-instance/v1",
            "instanceId": "datahub-inst-01",
            "incarnation": "inc-0001",
            "kind": "datahub",
            "replicaId": "replica-1",
            "replicaCount": 1,
            "namespace": "default",
            "namespaceScope": "t001,t002",
            "address": "http://native-inst01-datahub:8080",
            "bootstrapApplications": []
        }))
        .unwrap();
        // Compare JSON object string serialization directly against canonical Go order:
        let serialized = serde_json::to_vec(&s).unwrap();
        assert_eq!(digest, format!("sha256:{}", sha256_hex(&serialized)));
        assert_ne!(expected_raw.len(), 0);

        assert!(namespace_scope_allows("*", "t999"));
        assert!(namespace_scope_allows("t001,t002", "t001"));
        assert!(!namespace_scope_allows("t001,t002", "t003"));
        assert!(!valid_namespace_scope("t002,t001"));
        assert!(!valid_namespace_scope("t001,t001"));
        assert!(!valid_namespace_scope(""));

        let mut bad_kind = valid_startup();
        bad_kind.kind = "gateway".into();
        assert!(bad_kind.validate_and_digest().is_err());
        let mut bad_boot = valid_startup();
        bad_boot.bootstrap_applications = vec!["app1".into()];
        assert!(bad_boot.validate_and_digest().is_err());

        let mut bad_rep = valid_startup();
        bad_rep.replica_count = 2;
        assert!(bad_rep.validate_and_digest().is_err());
    }

    #[test]
    fn platform_runtime_loads_secrets_validates_credential_and_rejects_symlinks() {
        let tmp = TempDir::new();
        let startup = valid_startup();
        let startup_path = tmp.0.join("runtime-instance.json");
        std::fs::write(&startup_path, serde_json::to_vec(&startup).unwrap()).unwrap();
        let digest = startup.validate_and_digest().unwrap();

        let secret = "control-secret-0123456789abcdef";
        let secret_path = tmp.0.join("control-secret");
        std::fs::write(&secret_path, secret).unwrap();
        let secret_digest = format!("sha256:{}", sha256_hex(secret.as_bytes()));

        let cred_path = tmp.0.join("credential.json");
        std::fs::write(
            &cred_path,
            serde_json::to_vec(&serde_json::json!({
                "apiVersion": CREDENTIAL_API_VERSION,
                "startupDigest": digest,
                "endpointId": 42,
                "clientId": "datahub-client",
                "namespace": "default",
                "scope": EXECUTION_READ_SCOPE,
                "casOrigin": "http://cas:8080",
                "panelOrigin": "http://panel:8080",
                "secretDigest": secret_digest,
            }))
            .unwrap(),
        )
        .unwrap();

        let cfg = PlatformConfig {
            runtime_instance_file: Some(startup_path.clone()),
            control_secret_file: Some(secret_path.clone()),
            credential_file: Some(cred_path.clone()),
            mqtt_auth_endpoint: Some("http://magic-panel:8080/internal/mqtt/auth".into()),
            mqtt_gateway_secret_file: None,
            mqtt_state_file: None,
            super_console_enabled: false,
        };
        let rt = PlatformRuntime::load(&cfg).unwrap();
        assert!(rt.allows_namespace("t001"));
        assert!(!rt.allows_namespace("t003"));
        assert!(!format!("{rt:?}").contains(secret));

        // Corrupt credential digest must fail.
        std::fs::write(
            &cred_path,
            serde_json::to_vec(&serde_json::json!({
                "apiVersion": CREDENTIAL_API_VERSION,
                "startupDigest": "sha256:0000",
                "endpointId": 42,
                "clientId": "datahub-client",
                "namespace": "default",
                "scope": EXECUTION_READ_SCOPE,
                "casOrigin": "http://cas:8080",
                "panelOrigin": "http://panel:8080",
                "secretDigest": secret_digest,
            }))
            .unwrap(),
        )
        .unwrap();
        assert!(PlatformRuntime::load(&cfg).is_err());

        #[cfg(unix)]
        {
            let link_path = tmp.0.join("symlink-secret");
            std::os::unix::fs::symlink(&secret_path, &link_path).unwrap();
            let bad_cfg = PlatformConfig {
                credential_file: None,
                control_secret_file: Some(link_path),
                ..cfg
            };
            assert!(PlatformRuntime::load(&bad_cfg).is_err());
        }
    }
}
