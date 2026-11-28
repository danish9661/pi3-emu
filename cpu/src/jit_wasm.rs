//! Wasm-emitting REGION JIT for pi-cpu (browser builds only).
//!
//! A hot backward-branch target is compiled into ONE wasm function holding up
//! to 8 basic blocks / 64 guest instructions. Direct branches whose targets
//! stay in the same 4K guest page become wasm `br` instructions between the
//! blocks, so one call to the export executes many guest instructions instead
//! of returning to JS at every loop back-edge. Anything outside the emittable
//! integer subset calls `env.pi3_step_one`; a TLB miss calls
//! `env.pi3_tlb_fill` and retries the direct RAM access.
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
//! Imported helpers (supplied by `src/jit-glue.js` from `globalThis`):
//!   pi3_step_one(cpu:i32, bus:i32, expect_pc:i64) -> i32
//!       0 = continue, 1 = left block (pc set by interpreter), 2 = fault
//!   pi3_tlb_fill(bus:i32, va:i64) -> i32   1 = uTLB filled, 0 = not RAM
#![cfg(target_arch = "wasm32")]

use wasm_bindgen::prelude::*;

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

/// Total guest instructions in one compiled region.
const MAX_INSNS: u64 = 64;
/// Guest instructions in a single basic block.
const BLOCK_MAX: usize = 16;
/// Basic blocks in a region (also the number of wasm block labels).
const MAX_BLOCKS: usize = 8;
/// Compile a pc only after this many calls.
const HITS: u32 = 32;

// Import function indices (memory imports do not occupy the function index space).
const STEP_FN: u32 = 0;
const FILL_FN: u32 = 1;

// Locals: 0..4 params; then 7 x i64 (5..11) and 5 x i32 (12..16).
// wasm locals are contiguous per type group — indices MUST match that order.
const L_CPU: u32 = 0;
const L_BUS: u32 = 1;
const L_RAM: u32 = 2;
const L_UTLB: u32 = 3;
const L_BUDGET: u32 = 4; // i32 param: remaining guest instruction budget
const L_A: u32 = 5; // i64
const L_B: u32 = 6; // i64
const L_R: u32 = 7; // i64 (store scratch / loaded value)
const L_VA: u32 = 8; // i64
const L_TAG: u32 = 9; // i64
const L_DELTA: u32 = 10; // i64
const L_PC: u32 = 11; // i64 (current guest pc for region dispatch)
const L_ST: u32 = 12; // i32 (step / fill status)
const L_CNT: u32 = 13; // i32 (executed instructions)
const L_ENT: u32 = 14; // i32 (uTLB entry address)
const L_HOST: u32 = 15; // i32 (host address in linear memory)
const L_NOCROSS: u32 = 16; // i32 (no page crossing)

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
/// private n/z/c/v flags are never touched — flag-reading instructions go
/// through `pi3_step_one` instead.
struct W {
    c: Vec<u8>,
    off_x: u32,
    off_sp: u32,
    off_sp_el0: u32,
    off_cur_el: u32,
    off_pc: u32,
}

