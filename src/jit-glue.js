// JS side of the minimal wasm JIT for pi-cpu.
// Modelled on the JIT block (jitCompile/jitReset) in danish9661/sbc-emu,
// web/worker.js, BSD-3-Clause: https://github.com/danish9661/sbc-emu
//
// A compiled region is a standalone WebAssembly module exporting
// `f(cpu,bus,ram,utlb,budget)->i32`. Host calls (pi3_step_raw / pi3_fill_raw /
// jit_flags_raw / jit_set_flags_raw / jit_fallback_raw) are NOT JS imports: the
// generated module reaches them with `call_indirect` through the CORE module's
// exported funcref table. NEW: the region export itself is installed into that
// SAME table (`t.grow(1); t.set(idx, f)`), so Rust enters it with call_indirect
// and pays no JS frame per region call. The table's max LEB is widened in
// build.sh (tools/widen-table.mjs); without that patch `grow` throws and we
// fail closed to the interpreter. `PI3_WASMJIT_JS=1` keeps the old JS dispatch
// for A/B (Rust calls our `jit_call` shim, which reads the same table entry).
//
// main.js loads this as a CLASSIC script BEFORE it dynamically imports the
// wasm-bindgen core (pi_cpu/pi_cpu.js). wasm-bindgen resolves Rust externs
// declared with #[wasm_bindgen(js_namespace = Pi3Jit)] to methods on this
// object, so globalThis.Pi3Jit must exist when the core module is evaluated.
// Immediately after importing the core, main.js publishes its exported
// funcref table as globalThis.__pi3FunTable (via wasm_bindgen::function_table)
// and the baked helper indices as globalThis.__pi3RawIdx. Until then there is
// no table, and jit_compile returns -1 (the interpreter takes over).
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
    return t;
  }

  // One-shot flag detection. In the browser there is no process.env, so the
  // same knobs are available as globals / query params. The Rust setters are
  // exported by cpu/src/wasm.rs and only read on atomic loads afterwards.
  let flagsDone = false;
  function detectFlags() {
    if (flagsDone) return;
    flagsDone = true;
    const env = (typeof process !== 'undefined' && process.env) || {};
    const q = (typeof location !== 'undefined' && location.search)
      ? new URLSearchParams(location.search) : null;
    const jsFallback = env.PI3_WASMJIT_JS === '1' || globalThis.PI3_WASMJIT_JS === 1 ||
      globalThis.PI3_WASMJIT_JS === '1' || (q && q.get('wasmjitjs') === '1');
    const fbstat = env.PI3_FBSTAT === '1' || globalThis.PI3_FBSTAT === 1 ||
      globalThis.PI3_FBSTAT === '1' || (q && q.get('fbstat') === '1');
    // PI3_JIT_VERIFY: region-vs-interpreter differential check. The Rust flag
    // is local to cpu/src/jit_wasm.rs (the shared flag lists are not in scope)
    // and is set through the exported free function. Browser module exports
    // are not global, so a Node harness publishes it; a browser harness can
    // call Pi3Jit.setVerify(true) after importing the core module directly.
    const verify = env.PI3_JIT_VERIFY === '1' || globalThis.PI3_JIT_VERIFY === 1 ||
      globalThis.PI3_JIT_VERIFY === '1' || (q && q.get('jitverify') === '1');
    const emu = globalThis.__pi3Emu;
    // jit_compile runs INSIDE PiEmu::run(), while wasm-bindgen holds a &mut
    // borrow of the emu. Calling an emu METHOD there throws "recursive use of
    // an object detected" — free functions have no borrow, so prefer those.
    // When only the module methods are reachable (browser main.js publishes
    // neither free setter), defer to a microtask, i.e. after run() returns.
    const apply = (free, method, on) => {
      if (free) { try { free(on); return; } catch (_) {} }
      if (emu && method) {
        try { method.call(emu, on); }
        catch (_) { queueMicrotask(() => { try { method.call(emu, on); } catch (_) {} }); }
      }
    };
    apply(globalThis.pi3_set_jit_direct, emu && emu.set_jit_direct, !jsFallback);
    // Do not turn the histogram OFF here: an explicit set_fbstat(true) from a
    // test harness must survive a later lazy detect.
    if (fbstat) apply(globalThis.pi3_set_fbstat, emu && emu.set_fbstat, true);
    if (verify) {
      // No instance method exists: the setter is a free function exported
      // from jit_wasm.rs. If it has not been published yet, Pi3Jit.setVerify
      // below retries on the next call.
      try { if (globalThis.pi3_set_jit_verify) globalThis.pi3_set_jit_verify(true); }
      catch (_) { /* leave verify off; never break the emulator */ }
    }
  }

  const fns = [];   // table index -> true when a region is installed there
  const free = [];  // recycled table indices
  let calls = 0, failures = 0;

  function jit_compile(ptr, len) {
    try {
      detectFlags();
      const mem = findMemory();
      if (!mem) throw new Error('wasm memory not found');
      const table = findTable();
      if (!table) throw new Error('core funcref table not published');
      ptr >>>= 0; len >>>= 0;
      // Copy the bytes: buffer growth would detach a live view.
      const bytes = new Uint8Array(mem.buffer, ptr, len).slice();
      const mod = new WebAssembly.Module(bytes);
      // Host wrappers are harmless EXTRA import properties for this module
      // (it imports only memory + table); older cores keep working.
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
      // Install into the CORE's table so Rust can call it with call_indirect
      // (no JS frame). grow returns the OLD length == the new slot's index.
      const idx = free.length ? free.pop() : table.grow(1);
      if (!Number.isInteger(idx) || idx < 0 || idx === 0xffffffff) {
        throw new Error('funcref table full (max LEB widened by build.sh?)');
      }
      table.set(idx, f);
      fns[idx] = true;
      return idx | 0;
    } catch (e) {
      failures++;
      globalThis.__pi3JitLastError = String(e && e.message || e);
      return -1; // interpreter takes over
    }
  }

  // Region ABI: f(cpu, bus, ram, utlb, budget) -> i32 (guest insns / -1).
  // Default is the Rust direct call_indirect; this shim is only used when the
  // JS fallback flag is set (A/B). It reads the SAME table slot.
  function jit_call(idx, cpu_ptr, bus_ptr, ram_ptr, utlb_ptr, budget) {
    const table = findTable();
    const f = table ? table.get(idx) : null;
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
    const table = findTable();
    for (let i = 0; i < fns.length; i++) {
      if (!fns[i]) continue;
      try { if (table) table.set(i, null); } catch (_) {}
      free.push(i);
      fns[i] = null;
    }
  }

  // [live regions (after reset: 0), JS-dispatch calls, failures]
  function jit_stats() {
    let live = 0;
    for (let i = 0; i < fns.length; i++) if (fns[i]) live++;
    return [live, calls, failures];
  }

  // Verify-mode control. The Rust setter/counters are free exports of the
  // core; Node harnesses publish them as globals (see test/wasm-jit-diff.mjs).
  // Never throws into the emulator if an older core lacks them.
  function setVerify(on) {
    try {
      if (globalThis.pi3_set_jit_verify) { globalThis.pi3_set_jit_verify(!!on); return true; }
    } catch (_) {}
    return false;
  }
  function verifyCounts() {
    try {
      if (globalThis.pi3_jit_verify_counts) return globalThis.pi3_jit_verify_counts();
    } catch (_) {}
    return null;
  }

  globalThis.Pi3Jit = { jit_compile, jit_call, jit_reset, jit_stats, setVerify, verifyCounts };
})();
