# magicDataHub Portable Deployment Package

This directory defines the portable `magic.deployment-package/v1` `.zip` assets for `magicDataHub`, matching `magicLicense` with orthogonal orchestration properties:

- `singleton: true` (locks canonical `instanceKey: "magicdatahub"`)
- `installationScope: "platform"` (restricted to `defaultNamespace`, cross-tenant Portal card projection)
- Zero `runtimeProvider` coupling and zero `runtimeReceipt` derived secrets
- Bidirectional CAS workload identity (`service-magicgateway` contract `magic.gateway/v1`, operation `mqtt-auth.execute`)
- Optional host TCP exposure via `pgwire-host-port` and `mqtt-host-port` (empty = internal-only)
- Optional paired PGWire TLS secrets (`secret-pgwire-tls-cert`, `secret-pgwire-tls-key`, grouped as `pgwire-tls` with `pem-cert`/`pem-key` format validation and write-only encrypted staging)
- Optional `fedengine-write-enabled` boolean parameter (defaults to `false` / read-only, bound to `FEDENGINE_WRITE_ENABLED`)
- Declarative install DSL (platform-injected `valueFrom` for `default-namespace`, `oauth-issuer`, and `cas-service-endpoint`, `install.sections`, and `allOrNone` / `tlsKeyPairMatch` / `uniqueValues` constraints)

## Package & Verify

```bash
# Build portable magicPlatform zip only (defaults VERSION from Cargo.toml)
OUT_DIR=/tmp/mdh-bundle bash scripts/package-magicplatform-bundle.sh
bash scripts/verify-magicplatform-bundle.sh /tmp/mdh-bundle/magicDataHub-0.3.8-magicplatform-bundle.zip

# Build full release bundle assets (zip, .zip.sha256, authorization-catalog, SHA256SUMS.txt)
OUT_DIR=dist bash scripts/package-release.sh
(cd dist && sha256sum -c SHA256SUMS.txt)
```

## GitHub Actions Delivery

- **CI source check (`.github/workflows/verify.yml`)**: packages and verifies the portable bundle assets on every push and pull request.
- **Image & Bundle Release (`.github/workflows/release-images.yml`)**:
  - For `push` to `master`, `push` to `v*` tags, or manual `workflow_dispatch` with `target` set to `all` or `core-only`, the `package-magicplatform-bundle` job resolves the pushed registry manifest digest (preferring Docker Hub `platform_images`, falling back to GHCR `datahub-server`, or placeholder zero digest on dry runs), packages the verified 9-entry `.zip`, and uploads workflow artifact `magicDataHub-<version>-magicplatform-bundle` (30-day retention).
  - Pushing a `v*` tag (or running `workflow_dispatch` with `publish_github_release=true` and a semver `version`) creates or updates the GitHub Release and attaches `magicDataHub-<version>-magicplatform-bundle.zip`, `.zip.sha256`, `authorization-catalog-<version>.json`, and `SHA256SUMS.txt`.

Verify downloaded assets before importing into `magicPlatform`:

```bash
sha256sum -c SHA256SUMS.txt
./scripts/verify-magicplatform-bundle.sh magicDataHub-<version>-magicplatform-bundle.zip
```
