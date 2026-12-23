//! End-to-end tests for env-driven integrated mode with CAS RS256 JWKS, OAuth2, /datahub, and SQL templates.
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use datahub_app::{Composition, Result};
use datahub_config::{
    Config, EXECUTION_READ_SCOPE, MQTT_AUTH_EXECUTE_SCOPE, PlatformRuntime, Service,
};
use futures_util::{SinkExt, StreamExt};
use ring::{
    rand::SystemRandom,
    signature::{RSA_PKCS1_SHA256, RsaKeyPair},
};
use serde_json::json;
use std::{
    net::SocketAddr,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{SystemTime, UNIX_EPOCH},
};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio_tungstenite::tungstenite::{Message, client::IntoClientRequest};

struct TestRsaSigner {
    pair: Arc<RsaKeyPair>,
    jwks_json: String,
}

impl TestRsaSigner {
    fn generate() -> Self {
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
            .expect("openssl genpkey required");
        assert!(output.status.success());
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
        let hex = modulus_out
            .trim()
            .strip_prefix("Modulus=")
            .expect("Modulus= prefix");
        let trimmed = hex.trim_start_matches("00");
        let norm = if trimmed.len() % 2 == 1 {
            format!("0{trimmed}")
        } else {
            trimmed.to_owned()
        };
        let n_bytes: Vec<u8> = (0..norm.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&norm[i..i + 2], 16).unwrap())
            .collect();
        let jwks_json = json!({
            "keys": [{
                "kty": "RSA",
                "kid": "test-kid-1",
                "alg": "RS256",
                "use": "sig",
                "n": URL_SAFE_NO_PAD.encode(&n_bytes),
                "e": URL_SAFE_NO_PAD.encode([0x01u8, 0x00, 0x01])
            }]
        })
        .to_string();
        Self {
            pair: Arc::new(pair),
            jwks_json,
        }
    }

    fn sign(&self, claims: &serde_json::Value) -> String {
        let header = json!({ "alg": "RS256", "typ": "JWT", "kid": "test-kid-1" });
        let h = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&header).unwrap());
        let p = URL_SAFE_NO_PAD.encode(serde_json::to_vec(claims).unwrap());
        let input = format!("{h}.{p}");
        let rng = SystemRandom::new();
        let mut sig = vec![0u8; self.pair.public().modulus_len()];
        self.pair
            .sign(&RSA_PKCS1_SHA256, &rng, input.as_bytes(), &mut sig)
            .unwrap();
        format!("{input}.{}", URL_SAFE_NO_PAD.encode(&sig))
    }

    fn human_token(&self, ns: &str, scopes: &[&str]) -> String {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        self.sign(&json!({
            "iss": format!("https://{ns}.local.vpc"),
            "sub": "account:42",
            "aud": ["api://magicdatahub"],
            "exp": now + 600,
            "iat": now - 5,
            "namespace": ns,
            "active_namespace": ns,
            "namespace_scope": ns,
            "account_id": 42,
            "scope": scopes.join(" ")
        }))
    }

    fn human_token_real_cas_format(&self, ns: &str, scopes: &[&str]) -> String {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        self.sign(&json!({
            "authority_revision": 4,
            "iss": format!("https://{ns}.local.vpc"),
            "sub": "account:1047225054437632",
            "aud": ["api://magicdatahub"],
            "exp": now + 600,
            "iat": now - 5,
            "jti": "tok-real-cas-integrated",
            "client_id": "pub_datahub_test_1",
            "client_namespace": "panel",
            "azp": "pub_datahub_test_1",
            "namespace": ns,
            "active_namespace": ns,
            "namespace_scope": [ns],
            "authorization_grants": [{
                "owner": "/applications/b1a7b37eead14f10c5e92ea8f71b089d",
                "scopes": scopes
            }],
            "scope": scopes.join(" ")
        }))
    }

    fn gateway_service_token(&self, default_ns: &str, scope: &str, aud: &str) -> String {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        self.sign(&json!({
            "iss": format!("https://{default_ns}.local.vpc"),
            "sub": "endpoint:101",
            "aud": [aud],
            "exp": now + 600,
            "iat": now - 5,
            "namespace": default_ns,
            "active_namespace": default_ns,
            "endpoint_id": 101,
            "account_id": 1,
            "client_id": "magic-gateway-1",
            "scope": scope
        }))
    }
}

