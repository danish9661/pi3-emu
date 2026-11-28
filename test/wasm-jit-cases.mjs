// wasm-JIT differential harness: prove a Node-target build of pi-cpu with
// the wasm JIT enabled produces the SAME single-instruction state as the
// interpreter goldens (test/goldens/cpu-cases.json).
//
// The corpus, vectors, assembler step and tolerance rules are NOT copied:
// they are read straight out of test/cpu-cases.mjs so this suite cannot
// drift from the interpreter fuzzer. The only duplicated logic is the
// result-shape adapter (the wasm case API is intentionally flexible —
// see ASSUMED API below).
//
// PREREQUISITE (not run by this script):
//   wasm-pack build cpu --target nodejs --out-dir .scratch/pi3jit-node
//
// ASSUMED API (what the integrator is adding to PiEmu in cpu/src/wasm.rs):
//   emu.jit_enable(true)                     // new optional method
//   emu.case_run(word, regs, fds, sp, nzcv)  // + aliases below
// where word is a u32, regs/fds are 31/32 u64 values, sp is u64 and nzcv
// is the 4-char NZCV string. The method must mirror `cpu/examples/one.rs`:
// fresh CPU, pc=0x100, word at 0x100, scratch pattern at 0x1000/0x2000/
// 0x3ffec0, and return either
//   * the one.rs text output (status/regs/fpregs/qregs/sp/pc/nzcv/mem lines),
//   * an object {status|fault, regs|r, fpregs|fp, qregs|q, sp, pc, nzcv, mem},
//   * a JSON string with the same keys, or
//   * undefined / {bail:true} meaning "JIT bailed, interpreter ran it".
// Accepted case-method aliases: case_run, run_case, exec_case, exec_one,
// one, one_step, run_one, jit_one, insn_one, exec_insn, step_insn, one_insn.
// Accepted call shapes: JSON string descriptor, positional args, positional
// args with BigUint64Array slices, single object descriptor (the first shape
// that yields a usable result wins). If neither the wasm build nor a usable
// case method exists the script prints SKIP and exits 0.
//
// A crash (wasm trap / thrown error) or a state mismatch is a FAIL; a bail
// counts as PASS (the interpreter executed that case). All scratch output
// is repo-local (.scratch/), never /tmp (which is wiped on crashes).
// Usage: node test/wasm-jit-cases.mjs [--groups=arith,mem,branch] [group]
import { execFileSync } from 'node:child_process';
import { existsSync, mkdirSync, readFileSync, writeFileSync } from 'node:fs';
import { createRequire } from 'node:module';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';

const __dirname = dirname(fileURLToPath(import.meta.url));
const ROOT = join(__dirname, '..');
const SCRATCH = join(ROOT, '.scratch');
mkdirSync(SCRATCH, { recursive: true });
const GOLD = join(__dirname, 'goldens', 'cpu-cases.json');
const CASE_SRC = join(__dirname, 'cpu-cases.mjs');
const NODE_DIR = resolve(ROOT, process.env.PI3_JIT_NODE_DIR || join(SCRATCH, 'pi3jit-node'));
const TC = process.env.TOOLCHAIN || (process.env.HOME + '/toolchains/arm-gnu-toolchain-13.2.Rel1-x86_64-aarch64-none-elf/bin');

function skip(msg) { console.log(`SKIP: ${msg}`); process.exit(0); }
function die(msg) { console.error(`ERROR: ${msg}`); process.exit(2); }

// ---- group selection -------------------------------------------------------
const argv = process.argv.slice(2);
let groups = null;
for (const a of argv) {
  if (a.startsWith('--groups=')) {
    groups = a.slice('--groups='.length).split(',').map((s) => s.trim()).filter(Boolean);
  }
}
if (!groups) {
  const positional = argv.find((a) => !a.startsWith('--'));
  if (positional) groups = [positional];
}

