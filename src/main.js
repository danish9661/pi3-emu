import './styles.css';
// Classic-script JIT glue: must define globalThis.Pi3Jit before the
// wasm-bindgen core is imported (its js_namespace externs resolve to it).
import './jit-glue.js';
// Whole-VM snapshot store (IndexedDB) for <5 s restores of pi-linux.
import './snapshot.js';

// Pi 3 (BCM2837) emulator demo — pi-cpu core (cpu/, Rust -> wasm) as the
// only CPU. All device models live inside the core's Bus; the page only
// drives slices, keys/buttons, the LED/canvas/audio panels, and the SD
// card Save/Load path. The Linux tab is untouched (qemu-wasm iframe).

const SLICE_INSNS = 4096;
const PWM_SLICE = 512; // FIFO depth 256: 4096-insn chunks overrun it (drops ~86%)
const SMP_SLICE = 512;
const SMP_MAX_ROUNDS = 2000;
const SMP_BUDGET = 20000000;
const MAX_SLICES = 5000;
const DONE_SLICES = 30000; // safety cap for the explicit-done guests
const FB_ADDR = 0x200000; // allocated framebuffer inside guest RAM

const LINUX_MODE = 'linux';
const PI_LINUX_MODE = 'pi-linux';
// M131 opt-in four-core Linux: same real kernel8.img, but a PiEmu4 session
// (4 Cpus + one shared Bus/RAM, real spin-table release). The single-core
// PI_LINUX_MODE above is left byte-identical; qemu-wasm `linux` is untouched.
const PI_LINUX_SMP_MODE = 'pi-linux-smp';
const SMP_MODE = 'smp';
const CLOCK_MODE = 'clock';
const GPIO_MODE = 'gpio';
const FB_MODE = 'fb';
const IRQ_MODE = 'irq';
const LIRQ_MODE = 'lirq';
const UPY_MODE = 'upython';

// Explicit-done selector for PiEmu.done(): 0 = clock/gpio (TMR+0x20),
// 1 = mmu, 2 = dma, 3 = pwm, 4 = i2c, 5 = spi, 6 = sd (all +0x54),
// 7 = periphs/debug/usb/eth (USB DONE: +0xFF0 or +0x54).
const DONE_SEL = {
  clock: 0, gpio: 0, mmu: 1, dma: 2, pwm: 3, i2c: 4, spi: 5, sd: 6,
  periphs: 7, debug: 7, usb: 7, eth: 7,
};

const GPIO_LEDS = [21, 22, 23, 24, 25, 26, 27, 28];
const GPIO_BTN = 29;

export const PROGRAMS = {
  shell: 'shell.elf',
  sum: 'sum.elf',
  fib: 'fib.elf',
  smp: 'smp.elf',
  clock: 'clock.elf',
  gpio: 'gpio.elf',
  fb: 'fb.elf',
  irq: 'irq.elf',
  mmu: 'mmu.elf',
  dma: 'dma.elf',
  pwm: 'pwm.elf',
  i2c: 'i2c.elf',
  spi: 'spi.elf',
  uart1: 'uart1.elf',
  sd: 'sd.elf',
  uart0: 'uart0.elf',
  lirq: 'lirq.elf',
  upython: 'firmware.elf',
  rpikernel: 'rpi-kernel.elf',
  periphs: 'periphs.elf',
  debug: 'debug.elf',
  bench: 'bench.elf',
  usb: 'usb.elf',
  eth: 'eth.elf',
};

const term = document.getElementById('term');
const status = document.getElementById('status');
const runBtn = document.getElementById('run');
const progSel = document.getElementById('prog');
const linuxConfigSel = document.getElementById('linuxConfig');
const linuxThreadsSel = document.getElementById('linuxThreads');
try {
  if (window.SabToggle && linuxThreadsSel) {
    window.SabToggle.bindSelect(linuxThreadsSel);
  }
} catch (_) {}
function syncLinuxSels() {
  const show = progSel.value === LINUX_MODE ? 'inline-block' : 'none';
  if (linuxConfigSel) linuxConfigSel.style.display = show;
  if (linuxThreadsSel) linuxThreadsSel.style.display = show;
}
if (progSel && linuxConfigSel) {
  syncLinuxSels();
  progSel.addEventListener('change', syncLinuxSels);
}
if (progSel) progSel.addEventListener('change', () => syncOskForMode(progSel.value));
const statsEl = document.getElementById('stats');
// pi-linux boot progress panel (quiet kernel: #term stays short for minutes
// while initcalls grind billions of instructions). Hidden for all other
// programs; the stage is derived from execution state, not console text.
const piLinuxInfo = document.getElementById('piLinuxInfo');
const piProgressEl = document.getElementById('piProgress');
const piStageEl = document.getElementById('piStage');
const piPctEl = document.getElementById('piPct');
const piBarFillEl = document.getElementById('piBarFill');
const piMipsEl = document.getElementById('piMips');
const piIpsEl = document.getElementById('piIps');
const piCoreLineEl = document.getElementById('piCoreLine');
const piCoresEl = document.getElementById('piCores');
const piSmpHintEl = document.getElementById('piSmpHint');
const hint = document.getElementById('hint');
const gpioPanel = document.getElementById('gpiopanel');
const fbCanvas = document.getElementById('fbscreen');
const cardbar = document.getElementById('cardbar');
const snapbar = document.getElementById('snapbar');
const coldBootBtn = document.getElementById('coldBoot');
const fbCtx = fbCanvas.getContext('2d');
const gpioLedsEl = document.getElementById('gpio-leds');
const gpioBtnEl = document.getElementById('gpio-btn');

// ---- MicroPython SD card persistence (Save/Load/Reset + IndexedDB) ----
const idbCardOpen = () => new Promise((res, rej) => {
  const r = indexedDB.open('pi3emu', 1);
  r.onupgradeneeded = () => {
    if (!r.result.objectStoreNames.contains('disk')) r.result.createObjectStore('disk');
  };
  r.onsuccess = () => res(r.result);
  r.onerror = () => rej(r.error);
});
const idbCardGet = async () => {
  const db = await idbCardOpen();
  return await new Promise((res, rej) => {
    const rq = db.transaction('disk', 'readonly').objectStore('disk').get('upycard');
    rq.onsuccess = () => res(rq.result || null);
    rq.onerror = () => rej(rq.error);
  });
};
const idbCardPut = async (buf) => {
  const db = await idbCardOpen();
  await new Promise((res) => {
    const tx = db.transaction('disk', 'readwrite');
    tx.objectStore('disk').put(new Uint8Array(buf), 'upycard');
    tx.oncomplete = res;
  });
};
const idbCardDel = async () => {
  const db = await idbCardOpen();
  await new Promise((res) => {
    const tx = db.transaction('disk', 'readwrite');
    tx.objectStore('disk').delete('upycard');
    tx.oncomplete = res;
  });
};
const downloadCard = (buf, name) => {
  const blob = new Blob([buf], { type: 'application/octet-stream' });
  const a = document.createElement('a');
  a.href = URL.createObjectURL(blob);
  a.download = name;
  a.click();
  setTimeout(() => URL.revokeObjectURL(a.href), 5000);
};

// ---- pi-cpu wasm core (built by build.sh into public/pi_cpu/) ----
let PiEmu = null;
let PiSmp = null;
// PiEmu4 is built into the same wasm bundle (cpu/src/wasm.rs). It is a
// SEPARATE type: its exact exported surface is load_linux/set_slice/
// set_vt_ips/set_quiet/set_smp_bootargs/run/take_console/insns/pc/state/
// fault only — no save_snapshot, no push_key, no wall_tick/pwm/JIT.
let PiEmu4 = null;
async function loadCore() {
  if (PiEmu) return;
  const base = (import.meta.env && import.meta.env.BASE_URL) || './';
  const url = new URL(base + 'pi_cpu/pi_cpu.js', location.href).href;
  const mod = await import(/* @vite-ignore */ url);
  await mod.default();
  PiEmu = mod.PiEmu;
  PiSmp = mod.PiSmp;
  PiEmu4 = mod.PiEmu4 || null;
  // wasm-JIT host functions + linear memory for src/jit-glue.js.
  // Generated blocks call the core's raw helpers via `call_indirect` through
  // the published funcref table (__pi3FunTable). The wasm-bindgen wrappers
  // below are kept as a harmless fallback for older cores.
  try {
    globalThis.pi3_step_one = mod.pi3_step_one;
    globalThis.pi3_tlb_fill = mod.pi3_tlb_fill;
    globalThis.jit_flags = mod.jit_flags;
    globalThis.jit_set_flags = mod.jit_set_flags;
    globalThis.__pi3FunTable = mod.pi3_fun_table ? mod.pi3_fun_table() : null;
    globalThis.__pi3RawIdx = mod.jit_raw_indices ? mod.jit_raw_indices() : null;
    globalThis.__pi3WasmMemory = mod.wasm_memory();
  } catch (_) { /* JIT stays unavailable; interpreter path unchanged */ }
}

// ---- emulator state ----
let pi = null; // PiEmu: the single-core session
let smp = null; // PiSmp: the quad-core session
let mode = 'single';
let gpioBtn = 0;
let gpioLedEls = null;
let lastFault = null;
let lastFaultText = null;
let faultStreak = 0;
let lastWall = 0; // performance.now() at the last slice (wall_tick deltas)
let gpioLoopActive = false;
let gpioFrame = 0;
let fbFrame = 0;
let irqFrame = 0;
// Opt-in pi-linux worker session (?worker=1). `pi` becomes a read-only shim
// backed by workerState so takeConsole()/updateStats()/draw() are reused
// verbatim; the actual PiEmu lives in public/pi-worker.js.
let piWorker = null;
let workerFrame = 0;
let workerLoopActive = false;
let workerBusy = false;
let workerReady = false;
let workerInitResolve = null;
let workerInitReject = null;
let workerState = {
  console: new Uint8Array(0), insns: 0, pc: 0, sp: 0, fault: null,
  steps: 0, emuMs: 0,
};
let stats = { steps: 0, insns: 0, emuMs: 0, chars: 0, wallStart: 0 };
let pwmFedTotal = 0; // drained PWM samples this boot (status + audio ring)
// pi-linux post-boot JIT: a one-shot latch. The kernel MUST boot with the
// interpreter (the JIT perturbs the boot trajectory), so we switch it on
// only after the busybox `~ #` prompt is first seen in drained console
// bytes — or immediately after a successful snapshot restore (that VM is
// already at the prompt). Never armed during cold boot or for other guests.
let postBootJit = false;
let consoleTail = ''; // rolling window so `~ #` split across slices still matches
// Boot-stage UI state. ONLY the final `shell ready` stage is gated on the
// real prompt; everything before it is an insns-based estimate, capped at
// 99% so the panel never claims completion early.
let piShellReady = false;
let piRate = { insns: 0, ms: 0, ips: 0 }; // wall-clock insns/sec sampler
// Emulator-generated boot notes in #term. loglevel=1 keeps guest printk
// silent for billions of instructions, so these lines are labelled `[pi3
// boot]` — never passed off as kernel output. Bounded by COUNT and by the
// terminal byte budget so quiet boot stays under ~3 KB.
const PI_BOOT_LOG_INTERVAL = 250e6;       // at most one periodic note / 250M insns
const PI_BOOT_LOG_TRANSITION_GAP = 20e6;  // a stage change may log a little earlier
const PI_BOOT_LOG_MAX_LINES = 40;
const PI_BOOT_LOG_TERM_MAX = 3072;
let piBootLog = { count: 0, lastN: 0, lastStage: '', shellReadyLogged: false };
// Paced keyboard/paste queue: the guest's PL011 RX FIFO is only 16 deep, so
// multi-byte input (paste, Linux command buttons) is fed one byte / ~28 ms.
let inputQueue = [];
let inputTimer = 0;
// pi-linux-smp session state. Everything is feature-detected off PiEmu4's
// REAL API — the wasm build has no snapshot/key exports on that type yet.
let smpStartedAnnounced = false;
let smpSnapReady = false;
let smpSnapNote = '';
let smpKeyWarned = false;
const textDec = new TextDecoder();

function enablePostBootJit(reason) {
  // Explicit opt-in only: measured NET LOSS on the interactive shell loop,
  // so never turn it on by default after a prompt/restore.
  if (postBootJit || !WASM_JIT || WASM_JIT_OFF || mode !== PI_LINUX_MODE || !pi) return false;
  try { pi.jit_enable(true); } catch (_) { return false; }
  postBootJit = true;
  try {
    window.__pi3PostBootJit = true;
    window.__pi3PostBootJitReason = reason;
  } catch (_) {}
  updateStats();
  return true;
}

// M71 scrollable terminal: track whether the user is at the bottom.
// draw() only autoscrolls when termStick is true — scrolling up to read
// early boot lines no longer snaps back down every rAF frame. Any new
// output while stuck re-pins to the bottom on the next scroll event.
let termStick = true;
try {
  term.addEventListener('scroll', () => {
    try {
      termStick = (term.scrollHeight - term.scrollTop - term.clientHeight) < 48;
    } catch (_) { termStick = true; }
  });
} catch (_) {}

// Virtual time (?vt=1): the system timer advances per executed instruction
// (262144 ips — integer-exact 15625 us per 4096-slice) instead of wall
// clock — deterministic runs, instant sleeps.
const VIRTUAL_TIME = (() => {
  try { return new URLSearchParams(location.search).get('vt') === '1'; } catch (_) { return false; }
})();
const VIRTUAL_IPS = 262144;
// Experimental wasm-emitting JIT (off by default). ?wasmjit=1 opts in;
// every unsupported instruction falls back to the interpreter inside the
// generated block, so the default path stays byte-identical.
// ?wasmjit=0 is a HARD off switch (no JIT at boot OR post-boot). For
// pi-linux the JIT is deliberately NOT enabled during cold boot: it changes
// the M117 boot trajectory and `~ #` is never reached. It is switched on
// only once the shell prompt has appeared (or a snapshot was restored).
const WASM_JIT = (() => {
  try { return new URLSearchParams(location.search).get('wasmjit') === '1'; } catch (_) { return false; }
})();
const WASM_JIT_OFF = (() => {
  try { return new URLSearchParams(location.search).get('wasmjit') === '0'; } catch (_) { return false; }
})();
// Opt-in worker mode (?worker=1): drive pi-linux's PiEmu inside a module
// Web Worker so the UI thread stays responsive during the long kernel boot.
// It is NOT faster (same single-threaded interpreter + a postMessage hop);
// the benefit is scroll/input responsiveness only. ?worker=0 / absent keeps
// the current main-thread path byte-identical.
const WORKER_MODE = (() => {
  try { return new URLSearchParams(location.search).get('worker') === '1'; } catch (_) { return false; }
})();
try { window.__pi3WorkerMode = WORKER_MODE; } catch (_) {}
// M117 Linux-path clock rate. The bare-metal guests above keep the
// tiny 262144 ips (their goldens depend on it: a 4096-slice is
// exactly 15625 us). Linux needs the REAL Pi 3 rate: measured
// timer period ~768160 ticks ~= 40 ms (HZ~25), and at 262144 ips
// the arch timer was chronically overdue, so irq-bcm2836.c's
// one-source-per-entry dispatch (ffs(stat)-1) let a permanently
// asserted CNTP bit 1 starve the GPU/DMA bit 8 and the mmc -110
// timeouts. 26214400 ips == 1 tick/instruction ~= the 19.2 MHz
// CNTFRQ the kernel is told, i.e. one instruction ~= 50 ns. With
// this the 7B-insn boot spans ~267 virtual seconds.
const LINUX_IPS = 26214400;

