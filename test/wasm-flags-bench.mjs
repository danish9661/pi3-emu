// Compiler / wasm flag A/B for pi-linux throughput (by execution, not reading).
//
// Each candidate is a SEPARATE wasm-pack build (default: .scratch/flags-<name>,
// built from a frozen source snapshot so concurrent Rust edits cannot make the
// candidates incomparable). A tiny local HTTP server serves each module plus
// the committed linux .data; headless Chrome imports one module per candidate
// and runs an IDENTICAL 20M-instruction early-kernel window with the same host
// tunables as the live pi-linux tab (slice 4096, vt 26214400, quiet loglevel=1).
// Candidates are interleaved best-of-5 (direction flips each round) to cancel
// machine-load drift; a throwaway warm-up run per candidate tiers up V8 first.
//
// Every counted run must execute the full budget, fault=null, and land on the
// SAME (pc, x0) as the reference candidate: a flag that moves the trajectory
// is not a trustworthy speedup and must not be kept.
//
// Build every candidate from ONE frozen source snapshot (e.g. `git archive
// HEAD | tar -x -C .scratch/flagsrc`) so concurrent Rust edits cannot skew the
// A/B; edit ONLY the snapshot's Cargo.toml / env for each build:
//   cd .scratch/flagsrc
//   wasm-pack build cpu --target web --out-dir <root>/.scratch/flags-frozen-baseline
//   RUSTFLAGS="-C target-feature=+simd128,+bulk-memory,+sign-ext,+nontrapping-fptoint" \
//     wasm-pack build cpu --target web --out-dir <root>/.scratch/flags-simd
//   # opt-level="z" and `panic = "abort"` variants: edit the snapshot Cargo.toml
//   #   before the corresponding build, restore it afterwards.
// NOTE: the exact candidate-2 flag list INCLUDES `-reference-types`; that build
// FAILS in wasm-bindgen ("failed to find __wbindgen_externref_table_alloc" —
// the JIT needs the externref funcref table). The compatible subset above is
// what was actually benchmarked. `panic = "abort"` is wasm32's default, so its
// wasm is byte-identical to baseline.
//
// Usage:
//   node test/wasm-flags-bench.mjs
//   ROUNDS=5 BUDGET=20000000 FLAGS_CANDIDATES=frozen-baseline,simd,optz,abort \
//     node test/wasm-flags-bench.mjs
//   # CPU affinity: run under `taskset -c N` for a quieter measurement; Chrome
//   # inherits the mask from Node, so the measured renderer stays on one core.
//   taskset -c 4 node test/wasm-flags-bench.mjs
//
// Native-only candidate (-C target-cpu=native) is measured separately:
//   NATIVE=1 NATIVE_BINS=baseline:.scratch/triage-base,native:.scratch/triage-native \
//     NATIVE_BUDGET=1500000000 node test/wasm-flags-bench.mjs
//
// 2026-11-29 RESULTS (frozen HEAD 68cc979, taskset-pinned Chrome, 20M window):
//   baseline (opt=3/lto=thin/cgu=1): best 31.69 median 29.84 (5 rds);
//                                    best 32.69 median 30.57 (7 rds)
//   +simd128/+bulk-memory/+sign-ext/+nontrapping-fptoint:
//                                    best 30.99 median 25.38 (0.851x, 5 rds);
//                                    best 32.95 median 31.47 (1.029x, 7 rds)
//   opt-level="z" (270870 B wasm):   best 26.26 median 24.45 (0.819x, 5 rds)
//   panic="abort" (byte-identical wasm — wasm32 default):
//                                    best 30.93 median 27.33 (0.916x, 5 rds);
//                                    best 32.67 median 31.93 (1.045x, 7 rds)
//   -C target-cpu=native (1.5B native triage, interleaved):
//                                    baseline median 43.33 vs 42.17 MIPS (0.973x)
//   All pins stable; NO candidate reached +10% -> no flag changes kept.
//
// Exit 0 = benchmark completed (even if no candidate wins — read the table);
// exit 1 = a candidate failed to load / faulted / moved the pin; exit 2 = setup.
import { chromium } from 'playwright';
import { createServer } from 'node:http';
import { existsSync, readFileSync, statSync } from 'node:fs';
import { execFileSync } from 'node:child_process';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';

