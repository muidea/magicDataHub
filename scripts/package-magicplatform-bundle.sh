#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT_DIR"

if [[ -z "${VERSION:-}" ]]; then
  RAW_INPUT_VERSION="$(python3 - <<'PY'
import pathlib, tomllib
cargo = tomllib.loads(pathlib.Path('Cargo.toml').read_text(encoding='utf-8'))
print(cargo['workspace']['package']['version'])
PY
)"
else
  RAW_INPUT_VERSION="$VERSION"
fi
VERSION="${RAW_INPUT_VERSION#v}"
if [[ ! "$VERSION" =~ ^(0|[1-9][0-9]{0,8})\.(0|[1-9][0-9]{0,8})\.(0|[1-9][0-9]{0,8})$ ]]; then
  echo "error: VERSION must be 3-segment numeric semver (for example 0.2.1), got: ${RAW_INPUT_VERSION}" >&2
  exit 1
fi

IMAGE_REF="${IMAGE_REF:-docker.io/muidea/magicdatahub}"
IMAGE_TAG="${IMAGE_TAG:-v${VERSION}}"
IMAGE_DIGEST="${IMAGE_DIGEST:-sha256:0000000000000000000000000000000000000000000000000000000000000000}"
OAUTH_ISSUER="${OAUTH_ISSUER:-}"
DEFAULT_NAMESPACE="${DEFAULT_NAMESPACE:-}"
CAS_SERVICE_ENDPOINT="${CAS_SERVICE_ENDPOINT:-}"
OUT_DIR="${OUT_DIR:-dist}"

STAGE_DIR="$(mktemp -d)"
trap 'rm -rf "$STAGE_DIR"' EXIT

BUNDLE_ROOT="${STAGE_DIR}/bundle"
mkdir -p "$OUT_DIR" "${BUNDLE_ROOT}/assets" "${BUNDLE_ROOT}/release" "${BUNDLE_ROOT}/deployment"

TEMPLATE_DIR="deploy/magicplatform/releases/magicDataHub/${VERSION}"
if [[ ! -d "$TEMPLATE_DIR" ]]; then
  TEMPLATE_DIR="$(find deploy/magicplatform/releases/magicDataHub -mindepth 1 -maxdepth 1 -type d | LC_ALL=C sort | tail -n 1)"
fi
if [[ -z "$TEMPLATE_DIR" || ! -f "${TEMPLATE_DIR}/release.json" || ! -f "${TEMPLATE_DIR}/image.json" || ! -f "${TEMPLATE_DIR}/authorization-catalog.json" ]]; then
  echo "error: unable to locate release manifest templates under deploy/magicplatform/releases/magicDataHub" >&2
  exit 1
fi

cp deploy/magicplatform/assets/icon.png "${BUNDLE_ROOT}/assets/icon.png"
cp "${TEMPLATE_DIR}/authorization-catalog.json" "${BUNDLE_ROOT}/release/authorization-catalog.json"
cp deploy/magicplatform/deployments/magicDataHub/app.json "${BUNDLE_ROOT}/deployment/app.json"
cp deploy/magicplatform/deployments/magicDataHub/native-runtime.json "${BUNDLE_ROOT}/deployment/native-runtime.json"
cp deploy/magicplatform/deployments/magicDataHub/orchestration.json "${BUNDLE_ROOT}/orchestration.json"

ZIP_OUT="${OUT_DIR}/magicDataHub-${VERSION}-magicplatform-bundle.zip"

BUNDLE_ROOT="$BUNDLE_ROOT" \
TEMPLATE_DIR="$TEMPLATE_DIR" \
REL_VERSION="$VERSION" \
IMAGE_REF="$IMAGE_REF" \
IMAGE_TAG="$IMAGE_TAG" \
IMAGE_DIGEST="$IMAGE_DIGEST" \
OAUTH_ISSUER="$OAUTH_ISSUER" \
DEFAULT_NAMESPACE="$DEFAULT_NAMESPACE" \
CAS_SERVICE_ENDPOINT="$CAS_SERVICE_ENDPOINT" \
ZIP_OUT="$ZIP_OUT" \
python3 - <<'PY'
import hashlib
import json
import os
import re
import sys
import zipfile

bundle_root = os.environ["BUNDLE_ROOT"]
template_dir = os.environ["TEMPLATE_DIR"]
version = os.environ["REL_VERSION"]
image_ref = os.environ["IMAGE_REF"].strip()
image_tag = os.environ["IMAGE_TAG"].strip()
image_digest = os.environ["IMAGE_DIGEST"].strip()
oauth_issuer = os.environ["OAUTH_ISSUER"].strip()
default_ns = os.environ["DEFAULT_NAMESPACE"].strip()
cas_endpoint = os.environ["CAS_SERVICE_ENDPOINT"].strip()
zip_out = os.environ["ZIP_OUT"]

if not re.match(r"^sha256:[0-9a-f]{64}$", image_digest):
    sys.stderr.write(f"error: invalid IMAGE_DIGEST: {image_digest!r}\n")
    sys.exit(1)

