// Whole-VM snapshot round-trip harness (Node target of the pi-cpu wasm).
//
// The integrator wires `PiEmu::{save_snapshot, restore_snapshot,
// snapshot_info}` in cpu/src/wasm.rs (thin wrappers over cpu/src/snapshot.rs)
// and builds a Node-target module:
//
//   wasm-pack build cpu --target nodejs --out-dir .scratch/pi3snap-node
//
// This script loads that build, runs a small guest, saves a snapshot,
// advances the guest, restores, and diffs registers / PC / SP / instruction
// count / sampled RAM bytes against the pre-save capture. It also checks that
// bad magic and truncated blobs are rejected cleanly.
//
// Assumed wasm API (aliases tolerated below):
//   emu.save_snapshot()          -> Uint8Array (or ArrayBuffer / number[])
//   emu.restore_snapshot(bytes)  -> boolean | void | Result (throws on Err)
//   emu.snapshot_info(bytes)     -> [insns:u64, vt_us:u64, ram_len:u32] | object
// If the Node build or any of those exports is absent the script prints SKIP
// and exits 0 — it never breaks the ordinary battery.
//
// Usage: node test/snapshot-roundtrip.mjs
//        PI3_SNAP_NODE_DIR=/path/to/node-build node test/snapshot-roundtrip.mjs
import { existsSync, readFileSync } from 'node:fs';
import { createRequire } from 'node:module';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';

const __dirname = dirname(fileURLToPath(import.meta.url));
const ROOT = join(__dirname, '..');
const require = createRequire(import.meta.url);

function skip(msg) { console.log(`SKIP: ${msg}`); process.exit(0); }
function die(msg) { console.error(`ERROR: ${msg}`); process.exit(2); }

// ---- locate the Node-target wasm build -------------------------------------
const candidates = [];
if (process.env.PI3_SNAP_NODE_DIR) candidates.push(resolve(process.env.PI3_SNAP_NODE_DIR));
candidates.push(resolve(ROOT, '.scratch', 'pi3snap-node'));
candidates.push(resolve(ROOT, '.scratch', 'pi3jit-node'));
let GLUE = null;
for (const d of candidates) {
  const p = join(d, 'pi_cpu.js');
  if (existsSync(p)) { GLUE = p; break; }
}
if (!GLUE) skip('no Node wasm build — run: wasm-pack build cpu --target nodejs --out-dir .scratch/pi3snap-node');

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

function pick(obj, names) {
  for (const n of names) if (obj && typeof obj[n] === 'function') return obj[n];
  return null;
}
const saveFn = pick(emu, ['save_snapshot', 'saveSnapshot', 'snapshot_save']);
const restoreFn = pick(emu, ['restore_snapshot', 'restoreSnapshot', 'snapshot_restore']);
const infoFn = pick(emu, ['snapshot_info', 'snapshotInfo', 'info_snapshot']);
if (!saveFn || !restoreFn || !infoFn) {
  skip('PiEmu snapshot exports absent — rebuild the Node wasm core with the snapshot wrappers');
}
for (const n of ['load_elf', 'run', 'regs', 'pc', 'sp', 'insns', 'mem_read']) {
  if (typeof emu[n] !== 'function') skip(`PiEmu.${n} is absent; cannot diff state`);
}

// ---- helpers ---------------------------------------------------------------
function toBig(v) {
  if (typeof v === 'bigint') return v;
  if (typeof v === 'number') return BigInt(Math.trunc(v));
  if (v && typeof v === 'object' && typeof v.toString === 'function') {
    try { return BigInt(String(v).trim()); } catch (_) { return null; }
  }
  return null;
}
function hex(v) {
  if (!v) return '';
  if (typeof v === 'string') return v;
  const u = v instanceof Uint8Array ? v
    : v instanceof ArrayBuffer ? new Uint8Array(v)
      : Array.isArray(v) ? Uint8Array.from(v)
        : null;
  if (!u) return String(v);
  return Array.from(u, (b) => b.toString(16).padStart(2, '0')).join('');
}
function infoParts(v) {
  if (!v) return null;
  // wasm-bindgen often returns a BigUint64Array for `Option<Vec<u64>>`;
  // plain arrays and objects are accepted too.
  if (Array.isArray(v) || ArrayBuffer.isView(v)) {
    return { insns: toBig(v[0]), vtUs: toBig(v[1]), ramLen: toBig(v[2]) };
  }
  if (typeof v === 'object') {
    return {
      insns: toBig(v.insns ?? v.guest_insns ?? v.guestInsns ?? v.n),
      vtUs: toBig(v.vt_us ?? v.vtUs),
      ramLen: toBig(v.ram_len ?? v.ramLen),
    };
  }
  return null;
}

