import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import test from 'node:test';
import { fileURLToPath } from 'node:url';

import { buildAuthorizeURL, buildCallbackCleanURL, buildTokenRequestBody } from '../shell.js';

const testDir = path.dirname(fileURLToPath(import.meta.url));
const shellSource = fs.readFileSync(path.resolve(testDir, '../shell.js'), 'utf8');
const mqttSource = fs.readFileSync(
  path.resolve(testDir, '../../../datahub-mqtt/web/mqtt.js'),
  'utf8',
);

test('buildAuthorizeURL emits PKCE S256, explicit client_namespace, and optional prompt=none', () => {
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
  assert.equal(url.searchParams.get('prompt'), 'none');
  assert.equal(url.searchParams.get('scope'), 'openid magicdatahub.usage.identity.read');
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

test('shell.js and mqtt.js omit cookies on fetch calls and avoid localStorage', () => {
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