async fn spawn_mock_cas(
    signer: &TestRsaSigner,
) -> (SocketAddr, String, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let jwks = signer.jwks_json.clone();
    let svc_jwt =
        signer.gateway_service_token("panel", MQTT_AUTH_EXECUTE_SCOPE, "api://magicrunner");
    let expected_svc_jwt = svc_jwt.clone();
    let task = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let jwks = jwks.clone();
            let svc_jwt = svc_jwt.clone();
            tokio::spawn(async move {
                let mut reader = BufReader::new(&mut stream);
                let mut first = String::new();
                if reader.read_line(&mut first).await.is_err() || first.is_empty() {
                    return;
                }
                loop {
                    let mut h = String::new();
                    if reader.read_line(&mut h).await.is_err() || h == "\r\n" || h.is_empty() {
                        break;
                    }
                }
                let body = if first.starts_with("GET /oauth/jwks") {
                    jwks
                } else {
                    json!({
                        "access_token": svc_jwt,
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
            });
        }
    });
    (addr, expected_svc_jwt, task)
}

struct IntegratedFixture {
    dir: PathBuf,
}

impl IntegratedFixture {
    fn new(scope: &str, cas_addr: SocketAddr, auth_endpoint: Option<&str>) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "mdh-integrated-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(dir.join("config/mqtt")).unwrap();
        std::fs::create_dir_all(dir.join("config/fedengine")).unwrap();
        std::fs::create_dir_all(dir.join("workload-auth")).unwrap();
        std::fs::create_dir_all(dir.join("secrets/t001")).unwrap();
        std::fs::create_dir_all(dir.join("var")).unwrap();

        std::fs::write(
            dir.join("workload-auth/oauth-client.json"),
            json!({
                "clientId": "datahub-svc",
                "clientSecret": "datahub-svc-secret-012345",
                "clientNamespace": "panel",
                "namespace": "panel"
            })
            .to_string(),
        )
        .unwrap();
        std::fs::write(dir.join("secrets/t001/pg.secret"), "t001-pg-password").unwrap();

        let auth_line = auth_endpoint
            .map(|e| format!("mqtt_auth_endpoint = \"{e}\"\n"))
            .unwrap_or_default();
        let host_toml = format!(
            "mode = \"integrated\"\n\n[application]\nname = \"magicdatahub-integrated\"\n\n\
             [platform]\n\
             default_namespace = \"panel\"\n\
             oauth_issuer = \"https://panel.local.vpc\"\n\
             oauth_client_id = \"pub_datahub_test_1\"\n\
             cas_service_endpoint = \"http://{cas_addr}\"\n\
             resource_audience = \"api://magicdatahub\"\n\
             gateway_audience = \"api://magicrunner\"\n\
             workload_auth_secret_dir = \"../workload-auth\"\n\
             {auth_line}\
             mqtt_state_file = \"../var/mqtt-state.json\"\n\
             sql_templates_file = \"../var/sql-templates.json\"\n\
             namespace_scope = \"{scope}\"\n\
             pgwire_host_port = 5432\n\n\
             [mqtt]\nconfig_file = \"mqtt/integrated.toml\"\n\n\
             [fedengine]\nconfig_file = \"fedengine/integrated.toml\"\nallow_public_ingress = false\n"
        );
        std::fs::write(dir.join("config/integrated.toml"), host_toml).unwrap();