// Precomputed whole-VM snapshot (public/snapshots/). The blob is taken at
// the real busybox `~ #` prompt and restored straight into a fresh PiEmu,
// so pi-linux starts in seconds instead of ~22 s of cold boot. The core's
// own fingerprint does NOT cover Rust/core code changes (M133), so the
// manifest carries the git rev of the wasm build and Vite bakes the same
// rev into this bundle (vite.config.js). Mismatch/absent => cold boot.
const PI3_BUILD_REV = (typeof __PI3_BUILD_REV__ === 'undefined') ? 'dev' : __PI3_BUILD_REV__;
const DEFAULT_SNAP_DIR = './snapshots/';
let defaultSnapMemo = null; // one fetch per page session; failure is sticky
// ?coldboot=1 (or the Cold boot button) forces a real from-scratch boot.
const FORCE_COLD_BOOT = (() => {
  try { return new URLSearchParams(location.search).get('coldboot') === '1'; } catch (_) { return false; }
})();
let forceColdBootOnce = false;

function setStatus(text) {
  status.textContent = text;
}

// pi-linux boot stage estimator. The kernel boots with loglevel=1 so #term
// shows ~457 chars and then nothing for minutes. This estimator is driven
// by EXECUTION state (stats.insns), never by console text — the single
// exception is the final `shell ready` transition in takeConsole(), which
// requires the actual `~ #` prompt. Milestones are empirical (native triage
// + browser timing): ~20M early boot, ~2.4B init/userspace handoff, ~3B
// shell prompt. Anchors give a piecewise-linear progress percentage.
const PI_BOOT_ANCHORS = [
  { n: 0, pct: 0 },
  { n: 20e6, pct: 5 },
  { n: 2.4e9, pct: 82 },
  { n: 3e9, pct: 99 },
];
function piBootStage(n) {
  let pct = 99;
  for (let i = 1; i < PI_BOOT_ANCHORS.length; i++) {
    const a = PI_BOOT_ANCHORS[i - 1], b = PI_BOOT_ANCHORS[i];
    if (n <= b.n) {
      const f = n <= a.n ? 0 : (n - a.n) / (b.n - a.n);
      pct = a.pct + Math.max(0, Math.min(1, f)) * (b.pct - a.pct);
      break;
    }
  }
  let stage;
  if (n < 1e6) stage = 'kernel entry';
  else if (n < 20e6) stage = 'early boot';
  else if (n < 2.4e9) {
    // Sub-phases of the long initcall grind keep the display moving even
    // when the console is silent for hundreds of millions of insns.
    const phase = Math.min(9, 1 + Math.floor((n - 20e6) / 400e6));
    stage = 'initcalls (phase ' + phase + ')';
  } else if (n < 3e9) stage = 'mounting root';
  else stage = 'userspace (awaiting prompt)';
  return { stage, pct: Math.max(0, Math.min(99, pct)) };
}

// Four-core boot reaches the prompt later in GLOBAL instructions (all cores
// share the budget; native `triage4` sees `~ #` around 8e9). Same rule as
// the single-core panel: every stage is derived from insns, and only the
// final `shell ready` transition requires the real `~ #` console prompt.
const PI_SMP_BOOT_ANCHORS = [
  { n: 0, pct: 0 },
  { n: 20e6, pct: 5 },
  { n: 2.4e9, pct: 60 },
  { n: 6e9, pct: 85 },
  { n: 8e9, pct: 99 },
];
function piSmpBootStage(n) {
  let pct = 99;
  for (let i = 1; i < PI_SMP_BOOT_ANCHORS.length; i++) {
    const a = PI_SMP_BOOT_ANCHORS[i - 1], b = PI_SMP_BOOT_ANCHORS[i];
    if (n <= b.n) {
      const f = n <= a.n ? 0 : (n - a.n) / (b.n - a.n);
      pct = a.pct + Math.max(0, Math.min(1, f)) * (b.pct - a.pct);
      break;
    }
  }
  let stage;
  if (n < 1e6) stage = 'kernel entry';
  else if (n < 20e6) stage = 'early boot';
  else if (n < 2.4e9) stage = 'initcalls (phase ' +
    Math.min(9, 1 + Math.floor((n - 20e6) / 400e6)) + ')';
  else if (n < 6e9) stage = 'secondary CPUs / initcalls';
  else stage = 'userspace (awaiting prompt)';
  return { stage, pct: Math.max(0, Math.min(99, pct)) };
}

function updatePiProgress(mips) {
  if (!piLinuxInfo) return;
  const isSmp = mode === PI_LINUX_SMP_MODE;
  if (!pi || (mode !== PI_LINUX_MODE && !isSmp)) { piLinuxInfo.hidden = true; return; }
  piLinuxInfo.hidden = false;
  const info = isSmp ? piSmpBootStage(stats.insns) : piBootStage(stats.insns);
  if (piCoreLineEl) piCoreLineEl.hidden = !isSmp;
  if (piSmpHintEl) piSmpHintEl.hidden = !isSmp;
  if (isSmp && piCoresEl) {
    try {
      const st = pi.state();
      let up = 0;
      for (let c = 0; c < 4; c++) if (st[c]) up++;
      piCoresEl.textContent = up + '/4 started (c0..c3)';
    } catch (_) { piCoresEl.textContent = 'state unavailable'; }
  }
  const ready = piShellReady;
  const shownPct = ready ? 100 : info.pct;
  if (piStageEl) piStageEl.textContent = ready ? 'shell ready' : info.stage;
  if (piPctEl) piPctEl.textContent =
    (shownPct < 10 ? shownPct.toFixed(1) : Math.round(shownPct)) + '%';
  if (piBarFillEl) piBarFillEl.style.width = shownPct.toFixed(1) + '%';
  if (piMipsEl) piMipsEl.textContent = (mips === '—') ? '—' : mips + ' MIPS';
  if (piIpsEl) piIpsEl.textContent = piRate.ips > 0
    ? (piRate.ips / 1e6).toFixed(1) + 'M insns/s' : '—';
  if (piProgressEl) piProgressEl.classList.toggle('shell-ready', ready);
}

// Append a DOM node (a styled emulator note) while honouring the user's
// scroll position. Guest output goes through the ANSI renderer below; only
// the labelled `[pi3 boot] shell ready` line still needs a styled node.
function appendTermNode(node) {
  term.appendChild(node);
  if (termStick) term.scrollTop = term.scrollHeight;
  trimTermNodes();
}

// ---- minimal streaming ANSI terminal -----------------------------------
// Console bytes used to be appended verbatim to #term.textContent, so
// busybox's colour SGR codes and ash's `ESC[J` erases showed up as raw
// `\u001b[J` text in the log. This renderer keeps ONE mutable current line
// (so \b, \r and CSI cursor moves can edit it) and commits it to the DOM on
// \n. Unsupported CSI/OSC sequences are DROPPED, never emitted as text, and
// parser state lives across draw() calls so a split ESC/CSI is buffered at
// a slice boundary instead of being rendered twice.
const TERM_MAX_LINES = 2000;          // bound the flowing log (oldest first)
const TERM_GROUND = 0, TERM_ESC = 1, TERM_CSI = 2, TERM_OSC = 3;
const vt = {
  cells: [],        // [{ ch, cls }] for the uncommitted current line
  col: 0,           // next write column, in characters
  bold: false,      // SGR bold state
  color: '',        // SGR colour class ('' = default)
  state: TERM_GROUND,
  buf: '',          // CSI/OSC parameter buffer (bounded)
  cr: false,        // \r immediately before \n: keep CRLF in textContent
  node: null,       // DOM node holding the current line
};

function trimTermNodes() {
  while (term.childNodes.length > TERM_MAX_LINES && term.firstChild) {
    // Never evict the live current line (it is always the last child).
    if (term.firstChild === vt.node) break;
    term.removeChild(term.firstChild);
  }
}

function termEnsureNode() {
  if (!vt.node) {
    vt.node = document.createElement('span');
    term.appendChild(vt.node);
    trimTermNodes();
  }
  return vt.node;
}

function termClass() {
  if (vt.bold && vt.color) return 'ansi-bold ' + vt.color;
  return vt.bold ? 'ansi-bold' : vt.color;
}

function termBuildFrag() {
  const frag = document.createDocumentFragment();
  let run = '', runCls = null;
  const flush = () => {
    if (!run) return;
    if (runCls) {
      const span = document.createElement('span');
      span.className = runCls;
      span.textContent = run;
      frag.appendChild(span);
    } else {
      frag.appendChild(document.createTextNode(run));
    }
    run = '';
  };
  for (const cell of vt.cells) {
    if (cell.cls !== runCls) { flush(); runCls = cell.cls; }
    run += cell.ch;
  }
  flush();
  return frag;
}

function termRenderCurrent() {
  if (!vt.node) return;
  vt.node.replaceChildren(termBuildFrag());
  if (termStick) term.scrollTop = term.scrollHeight;
}

// Commit the current line with its newline. CRLF is preserved verbatim so
// existing textContent checks (e.g. MicroPython's `\r\n2\r\n`) keep working.
function termCommitLine(newline) {
  const frag = termBuildFrag();
  frag.appendChild(document.createTextNode(newline));
  termEnsureNode().replaceChildren(frag);
  vt.node = null;
  vt.cells = [];
  vt.col = 0;
  vt.cr = false;
  if (termStick) term.scrollTop = term.scrollHeight;
}

function termSgr(params) {
  let bold = vt.bold, color = vt.color;
  const tokens = params.split(';');
  for (const token of tokens) {
    const p = token === '' ? 0 : parseInt(token, 10);
    if (!Number.isFinite(p)) continue; // unknown SGR: ignore, never render
    if (p === 0) { bold = false; color = ''; }
    else if (p === 1) bold = true;
    else if (p === 22) bold = false;
    else if (p === 39) color = '';
    else if (p === 31) color = 'ansi-red';
    else if (p === 32) color = 'ansi-green';
    else if (p === 33) color = 'ansi-yellow';
    else if (p === 34) color = 'ansi-blue';
    else if (p === 36) color = 'ansi-cyan';
  }
  vt.bold = bold;
  vt.color = color;
}

// `seq` is the CSI body (parameters + final byte). Only the handful of
// sequences busybox actually emits are honoured; everything else is a no-op.
function termCsi(seq) {
  const final = seq.slice(-1);
  const params = seq.slice(0, -1);
  const n = parseInt(params, 10);
  const amount = Number.isFinite(n) && n > 0 ? n : 1;
  if (final === 'm') termSgr(params);
  else if (final === 'K' || final === 'J') {
    // ESC[K / ESC[J / ESC[0J / ESC[2J: erase from the cursor to line end.
    // The log has no addressable screen, so only the current line is edited.
    if (vt.col < vt.cells.length) vt.cells.length = vt.col;
  } else if (final === 'D') vt.col = Math.max(0, vt.col - amount);
  else if (final === 'C') vt.col = Math.min(vt.cells.length, vt.col + amount);
  else if (final === 'H' || final === 'f') vt.col = 0; // home (rows ignored)
  // Unknown CSI (cursor-up, save/restore, ?25h, colours 38;5, ...): dropped.
}

function draw(text) {
  if (!text) return;
  const s = String(text);
  let changed = false;
  for (let i = 0; i < s.length; i++) {
    const ch = s[i];
    const code = s.charCodeAt(i);
    if (vt.state === TERM_ESC) {
      vt.state = TERM_GROUND;
      if (ch === '[') { vt.state = TERM_CSI; vt.buf = ''; }
      else if (ch === ']') { vt.state = TERM_OSC; vt.buf = ''; }
      continue; // lone/unknown ESC: drop it and the sequence introducer
    }
    if (vt.state === TERM_CSI) {
      if (code >= 0x40 && code <= 0x7e) {
        termCsi(vt.buf + ch);
        vt.state = TERM_GROUND;
        vt.buf = '';
        changed = true;
      } else if (vt.buf.length < 32) vt.buf += ch;
      continue;
    }
    if (vt.state === TERM_OSC) {
      if (ch === '\u0007') { vt.state = TERM_GROUND; vt.buf = ''; }
      else if (ch === '\u001b') { vt.state = TERM_ESC; vt.buf = ''; }
      else if (vt.buf.length < 256) vt.buf += ch;
      continue;
    }
    if (code === 0x1b) { vt.state = TERM_ESC; continue; }
    if (ch === '\r') { vt.col = 0; vt.cr = true; changed = true; continue; }
    if (ch === '\n') { termCommitLine(vt.cr ? '\r\n' : '\n'); continue; }
    if (ch === '\b' || code === 0x7f) {
      if (vt.col > 0) vt.col--;
      vt.cr = false;
      changed = true;
      continue;
    }
    if (code < 0x20) continue; // other control bytes: drop
    termEnsureNode();
    const cell = { ch, cls: termClass() };
    if (vt.col < vt.cells.length) vt.cells[vt.col] = cell;
    else vt.cells.push(cell);
    vt.col++;
    vt.cr = false;
    changed = true;
  }
  if (changed) termRenderCurrent();
}

function resetTermRenderer() {
  vt.cells = [];
  vt.col = 0;
  vt.bold = false;
  vt.color = '';
  vt.state = TERM_GROUND;
  vt.buf = '';
  vt.cr = false;
  vt.node = null;
  term.textContent = '';
}

// Non-rAF guests (shell) used to edit `term.textContent` directly on
// Backspace, which bypassed the line model. Route it through the renderer.
function termBackspace() {
  if (!vt.node) return;
  vt.col = Math.max(0, Math.min(vt.col, vt.cells.length) - 1);
  if (vt.col < vt.cells.length) vt.cells.splice(vt.col, 1);
  vt.cr = false;
  termRenderCurrent();
}

function resetPiBootLog() {
  piBootLog = { count: 0, lastN: 0, lastStage: '', shellReadyLogged: false };
}

