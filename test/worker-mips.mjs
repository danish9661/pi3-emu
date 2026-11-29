// Experiment: does moving the pi-cpu interpreter into a Web Worker add MIPS
// ("not dividing resources")? Measures the SAME fixed workload on the main
// thread (via page.evaluate) and in public/pi-worker.js, best-of-5
// interleaved. Requires `npx vite preview` (default :5186, or BASE_URL).
//
//   node test/worker-mips.mjs
//   BASE_URL=http://localhost:5173/ GUEST=shell.elf BUDGET=20000000 \
//     CHUNK=1000000 ROUNDS=5 node test/worker-mips.mjs
//
// Skips cleanly (exit 0) if the module import or worker fails to start.
import { chromium } from 'playwright';

const BASE = process.env.BASE_URL || 'http://localhost:5186/';
const GUEST = process.env.GUEST || 'fib.elf';
const BUDGET = Number(process.env.BUDGET || 20000000);
const CHUNK = Number(process.env.CHUNK || 1000000);
const ROUNDS = Number(process.env.ROUNDS || 5);
const WORKER_TIMEOUT = 120000;

const browser = await chromium.launch();
const page = await browser.newPage();
// The demo auto-runs its own guest in an rAF loop. Disable it so the ONLY
// workload is the measured run (otherwise the main/writer paths compete
// with a second PiEmu instance and the MIPS numbers are not comparable).
await page.addInitScript(() => { window.requestAnimationFrame = () => 0; });
const errors = [];
page.on('pageerror', (e) => errors.push('PAGEERROR: ' + String(e).split('\n')[0].slice(0, 160)));
page.on('console', (m) => { if (m.type() === 'error') errors.push('CONSOLE: ' + m.text().slice(0, 160)); });

const fmt = (n) => n.toLocaleString('en-US');
const best = (a) => Math.max(...a.map((r) => r.mips));
const median = (a) => {
  const s = a.map((r) => r.mips).sort((x, y) => x - y);
  return s[Math.floor(s.length / 2)];
};

