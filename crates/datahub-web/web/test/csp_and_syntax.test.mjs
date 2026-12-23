import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import fs from 'node:fs';
import path from 'node:path';
import test from 'node:test';
import { fileURLToPath } from 'node:url';

const testDir = path.dirname(fileURLToPath(import.meta.url));
const webDir = path.resolve(testDir, '..');
const webFiles = ['index.html', 'shell.js', 'style.css'].map((name) =>
  path.join(webDir, name),
);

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

test('embedded shell.js passes Node syntax check', () => {
  execFileSync(process.execPath, ['--check', path.join(webDir, 'shell.js')]);
});

test('embedded datahub-web assets obey zero-inline CSP rules', () => {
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

test('embedded datahub-web defines progressive breakpoints and resets dialog scrollTop', () => {
  const css = fs.readFileSync(path.join(webDir, 'style.css'), 'utf8');
  const shell = fs.readFileSync(path.join(webDir, 'shell.js'), 'utf8');
  assert.match(css, /@media\(max-width:1120px\)/);
  assert.match(css, /@media\(max-width:720px\)/);
  assert.match(css, /@media\(max-width:480px\)/);
  assert.match(css, /100dvh/);
  assert.match(css, /dialog\[open\]/);
  assert.match(css, /scrollbar-gutter:stable/);
  assert.match(shell, /function resetDialogScroll\(dialog\)/);
  assert.match(shell, /new MutationObserver/);
});