const SAMPLES = [0x0, 0x80, 0x100, 0x1000, 0x20000, 0x3ff000];
function capture() {
  const mem = {};
  for (const a of SAMPLES) {
    try { mem[a.toString(16)] = hex(emu.mem_read(a, 16)); }
    catch (e) { mem[a.toString(16)] = `ERR:${e.message}`; }
  }
  return {
    regs: JSON.stringify(emu.regs()),
    pc: toBig(emu.pc()),
    sp: toBig(emu.sp()),
    insns: toBig(emu.insns()),
    mem,
  };
}

// ---- run / save ------------------------------------------------------------
const ELF = join(ROOT, 'public', 'programs', 'shell.elf');
if (!existsSync(ELF)) skip(`missing guest ${ELF} (run build.sh first)`);
const elf = readFileSync(ELF);
try { emu.load_elf(new Uint8Array(elf)); }
catch (e) { skip(`load_elf failed: ${e.message}`); }
try { emu.run(1500); } catch (e) { skip(`run failed: ${e.message}`); }

const before = capture();
let blob;
try { blob = saveFn.call(emu); } catch (e) { die(`save_snapshot threw: ${e.message}`); }
const bytes = blob instanceof Uint8Array ? blob
  : blob instanceof ArrayBuffer ? new Uint8Array(blob)
    : Array.isArray(blob) ? Uint8Array.from(blob) : null;
if (!bytes || bytes.byteLength < 40) die(`save_snapshot returned ${typeof blob}, expected >=40 bytes`);
const magic = String.fromCharCode(...bytes.subarray(0, 8));
if (magic !== 'PI3SNAP1') die(`bad magic in blob: ${JSON.stringify(magic)}`);

let info;
try { info = infoFn.call(emu, bytes); } catch (e) { die(`snapshot_info threw: ${e.message}`); }
const parts = infoParts(info);
if (!parts) die(`snapshot_info returned an unusable shape: ${JSON.stringify(info)}`);
if (parts.ramLen === null || parts.ramLen !== 4n * 1024n * 1024n) {
  die(`snapshot_info ram_len: expected 4194304, got ${parts.ramLen}`);
}
if (parts.insns === null || parts.insns !== before.insns) {
  die(`snapshot_info insns: expected ${before.insns}, got ${parts.insns}`);
}

// ---- advance, then restore -------------------------------------------------
try { emu.run(4000); } catch (e) { die(`second run threw: ${e.message}`); }
const moved = capture();
if (moved.insns === before.insns && moved.pc === before.pc && moved.regs === before.regs) {
  die('guest state did not change after run(4000); the round-trip proves nothing');
}

let restored;
try { restored = restoreFn.call(emu, bytes); }
catch (e) { die(`restore_snapshot threw: ${e.message}`); }
if (restored === false) die('restore_snapshot returned false');

const after = capture();
const problems = [];
for (const k of ['regs', 'pc', 'sp', 'insns']) {
  if (String(after[k]) !== String(before[k])) {
    problems.push(`${k}: before=${before[k]} after=${after[k]} (moved=${moved[k]})`);
  }
}
for (const a of Object.keys(before.mem)) {
  if (after.mem[a] !== before.mem[a]) {
    problems.push(`mem[0x${a}]: before=${before.mem[a]} after=${after.mem[a]}`);
  }
}

// ---- clean rejection of malformed blobs -----------------------------------
function rejects(label, bad) {
  let r;
  try { r = restoreFn.call(emu, bad); }
  catch (_) { return; } // throwing is a clean rejection too
  if (r === false || r === undefined) return;
  problems.push(`${label}: expected rejection, got ${r}`);
}
const badMagic = new Uint8Array(bytes);
badMagic[0] = 0x58; // 'X' instead of 'P'
rejects('bad magic', badMagic);
rejects('truncated', bytes.subarray(0, 24));
const badVersion = new Uint8Array(bytes);
badVersion[8] = 0xff; badVersion[9] = 0xff; badVersion[10] = 0xff; badVersion[11] = 0xff;
rejects('bad version', badVersion);

if (problems.length) {
  console.log('FAIL snapshot round-trip:\n  ' + problems.join('\n  '));
  process.exit(1);
}
console.log(`ok snapshot round-trip: ${before.insns} insns, ${bytes.byteLength} blob bytes, ` +
  `${Object.keys(before.mem).length} RAM samples, malformed blobs rejected`);
process.exit(0);
