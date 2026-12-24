#!/usr/bin/env bash
set -euo pipefail

BUNDLE_PATH="${1:-}"
if [[ -z "$BUNDLE_PATH" || ! -f "$BUNDLE_PATH" ]]; then
  echo "usage: $0 <path/to/magicDataHub-<version>-magicplatform-bundle.zip>" >&2
  exit 1
fi

BUNDLE_PATH="$BUNDLE_PATH" python3 - <<'PY'
import hashlib
import json
import os
import posixpath
import re
import stat
import struct
import sys
import zipfile
import zlib

bundle_path = os.environ["BUNDLE_PATH"]
hex64_re = re.compile(r"^[0-9a-f]{64}$")
digest_re = re.compile(r"^sha256:[0-9a-f]{64}$")
semver_re = re.compile(r"^(0|[1-9][0-9]{0,8})\.(0|[1-9][0-9]{0,8})\.(0|[1-9][0-9]{0,8})$")
ALLOWED_PATHS = {
    "assets/icon.png",
    "checksums.json",
    "deployment/app.json",
    "deployment/native-runtime.json",
    "orchestration.json",
    "package.json",
    "release/authorization-catalog.json",
    "release/image.json",
    "release/release.json",
}

def fail(msg):
    sys.stderr.write(f"bundle verify error: {msg}\n")
    sys.exit(1)

def check_path(name):
    if not name or "\x00" in name or "\\" in name or name.startswith("/"):
        fail(f"invalid archive path: {name!r}")
    norm = posixpath.normpath(name)
    if norm in (".", "..") or norm.startswith("../") or norm.startswith("/") or norm != name.rstrip("/"):
        fail(f"unsafe archive path: {name!r}")
    return norm

def decode_strict(raw, allowed, label):
    doc = json.loads(raw.decode("utf-8"))
    if not isinstance(doc, dict):
        fail(f"{label} must be JSON object")
    unknown = set(doc.keys()) - allowed
    if unknown:
        fail(f"{label} unknown fields: {sorted(unknown)}")
    return doc

def verify_png(raw):
    if not raw.startswith(b"\x89PNG\r\n\x1a\n") or len(raw) > 512 * 1024:
        fail("assets/icon.png invalid PNG signature or size")
    pos = 8
    idat = bytearray()
    ihdr = False
    iend = False
    while pos + 8 <= len(raw):
        length, ctype = struct.unpack(">I4s", raw[pos:pos + 8])
        pos += 8
        data = raw[pos:pos + length]
        crc = struct.unpack(">I", raw[pos + length:pos + length + 4])[0]
        if (zlib.crc32(ctype + data) & 0xFFFFFFFF) != crc:
            fail(f"assets/icon.png CRC mismatch in {ctype!r}")
        pos += length + 4
        if ctype == b"IHDR":
            ihdr = True
        elif ctype == b"IDAT":
            idat.extend(data)
        elif ctype == b"IEND":
            iend = True
            break
    if not (ihdr and idat and iend):
        fail("assets/icon.png missing PNG chunks")
    zlib.decompress(bytes(idat))

files = {}
with zipfile.ZipFile(bundle_path, mode="r") as zf:
    for info in zf.infolist():
        name = check_path(info.filename)
        if name in files or info.is_dir():
            fail(f"duplicate or directory entry: {name}")
        mode = info.external_attr >> 16
        if info.create_system != 3 or stat.S_IFMT(mode) not in (0, stat.S_IFREG):
            fail(f"entry {name} must be regular Unix file")
        if mode & (0o111 | stat.S_ISUID | stat.S_ISGID | stat.S_ISVTX):
            fail(f"entry {name} must not have execute/special bits")
        if info.file_size <= 0:
            fail(f"entry {name} is empty")
        files[name] = zf.read(info.filename)

if set(files.keys()) != ALLOWED_PATHS:
    fail(f"archive entries must match strict 9 entries, got {sorted(files.keys())}")

ck = decode_strict(files["checksums.json"], {"apiVersion", "files"}, "checksums.json")
if ck.get("apiVersion") != "magic.checksums/v1":
    fail("checksums apiVersion invalid")
ck_map = {item["path"]: (item["digest"], item["size"]) for item in ck["files"]}
for rel in sorted(ALLOWED_PATHS - {"checksums.json"}):
    actual = ("sha256:" + hashlib.sha256(files[rel]).hexdigest(), len(files[rel]))
    if ck_map.get(rel) != actual:
        fail(f"checksum mismatch for {rel}")

