//! End-to-end tests for integrated platform mode across FedEngine, MQTT, and Web Gateway.
use datahub_app::{Composition, Result};
use datahub_config::{
    Config, PlatformRuntime, RuntimeInstanceStartup, Service,
    platform::{CREDENTIAL_API_VERSION, EXECUTION_READ_SCOPE, STARTUP_API_VERSION},
    sha256_hex,
};
use futures_util::{SinkExt, StreamExt};
use serde_json::json;
use std::{
    net::SocketAddr,
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio_tungstenite::tungstenite::{Message, client::IntoClientRequest};

struct IntegratedFixture {
    dir: PathBuf,
    token: String,
    gateway_secret: String,
}

impl IntegratedFixture {
    fn new(scope: &str, super_console: bool, auth_endpoint: Option<&str>) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "mdh-integrated-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(dir.join("config/mqtt")).unwrap();
        std::fs::create_dir_all(dir.join("config/fedengine")).unwrap();
        std::fs::create_dir_all(dir.join("secrets/t001")).unwrap();
        std::fs::create_dir_all(dir.join("var")).unwrap();

        let startup = RuntimeInstanceStartup {
            api_version: STARTUP_API_VERSION.into(),
            instance_id: "datahub-inst-01".into(),
            incarnation: "inc-0001".into(),
            kind: "datahub".into(),
            replica_id: "replica-1".into(),
            replica_count: 1,
            namespace: "default".into(),
            namespace_scope: scope.into(),
            address: "http://native-inst01-datahub:8080".into(),
            bootstrap_applications: vec![],
        };
        let startup_digest = startup.validate_and_digest().unwrap();
        let startup_bytes = serde_json::to_vec(&startup).unwrap();
        std::fs::write(dir.join("runtime-instance.json"), &startup_bytes).unwrap();

        let token = "integrated-control-secret-0123456789abcdef".to_owned();
        std::fs::write(dir.join("control-secret"), &token).unwrap();
        let token_digest = format!("sha256:{}", sha256_hex(token.as_bytes()));

        let cred = json!({
            "apiVersion": CREDENTIAL_API_VERSION,
            "startupDigest": startup_digest,
            "endpointId": 77,
            "clientId": "datahub-inst-01-client",
            "namespace": "default",
            "scope": EXECUTION_READ_SCOPE,
            "casOrigin": "http://magic-cas:8080",
            "panelOrigin": "http://magic-panel:8080",
            "secretDigest": token_digest,
        });
        std::fs::write(
            dir.join("credential.json"),
            serde_json::to_vec(&cred).unwrap(),
        )
        .unwrap();

        let gateway_secret = "gateway-internal-secret-0123456789abcdef".to_owned();
        std::fs::write(dir.join("gateway-secret"), &gateway_secret).unwrap();
        std::fs::write(dir.join("secrets/t001/pg.secret"), "t001-pg-password").unwrap();

        let auth_line = auth_endpoint
            .map(|e| format!("mqtt_auth_endpoint = \"{e}\"\n"))
            .unwrap_or_default();
        let host_toml = format!(
            "mode = \"integrated\"\n\n[application]\nname = \"magicdatahub-integrated\"\n\n\
             [platform]\n\
             runtime_instance_file = \"../runtime-instance.json\"\n\
             control_secret_file = \"../control-secret\"\n\
             credential_file = \"../credential.json\"\n\
             {auth_line}\
             mqtt_gateway_secret_file = \"../gateway-secret\"\n\
             mqtt_state_file = \"../var/mqtt-state.json\"\n\
             super_console_enabled = {super_console}\n\n\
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

        Self {
            dir,
            token,
            gateway_secret,
        }
    }

    fn host_config(&self) -> PathBuf {
        self.dir.join("config/integrated.toml")
    }

    async fn start(&self) -> Result<datahub_app::Running> {
        let config = Config::load(&self.host_config(), Service::Combined)?;
        let platform = PlatformRuntime::load(&config.platform)?;
        let mut composition = Composition::new(config.clone());
        let mut mqtt_plan = datahub_mqtt::Plan::load_with_platform(&config, Some(&platform))?;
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
    extra_headers: &[(&str, &str)],
    body: Option<&str>,
) -> (u16, String, Vec<String>) {
    let mut stream = TcpStream::connect(addr).await.unwrap();
    let payload = body.unwrap_or("");
    let mut req = format!("{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n");
    if let Some(t) = token {
        req.push_str(&format!("Authorization: Bearer {t}\r\n"));
    }
    for (k, v) in extra_headers {
        req.push_str(&format!("{k}: {v}\r\n"));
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

fn encode_connect_311(client_id: &str, user: Option<(&str, &str)>) -> Vec<u8> {
    let mut body = mqtt_str("MQTT");
    body.push(4);
    let mut flags = 0x02;
    if user.is_some() {
        flags |= 0xc0;
    }
    body.push(flags);
    body.extend(30u16.to_be_bytes());
    body.extend(mqtt_str(client_id));
    if let Some((u, p)) = user {
        body.extend(mqtt_str(u));
        body.extend(mqtt_str(p));
    }
    mqtt_frame(0x10, &body)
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
    body.push(0); // empty properties
    body.extend(mqtt_str(client_id));
    if let Some((u, p)) = user {
        body.extend(mqtt_str(u));
        body.extend(mqtt_str(p));
    }
    mqtt_frame(0x10, &body)
}

fn encode_subscribe(packet_id: u16, filter: &str, qos: u8, v5: bool) -> Vec<u8> {
    let mut body = packet_id.to_be_bytes().to_vec();
    if v5 {
        body.push(0);
    }
    body.extend(mqtt_str(filter));
    body.push(qos);
    mqtt_frame(0x82, &body)
}

fn encode_varint(mut len: usize) -> Vec<u8> {
    let mut out = Vec::new();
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
    out
}

fn encode_publish_v5(
    topic: &str,
    payload: &[u8],
    response_topic: Option<&str>,
    correlation_data: Option<&[u8]>,
    user_props: &[(&str, &str)],
) -> Vec<u8> {
    let mut props = Vec::new();
    if let Some(rt) = response_topic {
        props.push(0x08);
        props.extend(mqtt_str(rt));
    }
    if let Some(cd) = correlation_data {
        props.push(0x09);
        props.extend((cd.len() as u16).to_be_bytes());
        props.extend_from_slice(cd);
    }
    for (k, v) in user_props {
        props.push(0x26);
        props.extend(mqtt_str(k));
        props.extend(mqtt_str(v));
    }
    let mut body = mqtt_str(topic);
    body.extend(encode_varint(props.len()));
    body.extend(props);
    body.extend_from_slice(payload);
    mqtt_frame(0x30, &body)
}

#[derive(Debug)]
struct DecodedV5Publish {
    topic: String,
    payload: Vec<u8>,
    response_topic: Option<String>,
    correlation_data: Option<Vec<u8>>,
    user_properties: Vec<(String, String)>,
}

fn decode_v5_publish(header: u8, body: &[u8]) -> DecodedV5Publish {
    let qos = (header >> 1) & 0x03;
    let mut idx = 0usize;
    let tlen = u16::from_be_bytes([body[idx], body[idx + 1]]) as usize;
    idx += 2;
    let topic = String::from_utf8(body[idx..idx + tlen].to_vec()).unwrap();
    idx += tlen;
    if qos > 0 {
        idx += 2;
    }
    let mut plen = 0usize;
    let mut mult = 1usize;
    loop {
        let b = body[idx];
        idx += 1;
        plen += usize::from(b & 0x7f) * mult;
        if b & 0x80 == 0 {
            break;
        }
        mult *= 128;
    }
    let props_end = idx + plen;
    let mut response_topic = None;
    let mut correlation_data = None;
    let mut user_properties = Vec::new();
    while idx < props_end {
        let id = body[idx];
        idx += 1;
        match id {
            0x08 => {
                let n = u16::from_be_bytes([body[idx], body[idx + 1]]) as usize;
                idx += 2;
                response_topic = Some(String::from_utf8(body[idx..idx + n].to_vec()).unwrap());
                idx += n;
            }
            0x09 => {
                let n = u16::from_be_bytes([body[idx], body[idx + 1]]) as usize;
                idx += 2;
                correlation_data = Some(body[idx..idx + n].to_vec());
                idx += n;
            }
            0x26 => {
                let kl = u16::from_be_bytes([body[idx], body[idx + 1]]) as usize;
                idx += 2;
                let k = String::from_utf8(body[idx..idx + kl].to_vec()).unwrap();
                idx += kl;
                let vl = u16::from_be_bytes([body[idx], body[idx + 1]]) as usize;
                idx += 2;
                let v = String::from_utf8(body[idx..idx + vl].to_vec()).unwrap();
                idx += vl;
                user_properties.push((k, v));
            }
            _ => panic!("unexpected MQTT5 publish property id: {id:#x}"),
        }
    }
    let payload = body[props_end..].to_vec();
    DecodedV5Publish {
        topic,
        payload,
        response_topic,
        correlation_data,
        user_properties,
    }
}

#[test]
fn integrated_startup_rejects_missing_tampered_and_legacy_configs() {
    // 1) Wrong kind in runtime-instance.json fails fast.
    let f = IntegratedFixture::new("t001", false, None);
    let mut startup: serde_json::Value =
        serde_json::from_slice(&std::fs::read(f.dir.join("runtime-instance.json")).unwrap())
            .unwrap();
    startup["kind"] = json!("gateway");
    std::fs::write(
        f.dir.join("runtime-instance.json"),
        serde_json::to_vec(&startup).unwrap(),
    )
    .unwrap();
    let cfg = Config::load(&f.host_config(), Service::Combined).unwrap();
    assert!(PlatformRuntime::load(&cfg.platform).is_err());

    // 2) Tampered credential.json digest fails fast.
    let f2 = IntegratedFixture::new("t001", false, None);
    let mut cred: serde_json::Value =
        serde_json::from_slice(&std::fs::read(f2.dir.join("credential.json")).unwrap()).unwrap();
    cred["secretDigest"] = json!("sha256:0000");
    std::fs::write(
        f2.dir.join("credential.json"),
        serde_json::to_vec(&cred).unwrap(),
    )
    .unwrap();
    let cfg2 = Config::load(&f2.host_config(), Service::Combined).unwrap();
    assert!(PlatformRuntime::load(&cfg2.platform).is_err());

    // 3) bearer_token_env is rejected in integrated mode.
    let f3 = IntegratedFixture::new("t001", false, None);
    let host_text = std::fs::read_to_string(f3.host_config()).unwrap()
        + "\n[web]\nenabled = true\nbearer_token_env = \"SECRET\"\n";
    std::fs::write(f3.host_config(), host_text).unwrap();
    assert!(Config::load(&f3.host_config(), Service::Combined).is_err());

    // 4) FedEngine without tenant_isolation = true is rejected in integrated mode.
    let f4 = IntegratedFixture::new("t001", false, None);
    let fed_text = std::fs::read_to_string(f4.dir.join("config/fedengine/integrated.toml"))
        .unwrap()
        .replace("tenant_isolation = true", "tenant_isolation = false");
    std::fs::write(f4.dir.join("config/fedengine/integrated.toml"), fed_text).unwrap();
    let cfg4 = Config::load(&f4.host_config(), Service::Combined).unwrap();
    let rt4 = PlatformRuntime::load(&cfg4.platform).unwrap();
    assert!(datahub_fedengine::Plan::load_with_platform(&cfg4, Some(&rt4)).is_err());

    // 5) MQTT anonymous_access = true is rejected in integrated mode.
    let f5 = IntegratedFixture::new("t001", false, None);
    let mqtt_text = std::fs::read_to_string(f5.dir.join("config/mqtt/integrated.toml"))
        .unwrap()
        .replace("anonymous_access = false", "anonymous_access = true");
    std::fs::write(f5.dir.join("config/mqtt/integrated.toml"), mqtt_text).unwrap();
    let cfg5 = Config::load(&f5.host_config(), Service::Combined).unwrap();
    let rt5 = PlatformRuntime::load(&cfg5.platform).unwrap();
    assert!(datahub_mqtt::Plan::load_with_platform(&cfg5, Some(&rt5)).is_err());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn integrated_control_plane_ready_probe_namespace_fence_and_super_console() -> Result<()> {
    let fixture = IntegratedFixture::new("t001", false, None);
    let running = fixture.start().await?;
    let web_addr = running
        .endpoints
        .iter()
        .find(|e| e.protocol == "management")
        .unwrap()
        .address;

    // 1) Unauthenticated /health/ready returns 200 without leaking secrets.
    let (status, ready_body, _) =
        http_call(web_addr, "GET", "/health/ready", None, &[], None).await;
    assert_eq!(status, 200);
    let ready_json: serde_json::Value = serde_json::from_str(&ready_body)?;
    assert_eq!(ready_json["ready"], true);
    assert_eq!(ready_json["mode"], "integrated");

    // 2) Strategy A super console disabled -> /, /manage/, /manage return 404.
    for path in ["/", "/manage", "/manage/", "/manage/shell.js"] {
        let (st, _, _) = http_call(web_addr, "GET", path, None, &[], None).await;
        assert_eq!(st, 404, "expected 404 for disabled super console {path}");
    }
    let (st, _, _) = http_call(web_addr, "GET", "/api/v1/capabilities", None, &[], None).await;
    assert_eq!(st, 401);

    let (st, caps_raw, _) = http_call(
        web_addr,
        "GET",
        "/api/v1/capabilities",
        Some(&fixture.token),
        &[],
        None,
    )
    .await;
    assert_eq!(st, 200);
    let caps: serde_json::Value = serde_json::from_str(&caps_raw)?;
    assert_eq!(caps["mode"], "integrated");
    assert_eq!(caps["super_console_enabled"], false);
    assert_eq!(caps["namespace_scope"], "t001");

    // 3) Namespace fence: out-of-scope t999 rejected; mismatched X-Magic-Verified-Namespace rejected.
    let (st, body, _) = http_call(
        web_addr,
        "GET",
        "/api/v1/namespaces/t999/principals",
        Some(&fixture.token),
        &[],
        None,
    )
    .await;
    assert_eq!(st, 403);
    assert!(body.contains("NAMESPACE_OUT_OF_SCOPE"));

    let (st, body, _) = http_call(
        web_addr,
        "GET",
        "/api/v1/namespaces/t001/principals",
        Some(&fixture.token),
        &[("X-Magic-Verified-Namespace", "t999")],
        None,
    )
    .await;
    assert_eq!(st, 403);
    assert!(body.contains("NAMESPACE_MISMATCH"));

    // 4) In-scope t001 works across FedEngine and MQTT control APIs, never echoing secret values.
    let (st, principal_resp, _) = http_call(
        web_addr,
        "PUT",
        "/api/v1/namespaces/t001/principals/tenant_t001",
        Some(&fixture.token),
        &[
            ("X-Magic-Verified-Namespace", "t001"),
            ("X-Magic-Verified-Subject", "admin@t001"),
            ("X-Magic-Verified-Account-ID", "1001"),
        ],
        Some(r#"{"password_secret_ref":"file:t001/pg.secret","enabled":true}"#),
    )
    .await;
    assert_eq!(st, 200, "principal PUT failed: {principal_resp}");
    assert!(!principal_resp.contains("t001-pg-password"));

    let (st, vdb_resp, _) = http_call(
        web_addr,
        "POST",
        "/api/v1/namespaces/t001/virtual-databases",
        Some(&fixture.token),
        &[
            ("X-Magic-Verified-Namespace", "t001"),
            ("Idempotency-Key", "create-t001-vdb"),
        ],
        Some(r#"{"name":"t001","owner":"tenant_t001","connect":[],"schemas":[]}"#),
    )
    .await;
    assert!(
        st == 200 || st == 201 || st == 202,
        "vdb failed: {st} {vdb_resp}"
    );

    let (st, _, _) = http_call(
        web_addr,
        "PUT",
        "/api/v1/namespaces/t001/mqtt/domain",
        Some(&fixture.token),
        &[("X-Magic-Verified-Namespace", "t001")],
        Some(r#"{"enabled":true,"allowed_protocols":["3.1.1","5.0"]}"#),
    )
    .await;
    assert_eq!(st, 200);

    let (st, list_cred_resp, _) = http_call(
        web_addr,
        "GET",
        "/api/v1/namespaces/t001/mqtt/credentials",
        Some(&fixture.token),
        &[("X-Magic-Verified-Namespace", "t001")],
        None,
    )
    .await;
    assert_eq!(
        st, 404,
        "expected 404 for removed mqtt credentials GET: {list_cred_resp}"
    );

    let (st, put_cred_resp, _) = http_call(
        web_addr,
        "PUT",
        "/api/v1/namespaces/t001/mqtt/credentials/dev1",
        Some(&fixture.token),
        &[
            ("X-Magic-Verified-Namespace", "t001"),
            ("Idempotency-Key", "put-removed-cred-1"),
        ],
        Some(r#"{"password":"device-password-1","role":"device","enabled":true}"#),
    )
    .await;
    assert_eq!(
        st, 404,
        "expected 404 for removed mqtt credentials PUT: {put_cred_resp}"
    );

    running.shutdown().await?;

    // 5) Strategy A super console enabled -> relative URLs work under subpath mount.
    let sc_fixture = IntegratedFixture::new("t001", true, None);
    let sc_running = sc_fixture.start().await?;
    let sc_addr = sc_running
        .endpoints
        .iter()
        .find(|e| e.protocol == "management")
        .unwrap()
        .address;

    let (st, root_html, _) = http_call(sc_addr, "GET", "/", None, &[], None).await;
    assert_eq!(st, 200);
    assert!(root_html.contains("./manage/shell.js"));
    assert!(root_html.contains("./manage/style.css"));

    let (st, _, redir_headers) = http_call(sc_addr, "GET", "/manage", None, &[], None).await;
    assert!(st == 303 || st == 307 || st == 308);
    assert!(
        redir_headers
            .iter()
            .any(|h| h.eq_ignore_ascii_case("location: manage/")),
        "{redir_headers:?}"
    );

    let (st, manage_html, _) = http_call(sc_addr, "GET", "/manage/", None, &[], None).await;
    assert_eq!(st, 200);
    assert!(manage_html.contains("src=\"./shell.js\""));
    assert!(manage_html.contains("href=\"./\""));

    let (st, shell_js, _) = http_call(sc_addr, "GET", "/manage/shell.js", None, &[], None).await;
    assert_eq!(st, 200);
    assert!(shell_js.contains("new URL('./', import.meta.url)"));

    let (st, app_js, _) = http_call(sc_addr, "GET", "/manage/app.js", None, &[], None).await;
    assert_eq!(st, 200);
    assert!(app_js.contains("window.__MDH_API_BASE"));

    sc_running.shutdown().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn integrated_mqtt_dual_listeners_auth_callback_acl_protocol_switch_and_kick() -> Result<()> {
    // Mock panel auth callback server.
    let auth_listener = TcpListener::bind("127.0.0.1:0").await?;
    let auth_addr = auth_listener.local_addr()?;
    let fixture = IntegratedFixture::new(
        "t001",
        false,
        Some(&format!("http://{auth_addr}/internal/mqtt/auth")),
    );
    let expected_bearer = format!("Bearer {}", fixture.token);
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
                    && req["password"] == "api-key-secret-1"
                {
                    (
                        "200 OK",
                        json!({
                            "allowed": true,
                            "subject": "endpoint:101",
                            "namespace": "t001",
                            "endpointId": "ep-101",
                            "allowedProtocols": ["3.1.1", "5.0"],
                            "expiresInSecs": 300
                        }),
                    )
                } else if req["namespace"] == "t001"
                    && req["username"] == "client-sub-02"
                    && req["password"] == "api-key-secret-2"
                {
                    (
                        "200 OK",
                        json!({
                            "allowed": true,
                            "subject": "client-sub-02",
                            "namespace": "t001",
                            "endpointId": "102",
                            "allowedProtocols": ["5.0"],
                            "expiresInSecs": 300
                        }),
                    )
                } else if req["namespace"] == "t001"
                    && req["username"] == "missing-ep"
                    && req["password"] == "api-key-no-ep"
                {
                    (
                        "200 OK",
                        json!({
                            "allowed": true,
                            "subject": "account:7",
                            "namespace": "t001",
                            "allowedProtocols": ["5.0"],
                            "expiresInSecs": 300
                        }),
                    )
                } else {
                    ("403 Forbidden", json!({ "allowed": false }))
                };
                let resp_bytes = serde_json::to_vec(&resp).unwrap();
                let raw = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    resp_bytes.len()
                );
                let _ = stream.write_all(raw.as_bytes()).await;
                let _ = stream.write_all(&resp_bytes).await;
            });
        }
    });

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

    // 1) Anonymous MQTT CONNECT must be rejected.
    let mut anon = TcpStream::connect(mqtt_addr).await?;
    anon.write_all(&encode_connect_311("anon-1", None)).await?;
    assert_ne!(read_mqtt_packet(&mut anon).await?.1[1], 0);

    // Enable domain t001 (authentication goes exclusively through CAS callback).
    let (st, _, _) = http_call(
        web_addr,
        "PUT",
        "/api/v1/namespaces/t001/mqtt/domain",
        Some(&fixture.token),
        &[],
        Some(r#"{"enabled":true,"allowed_protocols":["3.1.1","5.0"]}"#),
    )
    .await;
    assert_eq!(st, 200);

    // Negative auth checks: empty password and missing endpointId must both return 0x87 (Not Authorized).
    let mut empty_pw = TcpStream::connect(mqtt_addr).await?;
    empty_pw
        .write_all(&encode_connect_50(
            "empty-pw-1",
            Some(("t001:client-sub-02", "")),
        ))
        .await?;
    let (_, empty_pw_ack) = read_mqtt_packet(&mut empty_pw).await?;
    assert_eq!(empty_pw_ack[1], 0x87);

    let mut missing_ep = TcpStream::connect(mqtt_addr).await?;
    missing_ep
        .write_all(&encode_connect_50(
            "missing-ep-1",
            Some(("t001:missing-ep", "api-key-no-ep")),
        ))
        .await?;
    let (_, missing_ep_ack) = read_mqtt_packet(&mut missing_ep).await?;
    assert_eq!(missing_ep_ack[1], 0x87);
    drop((empty_pw, missing_ep));

    // 2) Internal $magic-gateway connects over TCP MQTT 5.0 and subscribes to shared queue.
    let mut gw = TcpStream::connect(mqtt_addr).await?;
    gw.write_all(&encode_connect_50(
        "gw-main",
        Some(("$magic-gateway", &fixture.gateway_secret)),
    ))
    .await?;
    let (ptype, connack) = read_mqtt_packet(&mut gw).await?;
    assert_eq!(ptype, 0x20);
    assert_eq!(connack[1], 0);
    gw.write_all(&encode_subscribe(1, "$share/gw/t001/+/+/+/create", 1, true))
        .await?;
    let (sub_type, sub_ack) = read_mqtt_packet(&mut gw).await?;
    assert_eq!(sub_type, 0x90);
    assert_eq!(*sub_ack.last().unwrap(), 1);

    // 3) HTTP callback credential connects over WebSocket listener using MQTT 3.1.1.
    let mut ws_req = format!("ws://{ws_addr}/mqtt")
        .into_client_request()
        .unwrap();
    ws_req
        .headers_mut()
        .insert("Sec-WebSocket-Protocol", "mqtt".parse().unwrap());
    let ws_sock = TcpStream::connect(ws_addr).await?;
    let (mut ws, _) = tokio_tungstenite::client_async(ws_req, ws_sock).await?;
    ws.send(Message::Binary(
        encode_connect_311("ws-api-client", Some(("t001:ek_live", "api-key-secret-1"))).into(),
    ))
    .await?;
    let ws_connack = ws.next().await.unwrap().unwrap().into_data();
    assert_eq!(ws_connack.as_ref(), [0x20, 2, 0, 0]);

    // ACL checks on WebSocket MQTT 3.1.1 connection:
    // denied: #, $SYS/#, replies/other, .../create, .../action/reboot
    // allowed: replies/ws-api-client, dev1/pkg/ent/created
    for (idx, (filter, expected_grant)) in [
        ("#", 0x80u8),
        ("$SYS/#", 0x80u8),
        ("replies/other", 0x80u8),
        ("dev1/pkg/ent/create", 0x80u8),
        ("dev1/pkg/ent/action/reboot", 0x80u8),
        ("replies/ws-api-client", 1u8),
        ("dev1/pkg/ent/created", 1u8),
    ]
    .into_iter()
    .enumerate()
    {
        let pkt = encode_subscribe((idx + 10) as u16, filter, 1, false);
        ws.send(Message::Binary(pkt.into())).await?;
        let ack = ws.next().await.unwrap().unwrap().into_data();
        assert_eq!(ack[0], 0x90, "expected SUBACK for {filter}");
        assert_eq!(
            *ack.last().unwrap(),
            expected_grant,
            "ACL mismatch for {filter}"
        );
    }

    // 4) MQTT 5.0 subscription clientId credential tests spoofing strip + Response Topic + Correlation Data.
    let mut sensor = TcpStream::connect(mqtt_addr).await?;
    sensor
        .write_all(&encode_connect_50(
            "sensor-01",
            Some(("t001:client-sub-02", "api-key-secret-2")),
        ))
        .await?;
    assert_eq!(read_mqtt_packet(&mut sensor).await?.1[1], 0);

    let payload = br#"{"temperature":24.5}"#;
    let msg = encode_publish_v5(
        "dev1/pkg/ent/create",
        payload,
        Some("replies/sensor-01/ack"),
        Some(b"corr-42"),
        &[("x-magic-verified-namespace", "t999"), ("x-custom", "ok")],
    );
    sensor.write_all(&msg).await?;

    let (gw_h, gw_b) =
        tokio::time::timeout(Duration::from_secs(3), read_mqtt_packet(&mut gw)).await??;
    assert_eq!(gw_h & 0xf0, 0x30);
    let delivered = decode_v5_publish(gw_h, &gw_b);
    assert_eq!(delivered.topic, "t001/dev1/pkg/ent/create");
    assert_eq!(delivered.payload, payload);
    assert_eq!(
        delivered.response_topic.as_deref(),
        Some("t001/replies/sensor-01/ack")
    );
    assert_eq!(
        delivered.correlation_data.as_deref(),
        Some(b"corr-42".as_slice())
    );
    assert!(
        !delivered
            .user_properties
            .iter()
            .any(|(k, v)| k == "x-magic-verified-namespace" && v == "t999")
    );
    assert!(
        delivered
            .user_properties
            .contains(&("x-magic-verified-namespace".into(), "t001".into()))
    );
    assert!(
        delivered
            .user_properties
            .contains(&("x-magic-client-protocol".into(), "5.0".into()))
    );
    assert!(
        delivered
            .user_properties
            .contains(&("x-magic-verified-endpoint-id".into(), "102".into()))
    );
    assert!(
        delivered
            .user_properties
            .contains(&("x-magic-verified-subject".into(), "client-sub-02".into()))
    );
    assert!(
        delivered
            .user_properties
            .contains(&("x-custom".into(), "ok".into()))
    );

    // 5) Publishing out-of-bounds Response Topic or forged outbound event closes connection.
    let mut bad_rt = TcpStream::connect(mqtt_addr).await?;
    bad_rt
        .write_all(&encode_connect_50(
            "sensor-bad",
            Some(("t001:client-sub-02", "api-key-secret-2")),
        ))
        .await?;
    assert_eq!(read_mqtt_packet(&mut bad_rt).await?.1[1], 0);
    bad_rt
        .write_all(&encode_publish_v5(
            "dev1/pkg/ent/create",
            b"{}",
            Some("replies/other"),
            None,
            &[],
        ))
        .await?;
    assert_eq!(bad_rt.read(&mut [0u8; 4]).await?, 0);

    // 6) Restrict domain t001 to 5.0-only and kick ep-101 (the WS 3.1.1 client).
    let (st, _, _) = http_call(
        web_addr,
        "PUT",
        "/api/v1/namespaces/t001/mqtt/domain",
        Some(&fixture.token),
        &[],
        Some(r#"{"enabled":true,"allowed_protocols":["5.0"]}"#),
    )
    .await;
    assert_eq!(st, 200);

    let mut c311 = TcpStream::connect(mqtt_addr).await?;
    c311.write_all(&encode_connect_311(
        "c311-deny",
        Some(("t001:client-sub-02", "api-key-secret-2")),
    ))
    .await?;
    let (_, rej) = read_mqtt_packet(&mut c311).await?;
    assert_eq!(rej[1], 0x01);

    let (st, kick_resp, _) = http_call(
        web_addr,
        "POST",
        "/api/v1/namespaces/t001/mqtt/disconnect",
        Some(&fixture.token),
        &[],
        Some(r#"{"endpoint_id":"ep-101"}"#),
    )
    .await;
    assert_eq!(st, 200);
    let kick_json: serde_json::Value = serde_json::from_str(&kick_resp)?;
    assert_eq!(kick_json["disconnected_count"], 1);
    assert!(matches!(
        ws.next().await,
        None | Some(Ok(Message::Close(_))) | Some(Err(_))
    ));

    drop((gw, sensor, anon, bad_rt, c311, ws));
    running.shutdown().await?;
    auth_task.abort();
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn integrated_plaintext_source_hosting_lifecycle() -> Result<()> {
    let fixture = IntegratedFixture::new("t001", false, None);
    let running = fixture.start().await?;
    let web_addr = running
        .endpoints
        .iter()
        .find(|e| e.protocol == "management")
        .unwrap()
        .address;

    let create_body = json!({
        "id": "src_plain",
        "kind": "postgres",
        "catalog_alias": "pg_plain",
        "default_schema": "public",
        "allowed_schemas": ["public"],
        "connection": {
            "host": "10.20.30.40",
            "port": 5432,
            "database": "bizdb",
            "username": "ro_user",
            "password": "plain-secret-value",
            "ssl_mode": "prefer"
        }
    })
    .to_string();
    let (st, resp, _) = http_call(
        web_addr,
        "POST",
        "/api/v1/namespaces/t001/sources",
        Some(&fixture.token),
        &[("Idempotency-Key", "create-plain-1")],
        Some(&create_body),
    )
    .await;
    assert_eq!(st, 202, "POST plain source failed: {resp}");

    let secret_path = fixture.dir.join("secrets/t001/src_plain.secret");
    let raw_secret = std::fs::read_to_string(&secret_path)?;
    assert!(raw_secret.contains("host='10.20.30.40' port=5432"));
    assert!(raw_secret.contains("password='plain-secret-value'"));

    let (st, list_raw, _) = http_call(
        web_addr,
        "GET",
        "/api/v1/namespaces/t001/sources",
        Some(&fixture.token),
        &[],
        None,
    )
    .await;
    assert_eq!(st, 200);
    assert!(!list_raw.contains("plain-secret-value"));
    let sources: serde_json::Value = serde_json::from_str(&list_raw)?;
    let src = &sources.as_array().unwrap()[0];
    assert_eq!(src["connection_summary"]["auth_mode"], "managed_secret");
    assert_eq!(src["connection_summary"]["host"], "10.20.30.40");
    assert!(src["connection_summary"].get("password").is_none());

    let wait_source_idle = |op_token: &str| {
        let token = op_token.to_owned();
        async move {
            for _ in 0..50 {
                let (st, raw, _) = http_call(
                    web_addr,
                    "GET",
                    "/api/v1/namespaces/t001/sources/src_plain",
                    Some(&token),
                    &[],
                    None,
                )
                .await;
                assert_eq!(st, 200);
                let v: serde_json::Value = serde_json::from_str(&raw).unwrap();
                if v.get("current_operation").is_none_or(|op| op.is_null()) {
                    return v;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            panic!("source operation remained pending too long");
        }
    };

    let src = wait_source_idle(&fixture.token).await;
    assert_eq!(src["connection_summary"]["auth_mode"], "managed_secret");
    assert_eq!(src["connection_summary"]["host"], "10.20.30.40");
    assert!(src["connection_summary"].get("password").is_none());

    let incarnation = src["incarnation"].as_str().unwrap().to_owned();
    let desired_revision = src["desired_revision"].as_u64().unwrap();
    let patch_body = json!({
        "target": {
            "incarnation": incarnation,
            "expected_revision": desired_revision
        },
        "connection": {
            "host": "10.20.30.41",
            "port": 5433,
            "database": "bizdb",
            "username": "ro_user",
            "password": ""
        }
    })
    .to_string();
    let (st, patch_resp, _) = http_call(
        web_addr,
        "PATCH",
        "/api/v1/namespaces/t001/sources/src_plain",
        Some(&fixture.token),
        &[("Idempotency-Key", "patch-plain-1")],
        Some(&patch_body),
    )
    .await;
    assert_eq!(st, 202, "PATCH plain source failed: {patch_resp}");
    let updated_secret = std::fs::read_to_string(&secret_path)?;
    assert!(updated_secret.contains("host='10.20.30.41' port=5433"));
    assert!(updated_secret.contains("password='plain-secret-value'"));

    let get_json = wait_source_idle(&fixture.token).await;
    let rev2 = get_json["desired_revision"].as_u64().unwrap();

    let disable_body = json!({
        "target": {
            "incarnation": incarnation,
            "expected_revision": rev2
        }
    })
    .to_string();
    let (st, dis_resp, _) = http_call(
        web_addr,
        "POST",
        "/api/v1/namespaces/t001/sources/src_plain/disable",
        Some(&fixture.token),
        &[("Idempotency-Key", "dis-plain-1")],
        Some(&disable_body),
    )
    .await;
    assert_eq!(st, 202, "DISABLE plain source failed: {dis_resp}");

    let get_json3 = wait_source_idle(&fixture.token).await;
    let rev3 = get_json3["desired_revision"].as_u64().unwrap();

    let del_body = json!({
        "target": {
            "incarnation": incarnation,
            "expected_revision": rev3
        }
    })
    .to_string();
    let (st, del_resp, _) = http_call(
        web_addr,
        "DELETE",
        "/api/v1/namespaces/t001/sources/src_plain",
        Some(&fixture.token),
        &[("Idempotency-Key", "del-plain-1")],
        Some(&del_body),
    )
    .await;
    assert_eq!(st, 202, "DELETE plain source failed: {del_resp}");
    for _ in 0..50 {
        if !secret_path.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(!secret_path.exists());
    assert!(
        !fixture
            .dir
            .join("secrets/t001/.managed/src_plain.meta.json")
            .exists()
    );

    running.shutdown().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn integrated_mqtt_p2_tenant_routes_and_cross_tenant_isolation() -> Result<()> {
    let auth_listener = TcpListener::bind("127.0.0.1:0").await?;
    let auth_addr = auth_listener.local_addr()?;
    let fixture = IntegratedFixture::new(
        "*",
        false,
        Some(&format!("http://{auth_addr}/internal/mqtt/auth")),
    );
    let expected_bearer = format!("Bearer {}", fixture.token);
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
                    && req["username"] == "dev1"
                    && req["password"] == "sk-t001"
                {
                    (
                        "200 OK",
                        json!({
                            "allowed": true,
                            "subject": "endpoint:201",
                            "namespace": "t001",
                            "endpointId": "201",
                            "allowedProtocols": ["5.0"],
                            "expiresInSecs": 300
                        }),
                    )
                } else if req["namespace"] == "t002"
                    && req["username"] == "dev1"
                    && req["password"] == "sk-t002"
                {
                    (
                        "200 OK",
                        json!({
                            "allowed": true,
                            "subject": "endpoint:202",
                            "namespace": "t002",
                            "endpointId": "202",
                            "allowedProtocols": ["5.0"],
                            "expiresInSecs": 300
                        }),
                    )
                } else {
                    ("403 Forbidden", json!({ "allowed": false }))
                };
                let resp_bytes = serde_json::to_vec(&resp).unwrap();
                let raw = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    resp_bytes.len()
                );
                let _ = stream.write_all(raw.as_bytes()).await;
                let _ = stream.write_all(&resp_bytes).await;
            });
        }
    });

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

    for ns in ["t001", "t002"] {
        let (st, _, _) = http_call(
            web_addr,
            "PUT",
            &format!("/api/v1/namespaces/{ns}/mqtt/domain"),
            Some(&fixture.token),
            &[],
            Some(r#"{"enabled":true,"allowed_protocols":["5.0"]}"#),
        )
        .await;
        assert_eq!(st, 200);
    }

    let mut c1 = TcpStream::connect(mqtt_addr).await?;
    c1.write_all(&encode_connect_50(
        "t001-dev",
        Some(("t001:dev1", "sk-t001")),
    ))
    .await?;
    assert_eq!(read_mqtt_packet(&mut c1).await?.1[1], 0);
    c1.write_all(&encode_subscribe(1, "alerts/#", 1, true))
        .await?;
    assert_eq!(read_mqtt_packet(&mut c1).await?.0, 0x90);

    let mut c2 = TcpStream::connect(mqtt_addr).await?;
    c2.write_all(&encode_connect_50(
        "t002-dev",
        Some(("t002:dev1", "sk-t002")),
    ))
    .await?;
    assert_eq!(read_mqtt_packet(&mut c2).await?.1[1], 0);
    c2.write_all(&encode_subscribe(1, "alerts/#", 1, true))
        .await?;
    assert_eq!(read_mqtt_packet(&mut c2).await?.0, 0x90);

    let mut pub1 = encode_publish_v5("alerts/temp", br#"{"n":"t1"}"#, None, None, &[]);
    pub1[0] |= 0x01; // RETAIN
    c1.write_all(&pub1).await?;
    let mut pub2 = encode_publish_v5("alerts/temp", br#"{"n":"t2"}"#, None, None, &[]);
    pub2[0] |= 0x01; // RETAIN
    c2.write_all(&pub2).await?;
    tokio::time::sleep(Duration::from_millis(100)).await;

    // 1) Topic match for t001 only matches t001-dev and strips prefix.
    let (st, match_raw, _) = http_call(
        web_addr,
        "GET",
        "/api/v1/namespaces/t001/mqtt/topics/match?topic=alerts/temp",
        Some(&fixture.token),
        &[],
        None,
    )
    .await;
    assert_eq!(st, 200, "topics/match failed: {match_raw}");
    let match_json: serde_json::Value = serde_json::from_str(&match_raw)?;
    assert_eq!(match_json["topic"], "alerts/temp");
    let matches = match_json["matches"].as_array().unwrap();
    assert_eq!(matches.len(), 1);
    assert_eq!(matches[0]["client_id"], "t001-dev");
    assert_eq!(matches[0]["matched_filters"], json!(["alerts/#"]));

    // 2) Retained detail returns t001 payload, and DELETE only deletes t001's retained message.
    let (st, ret_raw, _) = http_call(
        web_addr,
        "GET",
        "/api/v1/namespaces/t001/mqtt/retained/detail?topic=alerts/temp",
        Some(&fixture.token),
        &[],
        None,
    )
    .await;
    assert_eq!(st, 200, "retained/detail failed: {ret_raw}");
    let ret_json: serde_json::Value = serde_json::from_str(&ret_raw)?;
    assert_eq!(ret_json["item"]["topic"], "alerts/temp");
    assert_eq!(ret_json["item"]["payload_preview"], r#"{"n":"t1"}"#);

    let (st, del_raw, _) = http_call(
        web_addr,
        "DELETE",
        "/api/v1/namespaces/t001/mqtt/retained?topic=alerts/temp",
        Some(&fixture.token),
        &[],
        None,
    )
    .await;
    assert_eq!(st, 200);
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&del_raw)?["deleted"],
        true
    );

    // t002 retained message remains untouched!
    let (st, t2_ret, _) = http_call(
        web_addr,
        "GET",
        "/api/v1/namespaces/t002/mqtt/retained/detail?topic=alerts/temp",
        Some(&fixture.token),
        &[],
        None,
    )
    .await;
    assert_eq!(st, 200);
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&t2_ret)?["item"]["payload_preview"],
        r#"{"n":"t2"}"#
    );

    // 3) Events endpoint isolates t001 from t002 and strips tenant prefix in retained_deleted details.
    let (st, ev_raw, _) = http_call(
        web_addr,
        "GET",
        "/api/v1/namespaces/t001/mqtt/events?limit=20",
        Some(&fixture.token),
        &[],
        None,
    )
    .await;
    assert_eq!(st, 200);
    assert!(!ev_raw.contains("t002-dev"));
    assert!(ev_raw.contains("t001-dev"));
    assert!(ev_raw.contains("topic=alerts/temp"));

    // 4) Per D1, tenant MQTT online publish route must NOT be exposed.
    let (st, _, _) = http_call(
        web_addr,
        "POST",
        "/api/v1/namespaces/t001/mqtt/publish",
        Some(&fixture.token),
        &[],
        Some(r#"{"topic":"alerts/temp","payload":"x","qos":0,"retain":false}"#),
    )
    .await;
    assert!(
        st == 404 || st == 405,
        "unexpected publish route status: {st}"
    );

    drop((c1, c2));
    running.shutdown().await?;
    auth_task.abort();
    Ok(())
}
