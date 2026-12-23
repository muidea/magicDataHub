//! Pure-Rust CAS RS256 JWKS verifier and OAuth2 client_credentials token client.
//!
//! Uses only already-locked `ring`, `base64`, `hyper`, and `serde_json` with zero `unsafe`.
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use bytes::Bytes;
use datahub_config::platform::namespace_scope_allows;
use http_body_util::{BodyExt, Full};
use hyper::{Method, Request, StatusCode, header};
use hyper_util::rt::TokioIo;
use ring::signature::{RSA_PKCS1_2048_8192_SHA256, RsaPublicKeyComponents};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    fmt, fs,
    io::Read,
    path::Path,
    sync::Arc,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::sync::Mutex;

const JWKS_CACHE_TTL: Duration = Duration::from_secs(300);
const HTTP_TIMEOUT: Duration = Duration::from_secs(4);
const MAX_JWKS_BYTES: usize = 256 * 1024;
const MAX_TOKEN_RESPONSE_BYTES: usize = 64 * 1024;
const MAX_CREDENTIAL_BYTES: usize = 64 * 1024;
const CLOCK_SKEW_SECS: i64 = 30;
const TOKEN_REFRESH_MARGIN: Duration = Duration::from_secs(30);

/// Error returned when verifying a CAS bearer token or acquiring a workload token.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CasAuthError {
    InvalidToken(&'static str),
    Unavailable(&'static str),
    InvalidConfig(&'static str),
}

impl fmt::Display for CasAuthError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidToken(msg) | Self::Unavailable(msg) | Self::InvalidConfig(msg) => {
                f.write_str(msg)
            }
        }
    }
}

impl std::error::Error for CasAuthError {}

/// Verified CAS JWT principal extracted after signature, issuer, audience, and expiry checks.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CasPrincipal {
    pub subject: String,
    pub issuer: String,
    pub namespace: String,
    pub active_namespace: String,
    pub namespace_scope: String,
    pub endpoint_id: i64,
    pub account_id: i64,
    pub client_id: String,
    pub scopes: Vec<String>,
    pub audiences: Vec<String>,
}

impl CasPrincipal {
    pub fn is_service(&self) -> bool {
        self.endpoint_id > 0
            && !self.client_id.trim().is_empty()
            && self.subject == format!("endpoint:{}", self.endpoint_id)
    }

    pub fn is_human(&self) -> bool {
        !self.is_service() && (self.account_id > 0 || self.subject.starts_with("account:"))
    }

    pub fn has_scope(&self, expected: &str) -> bool {
        let wanted = expected.trim();
        !wanted.is_empty() && self.scopes.iter().any(|s| s == wanted)
    }

    pub fn has_audience(&self, expected: &str) -> bool {
        let wanted = expected.trim();
        !wanted.is_empty() && self.audiences.iter().any(|a| a == wanted)
    }

    pub fn allows_namespace(&self, target: &str) -> bool {
        if target.trim().is_empty() {
            return false;
        }
        if self.active_namespace == target || self.namespace == target {
            return true;
        }
        !self.namespace_scope.is_empty() && namespace_scope_allows(&self.namespace_scope, target)
    }
}

#[derive(Clone)]
struct RsaJwk {
    n: Vec<u8>,
    e: Vec<u8>,
}

#[derive(Default)]
struct JwksCache {
    keys: HashMap<String, RsaJwk>,
    fetched_at: Option<Instant>,
}

enum JwksSource {
    Remote { url: String },
    Static,
}

/// Verifies CAS RS256 JWTs against a cached remote JWKS endpoint or static test JWKS.
pub struct CasJwksVerifier {
    source: JwksSource,
    default_issuer: String,
    default_namespace: String,
    audiences: Vec<String>,
    cache: Mutex<JwksCache>,
}

impl fmt::Debug for CasJwksVerifier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CasJwksVerifier")
            .field("default_issuer", &self.default_issuer)
            .field("default_namespace", &self.default_namespace)
            .field("audiences", &self.audiences)
            .finish()
    }
}

#[derive(Deserialize)]
struct JwksDocument {
    keys: Vec<JwkEntry>,
}

#[derive(Deserialize)]
struct JwkEntry {
    kty: String,
    #[serde(default)]
    kid: String,
    #[serde(default)]
    alg: String,
    #[serde(default, rename = "use")]
    key_use: String,
    #[serde(default)]
    n: String,
    #[serde(default)]
    e: String,
}

