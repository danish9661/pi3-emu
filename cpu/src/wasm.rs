//! Browser (wasm32) binding for pi-cpu: owns one Cpu+Bus+Runner and
//! exposes the slice/input/console surface the demo page needs. The
//! execution logic lives in `runner` (shared verbatim with the native
//! differential runner), so browser behavior matches cpu-diff by
//! construction.

use wasm_bindgen::prelude::*;

use core::sync::atomic::{AtomicU32, Ordering};

use crate::runner::{Runner, BTN_BIT};
use crate::{load_elf, load_linux, Bus, Cpu, Fault};

/// M-JIT env-flag modes. 0 = auto (read the env ONCE via OnceLock), 1 = on,
/// 2 = off. M118/M120 lesson: a per-instruction getenv cost 10x the whole
/// interpreter, so every flag is either an atomic load or a one-shot env read.
/// The two wasm-bindgen setters let the browser/Node harness arm them where no
/// process environment exists.
static FBSTAT_MODE: AtomicU32 = AtomicU32::new(0);
static JIT_DIRECT_MODE: AtomicU32 = AtomicU32::new(0);

pub(crate) fn fbstat_on() -> bool {
    match FBSTAT_MODE.load(Ordering::Relaxed) {
        1 => true,
        2 => false,
        _ => {
            static ENV: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
            *ENV.get_or_init(|| std::env::var("PI3_FBSTAT").is_ok())
        }
    }
}

/// True when generated regions are entered with a wasm `call_indirect` (no JS
/// frame). `PI3_WASMJIT_JS=1` keeps the old JS `jit_call` path for A/B/safety.
pub(crate) fn jit_direct_on() -> bool {
    match JIT_DIRECT_MODE.load(Ordering::Relaxed) {
        1 => true,
        2 => false,
        _ => {
            static ENV: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
            *ENV.get_or_init(|| std::env::var("PI3_WASMJIT_JS").is_err())
        }
    }
}

#[wasm_bindgen]
pub fn pi3_set_fbstat(on: bool) {
    FBSTAT_MODE.store(if on { 1 } else { 2 }, Ordering::Relaxed);
}

#[wasm_bindgen]
pub fn pi3_set_jit_direct(on: bool) {
    JIT_DIRECT_MODE.store(if on { 1 } else { 2 }, Ordering::Relaxed);
}

/// Current instance for the generated wasm blocks' fallback imports.
/// wasm-bindgen builds are single-threaded here, so raw pointers are safe
/// as long as they are refreshed at every `run()` entry (below).
static mut CUR_CPU: *mut Cpu = core::ptr::null_mut();
static mut CUR_BUS: *mut Bus = core::ptr::null_mut();

/// Expose the module's linear memory to src/jit-glue.js so compiled
/// blocks can be sliced out of it for `new WebAssembly.Module`.
#[wasm_bindgen]
pub fn wasm_memory() -> JsValue {
    wasm_bindgen::memory()
}

/// Handle to this instance's indirect function table (the **funcref** table
/// `call_indirect` uses). wasm-bindgen resolves this intrinsic to the same
/// `WebAssembly.Table` the compiled module uses for Rust fn pointers, so a
/// generated JIT block that imports it and uses `call_indirect` reaches our
/// raw host helpers with a wasm→wasm call — no JS callback per fallback
/// instruction. See `jit_raw_indices()` for the baked table indices.
#[wasm_bindgen]
pub fn pi3_fun_table() -> JsValue {
    wasm_bindgen::function_table()
}