verify_png(files["assets/icon.png"])
pkg = decode_strict(files["package.json"], {"icon", "apiVersion", "applicationRef", "releaseVersion"}, "package.json")
app_ref = pkg.get("applicationRef")
if pkg.get("apiVersion") != "magic.deployment-package/v1" or app_ref != {"uuid": "4f8a2c1d9e7b4a50b6c3d2e1f0a98765", "name": "magicDataHub"}:
    fail("package.json identity invalid")
rel_ver = pkg.get("releaseVersion")
if not semver_re.match(str(rel_ver)):
    fail("package.json releaseVersion invalid")

img = decode_strict(files["release/image.json"], {"apiVersion", "reference", "tag", "digest", "manifestDigest"}, "release/image.json")
if img.get("apiVersion") != "magic.image/v1" or not digest_re.match(img.get("digest", "")):
    fail("image.json invalid")

cat_hex = hashlib.sha256(files["release/authorization-catalog.json"]).hexdigest()
rel = decode_strict(files["release/release.json"], {"apiVersion", "applicationRef", "version", "imageDigest", "authorizationCatalogDigest"}, "release/release.json")
if rel.get("apiVersion") != "magic.release/v1" or rel.get("imageDigest") != img["digest"] or rel.get("authorizationCatalogDigest") != cat_hex:
    fail("release.json digests invalid")

cat = decode_strict(files["release/authorization-catalog.json"], {"apiVersion", "entries"}, "release/authorization-catalog.json")
scopes = {b["scope"] for e in cat.get("entries") or [] for b in e.get("bindings") or [] if b.get("scope")}
if len(scopes) != 10:
    fail(f"expected 10 catalog scopes, got {len(scopes)}")

app_doc = decode_strict(
    files["deployment/app.json"],
    {"sourceApplicationRef", "apiVersion", "applicationRef", "releaseRef", "runtime"},
    "deployment/app.json",
)
if app_doc.get("apiVersion") != "magic.application/v1" or app_doc.get("applicationRef") != app_ref:
    fail("deployment/app.json apiVersion/applicationRef invalid")
if app_doc.get("releaseRef") != {"application": "magicDataHub", "version": rel_ver}:
    fail("deployment/app.json releaseRef mismatch")
rt = app_doc.get("runtime") or {}
if (rt.get("application") or {}).get("icon") != "assets/icon.png":
    fail("deployment/app.json runtime.application.icon must be 'assets/icon.png'")
listeners = {item.get("key"): item for item in (rt.get("listeners") or []) if isinstance(item, dict) and item.get("key")}
if (listeners.get("http") or {}).get("port") != 8080 or (listeners.get("mqtt-ws") or {}).get("port") != 8083:
    fail("deployment/app.json must declare http:8080 and mqtt-ws:8083 listeners")
dirs = rt.get("directories") or {}
if dirs != {"config": "/var/app/config", "data": "/var/app/data", "log": "/var/app/log", "temp": "/var/app/temp"}:
    fail(f"deployment/app.json directories invalid: {dirs!r}")
reserved_cfg = {
    "baseservice",
    "casservice",
    "fileservice",
    "image",
    "listeners",
    "applicationinfo",
    "deployment",
    "authorization",
    "runtimeconfiguration",
    "runtimedirectories",
    "runtime",
    "runtimeinstanceid",
    "runtimeinstanceincarnation",
}
sensitive_markers = ("secret", "password", "credential", "privatekey", "accesskey")
def check_cfg(obj, top=True):
    if isinstance(obj, dict):
        for k, v in obj.items():
            kl = k.strip().lower()
            if not kl:
                fail("empty configuration key")
            if top and (kl.startswith("runtime.") or kl in reserved_cfg):
                fail(f"deployment/app.json configuration contains installer-owned key: {k!r}")
            norm = kl.replace("_", "").replace("-", "").replace(".", "").replace(" ", "")
            if any(m in norm for m in sensitive_markers) or norm == "token" or norm.endswith("token") or norm.startswith("tokenfile"):
                fail(f"deployment/app.json configuration contains sensitive key: {k!r}")
            check_cfg(v, top=False)
    elif isinstance(obj, list):
        for item in obj:
            check_cfg(item, top=False)
check_cfg(rt.get("configuration") or {}, top=True)

nr = decode_strict(
    files["deployment/native-runtime.json"],
    {"apiVersion", "singleton", "installationScope", "applicationRef", "parameters", "install", "components", "volumes", "dependencies", "ingressTargets", "identityBindings"},
    "deployment/native-runtime.json",
)
if nr.get("apiVersion") != "magic.native-runtime/v1" or nr.get("applicationRef") != app_ref:
    fail("native-runtime.json identity invalid")
