//! Shared run-loop for pi-cpu hosts (moved verbatim out of the
//! `run` example so the native differential runner and the wasm browser
//! core execute identical chunk/sync/IRQ logic).
//!
//! Chunk order mirrors the facade runSlice order (syncOut -> execute ->
//! syncIn -> IRQ_RET resume -> delivery), so host-assisted VBAR+0x280
//! entries land at the same guest points given the same chunk size.

use crate::{load_elf, Bus, Cpu, Fault};

pub const BTN_BIT: u32 = 1 << 29;

pub struct Runner {
    /// Total instruction budget (`run_to` stops here; wasm passes
    /// u64::MAX-ish targets per call and tracks `n` itself).
    pub budget: u64,
    /// Instructions per sync chunk (facade parity: 4096).
    pub slice: u64,
    /// Button schedule (insn counts, 0 = disabled). Drives guests with
    /// a polled-then-IRQ button phase (gpio).
    pub press1: u64,
    pub release1: u64,
    pub press2: u64,
    /// Single key push into the PL011 RX FIFO at an insn count
    /// (uart0's "type a key" phase).
    pub keybyte: u64,
    pub keyat: u64,
    pub key_done: bool,
    /// Multi-key schedule (insn, byte), sorted by time (firmware REPL
    /// sessions): edge-triggered pushes, like keybyte.
    pub keys: Vec<(u64, u8)>,
    /// Executed instruction count.
    pub n: u64,
    /// First fault (stops the run).
    pub fault: Option<Fault>,
    /// IRQ deliveries taken (M61 triage: proves whether the line ever
    /// delivered — a live line with zero deliveries = masked waiter).
    pub irqs: u64,
    /// PCs of the first 8 IRQ deliveries (M61 triage: proves WHICH line
    /// delivered — timer vector vs mailbox vector land at different
    /// handlers; elr shows the interrupted site).
    pub irq_pcs: Vec<u64>,
    /// M61 mailbox-IRQ drain log (MBOXTAG-gated): each entry is the `n`
    /// at which a chunk boundary observed the mailbox completing line
    /// de-asserted after having been live (mbox0=2 observed, then
    /// mbox0=0 at a later chunk). Proves the chained handler drained
    /// MAIL0_RD by execution. Grows only when `Bus::mbox_drain_log`
    /// is set; zero-cost otherwise.
    pub mbox_drains: Vec<u64>,
    /// M61 send-side watch (MBOXTAG-gated): last MAIL1 word observed,
    /// so the sender pc/DAIF at each MBOXWR is proven by execution.
    /// Zero-cost unless MBOXTAG is set (checked once per chunk).
    mbox_last_seen: u32,
    /// M61 DAIF watch (MBOXTAG-gated): last DAIF observed, so mask
    /// transitions while the mailbox line is live are proven.
    mbox_daif_last: u8,
    saved_pc: Option<u64>,
    saved_daif: u8,
    resume_armed: bool,
    vector_pending: Option<u64>,
    /// M118 block-length census: a counter per instruction and one per pc
    /// jump (branch/exception — where a TB must end). steps/jumps ≈ mean
    /// basic-block length, which decides whether a TB/JIT can amortize
    /// fetch+decode. Zero-cost (two u64 increments on the step loop).
    pub steps: u64,
    pub jumps: u64,
    /// M118b Cranelift JIT (native only, env `PI3_JIT`): hot backward-
    /// branch blocks compiled to native code. Fallback to the interpreter
    /// for unsupported blocks and on any boundary. Off by default.
    #[cfg(not(target_arch = "wasm32"))]
    pub jit: Option<crate::jit::Jit>,
    #[cfg(not(target_arch = "wasm32"))]
    jit_nzcv: [u8; 4],
    #[cfg(not(target_arch = "wasm32"))]
    jit_on: bool,
    #[cfg(not(target_arch = "wasm32"))]
    pub jit_boundary: bool,
    #[cfg(not(target_arch = "wasm32"))]
    jit_hits: [u8; 4096],
    /// wasm-emitting JIT (experimental). Off by default; every block
    /// falls back to the interpreter on any unsupported insn/fault.
    #[cfg(target_arch = "wasm32")]
    wasm_jit: Option<crate::jit_wasm::JitWasm>,
    #[cfg(target_arch = "wasm32")]
    wasm_jit_on: bool,
    /// Count of JIT regions entered directly from another JIT region
    /// (chained calls, no interpreter step between them). Zero-cost off.
    #[cfg(target_arch = "wasm32")]
    pub wasm_chain: u32,
}

#[cfg(target_arch = "wasm32")]
impl Runner {
    pub fn set_wasm_jit(&mut self, on: bool) {
        self.wasm_jit_on = on;
        if on && self.wasm_jit.is_none() {
            self.wasm_jit = Some(crate::jit_wasm::JitWasm::new());
        }
    }
    pub fn wasm_jit_reset(&mut self) {
        if let Some(j) = self.wasm_jit.as_mut() { j.reset(); }
        self.wasm_chain = 0;
    }
    /// [compiled, calls, bails, insns_low, chained_region_calls]. The first
    /// four are the `PiEmu::jit_stats()` ABI (wasm.rs truncates to 4, so the
    /// 5th is for direct Rust/native callers and diagnostics only).
    pub fn wasm_jit_stats(&self) -> Vec<u32> {
        let mut s = self.wasm_jit.as_ref().map(|j| j.stats()).unwrap_or_default();
        s.push(self.wasm_chain);
        s
    }
    /// Chained-region calls since the last reset (diagnostic; kept out of
    /// `wasm_jit_stats()` because `PiEmu::jit_stats()` already truncates to
    /// the 4 slots documented in wasm.rs).
    pub fn wasm_chain_count(&self) -> u32 {
        self.wasm_chain
    }