/// Fallback for one guest instruction that the generated block cannot
/// execute. `expect_pc` is the PC AFTER the step (our step pre-increments).
/// 0 = continue in block, 1 = leave block, 2 = hard fault (runner re-runs
/// it in the interpreter so first-fault semantics are unchanged).
#[wasm_bindgen]
#[inline(never)]
pub fn pi3_step_one(_cpu_ptr: i32, _bus_ptr: i32, expect_pc: i64) -> i32 {
    unsafe {
        if CUR_CPU.is_null() || CUR_BUS.is_null() { return 1; }
        let cpu = &mut *CUR_CPU;
        let bus = &mut *CUR_BUS;
        match cpu.step(bus) {
            Ok(()) => if cpu.pc == expect_pc as u64 { 0 } else { 1 },
            Err(Fault::DataAbort(_)) | Err(Fault::El0Trap(_)) => 1,
            Err(_) => 2,
        }
    }
}

/// NZCV bits (N=1,Z=2,C=4,V=8) read from Cpu's bool fields, for the
/// wasm JIT's native flag computations.
#[wasm_bindgen]
pub fn jit_flags(cpu_ptr: i32) -> i32 {
    unsafe {
        if cpu_ptr == 0 { return 0; }
        let c = &*(cpu_ptr as *const Cpu);
        (c.n as i32) | ((c.z as i32) << 1) | ((c.c as i32) << 2) | ((c.v as i32) << 3)
    }
}

/// Write NZCV bits back to Cpu's bool fields (same encoding as jit_flags).
#[wasm_bindgen]
pub fn jit_set_flags(cpu_ptr: i32, f: i32) {
    unsafe {
        if cpu_ptr == 0 { return; }
        let c = &mut *(cpu_ptr as *mut Cpu);
        c.n = f & 1 != 0;
        c.z = f & 2 != 0;
        c.c = f & 4 != 0;
        c.v = f & 8 != 0;
    }
}

/// RAW wasm host helpers for generated blocks. Unlike the wasm-bindgen
/// wrappers above, these are plain wasm exports (no JS shim), so a
/// generated module can reach them through the exported funcref table
/// with `call_indirect` — a wasm->wasm call, not a JS callback.
#[no_mangle]
pub extern "C" fn pi3_step_raw(cpu_ptr: i32, bus_ptr: i32, expect_pc: i64) -> i32 {
    unsafe {
        if cpu_ptr == 0 || bus_ptr == 0 { return 1; }
        let cpu = &mut *(cpu_ptr as *mut Cpu);
        let bus = &mut *(bus_ptr as *mut Bus);
        match cpu.step(bus) {
            Ok(()) => if cpu.pc == expect_pc as u64 { 0 } else { 1 },
            Err(Fault::DataAbort(_)) | Err(Fault::El0Trap(_)) => 1,
            Err(_) => 2,
        }
    }
}

#[no_mangle]
pub extern "C" fn pi3_fill_raw(bus_ptr: i32, va: i64) -> i32 {
    unsafe {
        if bus_ptr == 0 { return 0; }
        (&mut *(bus_ptr as *mut Bus)).jit_tlb_fill(va as u64)
    }
}

/// NZCV bits (N=1,Z=2,C=4,V=8), raw twin of `jit_flags`.
#[no_mangle]
pub extern "C" fn jit_flags_raw(cpu_ptr: i32) -> i32 {
    unsafe {
        if cpu_ptr == 0 { return 0; }
        let c = &*(cpu_ptr as *const Cpu);
        (c.n as i32) | ((c.z as i32) << 1) | ((c.c as i32) << 2) | ((c.v as i32) << 3)
    }
}

/// Publish NZCV bits, raw twin of `jit_set_flags`.
#[no_mangle]
pub extern "C" fn jit_set_flags_raw(cpu_ptr: i32, f: i32) {
    unsafe {
        if cpu_ptr == 0 { return; }
        let c = &mut *(cpu_ptr as *mut Cpu);
        c.n = f & 1 != 0;
        c.z = f & 2 != 0;
        c.c = f & 4 != 0;
        c.v = f & 8 != 0;
    }
}

