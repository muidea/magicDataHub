import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import fs from 'node:fs';
import path from 'node:path';
import test from 'node:test';
import { fileURLToPath } from 'node:url';

const testDir = path.dirname(fileURLToPath(import.meta.url));
const webDir = path.resolve(testDir, '..');
const mqttWebFile = path.resolve(webDir, '../../datahub-mqtt/web/mqtt.js');
const webFiles = [
  ...['index.html', 'shell.js', 'style.css'].map((name) => path.join(webDir, name)),
  mqttWebFile,
];

const cspRules = [
  ['inline-event', /(?<![a-zA-Z0-9_-])on[a-zA-Z]+\s*=/gi],
  ['javascript-url', /javascript\s*:/gi],
  ['inline-style-attr', /(?<![a-zA-Z0-9_-])style\s*=/gi],
  ['style-tag', /<style\b/gi],
  ['inline-script', /<script\b(?![^>]*\bsrc\s*=)/gi],
  ['dom-html', /\.(?:innerHTML|outerHTML)\s*=|insertAdjacentHTML\s*\(/gi],
  ['style-prop', /\.\s*style\s*\./gi],
  ['setAttribute-style', /setAttribute\s*\(\s*['"]style['"]/gi],
];

test('embedded shell.js and mqtt.js pass Node syntax check', () => {
  execFileSync(process.execPath, ['--check', path.join(webDir, 'shell.js')]);
  execFileSync(process.execPath, ['--check', mqttWebFile]);
});

test('embedded datahub-web and mqtt.js assets obey zero-inline CSP rules', () => {
  const hits = [];
  for (const filePath of webFiles) {
    const content = fs.readFileSync(filePath, 'utf8');
    const name = path.basename(filePath);
    for (const [ruleName, regex] of cspRules) {
      regex.lastIndex = 0;
      let match;
      while ((match = regex.exec(content)) !== null) {
        const line = content.slice(0, match.index).split('\n').length;
        hits.push(`${name}:${line}: ${ruleName}`);
      }
    }
  }
  assert.deepEqual(hits, []);
});

test('embedded datahub-web aligns --magic-* tokens, hides duplicate chrome, and resets dialog scrollTop', () => {
  const css = fs.readFileSync(path.join(webDir, 'style.css'), 'utf8');
  const shell = fs.readFileSync(path.join(webDir, 'shell.js'), 'utf8');
  assert.match(css, /@media\(max-width:1120px\)/);
  assert.match(css, /@media\(max-width:720px\)/);
  assert.match(css, /@media\(max-width:480px\)/);
  assert.match(css, /100dvh/);
  assert.match(css, /dialog\[open\]/);
  assert.match(css, /scrollbar-gutter:stable/);
  assert.match(css, /--magic-canvas-bg:#f5f7fb/);
  assert.match(css, /--magic-surface-radius:12px/);
  assert.match(css, /\.is-embedded \.brand,\.is-embedded \.sidebar-bottom,\.is-embedded footer/);
  assert.match(shell, /function resetDialogScroll\(dialog\)/);
  assert.match(shell, /new MutationObserver/);
  assert.match(shell, /magicplatform:context/);
  assert.match(shell, /magicplatform:title/);
});

test('mqtt.js uses BrokerStatus.inflight, guards fmtBytes, and normalizes background poll stats', () => {
  const mqtt = fs.readFileSync(mqttWebFile, 'utf8');
  assert.doesNotMatch(mqtt, /inflight_messages/);
  assert.match(mqtt, /s\.inflight\s*\?\?\s*0/);
  assert.match(mqtt, /Number\.isFinite\(n\)/);
  assert.match(mqtt, /formatMemoryBudget\(s\.memory_used_bytes,\s*s\.memory_budget_bytes\)/);
  assert.match(mqtt, /updateNavCounts\(normalizeStats\(raw\)\)/);
});
