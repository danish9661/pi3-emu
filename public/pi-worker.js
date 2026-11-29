// Two protocols on ONE reusable module worker (no core edits, no app
// behaviour changes on the default path):
//
// A) Throughput probe (UNCHANGED, used by test/worker-mips.mjs):
//    in:  { guest: 'fib.elf', budget: 20000000, chunk: 1000000,
//           flag?: Int32Array backed by SharedArrayBuffer }
//    out: { insns, emuMs, mips, fault }  |  { error }
//    The optional SAB is ONLY a completion flag (0=running, 1=done, 2=error);
//    core state is never shared. Results always travel via postMessage.
//
// B) pi-linux session (NEW, opt-in via ?worker=1 in src/main.js). A message
//    with a `type` beginning "linux-" drives a single long-lived PiEmu that
//    boots the REAL kernel8.img. The main thread stays responsive (rAF + input)
//    while the worker executes the interpreter:
//    in:  { type:'linux-init', data:ArrayBuffer, slice, vtIps, quiet }
//         { type:'linux-run', count, slices }
//         { type:'linux-key', code }
//         { type:'linux-dispose' }
//    out: { type:'linux-ready', entry, console:Uint8Array, insns, pc, sp,
//           fault, steps }  |  { type:'linux-tick', ... } |
//         { type:'linux-disposed' } | { type:'linux-error', message }
//    The .data slicing is the same table as public/linux/load.js:
//    dtb 0:32753, kernel 32753:22505969, initrd = the rest.
//
// This file is a static asset: vite copies public/ -> dist/, so it is served
// at /pi-worker.js by `vite preview` and imports ./pi_cpu/pi_cpu.js same-origin.

let PiEmu = null;

async function ensureCore() {
  if (PiEmu) return;
  const url = new URL('./pi_cpu/pi_cpu.js', self.location.href).href;
  const mod = await import(/* @vite-ignore */ url);
  await mod.default(); // resolves ./pi_cpu_bg.wasm relative to pi_cpu.js
  PiEmu = mod.PiEmu;
}

// ---- (B) pi-linux session state -----------------------------------------
const DTB_END = 32753, KERN_END = 22505969;
let linuxPi = null;
let linuxLastWall = 0;

function takeState(pi, type, extra) {
  // Drain console AFTER run() and BEFORE replying — same choke point as the
  // main-thread takeConsole(). Transfer the buffer so big console dumps do
  // not get structured-clone copied.
  const console = pi.take_console();
  let fault = null;
  try { fault = pi.fault() || null; } catch (_) {}
  const out = {
    type,
    console,
    insns: pi.insns(),
    pc: pi.pc() >>> 0,
    sp: pi.sp() >>> 0,
    fault,
  };
  if (extra) Object.assign(out, extra);
  self.postMessage(out, console && console.length ? [console.buffer] : []);
}