// ------------------------------------------------------- fallback histogram
/// PI3_FBSTAT: count the guest words a generated region had to hand to the
/// interpreter. Two flat arrays (word/count) with linear probing; 4096 slots
/// is plenty for the hot fallback set. Zero cost when the flag is off: the
/// emitter omits the call entirely (W::fbstat), and this helper also checks
/// the once-read flag defensively.
const FB_SLOTS: usize = 4096;
static mut FB_WORDS: [u32; FB_SLOTS] = [0; FB_SLOTS];
static mut FB_COUNTS: [u32; FB_SLOTS] = [0; FB_SLOTS];

#[no_mangle]
pub extern "C" fn jit_fallback_raw(word: i32) {
    if !fbstat_on() { return; }
    let w = word as u32;
    let h0 = (w.wrapping_mul(0x9E37_79B9) >> 20) as usize & (FB_SLOTS - 1);
    unsafe {
        for k in 0..16 {
            let h = (h0 + k) & (FB_SLOTS - 1);
            if FB_COUNTS[h] == 0 {
                FB_WORDS[h] = w;
                FB_COUNTS[h] = 1;
                return;
            }
            if FB_WORDS[h] == w {
                FB_COUNTS[h] = FB_COUNTS[h].saturating_add(1);
                return;
            }
        }
        // Table full: keep the highest counter in this probe run.
        let mut best = h0;
        for k in 1..16 {
            let h = (h0 + k) & (FB_SLOTS - 1);
            if FB_COUNTS[h] < FB_COUNTS[best] { best = h; }
        }
        FB_WORDS[best] = w;
        FB_COUNTS[best] = 1;
    }
}

/// Top 16 (word, count) pairs, flattened as [word0, count0, word1, count1, ...].
pub(crate) fn fb_stats() -> Vec<u32> {
    let mut v: Vec<(u32, u32)> = unsafe {
        (0..FB_SLOTS)
            .filter(|&i| FB_COUNTS[i] != 0)
            .map(|i| (FB_WORDS[i], FB_COUNTS[i]))
            .collect()
    };
    v.sort_unstable_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    v.truncate(16);
    let mut out = Vec::with_capacity(v.len() * 2);
    for (w, c) in v {
        out.push(w);
        out.push(c);
    }
    out
}

/// Enter a generated region directly from Rust. On wasm32 a function pointer
/// IS a table index, so transmuting the JS-published table index into a fn
/// pointer makes the compiler emit `call_indirect` against the SAME funcref
/// table the region was installed into — no JS frame per region call.
#[no_mangle]
pub extern "C" fn jit_call_region(
    idx: i32,
    cpu: i32,
    bus: i32,
    ram: i32,
    utlb: i32,
    budget: i32,
) -> i32 {
    if idx <= 0 { return -1; }
    type RegionFn = unsafe extern "C" fn(i32, i32, i32, i32, i32) -> i32;
    let f: RegionFn = unsafe { core::mem::transmute::<u32, RegionFn>(idx as u32) };
    unsafe { f(cpu, bus, ram, utlb, budget) }
}

/// Table indices of the raw helpers (function pointers are table indices
/// on wasm32), for the JIT emitter to bake into call_indirect. Order is
/// load-bearing and matches the type indices used by `jit_wasm::assemble`:
/// [step, fill, flags, set_flags, fallback].
#[wasm_bindgen]
pub fn jit_raw_indices() -> Vec<u32> {
    vec![
        pi3_step_raw as *const () as usize as u32,
        pi3_fill_raw as *const () as usize as u32,
        jit_flags_raw as *const () as usize as u32,
        jit_set_flags_raw as *const () as usize as u32,
        jit_fallback_raw as *const () as usize as u32,
    ]
}

/// Inline uTLB refill for generated loads/stores (authoritative walker).
#[wasm_bindgen]
#[inline(never)]
pub fn pi3_tlb_fill(_bus_ptr: i32, va: i64) -> i32 {
    unsafe {
        if CUR_BUS.is_null() { return 0; }
        (&mut *CUR_BUS).jit_tlb_fill(va as u64)
    }
}