function compactInsns(n) {
  if (!Number.isFinite(n)) return '?';
  if (n >= 1e9) return (n / 1e9).toFixed(2) + 'B';
  if (n >= 1e6) return Math.round(n / 1e6) + 'M';
  if (n >= 1e3) return Math.round(n / 1e3) + 'K';
  return String(Math.round(n));
}

// ONE short, clearly labelled line per checkpoint. Never used for guest
// text: the prefix makes it obvious this comes from the emulator.
function logPiBootLine(stage, mips, minGap) {
  if (WORKER_MODE || !pi || (mode !== PI_LINUX_MODE && mode !== PI_LINUX_SMP_MODE)) return false;
  if (piBootLog.shellReadyLogged || piBootLog.count >= PI_BOOT_LOG_MAX_LINES) return false;
  let n = stats.insns;
  try { const v = pi.insns(); if (Number.isFinite(v)) n = v; } catch (_) {}
  if (minGap && n - piBootLog.lastN < minGap) return false;
  let pc = 0;
  try { pc = pi.pc() >>> 0; } catch (_) {}
  const line = '[pi3 boot] stage=' + String(stage).replace(/[()]/g, '') +
    ' insns=' + compactInsns(n) + ' pc=0x' + pc.toString(16) +
    ' mips=' + (mips && mips !== '—' ? mips : '?') + '\n';
  // Budget the COMPLETE line: checking only the pre-append length let the
  // last note push #term a little past 3 KB on the long SMP boot.
  const prev = term.textContent || '';
  if (prev.length + line.length + 1 > PI_BOOT_LOG_TERM_MAX) return false;
  // Guest chunks need not end at a line boundary — start our own line.
  // Feed through the terminal renderer so the current-line model stays in
  // sync with the DOM (a direct append would leave a stale editor line).
  if (prev && !/\n$/.test(prev)) draw('\n');
  draw(line);
  piBootLog.count++;
  piBootLog.lastN = n;
  piBootLog.lastStage = stage;
  return true;
}

function logPiShellReady(restored) {
  if (WORKER_MODE || piBootLog.shellReadyLogged) return;
  piBootLog.shellReadyLogged = true;
  if (!pi || (mode !== PI_LINUX_MODE && mode !== PI_LINUX_SMP_MODE)) return;
  const prev = term.textContent || '';
  if (prev && !/\n$/.test(prev)) draw('\n'); // start on a fresh line (commits the editor line)
  const line = document.createElement('span');
  line.className = 'pi-boot-line';
  line.appendChild(document.createTextNode('[pi3 boot] shell ready ('));
  const prompt = document.createElement('span');
  prompt.className = 'pi-boot-prompt';
  prompt.textContent = '~ #';
  line.appendChild(prompt);
  line.appendChild(document.createTextNode(')' + (restored ? ' — restored snapshot' : '') + '\n'));
  appendTermNode(line);
}

function takeConsole() {
  if (!pi) return '';
  const bytes = pi.take_console();
  if (!bytes || bytes.length === 0) return '';
  stats.chars += bytes.length;
  const text = textDec.decode(bytes);
  // The console drain is the single choke point for pi-linux output (both
  // runSlice and the batched runSliceN land here, and worker ticks post
  // their bytes through here too). This is the ONLY place allowed to claim
  // `shell ready`: the actual `~ #` prompt must have arrived. The rest of
  // the stage/progress display comes from insns (see piBootStage).
  // The wasm JIT arming stays main-thread-only: in worker mode the shim has
  // no jit_enable and the worker keeps the interpreter for the session.
  if (mode === PI_LINUX_MODE || mode === PI_LINUX_SMP_MODE) {
    consoleTail = (consoleTail + text).slice(-128);
    if (/~ *#/.test(consoleTail)) {
      consoleTail = '';
      if (!piShellReady) {
        piShellReady = true;
        try { window.__pi3ShellReady = true; } catch (_) {}
        logPiShellReady(false); // emulator-labelled line, not guest printk
        updatePiProgress(stats.emuMs > 0
          ? (stats.insns / stats.emuMs / 1000).toFixed(2) : '—');
      }
      if (!WORKER_MODE && !postBootJit && !WASM_JIT_OFF) enablePostBootJit('prompt');
    }
  }
  return text;
}

function faultHalted() {
  if (faultStreak > 50 && lastFaultText) return 'guest fault: ' + lastFaultText;
  return null;
}

// One slice on the core: wall-clock tick (unless virtual time), run,
// console drain, audio feed, fault tracking. Returns console text.
// M72 pi-linux throughput: the per-slice JS tail (wall_tick,
// take_console drain, pwm_take/audioFlush, insns()) costs ~2 wasm
// boundary crossings per 4K slice. Linux advances ~27 slices/frame,
// so the tail dominated. runSliceN batches N slices inside ONE call:
// the hot loop (wall_tick + pi.run + stats) stays in JS but the
// per-slice wasm crossings collapse to one take_console + one
// insns() per batch. Native bench (triage 2M/4096): 18.4 MIPS;
// browser wasm interpreter is ~2-5× slower than native, so the frame
// budget below targets sustained ~5-10M insns/s instead of ~1M.
function runSlice(count) {
  const t0 = performance.now();
  if (!VIRTUAL_TIME) {
    const now = performance.now();
    const dus = Math.max(0, Math.floor((now - lastWall) * 1000));
    lastWall = now;
    pi.wall_tick(dus);
  }
  try {
    pi.run(count);
    faultStreak = 0;
  } catch (e) {
    lastFault = e;
    try { lastFaultText = pi.fault() || String(e).slice(0, 120); } catch (_) { lastFaultText = String(e).slice(0, 120); }
    faultStreak++;
    try { window.__lastFault = lastFaultText; } catch (_) {}
  }
  stats.emuMs += performance.now() - t0;
  stats.steps += 1;
  try {
    const n = pi.insns();
    if (Number.isFinite(n)) stats.insns = n;
    else stats.insns += count;
  } catch (_) { stats.insns += count; }
  // PWM audio: drain whatever the chunk produced into the worklet/ring.
  try {
    const samples = pi.pwm_take(65536);
    pwmFedTotal += samples.length;
    for (let i = 0; i < samples.length; i++) audioPush(samples[i]);
  } catch (_) {}
  audioFlush();
  return takeConsole();
}

// Batched variant: run n slices of `count` insns, one wall_tick up
// front, one console drain at the end. pi-linux only (other guests
// need per-slice LED/canvas/audio interleave).
// M113 single-call batching: ONE pi.run(count*n) crossing instead of n
// crossings. run_to() chunks internally at runner.slice (4096) with
// identical sync_out/sync_in, IRQ actuation, key/button schedules and
// first-fault stop — instruction-for-instruction identical trajectory
// to n separate calls (verified: same 20M pins in the Node wasm
// harness), at 1/nth the wasm-bindgen boundary cost.
function runSliceN(count, n) {
  const t0 = performance.now();
  if (!VIRTUAL_TIME) {
    const now = performance.now();
    const dus = Math.max(0, Math.floor((now - lastWall) * 1000));
    lastWall = now;
    pi.wall_tick(dus);
  }
  const total = count * n;
  try {
    pi.run(total);
    faultStreak = 0;
  } catch (e) {
    lastFault = e;
    try { lastFaultText = pi.fault() || String(e).slice(0, 120); } catch (_) { lastFaultText = String(e).slice(0, 120); }
    faultStreak++;
    try { window.__lastFault = lastFaultText; } catch (_) {}
  }
  stats.emuMs += performance.now() - t0;
  stats.steps += n;
  try {
    const ins = pi.insns();
    if (Number.isFinite(ins)) stats.insns = ins;
    else stats.insns += total;
  } catch (_) { stats.insns += total; }
  return takeConsole();
}

// pi-linux-smp batch: same shape as runSliceN (one wasm crossing per frame,
// one console drain, one insns() read), but PiEmu4 has NO wall_tick/pwm_take
// — vt_ips is set before load_linux, so the core advances time per insn.
// Core trajectory: PiEmu4.run(n) chunks at set_slice(4096) per core per
// super-chunk, so ONE big call executes the same guest points as N separate
// 4096 calls (proven by the single-core run_to batching in M113).
function runSliceNSmp(count, n) {
  const t0 = performance.now();
  const total = count * n;
  try {
    pi.run(total);
  } catch (e) {
    lastFault = e;
    try { lastFaultText = pi.fault() || String(e).slice(0, 120); } catch (_) { lastFaultText = String(e).slice(0, 120); }
    faultStreak++;
    try { window.__lastFault = lastFaultText; } catch (_) {}
  }
  stats.emuMs += performance.now() - t0;
  stats.steps += n;
  try {
    const ins = pi.insns();
    if (Number.isFinite(ins)) stats.insns = ins;
    else stats.insns += total;
  } catch (_) { stats.insns += total; }
  // PiEmu4.run() stops early on a core fault but does not THROW; poll the
  // fault string so faultHalted() can actually stop the rAF loop.
  try {
    const f = pi.fault();
    if (f) {
      lastFaultText = String(f);
      faultStreak++;
      try { window.__lastFault = lastFaultText; } catch (_) {}
    } else {
      faultStreak = 0;
      lastFaultText = null;
    }
  } catch (_) {}
  let out = takeConsole();
  // Quiet boot (loglevel=1) suppresses the kernel's KERN_INFO SMP marker.
  // Report it once from execution state instead: state()[0..3] are the
  // started flags, which the guest itself sets via the spin-table release.
  if (!smpStartedAnnounced && pi) {
    try {
      const st = pi.state();
      if (st[0] && st[1] && st[2] && st[3]) {
        smpStartedAnnounced = true;
        try { window.__pi3SmpOnline = true; } catch (_) {}
        out += '[pi-linux-smp] SMP: Total of 4 processors activated (spin-table release, from core state)\n';
      }
    } catch (_) {}
  }
  try {
    window.__piLinuxSmp = {
      n: stats.insns, pc: pi.pc(), fault: pi.fault() || null,
      state: Array.from(pi.state()),
    };
  } catch (_) {}
  return out;
}

// ---- audio (WebAudio worklet with ScriptProcessor fallback) ----
let audioCtx = null;
let audioWorkletNode = null;
let audioUseWorklet = false;
let audioRing = null;
let audioPos = 0;
let audioLen = 0;
let audioPending = [];
function initAudio() {
  if (audioCtx) return;
  const AC = window.AudioContext || window.webkitAudioContext;
  if (!AC) return;
  audioCtx = new AC();
  audioRing = new Float32Array(1 << 18);
  window.__pwmEngine = 'script';
  const startScriptFallback = () => {
    if (audioWorkletNode || window.__pwmEngine === 'script-live') return;
    const sp = audioCtx.createScriptProcessor(4096, 0, 1);
    sp.onaudioprocess = (e) => {
      const out = e.outputBuffer.getChannelData(0);
      for (let i = 0; i < out.length; i++) {
        out[i] = audioLen > 0 ? audioRing[(audioPos++) & (audioRing.length - 1)] * 0.3 : 0;
        if (audioLen > 0) audioLen--;
      }
    };
    sp.connect(audioCtx.destination);
    window.__pwmEngine = 'script-live';
  };
  if (audioCtx.audioWorklet) {
    audioCtx.audioWorklet.addModule('./audio-pwm.js').then(() => {
      audioWorkletNode = new AudioWorkletNode(audioCtx, 'pi3-pwm');
      audioWorkletNode.connect(audioCtx.destination);
      if (audioLen > 0) {
        const backlog = new Float32Array(audioLen);
        for (let i = 0; i < audioLen; i++) backlog[i] = audioRing[(audioPos + i) & (audioRing.length - 1)];
        audioPos = 0;
        audioLen = 0;
        const n = backlog.length; // read BEFORE post: transfer neuters the buffer (length -> 0)
        try {
          audioWorkletNode.port.postMessage(backlog, [backlog.buffer]);
        } catch (_) {
          try { audioWorkletNode.port.postMessage(new Float32Array(n)); } catch (_) {}
        }
        window.__pwmFed = (window.__pwmFed || 0) + n;
      }
      audioUseWorklet = true;
      window.__pwmEngine = 'worklet';
    }).catch(() => startScriptFallback());
  } else {
    startScriptFallback();
  }
  if (audioCtx.state === 'suspended') audioCtx.resume();
}
function audioPush(sampleWord) {
  const s16 = ((sampleWord & 0xffff) << 16) >> 16; // low 16 bits = signed sample
  if (audioUseWorklet && audioWorkletNode) {
    if (audioPending.length < (1 << 19)) audioPending.push(s16 / 32768);
    return;
  }
  if (!audioRing) return;
  if (audioLen < audioRing.length) {
    audioRing[(audioPos + audioLen) & (audioRing.length - 1)] = s16 / 32768;
    audioLen++;
  }
}
function audioFlush() {
  if (!audioWorkletNode || audioPending.length === 0) return;
  const batch = new Float32Array(audioPending);
  audioPending = [];
  const n = batch.length; // read BEFORE post: transfer neuters the buffer
  try {
    audioWorkletNode.port.postMessage(batch, [batch.buffer]);
  } catch (_) {
    try { audioWorkletNode.port.postMessage(new Float32Array(batch)); } catch (_) {}
  }
  window.__pwmFed = (window.__pwmFed || 0) + n;
}

// ---- boot ----
async function bootProg(name, { slice = SLICE_INSNS } = {}) {
  await loadCore();
  const resp = await fetch('./programs/' + name);
  if (!resp.ok) throw new Error('cannot fetch ./programs/' + name);
  const bytes = new Uint8Array(await resp.arrayBuffer());
  pi = new PiEmu();
  try { window.__pi3Emu = pi; } catch (_) {}
  pi.load_elf(bytes);
  // load_elf() replaces Runner — enable AFTER loading (bare-metal guests
  // only; pi-linux never takes this path).
  if (WASM_JIT && !WASM_JIT_OFF) { try { pi.jit_enable(true); } catch (_) {} }
  pi.set_slice(slice);
  if (VIRTUAL_TIME) pi.set_vt_ips(VIRTUAL_IPS);
  lastWall = performance.now();
  lastFault = null;
  lastFaultText = null;
  faultStreak = 0;
  gpioBtn = 0;
  try { window.__lastFault = null; } catch (_) {}
  return bytes;
}