if nr.get("singleton") is not True or nr.get("installationScope") != "platform":
    fail("native-runtime.json must declare singleton: true and installationScope: 'platform'")
if nr.get("runtimeProvider") is not None:
    fail("native-runtime.json must not declare runtimeProvider")
comp = (nr.get("components") or [None])[0]
if not comp or comp.get("key") != "datahub" or comp.get("readOnly") is not True or comp.get("mountRuntimeConfig") is not False:
    fail("datahub component hardening invalid")
if comp.get("stopGracePeriodSeconds") != 60:
    fail(f"datahub component stopGracePeriodSeconds must be 60, got {comp.get('stopGracePeriodSeconds')!r}")
if comp.get("user") != "65532:65532":
    fail(f"datahub component user must be '65532:65532', got {comp.get('user')!r}")
if "ALL" not in (comp.get("capDrop") or []):
    fail("datahub component must declare capDrop including 'ALL'")
if comp.get("networkScope") != "bridge":
    fail(f"datahub component networkScope must be 'bridge', got {comp.get('networkScope')!r}")
expected_comp_image = {
    "apiVersion": img["apiVersion"],
    "reference": img["reference"],
    "tag": img["tag"],
    "digest": img["digest"],
}
if comp.get("image") != expected_comp_image:
    fail("datahub component image must match release/image.json")
ports = {p["key"]: p for p in comp.get("ports") or []}
if ports["pgwire"].get("hostPortParameterRef") != "pgwire-host-port" or ports["mqtt"].get("hostPortParameterRef") != "mqtt-host-port":
    fail("tcp ports must bind optional hostPortParameterRef")
params = nr.get("parameters") or {}
for hp in ("pgwire-host-port", "mqtt-host-port"):
    decl = params.get(hp) or {}
    if decl.get("type") != "string" or decl.get("required") is not False or decl.get("default") != "":
        fail(f"parameter {hp} must be optional empty-default string")
write_decl = params.get("fedengine-write-enabled") or {}
if write_decl.get("type") != "boolean" or write_decl.get("required") is not False or write_decl.get("default") != "false":
    fail(f"parameter 'fedengine-write-enabled' must be optional boolean defaulting to 'false', got {write_decl!r}")
comp_env = comp.get("environment") or {}
if comp_env.get("FEDENGINE_WRITE_ENABLED") != {"parameterRef": "fedengine-write-enabled"}:
    fail(f"component environment FEDENGINE_WRITE_ENABLED must reference 'fedengine-write-enabled', got {comp_env.get('FEDENGINE_WRITE_ENABLED')!r}")
for pkey, expected_source in (
    ("default-namespace", "platformContext.defaultNamespace"),
    ("oauth-issuer", "platformContext.oauthIssuer"),
    ("cas-service-endpoint", "platformContext.casServiceEndpoint"),
):
    decl = params.get(pkey) or {}
    if decl.get("valueFrom") != expected_source or "defaultFrom" in decl:
        fail(f"parameter {pkey!r} must declare valueFrom={expected_source!r} without defaultFrom, got {decl!r}")
deps = nr.get("dependencies") or {}
gw = deps.get("service-magicgateway") or {}
if gw.get("contract") != "magic.gateway/v1" or gw.get("operations") != ["mqtt-auth.execute"] or gw.get("required") is not True:
    fail("service-magicgateway dependency invalid")
for sk, expected_fmt in (
    ("secret-pgwire-tls-cert", "pem-cert"),
    ("secret-pgwire-tls-key", "pem-key"),
):
    sdecl = deps.get(sk) or {}
    if (
        sdecl.get("required") is not False
        or sdecl.get("group") != "pgwire-tls"
        or sdecl.get("format") != expected_fmt
        or sdecl.get("inputModes") != ["upload", "paste"]
    ):
        fail(f"{sk} DSL metadata invalid: {sdecl!r}")
install_meta = nr.get("install") or {}
constraint_rules = {c.get("rule") for c in (install_meta.get("constraints") or []) if isinstance(c, dict)}
if not {"allOrNone", "tlsKeyPairMatch", "uniqueValues"}.issubset(constraint_rules):
    fail(f"native-runtime.json install.constraints missing required rules: {sorted(constraint_rules)}")
section_fields = set()
for sec in install_meta.get("sections") or []:
    for field in sec.get("fields") or []:
        if field not in params:
            fail(f"install.sections references unknown parameter {field!r}")
        section_fields.add(field)
