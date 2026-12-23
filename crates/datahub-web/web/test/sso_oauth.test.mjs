import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import test from 'node:test';
import { fileURLToPath } from 'node:url';

import {
  buildAuthorizeURL,
  buildCallbackCleanURL,
  buildTokenRequestBody,
  clearSSORetryFlag,
  decideAuthMeUnauthorizedAction,
  readSSORetryState,
  recordSSORetry,
  verifyIDTokenNonce,
} from '../shell.js';

const testDir = path.dirname(fileURLToPath(import.meta.url));
const shellSource = fs.readFileSync(path.resolve(testDir, '../shell.js'), 'utf8');
const mqttSource = fs.readFileSync(
  path.resolve(testDir, '../../../datahub-mqtt/web/mqtt.js'),
  'utf8',
);

function makeJWT(payloadObj) {
  const encode = v => Buffer.from(JSON.stringify(v)).toString('base64url');
  return `${encode({ alg: 'RS256', typ: 'JWT' })}.${encode(payloadObj)}.sig`;
}

function withMockSessionStorage(fn) {
  const store = new Map();
  const prevStorage = globalThis.sessionStorage;
  globalThis.sessionStorage = {
    getItem: k => (store.has(k) ? store.get(k) : null),
    setItem: (k, v) => store.set(k, String(v)),
    removeItem: k => store.delete(k),
  };
  try {
    return fn(store);
  } finally {
    if (prevStorage === undefined) {
      delete globalThis.sessionStorage;
    } else {
      globalThis.sessionStorage = prevStorage;
    }
  }
}

test('buildAuthorizeURL emits PKCE S256, explicit client_namespace, required nonce, and optional prompt=none', () => {
  const caps = {
    oauth_client_id: 'pub_datahub_1',
    oauth_client_namespace: 'panel',
    oauth_authorize_path: '/oauth/authorize',
    oauth_scopes: ['openid', 'magicdatahub.usage.identity.read'],
  };
  const url = new URL(
    buildAuthorizeURL('https://t001.local.vpc', caps, {
      redirectUri: 'https://t001.local.vpc/datahub/',
      challenge: 'challenge-123',
      state: 'state-456',
      nonce: 'nonce-789',
      prompt: 'none',
    }),
  );
  assert.equal(url.origin, 'https://t001.local.vpc');
  assert.equal(url.pathname, '/oauth/authorize');
  assert.equal(url.searchParams.get('response_type'), 'code');
  assert.equal(url.searchParams.get('client_id'), 'pub_datahub_1');
  assert.equal(url.searchParams.get('client_namespace'), 'panel');
  assert.equal(url.searchParams.get('redirect_uri'), 'https://t001.local.vpc/datahub/');
  assert.equal(url.searchParams.get('code_challenge'), 'challenge-123');
  assert.equal(url.searchParams.get('code_challenge_method'), 'S256');
  assert.equal(url.searchParams.get('state'), 'state-456');
  assert.equal(url.searchParams.get('nonce'), 'nonce-789');
  assert.equal(url.searchParams.get('prompt'), 'none');
  assert.equal(url.searchParams.get('scope'), 'openid magicdatahub.usage.identity.read');
});

test('buildAuthorizeURL rejects missing or blank nonce', () => {
  const caps = {
    oauth_client_id: 'pub_datahub_1',
    oauth_client_namespace: 'panel',
    oauth_authorize_path: '/oauth/authorize',
    oauth_scopes: ['openid'],
  };
  for (const nonce of [undefined, '', '   ']) {
    assert.throws(
      () =>
        buildAuthorizeURL('https://t001.local.vpc', caps, {
          redirectUri: 'https://t001.local.vpc/datahub/',
          challenge: 'challenge-123',
          state: 'state-456',
          nonce,
        }),
      /nonce is required/i,
    );
  }
});

test('verifyIDTokenNonce validates matching nonce and rejects mismatch/missing/malformed tokens', () => {
  assert.equal(verifyIDTokenNonce('', 'nonce-1'), true);
  assert.equal(verifyIDTokenNonce(makeJWT({ nonce: 'nonce-1' }), 'nonce-1'), true);
  assert.equal(verifyIDTokenNonce(makeJWT({ nonce: 'nonce-other' }), 'nonce-1'), false);
  assert.equal(verifyIDTokenNonce(makeJWT({ sub: 'account:1' }), 'nonce-1'), false);
  assert.equal(verifyIDTokenNonce(makeJWT({ nonce: 'nonce-1' }), ''), false);
  assert.equal(verifyIDTokenNonce('not-a-jwt', 'nonce-1'), false);
  assert.equal(verifyIDTokenNonce('a.!!!.c', 'nonce-1'), false);
});