#[wasm_bindgen]
pub struct PiEmu {
    cpu: Cpu,
    bus: Bus,
    runner: Runner,
    /// Build fingerprint of the loaded kernel/DTB/initrd (0 for bare-metal
    /// guests). Stored at load time so save/restore can reject a snapshot
    /// taken from a different binary instead of resuming a mismatched VM.
    snap_fp: u64,
}

#[wasm_bindgen]
impl PiEmu {
    #[wasm_bindgen(constructor)]
    pub fn new() -> PiEmu {
        PiEmu {
            cpu: Cpu::new(0),
            bus: Bus::new(),
            runner: Runner::new(),
            snap_fp: 0,
        }
    }

    /// Load a guest ELF into RAM. Returns the entry point. Resets CPU,
    /// devices, and run state (like a fresh boot).
    pub fn load_elf(&mut self, bytes: &[u8]) -> Result<u32, JsValue> {
        // Preserve host tunables across loads (the UI sets these once).
        let vt = self.bus.vt_ips;
        self.bus = Bus::new();
        self.bus.vt_ips = vt;
        let entry = load_elf(&mut self.bus, bytes).map_err(|e| JsValue::from_str(&e))?;
        self.cpu = Cpu::new(entry);
        self.runner = Runner::new();
        self.runner.slice = 4096;
        self.snap_fp = 0; // ELF guests have no Linux image to bind to
        Ok(entry as u32)
    }

    /// M58 pi-linux track: load the REAL kernel8.img + DTB + initrd
    /// (raw blobs, NOT ELF) at the fixed M56 PAs (kernel 0x200000, DTB
    /// 0x3000000, initrd 0x4000000; RAM expands to 512M) and reset per
    /// the ARM64 boot protocol (x0=DTB PA, EL2, MMU off). The .data
    /// slicing (dtb 0:32753, kernel 32753:22505969, rest initrd — see
    /// public/linux/load.js) happens in JS; the three slices arrive
    /// here as byte arrays. Returns the kernel entry PA.
    pub fn load_linux(
        &mut self,
        kernel: &[u8],
        dtb: &[u8],
        initrd: &[u8],
    ) -> Result<u32, JsValue> {
        // Preserve host tunables across loads (the UI sets these once).
        let vt = self.bus.vt_ips;
        let quiet = self.bus.linux_quiet;
        let entry = load_linux(&mut self.bus, kernel, dtb, initrd)
            .map_err(|e| JsValue::from_str(&e))?;
        self.bus.vt_ips = vt;
        // Bind snapshots to this exact image/host rate. The UI calls
        // set_vt_ips(LINUX_IPS) BEFORE load_linux, so this is the real
        // virtual clock rate the guest will see.
        self.snap_fp = crate::snapshot::build_fingerprint(
            kernel, dtb, initrd, crate::LINUX_RAM_SIZE, vt, quiet, 1,
        );
        self.cpu = Cpu::new(entry);
        self.cpu
            .linux_reset(entry, crate::LINUX_DTB_PA, 0x1FFF_FFF0);
        self.runner = Runner::new();
        self.runner.slice = 4096;
        Ok(entry as u32)
    }

    /// Instructions per sync chunk (default 4096; the pwm guest needs
    /// 512 — its 256-deep FIFO overruns inside 4096-insn chunks).
    pub fn set_slice(&mut self, n: u32) {
        self.runner.slice = n.max(1) as u64;
    }

    /// Virtual-time rate (instructions per second) for the system timer,
    /// 0 = wall-clock legacy behavior. Mirrors `?vt=1` (262144).
    pub fn set_vt_ips(&mut self, ips: u32) {
        self.bus.vt_ips = ips as u64;
    }

