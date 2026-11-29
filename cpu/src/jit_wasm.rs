//! Wasm-emitting REGION JIT for pi-cpu (browser builds only).
//!
//! A hot backward-branch target is compiled into ONE wasm function holding up
//! to 24 basic blocks / 256 guest instructions. Direct branches whose targets
//! stay in the same 4K guest page become wasm `br` instructions between the
//! blocks, so one call to the export executes many guest instructions instead
//! of returning to JS at every loop back-edge. Anything outside the emittable
//! subset calls the interpreter's `pi3_step_raw`. GPR LDR/STR and X-pair LDP/
//! STP go through the inline 128-entry uTLB (misses call `pi3_fill_raw`, the
//! authoritative walker); device / guarded / non-RAM accesses fall back.
//!
//! Export ABI (`f`):
//!   f(cpu:i32, bus:i32, ram:i32, utlb:i32, budget:i32) -> i32
//! Returns the number of guest instructions executed, or -1 on a hard fault.
//! `budget` is the remaining instruction budget for this chunk (5th param).
//! The Rust `jit_call` extern therefore takes 6 i32 args (idx + those 5).
//!
//! The byte emitter / `assemble()` technique is adapted from
//! `danish9661/sbc-emu`, `arm-a64/src/jit_wasm.rs` (BSD-3-Clause).
//!
//! HOST CALLS ARE WASM-RESIDENT: the generated module imports ONLY
//! `env.memory` and `env.table` (the core's funcref table, published by
//! `wasm_bindgen::function_table()` through `cpu/src/wasm.rs`). Each host
//! helper is reached with `call_indirect` at a table index baked in from
//! `jit_raw_indices()` — a wasm→wasm call, NOT a JS callback per fallback
//! instruction. Type indices (must match the raw helpers' signatures):
//!   1: (i32,i32,i64)->i32   pi3_step_raw(cpu,bus,expect_pc) -> status
//!      0 = continue, 1 = left block (pc set by interpreter), 2 = fault
//!   2: (i32,i64)->i32       pi3_fill_raw(bus,va)  1 = uTLB filled, 0 = not RAM
//!   3: (i32)->i32           jit_flags_raw(cpu)    NZCV (N|Z<<1|C<<2|V<<3)
//!   4: (i32,i32)->()        jit_set_flags_raw(cpu,f) publish snapshot back
#![cfg(target_arch = "wasm32")]

use wasm_bindgen::prelude::*;

use core::sync::atomic::{AtomicU32, Ordering};
use std::collections::{HashMap, HashSet};

#[wasm_bindgen(js_namespace = Pi3Jit)]
extern "C" {
    fn jit_compile(ptr: *const u8, len: usize) -> i32; // JS compiles bytes -> module index
    /// NEW ABI: budget is the 6th argument (5th for the generated `f`).
    fn jit_call(
        idx: i32,
        cpu_ptr: i32,
        bus_ptr: i32,
        ram_ptr: i32,
        utlb_ptr: i32,
        budget: i32,
    ) -> i32;
    fn jit_reset();
}

// Direct region entry: `jit_call_region` lives in `cpu/src/wasm.rs` and casts
// the JS-published table index to a fn pointer, which compiles to a wasm
// `call_indirect` on the SAME funcref table the region was installed into.
// The `jit_call` shim above is kept for the `PI3_WASMJIT_JS=1` A/B path.
extern "C" {
    fn jit_call_region(
        idx: i32,
        cpu_ptr: i32,
        bus_ptr: i32,
        ram_ptr: i32,
        utlb_ptr: i32,
        budget: i32,
    ) -> i32;
}

/// Total guest instructions in one compiled region. Bigger regions amortize
/// the single wasm-module crossing over more guest instructions (the measured
/// cost that dominates the JIT path); the runner's chunk budget still bounds
/// a call, so a region can never run past a 4096-insn sync boundary.
const MAX_INSNS: u64 = 256;
/// Guest instructions in a single basic block. Kept at 16: a body's own budget
/// guard checks `len` per block, and `discover` splits on every direct branch,
/// so long straight-line runs are already covered by the 256 total cap.
const BLOCK_MAX: usize = 16;
/// Basic blocks in a region (also the number of wasm block labels). The
/// dispatcher is a single `br_table` over these labels (one wasm dispatch,
/// no per-block compare chain); 24 keeps the emitted module small.
const MAX_BLOCKS: usize = 24;
/// Compile a pc only after this many calls.
const HITS: u32 = 32;

// Type indices for the four raw host helpers (see module docs). Table indices
// are baked in from `crate::wasm::jit_raw_indices()` by `W::new()` — no
// hardcoded table offsets here, the core's layout may move between builds.
const STEP_TY: u32 = 1;      // (i32,i32,i64)->i32
const FILL_TY: u32 = 2;      // (i32,i64)->i32
const FLAG_TY: u32 = 3;      // (i32)->i32
const SETFLAG_TY: u32 = 4;   // (i32,i32)->()
const FB_TY: u32 = 5;        // (i32)->()   jit_fallback_raw(word), PI3_FBSTAT
// Verify-only host types (declared in `assemble()`; no cost when W::verify=0).
const VSTORE_TY: u32 = 6;    // (i32,i32,i32,i64)->()  pi3_jit_verify_store
const VSNAP_TY: u32 = 7;     // (i32,i32)->()          pi3_jit_verify_snap
const HOST_VSTORE: usize = 5;
const HOST_VSNAP: usize = 6;
const HOST_VFALLBACK: usize = 7;
/// Memory/table imports do NOT occupy the function index space, so the region
/// function is function index 0 (it is the only function in the module).
const REGION_FN: u32 = 0;

// Locals: 0..4 params; then 7 x i64 (5..11) and 8 x i32 (12..19).
// wasm locals are contiguous per type group — indices MUST match that order.
const L_CPU: u32 = 0;
const L_BUS: u32 = 1;
const L_RAM: u32 = 2;
const L_UTLB: u32 = 3;
const L_BUDGET: u32 = 4; // i32 param: remaining guest instruction budget
const L_A: u32 = 5; // i64
const L_B: u32 = 6; // i64
const L_R: u32 = 7; // i64 (store scratch / result / loaded value)
const L_VA: u32 = 8; // i64
const L_TAG: u32 = 9; // i64
const L_DELTA: u32 = 10; // i64
const L_PC: u32 = 11; // i64 (reserved: kept so the i32 indices below stay stable)
const L_ST: u32 = 12; // i32 (step / fill status)
const L_CNT: u32 = 13; // i32 (executed instructions)
const L_ENT: u32 = 14; // i32 (uTLB entry address)
const L_HOST: u32 = 15; // i32 (host address in linear memory)
const L_NOCROSS: u32 = 16; // i32 (no page crossing)
/// Cached NZCV (N=1, Z=2, C=4, V=8) for native flag consumers. Always
/// refreshed from the Cpu via `jit_flags` before use — a fallback step can
/// change the flags without the emitter noticing.
const L_FLAGS: u32 = 17; // i32
/// Low 32 bits of the Bus uTLB generation at region entry / last fill. A
/// guest regime change (TLBI) bumps it; an inline access must not use a
/// stale tag/delta entry from before the change.
const L_UGEN: u32 = 18; // i32
/// Block index consumed by the `br_table` dispatcher. Set by `route()` from
/// a (compile-time known) branch target, or by `route_dynamic()` after the
/// rare interpreter-fallback status-1 case. Declared LAST in the i32 group so
/// every existing L_* index stays put.
const L_IDX: u32 = 19; // i32

// -------------------------------------------------------- region verify mode
// PI3_JIT_VERIFY: for each compiled region, replay the SAME instruction count
// on the authoritative interpreter and compare guest-visible state. The shared
// `flag()`/`flags()` name lists live in lib.rs (owned by another slice), so
// this one-shot env read is local to this file. As in wasm.rs, the mode is an
// AtomicU32: 0 = auto (env once), 1 = on, 2 = off. Browser/Node callers cannot
// set process env, so `pi3_set_jit_verify(bool)` is exported for them.
//
// OFF cost: one atomic load per JIT call, and ZERO emitted wasm instructions
// (W::verify is a compile-time switch). No journal writes, no shadow run.
static VERIFY_MODE: AtomicU32 = AtomicU32::new(0);

fn verify_on() -> bool {
    match VERIFY_MODE.load(Ordering::Relaxed) {
        1 => true,
        2 => false,
        _ => {
            static ENV: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
            *ENV.get_or_init(|| std::env::var("PI3_JIT_VERIFY").is_ok())
        }
    }
}

/// Enable/disable the region differential check at runtime (Node/browser).
#[wasm_bindgen]
pub fn pi3_set_jit_verify(on: bool) {
    VERIFY_MODE.store(if on { 1 } else { 2 }, Ordering::Relaxed);
}
/// [replays performed, regions rejected] — observable from Node/browser tests
/// so a verify run can prove it actually checked regions (not a silent no-op).
static VJ_RAN: AtomicU32 = AtomicU32::new(0);
static VJ_BAD: AtomicU32 = AtomicU32::new(0);

#[wasm_bindgen]
pub fn pi3_jit_verify_counts() -> Vec<u32> {
    vec![VJ_RAN.load(Ordering::Relaxed), VJ_BAD.load(Ordering::Relaxed)]
}

#[wasm_bindgen]
pub fn pi3_jit_verify_reset_counts() {
    VJ_RAN.store(0, Ordering::Relaxed);
    VJ_BAD.store(0, Ordering::Relaxed);
    unsafe { VJ_MSG_LEN = 0; }
}
/// Last mismatch text, readable from Node/browser (wasm `eprintln!` is not
/// delivered to every host). Also logged through eprintln! when available.
static mut VJ_MSG: [u8; 2048] = [0; 2048];
static mut VJ_MSG_LEN: usize = 0;

fn verify_log(s: &str) {
    eprintln!("{}", s);
    unsafe {
        let b = s.as_bytes();
        let n = b.len().min(VJ_MSG.len());
        VJ_MSG[..n].copy_from_slice(&b[..n]);
        VJ_MSG_LEN = n;
    }
}

#[wasm_bindgen]
pub fn pi3_jit_verify_last() -> String {
    unsafe { String::from_utf8_lossy(&VJ_MSG[..VJ_MSG_LEN]).into_owned() }
}