#[derive(Deserialize)]
struct JwtHeader {
    alg: String,
    #[serde(default)]
    kid: String,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum StringOrVec {
    One(String),
    Many(Vec<String>),
}

impl StringOrVec {
    fn into_vec(self) -> Vec<String> {
        match self {
            Self::One(s) => vec![s],
            Self::Many(list) => list,
        }
    }
}

#[derive(Deserialize)]
struct RawClaims {
    #[serde(default)]
    iss: String,
    #[serde(default)]
    sub: String,
    aud: Option<StringOrVec>,
    #[serde(default)]
    exp: Option<i64>,
    #[serde(default)]
    nbf: Option<i64>,
    #[serde(default)]
    iat: Option<i64>,
    scope: Option<StringOrVec>,
    #[serde(default)]
    namespace: String,
    #[serde(default)]
    active_namespace: String,
    #[serde(default)]
    namespace_scope: Option<StringOrVec>,
    #[serde(default)]
    endpoint_id: i64,
    #[serde(default)]
    account_id: i64,
    #[serde(default)]
    client_id: String,
}

impl CasJwksVerifier {
    pub fn new(
        jwks_url: String,
        default_issuer: String,
        default_namespace: String,
        audiences: Vec<String>,
    ) -> Result<Self, CasAuthError> {
        if !jwks_url.starts_with("http://") {
            return Err(CasAuthError::InvalidConfig(
                "CAS JWKS URL must use http:// internal endpoint",
            ));
        }
        let cleaned_issuer = default_issuer.trim().trim_end_matches('/').to_owned();
        if cleaned_issuer.is_empty() {
            return Err(CasAuthError::InvalidConfig("OAuth issuer is required"));
        }
        let cleaned_ns = default_namespace.trim().to_owned();
        if cleaned_ns.is_empty() {
            return Err(CasAuthError::InvalidConfig("default namespace is required"));
        }
        let cleaned_auds: Vec<String> = audiences
            .into_iter()
            .map(|a| a.trim().to_owned())
            .filter(|a| !a.is_empty())
            .collect();
        if cleaned_auds.is_empty() {
            return Err(CasAuthError::InvalidConfig(
                "at least one verifier audience is required",
            ));
        }
        Ok(Self {
            source: JwksSource::Remote {
                url: jwks_url.trim().to_owned(),
            },
            default_issuer: cleaned_issuer,
            default_namespace: cleaned_ns,
            audiences: cleaned_auds,
            cache: Mutex::new(JwksCache::default()),
        })
    }

    pub fn from_static_jwks(
        jwks_json: &[u8],
        default_issuer: impl Into<String>,
        default_namespace: impl Into<String>,
        audiences: Vec<String>,
    ) -> Result<Self, CasAuthError> {
        let keys = parse_jwks(jwks_json)?;
        Ok(Self {
            source: JwksSource::Static,
            default_issuer: default_issuer.into().trim_end_matches('/').to_owned(),
            default_namespace: default_namespace.into().trim().to_owned(),
            audiences,
            cache: Mutex::new(JwksCache {
                keys,
                fetched_at: Some(Instant::now()),
            }),
        })
    }

    pub fn default_namespace(&self) -> &str {
        &self.default_namespace
    }

    pub async fn verify_token(
        &self,
        token: &str,
        required_audiences: Option<&[&str]>,
    ) -> Result<CasPrincipal, CasAuthError> {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|_| CasAuthError::Unavailable("system clock unavailable"))?
            .as_secs() as i64;
        self.verify_token_at(token, required_audiences, now).await
    }

    pub async fn verify_token_at(
        &self,
        token: &str,
        required_audiences: Option<&[&str]>,
        now_unix_secs: i64,
    ) -> Result<CasPrincipal, CasAuthError> {
        let token = token.trim();
        if token.is_empty() || token.len() > 32 * 1024 {
            return Err(CasAuthError::InvalidToken("missing or oversized token"));
        }
        let mut parts = token.split('.');
        let (Some(header_b64), Some(claims_b64), Some(sig_b64), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            return Err(CasAuthError::InvalidToken("malformed JWT structure"));
        };
        let header_bytes = URL_SAFE_NO_PAD
            .decode(header_b64)
            .map_err(|_| CasAuthError::InvalidToken("invalid JWT header encoding"))?;
        let header: JwtHeader = serde_json::from_slice(&header_bytes)
            .map_err(|_| CasAuthError::InvalidToken("invalid JWT header JSON"))?;
        if header.alg != "RS256" || header.kid.trim().is_empty() {
            return Err(CasAuthError::InvalidToken(
                "JWT must use RS256 with a non-empty kid",
            ));
        }

        let sig_bytes = URL_SAFE_NO_PAD
            .decode(sig_b64)
            .map_err(|_| CasAuthError::InvalidToken("invalid JWT signature encoding"))?;
        let signed_len = header_b64.len() + 1 + claims_b64.len();
        let signed_input = &token.as_bytes()[..signed_len];

        let jwk = self.lookup_key(&header.kid).await?;
        let key = RsaPublicKeyComponents {
            n: jwk.n.as_slice(),
            e: jwk.e.as_slice(),
        };
        key.verify(&RSA_PKCS1_2048_8192_SHA256, signed_input, &sig_bytes)
            .map_err(|_| CasAuthError::InvalidToken("JWT signature verification failed"))?;

        let claims_bytes = URL_SAFE_NO_PAD
            .decode(claims_b64)
            .map_err(|_| CasAuthError::InvalidToken("invalid JWT payload encoding"))?;
        let claims: RawClaims = serde_json::from_slice(&claims_bytes)
            .map_err(|_| CasAuthError::InvalidToken("invalid JWT payload JSON"))?;

        let exp = claims
            .exp
            .ok_or(CasAuthError::InvalidToken("JWT missing exp claim"))?;
        if now_unix_secs > exp.saturating_add(CLOCK_SKEW_SECS) {
            return Err(CasAuthError::InvalidToken("JWT expired"));
        }
        if let Some(nbf) = claims.nbf
            && now_unix_secs.saturating_add(CLOCK_SKEW_SECS) < nbf
        {
            return Err(CasAuthError::InvalidToken("JWT not yet valid"));
        }
        if let Some(iat) = claims.iat
            && iat > now_unix_secs.saturating_add(CLOCK_SKEW_SECS)
        {
            return Err(CasAuthError::InvalidToken("JWT issued in the future"));
        }

        let audiences = normalize_audiences(claims.aud);
        let allowed_auds: Vec<&str> = match required_audiences {
            Some(list) => list.to_vec(),
            None => self.audiences.iter().map(String::as_str).collect(),
        };
        if !audiences
            .iter()
            .any(|aud| allowed_auds.iter().any(|allowed| aud == allowed))
        {
            return Err(CasAuthError::InvalidToken("JWT audience rejected"));
        }

        let namespace = claims.namespace.trim().to_owned();
        let active_namespace = if claims.active_namespace.trim().is_empty() {
            namespace.clone()
        } else {
            claims.active_namespace.trim().to_owned()
        };
        let issuer = claims.iss.trim().trim_end_matches('/').to_owned();
        if !issuer_allowed(
            &issuer,
            &self.default_issuer,
            &self.default_namespace,
            &namespace,
        ) {
            return Err(CasAuthError::InvalidToken("JWT issuer rejected"));
        }

        let subject = claims.sub.trim().to_owned();
        if subject.is_empty() {
            return Err(CasAuthError::InvalidToken("JWT missing subject"));
        }
        let account_id = if claims.account_id > 0 {
            claims.account_id
        } else if claims.endpoint_id == 0 {
            subject
                .strip_prefix("account:")
                .and_then(|raw| raw.parse::<i64>().ok())
                .filter(|&id| id > 0)
                .unwrap_or(0)
        } else {
            0
        };
        let scopes = normalize_scopes(claims.scope);

        Ok(CasPrincipal {
            subject,
            issuer,
            namespace,
            active_namespace,
            namespace_scope: normalize_namespace_scope(claims.namespace_scope),
            endpoint_id: claims.endpoint_id,
            account_id,
            client_id: claims.client_id.trim().to_owned(),
            scopes,
            audiences,
        })
    }