    /// Run one compiled region at `pc`, then chain straight into further
    /// compiled regions while the region's exit pc is itself a region entry.
    /// This keeps consecutive regions inside one wasm call instead of
    /// returning to the interpreter (and re-testing the jump predicate)
    /// between them — the JS<->wasm border is crossed once per region call
    /// either way, but the top-of-loop scaffolding is skipped.
    ///
    /// Returns `(instructions executed, last_call_bailed)`. A bail (None,
    /// Some(0), Some(n>budget), a hard fault, or `jit_fast_ok() == false`)
    /// stops the chain; `cpu.pc` is then the instruction the interpreter
    /// must run. `total` never exceeds `budget` and at most 128 calls are
    /// made per chunk. The FIRST call deliberately bypasses `has_block`:
    /// it is the hit-counting/compilation entry point and must keep the
    /// exact semantics of the old single-shot code.
    #[cfg(target_arch = "wasm32")]
    fn wasm_jit_chain(
        &mut self,
        bus: &mut Bus,
        cpu: &mut Cpu,
        pc: u64,
        budget: u64,
    ) -> (u64, bool) {
        // JitWasm::try_run refuses a budget below MAX_INSNS (256); stop
        // before it so a near-empty chunk cannot produce a pointless call.
        // Keeping this in lockstep with the emitter's cap matters: a lower
        // value makes the chain attempt calls that are guaranteed to bail.
        const MIN_BUDGET: u64 = 256;
        // Host chain cap: how many compiled regions may be entered back-to-
        // back before falling through to the interpreter step loop. 32 was
        // conservative from the first correctness-only slice; the call_indirect
        // path is now measured, so allow ~100 chained regions as in the
        // reference engine. Chunk boundaries (4096) and the sync/IRQ order are
        // untouched — `budget` is the chunk remainder and cannot cross them.
        const MAX_CHAIN: u32 = 128;
        let mut cur = pc;
        let mut total = 0u64;
        let mut calls = 0u32;
        let mut bailed = false;
        while calls < MAX_CHAIN && self.fault.is_none() && budget - total >= MIN_BUDGET {
            let left = budget - total;
            let n = match self.wasm_jit.as_mut().unwrap().try_run(bus, cpu, cur, left) {
                Some(n) if n > 0 && n <= left => n,
                _ => { bailed = true; break; }
            };
            total += n;
            calls += 1;
            if calls > 1 {
                // calls == 1 was entered from the interpreter; only later
                // regions were entered directly from another region.
                self.wasm_chain = self.wasm_chain.wrapping_add(1);
            }
            self.steps += n;
            // Only chain into an ALREADY-COMPILED region. A pc that has not
            // been compiled belongs to the interpreter (it would otherwise
            // accumulate hits here, changing when regions get compiled).
            if !self.wasm_jit.as_ref().unwrap().has_block(cpu.pc) {
                break;
            }
            cur = cpu.pc;
        }
        (total, bailed)
    }
}

impl Runner {
    pub fn new() -> Self {
        Runner {
            budget: u64::MAX,
            slice: 4096,
            press1: 0,
            release1: 0,
            press2: 0,
            keybyte: 0,
            keyat: 0,
            key_done: false,
            keys: Vec::new(),
            n: 0,
            fault: None,
            irqs: 0,
            irq_pcs: Vec::new(),
            mbox_drains: Vec::new(),
            mbox_last_seen: 0,
            mbox_daif_last: 0xf,
            saved_pc: None,
            saved_daif: 0,
            resume_armed: false,
            steps: 0,
            jumps: 0,
            vector_pending: None,
            #[cfg(not(target_arch = "wasm32"))]
            jit: None,
            #[cfg(not(target_arch = "wasm32"))]
            jit_nzcv: [0; 4],
            #[cfg(not(target_arch = "wasm32"))]
            jit_on: std::env::var("PI3_JIT").is_ok(),
            #[cfg(not(target_arch = "wasm32"))]
            jit_boundary: false,
            #[cfg(not(target_arch = "wasm32"))]
            jit_hits: [0; 4096],
            #[cfg(target_arch = "wasm32")]
            wasm_jit: None,
            #[cfg(target_arch = "wasm32")]
            wasm_jit_on: false,
            #[cfg(target_arch = "wasm32")]
            wasm_chain: 0,
        }
    }

