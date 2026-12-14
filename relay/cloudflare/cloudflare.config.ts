import { defineConfig, exports } from "cf/config";

const domain = process.env.HYA_RELAY_DOMAIN;
export default defineConfig({
  worker: {
    name: process.env.HYA_RELAY_WORKER || "hya-relay",
    compatibilityDate: "2026-12-01",
    compatibilityFlags: ["enable_ctx_exports"],
    entrypoint: "worker.mjs",
    workersDev: !domain,
    previewUrls: false,
    domains: domain ? [domain] : [],
    exports: {
      Room: exports.durableObject({ storage: "sqlite" }),
    },
  },
});
