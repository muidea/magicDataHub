use axum::{
    Json, Router,
    body::{Body, to_bytes},
    extract::State,
    http::{Method, Request, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::{
    collections::{BTreeMap, HashMap},
    fs::{self, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, SystemTime},
};

#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};

const MAX_MANAGEMENT_BODY_BYTES: usize = 65_536;
const MAX_RESPONSE_BODY_BYTES: usize = 16 * 1024 * 1024;
const DISCOVERY_SECRET_TTL_SECS: u64 = 360;

type SourceLockMap = Arc<Mutex<HashMap<(String, String), Arc<tokio::sync::Mutex<()>>>>>;

#[derive(Clone)]
pub(crate) struct CredentialsProxyState {
    credentials_directory: PathBuf,
    source_locks: SourceLockMap,
}

impl CredentialsProxyState {
    pub(crate) fn new(credentials_directory: PathBuf) -> Self {
        Self {
            credentials_directory,
            source_locks: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    async fn lock_source(&self, ns: &str, id: &str) -> tokio::sync::OwnedMutexGuard<()> {
        let mutex = {
            let mut guard = self
                .source_locks
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            Arc::clone(
                guard
                    .entry((ns.to_owned(), id.to_owned()))
                    .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(()))),
            )
        };
        mutex.lock_owned().await
    }
}

pub(crate) fn wrap_router(router: Router, credentials_directory: PathBuf) -> Router {
    let state = Arc::new(CredentialsProxyState::new(credentials_directory));
    router.layer(middleware::from_fn_with_state(state, intercept_credentials))
}

#[derive(Debug, Clone, Deserialize)]
struct ConnectionInput {
    #[serde(default)]
    kind: Option<String>,
    host: String,
    port: u16,
    database: String,
    username: String,
    #[serde(default)]
    password: Option<String>,
    #[serde(default)]
    ssl_mode: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
struct DiscoveryCredentialsInput {
    username: String,
    password: String,
    #[serde(default)]
    ssl_mode: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct ConnectionSummary {
    pub auth_mode: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub database: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub username: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ssl_mode: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SourceFamily {
    Postgres,
    Mysql,
    Scanner,
}

fn classify_kind(kind: &str) -> std::result::Result<SourceFamily, &'static str> {
    match kind.trim().to_ascii_lowercase().as_str() {
        "postgres" | "greenplum" | "kingbasees" => Ok(SourceFamily::Postgres),
        "mysql" | "mariadb" | "starrocks" => Ok(SourceFamily::Mysql),
        "oracle" | "sqlserver" | "dameng" | "db2" | "hana" => Ok(SourceFamily::Scanner),
        _ => Err("不支持的数据源类型"),
    }
}

fn err_response(status: StatusCode, code: &'static str, msg: &str) -> Response {
    (status, Json(json!({ "error": msg, "code": code }))).into_response()
}

fn valid_namespace(ns: &str) -> bool {
    let lower = ns.to_ascii_lowercase();
    !ns.is_empty()
        && ns.len() <= 63
        && ns
            .bytes()
            .enumerate()
            .all(|(i, b)| b.is_ascii_alphanumeric() || (i > 0 && (b == b'_' || b == b'-')))
        && ![
            "pg_catalog",
            "information_schema",
            "sys",
            "mysql",
            "_fedengine",
            "memory",
            "main",
            "temp",
            "system",
            "public",
        ]
        .contains(&lower.as_str())
        && !lower.starts_with("pg_toast")
        && !lower.starts_with("pg_temp")
}

fn valid_identifier(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .enumerate()
            .all(|(i, b)| b == b'_' || b.is_ascii_alphabetic() || (i > 0 && b.is_ascii_digit()))
}

fn valid_uuid(id: &str) -> bool {
    let parts: Vec<&str> = id.split('-').collect();
    parts.len() == 5
        && parts[0].len() == 8
        && parts[1].len() == 4
        && parts[2].len() == 4
        && parts[3].len() == 4
        && parts[4].len() == 12
        && parts
            .iter()
            .all(|p| p.bytes().all(|b| b.is_ascii_hexdigit()))
}

fn validate_host_and_port(host: &str, port: u16) -> std::result::Result<(), &'static str> {
    if host.is_empty()
        || host.len() > 253
        || host
            .bytes()
            .any(|b| b.is_ascii_whitespace() || b.is_ascii_control() || b == 0)
    {
        return Err("主机地址格式无效");
    }
    if port == 0 {
        return Err("端口必须在 1..65535 之间");
    }
    Ok(())
}

fn validate_field(value: &str, label: &str) -> std::result::Result<(), String> {
    if value.is_empty()
        || value.len() > 128
        || value.bytes().any(|b| b == 0 || b.is_ascii_control())
    {
        return Err(format!("{label} 不能为空或包含控制字符"));
    }
    Ok(())
}

fn validate_ssl_mode(value: &Option<String>) -> std::result::Result<Option<String>, &'static str> {
    let Some(raw) = value.as_deref().map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    if raw.len() > 32
        || !raw
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return Err("SSL 模式参数格式无效");
    }
    Ok(Some(raw.to_owned()))
}

fn ensure_dir_no_symlink(path: &Path, mode: u32) -> std::io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "credential directory path is not a regular directory",
                ));
            }
            Ok(())
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            #[cfg(unix)]
            {
                let mut builder = fs::DirBuilder::new();
                builder.recursive(true).mode(mode);
                builder.create(path)?;
            }
            #[cfg(not(unix))]
            {
                fs::create_dir_all(path)?;
            }
            Ok(())
        }
        Err(e) => Err(e),
    }
}

fn check_no_symlink(path: &Path) -> std::io::Result<()> {
    if let Ok(meta) = fs::symlink_metadata(path)
        && (meta.file_type().is_symlink() || !meta.is_file())
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "refusing symlink in credential directory",
        ));
    }
    Ok(())
}

fn atomic_write_secret(path: &Path, content: &[u8]) -> std::io::Result<()> {
    check_no_symlink(path)?;
    let parent = path
        .parent()
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidInput, "missing parent"))?;
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidInput, "invalid filename"))?;
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tmp_path = parent.join(format!(".{file_name}.{nanos}.tmp"));

    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    opts.mode(0o600);
    let mut file = opts.open(&tmp_path)?;
    file.write_all(content)?;
    file.sync_all()?;
    drop(file);
    #[cfg(unix)]
    fs::set_permissions(&tmp_path, fs::Permissions::from_mode(0o600))?;
    fs::rename(&tmp_path, path)?;
    Ok(())
}