    /// Run until `n` reaches `target` (or fault). Returns instructions
    /// executed in this call.
    pub fn run_to(&mut self, cpu: &mut Cpu, bus: &mut Bus, target: u64) -> u64 {
        let start = self.n;
        while self.n < target && self.n < self.budget {
            if self.press1 != 0 && self.n >= self.press1 {
                bus.gpio_in |= BTN_BIT;
            }
            if self.release1 != 0 && self.n >= self.release1 {
                bus.gpio_in &= !BTN_BIT;
            }
            if self.press2 != 0 && self.n >= self.press2 {
                bus.gpio_in |= BTN_BIT;
            }
            if self.keybyte != 0 && self.keyat != 0 && !self.key_done && self.n >= self.keyat {
                bus.uart0_push((self.keybyte & 0xff) as u8);
                self.key_done = true;
            }
            while !self.keys.is_empty() && self.n >= self.keys[0].0 {
                bus.uart0_push(self.keys.remove(0).1);
            }
            bus.sync_out();
            // M76 storm-watch chunk tag: the sdhost model snapshots
            // these when the CMD13 storm declares (Bus has no pc/n).
            bus.sdh_chunk_n = self.n;
            bus.exc_n = self.n;
            bus.sdh_chunk_pc = cpu.pc;
            // Actuation (facade runSlice start: irqResume || irqVector, both
            // cleared unconditionally once consumed-or-not).
            let do_resume = self.resume_armed;
            let vec = self.vector_pending.take();
            self.resume_armed = false;
            if do_resume {
                if let Some(sp) = self.saved_pc {
                    cpu.pc = sp;
                }
                // Host-assisted resume restores pre-entry DAIF (facade-
                // equivalent: the host never masked it).
                cpu.daif = self.saved_daif;
                self.saved_pc = None;
            } else if let Some(v) = vec {
                cpu.pc = v;
                // M98 IRQ ENTRY (replaces the M95b guarded restore,
                // deleted): IRQ vectors are always EL1h — entry sets
                // cur_el=1 and the kernel stack is live by construction
                // (banks). No value copying. Bare-metal guests are
                // EL1-only: cur_el 1→1 is a no-op for every golden.
                cpu.cur_el = 1;
            }
            let m = core::cmp::min(self.slice, target - self.n);
            let m = core::cmp::min(m, self.budget - self.n);
            let mut done = 0u64;
            let mut prev = cpu.pc;
            while done < m {
                // M118b: on a JUMP, try a compiled block for the target.
                // Backward-branch targets (loops) are compiled on first
                // sight — they are the hottest. Forward jumps are left to
                // the interpreter (they run once). Everything is a no-op
                // with PI3_JIT unset.
                #[cfg(not(target_arch = "wasm32"))]
                if self.jit_on && cpu.pc.wrapping_sub(prev) != 4 {
                    let target = cpu.pc;
                    if target <= prev {
                        // backward branch (a loop entry): JIT-compile it.
                        self.jit_run(bus, cpu, target);
                        self.steps += 1;
                        prev = cpu.pc;
                        if self.jit_boundary {
                            self.jit_boundary = false;
                        } else {
                            continue;
                        }
                    }
                }
                // wasm JIT: same hot backward-branch predicate, but the
                // generated block calls pi3_step_one for anything it
                // cannot execute. `try_run` returns None on any bail so
                // the interpreter stays authoritative (and off by default).
                // M125: chain straight into the next compiled region when
                // the region we just ran exits at another region entry —
                // no interpreter step (and no jump-predicate re-test)
                // between consecutive JIT calls. The chain is bounded by
                // the SAME chunk budget `m` and never crosses a chunk
                // boundary, so sync_out/sync_in/IRQ actuation stay in the
                // exact order the M72/native goldens depend on.
                #[cfg(target_arch = "wasm32")]
                if self.wasm_jit_on && cpu.pc.wrapping_sub(prev) != 4 {
                    let target = cpu.pc;
                    if target <= prev && self.wasm_jit.is_some() {
                        let left = m - done;
                        let (n, bailed) = self.wasm_jit_chain(bus, cpu, target, left);
                        if n > 0 {
                            done += n;
                            prev = cpu.pc;
                            if !bailed {
                                continue;
                            }
                            // A chained call bailed (including a hard
                            // fault, whose generated fallback leaves
                            // `cpu.pc` at the faulting insn). Fall through
                            // to `cpu.step` HERE: `continue` would re-run
                            // the jump predicate at this same pc and call
                            // the bailing region again forever.
                        }
                    }
                }
                let r = cpu.step(bus);
                self.steps += 1;
                if cpu.pc.wrapping_sub(prev) != 4 {
                    self.jumps += 1;
                }
                prev = cpu.pc;
                if let Err(f) = r {
                    // M93c DELIVERED-ABORT CONTINUATION: step() delivers
                    // sync data aborts to the guest vector itself and
                    // reports DataAbort(VA) — the guest handler (not the
                    // harness) owns the fault now. Count the step, keep
                    // running: the vector + handler execute as ordinary
                    // insns on subsequent steps. M100: El0Trap (EL0t
                    // trampoline catch-all) continues the same way. All
                    // OTHER faults still stop the run (first-fault
                    // semantics unchanged).
                    if matches!(f, crate::Fault::DataAbort(_) | crate::Fault::El0Trap(_)) {
                        done += 1;
                        continue;
                    }
                    self.fault = Some(f);
                    if std::env::var("PI3_FAULTCTX").is_ok() {
                        eprintln!(
                            "FAULTCTX pc=0x{:x} x21=0x{:x} x8=0x{:x}",
                            cpu.pc, cpu.x[21], cpu.x[8]
                        );
                    }
                    break;
                }
                done += 1;
            }
            self.n += done;
            bus.sync_in(done);
            if self.fault.is_some() {
                break;
            }
            // M61 mailbox-IRQ drain watch: the chained handler drains
            // MAIL0_RD (clearing mbx_pending and dropping mbox0) while
            // DAIF is clear; the weighing waiter then observes the
            // completed reply inline. A 1->0 transition of the gated
            // mailbox line across a chunk boundary proves a drain by
            // execution (a stuck line never transitions). Gated on
            // `mbox_drain_log` so the hot loop stays untouched otherwise.
            // M61 send-side watch (MBOXTAG only): any NEW last_write word
            // or DAIF edge while the line is live is traced with pc, so
            // the sender/waiter identity is proven, not guessed.
            if bus.mbox_drain_log {
                let m0 = bus.mbox_pending0() != 0;
                if bus.mbox_prev_live && !m0 {
                    bus.mbox_prev_live = false;
                    self.mbox_drains.push(self.n);
                    if std::env::var("MBOXTAG").is_ok() {
                        eprintln!("MBOXDRAIN n={}", self.n);
                    }
                } else if m0 {
                    bus.mbox_prev_live = true;
                }
                if std::env::var("MBOXTAG").is_ok() {
                    if bus.mbx_last_write != self.mbox_last_seen {
                        self.mbox_last_seen = bus.mbx_last_write;
                        eprintln!(
                            "MBOXSEND n={} pc=0x{:x} daif=0x{:x} word=0x{:08x}",
                            self.n, cpu.pc, cpu.daif, bus.mbx_last_write
                        );
                    }
                    if cpu.daif != self.mbox_daif_last {
                        eprintln!(
                            "MBOXDAIF n={} pc=0x{:x} daif=0x{:x}->0x{:x} mbox0={}",
                            self.n,
                            cpu.pc,
                            self.mbox_daif_last,
                            cpu.daif,
                            bus.mbox_pending0()
                        );
                        self.mbox_daif_last = cpu.daif;
                    }
                }
            }
            if bus.irq_ret_pending {
                bus.irq_ret_pending = false;
                // Resume actuates next pre-chunk. saved_pc/saved_daif already
                // hold the entry snapshot.
                self.resume_armed = true;
            }
            // M65 IRQ-DELIVERY DIAGNOSIS (execution-proven 2026-09-19):
            // the runner delivers into the vector ONLY at chunk edges
            // when the guest is unmasked there. The mailbox waiter runs
            // its weigh loop with DAIF masked (stall daif=0x3), so a
            // level line that is live the whole time is seen by the
            // guest ONLY as +0x60 bit8 inside handlers entered for OTHER
            // sources (timer). The chained handler then serves the
            // timer half and returns without ever reading the IC
            // (ICRD=0 of any offset/size over 11358 chances) — the GPU
            // half starves not because bit8 is missing (value-trace
            // proves val=0x102) but because the dispatch never walks
            // it. MBOXDAIF interleave proves each unmask IS a delivery
            // (3->0x0 at chunk edge, LOCALRD+timer service, 0->0x3 at
            // eret), 11358 of them while mbox0=2.
            // Fresh decision at the CURRENT (end-of-chunk) pc — the facade's
            // irqElr. Delivery sources mirror the hardware/facade split:
            // the legacy GPU line is reported through the local block's
            // CORE_IRQ_SRC bit 8 (which the chained handler reads), while
            // the per-core arch-timer lines surface as CORE_IRQ_SRC bits
            // 0-3 gated by LOCAL_TIMER_INT_CONTROL0. The combined
            // legacy_line() (GPU/timer/DMA mailbox mixture) plus the raw
            // cntp gt condition over-delivers: with the timer enable bit
            // clear, a live cntp compare would enter the vector with no
            // source bit set (proven: LOCALRD legacy=0/cntp=1 reads while
            // the tick was masked). Gate each source on its own enable:
            // mailbox/timer/DMA/GPIO/UART via legacy_line() (their IC
            // enables are already folded in), cntp ONLY when its local
            // enable (bit 1) is set. No in-flight flag: entry masks DAIF,
            // which blocks re-entry while a handler runs (completion
            // unmasks via magic or eret).
            // M61 BARE-METAL COMPAT: the enable gate applies in linux_mode
            // only (see the +0x60 read arm); bare-metal guests (lirq
            // Phase A, rpi-kernel ticks) never touch +0x40 and keep the
            // legacy raw-compare delivery.
            // S3: `delivery_line()` is the old expression verbatim when
            // ncores==1; with four cores it reads the ACTIVE core's real
            // local block (CNTP + IPI mailboxes + routed GPU line).
            if self.vector_pending.is_none()
                && !cpu.irq_masked()
                && bus.delivery_line()
            {
                // Real exception entry snapshot at the CURRENT end-of-chunk
                // pc/PSTATE (= facade post-slice irqElr timing, which the
                // host-assisted resume path needs exactly). KNOWN RESIDUAL
                // for native-entry guests: the fork enters at chained-TB
                // granularity (a few insns into the slice), so ELR can lag
                // the architectural entry pc by a TB sliver (8B observed on
                // lirq phase B: x1 only; console/regs/pc/insns all match).
                // Reproducing chained-TB entry is out of scope (depends on
                // translator cache state, not the architecture).
                // DAIF masked, vector by ORIGIN (M77: EL0-origin IRQs take
                // VBAR+0x480 el0_64_irq, EL1 takes VBAR+0x280 el1h_64_irq —
                // the old code always took +0x280, so a timer IRQ firing in
                // EL0 init entered the EL1h handler whose kernel_entry 1
                // reads current via sp_el0 WITHOUT installing it (sp_el0 is
                // still the user stack) — NULL+352 fault at 0e1dd4, nested
                // sp_el0+6648 fault at b9faec, die_lock pending 0x101 spin.
                // Proven by the zzspel0 trail 6.966B-6.967B: ERET to EL0
                // 0x46c100, IRQ-DELIVER at 0x46c0ec, then both EL1 faults
                // with sp_el0=user stack). The IRQ_RET magic path resumes
                // host-assisted guests to saved_pc; eret resumes the rest
                // natively at ELR.
                cpu.elr_el1 = cpu.pc;
                cpu.spsr_el1 = cpu.pstate();
                self.saved_daif = cpu.daif;
                cpu.daif = 0xf;
                self.saved_pc = Some(cpu.pc);
                self.irqs += 1;
                // S3 IPI delivery trace (PI3_IPITRACE, OnceLock-gated in
                // lib.rs — no per-instruction getenv). `src` is the target
                // core's gated mailbox bits (bits 4..7 of CORE_IRQ_SRC);
                // `daif` is the PRE-entry mask saved above.
                if crate::flag("PI3_IPITRACE") && bus.ncores > 1 {
                    let c = bus.pe();
                    eprintln!("IPIDLV c={} n={} pc=0x{:x} src=0x{:x} daif=0x{:x} line={} el={}",
                        c, self.n, cpu.pc, bus.mailbox_src_for(c), self.saved_daif,
                        bus.delivery_line() as u8, cpu.cur_el);
                }
                // M76s delivery-source trace (DMATRACE-gated + dma_trace
                // armed): proves DMA/sdhost IRQs deliver (vs latch but
                // never deliver). Zero-cost otherwise.
                if bus.dma_trace && std::env::var("DMATRACE").is_ok() {
                    let dp1 = bus.dma_pending1();
                    let sp2 = bus.sdh_pending2();
                    if dp1 != 0 || sp2 != 0 {
                        let mask: u32 = (0..16usize).fold(0u32, |a, ch| if bus.dma_int_ch_pub(ch) { a | (1 << ch) } else { a });
                        let emask: u32 = (0..16usize).fold(0u32, |a, ch| if bus.dma_end_ch_pub(ch) { a | (1 << ch) } else { a });
                        let line = bus.legacy_line();
                        eprintln!("DMADLV n={} pc=0x{:x} dma_p1=0x{:x} sdh_p2=0x{:x} intmask=0x{:x} endmask=0x{:x} en1=0x{:x} line={} masked={} el={}",
                            self.n, cpu.pc, dp1, sp2, mask, emask,
                            bus.ic_en1_pub(), line as u8, cpu.irq_masked(), cpu.cur_el);
                    }
                }
                if self.irq_pcs.len() < 8 {
                    self.irq_pcs.push(cpu.pc);
                }
                let vbar = if cpu.vbar_el1 == 0 { 0x100000 } else { cpu.vbar_el1 };
                let vec_off = if cpu.cur_el == 0 { 0x480 } else { 0x280 };
                self.vector_pending = Some(vbar + vec_off);
            }
        }
        self.n - start
    }

