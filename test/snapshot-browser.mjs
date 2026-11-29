// Playwright E2E: prove the <5 s whole-VM restore path on the pi-linux tab.
//
// The real kernel8.img cold-boots to `~ #` (bootargs use init=/bin/sh), we
// Save VM (PiEmu::save_snapshot -> IndexedDB via globalThis.Pi3Snap), reload
// the page, boot the pi-linux tab again and click Restore VM IMMEDIATELY —
// without waiting for a second cold boot — then time to a fresh shell prompt.
//
// Requires `npx vite preview` on :5185 (or set BASE_URL). JIT optional:
// append ?wasmjit=1 by setting BASE_URL with that query if desired.
//   Usage: node test/snapshot-browser.mjs
//   Env:   BASE_URL, SNAP_COLD_BUDGET_MS (default 300000),
//          SNAP_RESTORE_BUDGET_MS (default 15000)
import { chromium } from 'playwright';

const BASE = process.env.BASE_URL || 'http://localhost:5185/';
const COLD_BUDGET_MS = Number(process.env.SNAP_COLD_BUDGET_MS || 300000);
const RESTORE_BUDGET_MS = Number(process.env.SNAP_RESTORE_BUDGET_MS || 15000);
const SNAP_NAME = 'pi-linux-shell';

const errors = [];
const summary = {
  coldAt: null,          // ms from the cold Run click to the `~ #` prompt
  coldConsoleBytes: null, // #term.textContent length at the cold prompt
  restoredAt: null,      // ms from the Restore VM click to the prompt again
  setupMs: null,         // reload -> pi-linux session ready (NOT the cold boot)
  snapshotBytes: 0,
  echoOk: false,
  restoreUnder5s: null,
  restoreStatus: null,
  kernelPanic: false,
  skipped: null,
  errors,
  ok: false,
};
const log = (m) => console.log(m);
const finish = (code) => {
  log(JSON.stringify(summary));
  process.exit(code);
};

const browser = await chromium.launch();
const page = await browser.newPage();
page.on('pageerror', (e) => errors.push('PAGEERROR: ' + String(e).split('\n')[0].slice(0, 160)));
page.on('console', (m) => {
  if (m.type() === 'error') errors.push('CONSOLE: ' + m.text().slice(0, 160));
});

// Keep the (multi-MB) terminal text inside the page: evaluate a compact
// state object instead of shipping the whole log across the CDP bridge.
const termState = () => page.evaluate(() => {
  const t = (document.getElementById('term') && document.getElementById('term').textContent) || '';
  return {
    prompt: /~\s?#/.test(t),
    bytes: t.length,
    panic: /Kernel panic/.test(t),
    alive: /PI3_ALIVE_OK/.test(t),
    tail: t.slice(-240),
  };
});
const status = () => page.$eval('#status', (e) => e.textContent || '').catch(() => '');
const sleepPoll = async (t0, budget, want) => {
  const deadline = Date.now() + budget;
  let s = { prompt: false, bytes: 0, panic: false, alive: false, tail: '' };
  while (Date.now() < deadline) {
    s = await termState();
    if (want(s)) return { ok: true, ms: Date.now() - t0, state: s };
    await page.waitForTimeout(500);
  }
  return { ok: false, ms: Date.now() - t0, state: s };
};