test('SSO retry state enforces bounded TTL window and clears cleanly', () => {
  withMockSessionStorage(() => {
    assert.deepEqual(readSSORetryState(1000), { count: 0, ts: 0 });
    assert.deepEqual(recordSSORetry(1000), { count: 1, ts: 1000 });
    assert.deepEqual(readSSORetryState(5000), { count: 1, ts: 1000 });
    assert.deepEqual(recordSSORetry(5000), { count: 2, ts: 1000 });
    assert.deepEqual(readSSORetryState(17000), { count: 0, ts: 0 });
    assert.deepEqual(recordSSORetry(17000), { count: 1, ts: 17000 });
    clearSSORetryFlag();
    assert.deepEqual(readSSORetryState(17000), { count: 0, ts: 0 });
  });
});

test('buildTokenRequestBody includes explicit client_namespace and PKCE verifier', () => {
  const caps = {
    oauth_client_id: 'pub_datahub_1',
    oauth_client_namespace: 'panel',
  };
  const body = buildTokenRequestBody(caps, {
    code: 'code-abc',
    redirectUri: 'https://t001.local.vpc/datahub/',
    verifier: 'verifier-xyz',
  });
  assert.equal(body.get('grant_type'), 'authorization_code');
  assert.equal(body.get('client_id'), 'pub_datahub_1');
  assert.equal(body.get('client_namespace'), 'panel');
  assert.equal(body.get('code'), 'code-abc');
  assert.equal(body.get('redirect_uri'), 'https://t001.local.vpc/datahub/');
  assert.equal(body.get('code_verifier'), 'verifier-xyz');
});

test('shell.js generates nonce and both shell.js/mqtt.js omit cookies on fetch calls without localStorage', () => {
  assert.match(shellSource, /const nonce = randomBase64Url\(24\);/);
  assert.equal(shellSource.includes('localStorage'), false);
  assert.equal(mqttSource.includes('localStorage'), false);
  assert.equal(shellSource.includes("credentials: 'same-origin'"), false);
  assert.equal(mqttSource.includes("credentials: 'same-origin'"), false);
  assert.match(shellSource, /credentials:\s*'omit'/);
  assert.match(mqttSource, /credentials:\s*'omit'/);
});

test('buildCallbackCleanURL strips OAuth params and restores embedded/namespace from tx', () => {
  const restored = new URL(
    buildCallbackCleanURL(
      'https://t001.local.vpc/datahub/?code=abc&state=xyz&error=login_required&error_description=none',
      { embedded: true, namespace: 't001' },
    ),
  );
  assert.equal(restored.searchParams.has('code'), false);
  assert.equal(restored.searchParams.has('state'), false);
  assert.equal(restored.searchParams.has('error'), false);
  assert.equal(restored.searchParams.has('error_description'), false);
  assert.equal(restored.searchParams.get('embedded'), '1');
  assert.equal(restored.searchParams.get('namespace'), 't001');

  const standalone = new URL(
    buildCallbackCleanURL('https://t001.local.vpc/datahub/?code=abc&state=xyz', {
      embedded: false,
      namespace: '',
    }),
  );
  assert.equal(standalone.searchParams.has('embedded'), false);
  assert.equal(standalone.searchParams.has('namespace'), false);
  assert.equal(standalone.searchParams.has('code'), false);
  assert.equal(standalone.searchParams.has('state'), false);
});

test('decideAuthMeUnauthorizedAction breaks callback 401 loops after one retry', () => {
  assert.equal(decideAuthMeUnauthorizedAction({ fromCallback: true, retryCount: 0 }), 'silent-retry');
  assert.equal(decideAuthMeUnauthorizedAction({ fromCallback: true, retryCount: 1 }), 'fail');
  assert.equal(decideAuthMeUnauthorizedAction({ fromCallback: true, retryCount: 2 }), 'fail');

  assert.equal(decideAuthMeUnauthorizedAction({ fromCallback: false, retryCount: 0 }), 'silent-retry');
  assert.equal(decideAuthMeUnauthorizedAction({ fromCallback: false, retryCount: 1 }), 'host-reauth');
  assert.equal(decideAuthMeUnauthorizedAction({ fromCallback: false, retryCount: 2 }), 'fail');
});

test('resolveBrowserSSOToken does not prematurely clear SSO retry flag before /auth/me succeeds', () => {
  const fnMatch = shellSource.match(
    /async function resolveBrowserSSOToken\(caps\)\s*\{([\s\S]*?)\n\}\n\nfunction authHeaders/,
  );
  assert.ok(fnMatch, 'resolveBrowserSSOToken function must exist');
  assert.equal(fnMatch[1].includes('clearSSORetryFlag'), false);
  const ensureMatch = shellSource.match(
    /async function ensureAuthenticated\(caps\)\s*\{([\s\S]*?)\n\}\n\nfunction syncNavActive/,
  );
  assert.ok(ensureMatch, 'ensureAuthenticated function must exist');
  assert.match(ensureMatch[1], /if \(res\.ok\) \{\s*clearSSORetryFlag\(\);/);
});