// Fetch + validate the precomputed default VM snapshot. The manifest is the
// rev/fingerprint gate: without a matching build rev we deliberately fall
// back to the cold boot (never resume a VM built by different core code).
// Cached for the page session — a 53 MB blob is fetched at most once.
function loadDefaultSnapshot() {
  if (defaultSnapMemo) return defaultSnapMemo;
  defaultSnapMemo = (async () => {
    try {
      const mresp = await fetch(DEFAULT_SNAP_DIR + 'manifest.json');
      if (!mresp.ok) return { ok: false, reason: 'manifest unavailable (HTTP ' + mresp.status + ')' };
      const mf = await mresp.json();
      if (!mf || typeof mf !== 'object') return { ok: false, reason: 'malformed manifest' };
      if (String(mf.coreRev) !== String(PI3_BUILD_REV)) {
        return { ok: false, reason: 'coreRev mismatch (asset ' + String(mf.coreRev) +
          ', bundle ' + String(PI3_BUILD_REV) + ')' };
      }
      const name = String(mf.blob || '');
      if (!/^[A-Za-z0-9._-]+\.bin$/.test(name)) return { ok: false, reason: 'bad blob name in manifest' };
      const bresp = await fetch(DEFAULT_SNAP_DIR + name);
      if (!bresp.ok) return { ok: false, reason: 'snapshot blob unavailable (HTTP ' + bresp.status + ')' };
      const blob = new Uint8Array(await bresp.arrayBuffer());
      if (blob.length < 48) return { ok: false, reason: 'truncated snapshot blob' };
      const magic = String.fromCharCode(blob[0], blob[1], blob[2], blob[3],
        blob[4], blob[5], blob[6], blob[7]);
      const view = new DataView(blob.buffer, blob.byteOffset, blob.byteLength);
      const version = view.getUint32(8, true);
      const fp = view.getBigUint64(40, true).toString();
      if (magic !== 'PI3SNAP1' || version !== 3) {
        return { ok: false, reason: 'unsupported snapshot format (' + magic + ' v' + version + ')' };
      }
      if (fp !== String(mf.fingerprint)) {
        return { ok: false, reason: 'blob fingerprint does not match manifest' };
      }
      return { ok: true, manifest: mf, blob, reason: '' };
    } catch (e) {
      return { ok: false, reason: String((e && e.message) || e).slice(0, 160) };
    }
  })();
  return defaultSnapMemo;
}

// M58 pi-linux boot: slice qemu-system-aarch64.data (same table as
// public/linux/load.js), hand the three blobs to the wasm core's
// load_linux(), run an initial slice budget so #term shows progress
// immediately (n/pc/fault), then irqRun() keeps it advancing.
// With the precomputed default snapshot present, load_linux() still runs
// (it is cheap: no guest instructions) ONLY to bind the snapshot
// fingerprint; the billions-of-instructions cold boot is skipped and the
// saved shell state is restored immediately.
async function bootPiLinux() {
  await loadCore();
  const resp = await fetch('./linux/qemu-system-aarch64.data');
  if (!resp.ok) throw new Error('cannot fetch ./linux/qemu-system-aarch64.data');
  const buf = await resp.arrayBuffer();
  const DTB_END = 32753, KERN_END = 22505969;
  const bytes = new Uint8Array(buf);
  const dtb = bytes.slice(0, DTB_END);
  const kernel = bytes.slice(DTB_END, KERN_END);
  const initrd = bytes.slice(KERN_END);
  // Fresh session helper — also used if a restore attempt is rejected, so
  // a fallback cold boot always starts from a pristine core.
  const freshPi = () => {
    pi = new PiEmu();
    // E2E/test handle (the core is module-scoped). Allows post-boot MIPS A/B
    // measurement without changing the page's own one-shot enable logic.
    try { window.__pi3Emu = pi; } catch (_) {}
    pi.set_slice(SLICE_INSNS);
    pi.set_vt_ips(LINUX_IPS);
    pi.set_quiet(true); // loglevel=1 in the browser: no multi-MB printk DOM churn
    return pi;
  };

  let snapNote = '';
  let restoredSnap = null;
  let entry = 0;
  const wantDefault = mode === PI_LINUX_MODE && !WORKER_MODE &&
    !FORCE_COLD_BOOT && !forceColdBootOnce;
  forceColdBootOnce = false; // one-shot button; Reboot uses the fast path again
  if (wantDefault) {
    const snap = await loadDefaultSnapshot();
    if (snap.ok) {
      freshPi();
      // load_linux() only maps the blobs + binds the snapshot fingerprint:
      // it executes ZERO guest instructions, so this is NOT a cold boot.
      entry = pi.load_linux(kernel, dtb, initrd);
      try {
        pi.restore_snapshot(snap.blob);
        restoredSnap = snap.manifest;
      } catch (e) {
        snapNote = 'default snapshot rejected: ' + String((e && e.message) || e).slice(0, 120);
        // The half-restored session is replaced by the freshPi() below.
      }
    } else {
      snapNote = 'default snapshot unavailable: ' + snap.reason;
    }
  }
  if (!restoredSnap) freshPi();
  if (!restoredSnap) entry = pi.load_linux(kernel, dtb, initrd);

  // NO JIT during cold boot — even with ?wasmjit=1. takeConsole() arms it
  // once `~ #` actually appears (see enablePostBootJit).
  lastWall = performance.now();
  lastFault = null;
  lastFaultText = null;
  faultStreak = 0;
  gpioBtn = 0;
  try { window.__lastFault = null; } catch (_) {}

  let out = '';
  if (restoredSnap) {
    // The snapshot was taken at the prompt; its console bytes were drained
    // during generation, so the labelled note below is the honest proof.
    const n = Number(pi.insns());
    stats.insns = n;
    piRate = { insns: n, ms: performance.now(), ips: 0 };
    piShellReady = true;
    try { window.__pi3ShellReady = true; } catch (_) {}
    logPiShellReady(true);
  } else {
    // Initial budget (~2M insns, chunked like the triage runner) so the
    // first paint already shows the kernel deep in early boot.
    for (let i = 0; i < 500; i++) {
      out += runSlice(SLICE_INSNS);
      const halted = faultHalted();
      if (halted) break;
      try {
        const n = pi.insns();
        if (Number.isFinite(n) && n >= 2000000) break;
      } catch (_) { break; }
    }
  }
  try {
    const n = pi.insns();
    const pc = (pi.pc() >>> 0).toString(16);
    let f = null;
    try { f = pi.fault(); } catch (_) { f = null; }
    const fs = (f === null || f === undefined) ? 'null' : String(f);
    out += `\n[pi-linux] kernel8.img @0x${entry.toString(16)} — n=${n} pc=0x${pc} fault=${fs} — ` +
      (restoredSnap ? 'RESTORED VM (default snapshot)' : 'executing on own core') + '\n';
    try { window.__piLinux = { n, pc, fault: f === undefined ? null : f }; } catch (_) {}
  } catch (_) {}
  // Automation handles: make the boot path unambiguous for E2E/status.
  try {
    window.__pi3BootKind = restoredSnap ? 'default-snapshot' : 'cold';
    window.__pi3DefaultSnapshot = {
      used: !!restoredSnap,
      rev: String(PI3_BUILD_REV),
      fingerprint: restoredSnap ? String(restoredSnap.fingerprint) : null,
      insnsAtPrompt: restoredSnap ? Number(restoredSnap.insnsAtPrompt) : 0,
      note: snapNote,
    };
  } catch (_) {}
  if (out) draw(out);
  updateStats();
  // First labelled emulator checkpoint (cold boot only; a restored VM has
  // already logged its shell-ready line above).
  if (!restoredSnap) logPiBootLine('kernel entry', stats.emuMs > 0
    ? (stats.insns / stats.emuMs / 1000).toFixed(2) : '—', 0);
  return { restored: !!restoredSnap, note: snapNote, manifest: restoredSnap };
}

// M131 four-core Linux on our own core. Deliberately does NOT touch
// bootPiLinux(): same .data slice table and host tunables, but a fresh
// PiEmu4 (4 Cpus, one shared 512M Bus) with set_smp_bootargs(true) so the
// kernel releases CPUs 1..3 from the real DTB spin table.
async function bootPiLinuxSmp() {
  await loadCore();
  if (!PiEmu4) throw new Error('this pi-cpu build has no PiEmu4 export — rebuild with bash build.sh');
  const resp = await fetch('./linux/qemu-system-aarch64.data');
  if (!resp.ok) throw new Error('cannot fetch ./linux/qemu-system-aarch64.data');
  const bytes = new Uint8Array(await resp.arrayBuffer());
  const DTB_END = 32753, KERN_END = 22505969; // same table as load.js / bootPiLinux
  const dtb = bytes.slice(0, DTB_END);
  const kernel = bytes.slice(DTB_END, KERN_END);
  const initrd = bytes.slice(KERN_END);
  pi = new PiEmu4();
  // Same debug/automation handle as the single-core path, plus a typed one.
  try { window.__pi3Emu = pi; window.__pi3Emu4 = pi; } catch (_) {}
  pi.set_slice(SLICE_INSNS);
  pi.set_vt_ips(LINUX_IPS);
  pi.set_quiet(true); // loglevel=1 — no multi-MB printk DOM churn
  pi.set_smp_bootargs(true); // drop maxcpus=1 (call BEFORE load_linux)
  const entry = pi.load_linux(kernel, dtb, initrd);
  lastWall = performance.now();
  lastFault = null;
  lastFaultText = null;
  faultStreak = 0;
  gpioBtn = 0;
  consoleTail = '';
  piShellReady = false;
  smpStartedAnnounced = false;
  smpKeyWarned = false;
  // Snapshot v3 is NOT exported on PiEmu4 in this build. Feature-detect so
  // a future core gains the buttons with no UI change; for now hide them
  // and say why in the status line (see run() below).
  smpSnapReady = typeof pi.save_snapshot === 'function' &&
    typeof pi.restore_snapshot === 'function';
  smpSnapNote = smpSnapReady ? '' :
    ' — VM Save/Restore unavailable (PiEmu4 has no snapshot export; v3 pending)';
  if (piSmpHintEl) {
    const missing = [];
    if (!smpSnapReady) missing.push('Whole-VM Save/Restore');
    if (typeof pi.push_key !== 'function') missing.push('key injection');
    piSmpHintEl.textContent = 'pi-linux-smp uses four pi-cpu cores sharing one 512 MB RAM and the real kernel8.img. ' +
      'Cores 1..3 are released from the DTB spin table. Four core rows are in the stats line.' +
      (missing.length ? ' Still waiting on new PiEmu4 exports: ' + missing.join(', ') + '.' : '');
  }
  try { window.__lastFault = null; } catch (_) {}
  // Initial ~2M global insns so the first paint shows a live core (same
  // shape as bootPiLinux's 500 x 4096 budget).
  let out = '';
  for (let i = 0; i < 500; i++) {
    out += runSliceNSmp(SLICE_INSNS, 1);
    if (faultHalted()) break;
    try {
      const n = pi.insns();
      if (Number.isFinite(n) && n >= 2000000) break;
    } catch (_) { break; }
  }
  try {
    const n = pi.insns();
    const pc = (pi.pc() >>> 0).toString(16);
    let f = null;
    try { f = pi.fault(); } catch (_) { f = null; }
    const fs = (f === null || f === undefined) ? 'null' : String(f);
    const st = Array.from(pi.state());
    out += `\n[pi-linux-smp] kernel8.img @0x${entry.toString(16)} — ` +
      `n=${n} pc=0x${pc} fault=${fs} — 4 cores requested via DTB spin table\n`;
    try { window.__piLinuxSmp = { n, pc, fault: f, state: st }; } catch (_) {}
  } catch (_) {}
  if (out) draw(out);
  updateStats();
  // First labelled emulator checkpoint (after the boot-banner line above).
  logPiBootLine('kernel entry', stats.emuMs > 0
    ? (stats.insns / stats.emuMs / 1000).toFixed(2) : '—', 0);
  return undefined;
}

// ---- opt-in pi-linux worker session (?worker=1) -------------------------
// The default path above is untouched. Here a module Worker owns the PiEmu;
// main thread only posts commands and paints the bytes/stats it posts back.
// `pi` is a shim so takeConsole()/updateStats()/faultHalted()/handleKey() all
// keep their existing shape — no second terminal/stats implementation.
function resetWorkerState() {
  workerState = {
    console: new Uint8Array(0), insns: 0, pc: 0, sp: 0, fault: null,
    steps: 0, emuMs: 0,
  };
  workerReady = false;
  workerBusy = false;
  workerLoopActive = false;
}

function makeWorkerPi() {
  return {
    take_console() {
      const b = workerState.console;
      workerState.console = new Uint8Array(0);
      return b;
    },
    insns() { return workerState.insns; },
    pc() { return workerState.pc >>> 0; },
    sp() { return workerState.sp >>> 0; },
    fault() { return workerState.fault; },
    // Worker mode never arms the (experimental) wasm JIT.
    jit_stats() { return [0, 0, 0, 0]; },
    push_key(code) {
      if (!piWorker) return;
      try { piWorker.postMessage({ type: 'linux-key', code: code & 0xff }); } catch (_) {}
    },
    set_button() {},
  };
}

function stopWorkerLoop(message) {
  workerLoopActive = false;
  workerBusy = false;
  cancelAnimationFrame(workerFrame);
  workerFrame = 0;
  if (message) setStatus(message);
}

function cleanupWorkerSession() {
  stopWorkerLoop();
  if (piWorker) {
    try { piWorker.postMessage({ type: 'linux-dispose' }); } catch (_) {}
    try { piWorker.terminate(); } catch (_) {}
    piWorker = null;
  }
  if (workerInitReject) {
    try { workerInitReject(new Error('worker session restarted')); } catch (_) {}
    workerInitResolve = null;
    workerInitReject = null;
  }
}

function publishWorkerBridge() {
  try {
    window.__piLinux = {
      n: workerState.insns, pc: workerState.pc, fault: workerState.fault,
    };
  } catch (_) {}
}