    /// M118b: run one compiled block for `target` (a loop entry).
    /// Compiles on first sight; on a bail or a runtime boundary the caller
    /// falls back to the interpreter for that instruction (jit_boundary).
    #[cfg(not(target_arch = "wasm32"))]
    fn jit_run(&mut self, bus: &mut crate::Bus, cpu: &mut crate::Cpu, target: u64) {
        use crate::Bus;
        // Only compile HOT blocks. The kernel boot runs thousands of
        // unique backward-branch blocks ONCE each (init code) — compiling
        // them all dominates the boot (~1ms/block). A block must be hit
        // 32 times (interpreted first) before it's worth the compile.
        let slot = ((target >> 4) & 4095) as usize;
        if self.jit_hits[slot] < 32 {
            self.jit_hits[slot] = self.jit_hits[slot].wrapping_add(1);
            self.jit_boundary = true;
            return;
        }
        // A cached (or previously failed) block never needs its words:
        // Jit::compile() checks cache/failed before looking at `words`.
        // The old code paid 16 Bus::read callbacks on EVERY hot entry,
        // which for a ~7-instruction block cost more than interpreting it.
        let known = self
            .jit
            .as_ref()
            .map_or(false, |j| j.cache.contains_key(&target) || j.failed.contains(&target));
        let mut words = [0u32; 16];
        let mut n = 0usize;
        if !known {
            for i in 0..16u64 {
                match bus.read(target + i * 4, 4) {
                    Ok(v) => words[i as usize] = v as u32,
                    Err(_) => break,
                }
                n += 1;
            }
        }
        if self.jit.is_none() {
            self.jit = Some(crate::jit::Jit::new());
        }
        let f = match self.jit.as_mut().unwrap().compile(cpu, target, &words[..n]) {
            Some(f) => f,
            None => {
                self.jit_boundary = true;
                return;
            }
        };
        // Seed the flag array from the CPU's actual NZCV — the compiled
        // block reads them (a zeroed array would make every flag-dependent
        // instruction see n=z=c=v=0, wrong whenever the block inherits a
        // nonzero state).
        let (n, z, c, v) = cpu.flags();
        self.jit_nzcv = [n as u8, z as u8, c as u8, v as u8];
        let next = unsafe {
            f(bus as *mut Bus, cpu.x.as_mut_ptr(), &mut cpu.sp, self.jit_nzcv.as_mut_ptr())
        };
        if next < 0 {
            // A memory fault or boundary: resume in the interpreter so it
            // delivers the fault the same way.
            self.jit_boundary = true;
            return;
        }
        cpu.n = self.jit_nzcv[0] != 0;
        cpu.z = self.jit_nzcv[1] != 0;
        cpu.c = self.jit_nzcv[2] != 0;
        cpu.v = self.jit_nzcv[3] != 0;
        cpu.pc = next as u64;
    }