const ROOT = resolve(dirname(fileURLToPath(import.meta.url)), '..');
const DATA = join(ROOT, 'public', 'linux', 'qemu-system-aarch64.data');
const NAMES = (process.env.FLAGS_CANDIDATES || 'frozen-baseline,simd,optz,abort')
  .split(',').map((s) => s.trim()).filter(Boolean);
const ROUNDS = Math.max(1, Number(process.env.ROUNDS || 5));
const BUDGET = Number(process.env.BUDGET || 20000000);
const BATCH = Number(process.env.BATCH || 1000000);
const WARMUP_RUNS = Number(process.env.WARMUP_RUNS || 1);
const NATIVE = process.env.NATIVE === '1';
const NATIVE_BUDGET = Number(process.env.NATIVE_BUDGET || 1500000000);
const NATIVE_BINS = (process.env.NATIVE_BINS || '').split(',').map((s) => {
  const i = s.indexOf(':');
  return i < 0 ? null : { name: s.slice(0, i).trim(), path: resolve(ROOT, s.slice(i + 1).trim()) };
}).filter(Boolean);

const fmt = (n) => Number(n).toLocaleString('en-US');
const median = (xs) => { const s = [...xs].sort((a, b) => a - b); return s[Math.floor(s.length / 2)]; };
const best = (xs) => Math.max(...xs);

// ------------------------------------------------------------------ native --
if (NATIVE) {
  if (!NATIVE_BINS.length) { console.error('NATIVE=1 needs NATIVE_BINS=name:/path,...'); process.exit(2); }
  if (!existsSync(DATA)) { console.error('missing ' + DATA); process.exit(2); }
  console.log(`native A/B: budget=${fmt(NATIVE_BUDGET)} bins=${NATIVE_BINS.length}`);
  for (const b of NATIVE_BINS) {
    if (!existsSync(b.path)) { console.error('missing binary ' + b.path); process.exit(2); }
  }
  const acc = Object.fromEntries(NATIVE_BINS.map((b) => [b.name, { times: [], ends: [] }]));
  // Interleave binaries per round, flipping direction, so machine-load drift
  // does not systematically favour whichever binary runs first.
  for (let i = 0; i < ROUNDS; i++) {
    const order = i % 2 === 0 ? NATIVE_BINS : [...NATIVE_BINS].reverse();
    for (const b of order) {
      const t0 = performance.now();
      const out = execFileSync(b.path,
        ['32753', '22505969', String(NATIVE_BUDGET), '4096'],
        { encoding: 'utf8', maxBuffer: 64 * 1024 * 1024, cwd: ROOT,
          env: { ...process.env } });
      const dt = performance.now() - t0;
      const lines = out.trim().split('\n').filter((l) => /^triage\tn=/.test(l));
      const end = lines[lines.length - 1] || out.trim().split('\n').slice(-1)[0] || '';
      acc[b.name].times.push(NATIVE_BUDGET / dt / 1000);
      acc[b.name].ends.push(end.replace(/\s+console=.*$/, '')); // console bytes vary
      process.stdout.write(`  ${b.name} round ${i + 1}/${ROUNDS}: ${acc[b.name].times.at(-1).toFixed(2)} MIPS\n`);
    }
  }
  const rows = NATIVE_BINS.map((b) => ({
    name: b.name, mips: acc[b.name].times,
    best: best(acc[b.name].times), median: median(acc[b.name].times),
    ends: [...new Set(acc[b.name].ends)],
  }));
  for (const r of rows) {
    console.log(`${r.name.padEnd(12)} best=${r.best.toFixed(2)} median=${r.median.toFixed(2)} MIPS ` +
      `runs=[${r.mips.map((x) => x.toFixed(2)).join(', ')}] pins=[${r.ends.join(' | ')}]`);
  }
  const ref = rows[0];
  let ok = true;
  for (const r of rows) {
    if (r.ends.length !== 1 || (ref.ends.length === 1 && r.ends[0] !== ref.ends[0])) {
      console.log(`PIN DIFFERENCE: ${r.name} ${JSON.stringify(r.ends)} vs ${JSON.stringify(ref.ends)}`);
      ok = false;
    }
  }
  const medRatio = rows[1] ? rows[1].median / ref.median : 1;
  console.log(`median ratio ${ref.name}->${rows[1]?.name || '?'}: ${medRatio.toFixed(3)} ` +
    `(>=1.10 needed to keep flag; pin stable: ${ok})`);
  process.exit(ok ? 0 : 1);
}

