//! Namespace-isolated atomic SQL template store persisted as 0600 JSON.
use axum::{
    Json, Router,
    extract::{Path, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::get,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{
    collections::BTreeMap,
    fs::{self, OpenOptions},
    io::{Read, Write},
    path::{Path as FsPath, PathBuf},
    sync::{Arc, RwLock},
    time::{SystemTime, UNIX_EPOCH},
};

#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};

const MAX_STORE_BYTES: usize = 8 * 1024 * 1024;
const MAX_NAMESPACES: usize = 64;
const MAX_TEMPLATES_PER_NS: usize = 256;
const MAX_NAME_LEN: usize = 128;
const MAX_DESC_LEN: usize = 512;
const MAX_SQL_LEN: usize = 32 * 1024;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SqlTemplate {
    pub id: String,
    pub namespace: String,
    pub name: String,
    #[serde(default)]
    pub description: String,
    pub sql: String,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct StoreData {
    #[serde(default)]
    namespaces: BTreeMap<String, BTreeMap<String, SqlTemplate>>,
}

#[derive(Clone)]
pub struct SqlTemplateStore {
    path: PathBuf,
    data: Arc<RwLock<StoreData>>,
}

impl SqlTemplateStore {
    pub fn open(path: PathBuf) -> Result<Self, String> {
        let initial = match fs::symlink_metadata(&path) {
            Ok(meta) => {
                if meta.file_type().is_symlink() || !meta.is_file() {
                    return Err(
                        "sql templates store path must be a regular non-symlink file".into(),
                    );
                }
                let mut bytes = Vec::new();
                fs::File::open(&path)
                    .map_err(|e| format!("failed to open sql templates store: {e}"))?
                    .take(MAX_STORE_BYTES as u64 + 1)
                    .read_to_end(&mut bytes)
                    .map_err(|e| format!("failed to read sql templates store: {e}"))?;
                if bytes.len() > MAX_STORE_BYTES {
                    return Err("sql templates store exceeds size limit".into());
                }
                if bytes.is_empty() {
                    StoreData::default()
                } else {
                    serde_json::from_slice(&bytes)
                        .map_err(|e| format!("invalid sql templates JSON: {e}"))?
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => StoreData::default(),
            Err(err) => return Err(format!("failed to stat sql templates store: {err}")),
        };
        Ok(Self {
            path,
            data: Arc::new(RwLock::new(initial)),
        })
    }

    pub fn list(&self, ns: &str) -> Vec<SqlTemplate> {
        let guard = self.data.read().unwrap();
        let mut items: Vec<SqlTemplate> = guard
            .namespaces
            .get(ns)
            .map(|m| m.values().cloned().collect())
            .unwrap_or_default();
        items.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.id.cmp(&b.id)));
        items
    }

    pub fn get(&self, ns: &str, id: &str) -> Option<SqlTemplate> {
        let guard = self.data.read().unwrap();
        guard.namespaces.get(ns)?.get(id).cloned()
    }

    pub fn create(
        &self,
        ns: &str,
        req: SqlTemplateInput,
    ) -> Result<SqlTemplate, (StatusCode, &'static str)> {
        if !valid_ns(ns) {
            return Err((StatusCode::BAD_REQUEST, "invalid namespace"));
        }
        let id = match req.id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            Some(v) => v.to_owned(),
            None => generate_id(),
        };
        validate_fields(&id, &req.name, &req.description, &req.sql)?;
        let now = now_ms();
        let item = SqlTemplate {
            id: id.clone(),
            namespace: ns.to_owned(),
            name: req.name.trim().to_owned(),
            description: req.description.trim().to_owned(),
            sql: req.sql,
            created_at_ms: now,
            updated_at_ms: now,
        };
        let mut guard = self.data.write().unwrap();
        let mut next = guard.clone();
        if !next.namespaces.contains_key(ns) && next.namespaces.len() >= MAX_NAMESPACES {
            return Err((
                StatusCode::INSUFFICIENT_STORAGE,
                "namespace template capacity reached",
            ));
        }
        let bucket = next.namespaces.entry(ns.to_owned()).or_default();
        if bucket.contains_key(&id) {
            return Err((StatusCode::CONFLICT, "SQL template id already exists"));
        }
        if bucket.len() >= MAX_TEMPLATES_PER_NS {
            return Err((
                StatusCode::INSUFFICIENT_STORAGE,
                "namespace template limit reached",
            ));
        }
        bucket.insert(id, item.clone());
        persist_atomic(&self.path, &next).map_err(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "failed to persist templates",
            )
        })?;
        *guard = next;
        Ok(item)
    }

    pub fn update(
        &self,
        ns: &str,
        id: &str,
        req: SqlTemplateUpdateInput,
    ) -> Result<SqlTemplate, (StatusCode, &'static str)> {
        if !valid_ns(ns) || !valid_id(id) {
            return Err((StatusCode::BAD_REQUEST, "invalid namespace or template id"));
        }
        validate_fields(id, &req.name, &req.description, &req.sql)?;
        let mut guard = self.data.write().unwrap();
        let mut next = guard.clone();
        let Some(bucket) = next.namespaces.get_mut(ns) else {
            return Err((StatusCode::NOT_FOUND, "SQL template not found"));
        };
        let Some(existing) = bucket.get_mut(id) else {
            return Err((StatusCode::NOT_FOUND, "SQL template not found"));
        };
        existing.name = req.name.trim().to_owned();
        existing.description = req.description.trim().to_owned();
        existing.sql = req.sql;
        existing.updated_at_ms = now_ms();
        let updated = existing.clone();
        persist_atomic(&self.path, &next).map_err(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "failed to persist templates",
            )
        })?;
        *guard = next;
        Ok(updated)
    }

    pub fn delete(&self, ns: &str, id: &str) -> Result<(), (StatusCode, &'static str)> {
        if !valid_ns(ns) || !valid_id(id) {
            return Err((StatusCode::BAD_REQUEST, "invalid namespace or template id"));
        }
        let mut guard = self.data.write().unwrap();
        let mut next = guard.clone();
        let removed = next
            .namespaces
            .get_mut(ns)
            .and_then(|bucket| bucket.remove(id))
            .is_some();
        if !removed {
            return Err((StatusCode::NOT_FOUND, "SQL template not found"));
        }
        if next.namespaces.get(ns).is_some_and(BTreeMap::is_empty) {
            next.namespaces.remove(ns);
        }
        persist_atomic(&self.path, &next).map_err(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "failed to persist templates",
            )
        })?;
        *guard = next;
        Ok(())
    }
}