    /// Fault as a short string (wasm boundary + diff output).
    pub fn fault_string(&self) -> Option<String> {
        self.fault.as_ref().map(|f| format!("{:?}", f))
    }
}

/// Shared SMP mailbox arbiter (mirrors main.js smpState + the probe's
/// state): the only state shared between cores; mirrored per core per
/// chunk by [`SmpShared::sync_out`] / [`sync_in`] (exact ports of
/// syncDeviceOut/syncDeviceIn, same order and conditions).
#[derive(Clone, Copy)]
pub struct SmpShared {
    pub go: u32,
    pub counter: u32,
    pub lock: u32,
    pub park: u32,
    pub msg: [u32; 4],
    pub start: [u32; 3],
}

impl SmpShared {
    pub fn new() -> Self {
        SmpShared {
            go: 0,
            counter: 0,
            lock: 0,
            park: 0,
            msg: [0; 4],
            start: [0; 3],
        }
    }

    /// Push the arbiter's commit state into the core's window before it
    /// runs (the device the core sees IS the commit state).
    pub fn sync_out(&self, bus: &mut Bus, core: usize) {
        bus.smp_write32(0x38, core as u32); // CPUID
        bus.smp_write32(0x30, core as u32); // CURRENT
        bus.smp_write32(0x10, self.go);
        bus.smp_write32(0x14, self.counter);
        bus.smp_write32(0x18, self.lock);
        bus.smp_write32(0x34, self.park);
        for i in 0..4 {
            bus.smp_write32(0x1c + i as u64 * 4, self.msg[i]);
        }
    }

