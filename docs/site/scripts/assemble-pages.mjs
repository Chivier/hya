import { cpSync, existsSync, mkdirSync, readdirSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import path from 'node:path';
import { repoRoot } from '../src/lib/paths.mjs';
import { fingerprintPublicAssets } from './fingerprint-assets.mjs';

const docsDist = path.resolve('dist');
const pagesDist = path.resolve('dist-pages');
const publicRoot = path.join(repoRoot, 'public');

if (!existsSync(docsDist)) {
  throw new Error(`Missing Starlight build output at ${docsDist}`);
}
if (!existsSync(path.join(publicRoot, 'index.html'))) {
  throw new Error(`Missing landing page at ${path.join(publicRoot, 'index.html')}`);
}

rmSync(pagesDist, { recursive: true, force: true });
mkdirSync(pagesDist, { recursive: true });

cpSync(publicRoot, pagesDist, { recursive: true });
fingerprintPublicAssets(pagesDist, publicRoot);
cpSync(docsDist, path.join(pagesDist, 'docs'), { recursive: true });
cpSync(path.join(docsDist, 'install.md'), path.join(pagesDist, 'install.md'));

// Publish the release installer verbatim, independent of the custom domains.
cpSync(path.join(repoRoot, 'scripts/hya-install.sh'), path.join(pagesDist, 'install.sh'));

// The Worker serves these same files at the domain root. Move browser visits
// to old Pages links, preserving deep links without redirecting the installer.
const redirect = `<script>
if (location.hostname === 'chrono-foundry.github.io' && location.pathname.startsWith('/hya/')) {
  location.replace('https://hyagent.ai' + location.pathname.slice(4) + location.search + location.hash);
}
</script>`;
for (const file of readdirSync(pagesDist, { recursive: true })) {
  if (!file.endsWith('.html')) continue;
  const output = path.join(pagesDist, file);
  const html = readFileSync(output, 'utf8');
  writeFileSync(output, html.replace('<head>', '<head>' + redirect));
}

console.log(`Assembled GitHub Pages artifact in ${pagesDist} (/ -> public/, /docs/ -> Starlight).`);