    /// Browser-only: boot the real kernel with loglevel=1 (no KERN_INFO
    /// flood into #term) to cut DOM churn. Must be called before load_linux.
    pub fn set_quiet(&mut self, on: bool) {
        self.bus.linux_quiet = on;
    }

    /// Advance the wall clock by `us` microseconds (the UI calls this
    /// per slice from performance.now()). Applies only in wall-clock
    /// mode (vt_ips == 0); virtual-time mode advances per instruction
    /// instead. Drives CLO/CHI reads and the arch-timer counter.
    pub fn wall_tick(&mut self, us: u32) {
        self.bus.wall_tick(us as u64);
    }

    /// Run up to `n` more instructions. Returns instructions executed
    /// (stops early on fault; see `fault()`).
    pub fn run(&mut self, n: u32) -> u32 {
        // Refresh the raw pointers used by generated blocks' fallback
        // imports before every run (the loader may have replaced Bus/Cpu).
        unsafe {
            CUR_CPU = &mut self.cpu as *mut Cpu;
            CUR_BUS = &mut self.bus as *mut Bus;
        }
        let target = self.runner.n.saturating_add(n as u64);
        self.runner.run_to(&mut self.cpu, &mut self.bus, target) as u32
    }

    /// Whole-VM snapshot (CPU + Bus + sparse RAM + Runner). Restoring
    /// skips the billions of cold-boot guest instructions. The header
    /// carries the fingerprint of the kernel/DTB/initrd this session was
    /// loaded with, so an old/different image cannot be silently resumed.
    /// FORMAT v3: the four legacy sections keep their v2 byte layout, but
    /// VERSION is 3 and the fingerprint includes the core count (1 here),
    /// so all v2 blobs and 4-core blobs reject cleanly.
    pub fn save_snapshot(&self) -> Vec<u8> {
        crate::snapshot::save(&self.cpu, &self.bus, &self.runner, self.snap_fp)
    }

    pub fn restore_snapshot(&mut self, bytes: &[u8]) -> Result<(), JsValue> {
        crate::snapshot::restore(
            bytes, &mut self.cpu, &mut self.bus, &mut self.runner, self.snap_fp,
        ).map_err(|e| JsValue::from_str(e))
    }

    pub fn snapshot_info(&self, bytes: &[u8]) -> Option<Vec<u32>> {
        crate::snapshot::info(bytes).map(|(n, us, ram)| vec![n as u32, us as u32, ram])
    }

    /// Fingerprint of the loaded Linux image (0 for bare-metal guests).
    /// Snapshots can only be restored into a session with the same value.
    pub fn snapshot_fingerprint(&self) -> u64 {
        self.snap_fp
    }

    /// wasm JIT (experimental, off by default). `?wasmjit=0` keeps the
    /// interpreter path byte-identical to the native goldens.
    pub fn jit_enable(&mut self, on: bool) {
        self.runner.set_wasm_jit(on);
    }

    /// Browser-side arms for the flags in cpu/src/wasm.rs (the free functions
    /// are also exported for Node). jit-glue.js reads ?fbstat / ?wasmjitjs and
    /// calls these on `window.__pi3Emu`.
    pub fn set_fbstat(&self, on: bool) {
        pi3_set_fbstat(on);
    }

    pub fn set_jit_direct(&self, on: bool) {
        pi3_set_jit_direct(on);
    }

    pub fn jit_reset(&mut self) {
        self.runner.wasm_jit_reset();
    }

    /// [compiled modules, block calls, bails, insns executed by JIT]
    pub fn jit_stats(&self) -> Vec<u32> {
        let mut s = self.runner.wasm_jit_stats();
        s.extend_from_slice(&[0, 0, 0, 0][s.len().min(4)..]);
        s.truncate(4);
        s
    }

    /// PI3_FBSTAT top fallback words: flattened [word, count, ...] pairs,
    /// sorted by count (descending). Empty when the histogram is off.
    pub fn jit_fallback_stats(&self) -> Vec<u32> {
        crate::wasm::fb_stats()
    }