// ----------------------------------------------------------------- browser --
if (!existsSync(DATA)) { console.error('missing ' + DATA); process.exit(2); }
for (const n of NAMES) {
  const p = join(ROOT, '.scratch', 'flags-' + n, 'pi_cpu.js');
  if (!existsSync(p)) { console.error('missing candidate build: ' + p); process.exit(2); }
}

// Static server: /cand/<name>/<file> -> .scratch/flags-<name>/<file>,
// everything else -> public/ (only the linux .data is actually needed).
const server = createServer((req, res) => {
  const u = new URL(req.url, 'http://localhost');
  let file;
  if (u.pathname.startsWith('/cand/')) {
    const parts = u.pathname.split('/');
    file = join(ROOT, '.scratch', 'flags-' + parts[2], parts.slice(3).join('/'));
  } else if (u.pathname === '/bench.html') {
    res.writeHead(200, { 'content-type': 'text/html; charset=utf-8' });
    res.end('<!doctype html><html><body>flags bench</body></html>');
    return;
  } else {
    file = join(ROOT, 'public', u.pathname);
  }
  try {
    const st = statSync(file);
    if (!st.isFile()) throw new Error('not a file');
    const ext = file.slice(file.lastIndexOf('.'));
    const ct = ext === '.wasm' ? 'application/wasm'
      : ext === '.js' ? 'text/javascript' : 'application/octet-stream';
    res.writeHead(200, { 'content-type': ct, 'cache-control': 'no-store',
      'cross-origin-opener-policy': 'same-origin',
      'cross-origin-embedder-policy': 'require-corp' });
    res.end(readFileSync(file));
  } catch (_) { res.writeHead(404); res.end('404'); }
});
await new Promise((r) => server.listen(0, '127.0.0.1', r));
const BASE = 'http://127.0.0.1:' + server.address().port + '/';

let browser;
try {
  browser = await chromium.launch({ headless: true });
} catch (e) {
  console.error('cannot launch chromium: ' + String(e).slice(0, 200));
  server.close(); process.exit(2);
}
const page = await browser.newPage();
const errors = [];
page.on('pageerror', (e) => errors.push('PAGEERROR: ' + String(e).split('\n')[0].slice(0, 180)));
page.on('console', (m) => { if (m.type() === 'error') errors.push('CONSOLE: ' + m.text().slice(0, 180)); });
await page.goto(BASE + 'bench.html', { waitUntil: 'domcontentloaded' });

// Load+init each module ONCE (unique URL per candidate; wasm tier-up persists
// across PiEmu instances, so the warm-up run benefits all counted runs).
for (const name of NAMES) {
  await page.evaluate(async ({ base, name }) => {
    const mod = await import(/* @vite-ignore */ new URL('cand/' + name + '/pi_cpu.js', base).href);
    await mod.default();
    window.__flagMods = window.__flagMods || {};
    window.__flagMods[name] = mod;
  }, { base: BASE, name });
}
// One data fetch, shared by every run.
await page.evaluate(async (base) => {
  const r = await fetch(new URL('linux/qemu-system-aarch64.data', base));
  if (!r.ok) throw new Error('data fetch ' + r.status);
  window.__flagData = new Uint8Array(await r.arrayBuffer());
}, BASE);

