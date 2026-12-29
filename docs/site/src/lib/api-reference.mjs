// Build the site view from gen-api's headings and tables. The source Markdown
// remains the canonical document for GitHub and Copy page.
const text = (value) => ({ type: 'text', value });
const link = (url, ...children) => ({ type: 'link', url, children });
const paragraph = (...children) => ({ type: 'paragraph', children });
const element = (hName, hProperties, children) => ({
  type: 'apiElement', data: { hName, hProperties }, children,
});
const value = (node) => node.value ?? node.children.map(value).join('');
// Generated names are protobuf identifiers, with a dot between service and RPC.
const slug = (name) => name.toLowerCase().replaceAll('.', '');
const fold = (id, label, body) => element('details',
  { id, className: ['guide-detail', 'api-detail'] },
  [element('summary', {}, [text(label)]), ...body]);

function serviceTable(table, service, names) {
  const [header, ...rows] = table.children;
  const panels = [['HTTP', 0, 1], ['gRPC', 0, 2], ['Messages', 0, 3, 4]];
  return element('div', { className: ['docs-tabs', 'api-bindings'], 'data-label': service + ' bindings' },
    panels.map(([label, ...columns]) => {
      const children = [header, ...rows].map((row, i) => ({
        ...row, children: columns.map((col) => {
          const cell = row.children[col];
          if (!i || col === 1 || col === 2) return cell;
          const name = col === 0 ? service + '.' + value(cell) : value(cell).replace(/^stream /, '');
          return names.has(name) ? { ...cell, children: [link('#' + slug(name), ...cell.children)] } : cell;
        }),
      }));
      return element('div', { id: 'api-' + slug(service) + '-' + label.toLowerCase(), 'data-tab': label },
        [{ ...table, align: columns.map((i) => table.align?.[i] ?? null), children }]);
    }));
}

export function formatApiReference(tree) {
  const nodes = tree.children;
  const contents = nodes.findIndex((n) => n.type === 'heading' && value(n) === 'Contents');
  if (contents < 0) return;
  const names = new Set(nodes.filter((n) => n.type === 'heading' && n.depth === 3).map(value));
  const signatures = new Map();
  const out = [
    paragraph(text('Look up HTTP routes, gRPC methods and message fields for Hya clients. '),
      link('../developers/protocol-and-sdk.md', text('Protocol & SDK')), text(' · '),
      link('./openapi.json', text('OpenAPI 3.1 schema'))),
    fold('api-conventions', 'Generation, pagination and wire conventions', nodes.slice(0, contents)),
    nodes[contents],
    element('div', { id: 'api-lookup', 'data-pagefind-ignore': '' }, []),
  ];
  let service;
  for (let i = contents + 1; i < nodes.length; i++) {
    const node = nodes[i];
    if (node.type === 'heading' && node.depth === 2) {
      service = /^Service (.+)$/.exec(value(node))?.[1];
    }
    if (node.type === 'heading' && node.depth === 3) {
      const name = value(node);
      const body = [...(signatures.get(name) ?? [])];
      while (nodes[i + 1] && !['heading', 'thematicBreak'].includes(nodes[i + 1].type)) {
        body.push(nodes[++i]);
      }
      out.push(fold(slug(name), name, body));
    } else if (service && node.type === 'table' && value(node.children[0]) === 'RPCHTTPgRPCRequestResponse') {
      // Some RPCs have a binding but no generated prose heading.
      const extra = [];
      for (const row of node.children.slice(1)) {
        const [method, http, grpc, request, response] = row.children;
        const name = service + '.' + value(method);
        const typeLink = (cell) => {
          const type = value(cell).replace(/^stream /, '');
          return names.has(type) ? link('#' + slug(type), ...cell.children) : text(value(cell));
        };
        const signature = [
          paragraph(...http.children, text(' · '), ...grpc.children),
          paragraph(typeLink(request), text(' → '), typeLink(response)),
        ];
        signatures.set(name, signature);
        if (!names.has(name)) {
          names.add(name);
          extra.push(fold(slug(name), name, signature));
        }
      }
      out.push(serviceTable(node, service, names), ...extra);
    } else if (i === contents + 1 && node.type === 'list') {
      out.push(element('div', { className: ['api-index'] }, [node]));
    } else {
      out.push(node);
    }
  }
  tree.children = out;
}