// Journal capacity: one record per inline JIT RAM store in a region. A region
// is at most MAX_INSNS (256) instructions, so 4096 is generous; overflow just
// stops recording (and the comparison skips those stores with a log).
const VJ_MAX: usize = 4096;
static mut VJ_PA: [u32; VJ_MAX] = [0; VJ_MAX];
static mut VJ_OLD: [u64; VJ_MAX] = [0; VJ_MAX];
static mut VJ_NEW: [u64; VJ_MAX] = [0; VJ_MAX];
static mut VJ_SIZE: [u8; VJ_MAX] = [0; VJ_MAX];
static mut VJ_N: usize = 0;
/// Any `pi3_step_raw` fallback in a region means device state may have been
/// touched; the shadow replay is skipped for that call (see verify_call).
static mut VJ_FALLBACKS: u32 = 0;
/// Post-instruction GPR/NZCV snapshots, indexed by the region instruction
/// counter (L_CNT). Lets a mismatch name the exact guest word and register.
static mut VJ_SNAP_X: [[u64; 31]; MAX_INSNS as usize] = [[0; 31]; MAX_INSNS as usize];
static mut VJ_SNAP_SP: [u64; MAX_INSNS as usize] = [0; MAX_INSNS as usize];
static mut VJ_SNAP_F: [u32; MAX_INSNS as usize] = [0; MAX_INSNS as usize];

/// Verify-mode store: journal the old bytes + the value, then perform the
/// exact little-endian RAM store the emitter would have done. Reached with
/// `call_indirect` from the generated module, ONLY when W::verify is set.
#[no_mangle]
pub extern "C" fn pi3_jit_verify_store(bus_ptr: i32, host: i32, nbytes: i32, val: i64) {
    if !verify_on() { return; }
    unsafe {
        let bus = &mut *(bus_ptr as *mut crate::Bus);
        let base = bus.mem.as_ptr() as usize;
        let ha = host as usize;
        let n = nbytes as usize;
        if ha < base || ha.wrapping_add(n) > base.wrapping_add(bus.mem.len()) { return; }
        let off = ha - base;
        if VJ_N < VJ_MAX {
            let i = VJ_N;
            let mut old = 0u64;
            for k in 0..n { old |= (bus.mem[off + k] as u64) << (8 * k); }
            VJ_PA[i] = off as u32;
            VJ_OLD[i] = old;
            VJ_NEW[i] = val as u64;
            VJ_SIZE[i] = n as u8;
            VJ_N = i + 1;
        }
        for k in 0..n { bus.mem[off + k] = ((val as u64) >> (8 * k)) as u8; }
    }
}

/// Snapshot X0-X30/SP/NZCV after one executed guest instruction.
#[no_mangle]
pub extern "C" fn pi3_jit_verify_snap(cpu_ptr: i32, idx: i32) {
    if !verify_on() || idx < 0 || idx as usize >= MAX_INSNS as usize { return; }
    unsafe {
        let c = &*(cpu_ptr as *const crate::Cpu);
        let i = idx as usize;
        VJ_SNAP_X[i] = c.x;
        VJ_SNAP_SP[i] = c.sp;
        VJ_SNAP_F[i] = (c.n as u32) | ((c.z as u32) << 1)
            | ((c.c as u32) << 2) | ((c.v as u32) << 3);
    }
}

/// Count interpreter fallbacks inside a region (signature matches FB_TY).
#[no_mangle]
pub extern "C" fn pi3_jit_verify_fallback(_word: i32) {
    if !verify_on() { return; }
    unsafe { VJ_FALLBACKS = VJ_FALLBACKS.wrapping_add(1); }
}

fn bits(x: u32, hi: u32, lo: u32) -> u32 {
    (x >> lo) & ((1u32 << (hi - lo + 1)) - 1)
}
fn bit(x: u32, b: u32) -> bool {
    (x >> b) & 1 != 0
}
fn sext(v: u64, b: u32) -> i64 {
    let sh = 64 - b;
    ((v << sh) as i64) >> sh
}

// ---------------------------------------------------------------- wasm encoding
fn uleb(out: &mut Vec<u8>, mut v: u64) {
    loop {
        let b = (v & 0x7f) as u8;
        v >>= 7;
        if v == 0 {
            out.push(b);
            break;
        }
        out.push(b | 0x80);
    }
}
fn sleb(out: &mut Vec<u8>, mut v: i64) {
    loop {
        let b = (v & 0x7f) as u8;
        v >>= 7;
        let done = (v == 0 && b & 0x40 == 0) || (v == -1 && b & 0x40 != 0);
        out.push(if done { b } else { b | 0x80 });
        if done {
            break;
        }
    }
}

/// The wasm body emitter. Register file offsets come from `offset_of!`; the
/// private n/z/c/v flags are read/written through the raw `jit_flags_raw` /
/// `jit_set_flags_raw` helpers in the core's funcref table.
struct W {
    c: Vec<u8>,
    off_x: u32,
    off_sp: u32,
    off_sp_el0: u32,
    off_cur_el: u32,
    off_pc: u32,
    /// Table indices of [step, fill, flags, set_flags, fallback,
    /// vstore, vsnap, vfallback] in the CORE's funcref table. The first five
    /// come from `jit_raw_indices()`; the verify helpers are local to this file.
    host: [u32; 8],
    /// PI3_FBSTAT: emit a histogram call in every fallback. Read ONCE at
    /// compile time from the host's one-shot flag (never per instruction).
    fbstat: bool,
    /// PI3_JIT_VERIFY: compile-time (per-region) switch. When set, every
    /// native store goes through the journaling host helper and every
    /// instruction publishes a GPR/NZCV snapshot for the shadow replay.
    /// Off => no extra wasm instructions at all in the generated module.
    verify: bool,
    /// Guest block-entry pc -> wasm block index, built at compile time. Lets
    /// `route()` turn a statically known branch/fall-through target straight
    /// into an L_IDX constant (no wasm `i64.eq` chain in the hot dispatcher).
    block_idx: HashMap<u64, usize>,
    /// Block entries in dispatcher order. Only the rare runtime pc->index
    /// scan (`route_dynamic`) walks this list.
    entries: Vec<u64>,
}