        let mqtt_toml = "\
[mqtt.core]
enabled = true
protocols = [\"3.1.1\", \"5.0\"]
listener = \"127.0.0.1:0\"
max_connections = 32
max_sessions = 64

[mqtt.security]
anonymous_access = false

[mqtt.auth]
enabled = true
component = \"platform-mqtt-auth\"

[mqtt.websocket]
enabled = true
path = \"/mqtt\"
listener = \"127.0.0.1:0\"
";
        std::fs::write(dir.join("config/mqtt/integrated.toml"), mqtt_toml).unwrap();

        let fed_toml = "\
[application]
name = \"magicdatahub-integrated\"

[pgwire]
listen = \"127.0.0.1:0\"
max_connections = 16
startup_timeout_ms = 10000
query_timeout_ms = 60000
output_timeout_ms = 10000
tls_required = false
max_statements = 64
max_portals = 32
allow_cross_database = false

[duckdb]
database_path = \"../../var/fedengine.duckdb\"
max_workers = 2
threads = 1
memory_limit = \"512MB\"
temp_directory = \"../../var/tmp\"
result_channel_batches = 8
batch_rows = 512
acquire_timeout_ms = 5000
install_extensions = false
pool_max_connections = 8
pool_wait_timeout_ms = 30000

[management]
mysql_identity_policy = \"preserve\"
enabled = true
tenant_isolation = true
listen = \"127.0.0.1:0\"
credentials_directory = \"../../secrets\"
queue_capacity = 16
max_concurrent_operations = 2
metadata_memory_budget_mb = 512
metadata_operation_memory_mb = 256
drain_timeout_ms = 30000
request_timeout_ms = 10000

[ddl]
enabled = true
allow_drop_schema = false
source_lock_timeout_ms = 30000

[shutdown]
grace_period_secs = 30
";
        std::fs::write(dir.join("config/fedengine/integrated.toml"), fed_toml).unwrap();
        Self { dir }
    }

    fn host_config(&self) -> PathBuf {
        self.dir.join("config/integrated.toml")
    }

    async fn start(&self) -> Result<datahub_app::Running> {
        let config = Config::load(&self.host_config(), Service::Combined)?;
        let platform = PlatformRuntime::load(&config.platform)?;
        let cas_auth = datahub_mqtt::build_cas_auth(&platform)?;
        let mut composition = Composition::new(config.clone());
        let mut mqtt_plan = datahub_mqtt::Plan::load_with_platform_and_auth(
            &config,
            Some(&platform),
            Some(cas_auth.clone()),
        )?;
        let fed_plan = datahub_fedengine::Plan::load_with_platform(&config, Some(&platform))?;
        let listen = fed_plan.management_listen()?;
        let (slot, fed_contrib) = fed_plan.web_contribution().unwrap();
        let mqtt_contrib = mqtt_plan.enable_web_admin();
        mqtt_plan.register(&mut composition)?;
        fed_plan.register_with_router_slot(&mut composition, Some(slot))?;
        datahub_web::WebGatewayPlan::new(
            listen,
            None,
            config.application.name.clone(),
            vec![fed_contrib, mqtt_contrib],
        )?
        .with_platform(Some(platform))
        .with_cas_auth(Some(cas_auth))
        .register(&mut composition)?;
        composition.build()?.start().await
    }
}

impl Drop for IntegratedFixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

async fn http_call(
    addr: SocketAddr,
    method: &str,
    path: &str,
    token: Option<&str>,
    body: Option<&str>,
) -> (u16, String, Vec<String>) {
    let mut stream = TcpStream::connect(addr).await.unwrap();
    let payload = body.unwrap_or("");
    let mut req = format!("{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n");
    if let Some(t) = token {
        req.push_str(&format!("Authorization: Bearer {t}\r\n"));
    }
    if body.is_some() {
        req.push_str(&format!(
            "Content-Type: application/json\r\nContent-Length: {}\r\n",
            payload.len()
        ));
    }
    req.push_str("\r\n");
    req.push_str(payload);
    stream.write_all(req.as_bytes()).await.unwrap();
    let mut reader = BufReader::new(stream);
    let mut status_line = String::new();
    reader.read_line(&mut status_line).await.unwrap();
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    let mut headers = Vec::new();
    let mut len = None;
    loop {
        let mut line = String::new();
        reader.read_line(&mut line).await.unwrap();
        if line == "\r\n" || line.is_empty() {
            break;
        }
        if let Some((k, v)) = line.split_once(':')
            && k.eq_ignore_ascii_case("content-length")
        {
            len = Some(v.trim().parse::<usize>().unwrap());
        }
        headers.push(line.trim().to_owned());
    }
    let mut buf = Vec::new();
    if let Some(n) = len {
        buf.resize(n, 0);
        reader.read_exact(&mut buf).await.unwrap();
    } else {
        reader.read_to_end(&mut buf).await.unwrap();
    }
    (status, String::from_utf8_lossy(&buf).into_owned(), headers)
}

