import { createHash } from 'node:crypto';
import { existsSync, readdirSync, readFileSync, statSync, writeFileSync } from 'node:fs';
import path from 'node:path';

const EXTERNAL_RE = /^(?:[a-z][a-z\d+.-]*:|\/\/|#)/i;
const SKIP_LINK_RELS = new Set(['canonical', 'alternate', 'preconnect', 'dns-prefetch', 'author', 'license', 'help', 'next', 'prev']);
const NON_ASSET_TAGS = new Set(['a', 'area', 'base', 'form']);
const TAG_ATTRS_PAT = `(?:[^>"']|"[^"]*"|'[^']*')*`;
const HTML_TOKEN_RE = new RegExp(
  `<!--[\\s\\S]*?-->|<(script|style)\\b(${TAG_ATTRS_PAT})>([\\s\\S]*?)<\\/\\1>|<([a-zA-Z][\\w:-]*)(${TAG_ATTRS_PAT})>`,
  'gi',
);
const ATTR_RE = /\b(href|src|poster|srcset)(\s*=\s*)(["'])([^"']*)\3/gi;
const REL_RE = /\brel\s*=\s*(?:["']([^"']*)["']|([^\s>]+))/i;
const CSS_TOKEN_RE = /\/\*[\s\S]*?\*\/|url\(\s*(['"]?)([^'")]+)\1\s*\)/gi;

export function assetHash(filePath) {
  return createHash('sha256').update(readFileSync(filePath)).digest('hex').slice(0, 12);
}

function isWithinRoot(target, root) {
  const rel = path.relative(root, target);
  return rel !== '' && !rel.startsWith('..') && !path.isAbsolute(rel);
}

function appendAssetVersion(rawUrl, fromDir, pagesDist, hashCache) {
  const trimmed = rawUrl.trim();
  if (!trimmed || EXTERNAL_RE.test(trimmed)) return rawUrl;

  const [, pathname = '', query = '', fragment = ''] = trimmed.match(/^([^?#]*)(\?[^#]*)?(#.*)?$/) || [];
  if (!pathname || pathname.startsWith('/')) return rawUrl;
  if (/(?:^\?|&)v=/.test(query)) return rawUrl;

  const target = path.resolve(fromDir, decodeURI(pathname));
  if (!isWithinRoot(target, pagesDist)) return rawUrl;
  const relFromDist = path.relative(pagesDist, target).split(path.sep).join('/');
  if (relFromDist === 'docs' || relFromDist.startsWith('docs/')) return rawUrl;
  if (!existsSync(target) || !statSync(target).isFile()) return rawUrl;
  if (path.extname(target).toLowerCase() === '.html') return rawUrl;

  let digest = hashCache.get(target);
  if (!digest) {
    digest = assetHash(target);
    hashCache.set(target, digest);
  }
  const nextQuery = query ? `${query}&v=${digest}` : `?v=${digest}`;
  return `${pathname}${nextQuery}${fragment}`;
}

function rewriteSrcset(value, fromDir, pagesDist, hashCache) {
  return value
    .split(',')
    .map((entry) => {
      const match = entry.match(/^(\s*)(\S+)([\s\S]*)$/);
      if (!match) return entry;
      const [, lead, url, rest] = match;
      return `${lead}${appendAssetVersion(url, fromDir, pagesDist, hashCache)}${rest}`;
    })
    .join(',');
}

function shouldSkipTag(tagName, attrs) {
  const lower = tagName.toLowerCase();
  if (NON_ASSET_TAGS.has(lower)) return true;
  if (lower === 'link') {
    const relMatch = attrs.match(REL_RE);
    const relValue = (relMatch?.[1] ?? relMatch?.[2] ?? '').toLowerCase();
    const tokens = relValue.split(/\s+/).filter(Boolean);
    if (tokens.some((tok) => SKIP_LINK_RELS.has(tok))) return true;
  }
  return false;
}

function rewriteTagAttrs(tagName, attrs, fromDir, pagesDist, hashCache) {
  if (!attrs || shouldSkipTag(tagName, attrs)) return attrs;
  return attrs.replace(ATTR_RE, (full, attrName, eq, quote, value) => {
    const rewritten =
      attrName.toLowerCase() === 'srcset'
        ? rewriteSrcset(value, fromDir, pagesDist, hashCache)
        : appendAssetVersion(value, fromDir, pagesDist, hashCache);
    return `${attrName}${eq}${quote}${rewritten}${quote}`;
  });
}

export function fingerprintCssText(cssText, fromDir, pagesDist, hashCache = new Map()) {
  return cssText.replace(CSS_TOKEN_RE, (match, quote, rawUrl) => {
    if (rawUrl === undefined) return match;
    const rewritten = appendAssetVersion(rawUrl, fromDir, pagesDist, hashCache);
    return rewritten === rawUrl ? match : `url(${quote}${rewritten}${quote})`;
  });
}

export function fingerprintHtmlText(htmlText, fromDir, pagesDist, hashCache = new Map()) {
  return htmlText.replace(HTML_TOKEN_RE, (match, rawTag, rawAttrs, rawBody, tag, attrs) => {
    if (rawTag) {
      return `<${rawTag}${rewriteTagAttrs(rawTag, rawAttrs, fromDir, pagesDist, hashCache)}>${rawBody}</${rawTag}>`;
    }
    if (tag && attrs) {
      return `<${tag}${rewriteTagAttrs(tag, attrs, fromDir, pagesDist, hashCache)}>`;
    }
    return match;
  });
}

export function fingerprintPublicAssets(pagesDist, publicRoot = pagesDist) {
  const resolvedDist = path.resolve(pagesDist);
  const resolvedPublic = path.resolve(publicRoot);
  const files = readdirSync(resolvedPublic, { recursive: true })
    .map((entry) => entry.split(path.sep).join('/'))
    .filter((rel) => rel !== 'docs' && !rel.startsWith('docs/'))
    .sort();

  const hashCache = new Map();

  for (const rel of files) {
    if (!rel.endsWith('.css')) continue;
    const cssPath = path.join(resolvedDist, rel);
    if (!existsSync(cssPath) || !statSync(cssPath).isFile()) continue;
    const original = readFileSync(cssPath, 'utf8');
    const updated = fingerprintCssText(original, path.dirname(cssPath), resolvedDist, hashCache);
    if (updated !== original) {
      writeFileSync(cssPath, updated);
      hashCache.delete(cssPath);
    }
  }

  for (const rel of files) {
    if (!rel.endsWith('.html')) continue;
    const htmlPath = path.join(resolvedDist, rel);
    if (!existsSync(htmlPath) || !statSync(htmlPath).isFile()) continue;
    const original = readFileSync(htmlPath, 'utf8');
    const updated = fingerprintHtmlText(original, path.dirname(htmlPath), resolvedDist, hashCache);
    if (updated !== original) {
      writeFileSync(htmlPath, updated);
    }
  }
}