impl W {
    fn new(entries: &[u64], verify: bool) -> Self {
        let v = crate::wasm::jit_raw_indices();
        // Rust fn pointers ARE table indices on wasm32 — the same mechanism
        // wasm.rs uses for its raw helpers. These three functions live in
        // this module so no other file needs to change.
        let host = [
            v[0], v[1], v[2], v[3], v[4],
            pi3_jit_verify_store as *const () as usize as u32,
            pi3_jit_verify_snap as *const () as usize as u32,
            pi3_jit_verify_fallback as *const () as usize as u32,
        ];
        W {
            c: Vec::with_capacity(2048),
            off_x: std::mem::offset_of!(crate::Cpu, x) as u32,
            off_sp: std::mem::offset_of!(crate::Cpu, sp) as u32,
            off_sp_el0: std::mem::offset_of!(crate::Cpu, sp_el0) as u32,
            off_cur_el: std::mem::offset_of!(crate::Cpu, cur_el) as u32,
            off_pc: std::mem::offset_of!(crate::Cpu, pc) as u32,
            host,
            fbstat: crate::wasm::fbstat_on(),
            verify,
            block_idx: entries.iter().enumerate().map(|(k, &pc)| (pc, k)).collect(),
            entries: entries.to_vec(),
        }
    }
    /// Emit a `call_indirect` to a raw host helper. Arguments must already be
    /// on the stack; this pushes the (baked) table index and the instruction.
    fn call_host(&mut self, ty: u32, which: usize) {
        self.i32c(self.host[which] as i32);
        self.op(0x11); // call_indirect
        uleb(&mut self.c, ty as u64);
        self.op(0x00); // table 0 (the single imported funcref table)
    }
    fn op(&mut self, b: u8) {
        self.c.push(b);
    }
    fn i32c(&mut self, v: i32) {
        self.op(0x41);
        sleb(&mut self.c, v as i64);
    }
    fn i64c(&mut self, v: i64) {
        self.op(0x42);
        sleb(&mut self.c, v);
    }
    fn lget(&mut self, l: u32) {
        self.op(0x20);
        uleb(&mut self.c, l as u64);
    }
    fn lset(&mut self, l: u32) {
        self.op(0x21);
        uleb(&mut self.c, l as u64);
    }
    // Structured control flow. All labels are void-typed (0x40).
    fn block_op(&mut self) {
        self.op(0x02);
        self.op(0x40); // void block type (NOT uleb(0) — that is type index 0)
    }
    fn loop_op(&mut self) {
        self.op(0x03);
        self.op(0x40);
    }
    fn if_void(&mut self) {
        self.op(0x04);
        self.op(0x40);
    }
    /// `if (result i64)` — used for CSEL-family conditional selects, whose
    /// two arms each leave one i64 on the stack for `set_reg`.
    fn if_i64(&mut self) {
        self.op(0x04);
        self.op(0x7e);
    }
    fn else_(&mut self) {
        self.op(0x05);
    }
    fn end(&mut self) {
        self.op(0x0b);
    }
    fn br(&mut self, depth: u32) {
        self.op(0x0c);
        uleb(&mut self.c, depth as u64);
    }
    /// `br_table [targets] default` — one indexed dispatch instead of a
    /// linear `i64.eq`/`br_if` chain. All labels are void (0x40) blocks.
    fn br_table(&mut self, targets: &[u32], default: u32) {
        self.op(0x0e);
        uleb(&mut self.c, targets.len() as u64);
        for &d in targets {
            uleb(&mut self.c, d as u64);
        }
        uleb(&mut self.c, default as u64);
    }
    fn load64(&mut self, off: u32) {
        self.lget(L_CPU);
        self.op(0x29);
        uleb(&mut self.c, 3);
        uleb(&mut self.c, off as u64);
    }
    /// stack value -> [cpu + off]
    fn store64(&mut self, off: u32) {
        self.lset(L_R);
        self.lget(L_CPU);
        self.lget(L_R);
        self.op(0x37);
        uleb(&mut self.c, 3);
        uleb(&mut self.c, off as u64);
    }
    fn mask32(&mut self) {
        self.i64c(0xffff_ffff);
        self.op(0x83); // i64.and
    }
    /// Guest GPR read: r31 is XZR (0), never the SP bank.
    fn get_reg(&mut self, r: u32) {
        if r == 31 {
            self.i64c(0);
        } else {
            self.load64(self.off_x + 8 * r);
        }
    }
    /// Guest GPR write: W zero-extends; writes to r31 are discarded (XZR).
    fn set_reg(&mut self, r: u32, sf: bool) {
        if !sf {
            self.mask32();
        }
        if r == 31 {
            self.op(0x1a); // drop
        } else {
            self.store64(self.off_x + 8 * r);
        }
    }
    /// Rn/Rd=31 as SP: the interpreter banks SP by `cur_el` (M98).
    fn get_sp(&mut self) {
        // if cur_el == 0 -> sp_el0 else sp. This is a VALUE-producing `if`
        // (both arms leave the banked SP as i64): a void `if` with a live
        // i64 at `else`/`end` is INVALID wasm ("expected 0 elements on the
        // stack for fallthru, found 1") — V8 rejects the whole module and
        // every region containing an SP read silently bails.
        self.lget(L_CPU);
        self.op(0x2d);
        uleb(&mut self.c, 0);
        uleb(&mut self.c, self.off_cur_el as u64); // i32.load8_u
        self.op(0x45); // i32.eqz
        self.if_i64();
        self.load64(self.off_sp_el0);
        self.op(0x05);
        self.load64(self.off_sp);
        self.op(0x0b);
    }
    fn set_sp(&mut self) {
        self.lset(L_R);
        self.lget(L_CPU);
        self.op(0x2d);
        uleb(&mut self.c, 0);
        uleb(&mut self.c, self.off_cur_el as u64);
        self.op(0x45);
        self.op(0x04);
        self.op(0x40);
        self.lget(L_CPU);
        self.lget(L_R);
        self.op(0x37);
        uleb(&mut self.c, 3);
        uleb(&mut self.c, self.off_sp_el0 as u64);
        self.op(0x05);
        self.lget(L_CPU);
        self.lget(L_R);
        self.op(0x37);
        uleb(&mut self.c, 3);
        uleb(&mut self.c, self.off_sp as u64);
        self.op(0x0b);
    }
    fn set_pc(&mut self, pc: u64) {
        self.i64c(pc as i64);
        self.store64(self.off_pc);
    }
    fn bump(&mut self) {
        self.lget(L_CNT);
        self.i32c(1);
        self.op(0x6a); // i32.add
        self.lset(L_CNT);
        if self.verify {
            // Snapshot the post-instruction GPR file + NZCV into the journal
            // so a mismatch can name the exact word/register. PC is NOT part
            // of the per-step snapshot: the JIT only writes cpu.pc at region
            // exits/branches, while the interpreter pre-increments every step.
            self.lget(L_CPU);
            // L_CNT was just incremented; the instruction that produced this
            // snapshot lives at index L_CNT-1 (the shadow uses 0-based i).
            self.lget(L_CNT);
            self.i32c(1);
            self.op(0x6b); // i32.sub
            self.call_host(VSNAP_TY, HOST_VSNAP);
        }
    }
    fn ret_count(&mut self) {
        self.lget(L_CNT);
        self.op(0x0f); // return
    }
    /// Publish a guest target pc and jump back into the region dispatcher.
    /// Branch targets are statically known while emitting, so the block index
    /// is resolved HERE (host side) into an L_IDX constant — the wasm dispatch
    /// is a single `br_table`, with no per-block `i64.eq` chain. A target that
    /// leaves the region takes the rare slow path: set cpu.pc and return the
    /// current count, letting the runner interpret from there (never a
    /// wrong-state fall-through into an unrelated block).
    fn route(&mut self, target: u64, loop_depth: u32) {
        self.set_pc(target);
        match self.block_idx.get(&target) {
            Some(&k) => {
                self.i32c(k as i32);
                self.lset(L_IDX);
                self.br(loop_depth);
            }
            None => self.ret_count(),
        }
    }
    /// Re-dispatch after `pi3_step_raw` reported "left block" (status 1):
    /// cpu.pc is now a RUNTIME value, so scan the (<=24) block entries to
    /// derive L_IDX. Not a block entry -> return the count with cpu.pc already
    /// correct; the runner resumes in the interpreter. `loop_depth` is the
    /// branch depth from the caller's position to the region loop (the
    /// fallback's own `if` adds one more, done inside each comparison here).
    fn route_dynamic(&mut self, loop_depth: u32) {
        for k in 0..self.entries.len() {
            let pc = self.entries[k]; // u64 is Copy: no borrow held across mutations
            self.load64(self.off_pc);
            self.i64c(pc as i64);
            self.op(0x51); // i64.eq
            self.if_void();
            self.i32c(k as i32);
            self.lset(L_IDX);
            self.br(loop_depth + 1); // +1: inside this `if`
            self.end();
        }
        self.ret_count(); // outside the region: interpreter resumes at cpu.pc
    }
    /// One guest instruction via the interpreter. Status 0 continues in this
    /// block, 1 re-dispatches (the interpreter may have set pc to a region
    /// block), 2 returns -1 (bail).
    fn fallback(&mut self, word: u32, pc: u64, loop_depth: u32) {
        if self.verify {
            // Flag the call as "interpreter-assisted": its device side effects
            // are authoritative, so the shadow replay must be skipped for
            // this region (double-applying MMIO writes would change state).
            self.i32c(word as i32);
            self.call_host(FB_TY, HOST_VFALLBACK);
        }
        // PI3_FBSTAT: count the word that fell out of the emittable subset.
        // EMISSION is gated at compile time, so the flag-off path pays nothing
        // (no extra wasm instruction, no host call). The index is the host's
        // runtime jit_raw_indices()[4], baked into W at compile time.
        if self.fbstat {
            self.i32c(word as i32);
            self.call_host(FB_TY, 4);
        }
        self.set_pc(pc);
        self.lget(L_CPU);
        self.lget(L_BUS);
        self.i64c((pc.wrapping_add(4)) as i64);
        self.call_host(STEP_TY, 0); // pi3_step_raw via call_indirect
        self.lset(L_ST);
        self.bump(); // the interpreter executed this instruction
        // st == 2 -> return -1
        self.lget(L_ST);
        self.i32c(2);
        self.op(0x46); // i32.eq
        self.if_void();
        self.i32c(-1);
        self.op(0x0f);
        self.end();
        // st == 1 -> re-dispatch on the interpreter's new pc (runtime value)
        self.lget(L_ST);
        self.i32c(1);
        self.op(0x46);
        self.if_void();
        self.route_dynamic(loop_depth + 1); // +1: inside the `if`
        self.end();
        // st == 0 -> fall through to the next instruction in this block
    }
    /// Direct RAM access after a uTLB hit: host = ram + delta + va (i32 wrap).
    fn fast_mem(&mut self, size: u32, load: bool, rt: u32) {
        // Host Bus layout (cpu/src/lib.rs): gen @+0, then 128 tags @+8..+1032,
        // then 128 deltas @+1032..+2056. ENT points at tag[slot] (+8+8*slot),
        // so its matching delta is ENT+1024 — NOT ENT+8 (the old interleaved
        // [tag,delta] assumption read another slot's TAG as a delta).
        self.lget(L_ENT);
        self.i32c(1024);
        self.op(0x6a); // matching delta = ENT + 1024
        self.op(0x29);
        uleb(&mut self.c, 3);
        uleb(&mut self.c, 0);
        self.lset(L_DELTA);
        self.lget(L_RAM);
        self.lget(L_DELTA);
        self.lget(L_VA);
        self.op(0x7c); // i64.add: delta + va = PA
        self.op(0xa7); // i32.wrap_i64
        self.op(0x6a); // ram + PA
        self.lset(L_HOST);
        if load {
            self.lget(L_HOST);
            if size == 8 {
                self.op(0x29); // i64.load
                uleb(&mut self.c, 3);
            } else {
                self.op(0x35); // i64.load32_u (zero-extends)
                uleb(&mut self.c, 2);
            }
            uleb(&mut self.c, 0);
            // The loaded i64 stays on the stack for set_reg (W forms mask it).
            // The old code did `lset(L_R)` here, leaving nothing for mask32's
            // i64.and -> wasm validation "not enough arguments on the stack".
            self.set_reg(rt, size == 8);
        } else {
            // Value FIRST, address second in our helper ABI; the raw wasm
            // store needs the opposite stack order, so stash the value in L_R.
            self.get_reg(rt); // rt != 31 guaranteed by the caller
            if size == 4 {
                self.mask32();
            }
            self.lset(L_R);
            if self.verify {
                // Journal (PA, old bytes, value) and perform the store in the
                // host helper. Same address computation as the raw store — the
                // helper receives `L_HOST` (ram + delta + va), so a wrong
                // uTLB delta / imm scaling shows up as a RAM checksum diff.
                self.lget(L_BUS);
                self.lget(L_HOST);
                self.i32c(size as i32);
                self.lget(L_R);
                self.call_host(VSTORE_TY, HOST_VSTORE);
            } else {
                self.lget(L_HOST);
                self.lget(L_R);
                if size == 8 {
                    self.op(0x37); // i64.store
                    uleb(&mut self.c, 3);
                } else {
                    self.op(0x3e); // i64.store32 (0x3c is i64.store8!)
                    uleb(&mut self.c, 2);
                }
                uleb(&mut self.c, 0);
            }
        }
    }

    /// Load the current uTLB generation into L_UGEN (i32 low half).
    fn refresh_ugen(&mut self) {
        self.lget(L_UTLB);
        self.op(0x29); // i64.load
        uleb(&mut self.c, 3);
        uleb(&mut self.c, 0);
        self.op(0xa7); // i32.wrap_i64
        self.lset(L_UGEN);
    }
    /// Leave `gen still matches L_UGEN` on the stack, to be ANDed into a
    /// fast-path condition. A regime change takes the miss path, whose
    /// pi3_tlb_fill both re-walks and refreshes L_UGEN.
    fn ugen_ok(&mut self) {
        self.lget(L_UTLB);
        self.op(0x29); // i64.load
        uleb(&mut self.c, 3);
        uleb(&mut self.c, 0);
        self.op(0xa7); // i32.wrap_i64
        self.lget(L_UGEN);
        self.op(0x46); // i32.eq
    }

