import assert from 'node:assert/strict';
import { existsSync, readdirSync, readFileSync, statSync } from 'node:fs';
import path from 'node:path';
import { repoRoot, resolveDocsBase, resolvePagesBase } from '../src/lib/paths.mjs';
import { assetHash } from './fingerprint-assets.mjs';

const pagesOutput = path.resolve('dist-pages');
const docsOutput = path.join(pagesOutput, 'docs');
const pagesBase = resolvePagesBase();
const docsBase = resolveDocsBase().replace(/\/$/, '');

assert.ok(existsSync(path.join(pagesOutput, 'index.html')), 'Missing root landing page dist-pages/index.html');

assert.deepEqual(
  readFileSync(path.join(pagesOutput, 'install.sh')),
  readFileSync(path.join(repoRoot, 'scripts/hya-install.sh')),
  'GitHub Pages must publish the release installer unchanged',
);

const instructions = readFileSync(path.join(docsOutput, 'install.md'), 'utf8');
const installer = readFileSync(path.join(repoRoot, 'scripts/hya-install.sh'), 'utf8');
const documented = new Set(instructions.match(/\bHYA_[A-Z0-9_]+/g));
for (const variable of new Set(installer.match(/\bHYA_[A-Z0-9_]+/g))) {
  assert.ok(documented.has(variable), `Agent preflight missing ${variable}`);
}
for (const output of [pagesOutput, docsOutput]) {
  assert.equal(readFileSync(path.join(output, 'install.md'), 'utf8'), instructions,
    'The site and standalone docs must serve the same agent instructions');
}

// 1. Verify root landing page & public/blog HTML pages, local assets, and fingerprinting
const publicHtmlFiles = readdirSync(pagesOutput, { recursive: true })
  .map((f) => f.split(path.sep).join('/'))
  .filter((f) => f.endsWith('.html') && !f.startsWith('docs/'))
  .sort();
assert.ok(publicHtmlFiles.includes('blog/index.html'), 'Missing Blog index page dist-pages/blog/index.html');

const brokenLanding = [];
for (const htmlRel of publicHtmlFiles) {
  const htmlFull = path.join(pagesOutput, htmlRel);
  const htmlDir = path.dirname(htmlFull);
  const htmlText = readFileSync(htmlFull, 'utf8').replace(/<!--[\s\S]*?-->/g, '');
  for (const [, rawUrl] of htmlText.matchAll(/(?:href|src)="([^"#?]+)(?:[?#][^"]*)?"/g)) {
    if (/^(?:[a-z][a-z\d+.-]*:|\/\/)/i.test(rawUrl)) continue;
    const target = rawUrl.startsWith('/')
      ? path.join(pagesOutput, decodeURI(rawUrl.slice(pagesBase.length).replace(/^\//, '')))
      : path.resolve(htmlDir, decodeURI(rawUrl));
    const exists = existsSync(target) && (statSync(target).isFile() || existsSync(path.join(target, 'index.html')));
    if (!exists) brokenLanding.push(`${htmlRel}: ${rawUrl}`);
  }
}
assert.deepEqual(brokenLanding, [], `Broken public page links:\n${brokenLanding.join('\n')}`);

const landingHtml = readFileSync(path.join(pagesOutput, 'index.html'), 'utf8').replace(/<!--[\s\S]*?-->/g, '');
assert.ok(landingHtml.includes('href="docs/"'), 'Root landing page must link to docs/');
assert.ok(landingHtml.includes('href="blog/"'), 'Root landing page must link to blog/');
const cssDigest = assetHash(path.join(pagesOutput, 'style.css'));
const jsDigest = assetHash(path.join(pagesOutput, 'main.js'));
assert.ok(
  landingHtml.includes(`href="style.css?v=${cssDigest}"`),
  'Root landing page must fingerprint style.css with its content hash',
);
assert.ok(
  landingHtml.includes(`src="main.js?v=${jsDigest}"`),
  'Root landing page must fingerprint main.js with its content hash',
);
const blogIndexHtml = readFileSync(path.join(pagesOutput, 'blog/index.html'), 'utf8');
assert.ok(
  blogIndexHtml.includes(`href="../style.css?v=${cssDigest}"`),
  'Blog index page must fingerprint ../style.css with its content hash',
);

// 2. Verify Starlight documentation pages, navigation, assets, OpenAPI, and Pagefind
const htmlFiles = readdirSync(docsOutput, { recursive: true }).filter((file) => file.endsWith('.html'));
assert.ok(htmlFiles.length >= 28, 'Expected the documentation pages to be rendered');
assert.ok(existsSync(path.join(docsOutput, 'pagefind/pagefind.js')), 'Missing production search index');
JSON.parse(readFileSync(path.join(docsOutput, 'protocol/openapi.json'), 'utf8'));

const brokenDocs = [];
const docsHome = readFileSync(path.join(docsOutput, 'index.html'), 'utf8');
assert.ok(docsHome.includes(`href="${docsBase}/install.md"`), 'Missing agent guide on Docs Home');
const previousSections = {
  'index.html': ['get-started', 'everyday-guides', 'advanced--operations', 'reference', 'extending--developing'],
  'getting-started/introduction/index.html': ['local-first-and-private-by-design',
    'terminal-and-browser-backed-by-one-local-server', 'what-makes-hya-different-in-daily-work'],
  'getting-started/quickstart/index.html': ['2-connect-a-model'],
};
for (const [file, ids] of Object.entries(previousSections)) {
  const html = readFileSync(path.join(docsOutput, file), 'utf8');
  for (const id of ids) {
    assert.equal(html.split(` id="${id}"`).length, 2, `Missing or duplicate legacy anchor: ${file}#${id}`);
  }
}
for (const file of htmlFiles) {
  if (file !== '404.html') {
    const route = file.split(path.sep).join('/').replace(/index\.html$/, '');
    assert.ok(docsHome.includes(`href="${docsBase}/${route}"`), `Page missing from navigation: ${file}`);
  }
  const html = readFileSync(path.join(docsOutput, file), 'utf8');
  for (const [, url] of html.matchAll(/(?:href|src)="([^"#?]+)(?:[?#][^"]*)?"/g)) {
    if (!url.startsWith('/') || url.startsWith('//')) continue;
    assert.ok(url.startsWith(`${docsBase}/`), `${file}: URL escapes docs base path: ${url}`);
    const target = path.join(docsOutput, decodeURI(url.slice(docsBase.length)));
    const exists = existsSync(target) && (statSync(target).isFile() || existsSync(path.join(target, 'index.html')));
    if (!exists) brokenDocs.push(`${file}: ${url}`);
  }
}
assert.deepEqual(brokenDocs, [], `Broken local documentation links:\n${brokenDocs.join('\n')}`);
console.log(`Verified root landing page + ${htmlFiles.length} Starlight HTML pages, local links, assets, OpenAPI, and Pagefind search.`);
