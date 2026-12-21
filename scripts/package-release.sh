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

mkdir -p "$OUT_DIR"

BUNDLE_NAME="magicDataHub-${VERSION}-magicplatform-bundle.zip"
BUNDLE_SHA_NAME="${BUNDLE_NAME}.sha256"
CATALOG_NAME="authorization-catalog-${VERSION}.json"

rm -f \
  "${OUT_DIR}/${BUNDLE_NAME}" \
  "${OUT_DIR}/${BUNDLE_SHA_NAME}" \
  "${OUT_DIR}/${CATALOG_NAME}" \
  "${OUT_DIR}/SHA256SUMS.txt"

VERSION="$VERSION" \
IMAGE_REF="$IMAGE_REF" \
IMAGE_TAG="$IMAGE_TAG" \
IMAGE_DIGEST="$IMAGE_DIGEST" \
OAUTH_ISSUER="$OAUTH_ISSUER" \
DEFAULT_NAMESPACE="$DEFAULT_NAMESPACE" \
CAS_SERVICE_ENDPOINT="$CAS_SERVICE_ENDPOINT" \
OUT_DIR="$OUT_DIR" \
./scripts/package-magicplatform-bundle.sh

ZIP_PATH="${OUT_DIR}/${BUNDLE_NAME}" \
CATALOG_OUT="${OUT_DIR}/${CATALOG_NAME}" \
python3 - <<'PY'
import os
import zipfile

zip_path = os.environ["ZIP_PATH"]
catalog_out = os.environ["CATALOG_OUT"]

with zipfile.ZipFile(zip_path, mode="r") as zf:
    data = zf.read("release/authorization-catalog.json")
with open(catalog_out, "wb") as fh:
    fh.write(data)
PY

(
  cd "$OUT_DIR"
  LC_ALL=C sha256sum \
    "$CATALOG_NAME" \
    "$BUNDLE_NAME" \
    > SHA256SUMS.txt
  sha256sum -c SHA256SUMS.txt
)

echo "Packaged release artifacts in ${OUT_DIR}/:"
ls -lh \
  "${OUT_DIR}/${CATALOG_NAME}" \
  "${OUT_DIR}/${BUNDLE_NAME}" \
  "${OUT_DIR}/${BUNDLE_SHA_NAME}" \
  "${OUT_DIR}/SHA256SUMS.txt"
