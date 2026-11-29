#!/usr/bin/env node
// Build the PRECOMPUTED whole-VM snapshot that makes pi-linux start at a
// busybox `~ #` prompt in a couple of seconds instead of ~22 s of cold boot.
//
// The guest is the real kernel8.img + DTB + initrd from the committed
// public/linux/qemu-system-aarch64.data, run on the SAME wasm core the
// browser loads (public/pi_cpu/pi_cpu.js), with the SAME host tunables the
// page uses (4096-insn slices, LINUX_IPS virtual time, quiet bootargs).
// Once the console shows `~ #`, PiEmu::save_snapshot() writes a version-3
// sparse-RAM blob (CPU + Bus + Runner + 512 MB guest RAM, only non-zero
// pages stored). The browser restores it straight into a fresh PiEmu.
//
// Why a build rev in the manifest: the core's fingerprint covers the
// kernel/DTB/initrd/RAM size/IPS/quiet flag/format version/core count, but
// NOT changes to pi-cpu itself (M133). The manifest therefore records the
// explicit snapshot-format rev in scripts/snapshot-rev.txt (the same one Vite
// bakes into the bundle); main.js only uses the blob when that rev matches.
// A mismatch falls back to a normal cold boot, which is always correct.
//
// Reproducibility / CI: the manifest also carries the blob's SHA-256, byte
// length, build fingerprint and rev. `PI3_SNAP_CHECK=1` regenerates the blob
// in memory and asserts all four against the COMMITTED manifest/blob; it
// writes nothing and fails loudly on any mismatch. The Pages workflow runs
// that check after building the wasm core, so a stale or non-reproducible
// shipped snapshot breaks CI instead of silently booting from old bytes.
//
// Usage:  node scripts/make-default-snapshot.mjs             (regenerate)
//         PI3_SNAP_CHECK=1 node scripts/make-default-snapshot.mjs  (verify)
// Env:    PI3_SNAP_BUDGET  (default 600000000 guest instructions)
// Fails LOUDLY (non-zero exit) if the prompt never appears, the guest
// faults, or the produced blob fails its header/fingerprint checks.
import { createHash } from 'node:crypto';
import { mkdirSync, readFileSync, writeFileSync } from 'node:fs';
import { dirname, join } from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';

const ROOT = join(dirname(fileURLToPath(import.meta.url)), '..');
const CORE_DIR = join(ROOT, 'public/pi_cpu');
const DATA_PATH = join(ROOT, 'public/linux/qemu-system-aarch64.data');
const OUT_DIR = join(ROOT, 'public/snapshots');
const BLOB_NAME = 'pi-linux-shell.bin';
const BLOB_PATH = join(OUT_DIR, BLOB_NAME);
const MANIFEST_PATH = join(OUT_DIR, 'manifest.json');

// Same slice table as public/linux/load.js, cpu/examples/triage.rs and
// src/main.js (bootPiLinux): dtb | kernel8.img | initrd, no header.
const DTB_END = 32753;
const KERN_END = 22505969;
// Mirror src/main.js exactly: changing any of these changes the guest-visible
// snapshot fingerprint and makes the blob unusable in the browser.
const SLICE = 4096;
const LINUX_IPS = 26214400;
const QUIET = true;
const BUDGET = Number(process.env.PI3_SNAP_BUDGET || 600000000);
const CHECK = process.env.PI3_SNAP_CHECK === '1';
// Batch run() calls (one 1 M-instruction crossing). run_to() chunks at
// set_slice(4096) internally, so the guest trajectory is identical.
const STEP = SLICE * 256;

function buildRev() {
  try {
    // Explicit snapshot-format rev (same file vite.config.js bakes), NOT
    // git HEAD — a normal commit must not invalidate a valid snapshot.
    return readFileSync(join(ROOT, 'scripts', 'snapshot-rev.txt'), 'utf8').trim() || 'dev';
  } catch (_) {
    return 'dev';
  }
}

function die(msg) {
  console.error('make-default-snapshot: FAIL — ' + msg);
  process.exit(1);
}

if (!Number.isFinite(BUDGET) || BUDGET <= 0) die('bad PI3_SNAP_BUDGET: ' + BUDGET);

// wasm-bindgen resolves Rust's `js_namespace = Pi3Jit` externs against this
// classic-script global. The interpreter never calls them, but the import
// object is built when the module is loaded, so define it up front (same
// pattern as .scratch/fun-table-diff-long.mjs / src/main.js).
(0, eval)(readFileSync(join(ROOT, 'src/jit-glue.js'), 'utf8'));

let mod;
try {
  mod = await import(pathToFileURL(join(CORE_DIR, 'pi_cpu.js')).href);
  mod.initSync({ module: readFileSync(join(CORE_DIR, 'pi_cpu_bg.wasm')) });
} catch (e) {
  die('cannot load public/pi_cpu wasm (run bash build.sh first): ' + e.message);
}

const data = readFileSync(DATA_PATH);
if (data.length <= KERN_END) die(`${DATA_PATH} is ${data.length} bytes, expected > ${KERN_END}`);
const dtb = data.subarray(0, DTB_END);
const kernel = data.subarray(DTB_END, KERN_END);
const initrd = data.subarray(KERN_END);

