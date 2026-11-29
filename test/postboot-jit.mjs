// Playwright E2E for the pi-linux POST-BOOT JIT switch.
//
// The wasm JIT is deliberately kept OFF during the cold kernel boot (it
// changes the M117 trajectory so `~ #` never appears). This script proves
// the intended path: restore a snapshot (the VM is already at the shell),
// check that main.js armed the JIT automatically, then A/B measure insns /
// emuMs on the same busybox workload with the JIT off and on.
//
// Requires `npx vite preview --port 5185` (or set BASE_URL). A saved VM
// snapshot ("pi-linux-shell" in IndexedDB) is reused when present; with
// POSTBOOT_COLD=1 the script cold-boots once, saves a snapshot and reloads
// to create it. With neither, it SKIPs cleanly (exit 0) so the ordinary
// battery is unaffected.
//
//   Usage: node test/postboot-jit.mjs
//          POSTBOOT_COLD=1 node test/postboot-jit.mjs   # create the snapshot
//   Env:   BASE_URL, POSTBOOT_COLD, POSTBOOT_COLD_BUDGET_MS (default 600000),
//          POSTBOOT_RESTORE_BUDGET_MS (default 15000),
//          POSTBOOT_BENCH_INSNS (default 10000000)
import { chromium } from 'playwright';

const BASE = process.env.BASE_URL || 'http://localhost:5185/';
const COLD = process.env.POSTBOOT_COLD === '1';
const COLD_BUDGET_MS = Number(process.env.POSTBOOT_COLD_BUDGET_MS || 600000);
const RESTORE_BUDGET_MS = Number(process.env.POSTBOOT_RESTORE_BUDGET_MS || 15000);
const BENCH_INSNS = Number(process.env.POSTBOOT_BENCH_INSNS || 10000000);

const errors = [];
const summary = {
  snapshotBytes: 0,
  restoredMs: null,
  prompt: false,
  postBootJitFlag: false,
  statorHint: false,
  fingerprintGuard: null,
  interpreter: null,
  jit: null,
  speedup: null,
  skipped: null,
  errors,
  ok: false,
};
const log = (m) => console.log(m);
const finish = (code) => { log(JSON.stringify(summary)); process.exit(code); };

const browser = await chromium.launch();
const page = await browser.newPage();
page.on('pageerror', (e) => errors.push('PAGEERROR: ' + String(e).split('\n')[0].slice(0, 160)));
page.on('console', (m) => {
  if (m.type() === 'error') errors.push('CONSOLE: ' + m.text().slice(0, 160));
});