struct FilePaths {
    secret: PathBuf,
    meta: PathBuf,
}

fn managed_paths(base_dir: &Path, ns: &str, id: &str) -> std::io::Result<FilePaths> {
    ensure_dir_no_symlink(base_dir, 0o750)?;
    let base_canon = base_dir.canonicalize()?;
    let ns_dir = base_canon.join(ns);
    ensure_dir_no_symlink(&ns_dir, 0o750)?;
    let ns_canon = ns_dir.canonicalize()?;
    if !ns_canon.starts_with(&base_canon) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "namespace directory escaped credential root",
        ));
    }
    let meta_dir = ns_canon.join(".managed");
    ensure_dir_no_symlink(&meta_dir, 0o750)?;
    Ok(FilePaths {
        secret: ns_canon.join(format!("{id}.secret")),
        meta: meta_dir.join(format!("{id}.meta.json")),
    })
}

fn discovery_secret_path(
    base_dir: &Path,
    ns: &str,
    discovery_id: &str,
) -> std::io::Result<PathBuf> {
    ensure_dir_no_symlink(base_dir, 0o750)?;
    let base_canon = base_dir.canonicalize()?;
    let ns_dir = base_canon.join(ns);
    ensure_dir_no_symlink(&ns_dir, 0o750)?;
    let ns_canon = ns_dir.canonicalize()?;
    if !ns_canon.starts_with(&base_canon) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "namespace directory escaped credential root",
        ));
    }
    Ok(ns_canon.join(format!("discovery-{discovery_id}.secret")))
}

fn existing_ns_canon(base_dir: &Path, ns: &str) -> Option<PathBuf> {
    if !valid_namespace(ns) {
        return None;
    }
    let base_meta = fs::symlink_metadata(base_dir).ok()?;
    if base_meta.file_type().is_symlink() || !base_meta.is_dir() {
        return None;
    }
    let base_canon = base_dir.canonicalize().ok()?;
    let ns_dir = base_canon.join(ns);
    let ns_meta = fs::symlink_metadata(&ns_dir).ok()?;
    if ns_meta.file_type().is_symlink() || !ns_meta.is_dir() {
        return None;
    }
    let ns_canon = ns_dir.canonicalize().ok()?;
    if !ns_canon.starts_with(&base_canon) {
        return None;
    }
    Some(ns_canon)
}

fn existing_managed_paths(base_dir: &Path, ns: &str, id: &str) -> Option<FilePaths> {
    if !valid_identifier(id) {
        return None;
    }
    let ns_canon = existing_ns_canon(base_dir, ns)?;
    let meta_dir = ns_canon.join(".managed");
    Some(FilePaths {
        secret: ns_canon.join(format!("{id}.secret")),
        meta: meta_dir.join(format!("{id}.meta.json")),
    })
}

fn remove_managed_files(base_dir: &Path, ns: &str, id: &str) {
    let Some(paths) = existing_managed_paths(base_dir, ns, id) else {
        return;
    };
    if paths.secret.exists() && check_no_symlink(&paths.secret).is_ok() {
        let _ = fs::remove_file(&paths.secret);
    }
    if paths.meta.exists() && check_no_symlink(&paths.meta).is_ok() {
        let _ = fs::remove_file(&paths.meta);
    }
}

fn remove_discovery_secret_if_exists(base_dir: &Path, ns: &str, discovery_id: &str) {
    if !valid_uuid(discovery_id) {
        return;
    }
    let Some(ns_canon) = existing_ns_canon(base_dir, ns) else {
        return;
    };
    let path = ns_canon.join(format!("discovery-{discovery_id}.secret"));
    if path.exists() && check_no_symlink(&path).is_ok() {
        let _ = fs::remove_file(&path);
    }
}

fn cleanup_expired_discovery_secrets(base_dir: &Path, ns: &str) {
    let Some(ns_canon) = existing_ns_canon(base_dir, ns) else {
        return;
    };
    let Ok(entries) = fs::read_dir(&ns_canon) else {
        return;
    };
    let ttl = Duration::from_secs(DISCOVERY_SECRET_TTL_SECS);
    let now = SystemTime::now();
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !name.starts_with("discovery-") || !name.ends_with(".secret") {
            continue;
        }
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.is_file() {
            continue;
        }
        let expired = meta
            .modified()
            .ok()
            .and_then(|mtime| now.duration_since(mtime).ok())
            .is_some_and(|age| age >= ttl);
        if expired {
            let _ = fs::remove_file(&path);
        }
    }
}

fn escape_pg_dsn_value(value: &str) -> String {
    format!("'{}'", value.replace('\\', "\\\\").replace('\'', "\\'"))
}

fn escape_mysql_dsn_value(value: &str) -> String {
    format!("\"{}\"", value.replace('\\', "\\\\").replace('\"', "\\\""))
}

fn render_secret_payload(
    kind: &str,
    host: &str,
    port: u16,
    database: &str,
    username: &str,
    password: &str,
    ssl_mode: Option<&str>,
) -> std::result::Result<String, &'static str> {
    match classify_kind(kind)? {
        SourceFamily::Postgres => {
            let mut parts = vec![
                format!("host={}", escape_pg_dsn_value(host)),
                format!("port={port}"),
                format!("user={}", escape_pg_dsn_value(username)),
                format!("password={}", escape_pg_dsn_value(password)),
                format!("dbname={}", escape_pg_dsn_value(database)),
            ];
            if let Some(ssl) = ssl_mode {
                parts.push(format!("sslmode={}", escape_pg_dsn_value(ssl)));
            }
            parts.push("connect_timeout=10".into());
            Ok(parts.join(" "))
        }
        SourceFamily::Mysql => {
            let mut parts = vec![
                format!("host={}", escape_mysql_dsn_value(host)),
                format!("port={port}"),
                format!("user={}", escape_mysql_dsn_value(username)),
                format!("password={}", escape_mysql_dsn_value(password)),
                format!("database={}", escape_mysql_dsn_value(database)),
            ];
            if let Some(ssl) = ssl_mode {
                parts.push(format!("ssl_mode={}", escape_mysql_dsn_value(ssl)));
            }
            Ok(parts.join(" "))
        }
        SourceFamily::Scanner => {
            let mut options = BTreeMap::new();
            if let Some(ssl) = ssl_mode {
                options.insert("ssl_mode".to_owned(), ssl.to_owned());
            }
            let payload = json!({
                "host": host,
                "port": port,
                "database": database,
                "username": username,
                "password": password,
                "options": options,
            });
            serde_json::to_string(&payload).map_err(|_| "无法序列化凭据 JSON")
        }
    }
}