fn mqtt_str(s: &str) -> Vec<u8> {
    let mut out = (s.len() as u16).to_be_bytes().to_vec();
    out.extend_from_slice(s.as_bytes());
    out
}

fn mqtt_frame(header: u8, body: &[u8]) -> Vec<u8> {
    let mut out = vec![header];
    let mut len = body.len();
    loop {
        let mut b = (len % 128) as u8;
        len /= 128;
        if len > 0 {
            b |= 0x80;
        }
        out.push(b);
        if len == 0 {
            break;
        }
    }
    out.extend_from_slice(body);
    out
}

async fn read_mqtt_packet(stream: &mut TcpStream) -> std::io::Result<(u8, Vec<u8>)> {
    let mut hdr = [0u8; 1];
    stream.read_exact(&mut hdr).await?;
    let mut len = 0usize;
    let mut mult = 1usize;
    loop {
        let mut b = [0u8; 1];
        stream.read_exact(&mut b).await?;
        len += usize::from(b[0] & 0x7f) * mult;
        if b[0] & 0x80 == 0 {
            break;
        }
        mult *= 128;
    }
    let mut body = vec![0u8; len];
    stream.read_exact(&mut body).await?;
    Ok((hdr[0], body))
}

fn encode_connect_50(client_id: &str, user: Option<(&str, &str)>) -> Vec<u8> {
    let mut body = mqtt_str("MQTT");
    body.push(5);
    let mut flags = 0x02;
    if user.is_some() {
        flags |= 0xc0;
    }
    body.push(flags);
    body.extend(30u16.to_be_bytes());
    body.push(0);
    body.extend(mqtt_str(client_id));
    if let Some((u, p)) = user {
        body.extend(mqtt_str(u));
        body.extend(mqtt_str(p));
    }
    mqtt_frame(0x10, &body)
}

fn encode_subscribe(packet_id: u16, filter: &str, qos: u8) -> Vec<u8> {
    let mut body = packet_id.to_be_bytes().to_vec();
    body.push(0);
    body.extend(mqtt_str(filter));
    body.push(qos);
    mqtt_frame(0x82, &body)
}