    /// Pull whatever the core wrote back into shared state (commit after
    /// each chunk). START_ENTRY/GO come from core 0 only; counter/lock
    /// are last-writer-wins in core order; MSG latches first-nonzero;
    /// PARK accumulates.
    pub fn sync_in(&mut self, bus: &Bus, core: usize) {
        if core == 0 {
            for k in 0..3 {
                let v = bus.smp_read32((k + 1) as u64 * 4);
                if v != 0 && self.start[k] == 0 {
                    self.start[k] = v;
                }
            }
            if bus.smp_read32(0x10) != 0 {
                self.go = 1;
            }
        }
        let ctr = bus.smp_read32(0x14);
        if ctr != self.counter {
            self.counter = ctr;
        }
        let lk = bus.smp_read32(0x18);
        if lk != self.lock {
            self.lock = lk;
        }
        if self.msg[core] == 0 {
            self.msg[core] = bus.smp_read32(0x1c + core as u64 * 4);
        }
        self.park |= bus.smp_read32(0x34);
    }
}

/// One SMP core: private CPU + private Bus (partitioned RAM, like the
/// facade's per-core instances; only the mailbox is shared).
pub struct SmpCore {
    pub cpu: Cpu,
    pub bus: Bus,
}

/// Round-robin 4-core scheduler (mirrors main.js smpRun): core 0 starts
/// at the ELF entry; cores 1..3 start at their START_ENTRY address once
/// core 0 publishes it; parked cores are skipped; stops when all park
/// (or on first fault / round cap).
pub struct SmpRunner {
    pub cores: Vec<SmpCore>,
    pub shared: SmpShared,
    pub entries: [u64; 4],
    pub started: [bool; 4],
    pub console: Vec<u8>,
    pub fault: Option<Fault>,
    pub total: u64,
    pub rounds: u64,
}

impl SmpRunner {
    pub fn new(elf: &[u8]) -> Result<Self, String> {
        let mut cores = Vec::new();
        let mut entry0 = 0u64;
        for i in 0..4 {
            let mut bus = Bus::new();
            let entry = load_elf(&mut bus, elf)?;
            if i == 0 {
                entry0 = entry;
            }
            // Secondaries start with pc 0 (like a fresh unicorn whose PC
            // reads 0): the scheduler sets pc to entries[i] once core 0
            // publishes START_ENTRY, so they enter at smp_coreN with
            // their own stacks — never at _start.
            cores.push(SmpCore {
                cpu: Cpu::new(if i == 0 { entry } else { 0 }),
                bus,
            });
        }
        Ok(SmpRunner {
            cores,
            shared: SmpShared::new(),
            entries: [entry0, 0, 0, 0],
            started: [true, false, false, false],
            console: Vec::new(),
            fault: None,
            total: 0,
            rounds: 0,
        })
    }

    /// Run round-robin slices until all cores park, `max_rounds`
    /// rounds, `budget` total insns, or first fault.
    pub fn run(&mut self, slice: u64, max_rounds: u64, budget: u64) {
        const ALL_PARKED: u32 = (1 << 4) - 1;
        'outer: for _ in 0..max_rounds {
            self.rounds += 1;
            for i in 0..4 {
                if !self.started[i] {
                    let e = self.shared.start[i - 1];
                    if e == 0 {
                        continue;
                    }
                    self.started[i] = true;
                    self.entries[i] = e as u64;
                }
                if self.shared.park & (1 << i) != 0 {
                    continue;
                }
                // Mirror smpRun: pc persists per core; a fresh core starts
                // at its published entry.
                let core = &mut self.cores[i];
                if core.cpu.pc == 0 {
                    core.cpu.pc = self.entries[i];
                }
                self.shared.sync_out(&mut core.bus, i);
                let mut done = 0u64;
                while done < slice && self.total < budget {
                    if let Err(f) = core.cpu.step(&mut core.bus) {
                        self.fault = Some(f);
                        break 'outer;
                    }
                    done += 1;
                    self.total += 1;
                }
                self.shared.sync_in(&core.bus, i);
                self.console.extend_from_slice(&core.bus.console);
                core.bus.console.clear();
                if self.shared.park == ALL_PARKED {
                    break 'outer;
                }
            }
        }
    }

    /// Fault as a short string.
    pub fn fault_string(&self) -> Option<String> {
        self.fault.as_ref().map(|f| format!("{:?}", f))
    }
}

