// Builds the prover into the wallet app's dist/private/, after the app's
// own build (web/build.mjs empties dist/ first). The app's server sends it,
// and the app that frames it, with cross-origin isolation, which the
// prover's threads need.
import { defineConfig } from "vite";

const isolation = { "Cross-Origin-Opener-Policy": "same-origin", "Cross-Origin-Embedder-Policy": "require-corp" };

export default defineConfig({
  root: new URL(".", import.meta.url).pathname,
  base: "/private/",
  publicDir: false,
  build: {
    outDir: new URL("../../web/dist/private", import.meta.url).pathname,
    emptyOutDir: true,
    target: "esnext",
  },
  optimizeDeps: {
    exclude: ["@aztec/bb.js", "@noir-lang/noir_js", "@noir-lang/acvm_js", "@noir-lang/noirc_abi"],
    esbuildOptions: { target: "esnext" },
  },
  worker: { format: "es" },
  server: { headers: isolation },
  preview: { headers: isolation },
});