async function handleLinux(d) {
  switch (d.type) {
    case 'linux-init': {
      await ensureCore();
      if (linuxPi) { try { linuxPi.free(); } catch (_) {} linuxPi = null; }
      const pi = new PiEmu();
      // Same host tunables as bootPiLinux(), in the SAME order (set before
      // load_linux so patch_dtb_chosen sees loglevel/vt at build time).
      pi.set_slice((d.slice >>> 0) || 4096);
      pi.set_vt_ips((d.vtIps >>> 0) || 0);
      pi.set_quiet(d.quiet !== false);
      const bytes = new Uint8Array(d.data);
      const dtb = bytes.slice(0, DTB_END);
      const kernel = bytes.slice(DTB_END, KERN_END);
      const initrd = bytes.slice(KERN_END);
      const entry = pi.load_linux(kernel, dtb, initrd);
      linuxPi = pi;
      linuxLastWall = performance.now();

      // Mirror bootPiLinux()'s initial budget: up to 500 x 4K slices until
      // 2M insns, so the first paint already shows the kernel deep in boot.
      // wall_tick() is a no-op under vt_ips != 0 (the Linux path always sets
      // LINUX_IPS); the call is kept for trajectory fidelity with the main
      // thread's runSlice() and costs nothing.
      let steps = 0;
      for (let i = 0; i < 500; i++) {
        const now = performance.now();
        const dus = Math.max(0, Math.floor((now - linuxLastWall) * 1000));
        linuxLastWall = now;
        pi.wall_tick(dus);
        pi.run(4096);
        steps++;
        let f = null;
        try { f = pi.fault(); } catch (_) {}
        if (f) break;
        if (pi.insns() >= 2000000) break;
      }
      takeState(pi, 'linux-ready', { entry: entry >>> 0, steps });
      return;
    }
    case 'linux-run': {
      if (!linuxPi) throw new Error('linux session not initialized');
      const count = (d.count >>> 0) || 4096;
      const slices = Math.max(1, (d.slices >>> 0) || 1);
      const t0 = performance.now();
      // One wall_tick up front + ONE pi.run(count*slices) — exactly the
      // runSliceN() shape on the main thread. run_to() chunks internally at
      // runner.slice (4096), so the guest trajectory is identical; only the
      // wasm<->JS crossing count changes.
      const now = performance.now();
      const dus = Math.max(0, Math.floor((now - linuxLastWall) * 1000));
      linuxLastWall = now;
      linuxPi.wall_tick(dus);
      linuxPi.run(count * slices);
      const emuMs = performance.now() - t0;
      takeState(linuxPi, 'linux-tick', { emuMs, steps: slices });
      return;
    }
    case 'linux-key': {
      if (linuxPi) linuxPi.push_key((d.code >>> 0) & 0xff);
      return; // fire-and-forget: no reply, keeps the input path cheap
    }
    case 'linux-dispose': {
      if (linuxPi) { try { linuxPi.free(); } catch (_) {} linuxPi = null; }
      self.postMessage({ type: 'linux-disposed' });
      return;
    }
    default:
      throw new Error('unknown linux message type: ' + d.type);
  }
}

// ---- (A) throughput probe (original body, unchanged) --------------------
async function handleProbe(d) {
  const guest = String(d.guest || 'fib.elf');
  const budget = Number(d.budget) || 20000000;
  const chunk = Number(d.chunk) || 1000000;
  // SAB flag is optional and independent of the measurement.
  const flag = d.flag && typeof SharedArrayBuffer !== 'undefined' &&
               d.flag.buffer instanceof SharedArrayBuffer
    ? new Int32Array(d.flag.buffer) : null;
  if (flag) Atomics.store(flag, 0, 0);

  try {
    await ensureCore();
    const res = await fetch(new URL('./programs/' + guest, self.location.href).href);
    if (!res.ok) throw new Error('guest fetch ' + res.status);
    const pi = new PiEmu();
    pi.load_elf(new Uint8Array(await res.arrayBuffer()));

    // Fixed workload, identical loop on the main thread (test/worker-mips.mjs).
    const t0 = performance.now();
    let done = 0;
    while (done < budget) {
      const n = pi.run(Math.min(chunk, budget - done));
      done += n;
      if (n === 0) break; // fault/park: don't spin on a halted guest
    }
    const emuMs = performance.now() - t0;
    const insns = pi.insns();
    const fault = pi.fault() || null;
    const out = { insns, emuMs, mips: insns / emuMs / 1000, fault };
    pi.free();
    self.postMessage(out);
    if (flag) { Atomics.store(flag, 0, 1); Atomics.notify(flag, 0); }
  } catch (e) {
    const msg = String((e && e.stack) || e);
    self.postMessage({ error: msg });
    if (flag) { Atomics.store(flag, 0, 2); Atomics.notify(flag, 0); }
  }
}

self.onmessage = async (ev) => {
  const d = ev.data || {};
  // Probe messages (worker-mips.mjs) have NO `type` field — keep them on the
  // original path verbatim. Session messages carry a `linux-*` type.
  if (typeof d.type === 'string' && d.type.indexOf('linux-') === 0) {
    try {
      await handleLinux(d);
    } catch (e) {
      self.postMessage({ type: 'linux-error', message: String((e && e.stack) || e) });
    }
    return;
  }
  await handleProbe(d);
};
