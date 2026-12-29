import assert from 'node:assert/strict';
import path from 'node:path';
import test from 'node:test';
import {
  docsRoot,
  documentId,
  documentLinks,
  isDocumentation,
  resolveDocsBase,
  resolvePagesBase,
  rewriteLink,
  repository,
} from '../src/lib/paths.mjs';
import remarkDocs from '../src/lib/remark-docs.mjs';

const source = path.join(docsRoot, 'developers/contributing.md');

test('Hya is bold in prose without altering headings, code, URLs or existing emphasis', () => {
  const text = (value) => ({ type: 'text', value });
  const brand = { type: 'strong', children: [text('Hya')] };
  const unchanged = [
    { type: 'heading', depth: 2, children: [text('Hya')] },
    { type: 'inlineCode', value: 'Hya' },
    { type: 'code', value: 'Hya' },
    brand,
    text('HyaClient https://example.org/Hya'),
  ];
  const paragraph = { type: 'paragraph', children: [text('Hya and Hya.'), text('Hya')] };
  const tree = { type: 'root', children: [paragraph, ...structuredClone(unchanged)] };
  remarkDocs()(tree, { path: source });
  assert.deepEqual(paragraph.children, [brand, text(' and '), brand, text('.'), brand]);
  assert.deepEqual(tree.children.slice(1), unchanged);
});

test('resolvePagesBase and resolveDocsBase nest Starlight under /docs', () => {
  assert.equal(resolvePagesBase({}), '');
  assert.equal(resolveDocsBase({}), '/docs');
  assert.equal(resolvePagesBase({ PAGES_BASE: '/hya' }), '/hya');
  assert.equal(resolveDocsBase({ PAGES_BASE: '/hya' }), '/hya/docs');
  assert.equal(resolveDocsBase({ PAGES_BASE: '/' }), '/docs');
  assert.equal(resolveDocsBase({ DOCS_BASE: '/custom/docs/' }), '/custom/docs');
});

test('sidebar groups include pages loaded outside Starlight’s default content directory', () => {
  assert.ok(documentLinks('guide').some(({ slug }) => slug === 'guide/interactive'));
  assert.ok(documentLinks('advanced').some(({ slug }) => slug === 'advanced/automation'));
  assert.ok(documentLinks('developers').some(({ slug }) => slug === 'developers/contributing'));
});

test('README routes and links work at the root and under a Pages base path', () => {
  assert.equal(documentId('README.md'), 'index');
  assert.equal(documentId('protocol/README.md'), 'protocol/index');
  assert.equal(rewriteLink('../README.md', source), '/');
  assert.equal(rewriteLink('../README.md', source, '/hya'), '/hya/');
  assert.equal(rewriteLink('protocol-and-sdk.md#routes', source, '/hya/'), '/hya/developers/protocol-and-sdk/#routes');
  assert.equal(rewriteLink('../reference/cli.md?view=all#exec', source, '/hya'), '/hya/reference/cli/?view=all#exec');
  assert.equal(rewriteLink('native-abi.md', source, '/hya'), '/hya/developers/native-abi/');
});

test('assets and the OpenAPI schema remain downloadable on subpath deployments', () => {
  assert.equal(rewriteLink('../../public/install.md', source, '/docs'), '/docs/install.md');
  assert.equal(rewriteLink('../../public/install.md', source, '/hya/docs'), '/hya/docs/install.md');
  assert.equal(rewriteLink('../assets/hya-architecture.svg', source, '/hya'), '/hya/hya-architecture.svg');
  assert.equal(rewriteLink('../protocol/openapi.json', source, '/hya'), '/hya/protocol/openapi.json');
});

test('repository files, examples, templates, and archived notes link to their GitHub sources', () => {
  assert.equal(rewriteLink('../../Cargo.toml', source, '/hya'), `${repository}/blob/main/Cargo.toml`);
  assert.equal(rewriteLink('../examples/', source, '/hya'), `${repository}/tree/main/docs/examples`);
  assert.equal(rewriteLink('../examples/bundle.hya.md', source), `${repository}/blob/main/docs/examples/bundle.hya.md`);
  assert.equal(isDocumentation('changes/CHANGELOG_0.47.0.md'), false);
  assert.equal(isDocumentation('templates/plan.md'), false);
  assert.equal(isDocumentation('site/node_modules/example.md'), false);
});

test('external URLs and fragment-only links are preserved', () => {
  for (const url of ['https://example.com/a.md', 'mailto:dev@example.com', '//example.com', '#routes']) {
    assert.equal(rewriteLink(url, source, '/hya'), url);
  }
});

test('Markdown adaptation preserves code, rewrites references, and escapes Mermaid source', () => {
  const tree = { type: 'root', children: [
    { type: 'heading', depth: 1, children: [{ type: 'text', value: 'Overview' }] },
    { type: 'definition', identifier: 'guide', url: '../reference/cli.md' },
    { type: 'code', lang: 'sh', value: 'cat ../reference/cli.md' },
    { type: 'code', lang: 'mermaid', value: 'A["<script>&"] --> B' },
  ] };
  remarkDocs({ base: '/hya' })(tree, { path: source });
  assert.equal(tree.children.length, 3);
  assert.equal(tree.children[0].url, '/hya/reference/cli/');
  assert.equal(tree.children[1].value, 'cat ../reference/cli.md');
  assert.equal(tree.children[2].type, 'html');
  assert.match(tree.children[2].value, /&lt;script&gt;&amp;/);
});