fn extract_quoted_dsn_field(raw: &str, target_key: &str, quote: char) -> Option<String> {
    let chars: Vec<char> = raw.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        while i < chars.len() && chars[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= chars.len() {
            break;
        }
        let key_start = i;
        while i < chars.len() && chars[i] != '=' && !chars[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= chars.len() || chars[i] != '=' {
            while i < chars.len() && !chars[i].is_ascii_whitespace() {
                i += 1;
            }
            continue;
        }
        let key: String = chars[key_start..i].iter().collect();
        i += 1; // skip '='
        if i >= chars.len() {
            break;
        }
        let value = if chars[i] == quote {
            i += 1;
            let mut val = String::new();
            let mut closed = false;
            while i < chars.len() {
                let ch = chars[i];
                if ch == '\\' {
                    if i + 1 < chars.len() {
                        val.push(chars[i + 1]);
                        i += 2;
                    } else {
                        i += 1;
                        break;
                    }
                } else if ch == quote {
                    i += 1;
                    closed = true;
                    break;
                } else {
                    val.push(ch);
                    i += 1;
                }
            }
            if !closed {
                return None;
            }
            val
        } else {
            let val_start = i;
            while i < chars.len() && !chars[i].is_ascii_whitespace() {
                i += 1;
            }
            chars[val_start..i].iter().collect()
        };
        if key == target_key {
            return Some(value);
        }
    }
    None
}

fn extract_password_from_secret(kind: &str, raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.starts_with('{') {
        let v: Value = serde_json::from_str(trimmed).ok()?;
        return v
            .get("password")
            .and_then(|p| p.as_str())
            .filter(|p| !p.is_empty())
            .map(str::to_owned);
    }
    match classify_kind(kind).ok()? {
        SourceFamily::Postgres => extract_quoted_dsn_field(trimmed, "password", '\''),
        SourceFamily::Mysql => extract_quoted_dsn_field(trimmed, "password", '"'),
        SourceFamily::Scanner => None,
    }
}

struct FileBackup {
    secret: Option<Vec<u8>>,
    meta: Option<Vec<u8>>,
}

fn snapshot_files(paths: &FilePaths) -> std::io::Result<FileBackup> {
    check_no_symlink(&paths.secret)?;
    check_no_symlink(&paths.meta)?;
    let secret = match fs::read(&paths.secret) {
        Ok(b) => Some(b),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e),
    };
    let meta = match fs::read(&paths.meta) {
        Ok(b) => Some(b),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e),
    };
    Ok(FileBackup { secret, meta })
}

fn restore_files(paths: &FilePaths, backup: FileBackup) {
    match backup.secret {
        Some(bytes) => {
            let _ = atomic_write_secret(&paths.secret, &bytes);
        }
        None => {
            let _ = fs::remove_file(&paths.secret);
        }
    }
    match backup.meta {
        Some(bytes) => {
            let _ = atomic_write_secret(&paths.meta, &bytes);
        }
        None => {
            let _ = fs::remove_file(&paths.meta);
        }
    }
}

fn read_connection_summary(base_dir: &Path, ns: &str, id: &str) -> Option<ConnectionSummary> {
    if !valid_namespace(ns) || !valid_identifier(id) {
        return None;
    }
    let meta_path = base_dir
        .join(ns)
        .join(".managed")
        .join(format!("{id}.meta.json"));
    if fs::symlink_metadata(&meta_path)
        .ok()
        .is_some_and(|m| m.file_type().is_symlink() || !m.is_file())
    {
        return None;
    }
    let bytes = fs::read(meta_path).ok()?;
    let mut summary: ConnectionSummary = serde_json::from_slice(&bytes).ok()?;
    summary.auth_mode = "managed_secret".into();
    Some(summary)
}

fn fallback_summary() -> Value {
    json!({ "auth_mode": "secret_ref" })
}

fn enrich_source_object(base_dir: &Path, ns: &str, obj: &mut Map<String, Value>) {
    let summary = obj
        .get("id")
        .and_then(|v| v.as_str())
        .and_then(|id| read_connection_summary(base_dir, ns, id))
        .and_then(|s| serde_json::to_value(s).ok())
        .unwrap_or_else(fallback_summary);
    obj.insert("connection_summary".into(), summary);
}

fn enrich_sources_response(base_dir: &Path, ns: &str, raw_body: &[u8]) -> Option<Vec<u8>> {
    let mut val: Value = serde_json::from_slice(raw_body).ok()?;
    match &mut val {
        Value::Array(items) => {
            for item in items {
                if let Some(obj) = item.as_object_mut() {
                    enrich_source_object(base_dir, ns, obj);
                }
            }
        }
        Value::Object(obj) => {
            enrich_source_object(base_dir, ns, obj);
        }
        _ => return None,
    }
    serde_json::to_vec(&val).ok()
}

fn rebuild_request_with_json(
    mut parts: axum::http::request::Parts,
    body_bytes: Vec<u8>,
) -> Request<Body> {
    parts.headers.remove(header::CONTENT_LENGTH);
    Request::from_parts(parts, Body::from(body_bytes))
}

fn rebuild_response_with_json(
    mut parts: axum::http::response::Parts,
    body_bytes: Vec<u8>,
) -> Response {
    parts.headers.remove(header::CONTENT_LENGTH);
    Response::from_parts(parts, Body::from(body_bytes))
}

