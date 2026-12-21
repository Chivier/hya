import assert from 'node:assert/strict';
import { mkdtempSync, mkdirSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import test from 'node:test';
import { assetHash, fingerprintPublicAssets } from '../scripts/fingerprint-assets.mjs';

test('fingerprintPublicAssets versions local subresources and skips navigation, inline script bodies, and docs/', () => {
  const dir = mkdtempSync(path.join(os.tmpdir(), 'hya-pages-assets-'));
  try {
    mkdirSync(path.join(dir, 'assets'), { recursive: true });
    mkdirSync(path.join(dir, 'docs'), { recursive: true });
    mkdirSync(path.join(dir, 'schema/v3'), { recursive: true });

    writeFileSync(path.join(dir, 'assets/logo.svg'), '<svg id="v1"></svg>');
    writeFileSync(path.join(dir, 'assets/icon.png'), 'png-bytes');
    writeFileSync(path.join(dir, 'style.css'), '/* url("assets/logo.svg") */\n.hero { background: url("assets/logo.svg#mark"); }\n');
    writeFileSync(path.join(dir, 'main.js'), 'console.log("arena v1");\n');
    writeFileSync(path.join(dir, 'schema/v3/config.json'), '{}\n');
    writeFileSync(path.join(dir, 'docs/index.html'), '<link rel="stylesheet" href="../style.css">');
    writeFileSync(
      path.join(dir, 'index.html'),
      [
        '<!doctype html>',
        '<head>',
        '<link rel="canonical" href="https://hyagent.ai/">',
        '<link rel="icon" href="assets/logo.svg">',
        '<link rel="stylesheet" href="style.css">',
        '<script src="main.js" defer></script>',
        '<!-- <script src="main.js"></script> -->',
        '<script>const tpl = `<link href="style.css"><use href="#ico-hya"/>`;</script>',
        '</head>',
        '<body>',
        '<img src="assets/icon.png" srcset="assets/icon.png 1x, assets/logo.svg 2x">',
        '<a href="docs/">Docs</a>',
        '<a href="schema/v3/config.json">Schema</a>',
        '</body>',
      ].join('\n'),
    );

    fingerprintPublicAssets(dir, dir);

    const logoHash = assetHash(path.join(dir, 'assets/logo.svg'));
    const iconHash = assetHash(path.join(dir, 'assets/icon.png'));
    const cssText = readFileSync(path.join(dir, 'style.css'), 'utf8');
    assert.ok(cssText.includes('/* url("assets/logo.svg") */'), 'CSS comments stay untouched');
    assert.ok(cssText.includes(`url("assets/logo.svg?v=${logoHash}#mark")`), 'CSS url() carries asset hash before fragment');

    const cssHash = assetHash(path.join(dir, 'style.css'));
    const jsHash = assetHash(path.join(dir, 'main.js'));
    const html = readFileSync(path.join(dir, 'index.html'), 'utf8');

    assert.ok(html.includes(`href="assets/logo.svg?v=${logoHash}"`));
    assert.ok(html.includes(`href="style.css?v=${cssHash}"`));
    assert.ok(html.includes(`src="main.js?v=${jsHash}"`));
    assert.ok(html.includes(`src="assets/icon.png?v=${iconHash}"`));
    assert.ok(html.includes(`srcset="assets/icon.png?v=${iconHash} 1x, assets/logo.svg?v=${logoHash} 2x"`));
    assert.ok(html.includes('<link rel="canonical" href="https://hyagent.ai/">'));
    assert.ok(html.includes('<!-- <script src="main.js"></script> -->'));
    assert.ok(html.includes('const tpl = `<link href="style.css"><use href="#ico-hya"/>`;'));
    assert.ok(html.includes('<a href="docs/">Docs</a>'));
    assert.ok(html.includes('<a href="schema/v3/config.json">Schema</a>'));
    assert.equal(readFileSync(path.join(dir, 'docs/index.html'), 'utf8'), '<link rel="stylesheet" href="../style.css">');

    // Updating a CSS-referenced asset changes both the asset hash and style.css hash.
    writeFileSync(path.join(dir, 'assets/logo.svg'), '<svg id="v2"></svg>');
    writeFileSync(path.join(dir, 'style.css'), '.hero { background: url("assets/logo.svg"); }\n');
    writeFileSync(path.join(dir, 'index.html'), '<link rel="stylesheet" href="style.css">');
    fingerprintPublicAssets(dir, dir);
    const nextCssHash = assetHash(path.join(dir, 'style.css'));
    assert.notEqual(nextCssHash, cssHash);
    assert.equal(readFileSync(path.join(dir, 'index.html'), 'utf8'), `<link rel="stylesheet" href="style.css?v=${nextCssHash}">`);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});