    // ------------------------------------------------------------ NZCV helpers
    /// Refresh L_FLAGS from the Cpu. Never cache across a `fallback`: an
    /// interpreted instruction may write NZCV without the emitter knowing.
    fn read_flags(&mut self) {
        self.lget(L_CPU);
        self.call_host(FLAG_TY, 2); // jit_flags_raw via call_indirect
        self.lset(L_FLAGS);
    }
    /// Publish L_FLAGS to the Cpu so fallbacks / region exit see our flags.
    fn flush_flags(&mut self) {
        self.lget(L_CPU);
        self.lget(L_FLAGS);
        self.call_host(SETFLAG_TY, 3); // jit_set_flags_raw via call_indirect
    }
    /// Push flag bit `k` as an i32 (0/1): N=0, Z=1, C=2, V=3.
    fn flag_bit(&mut self, k: i32) {
        self.lget(L_FLAGS);
        self.i32c(k);
        self.op(0x76); // i32.shr_u
        self.i32c(1);
        self.op(0x71); // i32.and
    }
    /// Leave `cond_holds(cond)` on the stack, mirroring `Cpu::cond_holds`
    /// exactly (including cond 15 behaving as AL).
    fn cond(&mut self, c: u32) {
        match c {
            0x0 => self.flag_bit(1),                             // EQ: Z
            0x1 => { self.flag_bit(1); self.op(0x45); },          // NE: !Z
            0x2 => self.flag_bit(2),                             // CS: C
            0x3 => { self.flag_bit(2); self.op(0x45); },          // CC: !C
            0x4 => self.flag_bit(0),                             // MI: N
            0x5 => { self.flag_bit(0); self.op(0x45); },          // PL: !N
            0x6 => self.flag_bit(3),                             // VS: V
            0x7 => { self.flag_bit(3); self.op(0x45); },          // VC: !V
            0x8 => {                                             // HI: C && !Z
                self.flag_bit(2);
                self.flag_bit(1); self.op(0x45);
                self.op(0x71);
            }
            0x9 => {                                             // LS: !C || Z
                self.flag_bit(2); self.op(0x45);
                self.flag_bit(1);
                self.op(0x72);
            }
            0xa => {                                             // GE: N == V
                self.flag_bit(0); self.flag_bit(3); self.op(0x46);
            }
            0xb => {                                             // LT: N != V
                self.flag_bit(0); self.flag_bit(3); self.op(0x47);
            }
            0xc => {                                             // GT: !Z && N == V
                self.flag_bit(1); self.op(0x45);
                self.flag_bit(0); self.flag_bit(3); self.op(0x46);
                self.op(0x71);
            }
            0xd => {                                             // LE: Z || N != V
                self.flag_bit(1);
                self.flag_bit(0); self.flag_bit(3); self.op(0x47);
                self.op(0x72);
            }
            _ => self.i32c(1),                                   // AL/NV
        }
    }
    /// Compute NZCV for an ADD/SUB from L_A (a), L_B (b), L_R (result), then
    /// publish it. Bit-exact with `Cpu::add_with_carry` (which SUB calls as
    /// `a + !b + 1`): C is unsigned carry-out, V is signed operand/result
    /// sign disagreement. Operands must already be masked for W forms.
    fn nzcv_addsub(&mut self, sf: bool, sub: bool) {
        let top = if sf { 63i64 } else { 31i64 };
        // W forms: the i64 add/sub can carry/borrow past bit 31. The flags
        // and the stored result must use the 32-bit truncation (e.g.
        // 0xfffff001 + 0xfff == 0x1_0000_0000 as i64, but Z=1/C=1 in W).
        if !sf {
            self.lget(L_R);
            self.mask32();
            self.lset(L_R);
        }
        // N = result MSB.
        self.lget(L_R); self.i64c(top); self.op(0x88); // shr_u
        self.i64c(1); self.op(0x83);                   // and
        // Z = (result == 0) << 1.
        self.lget(L_R); self.i64c(0); self.op(0x51);   // i64.eq -> i32
        self.op(0xad);                                 // i64.extend_i32_u
        self.i64c(1); self.op(0x86); self.op(0x84);    // shl, i64.or
        // C = (r < a) for ADD, (a >= b) for SUB, << 2.
        if sub {
            self.lget(L_A); self.lget(L_B); self.op(0x5a); // i64.ge_u
        } else {
            self.lget(L_R); self.lget(L_A); self.op(0x54); // i64.lt_u
        }
        self.op(0xad);
        self.i64c(2); self.op(0x86); self.op(0x84);
        // V = sign overlap: ADD (a^r)&(b^r), SUB (a^b)&(a^r), << 3.
        if sub {
            self.lget(L_A); self.lget(L_B); self.op(0x85); // xor
            self.lget(L_A); self.lget(L_R); self.op(0x85);
        } else {
            self.lget(L_A); self.lget(L_R); self.op(0x85);
            self.lget(L_B); self.lget(L_R); self.op(0x85);
        }
        self.op(0x83);                                 // i64.and
        self.i64c(top); self.op(0x88);
        self.i64c(1); self.op(0x83);
        self.i64c(3); self.op(0x86); self.op(0x84);
        self.op(0xa7);                                 // i32.wrap_i64
        self.lset(L_FLAGS);
        self.flush_flags();
    }

    // ------------------------------------------------------- pair-memory helpers
    /// Two 8-byte RAM accesses at L_VA and L_VA+8 (same page guaranteed by
    /// the caller's 16-byte no-cross probe). L_ENT must hold the uTLB entry.
    fn fast_pair_mem(&mut self, load: bool, rt: u32, rt2: u32) {
        self.fast_mem(8, load, rt);
        self.lget(L_VA); self.i64c(8); self.op(0x7c); // i64.add
        self.lset(L_VA);
        self.fast_mem(8, load, rt2);
    }
}

// ------------------------------------------------------- direct-branch decoding
/// Direct-branch target + whether it is conditional. Encodings below were
/// confirmed with `aarch64-none-elf-as`/`objdump` (never hand-hex):
///   b 0x14000004, bl 0x94000005 (mask 0x7c000000 == 0x14000000)
///   cbz 0xb40000c3, cbnz 0x350000e4 (mask 0x7e000000 == 0x34000000)
///   tbz 0x36380125 / 0xb6400045, tbnz 0x37600146 / 0xb7f80066
///       (mask 0x7e000000 == 0x36000000; bit number = bit31<<5 | bits 23:19;
///        op = bit24)
///   b.cond 0x54000100 / 0x540000a1 (mask 0xff000010 == 0x54000000, cond!=15)
fn direct_target(i: u32, pc: u64) -> Option<(u64, bool)> {
    if (i & 0x7c00_0000) == 0x1400_0000 {
        let off = sext((bits(i, 25, 0) as u64) << 2, 28);
        return Some((pc.wrapping_add(off as u64), false));
    }
    if (i & 0x7e00_0000) == 0x3400_0000 {
        let off = sext((bits(i, 23, 5) as u64) << 2, 21);
        return Some((pc.wrapping_add(off as u64), true));
    }
    if (i & 0x7e00_0000) == 0x3600_0000 {
        let off = sext((bits(i, 18, 5) as u64) << 2, 16);
        return Some((pc.wrapping_add(off as u64), true));
    }
    if (i & 0xff00_0010) == 0x5400_0000 && bits(i, 3, 0) != 15 {
        let off = sext((bits(i, 23, 5) as u64) << 2, 21);
        return Some((pc.wrapping_add(off as u64), true));
    }
    None
}

/// Register-indirect branches, exceptions and system instructions end a
/// region: their change of pc/EL cannot be followed by our static decoder.
/// Confirmed from assembler words: br 0xd61f00e0, blr 0xd63f0100,
/// ret 0xd65f03c0, eret 0xd69f03e0, svc/hvc/smc 0xd400000{1,2,3}.
fn stops_region(i: u32) -> bool {
    let br = i & 0xffff_fc1f;
    if matches!(br, 0xd61f_0000 | 0xd63f_0000 | 0xd65f_0000 | 0xd69f_0000 | 0xd6bf_0000) {
        return true;
    }
    let ex = i & 0xffe0_001f;
    if matches!(ex, 0xd400_0001 | 0xd400_0002 | 0xd400_0003) {
        return true;
    }
    // MRS/MSR/hints/system class; nop (0xd503201f) is emittable, keep it.
    (i & 0xff00_0000) == 0xd500_0000 && i != 0xd503_201f
}

// --------------------------------------------------------------- region model
#[derive(Clone)]
struct Block {
    pc: u64,
    /// (encoded word, guest pc of that word)
    words: Vec<(u32, u64)>,
    /// Where execution continues when the block ends without a taken branch.
    end_pc: u64,
}
struct Region {
    blocks: Vec<Block>,
}

/// Follow direct branches within the hot pc's 4K page. Branch targets and
/// conditional fall-throughs become new block entries (up to 24 blocks / 256
/// instructions total). Device windows / non-RAM / page crossings end a block.
fn discover(bus: &mut crate::Bus, entry: u64) -> Option<Region> {
    let page = entry & !0xfffu64;
    let mut blocks: Vec<Block> = Vec::new();
    let mut queue = vec![entry];
    let mut seen: HashSet<u64> = HashSet::new();
    let mut total = 0usize;
    while let Some(pc) = queue.pop() {
        if blocks.len() >= MAX_BLOCKS || total >= MAX_INSNS as usize {
            break;
        }
        if !seen.insert(pc) || (pc & !0xfffu64) != page {
            continue;
        }
        // jit_tlb_fill returns 0 for device windows / non-RAM / guarded access.
        if bus.jit_tlb_fill(pc) == 0 {
            continue;
        }
        let mut words: Vec<(u32, u64)> = Vec::new();
        let mut cur = pc;
        let mut ended_at_branch = false;
        while words.len() < BLOCK_MAX && total + words.len() < MAX_INSNS as usize {
            if (cur & !0xfffu64) != page {
                break;
            }
            let Ok(v) = bus.read(cur, 4) else { break };
            let i = v as u32;
            words.push((i, cur));
            cur = cur.wrapping_add(4);
            if let Some((target, cond)) = direct_target(i, cur.wrapping_sub(4)) {
                for t in [Some(target), if cond { Some(cur) } else { None }] {
                    if let Some(t) = t {
                        if (t & !0xfffu64) == page && !seen.contains(&t) && bus.jit_tlb_fill(t) != 0 {
                            queue.push(t);
                        }
                    }
                }
                ended_at_branch = true;
                break;
            }
            if stops_region(i) {
                break;
            }
        }
        if words.is_empty() {
            continue;
        }
        total += words.len();
        blocks.push(Block { pc, words, end_pc: cur });
        // A block ended by a system instruction / size cap still has a plain
        // fall-through successor. The old discover() only enqueued successors
        // of direct branches, so every MRS/MSR/barrier (and every BLOCK_MAX
        // boundary) chopped the region: the generated function dispatched at
        // end_pc, found no block, and returned after only a handful of guest
        // instructions. Enqueue the fall-through instead — the system insn is
        // still emitted as a one-instruction fallback (pi3_step_raw is
        // authoritative), so semantics are unchanged but the region now spans
        // the whole straight-line run up to MAX_INSNS/MAX_BLOCKS.
        if !ended_at_branch && (cur & !0xfffu64) == page && !seen.contains(&cur)
            && bus.jit_tlb_fill(cur) != 0
        {
            queue.push(cur);
        }
    }
    if blocks.is_empty() {
        None
    } else {
        if std::env::var("PI3_JITDBG").is_ok() {
            eprintln!("JITDBG region entry={:#x} blocks={} pcs={:?}", entry,
                blocks.len(), blocks.iter().map(|b| b.pc).collect::<Vec<_>>());
        }
        Some(Region { blocks })
    }
}