const emu = new mod.PiEmu();
emu.set_slice(SLICE);
emu.set_vt_ips(LINUX_IPS);
emu.set_quiet(QUIET);
const entry = emu.load_linux(kernel, dtb, initrd);
const expectedFp = emu.snapshot_fingerprint();
console.log(`loaded kernel8.img @0x${entry.toString(16)} (dtb ${dtb.length} B, kernel ${kernel.length} B, initrd ${initrd.length} B), fingerprint=${expectedFp}`);

// Run until the real shell prompt. Console bytes are drained in bounded
// chunks; a 512-byte rolling tail catches `~ #` split across a chunk.
let insnsAtPrompt = 0;
let tail = '';
const started = Date.now();
for (;;) {
  const bytes = emu.take_console();
  if (bytes && bytes.length) {
    tail = (tail + Buffer.from(bytes).toString('latin1')).slice(-512);
    if (/~\s?#/.test(tail)) {
      insnsAtPrompt = Number(emu.insns());
      break;
    }
  }
  const before = Number(emu.insns());
  if (before >= BUDGET) break;
  emu.run(Math.min(STEP, BUDGET - before));
  const after = Number(emu.insns());
  const fault = emu.fault();
  if (fault) die(`guest fault ${fault} at n=${after} (before prompt)`);
  if (after <= before) die(`no forward progress at n=${after} (before prompt)`);
}
if (!insnsAtPrompt) {
  die(`no \`~ #\` prompt within ${BUDGET} instructions (tail=${JSON.stringify(tail.slice(-300))})`);
}
const faultAtPrompt = emu.fault();
if (faultAtPrompt) die(`guest fault at prompt: ${faultAtPrompt}`);

const blob = emu.save_snapshot();
if (!(blob instanceof Uint8Array) || blob.length < 48) {
  die(`save_snapshot returned ${blob && blob.length} bytes`);
}
// Header sanity (format docs in cpu/src/snapshot.rs): magic, version 3,
// and a fingerprint identical to the live session's build fingerprint.
const magic = Buffer.from(blob.subarray(0, 8)).toString('latin1');
if (magic !== 'PI3SNAP1') die(`bad snapshot magic ${JSON.stringify(magic)}`);
const version = blob[8] | (blob[9] << 8) | (blob[10] << 16) | (blob[11] << 24);
if (version !== 3) die(`unexpected snapshot version ${version} (need 3)`);
const blobFp = Buffer.from(blob.subarray(40, 48)).readBigUInt64LE(0);
if (blobFp !== BigInt(expectedFp)) {
  die(`blob fingerprint ${blobFp} != session fingerprint ${expectedFp}`);
}

const rev = buildRev();
const digest = createHash('sha256').update(blob).digest('hex');

if (CHECK) {
  // CI mode: regenerate in memory, then prove the SHIPPED asset is exactly
  // this blob. Never write here — a read-only check is safe to run on a
  // checked-out tree. Compare all four manifest fields the browser and the
  // snapshot loader rely on, plus manifest-vs-blob self consistency.
  let committed;
  let shipped;
  try {
    committed = JSON.parse(readFileSync(MANIFEST_PATH, 'utf8'));
    shipped = readFileSync(BLOB_PATH);
  } catch (e) {
    die(`cannot read committed snapshot asset: ${e.message}`);
  }
  const shippedDigest = createHash('sha256').update(shipped).digest('hex');
  const checks = [
    ['regenerated digest vs shipped blob', digest, shippedDigest],
    ['manifest sha256', committed.sha256, digest],
    ['manifest bytes', committed.bytes, blob.length],
    ['manifest fingerprint', committed.fingerprint, String(expectedFp)],
    ['manifest coreRev', committed.coreRev, rev],
    ['manifest blob name', committed.blob, BLOB_NAME],
    ['shipped blob digest vs manifest', shippedDigest, committed.sha256],
  ];
  const bad = checks.filter(([, a, b]) => a !== b);
  if (bad.length) {
    for (const [label, a, b] of bad) console.error(`  ${label}: committed=${a} regenerated=${b}`);
    die('default snapshot is not reproducible / manifest does not match the shipped blob');
  }
  console.log(`prompt at n=${insnsAtPrompt} (${((Date.now() - started) / 1000).toFixed(1)} s generation)`);
  console.log(`REPRODUCIBLE: ${BLOB_NAME} sha256=${digest} bytes=${blob.length} fingerprint=${expectedFp} coreRev=${rev}`);
  process.exit(0);
}

mkdirSync(OUT_DIR, { recursive: true });
writeFileSync(BLOB_PATH, blob);
writeFileSync(MANIFEST_PATH, JSON.stringify({
  coreRev: rev,
  fingerprint: String(expectedFp), // u64: decimal string, JSON-safe
  insnsAtPrompt,
  blob: BLOB_NAME,
  bytes: blob.length,
  sha256: digest,
  ips: LINUX_IPS,
  slice: SLICE,
}, null, 2) + '\n');

console.log(`prompt at n=${insnsAtPrompt} (${((Date.now() - started) / 1000).toFixed(1)} s generation)`);
console.log(`wrote ${BLOB_PATH} (${(blob.length / 1048576).toFixed(1)} MB) sha256=${digest}`);
console.log(`wrote ${MANIFEST_PATH} (coreRev=${rev})`);