    /// Drain console (PL011/mini-UART TX) bytes emitted since last call.
    pub fn take_console(&mut self) -> Vec<u8> {
        core::mem::take(&mut self.bus.console)
    }

    /// Push a key byte into the PL011 RX FIFO (edge-triggered).
    pub fn push_key(&mut self, b: u8) {
        self.bus.uart0_push(b);
    }

    /// Set the GPIO button (pin 29) level.
    pub fn set_button(&mut self, on: bool) {
        if on {
            self.bus.gpio_in |= BTN_BIT;
        } else {
            self.bus.gpio_in &= !BTN_BIT;
        }
    }

    /// GPLEV0 pin levels (LED panel + button reads).
    pub fn gpio_lev(&self) -> u32 {
        self.bus.gpio_lev0()
    }

    /// Flat SD-card image for Save (sector 0 first).
    pub fn export_card(&self) -> Vec<u8> {
        self.bus.sd_export()
    }

    /// Replace the disk image (Load). Must be applied before boot
    /// (like the IndexedDB inject path).
    pub fn import_card(&mut self, bytes: &[u8]) -> bool {
        self.bus.sd_import(bytes)
    }

    /// First fault as a short string, or undefined when clean.
    pub fn fault(&self) -> Option<String> {
        self.runner.fault_string()
    }

    pub fn pc(&self) -> u32 {
        self.cpu.pc as u32
    }

    pub fn sp(&self) -> u32 {
        self.cpu.sp as u32
    }

    /// Executed instruction count (exact to 2^53).
    pub fn insns(&self) -> f64 {
        self.runner.n as f64
    }

    /// X0-X30 as unsigned decimals (status/debug only).
    pub fn regs(&self) -> Vec<String> {
        self.cpu.x.iter().map(|r| r.to_string()).collect()
    }

    /// UI-safe RAM peek (unmapped decodes as zeros; never disturbs
    /// device state).
    pub fn mem_read(&self, addr: u32, len: usize) -> Vec<u8> {
        self.bus.mem_read_bytes(addr as u64, len.min(4096))
    }

    /// Drained PWM audio samples (signed 16-bit), up to `max`.
    pub fn pwm_take(&mut self, max: usize) -> Vec<i16> {
        self.bus.pwm_take(max.min(65536))
    }

    /// Explicit-done park flag per guest (see Bus::done_flag):
    /// 0 = clock/gpio, 1 = mmu, 2 = dma, 3 = pwm, 4 = i2c, 5 = spi, 6 = sd.
    pub fn done(&self, sel: u32) -> u32 {
        self.bus.done_flag(sel)
    }

    /// Framebuffer geometry [w, h, pitch, ready] for the canvas.
    /// Pixels live in guest RAM at 0x200000 (see mem_read).
    pub fn fb_info(&self) -> Vec<u32> {
        let (w, h, p, ready) = self.bus.fb_geometry();
        vec![w, h, p, ready as u32]
    }
}

/// Quad-core SMP session (mirrors SmpRunner): partitioned cores with a
/// shared mailbox, round-robin slices. Owns the whole session so the UI
/// treats it like one emulator.
#[wasm_bindgen]
pub struct PiSmp {
    inner: crate::runner::SmpRunner,
}

#[wasm_bindgen]
impl PiSmp {
    /// Load a guest ELF into all four cores.
    #[wasm_bindgen(constructor)]
    pub fn new(bytes: &[u8]) -> Result<PiSmp, JsValue> {
        let inner =
            crate::runner::SmpRunner::new(bytes).map_err(|e| JsValue::from_str(&e))?;
        Ok(PiSmp { inner })
    }