// ------------------------------------------------------------- instruction arms
/// Emit one guest instruction. `loop_depth` is the wasm depth from the current
/// block body to the region dispatch loop. Returns true when the instruction
/// already terminated the block (a branch was emitted).
fn emit_insn(w: &mut W, i: u32, pc: u64, loop_depth: u32) -> bool {
    let sf = bit(i, 31);
    let rd = i & 31;
    let rn = bits(i, 9, 5);
    let rm = bits(i, 20, 16);

    // b / bl — unconditional; jump straight to the region block (or out).
    if (i & 0x7c00_0000) == 0x1400_0000 {
        let target = pc.wrapping_add(sext((bits(i, 25, 0) as u64) << 2, 28) as u64);
        if bit(i, 31) {
            w.i64c((pc.wrapping_add(4)) as i64);
            w.store64(w.off_x + 8 * 30); // LR = x30
        }
        w.bump();
        w.route(target, loop_depth);
        return true;
    }
    // BR / BLR / RET — register-indirect exit from the region. Assembler
    // truth: br x8=0xd61f0100, blr x8=0xd63f0100, ret x8=0xd65f0100,
    // bare ret=0xd65f03c0 (Rn=30); `i & 0xffff_fc1f` masks Rn (bits 9:5)
    // and the unallocated bits 12:10, exactly like the interpreter's
    // `(w >> 25) & 0x7f == 0b1101011` class + bit23:21 opc. ERET (0xd69f),
    // BR-AA (0xd6bf) and SVC/HVC stay on the authoritative fallback.
    //
    // The target is a RUNTIME value, so this is always a REGION EXIT: set
    // cpu.pc from Xn (r31 reads XZR, NOT the banked SP — `r()` in lib.rs),
    // bump the count, and return. The runner resumes at cpu.pc (or chains
    // into another compiled region via has_block); there is no static
    // fall-through into an unrelated block. BLR additionally writes LR with
    // pc+4 (self.pc is already advanced when the interpreter executes it).
    let ibr = i & 0xffff_fc1f;
    if matches!(ibr, 0xd61f_0000 | 0xd63f_0000 | 0xd65f_0000) {
        if ibr == 0xd63f_0000 {
            w.i64c((pc.wrapping_add(4)) as i64);
            w.store64(w.off_x + 8 * 30); // BLR: LR = pc+4
        }
        // Snapshot AFTER the LR write (verify mode); bump is otherwise just
        // the instruction counter, so the order is semantics-neutral off.
        w.bump();
        w.get_reg(rn); // XZR for r31
        w.store64(w.off_pc);
        w.ret_count();
        return true;
    }
    // cbz / cbnz — inline predicate, conditional region jump.
    if (i & 0x7e00_0000) == 0x3400_0000 {
        let target = pc.wrapping_add(sext((bits(i, 23, 5) as u64) << 2, 21) as u64);
        w.bump();
        w.get_reg(rd);
        if !sf {
            w.mask32();
        }
        w.op(0x50); // i64.eqz -> 1 iff zero (cbz taken)
        if bit(i, 24) {
            w.op(0x45); // cbnz: taken iff != 0
        }
        w.if_void();
        w.route(target, loop_depth + 1); // +1: inside the `if`
        w.end();
        return false; // not taken: continue with pc+4 in this block
    }
    // tbz / tbnz — inline bit test. b5 = bit31, b4:0 = bits 23:19, op = bit24.
    if (i & 0x7e00_0000) == 0x3600_0000 {
        let bnum = (((bit(i, 31) as u64) << 5) | bits(i, 23, 19) as u64) as u32;
        let target = pc.wrapping_add(sext((bits(i, 18, 5) as u64) << 2, 16) as u64);
        w.bump();
        w.get_reg(rd);
        w.i64c(1i64 << bnum);
        w.op(0x83); // i64.and
        w.op(0x50); // i64.eqz -> 1 iff bit clear (tbz taken)
        if bit(i, 24) {
            w.op(0x45); // tbnz
        }
        w.if_void();
        w.route(target, loop_depth + 1);
        w.end();
        return false;
    }
    // NOP (a pure no-op; everything else in this class falls back).
    if i == 0xd503_201f {
        w.bump();
        return false;
    }
    // ADD/SUB immediate: bits[28:24]=10001 (assembler truth: adds 0xb1001c20,
    // subs 0xf1400420, cmp 0xf1001c3f). With S=1 flags are computed natively
    // and published; Rn=31 then reads XZR (CMP/CMN aliases, b_dataimm) and
    // Rd=31 discards. With S=0 Rn/Rd=31 are SP (banked by cur_el).
    if (i & 0x1f00_0000) == 0x1100_0000 {
        let sub = bit(i, 30);
        let setf = bit(i, 29);
        let imm = (bits(i, 21, 10) as u64) << if bit(i, 22) { 12 } else { 0 };
        if rn == 31 && !setf {
            w.get_sp();
        } else {
            w.get_reg(rn);
        }
        if !sf {
            w.mask32();
        }
        w.lset(L_A);
        w.i64c(imm as i64);
        if !sf {
            w.mask32();
        }
        w.lset(L_B);
        w.lget(L_A);
        w.lget(L_B);
        w.op(if sub { 0x7d } else { 0x7c }); // i64.sub / i64.add
        w.lset(L_R);
        if setf {
            w.nzcv_addsub(sf, sub);
            if rd != 31 {
                w.lget(L_R);
                w.set_reg(rd, sf);
            }
        } else {
            w.lget(L_R);
            if rd == 31 {
                if !sf {
                    w.mask32();
                }
                w.set_sp();
            } else {
                w.set_reg(rd, sf);
            }
        }
        w.bump();
        return false;
    }
    // ADD/SUB shifted register: bits[28:24]=01011, bit21=0 (assembler truth:
    // `add x0,sp,x2` is the EXTENDED form, bit21=1, and falls back here).
    // S=1 (CMP/CMN/ADDS/SUBS) is native too: `cmp w1,wzr`=0x6b1f003f,
    // `cmp x1,x2`=0xeb02003f, `cmn x1,x2`=0xab02003f, `adds x0,x1,x2`=
    // 0xab020020, `subs w0,w1,w2,asr #4`=0x6b821020 — all share this mask;
    // the S=0 forms (NEG aliases) keep their r31 carve-out below.
    // With S=1 we compute/publish NZCV natively; Rn=31 reads SP for ADD and
    // XZR for SUB (the interpreter's NEG quirk), Rd=31 discards (CMP/CMN).
    // Without S, Rn/Rd=31 keep falling back (NEG writes SP for Rd=31).
    if (i & 0x1f00_0000) == 0x0b00_0000 && !bit(i, 21) {
        let sub = bit(i, 30);
        let setf = bit(i, 29);
        let ty = bits(i, 23, 22);
        let amt = bits(i, 15, 10);
        if ty == 3 || (!sf && amt >= 32) || (!setf && (rn == 31 || rd == 31)) {
            w.fallback(i, pc, loop_depth);
            return false;
        }
        if rn == 31 && (!sub || !setf) {
            w.get_sp();
        } else {
            w.get_reg(rn);
        }
        if !sf {
            w.mask32();
        }
        w.lset(L_A);
        w.get_reg(rm);
        if !sf {
            w.mask32();
        }
        match ty {
            0 => {
                if amt != 0 {
                    w.i64c(amt as i64);
                    w.op(0x86); // i64.shl
                }
            }
            1 => {
                if amt != 0 {
                    w.i64c(amt as i64);
                    w.op(0x88); // i64.shr_u
                }
            }
            _ => {
                // ASR: for W, sign-extend from 32 bits before the arithmetic shift.
                if !sf {
                    w.i64c(32);
                    w.op(0x86);
                    w.i64c(32);
                    w.op(0x87); // i64.shr_s
                }
                if amt != 0 {
                    w.i64c(amt as i64);
                    w.op(0x87);
                }
            }
        }
        if !sf {
            w.mask32();
        }
        w.lset(L_B);
        w.lget(L_A);
        w.lget(L_B);
        w.op(if sub { 0x7d } else { 0x7c });
        w.lset(L_R);
        if setf {
            w.nzcv_addsub(sf, sub);
            if rd != 31 {
                w.lget(L_R);
                w.set_reg(rd, sf);
            }
        } else {
            w.lget(L_R);
            w.set_reg(rd, sf);
        }
        w.bump();
        return false;
    }
    // Move wide (movz/movn/movk): bits[28:23]=100101, disjoint from logical
    // immediate (100100) — verified with assembler words.
    if (i & 0x1f80_0000) == 0x1280_0000 {
        let opc = bits(i, 30, 29);
        let hw = bits(i, 22, 21);
        if opc == 1 || (!sf && hw > 1) {
            w.fallback(i, pc, loop_depth);
            return false;
        }
        let imm = (bits(i, 20, 5) as u64) << (hw * 16);
        match opc {
            0 => w.i64c(!imm as i64), // MOVN
            2 => w.i64c(imm as i64),  // MOVZ
            _ => {
                // MOVK: replace one 16-bit half of the current register.
                w.get_reg(rd);
                w.i64c(!(0xffffu64 << (hw * 16)) as i64);
                w.op(0x83); // and
                w.i64c(imm as i64);
                w.op(0x84); // or
            }
        }
        w.set_reg(rd, sf);
        w.bump();
        return false;
    }
    // ADR / ADRP: imm = sext(immhi:immlo, 21); ADRP applies <<12 AFTER the
    // sign extension (M57 lesson), then adds to the page of `pc`.
    if (i & 0x9f00_0000) == 0x1000_0000 || (i & 0x9f00_0000) == 0x9000_0000 {
        let imm = sext(((bits(i, 23, 5) << 2) | bits(i, 30, 29)) as u64, 21);
        let v = if bit(i, 31) {
            (pc & !0xfffu64).wrapping_add((imm << 12) as u64)
        } else {
            pc.wrapping_add(imm as u64)
        };
        w.i64c(v as i64);
        w.set_reg(rd, true); // ADR/ADRP always write X
        w.bump();
        return false;
    }
    // LDR/STR unsigned-offset, 32/64-bit GPR forms, through the inline uTLB.
    // Three bugs made an earlier version corrupt guest RAM (reproduced by
    // execution, pc 0x10bbb8 / x0 0x100134200 / UnmappedData(0x10013420e)
    // in firmware; all fixed and pinned by the full differential):
    //   1. uTLB layout: the host stores 128 tags then 128 deltas (gen @+0),
    //      so ENT (+8+8*slot) is a TAG and its delta is ENT+1024 — the old
    //      +8 assumed interleaved [tag,delta] entries and read another
    //      slot's tag as a delta.
    //   2. fast_mem's `size` must be a BYTE count (4/8): callers pass
    //      `1u32 << size_field`, not the encoded size field (2/3), or
    //      64-bit LDR/STR silently become 4-byte accesses.
    //   3. (LDP/STP below) imm7 is SIGNED.
    // Misses call pi3_tlb_fill (the authoritative translate_ap); guarded /
    // device / non-RAM pages are still handled by `w.fallback()`.
    if (i & 0x3b00_0000) == 0x3900_0000 && !bit(i, 26) {
        let size = bits(i, 31, 30);
        let opc = bits(i, 23, 22);
        if (size == 2 || size == 3) && (opc == 0 || opc == 1) && rn != 31 && rd != 31 {
            let nbytes = 1u64 << size;
            let off = (bits(i, 21, 10) as u64) << size;
            w.get_reg(rn);
            if off != 0 {
                w.i64c(off as i64);
                w.op(0x7c); // i64.add
            }
            w.lset(L_VA);
            // tag = (va >> 12) ^ ((va >> 55 & 1) << 56); exact compare.
            w.lget(L_VA);
            w.i64c(12);
            w.op(0x88); // i64.shr_u
            w.lset(L_TAG);
            w.lget(L_VA);
            w.i64c(55);
            w.op(0x88);
            w.i64c(1);
            w.op(0x83); // i64.and
            w.i64c(56);
            w.op(0x86); // i64.shl
            w.lget(L_TAG);
            w.op(0x85); // i64.xor
            w.lset(L_TAG);
            // ENT = utlb + 8 + 8*((va>>12) & 127): tags are a flat array.
            w.lget(L_UTLB);
            w.lget(L_TAG);
            w.op(0xa7); // i32.wrap_i64 (low 12 bits are already zero)
            w.i32c(127);
            w.op(0x71); // i32.and
            w.i32c(3);
            w.op(0x74); // i32.shl (x8)
            w.i32c(8);
            w.op(0x6a); // i32.add (tags start at +8, after the gen word)
            w.op(0x6a); // utlb + ent
            w.lset(L_ENT);
            // no page crossing: (va & 0xfff) + size - 1 <= 0xfff.
            w.lget(L_VA);
            w.i64c(0xfff);
            w.op(0x83); // i64.and
            w.i64c(nbytes as i64 - 1);
            w.op(0x7c); // i64.add
            w.i64c(0xfff);
            w.op(0x58); // i64.le_u
            w.lset(L_NOCROSS);
            // fast_ok = (tag == [ENT]) && no_cross.
            w.lget(L_ENT);
            w.op(0x29);
            uleb(&mut w.c, 3);
            uleb(&mut w.c, 0);
            w.lget(L_TAG);
            w.op(0x51); // i64.eq
            w.lget(L_NOCROSS);
            w.op(0x71); // i32.and
            w.ugen_ok();
            w.op(0x71); // i32.and (tag match && no cross && generation live)
            w.op(0x04);
            w.op(0x40);
            w.fast_mem(1u32 << size, opc == 1, rd); // byte count (4/8), not the encoded size field (2/3)
            w.bump();
            w.op(0x05);
            // miss: ask the host to fill, then retry the direct access.
            w.lget(L_BUS);
            w.lget(L_VA);
            w.call_host(FILL_TY, 1); // pi3_fill_raw via call_indirect
            w.lset(L_ST);
            w.refresh_ugen(); // pi3_tlb_fill may have published a new regime
            w.lget(L_ST);
            w.op(0x45);
            w.op(0x45); // fill result != 0
            w.lget(L_NOCROSS);
            w.op(0x71);
            w.op(0x04);
            w.op(0x40);
            w.fast_mem(1u32 << size, opc == 1, rd); // byte count (4/8), not the encoded size field (2/3)
            w.bump();
            w.op(0x05);
            w.fallback(i, pc, loop_depth);
            w.op(0x0b);
            w.op(0x0b);
            return false;
        }
    }
    // LDP/STP unsigned offset, X registers only. Assembler truth:
    //   ldp x0,x1,[x2,#16]=0xa9410440  stp x0,x1,[x2,#16]=0xa9010440
    //   W forms 0x29410440/0x29010440 (bit31=0) fall back; pre/post-index
    //   (0xa9ff/0xa8c1) and SIMD pairs are excluded by bits29:23.
    // The 16-byte access shares one uTLB page probe + one 4K no-cross guard.
    if (i & 0x3f80_0000) == 0x2900_0000 && (i & 0xc000_0000) == 0x8000_0000 {
        let load = bit(i, 22);
        // imm7 is SIGNED (scaled by 8): assembler truth
        //   ldp x2,x0,[x21,#-16] = 0xa97f02a2 (imm7=0x7e -> -16),
        //   ldp x2,x0,[x21,#16]  = 0xa94102a2 (imm7=0x02 -> +16).
        // Treating it as unsigned made the VA +1008 instead of -16.
        let off = (sext(bits(i, 21, 15) as u64, 7) as i64) << 3;
        let rt2 = bits(i, 14, 10);
        if rd != 31 && rt2 != 31 {
            // rn=31 is the BANKED SP, not XZR (interpreter `b_ldp` uses
            // `self.rsp(rn)`). This is the DOMINANT histogram case:
            // `ldp x19,x20,[sp,#16]`=0xa94153f3 and
            // `stp x19,x20,[sp,#16]`=0xa90153f3 both fell back before.
            // Pre/post-index pairs (e.g. 0xa9b47bfd) stay on the fallback:
            // no writeback exists in this unsigned-offset form, so the
            // bank read is one value with no sp->x aliasing to preserve.
            if rn == 31 {
                w.get_sp();
            } else {
                w.get_reg(rn);
            }
            if off != 0 {
                w.i64c(off as i64);
                w.op(0x7c); // i64.add
            }
            w.lset(L_VA);
            // tag = (va >> 12) ^ ((va >> 55 & 1) << 56); exact compare.
            w.lget(L_VA); w.i64c(12); w.op(0x88); w.lset(L_TAG);
            w.lget(L_VA); w.i64c(55); w.op(0x88);
            w.i64c(1); w.op(0x83); w.i64c(56); w.op(0x86);
            w.lget(L_TAG); w.op(0x85); w.lset(L_TAG);
            // ENT = utlb + 8 + 8*slot (flat tag array; matching delta at +1024).
            w.lget(L_UTLB); w.lget(L_TAG); w.op(0xa7); // i32.wrap_i64
            w.i32c(127); w.op(0x71); w.i32c(3); w.op(0x74);
            w.i32c(8); w.op(0x6a); w.op(0x6a); w.lset(L_ENT);
            // no page crossing for 16 bytes: (va & 0xfff) + 15 <= 0xfff.
            w.lget(L_VA); w.i64c(0xfff); w.op(0x83);
            w.i64c(15); w.op(0x7c); w.i64c(0xfff); w.op(0x58);
            w.lset(L_NOCROSS);
            // fast_ok = tag hit && no_cross.
            w.lget(L_ENT); w.op(0x29); uleb(&mut w.c, 3); uleb(&mut w.c, 0);
            w.lget(L_TAG); w.op(0x51); w.lget(L_NOCROSS); w.op(0x71);
            w.ugen_ok(); w.op(0x71);
            w.if_void();
            w.fast_pair_mem(load, rd, rt2);
            w.bump();
            w.else_();
            // miss: ask the host to fill, then retry the pair.
            w.lget(L_BUS); w.lget(L_VA);
            w.call_host(FILL_TY, 1); // pi3_fill_raw via call_indirect
            w.lset(L_ST);
            w.refresh_ugen(); // pi3_tlb_fill may have published a new regime
            w.lget(L_ST); w.i32c(0); w.op(0x47); // i32.ne: fill != 0
            w.lget(L_NOCROSS); w.op(0x71);
            w.if_void();
            w.fast_pair_mem(load, rd, rt2);
            w.bump();
            w.else_();
            w.fallback(i, pc, loop_depth + 2); // inside `if` inside `else`
            w.end();
            w.end();
            return false;
        }
    }
    // b.cond: native NZCV predicate (assembler truth 0x54008000/0x54008001).
    // The taken target was enqueued by discover(), so a native region jump
    // keeps the same control-flow as the old fallback path.
    if (i & 0xff00_0010) == 0x5400_0000 && bits(i, 3, 0) != 15 {
        let target = pc.wrapping_add(sext((bits(i, 23, 5) as u64) << 2, 21) as u64);
        w.bump();
        w.read_flags();
        w.cond(bits(i, 3, 0));
        w.if_void();
        w.route(target, loop_depth + 1);
        w.end();
        return false;
    }
    // CSEL/CSINC/CSINV/CSNEG (incl. CSET/CSETM aliases). Assembler truth:
    // csel 0x9a820020, csinc 0x9a820420, csinv 0xda820020,
    // csneg 0xda820420, cset 0x9a9f17e0. Mask from the interpreter
    // (0x3fe00800 == 0x1a800000); op=bit30, op2=bit10 select the arm.
    if (i & 0x3fe0_0800) == 0x1a80_0000 {
        let op = bit(i, 30);
        let op2 = bit(i, 10);
        w.read_flags();
        w.cond(bits(i, 15, 12));
        w.if_i64();
        w.get_reg(rn); // taken -> Rn (XZR when r31)
        w.else_();
        match ((op as u32) << 1) | (op2 as u32) {
            0b00 => w.get_reg(rm),                                  // CSEL
            0b01 => { w.get_reg(rm); w.i64c(1); w.op(0x7c); },      // CSINC
            0b10 => { w.get_reg(rm); w.i64c(-1); w.op(0x85); },     // CSINV (~Rm)
            _ => { w.i64c(0); w.get_reg(rm); w.op(0x7d); },         // CSNEG (-Rm)
        }
        w.end();
        w.set_reg(rd, sf); // W forms zero-extend; Rn/Rm=31 read XZR
        w.bump(); // verify snapshot must see the written register
        return false;
    }
    // CCMN/CCMP (immediate + register). Assembler truth:
    // ccmp x1,x2,#5,eq=0xfa420025, ccmp w1,#7,#3,ne=0x7a471823,
    // ccmn x1,x2,#0,eq=0xba420020, ccmn w1,#5,#2,ne=0x3a451822.
    // op=bit30 (1=CCMP/SUB); bit11 selects imm5(bits20:16) vs register.
    if (i & 0x3fe0_0000) == 0x3a40_0000 {
        let op = bit(i, 30);
        let imm_operand = bit(i, 11);
        // ARM encodes the CCMP nibble as N=bit3,Z=bit2,C=bit1,V=bit0;
        // jit_set_flags expects N=bit0,Z=bit1,C=bit2,V=bit3 — remap it.
        let arm_nzcv = bits(i, 4, 0) & 0xf;
        let nzcv = ((arm_nzcv >> 3) & 1) | (((arm_nzcv >> 2) & 1) << 1)
            | (((arm_nzcv >> 1) & 1) << 2) | ((arm_nzcv & 1) << 3);
        w.read_flags();
        w.cond(bits(i, 15, 12));
        w.if_void();
        // Condition true: compare (Rn, operand) and publish fresh NZCV.
        w.get_reg(rn); // XZR for r31 (CCMP never uses SP)
        if !sf { w.mask32(); }
        w.lset(L_A);
        if imm_operand {
            w.i64c(rm as i64);
        } else {
            w.get_reg(rm);
        }
        if !sf { w.mask32(); }
        w.lset(L_B);
        w.lget(L_A); w.lget(L_B);
        w.op(if op { 0x7d } else { 0x7c });
        w.lset(L_R);
        w.nzcv_addsub(sf, op);
        w.else_();
        // Condition false: NZCV = the encoded nzcv nibble.
        w.i32c(nzcv as i32); w.lset(L_FLAGS); w.flush_flags();
        w.end();
        w.bump(); // verify snapshot must see the published flags
        return false;
    }
    // Everything else: one interpreted instruction, then continue.
    w.fallback(i, pc, loop_depth);
    false
}