    async fn lookup_key(&self, kid: &str) -> Result<RsaJwk, CasAuthError> {
        let mut cache = self.cache.lock().await;
        let fresh = cache
            .fetched_at
            .is_some_and(|at| at.elapsed() < JWKS_CACHE_TTL);
        if fresh && let Some(key) = cache.keys.get(kid) {
            return Ok(key.clone());
        }
        match &self.source {
            JwksSource::Static => cache
                .keys
                .get(kid)
                .cloned()
                .ok_or(CasAuthError::InvalidToken("unknown JWT kid")),
            JwksSource::Remote { url } => {
                // Single forced refresh on cache expiry or unknown kid.
                let body = http_request(Method::GET, url, None, None, MAX_JWKS_BYTES).await?;
                let keys = parse_jwks(&body)?;
                cache.keys = keys;
                cache.fetched_at = Some(Instant::now());
                cache
                    .keys
                    .get(kid)
                    .cloned()
                    .ok_or(CasAuthError::InvalidToken("unknown JWT kid"))
            }
        }
    }
}

fn parse_jwks(raw: &[u8]) -> Result<HashMap<String, RsaJwk>, CasAuthError> {
    let doc: JwksDocument =
        serde_json::from_slice(raw).map_err(|_| CasAuthError::Unavailable("invalid JWKS JSON"))?;
    let mut keys = HashMap::new();
    for entry in doc.keys {
        if entry.kty != "RSA" || entry.kid.trim().is_empty() {
            continue;
        }
        if !entry.alg.is_empty() && entry.alg != "RS256" {
            continue;
        }
        if !entry.key_use.is_empty() && entry.key_use != "sig" {
            continue;
        }
        let Ok(n) = URL_SAFE_NO_PAD.decode(entry.n.trim()) else {
            continue;
        };
        let Ok(e) = URL_SAFE_NO_PAD.decode(entry.e.trim()) else {
            continue;
        };
        if n.is_empty() || e.is_empty() {
            continue;
        }
        keys.insert(entry.kid.trim().to_owned(), RsaJwk { n, e });
    }
    if keys.is_empty() {
        return Err(CasAuthError::Unavailable(
            "JWKS contained no usable RS256 keys",
        ));
    }
    Ok(keys)
}

fn normalize_audiences(raw: Option<StringOrVec>) -> Vec<String> {
    match raw {
        Some(v) => v
            .into_vec()
            .into_iter()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .collect(),
        None => Vec::new(),
    }
}

fn normalize_scopes(raw: Option<StringOrVec>) -> Vec<String> {
    let Some(value) = raw else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for item in value.into_vec() {
        for part in item.split_whitespace() {
            if !part.is_empty() && !out.iter().any(|existing| existing == part) {
                out.push(part.to_owned());
            }
        }
    }
    out
}

fn normalize_namespace_scope(raw: Option<StringOrVec>) -> String {
    let Some(value) = raw else {
        return String::new();
    };
    let mut out = Vec::new();
    for item in value.into_vec() {
        for part in item.split(',') {
            let trimmed = part.trim();
            if trimmed == "*" {
                return "*".to_owned();
            }
            if !trimmed.is_empty() {
                out.push(trimmed.to_owned());
            }
        }
    }
    out.sort();
    out.dedup();
    out.join(",")
}

fn issuer_allowed(
    actual: &str,
    default_issuer: &str,
    default_namespace: &str,
    token_namespace: &str,
) -> bool {
    if actual.is_empty() {
        return false;
    }
    if actual == default_issuer {
        return true;
    }
    if token_namespace.is_empty()
        || default_namespace.is_empty()
        || !valid_dns_label(token_namespace)
    {
        return false;
    }
    let Some((scheme, rest)) = default_issuer.split_once("://") else {
        return false;
    };
    let (host, port_suffix) = match rest.rsplit_once(':') {
        Some((h, p)) if p.chars().all(|c| c.is_ascii_digit()) && !h.contains(']') => {
            (h, &rest[h.len()..])
        }
        _ => (rest, ""),
    };
    let mut labels: Vec<&str> = host.split('.').collect();
    if labels.len() < 2 || labels[0] != default_namespace {
        return false;
    }
    labels[0] = token_namespace;
    let expected = format!("{scheme}://{}{port_suffix}", labels.join("."));
    actual == expected
}