const measure = (name) => page.evaluate(({ name, budget, batch }) => {
  const mod = window.__flagMods[name];
  if (!mod) throw new Error('module missing: ' + name);
  const bytes = window.__flagData;
  const dtb = bytes.slice(0, 32753);
  const kernel = bytes.slice(32753, 22505969);
  const initrd = bytes.slice(22505969);
  const pi = new mod.PiEmu();
  pi.set_slice(4096);
  pi.set_vt_ips(26214400); // LINUX_IPS in the live pi-linux tab
  pi.set_quiet(true);      // loglevel=1, same as the browser tab
  pi.load_linux(kernel, dtb, initrd);
  const t0 = performance.now();
  let ran = 0;
  while (ran < budget) {
    const d = pi.run(Math.min(batch, budget - ran));
    if (d <= 0) break;
    ran += d;
  }
  const ms = performance.now() - t0;
  const regs = pi.regs();
  const out = {
    insns: pi.insns(), ran, ms, mips: pi.insns() / ms / 1000,
    pc: '0x' + (pi.pc() >>> 0).toString(16), x0: regs[0] || null,
    fault: pi.fault() || null,
  };
  pi.free();
  return out;
}, { name, budget: BUDGET, batch: BATCH });

console.log(`browser A/B: ${NAMES.join(', ')} | budget=${fmt(BUDGET)} batch=${fmt(BATCH)} ` +
  `rounds=${ROUNDS} | quiet vt=26214400 slice=4096`);

const buckets = Object.fromEntries(NAMES.map((n) => [n, []]));
let failed = false;
// Warm-up (discarded): one full window per candidate, so V8 tier-up and any
// one-time lazy init happen before the counted rounds.
for (const name of NAMES) {
  try { await measure(name); }
  catch (e) { console.log(`FAIL ${name} warm-up: ${String(e).slice(0, 180)}`); failed = true; }
}
if (failed) { await browser.close(); server.close(); process.exit(1); }

for (let i = 0; i < ROUNDS; i++) {
  const order = i % 2 === 0 ? NAMES : [...NAMES].reverse();
  for (const name of order) {
    const r = await measure(name);
    buckets[name].push(r);
    process.stdout.write(`  round ${i + 1}/${ROUNDS} ${name.padEnd(14)} ${r.mips.toFixed(2)} MIPS\n`);
  }
}

const clean = (r) => r.insns === BUDGET && r.fault === null;
const pinOf = (r) => `${r.pc}/${r.x0}`;
const ref = buckets[NAMES[0]];
const refPin = ref.length && ref.every(clean) ? [...new Set(ref.map(pinOf))] : [];
console.log('\nname              best    median  runs (MIPS)                          pin');
for (const name of NAMES) {
  const arr = buckets[name];
  const mips = arr.map((r) => r.mips);
  const pins = [...new Set(arr.map(pinOf))];
  const ok = arr.length === ROUNDS && arr.every(clean) &&
    pins.length === 1 && refPin.length === 1 && pins[0] === refPin[0];
  console.log(`${name.padEnd(16)}${best(mips).toFixed(2).padStart(6)}  ${median(mips).toFixed(2).padStart(6)}  ` +
    `[${mips.map((x) => x.toFixed(1)).join(', ')}]`.padEnd(38) +
    ` ${pins.join('|')}${ok ? '' : '  <-- FAIL'}`);
  if (!ok) failed = true;
}
const baseMedian = median(ref.map((r) => r.mips));
for (const name of NAMES.slice(1)) {
  const ratio = median(buckets[name].map((r) => r.mips)) / baseMedian;
  console.log(`${name} / ${NAMES[0]} median ratio = ${ratio.toFixed(3)} -> ` +
    (ratio >= 1.10 ? 'KEEP CANDIDATE (>=10%)' : 'REVERT (<10% or pin moved)'));
}
if (errors.length) { console.log('page errors: ' + errors.slice(0, 5).join(' | ')); failed = true; }
await browser.close();
server.close();
process.exit(failed ? 1 : 0);