// ------------------------------------------------------------------- wasm module
/// Wrap the emitted region body in a module importing ONLY env.memory and
/// env.table. Memory/table imports do not occupy the function index space,
/// so the single region function is function index 0. Host calls are emitted
/// as `call_indirect` through the imported core funcref table (see `W`).
fn assemble(body: &[u8]) -> Vec<u8> {
    let mut m = b"\0asm\x01\0\0\0".to_vec();
    let section = |m: &mut Vec<u8>, id: u8, p: &[u8]| {
        m.push(id);
        uleb(m, p.len() as u64);
        m.extend_from_slice(p);
    };
    // Types: 0 = f(i32*5)->i32 (region), 1 = step, 2 = fill,
    // 3 = jit_flags_raw(i32)->i32, 4 = jit_set_flags_raw(i32,i32)->(),
    // 5 = jit_fallback_raw(i32)->() (PI3_FBSTAT histogram),
    // 6 = verify-store(i32,i32,i32,i64)->(), 7 = verify-snap(i32,i32)->().
    // Types 6/7 are DECLARED unconditionally but never CALLED unless the
    // region was compiled with W::verify=true — zero runtime cost when off.
    let mut t = vec![8u8, 0x60, 5, 0x7f, 0x7f, 0x7f, 0x7f, 0x7f, 1, 0x7f];
    t.extend_from_slice(&[0x60, 3, 0x7f, 0x7f, 0x7e, 1, 0x7f]);
    t.extend_from_slice(&[0x60, 2, 0x7f, 0x7e, 1, 0x7f]);
    t.extend_from_slice(&[0x60, 1, 0x7f, 1, 0x7f]);
    t.extend_from_slice(&[0x60, 2, 0x7f, 0x7f, 0]);
    t.extend_from_slice(&[0x60, 1, 0x7f, 0]);
    t.extend_from_slice(&[0x60, 4, 0x7f, 0x7f, 0x7f, 0x7e, 0]);
    t.extend_from_slice(&[0x60, 2, 0x7f, 0x7f, 0]);
    section(&mut m, 1, &t);
    // Two imports: memory and the core's funcref table. Import desc:
    //   0x01 (table kind), 0x70 (funcref/anyfunc), flags 0 (min only), min 0.
    // The actual imported table is larger; min 0 is always compatible.
    let mut imp = vec![2];
    for (name, desc) in [
        ("memory", &[0x02u8, 0x00, 0x00][..]),
        ("table", &[0x01u8, 0x70, 0x00, 0x00][..]),
    ] {
        imp.push(3);
        imp.extend_from_slice(b"env");
        imp.push(name.len() as u8);
        imp.extend_from_slice(name.as_bytes());
        imp.extend_from_slice(desc);
    }
    section(&mut m, 2, &imp);
    section(&mut m, 3, &[1, 0]); // one function of type 0 (index 0)
    section(&mut m, 7, &[1, 1, b'f', 0x00, REGION_FN as u8]); // export "f"
    // Locals 5..19 as contiguous (count,type) groups matching the L_* indices:
    // 7 i64 (L_A..L_PC) then 8 i32 (L_ST..L_IDX). L_IDX is appended last so no
    // existing index moves; getting these group counts wrong breaks validation
    // (and silently shifts every local read/write).
    let mut f = vec![2, 7, 0x7e, 8, 0x7f];
    f.extend_from_slice(body);
    f.push(0x0b);
    let mut code = vec![1];
    uleb(&mut code, f.len() as u64);
    code.extend_from_slice(&f);
    section(&mut m, 10, &code);
    m
}

