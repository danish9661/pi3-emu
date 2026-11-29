// JS side of the minimal wasm JIT for pi-cpu.
// Modelled on the JIT block (jitCompile/jitReset) in danish9661/sbc-emu,
// web/worker.js, BSD-3-Clause: https://github.com/danish9661/sbc-emu
// Adaptation: a compiled block is a standalone WebAssembly module exporting
// `f(cpu,bus,ram,utlb,budget)->i32`. Host calls (pi3_step_raw / pi3_fill_raw /
// jit_flags_raw / jit_set_flags_raw) are NOT JS imports: the generated module
// reaches them with `call_indirect` through the CORE module's exported funcref
// table. We instantiate each block with
//   { env: { memory: mem, table: globalThis.__pi3FunTable } }
// so its helper table indices stay valid. No JS→wasm callback per fallback
// instruction. If the table is not published (older core, or load failed),
// jit_compile returns -1 and the interpreter takes over — never throws.
//
// main.js loads this as a CLASSIC script BEFORE it dynamically imports the
// wasm-bindgen core (pi_cpu/pi_cpu.js). wasm-bindgen resolves Rust externs
// declared with #[wasm_bindgen(js_namespace = Pi3Jit)] to methods on this
// object, so globalThis.Pi3Jit must exist when the core module is evaluated.
// Immediately after importing the core, main.js publishes its exported
// funcref table as globalThis.__pi3FunTable (via wasm_bindgen::function_table)
// and the baked helper indices as globalThis.__pi3RawIdx. Until then there is
// no table, and jit_compile returns -1 (the interpreter takes over).
//
// Memory discovery (deferred to each call, since the core is not loaded yet
// at script-evaluation time): use globalThis.__pi3WasmMemory if it is a
// WebAssembly.Memory, or if its `.memory` is one (e.g. a module namespace or
// a PiEmu instance); otherwise scan globalThis's own properties for the first
// object with a WebAssembly.Memory `.memory`. No match => compile fails (-1).
// Pointers are wasm i32s (use |0 / >>>0).
(function () {
  'use strict';

  function findMemory() {
    const WasmMemory = globalThis.WebAssembly && WebAssembly.Memory;
    if (!WasmMemory) return null;
    const ok = (m) => m instanceof WasmMemory && m.buffer;
    const direct = globalThis.__pi3WasmMemory;
    if (ok(direct)) return direct;
    if (direct && ok(direct.memory)) return direct.memory;
    for (const key of Object.getOwnPropertyNames(globalThis)) {
      let v;
      try { v = globalThis[key]; } catch (_) { continue; }
      if (v && typeof v === 'object') {
        if (ok(v.memory)) return v.memory;
        if (ok(v)) return v;
      }
    }
    return null;
  }

  // The core's funcref table (published by main.js via pi3_fun_table()).
  // Only a real funcref table can serve `call_indirect`; an externref table
  // would make every helper call trap at runtime.
  function findTable() {
    const T = globalThis.WebAssembly && WebAssembly.Table;
    const t = globalThis.__pi3FunTable;
    if (!T || !(t instanceof T)) return null;
    // Table.prototype.type() is not available in every JS engine (Node 22's
    // V8 lacks it). If this were the wrong reference type, WebAssembly.Instance
    // would reject the funcref import below and jit_compile returns -1 anyway.
    return t;
  }

  const fns = [];   // index -> compiled block's exported f
  const free = [];  // recycled indices
  let calls = 0, failures = 0;

  function jit_compile(ptr, len) {
    try {
      const mem = findMemory();
      if (!mem) throw new Error('wasm memory not found');
      const table = findTable();
      if (!table) throw new Error('core funcref table not published');
      ptr >>>= 0; len >>>= 0;
      // Copy the bytes: buffer growth would detach a live view.
      const bytes = new Uint8Array(mem.buffer, ptr, len).slice();
      const mod = new WebAssembly.Module(bytes);
      // Host wrappers are harmless EXTRA import properties for this module
      // (it imports only memory + table); older cores that still import the
      // wrappers keep working. Extra keys are ignored by WebAssembly.Instance.
      const inst = new WebAssembly.Instance(mod, { env: {
        memory: mem,
        table,
        pi3_step_one: globalThis.pi3_step_one,
        pi3_tlb_fill: globalThis.pi3_tlb_fill,
        jit_flags: globalThis.jit_flags,
        jit_set_flags: globalThis.jit_set_flags,
      } });
      const f = inst.exports && inst.exports.f;
      if (typeof f !== 'function') throw new Error('block has no export f');
      const idx = free.length ? free.pop() : fns.length;
      fns[idx] = f;
      return idx | 0;
    } catch (e) {
      failures++;
      globalThis.__pi3JitLastError = String(e && e.message || e);
      return -1; // interpreter takes over
    }
  }

  // Region ABI: f(cpu, bus, ram, utlb, budget) -> i32 (guest insns / -1).
  function jit_call(idx, cpu_ptr, bus_ptr, ram_ptr, utlb_ptr, budget) {
    if (!Number.isInteger(idx) || idx < 0 || idx >= fns.length) { failures++; return -1; }
    const f = fns[idx];
    if (typeof f !== 'function') { failures++; return -1; }
    calls++;
    try { return f(cpu_ptr | 0, bus_ptr | 0, ram_ptr | 0, utlb_ptr | 0, budget | 0) | 0; }
    catch (e) {
      failures++;
      globalThis.__pi3JitLastError = String(e && e.message || e);
      return -1;
    }
  }

  function jit_reset() {
    for (let i = 0; i < fns.length; i++) {
      if (typeof fns[i] === 'function') free.push(i);
      fns[i] = null;
    }
  }

  // [live modules (after reset: 0), call dispatches, failures]
  function jit_stats() { return [fns.length - free.length, calls, failures]; }

  globalThis.Pi3Jit = { jit_compile, jit_call, jit_reset, jit_stats };
})();
