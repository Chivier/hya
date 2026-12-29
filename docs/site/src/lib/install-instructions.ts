import guide from '../../../../public/install.md?raw';

// Keep the copy button and the two published Markdown endpoints identical.
const preflight = `Also check for overrides that change the target, runtime or verification inputs:

- Target and update state: HYA_TARGET, HYA_INSTALL_CURRENT_PREFIX, HYA_SHA256SUMS_FILE.
- Bun: HYA_BUN_PATH, HYA_REUSE_BUN_PATH, HYA_BUN_RELEASES_URL, HYA_BUN_SHA256.
- OpenTUI: HYA_OPENTUI_PATH, HYA_REUSE_OPENTUI_PATH, HYA_OPENTUI_TARBALL_URL, HYA_OPENTUI_SHA256.

If an override conflicts with the intended platform or source, or you cannot verify its purpose, stop. Report only variable names. Do not print values or silently unset overrides.`;

export default guide.replace(/^## 3\. Install once/m, preflight + '\n\n$&');