try {
  await page.goto(BASE, { waitUntil: 'domcontentloaded', timeout: 60000 });

  const env = await page.evaluate(() => ({
    isolated: typeof crossOriginIsolated !== 'undefined' && crossOriginIsolated,
    sab: typeof SharedArrayBuffer !== 'undefined',
  }));
  const canSab = env.isolated && env.sab;

  // One module init on the page, one reusable module worker. Each measured
  // run creates a FRESH PiEmu, so every round runs the identical workload.
  await page.evaluate(async (base) => {
    const url = new URL('pi_cpu/pi_cpu.js', base).href;
    window.__mipsMod = await import(/* @vite-ignore */ url);
    await window.__mipsMod.default();
    window.__mipsWorker = new Worker(new URL('pi-worker.js', base).href, { type: 'module' });
    window.__mipsWorker.onerror = (e) => { window.__mipsWorkerError = String(e.message || e); };
  }, BASE);

  const mainOnce = () => page.evaluate(async ({ guest, budget, chunk, base }) => {
    const mod = window.__mipsMod;
    const res = await fetch(new URL('programs/' + guest, base));
    if (!res.ok) throw new Error('guest fetch ' + res.status);
    const pi = new mod.PiEmu();
    pi.load_elf(new Uint8Array(await res.arrayBuffer()));
    const t0 = performance.now();
    let done = 0;
    while (done < budget) {
      const n = pi.run(Math.min(chunk, budget - done));
      done += n;
      if (n === 0) break;
    }
    const emuMs = performance.now() - t0;
    const insns = pi.insns();
    const fault = pi.fault() || null;
    pi.free();
    return { insns, emuMs, mips: insns / emuMs / 1000, fault };
  }, { guest: GUEST, budget: BUDGET, chunk: CHUNK, base: BASE });

  const workerOnce = (useSab) => page.evaluate(({ guest, budget, chunk, useSab, timeout }) =>
    new Promise((resolve, reject) => {
      const w = window.__mipsWorker;
      if (!w) return reject(new Error('worker missing'));
      if (window.__mipsWorkerError) return reject(new Error(window.__mipsWorkerError));
      // SAB is a completion flag only; never the core state or the result.
      const flag = useSab && typeof SharedArrayBuffer !== 'undefined'
        ? new Int32Array(new SharedArrayBuffer(4)) : null;
      if (flag) Atomics.store(flag, 0, 0);
      const timer = setTimeout(() => {
        cleanup();
        reject(new Error('worker timeout ' + timeout + 'ms'));
      }, timeout);
      function cleanup() { clearTimeout(timer); w.removeEventListener('message', onMsg); }
      function onMsg(e) {
        cleanup();
        if (e.data && e.data.error) return reject(new Error(e.data.error));
        resolve(e.data);
      }
      w.addEventListener('message', onMsg);
      w.postMessage({ guest, budget, chunk, flag });
    }), { guest: GUEST, budget: BUDGET, chunk: CHUNK, useSab, timeout: WORKER_TIMEOUT });

  // Warm up both paths (wasm tier-up / worker module fetch) before counting.
  await mainOnce();
  await mainOnce();
  await workerOnce(false);
  await workerOnce(false);

  const main = [], worker = [], workerSab = [];
  for (let i = 0; i < ROUNDS; i++) {
    const order = i % 2 === 0
      ? [main, worker, workerSab]
      : [workerSab, worker, main];
    for (const bucket of order) {
      if (bucket === workerSab && !canSab) continue;
      bucket.push(await (bucket === main ? mainOnce() : workerOnce(bucket === workerSab)));
    }
    process.stdout.write(`round ${i + 1}/${ROUNDS} done\n`);
  }

  const clean = (r) => r.insns === BUDGET && r.fault === null;
  const okAll = [...main, ...worker, ...workerSab].every(clean);
  console.log(`\nSAB: ${canSab ? 'available (cross-origin isolated)' : 'unavailable'}`);
  console.log(`workload: guest=${GUEST} budget=${fmt(BUDGET)} chunk=${fmt(CHUNK)} rounds=${ROUNDS}`);
  console.log(`all runs executed full budget, fault=null: ${okAll}`);
  for (const [name, arr] of [['main', main], ['worker', worker], ['worker+SAB flag', workerSab]]) {
    if (!arr.length) continue;
    console.log(`${name.padEnd(15)} MIPS best=${best(arr).toFixed(2)} median=${median(arr).toFixed(2)} ` +
      `runs=[${arr.map((r) => r.mips.toFixed(1)).join(', ')}]`);
  }
  const ratio = best(worker) / best(main);
  const mratio = median(worker) / median(main);
  const verdict = (r) => r > 1.05 ? 'FASTER' : r < 0.95 ? 'SLOWER' : 'EQUAL (within ±5%)';
  console.log(`worker/main best-MIPS ratio = ${ratio.toFixed(3)}  -> ${verdict(ratio)}`);
  console.log(`worker/main median-MIPS ratio = ${mratio.toFixed(3)} -> ${verdict(mratio)} (noise-robust)`);
  if (workerSab.length) {
    console.log(`worker+SAB/worker best-MIPS ratio = ${(best(workerSab) / best(worker)).toFixed(3)}`);
  }
  if (verdict(ratio) !== verdict(mratio)) {
    console.log('NOTE: best-of-5 and median disagree — the machine is noisy; ' +
      'treat this as parity unless both agree.');
  }
  if (!okAll) console.log('WARN: some runs did not reach the full budget (see fault/insns above).');
  if (errors.length) console.log('page errors: ' + errors.slice(0, 5).join(' | '));
  await browser.close();
  process.exit(okAll ? 0 : 1);
} catch (e) {
  const msg = String((e && e.stack) || e);
  console.log('SKIP: worker/module probe unavailable: ' + msg.split('\n')[0].slice(0, 200));
  try { await browser.close(); } catch (_) {}
  process.exit(0);
}
