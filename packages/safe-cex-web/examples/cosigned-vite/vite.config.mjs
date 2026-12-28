import { defineConfig } from 'vite';

export default defineConfig({
  root: import.meta.dirname,
  resolve: {
    // The released wasm covers exactly the venues this loader imports.
    alias: { '@tealstreet/safe-cex-wasm/engine': '@tealstreet/safe-cex-wasm/engine/beta-web' },
  },
  build: { target: 'esnext' },
});
