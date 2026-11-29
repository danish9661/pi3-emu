// Repeatable browser A/B for the pi-linux POST-BOOT shell workload.
//
// The wasm JIT is deliberately OFF during the cold kernel boot (it changes
// the M117 trajectory). This harness starts at a *restored* whole-VM snapshot
// (or cold-boots once with POSTBOOT_COLD=1 / when no snapshot exists), waits
// for busybox `~ #`, types a long shell loop, then measures the SAME guest
// workload with the JIT off and on inside ONE page.evaluate — the rAF driver
// cannot interleave with a synchronous evaluate, so both windows use the same
// wasm instance, the same guest code and the same memory.
//
// Requires `npx vite preview --port 5185` (or set BASE_URL). The browser
// profile is persistent (.scratch/jit-bench-profile) so a snapshot saved on
// the first run is reused by later runs: the normal path is restore (~2 s),
// cold boot only when asked or needed.
//
//   Usage: node test/jit-linux-bench.mjs
//          POSTBOOT_COLD=1 node test/jit-linux-bench.mjs  # recreate snapshot
//   Env:   BASE_URL, POSTBOOT_COLD, JIT_BENCH_INSNS (default 20000000),
//          JIT_BENCH_BATCH (default 500000), JIT_BENCH_ITERS (default 3000000),
//          JIT_BENCH_FBSTAT=1 (collect PI3_FBSTAT histogram; adds a host call
//          per fallback, so do NOT compare its MIPS with the default run),
//          JIT_BENCH_PAIRS (default 4; direction alternates each pair),
//          JIT_BENCH_PROFILE (persistent browser profile dir),
//          POSTBOOT_COLD_BUDGET_MS (default 600000), JIT_BENCH_RESTORE_MS.
import { chromium } from 'playwright';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';

const ROOT = resolve(dirname(fileURLToPath(import.meta.url)), '..');
const BASE = process.env.BASE_URL || 'http://localhost:5185/';
const COLD = process.env.POSTBOOT_COLD === '1';
const BENCH_INSNS = Number(process.env.JIT_BENCH_INSNS || 20000000);
const BATCH = Number(process.env.JIT_BENCH_BATCH || 500000);
const ITERS = Number(process.env.JIT_BENCH_ITERS || 3000000);
const PAIRS = Math.max(1, Number(process.env.JIT_BENCH_PAIRS || 4));
const FBSTAT = process.env.JIT_BENCH_FBSTAT === '1';
const PROFILE = resolve(ROOT, process.env.JIT_BENCH_PROFILE || '.scratch/jit-bench-profile');
const COLD_BUDGET_MS = Number(process.env.POSTBOOT_COLD_BUDGET_MS || 600000);
const RESTORE_MS = Number(process.env.JIT_BENCH_RESTORE_MS || 30000);
const SNAP_NAME = 'pi-linux-shell';

const errors = [];
const summary = {
  base: BASE, insnsTarget: BENCH_INSNS, pairs: PAIRS, fbstat: FBSTAT,
  coldBootMs: null, restoreMs: null, snapshotBytes: 0,
  prompt: false, windows: [], jitStats: null, fallbackTop: [],
  errors, ok: false,
};
const log = (m) => console.log(m);
const finish = (code) => { log(JSON.stringify(summary)); process.exit(code); };

// ?wasmjit=1 is required: main.js arms post-boot JIT only as an explicit
// opt-in. The bench itself flips jit_enable(false/true) directly anyway, but
// the page's status/stat row should reflect the same configuration.
const url = new URL(BASE);
url.searchParams.set('wasmjit', '1');
if (FBSTAT) url.searchParams.set('fbstat', '1');

let context, page;
try {
  context = await chromium.launchPersistentContext(PROFILE, { headless: true });
  page = context.pages()[0] || await context.newPage();
} catch (e) {
  log('FAIL could not launch persistent browser: ' + String(e).slice(0, 200));
  finish(1);
}
page.on('pageerror', (e) => errors.push('PAGEERROR: ' + String(e).split('\n')[0].slice(0, 160)));
page.on('console', (m) => {
  if (m.type() === 'error') errors.push('CONSOLE: ' + m.text().slice(0, 160));
});