def sha256_bytes(data):
    return hashlib.sha256(data).hexdigest()

def write_json(rel_path, doc):
    full = os.path.join(bundle_root, rel_path)
    with open(full, "w", encoding="utf-8") as fh:
        json.dump(doc, fh, indent=2, ensure_ascii=False)
        fh.write("\n")

cat_path = os.path.join(bundle_root, "release/authorization-catalog.json")
with open(cat_path, "rb") as fh:
    cat_doc = json.loads(fh.read().decode("utf-8"))
write_json("release/authorization-catalog.json", cat_doc)
with open(cat_path, "rb") as fh:
    cat_raw_hex = sha256_bytes(fh.read())

with open(os.path.join(template_dir, "release.json"), "r", encoding="utf-8") as fh:
    rel_doc = json.load(fh)
rel_doc["version"] = version
rel_doc["imageDigest"] = image_digest
rel_doc["authorizationCatalogDigest"] = cat_raw_hex
write_json("release/release.json", rel_doc)

with open(os.path.join(template_dir, "image.json"), "r", encoding="utf-8") as fh:
    img_doc = json.load(fh)
img_doc["reference"] = image_ref
img_doc["tag"] = image_tag
img_doc["digest"] = image_digest
write_json("release/image.json", img_doc)

with open(os.path.join(bundle_root, "deployment/app.json"), "r", encoding="utf-8") as fh:
    app_doc = json.load(fh)
app_doc["releaseRef"]["application"] = rel_doc["applicationRef"]["name"]
app_doc["releaseRef"]["version"] = version
cfg = app_doc.setdefault("runtime", {}).setdefault("configuration", {})
if oauth_issuer:
    cfg.setdefault("oauth", {})["issuer"] = oauth_issuer
if default_ns:
    cfg.setdefault("default", {})["namespace"] = default_ns
write_json("deployment/app.json", app_doc)

with open(os.path.join(bundle_root, "deployment/native-runtime.json"), "r", encoding="utf-8") as fh:
    nr_doc = json.load(fh)
nr_params = nr_doc.get("parameters") or {}
if oauth_issuer and isinstance(nr_params.get("oauth-issuer"), dict):
    nr_params["oauth-issuer"]["default"] = oauth_issuer
if default_ns and isinstance(nr_params.get("default-namespace"), dict):
    nr_params["default-namespace"]["default"] = default_ns
if cas_endpoint and isinstance(nr_params.get("cas-service-endpoint"), dict):
    nr_params["cas-service-endpoint"]["default"] = cas_endpoint
for comp in nr_doc.get("components") or []:
    if comp.get("key") == "datahub":
        comp["image"]["reference"] = image_ref
        comp["image"]["tag"] = image_tag
        comp["image"]["digest"] = image_digest
write_json("deployment/native-runtime.json", nr_doc)

with open(os.path.join(bundle_root, "orchestration.json"), "r", encoding="utf-8") as fh:
    orch_doc = json.load(fh)
write_json("orchestration.json", orch_doc)

with open(os.path.join(bundle_root, "assets/icon.png"), "rb") as fh:
    icon_bytes = fh.read()
pkg_doc = {
    "icon": {
        "path": "assets/icon.png",
        "mediaType": "image/png",
        "digest": "sha256:" + sha256_bytes(icon_bytes),
    },
    "apiVersion": "magic.deployment-package/v1",
    "applicationRef": rel_doc["applicationRef"],
    "releaseVersion": version,
}
write_json("package.json", pkg_doc)

archive_paths = []
for dirpath, _, filenames in os.walk(bundle_root):
    for fn in filenames:
        rel = os.path.relpath(os.path.join(dirpath, fn), bundle_root).replace(os.sep, "/")
        if rel != "checksums.json":
            archive_paths.append(rel)
archive_paths.sort()

checksum_files = []
for rel in archive_paths:
    with open(os.path.join(bundle_root, rel), "rb") as fh:
        raw = fh.read()
    checksum_files.append({
        "path": rel,
        "digest": "sha256:" + sha256_bytes(raw),
        "size": len(raw),
    })
write_json("checksums.json", {"apiVersion": "magic.checksums/v1", "files": checksum_files})

all_paths = sorted(archive_paths + ["checksums.json"])
with zipfile.ZipFile(zip_out, mode="w", compression=zipfile.ZIP_DEFLATED) as zf:
    for rel in all_paths:
        with open(os.path.join(bundle_root, rel), "rb") as fh:
            data = fh.read()
        zi = zipfile.ZipInfo(filename=rel, date_time=(1980, 1, 1, 0, 0, 0))
        zi.create_system = 3
        zi.compress_type = zipfile.ZIP_DEFLATED
        zi.external_attr = 0o100600 << 16
        zf.writestr(zi, data)
PY

(
  cd "$OUT_DIR"
  LC_ALL=C sha256sum "magicDataHub-${VERSION}-magicplatform-bundle.zip" > "magicDataHub-${VERSION}-magicplatform-bundle.zip.sha256"
)

"$ROOT_DIR/scripts/verify-magicplatform-bundle.sh" "$ZIP_OUT"