async fn intercept_credentials(
    State(state): State<Arc<CredentialsProxyState>>,
    request: Request<Body>,
    next: Next,
) -> Response {
    let path = request.uri().path().to_owned();
    let trimmed = path.trim_end_matches('/');
    let parts: Vec<&str> = trimmed.split('/').filter(|s| !s.is_empty()).collect();

    let (ns, tail) = match parts.as_slice() {
        ["api", "v1", "namespaces", ns, tail @ ..] => (*ns, tail),
        _ => return next.run(request).await,
    };

    if !valid_namespace(ns) {
        return next.run(request).await;
    }

    let method = request.method().clone();
    match (method.clone(), tail) {
        (Method::GET, ["sources"]) | (Method::GET, ["sources", _]) => {
            let response = next.run(request).await;
            if response.status() != StatusCode::OK {
                return response;
            }
            let (resp_parts, body) = response.into_parts();
            let Ok(bytes) = to_bytes(body, MAX_RESPONSE_BODY_BYTES).await else {
                return err_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "INTERNAL",
                    "读取数据源响应失败",
                );
            };
            if let Some(updated) = enrich_sources_response(&state.credentials_directory, ns, &bytes)
            {
                return rebuild_response_with_json(resp_parts, updated);
            }
            Response::from_parts(resp_parts, Body::from(bytes))
        }
        (Method::POST, ["sources"]) => handle_create_source(&state, ns, request, next).await,
        (Method::PATCH, ["sources", id]) => {
            handle_patch_source(&state, ns, id, request, next).await
        }
        (Method::DELETE, ["sources", id]) => {
            if !valid_identifier(id) {
                return next.run(request).await;
            }
            let id_owned = (*id).to_owned();
            let _guard = state.lock_source(ns, &id_owned).await;
            let response = next.run(request).await;
            if response.status().is_success() {
                remove_managed_files(&state.credentials_directory, ns, &id_owned);
            }
            response
        }
        (Method::POST, ["discovery", id]) => {
            handle_start_discovery(&state, ns, id, request, next).await
        }
        (Method::GET, ["discovery", id]) | (Method::POST, ["discovery", id, "cancel"]) => {
            cleanup_expired_discovery_secrets(&state.credentials_directory, ns);
            let discovery_id = (*id).to_owned();
            let response = next.run(request).await;
            if !valid_uuid(&discovery_id) {
                return response;
            }
            if response.status() == StatusCode::NOT_FOUND {
                remove_discovery_secret_if_exists(&state.credentials_directory, ns, &discovery_id);
                return response;
            }
            if !response.status().is_success() {
                return response;
            }
            let (resp_parts, body) = response.into_parts();
            let Ok(bytes) = to_bytes(body, MAX_RESPONSE_BODY_BYTES).await else {
                return err_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "INTERNAL",
                    "读取实例发现响应失败",
                );
            };
            let is_terminal = serde_json::from_slice::<Value>(&bytes)
                .ok()
                .and_then(|v| {
                    v.get("status")
                        .and_then(|s| s.as_str())
                        .map(|s| s.to_ascii_lowercase())
                })
                .is_some_and(|s| matches!(s.as_str(), "succeeded" | "failed" | "canceled"));
            if is_terminal {
                remove_discovery_secret_if_exists(&state.credentials_directory, ns, &discovery_id);
            }
            Response::from_parts(resp_parts, Body::from(bytes))
        }
        _ => next.run(request).await,
    }
}

async fn handle_create_source(
    state: &CredentialsProxyState,
    ns: &str,
    request: Request<Body>,
    next: Next,
) -> Response {
    let (parts, body) = request.into_parts();
    let Ok(bytes) = to_bytes(body, MAX_MANAGEMENT_BODY_BYTES).await else {
        return err_response(StatusCode::BAD_REQUEST, "22023", "请求体过大或无法读取");
    };
    let Ok(mut payload) = serde_json::from_slice::<Value>(&bytes) else {
        let req = rebuild_request_with_json(parts, bytes.to_vec());
        return next.run(req).await;
    };

    let Some(obj) = payload.as_object_mut() else {
        let req = rebuild_request_with_json(parts, bytes.to_vec());
        return next.run(req).await;
    };
    let Some(conn_val) = obj.get("connection").cloned() else {
        let req = rebuild_request_with_json(parts, bytes.to_vec());
        return next.run(req).await;
    };

    let existing_secret_ref = obj
        .get("secret_ref")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .unwrap_or("");
    if !existing_secret_ref.is_empty() {
        return err_response(
            StatusCode::BAD_REQUEST,
            "22023",
            "不能同时传入 connection 明文凭据与 secret_ref",
        );
    }

    let source_id = obj
        .get("id")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .unwrap_or("")
        .to_owned();
    if !valid_identifier(&source_id) {
        return err_response(StatusCode::BAD_REQUEST, "22023", "数据源 ID 格式无效");
    }

    let kind = obj
        .get("kind")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .unwrap_or("")
        .to_owned();
    if classify_kind(&kind).is_err() {
        return err_response(StatusCode::BAD_REQUEST, "22023", "不支持的数据源类型");
    }

    let Ok(conn) = serde_json::from_value::<ConnectionInput>(conn_val) else {
        return err_response(StatusCode::BAD_REQUEST, "22023", "数据源连接配置格式无效");
    };

    let host = conn.host.trim();
    let database = conn.database.trim();
    let username = conn.username.trim();
    let password = conn.password.as_deref().unwrap_or("");
    if let Err(msg) = validate_host_and_port(host, conn.port) {
        return err_response(StatusCode::BAD_REQUEST, "22023", msg);
    }
    if let Err(msg) = validate_field(database, "数据库名")
        .and_then(|_| validate_field(username, "用户名"))
        .and_then(|_| validate_field(password, "口令"))
    {
        return err_response(StatusCode::BAD_REQUEST, "22023", &msg);
    }
    let ssl_mode = match validate_ssl_mode(&conn.ssl_mode) {
        Ok(s) => s,
        Err(msg) => return err_response(StatusCode::BAD_REQUEST, "22023", msg),
    };

    let secret_payload = match render_secret_payload(
        &kind,
        host,
        conn.port,
        database,
        username,
        password,
        ssl_mode.as_deref(),
    ) {
        Ok(p) => p,
        Err(msg) => return err_response(StatusCode::BAD_REQUEST, "22023", msg),
    };

    let summary = ConnectionSummary {
        auth_mode: "managed_secret".into(),
        kind: Some(kind.to_ascii_lowercase()),
        host: Some(host.to_owned()),
        port: Some(conn.port),
        database: Some(database.to_owned()),
        username: Some(username.to_owned()),
        ssl_mode,
    };
    let Ok(meta_bytes) = serde_json::to_vec(&summary) else {
        return err_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            "INTERNAL",
            "编码凭据元数据失败",
        );
    };

    let _guard = state.lock_source(ns, &source_id).await;
    let paths = match managed_paths(&state.credentials_directory, ns, &source_id) {
        Ok(p) => p,
        Err(_) => {
            return err_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "INTERNAL",
                "托管凭据目录不可用",
            );
        }
    };
    if paths.secret.exists() || paths.meta.exists() {
        return err_response(
            StatusCode::CONFLICT,
            "23505",
            "数据源托管凭据已存在，请先删除旧数据源或使用更新接口",
        );
    }
    let Ok(backup) = snapshot_files(&paths) else {
        return err_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            "INTERNAL",
            "无法访问托管凭据路径",
        );
    };

    if atomic_write_secret(&paths.secret, secret_payload.as_bytes()).is_err()
        || atomic_write_secret(&paths.meta, &meta_bytes).is_err()
    {
        restore_files(&paths, backup);
        return err_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            "INTERNAL",
            "写入托管凭据文件失败",
        );
    }

    obj.remove("connection");
    obj.insert(
        "secret_ref".into(),
        json!(format!("file:{ns}/{source_id}.secret")),
    );

    let Ok(rewritten) = serde_json::to_vec(&payload) else {
        restore_files(&paths, backup);
        return err_response(StatusCode::BAD_REQUEST, "22023", "重写数据源请求失败");
    };

    let req = rebuild_request_with_json(parts, rewritten);
    let resp = next.run(req).await;
    if !resp.status().is_success() {
        restore_files(&paths, backup);
    }
    resp
}

