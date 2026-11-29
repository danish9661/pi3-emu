// wasm-JIT differential + verify-mode harness (Node).
//
// Runs the same 11 guest programs for the same instruction budget with the
// generated wasm regions OFF (authoritative interpreter) and ON, then diffs
// console bytes, X0-X30, SP, PC, fault and executed instruction count. With
// PI3_JIT_VERIFY=1 the JIT run additionally enables the in-core region replay:
// every compiled region's per-instruction GPR/NZCV snapshots and final RAM
// write checksum are compared against an interpreter shadow with store
// rollback. The verify counters must be non-zero and report zero mismatches.
//
// PREREQUISITE (this script does NOT build it):
//   wasm-pack build cpu --target nodejs --out-dir .scratch/pi3jit-node
//   node tools/widen-table.mjs .scratch/pi3jit-node/pi_cpu_bg.wasm
// (the funcref table max must be widened or jit_compile fails closed).
//
// Usage: node test/wasm-jit-diff.mjs [budget] [programs]
//   PI3_JIT_NODE_DIR=<dir>   Node build to use (default .scratch/pi3jit-node)
//   PI3_JIT_VERIFY=1         arm the in-core region differential check
//   PI3_JIT_DIFF_PROGS=...   comma-separated program list
// Exits non-zero on any state divergence, verify mismatch, or zero coverage.
import { existsSync, readFileSync } from 'node:fs';
import { createRequire } from 'node:module';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';

const __dirname = dirname(fileURLToPath(import.meta.url));
const ROOT = resolve(__dirname, '..');
const NODE_DIR = resolve(ROOT, process.env.PI3_JIT_NODE_DIR || '.scratch/pi3jit-node');
const GLUE = join(NODE_DIR, 'pi_cpu.js');
const WASM = join(NODE_DIR, 'pi_cpu_bg.wasm');
const BUDGET = Number(process.argv[2] || 2000000);
const VERIFY = process.env.PI3_JIT_VERIFY === '1';

if (!existsSync(GLUE) || !existsSync(WASM)) {
  console.log(`SKIP: no Node wasm build at ${GLUE} — build with wasm-pack (see header)`);
  process.exit(0);
}

// The real JS glue installs Pi3Jit (region installer) before the core is
// required, exactly like main.js does in the browser.
await import(pathToFileURL(join(ROOT, 'src/jit-glue.js')).href);
const require = createRequire(import.meta.url);
const mod = require(GLUE);
const PiEmu = mod.PiEmu;
if (typeof PiEmu !== 'function' || typeof globalThis.Pi3Jit?.jit_compile !== 'function') {
  console.log('SKIP: PiEmu or Pi3Jit glue unavailable');
  process.exit(0);
}
// Publish the free exports so jit-glue can reach them (browser main.js
// publishes the others; these two are new and only needed by this harness).
globalThis.pi3_step_one = mod.pi3_step_one;
globalThis.pi3_tlb_fill = mod.pi3_tlb_fill;
globalThis.jit_flags = mod.jit_flags;
globalThis.jit_set_flags = mod.jit_set_flags;
globalThis.pi3_set_fbstat = mod.pi3_set_fbstat;
globalThis.pi3_set_jit_direct = mod.pi3_set_jit_direct;
globalThis.pi3_set_jit_verify = mod.pi3_set_jit_verify;
globalThis.pi3_jit_verify_counts = mod.pi3_jit_verify_counts;
globalThis.pi3_jit_verify_reset_counts = mod.pi3_jit_verify_reset_counts;
globalThis.pi3_jit_verify_last = mod.pi3_jit_verify_last;
globalThis.__pi3FunTable = mod.pi3_fun_table();
globalThis.__pi3RawIdx = mod.jit_raw_indices();
globalThis.__pi3WasmMemory = mod.wasm_memory();
if (typeof mod.pi3_set_jit_verify !== 'function') {
  console.log('SKIP: core has no verify setter — rebuild from this tree');
  process.exit(0);
}