function handleWorkerMessage(e) {
  const d = e.data || {};
  if (d.type === 'linux-ready') {
    workerReady = true;
    workerState.insns = Number(d.insns) || 0;
    workerState.pc = (d.pc >>> 0);
    workerState.sp = (d.sp >>> 0);
    workerState.fault = d.fault || null;
    workerState.steps = Number(d.steps) || 0;
    stats.insns = workerState.insns;
    stats.steps = workerState.steps;
    workerState.console = d.console && d.console.length ? d.console : new Uint8Array(0);
    // Same progress line as bootPiLinux(), with the mode clearly labelled.
    let out = takeConsole();
    const n = workerState.insns;
    const pc = workerState.pc;
    const fs = (workerState.fault === null || workerState.fault === undefined)
      ? 'null' : String(workerState.fault);
    out += `\n[pi-linux] kernel8.img @0x${(d.entry >>> 0).toString(16)} — ` +
      `n=${n} pc=0x${pc.toString(16)} fault=${fs} — executing on own core (worker mode)\n`;
    publishWorkerBridge();
    updateStats();
    draw(out);
    if (workerInitResolve) {
      const resolve = workerInitResolve;
      workerInitResolve = null;
      workerInitReject = null;
      resolve();
    }
    return;
  }
  if (d.type === 'linux-tick') {
    const bytes = d.console && d.console.length ? d.console : null;
    if (bytes) {
      const prev = workerState.console;
      if (prev.length) {
        const merged = new Uint8Array(prev.length + bytes.length);
        merged.set(prev);
        merged.set(bytes, prev.length);
        workerState.console = merged;
      } else {
        workerState.console = bytes;
      }
    }
    workerState.insns = Number(d.insns) || workerState.insns;
    workerState.pc = (d.pc >>> 0);
    workerState.sp = (d.sp >>> 0);
    workerState.fault = d.fault || null;
    const steps = Math.max(1, Number(d.steps) || 1);
    const emuMs = Math.max(0, Number(d.emuMs) || 0);
    workerState.steps += steps;
    workerState.emuMs += emuMs;
    // Mirror runSliceN()'s accounting exactly.
    stats.insns = workerState.insns;
    stats.steps += steps;
    stats.emuMs += emuMs;
    draw(takeConsole());
    if ((piLinuxFrameNo++ & 7) === 0) updateStats();
    publishWorkerBridge();
    const halted = faultHalted();
    if (halted) { stopWorkerLoop(halted); return; }
    workerBusy = false;
    if (workerLoopActive && mode === PI_LINUX_MODE) {
      workerFrame = requestAnimationFrame(workerRequest);
    }
    return;
  }
  if (d.type === 'linux-error') {
    const msg = d.message || 'worker error';
    lastFault = new Error(msg);
    try { lastFaultText = String(msg).slice(0, 160); } catch (_) {}
    faultStreak++;
    try { window.__lastFault = lastFaultText; } catch (_) {}
    stopWorkerLoop('ERROR (worker): ' + lastFaultText);
    if (workerInitReject) {
      const reject = workerInitReject;
      workerInitResolve = null;
      workerInitReject = null;
      reject(new Error(msg));
    }
    return;
  }
}

function workerRequest() {
  if (!workerLoopActive || mode !== PI_LINUX_MODE || !piWorker || !workerReady) return;
  if (workerBusy) { workerFrame = requestAnimationFrame(workerRequest); return; }
  workerBusy = true;
  try {
    piWorker.postMessage({
      type: 'linux-run',
      count: SLICE_INSNS,
      slices: PI_LINUX_SLICES_PER_FRAME,
    });
  } catch (e) {
    workerBusy = false;
    stopWorkerLoop('ERROR (worker): ' + (e && e.message || e));
  }
}

function irqRunWorker() {
  if (!piWorker) return;
  workerLoopActive = true;
  workerFrame = requestAnimationFrame(workerRequest);
}

function bootPiLinuxWorker() {
  pi = makeWorkerPi();
  resetWorkerState();
  return new Promise(async (resolve, reject) => {
    try {
      const resp = await fetch('./linux/qemu-system-aarch64.data');
      if (!resp.ok) throw new Error('cannot fetch ./linux/qemu-system-aarch64.data');
      const data = await resp.arrayBuffer();
      piWorker = new Worker(new URL('./pi-worker.js', location.href).href, { type: 'module' });
      piWorker.onerror = (ev) => {
        const msg = String((ev && ev.message) || ev || 'worker failed to start');
        setStatus('ERROR (worker): ' + msg);
        if (workerInitReject) {
          const rej = workerInitReject;
          workerInitResolve = null;
          workerInitReject = null;
          rej(new Error(msg));
        }
      };
      piWorker.onmessage = handleWorkerMessage;
      workerInitResolve = resolve;
      workerInitReject = reject;
      // Transfer the 26 MB .data buffer: the worker slices it with the same
      // table as public/linux/load.js (dtb 0:32753, kernel ..:22505969,
      // initrd = rest). Host tunables mirror bootPiLinux().
      piWorker.postMessage({
        type: 'linux-init',
        data,
        slice: SLICE_INSNS,
        vtIps: LINUX_IPS,
        quiet: true,
      }, [data]);
    } catch (e) {
      reject(e);
    }
  });
}

// ---- stats ----
function updateStats() {
  const nowMs = performance.now();
  const wall = (nowMs - stats.wallStart) / 1000;
  const mips = stats.emuMs > 0 ? (stats.insns / stats.emuMs / 1000).toFixed(2) : '—';
  // Wall-clock insns/sec for the progress line (the MIPS above is engine
  // time throughput). Sampled only on throttled stats ticks; a restored
  // snapshot reseeds piRate so the insn jump is not read as a speed spike.
  if ((mode === PI_LINUX_MODE || mode === PI_LINUX_SMP_MODE) && piRate.ms > 0) {
    const dt = (nowMs - piRate.ms) / 1000;
    const din = stats.insns - piRate.insns;
    if (dt > 0 && din > 0) piRate.ips = din / dt;
  }
  piRate.ms = nowMs;
  piRate.insns = stats.insns;
  let row = '';
  if (mode === SMP_MODE && smp) {
    try {
      const st = smp.state(); // [park, counter, msg0..3]
      row = `<span><span class="k">park</span> 0x${st[0].toString(16)}</span>` +
        `<span><span class="k">counter</span> ${st[1]}</span>` +
        `<span><span class="k">msg</span> ${st[2]} ${st[3]} ${st[4]} ${st[5]}</span>`;
    } catch (_) { row = '<span>smp</span>'; }
    try {
      const n = smp.insns();
      if (Number.isFinite(n)) stats.insns = n;
    } catch (_) {}
  } else if (mode === PI_LINUX_SMP_MODE && pi) {
    // PiEmu4.state() == [started*4, mpidr*4, pc*4, n*4, faultCore+1].
    // Show all four cores — not just core 0 — plus the shared boot counter.
    try {
      const st = pi.state();
      const up = [];
      for (let c = 0; c < 4; c++) {
        const started = st[c] ? 'up' : 'wait';
        const mpidr = (st[4 + c] >>> 0).toString(16);
        const pc4 = (st[8 + c] >>> 0).toString(16);
        const cn = st[12 + c] >>> 0;
        up.push(st[c] ? c : -1);
        row += `<span><span class="k">c${c}</span> ${started} mpidr=0x${mpidr} pc=0x${pc4} n=${cn}</span>`;
      }
      const faultCore = st[16] || 0;
      row += `<span><span class="k">online</span> ${up.filter((c) => c >= 0).length}/4` +
        (faultCore ? ` · fault core ${faultCore - 1}` : '') + '</span>';
    } catch (_) { row = '<span>smp state unavailable</span>'; }
    row += `<span><span class="k">boot</span> ${(stats.insns / 1e6).toFixed(1)}M insns / ${stats.chars} chars</span>`;
  } else if (pi) {
    let pc = 0, sp = 0;
    try { pc = pi.pc() >>> 0; } catch (_) {}
    try { sp = pi.sp() >>> 0; } catch (_) {}
    const rel = (pc - 0x100000) >>> 0;
    row = `<span><span class="k">pc</span> 0x100000+0x${rel.toString(16).padStart(6, '0')}</span>` +
      `<span><span class="k">sp</span> 0x${sp.toString(16)}</span>`;
    if (mode === PI_LINUX_MODE) {
      // M72 liveness: insns + console bytes prove forward progress
      // during the long initcall grind (the kernel prints nothing
      // for ~2B insns between bursts — without this the tab reads
      // as "stuck"). chars comes from takeConsole accounting.
      row += `<span><span class="k">boot</span> ${(stats.insns / 1e6).toFixed(1)}M insns / ${stats.chars} chars</span>`;
    }
    if (WASM_JIT || WASM_JIT_OFF || postBootJit) {
      try {
        // Stator hint: make the post-boot switch visible (and the hard
        // opt-out explicit) without touching the boot trajectory.
        const label = postBootJit ? 'post-boot on' : (WASM_JIT_OFF ? 'off (?wasmjit=0)' : 'opt-in');
        let detail = '';
        if (postBootJit || WASM_JIT) {
          const js = pi.jit_stats();
          detail = ` / ${js[0]} blk / ${js[1]} call / ${js[2]} bail / ${js[3]} insn`;
        }
        row += `<span><span class="k">jit</span> ${label}${detail}</span>`;
      } catch (_) {}
    }
  }
  statsEl.innerHTML =
    row +
    `<span><span class="k">mips</span> ${mips}</span>` +
    `<span><span class="k">steps</span> ${stats.steps}</span>` +
    `<span><span class="k">insns</span> ${stats.insns}</span>` +
    `<span><span class="k">emu</span> ${stats.emuMs.toFixed(2)}ms</span>` +
    `<span><span class="k">wall</span> ${wall.toFixed(2)}s</span>` +
    `<span><span class="k">chars</span> ${stats.chars}</span>`;
  if (mode === PI_LINUX_MODE || mode === PI_LINUX_SMP_MODE) {
    updatePiProgress(mips);
    // Quiet boot: the progress panel has the live numbers; mirror a few of
    // them into #term as labelled emulator notes so the console reads as
    // alive. Stage changes log early (with a short gap), steady state at
    // most once per 250M insns; both paths share the count/byte caps.
    if (!piShellReady && !WORKER_MODE) {
      const st = mode === PI_LINUX_SMP_MODE
        ? piSmpBootStage(stats.insns) : piBootStage(stats.insns);
      if (st.stage !== piBootLog.lastStage) {
        logPiBootLine(st.stage, mips, PI_BOOT_LOG_TRANSITION_GAP);
      }
      logPiBootLine(st.stage, mips, PI_BOOT_LOG_INTERVAL);
    }
  } else if (piLinuxInfo) piLinuxInfo.hidden = true;
}

// ---- synchronous completion loops ----
function runUntilIdle() {
  let out = '';
  let quiet = 0;
  for (let i = 0; i < MAX_SLICES; i++) {
    const o = runSlice(SLICE_INSNS);
    out += o;
    updateStats();
    if (o === '') {
      quiet++;
      if (quiet >= 2) break;
    } else {
      quiet = 0;
    }
  }
  return out;
}

// M54 kernel POST: fixed virtual-time budget, not TX-silence — the
// kernel spends megainsns between prints (SVC→MMU→3×1s timer ticks)
// and runUntilIdle's 2-quiet-slice break would stop 8k insns in,
// inside the SVC glue, leaving #term empty. Mirrors the native smoke
// budget (20M insns @ 4096 slices); keys typed later are picked up by
// the sync rAF loops (irqRun path below handles rpikernel like upython).
function runKernelPost() {
  let out = '';
  // ~20M insns; slice loop breaks early on guest fault (runSlice
  // catches into faultStreak — stop feeding a faulted core).
  for (let i = 0; i < 5000; i++) {
    out += runSlice(SLICE_INSNS);
    updateStats();
    const halted = faultHalted();
    if (halted) break;
    // Early exit once the echo loop is up (saves ~seconds of spinning:
    // the POST prints Echoing input now right before parking on getc).
    if (out.includes('Echoing input now')) break;
  }
  return out;
}

// Explicit-done guests (clock/gpio/mmu/dma/pwm/i2c/spi/sd): slices until
// the guest writes its DONE cell (polled via PiEmu.done()).
function runUntilDone(prog) {
  const sel = DONE_SEL[prog];
  const slice = prog === 'pwm' ? PWM_SLICE : SLICE_INSNS;
  let out = '';
  let done = false;
  for (let i = 0; i < DONE_SLICES; i++) {
    out += runSlice(slice);
    updateStats();
    try { done = pi.done(sel) !== 0; } catch (_) { done = false; }
    if (done) break;
    const halted = faultHalted();
    if (halted) break;
  }
  if (!done) {
    try { done = pi.done(sel) !== 0; } catch (_) {}
  }
  if (!done && !faultHalted()) setStatus('warn: guest did not reach DONE');
  return out;
}

// ---- gpio panel ----
function updateGpioPanel() {
  if ((mode !== GPIO_MODE && mode !== UPY_MODE) || !gpioPanel || !pi) return;
  if (mode !== GPIO_MODE) return; // LEDs only meaningful for the gpio guest
  if (!gpioLedEls) {
    gpioLedEls = [];
    for (const p of GPIO_LEDS) {
      const el = document.createElement('span');
      el.className = 'led';
      el.title = 'GPIO ' + p;
      gpioLedsEl.appendChild(el);
      gpioLedEls.push(el);
    }
  }
  let lev = 0;
  try { lev = pi.gpio_lev() >>> 0; } catch (_) {}
  for (let i = 0; i < GPIO_LEDS.length; i++) {
    gpioLedEls[i].classList.toggle('on', (lev & (1 << GPIO_LEDS[i])) !== 0);
  }
}

// The gpio chase is paced in animation frames: slices run for ~16 ms of wall
// time per frame, so the browser paints the LED panel between frames and the
// knight-rider chase is actually visible.
function gpioRun() {
  let out = '';
  gpioLoopActive = true;
  const frame = () => {
    const t0 = performance.now();
    do {
      out += runSlice(SLICE_INSNS);
      updateGpioPanel();
      let done = false;
      try { done = pi.done(DONE_SEL.gpio) !== 0; } catch (_) {}
      if (done) break;
    } while (performance.now() - t0 < 16);
    draw(out);
    out = '';
    updateStats();
    const halted = faultHalted();
    if (halted) {
      gpioLoopActive = false;
      setStatus(halted);
      return;
    }
    let done = false;
    try { done = pi.done(DONE_SEL.gpio) !== 0; } catch (_) {}
    if (done) {
      gpioLoopActive = false;
      setStatus('booted — running gpio — GPIO @ 0x3F200000 — chase done — hold BTN 29 to press');
      return;
    }
    gpioFrame = requestAnimationFrame(frame);
  };
  gpioFrame = requestAnimationFrame(frame);
}

// The fb guest animates forever and never parks, so a rAF loop advances
// slices (~16 ms of wall time per frame) and blits the framebuffer to the
// canvas right after each batch — the display runs live until Reboot.
function fbRun() {
  let out = '';
  const frame = () => {
    if (mode !== FB_MODE) return;
    const t0 = performance.now();
    do {
      out += runSlice(SLICE_INSNS);
    } while (performance.now() - t0 < 16);
    draw(out);
    out = '';
    updateStats();
    const halted = faultHalted();
    if (halted) {
      setStatus(halted);
      return;
    }
    blit();
    fbFrame = requestAnimationFrame(frame);
  };
  fbFrame = requestAnimationFrame(frame);
}

function blit() {
  if (!fbCtx || !pi) return;
  let w = 0, h = 0, ready = 0;
  try {
    const info = pi.fb_info();
    w = info[0]; h = info[1]; ready = info[3];
  } catch (_) { return; }
  if (!ready || w === 0 || h === 0) return;
  if (fbCanvas.width !== w || fbCanvas.height !== h) {
    fbCanvas.width = w;
    fbCanvas.height = h;
  }
  const n = w * h * 4;
  const img = fbCtx.createImageData(w, h);
  // PiEmu.mem_read caps a single read at 4 KB — assemble the frame in
  // chunks (19 reads for 160x120x32; cheap at rAF pace).
  let off = 0;
  try {
    while (off < n) {
      const want = Math.min(4096, n - off);
      const mem = pi.mem_read(FB_ADDR + off, want);
      if (!mem || mem.length === 0) return;
      img.data.set(mem.subarray(0, Math.min(mem.length, n - off)), off);
      if (mem.length < want) break;
      off += mem.length;
    }
  } catch (_) { return; }
  if (off === 0) return;
  for (let i = 3; i < img.data.length; i += 4) img.data[i] = 255; // opaque
  fbCtx.putImageData(img, 0, 0);
}