fn persist_atomic(path: &FsPath, data: &StoreData) -> Result<(), std::io::Error> {
    if let Some(parent) = path.parent() {
        ensure_secure_dir(parent)?;
    }
    if let Ok(meta) = fs::symlink_metadata(path)
        && (meta.file_type().is_symlink() || !meta.is_file())
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "refusing symlink target for sql templates store",
        ));
    }
    let encoded = serde_json::to_vec_pretty(data)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    if encoded.len() > MAX_STORE_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "sql templates store exceeds size limit",
        ));
    }
    let tmp = path.with_extension(format!("tmp.{}", now_nanos()));
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    opts.mode(0o600);
    let mut file = opts.open(&tmp)?;
    file.write_all(&encoded)?;
    file.sync_all()?;
    drop(file);
    #[cfg(unix)]
    fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600))?;
    fs::rename(&tmp, path)?;
    Ok(())
}

pub(crate) fn ensure_secure_dir(path: &FsPath) -> Result<(), std::io::Error> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "directory path must not be a symlink",
                ));
            }
            Ok(())
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            #[cfg(unix)]
            {
                let mut builder = fs::DirBuilder::new();
                builder.recursive(true).mode(0o700);
                builder.create(path)?;
            }
            #[cfg(not(unix))]
            {
                fs::create_dir_all(path)?;
            }
            Ok(())
        }
        Err(err) => Err(err),
    }
}

fn valid_ns(ns: &str) -> bool {
    !ns.is_empty()
        && ns.len() <= 63
        && ns.as_bytes()[0].is_ascii_alphanumeric()
        && ns
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn validate_fields(
    id: &str,
    name: &str,
    description: &str,
    sql: &str,
) -> Result<(), (StatusCode, &'static str)> {
    if !valid_id(id) {
        return Err((StatusCode::BAD_REQUEST, "invalid template id"));
    }
    let trimmed_name = name.trim();
    if trimmed_name.is_empty()
        || trimmed_name.len() > MAX_NAME_LEN
        || trimmed_name.chars().any(char::is_control)
    {
        return Err((StatusCode::BAD_REQUEST, "invalid template name"));
    }
    if description.len() > MAX_DESC_LEN || description.chars().any(char::is_control) {
        return Err((StatusCode::BAD_REQUEST, "invalid template description"));
    }
    if sql.trim().is_empty() || sql.len() > MAX_SQL_LEN || sql.contains('\0') {
        return Err((StatusCode::BAD_REQUEST, "invalid template SQL"));
    }
    Ok(())
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn now_nanos() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0)
}

