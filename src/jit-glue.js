// JS side of the minimal wasm JIT for pi-cpu.
// Modelled on the JIT block (jitCompile/jitReset) in danish9661/sbc-emu,
// web/worker.js, BSD-3-Clause: https://github.com/danish9661/sbc-emu
// Adaptation: a compiled block is a standalone WebAssembly module exporting
// `f(cpu,bus,ram,utlb,budget)->i32`. Host calls (pi3_step_one / pi3_tlb_fill)
// are NOT JS imports: the generated module reaches them with `call_indirect`
// through the CORE module's exported funcref table. We instantiate each block
// with `{ env: { memory: mem, table: globalThis.__pi3WasmTable } }`, sharing
// the very same table the core uses, so its host-call indices stay valid.
//
// main.js loads this as a CLASSIC script BEFORE it dynamically imports the
// wasm-bindgen core (pi_cpu/pi_cpu.js). wasm-bindgen resolves Rust externs
// declared with #[wasm_bindgen(js_namespace = Pi3Jit)] to methods on this
// object, so globalThis.Pi3Jit must exist when the core module is evaluated.
// Immediately after importing the core, main.js publishes its exported table
// as globalThis.__pi3WasmTable (the core is built with `--export-table`, so
// that is mod.__indirect_function_table). Until that happens there is no
// table, and jit_compile returns -1 (the interpreter takes over) rather than
// throwing.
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

  // Host helpers published by main.js (wasm-bindgen wrappers are correct;
  // passing RAW exports here made V8 do wasm->wasm calls but corrupted the
  // guest PC in the REPL, so keep the wrappers).
  function rawHosts() {
    const step = globalThis.pi3_step_one;
    const fill = globalThis.pi3_tlb_fill;
    return (typeof step === 'function' && typeof fill === 'function')
      ? { step, fill } : null;
  }

  const fns = [];   // index -> compiled block's exported f
  const free = [];  // recycled indices
  let calls = 0, failures = 0;

  function jit_compile(ptr, len) {
    try {
      const mem = findMemory();
      if (!mem) throw new Error('wasm memory not found');
      const hosts = rawHosts();
      if (!hosts) throw new Error('raw wasm host functions not published');
      ptr >>>= 0; len >>>= 0;
      // Copy the bytes: buffer growth would detach a live view.
      const bytes = new Uint8Array(mem.buffer, ptr, len).slice();
      const mod = new WebAssembly.Module(bytes);
      const table = globalThis.__pi3FunTable; // may be null: extra imports are ignored
      const inst = new WebAssembly.Instance(mod, { env: {
        memory: mem,
        table,
        pi3_step_one: hosts.step,
        pi3_tlb_fill: hosts.fill,
        jit_flags: globalThis.jit_flags,
        jit_set_flags: globalThis.jit_set_flags,
      } });
      const f = inst.exports && inst.exports.f;
      if (typeof f !== 'function') throw new Error('block has no export f');
      const idx = free.length ? free.pop() : fns.length;
      fns[idx] = f;
      return idx | 0;
    } catch (_) {
      failures++;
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
    catch (_) { failures++; return -1; }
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
