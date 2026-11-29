// Browser-side snapshot store for pi-cpu (pi-linux whole-VM save/restore).
//
// IMPORTANT — wiring contract for src/main.js:
//   * `import './snapshot.js'` (or `import { Pi3Snap } ...`) MUST run before
//     `bootPiLinux()` is called, so globalThis.Pi3Snap exists by the time the
//     snapshot buttons are wired up. This file is a plain module with no
//     imports of its own, so it cannot create a cycle with main.js.
//   * Restoring is NOT a cold boot. Any status line / toast / log entry must
//     say "restored from snapshot" (and ideally the saved instruction count),
//     never "booted"/"cold boot" — the guest resumes mid-session with its
//     filesystem and shell state intact. This module only stores bytes; it
//     deliberately does not decide how the UI labels the event.
//
// Attribution: the save-and-hand-back-to-the-emulator pattern follows the
// sbc-emu decision record decisions.md D4 (BSD-3-Clause). Storage schema and
// code here are original to pi3-emu.
//
// API (globalThis.Pi3Snap):
//   open()            -> Promise<IDBDatabase|null>   (null when IDB missing)
//   save(name, bytes) -> Promise<void>
//   load(name)        -> Promise<Uint8Array|null>
//   list()            -> Promise<string[]>
//   clear(name)       -> Promise<void>               (delete ONE snapshot)
// Extras used by the toolbar: meta(name), clearAll(), available().
//
// All methods degrade gracefully when IndexedDB is unavailable (private mode,
// sandboxed iframe, hardened browser): save/clear resolve as no-ops, load
// resolves null, list resolves []. Never throws at call sites.

