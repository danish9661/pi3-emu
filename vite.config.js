import { defineConfig } from 'vite';
import { readFileSync } from 'node:fs';
import { fileURLToPath } from 'node:url';
import { dirname, join } from 'node:path';

// Build revision baked into the bundle. The precomputed pi-linux snapshot
// (public/snapshots/) is generated against one specific pi-cpu wasm build;
// the core's own fingerprint does NOT cover Rust/core changes (M133), so
// main.js only auto-restores the blob when this rev matches the manifest's
// `coreRev`. A mismatch means "cold boot" — always correct, just slower.
// `dev` is the safe fallback outside a git checkout / on tooling failure.
const ROOT = dirname(fileURLToPath(import.meta.url));
function buildRev() {
  try {
    // An explicit snapshot-format revision, NOT the git HEAD: every commit
    // would otherwise invalidate the precomputed blob. Bump this file only
    // when the core state layout/ABI changes enough that the saved VM must
    // be regenerated (scripts/make-default-snapshot.mjs).
    return readFileSync(join(ROOT, 'scripts', 'snapshot-rev.txt'), 'utf8').trim() || 'dev';
  } catch (_) {
    return 'dev';
  }
}
const PI3_BUILD_REV = buildRev();

// Cross-Origin Isolation (COI) headers. The qemu-wasm Linux engine uses
// SharedArrayBuffer (pthread build), which requires the page to be
// cross-origin isolated. A same-origin <iframe> can only be isolated when its
// parent is too, so we isolate the whole app here. The per-page
// coi-serviceworker.js in public/linux/ then sees crossOriginIsolated already
// true and becomes a no-op (it remains the fallback for static hosts that
// don't send these headers).
const COI_HEADERS = {
  'Cross-Origin-Opener-Policy': 'same-origin',
  'Cross-Origin-Embedder-Policy': 'require-corp',
};

function coiHeadersPlugin() {
  const set = (req, res, next) => {
    for (const k in COI_HEADERS) res.setHeader(k, COI_HEADERS[k]);
    next();
  };
  return {
    name: 'coi-headers',
    configureServer(server) {
      server.middlewares.use(set);
    },
    configurePreviewServer(server) {
      server.middlewares.use(set);
    },
  };
}

export default defineConfig({
  base: './',
  define: {
    __PI3_BUILD_REV__: JSON.stringify(PI3_BUILD_REV),
  },
  plugins: [coiHeadersPlugin()],
});