if "fedengine-write-enabled" not in section_fields:
    fail("install.sections must include 'fedengine-write-enabled'")
ing_targets = nr.get("ingressTargets") or []
if ing_targets != [
    {"listenerKey": "http", "componentRef": "datahub", "portRef": "http"},
    {"listenerKey": "mqtt-ws", "componentRef": "datahub", "portRef": "mqtt-ws"},
]:
    fail(f"ingressTargets must expose datahub http and mqtt-ws, got {ing_targets!r}")
id_bindings = nr.get("identityBindings") or []
if id_bindings != [
    {
        "key": "datahub-service",
        "runtimeBinding": "identity-datahub-service",
        "credentialRef": "identity-datahub-service",
        "consumers": ["datahub"],
    }
]:
    fail(f"identityBindings invalid: {id_bindings!r}")

orch = decode_strict(files["orchestration.json"], {"apiVersion", "applicationRef", "authorization", "ingresses", "services"}, "orchestration.json")
if orch.get("apiVersion") != "magic.deployment-orchestration/v1" or orch.get("applicationRef") != app_ref or orch.get("services") != []:
    fail("orchestration.json invalid")
auth = orch.get("authorization") or {}
if auth.get("namespaceKey") != "target" or auth.get("accounts") != [] or auth.get("profiles") != [] or auth.get("runtimeSecurityBindings") != []:
    fail("orchestration.json authorization accounts/profiles/bindings invalid")
if auth.get("initialAdminRoleRefs") != ["datahub-platform-admin"]:
    fail(f"orchestration.json initialAdminRoleRefs invalid: {auth.get('initialAdminRoleRefs')!r}")
ings = {i["key"]: i for i in orch.get("ingresses") or []}
if set(ings.keys()) != {"portal", "mqtt-ws"} or ings["portal"]["pathPrefix"] != "/datahub" or ings["mqtt-ws"]["pathPrefix"] != "/mqtt":
    fail("orchestration.json ingresses must be static /datahub and /mqtt")
for ik in ("portal", "mqtt-ws"):
    if ings[ik].get("hostnamePolicy") != "allTenants":
        fail(f"orchestration.json ingress {ik!r} must use hostnamePolicy=allTenants")
roles = {r["key"]: r for r in auth.get("roles") or []}
for rk in ("datahub-tenant-viewer", "datahub-tenant-operator", "datahub-platform-admin"):
    if rk not in roles:
        fail(f"missing role {rk}")
    refs = (roles[rk].get("privilegeSource") or {}).get("refs") or []
    unknown = sorted(set(refs) - scopes)
    if not refs or unknown:
        fail(f"orchestration.json role {rk!r} unknown scopes {unknown}")
svc_role = roles.get("identity-datahub-service") or {}
if svc_role.get("subjectKinds") != ["service"] or svc_role.get("humanAssignable") is not False:
    fail("orchestration.json service role identity-datahub-service invalid")
identities = {i.get("key"): i for i in auth.get("identities") or []}
if set(identities.keys()) != {"datahub-service", "datahub-web-spa"}:
    fail(f"orchestration.json identities unexpected keys: {sorted(identities.keys())}")
svc_id = identities["datahub-service"]
if (
    svc_id.get("kind") != "service"
    or svc_id.get("runtimeBinding") != id_bindings[0]["runtimeBinding"]
    or svc_id.get("credentialRef") != id_bindings[0]["credentialRef"]
):
    fail("orchestration.json service identity must match native-runtime.json identityBindings")
spa_id = identities["datahub-web-spa"]
spa_scopes = spa_id.get("scopeRefs") or []
if (
    spa_id.get("kind") != "browser"
    or spa_id.get("runtimeBinding") != "OAUTH_CLIENT_ID"
    or spa_id.get("credentialRef") != ""
    or spa_id.get("roleRefs") != []
    or spa_id.get("endpointRoleRefs") != []
    or spa_id.get("audiences") != ["api://magicdatahub"]
    or spa_id.get("redirectPaths") != ["/datahub/", "/datahub/manage/"]
    or "openid" not in spa_scopes
    or "magicdatahub.bridge.gateway.connect" in spa_scopes
):
    fail(f"orchestration.json browser identity datahub-web-spa invalid: {spa_id!r}")

print(
    f"Verified magicDataHub magic.deployment-package/v1 zip: version={rel_ver}, "
    f"entries={len(files)}, scopes={len(scopes)}, "
    f"image={img['reference']}:{img['tag']} ({img['digest']}), catalog={cat_hex}"
)
PY