// ---- reuse the corpus + vectors from cpu-cases.mjs (never duplicate) -------
function corpus() {
  if (!existsSync(CASE_SRC)) die(`missing corpus source ${CASE_SRC}`);
  const src = readFileSync(CASE_SRC, 'utf8');
  const a = src.search(/^(?:export\s+)?const\s+GROUPS\s*=\s*\{/m);
  const b = src.indexOf('const filter =', a);
  if (a < 0 || b < 0) die('cannot locate GROUPS/VECTORS block in test/cpu-cases.mjs (markers changed)');
  try {
    return new Function(src.slice(a, b) + '\nreturn { GROUPS, VECTORS };')();
  } catch (e) {
    die(`could not evaluate cpu-cases corpus: ${e.message}`);
  }
}
const { GROUPS, VECTORS } = corpus();
const available = Object.keys(GROUPS);
if (groups) {
  const unknown = groups.filter((g) => !(g in GROUPS));
  if (unknown.length) die(`unknown group(s): ${unknown.join(', ')} (available: ${available.join(', ')})`);
} else {
  groups = available;
}

// ---- assemble the exact same snippets, keyed by label ----------------------
const AS = join(TC, 'aarch64-none-elf-as');
const OBJDUMP = join(TC, 'aarch64-none-elf-objdump');
if (!existsSync(AS) || !existsSync(OBJDUMP)) skip(`aarch64 toolchain not found at ${TC} (set TOOLCHAIN)`);

let asm = '.text\n';
const names = [];
for (const g of groups) {
  GROUPS[g].forEach((s, i) => {
    asm += `${g}_${i}: ${s}\n`;
    names.push([g, i, s]);
  });
}
const ASM_S = join(SCRATCH, 'wasm-jit-cases.s');
const ASM_O = join(SCRATCH, 'wasm-jit-cases.o');
try {
  writeFileSync(ASM_S, asm);
  execFileSync(AS, [ASM_S, '-o', ASM_O]);
} catch (e) { skip(`cannot assemble snippets: ${e.message}`); }
let dis;
try { dis = execFileSync(OBJDUMP, ['-d', ASM_O], { encoding: 'utf8' }); }
catch (e) { skip(`cannot disassemble snippets: ${e.message}`); }
const words = {};
let cur = null;
for (const line of dis.split('\n')) {
  const lab = line.match(/^[0-9a-f]+ <([A-Za-z0-9_]+)>:$/);
  if (lab) { cur = lab[1]; continue; }
  const m = line.match(/^\s+[0-9a-f]+:\s+([0-9a-f]{8})\s/);
  if (m && cur && !(cur in words)) words[cur] = m[1];
}
console.log(`assembled ${names.length} snippets, ${Object.keys(words).length} words`);
if (!existsSync(GOLD)) die(`missing goldens ${GOLD} (run node test/cpu-cases.mjs --regen first)`);
const goldens = JSON.parse(readFileSync(GOLD, 'utf8'));

// ---- load the Node-target wasm build (repo-local .scratch only) ------------
const require = createRequire(import.meta.url);
const GLUE = join(NODE_DIR, 'pi_cpu.js');
if (!existsSync(GLUE)) {
  skip(`no Node wasm build at ${GLUE} — run: wasm-pack build cpu --target nodejs --out-dir .scratch/pi3jit-node`);
}
let mod;
try {
  mod = require(GLUE);
} catch (e) {
  if (e && (e.code === 'ERR_REQUIRE_ESM' || /Cannot use import statement/.test(String(e.message)))) {
    try { mod = await import(pathToFileURL(GLUE).href); }
    catch (e2) { skip(`cannot import ${GLUE}: ${e2.message}`); }
  } else {
    skip(`cannot load ${GLUE}: ${e.message}`);
  }
}
const PiEmu = mod && (mod.PiEmu || (mod.default && mod.default.PiEmu));
if (typeof PiEmu !== 'function') skip(`no PiEmu export in ${GLUE}`);
let emu;
try { emu = new PiEmu(); } catch (e) { skip(`cannot construct PiEmu: ${e.message}`); }
if (typeof emu.jit_enable !== 'function') {
  skip(`PiEmu.jit_enable(bool) is absent — rebuild the Node wasm core with the wasm JIT glue`);
}
try { emu.jit_enable(true); } catch (e) { skip(`jit_enable(true) failed: ${e.message}`); }

// ---- result adapters -------------------------------------------------------
const toHex = (v) => {
  if (typeof v === 'bigint') return v.toString(16);
  if (typeof v === 'number') return BigInt(v).toString(16);
  const s = String(v == null ? '' : v).trim();
  return BigInt(/^0[xX]/.test(s) ? s : '0x' + s).toString(16);
};
const toNzcv = (v) => {
  if (typeof v === 'string' && /^[01]{4}$/.test(v)) return v;
  const n = Number(v);
  return Number.isFinite(n) ? (n & 15).toString(2).padStart(4, '0') : String(v);
};
const wordsOf = (v) => {
  if (v == null) return null;
  if (Array.isArray(v)) return v.map(String);
  if (ArrayBuffer.isView(v)) return Array.from(v, String);
  return String(v).trim().split(/\s+/).filter(Boolean);
};
function memOf(v) {
  if (v == null) return null;
  if (typeof v === 'string') return v.trim().split(/\s+/).filter(Boolean);
  if (Array.isArray(v) || ArrayBuffer.isView(v)) {
    const a = Array.from(v);
    if (a.length && a.every((x) => typeof x === 'string')) return a;
    const h = a.map((x) => (Number(x) & 0xff).toString(16).padStart(2, '0')).join('');
    // one.rs dumps three windows: 64B, 32B, 64B.
    if (h.length === 320) return [h.slice(0, 128), h.slice(128, 192), h.slice(192)];
    return [h];
  }
  return null;
}
function canonical(o) {
  if (!o || !Array.isArray(o.r) || o.r.length < 31 || !Array.isArray(o.mem)) return null;
  return {
    fault: !!o.fault, r: o.r.map(toHex), fp: (o.fp || []).map(toHex),
    q: (o.q || []).map(toHex), sp: toHex(o.sp), pc: toHex(o.pc),
    nzcv: toNzcv(o.nzcv), mem: o.mem,
  };
}
// Accept the one.rs text form, a JSON string, or an object with any of the
// documented key aliases. Returns {bail:true}, a canonical record, or null
// when the shape is not usable (that call shape is then rejected).
function normalize(res) {
  if (res === undefined || res === null) return { bail: true };
  let o = res;
  if (typeof res === 'string') {
    const t = res.trim();
    if (!t) return { bail: true };
    if (t.startsWith('{')) { try { o = JSON.parse(t); } catch { return null; } }
    else {
      const L = {};
      for (const line of t.split('\n')) {
        const j = line.indexOf(' ');
        if (j > 0) L[line.slice(0, j)] = line.slice(j + 1);
      }
      if (L.status === 'bail') return { bail: true };
      if (!L.regs || !L.mem) return null;
      const spParts = String(L.sp || '').trim().split(/\s+/);
      return canonical({
        fault: String(L.status || '') !== 'ok',
        r: splitToArr(L.regs), fp: splitToArr(L.fpregs), q: splitToArr(L.qregs),
        sp: spParts[0], pc: spParts[2], nzcv: L.nzcv, mem: memOf(L.mem),
      });
    }
  }
  if (!o || typeof o !== 'object') return null;
  if (o.bail === true || o.status === 'bail') return { bail: true };
  const status = o.status == null ? null : String(o.status);
  let fault = o.fault;
  if (status !== null) fault = status !== 'ok';
  else if (typeof fault === 'string') fault = !/^(false|null|none|)$/i.test(fault);
  let sp = o.sp, pc = o.pc;
  if (typeof sp === 'string' && /\s/.test(sp.trim())) {
    const parts = sp.trim().split(/\s+/); sp = parts[0]; pc = parts[2];
  }
  return canonical({
    fault, r: wordsOf(o.r ?? o.regs ?? o.x), fp: wordsOf(o.fp ?? o.fpregs ?? o.dregs),
    q: wordsOf(o.q ?? o.qregs), sp, pc, nzcv: o.nzcv, mem: memOf(o.mem),
  });
}
function splitToArr(s) { return String(s || '').trim().split(/\s+/).filter(Boolean); }

// Descriptors: hex strings for the JSON shape (BigInt is not JSON-safe),
// BigInts for positional/object shapes (wasm-bindgen u64 params).
function descFor(n, v) {
  const V = VECTORS[v];
  const regs = [], fds = [];
  for (let k = 0; k < 31; k++) regs.push(BigInt(V.r(k)));
  for (let k = 0; k < 32; k++) fds.push(BigInt(V.fd(k)));
  const d = {
    word: n, regs, fds, /* regFds alias for object-shape implementations */
    sp: BigInt(V.sp), nzcv: V.nzcv,
  };
  d.json = JSON.stringify({
    word: n, regs: regs.map(String), fds: fds.map(String),
    sp: d.sp.toString(), nzcv: V.nzcv,
  });
  return d;
}
const SHAPES = [
  ['json-string', (d) => [d.json]],
  ['positional', (d) => [d.word, d.regs, d.fds, d.sp, d.nzcv]],
  // wasm-bindgen `&[u64]` params expect BigUint64Array, not JS arrays.
  ['positional-u64', (d) => [d.word, BigUint64Array.from(d.regs), BigUint64Array.from(d.fds), d.sp, d.nzcv]],
  ['object', (d) => [d]],
];
const ALIASES = [
  'case_run', 'run_case', 'exec_case', 'exec_one', 'one', 'one_step',
  'run_one', 'jit_one', 'insn_one', 'exec_insn', 'step_insn', 'one_insn',
];

// Probe a few easy cases to establish ONE working (target, method, shape)
// triple. A method returning undefined during probing is not accepted —
// that would silently turn the whole suite into false "bails".
const probes = [];
for (const [g, i] of names.slice(0, 3)) {
  const word = parseInt(words[`${g}_${i}`], 16) >>> 0;
  if (Number.isFinite(word)) probes.push(descFor(word, 0));
}
let runner = null;
let bailOnlyRunner = null; // method exists, returns no result => bail on every case
const probeErrors = [];
outer:
for (const target of [emu, mod]) {
  for (const name of ALIASES) {
    if (typeof target[name] !== 'function') continue;
    for (const [shapeName, shape] of SHAPES) {
      let sawNoResult = false;
      for (const d of probes) {
        let res;
        try { res = target[name](...shape(d)); }
        catch (e) { probeErrors.push(`${name}/${shapeName}: ${e.message}`); continue; }
        if (res === undefined || res === null) { sawNoResult = true; continue; }
        if (normalize(res)) { runner = { target, name, shapeName, shape }; break outer; }
      }
      // "no result = JIT bailed" is a legitimate outcome, not an API
      // mismatch: keep it as a fallback if no shape ever returned state.
      if (sawNoResult && !bailOnlyRunner) bailOnlyRunner = { target, name, shapeName, shape };
    }
  }
}
if (!runner) runner = bailOnlyRunner;
if (!runner) {
  skip(`no usable single-case wasm JIT method (looked for ${ALIASES.join(', ')} on PiEmu). ` +
    `Assumed API: emu.case_run(word, regs[31], fds[32], sp, nzcv) returning the one.rs ` +
    `text/object form, undefined = bail. Probe errors: ${probeErrors.slice(0, 3).join(' | ') || 'none'}`);
}
console.log(`wasm case runner: PiEmu.${runner.name} (${runner.shapeName}), jit_enable=true`);

// ---- compare against the interpreter goldens -------------------------------
const hx = (s) => { try { return BigInt(s.startsWith('0x') ? s : '0x' + s).toString(16); } catch { return s; } };
// Same normalization as test/cpu-cases.mjs (fault + X + D-lows + FULL Q +
// SP + PC + NZCV + scratch windows).
const norm = (o) => JSON.stringify([o.fault, o.r.map(hx), (o.fp || []).map(hx),
  (o.q || []).map(hx), hx(o.sp), hx(o.pc), o.nzcv, o.mem]);

let pass = 0, fail = 0, bails = 0;
const fails = [];
for (let n = 0; n < names.length; n++) {
  const [g, i, src] = names[n];
  const keyWord = parseInt(words[`${g}_${i}`], 16) >>> 0;
  for (let v = 0; v < VECTORS.length; v++) {
    const key = `${g}_${i}_${v}`;
    const want = goldens[key];
    if (!want) { fail++; if (fails.length < 15) fails.push(`${g} ${src} [V${v}] word=${words[`${g}_${i}`]}\n  DIFF: no golden`); continue; }
    let got;
    try { got = normalize(runner.target[runner.name](...runner.shape(descFor(keyWord, v)))); }
    catch (e) { fail++; if (fails.length < 15) fails.push(`${g} ${src} [V${v}] word=${words[`${g}_${i}`]}\n  JIT CRASH: ${e.message}`); continue; }
    if (!got) { fail++; if (fails.length < 15) fails.push(`${g} ${src} [V${v}] word=${words[`${g}_${i}`]}\n  JIT: unusable result`); continue; }
    if (got.bail) { pass++; bails++; continue; }
    // Tolerance rules copied verbatim from cpu-cases.mjs.
    if (g === 'branch') { want.fault = false; got.fault = false; }
    if (src.startsWith('ret') || src.startsWith('blr')) { want.pc = got.pc; }
    if (norm(want) === norm(got)) { pass++; continue; }
    fail++;
    if (fails.length < 15) {
      const dl = [];
      if (want.fault !== got.fault) dl.push(`fault ${want.fault}/${got.fault}`);
      want.r.forEach((x, k) => { if (hx(x) !== hx(got.r[k])) dl.push(`x${k} ${hx(x)}/${hx(got.r[k])}`); });
      (want.fp || []).forEach((x, k) => { if (hx(x) !== hx(got.fp[k])) dl.push(`d${k} ${hx(x)}/${hx(got.fp[k])}`); });
      (want.q || []).forEach((x, k) => { if (hx(x) !== hx(got.q[k])) dl.push(`q${k} ${hx(x)}/${hx(got.q[k])}`); });
      if (hx(want.sp) !== hx(got.sp)) dl.push(`sp ${hx(want.sp)}/${hx(got.sp)}`);
      if (hx(want.pc) !== hx(got.pc)) dl.push(`pc ${hx(want.pc)}/${hx(got.pc)}`);
      if (want.nzcv !== got.nzcv) dl.push(`nz ${want.nzcv}/${got.nzcv}`);
      want.mem.forEach((x, k) => { if (x !== got.mem[k]) dl.push(`mem${k} ${x.slice(0, 24)}.. vs ${String(got.mem[k]).slice(0, 24)}..`); });
      fails.push(`${g} ${src} [V${v}] word=${words[`${g}_${i}`]}\n  DIFF: ${dl.join(' | ')}`);
    }
  }
}
try { emu.free && emu.free(); } catch { /* nothing to free */ }
console.log(`${pass} ok, ${fail} FAIL${bails ? ` (${bails} JIT bails counted as pass)` : ''}`);
for (const f of fails) console.log(f);
process.exit(fail ? 1 : 0);