async fn handle_patch_source(
    state: &CredentialsProxyState,
    ns: &str,
    id: &str,
    request: Request<Body>,
    next: Next,
) -> Response {
    let (parts, body) = request.into_parts();
    let Ok(bytes) = to_bytes(body, MAX_MANAGEMENT_BODY_BYTES).await else {
        return err_response(StatusCode::BAD_REQUEST, "22023", "请求体过大或无法读取");
    };
    if !valid_identifier(id) {
        let req = rebuild_request_with_json(parts, bytes.to_vec());
        return next.run(req).await;
    }

    let Ok(mut payload) = serde_json::from_slice::<Value>(&bytes) else {
        let req = rebuild_request_with_json(parts, bytes.to_vec());
        return next.run(req).await;
    };
    let Some(obj) = payload.as_object_mut() else {
        let req = rebuild_request_with_json(parts, bytes.to_vec());
        return next.run(req).await;
    };

    let _guard = state.lock_source(ns, id).await;
    let expected_managed_ref = format!("file:{ns}/{id}.secret");
    let Some(conn_val) = obj.get("connection").cloned() else {
        // Explicit secret_ref patch without connection: clear old managed secret & metadata if switched away.
        let explicit_ref = obj
            .get("secret_ref")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .map(str::to_owned);
        let req = rebuild_request_with_json(parts, bytes.to_vec());
        let resp = next.run(req).await;
        if resp.status().is_success()
            && explicit_ref
                .as_deref()
                .is_some_and(|r| r != expected_managed_ref)
        {
            remove_managed_files(&state.credentials_directory, ns, id);
        }
        return resp;
    };

    let Ok(conn) = serde_json::from_value::<ConnectionInput>(conn_val) else {
        return err_response(StatusCode::BAD_REQUEST, "22023", "数据源连接配置格式无效");
    };

    let paths = match managed_paths(&state.credentials_directory, ns, id) {
        Ok(p) => p,
        Err(_) => {
            return err_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "INTERNAL",
                "托管凭据目录不可用",
            );
        }
    };
    let existing_meta = read_connection_summary(&state.credentials_directory, ns, id);
    let kind = conn
        .kind
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| existing_meta.as_ref().and_then(|m| m.kind.clone()))
        .unwrap_or_default();
    if classify_kind(&kind).is_err() {
        return err_response(
            StatusCode::BAD_REQUEST,
            "22023",
            "更新明文凭据需要有效的数据源类型",
        );
    }

    let host = conn.host.trim();
    let database = conn.database.trim();
    let username = conn.username.trim();
    if let Err(msg) = validate_host_and_port(host, conn.port) {
        return err_response(StatusCode::BAD_REQUEST, "22023", msg);
    }
    if let Err(msg) =
        validate_field(database, "数据库名").and_then(|_| validate_field(username, "用户名"))
    {
        return err_response(StatusCode::BAD_REQUEST, "22023", &msg);
    }
    let ssl_mode = match validate_ssl_mode(&conn.ssl_mode) {
        Ok(s) => s,
        Err(msg) => return err_response(StatusCode::BAD_REQUEST, "22023", msg),
    };

    let Ok(backup) = snapshot_files(&paths) else {
        return err_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            "INTERNAL",
            "无法访问托管凭据路径",
        );
    };

    let password = match conn.password.as_deref().filter(|p| !p.is_empty()) {
        Some(pw) => {
            if let Err(msg) = validate_field(pw, "口令") {
                return err_response(StatusCode::BAD_REQUEST, "22023", &msg);
            }
            pw.to_owned()
        }
        None => {
            let Some(existing_secret) = backup
                .secret
                .as_deref()
                .and_then(|b| std::str::from_utf8(b).ok())
            else {
                return err_response(
                    StatusCode::BAD_REQUEST,
                    "22023",
                    "请填写数据库口令（未找到可复用的托管凭据）",
                );
            };
            let Some(extracted) = extract_password_from_secret(&kind, existing_secret) else {
                return err_response(
                    StatusCode::BAD_REQUEST,
                    "22023",
                    "请填写数据库口令（原凭据不支持留空复用）",
                );
            };
            extracted
        }
    };

    let secret_payload = match render_secret_payload(
        &kind,
        host,
        conn.port,
        database,
        username,
        &password,
        ssl_mode.as_deref(),
    ) {
        Ok(p) => p,
        Err(msg) => return err_response(StatusCode::BAD_REQUEST, "22023", msg),
    };

    let summary = ConnectionSummary {
        auth_mode: "managed_secret".into(),
        kind: Some(kind.to_ascii_lowercase()),
        host: Some(host.to_owned()),
        port: Some(conn.port),
        database: Some(database.to_owned()),
        username: Some(username.to_owned()),
        ssl_mode,
    };
    let Ok(meta_bytes) = serde_json::to_vec(&summary) else {
        return err_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            "INTERNAL",
            "编码凭据元数据失败",
        );
    };

    if atomic_write_secret(&paths.secret, secret_payload.as_bytes()).is_err()
        || atomic_write_secret(&paths.meta, &meta_bytes).is_err()
    {
        restore_files(&paths, backup);
        return err_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            "INTERNAL",
            "更新托管凭据文件失败",
        );
    }

    obj.remove("connection");
    if obj
        .get("secret_ref")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .is_none_or(str::is_empty)
    {
        obj.insert("secret_ref".into(), json!(expected_managed_ref));
    }

    let Ok(rewritten) = serde_json::to_vec(&payload) else {
        restore_files(&paths, backup);
        return err_response(StatusCode::BAD_REQUEST, "22023", "重写更新请求失败");
    };

    let req = rebuild_request_with_json(parts, rewritten);
    let resp = next.run(req).await;
    if !resp.status().is_success() {
        restore_files(&paths, backup);
    }
    resp
}

