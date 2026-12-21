# magicDataHub Portable Deployment Package

This directory defines the portable `magic.deployment-package/v1` `.zip` assets for `magicDataHub`, matching `magicLicense` with orthogonal orchestration properties:

- `singleton: true` (locks canonical `instanceKey: "magicdatahub"`)
- `installationScope: "platform"` (restricted to `defaultNamespace`, cross-tenant Portal card projection)
- Zero `runtimeProvider` coupling and zero `runtimeReceipt` derived secrets
- Bidirectional CAS workload identity (`service-magicgateway` contract `magic.gateway/v1`, operation `mqtt-auth.execute`)
- Optional host TCP exposure via `pgwire-host-port` and `mqtt-host-port` (empty = internal-only)
- Optional paired PGWire TLS secrets (`secret-pgwire-tls-cert`, `secret-pgwire-tls-key`)

## Package & Verify

```bash
OUT_DIR=/tmp/mdh-bundle bash scripts/package-magicplatform-bundle.sh
bash scripts/verify-magicplatform-bundle.sh /tmp/mdh-bundle/magicDataHub-0.2.1-magicplatform-bundle.zip
```