fn valid_dns_label(label: &str) -> bool {
    let bytes = label.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 63
        && bytes[0].is_ascii_alphanumeric()
        && bytes[bytes.len() - 1].is_ascii_alphanumeric()
        && bytes
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-')
}

/// OAuth2 client credential material loaded from a non-symlink 0600 file or directory.
#[derive(Clone)]
pub struct WorkloadCredential {
    pub client_id: String,
    client_secret: String,
    pub client_namespace: String,
    pub namespace: String,
}

impl fmt::Debug for WorkloadCredential {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WorkloadCredential")
            .field("client_id", &self.client_id)
            .field("client_secret", &"[REDACTED]")
            .field("client_namespace", &self.client_namespace)
            .field("namespace", &self.namespace)
            .finish()
    }
}

#[derive(Deserialize)]
struct RawWorkloadCredential {
    #[serde(default, rename = "clientId")]
    client_id: String,
    #[serde(default, rename = "client_id")]
    client_id_snake: String,
    #[serde(default, rename = "clientSecret")]
    client_secret: String,
    #[serde(default, rename = "client_secret")]
    client_secret_snake: String,
    #[serde(default, rename = "clientNamespace")]
    client_namespace: String,
    #[serde(default, rename = "client_namespace")]
    client_namespace_snake: String,
    #[serde(default)]
    namespace: String,
}

fn first_non_empty(a: &str, b: &str) -> String {
    let a = a.trim();
    if !a.is_empty() {
        a.to_owned()
    } else {
        b.trim().to_owned()
    }
}

fn read_regular_non_symlink(path: &Path, limit: usize) -> Result<Vec<u8>, CasAuthError> {
    let meta = fs::symlink_metadata(path)
        .map_err(|_| CasAuthError::InvalidConfig("workload credential path unavailable"))?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(CasAuthError::InvalidConfig(
            "workload credential file must be a regular non-symlink file",
        ));
    }
    let mut out = Vec::new();
    fs::File::open(path)
        .map_err(|_| CasAuthError::InvalidConfig("failed to open workload credential file"))?
        .take(limit as u64 + 1)
        .read_to_end(&mut out)
        .map_err(|_| CasAuthError::InvalidConfig("failed to read workload credential file"))?;
    if out.len() > limit {
        return Err(CasAuthError::InvalidConfig(
            "workload credential file exceeds size limit",
        ));
    }
    Ok(out)
}

fn load_credential_json(path: &Path) -> Result<Option<WorkloadCredential>, CasAuthError> {
    let meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => {
            return Err(CasAuthError::InvalidConfig(
                "workload credential file unavailable",
            ));
        }
    };
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(CasAuthError::InvalidConfig(
            "workload credential file must be a regular non-symlink file",
        ));
    }
    let raw = read_regular_non_symlink(path, MAX_CREDENTIAL_BYTES)?;
    let parsed: RawWorkloadCredential = serde_json::from_slice(&raw)
        .map_err(|_| CasAuthError::InvalidConfig("invalid workload credential JSON"))?;
    let client_id = first_non_empty(&parsed.client_id, &parsed.client_id_snake);
    let client_secret = first_non_empty(&parsed.client_secret, &parsed.client_secret_snake);
    if client_id.is_empty() || client_secret.is_empty() {
        return Err(CasAuthError::InvalidConfig(
            "workload credential JSON missing clientId or clientSecret",
        ));
    }
    Ok(Some(WorkloadCredential {
        client_id,
        client_secret,
        client_namespace: first_non_empty(&parsed.client_namespace, &parsed.client_namespace_snake),
        namespace: parsed.namespace.trim().to_owned(),
    }))
}

impl WorkloadCredential {
    /// Matches magicLicense's `LoadWorkloadCredentials` regular file & directory layout.
    pub fn load_from_path(path: &Path) -> Result<Self, CasAuthError> {
        let meta = fs::symlink_metadata(path)
            .map_err(|_| CasAuthError::InvalidConfig("workload auth secret path unavailable"))?;
        if meta.file_type().is_symlink() {
            return Err(CasAuthError::InvalidConfig(
                "workload auth secret path must not be a symlink",
            ));
        }
        if meta.is_file() {
            return load_credential_json(path)?.ok_or(CasAuthError::InvalidConfig(
                "workload auth secret file missing",
            ));
        }
        if !meta.is_dir() {
            return Err(CasAuthError::InvalidConfig(
                "workload auth secret path must be a regular file or directory",
            ));
        }
        for name in ["oauth-client.json", "credentials.json", "workload.json"] {
            if let Some(cred) = load_credential_json(&path.join(name))? {
                return Ok(cred);
            }
        }
        let client_id = String::from_utf8(read_regular_non_symlink(&path.join("client_id"), 4096)?)
            .map_err(|_| CasAuthError::InvalidConfig("client_id must be UTF-8"))?
            .trim()
            .to_owned();
        let client_secret = String::from_utf8(read_regular_non_symlink(
            &path.join("client_secret"),
            MAX_CREDENTIAL_BYTES,
        )?)
        .map_err(|_| CasAuthError::InvalidConfig("client_secret must be UTF-8"))?
        .trim()
        .to_owned();
        if client_id.is_empty() || client_secret.is_empty() {
            return Err(CasAuthError::InvalidConfig(
                "workload credential files missing client_id or client_secret",
            ));
        }
        let client_namespace = read_regular_non_symlink(&path.join("client_namespace"), 4096)
            .ok()
            .and_then(|b| String::from_utf8(b).ok())
            .map(|s| s.trim().to_owned())
            .unwrap_or_default();
        let namespace = read_regular_non_symlink(&path.join("namespace"), 4096)
            .ok()
            .and_then(|b| String::from_utf8(b).ok())
            .map(|s| s.trim().to_owned())
            .unwrap_or_default();
        Ok(Self {
            client_id,
            client_secret,
            client_namespace,
            namespace,
        })
    }
}

