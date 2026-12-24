# 线上构建与发布运行手册

本文档记录 `magicDataHub` 的线上发行版本锁定基线，以及通过 [release-images.yml](../.github/workflows/release-images.yml) 在线编译并发布核心/按需插件 OCI 镜像至 `ghcr.io/muidea` 以及平台集成镜像至 Docker Hub（`docker.io/muidea/magicdatahub`）的标准流程。

## 1. 线上发行基线档案

### 当前 `master` / `v0.3.8` 锁定基线（平台 `oauth-issuer` 只读注入 + FQE 9.00.00.00 与 DuckDB v2.0.0 扩展刷新 + ELF 裁剪）

- **Workspace 版本**：`0.3.8`（[Cargo.toml](../Cargo.toml#L6)）
- **固定上游 Git revision**（见 [Cargo.toml](../Cargo.toml#L13-L16)）：
  - `modorch`：`https://github.com/muidea/modorch-rs` @ `972f10c47086325d27373c54c808192ca61a5e45`（`v0.0.4`）
  - `modorch-mqtt`：`https://github.com/muidea/modorch-mqtt` @ `0f563c062541493fc20ed5e60ee419b46893b7f5`（`v0.1.1`）
  - `modorch-fedengine`：`https://github.com/muidea/modorch-fedengine` @ `3a596430141749466dabcecdb5f9c67ae85f3f3b`（`v0.1.1`）
- **已锁定的 6 个定制 DuckDB v2.0.0 扩展**（见 [sources.json](../scripts/acceptance/sources.json)）：`postgres`（`v2.0.0-3874027e8e`）、`mysql`（`v2.0.0-43f45ad861`）、`oracle`（`v2.0.0-cd1a05e4c3`）、`sqlserver`（`v2.0.0-feb9178ec9`）、`odbc_catalog`（`v2.0.0-2547345647`）、`pg_adapter`（`v2.0.0-bf79ed209e`）。
- **主要交付内容**：`native-runtime.json` 中 `oauth-issuer` 由 `defaultFrom` 收口为平台权威只读注入 `valueFrom: "platformContext.oauthIssuer"` 并通过 `verify-magicplatform-bundle.sh` 锁死断言；吸收 FQE 9.00.00.00 更新（`modorch-fedengine` 升级至 `3a596430`）、全量刷新 6 个定制 DuckDB v2.0.0 扩展、新增 `scripts/strip-elf-artifacts.py` 与 vendor driver 裁剪优化镜像体积；`Plan::load_with_platform` 接入 `FedEngineConfig::apply_write_enabled_env()`（默认只读，支持 `FEDENGINE_WRITE_ENABLED`/`FQE_WRITE_ENABLED` 覆盖）并在 Compose 与 `native-runtime.json` 透出默认关闭的可选开关 `fedengine-write-enabled`；修复扩展发布模板 `debug-symbols.tar.gz` 重复归档问题（非递归且确定性 `mtime=0`）；同步刷新 `magicDataHub-0.3.8-magicplatform-bundle.zip`。

### 已发布的 `v0.3.7` 基线（MQTT 指标修复 + `--magic-*` 嵌入态融合 + 移除独立打开提示）

- **Workspace 版本**：`0.3.7`
- **固定上游 Git revision**（见 [Cargo.toml](../Cargo.toml#L13-L16)）：
  - `modorch`：`https://github.com/muidea/modorch-rs` @ `972f10c47086325d27373c54c808192ca61a5e45`（`v0.0.4`）
  - `modorch-mqtt`：`https://github.com/muidea/modorch-mqtt` @ `0f563c062541493fc20ed5e60ee419b46893b7f5`（`v0.1.1`）
  - `modorch-fedengine`：`https://github.com/muidea/modorch-fedengine` @ `698f42c1f47c32e3088dc5ec9463e20d8a306413`（`v0.1.1`）
- **主要交付内容**：后端 `/stats` 与 `/namespaces/{ns}/mqtt/stats` 透出 `memory_budget_bytes`；前端修复 `mqtt.js` 的 `inflight` 空白、`0 B / NaN MiB`、后台 3s 轮询 `normalizeStats()` 遗漏并将总览精简为 8 格（含租户 `domain` 启停与协议徽标）；`datahub-web` 对齐 `--magic-*` Design Token、嵌入态隐藏冗余品牌/底栏/页脚/根面包屑前缀并将侧栏改造为 `216px` 圆角白卡、弱化嵌入态面包屑并移除 SSO 失败文案中的「新标签独立打开」提示；中文化 `orchestration.json` 描述并同步刷新 `magicDataHub-0.3.7-magicplatform-bundle.zip`。

### 已发布的 `v0.3.6` 基线（CAS JWT `namespace_scope` 数组兼容 + SSO 401 循环熔断）

- **Workspace 版本**：`0.3.6`
- **固定上游 Git revision**（见 [Cargo.toml](../Cargo.toml#L13-L16)）：
  - `modorch`：`https://github.com/muidea/modorch-rs` @ `972f10c47086325d27373c54c808192ca61a5e45`（`v0.0.4`）
  - `modorch-mqtt`：`https://github.com/muidea/modorch-mqtt` @ `0f563c062541493fc20ed5e60ee419b46893b7f5`（`v0.1.1`）
  - `modorch-fedengine`：`https://github.com/muidea/modorch-fedengine` @ `698f42c1f47c32e3088dc5ec9463e20d8a306413`（`v0.1.1`）
- **主要交付内容**：修复 `cas_auth.rs` 兼容 CAS JWT `namespace_scope: Option<StringOrVec>` 数组格式并从 `sub: "account:<id>"` 推导 `account_id`，`datahub-web` 区分 `503`/`401` 鉴权错误且日志脱敏，`shell.js` 仅在 `/auth/me` 200 后清零重试计数以阻断 SSO 401 重定向死循环；同步刷新 `magicDataHub-0.3.6-magicplatform-bundle.zip`。

### 已发布的 `v0.3.5` 基线（原生应用响应式布局 + 短视口弹窗 + `scrollTop` 复位）

- **Workspace 版本**：`0.3.5`
- **固定上游 Git revision**（见 [Cargo.toml](../Cargo.toml#L13-L16)）：
  - `modorch`：`https://github.com/muidea/modorch-rs` @ `972f10c47086325d27373c54c808192ca61a5e45`（`v0.0.4`）
  - `modorch-mqtt`：`https://github.com/muidea/modorch-mqtt` @ `0f563c062541493fc20ed5e60ee419b46893b7f5`（`v0.1.1`）
  - `modorch-fedengine`：`https://github.com/muidea/modorch-fedengine` @ `698f42c1f47c32e3088dc5ec9463e20d8a306413`（`v0.1.1`）
- **主要交付内容**：完善原生应用 `datahub-web` 静态页响应式布局（`min-width: 0`、`1120px`/`720px`/`480px` 渐进断点、`100dvh`、`dialog[open]` flex-column 布局、`scrollbar-gutter: stable` 及 `MutationObserver` 自动复位 `scrollTop`）；同步刷新 `magicDataHub-0.3.5-magicplatform-bundle.zip`。

### 已发布的 `v0.3.4` 基线（OIDC 必填 `nonce` + `id_token` 校验 + 有界静默 SSO 重试）

- **Workspace 版本**：`0.3.4`
- **固定上游 Git revision**（见 [Cargo.toml](../Cargo.toml#L13-L16)）：
  - `modorch`：`https://github.com/muidea/modorch-rs` @ `972f10c47086325d27373c54c808192ca61a5e45`（`v0.0.4`）
  - `modorch-mqtt`：`https://github.com/muidea/modorch-mqtt` @ `0f563c062541493fc20ed5e60ee419b46893b7f5`（`v0.1.1`）
  - `modorch-fedengine`：`https://github.com/muidea/modorch-fedengine` @ `698f42c1f47c32e3088dc5ec9463e20d8a306413`（`v0.1.1`）
- **主要交付内容**：修复浏览器 SSO `/oauth/authorize` 缺失 `magicCas` 必填 `nonce` 参数导致的 `400 nonce is required`，补齐零依赖 `id_token` `nonce` 校验与 `access_denied` 中文提示，并将 `SSO_RETRY_FLAG_KEY` 替换为 15s 有界重试窗口（消除同标签跳 `/login/` 返回后跳过 `prompt=none` 的重定向循环）；同步刷新 `magicDataHub-0.3.4-magicplatform-bundle.zip`。

### 已发布的 `v0.3.3` 基线（Portal/Workbench 同源嵌入 + OAuth2 PKCE SSO + 全租户路由）

- **Workspace 版本**：`0.3.3`
- **固定上游 Git revision**（见 [Cargo.toml](../Cargo.toml#L13-L16)）：
  - `modorch`：`https://github.com/muidea/modorch-rs` @ `972f10c47086325d27373c54c808192ca61a5e45`（`v0.0.4`）
  - `modorch-mqtt`：`https://github.com/muidea/modorch-mqtt` @ `0f563c062541493fc20ed5e60ee419b46893b7f5`（`v0.1.1`）
  - `modorch-fedengine`：`https://github.com/muidea/modorch-fedengine` @ `698f42c1f47c32e3088dc5ec9463e20d8a306413`（`v0.1.1`）
- **主要交付内容**：启用 `datahub-web-spa` 浏览器 PKCE SSO 与 `/datahub/api/v1/capabilities` 端点；`datahub-web` 静态响应切换为 `frame-ancestors 'self'` + `X-Frame-Options: SAMEORIGIN` 并对 API/令牌请求使用 `credentials: "omit"`；PKCE 回调往返保留 `?embedded=1` 与 `?namespace=` 提示；`orchestration.json` 启用 `allTenants` ingress 与 `initialAdminRoleRefs: ["datahub-platform-admin"]`；全部文档路径改为可移植相对路径，同步刷新 `magicDataHub-0.3.3-magicplatform-bundle.zip`。

### 已发布的 `v0.3.2` 基线（原生应用无托管库声明 + 集成容器 MQTT 启动修复 + CI 镜像 Tag 规范化）

- **Workspace 版本**：`0.3.2`
- **固定上游 Git revision**（见 [Cargo.toml](../Cargo.toml#L13-L16)）：
  - `modorch`：`https://github.com/muidea/modorch-rs` @ `972f10c47086325d27373c54c808192ca61a5e45`（`v0.0.4`）
  - `modorch-mqtt`：`https://github.com/muidea/modorch-mqtt` @ `0f563c062541493fc20ed5e60ee419b46893b7f5`（`v0.1.1`）
  - `modorch-fedengine`：`https://github.com/muidea/modorch-fedengine` @ `698f42c1f47c32e3088dc5ec9463e20d8a306413`（`v0.1.1`）
- **主要交付内容**：`app.json` 明确声明 `"storageRequired": false`（对齐原生应用无托管业务库契约）；修复 `config/container/integrated/mqtt.toml` 缺失 `allow_public_listener_without_tls = true` 导致的集成容器启动失败并补充 `datahub-mqtt` 单测与 `integrated_mode` 集成回归测试；`release-images.yml` 手动 `workflow_dispatch` 语义化版本统一规范为 `v` 前缀标签，同步刷新 `magicDataHub-0.3.2-magicplatform-bundle.zip`；补齐 CI/发布加固（`docker push` 指数退避重试、`master`/`v*` 发布串行并发组、`verify-images.py` 镜像内置 `integrated/host.toml` 冒烟门禁、`verify.yml` 前端零内联 CSP/Node 校验与 `master` 纯文档提交跳过构建）。

### 已发布的 `v0.3.1` 基线（声明式安装 DSL + 统一向导适配 + 顶层校验入口）

- **Workspace 版本**：`0.3.1`
- **固定上游 Git revision**（见 [Cargo.toml](../Cargo.toml#L13-L16)）：
  - `modorch`：`https://github.com/muidea/modorch-rs` @ `972f10c47086325d27373c54c808192ca61a5e45`（`v0.0.4`）
  - `modorch-mqtt`：`https://github.com/muidea/modorch-mqtt` @ `0f563c062541493fc20ed5e60ee419b46893b7f5`（`v0.1.1`）
  - `modorch-fedengine`：`https://github.com/muidea/modorch-fedengine` @ `698f42c1f47c32e3088dc5ec9463e20d8a306413`（`v0.1.1`）
- **主要交付内容**：原生包 `native-runtime.json` 补齐 `valueFrom`/`defaultFrom` 平台上下文注入、`pgwire-tls` 证书对分组与 `pem-cert`/`pem-key` 校验、`install.sections` 分组布局及 `allOrNone`/`tlsKeyPairMatch`/`uniqueValues` 约束；补齐顶层 `Makefile` 与 `crates/datahub-web/web` 零内联 CSP/语法测试（替换 `form.onsubmit`），同步刷新 `magicDataHub-0.3.1-magicplatform-bundle.zip`。

### 已发布的 `v0.3.0` 基线（路线 B 可移植单例原生包 + Actions `.zip` 发布）

- **Workspace 版本**：`0.3.0`
- **固定上游 Git revision**（见 [Cargo.toml](../Cargo.toml#L13-L16)）：
  - `modorch`：`https://github.com/muidea/modorch-rs` @ `972f10c47086325d27373c54c808192ca61a5e45`（`v0.0.4`）
  - `modorch-mqtt`：`https://github.com/muidea/modorch-mqtt` @ `0f563c062541493fc20ed5e60ee419b46893b7f5`（`v0.1.1`）
  - `modorch-fedengine`：`https://github.com/muidea/modorch-fedengine` @ `698f42c1f47c32e3088dc5ec9463e20d8a306413`（`v0.1.1`）
- **主要交付内容**：路线 B 彻底去内置化可移植单例原生应用包（`singleton: true` + `installationScope: "platform"`）、CAS RS256 JWKS 鉴权与独立 `/datahub` SPA、移除退役 `dataIntegration` 发布标签并统一 `60s` 优雅停机、集成 `pg_adapter v2.0.0`（[sources.json](../scripts/acceptance/sources.json)），并通过 GitHub Actions `package-magicplatform-bundle` 任务自动产出并挂载 `magicDataHub-0.3.0-magicplatform-bundle.zip` 至 Actions Artifact 与 GitHub Release。

### 已发布的 `v0.2.1` 基线（全栈升级 `modorch v0.0.4` / `modorch-mqtt v0.1.1` / `modorch-fedengine v0.1.1`）

- **Workspace 版本**：`0.2.1`
- **固定上游 Git revision**（见 [Cargo.toml](../Cargo.toml#L13-L16)）：
  - `modorch`：`https://github.com/muidea/modorch-rs` @ `972f10c47086325d27373c54c808192ca61a5e45`（`v0.0.4`）
  - `modorch-mqtt`：`https://github.com/muidea/modorch-mqtt` @ `0f563c062541493fc20ed5e60ee419b46893b7f5`（`v0.1.1`）
  - `modorch-fedengine`：`https://github.com/muidea/modorch-fedengine` @ `2ebfd9aa083b0f34a4c3795b4c890d0fc5c160e8`（`v0.1.1`）
- **平台集成镜像别名**：推送 `master` 分支或发布 `v*` 标签时，流水线会自动通过 `--platform-repo docker.io/${DOCKER_USERNAME}/magicdatahub` 将已验证的 `datahub-server`（携带 `io.platform.application=magicDataHub`、`io.platform.role=service` 标签）同步发布为 `docker.io/muidea/magicdatahub:<tag>`；本地开发亦可通过 `scripts/build-images.py --service datahub-server --platform-tag docker.io/muidea/magicdatahub:<tag>` 生成供 `magicPlatform` 使用的可移植单例原生应用包镜像。
- **定制 DuckDB v2.0.0 扩展**：沿用下方 `v0.2.0` 锁定版本（无变更）。

### `v0.2.0` 锁定基线（9-DB DDL/DML 补齐与跨库时间/会话时区统一）

- **固定上游 Git revision**（见 [Cargo.toml](../Cargo.toml#L13-L16)）：
  - `modorch`：`https://github.com/muidea/modorch-rs` @ `336ba20196044e1b81fb2ca297a18b5e258a5800`
  - `modorch-mqtt`：`https://github.com/muidea/modorch-mqtt` @ `ebc502edb12324f563bc06c4bee20c297f84fb0d`
  - `modorch-fedengine`：`https://github.com/muidea/modorch-fedengine` @ `e924bb966e8013aa7b69c8270733e23149b0960d`
- **已锁定的 5 个定制 DuckDB v2.0.0 扩展**（全部公开于 GitHub Releases 并锁定于 [sources.json](../scripts/acceptance/sources.json)）：
  - `postgres`（`muidea/duckdb-postgres`）：`v2.0.0-b0e0dca61e`
  - `mysql`（`muidea/duckdb-mysql`）：`v2.0.0-eb4f93233f`
  - `oracle`（`muidea/oracle_scanner`）：`v2.0.0-8d68b62aad`
  - `sqlserver`（`muidea/sqlserver_scanner`）：`v2.0.0-0be5f0416c`
  - `odbc_catalog`（`muidea/odbc_catalog_scanner`）：`v2.0.0-d7b5e18e55`

### 已发布的 `v0.1.0` 历史基线

- **发行标签与流水线**：Git 标签 `v0.1.0`（commit `f81742ea20bbaa5afa8eb427f86ed2b57de9dbe7`）已由 GitHub Actions `Release Core and Plugin Images`（Run `45567971698`）全绿完成，通过 `MDH-IDENTITY-001`、`MDH-IMAGES-001` 与 `MDH-PLUGINS-001` 全部在线门禁。
- **已公开推送的 `ghcr.io/muidea` 镜像**（均带 `:v0.1.0` 与 `:latest` 标签）：
  - 核心服务镜像：`ghcr.io/muidea/mqtt-server`、`ghcr.io/muidea/fedengine-server`、`ghcr.io/muidea/datahub-server`
  - 按需插件 Init Container 镜像：`ghcr.io/muidea/datahub-plugin-sqlserver`、`ghcr.io/muidea/datahub-plugin-oracle`、`ghcr.io/muidea/datahub-plugin-db2`、`ghcr.io/muidea/datahub-plugin-hana`、`ghcr.io/muidea/datahub-plugin-dameng`
- **固定上游 Git revision**（见 [Cargo.toml](../Cargo.toml#L13-L16)）：
  - `modorch`：`https://github.com/muidea/modorch-rs` @ `336ba20196044e1b81fb2ca297a18b5e258a5800`
  - `modorch-mqtt`：`https://github.com/muidea/modorch-mqtt` @ `ebc502edb12324f563bc06c4bee20c297f84fb0d`
  - `modorch-fedengine`：`https://github.com/muidea/modorch-fedengine` @ `f858bb5a77d90231499823ca543f623489e725a5`
- **已锁定的 5 个定制 DuckDB v2.0.0 扩展**（全部公开于 GitHub Releases 并锁定于 [sources.json](../scripts/acceptance/sources.json)）：
  - `postgres`（`muidea/duckdb-postgres`）：`v2.0.0-919558cd4a`
  - `mysql`（`muidea/duckdb-mysql`）：`v2.0.0-ac9da98f9a`
  - `oracle`（`muidea/oracle_scanner`）：`v2.0.0-c03164082e`
  - `sqlserver`（`muidea/sqlserver_scanner`）：`v2.0.0-897d4bc005`
  - `odbc_catalog`（`muidea/odbc_catalog_scanner`）：`v2.0.0-b0ca053cf1`

## 2. 后续版本（`vX.Y.Z`）标准发版流程

1. **如升级定制 DuckDB 扩展**：按[定制扩展发布指南](extension-release.md)在目标扩展仓库的 `2.0.0` 分支推送 `v2.0.0-<rev>` 标签，发布完成后在本仓库更新并校验锁定文件：
   ```sh
   python3 scripts/update-extension-lock.py --ext <key> --tag v2.0.0-<rev>
   python3 scripts/prepare-extensions.py --fetch-releases --dest /tmp/verify-fetch-ext
   ```
2. **如升级上游业务库 / 框架**：先将对应仓库真实提交推送至 `origin/master`，更新 [Cargo.toml](../Cargo.toml#L13-L16) 固定 `rev`，随后刷新锁文件、更新源码身份指纹并运行全量门禁：
   ```sh
   cargo update -p modorch -p modorch-mqtt -p modorch-fedengine
   python3 scripts/verify-dependency-identity.py --write-identity
   ./scripts/check.sh
   ```
3. **仓库 Secrets 与触发模式**：
   - 发布至 Docker Hub 需要在 GitHub 仓库或组织 Secrets 中配置与 `magicRunner` / `magicBase` / `magicCas` / `magicFile` / `magicWebPortal` 一致的 `DOCKER_USERNAME` 与 `DOCKER_PASSWORD`；推送至 `ghcr.io/muidea` 使用工作流内置 `GITHUB_TOKEN`。
   - **自动开发主干构建（`push` 至 `master`）**：自动以 `target=core-only`、`version=master`、`profile=release` 构建并验证 3 个核心镜像，门禁全绿后发布 `ghcr.io/muidea/{mqtt-server,fedengine-server,datahub-server}:master` 及 `docker.io/muidea/magicdatahub:master`（不覆盖 `:latest`），并由 `package-magicplatform-bundle` 任务打包携带已推送镜像 manifest digest 的 `magicDataHub-<version>-magicplatform-bundle` Actions Artifact（保留 30 天）。
4. **预演验证并推送正式发行标签**：
   - 将审核后的改动提交并推送至 `origin master`；
   - 如需先预演不推送，或在手动触发时限定目标仓库，可在 GitHub Actions 手动运行 `Release Core and Plugin Images`（`workflow_dispatch`）：
     - 预演验证：`target=all`，`profile=release`，`push=false`（若商业 ODBC 驱动需由默认固定基础镜像替换为独立厂商源，可在仓库 Variables 设置 `MDH_<VENDOR>_ODBC_URL` 与 `MDH_<VENDOR>_ODBC_SHA256`）；若仅需生成并上传原生应用 zip Artifact（不创建 Release），保持 `publish_github_release=false`；若需在手动触发时同步创建/更新 GitHub Release 并挂载 zip 资产，需传入 semver `version` 并勾选 `publish_github_release=true`（仅支持 `target=all` 或 `core-only`）；
     - 仅发布或补推单个仓库时可通过 `registry` 选择 `both` / `dockerhub` / `ghcr`（`dockerhub` 目标需包含核心镜像构建，即 `target` 为 `all` 或 `core-only`，对应脚本参数 `--platform-repo docker.io/<ns>/magicdatahub --push-platform`）；
   - 验证无误后推送新发行标签同时发布至 `ghcr.io/muidea`、Docker Hub 与 GitHub Releases：
     ```sh
     git tag vX.Y.Z
     git push origin vX.Y.Z
     ```
     流水线会自动构筑并验证全部 3 个核心镜像与 5 个插件镜像，全部门禁通过后推送 `ghcr.io/muidea/*:{vX.Y.Z,latest}` 以及 `docker.io/muidea/magicdatahub:{vX.Y.Z,latest}`（预发布标签如 `vX.Y.Z-rc.1` 不打 `:latest`），并自动创建/更新对应 GitHub Release，挂载 `magicDataHub-X.Y.Z-magicplatform-bundle.zip`、`.zip.sha256`、`authorization-catalog-X.Y.Z.json` 与 `SHA256SUMS.txt`（同时上传 Actions Artifact）。下载后可执行 `sha256sum -c SHA256SUMS.txt` 与 `./scripts/verify-magicplatform-bundle.sh magicDataHub-X.Y.Z-magicplatform-bundle.zip` 核验完整性。

## 3. 本地开发实例迁移说明

当前运行于 `var/deployment` 的开发实例保留原有端口、数据卷与 `mdh-clean/*:dev` 镜像，不会在未确认的情况下被脚本修改。如需切换为模块化 bridge 容器形态，可先按停机手册优雅排空后使用 [deploy/docker-compose.yml](../deploy/docker-compose.yml) 启动。