// The irq, lirq, upython, rpikernel and pi-linux guests never park
// (infinite spin with IRQs unmasked), so they run on rAF slices; IRQ
// delivery happens inside the core at chunk boundaries (host-assisted
// IRQ_RET resume or native eret). rpikernel joins this loop after
// runKernelPost so typed keys reach its echo loop (handleKey's rAF
// path pushes directly); pi-linux joins it after its slice budget so
// the real kernel keeps executing across frames.
// M71 pi-linux throughput: the interpreter does ~10-20 MIPS in wasm
// while the browser tab only gets ~16 ms/frame — one 4K slice per
// frame (~250 slices/s ≈ 1M insns/s) makes the kernel look frozen
// ("stuck after EFI/CPU1 lines": those print in the first 2M insns,
// then initcalls grind at ~0.1 virtual-s per wall-s). So pi-linux
// runs a WALL-CLOCK slice budget per frame (~110 ms of work, 7× the
// other guests' 16 ms) instead of a single 4K slice: progress per
// frame is visible within seconds, and the tab stays responsive
// (rAF yields between frames; scroll/input still handled). If a frame
// overruns badly (background tab throttling), the next frame simply
// does fewer slices — no runaway backlog.
const PI_LINUX_FRAME_MS = 110;
// M72: batch the per-frame work so the wasm/JS + DOM overhead stops
// dominating. runSliceN runs N slices inside ONE call (one wall_tick
// up front, one take_console + one insns() at the end) and the frame
// does ONE draw + ONE updateStats. Measured natively (triage): the
// interpreter itself is ~20-27 MIPS, so a 110 ms frame can execute
// ~2-3M insns — the old one-slice-per-rAF shape only asked for 4K
// (~250 slices/s ≈ 1M insns/s incl. overhead) and looked frozen.
// STAY at 4K slices: slice size is NOT free — native bisect at 500M
// proves 8192+ diverges the trajectory (4096: pc=...b92e7c con=12668
// irqs=20680; 8192: pc=...0226b4 con=8334 irqs=12337; 65536 lands at
// ...b92d44 con=8189 irqs=552). IRQ delivery + timer compare happen
// at chunk boundaries, so bigger slices change interleaving, not
// just overhead. Batch COUNT (slices/frame), never slice SIZE.
const PI_LINUX_SLICES_PER_FRAME = 256;
// M113: stats-row DOM rebuild throttled for pi-linux (innerHTML parse +
// layout every frame is pure overhead; liveness still shows via the
// terminal + 8Hz stats).
let piLinuxFrameNo = 0;
function irqRun() {
  let out = '';
  const frame = () => {
    if (mode !== IRQ_MODE && mode !== LIRQ_MODE && mode !== UPY_MODE && mode !== 'rpikernel' &&
        mode !== PI_LINUX_MODE && mode !== PI_LINUX_SMP_MODE) return;
    const t0 = performance.now();
    const isLinux = mode === PI_LINUX_MODE || mode === PI_LINUX_SMP_MODE;
    const budgetMs = isLinux ? PI_LINUX_FRAME_MS : 16;
    if (isLinux) {
      // M72 batched pi-linux loop: one runSliceN call per frame
      // (≈110 ms of 4K slices), one draw + one stats update.
      // Per-frame wasm crossings collapse from ~30 (slice+console+
      // stats each) to ~4; the DOM churn (draw/updateStats) from
      // every-slice to once-per-frame. Tab stays responsive: rAF
      // still yields between frames; scroll/input handled.
      // M113: runSliceN is now a single pi.run crossing (run_to chunks
      // internally at 4K with identical trajectory); 256 slices/frame
      // ≈ 1M insns ≈ 48ms engine @21MIPS + overhead per rAF tick.
      out += (mode === PI_LINUX_SMP_MODE)
        ? runSliceNSmp(SLICE_INSNS, PI_LINUX_SLICES_PER_FRAME)
        : runSliceN(SLICE_INSNS, PI_LINUX_SLICES_PER_FRAME);
      draw(out);
      out = '';
      if ((piLinuxFrameNo++ & 7) === 0) updateStats();
    } else {
      do {
        out += runSlice(SLICE_INSNS);
        if (faultHalted()) break;
      } while (performance.now() - t0 < budgetMs);
      draw(out);
      out = '';
      updateStats();
    }
    const halted = faultHalted();
    if (halted) {
      setStatus(halted);
      return;
    }
    irqFrame = requestAnimationFrame(frame);
  };
  irqFrame = requestAnimationFrame(frame);
}

// SMP: one PiSmp session runs all four cores round-robin until every core
// parks (or the round/budget cap). Synchronous — the whole join takes a
// fraction of a second at pi-cpu speed.
function smpRunSync() {
  smp.run(SMP_SLICE, SMP_MAX_ROUNDS, SMP_BUDGET);
  let out = '';
  try {
    const bytes = smp.take_console();
    if (bytes && bytes.length) {
      stats.chars += bytes.length;
      out = textDec.decode(bytes);
    }
  } catch (_) {}
  try {
    const n = smp.insns();
    if (Number.isFinite(n)) stats.insns = n;
  } catch (_) {}
  return out;
}

// Linux never idles, so it runs with the same fixed-budget frame loop as
// the IRQ guests; IRQs are delivered natively (CPU_INTERRUPT_HARD via the
// local block, real vectors, real eret) with the arch timer ticked per
// slice, exactly like LIRQ_MODE. The boot runs until the user reboots.
// Linux boot uses the qemu-wasm engine (a self-contained page at
// /linux/index.html) instead of the pi-cpu core. We embed it in an iframe
// rather than driving it from JS: the page wires xterm to the emulated
// PL011 via xterm-pty and boots the raspi3ap machine (4x Cortex-A53, 512 MB)
// with the prebuilt kernel8.img + DTB + busybox rootfs. Threads (auto/on/
// off in the dropdown) are handled inside that page via SabToggle — the
// single linux/ choice covers both engines, no second program entry.
function runLinux() {
  const base = './linux/index.html';
  cancelAnimationFrame(gpioFrame);
  cancelAnimationFrame(fbFrame);
  cancelAnimationFrame(irqFrame);
  gpioLoopActive = false;
  runBtn.disabled = true;
  term.hidden = true;
  gpioPanel.hidden = true;
  fbCanvas.hidden = true;
  const hintEl = document.getElementById('hint');
  const oskEl = document.getElementById('osk');
  if (hintEl) hintEl.hidden = true;
  if (oskEl) oskEl.hidden = true;
  const linuxBoot = document.getElementById('linuxBoot');
  if (linuxBoot) { linuxBoot.hidden = false; linuxBoot.textContent = 'booting Linux…'; }
  const cfg = linuxConfigSel ? linuxConfigSel.value : 'minimal';
  const threads = linuxThreadsSel ? linuxThreadsSel.value : 'auto';
  window.__linuxConfig = cfg;
  window.__linuxThreads = threads;
  const linuxUrl = base + '#cfg=' + encodeURIComponent(cfg) +
    '&threads=' + encodeURIComponent(threads);
  // Always boot a FRESH iframe: reusing one via src=/location assignment is
  // unreliable when only the hash changes (cfg/threads live in the hash) —
  // same-document fragment navigations don't reload, so the engine would keep
  // stale argv. Recreation also drops stale wasm workers from the last boot.
  let frame = document.getElementById('linuxframe');
  if (frame) frame.remove();
  frame = document.createElement('iframe');
  frame.id = 'linuxframe';
  frame.style.width = '100%';
  frame.style.height = '82vh';
  frame.style.border = '0';
  frame.style.background = '#111';
  term.parentNode.insertBefore(frame, term.nextSibling);
  frame.src = linuxUrl;
  frame.hidden = false;
  setStatus('booting Linux (' + cfg + ' / threads ' + threads + ') — qemu-wasm raspi3ap — serial console in the frame below');
  hint.textContent = 'Linux runs in the embedded frame (threads: auto = MTTCG when isolated; use the dropdown for single-thread). Press Reboot to reload the VM.';
  runBtn.textContent = 'Reboot';
  runBtn.disabled = false;
}

// Receive boot-phase updates from the Linux iframe (serial milestones) and
// surface them in the parent UI's #linuxBoot indicator.
window.addEventListener('message', (e) => {
  if (e.data && e.data.type === 'linux-boot') {
    const el = document.getElementById('linuxBoot');
    if (el && !el.hidden) el.textContent = 'Linux boot: ' + e.data.phase;
  }
});

// The guest drives itself: it prints to the UART TX slots (one char per
// slice) and parks in getc until a key arrives. Run slices until the guest
// has gone quiet for two consecutive slices — i.e. it is back waiting for
// input (or finished all its work).
function guestKey(code) {
  pi.push_key(code); // queue into the PL011 RX FIFO (guest's getc pops it)
  return runUntilIdle();
}

// One key path for the rAF-driven guests. PiEmu4 does NOT export push_key
// yet (checked against pi_cpu.d.ts / cpu/src/wasm.rs), so SMP accepts the
// keystroke without a fault but cannot deliver it into the guest PL011.
// Feature-detect: if a future PiEmu4 gains push_key this just starts working.
function pushKey(c) {
  if (!pi) return false;
  if (typeof pi.push_key !== 'function') {
    if (mode === PI_LINUX_SMP_MODE && !smpKeyWarned) {
      smpKeyWarned = true;
      setStatus('pi-linux-smp: keyboard input needs a PiEmu4.push_key export (not in this build) — shell prompt is still reachable');
    }
    return false;
  }
  try { pi.push_key(c); return true; } catch (_) { return false; }
}
function isRafKeyMode() {
  return mode === IRQ_MODE || mode === LIRQ_MODE || mode === UPY_MODE ||
    mode === 'rpikernel' || mode === PI_LINUX_MODE || mode === PI_LINUX_SMP_MODE;
}

// Paced input: busybox/PL011 has a 16-byte RX FIFO, so a pasted line (or a
// multi-byte command button) must be trickled in, not pushed in one burst.
function clearInputQueue() {
  inputQueue.length = 0;
  if (inputTimer) { clearTimeout(inputTimer); inputTimer = 0; }
}
function drainInputQueue() {
  inputTimer = 0;
  if (!isRafKeyMode() || !pi || runBtn.disabled) { inputQueue.length = 0; return; }
  const c = inputQueue.shift();
  if (c === undefined) return;
  pushKey(c);
  if (inputQueue.length) inputTimer = setTimeout(drainInputQueue, 28);
}
function feedInput(text, paced) {
  if (!isRafKeyMode()) return false;
  const bytes = [];
  for (const ch of String(text)) {
    const code = (ch === '\n' || ch === '\r') ? 13 : ch.charCodeAt(0);
    if (code > 0xff) continue; // byte-oriented UART: skip non-Latin1 paste
    bytes.push(code);
  }
  if (!bytes.length) return false;
  if (!paced) {
    for (const c of bytes) pushKey(c);
    return true;
  }
  for (const c of bytes) {
    if (inputQueue.length >= 4096) break; // bounded on a huge paste
    inputQueue.push(c);
  }
  if (!inputTimer) inputTimer = setTimeout(drainInputQueue, 28);
  return true;
}

// On-screen keys are mode-specific: HI/RPI/HELP/VER only make sense for the
// tiny bare-metal guests; in Linux mode they are replaced with real commands.
function syncOskForMode(sel) {
  const linux = sel === PI_LINUX_MODE || sel === PI_LINUX_SMP_MODE;
  document.querySelectorAll('.osk .bare-only').forEach((b) => { b.hidden = linux; });
  document.querySelectorAll('.osk .linux-only').forEach((b) => {
    b.hidden = !linux || (b.classList.contains('smp-only') && sel !== PI_LINUX_SMP_MODE);
  });
  // The precomputed default snapshot only applies to single-core pi-linux.
  if (coldBootBtn) coldBootBtn.hidden = sel !== PI_LINUX_MODE;
  const meta = document.getElementById('snapMeta');
  if (meta && !linux) meta.textContent = 'run pi-linux or pi-linux-smp to save a VM snapshot';
}

// Busybox ash's line editor understands these ESC sequences (history,
// cursor motion, home/end). They are only sent in rAF key modes.
const ARROW_ESC = {
  ArrowUp: '\x1b[A', ArrowDown: '\x1b[B', ArrowRight: '\x1b[C', ArrowLeft: '\x1b[D',
  Home: '\x1b[H', End: '\x1b[F',
};

function handleKey(e) {
  if (!pi || runBtn.disabled) return;
  // M70 copyable terminal: never hijack browser shortcuts (Ctrl/⌘+C/X/V/A).
  // Before this, Ctrl+C arrived here as e.key==='c' and hit preventDefault()
  // below, so the browser copy never fired and the log felt uncopyable.
  if (e.ctrlKey || e.metaKey) return;
  // Typing in a form control (snapshot name, selects) belongs to the form,
  // never to the guest — otherwise Backspace cannot edit the name.
  const tag = e.target && e.target.tagName;
  if (tag === 'INPUT' || tag === 'TEXTAREA' || tag === 'SELECT') return;
  if (isRafKeyMode()) {
    // Continuous rAF loop picks the key up at the next slice. Backspace and
    // Delete both send DEL (0x7f) — that is VERASE for busybox ash, so the
    // guest really edits its own input line (we never touch #term here).
    let c = 0;
    let seq = null;
    if (e.key.length === 1) c = e.key.charCodeAt(0);
    else if (e.key === 'Enter') c = 13;
    else if (e.key === 'Backspace' || e.key === 'Delete') c = 0x7f;
    else if (ARROW_ESC[e.key]) seq = ARROW_ESC[e.key];
    if (!c && !seq) return; // let the browser keep every other key
    e.preventDefault(); // no back-navigation, no page scrolling
    if (c) pushKey(c);
    else feedInput(seq, false);
    return;
  }
  if (mode === SMP_MODE || mode === FB_MODE) return;
  if (e.key === 'Backspace') {
    e.preventDefault();
    termBackspace(); // edit the rendered current line, not raw textContent
    draw(guestKey(0x7f)); // guest unwrites its own line buffer
    return;
  }
  const c = e.key.length === 1 ? e.key.charCodeAt(0) : e.key === 'Enter' ? 13 : 0;
  if (!c) return;
  e.preventDefault(); // also stops the browser re-clicking a focused button on Enter
  draw(guestKey(c));
}