struct CachedToken {
    access_token: String,
    expires_at: Instant,
}

enum TokenSource {
    Remote {
        token_url: String,
        credential: WorkloadCredential,
        default_namespace: String,
        scope: String,
    },
    Static(String),
}

/// Acquires and caches short-lived CAS workload JWTs via OAuth2 `client_credentials`.
pub struct CasWorkloadTokenClient {
    source: TokenSource,
    cache: Mutex<Option<CachedToken>>,
}

impl fmt::Debug for CasWorkloadTokenClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CasWorkloadTokenClient").finish()
    }
}

#[derive(Deserialize)]
struct OAuthTokenResponse {
    access_token: String,
    #[serde(default)]
    token_type: String,
    #[serde(default)]
    expires_in: u64,
}

impl CasWorkloadTokenClient {
    pub fn new(
        token_url: String,
        credential: WorkloadCredential,
        default_namespace: String,
        scope: String,
    ) -> Result<Self, CasAuthError> {
        if !token_url.starts_with("http://") {
            return Err(CasAuthError::InvalidConfig(
                "CAS token URL must use http:// internal endpoint",
            ));
        }
        if scope.trim().is_empty() {
            return Err(CasAuthError::InvalidConfig("OAuth scope is required"));
        }
        Ok(Self {
            source: TokenSource::Remote {
                token_url: token_url.trim().to_owned(),
                credential,
                default_namespace: default_namespace.trim().to_owned(),
                scope: scope.trim().to_owned(),
            },
            cache: Mutex::new(None),
        })
    }

    pub fn from_static_token(token: impl Into<String>) -> Self {
        Self {
            source: TokenSource::Static(token.into()),
            cache: Mutex::new(None),
        }
    }

    pub async fn access_token(&self) -> Result<String, CasAuthError> {
        match &self.source {
            TokenSource::Static(token) => Ok(token.clone()),
            TokenSource::Remote {
                token_url,
                credential,
                default_namespace,
                scope,
            } => {
                let mut cache = self.cache.lock().await;
                if let Some(cached) = cache.as_ref()
                    && cached.expires_at.saturating_duration_since(Instant::now())
                        > TOKEN_REFRESH_MARGIN
                {
                    return Ok(cached.access_token.clone());
                }
                let ns = if !credential.namespace.is_empty() {
                    credential.namespace.as_str()
                } else {
                    default_namespace.as_str()
                };
                let form = format!(
                    "grant_type=client_credentials&client_id={}&client_secret={}&namespace={}&scope={}",
                    form_urlencode(&credential.client_id),
                    form_urlencode(&credential.client_secret),
                    form_urlencode(ns),
                    form_urlencode(scope),
                );
                let started = Instant::now();
                let raw = http_request(
                    Method::POST,
                    token_url,
                    Some("application/x-www-form-urlencoded"),
                    Some(form.into_bytes()),
                    MAX_TOKEN_RESPONSE_BYTES,
                )
                .await?;
                let parsed: OAuthTokenResponse = serde_json::from_slice(&raw)
                    .map_err(|_| CasAuthError::Unavailable("invalid CAS token response JSON"))?;
                if parsed.access_token.trim().is_empty()
                    || !parsed.token_type.eq_ignore_ascii_case("bearer")
                    || parsed.expires_in == 0
                {
                    return Err(CasAuthError::Unavailable(
                        "CAS token response missing bearer access_token or expires_in",
                    ));
                }
                let ttl = Duration::from_secs(parsed.expires_in.clamp(31, 86_400));
                let token = parsed.access_token;
                *cache = Some(CachedToken {
                    access_token: token.clone(),
                    expires_at: started + ttl,
                });
                Ok(token)
            }
        }
    }

    pub async fn invalidate(&self, failed_token: &str) {
        let mut cache = self.cache.lock().await;
        if cache
            .as_ref()
            .is_some_and(|c| failed_token.is_empty() || c.access_token == failed_token)
        {
            *cache = None;
        }
    }
}

fn form_urlencode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for &b in value.as_bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => {
                const HEX: &[u8; 16] = b"0123456789ABCDEF";
                out.push('%');
                out.push(HEX[(b >> 4) as usize] as char);
                out.push(HEX[(b & 0x0f) as usize] as char);
            }
        }
    }
    out
}