#[test]
fn integrated_startup_rejects_half_paired_tls_and_legacy_settings() {
    let signer = TestRsaSigner::generate();
    let rt = tokio::runtime::Runtime::new().unwrap();
    let (cas_addr, _, cas_task) = rt.block_on(spawn_mock_cas(&signer));

    // Half-paired PGWire TLS must fail.
    let f = IntegratedFixture::new("t001", cas_addr, None);
    let cert = f.dir.join("tls.crt");
    std::fs::write(&cert, "cert").unwrap();
    let updated = std::fs::read_to_string(f.host_config()).unwrap().replace(
        "pgwire_host_port = 5432",
        &format!("pgwire_tls_cert_file = \"{}\"", cert.display()),
    );
    std::fs::write(f.host_config(), updated).unwrap();
    assert!(Config::load(&f.host_config(), Service::Combined).is_err());

    // bearer_token_env forbidden in integrated mode.
    let f2 = IntegratedFixture::new("t001", cas_addr, None);
    let host_text = std::fs::read_to_string(f2.host_config()).unwrap()
        + "\n[web]\nenabled = true\nbearer_token_env = \"SECRET\"\n";
    std::fs::write(f2.host_config(), host_text).unwrap();
    assert!(Config::load(&f2.host_config(), Service::Combined).is_err());

    cas_task.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn integrated_datahub_subpath_cas_jwt_sql_templates_and_b2_mqtt() -> Result<()> {
    let signer = TestRsaSigner::generate();
    let (cas_addr, expected_svc_jwt, cas_task) = spawn_mock_cas(&signer).await;

    let auth_listener = TcpListener::bind("127.0.0.1:0").await?;
    let auth_addr = auth_listener.local_addr()?;
    let expected_bearer = format!("Bearer {expected_svc_jwt}");
    let auth_task = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = auth_listener.accept().await else {
                break;
            };
            let expected_bearer = expected_bearer.clone();
            tokio::spawn(async move {
                let mut reader = BufReader::new(&mut stream);
                let mut line = String::new();
                if reader.read_line(&mut line).await.is_err() || line.is_empty() {
                    return;
                }
                let mut len = 0usize;
                let mut bearer_ok = false;
                loop {
                    let mut h = String::new();
                    if reader.read_line(&mut h).await.is_err() || h == "\r\n" || h.is_empty() {
                        break;
                    }
                    if let Some((k, v)) = h.split_once(':') {
                        if k.eq_ignore_ascii_case("content-length") {
                            len = v.trim().parse().unwrap_or(0);
                        } else if k.eq_ignore_ascii_case("authorization")
                            && v.trim() == expected_bearer
                        {
                            bearer_ok = true;
                        }
                    }
                }
                let mut body = vec![0u8; len];
                let _ = reader.read_exact(&mut body).await;
                let req: serde_json::Value = serde_json::from_slice(&body).unwrap_or(json!({}));
                let (status, resp) = if !bearer_ok {
                    ("401 Unauthorized", json!({ "allowed": false }))
                } else if req["namespace"] == "t001"
                    && req["username"] == "ek_live"
                    && req["password"] == "sk-test-1"
                {
                    (
                        "200 OK",
                        json!({
                            "allowed": true,
                            "subject": "endpoint:55",
                            "namespace": "t001",
                            "endpointId": "55",
                            "allowedProtocols": ["5.0"],
                            "expiresInSecs": 300
                        }),
                    )
                } else {
                    ("403 Forbidden", json!({ "allowed": false }))
                };
                let encoded = serde_json::to_vec(&resp).unwrap();
                let raw = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    encoded.len()
                );
                let _ = stream.write_all(raw.as_bytes()).await;
                let _ = stream.write_all(&encoded).await;
            });
        }
    });

    let fixture = IntegratedFixture::new(
        "t001,t002",
        cas_addr,
        Some(&format!("http://{auth_addr}/api/v1/internal/mqtt/auth")),
    );
    let running = fixture.start().await?;
    let web_addr = running
        .endpoints
        .iter()
        .find(|e| e.protocol == "management")
        .unwrap()
        .address;
    let mqtt_addr = running
        .endpoints
        .iter()
        .find(|e| e.protocol == "mqtt")
        .unwrap()
        .address;
    let ws_addr = running
        .endpoints
        .iter()
        .find(|e| e.protocol == "mqtt-ws")
        .unwrap()
        .address;

    // 1) /health/ready and /datahub/ static SPA assets & capabilities
    let (st, ready, _) = http_call(web_addr, "GET", "/health/ready", None, None).await;
    assert_eq!(st, 200);
    assert!(ready.contains("\"integrated\""));

    let (st, caps_body, caps_headers) =
        http_call(web_addr, "GET", "/datahub/api/v1/capabilities", None, None).await;
    assert_eq!(st, 200);
    let caps: serde_json::Value = serde_json::from_str(&caps_body)?;
    assert_eq!(caps["mode"], "integrated");
    assert_eq!(caps["pgwire_host_port"], 5432);
    assert_eq!(caps["default_namespace"], "panel");
    assert_eq!(caps["sso_enabled"], true);
    assert_eq!(caps["oauth_client_id"], "pub_datahub_test_1");
    assert_eq!(caps["oauth_client_namespace"], "panel");
    assert_eq!(caps["oauth_authorize_path"], "/oauth/authorize");
    assert_eq!(caps["oauth_token_path"], "/oauth/token");
    assert_eq!(caps["resource_audience"], "api://magicdatahub");
    let scopes = caps["oauth_scopes"].as_array().unwrap();
    assert!(scopes.iter().any(|s| s == "openid"));
    assert!(
        !scopes
            .iter()
            .any(|s| s == "magicdatahub.bridge.gateway.connect")
    );
    let _ = caps_headers;

    let (st, _, _) = http_call(web_addr, "GET", "/datahub", None, None).await;
    assert!(
        matches!(st, 301 | 302 | 303 | 307 | 308),
        "expected redirect from /datahub to /datahub/, got {st}"
    );

    let (st, html, html_headers) = http_call(web_addr, "GET", "/datahub/", None, None).await;
    assert_eq!(st, 200);
    assert!(html.contains("./manage/shell.js"));
    assert!(html_headers.iter().any(|h| {
        h.to_ascii_lowercase()
            .starts_with("content-security-policy:")
            && h.contains("frame-ancestors 'self'")
    }));
    assert!(html_headers.iter().any(|h| {
        let low = h.to_ascii_lowercase();
        low.starts_with("x-frame-options:") && low.contains("sameorigin")
    }));

    let (st, shell_js, _) =
        http_call(web_addr, "GET", "/datahub/manage/shell.js", None, None).await;
    assert_eq!(st, 200);
    assert!(!shell_js.is_empty());

    let (st, _, _) = http_call(web_addr, "GET", "/datahub/api/v1/auth/me", None, None).await;
    assert_eq!(st, 401);

    // 2) CAS RS256 Bearer JWT auth/me & scope/namespace enforcement under /datahub
    let op_token = signer.human_token(
        "t001",
        &[
            "magicdatahub.usage.identity.read",
            "magicdatahub.usage.sources.read",
            "magicdatahub.usage.sources.write",
            "magicdatahub.usage.sql.query",
            "magicdatahub.usage.mqtt.read",
            "magicdatahub.usage.mqtt.write",
        ],
    );
    let (st, me_body, _) = http_call(
        web_addr,
        "GET",
        "/datahub/api/v1/auth/me",
        Some(&op_token),
        None,
    )
    .await;
    assert_eq!(st, 200, "auth/me failed: {me_body}");
    let me: serde_json::Value = serde_json::from_str(&me_body)?;
    assert_eq!(me["activeNamespace"], "t001");
    assert_eq!(me["capabilities"]["sourcesWrite"], true);
    assert_eq!(me["capabilities"]["adminRead"], false);

    // Real magiccas wire format: namespace_scope as JSON array and omitted account_id.
    let cas_admin_token = signer.human_token_real_cas_format(
        "panel",
        &[
            "openid",
            "magicdatahub.usage.identity.read",
            "magicdatahub.management.admin.read",
            "magicdatahub.management.admin.write",
        ],
    );
    let (st, cas_me_body, _) = http_call(
        web_addr,
        "GET",
        "/datahub/api/v1/auth/me",
        Some(&cas_admin_token),
        None,
    )
    .await;
    assert_eq!(st, 200, "real CAS format auth/me failed: {cas_me_body}");
    let cas_me: serde_json::Value = serde_json::from_str(&cas_me_body)?;
    assert_eq!(cas_me["subject"], "account:1047225054437632");
    assert_eq!(cas_me["namespace"], "panel");
    assert_eq!(cas_me["activeNamespace"], "panel");
    assert_eq!(cas_me["isPlatformAdmin"], true);
    assert_eq!(cas_me["capabilities"]["adminRead"], true);
    assert_eq!(cas_me["capabilities"]["adminWrite"], true);

    // Cross-namespace rejected for tenant operator
    let (st, _, _) = http_call(
        web_addr,
        "GET",
        "/datahub/api/v1/namespaces/t002/sql-templates",
        Some(&op_token),
        None,
    )
    .await;
    assert_eq!(st, 403);

    // 3) SQL templates CRUD under /datahub/api/v1/namespaces/t001/sql-templates
    let (st, created_body, _) = http_call(
        web_addr,
        "POST",
        "/datahub/api/v1/namespaces/t001/sql-templates",
        Some(&op_token),
        Some(r#"{"id":"tpl1","name":"Check","description":"health","sql":"SELECT 1"}"#),
    )
    .await;
    assert_eq!(st, 201, "create sql template failed: {created_body}");
    let (st, list_body, _) = http_call(
        web_addr,
        "GET",
        "/datahub/api/v1/namespaces/t001/sql-templates",
        Some(&op_token),
        None,
    )
    .await;
    assert_eq!(st, 200);
    assert!(list_body.contains("tpl1"));

    // 4) Enable MQTT domain t001 via tenant operator token
    let (st, _, _) = http_call(
        web_addr,
        "PUT",
        "/datahub/api/v1/namespaces/t001/mqtt/domain",
        Some(&op_token),
        Some(r#"{"enabled":true,"allowed_protocols":["5.0"]}"#),
    )
    .await;
    assert_eq!(st, 200);

    // 5) B2 $magic-gateway connects using RS256 CAS workload JWT
    let gw_jwt = signer.gateway_service_token("panel", EXECUTION_READ_SCOPE, "api://magicrunner");
    let mut gw = TcpStream::connect(mqtt_addr).await?;
    gw.write_all(&encode_connect_50(
        "gw-1",
        Some(("$magic-gateway", &gw_jwt)),
    ))
    .await?;
    let (ptype, connack) = read_mqtt_packet(&mut gw).await?;
    assert_eq!(ptype, 0x20);
    assert_eq!(connack[1], 0);
    gw.write_all(&encode_subscribe(1, "$share/gw/t001/+/+/+/create", 1))
        .await?;
    assert_eq!(read_mqtt_packet(&mut gw).await?.0, 0x90);

    // Bad gateway password rejected
    let mut bad_gw = TcpStream::connect(mqtt_addr).await?;
    bad_gw
        .write_all(&encode_connect_50(
            "gw-bad",
            Some(("$magic-gateway", "not-a-jwt")),
        ))
        .await?;
    assert_ne!(read_mqtt_packet(&mut bad_gw).await?.1[1], 0);

    // 6) Tenant MQTT client authenticates through mock Gateway using DataHub's CAS Bearer JWT
    let mut ws_req = format!("ws://{ws_addr}/mqtt")
        .into_client_request()
        .unwrap();
    ws_req
        .headers_mut()
        .insert("Sec-WebSocket-Protocol", "mqtt".parse().unwrap());
    let ws_sock = TcpStream::connect(ws_addr).await?;
    let (mut ws, _) = tokio_tungstenite::client_async(ws_req, ws_sock).await?;
    ws.send(Message::Binary(
        encode_connect_50("dev-ws-1", Some(("t001:ek_live", "sk-test-1"))).into(),
    ))
    .await?;
    let ws_ack = ws.next().await.unwrap().unwrap().into_data();
    assert_eq!(ws_ack[0], 0x20);
    assert_eq!(ws_ack[3], 0);

    drop((gw, bad_gw, ws));
    running.shutdown().await?;
    auth_task.abort();
    cas_task.abort();
    Ok(())
}

#[test]
fn container_integrated_profile_passes_full_composition_check() -> Result<()> {
    struct TempDirGuard(PathBuf);
    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    let temp = TempDirGuard(
        std::env::temp_dir().join(format!("mdh-container-integrated-{}", std::process::id())),
    );
    let _ = std::fs::remove_dir_all(&temp.0);
    let var_dir = temp.0.join("var");
    std::fs::create_dir_all(&var_dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&var_dir, std::fs::Permissions::from_mode(0o750))?;
    }

    let cred_path = temp.0.join("identity-datahub-service");
    std::fs::write(
        &cred_path,
        json!({
            "clientId": "datahub-svc",
            "clientSecret": "datahub-svc-secret-012345",
            "clientNamespace": "panel",
            "namespace": "panel"
        })
        .to_string(),
    )?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&cred_path, std::fs::Permissions::from_mode(0o600))?;
    }

    let container_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../config/container/integrated")
        .canonicalize()?;
    let fed_raw = std::fs::read_to_string(container_dir.join("fedengine.toml"))?;
    let fed_patched = fed_raw.replace(
        "\"/opt/magicdatahub/var",
        &format!("\"{}", var_dir.display()),
    );
    let temp_fed = temp.0.join("fedengine.toml");
    std::fs::write(&temp_fed, fed_patched)?;

    let host_raw = std::fs::read_to_string(container_dir.join("host.toml"))?;
    let host_patched = format!(
        "{}\n\n[platform]\n\
         default_namespace = \"panel\"\n\
         oauth_issuer = \"https://panel.local.vpc\"\n\
         cas_service_endpoint = \"http://magiccas:8080\"\n\
         gateway_endpoint = \"http://magicgateway:8080\"\n\
         workload_auth_secret_dir = \"{}\"\n\
         mqtt_state_file = \"{}\"\n\
         sql_templates_file = \"{}\"\n\
         namespace_scope = \"*\"\n\
         mqtt_host_port = 1883\n\
         pgwire_host_port = 35432\n",
        host_raw
            .replace(
                "config_file = \"mqtt.toml\"",
                &format!(
                    "config_file = \"{}\"",
                    container_dir.join("mqtt.toml").display()
                ),
            )
            .replace(
                "config_file = \"fedengine.toml\"",
                &format!("config_file = \"{}\"", temp_fed.display()),
            ),
        cred_path.display(),
        var_dir.join("mqtt-state.json").display(),
        var_dir.join("sql-templates.json").display(),
    );
    let temp_host = temp.0.join("host.toml");
    std::fs::write(&temp_host, host_patched)?;

    let config = Config::load(&temp_host, Service::Combined)?;
    let platform = PlatformRuntime::load(&config.platform)?;
    let cas_auth = datahub_mqtt::build_cas_auth(&platform)?;
    let mut composition = Composition::new(config.clone());
    let mut mqtt_plan = datahub_mqtt::Plan::load_with_platform_and_auth(
        &config,
        Some(&platform),
        Some(cas_auth.clone()),
    )?;
    assert!(mqtt_plan.config().allow_public_listener_without_tls);
    assert!(!mqtt_plan.config().anonymous_access);
    assert_eq!(mqtt_plan.config().listener, "0.0.0.0:1883".parse()?);
    assert_eq!(
        mqtt_plan
            .config()
            .websocket
            .as_ref()
            .and_then(|w| w.listener),
        Some("0.0.0.0:8083".parse()?)
    );

    let fed_plan = datahub_fedengine::Plan::load_with_platform(&config, Some(&platform))?;
    let listen = config.web.listen.unwrap();
    let (slot, fed_contrib) = fed_plan.web_contribution().unwrap();
    let mqtt_contrib = mqtt_plan.enable_web_admin();
    mqtt_plan.register(&mut composition)?;
    fed_plan.register_with_router_slot(&mut composition, Some(slot))?;
    datahub_web::WebGatewayPlan::new(
        listen,
        config.web.bearer_token_env.clone(),
        config.application.name.clone(),
        vec![fed_contrib, mqtt_contrib],
    )?
    .with_bearer_token_file(config.web.bearer_token_file.clone())
    .with_platform(Some(platform))
    .with_cas_auth(Some(cas_auth))
    .register(&mut composition)?;

    let demand = composition.check()?;
    assert!(demand.tasks > 0);
    assert!(var_dir.join("tmp").is_dir());
    assert!(var_dir.join("secrets").is_dir());
    Ok(())
}