const termState = () => page.evaluate(() => {
  const t = (document.getElementById('term') && document.getElementById('term').textContent) || '';
  return {
    prompt: /~\s?#/.test(t), alive: /PI3_BENCH_OK/.test(t),
    done: /PI3_BENCH_DONE/.test(t),
    panic: /Kernel panic|Segmentation fault/.test(t),
    tail: t.slice(-220),
  };
});
const status = () => page.$eval('#status', (e) => e.textContent || '').catch(() => '');
const sleepPoll = async (t0, budget, want) => {
  const deadline = Date.now() + budget;
  let s = { prompt: false, alive: false, done: false, panic: false, tail: '' };
  while (Date.now() < deadline) {
    s = await termState();
    if (want(s)) return { ok: true, ms: Date.now() - t0, state: s };
    await page.waitForTimeout(250);
  }
  return { ok: false, ms: Date.now() - t0, state: s };
};
const bootSession = async () => {
  await page.selectOption('#prog', 'pi-linux');
  await page.click('#run');
  await page.waitForSelector('#snapbar:not([hidden])', { timeout: 120000 });
  await page.waitForFunction(
    () => { const b = document.getElementById('run'); return !!b && !b.disabled; },
    null, { timeout: 30000 }
  ).catch(() => {});
};
const saveSnapshot = async () => {
  await page.click('#saveSnap');
  await page.waitForFunction(
    () => /saved VM snapshot|Save VM failed/.test(document.getElementById('status').textContent),
    null, { timeout: 120000 }
  ).catch(() => {});
  const s = await status();
  if (!/saved VM snapshot/.test(s)) throw new Error('save failed: ' + s.slice(0, 160));
  summary.snapshotBytes = await page.evaluate(async (n) => {
    const b = await globalThis.Pi3Snap.load(n);
    return b ? b.length : 0;
  }, SNAP_NAME).catch(() => 0);
};