async fn http_request(
    method: Method,
    url: &str,
    content_type: Option<&str>,
    body: Option<Vec<u8>>,
    max_bytes: usize,
) -> Result<Vec<u8>, CasAuthError> {
    let rest = url
        .strip_prefix("http://")
        .ok_or(CasAuthError::InvalidConfig("only http:// URLs supported"))?;
    let (authority, path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, "/"),
    };
    if authority.is_empty() {
        return Err(CasAuthError::InvalidConfig("empty URL authority"));
    }
    let mut builder = Request::builder()
        .method(method)
        .uri(path)
        .header(header::HOST, authority)
        .header(header::ACCEPT, "application/json")
        .header(header::CONNECTION, "close");
    if let Some(ct) = content_type {
        builder = builder.header(header::CONTENT_TYPE, ct);
    }
    let req = builder
        .body(Full::new(Bytes::from(body.unwrap_or_default())))
        .map_err(|_| CasAuthError::Unavailable("failed to construct HTTP request"))?;

    let run = async {
        let stream = tokio::net::TcpStream::connect(authority)
            .await
            .map_err(|_| CasAuthError::Unavailable("failed to connect to CAS endpoint"))?;
        let io = TokioIo::new(stream);
        let (mut sender, mut conn) = hyper::client::conn::http1::handshake(io)
            .await
            .map_err(|_| CasAuthError::Unavailable("CAS HTTP handshake failed"))?;
        let mut send = Box::pin(sender.send_request(req));
        let response = loop {
            tokio::select! {
                res = &mut conn => {
                    if res.is_err() {
                        return Err(CasAuthError::Unavailable("CAS connection closed early"));
                    }
                }
                resp = &mut send => {
                    break resp.map_err(|_| CasAuthError::Unavailable("CAS HTTP request failed"))?;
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
                        return Err(CasAuthError::Unavailable("CAS response stream closed"));
                    }
                }
                frame = resp_body.frame() => {
                    match frame {
                        Some(Ok(frame)) => {
                            if let Some(chunk) = frame.data_ref() {
                                if raw.len() + chunk.len() > max_bytes {
                                    return Err(CasAuthError::Unavailable("CAS response exceeded size cap"));
                                }
                                raw.extend_from_slice(chunk);
                            }
                        }
                        Some(Err(_)) => return Err(CasAuthError::Unavailable("CAS response read error")),
                        None => break,
                    }
                }
            }
        }
        if status != StatusCode::OK {
            return Err(CasAuthError::Unavailable(
                "CAS endpoint returned non-200 status",
            ));
        }
        Ok(raw)
    };
    tokio::time::timeout(HTTP_TIMEOUT, run)
        .await
        .map_err(|_| CasAuthError::Unavailable("CAS request timed out"))?
}

