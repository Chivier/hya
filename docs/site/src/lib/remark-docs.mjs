import { SKIP, visit } from 'unist-util-visit';
import { docsRoot, rewriteLink } from './paths.mjs';
import path from 'node:path';
import { formatApiReference } from './api-reference.mjs';

function adaptHome(tree) {
  // Keep links to the original directory sections on their new index entries.
  const sections = new Map([
    ['getting-started/introduction.md', 'get-started'],
    ['guide/overview.md', 'everyday-guides'],
    ['advanced/overview.md', 'advanced--operations'],
    ['reference/overview.md', 'reference'],
    ['developers/overview.md', 'extending--developing'],
  ]);
  visit(tree, 'listItem', (item) => {
    const first = item.children[0]?.children?.[0];
    const id = first?.type === 'link' && sections.get(first.url);
    if (id) item.data = { hProperties: { id } };
  });
  const hero = tree.children.find((node) => node.type === 'paragraph' &&
    node.children.some((child) => child.url === 'getting-started/installation.md'));
  hero?.children.push(
    { type: 'text', value: ' ' },
    { type: 'link', url: '../public/install.md', children: [{ type: 'text', value: 'For AI agents ↗' }] },
  );
}

export default function remarkDocs({ base = '/' } = {}) {
  return (tree, file) => {
    // Starlight supplies the page H1 from the collection title.
    const heading = tree.children.findIndex((node) => node.type === 'heading' && node.depth === 1);
    if (heading !== -1) tree.children.splice(heading, 1);
    if (file.path && path.relative(docsRoot, file.path) === 'README.md') adaptHome(tree);
    if (file.path?.replaceAll('\\', '/').endsWith('/protocol/api-reference.md')) {
      formatApiReference(tree);
    }
    visit(tree, (node) => {
      if (['link', 'image', 'definition'].includes(node.type)) {
        node.url = rewriteLink(node.url, file.path, base);
      }
      if (node.type === 'code' && node.lang === 'mermaid') {
        node.type = 'html';
        node.value = `<pre class="mermaid">${node.value
          .replaceAll('&', '&amp;').replaceAll('<', '&lt;').replaceAll('>', '&gt;')}</pre>`;
      } else if (node.type === 'code' && node.lang && !node.meta) {
        if (node.lang === 'text' && /^(?:hya\s|\/[a-z][\w:-]*(?:\s|$))/.test(node.value.trimStart())) {
          node.meta = 'frame=terminal';
        } else if (!['sh', 'bash', 'powershell', 'shell', 'zsh', 'console'].includes(node.lang)) {
          node.meta = 'title="Example"';
        }
      }
    });

    // Emphasize the product name only in prose, after rewriting link destinations.
    visit(tree, (node, index, parent) => {
      if (node.type === 'heading' || node.type === 'strong') return SKIP;
      if (node.type !== 'text' || !node.value.includes('Hya')) return;
      const parts = node.value.split(/(https?:\/\/\S+|\bHya\b)/);
      if (!parts.includes('Hya')) return;
      const children = parts.filter(Boolean).map((value) => {
        const text = { type: 'text', value };
        return value === 'Hya' ? { type: 'strong', children: [text] } : text;
      });
      parent.children.splice(index, 1, ...children);
      return [SKIP, index + children.length];
    });

    // Keep native column sizing and scroll wide tables inside the article.
    visit(tree, 'table', (table, index, parent) => {
      parent.children[index] = {
        type: 'tableWrapper',
        data: { hName: 'div', hProperties: { className: ['docs-table'] } },
        children: [table],
      };
      return SKIP;
    });
  };
}