(function () {
  'use strict';

  const DB_NAME = 'pi3emu';
  const DB_VERSION = 1;
  const STORE = 'snap';

  let openPromise = null;

  function available() {
    try {
      return typeof indexedDB !== 'undefined' && indexedDB !== null;
    } catch (_) {
      return false;
    }
  }

  function open() {
    if (!available()) return Promise.resolve(null);
    if (openPromise) return openPromise;
    openPromise = new Promise((resolve) => {
      let req;
      try {
        req = indexedDB.open(DB_NAME, DB_VERSION);
      } catch (_) {
        resolve(null);
        return;
      }
      req.onupgradeneeded = function () {
        try {
          const db = req.result;
          if (!db.objectStoreNames.contains(STORE)) db.createObjectStore(STORE);
        } catch (_) { /* leave open() to fail via onerror below */ }
      };
      req.onsuccess = function () {
        const db = req.result;
        // A concurrent tab could have closed/handled the connection; keep a
        // single shared handle but recover if it later errors.
        db.onversionchange = function () {
          try { db.close(); } catch (_) {}
          openPromise = null;
        };
        resolve(db);
      };
      req.onerror = function () {
        openPromise = null;
        resolve(null);
      };
      req.onblocked = function () {
        // Do not hang forever: report unavailable and let the next call retry.
        openPromise = null;
        resolve(null);
      };
    });
    return openPromise;
  }

  function asBytes(bytes) {
    if (bytes instanceof Uint8Array) return bytes;
    if (bytes instanceof ArrayBuffer) return new Uint8Array(bytes);
    if (Array.isArray(bytes)) return new Uint8Array(bytes);
    // wasm-bindgen Vec<u8> results are Uint8Array; a typed-array view from
    // another realm still satisfies ArrayBuffer.isView.
    if (bytes && typeof bytes === 'object' && ArrayBuffer.isView(bytes)) {
      return new Uint8Array(bytes.buffer, bytes.byteOffset, bytes.byteLength);
    }
    throw new TypeError('Pi3Snap.save: bytes must be a Uint8Array or ArrayBuffer');
  }

  function tx(db, mode) {
    return db.transaction(STORE, mode).objectStore(STORE);
  }

  function idbRequest(request) {
    return new Promise((resolve, reject) => {
      request.onsuccess = function () { resolve(request.result); };
      request.onerror = function () { reject(request.error); };
    });
  }

  async function save(name, bytes) {
    if (!available()) return;
    const db = await open();
    if (!db) return;
    const data = asBytes(bytes);
    // Copy into an ArrayBuffer: structured clone of a standalone buffer is
    // the most portable representation across IndexedDB implementations.
    const copy = data.buffer.slice(data.byteOffset, data.byteOffset + data.byteLength);
    const record = { bytes: copy, savedAt: Date.now(), size: data.byteLength };
    try {
      const t = db.transaction(STORE, 'readwrite');
      t.objectStore(STORE).put(record, String(name));
      await new Promise((resolve, reject) => {
        t.oncomplete = function () { resolve(); };
        t.onerror = function () { reject(t.error); };
        t.onabort = function () { reject(t.error || new Error('snapshot tx aborted')); };
      });
    } catch (_) {
      // Quota / private-mode failures are non-fatal to the emulator.
    }
  }

  async function load(name) {
    if (!available()) return null;
    const db = await open();
    if (!db) return null;
    try {
      const rec = await idbRequest(tx(db, 'readonly').get(String(name)));
      if (!rec) return null;
      const b = rec.bytes;
      if (b instanceof ArrayBuffer) return new Uint8Array(b);
      if (b instanceof Uint8Array) return b;
      if (b && ArrayBuffer.isView(b)) {
        return new Uint8Array(b.buffer, b.byteOffset, b.byteLength);
      }
      return null;
    } catch (_) {
      return null;
    }
  }

  async function meta(name) {
    if (!available()) return null;
    const db = await open();
    if (!db) return null;
    try {
      const rec = await idbRequest(tx(db, 'readonly').get(String(name)));
      if (!rec) return null;
      return { savedAt: rec.savedAt || 0, size: rec.size || 0 };
    } catch (_) {
      return null;
    }
  }

  async function list() {
    if (!available()) return [];
    const db = await open();
    if (!db) return [];
    try {
      const store = tx(db, 'readonly');
      if (typeof store.getAllKeys === 'function') {
        const keys = await idbRequest(store.getAllKeys());
        return (keys || []).filter((k) => typeof k === 'string').sort();
      }
      // Older engines: cursor fallback.
      return await new Promise((resolve) => {
        const out = [];
        const cur = store.openCursor();
        cur.onsuccess = function () {
          const c = cur.result;
          if (!c) { resolve(out.sort()); return; }
          if (typeof c.key === 'string') out.push(c.key);
          c.continue();
        };
        cur.onerror = function () { resolve(out.sort()); };
      });
    } catch (_) {
      return [];
    }
  }

  async function clear(name) {
    if (!available()) return;
    const db = await open();
    if (!db) return;
    try {
      const t = db.transaction(STORE, 'readwrite');
      t.objectStore(STORE).delete(String(name));
      await new Promise((resolve) => {
        t.oncomplete = function () { resolve(); };
        t.onerror = function () { resolve(); };
        t.onabort = function () { resolve(); };
      });
    } catch (_) { /* non-fatal */ }
  }

  async function clearAll() {
    if (!available()) return;
    const db = await open();
    if (!db) return;
    try {
      const t = db.transaction(STORE, 'readwrite');
      t.objectStore(STORE).clear();
      await new Promise((resolve) => {
        t.oncomplete = function () { resolve(); };
        t.onerror = function () { resolve(); };
        t.onabort = function () { resolve(); };
      });
    } catch (_) { /* non-fatal */ }
  }

  const api = { open, save, load, list, clear, clearAll, meta, available };
  globalThis.Pi3Snap = api;

  // ESM consumers may prefer a named import; both styles share one instance.
  if (typeof module !== 'undefined' && module.exports) module.exports = api;
})();

export const Pi3Snap = globalThis.Pi3Snap;
export default globalThis.Pi3Snap;