/// Shared convenience handle wiring verifier and optional workload token client.
#[derive(Clone, Debug)]
pub struct CasRuntimeAuth {
    pub verifier: Arc<CasJwksVerifier>,
    pub gateway_token_client: Option<Arc<CasWorkloadTokenClient>>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use ring::{
        rand::SystemRandom,
        signature::{KeyPair, RSA_PKCS1_SHA256, RsaKeyPair},
    };
    use std::sync::atomic::{AtomicU64, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    // Pre-generated 2048-bit RSA PKCS#8 test key? Ring doesn't ship keygen, so generate via openssl in test?
    // Wait: ring::signature::RsaKeyPair only parses PKCS#8; let's check if we should embed a deterministic
    // test-only PKCS#8 DER generated once or generate via `openssl` in unit test. Wait: embedding a static
    // test RSA key in base64 works without openssl! Let's compute test key or verify via helper.
    fn load_test_rsa_key() -> (RsaKeyPair, String) {
        let output = std::process::Command::new("openssl")
            .args([
                "genpkey",
                "-algorithm",
                "RSA",
                "-pkeyopt",
                "rsa_keygen_bits:2048",
                "-outform",
                "DER",
            ])
            .output()
            .expect("openssl genpkey required for RSA test fixture");
        assert!(output.status.success(), "openssl failed");
        let pair = RsaKeyPair::from_der(&output.stdout).expect("valid rsa der");
        let pub_der = std::process::Command::new("openssl")
            .args(["rsa", "-inform", "DER", "-modulus", "-noout"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .and_then(|mut child| {
                use std::io::Write;
                child.stdin.as_mut().unwrap().write_all(&output.stdout)?;
                child.wait_with_output()
            })
            .expect("openssl modulus");
        assert!(pub_der.status.success());
        let modulus_out = String::from_utf8_lossy(&pub_der.stdout);
        let raw_hex = modulus_out
            .trim()
            .strip_prefix("Modulus=")
            .expect("Modulus= prefix");
        let trimmed = raw_hex.trim_start_matches("00");
        let modulus_hex = if trimmed.len() % 2 == 1 {
            format!("0{trimmed}")
        } else {
            trimmed.to_owned()
        };
        let n_bytes = hex_decode(&modulus_hex);
        let n_b64 = URL_SAFE_NO_PAD.encode(&n_bytes);
        let e_b64 = URL_SAFE_NO_PAD.encode([0x01u8, 0x00, 0x01]);
        let jwk = serde_json::json!({
            "keys": [{
                "kty": "RSA",
                "kid": "k1",
                "alg": "RS256",
                "use": "sig",
                "n": n_b64,
                "e": e_b64
            }]
        });
        let _ = pair.public_key().as_ref();
        (pair, jwk.to_string())
    }

    fn hex_decode(hex: &str) -> Vec<u8> {
        (0..hex.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap())
            .collect()
    }

    fn sign_jwt(pair: &RsaKeyPair, kid: &str, claims: &serde_json::Value) -> String {
        let header = serde_json::json!({ "alg": "RS256", "typ": "JWT", "kid": kid });
        let h = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&header).unwrap());
        let p = URL_SAFE_NO_PAD.encode(serde_json::to_vec(claims).unwrap());
        let signing_input = format!("{h}.{p}");
        let rng = SystemRandom::new();
        let mut sig = vec![0u8; pair.public().modulus_len()];
        pair.sign(&RSA_PKCS1_SHA256, &rng, signing_input.as_bytes(), &mut sig)
            .unwrap();
        let s = URL_SAFE_NO_PAD.encode(&sig);
        format!("{signing_input}.{s}")
    }

    #[tokio::test]
    async fn verifies_rs256_claims_tenant_issuer_and_rejects_bad_tokens() {
        let (pair, jwks) = load_test_rsa_key();
        let verifier = CasJwksVerifier::from_static_jwks(
            jwks.as_bytes(),
            "https://panel.local.vpc",
            "panel",
            vec!["api://magicdatahub".into()],
        )
        .unwrap();

        let now = 1_750_000_000i64;
        let claims = serde_json::json!({
            "iss": "https://t001.local.vpc",
            "sub": "account:42",
            "aud": ["api://magicdatahub"],
            "exp": now + 300,
            "iat": now - 10,
            "namespace": "t001",
            "active_namespace": "t001",
            "namespace_scope": "t001",
            "account_id": 42,
            "scope": "magicdatahub.usage.identity.read magicdatahub.usage.sources.read"
        });
        let token = sign_jwt(&pair, "k1", &claims);
        let principal = verifier.verify_token_at(&token, None, now).await.unwrap();
        assert!(principal.is_human());
        assert!(!principal.is_service());
        assert!(principal.has_scope("magicdatahub.usage.sources.read"));
        assert!(principal.allows_namespace("t001"));
        assert!(!principal.allows_namespace("t002"));

        // Tampered signature rejected.
        let mut tampered = token.clone();
        tampered.pop();
        tampered.push(if token.ends_with('A') { 'B' } else { 'A' });
        assert!(
            verifier
                .verify_token_at(&tampered, None, now)
                .await
                .is_err()
        );

        // Expired token rejected.
        assert!(
            verifier
                .verify_token_at(&token, None, now + 400)
                .await
                .is_err()
        );

        // Wrong audience rejected.
        let wrong_aud = sign_jwt(
            &pair,
            "k1",
            &serde_json::json!({
                "iss": "https://panel.local.vpc",
                "sub": "endpoint:9",
                "aud": "api://other",
                "exp": now + 300,
                "namespace": "panel",
                "endpoint_id": 9,
                "account_id": 1,
                "client_id": "svc-1",
                "scope": ["magicrunner.operations.runtime-execution.read"]
            }),
        );
        assert!(
            verifier
                .verify_token_at(&wrong_aud, None, now)
                .await
                .is_err()
        );

        // Unknown issuer rejected.
        let wrong_iss = sign_jwt(
            &pair,
            "k1",
            &serde_json::json!({
                "iss": "https://evil.example",
                "sub": "account:42",
                "aud": "api://magicdatahub",
                "exp": now + 300,
                "namespace": "t001"
            }),
        );
        assert!(
            verifier
                .verify_token_at(&wrong_iss, None, now)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn refreshes_jwks_on_unknown_kid_and_exchanges_client_credentials() {
        let (pair, jwks) = load_test_rsa_key();
        let jwks_v2 = jwks.replace("\"k1\"", "\"k2\"");
        let calls = Arc::new(AtomicU64::new(0));
        let calls_srv = Arc::clone(&calls);
        let jwks_v1 = jwks.clone();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = [0u8; 2048];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let body = if req.starts_with("GET /oauth/jwks") {
                    let count = calls_srv.fetch_add(1, Ordering::Relaxed);
                    if count == 0 {
                        jwks_v1.clone()
                    } else {
                        jwks_v2.clone()
                    }
                } else {
                    assert!(req.contains("grant_type=client_credentials"));
                    serde_json::json!({
                        "access_token": "tok-1",
                        "token_type": "Bearer",
                        "expires_in": 300
                    })
                    .to_string()
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes()).await;
            }
        });

        let verifier = CasJwksVerifier::new(
            format!("http://{addr}/oauth/jwks"),
            "https://panel.local.vpc".into(),
            "panel".into(),
            vec!["api://magicrunner".into()],
        )
        .unwrap();
        let now = 1_750_000_000i64;
        let tok1 = sign_jwt(
            &pair,
            "k1",
            &serde_json::json!({
                "iss": "https://panel.local.vpc",
                "sub": "endpoint:11",
                "aud": "api://magicrunner",
                "exp": now + 300,
                "namespace": "panel",
                "endpoint_id": 11,
                "account_id": 5,
                "client_id": "gw-1",
                "scope": "magicrunner.operations.runtime-execution.read"
            }),
        );
        assert!(
            verifier
                .verify_token_at(&tok1, None, now)
                .await
                .unwrap()
                .is_service()
        );
        let tok2 = sign_jwt(
            &pair,
            "k2",
            &serde_json::json!({
                "iss": "https://panel.local.vpc",
                "sub": "endpoint:11",
                "aud": "api://magicrunner",
                "exp": now + 300,
                "namespace": "panel",
                "endpoint_id": 11,
                "account_id": 5,
                "client_id": "gw-1",
                "scope": "magicrunner.operations.runtime-execution.read"
            }),
        );
        assert!(
            verifier
                .verify_token_at(&tok2, None, now)
                .await
                .unwrap()
                .is_service()
        );
        assert_eq!(calls.load(Ordering::Relaxed), 2);

        let token_client = CasWorkloadTokenClient::new(
            format!("http://{addr}/oauth/token"),
            WorkloadCredential {
                client_id: "dh-svc".into(),
                client_secret: "secret-abc".into(),
                client_namespace: "panel".into(),
                namespace: "panel".into(),
            },
            "panel".into(),
            "magicrunner.operations.mqtt-auth.execute".into(),
        )
        .unwrap();
        assert_eq!(token_client.access_token().await.unwrap(), "tok-1");
        assert!(!format!("{token_client:?}").contains("secret-abc"));
        server.abort();
    }