async fn handle_start_discovery(
    state: &CredentialsProxyState,
    ns: &str,
    discovery_id: &str,
    request: Request<Body>,
    next: Next,
) -> Response {
    let (parts, body) = request.into_parts();
    let Ok(bytes) = to_bytes(body, MAX_MANAGEMENT_BODY_BYTES).await else {
        return err_response(StatusCode::BAD_REQUEST, "22023", "请求体过大或无法读取");
    };
    if !valid_uuid(discovery_id) {
        let req = rebuild_request_with_json(parts, bytes.to_vec());
        return next.run(req).await;
    }

    let Ok(mut payload) = serde_json::from_slice::<Value>(&bytes) else {
        let req = rebuild_request_with_json(parts, bytes.to_vec());
        return next.run(req).await;
    };
    let Some(conn_obj) = payload
        .as_object_mut()
        .and_then(|root| root.get_mut("connection"))
        .and_then(|c| c.as_object_mut())
    else {
        let req = rebuild_request_with_json(parts, bytes.to_vec());
        return next.run(req).await;
    };
    let Some(creds_val) = conn_obj.get("credentials").cloned() else {
        let req = rebuild_request_with_json(parts, bytes.to_vec());
        return next.run(req).await;
    };

    let existing_ref = conn_obj
        .get("secret_ref")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .unwrap_or("");
    if !existing_ref.is_empty() {
        return err_response(
            StatusCode::BAD_REQUEST,
            "22023",
            "实例发现不能同时传入 credentials 与 secret_ref",
        );
    }

    let host = conn_obj
        .get("instance")
        .and_then(|i| i.get("host"))
        .and_then(|h| h.as_str())
        .map(str::trim)
        .unwrap_or("");
    let port = conn_obj
        .get("instance")
        .and_then(|i| i.get("port"))
        .and_then(|p| p.as_u64())
        .and_then(|p| u16::try_from(p).ok())
        .unwrap_or(0);
    if let Err(msg) = validate_host_and_port(host, port) {
        return err_response(StatusCode::BAD_REQUEST, "22023", msg);
    }

    let Ok(creds) = serde_json::from_value::<DiscoveryCredentialsInput>(creds_val) else {
        return err_response(StatusCode::BAD_REQUEST, "22023", "实例发现凭据格式无效");
    };
    let username = creds.username.trim();
    if let Err(msg) =
        validate_field(username, "用户名").and_then(|_| validate_field(&creds.password, "口令"))
    {
        return err_response(StatusCode::BAD_REQUEST, "22023", &msg);
    }
    let ssl_mode = match validate_ssl_mode(&creds.ssl_mode) {
        Ok(s) => s,
        Err(msg) => return err_response(StatusCode::BAD_REQUEST, "22023", msg),
    };
    let kind = conn_obj.get("kind").and_then(|v| v.as_str()).unwrap_or("");
    let mut options = BTreeMap::new();
    if let Some(ssl) = ssl_mode {
        match classify_kind(kind) {
            Ok(SourceFamily::Postgres) => {
                options.insert("sslmode", ssl);
            }
            Ok(SourceFamily::Mysql) => {
                options.insert("ssl_mode", ssl);
            }
            _ => {}
        }
    }
    let secret_json = json!({
        "username": username,
        "password": creds.password,
        "options": options,
    });
    let Ok(secret_bytes) = serde_json::to_vec(&secret_json) else {
        return err_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            "INTERNAL",
            "编码发现凭据失败",
        );
    };
    cleanup_expired_discovery_secrets(&state.credentials_directory, ns);
    let Ok(secret_path) = discovery_secret_path(&state.credentials_directory, ns, discovery_id)
    else {
        return err_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            "INTERNAL",
            "托管凭据目录不可用",
        );
    };
    if atomic_write_secret(&secret_path, &secret_bytes).is_err() {
        return err_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            "INTERNAL",
            "写入发现凭据失败",
        );
    }

    conn_obj.remove("credentials");
    conn_obj.insert(
        "secret_ref".into(),
        json!(format!("file:{ns}/discovery-{discovery_id}.secret")),
    );

    let Ok(rewritten) = serde_json::to_vec(&payload) else {
        let _ = fs::remove_file(&secret_path);
        return err_response(StatusCode::BAD_REQUEST, "22023", "重写实例发现请求失败");
    };

    let req = rebuild_request_with_json(parts, rewritten);
    let resp = next.run(req).await;
    if !resp.status().is_success() {
        let _ = fs::remove_file(&secret_path);
    }
    resp
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::routing::any;
    use tower::ServiceExt;

    fn temp_dir(prefix: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("{prefix}-{}-{nanos}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn renders_and_extracts_passwords_across_dialects() {
        let pg = render_secret_payload(
            "postgres",
            "10.0.0.10",
            5432,
            "erp_db",
            "readonly",
            "p'a\\s\"s",
            Some("require"),
        )
        .unwrap();
        assert!(pg.contains("host='10.0.0.10' port=5432"));
        assert!(pg.contains("dbname='erp_db'"));
        assert!(pg.contains("sslmode='require'"));
        assert_eq!(
            extract_password_from_secret("postgres", &pg).as_deref(),
            Some("p'a\\s\"s")
        );

        let my = render_secret_payload(
            "mysql",
            "192.168.1.20",
            3306,
            "mes",
            "reader",
            "p\"a\\s's",
            Some("REQUIRED"),
        )
        .unwrap();
        assert!(my.contains("host=\"192.168.1.20\" port=3306"));
        assert!(my.contains("database=\"mes\""));
        assert!(my.contains("ssl_mode=\"REQUIRED\""));
        assert!(!my.contains("connect_timeout"));
        assert_eq!(
            extract_password_from_secret("mysql", &my).as_deref(),
            Some("p\"a\\s's")
        );

        let ora = render_secret_payload(
            "oracle",
            "db.internal",
            1521,
            "ORCL",
            "app",
            "ora-pass-123",
            None,
        )
        .unwrap();
        let parsed: Value = serde_json::from_str(&ora).unwrap();
        assert_eq!(parsed["host"], "db.internal");
        assert_eq!(parsed["port"], 1521);
        assert_eq!(parsed["password"], "ora-pass-123");
        assert_eq!(
            extract_password_from_secret("oracle", &ora).as_deref(),
            Some("ora-pass-123")
        );
    }

    #[tokio::test]
    async fn middleware_hosts_plaintext_credentials_preserves_password_on_blank_patch_and_cleans_up()
     {
        let cred_dir = temp_dir("mdh-cred-proxy");
        let last_seen = Arc::new(std::sync::Mutex::new(Value::Null));
        let last_seen_handler = Arc::clone(&last_seen);
        let fail_next = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let fail_flag = Arc::clone(&fail_next);

        let inner = Router::new()
            .route(
                "/api/v1/namespaces/{ns}/sources",
                any({
                    let last_seen = Arc::clone(&last_seen_handler);
                    let fail_flag = Arc::clone(&fail_flag);
                    move |req: Request<Body>| {
                        let last_seen = Arc::clone(&last_seen);
                        let fail_flag = Arc::clone(&fail_flag);
                        async move {
                            if req.method() == Method::GET {
                                return (
                                    StatusCode::OK,
                                    Json(json!([{ "id": "src_pg", "kind": "postgres" }])),
                                )
                                    .into_response();
                            }
                            let bytes = to_bytes(req.into_body(), MAX_MANAGEMENT_BODY_BYTES)
                                .await
                                .unwrap();
                            let val: Value = serde_json::from_slice(&bytes).unwrap();
                            *last_seen.lock().unwrap() = val.clone();
                            if fail_flag.load(std::sync::atomic::Ordering::Relaxed) {
                                return (StatusCode::CONFLICT, Json(json!({ "error": "dup" })))
                                    .into_response();
                            }
                            (StatusCode::ACCEPTED, Json(val)).into_response()
                        }
                    }
                }),
            )
            .route(
                "/api/v1/namespaces/{ns}/sources/{id}",
                any({
                    let last_seen = Arc::clone(&last_seen_handler);
                    move |req: Request<Body>| {
                        let last_seen = Arc::clone(&last_seen);
                        async move {
                            if req.method() == Method::DELETE {
                                return (StatusCode::ACCEPTED, Json(json!({ "deleted": true })))
                                    .into_response();
                            }
                            let bytes = to_bytes(req.into_body(), MAX_MANAGEMENT_BODY_BYTES)
                                .await
                                .unwrap();
                            let val: Value = serde_json::from_slice(&bytes).unwrap();
                            *last_seen.lock().unwrap() = val.clone();
                            (StatusCode::ACCEPTED, Json(val)).into_response()
                        }
                    }
                }),
            );

        let app = wrap_router(inner, cred_dir.clone());

        // 1) POST with both connection and secret_ref is rejected.
        let req = Request::builder()
            .method(Method::POST)
            .uri("/api/v1/namespaces/t001/sources")
            .body(Body::from(
                json!({
                    "id": "src_pg",
                    "kind": "postgres",
                    "secret_ref": "file:t001/existing.secret",
                    "connection": { "host": "10.0.0.2", "port": 5432, "database": "app", "username": "u", "password": "pw" }
                })
                .to_string(),
            ))
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

        // 2) POST with plaintext connection succeeds, writes 0600 file, rewrites body.
        let req = Request::builder()
            .method(Method::POST)
            .uri("/api/v1/namespaces/t001/sources")
            .body(Body::from(
                json!({
                    "id": "src_pg",
                    "kind": "postgres",
                    "catalog_alias": "pg_erp",
                    "default_schema": "public",
                    "allowed_schemas": ["public"],
                    "connection": {
                        "host": "192.168.10.50",
                        "port": 5432,
                        "database": "erp",
                        "username": "ro_user",
                        "password": "s3cr3t'pw",
                        "ssl_mode": "prefer"
                    }
                })
                .to_string(),
            ))
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::ACCEPTED);
        let seen = last_seen.lock().unwrap().clone();
        assert_eq!(seen["secret_ref"], "file:t001/src_pg.secret");
        assert!(seen.get("connection").is_none());

        let secret_file = cred_dir.join("t001/src_pg.secret");
        let raw_secret = fs::read_to_string(&secret_file).unwrap();
        assert!(raw_secret.contains("password='s3cr3t\\'pw'"));
        #[cfg(unix)]
        {
            let mode = fs::metadata(&secret_file).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        // 3) GET sources returns connection_summary with ZERO password.
        let req = Request::builder()
            .method(Method::GET)
            .uri("/api/v1/namespaces/t001/sources")
            .body(Body::empty())
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = to_bytes(resp.into_body(), 65_536).await.unwrap();
        let list: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(list[0]["connection_summary"]["auth_mode"], "managed_secret");
        assert_eq!(list[0]["connection_summary"]["host"], "192.168.10.50");
        assert!(list[0]["connection_summary"].get("password").is_none());

        // 4) PATCH with blank password keeps existing password and updates host.
        let req = Request::builder()
            .method(Method::PATCH)
            .uri("/api/v1/namespaces/t001/sources/src_pg")
            .body(Body::from(
                json!({
                    "target": { "incarnation": "i1", "expected_revision": 1 },
                    "connection": {
                        "host": "192.168.10.51",
                        "port": 5433,
                        "database": "erp",
                        "username": "ro_user",
                        "password": ""
                    }
                })
                .to_string(),
            ))
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::ACCEPTED);
        let updated_secret = fs::read_to_string(&secret_file).unwrap();
        assert!(updated_secret.contains("host='192.168.10.51' port=5433"));
        assert!(updated_secret.contains("password='s3cr3t\\'pw'"));

        // 5) DELETE removes both secret and metadata files.
        let req = Request::builder()
            .method(Method::DELETE)
            .uri("/api/v1/namespaces/t001/sources/src_pg")
            .body(Body::empty())
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::ACCEPTED);
        assert!(!secret_file.exists());
        assert!(!cred_dir.join("t001/.managed/src_pg.meta.json").exists());

        // 6) Downstream failure rolls back created secret file.
        fail_next.store(true, std::sync::atomic::Ordering::Relaxed);
        let req = Request::builder()
            .method(Method::POST)
            .uri("/api/v1/namespaces/t001/sources")
            .body(Body::from(
                json!({
                    "id": "src_fail",
                    "kind": "mysql",
                    "connection": { "host": "10.0.0.9", "port": 3306, "database": "db", "username": "u", "password": "pw" }
                })
                .to_string(),
            ))
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::CONFLICT);
        assert!(!cred_dir.join("t001/src_fail.secret").exists());

        let _ = fs::remove_dir_all(cred_dir);
    }

    #[test]
    fn dsn_password_tokenizer_ignores_username_spoof() {
        let crafted = "host='10.0.0.1' port=5432 user='alice password=\'fake\'' password='real_pw' dbname='db'";
        assert_eq!(
            extract_password_from_secret("postgres", crafted).as_deref(),
            Some("real_pw")
        );
    }

    #[tokio::test]
    async fn duplicate_create_conflict_patch_switch_delete_and_discovery_cleanup_are_safe() {
        let cred_dir = temp_dir("mdh-cred-proxy-safety");
        let discovery_id = "11111111-1111-4111-8111-111111111111";

        let inner = Router::new()
            .route(
                "/api/v1/namespaces/{ns}/sources",
                any(|| async {
                    (StatusCode::ACCEPTED, Json(json!({ "ok": true }))).into_response()
                }),
            )
            .route(
                "/api/v1/namespaces/{ns}/sources/{id}",
                any(|| async {
                    (StatusCode::ACCEPTED, Json(json!({ "ok": true }))).into_response()
                }),
            )
            .route(
                "/api/v1/namespaces/{ns}/discovery/{id}",
                any(|req: Request<Body>| async move {
                    if req.method() == Method::POST {
                        (StatusCode::ACCEPTED, Json(json!({ "status": "running" }))).into_response()
                    } else {
                        (
                            StatusCode::OK,
                            Json(json!({ "status": "succeeded", "candidates": [] })),
                        )
                            .into_response()
                    }
                }),
            );

        let app = wrap_router(inner, cred_dir.clone());

        // 1) Seed source_a with managed secret.
        let create_a = Request::builder()
            .method(Method::POST)
            .uri("/api/v1/namespaces/t001/sources")
            .body(Body::from(
                json!({
                    "id": "src_a",
                    "kind": "postgres",
                    "connection": { "host": "10.0.0.1", "port": 5432, "database": "db1", "username": "u1", "password": "pw1" }
                })
                .to_string(),
            ))
            .unwrap();
        assert_eq!(
            app.clone().oneshot(create_a).await.unwrap().status(),
            StatusCode::ACCEPTED
        );
        let secret_a = cred_dir.join("t001/src_a.secret");
        let meta_a = cred_dir.join("t001/.managed/src_a.meta.json");
        assert!(secret_a.exists() && meta_a.exists());

        // Duplicate POST for src_a must return 409 and preserve existing secret contents!
        let dup_a = Request::builder()
            .method(Method::POST)
            .uri("/api/v1/namespaces/t001/sources")
            .body(Body::from(
                json!({
                    "id": "src_a",
                    "kind": "postgres",
                    "connection": { "host": "evil.host", "port": 5432, "database": "db2", "username": "u2", "password": "pw2" }
                })
                .to_string(),
            ))
            .unwrap();
        assert_eq!(
            app.clone().oneshot(dup_a).await.unwrap().status(),
            StatusCode::CONFLICT
        );
        assert!(
            fs::read_to_string(&secret_a)
                .unwrap()
                .contains("password='pw1'")
        );

        // 2) PATCH switching to explicit secret_ref removes BOTH .meta.json and .secret.
        let switch_ref = Request::builder()
            .method(Method::PATCH)
            .uri("/api/v1/namespaces/t001/sources/src_a")
            .body(Body::from(
                json!({
                    "target": { "incarnation": "i1", "expected_revision": 1 },
                    "secret_ref": "file:t001/external.secret"
                })
                .to_string(),
            ))
            .unwrap();
        assert_eq!(
            app.clone().oneshot(switch_ref).await.unwrap().status(),
            StatusCode::ACCEPTED
        );
        assert!(!secret_a.exists());
        assert!(!meta_a.exists());

        // 3) DELETE on non-managed namespace t002 does not create .managed directory.
        let del_t002 = Request::builder()
            .method(Method::DELETE)
            .uri("/api/v1/namespaces/t002/sources/non_managed")
            .body(Body::empty())
            .unwrap();
        assert_eq!(
            app.clone().oneshot(del_t002).await.unwrap().status(),
            StatusCode::ACCEPTED
        );
        assert!(!cred_dir.join("t002").exists());

        // 4) Discovery POST writes discovery secret; terminal GET deletes it cleanly.
        let start_disc = Request::builder()
            .method(Method::POST)
            .uri(format!("/api/v1/namespaces/t001/discovery/{discovery_id}"))
            .body(Body::from(
                json!({
                    "issued_at": 1000,
                    "connection": {
                        "id": "disc_postgres",
                        "kind": "postgres",
                        "instance": { "host": "10.0.0.5", "port": 5432 },
                        "credentials": { "username": "u", "password": "pw" }
                    }
                })
                .to_string(),
            ))
            .unwrap();
        assert_eq!(
            app.clone().oneshot(start_disc).await.unwrap().status(),
            StatusCode::ACCEPTED
        );
        let disc_secret = cred_dir.join(format!("t001/discovery-{discovery_id}.secret"));
        assert!(disc_secret.exists());

        let poll_disc = Request::builder()
            .method(Method::GET)
            .uri(format!("/api/v1/namespaces/t001/discovery/{discovery_id}"))
            .body(Body::empty())
            .unwrap();
        assert_eq!(
            app.oneshot(poll_disc).await.unwrap().status(),
            StatusCode::OK
        );
        assert!(!disc_secret.exists());

        let _ = fs::remove_dir_all(cred_dir);
    }
}