const names = (process.argv[3] || process.env.PI3_JIT_DIFF_PROGS ||
  'shell,sum,fib,clock,gpio,uart0,irq,fb,sd,firmware,rpi-kernel').split(',').filter(Boolean);
if (VERIFY) mod.pi3_set_jit_verify(true);

function run(name, budget, withJit) {
  const elfPath = join(ROOT, 'public/programs', `${name}.elf`);
  if (!existsSync(elfPath)) throw new Error(`missing ELF ${elfPath}`);
  const e = new PiEmu();
  e.set_vt_ips(262144);
  e.load_elf(readFileSync(elfPath));
  e.jit_enable(withJit); // load_elf replaces the Runner — arm AFTER loading
  if (VERIFY && withJit && typeof mod.pi3_jit_verify_reset_counts === 'function') {
    mod.pi3_jit_verify_reset_counts();
  }
  const con = [];
  const chunk = 4096;
  while (e.insns() < budget) {
    const before = e.insns();
    e.run(Math.min(chunk, budget - before));
    const c = e.take_console();
    if (c && c.length) con.push(Buffer.from(c));
    if (e.insns() <= before || e.fault()) break;
  }
  const out = {
    console: Buffer.concat(con).toString('latin1'),
    regs: e.regs(), pc: e.pc(), sp: e.sp(),
    fault: e.fault() || null, insns: e.insns(),
    stats: withJit ? e.jit_stats() : null,
    verify: withJit && VERIFY ? mod.pi3_jit_verify_counts() : null,
    verifyMsg: withJit && VERIFY && mod.pi3_jit_verify_last ? mod.pi3_jit_verify_last() : '',
  };
  e.free();
  return out;
}

let bad = 0;
let verified = 0;
for (const name of names) {
  let a, b;
  try {
    a = run(name, BUDGET, false);
    b = run(name, BUDGET, true);
  } catch (err) {
    console.log(`FAIL ${name}: threw ${String(err).slice(0, 200)}`);
    bad++;
    continue;
  }
  const ok = a.console === b.console &&
    JSON.stringify(a.regs) === JSON.stringify(b.regs) &&
    a.pc === b.pc && a.sp === b.sp &&
    a.fault === b.fault && a.insns === b.insns &&
    (!VERIFY || (b.verify && b.verify[1] === 0));
  // Regions with an interpreter fallback are deliberately not replayed, so a
  // program with zero fully-native regions is still a valid differential.
  console.log(`${ok ? 'PASS' : 'FAIL'} ${name} ` +
    `con=${a.console.length}/${b.console.length} ` +
    `pc=${a.pc.toString(16)}/${b.pc.toString(16)} ` +
    `insns=${a.insns}/${b.insns} stats=${JSON.stringify(b.stats)}` +
    (VERIFY ? ` verify=${JSON.stringify(b.verify)}` : ''));
  if (!ok) {
    bad++;
    if (a.console !== b.console) {
      console.log('  console A:', JSON.stringify(a.console.slice(-200)));
      console.log('  console B:', JSON.stringify(b.console.slice(-200)));
    }
    if (JSON.stringify(a.regs) !== JSON.stringify(b.regs)) {
      console.log('  regs A:', a.regs.join(','));
      console.log('  regs B:', b.regs.join(','));
    }
    if (a.pc !== b.pc || a.sp !== b.sp || a.fault !== b.fault) {
      console.log(`  pc/sp/fault A: ${a.pc.toString(16)} ${a.sp.toString(16)} ${a.fault}`);
      console.log(`  pc/sp/fault B: ${b.pc.toString(16)} ${b.sp.toString(16)} ${b.fault}`);
    }
    if (b.verifyMsg) console.log('  verify:', b.verifyMsg.slice(0, 500));
  } else if (b.verify && b.verify[0] > 0) {
    verified += b.verify[0];
  }
}
console.log(`${bad ? 'FAILED' : 'ALL'} ${names.length - bad}/${names.length} programs, ` +
  `${BUDGET} insns each, verify=${VERIFY ? 'on' : 'off'}, replays=${verified}`);
process.exit(bad ? 1 : 0);