    #[test]
    fn workload_credential_loads_json_and_rejects_symlinks() {
        let dir = std::env::temp_dir().join(format!("mdh-cas-cred-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("oauth-client.json");
        fs::write(
            &file,
            r#"{"clientId":"c1","clientSecret":"s1","clientNamespace":"panel","namespace":"panel"}"#,
        )
        .unwrap();
        let cred = WorkloadCredential::load_from_path(&dir).unwrap();
        assert_eq!(cred.client_id, "c1");
        assert_eq!(cred.namespace, "panel");
        assert!(!format!("{cred:?}").contains("s1"));

        #[cfg(unix)]
        {
            let link = dir.join("link-dir");
            std::os::unix::fs::symlink(&dir, &link).unwrap();
            assert!(WorkloadCredential::load_from_path(&link).is_err());
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn verifies_real_cas_access_token_with_array_namespace_scope_and_omitted_account_id() {
        let (pair, jwks) = load_test_rsa_key();
        let verifier = CasJwksVerifier::from_static_jwks(
            jwks.as_bytes(),
            "https://panel.local.vpc",
            "panel",
            vec!["api://magicdatahub".into()],
        )
        .unwrap();
        let now = 1_750_000_000i64;

        // Exact magiccas pkg/common/oauth.go AccessTokenClaims wire JSON shape.
        let real_cas_token = sign_jwt(
            &pair,
            "k1",
            &serde_json::json!({
                "authority_revision": 4,
                "iss": "https://panel.local.vpc",
                "sub": "account:1047225054437632",
                "aud": ["api://magicdatahub"],
                "exp": now + 300,
                "iat": now - 5,
                "jti": "tok-real-cas-1",
                "client_id": "client-preparation-5c933f",
                "client_namespace": "panel",
                "azp": "client-preparation-5c933f",
                "scope": "openid magicdatahub.usage.identity.read magicdatahub.management.admin.read",
                "permission_ids": ["perm:1"],
                "namespace": "panel",
                "active_namespace": "panel",
                "namespace_scope": ["panel"],
                "authorization_grants": [{
                    "owner": "/applications/b1a7b37eead14f10c5e92ea8f71b089d",
                    "scopes": ["magicdatahub.management.admin.read"]
                }]
            }),
        );
        let principal = verifier
            .verify_token_at(&real_cas_token, None, now)
            .await
            .unwrap();
        assert!(principal.is_human());
        assert!(!principal.is_service());
        assert_eq!(principal.account_id, 1_047_225_054_437_632);
        assert_eq!(principal.namespace_scope, "panel");
        assert!(principal.allows_namespace("panel"));
        assert!(!principal.allows_namespace("t001"));

        // Unsorted/duplicate array normalizes strictly ascending and deduplicated.
        let multi_ns_token = sign_jwt(
            &pair,
            "k1",
            &serde_json::json!({
                "iss": "https://panel.local.vpc",
                "sub": "account:77",
                "aud": ["api://magicdatahub"],
                "exp": now + 300,
                "iat": now - 5,
                "namespace": "panel",
                "active_namespace": "panel",
                "namespace_scope": ["t002", "t001", "t001"],
                "scope": "magicdatahub.usage.identity.read"
            }),
        );
        let multi_principal = verifier
            .verify_token_at(&multi_ns_token, None, now)
            .await
            .unwrap();
        assert_eq!(multi_principal.namespace_scope, "t001,t002");
        assert!(multi_principal.allows_namespace("t001"));
        assert!(multi_principal.allows_namespace("t002"));
        assert!(!multi_principal.allows_namespace("t003"));

        // Wildcard array normalizes to "*".
        let wildcard_token = sign_jwt(
            &pair,
            "k1",
            &serde_json::json!({
                "iss": "https://panel.local.vpc",
                "sub": "account:88",
                "aud": ["api://magicdatahub"],
                "exp": now + 300,
                "iat": now - 5,
                "namespace": "panel",
                "active_namespace": "panel",
                "namespace_scope": ["*"],
                "scope": "magicdatahub.usage.identity.read"
            }),
        );
        let wildcard_principal = verifier
            .verify_token_at(&wildcard_token, None, now)
            .await
            .unwrap();
        assert_eq!(wildcard_principal.namespace_scope, "*");
        assert!(wildcard_principal.allows_namespace("t999"));

        // Omitted / null namespace_scope normalizes to "" and still allows own/active namespace.
        for ns_scope in [serde_json::Value::Null, serde_json::json!([])] {
            let mut claims = serde_json::json!({
                "iss": "https://panel.local.vpc",
                "sub": "account:99",
                "aud": ["api://magicdatahub"],
                "exp": now + 300,
                "iat": now - 5,
                "namespace": "panel",
                "active_namespace": "panel",
                "scope": "magicdatahub.usage.identity.read"
            });
            if !ns_scope.is_null() {
                claims["namespace_scope"] = ns_scope;
            }
            let p = verifier
                .verify_token_at(&sign_jwt(&pair, "k1", &claims), None, now)
                .await
                .unwrap();
            assert_eq!(p.namespace_scope, "");
            assert!(p.allows_namespace("panel"));
            assert!(!p.allows_namespace("t001"));
        }
    }
}