fn generate_id() -> String {
    format!("tpl-{}", now_nanos())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SqlTemplateInput {
    #[serde(default)]
    pub id: Option<String>,
    pub name: String,
    #[serde(default)]
    pub description: String,
    pub sql: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SqlTemplateUpdateInput {
    pub name: String,
    #[serde(default)]
    pub description: String,
    pub sql: String,
}

pub(crate) fn router(store: SqlTemplateStore) -> Router {
    Router::new()
        .route(
            "/api/v1/namespaces/{ns}/sql-templates",
            get(list_templates).post(create_template),
        )
        .route(
            "/api/v1/namespaces/{ns}/sql-templates/{id}",
            get(get_template)
                .put(update_template)
                .delete(delete_template),
        )
        .with_state(store)
}

fn err_resp(status: StatusCode, msg: &'static str) -> Response {
    (
        status,
        Json(json!({ "error": msg, "code": status.as_str() })),
    )
        .into_response()
}

async fn list_templates(State(store): State<SqlTemplateStore>, Path(ns): Path<String>) -> Response {
    if !valid_ns(&ns) {
        return err_resp(StatusCode::BAD_REQUEST, "invalid namespace");
    }
    (StatusCode::OK, Json(json!({ "items": store.list(&ns) }))).into_response()
}

async fn get_template(
    State(store): State<SqlTemplateStore>,
    Path((ns, id)): Path<(String, String)>,
) -> Response {
    match store.get(&ns, &id) {
        Some(item) => (StatusCode::OK, Json(item)).into_response(),
        None => err_resp(StatusCode::NOT_FOUND, "SQL template not found"),
    }
}

async fn create_template(
    State(store): State<SqlTemplateStore>,
    Path(ns): Path<String>,
    Json(input): Json<SqlTemplateInput>,
) -> Response {
    match store.create(&ns, input) {
        Ok(item) => (StatusCode::CREATED, Json(item)).into_response(),
        Err((status, msg)) => err_resp(status, msg),
    }
}

async fn update_template(
    State(store): State<SqlTemplateStore>,
    Path((ns, id)): Path<(String, String)>,
    Json(input): Json<SqlTemplateUpdateInput>,
) -> Response {
    match store.update(&ns, &id, input) {
        Ok(item) => (StatusCode::OK, Json(item)).into_response(),
        Err((status, msg)) => err_resp(status, msg),
    }
}

async fn delete_template(
    State(store): State<SqlTemplateStore>,
    Path((ns, id)): Path<(String, String)>,
) -> Response {
    match store.delete(&ns, &id) {
        Ok(()) => (StatusCode::OK, Json(json!({ "deleted": true }))).into_response(),
        Err((status, msg)) => err_resp(status, msg),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crud_namespace_isolation_reload_and_symlink_rejection() {
        let dir = std::env::temp_dir().join(format!("mdh-sql-tpl-{}", now_nanos()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("sql-templates.json");

        let store = SqlTemplateStore::open(file.clone()).unwrap();
        let t1 = store
            .create(
                "t001",
                SqlTemplateInput {
                    id: Some("daily_sales".into()),
                    name: "Daily Sales".into(),
                    description: "Summary query".into(),
                    sql: "SELECT 1".into(),
                },
            )
            .unwrap();
        assert_eq!(t1.namespace, "t001");
        assert!(store.list("t002").is_empty());
        assert!(store.get("t002", "daily_sales").is_none());

        // Duplicate id rejected in same namespace, allowed in another.
        assert_eq!(
            store
                .create(
                    "t001",
                    SqlTemplateInput {
                        id: Some("daily_sales".into()),
                        name: "Dup".into(),
                        description: "".into(),
                        sql: "SELECT 2".into(),
                    },
                )
                .unwrap_err()
                .0,
            StatusCode::CONFLICT
        );
        assert!(
            store
                .create(
                    "t002",
                    SqlTemplateInput {
                        id: Some("daily_sales".into()),
                        name: "T2 Sales".into(),
                        description: "".into(),
                        sql: "SELECT 2".into(),
                    },
                )
                .is_ok()
        );

        let updated = store
            .update(
                "t001",
                "daily_sales",
                SqlTemplateUpdateInput {
                    name: "Daily Sales v2".into(),
                    description: "Updated".into(),
                    sql: "SELECT 42".into(),
                },
            )
            .unwrap();
        assert_eq!(updated.sql, "SELECT 42");

        // Reload from disk preserves state.
        let reloaded = SqlTemplateStore::open(file.clone()).unwrap();
        assert_eq!(
            reloaded.get("t001", "daily_sales").unwrap().sql,
            "SELECT 42"
        );
        assert_eq!(reloaded.list("t002").len(), 1);

        #[cfg(unix)]
        {
            let mode = fs::metadata(&file).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
            let link = dir.join("sym.json");
            std::os::unix::fs::symlink(&file, &link).unwrap();
            assert!(SqlTemplateStore::open(link).is_err());
        }

        reloaded.delete("t001", "daily_sales").unwrap();
        assert!(reloaded.get("t001", "daily_sales").is_none());
        assert_eq!(reloaded.list("t002").len(), 1);
        let _ = fs::remove_dir_all(&dir);
    }
}