try {
  await page.goto(url.href, { waitUntil: 'networkidle', timeout: 60000 });
  const api = await page.evaluate(async () => {
    let core = false;
    try {
      const url = new URL('./pi_cpu/pi_cpu.js', location.href).href;
      const mod = await import(/* @vite-ignore */ url);
      core = !!(mod.PiEmu && typeof mod.PiEmu.prototype.save_snapshot === 'function' &&
                typeof mod.PiEmu.prototype.jit_fallback_stats === 'function');
    } catch (_) {}
    return {
      store: !!(globalThis.Pi3Snap && typeof globalThis.Pi3Snap.save === 'function' &&
                typeof globalThis.Pi3Snap.load === 'function'),
      emu: !!globalThis.__pi3Emu, core,
    };
  }).catch(() => ({ store: false, emu: false, core: false }));
  if (!api.store || !api.core) {
    summary.errors.push('API missing: ' + JSON.stringify(api));
    log('FAIL snapshot/JIT APIs missing: ' + JSON.stringify(api));
    finish(1);
  }

  // ---- VM state: restore, or cold-boot once and save the snapshot ---------
  await bootSession();
  let haveSnap = await page.evaluate(async (n) => {
    try { const b = await globalThis.Pi3Snap.load(n); return !!(b && b.length); }
    catch (_) { return false; }
  }, SNAP_NAME).catch(() => false);
  if (COLD || !haveSnap) {
    if (haveSnap && COLD) {
      await page.evaluate(async (n) => { try { await globalThis.Pi3Snap.clear(n); } catch (_) {} }, SNAP_NAME);
    }
    log(!haveSnap
      ? 'no snapshot in profile — cold booting once to create it'
      : 'POSTBOOT_COLD=1 — cold booting once to recreate the snapshot');
    const t0 = Date.now();
    const cold = await sleepPoll(t0, COLD_BUDGET_MS, (s) => s.prompt);
    summary.coldBootMs = cold.ms;
    if (!cold.ok || cold.state.panic) {
      log('FAIL cold boot never reached `~ #`: ' + JSON.stringify(cold.state.tail));
      finish(1);
    }
    log(`ok cold prompt in ${cold.ms} ms — saving snapshot`);
    await saveSnapshot();
    log(`snapshot saved: ${summary.snapshotBytes} bytes`);
    if (summary.snapshotBytes <= 0) { log('FAIL empty snapshot'); finish(1); }
    // Reload so the benchmark measures a *restored* VM (the documented path).
    await page.reload({ waitUntil: 'networkidle', timeout: 60000 });
    await bootSession();
    haveSnap = true;
  }
  summary.snapshotBytes = await page.evaluate(async (n) => {
    const b = await globalThis.Pi3Snap.load(n);
    return b ? b.length : 0;
  }, SNAP_NAME).catch(() => 0);

  const tRestore = Date.now();
  await page.click('#loadSnap');
  const rs = await page.waitForFunction(
    () => /RESTORED VM|Restore VM failed|no VM snapshot saved yet/.test(
      document.getElementById('status').textContent),
    null, { timeout: RESTORE_MS }
  ).then(() => status()).catch(() => status());
  summary.restoreMs = Date.now() - tRestore;
  log(`restore (${summary.restoreMs} ms): ` + rs.slice(0, 160));
  if (/Restore VM failed|no VM snapshot saved yet/.test(rs)) {
    log('FAIL restore did not apply'); finish(1);
  }
  // A restored VM already sits at `~ #`, but the prompt bytes may have been
  // drained before Save (and a fresh bootSession() re-populated #term with
  // early-boot lines). Prove the shell is live by typing a marker command,
  // instead of looking for a prompt string that was never re-emitted.
  await page.evaluate(() => {
    const t = document.getElementById('term'); if (t) t.textContent = '';
  });
  await page.keyboard.type('echo PI3_BENCH_OK', { delay: 15 });
  await page.keyboard.press('Enter');
  const restored = await sleepPoll(Date.now(), 20000, (s) => s.alive || s.prompt);
  if (!restored.ok || restored.state.panic) {
    log('FAIL restored shell never answered: ' + JSON.stringify(restored.state.tail));
    finish(1);
  }
  summary.prompt = true;

  // ---- long-running shell loop as the A/B workload -------------------------
  await page.keyboard.type(
    `i=0; while [ $i -lt ${ITERS} ]; do i=$((i+1)); done; echo PI3_BENCH_DONE`,
    { delay: 15 }
  );
  await page.keyboard.press('Enter');
  await page.waitForTimeout(300); // let the shell enter the loop
  await page.waitForTimeout(300); // let the shell enter the loop

  // Synchronous page.evaluate: one wasm instance, no rAF interleaving.
  const bench = await page.evaluate(({ insns, batch, fbstat, pairs }) => {
    const emu = globalThis.__pi3Emu;
    if (!emu || typeof emu.insns !== 'function' || typeof emu.run !== 'function') return null;
    const window_ = (label) => {
      const i0 = emu.insns();
      const t0 = performance.now();
      let ran = 0;
      while (ran < insns) {
        const before = emu.insns();
        emu.run(Math.min(batch, insns - ran));
        const d = emu.insns() - before;
        if (d <= 0) break; // guest parked / faulted — report honestly
        ran += d;
      }
      const dt = performance.now() - t0;
      return { label, insns: ran, ms: dt, mips: dt > 0 ? ran / dt / 1000 : 0 };
    };
    if (fbstat && emu.set_fbstat) emu.set_fbstat(true);
    // Warm up with JIT on so hot regions are compiled BEFORE either window.
    emu.jit_enable(true);
    emu.run(2000000);
    const windows = [];
    // Alternate direction per pair: back-to-back windows cancel machine-load
    // drift, and the flipped order cancels any "guest advanced further in
    // the loop" bias. Report a median per-pair ratio, not one aggregate.
    for (let k = 0; k < pairs; k++) {
      const jitFirst = k % 2 === 1;
      emu.jit_enable(jitFirst);
      windows.push(window_(jitFirst ? 'jit' : 'interp'));
      emu.jit_enable(!jitFirst);
      windows.push(window_(jitFirst ? 'interp' : 'jit'));
    }
    const stats = emu.jit_stats();
    const fb = fbstat && emu.jit_fallback_stats ? emu.jit_fallback_stats() : [];
    return { windows, stats, fb };
  }, { insns: BENCH_INSNS, batch: BATCH, fbstat: FBSTAT, pairs: PAIRS });
  if (!bench) { log('FAIL no emulator handle for A/B measurement'); finish(1); }
  summary.windows = bench.windows;
  summary.jitStats = bench.stats;
  for (let i = 0; i < bench.fb.length; i += 2) {
    summary.fallbackTop.push({
      word: '0x' + (bench.fb[i] >>> 0).toString(16).padStart(8, '0'),
      count: bench.fb[i + 1],
    });
  }
  const ratios = [];
  for (let k = 0; k < bench.windows.length; k += 2) {
    const a = bench.windows[k], b = bench.windows[k + 1];
    const iw = a.label === 'interp' ? a : b;
    const jw = a.label === 'jit' ? a : b;
    if (iw && jw && iw.mips > 0 && jw.mips > 0) ratios.push(jw.mips / iw.mips);
  }
  ratios.sort((x, y) => x - y);
  summary.pairRatios = ratios;
  summary.speedup = ratios.length ? ratios[Math.floor(ratios.length / 2)] : null;
  const all = (label) => bench.windows.filter((w) => w.label === label && w.insns > 0);
  const mean = (ws) => ws.length ? ws.reduce((a, w) => a + w.mips, 0) / ws.length : 0;
  summary.interpreterMips = mean(all('interp'));
  summary.jitMips = mean(all('jit'));
  for (const w of bench.windows) {
    log(`${w.label.padEnd(8)} ${w.insns} insns / ${w.ms.toFixed(1)} ms = ${w.mips.toFixed(2)} MIPS`);
  }
  log(`mean: interp ${summary.interpreterMips.toFixed(2)} MIPS, ` +
      `jit ${summary.jitMips.toFixed(2)} MIPS; ` +
      `per-pair ratios [${ratios.map((r) => r.toFixed(2)).join(', ')}] ` +
      `median=${(summary.speedup ?? 0).toFixed(2)}x; jit stats ${bench.stats.join('/')}`);
  if (FBSTAT) {
    log('top fallback words:');
    for (const f of summary.fallbackTop.slice(0, 20)) log(`  ${f.word} ${f.count}`);
  }
  const finalState = await termState();
  summary.prompt = summary.prompt && !finalState.panic;
  if (finalState.panic) errors.push('PANIC: ' + finalState.tail);
  summary.ok = summary.prompt && errors.length === 0 && summary.speedup !== null &&
    bench.windows.every((w) => w.insns > 0);
} catch (err) {
  errors.push('THREW: ' + String(err && (err.stack || err.message || err)).split('\n')[0].slice(0, 200));
  log('FAIL exception: ' + String(err));
} finally {
  await context.close().catch(() => {});
}
finish(summary.ok ? 0 : 1);