/// Emit the nested-block dispatcher (sbc-emu style): an outer `$exit` block,
/// one `loop`, then one `block` per guest block (B0 outermost, B(n-1)
/// innermost). The `br_table` sits at the innermost point, so its target for
/// block k is `br (n-1-k)` (exit B(n-1)..Bk); its default is `br (n+1)`, which
/// exits `$exit` and returns the count. From body k the loop is `br k` (k
/// enclosing B blocks, then the loop label). Note `br n` would REENTER the
/// loop (loops branch to their head), which is why `$exit` is required.
fn compile(region: &Region, verify: bool) -> Option<i32> {
    let n = region.blocks.len();
    if n == 0 || n > MAX_BLOCKS {
        return None;
    }
    let entries: Vec<u64> = region.blocks.iter().map(|b| b.pc).collect();
    let mut w = W::new(&entries, verify);
    // L_CNT = 0. try_run() is keyed by the region entry and discover() seeds
    // its queue with that same pc, so block 0 IS the entry: no compare chain
    // (or cpu.pc read) is needed to pick the first block on a call.
    w.i32c(0);
    w.lset(L_CNT);
    w.i32c(0);
    w.lset(L_IDX);
    w.refresh_ugen();
    w.block_op(); // $exit: default arm of the br_table lands after this block
    w.loop_op();
    // Global budget guard (also stops a region-internal loop from running on).
    w.lget(L_CNT);
    w.lget(L_BUDGET);
    w.op(0x4f); // i32.ge_u
    w.if_void();
    w.ret_count();
    w.end();
    for _ in 0..n {
        w.block_op();
    }
    // O(1) dispatch: local.get L_IDX; br_table [n-1, ..., 0] default=n+1.
    // All L_IDX writes come from statically resolved targets or a rare
    // runtime scan, so the default is unreachable in normal execution but
    // still returns safely (cpu.pc is authoritative on every path).
    w.lget(L_IDX);
    let targets: Vec<u32> = (0..n).map(|k| (n - 1 - k) as u32).collect();
    w.br_table(&targets, (n + 1) as u32);
    // Bodies, innermost first. Each body is bounded by its own budget guard
    // using the block's instruction count, so n <= budget is guaranteed even
    // though budget is checked only once per block.
    for k in (0..n).rev() {
        w.end(); // close B_k; body k follows, inside B_{k-1}..B0 / loop / $exit
        let b = &region.blocks[k];
        w.lget(L_CNT);
        w.i32c(b.words.len() as i32);
        w.op(0x6a); // i32.add: projected count after this block
        w.lget(L_BUDGET);
        w.op(0x4b); // i32.gt_u
        w.if_void();
        w.ret_count();
        w.end();
        let mut terminated = false;
        for &(word, pc) in &b.words {
            if emit_insn(&mut w, word, pc, k as u32) {
                terminated = true;
                break;
            }
        }
        if !terminated {
            // Fall-through: end_pc is compile-time known. Route to its block
            // index (or exit with cpu.pc set) exactly like a taken branch.
            w.route(b.end_pc, k as u32);
        }
    }
    w.end(); // loop
    w.ret_count(); // loop fall-through (unreachable, keeps the wasm types valid)
    w.end(); // $exit: br_table default lands here
    w.ret_count(); // unknown/stale index: return count, interpreter resumes
    let module = assemble(&w.c);
    let idx = jit_compile(module.as_ptr(), module.len());
    if idx < 0 {
        None
    } else {
        Some(idx)
    }
}

/// Cache of compiled wasm region indices, keyed by guest pc (region entry).
pub struct JitWasm {
    cache: HashMap<u64, i32>,
    /// Compile-time word/pc list of each region, in dispatch order. Used only
    /// by PI3_JIT_VERIFY to name the exact guest instruction on a mismatch.
    words: HashMap<u64, Vec<(u32, u64)>>,
    /// Regions compiled WHILE verify was on (their wasm emits the journal
    /// helper calls). A region compiled before the flag was enabled must NOT
    /// be replayed — its snapshots/journal would be empty and look mismatched.
    verify_regions: HashSet<u64>,
    hits: HashMap<u64, u32>,
    failed: HashSet<u64>,
    compiled: u32,
    calls: u32,
    bails: u32,
    insns_low: u32,
    /// Regions that failed verification (mismatches), for the stats/log.
    verify_bad: u32,
    verify_ran: u32,
}

impl JitWasm {
    pub fn new() -> Self {
        JitWasm {
            cache: HashMap::new(),
            words: HashMap::new(),
            verify_regions: HashSet::new(),
            hits: HashMap::new(),
            failed: HashSet::new(),
            compiled: 0,
            calls: 0,
            bails: 0,
            insns_low: 0,
            verify_bad: 0,
            verify_ran: 0,
        }
    }
    pub fn reset(&mut self) {
        jit_reset();
        self.cache.clear();
        self.words.clear();
        self.verify_regions.clear();
        self.hits.clear();
        self.failed.clear();
        self.compiled = 0;
        self.calls = 0;
        self.bails = 0;
        self.insns_low = 0;
        self.verify_bad = 0;
        self.verify_ran = 0;
    }
    /// [compiled regions, calls, bails, low-32 of guest instructions executed].
    /// Average guest instructions per call = stats()[3] / stats()[1].
    pub fn stats(&self) -> Vec<u32> {
        vec![self.compiled, self.calls, self.bails, self.insns_low]
    }
    /// [verify replays, mismatching regions] — zero when the flag is off.
    pub fn verify_stats(&self) -> Vec<u32> {
        vec![self.verify_ran, self.verify_bad]
    }

    /// True iff `pc` is the entry of an already-compiled region. The host
    /// runner uses this to chain directly from one region into the next
    /// without paying for a `pi3_step_one` dispatch — but only for regions
    /// that exist, so an unseen pc still accumulates hits in `try_run`.
    pub fn has_block(&self, pc: u64) -> bool {
        self.cache.contains_key(&pc)
    }

