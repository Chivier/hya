# Hya website

GitHub Actions publishes the landing page, docs and a byte-for-byte copy of
`scripts/hya-install.sh` to GitHub Pages. Keep the Pages custom domain **unset**.
The Worker reads from `https://chrono-foundry.github.io/hya/` and serves the
site at `https://hyagent.ai/`. Binding the domain directly to Pages would
redirect the Worker back to itself and break the independent installer.

Only Worker or domain changes need a Cloudflare deployment. From this directory,
use a Cloudflare login with Workers Scripts and Routes write access in the
account that owns the zone. Set `CLOUDFLARE_ACCOUNT_ID` if you have several accounts.

```sh
npm ci
npx cf deploy --dry-run
npx cf deploy
```

The separate Cloudflare redirect rule for `get.hyagent.ai` routes `/` and
`/install.sh` to `https://raw.githubusercontent.com/chrono-foundry/hya/main/scripts/hya-install.sh`
with HTTP 302. To check both paths after the Pages deployment and cache refresh,
run from the repository root:

```sh
curl -fsSL https://get.hyagent.ai/install.sh | cmp - scripts/hya-install.sh
curl -fsS https://chrono-foundry.github.io/hya/install.sh | cmp - scripts/hya-install.sh
```
