const manageBase = new URL('./', import.meta.url).pathname;
const appBase = manageBase.endsWith('/manage/')
  ? manageBase.slice(0, -'manage/'.length)
  : manageBase;
const apiBase = `${appBase}api/v1`;
const hasWindow = typeof window !== 'undefined';
const hasDocument = typeof document !== 'undefined';
if (hasWindow) {
  window.__MDH_BASE_PATH = appBase;
  window.__MDH_MANAGE_BASE = manageBase;
  window.__MDH_API_BASE = apiBase;
}

const $ = (selector, root = document) => root.querySelector(selector);

function el(tag, attrs = {}, ...children) {
  const node = document.createElement(tag);
  for (const [key, value] of Object.entries(attrs)) {
    if (key.startsWith('on')) node.addEventListener(key.slice(2).toLowerCase(), value);
    else if (key === 'class') node.className = value;
    else if (key === 'checked' || key === 'disabled' || key === 'hidden') node[key] = Boolean(value);
    else if (value !== null && value !== undefined) node.setAttribute(key, value);
  }
  for (const child of children.flat(Infinity)) {
    if (child !== null && child !== undefined) {
      node.append(child instanceof Node ? child : document.createTextNode(String(child)));
    }
  }
  return node;
}

function replace(node, ...children) {
  node.replaceChildren(...children.flat(Infinity).filter(c => c !== null && c !== undefined));
}

function toast(message, error = false) {
  const node = $('#toast');
  node.textContent = message;
  node.className = error ? 'error' : '';
  node.hidden = false;
  clearTimeout(toast.timer);
  toast.timer = setTimeout(() => { node.hidden = true; }, 6500);
}

const TOKEN_KEY = 'mdh.web.token';
const NS_KEY = 'mdh.web.namespace';
const PKCE_TX_KEY = 'mdh.oauth.pkceTx';
const SSO_RETRY_FLAG_KEY = 'mdh.oauth.silentAttempted';
const SSO_RETRY_WINDOW_MS = 15000;
let memoryToken = '';