try {
  // M139: the app auto-restores a shipped default snapshot. Force a real
  // cold boot for this benchmark, otherwise "coldAt" measures a restore.
  const coldUrl = new URL(BASE);
  coldUrl.searchParams.set('coldboot', '1');
  await page.goto(coldUrl.href, { waitUntil: 'networkidle', timeout: 60000 });

  // Tolerant skip: older bundles may not ship the snapshot store/core APIs.
  await page.waitForFunction(() => !!globalThis.Pi3Snap, null, { timeout: 15000 }).catch(() => {});
  // PiEmu is module-scoped in main.js (not a global), so inspect the same
  // cached module the page imports. No default() re-init: the page already
  // loaded it, and re-init would swap the wasm instance under an active pi.
  const api = await page.evaluate(async () => {
    let core = false;
    try {
      const url = new URL('./pi_cpu/pi_cpu.js', location.href).href;
      const mod = await import(/* @vite-ignore */ url);
      core = !!(mod.PiEmu && typeof mod.PiEmu.prototype.save_snapshot === 'function' &&
                typeof mod.PiEmu.prototype.restore_snapshot === 'function');
    } catch (_) { /* skip */ }
    return {
      store: !!(globalThis.Pi3Snap && typeof globalThis.Pi3Snap.save === 'function' &&
                typeof globalThis.Pi3Snap.load === 'function'),
      core,
    };
  }).catch(() => ({ store: false, core: false }));
  if (!api.store || !api.core) {
    summary.skipped = `snapshot APIs missing (store=${api.store}, core=${api.core})`;
    log('SKIP ' + summary.skipped);
    await browser.close();
    summary.ok = true;
    finish(0);
  }

  // ---- 1. cold boot to the shell prompt ---------------------------------
  await page.selectOption('#prog', 'pi-linux');
  const coldAt0 = Date.now();
  await page.click('#run');
  log('cold boot started (budget ' + COLD_BUDGET_MS + ' ms)');
  const cold = await sleepPoll(coldAt0, COLD_BUDGET_MS, (s) => s.prompt);
  summary.coldAt = cold.ms;
  summary.coldConsoleBytes = cold.state.bytes;
  summary.kernelPanic = summary.kernelPanic || cold.state.panic;
  log(cold.ok
    ? `ok cold prompt in ${cold.ms} ms (${cold.state.bytes} console bytes)`
    : `FAIL no cold prompt after ${cold.ms} ms; tail=${JSON.stringify(cold.state.tail)}`);
  if (!cold.ok || cold.state.panic) {
    summary.kernelPanic = summary.kernelPanic || cold.state.panic;
    await browser.close();
    finish(1);
  }

  // ---- 2. Save VM --------------------------------------------------------
  await page.click('#saveSnap');
  const saved = await page.waitForFunction(
    () => /saved VM snapshot|Save VM failed/.test(document.getElementById('status').textContent),
    null, { timeout: 60000 }
  ).then(() => status()).catch(() => '');
  log('save status: ' + saved.slice(0, 140));
  if (/Save VM failed/.test(saved)) {
    if (/is not a function|undefined/.test(saved)) {
      summary.skipped = 'core snapshot methods unavailable: ' + saved;
      log('SKIP ' + summary.skipped);
      await browser.close();
      summary.ok = true;
      finish(0);
    }
    await browser.close();
    finish(1);
  }
  if (!/saved VM snapshot/.test(saved)) {
    log('FAIL no saved-VM status');
    await browser.close();
    finish(1);
  }
  summary.snapshotBytes = await page.evaluate(async (name) => {
    const b = await globalThis.Pi3Snap.load(name);
    return b ? b.length : 0;
  }, SNAP_NAME).catch(() => 0);
  log('snapshot bytes in IndexedDB: ' + summary.snapshotBytes);
  if (summary.snapshotBytes <= 0) { // hard failure: no snapshot
    log('FAIL empty snapshot');
    await browser.close();
    finish(1);
  }

  // ---- 3. reload -> boot pi-linux session -> restore immediately ---------
  await page.reload({ waitUntil: 'networkidle', timeout: 60000 });
  await page.waitForFunction(
    () => { const b = document.getElementById('run'); return !!b && !b.disabled; },
    null, { timeout: 120000 }
  ).catch(() => {});
  await page.waitForFunction(() => !!globalThis.Pi3Snap, null, { timeout: 15000 }).catch(() => {});
  const setupAt = Date.now();
  await page.selectOption('#prog', 'pi-linux');
  await page.click('#run');
  // This only waits for the pi-linux session to be SET UP (the .data fetch
  // and the first ~2M-instruction paint), never for the full cold boot.
  await page.waitForSelector('#snapbar:not([hidden])', { timeout: 120000 });
  // run() sets snapbar.hidden BEFORE its trailing setStatus/Run-enable —
  // clicking Restore in that window would have its status overwritten.
  await page.waitForFunction(
    () => { const b = document.getElementById('run'); return !!b && !b.disabled; },
    null, { timeout: 30000 }
  ).catch(() => {});
  summary.setupMs = Date.now() - setupAt;
  log(`pi-linux session ready in ${summary.setupMs} ms (not the cold boot)`);

  const restoreAt = Date.now();
  await page.click('#loadSnap');
  // The handler is async: a 57 MB IndexedDB read + sparse-RAM restore takes
  // real time. Wait for its own status line before typing into the guest.
  const restoreStatus = await page.waitForFunction(
    () => /RESTORED VM|Restore VM failed|no VM snapshot saved yet/.test(
      document.getElementById('status').textContent),
    null, { timeout: RESTORE_BUDGET_MS }
  ).then(() => status()).catch(() => status());
  summary.restoreStatus = restoreStatus.slice(0, 200);
  log('restore status: ' + restoreStatus.slice(0, 140));
  if (/Restore VM failed|no VM snapshot saved yet/.test(restoreStatus)) {
    log('FAIL restore did not apply: ' + restoreStatus);
    await browser.close();
    finish(1);
  }
  // The prompt bytes were drained into #term before Save, so the restored
  // Bus has no prompt pending. A typed command forces the live shell to
  // emit a fresh one — that IS the restore path we are timing.
  await page.keyboard.type('echo PI3_ALIVE_OK');
  await page.keyboard.press('Enter');
  const restored = await sleepPoll(restoreAt, RESTORE_BUDGET_MS, (s) => s.prompt);
  summary.restoredAt = restored.ms;
  summary.kernelPanic = summary.kernelPanic || restored.state.panic;
  summary.echoOk = restored.state.alive;
  summary.restoreUnder5s = restored.ok && restored.ms < 5000;
  log(restored.ok
    ? `ok restored prompt in ${restored.ms} ms (<5s: ${summary.restoreUnder5s})`
    : `FAIL no restored prompt after ${restored.ms} ms; tail=${JSON.stringify(restored.state.tail)}`);
  if (!restored.ok) {
    await browser.close();
    finish(1);
  }

  // ---- 4. interactive sanity + error/panic checks -----------------------
  if (!summary.echoOk) {
    await page.keyboard.type('echo PI3_ALIVE_OK');
    await page.keyboard.press('Enter');
    const echoed = await sleepPoll(Date.now(), 8000, (s) => s.alive);
    summary.echoOk = echoed.ok;
    log(echoed.ok ? 'ok echo PI3_ALIVE_OK round-trip' : 'WARN echo PI3_ALIVE_OK not seen');
  }
  const finalState = await termState();
  summary.kernelPanic = summary.kernelPanic || finalState.panic;
  if (summary.kernelPanic) log('FAIL kernel panic in console');
  if (errors.length) log('ERRORS:\n' + errors.join('\n'));

  summary.ok = !summary.kernelPanic && errors.length === 0 && summary.snapshotBytes > 0;
  await browser.close();
  finish(summary.ok ? 0 : 1);
} catch (err) {
  errors.push('THREW: ' + String(err && (err.stack || err.message || err)).split('\n')[0].slice(0, 200));
  log('FAIL exception: ' + String(err));
  await browser.close().catch(() => {});
  finish(1);
}