// On-screen keyboard: feed the same guest input path as physical keys.
function tapKeys(btn) {
  if (!pi || runBtn.disabled) return;
  if (isRafKeyMode()) {
    const action = btn.dataset.action;
    if (action === 'enter') {
      pushKey(13);
    } else if (action === 'bs') {
      pushKey(0x7f);
    } else if (btn.dataset.cmd) {
      // Command buttons type a real shell line, paced into the RX FIFO.
      feedInput(btn.dataset.cmd + '\n', true);
    } else {
      for (const ch of btn.dataset.keys || '') push(ch.charCodeAt(0));
    }
    term.focus();
    return;
  }
  if (mode === SMP_MODE || mode === FB_MODE) return;
  const action = btn.dataset.action;
  if (action === 'enter') {
    draw(guestKey(13));
  } else if (action === 'bs') {
    termBackspace();
    draw(guestKey(0x7f));
  } else {
    for (const ch of btn.dataset.keys) draw(guestKey(ch.charCodeAt(0)));
  }
  term.focus();
}

async function run() {
  // The boot-stage panel belongs to pi-linux only — hide it on every run
  // (including the qemu-wasm `linux` iframe path below).
  if (piLinuxInfo) piLinuxInfo.hidden = true;
  // Linux boot is handled by the qemu-wasm engine in an embedded iframe,
  // not by the pi-cpu core — bail out before initializing anything.
  if (progSel.value === LINUX_MODE) {
    cleanupWorkerSession();
    runLinux();
    return;
  }
  cancelAnimationFrame(gpioFrame);
  cancelAnimationFrame(fbFrame);
  cancelAnimationFrame(irqFrame);
  cleanupWorkerSession();
  gpioLoopActive = false;
  runBtn.disabled = true;
  term.hidden = false;
  const linuxFrameEl = document.getElementById('linuxframe');
  if (linuxFrameEl) linuxFrameEl.hidden = true;
  const linuxBootEl = document.getElementById('linuxBoot');
  if (linuxBootEl) linuxBootEl.hidden = true;
  resetTermRenderer(); // clear DOM AND the ANSI line/parser state
  gpioPanel.hidden = true;
  fbCanvas.hidden = true;
  cardbar.hidden = true;
  snapbar.hidden = true;
  stats = { steps: 0, insns: 0, emuMs: 0, chars: 0, wallStart: performance.now() };
  pwmFedTotal = 0;
  postBootJit = false;
  consoleTail = '';
  piShellReady = false;
  resetPiBootLog();
  clearInputQueue();
  syncOskForMode(progSel.value);
  if (progSel.value === PI_LINUX_MODE || progSel.value === PI_LINUX_SMP_MODE) await refreshSnapList();
  smpStartedAnnounced = false;
  smpSnapReady = false;
  smpSnapNote = '';
  smpKeyWarned = false;
  piRate = { insns: 0, ms: 0, ips: 0 };
  if (piLinuxInfo) piLinuxInfo.hidden = true;
  try { window.__pi3PostBootJit = false; window.__pi3ShellReady = false; } catch (_) {}
  statsEl.textContent = '';
  try {
    await loadCore();
    const sel = progSel.value;

    if (sel === SMP_MODE) {
      mode = SMP_MODE;
      const resp = await fetch('./programs/' + PROGRAMS.smp);
      if (!resp.ok) throw new Error('cannot fetch ./programs/' + PROGRAMS.smp);
      const bytes = new Uint8Array(await resp.arrayBuffer());
      smp = new PiSmp(bytes);
      pi = null;
      draw(smpRunSync()); // 4 cores round-robin until all park
      updateStats();
      setStatus(
        `booted — running smp — 4 AArch64 cores, mailbox @ 0x3F202000 — press Reboot to re-run`
      );
    } else if (sel === CLOCK_MODE) {
      mode = CLOCK_MODE;
      await bootProg(PROGRAMS.clock);
      draw(runUntilDone('clock')); // runs until the guest writes TMR_DONE
      setStatus(
        `booted — running clock — BCM system timer @ 0x3F003000 — press Reboot to re-run`
      );
    } else if (sel === GPIO_MODE) {
      mode = GPIO_MODE;
      gpioPanel.hidden = false;
      await bootProg(PROGRAMS.gpio);
      updateGpioPanel();
      gpioRun(); // async: rAF-paced slices, chase visibly blinks the LEDs
      setStatus(`booted — running gpio — GPIO @ 0x3F200000 — chase in progress`);
    } else if (sel === FB_MODE) {
      mode = FB_MODE;
      fbCanvas.hidden = false;
      await bootProg(PROGRAMS.fb);
      fbRun(); // async: rAF-paced slices + canvas blit every frame
      setStatus(
        `booted — running fb — framebuffer 160x120x32 @ 0x200000 via mailbox — live canvas`
      );
    } else if (sel === IRQ_MODE || sel === 'uart0') {
      mode = IRQ_MODE;
      await bootProg(sel === 'uart0' ? PROGRAMS.uart0 : PROGRAMS.irq);
      irqRun(); // async: rAF-paced slices, IRQs delivered inside the core
      setStatus(
        sel === 'uart0'
          ? `booted — running uart0 — BCM2837 PL011 @ 0x3F201000 — config verified, RXINTR -> IRQ 57 — type a key`
          : `booted — running irq — BCM2835 interrupt controller @ 0x3F00B200 — timer + PL011 IRQs live`
      );
    } else if (sel === LIRQ_MODE) {
      mode = LIRQ_MODE;
      await bootProg(PROGRAMS.lirq);
      irqRun(); // async: rAF-paced slices, real IRQs via the local block
      setStatus(
        `booted — running lirq — BCM2836 local interrupt block @ 0x40000000 — CNTPNS + GPU IRQ delivered to a real vector`
      );
    } else if (sel === UPY_MODE) {
      mode = UPY_MODE;
      await bootProg(PROGRAMS.upython);
      try {
        const saved = await idbCardGet();
        if (saved && saved.byteLength > 0 && pi.import_card(new Uint8Array(saved))) {
          setStatus('restored saved SD card image — booting upython');
        }
      } catch (e) { console.log('card restore failed: ' + e); }
      cardbar.hidden = false;
      gpioPanel.hidden = false; // BTN 29 doubles as the Pin.irq button
      irqRun(); // async: rAF-paced slices, REPL on the PL011 + real Pin.irq
      setStatus(
        `booted — running upython — MicroPython on BCM2837, /sd auto-mounted — type Python, card buttons below save the SD image`
      );
    } else if (sel === 'mmu') {
      mode = 'mmu';
      await bootProg(PROGRAMS.mmu);
      draw(runUntilDone('mmu')); // guest builds page tables, core translates natively
      setStatus(
        `booted — running mmu — host-assisted MMU @ 0x3F00D000 — press Reboot to re-run`
      );
    } else if (sel === 'dma') {
      mode = 'dma';
      await bootProg(PROGRAMS.dma);
      draw(runUntilDone('dma')); // core performs the 3-CB chain between slices
      setStatus(
        `booted — running dma — BCM2835 DMA @ 0x3F007000 — 3-CB chain + completion IRQ — press Reboot to re-run`
      );
    } else if (sel === 'pwm') {
      mode = 'pwm';
      await bootProg(PROGRAMS.pwm, { slice: PWM_SLICE });
      initAudio(); // the Run click is a user gesture: the melody can play
      draw(runUntilDone('pwm')); // FIFO-mode sample generation, paced by FULL1
      setStatus(
        `booted — running pwm — BCM2835 PWM @ 0x3F20C000 — ${pwmFedTotal} samples in the audio ring — press Reboot to re-run`
      );
    } else if (sel === 'i2c') {
      mode = 'i2c';
      await bootProg(PROGRAMS.i2c);
      draw(runUntilDone('i2c')); // sensor slave: WHO_AM_I, TEMP, COUNTER reads
      setStatus(
        `booted — running i2c — BCM2835 BSC master @ 0x3F804000 — sensor reads — press Reboot to re-run`
      );
    } else if (sel === 'spi') {
      mode = 'spi';
      await bootProg(PROGRAMS.spi);
      draw(runUntilDone('spi')); // flash slave answers the JEDEC ID, twice
      setStatus(
        `booted — running spi — BCM2835 SPI0 master @ 0x3F204000 — JEDEC ID — press Reboot to re-run`
      );
    } else if (sel === 'uart1') {
      mode = 'uart1';
      await bootProg(PROGRAMS.uart1);
      draw(runUntilIdle()); // second console: parks on getc like the shell
      setStatus(
        `booted — running uart1 — BCM2835 AUX mini UART @ 0x3F215000 — output tagged [u1] — press Reboot to re-run`
      );
    } else if (sel === 'rpikernel') {
      mode = 'rpikernel';
      await bootProg(PROGRAMS.rpikernel);
      // M54: the kernel idles on vt-driven timer ticks, not on TX
      // silence — runUntilIdle would break after 2 quiet slices (8k
      // insns), deep inside the SVC glue, and leave #term empty. Run
      // a virtual-time POST budget instead (same shape as the smoke
      // golden: 20M insns covers EL2→SVC→MMU→3 ticks; the echo loop
      // then stays live for typed keys via the sync rAF loops below).
      draw(runKernelPost());
      irqRun(); // keep the echo loop + timer IRQs live; keys via push_key
      setStatus(
        `booted — running rpikernel — own Rust kernel @ 0x80000, PL011 echo — type a key`
      );
    } else if (sel === 'sd') {
      mode = 'sd';
      await bootProg(PROGRAMS.sd);
      draw(runUntilDone('sd')); // FAT12 card: boot sector, root dir, HELLO.TXT
      setStatus(
        `booted — running sd — BCM2835 SDHCI (EMMC) @ 0x3F300000 — FAT12 card, HELLO.TXT read — press Reboot to re-run`
      );
    } else if (sel === 'periphs') {
      mode = 'periphs';
      await bootProg(PROGRAMS.periphs);
      draw(runUntilDone('periphs')); // M30 windows: parks on USB DONE
      setStatus(
        `booted — running periphs — M30 peripherals (RNG/clock/I2S/SPI1/USB/UART2-5) — press Reboot to re-run`
      );
    } else if (sel === 'debug') {
      mode = 'debug';
      await bootProg(PROGRAMS.debug);
      draw(runUntilDone('debug')); // diagnostic sweep: parks on USB DONE
      setStatus(
        `booted — running debug — diagnostic report across all windows — press Reboot to re-run`
      );
    } else if (sel === 'usb') {
      mode = 'usb';
      await bootProg(PROGRAMS.usb);
      draw(runUntilDone('usb')); // DWC2 OTG: ID/config/reset/HPRT/channel-0 descriptor
      setStatus(
        `booted — running usb — DWC2 OTG @ 0x3F980000 — GET_DESCRIPTOR 0424:7800 — press Reboot to re-run`
      );
    } else if (sel === 'eth') {
      mode = 'eth';
      await bootProg(PROGRAMS.eth);
      draw(runUntilDone('eth')); // LAN7800: bulk TX + IRQ + loopback RX
      setStatus(
        `booted — running eth — LAN7800 ethernet @ DWC2 — TX/RX loopback + USB IRQ — press Reboot to re-run`
      );
    } else if (sel === PI_LINUX_MODE) {
      // M58 pi-linux: the REAL kernel8.img + DTB + initrd on OUR OWN
      // core (pi-cpu wasm, 512M RAM) — not the qemu-wasm iframe. The
      // .data slicing mirrors public/linux/load.js (dtb 0:32753,
      // kernel 32753:22505969, rest initrd); load_linux() places the
      // blobs and resets per the ARM64 boot protocol.
      // M72 progress line: the kernel prints its first lines in the
      // first 2M insns, then initcalls grind for ~2B insns before the
      // next burst (9044→17921 console). Without a live counter the
      // tab reads as "stuck" for minutes — so the status line shows
      // insns + MIPS + console bytes every frame (updated by irqRun's
      // updateStats below via updatePiLinuxStatus).
      mode = PI_LINUX_MODE;
      let bootInfo = null;
      if (WORKER_MODE) {
        setStatus('booting pi-linux in worker mode — loading kernel8.img…');
        await bootPiLinuxWorker();
      } else {
        bootInfo = await bootPiLinux();
      }
      // Whole-VM snapshots live on the main-thread PiEmu; the worker owns
      // its own instance, so hide that panel in worker mode.
      snapbar.hidden = WORKER_MODE;
      if (WORKER_MODE) irqRunWorker(); else irqRun(); // keep the kernel executing across frames
      // Show the progress panel only for this program; bootPiLinux /
      // updateStats already filled in the first stage from current insns.
      if (piLinuxInfo) piLinuxInfo.hidden = false;
      updatePiProgress(stats.emuMs > 0
        ? (stats.insns / stats.emuMs / 1000).toFixed(2) : '—');
      const snapSuffix = bootInfo && bootInfo.note ? ' — ' + bootInfo.note : '';
      setStatus(WORKER_MODE
        ? `booted — pi-linux on own core — real kernel8.img executing (worker mode, progress below) — UI stays responsive`
        : bootInfo && bootInfo.restored
          ? `booted — RESTORED VM (default snapshot) — not a cold boot — prompt ready ` +
            `(${compactInsns(stats.insns)} insns) — Save/Restore VM still works${snapSuffix}`
          : `booted — pi-linux on own core — real kernel8.img executing (progress below) — ` +
            `cold boot (default snapshot not used)${snapSuffix}`
      );
    } else if (sel === PI_LINUX_SMP_MODE) {
      // Worker mode owns a single PiEmu and has no PiEmu4 path: keep it
      // single-core, but say so explicitly instead of silently ignoring
      // the selector. The qemu-wasm `linux` iframe path is untouched.
      if (WORKER_MODE) {
        mode = PI_LINUX_MODE; // worker shim / stats / keys stay single-core
        setStatus('worker mode is single-core only — booting pi-linux without SMP — loading kernel8.img…');
        await bootPiLinuxWorker();
        snapbar.hidden = true; // worker owns its own PiEmu
        irqRunWorker();
        if (piLinuxInfo) piLinuxInfo.hidden = false;
        if (piCoreLineEl) piCoreLineEl.hidden = true;
        if (piSmpHintEl) piSmpHintEl.hidden = true;
        setStatus('booted — pi-linux (worker mode, SINGLE CORE; pi-linux-smp ignored) — no Save/Restore VM in worker mode');
      } else {
        mode = PI_LINUX_SMP_MODE;
        await bootPiLinuxSmp();
        // PiEmu4 has no snapshot API in this build (checked in boot): hide
        // the whole-VM panel and say why in the status line.
        snapbar.hidden = !smpSnapReady;
        irqRun(); // same batched rAF loop as pi-linux, 4096-insn chunks
        if (piLinuxInfo) piLinuxInfo.hidden = false;
        if (piCoreLineEl) piCoreLineEl.hidden = false;
        if (piSmpHintEl) piSmpHintEl.hidden = false;
        updatePiProgress(stats.emuMs > 0
          ? (stats.insns / stats.emuMs / 1000).toFixed(2) : '—');
        setStatus(`booted — pi-linux-smp — real kernel8.img on 4 pi-cpu cores ` +
          `(spin-table release, stats below)${smpSnapNote}`);
      }
    } else {
      mode = 'single';
      const name = PROGRAMS[sel] || PROGRAMS.shell;
      await bootProg(name);
      draw(runUntilIdle()); // program boots, prints its banner, parks on getc
      setStatus(`booted — running ${name} (AArch64 ELF at 0x100000) — type, or press Reboot`);
    }
    runBtn.textContent = 'Reboot';
    runBtn.disabled = false;
    term.focus();
    hint.textContent = '';
    if (lastFaultText && faultStreak > 0) draw('\n[' + lastFaultText + ']\n');
  } catch (err) {
    setStatus('ERROR: ' + (err && (err.stack || err.message || err) || err));
    console.error(err);
    runBtn.disabled = false;
  }
}