impl W {
    fn new() -> Self {
        W {
            c: Vec::with_capacity(2048),
            off_x: std::mem::offset_of!(crate::Cpu, x) as u32,
            off_sp: std::mem::offset_of!(crate::Cpu, sp) as u32,
            off_sp_el0: std::mem::offset_of!(crate::Cpu, sp_el0) as u32,
            off_cur_el: std::mem::offset_of!(crate::Cpu, cur_el) as u32,
            off_pc: std::mem::offset_of!(crate::Cpu, pc) as u32,
        }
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
    fn end(&mut self) {
        self.op(0x0b);
    }
    fn br(&mut self, depth: u32) {
        self.op(0x0c);
        uleb(&mut self.c, depth as u64);
    }
    fn br_if(&mut self, depth: u32) {
        self.op(0x0d);
        uleb(&mut self.c, depth as u64);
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
        // if cur_el == 0 -> sp_el0 else sp
        self.lget(L_CPU);
        self.op(0x2d);
        uleb(&mut self.c, 0);
        uleb(&mut self.c, self.off_cur_el as u64); // i32.load8_u
        self.op(0x45); // i32.eqz
        self.op(0x04);
        self.op(0x40);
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
    }
    fn ret_count(&mut self) {
        self.lget(L_CNT);
        self.op(0x0f); // return
    }
    /// Publish a guest target pc and re-enter the region dispatcher. If the
    /// target is not in the region, the dispatcher's default arm returns the
    /// executed count with cpu.pc already set — the interpreter resumes there.
    fn route(&mut self, target: u64, loop_depth: u32) {
        self.set_pc(target);
        self.i64c(target as i64);
        self.lset(L_PC);
        self.br(loop_depth);
    }
    /// One guest instruction via the interpreter. Status 0 continues in this
    /// block, 1 re-dispatches (the interpreter may have set pc to a region
    /// block), 2 returns -1 (bail).
    fn fallback(&mut self, pc: u64, loop_depth: u32) {
        self.set_pc(pc);
        self.lget(L_CPU);
        self.lget(L_BUS);
        self.i64c((pc.wrapping_add(4)) as i64);
        self.op(0x10);
        uleb(&mut self.c, STEP_FN as u64); // call pi3_step_one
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
        // st == 1 -> re-dispatch on the interpreter's new pc
        self.lget(L_ST);
        self.i32c(1);
        self.op(0x46);
        self.if_void();
        self.load64(self.off_pc);
        self.lset(L_PC);
        self.br(loop_depth + 1); // +1: inside the `if`
        self.end();
        // st == 0 -> fall through to the next instruction in this block
    }
    /// Direct RAM access after a uTLB hit: host = ram + delta + va (i32 wrap).
    fn fast_mem(&mut self, size: u32, load: bool, rt: u32) {
        self.lget(L_ENT);
        self.i32c(8);
        self.op(0x6a); // entry delta at +16+16*i = ENT+8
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
            self.lget(L_HOST);
            self.get_reg(rt); // rt != 31 guaranteed by the caller
            if size == 4 {
                self.mask32();
            }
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
/// conditional fall-throughs become new block entries (up to 8 blocks / 64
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
    // ADD/SUB immediate: bits[28:24]=10001 (mask verified). S=1 (flags) falls
    // back. Rn/Rd=31 are SP (the interpreter uses rsp/wsp, banked by cur_el).
    if (i & 0x1f00_0000) == 0x1100_0000 && !bit(i, 29) {
        let sub = bit(i, 30);
        let imm = (bits(i, 21, 10) as u64) << if bit(i, 22) { 12 } else { 0 };
        if rn == 31 {
            w.get_sp();
        } else {
            w.get_reg(rn);
        }
        if !sf {
            w.mask32();
        }
        w.lset(L_A);
        w.i64c(imm as i64);
        w.lset(L_B);
        w.lget(L_A);
        w.lget(L_B);
        w.op(if sub { 0x7d } else { 0x7c }); // i64.sub / i64.add
        if rd == 31 {
            if !sf {
                w.mask32();
            }
            w.set_sp();
        } else {
            w.set_reg(rd, sf);
        }
        w.bump();
        return false;
    }
    // ADD/SUB shifted register: bits[28:24]=01011, bit21=0 (assembler truth:
    // `add x0,sp,x2` is the EXTENDED form, bit21=1, and falls back here).
    // Rn/Rd=31 fall back too (the interpreter's NEG quirk writes SP for Rd=31).
    if (i & 0x1f00_0000) == 0x0b00_0000 && !bit(i, 21) && !bit(i, 29) && rn != 31 && rd != 31 {
        let sub = bit(i, 30);
        let ty = bits(i, 23, 22);
        let amt = bits(i, 15, 10);
        if ty == 3 || (!sf && amt >= 32) {
            w.fallback(pc, loop_depth);
            return false;
        }
        w.get_reg(rn);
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
        w.set_reg(rd, sf);
        w.bump();
        return false;
    }
    // Move wide (movz/movn/movk): bits[28:23]=100101, disjoint from logical
    // immediate (100100) — verified with assembler words.
    if (i & 0x1f80_0000) == 0x1280_0000 {
        let opc = bits(i, 30, 29);
        let hw = bits(i, 22, 21);
        if opc == 1 || (!sf && hw > 1) {
            w.fallback(pc, loop_depth);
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
    // LDR/STR unsigned offset, integer, X/W only: bits[29:27]=111, bit26=0,
    // bit25=1, bit24=1 (mask verified). size 2=W(4B), 3=X(8B); opc 0=STR,
    // 1=LDR. Rn/Rt=31 fall back (SP/zero-register corner cases).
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
            // ENT = utlb + 8 + 16*((va>>12) & 127).
            w.lget(L_UTLB);
            w.lget(L_TAG);
            w.op(0xa7); // i32.wrap_i64 (low 12 bits are already zero)
            w.i32c(127);
            w.op(0x71); // i32.and
            w.i32c(4);
            w.op(0x74); // i32.shl (x16)
            w.i32c(8);
            w.op(0x6a); // i32.add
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
            w.op(0x04);
            w.op(0x40);
            w.fast_mem(size as u32, opc == 1, rd);
            w.bump();
            w.op(0x05);
            // miss: ask the host to fill, then retry the direct access.
            w.lget(L_BUS);
            w.lget(L_VA);
            w.op(0x10);
            uleb(&mut w.c, FILL_FN as u64);
            w.lset(L_ST);
            w.lget(L_ST);
            w.op(0x45);
            w.op(0x45); // fill result != 0
            w.lget(L_NOCROSS);
            w.op(0x71);
            w.op(0x04);
            w.op(0x40);
            w.fast_mem(size as u32, opc == 1, rd);
            w.bump();
            w.op(0x05);
            w.fallback(pc, loop_depth);
            w.op(0x0b);
            w.op(0x0b);
            return false;
        }
    }
    // b.cond reads NZCV, private to the core: delegate to the interpreter.
    // Its status-1 path re-dispatches to the taken target (enqueued by discover).
    if (i & 0xff00_0010) == 0x5400_0000 && bits(i, 3, 0) != 15 {
        w.fallback(pc, loop_depth);
        return false;
    }
    // Everything else: one interpreted instruction, then continue.
    w.fallback(pc, loop_depth);
    false
}

// ------------------------------------------------------------------- wasm module
/// Wrap the emitted region body in a module importing env.memory + helpers.
fn assemble(body: &[u8]) -> Vec<u8> {
    let mut m = b"\0asm\x01\0\0\0".to_vec();
    let section = |m: &mut Vec<u8>, id: u8, p: &[u8]| {
        m.push(id);
        uleb(m, p.len() as u64);
        m.extend_from_slice(p);
    };
    // Types: 0 = f(i32,i32,i32,i32,i32)->i32 (the region), 1 = step, 2 = fill.
    let mut t = vec![3u8, 0x60, 5, 0x7f, 0x7f, 0x7f, 0x7f, 0x7f, 1, 0x7f];
    t.extend_from_slice(&[0x60, 3, 0x7f, 0x7f, 0x7e, 1, 0x7f]);
    t.extend_from_slice(&[0x60, 2, 0x7f, 0x7e, 1, 0x7f]);
    section(&mut m, 1, &t);
    let mut imp = vec![3];
    for (name, desc) in [
        ("memory", &[0x02u8, 0x00, 0x00][..]),
        ("pi3_step_one", &[0x00u8, 0x01][..]),
        ("pi3_tlb_fill", &[0x00u8, 0x02][..]),
    ] {
        imp.push(3);
        imp.extend_from_slice(b"env");
        imp.push(name.len() as u8);
        imp.extend_from_slice(name.as_bytes());
        imp.extend_from_slice(desc);
    }
    section(&mut m, 2, &imp);
    section(&mut m, 3, &[1, 0]); // one function of type 0 (index 2)
    section(&mut m, 7, &[1, 1, b'f', 0x00, 2]); // export "f" = function 2
    // Locals 5..16 as contiguous (count,type) groups matching the L_* indices:
    // 7 i64 (L_A..L_PC) then 5 i32 (L_ST..L_NOCROSS).
    let mut f = vec![2, 7, 0x7e, 5, 0x7f];
    f.extend_from_slice(body);
    f.push(0x0b);
    let mut code = vec![1];
    uleb(&mut code, f.len() as u64);
    code.extend_from_slice(&f);
    section(&mut m, 10, &code);
    m
}

/// Emit the nested-block dispatcher. Block B0 is outermost, B(n-1) innermost;
/// the dispatch comparisons live at the innermost point, so reaching body k
/// means exiting blocks B(n-1)..Bk, i.e. `br (n-1-k)`. From body k the dispatch
/// loop is `br k` (k enclosing B blocks, then the loop label).
fn compile(region: &Region) -> Option<i32> {
    let n = region.blocks.len();
    if n == 0 || n > MAX_BLOCKS {
        return None;
    }
    let mut w = W::new();
    // L_CNT = 0; L_PC = cpu.pc.
    w.i32c(0);
    w.lset(L_CNT);
    w.load64(w.off_pc);
    w.lset(L_PC);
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
    // Dispatch: compare L_PC to every block entry.
    for (k, b) in region.blocks.iter().enumerate() {
        w.lget(L_PC);
        w.i64c(b.pc as i64);
        w.op(0x51); // i64.eq
        w.br_if((n - 1 - k) as u32);
    }
    w.ret_count(); // unknown pc: return count, interpreter resumes at cpu.pc
    // Bodies, innermost first. Each body is bounded by its own budget guard
    // using the block's instruction count, so n <= budget is guaranteed even
    // though budget is checked only once per block.
    for k in (0..n).rev() {
        w.end(); // close B_k; body k follows, inside B_{k-1}..B0 and the loop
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
            // Fall-through ends the block: re-dispatch at end_pc (outside the
            // region => dispatcher returns with cpu.pc already set).
            w.set_pc(b.end_pc);
            w.i64c(b.end_pc as i64);
            w.lset(L_PC);
            w.br(k as u32);
        }
    }
    w.end(); // loop
    w.ret_count(); // unreachable, but supplies the function's i32 result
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
    hits: HashMap<u64, u32>,
    failed: HashSet<u64>,
    compiled: u32,
    calls: u32,
    bails: u32,
    insns_low: u32,
}

impl JitWasm {
    pub fn new() -> Self {
        JitWasm {
            cache: HashMap::new(),
            hits: HashMap::new(),
            failed: HashSet::new(),
            compiled: 0,
            calls: 0,
            bails: 0,
            insns_low: 0,
        }
    }
    pub fn reset(&mut self) {
        jit_reset();
        self.cache.clear();
        self.hits.clear();
        self.failed.clear();
        self.compiled = 0;
        self.calls = 0;
        self.bails = 0;
        self.insns_low = 0;
    }
    /// [compiled regions, calls, bails, low-32 of guest instructions executed].
    /// Average guest instructions per call = stats()[3] / stats()[1].
    pub fn stats(&self) -> Vec<u32> {
        vec![self.compiled, self.calls, self.bails, self.insns_low]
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
        let idx = match self.cache.get(&pc) {
            Some(&idx) => idx,
            None => {
                let h = self.hits.entry(pc).or_insert(0);
                *h = h.saturating_add(1);
                if *h < HITS {
                    return None;
                }
                match discover(bus, pc).and_then(|r| compile(&r)) {
                    Some(idx) => {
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
        };
        // Caller-added Bus hooks; compute the i32 addresses before the raw casts.
        let ram = bus.jit_ram_ptr() as i32;
        let utlb = bus.jit_utlb_ptr() as i32;
        // NEW ABI: the 5th `jit_call` arg is the remaining instruction budget.
        // The generated function checks it once per block, so it can never
        // execute more than `budget` instructions (runner rejects n > left).
        let budget_i32 = budget.min(i32::MAX as u64) as i32;
        let r = jit_call(
            idx,
            cpu as *mut crate::Cpu as i32,
            bus as *mut crate::Bus as i32,
            ram,
            utlb,
            budget_i32,
        );
        if r < 0 || (r as u64) > budget {
            self.bails += 1;
            return None;
        }
        self.calls += 1;
        self.insns_low = self.insns_low.wrapping_add(r as u32);
        Some(r as u64)
    }
}