const termState = () => page.evaluate(() => {
  const t = (document.getElementById('term') && document.getElementById('term').textContent) || '';
  return {
    prompt: /~\s?#/.test(t),
    alive: /PI3_POSTBOOT_OK/.test(t),
    loopDone: /PI3_LOOP_DONE/.test(t),
    panic: /Kernel panic|Segmentation fault/.test(t),
    tail: t.slice(-200),
  };
});
const status = () => page.$eval('#status', (e) => e.textContent || '').catch(() => '');
const sleepPoll = async (t0, budget, want) => {
  const deadline = Date.now() + budget;
  let s = { prompt: false, alive: false, loopDone: false, panic: false, tail: '' };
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

try {
  await page.goto(BASE, { waitUntil: 'networkidle', timeout: 60000 });
  const api = await page.evaluate(async () => {
    let hasSnapFp = false;
    try {
      const url = new URL('./pi_cpu/pi_cpu.js', location.href).href;
      const mod = await import(/* @vite-ignore */ url);
      hasSnapFp = !!(mod.PiEmu && typeof mod.PiEmu.prototype.snapshot_fingerprint === 'function');
    } catch (_) {}
    return {
      store: !!(globalThis.Pi3Snap && typeof globalThis.Pi3Snap.load === 'function' &&
                typeof globalThis.Pi3Snap.save === 'function'),
      core: hasSnapFp,
    };
  }).catch(() => ({ store: false, core: false }));
  if (!api.store || !api.core) {
    summary.skipped = `snapshot/JIT APIs missing (store=${api.store}, core=${api.core})`;
    log('SKIP ' + summary.skipped);
    await browser.close();
    summary.ok = true;
    finish(0);
  }

  await bootSession();

  // ---- snapshot availability ---------------------------------------------
  summary.snapshotBytes = await page.evaluate(async () => {
    try {
      const b = await globalThis.Pi3Snap.load('pi-linux-shell');
      return b ? b.length : 0;
    } catch (_) { return 0; }
  }).catch(() => 0);
  if (summary.snapshotBytes <= 0) {
    if (!COLD) {
      summary.skipped = 'no VM snapshot in IndexedDB (set POSTBOOT_COLD=1 to cold-boot and save one)';
      log('SKIP ' + summary.skipped);
      await browser.close();
      summary.ok = true;
      finish(0);
    }
    log('no snapshot — cold booting once to create one (budget ' + COLD_BUDGET_MS + ' ms)');
    const cold = await sleepPoll(Date.now(), COLD_BUDGET_MS, (s) => s.prompt);
    if (!cold.ok || cold.state.panic) {
      log('FAIL cold boot never reached `~ #`: ' + JSON.stringify(cold.state.tail));
      await browser.close();
      finish(1);
    }
    log(`ok cold prompt in ${cold.ms} ms — saving snapshot`);
    await page.click('#saveSnap');
    await page.waitForFunction(
      () => /saved VM snapshot|Save VM failed/.test(document.getElementById('status').textContent),
      null, { timeout: 120000 }
    ).catch(() => {});
    const saveStatus = await status();
    if (!/saved VM snapshot/.test(saveStatus)) {
      log('FAIL could not save snapshot: ' + saveStatus.slice(0, 160));
      await browser.close();
      finish(1);
    }
    summary.snapshotBytes = await page.evaluate(async () => {
      const b = await globalThis.Pi3Snap.load('pi-linux-shell');
      return b ? b.length : 0;
    });
    log('snapshot saved: ' + summary.snapshotBytes + ' bytes');
    // Fresh session: restore must work after a reload (new PiEmu).
    await page.reload({ waitUntil: 'networkidle', timeout: 60000 });
    await page.waitForFunction(() => !!globalThis.Pi3Snap, null, { timeout: 15000 }).catch(() => {});
    await bootSession();
  }

  // ---- build fingerprint guard (before the real restore) -----------------
  summary.fingerprintGuard = await page.evaluate(async () => {
    const emu = globalThis.__pi3Emu;
    const blob = await globalThis.Pi3Snap.load('pi-linux-shell');
    if (!emu || !blob) return 'missing emu/blob';
    const bad = new Uint8Array(blob);
    bad[40] ^= 0x01; // flip one bit of the header fingerprint
    try { emu.restore_snapshot(bad); return 'ACCEPTED (bad)'; }
    catch (e) { return String((e && e.message) || e); }
  }).catch((e) => String(e));
  log('fingerprint guard: ' + summary.fingerprintGuard.slice(0, 160));
  if (!/different kernel\/build/.test(summary.fingerprintGuard)) {
    log('FAIL mismatched snapshot fingerprint was not rejected cleanly');
    await browser.close();
    finish(1);
  }

  // ---- restore -> `~ #`, post-boot JIT must be armed ----------------------
  const restoreAt = Date.now();
  await page.click('#loadSnap');
  const restoreStatus = await page.waitForFunction(
    () => /RESTORED VM|Restore VM failed|no VM snapshot saved yet/.test(
      document.getElementById('status').textContent),
    null, { timeout: RESTORE_BUDGET_MS }
  ).then(() => status()).catch(() => status());
  summary.restoredMs = Date.now() - restoreAt;
  log(`restore status (${summary.restoredMs} ms): ` + restoreStatus.slice(0, 160));
  if (/Restore VM failed|no VM snapshot saved yet/.test(restoreStatus)) {
    log('FAIL restore did not apply: ' + restoreStatus);
    await browser.close();
    finish(1);
  }
  summary.postBootJitFlag = await page.evaluate(() => globalThis.__pi3PostBootJit === true);
  // Adjacent <span>s have no whitespace separator in textContent, so do not
  // anchor `jit` with a word boundary here.
  summary.statorHint = /jit[^<]*post-boot on/.test(
    await page.$eval('#stats', (e) => e.textContent || '')
  );
  if (!summary.postBootJitFlag || !summary.statorHint) {
    log(`FAIL post-boot JIT hint missing (flag=${summary.postBootJitFlag}, stator=${summary.statorHint})`);
    await browser.close();
    finish(1);
  }
  log('ok post-boot JIT armed automatically on restore');

  // Prompt bytes were drained before Save, so force a fresh one from the
  // live shell (also proves the restored guest is interactive).
  // 16-byte PL011 RX FIFO: pace keystrokes so the guest drains between them.
  await page.keyboard.type('echo PI3_POSTBOOT_OK', { delay: 15 });
  await page.keyboard.press('Enter');
  const alive = await sleepPoll(Date.now(), 20000, (s) => s.alive && s.prompt);
  summary.prompt = alive.ok;
  if (!alive.ok) {
    log('FAIL restored shell never produced `~ #`: ' + JSON.stringify(alive.state.tail));
    await browser.close();
    finish(1);
  }
  log(`ok restored ` + `~ #` + ` prompt (${alive.ms} ms)`);

  // ---- compute-heavy busybox loop as the A/B workload ---------------------
  const iterations = 3000000;
  await page.keyboard.type(
    `i=0; while [ $i -lt ${iterations} ]; do i=$((i+1)); done; echo PI3_LOOP_DONE`,
    { delay: 15 }
  );
  await page.keyboard.press('Enter');
  await page.waitForTimeout(300); // let the shell enter the loop

  // Synchronous page.evaluate: the rAF driver cannot interleave, so these
  // numbers measure the SAME guest workload on the SAME wasm instance.
  const bench = await page.evaluate((budget) => {
    const emu = globalThis.__pi3Emu;
    if (!emu) return null;
    const runWindow = (batches) => {
      const i0 = emu.insns();
      const t0 = performance.now();
      for (let k = 0; k < batches; k++) emu.run(500000);
      const dt = performance.now() - t0;
      const di = emu.insns() - i0;
      return { insns: di, emuMs: dt, mips: dt > 0 ? di / dt / 1000 : 0 };
    };
    const batches = Math.max(1, Math.round(budget / 500000));
    emu.jit_enable(true);
    emu.run(2000000); // warm up / compile the hot loop regions
    emu.jit_enable(false);
    const interp = runWindow(batches);
    emu.jit_enable(true);
    const jit = runWindow(batches);
    return { interp, jit, stats: emu.jit_stats() };
  }, BENCH_INSNS);
  if (!bench) {
    log('FAIL no emulator handle for A/B measurement');
    await browser.close();
    finish(1);
  }
  summary.interpreter = bench.interp;
  summary.jit = bench.jit;
  summary.speedup = bench.interp.mips > 0 ? bench.jit.mips / bench.interp.mips : null;
  log(`interpreter: ${bench.interp.insns} insns / ${bench.interp.emuMs.toFixed(1)} ms = ` +
      `${bench.interp.mips.toFixed(2)} MIPS`);
  log(`JIT:         ${bench.jit.insns} insns / ${bench.jit.emuMs.toFixed(1)} ms = ` +
      `${bench.jit.mips.toFixed(2)} MIPS (${summary.speedup.toFixed(2)}x)`);
  log(`jit stats: ${bench.stats.join(' / ')}`);

  const finalState = await termState();
  summary.prompt = summary.prompt && finalState.prompt;
  if (finalState.panic) errors.push('PANIC: ' + finalState.tail);
  summary.ok = summary.prompt && summary.postBootJitFlag && summary.statorHint &&
    errors.length === 0 && summary.speedup !== null;
  await browser.close();
  finish(summary.ok ? 0 : 1);
} catch (err) {
  errors.push('THREW: ' + String(err && (err.stack || err.message || err)).split('\n')[0].slice(0, 200));
  log('FAIL exception: ' + String(err));
  await browser.close().catch(() => {});
  finish(1);
}
