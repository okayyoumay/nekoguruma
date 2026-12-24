import { defineConfig } from 'vite';

// The server sends a Content-Security-Policy that allows same-origin files only, so the build
// must emit no inline script or style and no `data:` asset.
export default defineConfig({
  base: '/',
  build: {
    target: 'baseline-widely-available',
    modulePreload: { polyfill: false },
    assetsInlineLimit: 0,
  },
});