    /// Shadow-replay one region call against the authoritative interpreter.
    ///
    /// Times: the JIT has ALREADY run (its result is in `cpu`/`bus`). We journal
    /// its inline stores + per-instruction GPR/NZCV snapshots, roll the RAM and
    /// CPU back to the entry state, run the SAME instruction count with
    /// `pi3_step_raw` (with JIT stores disabled — the interpreter is the only
    /// writer during replay), compare register/RAM state, then RESTORE the
    /// JIT's result byte-for-byte. Guest state is therefore never changed by
    /// verification. Regions using an interpreter fallback are skipped: their
    /// MMIO side effects would be applied twice by the replay.
    ///
    /// Returns true on a mismatch (caller disables that region).
    fn verify_call(
        &mut self,
        bus: &mut crate::Bus,
        cpu: &mut crate::Cpu,
        pre_cpu: &crate::Cpu,
        pc: u64,
        r: u64,
    ) -> bool {
        if r == 0 || r > MAX_INSNS {
            return false;
        }
        unsafe {
            let n = VJ_N;
            if VJ_FALLBACKS != 0 {
                // Device-visible fallback: never replay it (double MMIO writes).
                eprintln!("PI3_JIT_VERIFY SKIP region=0x{:x} fallbacks={}", pc, VJ_FALLBACKS);
                return false;
            }
            VJ_RAN.fetch_add(1, Ordering::Relaxed);
            let post_cpu: crate::Cpu = core::ptr::read(cpu);
            // JIT snapshots live in statics: copy them out before the replay
            // overwrites the same slots with interpreter values.
            let mut jsnap_x = [[0u64; 31]; MAX_INSNS as usize];
            let mut jsnap_sp = [0u64; MAX_INSNS as usize];
            let mut jsnap_f = [0u32; MAX_INSNS as usize];
            for i in 0..r as usize {
                jsnap_x[i] = VJ_SNAP_X[i];
                jsnap_sp[i] = VJ_SNAP_SP[i];
                jsnap_f[i] = VJ_SNAP_F[i];
            }
            // Capture the JIT's FINAL bytes at every store address, then roll
            // RAM back to the pre-region value (reverse order handles overlaps).
            let mut pa = [0u32; VJ_MAX];
            let mut old = [0u64; VJ_MAX];
            let mut post = [0u64; VJ_MAX];
            let mut sz = [0u8; VJ_MAX];
            for i in 0..n {
                pa[i] = VJ_PA[i];
                old[i] = VJ_OLD[i];
                sz[i] = VJ_SIZE[i];
                let mut v = 0u64;
                for k in 0..sz[i] as usize {
                    v |= (bus.mem[pa[i] as usize + k] as u64) << (8 * k);
                }
                post[i] = v;
            }
            for i in (0..n).rev() {
                for k in 0..sz[i] as usize {
                    bus.mem[pa[i] as usize + k] = (old[i] >> (8 * k)) as u8;
                }
            }
            // Translation + diagnostic state the interpreter may touch.
            let tt = bus.tlb_tag; let tg = bus.tlb_tgen; let tp = bus.tlb_pa;
            let ta = bus.tlb_ap; let tgen = bus.tlb_gen;
            let jg = bus.jit_utlb[0].gen; let jt = bus.jit_utlb[0].tag;
            let jd = bus.jit_utlb[0].delta;
            let cel = bus.cpu_el; let celb = bus.cpu_el_bank;
            let cpcp = bus.cpu_pc; let exn = bus.exc_n;

            // Cpu has no Copy impl, but it is plain data with no Drop:
            // bitwise copy from the entry snapshot (never run a destructor).
            core::ptr::copy_nonoverlapping(pre_cpu, cpu, 1);
            let cpu_ptr = cpu as *mut crate::Cpu as i32;
            let bus_ptr = bus as *mut crate::Bus as i32;
            let mut ran = 0usize;
            let mut shadow_fault = false;
            while ran < r as usize {
                let p = cpu.pc;
                let st = crate::wasm::pi3_step_raw(cpu_ptr, bus_ptr, p.wrapping_add(4) as i64);
                pi3_jit_verify_snap(cpu_ptr, ran as i32);
                ran += 1;
                if st == 2 { shadow_fault = true; break; } // hard fault
            }

            // ---- expected (interpreter) vs got (JIT) -------------------------
            let mut bad: Option<String> = None;
            for i in 0..ran {
                if bad.is_some() { break; }
                for reg in 0..31 {
                    if VJ_SNAP_X[i][reg] != jsnap_x[i][reg] {
                        bad = Some(format!("insn {} reg x{} expected={:#x} got={:#x}",
                            i, reg, VJ_SNAP_X[i][reg], jsnap_x[i][reg]));
                        break;
                    }
                }
                if bad.is_none() && VJ_SNAP_SP[i] != jsnap_sp[i] {
                    bad = Some(format!("insn {} sp expected={:#x} got={:#x}",
                        i, VJ_SNAP_SP[i], jsnap_sp[i]));
                }
                if bad.is_none() && VJ_SNAP_F[i] != jsnap_f[i] {
                    bad = Some(format!("insn {} nzcv expected={:#x} got={:#x}",
                        i, VJ_SNAP_F[i], jsnap_f[i]));
                }
            }
            if bad.is_none() && (shadow_fault || ran != r as usize) {
                bad = Some(format!("interpreter faulted/stopped after {} of {} insns", ran, r));
            }
            if bad.is_none() && cpu.pc != post_cpu.pc {
                bad = Some(format!("pc expected={:#x} got={:#x}", cpu.pc, post_cpu.pc));
            }
            // RAM-write checksum: compare the FINAL bytes at every address the
            // JIT stored to. A wrong store address shows up here (the replay
            // leaves the JIT's address untouched), as does a wrong value/width.
            if bad.is_none() {
                for i in 0..n {
                    let mut v = 0u64;
                    for k in 0..sz[i] as usize {
                        v |= (bus.mem[pa[i] as usize + k] as u64) << (8 * k);
                    }
                    if v != post[i] {
                        bad = Some(format!("ram pa={:#x} n={} expected={:#x} got={:#x}",
                            pa[i], sz[i], v, post[i]));
                        break;
                    }
                }
            }

            // ---- restore the authoritative (JIT) result exactly -------------
            bus.tlb_tag = tt; bus.tlb_tgen = tg; bus.tlb_pa = tp;
            bus.tlb_ap = ta; bus.tlb_gen = tgen;
            bus.jit_utlb[0].gen = jg; bus.jit_utlb[0].tag = jt; bus.jit_utlb[0].delta = jd;
            bus.cpu_el = cel; bus.cpu_el_bank = celb; bus.cpu_pc = cpcp; bus.exc_n = exn;
            for i in 0..n {
                for k in 0..sz[i] as usize {
                    bus.mem[pa[i] as usize + k] = (post[i] >> (8 * k)) as u8;
                }
            }
            core::ptr::write(cpu, post_cpu);
            VJ_N = 0;
            VJ_FALLBACKS = 0;

            if let Some(msg) = bad {
                let (word, wpc) = self.words.get(&pc)
                    .and_then(|v| v.get((ran.saturating_sub(1)).min(v.len().saturating_sub(1))))
                    .copied()
                    .unwrap_or((0, pc));
                verify_log(&format!(
                    "PI3_JIT_VERIFY MISMATCH region=0x{:x} word=0x{:08x} pc=0x{:x} insns={} stores={}: {}",
                    pc, word, wpc, r, n, msg));
                VJ_BAD.fetch_add(1, Ordering::Relaxed);
                self.verify_bad += 1;
                self.failed.insert(pc);
                self.cache.remove(&pc);
                true
            } else {
                false
            }
        }
    }

    /// Try to run a compiled region at `pc`. Returns guest instructions
    /// executed on success; `None` means the interpreter must handle the insn.
    pub fn try_run(
        &mut self,
        bus: &mut crate::Bus,
        cpu: &mut crate::Cpu,
        pc: u64,
        budget: u64,
    ) -> Option<u64> {
        if budget < MAX_INSNS || !bus.jit_fast_ok() || self.failed.contains(&pc) {
            return None;
        }
        let verify = verify_on();
        let idx = match self.cache.get(&pc) {
            Some(&idx) => idx,
            None => {
                let h = self.hits.entry(pc).or_insert(0);
                *h = h.saturating_add(1);
                if *h < HITS {
                    return None;
                }
                match discover(bus, pc) {
                    Some(reg) => {
                        let words: Vec<(u32, u64)> = reg.blocks.iter()
                            .flat_map(|b| b.words.iter().copied()).collect();
                        match compile(&reg, verify) {
                            Some(idx) => {
                                self.words.insert(pc, words);
                                if verify { self.verify_regions.insert(pc); }
                                self.cache.insert(pc, idx);
                                self.compiled += 1;
                                idx
                            }
                            None => {
                                self.failed.insert(pc);
                                self.bails += 1;
                                return None;
                            }
                        }
                    }
                    None => {
                        self.failed.insert(pc);
                        self.bails += 1;
                        return None;
                    }
                }
            }
        };
        // Snapshot the entry CPU and clear the journal only for regions that
        // were compiled WITH instrumentation while the flag is still on.
        let do_verify = verify && self.verify_regions.contains(&pc);
        let pre_cpu = if do_verify {
            unsafe {
                VJ_N = 0;
                VJ_FALLBACKS = 0;
                Some(core::ptr::read(cpu))
            }
        } else { None };
        // Caller-added Bus hooks; compute the i32 addresses before the raw casts.
        let ram = bus.jit_ram_ptr() as i32;
        let utlb = bus.jit_utlb_ptr() as i32;
        // NEW ABI: the 5th `jit_call` arg is the remaining instruction budget.
        // The generated function checks it once per block, so it can never
        // execute more than `budget` instructions (runner rejects n > left).
        let budget_i32 = budget.min(i32::MAX as u64) as i32;
        let cpu_ptr = cpu as *mut crate::Cpu as i32;
        let bus_ptr = bus as *mut crate::Bus as i32;
        // Direct wasm->wasm call_indirect into the core's funcref table (no JS
        // frame) by default. `PI3_WASMJIT_JS=1` keeps the old JS shim for A/B.
        let r = if crate::wasm::jit_direct_on() {
            unsafe { jit_call_region(idx, cpu_ptr, bus_ptr, ram, utlb, budget_i32) }
        } else {
            jit_call(idx, cpu_ptr, bus_ptr, ram, utlb, budget_i32)
        };
        if r < 0 || (r as u64) > budget {
            self.bails += 1;
            return None;
        }
        if do_verify {
            self.verify_ran += 1;
            self.verify_call(bus, cpu, pre_cpu.as_ref().unwrap(), pc, r as u64);
        }
        self.calls += 1;
        self.insns_low = self.insns_low.wrapping_add(r as u32);
        Some(r as u64)
    }
}
