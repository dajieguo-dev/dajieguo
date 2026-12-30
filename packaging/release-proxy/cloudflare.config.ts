import { bindings, defineConfig, triggers } from "cf/config";

export default defineConfig({
	worker: {
		name: "dajieguo-releases",
		compatibilityDate: "2026-12-02",
		entrypoint: "src/index.ts",
		workersDev: false,
		triggers: [
			triggers.fetch({
				pattern: "dajieguo.dev/releases/*",
				zone: "dajieguo.dev",
			}),
			triggers.fetch({
				pattern: "www.dajieguo.dev/releases/*",
				zone: "dajieguo.dev",
			}),
			triggers.fetch({
				pattern: "dajieguo.dev/download/*",
				zone: "dajieguo.dev",
			}),
			triggers.fetch({
				pattern: "www.dajieguo.dev/download/*",
				zone: "dajieguo.dev",
			}),
			triggers.fetch({
				pattern: "download.dajieguo.dev/*",
				zone: "dajieguo.dev",
			}),
		],
		env: {
			GITHUB_REPO: bindings.text("dajieguo-dev/dajieguo"),
			PACKAGE_NAME: bindings.text("Dajieguo"),
			SITE: bindings.worker({
				worker: "dajieguo-site",
			}),
		},
	},
});