    /// Run round-robin slices until all cores park, `max_rounds`
    /// rounds, or `budget` total insns. Returns rounds executed.
    pub fn run(&mut self, slice: u32, max_rounds: u32, budget: f64) -> u32 {
        let r0 = self.inner.rounds;
        self.inner.run(slice as u64, max_rounds as u64, budget as u64);
        (self.inner.rounds - r0) as u32
    }

    /// Drain console bytes emitted since last call (round-major order).
    pub fn take_console(&mut self) -> Vec<u8> {
        core::mem::take(&mut self.inner.console)
    }

    /// First fault as a short string, or undefined when clean.
    pub fn fault(&self) -> Option<String> {
        self.inner.fault_string()
    }

    /// [park, counter, msg0..3] state.
    pub fn state(&self) -> Vec<u32> {
        vec![
            self.inner.shared.park,
            self.inner.shared.counter,
            self.inner.shared.msg[0],
            self.inner.shared.msg[1],
            self.inner.shared.msg[2],
            self.inner.shared.msg[3],
        ]
    }

    /// Total insns across cores (exact to 2^53).
    pub fn insns(&self) -> f64 {
        self.inner.total as f64
    }
}

/// S1 opt-in quad-core Linux session. The default `PiEmu` above is
/// untouched: nothing constructs this type unless a host explicitly picks
/// it. Four Cpus share ONE Bus/RAM; core 0 boots, cores 1..3 wait for the
/// ARM spin-table word at PA 0xd8+8*c. Interpreter only — the wasm JIT's
/// fallback imports are single-core and remain reserved for `PiEmu`.
#[wasm_bindgen]
pub struct PiEmu4 {
    inner: crate::runner::Runner4,
    /// Build fingerprint (includes VERSION 3 and core count 4). Bound at
    /// load time so a v2 / single-core / different-kernel blob rejects.
    snap_fp: u64,
}

#[wasm_bindgen]
impl PiEmu4 {
    #[wasm_bindgen(constructor)]
    pub fn new() -> PiEmu4 {
        PiEmu4 { inner: crate::runner::Runner4::new(), snap_fp: 0 }
    }

    /// Load kernel8.img + DTB + initrd (byte slices of the committed .data)
    /// into the shared 512M RAM and boot the primary per ARM64 protocol.
    /// Returns the kernel entry PA.
    pub fn load_linux(
        &mut self,
        kernel: &[u8],
        dtb: &[u8],
        initrd: &[u8],
    ) -> Result<u32, JsValue> {
        let vt = self.inner.bus.vt_ips;
        let quiet = self.inner.bus.linux_quiet;
        let entry = self.inner.load_linux(kernel, dtb, initrd)
            .map_err(|e| JsValue::from_str(&e))?;
        self.snap_fp = crate::snapshot::build_fingerprint(
            kernel, dtb, initrd, crate::LINUX_RAM_SIZE, vt, quiet, 4,
        );
        Ok(entry as u32)
    }

    /// Per-core chunk size (default 4096, the pinned size).
    pub fn set_slice(&mut self, n: u32) {
        self.inner.set_slice(n.max(1) as u64);
    }

    /// Virtual-time rate (instructions per second); 0 = wall clock.
    pub fn set_vt_ips(&mut self, ips: u32) {
        self.inner.bus.vt_ips = ips as u64;
    }

    /// Browser-only quiet boot (loglevel=1); call before `load_linux`.
    pub fn set_quiet(&mut self, on: bool) {
        self.inner.bus.linux_quiet = on;
    }

    /// S3 opt-in: boot with four CPUs (drop `maxcpus=1` from the DTB
    /// bootargs). Call before `load_linux`. Off by default — the stock
    /// single-core `/pi_cpu/` path never calls this.
    pub fn set_smp_bootargs(&mut self, on: bool) {
        self.inner.set_smp_bootargs(on);
    }

