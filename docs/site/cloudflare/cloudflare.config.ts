import { defineConfig } from "cf/config";

export default defineConfig({
	worker: {
		name: "hya-site",
		compatibilityDate: "2026-12-01",
		entrypoint: "worker.mjs",
		workersDev: false,
		previewUrls: false,
		domains: [
			"hyagent.ai",
			"www.hyagent.ai",
		],
	},
});