function readSessionKey(key) {
  try { return sessionStorage.getItem(key) ?? ''; } catch { return ''; }
}
function writeSessionKey(key, value) {
  try {
    if (value) sessionStorage.setItem(key, value);
    else sessionStorage.removeItem(key);
  } catch { /* ignore storage failure */ }
}
function getToken() {
  return memoryToken || readSessionKey(TOKEN_KEY);
}
function saveToken(token) {
  const clean = (token || '').trim();
  memoryToken = clean;
  writeSessionKey(TOKEN_KEY, clean);
}
function getSelectedNamespace(fallback = '') {
  return readSessionKey(NS_KEY) || fallback;
}
function setSelectedNamespace(ns) {
  writeSessionKey(NS_KEY, ns);
  if (hasWindow) window.__MDH_ACTIVE_NAMESPACE = ns;
}
function isEmbeddedMode(search) {
  if (search !== undefined) {
    try { return new URLSearchParams(search).get('embedded') === '1'; } catch { return false; }
  }
  if (!hasWindow) return false;
  try {
    if (new URLSearchParams(window.location.search).get('embedded') === '1') return true;
  } catch { /* ignore malformed query */ }
  try {
    return window.self !== window.top;
  } catch {
    return true;
  }
}
export function buildCallbackCleanURL(currentHref, tx = null) {
  const cleanUrl = new URL(currentHref);
  ['code', 'state', 'error', 'error_description'].forEach(k => cleanUrl.searchParams.delete(k));
  if (tx?.embedded) {
    cleanUrl.searchParams.set('embedded', '1');
  }
  const nsHint = typeof tx?.namespace === 'string' ? tx.namespace.trim() : '';
  if (nsHint && !cleanUrl.searchParams.get('namespace')) {
    cleanUrl.searchParams.set('namespace', nsHint);
  }
  return cleanUrl.toString();
}
function getNamespaceHint(search = hasWindow ? window.location.search : '') {
  try { return (new URLSearchParams(search).get('namespace') || '').trim(); } catch { return ''; }
}
function postHostMessage(payload) {
  if (!hasWindow || !isEmbeddedMode()) return;
  if (!window.parent || window.parent === window) return;
  window.parent.postMessage(payload, window.location.origin);
}
function postHostTitle(title) {
  const clean = typeof title === 'string' ? title.trim().slice(0, 80) : '';
  if (!clean) return;
  postHostMessage({ type: 'magicplatform:title', title: clean });
}
function toBase64Url(bytes) {
  let binary = '';
  bytes.forEach(b => { binary += String.fromCharCode(b); });
  return btoa(binary).replace(/\+/g, '-').replace(/\//g, '_').replace(/=+$/, '');
}
function fromBase64UrlToUTF8(input) {
  if (typeof input !== 'string' || !input || !/^[A-Za-z0-9_-]+$/.test(input)) {
    throw new Error('Invalid base64url segment');
  }
  const normalized = input.replace(/-/g, '+').replace(/_/g, '/');
  const padLen = (4 - (normalized.length % 4)) % 4;
  const binary = atob(normalized + '='.repeat(padLen));
  const bytes = new Uint8Array(binary.length);
  for (let i = 0; i < binary.length; i += 1) {
    bytes[i] = binary.charCodeAt(i);
  }
  return new TextDecoder('utf-8', { fatal: true }).decode(bytes);
}
export function verifyIDTokenNonce(idToken, expectedNonce) {
  if (!idToken) return true;
  if (typeof idToken !== 'string' || typeof expectedNonce !== 'string' || !expectedNonce.trim()) {
    return false;
  }
  const parts = idToken.split('.');
  if (parts.length !== 3 || !parts[0] || !parts[1] || !parts[2]) return false;
  try {
    const payload = JSON.parse(fromBase64UrlToUTF8(parts[1]));
    return Boolean(payload && typeof payload.nonce === 'string' && payload.nonce === expectedNonce);
  } catch {
    return false;
  }
}
export function readSSORetryState(now = Date.now()) {
  const raw = readSessionKey(SSO_RETRY_FLAG_KEY);
  if (!raw) return { count: 0, ts: 0 };
  let parsed = null;
  try { parsed = JSON.parse(raw); } catch { return { count: 0, ts: 0 }; }
  const count = Number(parsed?.count);
  const ts = Number(parsed?.ts);
  if (!Number.isFinite(count) || !Number.isFinite(ts) || count <= 0 || ts <= 0 || now < ts || now - ts > SSO_RETRY_WINDOW_MS) {
    return { count: 0, ts: 0 };
  }
  return { count: Math.floor(count), ts };
}
export function recordSSORetry(now = Date.now()) {
  const current = readSSORetryState(now);
  const next = {
    count: current.count > 0 ? current.count + 1 : 1,
    ts: current.count > 0 ? current.ts : now,
  };
  writeSessionKey(SSO_RETRY_FLAG_KEY, JSON.stringify(next));
  return next;
}
export function clearSSORetryFlag() {
  writeSessionKey(SSO_RETRY_FLAG_KEY, '');
}
export function decideAuthMeUnauthorizedAction({ fromCallback = false, retryCount = 0 } = {}) {
  const count = Number.isFinite(Number(retryCount)) ? Math.max(0, Math.floor(Number(retryCount))) : 0;
  if (fromCallback) {
    return count < 1 ? 'silent-retry' : 'fail';
  }
  if (count < 1) return 'silent-retry';
  if (count === 1) return 'host-reauth';
  return 'fail';
}
function randomBase64Url(length = 32) {
  const buf = new Uint8Array(length);
  crypto.getRandomValues(buf);
  return toBase64Url(buf);
}
async function sha256Base64Url(text) {
  const digest = await crypto.subtle.digest('SHA-256', new TextEncoder().encode(text));
  return toBase64Url(new Uint8Array(digest));
}

export function buildAuthorizeURL(origin, caps, { redirectUri, challenge, state, nonce, prompt = '' }) {
  const cleanNonce = (nonce || '').trim();
  if (!cleanNonce) {
    throw new Error('OAuth nonce is required');
  }
  const authorizeUrl = new URL(caps.oauth_authorize_path || '/oauth/authorize', origin);
  authorizeUrl.searchParams.set('response_type', 'code');
  authorizeUrl.searchParams.set('client_id', caps.oauth_client_id);
  if (caps.oauth_client_namespace) {
    authorizeUrl.searchParams.set('client_namespace', caps.oauth_client_namespace);
  }
  authorizeUrl.searchParams.set('redirect_uri', redirectUri);
  authorizeUrl.searchParams.set('scope', (caps.oauth_scopes || []).join(' '));
  authorizeUrl.searchParams.set('code_challenge', challenge);
  authorizeUrl.searchParams.set('code_challenge_method', 'S256');
  authorizeUrl.searchParams.set('state', state);
  authorizeUrl.searchParams.set('nonce', cleanNonce);
  if (prompt) authorizeUrl.searchParams.set('prompt', prompt);
  return authorizeUrl.toString();
}

export function buildTokenRequestBody(caps, { code, redirectUri, verifier }) {
  const body = new URLSearchParams({
    grant_type: 'authorization_code',
    client_id: caps.oauth_client_id,
    code,
    redirect_uri: redirectUri,
    code_verifier: verifier,
  });
  if (caps.oauth_client_namespace) {
    body.set('client_namespace', caps.oauth_client_namespace);
  }
  return body;
}

async function startOAuthAuthorize(caps, { prompt = '' } = {}) {
  const verifier = randomBase64Url(48);
  const challenge = await sha256Base64Url(verifier);
  const state = randomBase64Url(24);
  const nonce = randomBase64Url(24);
  const redirectUri = `${window.location.origin}${window.location.pathname}`;
  const embedded = isEmbeddedMode();
  const namespace = getNamespaceHint();
  writeSessionKey(PKCE_TX_KEY, JSON.stringify({ verifier, state, nonce, redirectUri, embedded, namespace }));
  const url = buildAuthorizeURL(window.location.origin, caps, {
    redirectUri,
    challenge,
    state,
    nonce,
    prompt,
  });
  window.location.replace(url);
}

function notifyAuthRequired(caps, returnPath) {
  if (isEmbeddedMode() && window.parent && window.parent !== window) {
    postHostMessage({
      type: 'magicplatform:auth-required',
      returnTo: returnPath || window.location.pathname,
    });
    return;
  }
  void startOAuthAuthorize(caps, { prompt: '' });
}

async function resolveBrowserSSOToken(caps) {
  const url = new URL(window.location.href);
  const code = url.searchParams.get('code');
  const state = url.searchParams.get('state');
  const oauthErr = url.searchParams.get('error');

  if (code || oauthErr) {
    const txRaw = readSessionKey(PKCE_TX_KEY);
    writeSessionKey(PKCE_TX_KEY, '');
    let tx = null;
    try { tx = txRaw ? JSON.parse(txRaw) : null; } catch { tx = null; }
    const cleanHref = buildCallbackCleanURL(window.location.href, tx);
    const cleanUrl = new URL(cleanHref);
    window.history.replaceState({}, document.title, cleanHref);

    if (oauthErr) {
      if (oauthErr === 'login_required' || oauthErr === 'interaction_required') {
        const retry = readSSORetryState();
        if (retry.count < 1) {
          recordSSORetry();
          notifyAuthRequired(caps, tx?.redirectUri || cleanUrl.pathname);
          return { token: '', pending: true };
        }
        return { token: '', error: '统一认证会话未生效，请刷新页面或点击「新标签独立打开」后重试。' };
      }
      if (oauthErr === 'access_denied') {
        return { token: '', error: '当前账号暂无访问该应用的授权，请联系空间管理员在「应用部署 → 访问分配」中授予角色。' };
      }
      return { token: '', error: `统一认证失败 (${oauthErr})` };
    }
    if (!tx || !state || tx.state !== state) {
      return { token: '', error: '认证状态校验失败，请刷新页面重试。' };
    }

    const tokenResp = await fetch(caps.oauth_token_path || '/oauth/token', {
      method: 'POST',
      credentials: 'omit',
      cache: 'no-store',
      headers: { 'Content-Type': 'application/x-www-form-urlencoded' },
      body: buildTokenRequestBody(caps, {
        code,
        redirectUri: tx.redirectUri,
        verifier: tx.verifier,
      }),
    });
    const tokenPayload = await tokenResp.json().catch(() => ({}));
    if (!tokenResp.ok || !tokenPayload?.access_token) {
      return {
        token: '',
        error: tokenPayload?.error_description || '换取访问令牌失败，请刷新页面重试。',
      };
    }
    if (tokenPayload.id_token && !verifyIDTokenNonce(tokenPayload.id_token, tx.nonce)) {
      return { token: '', error: '身份令牌校验失败，请刷新页面重试。' };
    }
    saveToken(tokenPayload.access_token);
    return { token: tokenPayload.access_token, fromCallback: true };
  }

  const existing = getToken();
  if (existing) return { token: existing, fromCallback: false };

  await startOAuthAuthorize(caps, { prompt: 'none' });
  return { token: '', pending: true };
}

function authHeaders() {
  const token = getToken();
  return token ? { Authorization: `Bearer ${token}` } : {};
}

if (hasWindow) {
  window.__MDH_AUTH_HEADERS = () => {
    const token = getToken();
    return token ? { Authorization: `Bearer ${token}` } : null;
  };
  window.__MDH_SHELL = { el, replace, toast, $, postTitle: postHostTitle };
}

async function apiFetch(path, options = {}) {
  const res = await fetch(`${apiBase}${path}`, {
    cache: 'no-store',
    mode: 'same-origin',
    credentials: 'omit',
    signal: AbortSignal.timeout(10000),
    ...options,
    headers: { ...authHeaders(), ...(options.headers ?? {}) },
  });
  const body = await res.json().catch(() => ({}));
  if (res.status === 401 && hasWindow && window.__MDH_CAPS?.sso_enabled) {
    saveToken('');
    if (readSSORetryState().count < 1) {
      recordSSORetry();
      notifyAuthRequired(window.__MDH_CAPS, window.location.pathname);
    }
  }
  if (!res.ok) throw new Error(body.error ?? `HTTP ${res.status}`);
  return body;
}

async function fetchAuthMe(token) {
  const headers = token ? { Authorization: `Bearer ${token}` } : {};
  const res = await fetch(`${apiBase}/auth/me`, {
    cache: 'no-store',
    credentials: 'omit',
    headers,
  });
  if (!res.ok) {
    const body = await res.json().catch(() => ({}));
    return { ok: false, status: res.status, error: body.error || '' };
  }
  return { ok: true, status: res.status, data: await res.json() };
}

function resetDialogScroll(dialog) {
  if (!dialog) return;
  dialog.scrollTop = 0;
  const body = dialog.querySelector('#dialog-body');
  if (body) body.scrollTop = 0;
  const panelBody = dialog.querySelector('.panel-body');
  if (panelBody) panelBody.scrollTop = 0;
}

async function ensureAuthenticated(caps) {
  if (!caps.auth_required) {
    const res = await fetchAuthMe('');
    return res.ok ? { ok: true, data: res.data } : { ok: false, status: res.status, error: res.error };
  }
  if (caps.mode === 'integrated' && caps.sso_enabled) {
    const sso = await resolveBrowserSSOToken(caps);
    if (sso.error) return { ok: false, status: 401, error: sso.error };
    if (sso.pending || !sso.token) return { ok: false, pending: true };

    const res = await fetchAuthMe(sso.token);
    if (res.ok) {
      clearSSORetryFlag();
      return { ok: true, data: res.data };
    }
    if (res.status === 401) {
      saveToken('');
      const action = decideAuthMeUnauthorizedAction({
        fromCallback: Boolean(sso.fromCallback),
        retryCount: readSSORetryState().count,
      });
      if (action === 'silent-retry') {
        recordSSORetry();
        await startOAuthAuthorize(caps, { prompt: 'none' });
        return { ok: false, pending: true };
      }
      if (action === 'host-reauth') {
        recordSSORetry();
        notifyAuthRequired(caps, window.location.pathname);
        return { ok: false, pending: true };
      }
      return {
        ok: false,
        status: 401,
        error: res.error || '统一认证令牌校验未通过，请刷新页面或联系平台管理员核对应用认证配置。',
      };
    }
    return { ok: false, status: res.status, error: res.error };
  }
  const existing = getToken();
  if (existing) {
    const res = await fetchAuthMe(existing);
    if (res.ok) return { ok: true, data: res.data };
    saveToken('');
  }
  const dialog = $('#auth-dialog');
  $('#auth-dialog-title').textContent = caps.mode === 'integrated' ? 'CAS 令牌登录' : '输入管理口令';
  $('#auth-dialog-hint').textContent = caps.mode === 'integrated'
    ? '请输入由 CAS 签发的 Bearer JWT 访问令牌（audience: api://magicdatahub）。'
    : '当前管理控制台已启用 Bearer Token 保护，请输入配置的口令以继续。';
  $('#auth-token-label').textContent = caps.mode === 'integrated' ? 'CAS Access Token' : '管理 Token';
  return new Promise(resolve => {
    $('#auth-error').hidden = true;
    $('#auth-token-input').value = '';
    dialog.showModal();
    resetDialogScroll(dialog);
    const form = $('#auth-form');
    if (form._mdhAuthSubmit) {
      form.removeEventListener('submit', form._mdhAuthSubmit);
    }
    const handleSubmit = async event => {
      event.preventDefault();
      const token = $('#auth-token-input').value.trim();
      if (!token) return;
      try {
        const res = await fetchAuthMe(token);
        if (!res.ok) {
          $('#auth-error').textContent = '令牌验证失败或缺少 identity.read 权限，请核对后重试。';
          $('#auth-error').hidden = false;
          return;
        }
        saveToken(token);
        form.removeEventListener('submit', handleSubmit);
        delete form._mdhAuthSubmit;
        dialog.close();
        resolve({ ok: true, data: res.data });
      } catch {
        $('#auth-error').textContent = '无法连接管理服务，请稍后重试。';
        $('#auth-error').hidden = false;
      }
    };
    form._mdhAuthSubmit = handleSubmit;
    form.addEventListener('submit', handleSubmit);
  });
}

function syncNavActive(page) {
  document.querySelectorAll('[data-page]').forEach(node => {
    const active = node.dataset.page === page;
    node.classList.toggle('active', active);
    if (active) node.setAttribute('aria-current', 'page');
    else node.removeAttribute('aria-current');
  });
}

let activePortalPage = null;
let templateDraft = { id: null, name: '', description: '', sql: 'SELECT 1 AS ok;' };
let cachedTemplates = [];
let manualNamespaceOverride = false;
let hostDefaultNamespace = '';

function currentNs() {
  const me = window.__MDH_AUTH_ME;
  return window.__MDH_ACTIVE_NAMESPACE || me?.activeNamespace || me?.namespace || 'default';
}

function renderNamespaceSwitcher(caps, me) {
  const host = $('#namespace-switcher');
  if (caps.mode !== 'integrated' || !me) {
    host.hidden = true;
    return;
  }
  const nsHint = getNamespaceHint();
  hostDefaultNamespace = nsHint || me.activeNamespace || me.namespace || caps.default_namespace || '';
  const initial = getSelectedNamespace(hostDefaultNamespace);
  setSelectedNamespace(initial);
  const available = Array.isArray(me.availableNamespaces) ? me.availableNamespaces : [];
  if (me.isPlatformAdmin && caps.namespace_scope === '*') {
    const candidates = Array.from(new Set([
      ...available,
      me.activeNamespace,
      me.namespace,
      caps.default_namespace,
      nsHint,
      initial,
    ].filter(v => typeof v === 'string' && v.trim())));
    const datalist = el('datalist', { id: 'ns-candidates' },
      candidates.map(ns => el('option', { value: ns })));
    const input = el('input', {
      type: 'text',
      class: 'ns-input mono',
      list: 'ns-candidates',
      'aria-label': '目标命名空间',
      value: initial,
      placeholder: 'namespace',
    });
    const isOverridden = Boolean(hostDefaultNamespace && initial !== hostDefaultNamespace);
    const applyNamespace = next => {
      const clean = (next || '').trim();
      if (!clean) return;
      manualNamespaceOverride = clean !== hostDefaultNamespace;
      setSelectedNamespace(clean);
      renderNamespaceSwitcher(caps, me);
      toast(`已切换至命名空间 ${clean}`);
      if (activePortalPage) activatePortalPage(activePortalPage);
      else window.__MDH_MQTT?.refresh?.();
    };
    const applyBtn = el('button', {
      type: 'button',
      class: 'small',
      onclick: () => applyNamespace(input.value),
    }, '切换');
    const overrideWrap = isOverridden
      ? el('span', { class: 'ns-override-wrap' },
        el('span', { class: 'badge warn' }, '跨空间'),
        el('button', {
          type: 'button',
          class: 'small',
          onclick: () => applyNamespace(hostDefaultNamespace),
        }, '复位'))
      : null;
    replace(host, el('span', { class: 'ns-label' }, '空间'), input, datalist, applyBtn, overrideWrap);
    host.hidden = false;
  } else if (available.length > 0) {
    const select = el('select', {
      'aria-label': '选择命名空间',
      class: 'ns-select mono',
      onchange: e => {
        manualNamespaceOverride = e.target.value !== hostDefaultNamespace;
        setSelectedNamespace(e.target.value);
        if (activePortalPage) activatePortalPage(activePortalPage);
        else window.__MDH_MQTT?.refresh?.();
      },
    }, available.map(ns => el('option', { value: ns }, ns)));
    select.value = initial;
    replace(host, el('span', { class: 'ns-label' }, '空间'), select);
    host.hidden = false;
  } else {
    host.hidden = true;
  }
}

function renderConnectionGuide(caps, me) {
  const guide = me?.connectionGuide ?? {};
  const pgPort = guide.pgwireHostPort ?? caps.pgwire_host_port;
  const mqttPort = guide.mqttHostPort ?? caps.mqtt_host_port;
  const tlsRequired = Boolean(guide.pgwireTlsRequired ?? caps.pgwire_tls_required);
  const ns = currentNs();
  const host = location.hostname || 'panel.local.vpc';
  const wsProto = location.protocol === 'https:' ? 'wss' : 'ws';

  $('#page-title').textContent = '接入指南';
  $('#page-subtitle').textContent = '查看当前命名空间的 PGWire 与 MQTT 协议接入参数及安全要求';
  $('#breadcrumb').textContent = `接入指南 / ${ns}`;
  postHostTitle(`接入指南 · ${ns}`);
  $('#stats').hidden = true;
  replace($('#page-actions'));

  const pgSummary = pgPort
    ? `${host}:${pgPort} (${tlsRequired ? 'TLS 强制' : '明文 TCP'})`
    : '仅限平台内部网络（未配置宿主机端口映射）';
  const mqttSummary = mqttPort
    ? `tcp://${host}:${mqttPort}`
    : '仅限平台内部网络（未配置宿主机端口映射）';

  replace($('#content'),
    el('section', { class: 'panel' },
      el('div', { class: 'panel-heading' }, el('div', {}, el('h3', {}, '连接参数总览'), el('p', {}, `当前空间：${ns}`))),
      el('div', { class: 'panel-body' },
        el('dl', { class: 'details' },
          el('div', {}, el('dt', {}, 'PGWire 地址'), el('dd', { class: 'mono' }, pgSummary)),
          el('div', {}, el('dt', {}, 'PGWire TLS'), el('dd', {}, tlsRequired ? el('span', { class: 'badge good' }, '已启用强制 TLS') : el('span', { class: 'badge warn' }, '未配置证书'))),
          el('div', {}, el('dt', {}, 'MQTT TCP 地址'), el('dd', { class: 'mono' }, mqttSummary)),
          el('div', {}, el('dt', {}, 'MQTT WebSocket'), el('dd', { class: 'mono' }, `${wsProto}://${location.host}${guide.mqttWsPath || '/mqtt'}`)),
          el('div', {}, el('dt', {}, 'MQTT 用户名格式'), el('dd', { class: 'mono' }, `${ns}:<clientId>`)),
          el('div', {}, el('dt', {}, 'MQTT 密码'), el('dd', {}, '租户订阅签发的 sk_ API Key')),
        ))),
    el('section', { class: 'panel' },
      el('div', { class: 'panel-heading' }, el('div', {}, el('h3', {}, '示例命令'), el('p', {}, '禁止在 URL 或脚本中明文提交共享凭证'))),
      el('div', { class: 'panel-body' },
        el('pre', { class: 'code-block' },
          pgPort
            ? `psql "host=${host} port=${pgPort} dbname=${ns} user=<username> sslmode=${tlsRequired ? 'require' : 'prefer'}"\n`
            : `# PGWire 仅限平台内部网络访问（如需直连请在审批安装时配置 pgwire-host-port）\n`,
        ),
        el('pre', { class: 'code-block' },
          `# MQTT 5.0 订阅客户端\nusername: ${ns}:<clientId>\npassword: <sk_api_key>\nws-url:   ${wsProto}://${location.host}${guide.mqttWsPath || '/mqtt'}\n`,
        ))),
  );
}

async function renderSqlTemplatesPage(me) {
  const ns = currentNs();
  const canWrite = Boolean(me?.capabilities?.sourcesWrite);
  $('#page-title').textContent = 'SQL 探索与模板';
  $('#page-subtitle').textContent = `维护命名空间 ${ns} 下的可复用 SQL 模板（原子 0600 JSON 持久化）`;
  $('#breadcrumb').textContent = `联邦引擎 / SQL 模板 / ${ns}`;
  postHostTitle(`SQL 模板 · ${ns}`);
  $('#stats').hidden = true;
  replace($('#page-actions'),
    el('button', { type: 'button', onclick: () => renderSqlTemplatesPage(me) }, '↻ 刷新模板'));

  try {
    const data = await apiFetch(`/namespaces/${encodeURIComponent(ns)}/sql-templates`);
    cachedTemplates = Array.isArray(data.items) ? data.items : [];
  } catch (err) {
    cachedTemplates = [];
    replace($('#content'), el('div', { class: 'notice error' }, `读取 SQL 模板失败：${err.message}`));
    return;
  }

  const nameInput = el('input', {
    type: 'text',
    placeholder: '模板名称',
    value: templateDraft.name,
    disabled: !canWrite,
    oninput: e => { templateDraft.name = e.target.value; },
  });
  const descInput = el('input', {
    type: 'text',
    placeholder: '简要说明',
    value: templateDraft.description,
    disabled: !canWrite,
    oninput: e => { templateDraft.description = e.target.value; },
  });
  const sqlInput = el('textarea', {
    rows: 6,
    class: 'mono',
    placeholder: '输入 SQL 语句…',
    disabled: !canWrite,
    oninput: e => { templateDraft.sql = e.target.value; },
  });
  sqlInput.value = templateDraft.sql;

  const form = el('form', {
    class: 'publish-form',
    onsubmit: async e => {
      e.preventDefault();
      if (!canWrite) return;
      try {
        const payload = {
          name: templateDraft.name.trim(),
          description: templateDraft.description.trim(),
          sql: templateDraft.sql,
        };
        if (templateDraft.id) {
          await apiFetch(`/namespaces/${encodeURIComponent(ns)}/sql-templates/${encodeURIComponent(templateDraft.id)}`, {
            method: 'PUT',
            headers: { 'Content-Type': 'application/json' },
            body: JSON.stringify(payload),
          });
          toast('已更新 SQL 模板');
        } else {
          await apiFetch(`/namespaces/${encodeURIComponent(ns)}/sql-templates`, {
            method: 'POST',
            headers: { 'Content-Type': 'application/json' },
            body: JSON.stringify(payload),
          });
          toast('已新建 SQL 模板');
        }
        templateDraft = { id: null, name: '', description: '', sql: 'SELECT 1 AS ok;' };
        await renderSqlTemplatesPage(me);
      } catch (err) {
        toast(`保存失败：${err.message}`, true);
      }
    },
  },
  el('div', { class: 'form-grid' },
    el('label', { class: 'field' }, el('span', {}, '模板名称'), nameInput),
    el('label', { class: 'field' }, el('span', {}, '描述'), descInput)),
  el('label', { class: 'field' }, el('span', {}, 'SQL 内容'), sqlInput),
  el('div', { class: 'actions' },
    el('button', { type: 'submit', class: 'primary', disabled: !canWrite }, templateDraft.id ? '保存修改' : '保存为模板'),
    templateDraft.id ? el('button', {
      type: 'button',
      onclick: () => {
        templateDraft = { id: null, name: '', description: '', sql: 'SELECT 1 AS ok;' };
        renderSqlTemplatesPage(me);
      },
    }, '取消编辑') : null,
    !canWrite ? el('span', { class: 'small-note' }, '当前账号为只读权限（缺少 sources.write）') : null));

  const table = cachedTemplates.length
    ? el('div', { class: 'table-scroll' },
      el('table', {},
        el('thead', {}, el('tr', {}, ['名称', '说明', 'SQL 预览', '操作'].map(h => el('th', {}, h)))),
        el('tbody', {}, cachedTemplates.map(tpl => el('tr', {},
          el('td', {}, el('span', { class: 'name-text' }, tpl.name), el('span', { class: 'subtext mono' }, tpl.id)),
          el('td', {}, tpl.description || '—'),
          el('td', { class: 'mono' }, (tpl.sql || '').slice(0, 80)),
          el('td', {}, el('div', { class: 'actions' },
            el('button', {
              type: 'button', class: 'link',
              onclick: () => {
                templateDraft = { id: tpl.id, name: tpl.name, description: tpl.description || '', sql: tpl.sql };
                renderSqlTemplatesPage(me);
              },
            }, canWrite ? '编辑' : '查看'),
            canWrite ? el('button', {
              type: 'button', class: 'small danger',
              onclick: async () => {
                if (!window.confirm(`确认删除模板 "${tpl.name}"？`)) return;
                try {
                  await apiFetch(`/namespaces/${encodeURIComponent(ns)}/sql-templates/${encodeURIComponent(tpl.id)}`, { method: 'DELETE' });
                  toast('已删除模板');
                  await renderSqlTemplatesPage(me);
                } catch (err) {
                  toast(`删除失败：${err.message}`, true);
                }
              },
            }, '删除') : null)))))))
    : el('div', { class: 'empty' }, el('strong', {}, '当前空间暂无 SQL 模板'), '可在下方编辑器创建可复用的查询模板。');

  replace($('#content'),
    el('section', { class: 'panel' },
      el('div', { class: 'panel-heading' }, el('div', {}, el('h3', {}, templateDraft.id ? `编辑模板 · ${templateDraft.id}` : '新建 SQL 模板'))),
      el('div', { class: 'panel-body' }, form)),
    el('section', { class: 'panel' },
      el('div', { class: 'panel-heading' }, el('div', {}, el('h3', {}, '模板列表'))),
      table));
}

async function renderPlatformAdminPage(caps) {
  $('#page-title').textContent = '平台管理总览';
  $('#page-subtitle').textContent = '跨租户实例状态、Broker 全局统计与资源配置';
  $('#breadcrumb').textContent = '平台管理 / 总览';
  postHostTitle('平台管理总览');
  $('#stats').hidden = true;
  replace($('#page-actions'),
    el('button', { type: 'button', onclick: () => renderPlatformAdminPage(caps) }, '↻ 刷新'));

  let mqttStats = null;
  if (caps.services.includes('mqtt')) {
    try { mqttStats = await apiFetch('/mqtt/stats'); } catch { mqttStats = null; }
  }
  const items = [
    ['运行模式', caps.mode],
    ['默认命名空间', caps.default_namespace || '—'],
    ['授权范围', caps.namespace_scope || '*'],
    ['OAuth Issuer', caps.oauth_issuer || '—'],
    ['PGWire 宿主机端口', caps.pgwire_host_port ? String(caps.pgwire_host_port) : '未开放'],
    ['MQTT 宿主机端口', caps.mqtt_host_port ? String(caps.mqtt_host_port) : '未开放'],
  ];
  if (mqttStats) {
    items.push(['全局 MQTT 连接', String(mqttStats.connections ?? 0)]);
    items.push(['全局 MQTT 会话', String(mqttStats.sessions ?? 0)]);
    items.push(['全局活跃订阅', String(mqttStats.subscriptions ?? 0)]);
    items.push(['全局保留消息', String(mqttStats.retained ?? 0)]);
  }
  replace($('#content'),
    el('section', { class: 'panel' },
      el('div', { class: 'panel-heading' }, el('div', {}, el('h3', {}, '平台运行概览'))),
      el('div', { class: 'panel-body' },
        el('div', { class: 'metric-grid' }, items.map(([k, v]) =>
          el('div', { class: 'metric-item' }, el('span', {}, k), el('strong', { class: 'mono' }, v)))))));
}

function activatePortalPage(page) {
  const caps = window.__MDH_CAPS;
  const me = window.__MDH_AUTH_ME;
  activePortalPage = page;
  syncNavActive(page);
  window.__MDH_MQTT?.deactivate?.();
  if (page === 'sql-explorer') renderSqlTemplatesPage(me);
  else if (page === 'connection-guide') renderConnectionGuide(caps, me);
  else if (page === 'platform-admin') renderPlatformAdminPage(caps);
}

function buildSidebar(services, me) {
  const nav = $('#nav');
  const caps = me?.capabilities ?? {
    sourcesRead: true, databasesRead: true, sqlQuery: true, mqttRead: true, adminRead: true,
  };
  const groups = [];
  if (services.includes('fedengine') && (caps.sourcesRead || caps.databasesRead || caps.sqlQuery)) {
    const items = [];
    if (caps.sourcesRead) {
      items.push(el('button', { type: 'button', 'data-page': 'sources', class: 'nav' },
        el('span', {}, '▤'), '数据源', el('span', { id: 'source-count', class: 'nav-count' }, '0')));
    }
    if (caps.databasesRead) {
      items.push(el('button', { type: 'button', 'data-page': 'databases', class: 'nav' },
        el('span', {}, '▦'), '数据库'));
    }
    if (caps.sqlQuery || caps.sourcesRead) {
      items.push(el('button', { type: 'button', 'data-page': 'sql-explorer', class: 'nav' },
        el('span', {}, '⌨'), 'SQL 模板'));
    }
    if (caps.sourcesRead || caps.databasesRead) {
      items.push(el('button', { type: 'button', 'data-page': 'operations', class: 'nav' },
        el('span', {}, '◷'), '操作记录'));
    }
    groups.push(el('div', { class: 'nav-group' }, el('div', { class: 'nav-label' }, '联邦引擎'), ...items));
  }
  if (services.includes('mqtt') && caps.mqttRead) {
    groups.push(el('div', { class: 'nav-group' },
      el('div', { class: 'nav-label' }, 'MQTT 消息'),
      el('button', { type: 'button', 'data-page': 'mqtt-overview', class: 'nav' },
        el('span', {}, '◈'), 'Broker 总览'),
      el('button', { type: 'button', 'data-page': 'mqtt-clients', class: 'nav' },
        el('span', {}, '◉'), '客户端与会话', el('span', { id: 'mqtt-client-count', class: 'nav-count' }, '0')),
      el('button', { type: 'button', 'data-page': 'mqtt-topics', class: 'nav' },
        el('span', {}, '⌗'), 'Topic 管理', el('span', { id: 'mqtt-topic-count', class: 'nav-count' }, '0')),
      el('button', { type: 'button', 'data-page': 'mqtt-events', class: 'nav' },
        el('span', {}, '⚡'), '连接事件'),
    ));
  }
  const commonItems = [
    el('button', { type: 'button', 'data-page': 'connection-guide', class: 'nav' },
      el('span', {}, '⇄'), '接入指南'),
  ];
  if (caps.adminRead) {
    commonItems.push(el('button', { type: 'button', 'data-page': 'platform-admin', class: 'nav' },
      el('span', {}, '◎'), '平台总览'));
  }
  groups.push(el('div', { class: 'nav-group' }, el('div', { class: 'nav-label' }, '平台'), ...commonItems));
  replace(nav, ...groups);
}

function configureBranding(caps, me) {
  const hasFed = caps.services.includes('fedengine');
  const hasMqtt = caps.services.includes('mqtt');
  if (hasFed && hasMqtt) {
    document.title = 'magicDataHub · 统一管理控制台';
    $('#brand-mark').textContent = 'D';
    $('#brand-title').textContent = 'DataHub';
    $('#brand-subtitle').textContent = '统一管理控制台';
    $('#footer-services').textContent = 'FedEngine + MQTT · 统一在线管理';
  } else if (hasFed) {
    document.title = 'FedEngine · 数据源管理';
    $('#brand-mark').textContent = 'F';
    $('#brand-title').textContent = 'FedEngine';
    $('#brand-subtitle').textContent = '管理控制台';
    $('#footer-services').textContent = 'PostgreSQL 协议 · 在线数据源管理';
  } else {
    document.title = 'MQTT Broker · 服务管理';
    $('#brand-mark').textContent = 'M';
    $('#brand-title').textContent = 'MQTT Broker';
    $('#brand-subtitle').textContent = '管理控制台';
    $('#footer-services').textContent = 'MQTT 消息服务 · 会话与连接诊断';
  }
  const labelParts = [caps.application || ''];
  if (caps.mode === 'integrated') {
    labelParts.push(me?.subject || 'CAS');
  }
  $('#app-name-label').textContent = labelParts.filter(Boolean).join(' · ');
  $('#auth-status').textContent = caps.mode === 'integrated' ? 'CAS 已认证' : '管理控制台';
  if (caps.auth_required && !isEmbeddedMode()) {
    const logoutBtn = el('button', {
      type: 'button',
      class: 'small logout-btn',
      onclick: () => {
        saveToken('');
        clearSSORetryFlag();
        setSelectedNamespace('');
        if (caps.sso_enabled) window.location.assign('/portal/');
        else location.reload();
      },
    }, caps.mode === 'integrated' ? (caps.sso_enabled ? '返回门户' : '退出登录') : '退出口令');
    $('#sidebar-bottom').append(logoutBtn);
  }
}

async function boot() {
  if (typeof MutationObserver !== 'undefined') {
    ['#dialog', '#auth-dialog'].forEach(selector => {
      const dialogNode = $(selector);
      if (!dialogNode) return;
      const observer = new MutationObserver(() => {
        if (dialogNode.open) resetDialogScroll(dialogNode);
      });
      observer.observe(dialogNode, { attributes: true, attributeFilter: ['open'] });
    });
    const breadcrumbNode = $('#breadcrumb');
    if (breadcrumbNode) {
      let lastTitle = '';
      const titleObserver = new MutationObserver(() => {
        const nextTitle = (breadcrumbNode.textContent || '').trim();
        if (nextTitle && nextTitle !== '加载中…' && nextTitle !== lastTitle) {
          lastTitle = nextTitle;
          postHostTitle(nextTitle);
        }
      });
      titleObserver.observe(breadcrumbNode, { childList: true, characterData: true, subtree: true });
    }
  }
  window.addEventListener('message', event => {
    if (event.origin !== window.location.origin) return;
    const data = event.data;
    if (!data || typeof data !== 'object' || data.type !== 'magicplatform:context') return;
    const incomingNs = typeof data.namespace === 'string' ? data.namespace.trim() : '';
    if (!incomingNs || manualNamespaceOverride) return;
    hostDefaultNamespace = incomingNs;
    if (currentNs() !== incomingNs && window.__MDH_CAPS && window.__MDH_AUTH_ME) {
      setSelectedNamespace(incomingNs);
      renderNamespaceSwitcher(window.__MDH_CAPS, window.__MDH_AUTH_ME);
      if (activePortalPage) activatePortalPage(activePortalPage);
      else window.__MDH_MQTT?.refresh?.();
    }
  });
  const backLink = $('#back-to-portal-link');
  const syncEmbeddedChrome = currentCaps => {
    const embedded = isEmbeddedMode();
    document.documentElement.classList.toggle('is-embedded', embedded);
    if (backLink) {
      backLink.hidden = embedded || !currentCaps || currentCaps.mode !== 'integrated';
    }
  };
  syncEmbeddedChrome(null);
  let caps;
  try {
    const res = await fetch(`${apiBase}/capabilities`, {
      cache: 'no-store',
      credentials: 'omit',
    });
    caps = await res.json();
  } catch {
    replace($('#content'), el('div', { class: 'empty' }, el('strong', {}, '无法连接管理服务'), '请确认服务已经启动并重试。'));
    return;
  }
  window.__MDH_CAPS = caps;
  syncEmbeddedChrome(caps);

  const authResult = await ensureAuthenticated(caps);
  if (authResult?.pending) {
    replace($('#content'), el('div', { class: 'empty' }, el('strong', {}, '正在完成统一认证…'), '请稍候，系统正在与平台认证中心同步会话。'));
    return;
  }
  if (!authResult?.ok) {
    if (authResult?.status === 403) {
      replace($('#content'), el('div', { class: 'notice error' }, el('strong', {}, '无访问权限 (403)'), ' 当前账号尚未被分配 magicDataHub 访问角色，请联系管理员在 Panel「应用部署 → 访问分配」中授予权限。'));
      $('#page-title').textContent = '访问受限';
      $('#breadcrumb').textContent = '无权限';
    } else {
      replace($('#content'), el('div', { class: 'notice error' }, el('strong', {}, '认证失败'), ` ${authResult?.error || '请刷新页面或返回门户重新登录后重试。'}`));
      $('#page-title').textContent = '认证失败';
      $('#breadcrumb').textContent = '未认证';
    }
    return;
  }
  syncEmbeddedChrome(caps);
  const me = authResult.data;
  window.__MDH_AUTH_ME = me;
  configureBranding(caps, me);
  renderNamespaceSwitcher(caps, me);
  buildSidebar(caps.services, me);
  postHostMessage({ type: 'magicplatform:ready', appKey: 'magicdatahub' });

  const hasFed = caps.services.includes('fedengine');
  const hasMqtt = caps.services.includes('mqtt');
  const initialPage = hasFed ? 'sources' : hasMqtt ? 'mqtt-overview' : 'connection-guide';
  window.__MDH_INITIAL_PAGE = initialPage;

  if (hasFed) {
    const link = document.createElement('link');
    link.rel = 'stylesheet';
    link.href = `${manageBase}browser.css`;
    document.head.appendChild(link);
  }

  window.__MDH_ON_EXTERNAL_PAGE = page => {
    if (page && page.startsWith('mqtt-')) {
      activePortalPage = null;
      window.__MDH_MQTT?.activate(page);
    } else if (page === 'sql-explorer' || page === 'connection-guide' || page === 'platform-admin') {
      activatePortalPage(page);
    } else if (page === null) {
      activePortalPage = null;
      $('#page-subtitle').textContent = '';
      window.__MDH_MQTT?.deactivate();
    }
  };

  if (hasFed) {
    await import(`${manageBase}app.js`);
    document.querySelectorAll('[data-page="sql-explorer"],[data-page="connection-guide"],[data-page="platform-admin"]').forEach(node => {
      node.addEventListener('click', () => activatePortalPage(node.dataset.page));
    });
  }
  if (hasMqtt) {
    await import(`${manageBase}mqtt.js`);
    if (!hasFed) {
      document.querySelectorAll('[data-page]').forEach(node => {
        const p = node.dataset.page;
        if (p && p.startsWith('mqtt-')) {
          node.addEventListener('click', () => {
            activePortalPage = null;
            window.__MDH_MQTT?.activate(p);
          });
        } else {
          node.addEventListener('click', () => activatePortalPage(p));
        }
      });
      $('#close-dialog').addEventListener('click', () => $('#dialog').close());
      $('#cancel-dialog').addEventListener('click', () => $('#dialog').close());
      window.__MDH_MQTT?.activate('mqtt-overview');
    }
  }
}

if (hasWindow && hasDocument) {
  boot();
}
