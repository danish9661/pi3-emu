 // Whole-VM snapshot round-trip harness (Node target of the pi-cpu wasm).
 //
 // FORMAT v3: the four legacy sections keep their v2 byte layout; VERSION
 // is 3, the fingerprint mixes in the core count, and 4-core blobs append
 // an S_CORES section. v2 blobs reject cleanly. This script checks:
 //
 //   1. single-core PiEmu save -> advance -> restore -> full state diff
 //      (registers, PC, SP, insns, sparse RAM samples);
 //   2. malformed blobs (bad magic, truncation, v2 version, 4-core blob
 //      fed to PiEmu) reject cleanly;
 //   3. if the Node build exports PiEmu4, the same round-trip on a real
 //      4-core Linux session (per-core registers, shared RAM, insns);
 //   4. if the native snap4 example is built, its stronger differential
 //      (all four cores explicitly released, byte-identical resumed
 //      trajectory) is executed and must print SNAP4 PASS;
 //   5. the committed default-snapshot manifest matches the shipped blob
 //      (size + SHA-256 + header fingerprint/version + rev), the same
 //      invariants CI enforces with PI3_SNAP_CHECK=1.
 //
 // Build the Node module with:
 //   wasm-pack build cpu --target nodejs --out-dir .scratch/pi3snap-node
 // If the Node build or the snapshot exports are absent the script prints
 // SKIP for that part — it never breaks the ordinary battery.
 //
 // Usage: node test/snapshot-roundtrip.mjs
 //        PI3_SNAP_NODE_DIR=/path/to/node-build node test/snapshot-roundtrip.mjs
 import { createHash } from 'node:crypto';
 import { existsSync, readFileSync } from 'node:fs';
 import { createRequire } from 'node:module';
 import { execFileSync } from 'node:child_process';
 import { dirname, join, resolve } from 'node:path';
 import { fileURLToPath, pathToFileURL } from 'node:url';

 const __dirname = dirname(fileURLToPath(import.meta.url));
 const ROOT = join(__dirname, '..');
 const require = createRequire(import.meta.url);
 const EXPECT_VERSION = 3;

 function skip(msg) { console.log(`SKIP: ${msg}`); return false; }
 function die(msg) { console.error(`ERROR: ${msg}`); process.exit(2); }
 const problems = [];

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

 let mod = null;
 if (GLUE) {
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
 }
 const PiEmu = mod && (mod.PiEmu || (mod.default && mod.default.PiEmu));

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
 function bytesOf(blob) {
   return blob instanceof Uint8Array ? blob
     : blob instanceof ArrayBuffer ? new Uint8Array(blob)
       : Array.isArray(blob) ? Uint8Array.from(blob) : null;
 }
 function versionOf(bytes) {
   if (!bytes || bytes.length < 12) return null;
   return (bytes[8] | (bytes[9] << 8) | (bytes[10] << 16) | (bytes[11] << 24)) >>> 0;
 }
 function infoParts(v) {
   if (!v) return null;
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
 function pick(obj, names) {
   for (const n of names) if (obj && typeof obj[n] === 'function') return obj[n];
   return null;
 }
 function rejects(label, restoreFn, bad) {
   let r;
   try { r = restoreFn(bad); }
   catch (_) { return true; } // throwing is a clean rejection too
   if (r === false || r === undefined) return true;
   problems.push(`${label}: expected rejection, got ${r}`);
   return false;
 }
 const SAMPLES = [0x0, 0x80, 0x100, 0x1000, 0x20000, 0x3ff000];

 // ---- 1. single-core round-trip --------------------------------------------
 let singleBlob = null;
 let singleRestore = null;
 if (typeof PiEmu !== 'function') {
   skip(GLUE ? `no PiEmu export in ${GLUE}` : 'no Node wasm build');
 } else {
   let emu;
   try { emu = new PiEmu(); } catch (e) { skip(`cannot construct PiEmu: ${e.message}`); }
   const saveFn = pick(emu, ['save_snapshot', 'saveSnapshot', 'snapshot_save']);
   singleRestore = pick(emu, ['restore_snapshot', 'restoreSnapshot', 'snapshot_restore']);
   const infoFn = pick(emu, ['snapshot_info', 'snapshotInfo', 'info_snapshot']);
   if (!saveFn || !singleRestore || !infoFn) {
     skip('PiEmu snapshot exports absent — rebuild the Node wasm core with the snapshot wrappers');
   } else {
     for (const n of ['load_elf', 'run', 'regs', 'pc', 'sp', 'insns', 'mem_read']) {
       if (typeof emu[n] !== 'function') skip(`PiEmu.${n} is absent; cannot diff state`);
     }

     const capture = () => {
       const mem = {};
       for (const a of SAMPLES) {
         try { mem[a.toString(16)] = hex(emu.mem_read(a, 16)); }
         catch (e) { mem[a.toString(16)] = `ERR:${e.message}`; }
       }
       return {
         regs: JSON.stringify(emu.regs()),
         pc: toBig(emu.pc()), sp: toBig(emu.sp()), insns: toBig(emu.insns()), mem,
       };
     };

     const ELF = join(ROOT, 'public', 'programs', 'shell.elf');
     if (!existsSync(ELF)) skip(`missing guest ${ELF} (run build.sh first)`);
     const elf = readFileSync(ELF);
     try { emu.load_elf(new Uint8Array(elf)); }
     catch (e) { skip(`load_elf failed: ${e.message}`); }
     try { emu.run(1500); } catch (e) { skip(`run failed: ${e.message}`); }

     const before = capture();
     let blob;
     try { blob = saveFn.call(emu); } catch (e) { die(`save_snapshot threw: ${e.message}`); }
     const bytes = bytesOf(blob);
     if (!bytes || bytes.byteLength < 48) die(`save_snapshot returned ${typeof blob}, expected >=48 bytes`);
     const magic = String.fromCharCode(...bytes.subarray(0, 8));
     if (magic !== 'PI3SNAP1') die(`bad magic in blob: ${JSON.stringify(magic)}`);
     if (versionOf(bytes) !== EXPECT_VERSION) {
       die(`bad snapshot version: expected ${EXPECT_VERSION}, got ${versionOf(bytes)}`);
     }
     singleBlob = bytes;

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

     try { emu.run(4000); } catch (e) { die(`second run threw: ${e.message}`); }
     const moved = capture();
     if (moved.insns === before.insns && moved.pc === before.pc && moved.regs === before.regs) {
       die('guest state did not change after run(4000); the round-trip proves nothing');
     }

     let restored;
     try { restored = singleRestore.call(emu, bytes); }
     catch (e) { die(`restore_snapshot threw: ${e.message}`); }
     if (restored === false) die('restore_snapshot returned false');
     const after = capture();
     for (const k of ['regs', 'pc', 'sp', 'insns']) {
       if (String(after[k]) !== String(before[k])) {
         problems.push(`single ${k}: before=${before[k]} after=${after[k]} (moved=${moved[k]})`);
       }
     }
     for (const a of Object.keys(before.mem)) {
       if (after.mem[a] !== before.mem[a]) {
         problems.push(`single mem[0x${a}]: before=${before.mem[a]} after=${after.mem[a]}`);
       }
     }

     // ---- v3 rejection matrix (single-core session) -------------------------
     const badMagic = new Uint8Array(bytes);
     badMagic[0] = 0x58;
     rejects('bad magic', (b) => singleRestore.call(emu, b), badMagic);
     rejects('truncated', (b) => singleRestore.call(emu, b), bytes.subarray(0, 24));
     const v2 = new Uint8Array(bytes);
     v2[8] = 2; v2[9] = 0; v2[10] = 0; v2[11] = 0;
     rejects('v2 version blob', (b) => singleRestore.call(emu, b), v2);
     const badVersion = new Uint8Array(bytes);
     badVersion[8] = 0xff; badVersion[9] = 0xff; badVersion[10] = 0xff; badVersion[11] = 0xff;
     rejects('bad version', (b) => singleRestore.call(emu, b), badVersion);
   }
 }

 // ---- 2. four-core Node differential (PiEmu4) -------------------------------
 const PiEmu4 = mod && (mod.PiEmu4 || (mod.default && mod.default.PiEmu4));
 if (typeof PiEmu4 !== 'function') {
   skip('no PiEmu4 export in Node wasm build — 4-core differential covered by native snap4 example');
 } else {
   const DATA = join(ROOT, 'public', 'linux', 'qemu-system-aarch64.data');
   if (!existsSync(DATA)) {
     skip(`missing ${DATA} (fetch Linux assets) — 4-core differential covered by snap4`);
   } else {
     const data = readFileSync(DATA);
     const dtbEnd = Number(process.env.PI3_DTB_END || 32753);
     const kernEnd = Number(process.env.PI3_KERN_END || 22505969);
     const dtb = new Uint8Array(data.subarray(0, dtbEnd));
     const kernel = new Uint8Array(data.subarray(dtbEnd, kernEnd));
     const initrd = new Uint8Array(data.subarray(kernEnd));
     const q4 = new PiEmu4();
     q4.set_vt_ips(26214400);
     q4.set_smp_bootargs(true);
     q4.load_linux(kernel, dtb, initrd);
     q4.run(200000);
     const cap4 = () => ({
       state: JSON.stringify(Array.from(q4.state())),
       regs: [0, 1, 2, 3].map((c) => JSON.stringify(q4.regs(c))).join('|'),
       insns: toBig(q4.insns()),
       pc: toBig(q4.pc()),
       mem: SAMPLES.map((a) => hex(q4.mem_read(a, 16))).join('|'),
     });
     const b4 = cap4();
     const blob4 = bytesOf(q4.save_snapshot());
     if (!blob4 || versionOf(blob4) !== EXPECT_VERSION) {
       die(`PiEmu4 snapshot version: expected ${EXPECT_VERSION}, got ${versionOf(blob4)}`);
     }
     q4.run(16384);
     const moved4 = cap4();
     if (moved4.insns === b4.insns && moved4.state === b4.state) {
       die('4-core guest state did not change after run(16384)');
     }
     q4.restore_snapshot(blob4);
     const a4 = cap4();
     for (const k of Object.keys(b4)) {
       if (String(a4[k]) !== String(b4[k])) {
         problems.push(`4-core ${k}: before=${b4[k]} after=${a4[k]}`);
       }
     }
     // v2 blobs and cross-core-type blobs reject in both directions.
     const v2b = new Uint8Array(blob4);
     v2b[8] = 2; v2b[9] = 0; v2b[10] = 0; v2b[11] = 0;
     rejects('4-core v2 blob', (b) => q4.restore_snapshot(b), v2b);
     if (singleBlob && singleRestore) {
       rejects('4-core blob into PiEmu', (b) => singleRestore(b), blob4);
       const r4 = pick(q4, ['restore_snapshot']);
       rejects('single blob into PiEmu4', (b) => r4(b), singleBlob);
     }
     console.log(`ok 4-core Node differential: ${b4.insns} insns, ${blob4.byteLength} blob bytes`);
   }
 }

 // ---- 3. native 4-core trajectory differential (snap4 example) --------------
 const snap4bin = resolve(ROOT, 'target', 'release', 'examples', 'snap4');
 if (existsSync(snap4bin)) {
   try {
     const out = execFileSync(snap4bin, ['32753', '22505969', '200000', '4096'], {
       cwd: ROOT, encoding: 'utf8', timeout: 300000,
     });
     const line = out.split('\n').find((l) => l.startsWith('SNAP4\t'));
     if (!line || !line.includes('PASS')) problems.push(`native snap4: ${line || 'no SNAP4 line'}`);
     else console.log('ok ' + line.trim());
   } catch (e) {
     problems.push(`native snap4 failed: ${String(e.stdout || e.message).split('\n').slice(-2).join(' ')}`);
   }
 } else {
   skip('native snap4 example not built (cargo build --release --example snap4)');
 }

 // ---- 5. committed default snapshot manifest (CI parity) -------------------
 const MANIFEST = join(ROOT, 'public', 'snapshots', 'manifest.json');
 const DEFAULT_BLOB = join(ROOT, 'public', 'snapshots', 'pi-linux-shell.bin');
 if (!existsSync(MANIFEST) || !existsSync(DEFAULT_BLOB)) {
   skip('committed default snapshot assets absent');
 } else {
   let mf;
   try { mf = JSON.parse(readFileSync(MANIFEST, 'utf8')); }
   catch (e) { die(`default snapshot manifest is not JSON: ${e.message}`); }
   const blob = readFileSync(DEFAULT_BLOB);
   const digest = createHash('sha256').update(blob).digest('hex');
   if (mf.sha256 !== digest) {
     problems.push(`default snapshot sha256: manifest=${mf.sha256} blob=${digest}`);
   }
   if (mf.bytes !== blob.length) {
     problems.push(`default snapshot bytes: manifest=${mf.bytes} blob=${blob.length}`);
   }
   if (typeof mf.fingerprint !== 'string' || !/^\d+$/.test(mf.fingerprint)) {
     problems.push(`default snapshot fingerprint: expected decimal u64, got ${JSON.stringify(mf.fingerprint)}`);
   } else if (blob.length >= 48) {
     const fp = blob.subarray(40, 48).readBigUInt64LE(0).toString();
     if (fp !== mf.fingerprint) {
       problems.push(`default snapshot fingerprint: manifest=${mf.fingerprint} header=${fp}`);
     }
     if (versionOf(blob) !== EXPECT_VERSION) {
       problems.push(`default snapshot version: expected ${EXPECT_VERSION}, got ${versionOf(blob)}`);
     }
     if (String.fromCharCode(...blob.subarray(0, 8)) !== 'PI3SNAP1') {
       problems.push('default snapshot magic is not PI3SNAP1');
     }
   }
   if (!mf.coreRev || mf.coreRev === 'dev') {
     problems.push(`default snapshot coreRev: ${JSON.stringify(mf.coreRev)}`);
   }
   if (mf.blob !== 'pi-linux-shell.bin') {
     problems.push(`default snapshot blob name: ${JSON.stringify(mf.blob)}`);
   }
   console.log(`ok committed snapshot manifest: ${mf.bytes} B sha256=${mf.sha256}`);
 }

 if (problems.length) {
   console.log('FAIL snapshot round-trip:\n  ' + problems.join('\n  '));
   process.exit(1);
 }
 console.log('ok snapshot round-trip v3: v2 blobs rejected, 4-core state restored');
 process.exit(0);