// ---------------------------------------------------------------------------
// S1: isolated opt-in 4-core path. NOTHING above this line changes: `Runner`
// and `SmpRunner` keep their exact single-core / bare-metal-SMP behavior, and
// no host code constructs a `Runner4` unless it explicitly asks to.
//
// Stage goal: ONE shared `Bus` (one RAM, one device state) with four `Cpu`s and
// four independent `Runner`s. Per-core MMU/timer/IRQ state lives in the S0
// banks selected by `Bus::set_active_core`; ROM state (x/sp/pc/EL/DAIF/thread
// regs/exclusive monitor) is already per-`Cpu`. Only core 0 starts; cores 1..3
// are released by the kernel's ARM spin-table word at PA `0xd8+8*c`.
//
// Chunk authority is still `Runner::run_to` — the exact function the 20M pin
// uses. It performs that core's `sync_out`/execute/`sync_in`/IRQ actuation in
// the pinned order, so core 0's trajectory stays byte-identical when no
// secondary is released. `Runner4` adds NO per-core device arbitration of its
// own: `arbitrate()` is the single hook for cross-core reconciliation and runs
// ONCE per super-chunk, after every core's slice, not between cores.
// ---------------------------------------------------------------------------

/// Base of the ARM64 spin-table release slots (one u64 per secondary).
pub const SPIN_TABLE_BASE: u64 = 0xd8;

/// Opt-in quad-core Linux runner. Default construction is harmless; only a
/// host that calls `load_linux` and actually runs this type enters 4-core
/// mode. `bus.ncores` is raised to 4 by `load_linux()` below.
pub struct Runner4 {
    /// One run-state per core (budget left at u64::MAX — `Runner4::budget`
    /// is the global cap).
    pub runners: [Runner; 4],
    pub cpus: [Cpu; 4],
    /// The single shared address space + device state.
    pub bus: Bus,
    /// Sum of all cores' executed instructions.
    pub n: u64,
    /// Global instruction cap (never 4x).
    pub budget: u64,
    /// Per-core slice; default 4096 (the pinned chunk size). Hosts may set
    /// it from argv (the 65536 pin needs that).
    pub slice: u64,
    pub started: [bool; 4],
    /// First fault, tagged with the core that took it.
    pub fault: Option<(usize, Fault)>,
}

impl Runner4 {
    pub fn new() -> Self {
        Runner4 {
            runners: core::array::from_fn(|_| Runner::new()),
            cpus: core::array::from_fn(|c| Cpu::with_core(0, c)),
            bus: Bus::new(),
            n: 0,
            budget: u64::MAX,
            slice: 4096,
            started: [true, false, false, false],
            fault: None,
        }
    }

    /// Load the real kernel8.img + DTB + initrd into the shared Bus and reset
    /// only the primary. A fresh Bus guarantees every S0 per-core bank starts
    /// at its reset value (a previous 4-core session may have left banks
    /// 1..3 with live MMU state). Host tunables set before the load survive.
    /// Returns the kernel entry PA.
    pub fn load_linux(&mut self, kernel: &[u8], dtb: &[u8], initrd: &[u8]) -> Result<u64, String> {
        let vt = self.bus.vt_ips;
        let quiet = self.bus.linux_quiet;
        let smp = self.bus.linux_smp_bootargs;
        self.bus = Bus::new();
        self.bus.vt_ips = vt;
        self.bus.linux_quiet = quiet;
        // S3: preserve the host's opt-in before `load_linux` patches the DTB.
        self.bus.linux_smp_bootargs = smp;
        self.bus.ncores = 4;
        self.bus.set_active_core(0);
        let entry = crate::load_linux(&mut self.bus, kernel, dtb, initrd)?;
        self.runners = core::array::from_fn(|_| {
            let mut r = Runner::new();
            r.slice = self.slice;
            r
        });
        self.cpus = core::array::from_fn(|c| {
            let mut cpu = Cpu::with_core(if c == 0 { entry } else { 0 }, c);
            if c == 0 {
                // Exact single-core boot reset (triage.rs / PiEmu::load_linux).
                cpu.linux_reset(entry, crate::LINUX_DTB_PA, 0x1FFF_FFF0);
            }
            cpu
        });
        self.n = 0;
        self.started = [true, false, false, false];
        self.fault = None;
        Ok(entry)
    }

    /// Set the per-core chunk size (also pushed into each core's Runner).
    pub fn set_slice(&mut self, slice: u64) {
        self.slice = slice.max(1);
        for r in &mut self.runners {
            r.slice = self.slice;
        }
    }

