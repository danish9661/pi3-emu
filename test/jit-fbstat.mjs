// PI3_FBSTAT probe: boot a guest with the wasm JIT on and the fallback-word
// histogram armed, then print the most common guest words the emitter could
// not handle natively. The flag is read once into a OnceLock in cpu/src/wasm.rs
// (never per instruction); in the browser/Node the same switch is exposed as
// PiEmu.set_fbstat(true) / ?fbstat=1 because those runtimes have no env.
//
// Prerequisite (this script does NOT build it):
//   wasm-pack build cpu --target nodejs --out-dir .scratch/pi3jit-node
//   node tools/widen-table.mjs .scratch/pi3jit-node/pi_cpu_bg.wasm
// (The second step widens the funcref table max so jit_compile can grow it.
//  Without it the JIT fails closed to the interpreter and the probe SKIPs.)
//
// Usage: node test/jit-fbstat.mjs [guest] [insns]
import { execFileSync } from 'node:child_process';
import { existsSync, readFileSync } from 'node:fs';
import { createRequire } from 'node:module';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';

const __dirname = dirname(fileURLToPath(import.meta.url));
const ROOT = join(__dirname, '..');
const NODE_DIR = resolve(ROOT, '.scratch/pi3jit-node');
const GLUE = join(NODE_DIR, 'pi_cpu.js');
const WASM = join(NODE_DIR, 'pi_cpu_bg.wasm');
const guest = process.argv[2] || 'firmware';
const insns = Number(process.argv[3] || 10000000);

const skip = (m) => { console.log(`SKIP: ${m}`); process.exit(0); };
if (!existsSync(GLUE) || !existsSync(WASM)) {
  skip(`no Node wasm build — run: wasm-pack build cpu --target nodejs --out-dir .scratch/pi3jit-node`);
}
// Idempotent: widen only if this build has not been patched yet.
execFileSync(process.execPath, [join(ROOT, 'tools/widen-table.mjs'), WASM], { stdio: 'pipe' });

await import(pathToFileURL(join(ROOT, 'src/jit-glue.js')).href); // installs globalThis.Pi3Jit
const require = createRequire(import.meta.url);
const mod = require(GLUE);
const PiEmu = mod.PiEmu;
if (typeof PiEmu !== 'function' || typeof globalThis.Pi3Jit?.jit_compile !== 'function') {
  skip('PiEmu or Pi3Jit glue unavailable');
}
// Publish the core's memory/funcref table and the raw setters, mirroring
// main.js::loadCore() in the browser.
globalThis.pi3_step_one = mod.pi3_step_one;
globalThis.pi3_tlb_fill = mod.pi3_tlb_fill;
globalThis.jit_flags = mod.jit_flags;
globalThis.jit_set_flags = mod.jit_set_flags;
globalThis.pi3_set_fbstat = mod.pi3_set_fbstat;
globalThis.pi3_set_jit_direct = mod.pi3_set_jit_direct;
globalThis.__pi3FunTable = mod.pi3_fun_table();
globalThis.__pi3RawIdx = mod.jit_raw_indices();
globalThis.__pi3WasmMemory = mod.wasm_memory();

const elf = join(ROOT, 'public/programs', `${guest}.elf`);
if (!existsSync(elf)) skip(`missing guest ELF ${elf}`);
const emu = new PiEmu();
emu.set_fbstat(true);
if (typeof emu.set_jit_direct === 'function') emu.set_jit_direct(true);
emu.set_vt_ips(262144);
emu.load_elf(readFileSync(elf));
// load_elf() replaces the Runner — arm the JIT AFTER loading.
emu.jit_enable(true);

const chunk = 1 << 18;
const start = emu.insns();
while (emu.insns() - start < insns) {
  const before = emu.insns();
  emu.run(Math.min(chunk, insns - (before - start)));
  if (emu.insns() <= before) break; // parked or faulted
}
const ran = emu.insns() - start;
const stats = emu.jit_stats();
const fb = emu.jit_fallback_stats();
const con = emu.take_console();
console.log(`${guest}: ${ran} insns, ${con.length} console bytes, ` +
  `jit regions=${stats[0]} calls=${stats[1]} bails=${stats[2]} insns-in-regions=${stats[3]}`);
console.log(`top fallback words (${fb.length / 2}):`);
for (let i = 0; i < fb.length; i += 2) {
  console.log(`  0x${(fb[i] >>> 0).toString(16).padStart(8, '0')}  ${fb[i + 1]}`);
}
if (!stats[1]) { console.log('FAIL: no JIT region calls'); process.exit(1); }
if (!fb.length) { console.log('FAIL: histogram empty with PI3_FBSTAT armed'); process.exit(1); }
console.log('ok');