// The GPIO button is a host-side input: while held, the host drives BTN 29
// high in GPLEV, and slices are resumed so the guest's poll loop sees it.
// (During the rAF-paced chase the frame loop advances the guest itself.)
function pressGpioBtn(down) {
  if (!pi || runBtn.disabled || (mode !== GPIO_MODE && mode !== UPY_MODE)) return;
  gpioBtn = down ? 1 : 0;
  try { pi.set_button(!!down); } catch (_) {}
  gpioBtnEl.classList.toggle('held', !!down);
  if (!gpioLoopActive && mode === GPIO_MODE) draw(runUntilIdle());
}

window.addEventListener('keydown', handleKey);

// Paste goes into the GUEST, never into #term.textContent. In rAF key modes
// we preventDefault (no DOM insertion) and trickle the clipboard bytes into
// the PL011 RX FIFO at ~28 ms/byte. Ctrl/Cmd+V is still a browser shortcut
// (handleKey returns early for modifiers); the paste event itself is what we
// consume here. Non-rAF guests keep their original DOM/keyboard behaviour.
function handlePaste(e) {
  if (e.defaultPrevented || !isRafKeyMode()) return;
  const t = e.target;
  if (t && (t.tagName === 'INPUT' || t.tagName === 'TEXTAREA' || t.tagName === 'SELECT')) return;
  const text = e.clipboardData ? e.clipboardData.getData('text') : '';
  if (!text) return;
  e.preventDefault();
  if (feedInput(text, true)) {
    setStatus('pasted ' + JSON.stringify(text.replace(/\s+/g, ' ').slice(0, 40)) +
      ' into the guest (' + text.length + ' chars, paced)');
  }
}
term.addEventListener('paste', handlePaste);
document.addEventListener('paste', handlePaste);
term.addEventListener('click', () => term.focus());
document.querySelectorAll('.osk button').forEach((btn) =>
  btn.addEventListener('click', () => tapKeys(btn))
);
gpioBtnEl.addEventListener('pointerdown', () => pressGpioBtn(true));
gpioBtnEl.addEventListener('pointerup', () => pressGpioBtn(false));
gpioBtnEl.addEventListener('pointerleave', () => pressGpioBtn(false));
window.addEventListener('error', (e) => {
  setStatus('ERROR: ' + (e.message || e.type));
});

runBtn.addEventListener('click', run);

// Cold boot: bypass the precomputed default snapshot once and run the real
// kernel8.img from scratch (also available as ?coldboot=1 on page load).
// Named snapshots are untouched — this only changes the initial seed.
try {
  coldBootBtn.addEventListener('click', () => {
    if (progSel.value !== PI_LINUX_MODE) progSel.value = PI_LINUX_MODE;
    forceColdBootOnce = true;
    setStatus('cold boot requested — running the real kernel8.img from scratch…');
    run();
  });
} catch (_) {}

// M70 Copy Log: copy the whole terminal text to the clipboard (execCommand
// fallback included — the async API needs a secure context and rejects on
// plain http/file, while the fallback textarea works everywhere).
try {
  document.getElementById('copyLog').addEventListener('click', async () => {
    const text = term.textContent || '';
    if (!text) { setStatus('terminal is empty — nothing to copy'); return; }
    const done = (n) => setStatus(`copied ${n} terminal chars to clipboard`);
    try {
      await navigator.clipboard.writeText(text);
      done(text.length);
      return;
    } catch (_) {}
    try {
      const ta = document.createElement('textarea');
      ta.value = text;
      ta.setAttribute('readonly', '');
      ta.style.position = 'fixed';
      ta.style.opacity = '0';
      document.body.appendChild(ta);
      ta.select();
      document.execCommand('copy');
      document.body.removeChild(ta);
      done(text.length);
    } catch (e) { setStatus('Copy Log failed: ' + (e && e.message || e)); }
  });
} catch (_) {}

// MicroPython card buttons (visible while upython runs; see #cardbar).
// Save snapshots the live card to IndexedDB + downloads it; Load reads a
// .bin file into IndexedDB and reboots (injected before boot); Reset
// clears the saved image and reboots pristine.
try {
  document.getElementById('saveCard').addEventListener('click', async () => {
    try {
      if (!pi) { setStatus('no SD card model (run upython first)'); return; }
      const buf = pi.export_card();
      await idbCardPut(buf);
      downloadCard(buf, 'pi3-card-' + Date.now() + '.bin');
      setStatus(`saved SD card (${buf.length} bytes) — also in IndexedDB`);
    } catch (e) { setStatus('Save Card failed: ' + (e && e.message || e)); }
  });
  const cardUpload = document.getElementById('cardUpload');
  document.getElementById('loadCard').addEventListener('click', () => cardUpload.click());
  cardUpload.addEventListener('change', () => {
    const f = cardUpload.files[0]; if (!f) return;
    const reader = new FileReader();
    reader.onload = async () => {
      try {
        await idbCardPut(new Uint8Array(reader.result));
      } catch (e) { setStatus('Load Card failed: ' + (e && e.message || e)); }
      cardUpload.value = '';
      run();
    };
    reader.readAsArrayBuffer(f);
  });
  document.getElementById('resetCard').addEventListener('click', async () => {
    try { await idbCardDel(); } catch (e) { console.log('card reset failed: ' + e); }
    run();
  });
} catch (_) {}

// Whole-VM snapshots: multiple named stores in IndexedDB (globalThis.Pi3Snap).
// Restore skips the cold boot; the status line always labels it RESTORED.
// Works for pi-linux and pi-linux-smp whenever the core exports the API.
function linuxSnapReady() {
  return !!pi && (mode === PI_LINUX_MODE || mode === PI_LINUX_SMP_MODE) &&
    typeof pi.save_snapshot === 'function' &&
    typeof pi.restore_snapshot === 'function';
}
// Legacy key kept for the original Save/Restore/Forget flow (and its E2E):
// a new named save also writes this alias so old callers keep working.
function linuxSnapKey() {
  return mode === PI_LINUX_SMP_MODE ? 'pi-linux-smp-shell' : 'pi-linux-shell';
}
const snapNameEl = document.getElementById('snapName');
const snapListEl = document.getElementById('snapList');
const snapMetaEl = document.getElementById('snapMeta');
// Pi3Snap.meta(name) reads the WHOLE blob out of IndexedDB (tens of MB), so
// cache what we know from Save and enrich only the selected row lazily.
const snapMetaCache = new Map();
function defaultSnapName() {
  const d = new Date();
  const p = (n) => String(n).padStart(2, '0');
  return 'shell-' + d.getFullYear() + p(d.getMonth() + 1) + p(d.getDate()) +
    '-' + p(d.getHours()) + p(d.getMinutes()) + p(d.getSeconds());
}
function fmtSnapSize(bytes) {
  if (!Number.isFinite(bytes) || bytes <= 0) return '';
  if (bytes >= 1048576) return (bytes / 1048576).toFixed(1) + ' MB';
  if (bytes >= 1024) return (bytes / 1024).toFixed(1) + ' KB';
  return bytes + ' B';
}
function fmtSnapDate(ms) {
  if (!Number.isFinite(ms) || ms <= 0) return '';
  const d = new Date(ms);
  return d.toISOString().slice(0, 16).replace('T', ' ');
}
function snapMetaText(name, meta) {
  const bits = [name];
  if (meta && fmtSnapSize(meta.size)) bits.push(fmtSnapSize(meta.size));
  if (meta && fmtSnapDate(meta.savedAt)) bits.push(fmtSnapDate(meta.savedAt));
  return bits.join(' · ');
}
// Add size/date to ONE row when we don't have it cached. Non-blocking: the
// dropdown itself must appear immediately after Save/Delete/reload.
async function enrichSnapMeta(name) {
  if (!name || snapMetaCache.has(name)) return;
  let meta = null;
  try { meta = await globalThis.Pi3Snap.meta(name); } catch (_) {}
  if (!meta || !meta.size) return;
  snapMetaCache.set(name, meta);
  const opt = snapListEl && Array.from(snapListEl.options).find((o) => o.value === name);
  if (opt) opt.textContent = snapMetaText(name, meta);
  if (snapMetaEl && snapListEl.value === name) {
    snapMetaEl.textContent = snapListEl.options.length +
      (snapListEl.options.length === 1 ? ' snapshot' : ' snapshots') +
      ' · selected ' + snapMetaText(name, meta);
  }
}
async function refreshSnapList(selected) {
  if (!snapListEl || !globalThis.Pi3Snap) return;
  let names = [];
  try { names = await globalThis.Pi3Snap.list(); } catch (_) { names = []; }
  names = Array.isArray(names) ? names.slice() : [];
  const legacy = linuxSnapKey();
  // The legacy alias is an internal compatibility record: display it only
  // when it is the ONLY snapshot (older bundles / old saved flows).
  const shown = names.filter((n) => n !== legacy || names.filter((x) => x !== legacy).length === 0);
  snapListEl.textContent = '';
  if (!shown.length) {
    const opt = document.createElement('option');
    opt.value = '';
    opt.textContent = 'no snapshots saved';
    snapListEl.appendChild(opt);
    if (snapMetaEl) snapMetaEl.textContent = 'no snapshots saved yet — press Save VM';
    return;
  }
  for (const name of shown) {
    const opt = document.createElement('option');
    opt.value = name;
    opt.textContent = snapMetaText(name, snapMetaCache.get(name) || null);
    snapListEl.appendChild(opt);
  }
  const want = selected && shown.includes(selected) ? selected
    : (names.includes(legacy) && shown.includes(legacy) ? legacy : shown[0]);
  snapListEl.value = want;
  if (snapMetaEl) {
    snapMetaEl.textContent = shown.length + (shown.length === 1 ? ' snapshot' : ' snapshots') +
      ' · selected ' + snapMetaText(want, snapMetaCache.get(want) || null);
  }
  if (!snapMetaCache.has(want)) enrichSnapMeta(want); // fire-and-forget
}
function currentSnapName() {
  return (snapListEl && snapListEl.value) || linuxSnapKey();
}
try {
  document.getElementById('saveSnap').addEventListener('click', async () => {
    try {
      if (!linuxSnapReady()) {
        setStatus(mode === PI_LINUX_SMP_MODE
          ? 'Save VM unavailable: PiEmu4 has no snapshot export (snapshot v3 pending)'
          : 'run pi-linux first');
        return;
      }
      const name = (snapNameEl && snapNameEl.value.trim()) || defaultSnapName();
      if (snapNameEl) snapNameEl.value = name;
      const blob = pi.save_snapshot();
      const savedAt = Date.now();
      await globalThis.Pi3Snap.save(name, blob);
      snapMetaCache.set(name, { size: blob.length, savedAt });
      // Keep the original bare Save/Restore flow working too.
      await globalThis.Pi3Snap.save(linuxSnapKey(), blob);
      setStatus(`saved VM snapshot "${name}" (${fmtSnapSize(blob.length)}) — Restore VM skips the cold boot`);
      await refreshSnapList(name);
    } catch (e) { setStatus('Save VM failed: ' + (e && e.message || e)); }
  });
  document.getElementById('loadSnap').addEventListener('click', async () => {
    try {
      if (!linuxSnapReady()) {
        setStatus(mode === PI_LINUX_SMP_MODE
          ? 'Restore VM unavailable: PiEmu4 has no snapshot export (snapshot v3 pending)'
          : 'run pi-linux first');
        return;
      }
      const name = currentSnapName();
      let blob = await globalThis.Pi3Snap.load(name);
      if (!blob && name !== linuxSnapKey()) blob = await globalThis.Pi3Snap.load(linuxSnapKey());
      if (!blob) { setStatus('no VM snapshot saved yet'); return; }
      pi.restore_snapshot(blob);
      stats.insns = Number(pi.insns());
      stats.wallStart = performance.now();
      // A restored VM is already at `~ #`: show the honest final stage
      // immediately, and reseed the rate sampler so the insn jump is not
      // mistaken for a throughput spike.
      piShellReady = true;
      try { window.__pi3ShellReady = true; } catch (_) {}
      logPiShellReady(true); // labelled emulator note, not guest printk
      piRate = { insns: stats.insns, ms: performance.now(), ips: 0 };
      // A restored VM is already at `~ #`, so it can use the JIT straight
      // away (no cold-boot trajectory to protect).
      const jitOn = enablePostBootJit('restore');
      setStatus(`RESTORED VM "${name}" — cold boot skipped (not a cold boot)` +
        (jitOn ? ' — post-boot JIT active' : ''));
      updateStats();
    } catch (e) { setStatus('Restore VM failed: ' + (e && e.message || e)); }
  });
  document.getElementById('deleteSnap').addEventListener('click', async () => {
    try {
      const name = snapListEl && snapListEl.value;
      if (!name) { setStatus('no snapshot selected to delete'); return; }
      await globalThis.Pi3Snap.clear(name);
      snapMetaCache.delete(name);
      // Drop the compatibility alias with its named snapshot.
      if (name !== linuxSnapKey()) await globalThis.Pi3Snap.clear(linuxSnapKey());
      setStatus(`deleted VM snapshot "${name}"`);
      await refreshSnapList();
    } catch (e) { setStatus('Delete VM failed: ' + (e && e.message || e)); }
  });
  document.getElementById('resetSnap').addEventListener('click', async () => {
    try { await globalThis.Pi3Snap.clear(linuxSnapKey()); } catch (_) {}
    setStatus('VM snapshot forgotten');
    await refreshSnapList();
  });
} catch (_) {}
if (snapNameEl && !snapNameEl.value) snapNameEl.value = defaultSnapName();
refreshSnapList();
run();