    /// S3 opt-in: drop `maxcpus=1` from the DTB bootargs so the kernel
    /// releases all four spin-table secondaries. Must be set BEFORE
    /// `load_linux` (the DTB is patched there). Default false — every
    /// single-core path and the S1 probe stay on the stock cmdline.
    pub fn set_smp_bootargs(&mut self, on: bool) {
        self.bus.linux_smp_bootargs = on;
    }

    /// Host IPI injection into a core's local mailbox (bridge/probe hook).
    pub fn ipi_set(&mut self, core: usize, mbox: usize, bits: u32) {
        self.bus.ipi_set(core, mbox, bits);
    }

    /// Apply cross-core exclusive invalidations recorded by `Bus::write`
    /// during the slice just executed. Gated on ncores>1; with one core the
    /// flags are never raised and this is a no-op (M69 unchanged).
    #[inline(always)]
    fn apply_excl_invalidations(&mut self) {
        if self.bus.ncores <= 1 { return; }
        for c in 0..4 {
            if self.bus.take_excl_invalidated(c) {
                self.cpus[c].excl_valid = false;
            }
        }
    }

    /// ONE arbitration point per super-chunk, AFTER all four slices. In S1
    /// the shared Bus IS the single device authority, so no cross-core
    /// mirroring is needed yet. Kept as the sole hook a later stage extends
    /// (spin-table publication, shared interrupt distribution, etc.). Never
    /// call it between cores: `Runner::run_to` already owns each core's
    /// pinned sync_out/sync_in order.
    #[inline(always)]
    fn arbitrate(&mut self) {}

    /// ARM spin-table release: the kernel writes the secondary entry PC as
    /// a 64-bit word at `SPIN_TABLE_BASE + 8*c`. Checked at super-chunk
    /// boundaries only (never mid-slice), so a release is observed at the
    /// same guest points as real firmware.
    fn check_release(&mut self) {
        for c in 1..4 {
            if self.started[c] {
                continue;
            }
            let entry = self.bus.mem_u64_dbg_pub(SPIN_TABLE_BASE + 8 * c as u64);
            if entry == 0 {
                continue;
            }
            // Secondary boot protocol: x0..x3 = 0 (no DTB for secondaries),
            // EL2 with DAIF masked, own stack/thread registers. `linux_reset`
            // supplies all of that except the affinity.
            let sp = 0x1FFF_FFF0u64 - 0x1_0000 * c as u64;
            let cpu = &mut self.cpus[c];
            cpu.linux_reset(entry, 0, sp);
            cpu.set_linux_core(c);
            cpu.sp_el0 = 0;
            cpu.tpidr_el1 = 0;
            cpu.tpidr_el0 = 0;
            cpu.tpidrro_el0 = 0;
            self.started[c] = true;
        }
    }

    /// Advance until global `n` reaches `target` (capped by `budget`), or a
    /// core faults. Round-robin one `slice` per started core per super-chunk.
    /// A parked core consumes zero instructions and is never switched into.
    pub fn run_to(&mut self, target: u64) -> u32 {
        let start = self.n;
        let cap = target.min(self.budget);
        while self.n < cap && self.fault.is_none() {
            // Check BEFORE the slices: a release written by core 0's last
            // chunk is visible to the secondary at the very next boundary.
            self.check_release();
            for c in 0..4 {
                if !self.started[c] || self.n >= cap {
                    continue;
                }
                // Select this core's S0 bank BEFORE run_to: its pre-chunk
                // sync_out and IRQ predicates read scalar shims. `Cpu::step`
                // would also do it, but only after sync_out has run.
                self.bus.set_active_core(c);
                let m = self.slice.min(cap - self.n);
                let r = &mut self.runners[c];
                let cpu = &mut self.cpus[c];
                let before = r.n;
                if crate::flag("PI3_IPITRACE") {
                    eprintln!("IPICHUNK c={} n={} pc=0x{:x} daif=0x{:x} src=0x{:x} gate=0x{:x} line={}",
                        c, self.n, cpu.pc, cpu.daif, self.bus.mailbox_src_for(c),
                        self.bus.local_mbox_ctl_for(c), self.bus.delivery_line() as u8);
                }
                r.run_to(cpu, &mut self.bus, before + m);
                self.n += r.n - before;
                if let Some(f) = r.fault.take() {
                    self.fault = Some((c, f));
                    break;
                }
                // S3: a store by this core may have invalidated another
                // core's exclusive reservation (gated on ncores>1).
                self.apply_excl_invalidations();
            }
            // ONE arbitration per super-chunk, never per core (see above).
            self.arbitrate();
        }
        (self.n - start) as u32
    }

    /// Run up to `n` more global instructions (wasm/browser surface).
    pub fn run(&mut self, n: u32) -> u32 {
        let target = self.n.saturating_add(n as u64);
        self.run_to(target)
    }

    pub fn fault_string(&self) -> Option<String> {
        self.fault.as_ref().map(|(_, f)| format!("{:?}", f))
    }

    /// Compact status: [started*4, mpidr*4 (low32), pc*4 (low32),
    /// n*4 (low32), fault_core+1 (0 = none)].
    pub fn state(&self) -> Vec<u32> {
        let mut v = Vec::with_capacity(17);
        v.extend(self.started.iter().map(|&s| s as u32));
        v.extend(self.cpus.iter().map(|c| c.mpidr as u32));
        v.extend(self.cpus.iter().map(|c| c.pc as u32));
        v.extend(self.runners.iter().map(|r| r.n as u32));
        v.push(self.fault.map(|(c, _)| (c + 1) as u32).unwrap_or(0));
        v
    }
}