    /// Run up to `n` more GLOBAL instructions (summed over all cores).
    /// Returns instructions executed; stops early on fault.
    pub fn run(&mut self, n: u32) -> u32 {
        // Generated blocks are never enabled for Runner4, but keep the raw
        // fallback pointers coherent with the primary/core-0 view.
        unsafe {
            CUR_CPU = &mut self.inner.cpus[0] as *mut Cpu;
            CUR_BUS = &mut self.inner.bus as *mut Bus;
        }
        self.inner.run(n)
    }

    /// Drain console bytes emitted by any core since the last call.
    pub fn take_console(&mut self) -> Vec<u8> {
        core::mem::take(&mut self.inner.bus.console)
    }

    /// Push a key byte into the shared PL011 RX FIFO (same path as PiEmu,
    /// so a typed command reaches whichever core owns the console).
    pub fn push_key(&mut self, b: u8) {
        self.inner.bus.uart0_push(b);
    }

    /// Advance the wall clock by `us` microseconds (virtual-time mode
    /// ignores it; mirrors PiEmu::wall_tick).
    pub fn wall_tick(&mut self, us: u32) {
        self.inner.bus.wall_tick(us as u64);
    }

    /// Global instructions executed (exact to 2^53).
    pub fn insns(&self) -> f64 {
        self.inner.n as f64
    }

    /// Primary (core 0) PC for the status line.
    pub fn pc(&self) -> u32 {
        self.inner.cpus[0].pc as u32
    }

    /// Primary (core 0) SP for diagnostics/status.
    pub fn sp(&self) -> u32 {
        self.inner.cpus[0].sp as u32
    }

    /// [started*4, mpidr*4, pc*4, n*4, fault_core+1 (0 = none)].
    /// All u32 (the wasm boundary has no u64 array ABI here).
    pub fn state(&self) -> Vec<u32> {
        self.inner.state()
    }

    /// X0-X30 of one core as unsigned decimals (snapshot diff harness).
    pub fn regs(&self, core: u32) -> Vec<String> {
        let c = (core as usize).min(3);
        self.inner.cpus[c].x.iter().map(|r| r.to_string()).collect()
    }

    /// UI-safe shared-RAM peek (same accessor as PiEmu::mem_read).
    pub fn mem_read(&self, addr: u32, len: usize) -> Vec<u8> {
        self.inner.bus.mem_read_bytes(addr as u64, len.min(4096))
    }

    /// First fault as a short string (the tagged core is in `state()`).
    pub fn fault(&self) -> Option<String> {
        self.inner.fault_string()
    }

    /// FORMAT v3 four-core snapshot: four v2-layout sections (core 0 /
    /// active-core view, ONE sparse RAM copy) plus S_CORES with all four
    /// CPUs, Runners and banked Bus state. Single-core and v2 blobs are
    /// rejected on restore.
    pub fn save_snapshot(&self) -> Vec<u8> {
        crate::snapshot::save4(&self.inner, self.snap_fp)
    }

    pub fn restore_snapshot(&mut self, bytes: &[u8]) -> Result<(), JsValue> {
        crate::snapshot::restore4(bytes, &mut self.inner, self.snap_fp)
            .map_err(|e| JsValue::from_str(e))?;
        // Refresh the raw fallback pointers (the restored Bus may have a
        // different RAM allocation than the one the loader created).
        unsafe {
            CUR_CPU = &mut self.inner.cpus[0] as *mut Cpu;
            CUR_BUS = &mut self.inner.bus as *mut Bus;
        }
        Ok(())
    }

    /// Cheap header peek; works for both single-core and four-core v3 blobs.
    pub fn snapshot_info(&self, bytes: &[u8]) -> Option<Vec<u32>> {
        crate::snapshot::info(bytes).map(|(n, us, ram)| vec![n as u32, us as u32, ram])
    }

    /// Fingerprint of the loaded Linux image (VERSION 3 + core count 4).
    pub fn snapshot_fingerprint(&self) -> u64 {
        self.snap_fp
    }
}
