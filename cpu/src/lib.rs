// pi-cpu: a small AArch64 interpreter for the pi3-emu bare-metal guests.
//
// Scope (M40 spike): integer + control flow + loads/stores, flat memory,
// zero-mapped MMIO with a PL011-TX console tap. No FP/NEON, no MMU, no
// exceptions — anything outside the subset faults cleanly (Fault) so the
// differential harness against unicorn.js catches coverage gaps instead of
// silently diverging.
//
// Endianness: little-endian throughout.

pub mod runner;
pub mod snapshot;
#[cfg(target_arch = "wasm32")]
pub mod wasm;
#[cfg(target_arch = "wasm32")]
pub mod jit_wasm;
#[cfg(not(target_arch = "wasm32"))]
pub mod jit;

// M118: env-gated trace flags, read ONCE. A `std::env::var` call is a
/// `getenv()` syscall-ish libc lookup; on the per-instruction step path
/// the `PI3_EL0TRACE` check alone cost ~10x the whole interpreter
/// (profiled: `Cpu::step -> std::env::_var -> getenv` dominated the
/// sampling profile). Cache every flag at first use; the env is set
/// before the process starts, so this is behavior-identical.
/// The same flags as one bitmask (built on first use). Each `flag()`
/// call is then one atomic load + a mask test — free enough for the
/// per-instruction step path.
fn flags() -> u64 {
    use std::sync::OnceLock;
    static MASK: OnceLock<u64> = OnceLock::new();
    *MASK.get_or_init(|| {
        let names = [
            "DMATRACE", "ICTRACE", "MBOXTAG", "MBOXTRACE", "PERIPHTRACE",
            "PI3_EL0TRACE", "PI3_EXCTRACE", "PI3_FAULTKIND", "PI3_HANDLERTRACE",
            "PI3_KTAIL", "PI3_MMIOTRACE", "PI3_PERMTRACE", "PI3_SVCTRACE",
            "PI3_THERMTRACE", "PI3_TIMERTRACE", "PI3_TLBAUDIT", "PI3_PTW",
            "PI3_POISON", "PI3_JITTRACE", "SDTRACE", "USBTRACE", "WWATCH", "PI3_VAWATCH", "PI3_DMAWATCH",
            "PI3_IPITRACE", "PI3_PCHIST", "PI3_PIOSTAT",
        ];
        let mut mask = 0u64;
        for (i, k) in names.iter().enumerate() {
            if std::env::var(k).is_ok() {
                mask |= 1u64 << i;
            }
        }
        mask
    })
}

/// One flag as a bit position — see `flags()`.
#[inline(always)]
fn vawatch_range() -> (u64, u64) {
    static R: std::sync::OnceLock<(u64, u64)> = std::sync::OnceLock::new();
    *R.get_or_init(|| {
        let v = std::env::var("PI3_VAWATCH").unwrap_or_default();
        let mut it = v.split(',');
        let b = u64::from_str_radix(it.next().unwrap_or("0").trim_start_matches("0x"), 16).unwrap_or(0);
        let l = u64::from_str_radix(it.next().unwrap_or("0").trim_start_matches("0x"), 16).unwrap_or(0);
        (b, l)
    })
}

/// PI3_PAWATCH is parsed once, like PI3_VAWATCH above. The old code called
/// std::env::var on EVERY RAM store while the watch was unarmed — the M118
/// per-instruction getenv pathology, one level down. Env is fixed at process
/// start, so caching is behavior-identical.
#[inline(always)]
fn pawatch_range() -> (u64, u64) {
    static R: std::sync::OnceLock<(u64, u64)> = std::sync::OnceLock::new();
    *R.get_or_init(|| {
        let v = std::env::var("PI3_PAWATCH").unwrap_or_default();
        let mut it = v.split(',');
        let b = u64::from_str_radix(it.next().unwrap_or("0").trim_start_matches("0x"), 16).unwrap_or(0);
        let l = u64::from_str_radix(it.next().unwrap_or("0").trim_start_matches("0x"), 16).unwrap_or(0);
        (b, l)
    })
}

fn flag(name: &str) -> bool {
    const NAMES: &[&str] = &[
        "DMATRACE", "ICTRACE", "MBOXTAG", "MBOXTRACE", "PERIPHTRACE",
        "PI3_EL0TRACE", "PI3_EXCTRACE", "PI3_FAULTKIND", "PI3_HANDLERTRACE",
        "PI3_KTAIL", "PI3_MMIOTRACE", "PI3_PERMTRACE", "PI3_SVCTRACE",
        "PI3_THERMTRACE", "PI3_TIMERTRACE", "PI3_TLBAUDIT", "PI3_PTW",
        "PI3_POISON", "PI3_JITTRACE", "SDTRACE", "USBTRACE", "WWATCH",
        "PI3_VAWATCH", "PI3_DMAWATCH", "PI3_IPITRACE", "PI3_PCHIST", "PI3_PIOSTAT",
    ];
    // Constant-folded when `name` is a literal: the compiler reduces the
    // index loop at compile time, so the runtime cost is one atomic load.
    let mut bit = usize::MAX;
    let mut i = 0;
    while i < NAMES.len() {
        if NAMES[i] == name {
            bit = i;
            break;
        }
        i += 1;
    }
    if bit == usize::MAX {
        return false;
    }
    flags() & (1u64 << bit) != 0
}

// M137 — executed-PC histogram (PI3_PCHIST).  The M136 instruction census
// showed one ~61 M-iteration kernel loop but could not name its function:
// raw opcode counts have no address.  This records, for every *executed*
// instruction (post-fetch, pre-exec), (a) the 64 KiB-aligned PC region,
// (b) the exact PC together with its raw word, and (c) the raw word itself.
// The tables are fixed-size direct-mapped arrays with short linear probing
// (no allocation, no hashing library) so the enabled path stays cheap;
// the disabled path is exactly one `flag()` atomic+mask per instruction.
// State lives here, NOT in Bus/Cpu — snapshot v3 and all guest-visible
// state stay byte-identical.  Native only: the JIT path calls exec()
// directly and is not counted (triage always runs the interpreter).
mod pchist {
    use std::sync::{Mutex, OnceLock};

    const PC_SLOTS: usize = 1 << 20;     // exact PCs (~25 MB)
    const WORD_SLOTS: usize = 1 << 18;  // distinct raw words (~4 MB)
    const REGION_SLOTS: usize = 1 << 14; // 64 KiB regions (~256 KB)
    const PROBE: usize = 8;

    #[derive(Clone, Copy)]
    pub(super) struct PcSlot { pub(super) pc: u64, pub(super) word: u32, pub(super) count: u64 }
    #[derive(Clone, Copy)]
    pub(super) struct WordSlot { pub(super) word: u64, pub(super) count: u64 }
    #[derive(Clone, Copy)]
    pub(super) struct RegionSlot { pub(super) base: u64, pub(super) count: u64 }

    pub(super) struct Hist {
        pub(super) pcs: Vec<PcSlot>,
        pub(super) words: Vec<WordSlot>,
        pub(super) regions: Vec<RegionSlot>,
        pub(super) total: u64,
        pub(super) misses: u64, // probe exhausted (table full) — total still counts
    }

    impl Hist {
        fn new() -> Self {
            Self {
                pcs: vec![PcSlot { pc: 0, word: 0, count: 0 }; PC_SLOTS],
                words: vec![WordSlot { word: 0, count: 0 }; WORD_SLOTS],
                regions: vec![RegionSlot { base: 0, count: 0 }; REGION_SLOTS],
                total: 0,
                misses: 0,
            }
        }
        pub(super) fn clear(&mut self) {
            for s in self.pcs.iter_mut() { s.count = 0; }
            for s in self.words.iter_mut() { s.count = 0; }
            for s in self.regions.iter_mut() { s.count = 0; }
            self.total = 0;
            self.misses = 0;
        }
    }

    static H: OnceLock<Mutex<Hist>> = OnceLock::new();

    #[inline(always)]
    fn hash(x: u64) -> usize {
        (x ^ (x >> 23)).wrapping_mul(0x9e37_79b9_7f4a_7c15) as usize
    }

    pub(super) fn hist() -> &'static Mutex<Hist> {
        H.get_or_init(|| Mutex::new(Hist::new()))
    }

    /// Called from `Cpu::step` only while PI3_PCHIST is set (see flags()).
    #[inline(always)]
    pub(super) fn record(pc: u64, word: u32) {
        let mut h = hist().lock().unwrap();
        h.total += 1;

        let mask = PC_SLOTS - 1;
        let mut i = hash(pc) & mask;
        let mut hit = false;
        for _ in 0..PROBE {
            let s = &mut h.pcs[i];
            if s.count == 0 {
                *s = PcSlot { pc, word, count: 1 };
                hit = true;
                break;
            }
            if s.pc == pc {
                s.count += 1;
                hit = true;
                break;
            }
            i = (i + 1) & mask;
        }
        if !hit { h.misses += 1; }

        let mask = WORD_SLOTS - 1;
        let mut i = hash(word as u64) & mask;
        let mut hit = false;
        for _ in 0..PROBE {
            let s = &mut h.words[i];
            if s.count == 0 {
                *s = WordSlot { word: word as u64, count: 1 };
                hit = true;
                break;
            }
            if s.word == word as u64 {
                s.count += 1;
                hit = true;
                break;
            }
            i = (i + 1) & mask;
        }
        if !hit { h.misses += 1; }

        let base = pc & !0xffff;
        let mask = REGION_SLOTS - 1;
        let mut i = hash(base) & mask;
        for _ in 0..PROBE {
            let s = &mut h.regions[i];
            if s.count == 0 {
                *s = RegionSlot { base, count: 1 };
                break;
            }
            if s.base == base {
                s.count += 1;
                break;
            }
            i = (i + 1) & mask;
        }
    }
}

/// PI3_PCHIST is set (flag read once, cached with every other trace flag).
pub fn pchist_enabled() -> bool { flag("PI3_PCHIST") }

/// Clear all histogram tables.  Call before a measurement run.
pub fn pchist_reset() {
    if pchist_enabled() {
        pchist::hist().lock().unwrap().clear();
    }
}

/// Total executed instructions counted while the histogram was active.
pub fn pchist_total() -> u64 {
    pchist::hist().lock().unwrap().total
}

/// Probe-exhaustion count (nonzero only if a table filled up).
pub fn pchist_misses() -> u64 {
    pchist::hist().lock().unwrap().misses
}

/// Top `n` 64 KiB-aligned PC regions as (base, count), descending.
pub fn pchist_top_regions(n: usize) -> Vec<(u64, u64)> {
    let h = pchist::hist().lock().unwrap();
    let mut top: Vec<(u64, u64)> = Vec::new();
    for s in h.regions.iter().filter(|s| s.count != 0) {
        insert_top(&mut top, (s.base, s.count), n, |e| e.1);
    }
    top
}

/// Top `n` exact PCs as (pc, raw_word, count), descending.
pub fn pchist_top_pcs(n: usize) -> Vec<(u64, u32, u64)> {
    let h = pchist::hist().lock().unwrap();
    let mut top: Vec<(u64, u32, u64)> = Vec::new();
    for s in h.pcs.iter().filter(|s| s.count != 0) {
        insert_top(&mut top, (s.pc, s.word, s.count), n, |e| e.2);
    }
    top
}

/// Top `n` raw instruction words as (word, count), descending.
pub fn pchist_top_words(n: usize) -> Vec<(u64, u64)> {
    let h = pchist::hist().lock().unwrap();
    let mut top: Vec<(u64, u64)> = Vec::new();
    for s in h.words.iter().filter(|s| s.count != 0) {
        insert_top(&mut top, (s.word, s.count), n, |e| e.1);
    }
    top
}

/// Top `n` exact PCs executing one specific raw word, as (pc, count).
pub fn pchist_top_pcs_for_word(word: u64, n: usize) -> Vec<(u64, u64)> {
    let h = pchist::hist().lock().unwrap();
    let mut top: Vec<(u64, u64)> = Vec::new();
    for s in h.pcs.iter().filter(|s| s.count != 0 && s.word as u64 == word) {
        insert_top(&mut top, (s.pc, s.count), n, |e| e.1);
    }
    top
}

/// Sum executed instructions whose PC lies in [start, end) — used to
/// attribute a whole kernel function (not just one hot word) to a cost.
pub fn pchist_count_range(start: u64, end: u64) -> (u64, u64) {
    let h = pchist::hist().lock().unwrap();
    let mut insns = 0u64;
    let mut pcs = 0u64;
    for s in h.pcs.iter().filter(|s| s.count != 0 && s.pc >= start && s.pc < end) {
        insns += s.count;
        pcs += 1;
    }
    (insns, pcs)
}

fn insert_top<T: Copy>(v: &mut Vec<T>, item: T, n: usize, key: impl Fn(&T) -> u64) {
    if n == 0 { return; }
    let k = key(&item);
    let pos = v.partition_point(|e| key(e) >= k);
    if pos < n {
        v.insert(pos, item);
        if v.len() > n { v.truncate(n); }
    }
}

pub const RAM_SIZE: u64 = 0x400000;
// M56 Linux track: 512 MB guest RAM (matches qemu raspi3ap `-m 512M`).
// The 4 MB default cannot hold the 22 MB kernel8.img + DTB + initramfs.
// Expanded conditionally at load: `ram_size()` returns 512M once
// `linux_mode` is set by `load_linux()`, else the legacy 4M (all goldens,
// fuzzers, upython suites, and the wasm demo keep exact legacy behavior).
pub const LINUX_RAM_SIZE: u64 = 0x20000000;
pub const UART0: u64 = 0x3f201000;
pub const TMR_BASE: u64 = 0x3f003000;
pub const GPIO_BASE: u64 = 0x3f200000;
pub const UART1_BASE: u64 = 0x3f215000; // mini UART (TX tap only)
pub const I2C_BASE: u64 = 0x3f804000; // BSC master + host sensor slave
pub const SPI_BASE: u64 = 0x3f204000; // SPI0 master + host flash slave
pub const MBOX_BASE: u64 = 0x3f00b880; // VideoCore mailbox + framebuffer
pub const MMU_CTL: u64 = 0x3f00d000; // host-assisted MMU window (compat)
pub const DMA_BASE: u64 = 0x3f007000; // DMA ch0 + ENABLE extension
pub const DMA_ENABLE_PAGE: u64 = 0x3f00e000; // ENABLE lives here (facade maps the page)
pub const PWM_BASE: u64 = 0x3f20c000; // PWM FIFO-mode + audio samples
pub const SMP_BASE: u64 = 0x3f202000; // SMP spin-table mailbox (host-arbitrated)
/// M75 sdhost (BCM2835 SD host controller, 0x3F202000, 4K): register
/// map + bit defs verbatim from scripts/.build/qemu-wasm
/// (hw/sd/bcm2835_sdhost.c — itself the QEMU port of the Arasan-derived
/// BCM2835 block): SDCMD+0x00/SDARG+0x04/SDTOUT+0x08/SDCDIV+0x0C/
pub const SDHOST_BASE: u64 = 0x3f202000;
pub const SD_BASE: u64 = 0x3f300000;
// M30 windows (periphs/debug guests): HW RNG + temp (shared block),
// clock manager, I2S/PCM, BSC0, AUX mini-UARTs 2-5, DWC2 USB (SNPSID +
// DONE only — no full OTG model).
pub const RNG_BASE: u64 = 0x3f104000;
/// M117: bcm2837-the (DT soc/thermal@7e212000, reg size 8).
pub const THERMAL_BASE: u64 = 0x3f212000;
pub const CLK_BASE: u64 = 0x3f100000;
// M74c clock-manager extension (execution-proven 2026-09-19): the 7.6B
// fault walks VA 0xffffffc0097bd100/200 -> PA 0x3f1021xx (same L3 page,
// 0x6800003f102713) — the bcm2835 clock driver (clk-bcm2835, probed
// after the 5.6B breakthrough) reads its registers through a second
// 4K window at 0x3f102000, NOT the M30 CLK_BASE page at 0x3f100000.
// The M30 zero-window covered only the single CLK_BASE page, so the
// driver faulted UnmappedData on its first register read. Cover the
// whole 0x3f100000..0x3f103000 clock block (CM + A2W + genlock-adjacent
// regs the driver scans); reads zero, writes absorb — same honesty as
// the other untouched M30 windows.
pub const CLK_LEN: u64 = 0x3000;
// M74d peripheral umbrella (execution-proven 2026-09-19): the 6.69B
// fault stores to PA 0x3f00604c (VA 0xffffffc0096dd04c, L3 page
// 0x6800003f006713) — the dwc_otg driver's MPHI/peripheral init
// (hcd_init_fiq path, "MPHI regs_base" in the tail) touching the
// 0x3f006000 USB-MPHI window, which no model covers. Same class as
// M74c: unmodeled peripheral register file. Cover the whole
// 0x3f000000..0x3f300000 peripheral span the Linux DT maps (everything
// below the SDHCI block at 0x3f300000 that isn't a modeled window):
// reads zero, writes absorb. EXTENDED 2026-09-19 (execution-proven):
// the 6.71B fault reads PA 0x3f212004 (VA 0xffffffc0096fd004, L3 page
// 0x6800003f212713) — the bcm2835_thermal driver's tsens register
// (tail: "Clock tsens running at 0 Hz"). The thermal driver IS in the
// oracle blacklist but the blacklist only skips its INITCALL — the
// driver's registers still get touched through the shared
// 0x3f212000 thermal window by a live path. Same umbrella class:
// cover through 0x3f300000 (up to SDHCI which IS modeled).
// Modeled windows keep priority (checked first); this arm only
// catches the gaps. Census bucket = misc (same as the other M30
// zero-windows).
pub const PERIPH_BASE: u64 = 0x3f000000;
pub const PERIPH_LEN: u64 = 0x300000;
pub const I2S_BASE: u64 = 0x3f203000;
pub const I2C0_BASE: u64 = 0x3f205000;
pub const UART2_BASE: u64 = 0x3f216000;
pub const UART3_BASE: u64 = 0x3f217000;
pub const UART4_BASE: u64 = 0x3f218000;
pub const UART5_BASE: u64 = 0x3f219000;
pub const USB_BASE: u64 = 0x3f980000;
pub const USB_LEN: u64 = 0x40000;
pub const IC_BASE: u64 = 0x3f00b200;
/// Magic cell for host-assisted IRQ resume (mirrors the facade's
/// IC_BASE+0x2C protocol): the vector glue writes nonzero, the harness
/// resumes the saved PC and clears the flag.
pub const IC_IRQ_RET: u64 = IC_BASE + 0x2c;
// Default-mapped windows with no active model (mirrors the facade
// constructor): the MBOX page (mailbox regs + IC ride-along + SD_PRESENT,
// all zero cells) and the local-block page (zeros). Data accesses outside
// {RAM, UART0, TMR, GPIO, MBOX page, LOCAL} fault like the unicorn core
// (UnmappedData) instead of zero-mapping — the debug guest depends on it.
pub const MBOX_PAGE: u64 = 0x3f00b000;
pub const LOCAL_BASE: u64 = 0x40000000;
/// SD-card presence flag (host extension word): the card is always
/// attached (the disk lives in this model), like the facade with
/// attachSdhci(). Checked before the IC window (it rides inside it).
pub const SD_PRESENT: u64 = MBOX_PAGE + 0xff0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fault {
    Illegal(u32),
    UnmappedFetch(u64),
    UnmappedData(u64),
    /// Stage-1 translation fault (bad descriptor/range during the walk).
    Translation(u64),
    /// Stage-1 PERMISSION fault: the descriptor exists but denies the
    /// access (AP[2:1] = 00/01 = EL1-only, or 10 = read-only against a
    /// store). M113-TRUE: without this the core never faults a write to a
    /// read-only mapping, so Linux never takes the COW path and the guest
    /// writes straight into shared page-cache pages — the exact mechanism
    /// that let one physical page end up mapped at both busybox's .bss and
    /// the glibc heap, corrupting `ptmalloc_initialized` (see the `tlb_tag`
    /// doc comment). Carries the faulting VA.
    Permission(u64),
    /// Synchronous data abort DELIVERED to the guest vector (M93):
    /// step() took the EL1h/EL0 sync vector instead of returning the
    /// fault. Carries the fault VA. The runner/harness treat this as
    /// Ok-progress (the guest handler runs), NOT as a stop.
    DataAbort(u64),
    /// M100 EL0t catch-all TRAP (linux_mode only): the kernel's EL0t
    /// trampoline page (+0x400: ADRP/ADD/LDR/B/RET sequences the
    /// interpreter has no arm for) trapped instead of executing.
    /// Carries the faulting VA (= pc). Like DataAbort, the runner
    /// treats it as Ok-progress (the vector handler runs next chunk).
    /// Bare-metal guests never take the EL0t vector (cur_el stuck 1),
    /// so no golden moves.
    El0Trap(u64),
}

/// S0 (4-core groundwork): one wasm-JIT micro-TLB per core. The wasm JIT
/// emitter is BINARY-COUPLED to this layout: gen @ +0, 128 tags @ +8..+1032,
/// 128 deltas @ +1032..+2056 (the emitter computes a slot's delta as
/// `ENT + 1024` where ENT = +8+8*slot). Do not reorder or add padding.
#[cfg(target_arch = "wasm32")]
#[repr(C)]
struct Utlb {
    gen: u64,
    tag: [u64; 128],
    delta: [i64; 128],
}
#[cfg(target_arch = "wasm32")]
const _: () = {
    assert!(core::mem::size_of::<Utlb>() == 2056);
    assert!(core::mem::offset_of!(Utlb, gen) == 0);
    assert!(core::mem::offset_of!(Utlb, tag) == 8);
    assert!(core::mem::offset_of!(Utlb, delta) == 1032);
};

/// Fixed number of per-core slots. `ncores` (default 1) says how many are
/// live; all four exist so `pe()` can index safely while multicore is
/// brought up in later stages.
const CORE_SLOTS: usize = 4;

/// Generate the active-core accessor pair for a banked scalar. `$field` is
/// the legacy scalar shim (kept for cross-module field access); `$bank` is
/// the real per-core storage, indexed with `pe()`. Every write mirrors into
/// the shim so host readers are always current.
macro_rules! bank_acc {
    ($get:ident, $set:ident, $field:ident, $bank:ident, $t:ty) => {
        #[inline(always)]
        fn $get(&self) -> $t {
            self.$bank[self.pe()]
        }
        #[inline(always)]
        fn $set(&mut self, v: $t) {
            let p = self.pe();
            self.$bank[p] = v;
            self.$field = v;
        }
    };
}

pub struct Bus {
    mem: Vec<u8>,
    pub console: Vec<u8>,
    /// M56 Linux track: once `load_linux()` runs, RAM expands to 512M
    /// and `ram_size()` (not the `RAM_SIZE` const) gates every range
    /// check. New code must use `in_ram()`; legacy `is_ram()` stays
    /// for the 4M goldens. Public: the runner's M61 cntp gate needs it
    /// (bare-metal guests keep raw-compare delivery; Linux needs the
    /// local-enable gate).
    pub linux_mode: bool,
    /// Browser-only quiet boot (loglevel=1) to avoid DOM churn from the
    /// kernel's multi-MB printk stream. Native triage leaves it false.
    pub linux_quiet: bool,
    /// S3 opt-in: use 4-core bootargs (BOOTARGS with `maxcpus=1` removed)
    /// so the kernel brings up all four spin-table secondaries. Default
    /// false — the single-core 20M pin must stay byte-identical. Set only
    /// by `Runner4::set_smp_bootargs` / `PiEmu4::set_smp_bootargs` / triage4.
    pub linux_smp_bootargs: bool,
    /// The exact bootargs string written into DTB /chosen (diagnostic).
    pub bootargs_text: String,
    /// S0: number of live cores. Defaults to 1 — this milestone is a PURE
    /// REFACTOR and no code here ever raises it. Later stages set it before
    /// running a multicore guest. Never > CORE_SLOTS.
    pub ncores: usize,
    /// S0: the core whose state the scalar MMU/timer/IRQ shims expose.
    /// `Cpu::step` calls `set_active_core(core_id)` at entry, so with the
    /// default single core this is always 0 and every golden is unchanged.
    active_core: usize,
    // System-timer model (BCM2837 0x3F003000), mirroring the host facade:
    // compares pulled from the window, match-pending latched with crossed
    // flags, CS writes absorbed as keep-masks (the model's inverted W1C —
    // same convention the bare-metal guests use), DONE parks the guest.
    // Time is virtual and integer-exact: vt_us advances per chunk as
    // chunk_insns * 1e6 / vt_ips (exact when the harness slice divides
    // evenly — see test/cpu-diff.mjs); vt_ips == 0 disables the clock
    // (CLO reads 0, legacy behavior for timer-less guests).
    // The 4K timer window has its own backing store; CLO/CHI read derived
    // values (writes ignored), everything else behaves like RAM cells.
    tmr_mem: Vec<u8>,
    pub vt_ips: u64,
    vt_us: u64,
    tmr_compares: [u32; 4],
    tmr_pending: u32,
    tmr_crossed: [bool; 4],
    tmr_last_cs: u32,
    pub tmr_done: bool,
    // GPIO model (BCM2837 0x3F200000, bank 0 only — mirrors the facade's
    // gpio.js): output latch from GPSET/GPCLR, host-driven inputs in
    // `gpio_in` (bitmask, set by the harness between chunks), edge events
    // in `gpio_eds` (W1C), enable cells for the 6 EV reg pairs. Edges are
    // evaluated in sync_out from input transitions, exactly like the
    // facade (level changes while the enable is live; pressing once at
    // boot with no enable armed records nothing).
    pub gpio_in: u32,
    gpio_prev_in: u32,
    gpio_out: u32,
    gpio_eds: u32,
    /// GPFSEL0-5 backing (real BCM2837: function-select is R/W; the
    /// old facade echoed it via window RAM, so guests/tests read back
    /// what they wrote).
    gpio_fsel: [u32; 6],
    // EV-reg cells indexed (off-0x4C)/4 over 0x4C..=0x8C (reserved gaps
    // included as harmless cells, like window memory); pair p bank b
    // lives at [0,3,6,9,12,15][p]+b (REN/FEN/HEN/LEN/AREN/AFEN).
    gpio_en: [u32; 17],
    // Legacy IC (0x3F00B200 — mirrors ic.js + upstream irq-bcm2835.c):
    // ENABLE accumulates, DISABLE clears, PENDING reads show line&enabled.
    // Register layout (upstream reg_enable[] = {0x18, 0x10, 0x14},
    // reg_disable[] = {0x24, 0x1C, 0x20}: bank-0 enable is at +0x18,
    // NOT +0x10 — the old code had no bank-0 enable at all, so the
    // mailbox driver's bank-0 bit-1 enable never latched and the MAIL0
    // IRQ line never raised: every firmware transaction timed out at
    // 3.4s, proven by ICWR-trace showing only +0x10/+0x14 writes).
    ic_en0: u32,
    ic_en1: u32,
    ic_en2: u32,
    /// Set by a nonzero write to IC_IRQ_RET; the harness consumes it to
    /// resume the saved PC (host-assisted delivery protocol).
    pub irq_ret_pending: bool,
    // PL011 UART0 (0x3F201000 — mirrors uart0.js): config cells the guest
    // reads back, a 16-deep RX FIFO the harness fills, derived FR/RIS/MIS.
    // RIS.TXINTR is always set (TX never fills); the IRQ line is
    // RXINTR/TXINTR masked by IMSC, gated on UARTEN|RXE (CR bit0|bit9).
    uart0_cr: u32,
    uart0_lcrh: u32,
    uart0_ibrd: u32,
    uart0_fbrd: u32,
    uart0_imsc: u32,
    pub uart0_rx: Vec<u8>,
    /// M60 MMIO-write census (Linux bring-up oracle, zero-cost when off):
    /// counts guest writes per device window (UART/TMR/GPIO/IC/MBOX/SD/
    /// LOCAL/MINIUART/I2C/SPI/PWM/SMP/MMU/RNG+/USB), incremented in
    /// `write()` only while `mmio_census` is set. Proves device silence
    /// by execution (e.g. "UART MMIO writes == 0 at 21M" = kernel has
    /// not reached earlycon, not "hook missed it").
    pub mmio_census: bool,
    pub census_uart: u64,
    pub census_tmr: u64,
    pub census_gpio: u64,
    pub census_ic: u64,
    pub census_mbox: u64,
    pub census_sd: u64,
    pub census_local: u64,
    pub census_miniuart: u64,
    pub census_i2c: u64,
    pub census_spi: u64,
    pub census_pwm: u64,
    pub census_smp: u64,
    pub census_mmu: u64,
    pub census_misc: u64,
    // Stage-1 MMU state (EL1, 4K granule). Written by the Cpu's MSR arm
    // (translation runs inside bus.read/write/fetch, which need them
    // there). Permissions/AF/MAIR are NOT modeled — everything the
    // guests map is full-access Normal-equivalent RAM/MMIO.
    pub mmu_sctlr: u64,
    pub mmu_tcr: u64,
    pub mmu_ttbr0: u64,
    pub mmu_ttbr1: u64,
    pub mmu_mair: u64,
    /// M97 PAR_EL1 latch (AT S1E1R result for the kernel's spurious-
    /// fault check): F=bit0 (0=spurious/success, 1=fail), FST=bits[6:1]
    /// on failure. Written by the AT arm, read by MRS PAR_EL1.
    pub par_el1: u64,
    // M73 TLB (same semantics, pure speedup): caches VA-page → PA-page
    // for 4K pages AND 2M/1G blocks (page offset re-planted per
    // access). The kernel's TTBR0/TTBR1 tables are written once at
    // early boot and never modified after (no TLB invalidation modeled
    // anywhere — if a guest ever rewrites live tables, entries go
    // stale; no in-tree guest does: mva/mmu write tables BEFORE
    // SCTLR.M, the kernel builds its tables once). Keyed on
    // (va>>12) + half + (ttbr0, tcr.t0sz, ttbr1, tcr.t1sz, sctlr.M,
    // loose) generation — any regime change invalidates wholesale.
    // 256-entry direct-mapped (index = VPN mod 256); hit = two array
    // reads, no walk. Miss walks once and fills.
    //
    // M113-TRUE (Linux corruption root cause): the tag MUST be an
    // EXACT test of (VPN+half, generation) — two fields compared
    // separately. The previous single-field scheme folded the
    // generation in arithmetically:
    //     tag = vpn ^ (hi << 56) ^ gen ^ gen.wrapping_mul(PHI)
    // and tested `tlb_tag[slot] == tag`. That is NOT injective in
    // (vpn, gen): a lookup at generation G2 falsely matches a stale
    // entry cached at G1 whenever the two VPNs differ by exactly
    // f(d) = d ^ (d*PHI) with d = G1^G2, which happens for a large
    // fraction of generation pairs (f(d) lands in VPN range ~1/4096
    // of the time, and ~1/256 of those share the direct-mapped slot).
    // Proven live on the 7B Linux boot: a guest memset wrote through
    // VA 0x2fafd000 and landed on PA 0x1773000 — the SAME physical
    // page busybox's .bss (VA 0x61A000) was mapped at (identical L3
    // descriptor 0x160000001773fc3 in both) — so the zeroing cleared
    // glibc's `ptmalloc_initialized` flag (busybox .bss 0x61AC08),
    // ptmalloc_init re-ran, reset main_arena.top to the dummy
    // unsorted_bin sentinel while last_remainder was non-zero, and
    // the very next malloc died with "malloc(): corrupted top size".
    // VPN+hi is injective in `vpn` itself (hi is bit 55 of va = bit 43
    // of vpn), so `tlb_tag` holds the raw VPN and `tlb_tgen` the
    // generation, each compared for equality — no mixing, no folding.
    tlb_tag: [u64; 256],
    tlb_tgen: [u64; 256],
    tlb_pa: [u64; 256],
    /// M113-TRUE: descriptor access-permission bits (AP[2:1] << 1 | AF)
    /// cached beside the translation so `read`/`write` can raise the
    /// `Permission` fault without re-walking. Packed: bit2..1 = AP,
    /// bit0 = AF. Default 0b111 = AP=11 (EL0 read/write, AF set) so an
    /// unpopulated slot never invents a fault.
    tlb_ap: [u8; 256],
    tlb_gen: u64,
    /// wasm-JIT micro-TLB: gen at offset 0, then 128 entries of
    /// [tag u64, delta i64] (tag = exact VPN+half, delta = PA-page -
    /// VA-page). Generated wasm probes this inline and calls
    /// pi3_tlb_fill on a miss; every guard failure falls back to the
    /// interpreter. wasm-only so native binaries/goldens are untouched.
    #[cfg(target_arch = "wasm32")]
    jit_utlb_gen: u64,
    #[cfg(target_arch = "wasm32")]
    jit_utlb_tag: [u64; 128],
    #[cfg(target_arch = "wasm32")]
    jit_utlb_delta: [i64; 128],
    /// Current exception level of the executing context (0 = EL0, 1 =
    /// EL1), written by `Cpu::step` so `read`/`write` can apply the
    /// EL0-only part of the AP rules. Defaults to 1 (EL1) so bare-metal
    /// probe/harness code that calls Bus::read/write directly keeps the
    /// old (no-permission) behaviour.
    pub cpu_el: u8,
    /// True when the LAST `translate()` resolved through the TLB or a
    /// page-table walk (i.e. `tlb_ap[slot]` is meaningful for that VA).
    /// False after the MMU-off and device-window identity fast paths, so
    /// `perm_denied` can never consult a stale slot for an MMIO access.
    // ARM arch timer (CNTP + CNTV, 19.2 MHz like the Pi 3): the counter follows
    // the facade's float virtual-time replica exactly (virtualUs_f +=
    // (n/ips)*1e6 per chunk, cntpct = floor(us*19.2)) so compare matches
    // fire on the same chunk on both sides. TVAL writes latch
    // cval = cntpct + val; CTL bit 0 enables. CNTV (virtual timer,
    // {..,14,3,..}) has INDEPENDENT backing (M60: the kernel programs
    // CNTV first at +145.9M; sharing one cval/ctl made CNTV's disable
    // clobber CNTP's later program — proven by execution: cntp_line
    // stuck true from 145908736 with DAIF set, faulting the smp-
    // processor-id slow path at 149748056).
    pub cntpct: u64,
    pub cntp_cval: u64,
    pub cntp_ctl: u32,
    /// M117 CNTP_CTL_EL0 bit 2 = ISTATUS — a real status LATCH, not a
    /// derived "counter >= cval" test. DDI0487: hardware sets it when
    /// the (enabled) counter reaches CVAL; software CLEARS it by
    /// writing 1 (Linux `ARCH_TIMER_CNTP_ISTATUS` = 1<<2, used by
    /// arm_generic_timer's `write_sysreg(irq_acks, CNTP_CTL_EL0)`).
    /// The old model derived it from `cntpct >= cval` and let the
    /// store keep bit 2 INERT, so the source latched on after the
    /// FIRST compare and never dropped. That starves the local
    /// block's `ffs(stat)-1` dispatch (irq-bcm2836.c handles exactly
    /// ONE source per entry, the LOWEST set bit): with bit 1 pinned
    /// high, bit 8 (GPU: mailbox/DMA/sdhost) was never dispatched —
    /// the guest read LOCAL+0x60=0x102 forever with zero IC-bank reads
    /// and the DMA completion IRQ could never be acked (mmc -110).
    pub cntp_istatus: bool,
    /// M117: the current CVAL match already fired. ISTATUS is an EVENT
    /// latch (hardware sets it on the counter/CVAL match), not a level:
    /// after software clears it, it must NOT re-assert until CVAL is
    /// reprogrammed (or the counter passes it again). Level-derivation
    /// here made every ack a no-op and the source latched forever.
    cntp_fired: bool,
    cntv_cval: u64,
    cntv_ctl: u32,
    vt_us_f: f64,
    // SDHCI (0x3F300000 — mirrors sdhci.js PIO mode): ARG/CMD/RESP cells,
    // 512-byte staging buffer, IRPT with CMD_COMPLETE, and a sector disk
    // built by make_disk() (byte-exact port of the facade's FAT12 image;
    // grows on CMD24 up to 32 sectors, like the model).
    sd_arg: u32,
    sd_cmd: u32,
    sd_resp0: u32,
    sd_stage: [u8; 512],
    sd_irpt: u32,
    sd_disk: Vec<[u8; 512]>,
    /// DONE host-extension latch (guest writes SD+0x54, like TMR_DONE):
    /// the write is absorbed (no readable cell), so the flag carries it.
    sd_done: bool,
    // AUX mini UART (0x3F215000 — mirrors uart1.js): window backing
    // (the facade's window IS RAM: guest writes persist, the host
    // overwrites ENABLES/LSR/IO every slice), enable latch, TX pulse
    // cell, and the "[u1] " line-tag state.
    uart1_back: [u32; 64],
    uart1_enabled: bool,
    uart1_line_start: bool,
    // M30 windows (periphs/debug guests — mirrors rng.js, clockmgr.js,
    // i2s.js, uart25.js, usb.js): RNG CTRL latch (DATA reads a fixed
    // 45.0 C like the temp model), AUX mini-UART 2-5 window backing +
    // enable latches (LSR served live), USB DWC2 OTG core (M67: full
    // register file + host channels + IRQ line; see usb_* fields).
    // CLK/I2S/I2C0 are zero windows (absorbing, like the
    // facade's untouched windows).
    rng_ctrl: u32,
    /// TRIAGE: last MMIO-read address logged (dedupes the trace stream).
    mio_last: u64,
    /// M117 RNG word-count in the output FIFO + generator state. The
    /// M30 stub returned a fixed 45000 for STATUS, so bits 27:24
    /// (WORDS AVAILABLE) read 0 forever and bcm2835_rng_read's
    /// `while (!num_words) { usleep_range(34,136); }` looped 7352x per
    /// read — rngd then burned ~30% of the CPU and its hrtimer sleeps
    /// starved the mmap_lock that init's page-fault handler needs
    /// (init never got past `_start`'s `ldr x1,[sp]`).
    rng_avail: u8,
    rng_seed: u32,
    /// M117 TSENSCTL latch (bcm2835_thermal writes CTRL/THOLD/RSTB).
    therm_ctl: u32,
    uart25_back: [[u32; 64]; 4],
    uart25_enabled: [bool; 4],
    usb_done: bool,
    // M67 DWC2 OTG core state (0x3F980000, 0x11000 bytes — mirrors
    // QEMU hcd-dwc2.c reset values + Linux drivers/usb/dwc2/hw.h bit
    // defs, and ports the old facade src/usb.js state machine):
    // - glb: GOTGCTL/GOTGINT/GAHBCFG/GUSBCFG/GRSTCTL/GINTSTS/GINTMSK/
    //   GRXFSIZ/GNPTXFSIZ/GNPTXSTS/GI2CCTL/GPVNDCTL/GGPIO/GUID/GSNPSID/
    //   GHWCFG1-4/GLPMCFG/GPWRDN/GDFIFOCFG/GADPCTL shadow cells.
    // - host: HPTXFSIZ/HCFG/HFIR/HFNUM/HPTXSTS/HAINT/HAINTMSK/HPRT0.
    // - 8 host channels (DWC2_NB_CHAN=8): HCCHAR/HCSPLT/HCINT/HCINTMSK/
    //   HCTSIZ/HCDMA/HCDMAB cells (HCTSIZ/HCDMA latched for DMA).
    // - frame counter + SOF throttle (HFNUM advances per sync_out;
    //   SOF bit pulses every 8th tick like the facade).
    // Guests verified against this model: periphs/debug (GSNPSID),
    // usb/eth demo guests (core bring-up + IRQ + channels), and the
    // Linux dwc2 driver (probe without the initcall blacklist).
    usb_glb: [u32; 28],
    usb_hreg0: [u32; 17],
    usb_hch: [[u32; 8]; 8],
    usb_frame: u32,
    usb_sof_ticks: u32,
    usb_hprt_conn: bool,
    /// LAN7800 (Pi 3 B+ onboard ethernet, usb424:7800 on the DTB's
    /// usb-port@1 tree): USB-device-side model behind the DWC2 host.
    /// Fixed MAC b8:27:eb:de:ad:be (matches the 0x10003 mailbox tag
    /// reply + DTB-less firmware default), link always up 1000 Mb/s
    /// full duplex, RX queue fed by the harness (browser), TX queue
    /// drained to the harness. Driver-visible via standard USB
    /// control/bulk transfers on the host channels (see usb_xfer).
    usb_mac: [u8; 6],
    usb_link_up: bool,
    usb_rx: Vec<u8>,
    usb_tx: Vec<u8>,
    /// Pending control SETUP packet (latched by the EP0/OUT xfer==8
    /// setup-stage absorb above; consumed by the following EP0
    /// data/status stage). Real stacks move setup through the FIFO;
    /// pi-cpu has no FIFO model, so the latch carries it.
    usb_setup: [u8; 8],
    usb_setup_valid: bool,
    /// Last transmitted frame (bulk-OUT payload) for the eth-guest
    /// loopback read (see the IN arm above). Real hardware would put
    /// it on the wire; with no harness input queued, echoing it lets
    /// the demo verify the full TX->RX path deterministically.
    usb_loopback: Vec<u8>,
    // I2C window backing (DLEN/A/FIFO/DONE cells; C/S are computed).
    // I2C window backing (DLEN/A/FIFO/DONE cells; C/S are computed).
    i2c_back: [u32; 32],
    i2c_pub_c: u32,
    i2c_pub_s: u32,
    spi_pub_cs: u32,
    // I2C/BSC (0x3F804000 — mirrors i2c.js): ST rising edge (detected
    // synchronously on C writes, equivalent to the facade's slice
    // diff), slave register + 0x68 sensor, 4-byte FIFO backing.
    i2c_c: u32,
    i2c_sdone: bool,
    i2c_dlen: u32,
    i2c_addr: u32,
    i2c_counter: u32,
    i2c_reg: u32,
    i2c_resp: [u8; 4],
    i2c_fifo: [u8; 4],
    // SPI0 (0x3F204000 — mirrors spi.js): TX/RX queues with the JEDEC
    // flash slave, TA edge handling on CS writes, 4-byte FIFO backing.
    spi_tx: Vec<u8>,
    spi_rx: Vec<u8>,
    spi_cmd: u8,
    spi_ta: bool,
    spi_sdone: bool,
    spi_fifo: [u8; 4],
    // Last guest CS write since publish (the facade window is RAM: a
    // same-slice write-then-read observes the written value, e.g. the
    // TA write followed by the DONE poll; cleared on publish).
    spi_cs_dirty: Option<u32>,
    /// DONE host-extension latch (guest writes SPI+0x54, like TMR_DONE):
    /// absorbed like other unlisted cells, so the flag carries it.
    spi_done: bool,
    // VideoCore mailbox (0x3F00B880 — mirrors main.js mboxProcess +
    // fbTag): multi-shot property requests (the fb guest sends all six
    // tags in one buffer; the kernel sends one request per driver probe,
    // M61: no changed-value gate — the kernel reuses one buffer address
    // per probe — and mbx_pending (the publish flag) drives the STATUS
    // snapshots. The kernel-path STATUS cells (+0x18 MAIL0_STA / +0x38
    // MAIL1_STA) serve the live EMPTY bit; the legacy cells (+0x04 /
    // always-clear +0x18-legacy) keep the fb/shell/debug goldens pinned.
    // First-cut traps, all execution-proven: (1) the +0x14 MAIL0_SENDER
    // latch never saw the kernel's +0x20 writes (mbox census ~1 while
    // the driver timed out); (2) the MAIL1 word is a VC BUS address
    // (mask 0x3FFFFFFF: 0xdc02/060008 -> PA 0x1c02/060000); (3) the
    // hardwired +0x38=0 meant EMPTY-always so the driver's MAIL1_STA
    // poll never saw its reply collected. Framebuffer geometry exposed
    // for the browser canvas blit. mbx_* cells are pub for the M61
    // triage probe (mailbox buffer dump).
    pub mbx_pending: bool,
    pub mbx_addr: u32,
    pub mbx_last_write: u32,
    pub mbx_pub_read: u32,
    pub mbx_pub_status: u32,
    // MAIL0_CNF interrupt-enable latch (M61 IRQ path): the mailbox
    // driver writes IHAVEDATAIRQEN (bit 0) at probe (bcm2835_startup)
    // and clears it at shutdown; while set, a pending reply raises the
    // bank-0 bit-1 line so the IRQ handler drains MAIL0_RD (the real
    // completion path — the driver never polls STATUS).
    mbx_cnf_irqen: bool,
    /// M61 drain-watch edge state (see Runner::mbox_drains): last gated
    /// mailbox-line level observed at a chunk boundary. Only maintained
    /// while `mbox_drain_log` is set; the runner owns the log itself.
    pub mbox_prev_live: bool,
    /// M61 drain-watch enable (zero-cost when off): set by triage probes
    /// that need proof of MAIL0 drains by execution.
    pub mbox_drain_log: bool,
    /// M63 PA write-watch (zero-cost unless armed): when `wwatch_on` is
    /// set, any RAM store overlapping `wwatch_pa..+wwatch_len` emits a
    /// `WWATCH` trace line with the store's own `size`/`val` and the
    /// value already there. The CALLER (Cpu::step, which owns the guest
    /// pc) appends the pc — see the `WWATCH` site there.
    /// `wwatch_hits` counts watch log lines so step emits the pc tag
    /// ONLY on steps that actually hit (exact volume, no flood).
    pub wwatch_on: bool,
    pub wwatch_pa: u64,
    pub wwatch_len: u64,
    pub wwatch_hits: u64,
    /// M117 TLB AUDIT (env `PI3_TLBAUDIT`, zero-cost off): on every
    /// TLB hit, ALSO run the full walk and compare PA *and* permissions.
    /// Any mismatch means we served a stale translation. A 2.6 B
    /// instruction Linux boot recorded 0 — the walk and the cache agree
    /// everywhere in practice, which is why `test/mmu-tlb.mjs` pins the
    /// synthetic cases instead.
    pub tlb_audit: bool,
    pub tlb_audit_mismatch: u64,
    // Local-block per-core timer/mailbox control cells (M61 IRQ path):
    // LOCAL_TIMER_INT_CONTROL0 (+0x40, core 0): low 4 bits = per-core
    // arch-timer IRQ enables (bit1 = CNTPNSIRQ — the timer the kernel's
    // clocksource tick uses); LOCAL_MAILBOX_INT_CONTROL0 (+0x50, core 0):
    // low 4 bits = per-mailbox IRQ enables (unused by the mailbox
    // driver — its completion arrives via the legacy IC bank-0 GPU
    // chain, not the local mailbox lines — so latched, never consulted).
    // Upstream: irq-bcm2836.c. Unknown bits absorbed (FIQ halves, core
    // 1..3 strides — single core 0 only).
    local_timer_ctl0: u32,
    local_mbox_ctl0: u32,
    // Local-block GPU routing latch (M61 IRQ path): GPU_ROUTING at
    // LOCAL+0x0C (upstream ARM_LOCAL_GPU_INT_ROUTING; the kernel writes
    // 0x0 at boot — proven by LOCALWR trace — which routes GPU IRQs to
    // the legacy IC's bank-0 path that the chained handler serves).
    // Nonzero would steer them elsewhere (FIQ/local); only 0x0 is
    // modeled, other values are latched and ignored.
    local_gpu_routing: u32,
    fb_w: u32,
    fb_h: u32,
    fb_depth: u32,
    fb_pitch: u32,
    fb_ready: bool,
    // DMA ch0 (0x3F007000 + ENABLE page — mirrors main.js syncDmaOut/In
    // + dma.js): full window backing (the facade windows ARE RAM:
    // guest writes persist and read back until sync overwrites); END/INT
    // latch on chain completion at sync_in; CS reads serve backing (the
    // publish overwrites it every sync_out, so ACTIVE never echoes back
    // past a boundary — same as the facade). M76: dma_back is 1024
    // words so all 16 channels (0x100 stride) fit; the old 256-word
    // backing silently dropped channel 4+ CONBLK writes (idx 257+
    // out of range → write vanished, dma_chains=0 across 8.8B).
    dma_back: [u32; 1024],
    dma_en_back: [u32; 256],
    dma_end: bool,
    dma_int: bool,
    /// M76 per-channel END/INT latches (the old shared dma_end/
    /// dma_int OR-ed all channels into ch0's bit; channel 4's IRQ
    /// needs its own bit 20). dma_end/dma_int stay as shared ORs
    /// for the publish path + legacy readers.
    dma_end_ch: [bool; 16],
    dma_int_ch: [bool; 16],
    /// M76s per-channel guest-ACK flag (INT written by the guest;
    /// the publish's INT never sets this).
    dma_ack_ch: [bool; 16],
    dma_last_cs: u32,
    /// M76 per-channel last published CS (ACTIVE-rising edge per
    /// channel; the old single dma_last_cs only watched ch0).
    dma_last_cs_ch: [u32; 16],
    /// M76 DMA triage counters (zero-cost unless read): chains run
    /// + sdhost-routed transfers. Proves by execution whether the
    /// driver's chain ever reached the engine.
    pub dma_chains_run: u64,
    pub dma_sdhost_hits: u64,
    /// PIO-vs-DMA census (PI3_PIOSTAT-gated, zero-cost off). Counts
    /// single-word data-port accesses (SDDATA @ SDHOST_BASE+0x40) driven
    /// by the guest's own ldr/str loop, versus words moved by the DMA CB
    /// bridge, with the first/last guest-insn stamp for each. Lets triage
    /// prove whether any read path still uses PIO and price it in insns.
    pub pio_read_words: u64,
    pub pio_write_words: u64,
    pub pio_read_first_n: u64,
    pub pio_read_last_n: u64,
    pub pio_write_first_n: u64,
    pub pio_write_last_n: u64,
    pub dma_sd_read_words: u64,
    pub dma_sd_write_words: u64,
    /// M76i last DMA dst first-word sample (DMATRACE triage: proves
    /// the copy landed real bytes, not zeros).
    pub dma_last_dst_sample: u32,
    /// M76j last DMA dst magic@1080 sample (proves sector payload).
    pub dma_last_dst_magic: u16,
    /// M76 DMA write trace (DMATRACE=1 env, zero-cost off): logs
    /// channel CS/CONBLK_AD/ENABLE writes so the driver's channel
    /// + chain address are proven by execution.
    pub dma_trace: bool,
    // MMU_CTL compat window (0x3F00D000 — mirrors the host-assisted
    // model for the mmu guest): writing root|1 programs the REAL
    // stage-1 regime (TTBR0=root, T0SZ=16 48-bit 4K, MAIR, SCTLR.M)
    // so the guest's tables translate natively; reads echo the cell
    // (the guest polls bit0, set by its own write).
    mmu_ctl_cell: u32,
    mmu_done_cell: u32,
    /// Facade-dialect tables (MMU_CTL regime): 0b01 descends like a
    /// table at L0/L1/L2 (the mmu guest links tables with 0b01, which
    /// strict ARM reads as L1/L2 blocks). Native TTBR0 regimes (mva)
    /// keep strict decoding. Set by MMU_CTL-enable.
    mmu_loose: bool,
    // SMP spin-table mailbox (0x3F202000 — host-arbitrated window like
    // main.js smpState): plain backing; the SmpShared arbiter mirrors
    // it per core per chunk (see runner.rs). M75: in linux_mode this
    // address is the sdhost controller instead (see the sdhost arm in
    // read()/write() which precedes this one); bare-metal keeps SMP.
    smp_mem: [u8; 0x1000],
    // M75 sdhost state (BCM2835 SD host @ SDHOST_BASE, linux_mode
    // only): QEMU bcm2835_sdhost.c fields verbatim (cmd/cmdarg/
    // status/rsp[4]/config/edm/vdd/hbct/hblc/fifo/datacnt). The FIFO
    // carries PIO data words; datacnt = hblc*hbct set on SDHBLC write
    // (QEMU SDHBLC arm verbatim).
    sdh_cmd: u32,
    sdh_cmdarg: u32,
    sdh_status: u32,
    sdh_rsp: [u32; 4],
    sdh_cfg: u32,
    sdh_edm: u32,
    sdh_vdd: u32,
    sdh_hbct: u32,
    sdh_hblc: u32,
    sdh_fifo: [u32; 16],
    sdh_fifo_pos: usize,
    sdh_fifo_len: usize,
    sdh_datacnt: u32,
    /// M75b APP_CMD latch (CMD55 seen; next CMD41 is ACMD41) + OCR
    /// ready flag (first ACMD41 reports busy, later ones ready).
    sdh_app_cmd: bool,
    sdh_ocr_ready: bool,

    /// M76 read-stream cursor (refill-on-pop): starting sector +
    /// bytes consumed for the CURRENT read transfer, latched at
    /// send_command when is_read && datacnt > 0. `sdh_read_active`
    /// gates the refill; cleared when the stream drains (datacnt
    /// hits 0) or a non-read command issues (stale-clear, same
    /// rule as datacnt).
    sdh_read_active: bool,
    sdh_read_sec: usize,
    sdh_read_off: u32,
    /// M87c PREFILL-SKIP COUNT (see the prefill arm + drain loop):
    /// number of FIFO pops that must NOT refill (they drain the
    /// CMD-time prefill bytes 0..n-1, which the cursor already
    /// accounts for via read_off=n). Set to the prefill word count
    /// at CMD time (16 for sector reads, 16 for the 64B synthetics);
    /// decremented per pop in sdh_fifo_pop. Zero = normal refill.
    sdh_prefill_skip: u32,
    /// M77 write-stream cursor (commit-on-push): starting sector +
    /// bytes committed for the CURRENT write transfer, latched at
    /// send_command when is_write && datacnt > 0. `sdh_write_active`
    /// gates the commit; cleared on drain (datacnt hits 0), on
    /// CMD12 STOP (commit point, see the CMD12 arm), or on any other
    /// non-data command (stale rule, same as datacnt).
    sdh_write_active: bool,
    sdh_write_sec: usize,
    sdh_write_off: u32,
    /// M77 write assembly buffer: bytes pushed through SDDATA for the
    /// current write transfer (up to 8x512 = 4096 for the observed
    /// CMD25 journal writes; sized 64K so a bigger multi-block write
    /// never overflows — the commit arm bounds by write_off anyway).
    /// Boxed so Bus stays a plain struct (a Clone derive was never
    /// present — SmpRunner moves whole Bus values, not clones).
    sdh_write_buf: Box<[u8; 65536]>,
    /// M80 DMA-WRITE SHADOW COMMIT (execution-proven 2026-09-25 via
    /// zzcb0+dmatrace: the sector-0 CMD25's DMCB len=0x1000 ran through
    /// dma_sdhost_transfer, which assembled woff=4096 into
    /// sdh_write_buf — but the per-word loop's datacnt countdown hit 0
    /// mid-transfer (CMD25's programmed datacnt vs the CB's len
    /// disagree across the HBLC/STOP interleaving), clearing wact and
    /// leaving the STOP arm with woff evidence it then DROPPED
    /// (pre-M80 gate was wact). The shadow captures (sec, len,
    /// bytes) AT DMA TIME, independent of the cursor flags; the STOP
    /// arm commits the shadow when woff is stale. Bounded: the shadow
    /// holds one transfer (8x512 observed; 64K cap like write_buf).
    /// `shadow_len==0` = no pending shadow.
    sdh_shadow_sec: usize,
    sdh_shadow_len: u32,
    sdh_shadow_buf: Box<[u8; 65536]>,
    /// M77 DMA-write completion state (see sdh_pending2): set when a
    /// DMA WRITE transfer completes (BLOCK_IRPT beat), cleared when
    /// its STOP (CMD12) issues. While set, the IRQ-56 level
    /// re-asserts regardless of the driver's HSTS W1C — the STOP is
    /// the consume point (upstream transfer_complete sends STOP
    /// after finish_data).
    sdh_write_done: bool,
    /// M76 CMD13-storm watch (triage only): counts consecutive CMD13
    /// completions; when the count first reaches 20, snapshots the
    /// runner's `n` + guest pc (written by the runner pre-chunk) so
    /// the storm's start is proven by execution. Zero-cost unless
    /// armed (`sdh_storm_watch`); never fires in wasm.
    /// `sdh_chunk_n`/`sdh_chunk_pc` are ALSO the n-stamp source for
    /// the SDHCMD/SDHSTSV log lines, so they are written by the
    /// runner every chunk regardless of the watch.
    pub sdh_storm_watch: bool,
    pub sdh_storm_count: u32,
    pub sdh_storm_n: u64,
    pub sdh_storm_pc: u64,
    pub sdh_chunk_n: u64,
    pub sdh_chunk_pc: u64,
    /// M99 exception-trace insn counter: the runner stamps `n` here
    /// once per chunk so step()'s env-gated EXCTRACE lines carry the
    /// global insn count without a step()-hotRunner backref. Zero-cost
    /// when PI3_EXCTRACE is unset (one u64 store per chunk).
    pub exc_n: u64,
    pub cpu_pc: u64,
    // PWM (0x3F20C000 — mirrors pwm.js FIFO mode): CTL latch + FIFO
    // queue drained 64/chunk into a sample ring (browser audio reads
    // it via pwm_take). STA/FULL/EMPT published at sync_out.
    pwm_back: [u32; 32],
    pwm_ctl: u32,
    pwm_last_ctl: u32,
    pwm_fifo: Vec<u32>,
    pwm_ring: Vec<u32>,
    pwm_drained: u64,

    // ---- S0 per-core banks -------------------------------------------------
    // The scalar fields above remain as the ACTIVE-core window: host code in
    // cpu/src/snapshot.rs, runner.rs and the examples reads/writes them by
    // name, so their names and scalar types are load-bearing. Every entry
    // here is the real per-core storage, indexed with `self.pe()`. Writes
    // through `bset_*` mirror into the scalar shim; `set_active_core()` saves
    // the shims into the outgoing slot and loads the incoming slot's values
    // into the shims. With ncores==1/active_core==0 (all of S0) bank[0] and
    // the shims are the same values at every observable point.
    mmu_sctlr_bank: [u64; CORE_SLOTS],
    mmu_tcr_bank: [u64; CORE_SLOTS],
    mmu_ttbr0_bank: [u64; CORE_SLOTS],
    mmu_ttbr1_bank: [u64; CORE_SLOTS],
    mmu_mair_bank: [u64; CORE_SLOTS],
    par_el1_bank: [u64; CORE_SLOTS],
    mmu_loose_bank: [bool; CORE_SLOTS],
    tlb_tag_bank: [[u64; 256]; CORE_SLOTS],
    tlb_tgen_bank: [[u64; 256]; CORE_SLOTS],
    tlb_pa_bank: [[u64; 256]; CORE_SLOTS],
    // Raw VPN + separate generation — NEVER fold the two (M115 corruption).
    tlb_ap_bank: [[u8; 256]; CORE_SLOTS],
    tlb_gen_bank: [u64; CORE_SLOTS],
    cpu_el_bank: [u8; CORE_SLOTS],
    cntp_cval_bank: [u64; CORE_SLOTS],
    cntp_ctl_bank: [u32; CORE_SLOTS],
    cntp_istatus_bank: [bool; CORE_SLOTS],
    cntp_fired_bank: [bool; CORE_SLOTS],
    cntv_cval_bank: [u64; CORE_SLOTS],
    cntv_ctl_bank: [u32; CORE_SLOTS],
    local_timer_ctl_bank: [u32; CORE_SLOTS],
    local_mbox_ctl_bank: [u32; CORE_SLOTS],
    irq_ret_pending_bank: [bool; CORE_SLOTS],
    // ---- S2/S3 local-block + IPI state -------------------------------------
    // Real BCM2836 local-intc stride: CORE<n>_TIMER_INT_CONTROL at
    // LOCAL+0x40+4n, MAILBOX_INT_CONTROL at +0x50+4n, IRQ_SRC at +0x60+4n,
    // FIQ_SRC at +0x70+4n. `local_timer_ctl0`/`local_mbox_ctl0` above are
    // the active-core shims (banked in S0); these arrays are the real
    // per-core backing, so a core reading ANOTHER core's offset sees that
    // core's state (the kernel does this when programming secondaries).
    local_fiq_src_bank: [u32; CORE_SLOTS],
    // IPI mailboxes: SET at LOCAL+0x80+16n+4m, CLR at LOCAL+0xC0+16n+4m
    // (m = mailbox 0..3). SET is OR (writing a bit raises it), CLR is
    // read-and-W1C (read returns the live value, writing 1 clears it).
    // Bits 4..7 of CORE<n>_IRQ_SRC mirror the four mailbox words.
    local_mailbox_bank: [[u32; 4]; CORE_SLOTS],
    /// S3 cross-core exclusive monitor: per-core reservation registered by
    /// `Cpu` on LDXR/LDAXR. `Bus::write` (with ncores>1) marks a foreign
    /// core's reservation invalid when a store overlaps it; `Runner4`
    /// applies the invalidation to the real `Cpu` after each core's slice.
    /// Gated on ncores>1 so the single-core M69 behavior is untouched.
    excl_watch: [(u64, u64, bool); CORE_SLOTS],
    excl_invalidated: [bool; CORE_SLOTS],
    #[cfg(target_arch = "wasm32")]
    jit_utlb: [Utlb; CORE_SLOTS],
}

impl Bus {
    pub fn new() -> Self {
        let mut b = Bus {
            mem: vec![0; RAM_SIZE as usize],
            console: Vec::new(),
            tmr_mem: vec![0; 0x1000],
            vt_ips: 0,
            vt_us: 0,
            tmr_compares: [0; 4],
            tmr_pending: 0,
            tmr_crossed: [false; 4],
            tmr_last_cs: 0,
            tmr_done: false,
            gpio_in: 0,
            gpio_prev_in: 0,
            gpio_out: 0,
            gpio_eds: 0,
            gpio_fsel: [0; 6],
            gpio_en: [0; 17],
            ic_en0: 0,
            ic_en1: 0,
            ic_en2: 0,
            irq_ret_pending: false,
            uart0_cr: 0,
            uart0_lcrh: 0,
            uart0_ibrd: 0,
            uart0_fbrd: 0,
            uart0_imsc: 0,
            uart0_rx: Vec::new(),
            mmio_census: false,
            census_uart: 0,
            census_tmr: 0,
            census_gpio: 0,
            census_ic: 0,
            census_mbox: 0,
            census_sd: 0,
            census_local: 0,
            census_miniuart: 0,
            census_i2c: 0,
            census_spi: 0,
            census_pwm: 0,
            census_smp: 0,
            census_mmu: 0,
            census_misc: 0,
            mmu_sctlr: 0,
            mmu_tcr: 0,
            mmu_ttbr0: 0,
            mmu_ttbr1: 0,
            mmu_mair: 0,
            par_el1: 0,
            tlb_tag: [u64::MAX; 256],
            tlb_tgen: [u64::MAX; 256],
            tlb_pa: [0; 256],
            tlb_ap: [0b111; 256],
            tlb_gen: 0,
            #[cfg(target_arch = "wasm32")]
            jit_utlb_gen: 0,
            #[cfg(target_arch = "wasm32")]
            jit_utlb_tag: [0; 128],
            #[cfg(target_arch = "wasm32")]
            jit_utlb_delta: [0; 128],
            cpu_el: 1,
            cntpct: 0,
            cntp_cval: 0,
            cntp_ctl: 0,
            cntp_istatus: false,
            cntp_fired: false,
            cntv_cval: 0,
            cntv_ctl: 0,
            vt_us_f: 0.0,
            sd_arg: 0,
            sd_cmd: 0,
            sd_resp0: 0,
            sd_stage: [0; 512],
            sd_irpt: 0,
            sd_disk: Bus::make_disk(),
            sd_done: false,
            uart1_back: [0; 64],
            uart1_enabled: false,
            uart1_line_start: true,
            rng_ctrl: 0,
            mio_last: u64::MAX,
            rng_avail: 0,
            rng_seed: 0x2545_f491,
            therm_ctl: 0,
            uart25_back: [[0; 64]; 4],
            uart25_enabled: [false; 4],
            usb_done: false,
            usb_glb: Bus::dwc2_reset_glb(),
            usb_hreg0: Bus::dwc2_reset_hreg0(),
            usb_hch: [[0; 8]; 8],
            usb_frame: 0x3fff,
            usb_sof_ticks: 0,
            usb_hprt_conn: false,
            usb_mac: [0xb8, 0x27, 0xeb, 0xde, 0xad, 0xbe],
            usb_link_up: true,
            usb_rx: Vec::new(),
            usb_tx: Vec::new(),
            usb_setup: [0; 8],
            usb_setup_valid: false,
            usb_loopback: Vec::new(),
            i2c_back: [0; 32],
            i2c_pub_c: 0,
            i2c_pub_s: 0,
            spi_pub_cs: 0,
            i2c_c: 0,
            i2c_sdone: false,
            i2c_dlen: 0,
            i2c_addr: 0,
            i2c_counter: 0,
            i2c_reg: 0,
            i2c_resp: [0; 4],
            i2c_fifo: [0; 4],
            spi_tx: Vec::new(),
            spi_rx: Vec::new(),
            spi_cmd: 0,
            spi_ta: false,
            spi_sdone: false,
            spi_fifo: [0; 4],
            spi_cs_dirty: None,
            spi_done: false,
            mbx_pending: false,
            mbx_addr: 0,
            mbx_last_write: 0,
            mbx_pub_read: 0,
            mbx_pub_status: 0x80000000,
            mbx_cnf_irqen: false,
            mbox_prev_live: false,
            mbox_drain_log: false,
            wwatch_on: false,
            wwatch_pa: 0,
            wwatch_len: 0,
            wwatch_hits: 0,
            tlb_audit: flag("PI3_TLBAUDIT"),
            tlb_audit_mismatch: 0,
            local_timer_ctl0: 0,
            local_mbox_ctl0: 0,
            local_gpu_routing: 0,
            fb_w: 0,
            fb_h: 0,
            fb_depth: 0,
            fb_pitch: 0,
            fb_ready: false,
            dma_back: [0; 1024],
            dma_en_back: [0; 256],
            dma_end: false,
            dma_int: false,
            dma_end_ch: [false; 16],
            dma_int_ch: [false; 16],
            dma_ack_ch: [false; 16],
            dma_last_cs: 0,
            dma_last_cs_ch: [0; 16],
            dma_chains_run: 0,
            dma_sdhost_hits: 0,
            pio_read_words: 0,
            pio_write_words: 0,
            pio_read_first_n: 0,
            pio_read_last_n: 0,
            pio_write_first_n: 0,
            pio_write_last_n: 0,
            dma_sd_read_words: 0,
            dma_sd_write_words: 0,
            dma_last_dst_sample: 0,
            dma_last_dst_magic: 0,
            dma_trace: false,
            mmu_ctl_cell: 0,
            mmu_done_cell: 0,
            mmu_loose: false,
            smp_mem: [0; 0x1000],
            sdh_cmd: 0,
            sdh_cmdarg: 0,
            sdh_status: 0,
            sdh_rsp: [0; 4],
            sdh_cfg: 0,
            sdh_edm: 0x0000c60f, // QEMU sdhost reset value (device reset arm)
            sdh_vdd: 0,
            sdh_hbct: 0,
            sdh_hblc: 0,
            sdh_fifo: [0; 16],
            sdh_fifo_pos: 0,
            sdh_fifo_len: 0,
            sdh_datacnt: 0,
            sdh_app_cmd: false,
            sdh_ocr_ready: false,
            sdh_read_active: false,
            sdh_read_sec: 0,
            sdh_read_off: 0,
            sdh_prefill_skip: 0,
            sdh_write_active: false,
            sdh_write_sec: 0,
            sdh_write_off: 0,
            sdh_write_buf: Box::new([0; 65536]),
            sdh_shadow_sec: 0,
            sdh_shadow_len: 0,
            sdh_shadow_buf: Box::new([0; 65536]),
            sdh_write_done: false,
            sdh_storm_watch: false,
            sdh_storm_count: 0,
            sdh_storm_n: 0,
            sdh_storm_pc: 0,
            sdh_chunk_n: 0,
            sdh_chunk_pc: 0,
            exc_n: 0,
            cpu_pc: 0,
            pwm_back: [0; 32],
            pwm_ctl: 0,
            pwm_last_ctl: 0,
            pwm_fifo: Vec::new(),
            pwm_ring: Vec::new(),
            pwm_drained: 0,
            mmu_sctlr_bank: [0; CORE_SLOTS],
            mmu_tcr_bank: [0; CORE_SLOTS],
            mmu_ttbr0_bank: [0; CORE_SLOTS],
            mmu_ttbr1_bank: [0; CORE_SLOTS],
            mmu_mair_bank: [0; CORE_SLOTS],
            par_el1_bank: [0; CORE_SLOTS],
            mmu_loose_bank: [false; CORE_SLOTS],
            tlb_tag_bank: [[u64::MAX; 256]; CORE_SLOTS],
            tlb_tgen_bank: [[u64::MAX; 256]; CORE_SLOTS],
            tlb_pa_bank: [[0; 256]; CORE_SLOTS],
            tlb_ap_bank: [[0b111; 256]; CORE_SLOTS],
            tlb_gen_bank: [0; CORE_SLOTS],
            cpu_el_bank: [1; CORE_SLOTS],
            cntp_cval_bank: [0; CORE_SLOTS],
            cntp_ctl_bank: [0; CORE_SLOTS],
            cntp_istatus_bank: [false; CORE_SLOTS],
            cntp_fired_bank: [false; CORE_SLOTS],
            cntv_cval_bank: [0; CORE_SLOTS],
            cntv_ctl_bank: [0; CORE_SLOTS],
            local_timer_ctl_bank: [0; CORE_SLOTS],
            local_mbox_ctl_bank: [0; CORE_SLOTS],
            irq_ret_pending_bank: [false; CORE_SLOTS],
            local_fiq_src_bank: [0; CORE_SLOTS],
            local_mailbox_bank: [[0; 4]; CORE_SLOTS],
            excl_watch: [(0, 0, false); CORE_SLOTS],
            excl_invalidated: [false; CORE_SLOTS],
            #[cfg(target_arch = "wasm32")]
            jit_utlb: core::array::from_fn(|_| Utlb { gen: 0, tag: [0; 128], delta: [0; 128] }),
            linux_mode: false,
            linux_quiet: false,
            linux_smp_bootargs: false,
            bootargs_text: String::new(),
            ncores: 1,
            active_core: 0,
        };
        b
    }

    // ---- S0 active-core window -------------------------------------------
    /// Index of the core whose state the legacy scalar shims show. In S0
    /// this is always 0; `Cpu::step` sets it from `core_id` (also 0).
    #[inline(always)]
    pub fn pe(&self) -> usize {
        self.active_core
    }

    /// Save the active scalar shims into the outgoing core's bank, switch,
    /// then load the incoming core's bank into the shims. Calling with the
    /// current core refreshes the bank from the shims — that picks up
    /// direct scalar writes made by host code (snapshot restore, examples).
    /// Clamped to CORE_SLOTS so a bad core id can never go out of bounds.
    pub fn set_active_core(&mut self, c: usize) {
        let c = c.min(CORE_SLOTS - 1);
        if c == self.active_core {
            // Same core: the internal `bset_*` writers keep the shim and
            // bank identical, so a handful of scalar compares is enough to
            // detect a direct host write (snapshot restore / probe) that
            // needs a full refresh. Copying the 4x256 TLB arrays on every
            // instruction would cost ~8 KB/step — never do that here.
            if self.mmu_sctlr != self.mmu_sctlr_bank[c]
                || self.cntp_ctl != self.cntp_ctl_bank[c]
                || self.cntp_cval != self.cntp_cval_bank[c]
                || self.tlb_gen != self.tlb_gen_bank[c]
                || self.irq_ret_pending != self.irq_ret_pending_bank[c]
            {
                self.save_view();
            }
            return;
        }
        self.save_view();
        self.active_core = c;
        self.load_view();
    }

    fn save_view(&mut self) {
        let p = self.pe();
        self.mmu_sctlr_bank[p] = self.mmu_sctlr;
        self.mmu_tcr_bank[p] = self.mmu_tcr;
        self.mmu_ttbr0_bank[p] = self.mmu_ttbr0;
        self.mmu_ttbr1_bank[p] = self.mmu_ttbr1;
        self.mmu_mair_bank[p] = self.mmu_mair;
        self.par_el1_bank[p] = self.par_el1;
        self.mmu_loose_bank[p] = self.mmu_loose;
        self.tlb_tag_bank[p] = self.tlb_tag;
        self.tlb_tgen_bank[p] = self.tlb_tgen;
        self.tlb_pa_bank[p] = self.tlb_pa;
        self.tlb_ap_bank[p] = self.tlb_ap;
        self.tlb_gen_bank[p] = self.tlb_gen;
        self.cpu_el_bank[p] = self.cpu_el;
        self.cntp_cval_bank[p] = self.cntp_cval;
        self.cntp_ctl_bank[p] = self.cntp_ctl;
        self.cntp_istatus_bank[p] = self.cntp_istatus;
        self.cntp_fired_bank[p] = self.cntp_fired;
        self.cntv_cval_bank[p] = self.cntv_cval;
        self.cntv_ctl_bank[p] = self.cntv_ctl;
        self.local_timer_ctl_bank[p] = self.local_timer_ctl0;
        self.local_mbox_ctl_bank[p] = self.local_mbox_ctl0;
        self.irq_ret_pending_bank[p] = self.irq_ret_pending;
    }

    fn load_view(&mut self) {
        let p = self.pe();
        self.mmu_sctlr = self.mmu_sctlr_bank[p];
        self.mmu_tcr = self.mmu_tcr_bank[p];
        self.mmu_ttbr0 = self.mmu_ttbr0_bank[p];
        self.mmu_ttbr1 = self.mmu_ttbr1_bank[p];
        self.mmu_mair = self.mmu_mair_bank[p];
        self.par_el1 = self.par_el1_bank[p];
        self.mmu_loose = self.mmu_loose_bank[p];
        self.tlb_tag = self.tlb_tag_bank[p];
        self.tlb_tgen = self.tlb_tgen_bank[p];
        self.tlb_pa = self.tlb_pa_bank[p];
        self.tlb_ap = self.tlb_ap_bank[p];
        self.tlb_gen = self.tlb_gen_bank[p];
        self.cpu_el = self.cpu_el_bank[p];
        self.cntp_cval = self.cntp_cval_bank[p];
        self.cntp_ctl = self.cntp_ctl_bank[p];
        self.cntp_istatus = self.cntp_istatus_bank[p];
        self.cntp_fired = self.cntp_fired_bank[p];
        self.cntv_cval = self.cntv_cval_bank[p];
        self.cntv_ctl = self.cntv_ctl_bank[p];
        self.local_timer_ctl0 = self.local_timer_ctl_bank[p];
        self.local_mbox_ctl0 = self.local_mbox_ctl_bank[p];
        self.irq_ret_pending = self.irq_ret_pending_bank[p];
    }

    bank_acc!(bsctlr, set_bsctlr, mmu_sctlr, mmu_sctlr_bank, u64);
    bank_acc!(btcr, set_btcr, mmu_tcr, mmu_tcr_bank, u64);
    bank_acc!(bttbr0, set_bttbr0, mmu_ttbr0, mmu_ttbr0_bank, u64);
    bank_acc!(bttbr1, set_bttbr1, mmu_ttbr1, mmu_ttbr1_bank, u64);
    bank_acc!(bmair, set_bmair, mmu_mair, mmu_mair_bank, u64);
    bank_acc!(bpar, set_bpar, par_el1, par_el1_bank, u64);
    bank_acc!(bloose, set_bloose, mmu_loose, mmu_loose_bank, bool);
    bank_acc!(bcpu_el, set_bcpu_el, cpu_el, cpu_el_bank, u8);
    bank_acc!(bcntp_cval, set_bcntp_cval, cntp_cval, cntp_cval_bank, u64);
    bank_acc!(bcntp_ctl, set_bcntp_ctl, cntp_ctl, cntp_ctl_bank, u32);
    bank_acc!(bcntp_istatus, set_bcntp_istatus, cntp_istatus, cntp_istatus_bank, bool);
    bank_acc!(bcntp_fired, set_bcntp_fired, cntp_fired, cntp_fired_bank, bool);
    bank_acc!(bcntv_cval, set_bcntv_cval, cntv_cval, cntv_cval_bank, u64);
    bank_acc!(bcntv_ctl, set_bcntv_ctl, cntv_ctl, cntv_ctl_bank, u32);
    bank_acc!(bltimer, set_bltimer, local_timer_ctl0, local_timer_ctl_bank, u32);
    bank_acc!(blmbox, set_blmbox, local_mbox_ctl0, local_mbox_ctl_bank, u32);
    bank_acc!(birqret, set_birqret, irq_ret_pending, irq_ret_pending_bank, bool);

    /// Active-core TLB generation (all regime changes go through this).
    #[inline(always)]
    fn bgen(&self) -> u64 {
        self.tlb_gen_bank[self.pe()]
    }
    #[inline(always)]
    fn set_bgen(&mut self, g: u64) {
        let p = self.pe();
        self.tlb_gen_bank[p] = g;
        self.tlb_gen = g;
        #[cfg(target_arch = "wasm32")]
        { self.jit_utlb[p].gen = g; }
    }

    /// Active-core alias of the legacy scalar TLB arrays. Reads and writes
    /// here go through `pe()`; the scalar arrays stay in sync for the
    /// cross-module shims/probes.
    #[inline(always)]
    fn btlb_tag(&self, slot: usize) -> u64 {
        self.tlb_tag_bank[self.pe()][slot]
    }
    #[inline(always)]
    fn btlb_tgen(&self, slot: usize) -> u64 {
        self.tlb_tgen_bank[self.pe()][slot]
    }
    #[inline(always)]
    fn btlb_pa(&self, slot: usize) -> u64 {
        self.tlb_pa_bank[self.pe()][slot]
    }
    #[inline(always)]
    fn btlb_ap(&self, slot: usize) -> u8 {
        self.tlb_ap_bank[self.pe()][slot]
    }
    #[inline(always)]
    fn set_btlb(&mut self, slot: usize, tag: u64, tgen: u64, pa: u64, ap: u8) {
        let p = self.pe();
        self.tlb_tag_bank[p][slot] = tag;
        self.tlb_tgen_bank[p][slot] = tgen;
        self.tlb_pa_bank[p][slot] = pa & !0xfff;
        self.tlb_ap_bank[p][slot] = ap;
        // Legacy scalar mirrors (used by WWATCH / probes / TLBAUDIT prints).
        self.tlb_tag[slot] = tag;
        self.tlb_tgen[slot] = tgen;
        self.tlb_pa[slot] = pa & !0xfff;
        self.tlb_ap[slot] = ap;
    }

    /// Active RAM size: 512M in Linux mode, legacy 4M otherwise.
    /// `is_ram`/`translate` consult this so every golden keeps the
    /// legacy map until `load_linux()` expands it.
    pub fn ram_size(&self) -> u64 {
        if self.linux_mode {
            LINUX_RAM_SIZE
        } else {
            RAM_SIZE
        }
    }

    pub fn is_ram(addr: u64, size: u64) -> bool {
        addr.checked_add(size).map_or(false, |e| e <= RAM_SIZE)
    }

    /// Instance RAM check (Linux-mode aware).
    pub fn in_ram(&self, addr: u64, size: u64) -> bool {
        addr.checked_add(size).map_or(false, |e| e <= self.ram_size())
    }

    fn is_uart(addr: u64, size: u64) -> bool {
        addr >= UART0
            && addr.checked_add(size).map_or(false, |e| e <= UART0 + 0x1000)
    }

    fn is_timer(addr: u64, size: u64) -> bool {
        addr >= TMR_BASE
            && addr.checked_add(size).map_or(false, |e| e <= TMR_BASE + 0x1000)
    }

    fn is_gpio(addr: u64, size: u64) -> bool {
        addr >= GPIO_BASE
            && addr.checked_add(size).map_or(false, |e| e <= GPIO_BASE + 0x1000)
    }

    fn is_ic(addr: u64, size: u64) -> bool {
        // Capped at the MBOX page end (the IC rides inside that mapping;
        // past 0x3F00C000 the facade faults too).
        addr >= IC_BASE
            && addr.checked_add(size).map_or(false, |e| e <= MBOX_PAGE + 0x1000)
    }

    /// FNV-1a hash over RAM (differential debugging aid).
    pub fn mem_hash(&self) -> u64 {
        let mut h = 0xcbf29ce484222325u64;
        for b in self.mem.iter() {
            h ^= *b as u64;
            h = h.wrapping_mul(0x100000001b3);
        }
        h
    }

    fn is_page(addr: u64, size: u64, base: u64) -> bool {
        addr >= base && addr.checked_add(size).map_or(false, |e| e <= base + 0x1000)
    }

    fn is_sd(addr: u64, size: u64) -> bool {
        Self::is_page(addr, size, SD_BASE)
    }

    fn is_miniuart(addr: u64, size: u64) -> bool {
        Self::is_page(addr, size, UART1_BASE)
    }

    fn is_i2c(addr: u64, size: u64) -> bool {
        Self::is_page(addr, size, I2C_BASE)
    }

    fn is_spi(addr: u64, size: u64) -> bool {
        Self::is_page(addr, size, SPI_BASE)
    }

    fn is_pwm(addr: u64, size: u64) -> bool {
        Self::is_page(addr, size, PWM_BASE)
    }

    fn is_mmuctl(addr: u64, size: u64) -> bool {
        Self::is_page(addr, size, MMU_CTL)
    }

    fn is_smp(addr: u64, size: u64) -> bool {
        Self::is_page(addr, size, SMP_BASE)
    }

    fn is_periph(addr: u64, size: u64) -> bool {
        addr >= PERIPH_BASE && addr.checked_add(size).map_or(false, |e| e <= PERIPH_BASE + PERIPH_LEN)
    }

    fn is_rng(addr: u64, size: u64) -> bool {
        Self::is_page(addr, size, RNG_BASE)
            || Self::is_page(addr, size, THERMAL_BASE)
    }

    fn is_clk(addr: u64, size: u64) -> bool {
        addr >= CLK_BASE && addr.checked_add(size).map_or(false, |e| e <= CLK_BASE + CLK_LEN)
    }

    fn is_i2s(addr: u64, size: u64) -> bool {
        Self::is_page(addr, size, I2S_BASE)
    }

    fn is_i2c0(addr: u64, size: u64) -> bool {
        Self::is_page(addr, size, I2C0_BASE)
    }

    fn is_uart25(addr: u64, size: u64) -> bool {
        Self::is_page(addr, size, UART2_BASE)
            || Self::is_page(addr, size, UART3_BASE)
            || Self::is_page(addr, size, UART4_BASE)
            || Self::is_page(addr, size, UART5_BASE)
    }

    fn is_usb(addr: u64, size: u64) -> bool {
        addr >= USB_BASE && addr.checked_add(size).map_or(false, |e| e <= USB_BASE + USB_LEN)
    }

    /// Mapped device windows (any access size starting inside one). The
    /// host-assisted guests (mmu) leave MMIO unmapped in their tables
    /// and rely on the host bypass (like the facade, whose windows stay
    /// accessible with translation on) — so translation identity-maps
    /// these instead of walking. Unmapped NON-device VAs still fault
    /// (the debug guest depends on it).
    /// M58 hot-path: every fetch/read/write calls this (3× per insn
    /// with MMU on), so it is three range compares — the peripheral
    /// block 0x3F00_0000..0x3F98_0000+USB_LEN plus the local block
    /// page at 0x4000_0000. Cheaper than 19 is_*() calls (each with
    /// checked_add) and exact for the bypass set (translate() only
    /// needs "device vs RAM", never which one; LOCAL page included —
    /// CORE_IRQ_SRC must bypass too). TMR_BASE/DMA_BASE sit just
    /// below MBOX_PAGE (0x3F003000/0x3F007000 < 0x3F00B000), so the
    /// peripheral floor is TMR_BASE, not MBOX_PAGE.
    fn is_device_win(addr: u64) -> bool {
        (addr >= TMR_BASE && addr < USB_BASE + USB_LEN)
            || (addr >= LOCAL_BASE && addr < LOCAL_BASE + 0x1000)
    }

    /// DMA ch0 window cell: CS/CONBLK_AD in the channel window, ENABLE
    /// page (the facade maps the whole 4K page at real layout).
    fn is_dma(addr: u64, size: u64) -> bool {
        (addr >= DMA_BASE && addr.checked_add(size).map_or(false, |e| e <= DMA_BASE + 0x1000))
            || (addr >= DMA_ENABLE_PAGE
                && addr.checked_add(size).map_or(false, |e| e <= DMA_ENABLE_PAGE + 0x1000))
    }

    /// Facade makeDisk() port (packages/pi3-emu/src/sdhci.js): 5-sector
    /// FAT12 with HELLO.TXT ("hello from the SD card\r\n" in sector 4).
    fn make_disk() -> Vec<[u8; 512]> {
        let mut s = vec![[0u8; 512]; 5];
        {
            let b = &mut s[0];
            b[0] = 0xeb;
            b[1] = 0x3c;
            b[2] = 0x90;
            b[3..11].copy_from_slice(b"PI3EMU  ");
            b[11] = 0x00;
            b[12] = 0x02;
            b[13] = 1;
            b[14] = 1;
            b[16] = 2;
            b[17] = 16;
            b[19] = 0x28;
            b[21] = 0xf8;
            b[22] = 1;
            b[24] = 1;
            b[26] = 1;
            b[33] = 0x28;
            b[54..62].copy_from_slice(b"FAT12   ");
            b[510] = 0x55;
            b[511] = 0xaa;
        }
        {
            let f0 = [0xf8u8, 0xff, 0xff, 0xff, 0xff, 0x0f];
            s[1][..6].copy_from_slice(&f0);
            s[2][..6].copy_from_slice(&f0);
        }
        {
            let r = &mut s[3];
            r[..11].copy_from_slice(b"HELLO   TXT");
            r[11] = 0x20;
            r[22] = 0x00;
            r[23] = 0x60;
            r[24] = 0x2a;
            r[25] = 0x5d;
            r[26] = 2;
            r[27] = 0;
            let msg = b"hello from the SD card\r\n";
            let n = msg.len();
            r[28] = (n & 0xff) as u8;
            r[29] = ((n >> 8) & 0xff) as u8;
            r[30] = 0;
            r[31] = 0;
            s[4][..n].copy_from_slice(msg);
        }
        s
    }

    fn sd_read_sector(&self, sec: usize) -> [u8; 512] {
        self.sd_disk.get(sec & 0xffff).copied().unwrap_or([0; 512])
    }

    /// M76 triage: first 64 bytes of sd_disk sector 0 (proves what
    /// the card model serves for the partition-table read).
    pub fn sd_disk0_64(&self) -> Vec<u8> {
        self.sd_disk.first().map(|s| s[..64].to_vec()).unwrap_or(vec![0; 64])
    }
    /// M76 triage: sd_disk sector count.
    pub fn sd_disk_len(&self) -> usize {
        self.sd_disk.len()
    }
    /// M76 triage: sdhost FIFO/datacnt state (proves the data phase).
    pub fn sdh_fifo_len_pub(&self) -> usize {
        self.sdh_fifo_len
    }
    /// M88 triage: full FIFO snapshot (proves residue words).
    pub fn sdh_fifo_all_pub(&self) -> Vec<u32> {
        self.sdh_fifo.to_vec()
    }
    pub fn sdh_fifo_pos_pub(&self) -> usize {
        self.sdh_fifo_pos
    }
    /// M88 triage: read-active flag (proves latch state).
    pub fn sdh_read_active_pub(&self) -> bool {
        self.sdh_read_active
    }
    pub fn sdh_datacnt_pub(&self) -> u32 {
        self.sdh_datacnt
    }
    /// M80 triage: read-stream cursor (proves the PIO refill path).
    pub fn sdh_read_sec_pub(&self) -> usize {
        self.sdh_read_sec
    }
    pub fn sdh_read_off_pub(&self) -> u32 {
        self.sdh_read_off
    }
    /// M77 triage: raw card sector bytes (proves what the guest's
    /// block layer wrote vs what load_linux staged).
    pub fn sd_sector_pub(&self, sec: usize) -> [u8; 512] {
        self.sd_read_sector(sec)
    }
    /// M77 triage: write-cursor state (proves the CMD25 commit path).
    pub fn sdh_write_active_pub(&self) -> bool {
        self.sdh_write_active
    }
    pub fn sdh_write_sec_pub(&self) -> usize {
        self.sdh_write_sec
    }
    pub fn sdh_write_off_pub(&self) -> u32 {
        self.sdh_write_off
    }
    /// M80 triage: shadow-commit state (proves the DMA-time capture).
    pub fn sdh_shadow_sec_pub(&self) -> usize {
        self.sdh_shadow_sec
    }
    pub fn sdh_shadow_len_pub(&self) -> u32 {
        self.sdh_shadow_len
    }
    /// M81 triage: shadow buffer head (proves captured byte content).
    pub fn sdh_shadow_buf_pub(&self) -> Vec<u8> {
        self.sdh_shadow_buf[..64].to_vec()
    }
    /// M82 triage: full shadow + write buffers (proves content identity).
    pub fn sdh_shadow_full_pub(&self) -> Vec<u8> {
        self.sdh_shadow_buf.to_vec()
    }
    pub fn sdh_write_buf_pub(&self) -> Vec<u8> {
        self.sdh_write_buf.to_vec()
    }

    fn sd_write_sector(&mut self, sec: usize, data: [u8; 512]) {
        let s = sec & 0xffff;
        if self.sd_disk.get(s).is_none() {
            if s >= 32 {
                return; // cap growth: not a real allocator (mirrors model)
            }
            self.sd_disk.resize(s + 1, [0; 512]);
        }
        self.sd_disk[s] = data;
    }

    /// SDHCI command execution (mirrors sdhci.js exec(), PIO mode only —
    /// no DMA/ADMA paths; the firmware uses PIO throughout).
    fn sd_exec(&mut self, index: u32, arg: u32) {
        // M109: trace gated (was unconditional — every PIO command paid
        // a format + syscall even with no listener; the sd guest issues
        // dozens per boot).
        if flag("SDTRACE") {
            eprintln!("SDCMD {} arg={:#x}", index, arg);
        }
        const CID: [u32; 4] = [0x12345678, 0x9abcdef0, 0x13579bdf, 0x2468ace0];
        match index {
            0 => self.sd_resp0 = 0,
            2 => self.sd_resp0 = CID[0],
            3 => self.sd_resp0 = 0x12340000,
            6 | 7 | 9 | 12 | 13 => self.sd_resp0 = 0x900,
            8 => self.sd_resp0 = 0x1aa,
            16 => self.sd_resp0 = 0x900, // blockLen ignored (always 512)
            17 => {
                self.sd_resp0 = 0x900;
                self.sd_stage = self.sd_read_sector(arg as usize);
                // M109: gated (was unconditional; fires per sector read).
                if flag("SDTRACE") {
                    eprintln!("SD17 sec={} st0={:#x} disk00={:#x}", arg & 0xffff, self.sd_stage[0], self.sd_disk[0][0]);
                }
                self.sd_irpt |= (1 << 5) | (1 << 1); // READ_READY|XFER
            }
            24 => {
                self.sd_resp0 = 0x900;
                self.sd_write_sector(arg as usize, self.sd_stage);
                self.sd_irpt |= (1 << 4) | (1 << 1); // WRITE_READY|XFER
            }
            55 => self.sd_resp0 = 0x120,
            41 => self.sd_resp0 = 0xc0ff8000,
            _ => self.sd_resp0 = 0,
        }
        self.sd_irpt |= 1; // CMD_COMPLETE
    }

    /// Stage-1 VA→PA translation (4K granule, TTBR0+TTBR1). Public
    /// for the M57 triage probe (direct PA check); the CPU/fetch/
    /// read/write paths are the production users. Identity while
    /// SCTLR.M is clear. Mapped device windows bypass the walk
    /// (host extension for host-assisted guests — see is_device_win).
    /// TTBR0 covers the low half (TTBR0 walks when bit55==0, sized by
    /// T0SZ); TTBR1 covers the high half (bit55==1, sized by T1SZ) —
    /// the M57 Linux-track addition (the kernel's PAGE_OFFSET linear
    /// map lives at 0xffffffc0...). Faults on out-of-range VA, non-4K
    /// granule, bad descriptors, unmapped non-device VAs, or tables
    /// outside RAM.
    /// Invalidate every cached translation (the "TLBI vmalle1" effect).
    /// Bumps the regime generation, so no TLB tag can validate: used by
    /// the guest-kernel TLBI path and by triage/differential probes that
    /// must compare a cached translation against a fresh walk.
    pub fn tlb_flush(&mut self) {
        self.set_bgen(self.bgen().wrapping_add(1));
        #[cfg(target_arch = "wasm32")]
        { self.jit_utlb[self.pe()].gen = self.bgen(); }
    }

    /// wasm-JIT host hooks (see cpu/src/jit_wasm.rs). All are wasm-only.
    #[cfg(target_arch = "wasm32")]
    pub fn jit_ram_ptr(&self) -> u32 { self.mem.as_ptr() as u32 }
    #[cfg(target_arch = "wasm32")]
    pub fn jit_utlb_ptr(&self) -> u32 { &self.jit_utlb[self.pe()] as *const Utlb as u32 }
    #[cfg(target_arch = "wasm32")]
    pub fn jit_fast_ok(&self) -> bool {
        !self.wwatch_on && !self.mmio_census && !self.tlb_audit
    }
    /// Called by the generated module's `pi3_tlb_fill` import: translate
    /// `va` with the authoritative walker and publish a page-delta entry
    /// for the inline probe. Returns 0 for any non-RAM / guarded access.
    #[cfg(target_arch = "wasm32")]
    pub fn jit_tlb_fill(&mut self, va: u64) -> i32 {
        if !self.jit_fast_ok() { return 0; }
        let hi = (va >> 55) & 1;
        let Ok((pa, _ap)) = self.translate_ap(va) else { return 0 };
        if !self.in_ram(pa & !0xfff, 1) { return 0; }
        let s = ((va >> 12) & 127) as usize;
        self.jit_utlb[self.pe()].gen = self.bgen();
        self.jit_utlb[self.pe()].tag[s] = (va >> 12) ^ (hi << 56);
        self.jit_utlb[self.pe()].delta[s] = ((pa & !0xfff) as i64).wrapping_sub((va & !0xfff) as i64);
        1
    }

    /// Fully-permissive AP encoding (AF=1, AP[1]=1, AP[2]=1, DBM=1) for
    /// the paths that do not consult a descriptor at all: MMU off and
    /// the device windows.
    const AP_OPEN: u8 = 0b1111;

    /// Translate AND return the descriptor's permission bits, so a
    /// caller can never pair a translation with a *different* access's
    /// cached `tlb_ap` (M117: that shared state made the boot's
    /// user-visible behaviour depend on which code paths ran, because
    /// `perm_denied` re-derived its slot from the VA and read whatever
    /// the last fill had left there).
    #[inline]
    pub fn translate_ap(&mut self, va: u64) -> Result<(u64, u8), Fault> {
        if (self.bsctlr() & 1) == 0 {
            return Ok((va, Self::AP_OPEN));
        }
        if Self::is_device_win(va) {
            return Ok((va, Self::AP_OPEN));
        }
        let hi = (va >> 55) & 1;
        let gen = self.bgen();
        let vpn = va >> 12;
        let slot = (vpn & 255) as usize;
        let tag = vpn ^ (hi << 56);
        if self.btlb_tag(slot) == tag && self.btlb_tgen(slot) == gen {
            let hit = (self.btlb_pa(slot) & !0xfff) | (va & 0xfff);
            let ap = self.btlb_ap(slot);
            if self.tlb_audit {
                match self.translate_walk(va, hi != 0) {
                    Ok((wpa, wap)) if (wpa & !0xfff) == (self.btlb_pa(slot) & !0xfff) && wap == ap => {}
                    other => {
                        self.tlb_audit_mismatch += 1;
                        if self.tlb_audit_mismatch < 30 {
                            eprintln!(
                                "TLBAUDIT va=0x{:x} cached=0x{:x}/{:b} walk={:?} el={}",
                                va, hit, ap, other.map(|(p, a)| (p, a)), self.bcpu_el()
                            );
                        }
                    }
                }
            }
            return Ok((hit, ap));
        }
        let (pa, ap) = self.translate_walk(va, hi != 0)?;
        self.set_btlb(slot, tag, gen, pa, ap);
        Ok((pa, ap))
    }

    /// PA-only translation for callers that do not apply the stage-1
    /// permission check themselves (probes, `walk_dump`, MMIO helpers).
    /// The data path uses `translate_ap` + `perm_denied` instead, so a
    /// translation can never be paired with another access's cached
    /// permission bits.
    #[inline]
    pub fn translate(&mut self, va: u64) -> Result<u64, Fault> {
        // Host probe entry (`mmu-tlb-diff`, triage): pick up any direct
        // writes to the scalar shims before consulting the per-core bank.
        // The hot fetch path calls `translate_ap` directly and never pays
        // for this refresh.
        self.save_view();
        self.translate_ap(va).map(|(pa, _)| pa)
    }

    /// M113-TRUE: does the cached descriptor deny this access?
    ///
    /// Valid ONLY immediately after a successful `translate()` for the
    /// same VA (the TLB entry the walk just validated/filled). Arm64
    /// stage-1 AP[2:1]:
    ///   00 / 01 -> EL1 read/write only (EL0: no access, either op)
    ///   10      -> EL0 read-only (EL0 store denied)
    ///   11      -> EL0 read/write (no fault)
    /// EL1 accesses never fault here (AP 00 is EL1-writable), and AF is
    /// carried for a future access-flag fault but NOT enforced yet
    /// (documented gap: the kernel sets AF on every PTE it installs, and
    /// adding AF faults would change every trajectory).
    #[inline]
    fn perm_denied(&self, va: u64, is_write: bool, packed: u8) -> bool {
        if self.bcpu_el() != 0 || packed == Self::AP_OPEN {
            return false;
        }
        let af = packed & 1;
        let ap1 = (packed >> 1) & 1; // EL0 access
        let ap2 = (packed >> 2) & 1; // read-only
        let dbm = (packed >> 3) & 1; // write (hardware dirty tracking)
        // EL0 access needs AP[1]. Writability: with AF set the hardware
        // dirty-tracking bits decide (DBM=1 -> writable, DBM=0 -> RO);
        // with AF clear AP[2] decides. M117: the old decode read
        // AP[2:1] as a 2-bit field, so Linux's normal user RW page
        // (PTE_RDONLY|PTE_DBM both set, AP[1]=1) looked EL1-only —
        // init's first stack load raised Permission 32k times and the
        // page was never usable.
        if ap1 == 0 {
            return true;
        }
        let writable = if af == 1 { dbm == 1 } else { ap2 == 0 };
        if flag("PI3_PERMTRACE") {
            eprintln!("PERMCHK va=0x{:x} wr={} el={} packed={} af={} ap1={} ap2={} dbm={}",
                va, is_write as u8, self.bcpu_el(), packed, af, ap1, ap2, dbm);
        }
        is_write && !writable
    }

    /// Full table walk (M73: split out of translate() so the TLB probe
    /// above stays 3 compares + 2 array reads). Semantics UNCHANGED —
    /// this is the old translate() body verbatim after the MMU-off /
    /// device-window fast paths.
    fn translate_walk(&self, va: u64, hi: bool) -> Result<(u64, u8), Fault> {
        let tsz = if hi {
            ((self.btcr() >> 16) & 0x3f) as u32
        } else {
            (self.btcr() & 0x3f) as u32
        };
        if (self.btcr() >> 14) & 3 != 0 {
            return Err(Fault::Translation(va)); // TG0 != 4K unsupported
        }
        // NOTE (M57, verified against the live kernel's TCR 0x5000f0b5593519):
        // TG1=bits[31:30]=2 there. Per ARMv8, TG1 0b10 = 4K granule
        // (TG1 encoding is INVERTED vs TG0: 01=16K, 10=4K, 11=64K),
        // so 2 means 4K-OK, not fault. Only TG1=0b00 (no granule) and
        // the 16K/64K values fault here.
        if hi {
            let tg1 = (self.btcr() >> 30) & 3;
            if tg1 != 2 {
                return Err(Fault::Translation(va)); // TG1 != 4K unsupported
            }
        }
        let vabits = 64u32.saturating_sub(tsz);
        if !(12..=48).contains(&vabits) {
            return Err(Fault::Translation(va));
        }
        // Range check per half: low half must be < 2^vabits (T0SZ),
        // high half must be >= ~2^vabits+1 (T1SZ sign-extended form).
        if hi {
            if vabits >= 64 || (va >> vabits) != (u64::MAX >> vabits) {
                return Err(Fault::Translation(va));
            }
        } else if (va >> vabits) != 0 {
            return Err(Fault::Translation(va));
        }
        let mut level = if vabits > 39 {
            0
        } else if vabits > 30 {
            1
        } else if vabits > 21 {
            2
        } else {
            3
        };
        let mut base = if hi {
            self.bttbr1() & 0x0000_FFFF_FFFF_F000
        } else {
            self.bttbr0() & 0x0000_FFFF_FFFF_F000
        };
        loop {
            let shift = 12 + 9 * (3 - level);
            let idx = ((va >> shift) & 0x1ff) as u64;
            let da = base.wrapping_add(idx * 8);
            if !self.in_ram(da, 8) {
                return Err(Fault::Translation(va));
            }
            let a = da as usize;
            let mut d = 0u64;
            for i in 0..8 {
                d |= (self.mem[a + i] as u64) << (8 * i);
            }
            // Descriptor dialects: strict ARM (native TTBR0 regimes like
            // mva: 0b01 = block at L1/L2, 0b11 = table at L0/L1/L2 and
            // page at L3) vs facade-loose (MMU_CTL regime like the mmu
            // guest: 0b01 = table-descend at L0/L1/L2, 0b10/0b11 = block
            // or page). mmu_loose selects (set by MMU_CTL-enable only;
            // mva never touches MMU_CTL).
            // M57 CONTIGUOUS-BIT RULE (spec-correct): the kernel's
            // linear-map L2 entries carry bit52 (0xc00701 vs 0x401).
            // Bit52 is the CONTIGUOUS hint — informational only, it
            // NEVER changes the walk. Mask it before the type test.
            // M57 OUTPUT-ADDR RULE (spec-correct, root-caused by the
            // triage walk_dump): a block descriptor's OUTPUT ADDRESS is
            // bits[47:n] SHIFTED into place — low bits of the descriptor
            // are attributes, NOT address bits. The old code OR'd the
            // raw descriptor (`d & !(block-1)`) so attribute bits (AF=1
            // at bit10, e.g. 0xc00701) leaked into the PA: VA
            // 0xffffffc008ba1aa8 mapped to 0xCDA1AA8 (OOR) instead of
            // 0xDA1AA8. Mask the output to 48-bit PA first
            // (0x0000_FFFF_FFFF_F000), then plant the block offset.
            let outmask: u64 = 0x0000_ffff_ffff_f000;
            let dty = d & !(1u64 << 52);
            match dty & 3 {
                0b00 => return Err(Fault::Translation(va)),
                0b01 if level == 3 => return Err(Fault::Translation(va)),
                0b01 if level == 0 && !self.bloose() => {
                    // Strict ARM: no blocks at L0.
                    return Err(Fault::Translation(va));
                }
                0b01 if level == 0 || self.bloose() => {
                    // Table descend (loose dialect; L0 has no blocks).
                    base = d & outmask;
                    level += 1;
                }
                0b01 => {
                    // Block (1G at L1, 2M at L2) — strict ARM.
                    let block = 1u64 << shift;
                    return Ok(((d & outmask & !(block - 1)) | (va & (block - 1)), ap_bits(d)));
                }
                0b11 if level == 3 => {
                    // 4K page (both dialects agree). M57 PHYS-MASK FIX
                    // (kernel-proven): the kernel's L3 page descriptors
                    // carry OA high bits (e.g. 0x68000001771703 — AP/GP/
                    // nG attribute zone above bit47). The output address
                    // is bits[47:12] ONLY: mask with outmask BEFORE
                    // planting the 12-bit page offset, like the block
                    // arms. The old `(d & !0xfff)` leaked bit63..48
                    // into the PA (0x68000001771F70, OOR) instead of
                    // 0x1771F70.
                    return Ok(((d & outmask) | (va & 0xfff), ap_bits(d)));
                }
                0b11 if self.bloose() => {
                    // Block (loose dialect).
                    let block = 1u64 << shift;
                    return Ok(((d & outmask & !(block - 1)) | (va & (block - 1)), ap_bits(d)));
                }
                0b11 => {
                    // Table descend (strict ARM).
                    base = d & outmask;
                    level += 1;
                }
                // 0b10: reserved in strict ARM; block/page in loose.
                _ if !self.bloose() => return Err(Fault::Translation(va)),
                _ => {
                    if level == 3 {
                        return Ok(((d & outmask) | (va & 0xfff), ap_bits(d)));
                    }
                    let block = 1u64 << shift;
                    return Ok(((d & outmask & !(block - 1)) | (va & (block - 1)), ap_bits(d)));
                }
            }
        }
    }

    /// M57 triage aid: walk `va` and describe each level (base/index/
    /// descriptor) without faulting — names the exact failing level by
    /// execution. Returns a one-line summary.
    pub fn walk_dump(&self, va: u64) -> String {
        if (self.mmu_sctlr & 1) == 0 {
            return "mmu-off identity".into();
        }
        let hi = (va >> 55) & 1 != 0;
        let tsz = if hi {
            ((self.mmu_tcr >> 16) & 0x3f) as u32
        } else {
            (self.mmu_tcr & 0x3f) as u32
        };
        let vabits = 64u32.saturating_sub(tsz);
        let mut level = if vabits > 39 {
            0
        } else if vabits > 30 {
            1
        } else if vabits > 21 {
            2
        } else {
            3
        };
        let mut base = if hi {
            self.mmu_ttbr1 & 0x0000_FFFF_FFFF_F000
        } else {
            self.mmu_ttbr0 & 0x0000_FFFF_FFFF_F000
        };
        let mut o = format!("hi={} vabits={} L{} ttbr=0x{:x}", hi as u8, vabits, level, base);
        for _ in 0..5 {
            let shift = 12 + 9 * (3 - level);
            let idx = ((va >> shift) & 0x1ff) as u64;
            let da = base.wrapping_add(idx * 8);
            if !self.in_ram(da, 8) {
                return format!("{} | L{} idx={} da=0x{:x} OOR", o, level, idx, da);
            }
            let a = da as usize;
            let mut d = 0u64;
            for i in 0..8 {
                d |= (self.mem[a + i] as u64) << (8 * i);
            }
            o.push_str(&format!(" | L{} idx={} d=0x{:x}", level, idx, d));
            match d & 3 {
                0b01 if level < 3 && (level != 0 || self.mmu_loose) => {
                    let block = 1u64 << shift;
                    return format!("{} BLOCK->0x{:x}", o, (d & !(block - 1)) | (va & (block - 1)));
                }
                0b11 if level == 3 => {
                    return format!("{} PAGE->0x{:x}", o, (d & 0x0000_ffff_ffff_f000) | (va & 0xfff));
                }
                0b11 => {
                    base = d & 0x0000_ffff_ffff_f000;
                    level += 1;
                }
                _ => return format!("{} FAULT-type=0b{:02b}", o, d & 3),
            }
        }
        o
    }

    /// Union of the 6 EV-reg enables for a bank (REN/FEN/HEN/LEN/AREN/
    /// AFEN), mirroring the facade's enMasks().
    fn gpio_en_union(&self, bank: usize) -> u32 {
        let mut m = 0u32;
        for p in 0..6 {
            m |= self.gpio_en[p * 3 + bank];
        }
        m
    }

    /// GPIO bank-0 raw line: any event bit covered by an enable.
    fn gpio0_raw(&self) -> bool {
        (self.gpio_eds & self.gpio_en_union(0)) != 0
    }

    /// CNTPNS level (physical timer): enabled, NOT masked, and
    /// counter >= cval. M62: IMASK (CNTP_CTL bit 1) is honored — the
    /// guest sets it at the frame5 92dd90 site to stop the tick storm
    /// while it weighs the mailbox completion; without this the line
    /// stays live through the whole weighing window and the runner
    /// keeps entering the vector (21k deliveries) instead of letting
    /// the mailbox completion run. CNTV (virtual) is tracked
    /// independently and does NOT drive this line (M60: Linux on the
    /// Pi 3 uses CNTP for the clocksource tick; CNTV's program must
    /// not re-assert the line after CNTP is done).
    pub fn cntp_line(&self) -> bool {
        (self.bcntp_ctl() & 1) != 0 && (self.bcntp_ctl() & 2) == 0 && self.bcntp_istatus()
    }

    // ---- S2/S3 per-core helpers -------------------------------------------
    /// CNTP line for an explicit core (S3 delivery/report reads other cores'
    /// banks via +0x60+4n). Core 0 / ncores==1 uses the active shim exactly.
    #[inline(always)]
    pub fn cntp_line_for(&self, c: usize) -> bool {
        let c = c.min(CORE_SLOTS - 1);
        if c == self.pe() {
            self.cntp_line()
        } else {
            let ctl = self.cntp_ctl_bank[c];
            (ctl & 1) != 0 && (ctl & 2) == 0 && self.cntp_istatus_bank[c]
        }
    }

    #[inline(always)]
    pub fn local_timer_ctl_for(&self, c: usize) -> u32 {
        let c = c.min(CORE_SLOTS - 1);
        if c == self.pe() { self.bltimer() } else { self.local_timer_ctl_bank[c] }
    }

    #[inline(always)]
    pub fn local_mbox_ctl_for(&self, c: usize) -> u32 {
        let c = c.min(CORE_SLOTS - 1);
        if c == self.pe() { self.blmbox() } else { self.local_mbox_ctl_bank[c] }
    }

    /// Mailbox words pending for a core (ORE of all four). Bit (4+m) of
    /// CORE<n>_IRQ_SRC is set for any live mailbox word whose local enable
    /// (MAILBOX_INT_CONTROL<n> bit m) is set.
    #[inline(always)]
    pub fn mailbox_src_for(&self, c: usize) -> u32 {
        let c = c.min(CORE_SLOTS - 1);
        let en = self.local_mbox_ctl_for(c);
        let mut v = 0u32;
        for m in 0..4 {
            if self.local_mailbox_bank[c][m] != 0 && (en & (1 << m)) != 0 {
                v |= 1 << (4 + m);
            }
        }
        v
    }

    /// True when the legacy GPU line is routed to this core. The kernel
    /// writes 0x0 at boot (M61) — the legacy value routes to core 0 and is
    /// byte-identical to the single-core path. A nonzero value is a core
    /// mask (bit n = core n), matching the BCM2836 GPU_ROUTING register.
    #[inline(always)]
    pub fn gpu_routed_to(&self, c: usize) -> bool {
        if self.local_gpu_routing == 0 { c == 0 } else { (self.local_gpu_routing >> c) & 1 != 0 }
    }

    /// Combined local IRQ source for a core: CNTP (gated by that core's
    /// TIMER_INT_CONTROL bit1), the four IPI mailboxes, and the legacy GPU
    /// line when routed to this core. Used by Runner4 delivery; the
    /// single-core Runner keeps the old `legacy_line() || cntp_gated` test.
    #[inline(always)]
    pub fn local_irq_line_for(&self, c: usize) -> bool {
        let c = c.min(CORE_SLOTS - 1);
        let cntp = if self.linux_mode {
            (self.local_timer_ctl_for(c) & (1 << 1)) != 0 && self.cntp_line_for(c)
        } else {
            self.cntp_line_for(c)
        };
        cntp || self.mailbox_src_for(c) != 0 || (self.gpu_routed_to(c) && self.legacy_line())
    }

    /// Single delivery predicate for `Runner::run_to`. For ncores==1 this
    /// is byte-for-byte the old `legacy_line() || cntp_gated` expression
    /// (the 20M pin depends on it). For ncores>1 it uses the active core's
    /// real local-block line (CNTP + IPI mailboxes + routed GPU).
    #[inline(always)]
    pub fn delivery_line(&self) -> bool {
        if self.ncores > 1 {
            self.local_irq_line_for(self.pe())
        } else {
            let cntp_gated = if self.linux_mode {
                (self.local_timer_ctl0_pub() & (1 << 1)) != 0 && self.cntp_line()
            } else {
                self.cntp_line()
            };
            self.legacy_line() || cntp_gated
        }
    }

    /// Host IPI injection: OR bits into core `c`'s mailbox `m`.
    pub fn ipi_set(&mut self, c: usize, m: usize, bits: u32) {
        let c = c.min(CORE_SLOTS - 1);
        let m = m.min(3);
        self.local_mailbox_bank[c][m] |= bits;
    }

    /// Cross-core exclusive monitor (S3). `note_excl` is called by Cpu on
    /// LDXR/LDAXR; `Bus::write` clears foreign reservations whose byte range
    /// overlaps the store. Runner4 applies the flags to the real Cpus after
    /// each core's slice.
    #[inline(always)]
    pub fn note_excl(&mut self, c: usize, addr: u64, size: u64) {
        self.excl_watch[c.min(CORE_SLOTS - 1)] = (addr, size, true);
    }
    #[inline(always)]
    pub fn clear_excl_note(&mut self, c: usize) {
        self.excl_watch[c.min(CORE_SLOTS - 1)].2 = false;
    }
    #[inline(always)]
    pub fn take_excl_invalidated(&mut self, c: usize) -> bool {
        let c = c.min(CORE_SLOTS - 1);
        let v = self.excl_invalidated[c];
        self.excl_invalidated[c] = false;
        v
    }

    /// Called at the top of `Bus::write` when ncores>1. A store by the
    /// active core clears any FOREIGN reservation whose byte range overlaps
    /// the stored range (ARM ARM: a store by another PE invalidates the
    /// local monitor). Single-core is gated out entirely (M69 untouched).
    #[inline(always)]
    fn invalidate_foreign_excl(&mut self, addr: u64, size: u64) {
        let me = self.pe();
        let end = addr + size.max(1);
        for c in 0..CORE_SLOTS {
            if c == me { continue; }
            let (a, n, valid) = self.excl_watch[c];
            if valid && a < end && addr < a + n.max(1) {
                self.excl_invalidated[c] = true;
            }
        }
    }

    /// M117: hardware sets ISTATUS when the ENABLED counter reaches
    /// CVAL. Called wherever cntpct/cval/ctl change (sync_in after the
    /// virtual-clock advance, and the three CNTP_MSRS arms) so the
    /// latch is current for both the +0x60 read arm and chunk-boundary
    /// delivery. Clear-on-write-1 lives in the CTL MSR arm.
    fn update_cntp_istatus(&mut self) {
        if (self.bcntp_ctl() & 1) != 0 && !self.bcntp_fired() && self.cntpct >= self.bcntp_cval() {
            self.set_bcntp_istatus(true);
            self.set_bcntp_fired(true);
        }
    }

    /// M117: (re)programming CVAL re-arms the match event, so an
    /// already-expired compare fires again (per DDI0487).
    fn arm_cntp_match(&mut self) {
        self.set_bcntp_fired(false);
        self.update_cntp_istatus();
    }

    /// Legacy-IC gated line (bank-0 MAILBOX bit 1 + bank-1 timer bits +
    /// DMA0, bank-1 USB bit 9, bank-2 SDIO bit 24, bank-2 GPIO bit 17 +
    /// UART bit 25; AUX/SDHCI unmodeled). Mirrors ic.js pending() +
    /// upstream bcm2835_peripherals.c (DWC2 -> INTERRUPT_USB = GPU IRQ 9,
    /// sdhost -> INTERRUPT_SDIO = GPU IRQ 56, PENDING2 per QEMU
    /// bcm2835_ic.c) + bcm2835_ic.c (PENDING1 = low 32 GPU IRQs).
    pub fn legacy_line(&self) -> bool {
        self.timer_pending1() | self.dma_pending1() | self.usb_pending1() | self.sdh_pending2() | self.gpio_pending2() | self.uart_pending2() | self.mbox_pending0() != 0
    }

    /// Gated bank-1 USB bit (M67 ethernet path): the DWC2 core raises
    /// its IRQ ((GINTSTS & GINTMSK) != 0 with GAHBCFG.GLBL_INTR_EN)
    /// AND the IC bank-1 bit-9 enable is set (upstream irq_enable[1]
    /// bit 9 = GPU IRQ 9 = INTERRUPT_USB, per raspi_platform.h).
    /// Reports PENDING1 bit 9 + BASIC bit 10 (first dup-table entry:
    /// irq_dups[] = {7,9,10,...} maps GPU 9 -> BASIC bit 11? No —
    /// upstream BASIC bits 10-20 map irq_dups[i] -> (i+10): GPU 9 is
    /// irq_dups[1] -> BASIC bit 11. pi-cpu serves PENDING1 bit 9 (the
    /// driver's bank read) + legacy BASIC bit 10 is NOT set for USB
    /// (kept 0: no guest depends on the BASIC mirror for USB; the
    /// dwc2 driver reads PENDING1/GINTSTS, not BASIC).
    /// Public for triage probes (per-source line state).
    pub fn usb_pending1(&self) -> u32 {
        if self.usb_irq_level() && ((self.ic_en1 >> 9) & 1) != 0 {
            1 << 9
        } else {
            0
        }
    }

    /// DWC2 core IRQ level (QEMU hcd-dwc2.c dwc2_update_irq verbatim):
    /// level = ((GINTSTS & GINTMSK) != 0) && GAHBCFG.GLBL_INTR_EN.
    pub fn usb_irq_level(&self) -> bool {
        let sts = self.usb_glb[0x14 / 4];
        let msk = self.usb_glb[0x18 / 4];
        let ahb = self.usb_glb[0x08 / 4];
        ((sts & msk) != 0) && ((ahb & 1) != 0)
    }

    /// Gated bank-0 MAILBOX bit (M61 IRQ path): a processed reply waits
    /// in MAIL0 (pending) AND the driver enabled the data IRQ (CNF bit
    /// 0, written by bcm2835_startup at probe) AND the IC bank-0 bit-1
    /// enable is set (upstream armctrl_unmask writes BIT(1) to +0x18).
    /// The IRQ handler drains MAIL0_RD, which clears pending (see the
    /// +0x00 read arm) and drops the line — exactly the upstream
    /// completion handshake. Public for the M61 triage probe.
    pub fn mbox_pending0(&self) -> u32 {
        if self.mbx_pending && self.mbx_cnf_irqen && ((self.ic_en0 >> 1) & 1) != 0 {
            1 << 1
        } else {
            0
        }
    }

    /// Gated bank-1 bits: timer C0-C3 matches (facade icLines timer field).
    /// Public for the M61 triage probe (per-source line state).
    pub fn timer_pending1(&self) -> u32 {
        (self.tmr_pending & 0xf) & self.ic_en1
    }

    /// Gated bank-1 DMA bits (M76: per-channel; the old code served
    /// bit 16/DMA0 only). Each channel's INT latches on chain
    /// completion; the bit served is 16+ch (GPU IRQ 16+ch: the DTB
    /// wires dma0..dma12 to GPU IRQs 16..28). NO ic_en1 gate
    /// (M76b: the bcm2835-dma engine has no per-channel enable on
    /// the IRQ path either — DMATRACE proves zero ENABLE writes
    /// across 8.8B while the driver acks ch4's IRQ; gating on
    /// enable would starve every dmaengine IRQ). The dma guest
    /// (ch0) path is unchanged (bit 16).
    /// Public for the M61 triage probe (per-source line state).
    pub fn dma_pending1(&self) -> u32 {
        let mut p = 0u32;
        for ch in 0..16u32 {
            if self.dma_int_ch[ch as usize] {
                p |= 1 << (16 + ch);
            }
        }
        p
    }

    /// Gated bank-2 bits (for PENDING2/BASIC reads).
    /// Public for the M61 triage probe (per-source line state).
    pub fn gpio_pending2(&self) -> u32 {
        if self.gpio0_raw() && ((self.ic_en2 >> 17) & 1) != 0 {
            1 << 17
        } else {
            0
        }
    }

    fn uart_enabled(&self) -> bool {
        (self.uart0_cr & ((1 << 9) | 1)) != 0
    }

    /// M60 census helper: UART CR cell for the triage console line.
    pub fn peek_uart_cr(&self) -> u32 {
        self.uart0_cr
    }

    /// M61 probe helpers: mailbox IRQ-enable latch + bank-0 enable cell.
    pub fn mbx_cnf_irqen(&self) -> bool {
        self.mbx_cnf_irqen
    }
    pub fn ic_en0_pub(&self) -> u32 {
        self.ic_en0
    }
    /// M76 probe helpers: bank-1/bank-2 enable cells + sdhost status
    /// (the sdhost IRQ gate needs ic_en2-bit24; enable regs read 0 on
    /// real HW so probes read model state, not MMIO).
    pub fn ic_en1_pub(&self) -> u32 {
        self.ic_en1
    }
    pub fn ic_en2_pub(&self) -> u32 {
        self.ic_en2
    }
    pub fn sdh_status_pub(&self) -> u32 {
        self.sdh_status
    }
    /// M76 DMA enable state (triage): facade page + real 0xFF0 reg.
    pub fn dma_enable_pub(&self) -> u32 {
        self.dma_en_back[(0x50 / 4) as usize] | self.dma_back[(0xFF0 / 4) as usize]
    }
    /// M76 DMA ch4 CS/CONBLK cells (triage: the driver's channel).
    pub fn dma_ch4_pub(&self) -> (u32, u32) {
        (self.dma_back[4 * 64], self.dma_back[4 * 64 + 1])
    }
    /// DMA any-channel CS/CONBLK cells (triage: driver may use any channel).
    pub fn dma_ch_pub(&self, ch: usize) -> (u32, u32) {
        (self.dma_back[ch * 64], self.dma_back[ch * 64 + 1])
    }
    /// M61 probe helper: local per-core timer enable cell (gates the
    /// CORE_IRQ_SRC arch-timer bits and the runner's cntp delivery).
    pub fn local_timer_ctl0_pub(&self) -> u32 {
        self.bltimer()
    }

    /// Raw UART IRQ bits (RIS): RXINTR iff FIFO non-empty, TXINTR always.
    fn uart_ris(&self) -> u32 {
        (if self.uart0_rx.is_empty() { 0 } else { 1 << 4 }) | (1 << 5)
    }

    /// Raw UART IRQ bits (RIS): RXINTR iff FIFO non-empty, TXINTR always.
    /// Public for the M61 triage probe (per-source line state: the UART
    /// bit needs the RIS&IMSC product, which no single cell exposes).
    pub fn uart_pending2_pub(&self) -> u32 {
        self.uart_pending2()
    }

    /// PL011 console forensics (M121): RX interrupt mask + FIFO depth.
    pub fn uart_rx_state_pub(&self) -> (u32, u32, usize) {
        (self.uart0_imsc, self.uart_pending2(), self.uart0_rx.len())
    }

    fn uart_pending2(&self) -> u32 {
        if self.uart_enabled()
            && ((self.uart_ris() & self.uart0_imsc) != 0)
            && ((self.ic_en2 >> 25) & 1) != 0
        {
            1 << 25
        } else {
            0
        }
    }

    // ===== M75 sdhost helpers (QEMU bcm2835_sdhost.c verbatim) =====
    //
    // send_command: index = cmd & 0x3f, arg = cmdarg. Response words
    // are filled from the card model (sd_exec/sd_read_sector paths);
    // BUSYWAIT commands with BUSY_IRPT_EN set raise BUSY_IRPT. Errors
    // set FAIL_FLAG + CMD_TIME_OUT. FIFO run moves datacnt words
    // through the 16-deep FIFO (reads fill from the card, writes drain
    // to it) and raises DATA_FLAG (+SDIO_IRPT when enabled).
    fn sdh_fifo_pop(&mut self) -> u64 {
        if self.sdh_fifo_len == 0 {
            return 0; // FIFO underflow reads 0 (QEMU verbatim)
        }
        let v = self.sdh_fifo[self.sdh_fifo_pos] as u64;
        self.sdh_fifo_len -= 1;
        self.sdh_fifo_pos = (self.sdh_fifo_pos + 1) & 15;
        // M87c PREFILL-SKIP (see the prefill arm): pops draining the
        // CMD-time prefill must NOT refill — the cursor (roff=n)
        // already accounts for those bytes. Without this every CB's
        // dst starts with a 64-byte stutter (prefill bytes 0..63
        // drained, then refilled 0..63 again behind them).
        // M88-BISECT: prefill_skip DISABLED (early-return commented out).
        // if self.sdh_prefill_skip > 0 {
        //     self.sdh_prefill_skip -= 1;
        //     return v;
        // }
        // M76 REFILL-ON-POP (QEMU fifo_run parity): the 16-deep FIFO
        // holds at most 64 bytes, but block reads (CMD17/18, datacnt
        // up to 4096) stream through it. QEMU refills from the card
        // on every SDDATA read while datacnt remains; without this
        // the DMA/PIO drain gets the first 16 words then underflow
        // zeros, and the transfer times out ('timeout waiting for
        // hardware interrupt' on every CMD18, proven 8.8B). Refill
        // one word per pop from the read stream while the current
        // read transfer is active; DATA_FLAG stays set (more data).
        // M89 BISECT RESULT (execution-proven 2026-09-27): the
        // always-refill variant (gate on read_active alone) advances
        // the kernel to a NEW Translation fault at 6.94B
        // (pc ...038628 = fault VA, con=65166), while the
        // datacnt-gated refill runs fault-null (6.95B fault-null,
        // con=100715 in BOTH bisect-A and bisect-B runs — the bins
        // were stale but both converge on the gated code). Keep the
        // datacnt gate (QEMU-faithful); chained-CB starvation is
        // fixed by the per-CB re-arm, not by removing the gate.
        // (M88 note below superseded — kept as record of the wrong
        // turn: the starvation diagnosis was right, the gate removal
        // was the wrong fix.)
        // M88 REFILL-GATE FIX (execution-proven 2026-09-27: the old
        // gate `read_active && datacnt>0` starves EVERY chained CB
        // after cb0 — datacnt is a single program consumed by the
        // first drain (DMACUR: cb1-pre datacnt=0, fifo=16 stale;
        // cb1 drains 16 prefill words with NO refill behind them,
        // then 1008 underflow zeros; cb1 = sec0x28[0:64] + zeros).
        // QEMU's gate is `datacnt!=0 && (is_write || sdbus_ready)`
        // per fifo_run CALL, but QEMU calls fifo_run on every
        // SDDATA access AND every register write — i.e. the refill
        // is re-armed continuously, not once per CMD. Our equivalent:
        // refill while the read stream is live (read_active), gated
        // on the CURSOR (rsec/roff sane), not the consumed datacnt.
        // datacnt still decrements (PIO pacing + DATA_FLAG timing
        // below unchanged) but is clamped at 0, never blocking.
        // SUPERSEDED by M89 above: gate restored below.
        if self.sdh_read_active && self.sdh_datacnt > 0 {
            let mut w = 0u32;
            for i in 0..4 {
                if self.sdh_datacnt == 0 {
                    break;
                }
                let sec = self.sdh_read_sec + (self.sdh_read_off as usize) / 512;
                let blk = self.sd_read_sector(sec);
                w |= (blk[(self.sdh_read_off as usize) % 512] as u32) << (8 * i);
                self.sdh_read_off += 1;
                self.sdh_datacnt -= 1;
            }
            // (datacnt>0 guaranteed at least one byte above, so w
            // is a real word; even a partial tail word completes.)
            self.sdh_fifo_push(w);
            self.sdh_status |= 0x01; // DATA_FLAG
            if (self.sdh_cfg & (1 << 4)) != 0 {
                self.sdh_status |= 0x100; // SDIO_IRPT
            }
        }
        v
    }
    fn sdh_fifo_push(&mut self, value: u32) {
        if self.sdh_fifo_len == 16 {
            return; // FIFO overflow drops (QEMU verbatim)
        }
        let n = (self.sdh_fifo_pos + self.sdh_fifo_len) & 15;
        self.sdh_fifo_len += 1;
        self.sdh_fifo[n] = value;
    }
    /// Execute the latched sdhost command (QEMU send_command + fifo_run,
    /// PIO card model via sd_read_sector/sd_write_sector). Called on
    /// SDCMD writes with NEW_FLAG set (QEMU SDCMD arm verbatim).
    /// M75b OCR/ACMD model (QEMU hw/sd/sd.c verbatim): CMD55 latches
    /// APP_CMD (next CMD41/42 is an ACMD); ACMD41 returns the R3 OCR
    /// word = VDD_VOLTAGE_WIN_HI (0x00FF8000, bits 15:8 — "we accept
    /// any voltage") | CARD_CAPACITY/CCS (bit 30, SDHC — our image is
    /// addressed by block) | CARD_POWER_UP (bit 31, set once the card
    /// is ready). The driver polls ACMD41 until POWER_UP appears
    /// ("Card stuck being busy" = never seeing it; "no support for
    /// card's volts" = missing VDD window). First ACMD41 after reset
    /// reports busy (POWER_UP clear, QEMU's power-up delay); later
    /// ones report ready. CMD1 (MMC SEND_OP_COND, same OCR shape) is
    /// answered identically. All other responses mirror the sd_exec
    /// table (same card, same answers).
    fn sdh_send_command(&mut self) {
        const CID: [u32; 4] = [0x12345678, 0x9abcdef0, 0x13579bdf, 0x2468ace0];
        // OCR word: VDD_WIN_HI (0x00FF8000) | CCS (1<<30) | POWER_UP (1<<31).
        const OCR_READY: u32 = 0x00FF8000 | (1 << 30) | (1 << 31);
        const OCR_BUSY: u32 = 0x00FF8000 | (1 << 30);
        let idx = self.sdh_cmd & 0x3f;
        let arg = self.sdh_cmdarg;
        let is_read = (self.sdh_cmd & 0x40) != 0;
        let is_write = (self.sdh_cmd & 0x80) != 0;
        let no_resp = (self.sdh_cmd & 0x400) != 0;
        let long_resp = (self.sdh_cmd & 0x200) != 0;
        // M77 STALE-ERROR CLEAR (execution-proven 2026-09-23): the CMD52
        // FAIL+TIME_OUT from the sdio_reset probe (2x per rescan cycle)
        // left TIME_OUT set across every later CMD — and the driver
        // only W1C-clears errors it SEES (its HSTS poll reads our live
        // DATA_FLAG word, which hides the stored error bits, so the
        // W1C never fires). bcm2835_finish_command then fails EVERY
        // mrq on the stale bit: the CMD18 at 0x1290 (8x512, DMA,
        // dst 0x1564 — a VALID in-RAM page) completed its data (DMDST
        // magic 0x015b GOOD) yet reported err -110 (TIME_OUT).
        // Upstream QEMU models this via fresh status per send_command;
        // real HW clears status on the next command issue. Clear the
        // error latches on every NEW command (the illegal/illegal arm
        // below sets them AFTER, so its own FAIL+TIME_OUT survives).
        // (Was CMD55-only; widened — CMD55's clear was already proven
        // harmless across the whole battery.)
        self.sdh_status &= !(0x40 | 0x80 | 0x20 | 0x10 | 0x08);
        // M76 CMD completion log (SDTRACE-gated, zero-cost off): the
        // model state sampled at chunk edges always shows CMD=0/RSP=0
        // (NEW_FLAG self-clears + RSP consumed intra-chunk), so the
        // ident-gate question "did ACMD41 complete?" is unanswerable
        // without this. Logs idx/arg/resp0 at completion time.
        // M76r: chunk_n stamps every CMD (correlates CMDs with
        // console virtual-time + probe samples).
        macro_rules! sdh_log {
            () => {
                if flag("SDTRACE") {
                    eprintln!(
                        "SDHCMD n={} idx={} arg=0x{:x} rsp0=0x{:08x}",
                        self.sdh_chunk_n, idx, arg, self.sdh_rsp[0]
                    );
                }
            };
        }
        // Response (card model): QEMU hw/sd/sd.c dispatch verbatim
        // (sd_proto_sd for our SD card + sd_cmd_SEND_OP_CMD for the
        // shared CMD1/ACMD41 slot). SDIO probe CMDs (52/5) and MMC
        // CMD1-in-SD-mode are ILLEGAL (sd_r0 = no response — the
        // driver treats timeout as "no SDIO card" and moves on; our
        // old 0x900 R1-ok answer made the driver talk SDIO to an SD
        // card, hence error -22). CMD9 SEND_CSD returns the 16-byte
        // CSD (long response); CMD16 SET_BLOCKLEN latches 512.
        // M75i R1 state model (linux/mmc/mmc.h verbatim): R1[12:9] =
        // CURRENT_STATE (TRAN=4 once selected), bit 8 READY_FOR_DATA
        // (set when ready), bit 5 APP_CMD (set after CMD55 until the
        // ACMD consumes it). Old 0x900 (TRAN but !READY) stalled the
        // driver in __mmc_poll_for_busy ("Card stuck being busy").
        // R1_TRAN_READY = 0x900 | 0x100 = TRAN + READY_FOR_DATA.
        const R1_TRAN_READY: u32 = 0x900 | 0x100;
        if !no_resp {
            match idx {
                2 => {
                    // CID (R2 long): QEMU order is LSB-first on the
                    // wire regs — s->rsp[0]=BE(rsp[12..15]) (LSB),
                    // s->rsp[3]=BE(rsp[0..3]) (MSB) — so the driver
                    // (resp[3-i]=SDRSPi + memcpy + UNSTUFF_BITS from
                    // index 0 = MSB) parses MSB from csd[0]. Serve
                    // reversed vs the MSB-first CID literal (proven:
                    // MSB-first gave CSD_STRUCTURE=0 -> 'lacks
                    // mandatory SD Status/switch' + half-init card +
                    // no mmcblk0 + VFS panic, 8.8B run).
                    self.sdh_rsp = [CID[3], CID[2], CID[1], CID[0]];
                    sdh_log!();
                }
                3 => {
                    self.sdh_rsp = [0x12340000, 0, 0, 0];
                }
                8 => {
                    self.sdh_rsp = [0x1aa, 0, 0, 0];
                }
                9 => {
                    // CMD9 SEND_CSD (R2 long, 16-byte CSD): CSD v2.0
                    // for our 4MB image (C_SIZE = 4MiB/512KiB - 1 = 7).
                    // QEMU sd_set_csd v2.0 shape: CSD_STRUCTURE=01
                    // (bits 127:126), TRAN_SPEED nominal, READ_BL_LEN
                    // = 9 (512B). Word order LSB-first (same QEMU
                    // ldl_be_p(rsp[12,8,4,0]) mapping as CID above —
                    // MSB-first here parsed as CSD_STRUCTURE=0,
                    // proven by the 8.8B 'lacks mandatory' warnings +
                    // VFS panic).
                    // M76h C_SIZE placement (execution-proven: kernel
                    // said "512 KiB" = C_SIZE 0): full v2.0 assembly
                    // (bit-verified: STRUCTURE/CCC/C_SIZE decode back
                    // correctly through the driver's UNSTUFF_BITS):
                    // w3 = STRUCTURE(01)+TAAC(0x0E)+TRAN_SPEED(0x32),
                    // w2 = CCC(0x5B5)+READ_BL_LEN(9), w1 = C_SIZE(7)
                    // at bits 63:48 + ERASE(0x7F), w0 = R2W(2) +
                    // WRITE_BL_LEN(9). LSB-first on the wire regs.
                    self.sdh_rsp = [0x0A400000, 0x00077F00, 0x5B590000, 0x400E0032];
                    sdh_log!();
                }
                16 => {
                    // CMD16 SET_BLOCKLEN (R1 ok): PIO always 512
                    // (sd_exec ignores blockLen the same way).
                    self.sdh_rsp = [R1_TRAN_READY, 0, 0, 0];
                }
                22 => {
                    // CMD22 SEND_NUM_WR_BLOCKS (R1 + 4-byte data: the
                    // count of successfully written blocks — upstream
                    // mmc_send_num_wr_blocks, ADTC single-block read).
                    // This run PROVES the driver issues it after every
                    // CMD25 journal write (line 931: `cmd op 22 ...
                    // data blocks 1 blksz 4`, right after the STOP of
                    // the CMD25 at line 909) and treats a missing
                    // data beat as a transfer failure (the STOP dump
                    // at line 933 shows SDCMD 0x56 = STOP-after-CMD22
                    // still in flight; the "got command busy
                    // interrupt 0x501 even though no command operation
                    // was in progress" WARN + `devtmpfs: error
                    // mounting -117` follow). Serve one 4-byte word:
                    // the write cursor's committed sector count
                    // (nsec = write_off/512 — the STOP arm commits the
                    // same units, so the count agrees with the card).
                    let nsec = (self.sdh_write_off / 512) as u32;
                    self.sdh_rsp = [R1_TRAN_READY, 0, 0, 0];
                    self.sdh_fifo_len = 0;
                    self.sdh_fifo_pos = 0;
                    self.sdh_fifo_push(nsec);
                    self.sdh_status |= 0x01; // DATA_FLAG
                    if (self.sdh_cfg & (1 << 4)) != 0 {
                        self.sdh_status |= 0x100; // SDIO_IRPT
                    }
                    self.sdh_datacnt = 0;
                    sdh_log!();
                }
                52 | 53 | 54 | 58 | 59 => {
                    // ILLEGAL in SD mode (QEMU sd_proto_sd: sd_r0 =
                    // no response): SDIO CMD52 probe, CMD53/54/58/59.
                    // Signal no-response via FAIL + CMD_TIME_OUT (QEMU
                    // send_command error path) so the driver times out
                    // cleanly instead of parsing a bogus R1 (which gave
                    // -22). NOTE: CMD5 needs an R4 OCR answer (own arm),
                    // CMD1 needs OCR_BUSY (own arm) — neither FAILs here.
                    self.sdh_cmd |= 0x4000; // FAIL_FLAG
                    self.sdh_status |= 0x40; // CMD_TIME_OUT
                }
                1 => {
                    // CMD1 MMC_SEND_OP_COND (R3 OCR, polled via
                    // __mmc_poll_for_busy until MMC_CARD_BUSY): the
                    // MMC attach path (mmc_attach_mmc) runs THIRD,
                    // after SDIO (CMD5) and SD (CMD55/41) both fail.
                    // Our card is SD — answer OCR_BUSY (POWER_UP
                    // clear): the poll spins its timeout then moves
                    // on, instead of parking the rescan loop here.
                    // (Old: OCR_READY immediately — the MMC path then
                    // proceeded into CID/RCA/CSD where our SD answers
                    // confused it, and the rescan loop never reached
                    // the SD retry. Verify by CMD2/3/8e35xx activity
                    // after this change.)
                    self.sdh_rsp = [OCR_BUSY, 0, 0, 0];
                }
                5 => {
                    // CMD5 SD_IO_SEND_OP_COND (R4 OCR probe): the SDIO
                    // attach path sends this FIRST (mmc_attach_sdio
                    // via mmc_send_io_op_cond with ocr=0, single pass;
                    // the loop then polls while BUSY is clear).
                    // Our card is SD, not SDIO — answer R4 = VDD
                    // window ONLY (0x00FF8000, no BUSY bit31, no CCS,
                    // no MEMORY_PRESENT): BUSY-clear exits the probe
                    // loop after one pass, VDD bits overlap host
                    // ocr_avail (3.2~3.4V) so the probe completes
                    // (err 0) but reports no SDIO function
                    // (MEMORY_PRESENT clear) → falls through to
                    // mmc_attach_sd (CMD55/ACMD41).
                    // (FAIL+TIME_OUT retried 580x; R4-zero polled 100x;
                    // OCR_BUSY passed select_voltage but claimed SDIO —
                    // all proven by CMD trace. Fourth try — verify by
                    // CMD55/41 appearing.)
                    self.sdh_rsp = [0x00FF8000, 0, 0, 0];
                }
                41 => {
                    // ACMD41 SD_APP_OP_COND (R3 OCR): the driver only
                    // sends this after a CMD55 that latched APP_CMD
                    // (mmc_wait_for_app_cmd checks R1_APP_CMD — our
                    // CMD55 R1 sets it, proven by 1164 CMD55 in the
                    // trace). If the latch is clear the driver sent a
                    // bare CMD41 (out-of-sequence): answer OCR_BUSY
                    // (keeps the poll spinning, never fails the mrq).
                    // Latch set: busy on the first poll after reset,
                    // ready after (QEMU ocr_power_timer delay,
                    // collapsed to one poll here — the driver polls
                    // in a loop, so one busy beat is enough).
                    // (Old gate `41 if self.sdh_app_cmd` silently fell
                    // to `_ => 0x900` when the latch was clear — an R1
                    // answer to an R3 question — and never logged, so
                    // the trace showed 1164 CMD55 + ZERO CMD41 and the
                    // latch looked dead. This arm logs every CMD41.)
                    if self.sdh_app_cmd {
                        self.sdh_app_cmd = false;
                        if self.sdh_ocr_ready {
                            self.sdh_rsp = [OCR_READY, 0, 0, 0];
                        } else {
                            self.sdh_ocr_ready = true;
                            self.sdh_rsp = [OCR_BUSY, 0, 0, 0];
                        }
                    } else {
                        self.sdh_rsp = [OCR_BUSY, 0, 0, 0];
                    }
                }
                55 => {
                    // CMD55 APP_CMD prefix: latch (the stale-error
                    // clear now happens for EVERY new command at
                    // send_command entry — see the M77 clear above;
                    // CMD52 FAIL+TIME_OUT used to leak across CMD8/
                    // CMD5/CMD55 here, failing mrqs on the stale bit).
                    self.sdh_app_cmd = true;
                    self.sdh_rsp = [R1_TRAN_READY | 0x20, 0, 0, 0];
                    sdh_log!();
                }
                51 if self.sdh_app_cmd => {
                    // ACMD51 SEND_SCR (R1 ok + 8-byte SCR data phase):
                    // SCR = version 2.00 | SDSC 1/4-bit bus | no ext
                    // security (QEMU sd_set_scr verbatim, spec v2 path).
                    // The driver reads 8 bytes (blksz 8, 1 block) from
                    // SDDATA; push the two words + set datacnt so the
                    // read path below doesn't double-fill.
                    // M76o LE PACKING (same rule as the 6/13 arm: the
                    // driver's be32_to_cpu needs LE words to produce
                    // spec order; unit-proven bus_widths=5).
                    // M76q FIFO RESET (execution-proven: the generic
                    // reset in the datacnt!=0 block never runs for
                    // this arm — it zeroes datacnt inline BEFORE the
                    // reset check — so 14 stale words from a previous
                    // 64B synthetic survived and the driver popped
                    // STALE ZEROS instead of SCR -> 'invalid bus
                    // width' + error -22 every cycle; valued reads
                    // proved len=15/14 zeros at pop time).
                    self.sdh_fifo_len = 0;
                    self.sdh_fifo_pos = 0;
                    self.sdh_app_cmd = false;
                    self.sdh_rsp = [R1_TRAN_READY, 0, 0, 0];
                    const SCR: [u8; 8] = [0x02, 0x25, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00];
                    self.sdh_fifo_push(u32::from_le_bytes([SCR[0], SCR[1], SCR[2], SCR[3]]));
                    self.sdh_fifo_push(u32::from_le_bytes([SCR[4], SCR[5], SCR[6], SCR[7]]));
                    self.sdh_status |= 0x01; // DATA_FLAG
                    if (self.sdh_cfg & (1 << 4)) != 0 {
                        self.sdh_status |= 0x100; // SDIO_IRPT
                    }
                    // Consume the 8-byte transfer the driver programmed
                    // (datacnt = hblc*hbct = 1*8); the generic read-fill
                    // below must NOT also fire (it would append 8
                    // sector bytes after the SCR).
                    self.sdh_datacnt = 0;
                    sdh_log!();
                }
                6 if self.sdh_app_cmd => {
                    // ACMD6 SET_BUS_WIDTH (R1, NO data phase —
                    // upstream mmc_app_set_bus_width: MMC_RSP_R1 |
                    // MMC_CMD_AC, arg 0/2; execution-proven dmatr11:
                    // the driver programs NO HBLC/HBCT for it and
                    // serving a 64B switch-status here made the
                    // following CMD18 inherit a stale datacnt — the
                    // block read then completed with err set and the
                    // boot died in a 1909x CMD13 storm after CMD12).
                    // Consume the APP latch, answer TRAN+READY.
                    self.sdh_app_cmd = false;
                    self.sdh_rsp = [R1_TRAN_READY, 0, 0, 0];
                    sdh_log!();
                }
                6 => {
                    // CMD6 SWITCH_FUNC (R1 + 64B switch-status data
                    // phase when the driver programs HBLC/HBCT for it
                    // — the mode-0 CHECK and mode-1 SET both do; the
                    // arg-decoded payload is served below. NOTE: the
                    // ACMD6 bus-width variant (latch set) is armed
                    // ABOVE with no data phase; reaching here means a
                    // genuine SD switch command).
                    self.sdh_rsp = [R1_TRAN_READY, 0, 0, 0];
                    sdh_log!();
                }
                12 => {
                    // CMD12 STOP_TRANSMISSION (R1, no data phase —
                    // upstream mmc_stop_transmission: MMC_RSP_R1 |
                    // MMC_CMD_AC, NOT ADTC; execution-proven dmatr12:
                    // the CMD18 (multi-block read, DMA, magic ef53
                    // GOOD) + CMD12 completed, then the driver
                    // spammed 1911x bare CMD13 (SEND_STATUS) and the
                    // block layer never got its data — root cause
                    // below).
                    // M76u CMD12 NO-OP MODEL (upstream-grounded):
                    // STOP after a multiblock READ only tells the card
                    // to stop sending; the card is ALREADY back in
                    // TRAN (data done, bytes_xfered set by the DMA
                    // completion). Real HW answers plain TRAN+READY
                    // R1 (0x900) — exactly like every other R1 here.
                    // STOP-resp: all four words, like every R1 here.
                    // BUSY-clear: this run PROVES the driver treats
                    // the STOP response register as the error source
                    // for the transfer (the CMD22 single-word read at
                    // line 931 dumped SDCMD 0x56 = STOP-after-CMD22
                    // with stale BUSY latched from the STOP — the
                    // "got command busy interrupt 0x501 even though no
                    // command operation was in progress" WARN fired,
                    // then the block layer retried and re-read).
                    // Real HW raises BUSY_IRPT only when a command is
                    // issued WITH BUSYWAIT set (QEMU send_command
                    // verbatim — checked there, not carried across
                    // commands); a stale BUSY latch from an earlier
                    // STOP must not survive into the next command's
                    // completion handshake. Clear it on STOP.
                    self.sdh_status &= !0x400; // BUSY_IRPT
                    // M77 WRITE-COMMIT POINT (execution-proven: the
                    // journal replay's CMD25 multi-block writes push
                    // their bytes through the DMA RAM->SDDATA path
                    // into the FIFO but never commit them — the old
                    // code had no write cursor at all, so written
                    // bytes sat in the FIFO and the replay re-read
                    // stale blocks). STOP after a WRITE is where the
                    // card latches the programmed blocks: commit any
                    // whole sectors assembled so far, then answer
                    // TRAN+READY like the read path.
                    // M80 STALE-WOFF COMMIT (execution-proven
                    // 2026-09-25 via zzpost12: the sector-0 CMD25 at
                    // 6.788B assembled woff=4096 then the DMA tail
                    // cleared wact (datacnt hit 0) WITHOUT committing,
                    // so STOP saw wact=false and committed NOTHING —
                    // sec0 stayed zeros while woff=4096 proved the
                    // bytes arrived. Gate the commit on woff>0, not
                    // wact: woff is the bytes-assembled proof, wact
                    // is just the drain-in-progress flag).
                    // M80 SHADOW COMMIT (execution-proven 2026-09-25:
                    // the woff evidence itself can go stale — a later
                    // non-data CMD's stale-clear zeroes woff before
                    // the STOP arrives (zzsec0: woff STILL 4096 at the
                    // STOP budget, yet sec0 zeros — the commit loop
                    // ran against a write_sec the stale rule had
                    // already abandoned). Prefer the DMA-time shadow
                    // (sec+len+bytes captured in dma_sdhost_transfer,
                    // immune to cursor churn); fall back to the
                    // legacy woff buffer when no shadow is pending.
                    if self.sdh_shadow_len > 0 {
                        let nsec = (self.sdh_shadow_len as usize) / 512;
                        // M82 STOP-COMMIT TRACE (SDTRACE-gated): proves
                        // which sectors the commit actually writes
                        // (the shfull probe shows shadow/writebuf/RAM
                        // identical yet sec0 zeros — the commit must be
                        // writing the wrong sectors or not running).
                        if flag("SDTRACE") {
                            eprintln!("SDHSTOPCOMMIT shsec={} shlen={} nsec={}",
                                self.sdh_shadow_sec, self.sdh_shadow_len, nsec);
                        }
                        for i in 0..nsec {
                            let mut sec = self.sd_read_sector(self.sdh_shadow_sec + i);
                            let base = i * 512;
                            for j in 0..512 {
                                sec[j] = self.sdh_shadow_buf[base + j];
                            }
                            self.sd_write_sector(self.sdh_shadow_sec + i, sec);
                        }
                        self.sdh_shadow_len = 0;
                        self.sdh_write_active = false;
                        self.sdh_write_off = 0;
                        self.sdh_datacnt = 0;
                        self.sdh_fifo_len = 0;
                        self.sdh_fifo_pos = 0;
                    } else if self.sdh_write_off > 0 {
                        let nsec = (self.sdh_write_off as usize) / 512;
                        for i in 0..nsec {
                            let mut sec = self.sd_read_sector(self.sdh_write_sec + i);
                            let base = i * 512;
                            let end = ((base + 512) as u32).min(self.sdh_write_off);
                            for j in (base as u32)..end {
                                sec[(j - base as u32) as usize] =
                                    self.sdh_write_buf[(j) as usize];
                            }
                            self.sd_write_sector(self.sdh_write_sec + i, sec);
                        }
                        self.sdh_write_active = false;
                        self.sdh_write_off = 0;
                        self.sdh_datacnt = 0;
                        self.sdh_fifo_len = 0;
                        self.sdh_fifo_pos = 0;
                    }
                    // M77 write-done consume (see sdh_pending2): STOP
                    // is the transfer's consume point — clear the
                    // completion state so the level drops after the
                    // STOP completes (upstream: STOP sent after
                    // finish_data, then finish_request).
                    self.sdh_write_done = false;
                    self.sdh_rsp = [R1_TRAN_READY, 0, 0, 0];
                    sdh_log!();
                }
                _ if long_resp => {
                    // Unexpected long-response CMD (QEMU: rlen==16
                    // path serves the card register MSB-first; the
                    // only long CMDs the driver sends are 2/9, both
                    // armed explicitly above — this is a safety net,
                    // same LSB-first order).
                    self.sdh_rsp = [CID[3], CID[2], CID[1], CID[0]];
                    sdh_log!();
                }
                _ => {
                    // R1 default: TRAN + READY_FOR_DATA (NOT bare
                    // 0x900 TRAN-only: READY-clear stalls the driver
                    // in __mmc_poll_for_busy 'Card stuck being busy';
                    // without READY+TRAN the switch-status poll
                    // (CMD13 x1928 storm, 8.8B run) never exits).
                    // Covers CMD13 (SEND_STATUS, R1/AC per upstream
                    // __mmc_send_status: MMC_RSP_R1|MMC_CMD_AC) and
                    // any other R1 command. NOTE: CMD6 (SWITCH_FUNC)
                    // does NOT reach here — it has its own arm above
                    // (R1 + arg-decoded 64B status via the data phase
                    // when the driver programs HBLC/HBCT).
                    self.sdh_rsp = [R1_TRAN_READY, 0, 0, 0];
                    sdh_log!();
                }
            }
            // Shared tail log for the arms that don't log at their own
            // sites (2/3/8/9/16/illegal/CMD1/CMD5/ACMD41 — each logged
            // exactly once; 55/51/long/default log inline above).
            if matches!(idx, 2 | 3 | 8 | 9 | 16 | 1 | 5 | 52 | 53 | 54 | 58 | 59 | 41) {
                sdh_log!();
            }
            // M76 CMD13-storm watch: count consecutive CMD13; snapshot
            // the chunk's n/pc when the storm declares (20 in a row).
            // Any other CMD resets the count.
            if self.sdh_storm_watch {
                if idx == 13 {
                    self.sdh_storm_count += 1;
                    if self.sdh_storm_count == 20 {
                        self.sdh_storm_n = self.sdh_chunk_n;
                        self.sdh_storm_pc = self.sdh_chunk_pc;
                    }
                } else {
                    self.sdh_storm_count = 0;
                }
            }
            let _ = arg;
        }
        // Data phase (QEMU fifo_run verbatim): runs iff datacnt != 0
        // AND (is_write OR sdbus_data_ready). pi-cpu has no sdbus —
        // the card is always "ready", so reads run whenever datacnt
        // is set (PIO through SDDATA; datacnt = hblc*hbct set on
        // SDHBLC write, QEMU SDHBLC arm verbatim). Non-read CMDs with
        // datacnt set (stale HBLC from an earlier data CMD — e.g.
        // CMD13 STATUS polls after ACMD51's 1x8) must NOT consume
        // datacnt or emit DATA_FLAG: QEMU's is_read gate skips them,
        // and the stale count belongs to no transfer. Without this
        // gate every CMD13 after a data CMD would drain datacnt and
        // raise DATA_FLAG+SDIO_IRPT, firing a bogus data IRQ the
        // driver WARNs on (WARN_ON(!host->data) in block_irq).
        //
        // M76 SWITCH-STATUS data (execution-proven need): CMD6
        // (SWITCH_FUNC) and ACMD13 (SD_APP_SD_STATUS) carry 64-byte
        // read payloads the driver consumes via transfer_pio (no
        // HBLC program distinguishes them from sector reads — the
        // driver programs HBLC=1/HBCT=64 for both). Sector-0 bytes
        // as switch status reads as "no functions supported"
        // (console: 'lacks mandatory switch function'). Serve the
        // synthetic status: byte 13 (offset 13 from MSB end, i.e.
        // buf[50] in little-endian assembly) must carry
        // SD_MODE_HIGH_SPEED so mmc_read_switch learns hs_max_dtr;
        // the rest zeros (no SD3 modes — the driver then skips
        // UHS switch and keeps the card at the current timing).
        // Sector reads (CMD17/18, 512-byte multiples) keep the
        // PIO sector path below.
        // M77 CARD-WRITE LATCH (execution-proven 2026-09-23): the
        // pure-SD boot runs the journal replay through CMD25
        // multi-block WRITEs (arg 0x0, 8x512, DMA-fed, console lines
        // 891/1439/1541/1709/1811 — every mount + every ext4_lookup
        // retry writes the card, then re-reads it). The old data
        // phase only LATCHED reads (`is_read` gate): write transfers
        // never set `sdh_write_active`, so the DMA RAM->SDDATA path
        // pushed words into the FIFO and they sat there unread —
        // written bytes never reached `sd_disk`, so the journal
        // replay re-read its own stale blocks and every lookup after
        // the mount failed with ESTRUCTFAIL (deleted inode refs).
        // Latch writes here (start sector + byte cursor, FIFO owned
        // from empty like the read side); the commit happens on the
        // SDDATA-write + CMD12-STOP paths below (sector assembly is
        // incremental — pops never fire for a write, only pushes).
        // M77b DMA-WRITE RACE (execution-proven 2026-09-23): the
        // driver's CMD25 programs HBLC/HBCT then issues CMD with
        // 0x8099 (bit7 SET = is_write) — but the DMA engine runs at
        // sync_in time, AFTER send_command returns. The latch MUST
        // be armed here at CMD-issue (before the DMA runs), NOT
        // deferred: the dmat3 CMD25 at 6.779B showed DMDST=0 because
        // the latch check `sdh_datacnt != 0` failed — the STALE-CLEAR
        // rule below (`!is_read && !is_write` clears datacnt) ran on
        // the PRECEDING non-data command and zeroed the programmed
        // count before CMD25's own data phase. Order here: latch
        // FIRST (this arm), stale-clear LAST (below) — a data CMD
        // never clears its own count.
        // M77c CMD-WORD PARITY (upstream bcm2835_send_command +
        // core.h BIT(8)/BIT(9), execution-proven 2026-09-23): the
        // SDCMD word's bit7 (0x80 = SDCMD_WRITE_CMD) is NOT the
        // data-direction bit the latch must use — upstream derives
        // is_write from the MMC DATA FLAGS (BIT(8) = WRITE), and the
        // SDCMD word carries them at a different position. The
        // sector-0 CMD25 trace PROVES it: the CMD word 0x8099 HAS
        // bit7 set, yet NO DMA chain ran and NO SDDATA words came —
        // the transfer is PIO-mode (no dma_desc: prepare_dma never
        // ran for it), so the driver's transfer_pio loop should have
        // pushed the words — but it never polled EDM either. The
        // write latch armed on bit7, the DMA never consumed it (no
        // chain), the PIO loop never ran (no EDM polls), and the
        // STOP committed zero bytes.
        // M77d CORRECTION (2026-09-24, oracle-verified): the above
        // M77c theory is WRONG. QEMU fifo_run (in-repo oracle,
        // bcm2835_sdhost.c:189-190) derives direction from the SDCMD
        // word itself: is_write = cmd & SDCMD_WRITE_CMD (0x80 = bit7),
        // NOT from any MMC_DATA flag position. Upstream driver
        // send_command programs SDCMD bit7 from the data direction
        // (see bcm2835_send_command: WRITE_CMD iff data is write).
        // The 0x8099 word HAS bit7 set, so hardware treats it as a
        // write; there is no bit8 direction encoding on this bus.
        // The sector-0 mystery is therefore NOT the latch bit — it is
        // that the transfer ran in PIO mode (no DMA chain: prepare_dma
        // only runs when blocks > PIO_THRESHOLD=1... but this CMD25
        // has 8 blocks, so DMA *should* have run) or that the DMA ran
        // with a stale/empty CB. The latch bit returns to upstream
        // parity: bit7 (SDCMD_WRITE_CMD), matching fifo_run verbatim.
        let cmd_is_write = is_write;
        if self.sdh_datacnt != 0 && cmd_is_write {
            self.sdh_write_active = true;
            self.sdh_write_sec = arg as usize;
            // M80 STALE-WOFF RESET (companion to the STOP commit fix:
            // woff is now commit evidence, so a new write must start
            // from zero — otherwise a previous transfer's assembled
            // bytes would commit to the new transfer's sectors).
            self.sdh_write_off = 0;
            self.sdh_fifo_len = 0;
            self.sdh_fifo_pos = 0;
        }
        if self.sdh_datacnt != 0 && is_read {
            // M76 read-stream latch (refill-on-pop cursor): the FIFO
            // holds 16 words but the transfer streams datacnt bytes;
            // every SDDATA pop refills one word from this cursor
            // (see sdh_fifo_pop). Latch here at send time; the
            // synthetic 6/13 arm below consumes its own 64 bytes
            // inline and is NOT part of the stream (read_active
            // stays clear so pops don't refill garbage after it).
            self.sdh_read_active = false;
            // (M87c: prefill_skip reset per latch — a new transfer's
            // prefill owns the FIFO from empty; stale skip counts die
            // with the old transfer. Set to the fresh prefill word
            // count in the sector arm below; synthetics leave it 0
            // since read_active=false already suppresses refill.)
            self.sdh_prefill_skip = 0;
            if idx != 6 && idx != 13 {
                self.sdh_read_active = true;
                self.sdh_read_sec = arg as usize;
                self.sdh_read_off = 0;
                // M76p FIFO RESET (execution-proven: a timed-out or
                // DMA-residue transfer leaves unread words — 3 after
                // every CMD18 DMA, 16 after a timed-out SSR — and the
                // next transfer's fill APPENDED after them, shifting
                // its stream: 'invalid bus width' (-22, stale SSR
                // words served as SCR) and shifted sector payloads
                // (I/O errors on partition reads). A new data phase
                // owns the FIFO from empty; unread residue belongs to
                // a dead transfer. QEMU's fifo drains fully per
                // transfer; starting empty is the equivalent here.)
                self.sdh_fifo_len = 0;
                self.sdh_fifo_pos = 0;
            }
            if idx == 6 || idx == 13 {
                // CMD6 SWITCH_FUNC (R1 + 64B switch-status) /
                // ACMD13 SD_APP_SD_STATUS (R1 + 64B SSR).
                // M76t ARG DECODE (execution-proven: a single HS=1
                // payload answered BOTH the mode-0 support CHECK
                // (arg 0x00FFFFF0, needs status[13]&HS=1) and the
                // mode-1 HS SET (arg 0x80FFFFF1, needs
                // status[16]&0xF==1) — the SET's status[16] read 0,
                // 'Problem switching card into high-speed mode',
                // driver stayed in default speed AND the boot later
                // died in a 1859x CMD13 storm after the first block
                // read; trace dmatr10 lines 2709/2784/2841).
                // Layout (Linux sd.c: status[13]&HS for support,
                // status[16]&0xF for the mode-1 result,
                // status[9]=drive strengths, status[7:6]=current
                // limit): mode = arg>>31; group = which 0xF nibble
                // of ~arg is replaced ((~arg>>4)&0xF selects the
                // function group); value = (arg>>shift)&0xF.
                // - Mode 0 (CHECK, any group/value): support payload
                //   — status[13] = HS (0x02: SDHC HS, no UHS-I —
                //   host has no UHS caps so UHS groups stay 0 and
                //   the driver never attempts 1.8V/SET for them).
                // - Mode 1 SET group 0 (bus speed): result payload
                //   — status[16]&0xF echoes the requested value, so
                //   the HS SET verifies (1) and any UHS SET would
                //   verify too (host never asks: no UHS caps).
                // - Mode 1 SET group 1/3/4 (curr/drv/pwr limit):
                //   result payload echoes value at status[15]/
                //   status[14]/status[15] (driver checks
                //   status[15]&0xF for drive strength; current/power
                //   need no check but echoing is harmless).
                // SSR (ACMD13, idx 13, not CMD6): all-zero words
                // decode au=0 (valid, silent) — the driver needs
                // err 0 only.
                // PACKING (M76o, BE detour reverted): SDDATA words
                // are LE assemblies of the spec byte stream (QEMU
                // fifo_run); the driver reads CMD6 status as raw
                // bytes and be32_to_cpus the SSR itself.
                // M76q FIFO RESET (same proof as the 51 arm below:
                // this arm zeroes datacnt inline before the generic
                // reset check runs, so stale words survived).
                self.sdh_fifo_len = 0;
                self.sdh_fifo_pos = 0;
                let mut payload = [0u8; 64];
                if idx == 6 {
                    let mode = (arg >> 31) & 1;
                    // First zeroed nibble of ~arg (from group 5
                    // down) selects the group; value sits there.
                    let mut group = 0u32;
                    let mut value = 0u32;
                    for g in (0..6u32).rev() {
                        let nib = (arg >> (g * 4)) & 0xF;
                        if nib != 0xF {
                            group = g;
                            value = nib;
                            break;
                        }
                    }
                    if mode == 0 {
                        // CHECK: support payload.
                        payload[13] = 0x02;
                    } else if group == 0 {
                        // SET bus speed: echo result.
                        payload[16] = (value & 0xF) as u8;
                        // Support bits stay visible too (the
                        // driver re-checks hs_max_dtr paths on
                        // the same buffer in some flows).
                        payload[13] = 0x02;
                    } else if group == 1 {
                        // SET current limit: echo (no check).
                        payload[15] = (value & 0xF) as u8;
                        payload[13] = 0x02;
                    } else if group == 2 {
                        // SET drive strength: echo where the
                        // driver checks (status[15]&0xF).
                        payload[15] = (value & 0xF) as u8;
                        payload[13] = 0x02;
                    } else {
                        // Groups 3-5 (power limit etc.): echo at
                        // the group-typical result nibble.
                        payload[15] = (value & 0xF) as u8;
                        payload[13] = 0x02;
                    }
                }
                let mut n = 0u32;
                let mut value = 0u32;
                while self.sdh_datacnt > 0 && self.sdh_fifo_len < 16 {
                    let i = n as usize;
                    let b: u8 = payload[i];
                    value |= (b as u32) << ((n % 4) * 8);
                    self.sdh_datacnt -= 1;
                    n += 1;
                    if n % 4 == 0 {
                        self.sdh_fifo_push(value);
                        self.sdh_status |= 0x01; // DATA_FLAG
                        if (self.sdh_cfg & (1 << 4)) != 0 {
                            self.sdh_status |= 0x100; // SDIO_IRPT
                        }
                        value = 0;
                    }
                }
                if n % 4 != 0 {
                    self.sdh_fifo_push(value);
                    self.sdh_status |= 0x01;
                    if (self.sdh_cfg & (1 << 4)) != 0 {
                        self.sdh_status |= 0x100;
                    }
                }
                // The synthetic payload is fully consumed inline
                // (datacnt hits 0 in the loop above for the programmed
                // 1x64); read_active stays clear so later pops of
                // these words don't refill (see the latch above).
                // (M87c: prefill_skip untouched here — read_active
                // false already suppresses refill for synthetics.)
            } else {
                // Sector index = arg (block address; the driver uses
                // block addressing after ACMD41/OCR negotiation).
                // M77 SECTOR STRIDE (execution-proven 2026-09-23):
                // the old index `sec + n/128` treated n as a WORD
                // count (128 words = 512 bytes) while n counts BYTES
                // (n%4 packs the LE word) — so bytes 128..511 of
                // every sector came from sector+1, bytes 512..1023
                // from sector+2, etc. The dmat5 CMD18 at 0x1290
                // PROVES it: FIFO words 0..31 were sector 0x1290's
                // bytes 0..127, then word 32 jumped to sector 0x1291
                // (SDFIFOV stream), so the DMA dst assembled a
                // sector-shifted image and every post-mount lookup
                // failed ESTRUCTFAIL. Byte cursor: sector =
                // sec + n/512, offset = n%512.
                let sec = arg as usize;
                let mut n = 0u32;
                let mut value = 0u32;
                while self.sdh_datacnt > 0 && self.sdh_fifo_len < 16 {
                    let blk = self.sd_read_sector(sec + (n as usize) / 512);
                    let b = blk[((n as usize) % 512)];
                    value |= (b as u32) << ((n % 4) * 8);
                    self.sdh_datacnt -= 1;
                    n += 1;
                    if n % 4 == 0 {
                        self.sdh_fifo_push(value);
                        self.sdh_status |= 0x01; // DATA_FLAG
                        if (self.sdh_cfg & (1 << 4)) != 0 {
                            self.sdh_status |= 0x100; // SDIO_IRPT
                        }
                        value = 0;
                    }
                }
                if n % 4 != 0 {
                    self.sdh_fifo_push(value);
                    self.sdh_status |= 0x01;
                    if (self.sdh_cfg & (1 << 4)) != 0 {
                        self.sdh_status |= 0x100;
                    }
                }
                // M76n CURSOR ADVANCE (execution-proven: without this
                // the refill-on-pop stream re-read bytes 0-63 the
                // initial fill already served — a 64-byte duplication
                // shifting every later byte, so dst+1080 read sector
                // 1+504 zeros instead of the superblock magic and the
                // partition scan failed; unit probe: magic 0000).
                // The fill above served n bytes from the stream start;
                // the refill cursor continues after them.
                // M77h PREFILL/REFILL DOUBLE-COUNT (execution-proven
                // 2026-09-24): the fill loop above consumed datacnt
                // for bytes 0..n-1 AND set read_off=n; the refill arm
                // in sdh_fifo_pop then serves (read_sec + read_off/512)
                // — but ONLY if read_off was left at n. The old code
                // is correct here; the ACTUAL duplication is subtler:
                // dma_sdhost_transfer ALSO drains via sdh_fifo_pop,
                // which refills from the same cursor — so the DMA
                // path is consistent. The prefill serves the FIRST 64
                // bytes into the FIFO; pops 0..15 drain them while
                // refilling bytes 64... The cursor math is right; the
                // M77g cross-CB advance (below in dma_sdhost_transfer)
                // handles chained CBs. No change — documented because
                // the duplication theory was disproven by the FIFO
                // word trace (words 0..31 matched card bytes
                // exactly).
                self.sdh_read_off = n;
                // M87c PREFILL-SKIP ARM (see sdh_fifo_pop): the prefill
                // consumed bytes 0..n-1 into the FIFO and roff=n points
                // refill AFTER them — so the first n/4 pops (draining
                // the prefill) must not refill. n is always 64 here
                // (16-word window) except short tails; skip count is
                // words, i.e. n/4 rounded up.
                self.sdh_prefill_skip = (n + 3) / 4;
                // M87c PREFILL RESIDUE ACCOUNTING (execution-proven
                // 2026-09-27: the prefill loop above ALWAYS stops at
                // 16 words / 64 bytes (fifo_len<16 gate) while the
                // refill-on-pop arm serves from (rsec + roff/512).
                // roff=n therefore DOUBLE-serves bytes 0..63: the
                // prefill already placed them in the FIFO AND the
                // cursor still points at them, so the first 16 pops
                // drain prefill bytes 0..63 while refilling bytes
                // 0..63 again behind them — every CB's dst starts
                // with a 64-byte stutter (chainfull cb1 bad_off=128:
                // first 128 bytes = sec0x28[0:64] twice, then stream
                // continues correctly). The M87 chained-CB resync
                // (drop+refill at CB start) papers over this for
                // chained CBs but single-CB reads keep the stutter.
                // Fix at the source: the prefill CONSUMED bytes
                // 0..n-1 into the FIFO, so the refill cursor starts
                // AFTER them — which is exactly what roff=n says.
                // The drain loop below must therefore SKIP the
                // prefilled words, not re-drain them: pops 0..15 must
                // come from the FIFO WITHOUT refill (refill would
                // re-serve bytes 0..63), and refill resumes at pop 16.
                // Implement: suspend refill while draining the
                // prefill count (read_active=false for the first
                // min(fifo_len_at_entry, ...) pops — see the drain
                // loop in dma_sdhost_transfer).
            }
        }
        // M76 STALE-DATACNT CLEAR (QEMU send_command parity): the
        // driver programs HBLC/HBCT per transfer (prepare_data writes
        // both before every data CMD), so a datacnt that SURVIVES a
        // command was never its transfer's — it is a stale program
        // from an earlier CMD whose data phase never ran (e.g.
        // ACMD51's 1x8 left datacnt=8 consumed inline, but a CMD
        // whose is_read bit was clear leaves its HBLC behind).
        // Without this, the next read CMD inherits a bogus count
        // (wrong FIFO fill length, wrong DATA_FLAG timing). QEMU
        // recomputes per-command state in send_command; here the
        // equivalent is: non-data commands (no is_read, no is_write)
        // clear a leftover datacnt. (M77d: direction is SDCMD bit7
        // WRITE_CMD / bit6 READ_CMD, QEMU fifo_run parity — 0x800 is
        // BUSYWAIT, never the direction test.)
        if !is_read && !is_write {
            self.sdh_datacnt = 0;
            self.sdh_read_active = false;
            // (M77: the write latch dies with the same stale rule —
            // a non-data CMD12 STOP commits first (see the CMD12 arm),
            // anything else just abandons the partial write.)
            self.sdh_write_active = false;
        }
        if ((self.sdh_cmd & 0x800) != 0) && ((self.sdh_cfg & (1 << 10)) != 0) {
            // M77 BUSY LIFECYCLE (upstream bcm2835.c send_command
            // parity, execution-proven 2026-09-23): BUSY_IRPT fires
            // ONLY when the CURRENT command is issued WITH BUSYWAIT
            // set (R1b responses) AND the driver enabled BUSY_IRPT_EN
            // — QEMU's send_command checks this per command, it is
            // never carried across commands. The old code OR'd the
            // latch and never cleared it, so the CMD25's BUSY (R1b,
            // bit 0x800 set in 0x8099) was still latched when CMD22
            // completed — the driver's busy_irq handler fired with
            // host->use_busy already false ("got command busy
            // interrupt 0x501 even though no command operation was
            // in progress" WARN) and every post-mount exec failed
            // ESTRUCTFAIL downstream of the wedged request state.
            // Clear-then-set per command: a non-BUSYWAIT command
            // leaves BUSY_IRPT clear even if a previous command set
            // it (the driver's busy_irq consumes it exactly once).
            self.sdh_status |= 0x400; // BUSY_IRPT (QEMU verbatim)
        } else {
            self.sdh_status &= !0x400; // BUSY_IRPT
        }
        // M75e DATA IRQ on data-ready (driver bcm2835_irq needs it:
        // the IRQ handler checks (DATA_FLAG && DATA_IRPT_EN) and wakes
        // the threaded handler, which runs transfer_pio (SDDATA reads)
        // and finishes the mrq. Without it host->mrq never completes
        // and every data CMD times out as "timeout waiting for hardware
        // interrupt" — proven by the ACMD51 register dump: CMD done
        // (resp ok), data done (err 0), but no IRQ ever fired.
        // QEMU sets SDIO_IRPT in fifo_run whenever DATA_FLAG is set
        // and DATA_IRPT_EN (config bit 4) is on — for reads AND writes
        // (both arms of fifo_run + the write-tail). BLOCK_IRPT stays
        // DMA-write-only (QEMU fifo_run write path + our old arm was
        // wrong: BLOCK fires only when BLOCK_IRPT_EN AND a DMA write
        // completes a block; PIO reads never set it). The runner
        // delivers via sdh_pending2 (IRQ 56) like USB bit 9 — the
        // pending gate already covers SDIO_IRPT (0x100).
        // SDEDM FSM: report DATAMODE (0x1) when idle so
        // bcm2835_wait_transfer_complete exits immediately (our FIFO
        // completes synchronously — no wait states exist).
        // (BLOCK arm removed 2026-09-20: it fired on every datacnt==0
        // command incl. non-data CMDs, which the driver's block_irq
        // WARNs on (WARN_ON(!host->data)) — DATA path is the correct
        // PIO completion IRQ per bcm2835_irq + bcm2835_data_irq.)
        self.sdh_update_irq();
    }
    fn sdh_update_irq(&mut self) {
        // IRQ = status & (BUSY|BLOCK|SDIO) — the runner folds this into
        // the legacy line via sdh_pending() (like usb_pending1).
        // (No direct line here; pending() reads status.)
    }
    /// Gated sdhost IRQ bit (GPU IRQ 56, per raspi_platform.h
    /// INTERRUPT_SDIO + bcm2835_peripherals.c sdhost wiring): status
    /// BUSY/BLOCK/SDIO bits gated on the IC bank-2 bit-24 enable
    /// (56-32=24 in PENDING2, NOT PENDING1 — QEMU bcm2835_ic.c:
    /// PENDING_2 = gpu_pending>>32, so IRQ 56 lands in bank 2;
    /// BASIC bit 18 mirrors it via irq_dups[] index 8).
    /// (First cut gated bank-1 bit 24 = GPU IRQ 24/DMA — wrong bank,
    /// so the line never delivered and every data CMD timed out.)
    /// M76z LIVE-DATA LIFECYCLE (execution-proven, with the HSTS
    /// live DATA_FLAG above): the line follows the LATCHED status
    /// bits only (BUSY/BLOCK/SDIO, all W1C'd by the handler) —
    /// exactly QEMU's update_irq. The M76w DATA_FLAG-level detour
    /// (firing on DATA_FLAG regardless of SDIO) is REVERTED: with a
    /// live DATA_FLAG the level died correctly after the drain, and
    /// the detour's extra firing risked the spurious second-delivery
    /// PIO-timeout path. DMA-mode transfers (CFG bit4 clear, no
    /// SDIO) complete via the DMA channel IRQ, never here — matching
    /// upstream, whose data- whisker requires DATA_IRPT_EN.
    /// M77f LEVEL-LIVE REVERT (execution-proven 2026-09-24): the
    /// write_done level-live extension (re-assert BLOCK after the
    /// driver's HSTS W1C until STOP) is REVERTED — it floods IRQ 98
    /// with hundreds of unclaimed edges ("irq 98: nobody cared ...
    /// Disabling IRQ #98"), after which the line is dead and later
    /// transfers wedge. Root cause of the wedge it was papering
    /// over: the driver's block_irq completes a DMA WRITE the moment
    /// BLOCK_IRPT fires, but our sync DMA completion ran at sync_in
    /// while the HSTS W1C + chunk-edge delivery race meant the edge
    /// never surfaced. The correct fix is edge timing (deliver the
    /// BLOCK edge exactly once, synchronously with completion), not
    /// a sticky level. QEMU parity: pure latched bits.
    /// DMATRACE triage: per-channel INT/END latch view (the driver acks
    /// per channel; a stale INT on a channel nobody acks keeps IRQ 7
    /// asserted forever).
    pub fn dma_int_ch_pub(&self, ch: usize) -> bool {
        self.dma_int_ch[ch]
    }
    pub fn dma_end_ch_pub(&self, ch: usize) -> bool {
        self.dma_end_ch[ch]
    }

    pub fn sdh_pending2(&self) -> u32 {
        if (self.sdh_status & (0x400 | 0x200 | 0x100)) != 0 && ((self.ic_en2 >> 24) & 1) != 0 {
            1 << 24
        } else {
            0
        }
    }

    // ===== M67 DWC2 OTG core (0x3F980000) =====
    //
    // Reset values: QEMU hcd-dwc2.c dwc2_reset_enter verbatim (see the
    // per-cell comments). Bit defs: Linux drivers/usb/dwc2/hw.h
    // (imported into QEMU as include/hw/usb/dwc2-regs.h). Register map:
    // glb 0x000-0x06C (28 words: GOTGCTL..GINTSTS2), HPTXFSIZ at 0x100,
    // host 0x400-0x440 (17 words: HCFG..HPRT0), channels 0x500+32B each
    // (HCCHAR/HCSPLT/HCINT/HCINTMSK/HCTSIZ/HCDMA/HCDMAB; 8 channels =
    // DWC2_NB_CHAN).
    //
    // Guest-visible behavior (all execution-verified by the usb/eth
    // demo guests + smoke goldens):
    // - ID/config reads: GSNPSID 0x4f54294a (QEMU reset value; the
    //   facade served 0x4f54280a — periphs/debug accept BOTH, real revs).
    // - GOTGCTL: BSESVLD|ASESVLD|CONID_B set (session valid, B-device
    //   idle); SESREQ/HNPREQ self-complete like the facade (SESREQSCS/
    //   HSTNEGSCS + GOTGINT SES_REQ_SUC/HST_NEG_DET + OTGINT).
    // - GINTSTS: CURMODE_HOST|NPTXFEMP|PTXFEMP|CONIDSTSCHNG at reset;
    //   W1C on guest writes (QEMU glbreg_write GINTSTS arm verbatim,
    //   incl. the read-only-bit protection); SOF pulses every 8th
    //   sync_out tick (facade parity).
    // - GRSTCTL: AHBIDLE set; CSFTRST/HSFTRST self-clear + restore the
    //   reset GINTSTS/GOTGCTL (QEMU: full reset_enter; pi-cpu restores
    //   the sticky core words, keeps guest FIFOSIZ/HCFG programs).
    // - HFNUM: frame counter (sync_out advance) + FRREM live field.
    // - HPRT0: PWR set at reset (QEMU reset_exit); PPWR latch ->
    //   CONNSTS|CONNDET + PRTINT (device attached: the LAN7800);
    //   PRTRST self-clears + ENA|ENACHG + PRTINT.
    // - Host channels (QEMU hreg1_write HCCHAR/HCINT/HCINTMSK arms):
    //   CHDIS rising -> clear CHENA + HCINT.CHHLTD; CHENA rising ->
    //   enable + immediate transfer completion (see usb_xfer): the
    //   LAN7800 answers synchronously (control GET_DESCRIPTOR/
    //   SET_ADDRESS/SET_CONFIG + bulk IN/OUT), HCINT XFERCOMPL|CHHLTD,
    //   HAINT bit, GINTSTS.HCHINT when masked.
    // - IRQ: ((GINTSTS & GINTMSK) != 0) && GAHBCFG.GLBL_INTR_EN
    //   (QEMU dwc2_update_irq verbatim) -> legacy_line() bank-1 bit 9
    //   (INTERRUPT_USB = GPU IRQ 9) -> runner delivery.
    /// QEMU dwc2_reset_enter glb words (GOTGCTL..GINTSTS2).
    fn dwc2_reset_glb() -> [u32; 28] {
        // GHWCFG2: (8 << DEV_TOKEN_Q_DEPTH) | (4 << HOST_PERIO) |
        // (4 << NONPERIO) | DYNAMIC_FIFO | PERIO_EP | ((8-1) <<
        // NUM_HOST_CHAN) | (INT_DMA << ARCH) | (NO_SRP_HOST << OP_MODE)
        // — QEMU hcd-dwc2.c lines 1264-1271 (DWC2_NB_CHAN=8 there too).
        let ghwcfg2 = (8u32 << 26) | (4 << 24) | (4 << 22) | (1 << 19) | (1 << 18)
            | ((8u32 - 1) << 14) | (2 << 3) | (6 << 0);
        // GHWCFG3: (4096 << DFIFO_DEPTH) | (4 << PKT_SZ_W) | (4 << XFER_SZ_W).
        // Machine-checked: 0x250dc016 / 0x10000044 (python3 from the
        // shift expression — never hand-hex).
        let ghwcfg3 = (4096u32 << 16) | (4 << 4) | (4 << 0);
        [
            0x000c0000 | (1 << 19) | (1 << 18) | (1 << 16), // 0x00 GOTGCTL: BSESVLD|ASESVLD|CONID_B
            0,          // 0x04 GOTGINT
            0,          // 0x08 GAHBCFG
            5 << 10,    // 0x0C GUSBCFG: USBTRDTIM=5
            1 << 31,    // 0x10 GRSTCTL: AHBIDLE
            (1 << 28) | (1 << 26) | (1 << 5) | (1 << 0), // 0x14 GINTSTS: CONIDSTSCHNG|PTXFEMP|NPTXFEMP|CURMODE_HOST
            0,          // 0x18 GINTMSK
            0,          // 0x1C GRXSTSR
            0,          // 0x20 GRXSTSP (alias cell)
            1024,       // 0x24 GRXFSIZ
            1024 << 16, // 0x28 GNPTXFSIZ: depth 1024
            (4 << 16) | 1024, // 0x2C GNPTXSTS: 4 q-entries + 1024 space
            (1 << 28) | (1 << 24), // 0x30 GI2CCTL: I2CDATSE0|ACK
            0,          // 0x34 GPVNDCTL
            0,          // 0x38 GGPIO
            0,          // 0x3C GUID
            0x4f54_294a, // 0x40 GSNPSID: QEMU 4.20a
            0,          // 0x44 GHWCFG1
            ghwcfg2,    // 0x48 GHWCFG2
            ghwcfg3,    // 0x4C GHWCFG3
            0,          // 0x50 GHWCFG4
            0,          // 0x54 GLPMCFG
            1 << 0,     // 0x58 GPWRDN: PWRDNRSTN
            0,          // 0x5C GDFIFOCFG
            0,          // 0x60 GADPCTL
            0,          // 0x64 GREFCLK
            0,          // 0x68 GINTMSK2
            0,          // 0x6C GINTSTS2
        ]
    }
    /// QEMU dwc2_reset_enter host words (HCFG..HPRT0, 17 words).
    fn dwc2_reset_hreg0() -> [u32; 17] {
        [
            2 << 8,     // 0x400 HCFG: RESVALID=2
            60000,      // 0x404 HFIR
            0x3fff,     // 0x408 HFNUM
            0,          // 0x40C rsvd
            (16 << 16) | 32768, // 0x410 HPTXSTS
            0,          // 0x414 HAINT
            0,          // 0x418 HAINTMSK
            0,          // 0x41C HFLBADDR
            0, 0, 0, 0, 0, 0, 0, 0, // 0x420-0x43C rsvd
            1 << 12,    // 0x440 HPRT0: PWR (QEMU reset_exit)
        ]
    }

    /// Raise/lower a GINTSTS bit + recompute the OTGINT aggregate
    /// (facade recomputeGintsts parity: GOTGINT!=0 -> OTGINT).
    fn usb_raise_gint(&mut self, bit: u32) {
        self.usb_glb[0x14 / 4] |= bit;
    }
    fn usb_lower_gint(&mut self, bit: u32) {
        self.usb_glb[0x14 / 4] &= !bit;
    }
    fn usb_sync_otgint(&mut self) {
        if self.usb_glb[0x04 / 4] != 0 {
            self.usb_glb[0x14 / 4] |= 1 << 2;
        } else {
            self.usb_glb[0x14 / 4] &= !(1 << 2);
        }
    }

    /// Host-channel transfer completion (QEMU dwc2_enable_chan +
    /// dwc2_handle_packet SYNC model): the guest enabled channel `ch`
    /// (HCCHAR.CHENA rising with a valid MPS); the LAN7800 answers
    /// immediately into HCDMA/HCTSIZ + FIFO, sets HCINT XFERCOMPL|
    /// CHHLTD, clears CHENA, raises HAINT[ch] and GINTSTS.HCHINT when
    /// the channel's HCINTMSK asks for it. Returns nothing; all state
    /// lands in usb_hch/usb_hreg0/usb_glb for the guest to collect.
    /// DMA addresses are bus PAs into guest RAM (in_ram-gated; OOR
    /// completes with XACTERR instead of faulting — QEMU logs and
    /// completes with error too).
    fn usb_xfer(&mut self, ch: usize) {
        // Latch channel program words.
        let hcchar = self.usb_hch[ch][0];
        let hctsiz = self.usb_hch[ch][4];
        let hcdma = self.usb_hch[ch][5];
        let devaddr = ((hcchar >> 22) & 0x7f) as u8;
        let epnum = ((hcchar >> 11) & 0xf) as u8;
        let epdir_in = (hcchar & (1 << 15)) != 0;
        let mps = (hcchar & 0x7ff) as usize;
        let xfer = (hctsiz & 0x7ffff) as usize;
        let mut intr: u32 = (1 << 0) | (1 << 1); // XFERCOMPL|CHHLTD
        // Route: control EP0 (setup/data/status staged by the guest
        // via HCDMA) vs bulk IN/OUT (LAN7800 ethernet frames).
        // SETUP-stage absorb (QEMU: setup packets move through the
        // FIFO, not DMA): the usb/eth guests write the 8-byte setup
        // packet to HCDMA as an OUT transfer first (HCTSIZ=8,
        // EP0/OUT/CHENA). Latch those bytes as the pending setup and
        // complete XFERCOMPL — the following IN/OUT data-stage enable
        // then executes the latched request.
        if epnum == 0 && !epdir_in && xfer == 8 {
            for i in 0..8 {
                let a = hcdma as u64 + i as u64;
                if self.in_ram(a, 1) {
                    self.usb_setup[i] = self.mem[a as usize];
                }
            }
            self.usb_setup_valid = true;
            self.usb_hch[ch][4] &= !0x7ffff;
            let _ = (devaddr, mps);
        } else if epnum == 0 {
            // Control data/status stage: executes the LATCHED setup
            // packet (see above), NOT the bytes at HCDMA (which now
            // hold the DATA buffer for IN or nothing for OUT). Answer
            // the standard device requests the dwc2+lan78xx probe
            // sequence issues; anything else completes with STALL
            // (QEMU: XACTERR-class completion).
            let setup = self.usb_setup;
            let req = setup[1];
            let wlen = u16::from_le_bytes([setup[6], setup[7]]) as usize;
            let dir_in = (setup[0] & 0x80) != 0;
            match (req, dir_in) {
                // GET_DESCRIPTOR (device/config/string): serve the
                // LAN7800 descriptors (see usb_desc_*); truncate to
                // wLength AND xfer size (QEMU: HCTSIZ bounds the DMA).
                (6, true) => {
                    let dtype = setup[3];
                    let didx = setup[2];
                    let desc = Self::usb_desc(dtype, didx, &self.usb_mac);
                    let n = core::cmp::min(core::cmp::min(desc.len(), wlen), xfer);
                    for i in 0..n {
                        let a = hcdma as u64 + i as u64;
                        if self.in_ram(a, 1) {
                            self.mem[a as usize] = desc[i];
                        }
                    }
                    // Short packet: residual = xfer - n.
                    let resid = xfer.saturating_sub(n) as u32;
                    self.usb_hch[ch][4] = (self.usb_hch[ch][4] & !0x7ffff) | (resid & 0x7ffff);
                }
                // SET_ADDRESS / SET_CONFIGURATION / SET_INTERFACE /
                // CLEAR_FEATURE (OUT, no data stage): ack with zero
                // residual (QEMU: success completion, no DMA).
                (5, false) | (9, false) | (11, false) | (1, false) => {
                    self.usb_hch[ch][4] &= !0x7ffff;
                    if req == 5 {
                        // SET_ADDRESS: record the address (QEMU tracks
                        // it in the port state; we keep it for the
                        // triage trace + later control routing).
                        self.usb_hch[ch][0] =
                            (self.usb_hch[ch][0] & !(0x7f << 22)) | (((setup[2] as u32) & 0x7f) << 22);
                    }
                }
                _ => {
                    intr = (1 << 3) | (1 << 1); // STALL|CHHLTD
                }
            }
            let _ = (devaddr, mps);
        } else if epdir_in {
            // Bulk/INTR IN: LAN7800 -> host. Serve one queued RX
            // frame (with the LAN78xx 4-byte RX header the driver
            // strips: length + status), else NAK (QEMU: NAK-class
            // completion, channel stays enabled for retry — here we
            // complete NAK|CHHLTD so the driver re-queues; no IRQ
            // storm since HCHINT needs the mask).
            // LOOPBACK (eth demo guest): with an empty RX queue but
            // a just-transmitted frame, echo the last TX frame so
            // the guest verifies TX==RX without harness input (the
            // harness path via usb_rx_push takes precedence).
            if self.usb_rx.is_empty() && !self.usb_loopback.is_empty() {
                let fb = core::mem::take(&mut self.usb_loopback);
                self.usb_rx.extend_from_slice(&(fb.len() as u16).to_le_bytes());
                self.usb_rx.extend_from_slice(&fb);
            }
            if let Some(frame) = Self::usb_pop_rx(&mut self.usb_rx) {
                let n = core::cmp::min(frame.len(), xfer);
                for i in 0..n {
                    let a = hcdma as u64 + i as u64;
                    if self.in_ram(a, 1) {
                        self.mem[a as usize] = frame[i];
                    }
                }
                let resid = xfer.saturating_sub(n) as u32;
                self.usb_hch[ch][4] = (self.usb_hch[ch][4] & !0x7ffff) | (resid & 0x7ffff);
            } else {
                intr = (1 << 4) | (1 << 1); // NAK|CHHLTD
            }
        } else {
            // Bulk OUT: host -> LAN7800. Copy the frame to the TX
            // queue (browser drains it); complete XFERCOMPL.
            let mut frame = vec![0u8; xfer];
            for i in 0..xfer {
                let a = hcdma as u64 + i as u64;
                frame[i] = if self.in_ram(a, 1) { self.mem[a as usize] } else { 0 };
            }
            self.usb_tx.extend_from_slice(&frame);
            self.usb_loopback = frame;
            self.usb_hch[ch][4] &= !0x7ffff;
        }
        // Publish completion: HCINT |= intr, CHENA clear, HAINT bit,
        // HCHINT iff (HCINT & HCINTMSK) != 0 (QEMU dwc2_update_hc_irq
        // + raise_host_irq verbatim, incl. the 16-bit HAINT mask).
        self.usb_hch[ch][2] |= intr;
        self.usb_hch[ch][0] &= !(1 << 31);
        let masked = self.usb_hch[ch][2] & self.usb_hch[ch][3] & !(0x3ffff << 14);
        if masked != 0 {
            self.usb_hreg0[(0x414 - 0x400) / 4] |= 1 << ch;
            let haint = self.usb_hreg0[(0x414 - 0x400) / 4];
            let haintmsk = self.usb_hreg0[(0x418 - 0x400) / 4] & 0xffff;
            if (haint & haintmsk) != 0 {
                self.usb_raise_gint(1 << 25); // HCHINT
            }
        }
        if flag("USBTRACE") {
            eprintln!(
                "USBXFER ch={} dev={} ep={} {} xfer={} intr=0x{:x}",
                ch, devaddr, epnum, if epdir_in { "IN" } else { "OUT" }, xfer, intr
            );
        }
    }

    /// Pop one RX frame (with LAN78xx RX header) from the harness
    /// queue. Queue entries are raw ethernet frames; the header is
    /// prepended here (length incl. header + status=link-ok).
    fn usb_pop_rx(q: &mut Vec<u8>) -> Option<Vec<u8>> {
        // Queue encoding: [len:2 LE][frame bytes]... (harness pushes
        // whole frames via usb_rx_push; empty queue -> NAK).
        if q.len() < 2 {
            return None;
        }
        let n = u16::from_le_bytes([q[0], q[1]]) as usize;
        if q.len() < 2 + n {
            return None;
        }
        let frame: Vec<u8> = q.drain(..2 + n).skip(2).collect();
        let mut out = Vec::with_capacity(4 + frame.len());
        let total = (frame.len() + 4) as u32;
        out.extend_from_slice(&total.to_le_bytes()); // RX length
        out.extend_from_slice(&frame);
        Some(out)
    }

    /// LAN7800 USB descriptors (device/config/string): the exact
    /// bytes the lan78xx driver expects (idVendor 0x0424, idProduct
    /// 0x7800 per the DTB ethernet@1 compat "usb424,7800"; bulk
    /// IN/OUT endpoints; MAC string index wired to usb_mac).
    /// Truncated by the caller to wLength/xfer.
    fn usb_desc(dtype: u8, didx: u8, mac: &[u8; 6]) -> Vec<u8> {
        match (dtype, didx) {
            // DEVICE descriptor (18 B): USB 2.1, vendor 0x0424,
            // product 0x7800, 1 config.
            (1, 0) => vec![
                18, 1, 0x10, 0x02, 0xff, 0xff, 0xff, 64,
                0x24, 0x04, 0x00, 0x78, 0x00, 0x03, 1, 2, 0, 1,
            ],
            // CONFIG descriptor (32 B: config + interface + 2x
            // bulk endpoints): total length 32, 1 interface, bulk
            // IN ep1 + bulk OUT ep2, wMaxPacket 512.
            (2, 0) => vec![
                9, 2, 32, 0, 1, 1, 0, 0x80, 250,
                9, 4, 0, 0, 2, 0xff, 0xff, 0xff, 0,
                7, 5, 0x81, 2, 0x00, 0x02, 0,
                7, 5, 0x02, 2, 0x00, 0x02, 0,
            ],
            // STRING lang (4 B: en-US).
            (3, 0) => vec![4, 3, 9, 4],
            // STRING manufacturer "Pi3Emu".
            (3, 1) => Self::usb_str("Pi3Emu"),
            // STRING product "LAN7800 Ethernet".
            (3, 2) => Self::usb_str("LAN7800 Ethernet"),
            // STRING serial = MAC hex (lan78xx reads the MAC here
            // when no EEPROM is present — matches usb_mac).
            (3, 3) => Self::usb_str(&format!(
                "{:02X}{:02X}{:02X}{:02X}{:02X}{:02X}",
                mac[0], mac[1], mac[2], mac[3], mac[4], mac[5]
            )),
            _ => Vec::new(),
        }
    }
    /// USB string descriptor (UTF-16LE, type 3).
    fn usb_str(s: &str) -> Vec<u8> {
        let mut out = vec![0u8; 2 + s.len() * 2];
        out[0] = out.len() as u8;
        out[1] = 3;
        for (i, c) in s.encode_utf16().enumerate() {
            out[2 + i * 2] = (c & 0xff) as u8;
            out[2 + i * 2 + 1] = (c >> 8) as u8;
        }
        out
    }

    /// SPI FIFO backing as a little-endian word (staged response).
    fn spi_fifo_le(&self) -> u64 {
        (self.spi_fifo[0] as u64)
            | ((self.spi_fifo[1] as u64) << 8)
            | ((self.spi_fifo[2] as u64) << 16)
            | ((self.spi_fifo[3] as u64) << 24)
    }

    /// Take up to `max` drained audio samples (low 16 bits, signed)
    /// for the browser worklet. Mirrors the onBridgeData count path.
    pub fn pwm_take(&mut self, max: usize) -> Vec<i16> {
        let n = core::cmp::min(max, self.pwm_ring.len());
        self.pwm_ring
            .drain(..n)
            .map(|w| (w & 0xffff) as u16 as i16)
            .collect()
    }

    /// SMP window u32 access for the shared arbiter (runner.rs).
    pub fn smp_read32(&self, off: u64) -> u32 {
        let o = off as usize;
        if o + 4 <= self.smp_mem.len() {
            u32::from_le_bytes([self.smp_mem[o], self.smp_mem[o + 1], self.smp_mem[o + 2], self.smp_mem[o + 3]])
        } else {
            0
        }
    }

    /// SMP window u32 access for the shared arbiter (runner.rs).
    pub fn smp_write32(&mut self, off: u64, v: u32) {
        let o = off as usize;
        if o + 4 <= self.smp_mem.len() {
            for (i, b) in v.to_le_bytes().iter().enumerate() {
                self.smp_mem[o + i] = *b;
            }
        }
    }

    /// Host wall-clock advance (browser: performance.now() delta per
    /// slice). Applies only in wall-clock mode (vt_ips == 0); virtual
    /// mode advances per instruction instead. Drives CLO/CHI reads and
    /// the arch-timer counter with the same float replica the facade
    /// uses (cntpct = floor(us*19.2)).
    pub fn wall_tick(&mut self, us: u64) {
        if self.vt_ips != 0 {
            return;
        }
        self.vt_us = self.vt_us.wrapping_add(us);
        self.vt_us_f += us as f64;
        self.cntpct = (self.vt_us_f * 19.2).floor() as u64;
        self.update_cntp_istatus();
    }

    /// M67 ethernet harness: push a raw ethernet frame into the
    /// LAN7800 RX queue (browser -> guest path). Queue encoding is
    /// [len:2 LE][bytes] per frame (see usb_pop_rx); returns false
    /// when the frame is too big (>1518 B) or the queue is full
    /// (>64 KB — backpressure, drop like a real NIC ring).
    pub fn usb_rx_push(&mut self, frame: &[u8]) -> bool {
        if frame.is_empty() || frame.len() > 1518 || self.usb_rx.len() > 65536 {
            return false;
        }
        self.usb_rx.extend_from_slice(&(frame.len() as u16).to_le_bytes());
        self.usb_rx.extend_from_slice(frame);
        true
    }

    /// M67 ethernet harness: drain queued TX frames (guest -> browser
    /// path). Returns whole frames; the queue holds raw frame bytes
    /// back-to-back from usb_xfer bulk-OUT completions.
    pub fn usb_tx_take(&mut self) -> Vec<u8> {
        core::mem::take(&mut self.usb_tx)
    }

    /// M67 ethernet harness: device MAC (fixed b8:27:eb:de:ad:be —
    /// matches the 0x10003 mailbox reply + Pi firmware default).
    pub fn usb_mac_addr(&self) -> [u8; 6] {
        self.usb_mac
    }

    /// Host key input (mirrors uart0 push(): queued only while enabled,
    /// 16-deep FIFO).
    pub fn uart0_push(&mut self, b: u8) {
        if self.uart_enabled() && self.uart0_rx.len() < 16 {
            self.uart0_rx.push(b);
        }
    }

    /// Mini-UART TX tap with the facade's "[u1] " line tag (uart1Emit
    /// rule: tag at line starts, NL bytes set line-start).
    fn uart1_tx(&mut self, b: u8) {
        let is_nl = b == 0x0a || b == 0x0d;
        if self.uart1_line_start && !is_nl {
            self.console.extend_from_slice(b"[u1] ");
            self.uart1_line_start = false;
        }
        self.console.push(b);
        if is_nl {
            self.uart1_line_start = true;
        }
    }


    /// Guest-RAM u32 load for the mailbox walker (out-of-range reads 0).
    /// Public for the M61 triage probe (mailbox buffer dump). Takes a
    /// physical address (mailbox buffers are bus->PA masked before the
    /// call — see mbox_process); no translate() routing (that detour
    /// cost a full debug round: 0xdc02/060000 "size=0" reads were the
    /// bus alias, not a walk gap).
    pub fn mem_u32_dbg(&self, addr: u64) -> u32 {
        self.mem_u32(addr)
    }

    /// Read eight bytes at a PHYSICAL address without going through
    /// translation (probes and the `mmu-tlb-diff` test).
    pub fn mem_u64_dbg_pub(&self, pa: u64) -> u64 {
        self.mem_u32(pa) as u64 | ((self.mem_u32(pa + 4) as u64) << 32)
    }

    fn mem_u32(&self, addr: u64) -> u32 {
        if self.in_ram(addr, 4) {
            let a = addr as usize;
            u32::from_le_bytes([self.mem[a], self.mem[a + 1], self.mem[a + 2], self.mem[a + 3]])
        } else {
            0
        }
    }

    /// Guest-RAM u32 store for the mailbox walker (out-of-range ignored).
    fn mem_write_u32(&mut self, addr: u64, v: u32) {
        if self.in_ram(addr, 4) {
            let a = addr as usize;
            for (i, b) in v.to_le_bytes().iter().enumerate() {
                self.mem[a + i] = *b;
            }
        }
    }

    /// Write a tag response (mirrors mboxProcess: status word + exactly
    /// tsize value bytes, zero-padded past the payload).
    fn mbox_tag_bytes(&mut self, addr: u64, off: usize, tsize: usize, out: &[u8]) {
        if flag("MBOXTAG") {
            let id = self.mem_u32(addr + off as u64);
            eprintln!("MBOXTAG 0x{:08x} tsize={}", id, tsize);
        }
        // M64 reqlen-bit protocol (execution-proven 2026-09-19 via
        // zzmboxdump: after our reply the guest's reqlen word reads
        // 0x80000000, i.e. request bit31 SET persists in the echoed
        // header): tag header word +8 is req/resp LENGTH with bit31 =
        // request/response flag (1=request, 0=response — read from the
        // live guest word, never assumed). Real firmware CLEARS bit31
        // on reply; our old code wrote 0x80000000 (request AGAIN), so
        // the driver's post-send check read "still a request" and the
        // transaction never completed (timeout at 3.4s, zero drains).
        // Write length with bit31 CLEAR; payload bytes unchanged.
        self.mem_write_u32(addr + off as u64 + 8, (tsize as u32) & 0x7fff_ffff);
        for i in 0..tsize {
            let a = addr + off as u64 + 12 + i as u64;
            if self.in_ram(a, 1) {
                self.mem[a as usize] = *out.get(i).unwrap_or(&0);
            }
        }
    }

    /// Framebuffer tags (mirrors fbTag). Returns true when handled.
    /// FB_ADDR carves the buffer out of guest RAM like the facade.
    /// M66 firmware-idc init — PROVEN WRONG by execution (removed;
    /// kept here as documentation so nobody re-tries it): the idc
    /// tables hold function POINTERS (zzidctable: entry words are VAs
    /// like ...0834ab10 / ...08bc0978 with flag 0x403, NOT kind
    /// words), so seeding kinds 0x0802d14c/0x080355f0 (which are the
    /// idc-a/b entry-POINT *addresses*, not kinds) changed nothing —
    /// stall byte-identical at 2B (same pc/tail/3xMBOXWR/zero drains,
    /// /tmp/opencode/m66idc.*). The pre-send scan compares the
    /// weigh-loop kind word against per-entry +40 kind fields of a
    /// table the KERNEL fills at runtime (table-base was 0x0 at the
    /// 2nd send — idc-miss by construction this early in boot). Do NOT
    /// re-seed without observing a real table write first (watch the
    /// table-base PA for the store that publishes it).
    /// (Former `mbox_fw_idc_init` deleted: dead code warns and the
    /// seed was wrong. This comment is the record.)
    fn mbox_fb_tag(&mut self, addr: u64, off: usize, id: u32, tsize: usize) -> bool {
        const FB_ADDR: u64 = 0x200000;
        let v = addr + off as u64 + 12;
        match id {
            0x00048003 | 0x00048004 => {
                self.fb_w = self.mem_u32(v);
                self.fb_h = self.mem_u32(v + 4);
                self.mem_write_u32(addr + off as u64 + 8, 0x80000000);
                true
            }
            0x00048005 => {
                self.fb_depth = self.mem_u32(v);
                self.mem_write_u32(addr + off as u64 + 8, 0x80000000);
                true
            }
            0x00048006 => {
                self.mem_write_u32(addr + off as u64 + 8, 0x80000000);
                true
            }
            0x00040001 => {
                self.fb_pitch = self.fb_w.wrapping_mul(4);
                self.mem_write_u32(addr + off as u64 + 8, 0x80000000);
                self.mem_write_u32(v, FB_ADDR as u32);
                self.mem_write_u32(v + 4, self.fb_pitch);
                self.fb_ready = self.fb_w > 0 && self.fb_h > 0 && self.fb_depth == 32;
                true
            }
            0x00040008 => {
                self.mem_write_u32(addr + off as u64 + 8, 0x80000000);
                self.mem_write_u32(v, self.fb_pitch);
                let _ = tsize;
                true
            }
            _ => false,
        }
    }

    /// Mailbox request processing (mirrors main.js mboxProcess): walks
    /// the tag list, writes responses into guest RAM, arms the reply.
    /// Runs synchronously on a channel-8 MAIL1_WRITE; STATUS/READ
    /// publish at sync_out. Multi-shot (M61, see field comment): every
    /// channel-8 write re-processes (no changed-value gate — the kernel
    /// reuses one buffer address per probe), and mbx_pending clears on
    /// the guest's MAIL0 (READ) collection so the next request publishes.
    /// M61 SYNC COMPLETION (execution-proven): mbx_pending is set here
    /// BEFORE the waiter sleeps — the firmware `wait_for_completion`
    /// waiter (armctrl path, masked in the weighing window) never sees
    /// an IRQ, so completion must already be pending when it runs (the
    /// chained handler drains MAIL0 when unmasked; the tx-done path just
    /// polls the queue slot back). This matches the single-word
    /// synchronous processing the model already does (replies written
    /// into guest RAM inline at MAIL1-write).
    fn mbox_process(&mut self, w: u32) {
        // M61 bus->PA: the MAIL1 word carries a VideoCore BUS address
        // (low 4 bits = channel), not an ARM PA: SDRAM bus 0xC0000000..
        // maps PA 0x00000000.. (mask 0x3FFFFFFF). Proven by execution:
        // the kernel's 2B firmware requests arrive as 0xdc02/060008
        // (bus) while the buffer lives at PA 0x1c02/060000 in RAM —
        // raw indexing read size=0 and every request stalled. Masking
        // fixes it; fb/shell low buffers (<4M) are unaffected by it.
        let addr = ((w & !0xf) as u64) & 0x3fff_ffff;
        // Buffer header: total-size word + request code. A zero/short
        // header means a malformed buffer (never seen live — the 2B
        // size=0 reads were the bus-alias artifact above, now fixed);
        // answer success so the driver retries instead of wedging.
        let size = core::cmp::min(self.mem_u32(addr) & 0xffff, 1024) as usize;
        if flag("MBOXTAG") {
            eprintln!("MBOXBUF addr=0x{:x} size={}", addr, size);
        }
        if size < 8 {
            self.mem_write_u32(addr + 4, 0x80000000);
            self.mbx_pending = true;
            return;
        }
        let mut off = 8usize;
        while off + 8 <= size {
            let id = self.mem_u32(addr + off as u64);
            if id == 0 {
                break; // end-of-tags marker
            }
            let tsize = self.mem_u32(addr + off as u64 + 4) as usize;
            if self.mbox_fb_tag(addr, off, id, tsize) {
                // handled by the framebuffer path
            } else {
                match id {
                    // Firmware revision 0x1 (req 0 words; resp: rev
                    // u32): the firmware driver reads this at probe to
                    // confirm the VC is alive (proven live: first tag of
                    // the 2B boot's first request). 0x0 would read as
                    // "no firmware" and abort the driver.
                    0x00000001 => self.mbox_tag_bytes(addr, off, tsize, &16968947u32.to_le_bytes()),
                    0x00010001 => self.mbox_tag_bytes(addr, off, tsize, &16968947u32.to_le_bytes()),
                    0x00010002 => self.mbox_tag_bytes(addr, off, tsize, &0xa02082u32.to_le_bytes()),
                    // Board serial 0x10004 (req 0; resp: 8-byte serial):
                    // the firmware driver reads it at probe (proven live:
                    // second tag of the 2B boot's second request, tsize
                    // 20 = serial + MAC + ... packed by the driver).
                    0x00010004 => {
                        self.mbox_tag_bytes(addr, off, tsize, &0xdeadbeef00000000u64.to_le_bytes())
                    }
                    0x00010003 => {
                        self.mbox_tag_bytes(addr, off, tsize, &0xdeadbeef00000000u64.to_le_bytes())
                    }
                    0x00010005 => {
                        let mut out = [0u8; 8];
                        out[4..8].copy_from_slice(&0x400000u32.to_le_bytes());
                        self.mbox_tag_bytes(addr, off, tsize, &out);
                    }
                    0x00010009 => {
                        self.mbox_tag_bytes(addr, off, tsize, &[0xb8, 0x27, 0xeb, 0xde, 0xad, 0xbe])
                    }
                    // Clock management (M61: the firmware-clocks driver
                    // probes these during every boot; the old `_ =>`
                    // error-bit reply made the driver time out at 3.4s
                    // ("Firmware transaction timeout" cut-here at 2B).
                    // Rates are the Pi 3 nominals the oracle reports.
                    // GET_CLOCK_STATE 0x30001 (req: clock id; resp:
                    // id + on/off): report ON (1), like firmware with
                    // the stock clocks running. Kept ABOVE the clock
                    // arms so the match stays disjoint (Rust rejects
                    // two arms for the same value).
                    0x00030001 => {
                        let mut out = [0u8; 8];
                        out[0..4].copy_from_slice(&self.mem_u32(addr + off as u64 + 12).to_le_bytes());
                        out[4..8].copy_from_slice(&1u32.to_le_bytes());
                        self.mbox_tag_bytes(addr, off, tsize, &out);
                    }
                    // GET_CLOCK_RATE 0x30002 (req: clock id u32; resp:
                    // id + rate Hz). The firmware's V3D quirk reuses the
                    // same tag id as a SET with an empty request
                    // (tsize==0, no id word): echo zeros with success so
                    // the quirk write is absorbed, like real firmware.
                    0x00030002 => {
                        if tsize == 0 {
                            self.mbox_tag_bytes(addr, off, tsize, &[]);
                        } else {
                            let clk = self.mem_u32(addr + off as u64 + 12);
                            let rate = match clk {
                                1 => 700_000_000u32,   // ARM
                                2 => 250_000_000u32,   // CORE
                                4 => 400_000_000u32,   // V3D
                                5 => 250_000_000u32,   // H264
                                6 => 250_000_000u32,   // ISP
                                7 => 250_000_000u32,   // SDRAM
                                8 => 108_000_000u32,   // PIXEL
                                9 => 216_000_000u32,   // PWM
                                _ => 250_000_000u32,
                            };
                            let mut out = [0u8; 8];
                            out[0..4].copy_from_slice(&clk.to_le_bytes());
                            out[4..8].copy_from_slice(&rate.to_le_bytes());
                            self.mbox_tag_bytes(addr, off, tsize, &out);
                        }
                    }
                    // GET_CLOCK_RATE_MEASURED 0x30003 (req: clock id;
                    // resp: id + measured Hz): same nominals, no PLL to
                    // measure against.
                    0x00030003 => {
                        let clk = self.mem_u32(addr + off as u64 + 12);
                        let rate = match clk {
                            1 => 700_000_000u32,
                            2 => 250_000_000u32,
                            4 => 400_000_000u32,
                            _ => 250_000_000u32,
                        };
                        let mut out = [0u8; 8];
                        out[0..4].copy_from_slice(&clk.to_le_bytes());
                        out[4..8].copy_from_slice(&rate.to_le_bytes());
                        self.mbox_tag_bytes(addr, off, tsize, &out);
                    }
                    // GET_MIN_CLOCK_RATE / GET_MAX_CLOCK_RATE 0x30007 /
                    // 0x30004 (req: clock id; resp: id + Hz): floor 0
                    // for min (firmware reports the floor), nominal for
                    // max. The cpufreq driver reads MAX to build its
                    // frequency table; zeros would collapse the table.
                    0x00030004 => {
                        let clk = self.mem_u32(addr + off as u64 + 12);
                        let rate = match clk {
                            1 => 700_000_000u32,
                            2 => 250_000_000u32,
                            4 => 400_000_000u32,
                            _ => 250_000_000u32,
                        };
                        let mut out = [0u8; 8];
                        out[0..4].copy_from_slice(&clk.to_le_bytes());
                        out[4..8].copy_from_slice(&rate.to_le_bytes());
                        self.mbox_tag_bytes(addr, off, tsize, &out);
                    }
                    0x00030007 => {
                        let clk = self.mem_u32(addr + off as u64 + 12);
                        let mut out = [0u8; 8];
                        out[0..4].copy_from_slice(&clk.to_le_bytes());
                        // out[4..8] stays 0 = floor unknown
                        self.mbox_tag_bytes(addr, off, tsize, &out);
                    }
                    // HAS_CLOCK 0x30006 (req: clock id; resp: 1 exists):
                    // the clocks driver skips ids that report absent.
                    0x00030006 => {
                        let clk = self.mem_u32(addr + off as u64 + 12);
                        let mut out = [0u8; 8];
                        out[0..4].copy_from_slice(&clk.to_le_bytes());
                        out[4..8].copy_from_slice(&1u32.to_le_bytes());
                        self.mbox_tag_bytes(addr, off, tsize, &out);
                    }
                    // Notify-firmware-ready 0x30046 (req: 0 words; resp:
                    // none): the firmware-clocks driver sends this after
                    // its clock table is up (proven live: sole tag of the
                    // 2B boot's third request, tsize 4). Absorb with
                    // success (no payload to echo).
                    0x00030046 => {
                        self.mbox_tag_bytes(addr, off, tsize, &[]);
                    }
                    // GET_TURBO 0x30009 (resp: level 0) / SET_TURBO
                    // 0x28001 (req: level; absorbed, level ignored):
                    // stock firmware boots at turbo 0.
                    0x00030009 | 0x00028001 => {
                        self.mbox_tag_bytes(addr, off, tsize, &0u32.to_le_bytes())
                    }
                    // GET_VOLTAGE / GET_MIN/MAX_VOLTAGE 0x30003-class
                    // 0x3000D/0x30010/0x3000E (req: volt id; resp:
                    // id + uV offset): report ~1.2V (1200000+0 offset
                    // encoding the firmware uses: value = uV - 1200000
                    // in 25mV steps is overkill; raw 0 = 1.2V nominal).
                    0x0003000d | 0x0003000e | 0x00030010 => {
                        let idv = self.mem_u32(addr + off as u64 + 12);
                        let mut out = [0u8; 8];
                        out[0..4].copy_from_slice(&idv.to_le_bytes());
                        // out[4..8] stays 0 = 1.2V nominal
                        self.mbox_tag_bytes(addr, off, tsize, &out);
                    }
                    // Unknown tags (M61 triage aid): MBOXTAG env in
                    // mbox_tag_bytes already names every KNOWN tag too,
                    // so this arm stays quiet. Still replies
                    // success+zeros (never the error bit: the clocks
                    // driver treats error as transaction failure and
                    // times out the whole queue).
                    _ => {
                        self.mbox_tag_bytes(addr, off, tsize, &[]);
                    }
                }
            }
            off += 12 + tsize + ((4 - (tsize % 4)) % 4);
        }
        self.mem_write_u32(addr + 4, 0x80000000);
        self.mbx_pending = true;
    }

    /// Framebuffer geometry for the browser canvas blit.
    pub fn fb_geometry(&self) -> (u32, u32, u32, bool) {
        (self.fb_w, self.fb_h, self.fb_pitch, self.fb_ready)
    }

    /// Explicit-done park flag per guest (the browser's runUntil*Done
    /// loops poll this instead of JS model state): 0 = clock/gpio
    /// (TMR+0x20), 1 = mmu (MMU_CTL+0x04), 2 = dma (ENABLE+0x54),
    /// 3 = pwm (+0x54), 4 = i2c (+0x54), 5 = spi (+0x54), 6 = sd (+0x54),
    /// 7 = periphs/debug (USB DONE: +0xFF0 or +0x54).
    /// Window-backed cells read their backing; absorbed writes (spi/sd)
    /// are carried by latches. Anything else reads 0.
    pub fn done_flag(&self, sel: u32) -> u32 {
        let b = match sel {
            0 => self.tmr_done,
            1 => self.mmu_done_cell != 0,
            2 => self.dma_en_back.get(0x54 / 4).copied().unwrap_or(0) != 0,
            3 => self.pwm_back.get(0x54 / 4).copied().unwrap_or(0) != 0,
            4 => self.i2c_back.get(0x54 / 4).copied().unwrap_or(0) != 0,
            5 => self.spi_done,
            6 => self.sd_done,
            7 => self.usb_done,
            _ => false,
        };
        b as u32
    }

    /// One DMA transfer (mirrors dma.js transfer() exactly, including
    /// page-chunking and the IGNORE fills).
    /// M76k INC BITS (both conventions, execution-proven): real HW
    /// S_INC=BIT(8)/D_INC=BIT(4) (upstream bcm2835-dma.c; the Linux
    /// CB TI=0x419 uses them — with the old bit0/bit1 decode dst_inc
    /// was FALSE and all 1021 words landed on dst+0, magic stayed 0,
    /// partition reads failed), while the dma guest uses bit0/bit1
    /// (programs/dma: "SRC_INC 0, DEST_INC 1"). Either bit means inc.
    fn dma_transfer(&mut self, ti: u32, src: u64, dst: u64, len: u64) {
        const PAGE: u64 = 4096;
        let src_inc = ti & 1 != 0 || ti & (1 << 8) != 0;
        let dst_inc = ti & 2 != 0 || ti & (1 << 4) != 0;
        let src_ign = ti & (1 << 6) != 0;
        let dst_ign = ti & (1 << 7) != 0;
        let fill = if src_ign && self.in_ram(src, 1) {
            self.mem[src as usize]
        } else {
            0
        };
        let mut s = src;
        let mut d = dst;
        let mut rem = len;
        while rem > 0 {
            let mut chunk = rem;
            let sp = PAGE - (s & (PAGE - 1));
            if sp < chunk {
                chunk = sp;
            }
            let dp = PAGE - (d & (PAGE - 1));
            if dp < chunk {
                chunk = dp;
            }
            let mut buf = vec![0u8; chunk as usize];
            if src_ign {
                for b in buf.iter_mut() {
                    *b = fill;
                }
            } else {
                for (i, b) in buf.iter_mut().enumerate() {
                    let a = s + i as u64;
                    *b = if self.in_ram(a, 1) { self.mem[a as usize] } else { 0 };
                }
                if dst_ign && chunk > 0 {
                    let last = buf[chunk as usize - 1];
                    for b in buf.iter_mut() {
                        *b = last;
                    }
                }
            }
            for (i, b) in buf.iter().enumerate() {
                let a = d + i as u64;
                if self.in_ram(a, 1) {
                    self.mem[a as usize] = *b;
                }
            }
            if src_inc {
                s += chunk;
            }
            if dst_inc {
                d += chunk;
            }
            rem -= chunk;
        }
    }

    /// DMA control-block chain (mirrors dma.js dmaRunChain): walks up
    /// to 64 CBs in guest RAM. Returns true if the last CB had TI.INTEN.
    /// M75h sdhost-DMA bridge (execution-proven need 2026-09-20): the
    /// mmc driver uses DMA (not PIO) for block reads — zero SDDATA
    /// reads in 30M insns — with the DMA engine programmed for the
    /// sdhost SDDATA register (src/dst = SDHOST_BASE+0x40). Route
    /// those transfers through the sdhost FIFO: device->RAM reads pop
    /// FIFO words (refilling from the card sector like PIO), RAM->
    /// device writes push FIFO words. Non-sdhost transfers use the
    /// plain RAM path below unchanged.
    fn dma_run_chain(&mut self, conblk: u64) -> bool {
        // M76 BUS-ADDRESS MASK (execution-proven): the dmaengine
        // programs VC bus addresses (CONBLK=0xdc061000 observed) —
        // mask 0x3FFFFFFF to the PA (same VC alias as the mailbox
        // path; 0xdc061000 -> 0x1c061000, in RAM). Without this
        // in_ram() fails and the chain silently runs zero CBs
        // (dma_chains=0 across 8.8B despite ch4 ACTIVE+CONBLK).
        // M76b BUS->PHYS (execution-proven): CB src/dst use the
        // 0x7E000000 peripheral bus window (SRC=0x7e202040 for
        // SDDATA), which masks to 0x3e202040 — NOT the VC-phys
        // 0x3f202040 the SDDATA compare needs (bus^0x41000000 =
        // phys; the sdhost-DMA CBs never routed, sdhost=0 with
        // chains=9). bus_to_phys maps the 0x7E window to 0x3F
        // first, then applies the VC-alias mask to the rest.
        let mut cb = Self::bus_to_phys(conblk) & !0x1f;
        let mut inten = false;
        self.dma_chains_run += 1;
        for _ in 0..64 {
            if cb == 0 || !self.in_ram(cb, 32) {
                break;
            }
            // Snapshot the CB first (the transfer below needs &mut).
            let a = cb as usize;
            let mut raw = [0u8; 32];
            raw.copy_from_slice(&self.mem[a..a + 32]);
            let rd = |o: usize| {
                u32::from_le_bytes([raw[o], raw[o + 1], raw[o + 2], raw[o + 3]])
            };
            let ti = rd(0);
            // CB src/dst are bus addresses too (dma_cfg uses
            // phys_addr + SDDATA = 0x3F202040-class, but the CB
            // observed on the wire carries 0x7e202040) — normalize.
            let src = Self::bus_to_phys(rd(4) as u64);
            let dst = Self::bus_to_phys(rd(8) as u64);
            let len = (rd(12) & 0xfffff) as u64;
            if len != 0 {
                if src == SDHOST_BASE + 0x40 || dst == SDHOST_BASE + 0x40 {
                    self.dma_sdhost_hits += 1;
                    self.dma_sdhost_transfer(ti, src, dst, len);
                } else {
                    self.dma_transfer(ti, src, dst, len);
                }
                // M76i post-copy sample: first word at a RAM dst
                // (proves the copy landed, not zeros).
                for pa in [dst, src] {
                    if self.in_ram(pa, 4) && pa != SDHOST_BASE + 0x40 {
                        let b = self.mem_read_bytes(pa, 4);
                        self.dma_last_dst_sample =
                            u32::from_le_bytes(b[..4].try_into().unwrap());
                        break;
                    }
                }
                // M76j magic sample (DMATRACE triage): the CMD18
                // block reads cover sectors 0-7, so dst+1080 must
                // read the ext2 superblock magic (53EF) after a
                // good copy; zeros = copy wrote nothing/wrong.
                // (dst+0 is inconclusive: sector 0 IS zeros.)
                if self.in_ram(dst, 1082) && dst != SDHOST_BASE + 0x40 {
                    let m = self.mem_read_bytes(dst + 1080, 2);
                    self.dma_last_dst_magic = (m[0] as u16) | ((m[1] as u16) << 8);
                }
            }
            // M76d INT bit (both conventions): real HW INT_EN is TI
            // bit 0 (BCM2835_DMA_INT_EN, upstream; the Linux CBs use
            // it — proven: TI=0x419 chains ran with sdhost=9 but
            // dma_p1 stayed 0), while the dma guest uses TI bit 31
            // (host convention, programs/dma: "INTEN 31 is a host
            // extension"). Either latches the channel INT.
            if ti & 1 != 0 || ti & (1 << 31) != 0 {
                inten = true;
            }
            cb = Self::bus_to_phys(rd(20) as u64) & !0x1f;
        }
        inten
    }

    /// VC bus address -> PA (M76b): the 0x7E000000 peripheral window
    /// maps to 0x3F000000 (bus^0x41000000); everything else takes
    /// the VC-alias mask (RAM PAs pass through unchanged).
    fn bus_to_phys(a: u64) -> u64 {
        if (0x7E00_0000..0x7F00_0000).contains(&a) {
            a - 0x7E00_0000 + 0x3F00_0000
        } else {
            a & 0x3FFF_FFFF
        }
    }

    /// M75h sdhost-DMA transfer: one side of the CB is the sdhost
    /// SDDATA FIFO register (SDHOST_BASE+0x40), the other side is a
    /// RAM buffer. Direction by address: SDDATA->RAM = card read
    /// (FIFO words popped into RAM, refilling from the current read
    /// sector like the PIO fill); RAM->SDDATA = card write (FIFO
    /// words pushed from RAM). After the transfer, complete the data
    /// phase like a PIO completion (datacnt=0, DATA_FLAG + SDIO_IRPT
    /// when enabled) so the driver's IRQ path finishes the mrq.
    /// (The driver's PIO-vs-DMA choice is use_dma from the DMA
    /// channel request — always DMA here since our DMA engine
    /// exists; QEMU wires the same channel.)
    fn dma_sdhost_transfer(&mut self, ti: u32, src: u64, dst: u64, len: u64) {
        const SDDATA: u64 = SDHOST_BASE + 0x40;
        // M76k INC BITS (both conventions — see dma_transfer): the
        // Linux CBs use upstream S_INC=BIT(8)/D_INC=BIT(4).
        let src_inc = ti & 1 != 0 || ti & (1 << 8) != 0;
        let dst_inc = ti & 2 != 0 || ti & (1 << 4) != 0;
        let mut rem = len & !3; // word-multiple; trailing bytes ignored (PIO-aligned)
        // M77 DMA-WRITE direction flag (hoisted: the completion tail
        // below needs it after the borrow ends — the write arm is the
        // only one that sets BLOCK_IRPT).
        // M77g MULTI-CB READ CURSOR (execution-proven 2026-09-24):
        // the 8-sector CMD18 arrives as TWO chained CBs (0xff4 +
        // 0x1000-style splits observed: first CB len 0xff4 at
        // 6.766B, second CB at next=0xdc061020 never ran). The old
        // code consumed read bytes ONLY from sdh_fifo_pop, which
        // refills from (sdh_read_sec, sdh_read_off) — but NOTHING
        // ever advanced sdh_read_sec between chained CBs, so the
        // second CB re-read the FIRST CB's sectors (stale page
        // cache -> ESTRUCTFAIL on every post-mount lookup). Fix:
        // track the READ cursor across CBs — advance sdh_read_sec
        // by whole sectors consumed when a read CB drains.
        let mut wrote_any = false;
        // Bytes consumed from the card stream by THIS transfer (read
        // path advances the cross-CB cursor below).
        let mut read_bytes: u64 = 0;
        // M84 CURSOR TRACE (DMATRACE-gated, zero-cost off): proves the
        // per-CB read-cursor state around each chained transfer (the
        // 0x28 chain's cb1 dst re-serves sec0x28 bytes — the cursor the
        // second CB drains from must be proven, not assumed).
        if self.dma_trace && flag("DMATRACE") && src == SDDATA {
            eprintln!("DMACUR pre dst=0x{:x} len=0x{:x} rsec=0x{:x} roff={} datacnt={} fifo={} ract={}",
                dst, len, self.sdh_read_sec, self.sdh_read_off, self.sdh_datacnt,
                self.sdh_fifo_len, self.sdh_read_active as u8);
        }
        if src == SDDATA && self.in_ram(dst, rem) {
            // PI3_DMAWATCH: log every card-read DMA destination page —
            // the ash trap[] phantom (0x20000000000 at PA 0x13ce678) is
            // rootfs content; prove the DMA writes it there.
            if flag("PI3_DMAWATCH") {
                eprintln!("DMAWATCH dst=0x{:x} len=0x{:x} n={}", dst, rem, self.exc_n);
            }
            // Card read: FIFO -> RAM.
            // M89 RE-ARM (execution-proven 2026-09-27: with the
            // datacnt gate restored (fault-null to 6.95B, con=100715)
            // chained CBs after cb0 starve (cb1 bad_off=128, cb2+
            // bad_off=0) because datacnt is a per-CMD program consumed
            // by the first CB's drain, while the DMA runs per-CB.
            // Fix WITHOUT touching the gate: re-arm datacnt at CB
            // start from the CB's own remaining length (rem). The CB
            // knows exactly how many bytes IT moves; the cursor
            // (rsec/roff, advanced per-CB below) knows WHERE from.
            // Together they bound each CB's refill precisely — no
            // over-stream (the 6.94B Translation fault came from
            // unbounded refill, not from re-arming), no starvation.
            // (M87e removal note superseded — kept as record: NEVER
            // drop+refill the FIFO at CB start; it zeroes cb0. The
            // re-arm below is the correct half of that attempt.)
            self.sdh_datacnt = rem as u32;
            let mut d = dst;
            while rem >= 4 {
                let w = self.sdh_fifo_pop() as u32;
                // Refill from the read sector while datacnt remains
                // (matches the PIO fill pacing; keeps FIFO non-empty
                // across multi-block transfers).
                let a = d as usize;
                self.mem[a..a + 4].copy_from_slice(&w.to_le_bytes());
                if dst_inc {
                    d += 4;
                }
                rem -= 4;
                read_bytes += 4;
            }
            // Advance the cross-CB read cursor by whole sectors so a
            // chained second CB continues where this one stopped
            // (M77g: without this the second CB re-reads sector 0x28
            // instead of continuing at 0x28+len/512).
            if read_bytes >= 512 {
                self.sdh_read_sec += (read_bytes / 512) as usize;
                self.sdh_read_off %= 512;
            }
            // PIOSTAT: descriptor-driven (DMA) read words, for the
            // guest-PIO vs DMA census.
            if flag("PI3_PIOSTAT") {
                self.dma_sd_read_words += read_bytes / 4;
            }
            if self.dma_trace && flag("DMATRACE") {
                eprintln!("DMACUR post dst=0x{:x} read_bytes={} rsec=0x{:x} roff={} datacnt={} fifo={}",
                    dst, read_bytes, self.sdh_read_sec, self.sdh_read_off,
                    self.sdh_datacnt, self.sdh_fifo_len);
            }
        } else if dst == SDDATA && self.in_ram(src, rem) {
            // Card write: RAM -> SDDATA. Route through the SAME
            // commit-on-push path as PIO SDDATA writes (M77 write arm
            // above): assemble into the write buffer + consume
            // datacnt, so the CMD12 STOP commits whole sectors to
            // sd_disk. Direct FIFO pushes (old code) never committed.
            // M80 SHADOW CAPTURE (companion to the shadow-commit
            // fields): snapshot the RAM source words in order, GATED
            // on the wact/datacnt live-transfer flag — the shadow is
            // the transfer's commit evidence, so it must contain
            // exactly the transfer's bytes, not whatever the FIFO
            // path pushed while no transfer was latched (stale
            // residue words would commit to the wrong sectors —
            // proven 2026-09-25: an ungated shadow committed 4096
            // stale/fifo bytes and sec0 stayed zeros). Keyed on the
            // latched write_sec (the transfer's start sector, set at
            // CMD issue).
            let shadow_sec = self.sdh_write_sec;
            let mut shadow_off: u32 = 0;
            let shadow_take = self.sdh_write_active && self.sdh_datacnt > 0;
            let mut s = src;
            let mut dma_written_words: u64 = 0;
            while rem >= 4 {
                dma_written_words += 1;
                let a = s as usize;
                let w = u32::from_le_bytes([self.mem[a], self.mem[a + 1], self.mem[a + 2], self.mem[a + 3]]);
                if self.sdh_write_active && self.sdh_datacnt > 0 {
                    wrote_any = true;
                    let mut ww = w;
                    for _ in 0..4 {
                        if self.sdh_datacnt == 0 {
                            break;
                        }
                        if (self.sdh_write_off as usize) < self.sdh_write_buf.len() {
                            self.sdh_write_buf[self.sdh_write_off as usize] =
                                (ww & 0xff) as u8;
                        }
                        self.sdh_write_off += 1;
                        self.sdh_datacnt -= 1;
                        ww >>= 8;
                    }
                    if self.sdh_datacnt == 0 {
                        self.sdh_write_active = false;
                    }
                } else {
                    self.sdh_fifo_push(w);
                }
                if src_inc {
                    s += 4;
                }
                rem -= 4;
                // M80 shadow: the transfer's source words in order,
                // gated on the live-transfer flag sampled at entry
                // (shadow_take): only a latched transfer's bytes are
                // commit evidence. Publishing an ungated shadow would
                // commit stale FIFO-residue words to live sectors.
                if shadow_take {
                    let mut ww2 = w;
                    for _ in 0..4 {
                        if (shadow_off as usize) < self.sdh_shadow_buf.len() {
                            self.sdh_shadow_buf[shadow_off as usize] = (ww2 & 0xff) as u8;
                        }
                        shadow_off += 1;
                        ww2 >>= 8;
                    }
                }
            }
            // Publish the shadow IFF this transfer was a latched write
            // (shadow_take): a non-write DMA transfer (e.g. a CMD18
            // read landing on this arm via address aliasing) must not
            // publish — its bytes would commit to write_sec at STOP.
            // One pending transfer at a time (STOP consumes before the
            // next CMD25 issues), so overwrite is correct.
            if shadow_take {
                self.sdh_shadow_sec = shadow_sec;
                self.sdh_shadow_len = shadow_off;
            }
            // PIOSTAT: descriptor-driven (DMA) write words.
            if flag("PI3_PIOSTAT") {
                self.dma_sd_write_words += dma_written_words;
            }
        } else {
            // Neither side is RAM-reachable: fall back to plain copy
            // (honest no-op rather than a fault).
            self.dma_transfer(ti, src, dst, len);
            return;
        }
        // Data-phase completion (mirrors the PIO tail): the transfer
        // consumed the programmed blocks.
        // M76v BLOCK_IRPT on PIO/DMA read completion (QEMU fifo_run
        // write-tail parity + upstream bcm2835_irq: the threaded IRQ
        // wakes on BUSY|BLOCK|SDIO; the DATA_FLAG+DATA_IRPT_EN path
        // only fires when the driver enables DATA_IRPT_EN (PIO), but
        // DMA-mode CFG (0x40e, bit4 clear — execution-proven dmatr12:
        // CMD18+CMD12 completed yet the driver spammed 1911x CMD13
        // because NO completion IRQ ever raised) needs the BLOCK
        // beat. QEMU sets BLOCK_IRPT on transfer end when
        // BLOCK_IRPT_EN (CFG bit8) is on — the driver enables it for
        // DMA reads (CFG 0x40e has bit9? no: 0x40e = bits 1,9,10;
        // bit8 BLOCK_IRPT_EN is CLEAR in 0x40e...). See M76v note in
        // sdh_pending2: gate widened to DATA_FLAG&!BUSY instead.
        // M77 DMA-WRITE BLOCK_IRPT (upstream bcm2835_data_irq parity,
        // execution-proven 2026-09-23): the data_irq handler switches
        // a WRITE to BLOCK_IRPT_EN after the first block and the
        // block_irq handler completes DMA writes (`else if
        // (host->data->flags & MMC_DATA_WRITE)
        // bcm2835_finish_data(host)`) — NO data_irq beat needed. Our
        // synchronous DMA completion never runs the data_irq switch
        // (no per-block IRQs in a sync model), so set BLOCK_IRPT here
        // when the transfer was a WRITE and BLOCK_IRPT_EN will be on
        // (the driver enables it for every DMA write; the dmat5 CMD25
        // trace PROVES the enable lands: CFG 0x40e at STOP time of
        // every CMD25). Without this the CMD25 data times out
        // (err -110) even though the bytes committed correctly.
        self.sdh_datacnt = 0;
        self.sdh_status |= 0x01; // DATA_FLAG
        if (self.sdh_cfg & (1 << 4)) != 0 {
            self.sdh_status |= 0x100; // SDIO_IRPT
        }
        // (BLOCK_IRPT for DMA writes is set by the caller — the CARD
        // write path above knows the direction; the PIO SDDATA-write
        // arm sets it too. See those sites.)
        // M77 DMA-WRITE BLOCK_IRPT (continued): the direction is
        // known only in the write arm above (wrote_any) — set the
        // latch here where self is free again. Gated on
        // BLOCK_IRPT_EN (CFG bit8) like QEMU's fifo_run write tail:
        // the driver enables it for DMA writes (dmat5 STOP-time CFG
        // 0x40e... see the note above — the enable the data_irq
        // switch programs; our sync model sets the beat directly).
        if wrote_any && (self.sdh_cfg & (1 << 8)) != 0 {
            self.sdh_status |= 0x200; // BLOCK_IRPT
        }
        // M77 write-done state (see sdh_pending2): the STOP is the
        // consume point — set on DMA-write completion, cleared by
        // the CMD12 arm. (PIO SDDATA-write completion sets it too —
        // see that arm.)
        // M77e DMA-NOT-STARTED (execution-proven 2026-09-24 via the
        // CSF trace: the sector-0 CMD25 at 6.779B ran ZERO DMRUN —
        // the DMA engine never started because its CB programs the
        // transfer but the channel CS never goes ACTIVE for this
        // PIO-mode write; the driver falls back to transfer_pio
        // SDDATA words, which never arrive either since the guest
        // polls EDM/FIFO state we serve as empty). write_done must
        // therefore ALSO cover the case where the DMA never runs:
        // gate it on the latched write transfer having DATA (datacnt
        // programmed + write_active), not on wrote_any. The STOP arm
        // still consumes it; a non-write transfer never sets it.
        if wrote_any || (self.sdh_write_active && self.sdh_datacnt > 0) {
            self.sdh_write_done = true;
        }
    }

    /// I2C sensor read (mirrors i2c.js slaveRead): WHO_AM_I 0x68,
    /// TEMP 26/0, COUNTER++.
    fn i2c_slave_read(&mut self, reg: u32) -> [u8; 4] {
        let mut r = [0u8; 4];
        match reg {
            0x00 => r[0] = 0x68,
            0x10 => {
                r[0] = 26;
            }
            0x20 => {
                self.i2c_counter = self.i2c_counter.wrapping_add(1);
                r[0] = (self.i2c_counter & 0xff) as u8;
            }
            _ => {}
        }
        r
    }

    /// I2C transfer on C.ST rising edge (mirrors i2c.js syncIn).
    fn i2c_start(&mut self) {
        // DLEN/A latched (masked like the facade; dlen only bounds the
        // write snapshot, the register value selects).
        self.i2c_dlen = self.i2c_back[0x08 / 4] & 0xffff;
        self.i2c_addr = self.i2c_back[0x0c / 4] & 0x7f;
        if self.i2c_c & 1 != 0 {
            // READ transfer: serve the latched register into the FIFO
            // cell (visible once sDone publishes, like the facade's
            // syncOut reload).
            let resp = self.i2c_slave_read(self.i2c_reg);
            self.i2c_back[0x10 / 4] = (resp[0] as u32)
                | ((resp[1] as u32) << 8)
                | ((resp[2] as u32) << 16)
                | ((resp[3] as u32) << 24);
            self.i2c_sdone = true;
        } else {
            // WRITE transfer: first FIFO byte selects the register.
            self.i2c_reg = self.i2c_back[0x10 / 4] & 0xff;
            self.i2c_sdone = true;
        }
    }

    /// SPI flash response per outbound byte index (mirrors spi.js
    /// slaveResponse): byte 0 dummy 0x00, then JEDEC 0xEF/0x40/0x18
    /// for command 0x9F, then 0xFF.
    fn spi_slave_response(cmd: u8, idx: usize) -> u8 {
        if idx == 0 {
            return 0x00;
        }
        if cmd == 0x9f {
            if idx == 1 {
                return 0xef;
            }
            if idx == 2 {
                return 0x40;
            }
            if idx == 3 {
                return 0x18;
            }
        }
        0xff
    }

    /// SPI FIFO push (mirrors spi.js pushTx): append outbound bytes,
    /// extending the response in lockstep.
    fn spi_push_tx(&mut self, size: u64, v: u64) {
        for i in 0..size {
            let b = ((v >> (8 * i)) & 0xff) as u8;
            if self.spi_tx.is_empty() {
                self.spi_cmd = b;
            }
            let idx = self.spi_tx.len();
            self.spi_tx.push(b);
            self.spi_rx.push(Self::spi_slave_response(self.spi_cmd, idx));
        }
    }

    /// GPLEV0 pin levels for the browser LED/button panel (mirrors the
    /// +0x34 read).
    pub fn gpio_lev0(&self) -> u32 {
        (self.gpio_out & !self.gpio_in) | self.gpio_in
    }

    /// Flat SD-card image (sector 0 first) for browser Save/Load.
    pub fn sd_export(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.sd_disk.len() * 512);
        for sec in &self.sd_disk {
            out.extend_from_slice(sec);
        }
        out
    }

    /// Replace the disk image (browser Load). Accepts a whole number of
    /// sectors, capped like the write path.
    pub fn sd_import(&mut self, bytes: &[u8]) -> bool {
        if bytes.is_empty() || bytes.len() % 512 != 0 {
            return false;
        }
        let n = bytes.len() / 512;
        if n > 32 {
            return false;
        }
        self.sd_disk.clear();
        for chunk in bytes.chunks_exact(512) {
            let mut sec = [0u8; 512];
            sec.copy_from_slice(chunk);
            self.sd_disk.push(sec);
        }
        true
    }

    /// UI-safe memory read (RAM only; anything else decodes as zeros,
    /// like the fault panel expects for unmapped windows). Deliberately
    /// avoids Bus::read so peeks never pop FIFOs or advance device state.
    pub fn mem_read_bytes(&self, addr: u64, len: usize) -> Vec<u8> {
        let mut out = Vec::with_capacity(len);
        for i in 0..len as u64 {
            let a = addr.wrapping_add(i);
            if self.in_ram(a, 1) {
                out.push(self.mem[a as usize]);
            } else {
                out.push(0);
            }
        }
        out
    }

    /// Side-effect-free device peek for test harnesses (sess READ):
    /// serves the same values as read() for PURE cells (GPIO
    /// FSEL/LEV/EDS/enables); stateful cells (UART DR pop, FIFOs) and
    /// everything else read 0. The wasm mem_read stays RAM-only.
    pub fn peek(&self, addr: u64) -> u32 {
        if addr >= GPIO_BASE && addr + 4 <= GPIO_BASE + 0x1000 {
            return match addr - GPIO_BASE {
                0x00 | 0x04 | 0x08 | 0x0c | 0x10 | 0x14 => {
                    self.gpio_fsel[((addr - GPIO_BASE) / 4) as usize]
                }
                0x34 => (self.gpio_out & !self.gpio_in) | self.gpio_in,
                0x40 => self.gpio_eds,
                _ => 0,
            };
        }
        0
    }

    /// TRIAGE: raw backing peek (no dispatch) for MMIO read traces.
    fn peek_dbg(&self, addr: u64) -> u64 {
        self.mem_u32(addr) as u64
    }

    /// M123: inline the RAM/TLB-hit fast path out of the 800-line dispatcher.
    /// `Cpu::step` issues one or two of these per guest load; keeping the
    /// common case small lets it inline instead of calling into a cold
    /// branch chain. Everything else — page walks, TLB fills, permission
    /// faults, MMIO, and every trace/watch — delegates to `read_slow`, which
    /// stays the single authoritative body (unchanged semantics).
    #[inline(always)]
    pub fn read(&mut self, addr: u64, size: u64) -> Result<u64, Fault> {
        if (self.bsctlr() & 1) == 0 {
            // MMU-off identity: same size-specialized gather as the slow
            // path's head. The MMIOTRACE probe there cannot fire for an
            // in_ram address, so nothing is skipped by handling it here.
            if self.in_ram(addr, size) {
                let a = addr as usize;
                let m = &self.mem[a..a + size as usize];
                let v = match size {
                    1 => m[0] as u64,
                    2 => u16::from_le_bytes([m[0], m[1]]) as u64,
                    4 => u32::from_le_bytes([m[0], m[1], m[2], m[3]]) as u64,
                    _ => u64::from_le_bytes([m[0], m[1], m[2], m[3], m[4], m[5], m[6], m[7]]),
                };
                return Ok(v);
            }
            return self.read_slow(addr, size);
        }
        // MMU on: only an EXACT TLB hit to a RAM PA with granted permissions
        // may bypass the slow path. A device window, a watch/trace/audit, a
        // miss, a non-RAM PA or a denied access all delegate — the slow path
        // keeps walk/fill/fault/MMIO semantics authoritative. The tag check
        // is the same (vpn, hi, gen) triple as translate_ap (no folded gen).
        if !Self::is_device_win(addr)
            && !self.wwatch_on
            && !self.mmio_census
            && !self.tlb_audit
            // The slow head's MMIOTRACE probe tests in_ram on the *VA*; for
            // a high-half kernel VA that is false, so it would fire here.
            && !flag("PI3_MMIOTRACE")
        {
            let va = addr;
            let hi = (va >> 55) & 1;
            let vpn = va >> 12;
            let slot = (vpn & 255) as usize;
            let tag = vpn ^ (hi << 56);
            let gen = self.bgen();
            if self.btlb_tag(slot) == tag && self.btlb_tgen(slot) == gen {
                // Exact formula from translate_ap's TLB-hit arm.
                let pa = (self.btlb_pa(slot) & !0xfff) | (va & 0xfff);
                let ap = self.btlb_ap(slot);
                if self.in_ram(pa, size) && !self.perm_denied(va, false, ap) {
                    let a = pa as usize;
                    let m = &self.mem[a..a + size as usize];
                    let v = match size {
                        1 => m[0] as u64,
                        2 => u16::from_le_bytes([m[0], m[1]]) as u64,
                        4 => u32::from_le_bytes([m[0], m[1], m[2], m[3]]) as u64,
                        _ => u64::from_le_bytes([m[0], m[1], m[2], m[3], m[4], m[5], m[6], m[7]]),
                    };
                    return Ok(v);
                }
            }
        }
        self.read_slow(addr, size)
    }

    /// Authoritative read dispatcher (page walks, TLB fills, permissions,
    /// MMIO windows, unmapped faults, trace probes). Kept out of line so the
    /// inline wrapper above only carries the common RAM case.
    #[cold]
    #[inline(never)]
    fn read_slow(&mut self, mut addr: u64, size: u64) -> Result<u64, Fault> {
        if flag("PI3_MMIOTRACE")
            && size == 4
            && addr != self.mio_last
            && !self.in_ram(addr, size)
        {
            self.mio_last = addr;
            eprintln!("MMIORD n={} pa=0x{:x} v=0x{:x}", self.exc_n, addr, self.peek_dbg(addr));
        }
        // M58 hot-path: skip translate() entirely when the MMU is off
        // (all goldens + the kernel's 47k-instruction head.S prologue).
        // With MMU on, the device-window test precedes the walk so MMIO
        // never pays for a page-table walk it bypasses anyway.
        if (self.bsctlr() & 1) == 0 {
            if self.in_ram(addr, size) {
                // M110 size-specialized gather (was byte loop): identical
                // value, one bounds check, constant-time per size.
                // Reachable sizes are {1,2,4,8} (1<<size, sc, esz∈{4,8};
                // 16-byte Q ops split into paired 8s at call sites); the
                // `_` arm is dead-but-safe (low 8 bytes, no panic).
                let a = addr as usize;
                let m = &self.mem[a..a + size as usize];
                let v = match size {
                    1 => m[0] as u64,
                    2 => u16::from_le_bytes([m[0], m[1]]) as u64,
                    4 => u32::from_le_bytes([m[0], m[1], m[2], m[3]]) as u64,
                    _ => u64::from_le_bytes([m[0], m[1], m[2], m[3], m[4], m[5], m[6], m[7]]),
                };
                return Ok(v);
            }
        } else {
            let va = addr;
            let (pa, ap) = self.translate_ap(va)?;
            addr = pa;
            if self.perm_denied(va, false, ap) {
                return Err(Fault::Permission(va));
            }
            if self.in_ram(addr, size) {
                let a = addr as usize;
                let m = &self.mem[a..a + size as usize];
                let v = match size {
                    1 => m[0] as u64,
                    2 => u16::from_le_bytes([m[0], m[1]]) as u64,
                    4 => u32::from_le_bytes([m[0], m[1], m[2], m[3]]) as u64,
                    _ => u64::from_le_bytes([m[0], m[1], m[2], m[3], m[4], m[5], m[6], m[7]]),
                };
                return Ok(v);
            }
        }
        if Self::is_uart(addr, size) {
            let off = addr - UART0;
            if off == 0x00 {
                // DR: head byte + pop (mirrors the facade's DR read hook;
                // 0 when the FIFO is empty).
                let b = if self.uart0_rx.is_empty() {
                    0
                } else {
                    self.uart0_rx.remove(0)
                };
                return Ok((b as u64) & mask(size));
            }
            if off == 0x18 {
                // FR: TX ready always (never fills), RXFE iff FIFO empty.
                let mut fr = 1 << 7;
                if self.uart0_rx.is_empty() {
                    fr |= 1 << 4;
                }
                return Ok(fr & mask(size));
            }
            if off == 0x24 {
                return Ok(self.uart0_ibrd as u64 & mask(size));
            }
            if off == 0x28 {
                return Ok(self.uart0_fbrd as u64 & mask(size));
            }
            if off == 0x2c {
                return Ok(self.uart0_lcrh as u64 & mask(size));
            }
            if off == 0x30 {
                return Ok(self.uart0_cr as u64 & mask(size));
            }
            if off == 0x38 {
                return Ok(self.uart0_imsc as u64 & mask(size));
            }
            if off == 0x3c {
                return Ok(self.uart_ris() as u64 & mask(size));
            }
            if off == 0x40 {
                return Ok((self.uart_ris() & self.uart0_imsc) as u64 & mask(size));
            }
            return Ok(0); // ICR + unlisted absorb on read
        }
        if Self::is_timer(addr, size) {
            let off = addr - TMR_BASE;
            if off == 0x00 {
                return Ok(self.tmr_pending as u64 & mask(size));
            }
            if off == 0x04 {
                return Ok((self.vt_us & 0xffff_ffff) & mask(size));
            }
            // CMP/DONE cells are real window memory (see write).
            let a = off as usize;
            let mut v = 0u64;
            for i in 0..size {
                v |= (self.tmr_mem[a + i as usize] as u64) << (8 * i);
            }
            return Ok(v);
        }
        if Self::is_gpio(addr, size) {
            let off = addr - GPIO_BASE;
            let v = match off {
                0x00 | 0x04 | 0x08 | 0x0c | 0x10 | 0x14 => {
                    self.gpio_fsel[(off / 4) as usize] as u64
                }
                0x34 => ((self.gpio_out & !self.gpio_in) | self.gpio_in) as u64,
                0x38 => 0,
                0x40 => self.gpio_eds as u64,
                0x44 => 0,
                0x4c..=0x8c => {
                    let i = ((off - 0x4c) / 4) as usize;
                    if (off - 0x4c) % 4 == 0 && i < 17 {
                        self.gpio_en[i] as u64
                    } else {
                        0
                    }
                }
                _ => 0, // GPPUD/SET/CLR absorb (write-only)
            };
            return Ok(v & mask(size));
        }
        // SD_PRESENT rides inside the IC window range — check first.
        if addr == SD_PRESENT && size <= 4 {
            return Ok(1 & mask(size));
        }
        if addr == SD_PRESENT && flag("MBOXTRACE") {
            eprintln!("SDPRESENT-READ");
        }
        // VideoCore mailbox regs (+0x880 in the MBOX page). MUST precede
        // is_ic: the IC window spans IC_BASE..MBOX_PAGE end, so it would
        // otherwise swallow MBOX reads into its `_ => 0` arm (fb guest
        // then spins past the polls and reports "mailbox failed"). Reads
        // serve the sync_out snapshots. M61 multi-shot: every channel-8
        // MAIL1 write re-processes (no changed-value gate — the kernel
        // reuses one buffer address per probe); pending is the
        // publish flag only (no read-side clear: the fb guest's
        // collect-read at +0x00 must NOT consume state the STATUS poll
        // still needs).
        // Register layout (upstream bcm2835-mailbox.c + BCM2835-ARM-
        // Peripherals 1.3: ARM_0_MAIL0=0x00, ARM_0_MAIL1=0x20):
        // MAIL1_WRT=+0x20, MAIL0_RD=+0x00, MAIL0_STA=+0x18,
        // MAIL1_STA=+0x38. DUAL-DECODE during migration (M61): the
        // in-repo fb/shell guests were written against +0x14
        // (MBOX_MAIL1_WRITE const) + +0x18 MAIL1_STATUS / +0x04 STATUS
        // and their goldens pin that path — the kernel uses the real
        // +0x20/+0x18/+0x38 layout. Serve BOTH: +0x00 READ and +0x18
        // STATUS read the live snapshots; +0x04/+0x14 keep their legacy
        // echoes so the goldens never see a behavior change; +0x20/0x38
        // serve the kernel path. When fb/shell migrate to +0x20, drop
        // the +0x04/+0x14 legacy cells.
        if addr >= MBOX_BASE && addr + size <= MBOX_BASE + 0x40 {
            if flag("MBOXTAG") && (addr - MBOX_BASE == 0x00 || addr - MBOX_BASE == 0x18 || addr - MBOX_BASE == 0x38) {
                eprintln!("MBOXRD off=0x{:x} pending={}", addr - MBOX_BASE, self.mbx_pending as u8);
            }
            // M61 STATUS bits (proven by the 2B handshake trace: the
            // kernel driver polls MAIL1_STA (+0x38) 3x and NEVER reads
            // MAIL0 (+0x00) — the old hardwired +0x38=0 ("never full")
            // meant EMPTY-always and the reply was never collected, so
            // every transaction timed out at 3.4s. Real STA layout:
            // bit31 FULL + bit30 EMPTY. MAIL1 (ARM->VC) is EMPTY when
            // idle (nothing queued) and NOT EMPTY (FULL=1 if the FIFO
            // depth is 1) while a request is in flight; MAIL0 (VC->ARM)
            // is NOT EMPTY while the reply waits. The fb/shell/debug
            // guests use the LEGACY cells (+0x04 STATUS echo +
            // always-clear +0x18-legacy), which keep their exact old
            // values — only the kernel-path +0x38/+0x18 cells change.
            // +0x18 MAIL0_STA keeps the legacy always-clear read (the
            // debug golden pins it at 0 and the kernel never reads it —
            // proven: 0 MBOXRD +0x18 lines at 2B).
            // M61b (proven: with FULL=1-while-pending the 2B run did 1
            // txn then 5458 EMPTY=0 polls = driver waiting for its OWN
            // queue slot back, never collecting): the driver treats the
            // queue as depth-1 — it needs EMPTY=1 (slot back) once the
            // reply is readable. So while pending: FULL=0, EMPTY=1
            // (request absorbed, reply ready at MAIL0). Idle: EMPTY=1.
            // M61c IRQ path (upstream bcm2835-mailbox.c, replaces the
            // STATUS-poll theory above): the driver NEVER polls STA —
            // txdone polls MAIL1 FULL (last_tx_done) and completion
            // arrives via the MAIL0 IRQ. M61d correction (execution:
            // EMPTY=1-always polled 3x then timed out — the driver was
            // never going to collect via STATUS): while pending, MAIL1
            // reads NOT-EMPTY (EMPTY bit SET would claim "slot back"
            // while the reply is still unread — the txdone poll must see
            // FULL until the IRQ handler drains MAIL0_RD). So pending:
            // FULL=0, EMPTY=0 (busy, reply waits); idle: EMPTY=1. The
            // +0x00 READ drains (clears pending) regardless of STA.
            // M64 QUEUE-DEPTH-1 (execution-proven 2026-09-19): real HW
            // has a 1-deep MAIL1 FIFO — while a request is in flight
            // the FIFO is FULL (bit31=1), and EMPTY (bit30) reads 0.
            // (First cut set FULL=1 here and the driver went single-
            // flight: 1 MBOXWR then 5458 EMPTY=0 polls awaiting its own
            // queue slot back, never collecting — the txdone poll is a
            // spin, not an IRQ kick. So FULL=1 alone is NOT the answer;
            // the completion must ALSO be collectible. Kept FULL=0/
            // EMPTY=0 busy-while-pending; the real fix is the drain
            // word + line drop below.)
            // M66 TX-DONE SPIN (execution-proven 2026-09-19, current-2B
            // trace): the firmware xact waiter does NOT sleep on an IRQ
            // at all -- it spins on the tx-done poll
            // (`...0207b0/020704` MBOXSEND sites are INSIDE the
            // `...0206c4` loop whose only exits are the `...0207dc`
            // drain-collect path and the `...0207f4` idc-match path).
            // HYPOTHESIS (txdone reads MAIL1_STA, needs EMPTY=1 to stop
            // spinning): pending should read EMPTY=1 (FULL=0). TRIED
            // (`mail1_sta = 1<<30` unconditionally) → stall IDENTICAL
            // (same pc/tail/3 polls, /tmp/opencode/m66spin.*) — so the
            // poll is NOT gated on our STA bits, or the loop never
            // reaches the poll (pre-send idc-miss spins first — see
            // M66 idc verdict below). Kept as unconditional EMPTY=1:
            // matches the "slot back once reply readable" model and is
            // battery-green; revisit only with a trace showing the poll
            // consuming it.
            let mail1_sta: u64 = 1 << 30;
            // MAIL0_STA while pending must read NON-EMPTY (EMPTY bit
            // clear) so the IRQ handler's while-loop enters and drains
            // the reply (see the +0x00 arm, which clears pending).
            // M61d: same busy-while-pending as MAIL1 (see above).
            // NOTE: this changes the legacy always-clear +0x18 read —
            // the debug golden pins +0x18 idle 0, which still holds
            // (idle EMPTY=1<<30 has bit31 clear; the golden masks
            // 0x80000000). fb/shell never touch +0x18.
            let mail0_sta: u64 = if self.mbx_pending { 0 } else { 1 << 30 };
            let v: u64 = match addr - MBOX_BASE {
                // MAIL0_RD (+0x00): the IRQ handler's drain read (see
                // bcm2835_mbox_irq: while MAIL0_STA !EMPTY, read MAIL0_RD
                // + mbox_chan_received_data = complete()). Consumption is
                // synchronous here (single-word reply): the read returns
                // the reply word and clears pending, which drops the
                // bank-0 line AND raises EMPTY on both STA cells. The
                // fb/shell collect-reads hit the same arm (their reply
                // word is the buffer PA | channel) — unchanged behavior.
                // M61 drain trace (MBOXTAG=1): every drain names its
                // source register read so the chained-handler walk is
                // proven by execution (MAIL0_RD must follow an IC
                // BASIC/PENDING read in the same unmasked window).
                0x00 => {
                    // M64 drain fix (execution-proven 2026-09-19): the old
                    // arm returned the STALE `mbx_pub_read` snapshot (last
                    // published word) instead of the CURRENT request's
                    // word (`mbx_last_write`). Multi-shot reuses one
                    // buffer per probe, so after request #1 drained,
                    // requests #2/#3 drained the SAME stale word: the tx
                    // poll saw its slot back but the reply never matched,
                    // and every firmware transaction timed out at 3.4s.
                    // Serve the live word; keep the pending-clear + line
                    // drop + STA-raise behavior unchanged.
                    let w = self.mbx_last_write as u64;
                    if flag("MBOXTAG") && self.mbx_pending {
                        eprintln!("MBOXDRAIN rd=0x{:08x}", self.mbx_last_write);
                    }
                    self.mbx_pending = false;
                    w
                }
                0x04 => self.mbx_pub_status as u64, // legacy STATUS echo (fb/shell poll FULL: never full here)
                0x14 => self.mbx_last_write as u64, // legacy WRITE echo (fb/shell)
                0x18 => mail0_sta, // MAIL0_STA: NON-EMPTY while a reply waits (IRQ drain path); EMPTY when idle
                0x20 => self.mbx_last_write as u64, // MAIL1_WRT echoes (write-only on HW)
                0x38 => mail1_sta, // MAIL1_STA: EMPTY when idle (kernel poll path)
                _ => 0,
            };
            return Ok(v & mask(size));
        }
        if Self::is_ic(addr, size) {
            let off = addr - IC_BASE;
            // M61 IRQ-chain trace (MBOXTAG=1): counts BASIC/PENDING reads
            // so the chained-handler walk is proven by execution (LOCAL
            // +0x60 -> IC BASIC -> PENDING1 -> MAIL0_RD).
            // M62h step-(b) WIDE LOG (proven: the ONLY IC reads in 2B are
            // 4 boot-time ENABLE-mirror reads at +0x18/+0x10/+0x14/+0x0c
            // with mbox0=0 — the handler issues ZERO IC reads of any
            // offset/size in all 11358 mailbox-visible windows, so the
            // GPU half genuinely never walks while the timer half is
            // pending; serve-or-complete decision goes to (a)).
            if flag("MBOXTAG") {
                // value computed below; log after (see ICVALW line).
            }
            // M61 BASIC snapshot trace (MBOXTAG=1): the VALUE the guest
            // saw, so a zero-BASIC read with a live line is proven (not
            // inferred) and vice versa.
            let v: u64 = match off {
                // PENDING2 (GPIO bit 17 + UART bit 25 + SDIO bit 24)
                // + BASIC mirrors (QEMU bcm2835_ic.c verbatim:
                // BASIC bit 8 = any low-32 GPU IRQ pending, bit 9 =
                // any high-32 GPU IRQ pending (NOT per-IRQ lines —
                // verified 2026-09-23 against the in-repo oracle
                // hw/intc/bcm2835_ic.c: `res |= (gpu_pending != 0)
                // << 8; res |= ((gpu_pending >> 32) != 0) << 9`),
                // bits 10-20 = irq_dups[]
                // {7,9,10,18,19,53,54,55,56,57,62}: sdhost/USB land
                // ONLY at bit 18 (56->index 8->bit 18) and UART at
                // bit 19 (57->index 9->bit 19).
                // + bank-0 bit 1 MAILBOX (M61 IRQ path, DTB-proven)
                // + bank-1 bit 9 USB (M67: INTERRUPT_USB = GPU IRQ 9,
                // served in PENDING1; BASIC bit 8 mirrors any
                // non-shortcut bank-1 line incl. USB, like
                // timer/DMA).
                0x08 => (self.gpio_pending2() | self.uart_pending2() | self.sdh_pending2()) as u64,
                0x04 => (self.timer_pending1() | self.dma_pending1() | self.usb_pending1()) as u64,
                0x00 => {
                    let mut b = 0u64;
                    if self.timer_pending1() | self.dma_pending1() | self.usb_pending1() != 0 {
                        b |= 1 << 8; // any low-32 GPU IRQ (QEMU verbatim)
                    }
                    if self.sdh_pending2() != 0 {
                        b |= 1 << 18; // IRQ 56 via irq_dups[8] (QEMU verbatim)
                    }
                    if self.gpio_pending2() | self.uart_pending2() | self.sdh_pending2() != 0 {
                        b |= 1 << 9; // any high-32 GPU IRQ (QEMU verbatim)
                    }
                    if self.uart_pending2() != 0 {
                        b |= 1 << 19; // IRQ 57 via irq_dups[9] (QEMU verbatim)
                    }
                    if self.mbox_pending0() != 0 {
                        b |= 1 << 1; // ARM_MAILBOX (bank-0 bit 1, DTB-proven)
                    }
                    b
                }
                _ => 0, // ENABLE/DISABLE/RET read back 0
            };
            if flag("MBOXTAG") {
                eprintln!("ICRDW off=0x{:x} size={} val=0x{:x} mbox0={}", off, size, v & mask(size), self.mbox_pending0());
            }
            return Ok(v & mask(size));
        }
        if Self::is_sd(addr, size) && flag("SDTRACE") {
            eprintln!("SDRD {:#x} sz={}", addr, size);
        }
        if Self::is_sd(addr, size) {
            let off = addr - SD_BASE;
            let v = match off {
                0x00 => self.sd_arg as u64,
                0x04 => self.sd_cmd as u64,
                0x10 => self.sd_resp0 as u64,
                0x30 => self.sd_irpt as u64,
                0x100..=0x2ff => {
                    // Staging buffer (little-endian word reads).
                    // M109: gated (was unconditional; fires on every
                    // staging-buffer window read).
                    if off == 0x100 && flag("SDTRACE") {
                        eprintln!("BLK0 {:02x}{:02x}{:02x}{:02x}...{:02x}{:02x}", self.sd_stage[0], self.sd_stage[1], self.sd_stage[2], self.sd_stage[3], self.sd_stage[510], self.sd_stage[511]);
                    }
                    let mut w = 0u64;
                    for i in 0..size {
                        w |= (self.sd_stage[(off as usize) - 0x100 + i as usize] as u64)
                            << (8 * i);
                    }
                    if off == 0x100 && flag("SDTRACE") {
                        eprintln!("BLK0W {:#x}", w);
                    }
                    return Ok(w & mask(size));
                }
                _ => 0,
            };
            return Ok(v & mask(size));
        }
        if Self::is_i2c(addr, size) {
            // BSC registers (mirrors i2c.js syncOut publishes): C shows
            // latched I2CEN|READ plus ST while a transfer is done; S shows
            // DONE; DLEN/A/FIFO/DONE read the window backing.
            let off = addr - I2C_BASE;
            let v: u64 = match off {
                // Published snapshots (see sync_out): the guest only ever
                // observes slice-boundary state, exactly like the facade.
                0x00 => self.i2c_pub_c as u64,
                0x04 => self.i2c_pub_s as u64,
                _ => {
                    let idx = (off / 4) as usize;
                    if idx < self.i2c_back.len() {
                        self.i2c_back[idx] as u64
                    } else {
                        0
                    }
                }
            };
            return Ok(v & mask(size));
        }
        if Self::is_spi(addr, size) {
            // SPI0 CS (mirrors spi.js syncOut): TA latch, TXD (always
            // drained), RXD while response bytes remain, DONE when ready.
            // FIFO reads the staged response backing.
            let off = addr - SPI_BASE;
            let v: u64 = match off {
                // Published snapshot (see sync_out), unless the guest
                // wrote CS since (window shows the write until publish).
                0x00 => self.spi_cs_dirty.unwrap_or(self.spi_pub_cs) as u64,
                0x04 => self.spi_fifo_le(),
                _ => 0,
            };
            return Ok(v & mask(size));
        }
        // PWM window backing (CTL/STA published at sync_out).
        if Self::is_pwm(addr, size) {
            let mut w = 0u64;
            for i in 0..size {
                let o = (addr - PWM_BASE) + i;
                let cell = self.pwm_back.get((o / 4) as usize).copied().unwrap_or(0);
                w |= (((cell >> (8 * (o % 4))) & 0xff) as u64) << (8 * i);
            }
            return Ok(w & mask(size));
        }
        if Self::is_miniuart(addr, size) {
            // Window backing (guest writes persist; ENABLES/LSR/IO are
            // overwritten by sync_out, exactly like the facade window).
            let idx = ((addr - UART1_BASE) / 4) as usize;
            let v = if idx < self.uart1_back.len() {
                self.uart1_back[idx] as u64
            } else {
                0
            };
            return Ok(v & mask(size));
        }
        // M30 windows (periphs/debug guests): RNG CTRL latch + fixed
        // 45.0 C temp DATA (mirrors rng.js/temp.js), zero CLK/I2S/I2C0
        // windows, AUX UART2-5 (ENABLES latch + live LSR, mirrors
        // uart25.js), USB GSNPSID + DONE park (mirrors usb.js).
        if Self::is_rng(addr, size) {
            let v: u64 = match addr - RNG_BASE {
                0x00 => self.rng_ctrl as u64,
                // M117: low 24 bits keep the M30 facade's 45.0 C fixture
                // (periphs pins 40000..50000 at this address); bits 27:24
                // now carry the real WORDS AVAILABLE count the rpi
                // bcm2835-rng driver reads.
                0x04 => (45000u32 | ((self.rng_avail as u32) << 24)) as u64,
                // DATA: one entropy word per read (xorshift32). The real
                // generator refills the 4-word FIFO at ~1 word/us, far
                // faster than any reader, so avail is restored after
                // each pop instead of modelling the refill timing.
                0x08 => {
                    let mut x = self.rng_seed;
                    x ^= x << 13;
                    x ^= x >> 17;
                    x ^= x << 5;
                    self.rng_seed = x;
                    if self.rng_avail == 0 && (self.rng_ctrl & 1) != 0 {
                        self.rng_avail = 4;
                    }
                    x as u64
                }
                _ => 0,
            };
            return Ok(v & mask(size));
        }
        // M117 thermal sensor (bcm2837-the @ 0x3F212000, upstream
        // bcm2835_thermal.c register map): TSENSCTL latch + TSENSSTAT
        // with VALID (bit 10) set and a plausible ADC count. The M74c
        // umbrella read this page as zero, so get_temp returned -EIO
        // forever and the driver re-probed once a second, spamming
        // printk (20% of the run).
        if Self::is_page(addr, size, THERMAL_BASE) {
            let v: u64 = match addr - THERMAL_BASE {
                0x00 => self.therm_ctl as u64,
                0x04 => 0x496, // VALID | 150 ADC counts (~59.8 C)
                _ => 0,
            };
            if flag("PI3_THERMTRACE") {
                eprintln!("THERMRD n={} pa=0x{:x} off=0x{:x} val=0x{:x}", self.exc_n, addr, addr - THERMAL_BASE, v & mask(size));
            }
            return Ok(v & mask(size));
        }
        if Self::is_clk(addr, size) || Self::is_i2s(addr, size) || Self::is_i2c0(addr, size) {
            return Ok(0); // untouched windows read zero, like the facade
        }
        if Self::is_uart25(addr, size) {
            let bases = [UART2_BASE, UART3_BASE, UART4_BASE, UART5_BASE];
            let mut k = 0usize;
            for (i, b) in bases.iter().enumerate() {
                if addr >= *b {
                    k = i;
                }
            }
            let off = addr - bases[k];
            let v: u64 = match off {
                // LSR served live (mirrors uart25.js syncOut): TX_EMPTY
                // + TX_IDLE once enabled, else 0.
                0x54 => {
                    if self.uart25_enabled[k] {
                        (1 << 5) | (1 << 6)
                    } else {
                        0
                    }
                }
                _ => {
                    let idx = (off / 4) as usize;
                    self.uart25_back[k].get(idx).copied().unwrap_or(0) as u64
                }
            };
            return Ok(v & mask(size));
        }
        if Self::is_usb(addr, size) {
            // M67 DWC2 OTG core (QEMU hcd-dwc2.c register semantics):
            // glb 0x000-0x06C shadow cells, HPTXFSIZ at 0x100, host
            // 0x400-0x440 cells, channels 0x500+ (HCCHAR/HCSPLT/HCINT/
            // HCINTMSK/HCTSIZ/HCDMA/HCDMAB per 0x20 stride, 8 channels).
            // GRSTCTL reads mask the self-clearing bits (QEMU glbreg
            // read arm); HFNUM serves frame+FRREM live; HAINT/HPRT0
            // serve shadow cells; GSNPSID reads 0x4f54294a (QEMU reset
            // value — periphs/debug accept it as a real DWC2 rev).
            let off = addr - USB_BASE;
            if flag("USBTRACE") && (off < 0x70 || off == 0x100 || (0x400..0x444).contains(&off) || (0x500..0x600).contains(&off)) {
                eprintln!("USBRD off=0x{:x} size={}", off, size);
            }
            let v: u64 = if off < 0x70 && off % 4 == 0 {
                let mut w = self.usb_glb[(off / 4) as usize] as u64;
                if off == 0x10 {
                    // GRSTCTL: self-clearing bits never read back
                    // (QEMU dwc2_glbreg_read GRSTCTL arm verbatim).
                    w &= !((1 << 5) | (1 << 4) | (1 << 3) | (1 << 2) | (1 << 1) | 1);
                }
                w
            } else if off == 0x100 {
                500 << 16 // HPTXFSIZ (QEMU fszreg reset value)
            } else if (0x400..0x444).contains(&off) && off % 4 == 0 {
                if off == 0x408 {
                    // HFNUM: live frame + FRREM (QEMU hreg0 arm:
                    // FRREM = remaining clocks in frame; pi-cpu has no
                    // SOF clock, so report FRREM = full window).
                    ((0x2edcu64) << 16) | ((self.usb_frame & 0x3fff) as u64)
                } else {
                    self.usb_hreg0[((off - 0x400) / 4) as usize] as u64
                }
            } else if (0x500..0x600).contains(&off) && off % 4 == 0 {
                let ch = ((off - 0x500) / 0x20) as usize;
                let reg = ((off - 0x500) % 0x20) / 4;
                if ch < 8 && reg < 8 {
                    self.usb_hch[ch][reg as usize] as u64
                } else {
                    0
                }
            } else {
                0
            };
            return Ok(v & mask(size));
        }
        // DMA ch0 + ENABLE page: full window backing (the facade
        // windows are RAM — guest writes read back until sync_out
        // overwrites CS; sync_in pulls CS/CONBLK/ENABLE from here).
        // Byte-assembled so unaligned/partial accesses match RAM.
        if Self::is_dma(addr, size) {
            let base = if addr >= DMA_ENABLE_PAGE {
                DMA_ENABLE_PAGE
            } else {
                DMA_BASE
            };
            let mut w = 0u64;
            for i in 0..size {
                let o = addr - base + i;
                let cell = if addr >= DMA_ENABLE_PAGE {
                    self.dma_en_back.get((o / 4) as usize).copied().unwrap_or(0)
                } else {
                    self.dma_back.get((o / 4) as usize).copied().unwrap_or(0)
                };
                w |= (((cell >> (8 * (o % 4))) & 0xff) as u64) << (8 * i);
            }
            if self.dma_trace
                && flag("DMATRACE")
                && addr < DMA_ENABLE_PAGE
                && (addr - base) % 0x100 <= 0x04 + size
            {
                let off = addr - base;
                eprintln!("DMATRRD ch={} off=0x{:x} val=0x{:x}", off / 0x100, off % 0x100, w & mask(size));
            }
            return Ok(w & mask(size));
        }
        // MMU_CTL compat (mirrors the host-assisted model): MMU_CTL
        // echoes (the guest polls bit0 from its own write), DONE parks.
        if Self::is_mmuctl(addr, size) {
            let off = addr - MMU_CTL;
            let v: u64 = match off {
                0x00 => self.mmu_ctl_cell as u64,
                0x04 => self.mmu_done_cell as u64,
                _ => 0,
            };
            return Ok(v & mask(size));
        }
        // M75 sdhost READ side (BCM2835 SD host, 0x3F202000; QEMU
        // bcm2835_sdhost.c register map verbatim — see the WRITE-SIDE
        // comment for the full map). PLACEMENT (load-bearing): this arm
        // sits BEFORE the SMP spin-table arm below (same address
        // SMP_BASE == SDHOST_BASE) and BEFORE the periph umbrella.
        // In linux_mode it wins; bare-metal falls through to SMP.
        // (First cut placed a DUPLICATE of this arm AFTER the SMP arm
        // — the SMP byte backing swallowed all 11k sdhost touches and
        // the driver saw only zeros, proven by 0 SDHRD lines with
        // SDTRACE on. The duplicate is deleted; THIS is the only
        // sdhost read arm.)
        if self.linux_mode && Self::is_page(addr, size, SDHOST_BASE) {
            let off = addr - SDHOST_BASE;
            if flag("SDTRACE") {
                eprintln!("SDHRD off=0x{:x} sz={}", off, size);
            }
            let v: u64 = match off {
                // SDCMD READ = fail-flag state (upstream
                // bcm2835_finish_command: `sdcmd =
                // bcm2835_read_wait_sdcmd(host, 100)` then
                // NEW_FLAG->EIO / FAIL_FLAG->TIME_OUT-or-EILSEQ).
                // Our send_command completes synchronously (real HW
                // clears NEW synchronously too — QEMU's
                // `s->cmd &= ~SDCMD_NEW_FLAG` at write time), so a
                // read here must NEVER see NEW (else EIO) and must
                // see FAIL only when this command actually failed
                // (the illegal arm sets sdh_cmd FAIL; the stale
                // TIME_OUT backstop lives in sdh_status, checked via
                // HSTS — NOT here). Serve the latched fail bit only.
                0x00 => (self.sdh_cmd & 0x4000) as u64,
                0x10 | 0x14 | 0x18 | 0x1c => {
                    let i = ((off - 0x10) / 4) as usize;
                    // M76q valued RSP reads (SDTRACE-gated): proves
                    // WHAT the driver consumed (stale vs fresh).
                    if flag("SDTRACE") {
                        eprintln!("SDRSPV off=0x{:x} val=0x{:08x}", off, self.sdh_rsp[i]);
                    }
                    self.sdh_rsp[i] as u64
                }
                0x20 => {
                    // M76m HSTS error tripwire (SDTRACE-gated): any
                    // ERROR_MASK bit (TIME_OUT/CRC/FIFO) observed by
                    // the driver proves a host-side error the I/O
                    // errors come from (vs corrupt data with clean
                    // status). Logs chunk_n for correlation with the
                    // failing CMD18.
                    // M76x HSTS VALUE log (SDTRACE-gated): every HSTS
                    // read with its value — proves the DATA_FLAG
                    // lifecycle (set at completion, W1C'd by the
                    // handler, re-set by the next transfer) vs stuck
                    // set/clear across the CMD12 + CMD13 storm.
                    // M76z LIVE DATA_FLAG (execution-proven: the SSR
                    // PIO transfer completed (driver read all 16
                    // words, W1C'd) yet TIMED OUT 10s later — the
                    // stored DATA_FLAG latch stayed set, the level
                    // re-fired into an EMPTY FIFO, transfer_pio hit
                    // its 500ms PIO-timeout path and errored the
                    // mrq; real HW derives DATA_FLAG from FIFO
                    // occupancy). Served bit0 = fifo non-empty;
                    // the stored latch is still W1C'd/set for the
                    // intmask checks but never keeps the line live
                    // past the drain.
                    let live = if self.sdh_fifo_len > 0 { 0x01 } else { 0x00 };
                    if flag("SDTRACE") {
                        eprintln!("SDHSTSV status=0x{:x} n={}", (self.sdh_status & !0x01) | live, self.sdh_chunk_n);
                    }
                    if flag("SDTRACE") && (self.sdh_status & (0x40 | 0x80 | 0x20 | 0x10 | 0x08)) != 0 {
                        eprintln!("SDHSTS_ERR status=0x{:x} n={}", self.sdh_status, self.sdh_chunk_n);
                    }
                    ((self.sdh_status & !0x01) | live) as u64
                }
                0x30 => self.sdh_vdd as u64,
                // SDEDM+0x34: M75f PIO FIFO count + M75e FSM idle —
                // see the sdhost read arm above (the live arm carries
                // the full comment; this write-side duplicate served
                // the STALE raw edm until 2026-09-20). Live fifo_len
                // in bits[8:4] + FSM DATAMODE in bits[3:0]; upper
                // bits preserved.
                // M77 WRITE-SPACE (execution-proven 2026-09-23): the
                // driver's PIO write loop computes space as
                // 16 - fifo_count and spins while space < 8 (8-word
                // PIO burst). During a latched WRITE the FIFO is
                // always drained by our commit-on-push path, so the
                // count is genuinely 0 — but count==0 ALSO reads as
                // "16 words of space", which is CORRECT for a write
                // (the commit path never fills the FIFO on writes).
                // The dmat3 CMD25 regression (DMDST=0) is NOT this
                // cell — it is the CMD word's direction bit (M77c:
                // bit8, not bit7 — 0x8099 has bit7 SET for R1b
                // BUSYWAIT but bit8 CLEAR, so no write latch fires;
                // verify via the latch trace, not here).
                0x34 => ((self.sdh_edm & !0x1ff) | ((self.sdh_fifo_len as u32 & 0x1f) << 4) | 0x1) as u64,
                0x38 => self.sdh_cfg as u64,
                0x3c => self.sdh_hbct as u64,
                0x40 => {
                    // PIOSTAT: a guest-driven single-word SDDATA read.
                    if flag("PI3_PIOSTAT") {
                        if self.pio_read_words == 0 { self.pio_read_first_n = self.sdh_chunk_n; }
                        self.pio_read_words += 1;
                        self.pio_read_last_n = self.sdh_chunk_n;
                        eprintln!("PIO_RD n={} pc=0x{:x} fifo={} datacnt={}",
                            self.sdh_chunk_n, self.cpu_pc, self.sdh_fifo_len, self.sdh_datacnt);
                    }
                    // M76q valued FIFO reads (SDTRACE-gated): proves
                    // WHAT the driver consumed (stale vs fresh).
                    let w = self.sdh_fifo_pop();
                    if flag("SDTRACE") {
                        eprintln!("SDFIFOV val=0x{:08x} len={}", w as u32, self.sdh_fifo_len);
                    }
                    w
                }
                0x50 => self.sdh_hblc as u64,
                // SDTOUT+0x08/SDCDIV+0x0C: write-only dividers, read 0.
                _ => 0,
            };
            return Ok(v & mask(size));
        }
        // SMP spin-table window: plain byte backing (the SmpShared
        // arbiter in runner.rs mirrors it per core per chunk).
        // M75: in linux_mode this address is the sdhost controller
        // instead (see the sdhost arm ABOVE — sdhost read precedes
        // here; bare-metal falls through to here). The sdhost arm
        // MUST stay above: it once sat AFTER the SMP arm, so the SMP
        // byte backing swallowed all 11k sdhost touches (0 SDHRD
        // lines with SDTRACE on). M76: the M74d periph umbrella sits
        // BELOW (after DMA/MMU_CTL/sdhost/SMP/LOCAL) so modeled
        // windows keep priority — umbrella placement is load-bearing
        // (it once sat mid-chain and swallowed UART25/USB/DMA/
        // MMU_CTL/sdhost/SMP reads as zeros, silently killing the
        // smp guest; proven by execution).
        if !self.linux_mode && Self::is_smp(addr, size) {
            let mut w = 0u64;
            for i in 0..size {
                let o = addr - SMP_BASE + i;
                w |= ((self.smp_mem.get(o as usize).copied().unwrap_or(0) as u64) << (8 * i));
            }
            return Ok(w & mask(size));
        }
        if Self::is_page(addr, size, MBOX_PAGE) || Self::is_page(addr, size, LOCAL_BASE) {
            // Local block CORE_IRQ_SRC (core 0, +0x60): bit 1 = CNTPNSIRQ
            // (gated by the LOCAL_TIMER_INT_CONTROL0 bit1 enable — the
            // kernel's clocksource tick unmasks ONLY its own timer; a raw
            // counter-compare with the enable clear must NOT report the
            // bit, or the chained handler dispatches a dead timer IRQ),
            // bit 8 = GPU (legacy line, gated by GPU_ROUTING==0 — the
            // kernel writes 0x0 at boot, proven by LOCALWR trace; nonzero
            // would steer GPU IRQs to FIQ/local, unmodeled). GPU_ROUTING
            // itself (+0x0C) reads back the latch. Timer/mailbox control
            // cells (+0x40/+0x50) read back their latches. Everything else
            // zero.
            // M61 IRQ-chain trace (MBOXTAG=1): counts CORE_IRQ_SRC reads
            // so the handler walk is proven by execution (the chained
            // handler must read +0x60 to find the GPU bit, then the IC
            // BASIC/PENDING1 to find bank-0 bit 1, then MAIL0_RD).
            if Self::is_page(addr, size, LOCAL_BASE) {
                let off = addr - LOCAL_BASE;
                // S2/S3: the local block is REAL per-core with a 4-byte
                // stride. CORE<n>_IRQ_SRC is at +0x60+4n, FIQ_SRC at
                // +0x70+4n, TIMER_INT_CONTROL at +0x40+4n, MAILBOX_INT_
                // CONTROL at +0x50+4n. Core 0 / ncores==1 reads exactly
                // the old scalar cells (byte-identical pins).
                //
                // M61 BARE-METAL COMPAT (lirq/rpi-kernel green): the
                // bare-metal guests never program LOCAL_TIMER_INT_CONTROL0
                // (no local-block driver — they use the raw timer), so a
                // hard gate on the enable bit would starve them. Gate by
                // the LINUX condition only in linux_mode; bare-metal keeps
                // the legacy raw-compare behavior. The +0x60 read arm and
                // the runner delivery gate use the same `cntp_ok` test.
                if off >= 0x60 && off < 0x70 && (off - 0x60) % 4 == 0 {
                    let c = ((off - 0x60) / 4) as usize;
                    let mut v = 0u64;
                    let cntp_ok = if self.linux_mode {
                        (self.local_timer_ctl_for(c) & (1 << 1)) != 0 && self.cntp_line_for(c)
                    } else {
                        self.cntp_line_for(c)
                    };
                    if cntp_ok { v |= 1 << 1; }
                    if self.gpu_routed_to(c) && self.legacy_line() { v |= 1 << 8; }
                    if self.ncores > 1 { v |= self.mailbox_src_for(c) as u64; }
                    if flag("MBOXTAG") {
                        eprintln!("LOCALRD off=0x{:x} val=0x{:x} legacy={} cntp={} core={}",
                            off, v & mask(size), self.legacy_line() as u8, self.cntp_line_for(c) as u8, c);
                    }
                    if flag("PI3_IPITRACE") && self.ncores > 1 {
                        eprintln!("IPIRD c={} val=0x{:x} src=0x{:x} n={} pc=0x{:x}",
                            c, v & mask(size), self.mailbox_src_for(c), self.exc_n, self.cpu_pc);
                    }
                    return Ok(v & mask(size));
                }
                if off >= 0x70 && off < 0x80 && (off - 0x70) % 4 == 0 && self.ncores > 1 {
                    // FIQ_SRC mirrors the IRQ source bits (no FIQ path is
                    // modeled). Kept ncores>1-gated so core 0's old reads
                    // are untouched.
                    let c = ((off - 0x70) / 4) as usize;
                    let mut v = 0u64;
                    if self.cntp_line_for(c) { v |= 1 << 1; }
                    v |= self.mailbox_src_for(c) as u64;
                    return Ok(v & mask(size));
                }
                if off >= 0x40 && off < 0x50 && (off - 0x40) % 4 == 0 {
                    let c = ((off - 0x40) / 4) as usize;
                    return Ok(self.local_timer_ctl_for(c) as u64 & mask(size));
                }
                if off >= 0x50 && off < 0x60 && (off - 0x50) % 4 == 0 {
                    let c = ((off - 0x50) / 4) as usize;
                    return Ok(self.local_mbox_ctl_for(c) as u64 & mask(size));
                }
                // S3 IPI FIX: the four cores' mailboxes live at SET 0x80..
                // 0xbf and CLR 0xc0..0xff (16-byte core stride, 4-byte
                // mailbox stride — upstream `irq-bcm2836.c` writes
                // `LOCAL_MAILBOX0_SET0 + 16 * cpu`). The old bounds
                // stopped at 0x90/0xd0, so secondaries' IPIs were silently
                // absorbed by the `return Ok(0)` below: `stop_machine()`
                // waited forever for an IPI no core ever saw. Core 0's
                // offsets are unchanged (single-core pins byte-identical).
                if self.ncores > 1 && off >= 0x80 && off < 0xc0 && (off - 0x80) % 4 == 0 {
                    let c = ((off - 0x80) / 16) as usize;
                    let m = ((off - 0x80) % 16 / 4) as usize;
                    return Ok(self.local_mailbox_bank[c][m] as u64 & mask(size));
                }
                if self.ncores > 1 && off >= 0xc0 && off < 0x100 && (off - 0xc0) % 4 == 0 {
                    let c = ((off - 0xc0) / 16) as usize;
                    let m = ((off - 0xc0) % 16 / 4) as usize;
                    return Ok(self.local_mailbox_bank[c][m] as u64 & mask(size));
                }
                if off == 0x0c {
                    return Ok(self.local_gpu_routing as u64 & mask(size));
                }
                return Ok(0); // unmodeled cells read zero, like the facade
            }
        }
        // M74d peripheral umbrella READ (LAST modeled-window check
        // before the fault): any other touch inside 0x3f000000..
        // 0x3f300000 reads zero (unmodeled peripheral register file
        // — MPHI, CPRMAN leftovers, reserved gaps). PLACEMENT IS
        // LOAD-BEARING: this arm MUST sit after every modeled window
        // above (UART25/USB/DMA/MMU_CTL/sdhost/SMP/MBOX/LOCAL) so
        // real devices keep priority; only the gaps land here. It
        // once sat mid-chain (after CLK/I2S/I2C0) and swallowed all
        // of those as zeros — smp died silently (proven: stash the
        // current diff, smp still FAILs on the committed tree with
        // PERIPH_LEN=0x300000 covering 0x3f202000; umbrella-after
        // modeled restores it).
        if Self::is_periph(addr, size) {
            if flag("PERIPHTRACE") {
                eprintln!("PERIPHRD {:#x} sz={}", addr, size);
            }
            return Ok(0);
        }
        // Outside the default-mapped set: fault, like the unicorn core.
        // M57 Linux-track note: in linux_mode the translated kernel PA
        // below is ALWAYS < 512M (translate() output), so an
        // UnmappedData here with a 0xffffffxx VA means the WALK produced
        // a bad PA (stale tables/IDC), not a missing window — check the
        // walk_dump before adding windows.
        Err(Fault::UnmappedData(addr))
    }

    /// M123: inline twin of `read` for stores. The slow path arms/logs the
    /// PA write-watch BEFORE scattering, and the MMU-on path logs the VA
    /// watch before translating, so any armed (or lazily armed) watch must
    /// delegate — the fast path only scatters when it is provably
    /// equivalent. Device windows keep their priority by delegating too.
    #[inline(always)]
    pub fn write(&mut self, addr: u64, size: u64, val: u64) -> Result<(), Fault> {
        // S3 cross-core exclusive invalidation. Zero-cost for the default
        // single core (ncores==1), so M69 semantics and all pins are intact.
        if self.ncores > 1 {
            self.invalidate_foreign_excl(addr, size);
        }
        if (self.bsctlr() & 1) == 0 {
            // pawatch_range() is the same OnceLock lookup the slow head
            // does when unarmed; if a PI3_PAWATCH is configured we let the
            // slow path arm it and log the very first store.
            if self.in_ram(addr, size)
                && !self.wwatch_on
                && pawatch_range() == (0, 0)
                && !self.mmio_census
                && !self.tlb_audit
            {
                let a = addr as usize;
                let m = &mut self.mem[a..a + size as usize];
                match size {
                    1 => m[0] = val as u8,
                    2 => m.copy_from_slice(&(val as u16).to_le_bytes()),
                    4 => m.copy_from_slice(&(val as u32).to_le_bytes()),
                    _ => m[..8].copy_from_slice(&val.to_le_bytes()),
                };
                return Ok(());
            }
            return self.write_slow(addr, size, val);
        }
        if !Self::is_device_win(addr)
            && !self.wwatch_on
            && pawatch_range() == (0, 0)
            && !self.mmio_census
            && !self.tlb_audit
            && !flag("PI3_VAWATCH")
        {
            let va = addr;
            let hi = (va >> 55) & 1;
            let vpn = va >> 12;
            let slot = (vpn & 255) as usize;
            let tag = vpn ^ (hi << 56);
            let gen = self.bgen();
            if self.btlb_tag(slot) == tag && self.btlb_tgen(slot) == gen {
                // Exact formula from translate_ap's TLB-hit arm.
                let pa = (self.btlb_pa(slot) & !0xfff) | (va & 0xfff);
                let ap = self.btlb_ap(slot);
                if self.in_ram(pa, size) && !self.perm_denied(va, true, ap) {
                    // No watch can be armed here (gated above), so the
                    // watch-before-scatter order of the slow path is moot.
                    let a = pa as usize;
                    let m = &mut self.mem[a..a + size as usize];
                    match size {
                        1 => m[0] = val as u8,
                        2 => m.copy_from_slice(&(val as u16).to_le_bytes()),
                        4 => m.copy_from_slice(&(val as u32).to_le_bytes()),
                        _ => m[..8].copy_from_slice(&val.to_le_bytes()),
                    };
                    return Ok(());
                }
            }
        }
        self.write_slow(addr, size, val)
    }

    /// Authoritative write dispatcher (page walks, TLB fills, permissions,
    /// PA/VA watches, MMIO windows, unmapped faults). Kept out of line so
    /// the inline wrapper above only carries the common RAM case.
    #[cold]
    #[inline(never)]
    fn write_slow(&mut self, mut addr: u64, size: u64, val: u64) -> Result<(), Fault> {
        // M58 hot-path: same MMU-off fast path as read().
        if (self.bsctlr() & 1) == 0 {
            if self.in_ram(addr, size) {
                // M63 write-watch (zero-cost unless armed): log any RAM
                // store overlapping the watched PA range BEFORE applying
                // it (old bytes still in place). Caller appends the pc.
                if !self.wwatch_on {
                    let (b, l) = pawatch_range();
                    if b != 0 { self.wwatch_pa = b; self.wwatch_len = l; self.wwatch_on = true; }
                }
                if self.wwatch_on
                    && addr < self.wwatch_pa + self.wwatch_len
                    && addr + size > self.wwatch_pa
                {
                    let mut old = 0u64;
                    for i in 0..self.wwatch_len.min(8) {
                        let a = self.wwatch_pa + i;
                        if self.in_ram(a, 1) {
                            old |= (self.mem[a as usize] as u64) << (8 * i);
                        }
                    }
                    if flag("WWATCH") {
                        eprintln!(
                            "WWATCH pa=0x{:x} size={} val=0x{:x} old=0x{:x} n={} pc=0x{:x}",
                            addr, size, val & mask(size), old, self.exc_n, self.cpu_pc
                        );
                    }
                    self.wwatch_hits += 1;
                }
                let a = addr as usize;
                // M110 size-specialized scatter (was byte loop). Same
                // reachable-size argument as the gather above.
                let m = &mut self.mem[a..a + size as usize];
                match size {
                    1 => m[0] = val as u8,
                    2 => m.copy_from_slice(&(val as u16).to_le_bytes()),
                    4 => m.copy_from_slice(&(val as u32).to_le_bytes()),
                    _ => m[..8].copy_from_slice(&val.to_le_bytes()),
                };
                return Ok(());
            }
        } else {
            let va = addr;
            // PI3_VAWATCH=0x<base>,<len>: log every store into the VA
            // range (pre-translation) with the insn counter — the ash
            // trap[] phantom-slot hunt (M117): does ANY store ever touch
            // the array page?
            if flag("PI3_VAWATCH") {
                let (base, len) = vawatch_range();
                if va + size > base && va < base + len {
                    eprintln!("VAWATCH va=0x{:x} size={} val=0x{:x} n={}", va, size, val & mask(size), self.exc_n);
                }
            }
            let (pa, ap) = self.translate_ap(va)?;
            addr = pa;
            if self.perm_denied(va, true, ap) {
                return Err(Fault::Permission(va));
            }
            if self.in_ram(addr, size) {
                // M63 write-watch (MMU-on path): same as above, on the
                // translated PA.
                if !self.wwatch_on {
                    let (b, l) = pawatch_range();
                    if b != 0 { self.wwatch_pa = b; self.wwatch_len = l; self.wwatch_on = true; }
                }
                if self.wwatch_on
                    && addr < self.wwatch_pa + self.wwatch_len
                    && addr + size > self.wwatch_pa
                {
                    let mut old = 0u64;
                    for i in 0..self.wwatch_len.min(8) {
                        let a = self.wwatch_pa + i;
                        if self.in_ram(a, 1) {
                            old |= (self.mem[a as usize] as u64) << (8 * i);
                        }
                    }
                    if flag("WWATCH") {
                        eprintln!(
                            "WWATCH pa=0x{:x} size={} val=0x{:x} old=0x{:x} n={} pc=0x{:x}",
                            addr, size, val & mask(size), old, self.exc_n, self.cpu_pc
                        );
                    }
                    self.wwatch_hits += 1;
                }
                let a = addr as usize;
                // M110 size-specialized scatter (was byte loop). Same
                // reachable-size argument as the gather above.
                let m = &mut self.mem[a..a + size as usize];
                match size {
                    1 => m[0] = val as u8,
                    2 => m.copy_from_slice(&(val as u16).to_le_bytes()),
                    4 => m.copy_from_slice(&(val as u32).to_le_bytes()),
                    _ => m[..8].copy_from_slice(&val.to_le_bytes()),
                };
                return Ok(());
            }
        }
        // M60 MMIO-write census: count AFTER translation (translated PA),
        // before dispatch — every guest MMIO write lands in exactly one
        // bucket. Zero-cost when mmio_census is off (triage sets it).
        if self.mmio_census {
            // NOTE: mailbox must bucket BEFORE is_ic (same overlap rule
            // as dispatch: MBOX 0x3F00B880 sits inside IC range; the
            // mailbox window is +0x40 wide: +0x00..+0x3C regs).
            if addr >= MBOX_BASE && addr + size <= MBOX_BASE + 0x40 {
                self.census_mbox += 1;
            } else if Self::is_uart(addr, size) {
                self.census_uart += 1;
            } else if Self::is_timer(addr, size) {
                self.census_tmr += 1;
            } else if Self::is_gpio(addr, size) {
                self.census_gpio += 1;
            } else if Self::is_ic(addr, size) {
                self.census_ic += 1;
            } else if Self::is_sd(addr, size) {
                self.census_sd += 1;
            } else if Self::is_page(addr, size, LOCAL_BASE) {
                self.census_local += 1;
                if flag("MBOXTAG") {
                    eprintln!("LOCALWR off=0x{:x} val=0x{:x}", addr - LOCAL_BASE, val & mask(size));
                }
            } else if Self::is_miniuart(addr, size) {
                self.census_miniuart += 1;
            } else if Self::is_i2c(addr, size) {
                self.census_i2c += 1;
            } else if Self::is_spi(addr, size) {
                self.census_spi += 1;
            } else if Self::is_pwm(addr, size) {
                self.census_pwm += 1;
            } else if Self::is_smp(addr, size) {
                self.census_smp += 1;
            } else if Self::is_mmuctl(addr, size) {
                self.census_mmu += 1;
            } else if Self::is_rng(addr, size)
                || Self::is_clk(addr, size)
                || Self::is_i2s(addr, size)
                || Self::is_i2c0(addr, size)
                || Self::is_uart25(addr, size)
                || Self::is_usb(addr, size)
                || Self::is_page(addr, size, MBOX_PAGE)
            {
                self.census_misc += 1;
            }
        }
        if Self::is_uart(addr, size) {
            let off = addr - UART0;
            if off == 0x00 {
                // TX tap: nonzero bytes to the console (mirrors the
                // facade's DR write hook, including its no-CR-gate and
                // skip-zero behavior).
                let b = (val & 0xff) as u8;
                if b != 0 {
                    self.console.push(b);
                }
                return Ok(());
            }
            let v = (val & mask(size)) as u32;
            match off {
                0x24 => self.uart0_ibrd = v,
                0x28 => self.uart0_fbrd = v,
                0x2c => self.uart0_lcrh = v,
                0x30 => self.uart0_cr = v,
                0x38 => self.uart0_imsc = v,
                _ => {} // ICR + unlisted absorb
            }
            return Ok(());
        }
        if Self::is_timer(addr, size) {
            let off = addr - TMR_BASE;
            if off == 0x04 || off == 0x08 {
                return Ok(()); // CLO/CHI are read-only (derived)
            }
            let a = off as usize;
            for i in 0..size {
                self.tmr_mem[a + i as usize] = ((val >> (8 * i)) & 0xff) as u8;
            }
            if off == 0x20 && val != 0 {
                self.tmr_done = true;
            }
            return Ok(());
        }
        if Self::is_gpio(addr, size) {
            let off = addr - GPIO_BASE;
            let v = (val & mask(size)) as u32;
            match off {
                0x00 | 0x04 | 0x08 | 0x0c | 0x10 | 0x14 => {
                    self.gpio_fsel[(off / 4) as usize] = v;
                }
                0x1c => self.gpio_out |= v,
                0x28 => self.gpio_out &= !v,
                0x40 => self.gpio_eds &= !v, // W1C (guest-only path)
                0x4c..=0x8c => {
                    let i = ((off - 0x4c) / 4) as usize;
                    if (off - 0x4c) % 4 == 0 && i < 17 {
                        self.gpio_en[i] = v;
                    }
                }
                _ => {} // GPFSEL/GPPUD/LEV absorb
            }
            return Ok(());
        }
        // VideoCore mailbox: MAIL1_WRT (+0x20, kernel path) latches +
        // processes channel-8 requests (mirrors syncMailboxIn). M61
        // multi-shot: NO changed-value gate (the old gate dropped the
        // kernel's repeated same-buffer writes — every firmware/clock
        // probe reuses one buffer address) and mbox_process itself
        // re-arms per write (pending is the READ-collection flag, not a
        // process latch). DUAL-DECODE during migration: +0x14 (the
        // in-repo fb/shell MBOX_MAIL1_WRITE const) processes identically
        // so their goldens pin the migration — when they move to +0x20,
        // drop the +0x14 arm. Layout per upstream bcm2835-mailbox.c (see
        // read path). Other cells absorb. MUST precede is_ic (same
        // overlap as the read path — the mailbox words would be absorbed
        // as IC enable).
        if addr >= MBOX_BASE && addr + size <= MBOX_BASE + 0x40 {
            if addr - MBOX_BASE == 0x20 || addr - MBOX_BASE == 0x14 {
                let v = (val & mask(size)) as u32;
                self.mbx_last_write = v;
                self.mbx_addr = v;
                if flag("MBOXTAG") {
                    eprintln!("MBOXWR off=0x{:x} val=0x{:08x} ch={}", addr - MBOX_BASE, v, v & 0xf);
                }
                if (v & 0xf) == 8 {
                    self.mbox_process(v);
                }
            } else if addr - MBOX_BASE == 0x1c {
                // MAIL0_CNF (+0x1C): interrupt-enable latch (upstream
                // bcm2835_startup writes IHAVEDATAIRQEN=1 at probe,
                // shutdown writes 0). While set, a pending reply raises
                // bank-0 bit 1 (see mbox_pending0) — the driver's real
                // completion path. Other bits absorbed.
                self.mbx_cnf_irqen = (val & 1) != 0;
                if flag("MBOXTAG") {
                    eprintln!("MBOXCNF val=0x{:x} irqen={}", val & mask(size), self.mbx_cnf_irqen as u8);
                }
            }
            return Ok(());
        }
        if Self::is_ic(addr, size) {
            let off = addr - IC_BASE;
            let v = (val & mask(size)) as u32;
            if flag("MBOXTAG") && (off == 0x18 || off == 0x10 || off == 0x14 || off == 0x24 || off == 0x1c || off == 0x20 || off == 0x00) {
                eprintln!("ICWR off=0x{:x} val=0x{:08x}", off, v);
            }
            // M77 IC enable write log (ICTRACE-gated, zero-cost off):
            // proves exactly when each bank enable lands (the sdhost
            // IRQ enable timing decides whether early PIO data wins
            // or times out — execution-proven: en2-bit24 lands ~6.8B
            // while the first DATA timeouts fire ~6.7B).
            if flag("ICTRACE") && (off == 0x18 || off == 0x10 || off == 0x14 || off == 0x24 || off == 0x1c || off == 0x20) {
                eprintln!("ICENW n={} off=0x{:x} val=0x{:08x}", self.sdh_chunk_n, off, v);
            }
            match off {
                // Upstream layout (reg_enable[] = {0x18, 0x10, 0x14},
                // reg_disable[] = {0x24, 0x1C, 0x20}): bank-0 enable at
                // +0x18 / disable at +0x24 (the old code mapped +0x10 to
                // bank 1 and never served bank 0 — the mailbox enable
                // vanished into the void).
                0x18 => self.ic_en0 |= v,
                0x10 => self.ic_en1 |= v,
                0x14 => self.ic_en2 |= v,
                0x24 => self.ic_en0 &= !v,
                0x1c => self.ic_en1 &= !v,
                0x20 => self.ic_en2 &= !v,
                0x2c => {
                    if v != 0 {
                        self.set_birqret(true);
                    }
                }
                _ => {} // PENDING/BASIC absorb
            }
            return Ok(());
        }
        if flag("SDTRACE") && Self::is_sd(addr, size) {
            eprintln!("SDWR {:#x} sz={} val={:#x}", addr, size, val);
        }
        // M75 sdhost write path (linux_mode only; QEMU SDCMD/SDHSTS/
        // SDEDM/SDHCFG/SDVDD/SDHBLC arms verbatim). Precedes the SMP
        // arm like the read side (same address, linux-gated split).
        if self.linux_mode && Self::is_page(addr, size, SDHOST_BASE) {
            let off = addr - SDHOST_BASE;
            let v = (val & mask(size)) as u32;
            if flag("SDTRACE") {
                eprintln!("SDHWR off=0x{:x} val={:#x}", off, v);
            }
            match off {
                0x00 => {
                    self.sdh_cmd = v;
                    if (v & 0x8000) != 0 {
                        self.sdh_send_command();
                        self.sdh_cmd &= !0x8000; // NEW_FLAG self-clears
                    }
                }
                0x04 => self.sdh_cmdarg = v,
                0x20 => {
                    // HSTS WRITE = W1C (QEMU SDHSTS arm verbatim):
                    // the driver clears exactly the error bits it
                    // observed (its HSTS poll reads our served word,
                    // so the W1C mask matches what it saw). The M77
                    // stale-error clear at send_command entry is the
                    // backstop for errors the driver never sees (its
                    // poll reads the live-DATA_FLAG word, which hides
                    // stored error bits); this W1C is the live path
                    // the dmat trace PROVES fires (line ~672:
                    // `SDHWR off=0x20 val=0xf8` right after the
                    // SDHSTS_ERR 0x40 tripwire at 6.657B).
                    self.sdh_status &= !v; // W1C (QEMU SDHSTS arm)
                }
                0x30 => self.sdh_vdd = v,
                0x34 => {
                    let mut w = v;
                    if (w & 0xf) == 0xf {
                        w &= !0xf; // power-down guard (QEMU SDEDM arm)
                    }
                    self.sdh_edm = w;
                }
                0x38 => {
                    self.sdh_cfg = v;
                    // M75g SDIO recompute (QEMU SDHCFG arm runs
                    // fifo_run verbatim): enabling DATA_IRPT_EN with
                    // DATA_FLAG already set must raise SDIO_IRPT
                    // immediately (the driver programs CFG=0x41a AFTER
                    // the data is already in the FIFO — proven: CFG
                    // 0x40a->0x41a at 8.5B with HSTS=0x101 stuck,
                    // pend=0 forever). Without this the IRQ never
                    // fires and every data CMD times out.
                    if ((self.sdh_cfg & (1 << 4)) != 0) && ((self.sdh_status & 0x01) != 0) {
                        self.sdh_status |= 0x100;
                    }
                }
                0x3c => self.sdh_hbct = v,
                0x40 => {
                    // PIOSTAT: a guest-driven single-word SDDATA write.
                    if flag("PI3_PIOSTAT") {
                        if self.pio_write_words == 0 { self.pio_write_first_n = self.sdh_chunk_n; }
                        self.pio_write_words += 1;
                        self.pio_write_last_n = self.sdh_chunk_n;
                    }
                    // M80 SDDATA WRITE TRACE (SDTRACE-gated): proves
                    // whether the DMA/PIO write path moved any bytes
                    // (the sector-0 CMD25 at 6.788B assembled woff=4096
                    // with ZERO SDDATA writes in the trace — the bytes
                    // came from the DMA path, not this arm).
                    if flag("SDTRACE") {
                        eprintln!("SDHWDAT v=0x{:08x} wact={} wsec={} woff={} datacnt={}",
                            v, self.sdh_write_active as u8, self.sdh_write_sec,
                            self.sdh_write_off, self.sdh_datacnt);
                    }
                    // M77 WRITE COMMIT (commit-on-push): when a write
                    // transfer is latched, every SDDATA word is card
                    // data — assemble it into the write buffer and
                    // consume datacnt (mirrors the read fill pacing).
                    // The CMD12 STOP arm commits whole sectors to
                    // sd_disk. When no write is latched (PIO reads
                    // never write SDDATA, stray pushes), keep the old
                    // FIFO behavior.
                    // M77 PIO-WRITE COMPLETE (execution-proven
                    // 2026-09-23): single-block PIO writes (the
                    // sector-0 superblock write: CMD16 blksz=4 +
                    // no-DMA PIO words, NO STOP — transfer_pio's
                    // PIO loop, not the DMA path) drain datacnt to 0
                    // right here with NO STOP to commit them. When
                    // the last byte lands (datacnt hits 0 AND the
                    // write was latched), commit whole sectors
                    // immediately (same whole-sector loop as the
                    // STOP arm) + set the DMA-write completion
                    // state (write_done + BLOCK beat — the driver's
                    // block_irq completes the write the same way).
                    // Multi-block DMA writes keep their STOP commit
                    // (their datacnt drains via the DMA path, not
                    // here — this arm only fires on PIO SDDATA
                    // writes, and the STOP arm re-commits
                    // idempotently if both fire).
                    // M77 PIO-MODE SPACE (execution-proven 2026-09-23,
                    // upstream transfer_pio parity): the PIO write
                    // loop computes space as 16 - fifo_count and
                    // spins while space < 8 — it NEVER writes SDDATA
                    // unless space is available. Our commit-on-push
                    // path DRAINS every pushed word into the write
                    // buffer immediately, so the FIFO stays empty and
                    // space always reads 16 — but the sector-0 CMD25
                    // trace PROVES zero SDDATA writes: the driver
                    // spun on space because our EDM count (fifo_len)
                    // was read at a moment the FIFO still held the
                    // DMA-residue words (the write latch resets the
                    // FIFO at CMD issue, but the driver's PIO loop
                    // reads EDM BEFORE the first SDDATA write of the
                    // transfer — residue from the previous transfer
                    // made space read < 8 and the loop spun until
                    // its 500ms timeout). The write-latch FIFO reset
                    // (see the latch arm) already handles this for
                    // DMA writes; PIO-mode CMD25 (no DMA chain, no
                    // DMRUN) needs the same: the latch reset above
                    // covers it (fifo_len=0 at CMD25 issue), so space
                    // reads 16 and the PIO loop proceeds.
                    if self.sdh_write_active && self.sdh_datacnt > 0 {
                        let mut w = v;
                        for _ in 0..4 {
                            if self.sdh_datacnt == 0 {
                                break;
                            }
                            if (self.sdh_write_off as usize) < self.sdh_write_buf.len() {
                                self.sdh_write_buf[self.sdh_write_off as usize] =
                                    (w & 0xff) as u8;
                            }
                            self.sdh_write_off += 1;
                            self.sdh_datacnt -= 1;
                            w >>= 8;
                        }
                        if self.sdh_datacnt == 0 {
                            self.sdh_write_active = false;
                            // Last byte of a PIO write: commit whole
                            // sectors now (no STOP will come).
                            let nsec = (self.sdh_write_off as usize) / 512;
                            for i in 0..nsec {
                                let mut sec =
                                    self.sd_read_sector(self.sdh_write_sec + i);
                                let base = i * 512;
                                let end =
                                    ((base + 512) as u32).min(self.sdh_write_off);
                                for j in (base as u32)..end {
                                    sec[(j - base as u32) as usize] =
                                        self.sdh_write_buf[(j) as usize];
                                }
                                self.sd_write_sector(self.sdh_write_sec + i, sec);
                            }
                            self.sdh_write_done = true;
                            if (self.sdh_cfg & (1 << 8)) != 0 {
                                self.sdh_status |= 0x200; // BLOCK_IRPT
                            }
                        }
                        let _ = self.sdh_write_off;
                        self.sdh_status |= 0x01; // DATA_FLAG
                        if (self.sdh_cfg & (1 << 4)) != 0 {
                            self.sdh_status |= 0x100; // SDIO_IRPT
                        }
                    } else {
                        self.sdh_fifo_push(v);
                    }
                }
                0x50 => {
                    self.sdh_hblc = v;
                    self.sdh_datacnt = self.sdh_hblc.wrapping_mul(self.sdh_hbct);
                }
                _ => {} // SDTOUT/SDCDIV/reserved absorb
            }
            return Ok(());
        }
        if Self::is_sd(addr, size) {
            let off = addr - SD_BASE;
            let v = (val & mask(size)) as u32;
            match off {
                0x00 => self.sd_arg = v,
                0x04 => {
                    self.sd_cmd = v;
                    self.sd_exec(v & 0x3f, self.sd_arg);
                }
                0x30 => self.sd_irpt &= !v, // W1C
                0x54 => self.sd_done = v != 0, // DONE host extension park flag
                0x100..=0x2ff => {
                    // Stage PIO bytes for CMD24.
                    for i in 0..size {
                        self.sd_stage[(off as usize) - 0x100 + i as usize] =
                            ((val >> (8 * i)) & 0xff) as u8;
                    }
                }
                _ => {} // RESP/DONE absorb
            }
            return Ok(());
        }
        if Self::is_i2c(addr, size) {
            // C writes: CLEAR edge resets, ST rising edge runs the
            // transfer (mirrors i2c.js syncIn; synchronous here is
            // equivalent — the guest only observes published S/CS).
            // Other cells merge into the window backing.
            let off = addr - I2C_BASE;
            if off == 0x00 {
                let v = (val & mask(size)) as u32;
                if v & (1 << 4) != 0 {
                    self.i2c_sdone = false;
                    self.i2c_resp = [0; 4];
                }
                let start = (v & (1 << 7)) != 0 && (self.i2c_c & (1 << 7)) == 0;
                self.i2c_c = v & ((1 << 15) | (1 << 0) | (1 << 7));
                if start {
                    self.i2c_start();
                }
            } else {
                let idx = (off / 4) as usize;
                if idx < self.i2c_back.len() {
                    let base = ((off) % 4) as u32;
                    let mut cell = self.i2c_back[idx];
                    for i in 0..size {
                        let sh = 8 * (base + i as u32);
                        if sh < 32 {
                            cell &= !(0xff << sh);
                            cell |= (((val >> (8 * i)) & 0xff) as u32) << sh;
                        }
                    }
                    self.i2c_back[idx] = cell;
                }
            }
            return Ok(());
        }
        if Self::is_spi(addr, size) {
            // CS writes: CLEAR edge resets the session, TA rising edge
            // runs the transfer (mirrors spi.js hooks, synchronous here).
            // FIFO writes push TX bytes (response extends in lockstep).
            let off = addr - SPI_BASE;
            if off == 0x00 {
                let v = (val & mask(size)) as u32;
                self.spi_cs_dirty = Some(v);
                if v & (0b11 << 4) != 0 {
                    self.spi_tx.clear();
                    self.spi_rx.clear();
                    self.spi_cmd = 0;
                    self.spi_sdone = false;
                }
                let ta = (v & (1 << 7)) != 0;
                if ta && !self.spi_ta {
                    self.spi_ta = true;
                    if !self.spi_tx.is_empty() {
                        self.spi_sdone = true;
                        // Stage the response into the FIFO backing NOW
                        // (synchronously with sDone — the guest observes
                        // DONE live mid-chunk, so deferred sync_out staging
                        // would serve a stale window; cf. the I2C model
                        // which stages at transfer time).
                        for i in 0..4 {
                            self.spi_fifo[i] = *self.spi_rx.get(i).unwrap_or(&0);
                        }
                    }
                }
                if !ta {
                    self.spi_ta = false;
                }
            } else if off == 0x04 {
                self.spi_push_tx(size, val);
            } else if off == 0x54 {
                self.spi_done = val != 0; // DONE host extension park flag
            }
            return Ok(());
        }
        if Self::is_miniuart(addr, size) {
            // Window backing with RMW (the facade window is RAM). MU_IO
            // (+0x40) TX bytes tap the console with the "[u1] " line tag
            // (uart1Emit rule); the pulse-clear happens in sync_out.
            let idx = ((addr - UART1_BASE) / 4) as usize;
            if idx < self.uart1_back.len() {
                let mut cell = self.uart1_back[idx];
                // Merge the written bytes (little-endian partial writes).
                let base = ((addr - UART1_BASE) % 4) as u32;
                for i in 0..size {
                    let sh = 8 * (base + i as u32);
                    if sh < 32 {
                        cell &= !(0xff << sh);
                        cell |= (((val >> (8 * i)) & 0xff) as u32) << sh;
                    }
                }
                self.uart1_back[idx] = cell;
                if addr - UART1_BASE == 0x40 {
                    let b = (cell & 0xff) as u8;
                    if b != 0 {
                        self.uart1_tx(b);
                    }
                }
            }
            return Ok(());
        }
        // M30 windows: RNG CTRL latch (DATA is the fixed temp read);
        // CLK/I2S/I2C0 absorb; AUX UART2-5 window backing + ENABLES
        // latch (mirrors uart25.js syncIn: sticky on any nonzero write);
        // USB park (periphs writes +0xFF0, debug writes +0x54 — either
        // parks the guest, like the facade's USB_DONE).
        if Self::is_rng(addr, size) {
            if addr - RNG_BASE == 0x00 {
                self.rng_ctrl = (val & mask(size)) as u32;
                // RBGEN (bit 0) starts the generator -> FIFO fills.
                if (self.rng_ctrl & 1) != 0 {
                    self.rng_avail = 4;
                } else {
                    self.rng_avail = 0;
                }
            }
            return Ok(());
        }
        if Self::is_page(addr, size, THERMAL_BASE) {
            if addr - THERMAL_BASE == 0x00 {
                self.therm_ctl = (val & mask(size)) as u32;
            }
            return Ok(());
        }
        if Self::is_clk(addr, size) || Self::is_i2s(addr, size) || Self::is_i2c0(addr, size) {
            return Ok(());
        }
        if Self::is_uart25(addr, size) {
            let bases = [UART2_BASE, UART3_BASE, UART4_BASE, UART5_BASE];
            let mut k = 0usize;
            for (i, b) in bases.iter().enumerate() {
                if addr >= *b {
                    k = i;
                }
            }
            let off = addr - bases[k];
            let idx = (off / 4) as usize;
            if let Some(cell) = self.uart25_back[k].get_mut(idx) {
                let base = (off % 4) as u32;
                for i in 0..size {
                    let sh = 8 * (base + i as u32);
                    if sh < 32 {
                        *cell &= !(0xff << sh);
                        *cell |= (((val >> (8 * i)) & 0xff) as u32) << sh;
                    }
                }
                if off == 0x04 && *cell != 0 {
                    self.uart25_enabled[k] = true;
                }
            }
            return Ok(());
        }
        if Self::is_usb(addr, size) {
            // M67 DWC2 write path (QEMU hcd-dwc2.c glbreg/hreg0/hreg1
            // write arms + facade usb.js syncIn edges):
            // - USB_DONE park compat: periphs writes +0xFF0, debug
            //   writes +0x54 (either parks those guests — KEPT so their
            //   goldens never move; the real DWC2 regs at those offsets
            //   are GLPMCFG/HCCHAR0 and neither guest enables the core).
            // - GOTGCTL: read-only bits (BSESVLD|ASESVLD|CONID_B|
            //   HSTNEGSCS|SESREQSCS) preserved; SESREQ rising ->
            //   SESREQSCS + GOTGINT SES_REQ_SUC + OTGINT; HNPREQ rising
            //   -> HSTNEGSCS + GOTGINT HST_NEG_DET + OTGINT.
            // - GINTSTS: W1C (QEMU arm verbatim: val|=~old, val=~val,
            //   then re-set read-only bits) + irq recompute.
            // - GINTMSK/GAHBCFG: latch (+ GBL_INTR_EN edge wakes sync).
            // - GRSTCTL: AHBIDLE forced; CSFTRST/HSFTRST self-clear +
            //   restore reset GINTSTS/GOTGCTL; RXFFLSH/TXFFLSH clear
            //   their status bits.
            // - HPRT0: read-only bits preserved (SPD/LNSTS/OVRCURRACT/
            //   CONNSTS), SUSP/RES preserved, ENA never set directly;
            //   PRTRST falling with device attached -> ENA|ENACHG +
            //   PRTINT; W1C bits (OVRCURRCHG|ENACHG|ENA|CONNDET);
            //   PPWR set -> CONNSTS|CONNDET + PRTINT (LAN7800 attach).
            // - HCCHAR: CHDIS rising -> clear CHENA + HCINT.CHHLTD;
            //   CHENA rising -> usb_xfer (sync completion) + irq walk.
            // - HCINT: W1C; HCINTMSK: mask latch (RESERVED14_31 kept 0).
            // - HCTSIZ/HCDMA/HCSPLT/HCDMAB: latch.
            // - GOTGINT/GUID/GHWCFG*/GRXFSIZ/GNPTXFSIZ*/FIFO regs:
            //   plain latches (ID/config are guest-programmable sizes).
            let off = addr - USB_BASE;
            if (off == 0xff0 || off == 0x54) && val != 0 {
                self.usb_done = true;
            }
            if flag("USBTRACE") && (off < 0x70 || off == 0x100 || (0x400..0x444).contains(&off) || (0x500..0x600).contains(&off)) {
                eprintln!("USBWR off=0x{:x} val=0x{:x}", off, val & mask(size));
            }
            let v = (val & mask(size)) as u32;
            if off < 0x70 && off % 4 == 0 {
                let idx = (off / 4) as usize;
                let old = self.usb_glb[idx];
                match off {
                    0x00 => {
                        // GOTGCTL (QEMU: RO bits preserved both ways).
                        const RO: u32 = (0x1f << 22) | (1 << 20) | (1 << 19) | (1 << 18) | (1 << 17) | (1 << 16) | (1 << 8) | (1 << 0);
                        let mut w = (v & !RO) | (old & RO);
                        // SESREQ rising -> session success.
                        if ((w & (1 << 1)) != 0) && ((old & (1 << 1)) == 0) {
                            w |= 1 << 0; // SESREQSCS
                            self.usb_glb[0x04 / 4] |= 1 << 8; // SES_REQ_SUC
                            self.usb_raise_gint(1 << 2); // OTGINT
                            self.usb_sync_otgint();
                        } else if ((w & (1 << 1)) == 0) && ((old & (1 << 1)) != 0) {
                            w &= !(1 << 0);
                        }
                        // HNPREQ rising -> host negotiation detected.
                        if ((w & (1 << 9)) != 0) && ((old & (1 << 9)) == 0) {
                            w |= 1 << 8; // HSTNEGSCS
                            self.usb_glb[0x04 / 4] |= 1 << 17; // HST_NEG_DET
                            self.usb_raise_gint(1 << 2);
                            self.usb_sync_otgint();
                        } else if ((w & (1 << 9)) == 0) && ((old & (1 << 9)) != 0) {
                            w &= !(1 << 8);
                        }
                        self.usb_glb[idx] = w;
                    }
                    0x04 => {
                        // GOTGINT: W1C (facade parity: guest writes 1
                        // to clear; OTGINT drops when empty).
                        self.usb_glb[idx] &= !v;
                        self.usb_sync_otgint();
                    }
                    0x10 => {
                        // GRSTCTL: AHBIDLE forced, DMAREQ cleared,
                        // self-clearing bits latched-then-cleared.
                        let mut w = v | (1 << 31);
                        w &= !(1 << 30);
                        if (w & 1) != 0 || ((w >> 1) & 1) != 0 {
                            // CSFTRST/HSFTRST: QEMU reset_enter for
                            // the sticky core words (guest FIFO/HCFG
                            // programs survive, like QEMU's mmio
                            // arrays — only the protocol words reset).
                            self.usb_glb[0x00 / 4] = 0x000c0000 | (1 << 19) | (1 << 18) | (1 << 16);
                            self.usb_glb[0x04 / 4] = 0;
                            self.usb_glb[0x14 / 4] = (1 << 28) | (1 << 26) | (1 << 5) | (1 << 0);
                            self.usb_glb[0x18 / 4] = 0;
                            w &= !((1 << 1) | 1);
                        }
                        if ((w >> 4) & 1) != 0 {
                            self.usb_lower_gint(1 << 4); // RXFFLSH clears RXFLVL
                            w &= !(1 << 4);
                        }
                        if ((w >> 5) & 1) != 0 {
                            self.usb_raise_gint((1 << 5) | (1 << 26)); // TXFFLSH -> FIFOs empty
                            w &= !(1 << 5);
                        }
                        self.usb_glb[idx] = w;
                    }
                    0x14 => {
                        // GINTSTS: W1C (QEMU arm: val|=~old, val=~val,
                        // then RO bits re-set — net effect: written-1
                        // bits clear except read-only ones).
                        const RO: u32 = (1 << 26) | (1 << 25) | (1 << 24) | (1 << 19) | (1 << 18) | (1 << 7) | (1 << 6) | (1 << 5) | (1 << 4) | (1 << 2) | (1 << 0);
                        let mut cur = old;
                        cur &= !((v & !RO) & cur);
                        self.usb_glb[idx] = cur;
                        self.usb_sync_otgint();
                    }
                    _ => {
                        self.usb_glb[idx] = v;
                    }
                }
            } else if (0x400..0x444).contains(&off) && off % 4 == 0 {
                let idx = ((off - 0x400) / 4) as usize;
                match off {
                    0x440 => {
                        // HPRT0 (QEMU hreg0 arm verbatim, minus the
                        // usb_port_reset call — the LAN7800 is always
                        // attached, so PRTRST falling enables directly).
                        let old = self.usb_hreg0[idx];
                        let mut w = v;
                        w |= old & ((0x3 << 17) | (0x3 << 10) | (1 << 4) | (1 << 0));
                        w |= old & ((1 << 7) | (1 << 6));
                        if ((old & (1 << 2)) == 0) && ((w & (1 << 2)) != 0) {
                            w &= !(1 << 2);
                        }
                        let tmask = (1 << 5) | (1 << 3) | (1 << 2) | (1 << 1);
                        let tval = (!((w & tmask) | !((old & tmask) | !tmask))) & tmask;
                        w = (w & !tmask) | tval;
                        if ((w & (1 << 8)) == 0) && ((old & (1 << 8)) != 0) {
                            // PRTRST falling: port reset done -> ENA.
                            w |= (1 << 2) | (1 << 3); // ENA|ENACHG
                        }
                        if (w & ((1 << 5) | (1 << 3) | (1 << 1))) != 0 {
                            self.usb_raise_gint(1 << 24); // PRTINT
                        } else {
                            self.usb_lower_gint(1 << 24);
                        }
                        // PPWR set -> LAN7800 attach (CONNSTS|CONNDET).
                        if ((w & (1 << 12)) != 0) && !self.usb_hprt_conn {
                            self.usb_hprt_conn = true;
                            w |= (1 << 1) | (1 << 0);
                            self.usb_raise_gint(1 << 24);
                        }
                        self.usb_hreg0[idx] = w;
                    }
                    0x408 | 0x410 | 0x414 => {} // HFNUM/HPTXSTS/HAINT: read-only
                    _ => {
                        if off == 0x418 {
                            self.usb_hreg0[idx] = v & 0xffff; // HAINTMSK: 16 bits
                        } else {
                            self.usb_hreg0[idx] = v;
                        }
                    }
                }
            } else if (0x500..0x600).contains(&off) && off % 4 == 0 {
                let ch = ((off - 0x500) / 0x20) as usize;
                let reg = (((off - 0x500) % 0x20) / 4) as usize;
                if ch < 8 && reg < 8 {
                    match reg {
                        0 => {
                            // HCCHAR (QEMU hreg1 arm verbatim): CHDIS
                            // rising -> clear CHENA + CHHLTD; CHENA
                            // rising -> enable + usb_xfer.
                            let old = self.usb_hch[ch][0];
                            let mut w = v;
                            if ((w & (1 << 30)) != 0) && ((old & (1 << 30)) == 0) {
                                w &= !((1 << 31) | (1 << 30));
                                self.usb_hch[ch][2] |= 1 << 1; // CHHLTD
                                self.usb_hch[ch][0] = w;
                                // Re-walk the host IRQ (QEMU
                                // dwc2_update_hc_irq after disflg).
                                let masked = self.usb_hch[ch][2] & self.usb_hch[ch][3] & !(0x3ffff << 14);
                                if masked != 0 {
                                    self.usb_hreg0[(0x414 - 0x400) / 4] |= 1 << ch;
                                    let haint = self.usb_hreg0[(0x414 - 0x400) / 4];
                                    let haintmsk = self.usb_hreg0[(0x418 - 0x400) / 4] & 0xffff;
                                    if (haint & haintmsk) != 0 {
                                        self.usb_raise_gint(1 << 25);
                                    }
                                }
                            } else {
                                w |= old & (1 << 30);
                                if ((w & (1 << 31)) != 0) && ((old & (1 << 31)) == 0) {
                                    w &= !(1 << 30);
                                    self.usb_hch[ch][0] = w;
                                    self.usb_xfer(ch);
                                } else {
                                    w |= old & (1 << 31);
                                    self.usb_hch[ch][0] = w;
                                }
                            }
                        }
                        2 => {
                            // HCINT: W1C + reserved-bits mask (QEMU).
                            let old = self.usb_hch[ch][2];
                            let mut cur = old;
                            cur &= !((v & !(0x3ffff << 14)) & cur);
                            self.usb_hch[ch][2] = cur;
                        }
                        3 => {
                            // HCINTMSK: reserved bits stay 0 (QEMU).
                            self.usb_hch[ch][3] = v & !(0x3ffff << 14);
                        }
                        6 => {} // HCDMAB: read-only (QEMU logs + ignores)
                        _ => {
                            self.usb_hch[ch][reg] = v;
                        }
                    }
                }
            }
            return Ok(());
        }
        // DMA ch0 + ENABLE page: window backing with RMW (the facade
        // windows are RAM). No immediate action — the edge logic runs
        // in sync_in, mirroring the facade. M76: covers all 16
        // channels (0x100 stride) + ENABLE page; DMATRACE logs CS
        // (off%0x100==0), CONBLK_AD (+0x04) and ENABLE writes.
        if Self::is_dma(addr, size) {
            let base = if addr >= DMA_ENABLE_PAGE {
                DMA_ENABLE_PAGE
            } else {
                DMA_BASE
            };
            for i in 0..size {
                let o = addr - base + i;
                let idx = (o / 4) as usize;
                let sh = 8 * (o % 4);
                let b = ((val >> (8 * i)) & 0xff) as u32;
                if addr >= DMA_ENABLE_PAGE {
                    if let Some(cell) = self.dma_en_back.get_mut(idx) {
                        *cell = (*cell & !(0xff << sh)) | (b << sh);
                    }
                } else if let Some(cell) = self.dma_back.get_mut(idx) {
                    *cell = (*cell & !(0xff << sh)) | (b << sh);
                }
            }
            if self.dma_trace
                && flag("DMATRACE")
                && (addr - base) % 0x100 <= 0x04 + size
                && addr < DMA_ENABLE_PAGE
            {
                let off = addr - base;
                eprintln!("DMAWR ch={} off=0x{:x} val=0x{:x}", off / 0x100, off % 0x100, val & mask(size));
            }
            if self.dma_trace
                && flag("DMATRACE")
                && addr >= DMA_ENABLE_PAGE
                && addr - DMA_ENABLE_PAGE < 0x60
            {
                eprintln!("DMAEN off=0x{:x} val=0x{:x}", addr - DMA_ENABLE_PAGE, val & mask(size));
            }
            // M76s ACK write-event: guest CS write with INT bit
            // acks this channel (the publish's INT must not).
            if addr < DMA_ENABLE_PAGE {
                let off = addr - base;
                if off % 0x100 == 0 && (val & 4) != 0 {
                    let ch = (off / 0x100) as usize;
                    if ch < 16 {
                        self.dma_ack_ch[ch] = true;
                    }
                }
            }
            // M76: the real per-channel ENABLE register lives at
            // DMA_BASE+0xFF0 (not the facade page) — log it too.
            if self.dma_trace
                && flag("DMATRACE")
                && addr < DMA_ENABLE_PAGE
                && addr - base >= 0xFF0
                && addr - base < 0x1000
            {
                eprintln!("DMAENR val=0x{:x}", val & mask(size));
            }
            return Ok(());
        }
        // PWM (mirrors pwm.js): window backing (CTL/STA published at
        // sync_out); DAT1 pushes while USEF1 latched, FIFO pushes;
        // depth capped at 256 like the facade.
        if Self::is_pwm(addr, size) {
            let off = addr - PWM_BASE;
            let idx = (off / 4) as usize;
            if idx < self.pwm_back.len() {
                let base = (off % 4) as u32;
                let mut cell = self.pwm_back[idx];
                for i in 0..size {
                    let sh = 8 * (base + i as u32);
                    if sh < 32 {
                        cell &= !(0xff << sh);
                        cell |= (((val >> (8 * i)) & 0xff) as u32) << sh;
                    }
                }
                self.pwm_back[idx] = cell;
                if off == 0x14 {
                    // DAT1: push while USEF1 latched.
                    if (self.pwm_ctl & (1 << 5)) != 0 && self.pwm_fifo.len() < 256 {
                        self.pwm_fifo.push(cell);
                    }
                } else if off == 0x20 && self.pwm_fifo.len() < 256 {
                    self.pwm_fifo.push(cell);
                }
            }
            return Ok(());
        }
        // MMU_CTL compat: writing root|1 (or root|0) programs the real
        // regime; cells echo for the status poll + DONE park.
        if Self::is_mmuctl(addr, size) {
            let off = addr - MMU_CTL;
            let v = (val & mask(size)) as u32;
            if off == 0x00 {
                self.mmu_ctl_cell = v;
                if v & 1 != 0 {
                    self.set_bttbr0((v & !0xfff) as u64);
                    self.set_btcr(16); // T0SZ=16: 48-bit VA, 4K granule
                    self.set_bmair(0xff);
                    self.set_bsctlr(self.bsctlr() | 1);
                    self.set_bloose(true);
                } else {
                    self.set_bsctlr(self.bsctlr() & !1);
                    self.set_bloose(false);
                }
                // M73 TLB: regime change bumps the generation.
                self.set_bgen(self.bgen().wrapping_add(1));
            } else if off == 0x04 {
                self.mmu_done_cell = v;
            }
            return Ok(());
        }
        // SMP spin-table window: plain byte backing. M75: linux-gated
        // like the read side (sdhost owns this page in linux_mode;
        // its write arm precedes this one — see above).
        if !self.linux_mode && Self::is_smp(addr, size) {
            for i in 0..size {
                let o = addr - SMP_BASE + i;
                if (o as usize) < self.smp_mem.len() {
                    self.smp_mem[o as usize] = ((val >> (8 * i)) & 0xff) as u8;
                }
            }
            return Ok(());
        }
        if Self::is_page(addr, size, MBOX_PAGE) || Self::is_page(addr, size, LOCAL_BASE) {
            // GPU_ROUTING latch (LOCAL+0x0C): gates CORE_IRQ_SRC bit 8
            // (see the read arm). S2/S3 real stride: TIMER_INT_CONTROL at
            // +0x40+4n, MAILBOX_INT_CONTROL at +0x50+4n, mailboxes SET at
            // +0x80+16n+4m (OR) and CLR at +0xC0+16n+4m (W1C). Core 0 /
            // ncores==1 writes exactly the old scalar cells.
            if Self::is_page(addr, size, LOCAL_BASE) {
                let off = addr - LOCAL_BASE;
                let v = (val & mask(size)) as u32;
                if flag("PI3_IPITRACE") && self.ncores > 1 && off >= 0x40 && off < 0x100 {
                    eprintln!("IPIWR off=0x{:x} v=0x{:x} n={} pc=0x{:x}", off, v, self.exc_n, self.cpu_pc);
                }
                if off == 0x0c {
                    self.local_gpu_routing = v;
                } else if off >= 0x40 && off < 0x50 && (off - 0x40) % 4 == 0 {
                    let c = ((off - 0x40) / 4) as usize;
                    if c == self.pe() { self.set_bltimer(v); }
                    else { self.local_timer_ctl_bank[c] = v; }
                } else if off >= 0x50 && off < 0x60 && (off - 0x50) % 4 == 0 {
                    let c = ((off - 0x50) / 4) as usize;
                    if c == self.pe() { self.set_blmbox(v); }
                    else { self.local_mbox_ctl_bank[c] = v; }
                    if flag("PI3_IPITRACE") && self.ncores > 1 {
                        eprintln!("IPIGATE c={} v=0x{:x} n={} pc=0x{:x}", c, v, self.exc_n, self.cpu_pc);
                    }
                } else if self.ncores > 1 && off >= 0x80 && off < 0xc0 && (off - 0x80) % 4 == 0 {
                    // MAILBOXn_SET<m>: OR the written bits in (a 0 write
                    // is a no-op — real hardware ignores zero bits).
                    // Bounds cover all four cores (see the read arm).
                    let c = ((off - 0x80) / 16) as usize;
                    let m = ((off - 0x80) % 16 / 4) as usize;
                    self.local_mailbox_bank[c][m] |= v;
                    if flag("PI3_IPITRACE") {
                        eprintln!("IPISET c={} m={} v=0x{:x} n={} pc=0x{:x}", c, m, v, self.exc_n, self.cpu_pc);
                    }
                } else if self.ncores > 1 && off >= 0xc0 && off < 0x100 && (off - 0xc0) % 4 == 0 {
                    // MAILBOXn_CLR<m>: read-and-W1C (write 1 clears).
                    let c = ((off - 0xc0) / 16) as usize;
                    let m = ((off - 0xc0) % 16 / 4) as usize;
                    self.local_mailbox_bank[c][m] &= !v;
                    if flag("PI3_IPITRACE") {
                        eprintln!("IPICLR c={} m={} v=0x{:x} n={} pc=0x{:x}", c, m, v, self.exc_n, self.cpu_pc);
                    }
                }
            }
            return Ok(()); // unmodeled cells absorb writes, like the facade
        }
        // M74d peripheral umbrella WRITE (LAST check before the
        // fault): absorb. Same placement rule as the read side —
        // after every modeled window, only gaps land here.
        if Self::is_periph(addr, size) {
            if flag("PERIPHTRACE") {
                eprintln!("PERIPHWR {:#x} sz={} val={:#x}", addr, size, val & mask(size));
            }
            return Ok(());
        }
        Err(Fault::UnmappedData(addr))
    }

    fn tmr_cell(&self, off: u64) -> u32 {
        let a = off as usize;
        u32::from_le_bytes([self.tmr_mem[a], self.tmr_mem[a + 1], self.tmr_mem[a + 2], self.tmr_mem[a + 3]])
    }

    fn tmr_set_cell(&mut self, off: u64, v: u32) {
        let a = off as usize;
        for (i, b) in v.to_le_bytes().iter().enumerate() {
            self.tmr_mem[a + i] = *b;
        }
    }

    /// Pre-chunk sync (mirrors the facade syncTimerOut): evaluate matches
    /// at the current visible CLO, publish CS.
    pub fn sync_out(&mut self) {
        let us = (self.vt_us & 0xffff_ffff) as u32;
        for i in 0..4 {
            let c = self.tmr_compares[i];
            if !self.tmr_crossed[i] && c != 0 && (us.wrapping_sub(c) & 0x8000_0000) == 0 {
                self.tmr_crossed[i] = true;
                self.tmr_pending |= 1 << i;
            }
        }
        self.tmr_set_cell(0x00, self.tmr_pending);
        self.tmr_last_cs = self.tmr_pending;
        // GPIO edge detect on host-input transitions (facade syncOut
        // order): edges set EDS iff covered by an enable; level enables
        // force while held. Bank 0 only (the host drives one button bit).
        let host = self.gpio_in;
        let prev = self.gpio_prev_in;
        if host != prev {
            let rise = host & !prev;
            let fall = prev & !host;
            self.gpio_eds |= (rise | fall) & self.gpio_en_union(0);
            self.gpio_prev_in = host;
        }
        let hen = self.gpio_en[6];
        let len = self.gpio_en[9];
        if (hen | len) != 0 {
            let lev = (self.gpio_out & !host) | host;
            self.gpio_eds |= (lev & hen) | (!lev & len);
        }
        // Mini-UART publish (mirrors uart1.js syncOut): ENABLES echo,
        // LSR TX-empty|idle once enabled, and the IO pulse-clear (the
        // guest's putc1 waits for the slot to clear).
        self.uart1_back[1] = if self.uart1_enabled { 1 } else { 0 };
        self.uart1_back[0x54 / 4] = if self.uart1_enabled {
            (1 << 5) | (1 << 6)
        } else {
            0
        };
        self.uart1_back[0x40 / 4] = 0;
        // I2C/SPI status publish (mirrors i2c.js/spi.js syncOut): the
        // guest only observes slice-boundary snapshots — never live
        // state (a mid-chunk DONE would let polls exit a chunk early
        // and shift all downstream timing by a constant phase).
        self.i2c_pub_c = (self.i2c_c & ((1 << 15) | 1)) | (if self.i2c_sdone { 1 << 7 } else { 0 });
        self.i2c_pub_s = if self.i2c_sdone { 1 << 7 } else { 0 };
        // M67 DWC2 SOF tick (facade syncOut parity): HFNUM advances a
        // frame per chunk while the core is touched/enabled; SOF bit
        // pulses every 8th tick. GINTSTS served live at read time, so
        // no cell publish is needed — only the counter moves here.
        self.usb_frame = self.usb_frame.wrapping_add(1) & 0x3fff;
        self.usb_sof_ticks = self.usb_sof_ticks.wrapping_add(1);
        if (self.usb_sof_ticks & 7) == 0 {
            self.usb_raise_gint(1 << 3); // SOF
        }
        {
            let mut cs = 0u32;
            if self.spi_ta {
                cs |= 1 << 7;
            }
            cs |= 1 << 18;
            if !self.spi_rx.is_empty() {
                cs |= 1 << 17;
            }
            if self.spi_sdone {
                cs |= 1 << 16;
            }
            self.spi_pub_cs = cs;
        }
        self.spi_cs_dirty = None;
        // Mailbox publish (mirrors syncMailboxOut): reply visible iff
        // a request was processed (idle STATUS bit31 FULL set, like the
        // old facade — the fb/shell guests poll bit31 at +0x04 and the
        // debug guest pins +0x18 idle 0 via the separate always-clear
        // read cell; do NOT fold the bits here).
        if self.mbx_pending {
            self.mbx_pub_status = 0;
            self.mbx_pub_read = self.mbx_addr;
        } else {
            self.mbx_pub_status = 0x80000000;
            self.mbx_pub_read = 0;
        }
        // PWM publish (mirrors pwm.js syncOut): STA from FIFO depth,
        // CTL canonical latch value.
        {
            let mut sta = 0u32;
            if self.pwm_fifo.len() >= 256 {
                sta |= 1 << 0;
            }
            if self.pwm_fifo.is_empty() {
                sta |= 1 << 1;
            }
            if self.pwm_back.len() > 1 {
                self.pwm_back[1] = sta;
            }
            if !self.pwm_back.is_empty() {
                self.pwm_back[0] = self.pwm_ctl;
            }
        }
        // DMA publish (mirrors syncDmaOut): CS shows END|INT only.
        // M76: publish per channel (each channel's CS at ch*64:
        // BCM2835 DMA channels are 0x100 bytes apart, 16 channels
        // in the 0x1000 range; ch0 keeps the legacy dma_back[0]
        // cell (the dma guest + dma_pending1 read it). last_cs_ch
        // tracks the published word per channel for the
        // ACTIVE-rising edge. M76c: END|INT per channel (a shared
        // publish set INT on idle channels too, and the dmaengine
        // callback checks the INT bit to claim its IRQ).
        for ch in 0..16usize {
            let mut dcs = 0u32;
            if self.dma_end_ch[ch] {
                dcs |= 2;
            }
            if self.dma_int_ch[ch] {
                dcs |= 4;
            }
            self.dma_back[ch * 64] = dcs;
            self.dma_last_cs_ch[ch] = dcs;
        }
        // Shared ORs for legacy readers (dma guest checks dma_back[0]
        // bits; dma_pending1 now reads dma_int_ch directly).
        let mut dcs = 0u32;
        if self.dma_end {
            dcs |= 2;
        }
        if self.dma_int {
            dcs |= 4;
        }
        self.dma_last_cs = dcs;
    }

    /// Post-chunk sync (mirrors syncTimerIn): pull compares (resetting a
    /// crossed latch on change), absorb a guest CS write as a keep-mask,
    /// then advance virtual time past this chunk (frozen at 0 unless
    /// vt_ips is set — legacy zero-clock for timer-less guests).
    pub fn sync_in(&mut self, chunk_insns: u64) {
        for i in 0..4 {
            let c = self.tmr_cell(0x0c + 4 * i as u64);
            if c != self.tmr_compares[i] {
                self.tmr_crossed[i] = false;
            }
            self.tmr_compares[i] = c;
        }
        let cs = self.tmr_cell(0x00);
        if cs != self.tmr_last_cs {
            self.tmr_pending &= cs & 0xf;
        }
        // Mini-UART enable latch (mirrors uart1.js syncIn: sticky on any
        // nonzero ENABLES write; the publish happens in sync_out).
        if self.uart1_back[1] != 0 {
            self.uart1_enabled = true;
        }
        // PWM latch + drain (mirrors pwm.js syncIn): CTL levels latch on
        // change (CLRF1 edge clears the FIFO), then 64 samples drain.
        {
            let v = self.pwm_back[0];
            if v != self.pwm_last_ctl {
                self.pwm_last_ctl = v;
                self.pwm_ctl = v & ((1 << 0) | (1 << 1) | (1 << 5) | (1 << 7));
                if v & (1 << 6) != 0 {
                    self.pwm_fifo.clear();
                }
            }
            let take = core::cmp::min(self.pwm_fifo.len(), 64);
            self.pwm_ring.extend(self.pwm_fifo.drain(..take));
            self.pwm_drained += take as u64;
        }
        // DMA edge logic (mirrors main.js syncDmaIn, reading the window
        // backing like readU32: ABORT clears; ACTIVE rising (vs last
        // published) with a chain + enabled runs it now; a guest-cleared
        // INT unlatches (the same-slice ACTIVE write carries no INT bit,
        // so it can't wipe a fresh latch — only an explicit clear does).
        // ENABLE lives at +0x50 of the ENABLE page (index 20).
        // M76 ALL-CHANNEL (execution-proven need): the old code watched
        // ch0 only (dma_back[0/1], enable bit 0). The dmaengine
        // allocates ANY free channel (sdhost DTB asks by DREQ, not
        // channel number), so the driver's chain usually lands on a
        // nonzero channel and the transfer never ran ('timeout waiting
        // for hardware interrupt' on every CMD18, 8.8B). Loop all 16
        // channels (stride 0x100 bytes = 64 words; CS at base, CONBLK
        // at base+1). dma_end/dma_int stay shared OR-flags (the dma
        // guest uses ch0; dma_pending1 reads INT + enable bit 0 —
        // unchanged for ch0).
        // M76b NO-ENABLE-GATE (upstream-grounded): the bcm2835-dma
        // engine has NO per-channel enable gate on the data path —
        // start_desc writes CONBLK_AD + ACTIVE and the transfer runs;
        // the 0xFF0 ENABLE register only routes the channel's IRQ
        // (bcm2835-dma.c never writes ENABLE on the start path;
        // DMATRACE proves zero ENABLE writes across 8.8B while ch4
        // ACTIVE+CONBLK land). Gating on enable starved every
        // dmaengine chain (dma_chains=0). ACTIVE-rising + CONBLK is
        // the only start condition; the dma guest's facade-page
        // ENABLE write is absorbed (compat, no gate).
        // M76e NO-RERUN (execution-proven: chains=49900 storm): the
        // dmaengine callback acks with INT|ACTIVE rewritten. The
        // CONBLK-consume below (M76g) is what prevents restart (the
        // ack sees CONBLK==0 = exhausted chain, like real HW's NULL
        // ADDR — "will remain idle despite the ACTIVE flag"). The
        // ran_cb guard is REMOVED (it blocked legitimate same-CB
        // restarts: the driver reuses one CB address for every
        // transfer, so chains stuck at 5/9 with I/O errors on the
        // skipped partition reads).
        {
            for ch in 0..16usize {
                // BCM2835 DMA channel stride is 0x100 bytes (64
                // words): CS at base, CONBLK_AD at base+1.
                let base = ch * 64;
                let cs = self.dma_back[base];
                let conblk = self.dma_back[base + 1];
                let last = self.dma_last_cs_ch[ch];
                if cs & (1 << 31) != 0 {
                    // ABORT clears this channel's latches only
                    // (the old shared clear wiped a live sibling
                    // channel's INT — the driver aborts ch4
                    // between retries while ch0 idles).
                    self.dma_end_ch[ch] = false;
                    self.dma_int_ch[ch] = false;
                    self.dma_end = self.dma_end_ch.iter().any(|&b| b);
                    self.dma_int = self.dma_int_ch.iter().any(|&b| b);
                } else {
                    // M76g START = ACTIVE with INT clear (execution-
                    // proven: the dmaengine callback acks with
                    // INT|ACTIVE rewritten 600K times; treating
                    // level-ACTIVE as start re-ran or blocked
                    // forever). Real HW: writing 1 to INT
                    // acknowledges the IRQ (clears it); ACTIVE in
                    // the same write keeps the channel alive for
                    // cyclic/next, and an idle-exhausted channel
                    // stays idle. So: INT-set-in-WRITE = ack (clear
                    // the latch, never start); ACTIVE-with-INT-
                    // clear + programmed CONBLK = start. The dma
                    // guest writes ACTIVE-only to start and 0 to
                    // clear — both compatible (0 has INT clear but
                    // ACTIVE clear too, so no start).
                    // M76s ACK WRITE-EVENT (execution-proven: the
                    // publish writes INT into the backing CS to SHOW
                    // the guest, and the old level-check read our own
                    // publish as a guest ack — unlatching the INT in
                    // the very next sync_in, before any delivery edge
                    // ever saw it; 9 CMD18 chains, ZERO dma_p1
                    // deliveries across 8.8B). Only a guest CS write
                    // with INT set acks (write-event flag, set in the
                    // write arm; the publish never sets it).
                    if self.dma_ack_ch[ch] {
                        // Ack: clear this channel's INT latch.
                        self.dma_int_ch[ch] = false;
                        self.dma_int = self.dma_int_ch.iter().any(|&b| b);
                        self.dma_ack_ch[ch] = false;
                    }
                    if (cs & 1) != 0 && (cs & 4) == 0 && conblk != 0 {
                        if self.dma_trace && flag("DMATRACE") {
                            eprintln!("DMRUN ch={} cb=0x{:x}", ch, conblk);
                        }
                        if self.dma_trace && flag("DMATRACE") {
                            // M77 CB dump (DMATRACE-gated): proves the
                            // chain's TI/src/dst/len at run time (the
                            // CMD25 DMDST=0 needs the CB's own words,
                            // not the post-copy sample).
                            let cbpa = Self::bus_to_phys(conblk as u64) & !0x1f;
                            if self.in_ram(cbpa, 32) {
                                let a = cbpa as usize;
                                let rd = |o: usize| {
                                    u32::from_le_bytes([
                                        self.mem[a + o],
                                        self.mem[a + o + 1],
                                        self.mem[a + o + 2],
                                        self.mem[a + o + 3],
                                    ])
                                };
                                eprintln!(
                                    "DMCB ti=0x{:08x} src=0x{:08x} dst=0x{:08x} len=0x{:x} next=0x{:08x}",
                                    rd(0),
                                    rd(4),
                                    rd(8),
                                    rd(12) & 0xfffff,
                                    rd(20)
                                );
                            }
                        }
                        let inten = self.dma_run_chain(conblk as u64);
                        // M76i post-copy sample (DMATRACE-gated): first
                        // word at the CB dst AFTER the copy, so a
                        // routing bug (zeros) vs card-data bug shows.
                        // M88 FIFO-STATE dump (DMATRACE-gated): proves
                        // the FIFO/cursor state right after the chain
                        // ran (cb1's sec0x8-shape content must be
                        // explained by FIFO words, not cursor math).
                        if self.dma_trace && flag("DMATRACE") {
                            eprintln!("DMDST {:08x} magic={:04x}", self.dma_last_dst_sample, self.dma_last_dst_magic);
                            eprintln!("DMAFIFO len={} pos={} rsec=0x{:x} roff={} datacnt={} w0=0x{:08x} w1=0x{:08x}",
                                self.sdh_fifo_len, self.sdh_fifo_pos, self.sdh_read_sec, self.sdh_read_off,
                                self.sdh_datacnt, self.sdh_fifo[0], self.sdh_fifo[1]);
                        }
                        self.dma_end_ch[ch] = true;
                        self.dma_end = true;
                        if inten {
                            self.dma_int_ch[ch] = true;
                            self.dma_int = true;
                        }
                        // M76g CONBLK consume (upstream: ADDR
                        // advances to NEXT, 0 at chain end — the
                        // callback completes the cookie only when
                        // ADDR reads 0). Without this the callback
                        // sees a stale ADDR, never completes, and
                        // acks INT|ACTIVE forever (607748 acks,
                        // chains stuck at 1).
                        self.dma_back[base + 1] = 0;
                    }
                }
                // NOTE: last published below overwrites; kept per-ch.
                self.dma_last_cs_ch[ch] = self.dma_back[base];
            }
        }
        self.advance_virtual_time(chunk_insns);
        self.update_cntp_istatus();
    }

    /// S0 virtual-time split. `ncores == 1` (the only mode this stage
    /// runs) executes the EXACT M41 integer-exact sequence below: `vt_us`
    /// advances by `chunk_insns * 1e6 / vt_ips` with integer division and
    /// `cntpct` by the identical float replica the facade uses (same op
    /// order, so `floor()` agrees bit-for-bit). No floats near the integer
    /// counter and no partial tails — harness budgets stay slice-even.
    /// The counter is global; a later multicore stage decides how to split
    /// a chunk's budget between cores before calling this.
    #[inline]
    pub fn advance_virtual_time(&mut self, chunk_insns: u64) {
        if self.vt_ips == 0 {
            return;
        }
        self.vt_us += chunk_insns * 1_000_000 / self.vt_ips;
        self.vt_us_f += (chunk_insns as f64 / self.vt_ips as f64) * 1e6;
        self.cntpct = (self.vt_us_f * 19.2).floor() as u64;
    }

    #[inline]
    pub fn fetch(&mut self, pc: u64) -> Result<u32, Fault> {
        // M58 hot-path: MMU-off identity (goldens + kernel prologue).
        let pc = if (self.bsctlr() & 1) == 0 {
            pc
        } else {
            // Hot path: use the permission-carrying walker directly, so a
            // public-probe `save_view()` refresh is not paid per fetch.
            self.translate_ap(pc)?.0
        };
        if self.in_ram(pc, 4) {
            let a = pc as usize;
            return Ok(u32::from_le_bytes([
                self.mem[a],
                self.mem[a + 1],
                self.mem[a + 2],
                self.mem[a + 3],
            ]));
        }
        Err(Fault::UnmappedFetch(pc))
    }
}

fn mask(size: u64) -> u64 {
    match size {
        1 => 0xff,
        2 => 0xffff,
        4 => 0xffff_ffff,
        _ => u64::MAX,
    }
}

pub struct Cpu {
    pub x: [u64; 31],
    pub sp: u64,
    pub pc: u64,
    /// 128-bit NEON file (moves only — LDR/STR/STP/LDP Q; arithmetic
    /// still faults). Spills in exception-print paths need it.
    pub q: [u128; 32],
    /// VBAR_EL1 + DAIF.I: recorded from MSR, consulted by IRQ delivery
    /// (the `run` harness delivers host-assisted VBAR+0x280 entries).
    /// DAIF.I resets masked, like hardware.
    pub vbar_el1: u64,
    /// DAIF as a 4-bit field (bit3=D, bit2=A, bit1=I, bit0=F), reset
    /// masked like hardware. Guests only ever clear/set I (#2), so D/A/F
    /// stay set — visible in SPSR snapshots all diffs must match.
    pub daif: u8,
    /// ELR_EL1/SPSR_EL1 for real exception entry (lirq-style guests read
    /// them in the vector glue and eret back).
    pub elr_el1: u64,
    pub spsr_el1: u64,
    /// EL2 drop state for the M53 kernel track (rust-raspberrypi-OS
    /// 09_privilege_level shape): SPSR_EL2/ELR_EL2 latched by MSR,
    /// SP_EL1 latched by MSR, current EL (2 at reset, 1 after an
    /// EL2->EL1 eret). HCR/CNTHCTL/CNTVOFF MSRs are absorbed (no trap
    /// model yet). Encodings from assembler truth (see M53 AGENTS entry):
    /// CurrentEL MRS=0xD5384240, MPIDR_EL1 MRS=0xD53800A1,
    /// CNTFRQ_EL0 MRS=0xD53BE002, SPSR_EL2=0xD53C4003/0xD51C4004,
    /// ELR_EL2=0xD53C4025/0xD51C4026, SP_EL1=0xD51C4107/0xD53C4108,
    /// HCR_EL2=0xD51C1109, CNTHCTL=0xD53CE10A/0xD51CE10B,
    /// CNTVOFF=0xD51CE06C, eret=0xD69F03E0.
    pub spsr_el2: u64,
    pub elr_el2: u64,
    pub sp_el1: u64,
    /// M98 architectural EL + banked stacks: real hardware keeps
    /// EL0t/EL1h-selected stacks (SP_EL0 for EL0, SP_ELx for EL1) and
    /// routes exceptions by ORIGIN level (EL0→+0x400 EL0t vector /
    /// EL1→+0x200 EL1h vector). pi-cpu's single `sp` + stuck cur_el=1
    /// collapsed this: EL0 code ran on the kernel stack and EL1h
    /// handlers pushed pt_regs onto the user stack (7.2B "kernel
    /// stack overflow" at the init stack probe: FAR=...096, a user
    /// VA, faulting from EL1 code). cur_el tracks the CURRENT level
    /// (0 after an EL0t eret, 1 after any EL1 vector entry or EL1h
    /// eret); rsp/wsp select sp_el0/sp_el1 by cur_el when Rn=31, so
    /// user code and kernel code each get their own stack with no
    /// save/restore guessing (the M95/M95b/M96 save-guard dance is
    /// deleted — banked registers make it unnecessary).
    pub cur_el: u8,
    spsr_el2_msrd: bool,
    /// M57 thread registers: SP_EL0 + TPIDR_EL1 (per-CPU current).
    /// Backed u64s, zero at reset; MRS/MSR wired in the system arm.
    pub sp_el0: u64,
    /// TRIAGE: fault-address watch + remaining handler-trace budget.
    pub hwatch: u64,
    pub htrace: u32,
    pub tpidr_el1: u64,
    /// M101 EL0 thread registers: TPIDRRO_EL0 + TPIDR_EL0 (the EL0t
    /// trampoline's x30 spill slot + EL0 thread ID). Same backing
    /// class as TPIDR_EL1; zero at reset.
    pub tpidrro_el0: u64,
    pub tpidr_el0: u64,
    /// M69 exclusive monitor (single-core): LDXR/LDAXR records (addr,
    /// value, size); STXR/STLXR + CAS-family succeed only when the
    /// current memory matches the reservation (real exclusive
    /// semantics). Before M69 every STXR/CAS succeeded unconditionally
    /// (status 0), which broke TICKET-LOCK unlock: the unlock CASAL
    /// compared a STALE LDXR snapshot (always-0 because pi-cpu never
    /// recorded reservations) and overwrote the lock word, so the
    /// holder's refcount put never completed and the ...b92e44 waiter
    /// spun forever on w4=0x10000. With the monitor, the stale CAS
    /// fails (memory changed since the reservation) and the lock word
    /// survives — execution-proven by the w4 series collapsing to 0.
    excl_addr: u64,
    excl_val: u64,
    excl_size: u64,
    excl_valid: bool,
    /// M54 sync-exception state (ch11/12 shape): ESR_EL1/FAR_EL1
    /// filled on SVC entry; ESR MSR absorbed (MRS returns the latched
    /// syndrome). Encodings from assembler truth: ESR MRS=0xD5385200,
    /// MSR=0xD5185200; FAR MRS=0xD5386000; DAIF MRS=0xD53B4220 (MSR
    /// 0xD51B4220 writes the 4-bit field); ELR {3,0,4,0,1}
    /// MRS=0xD5384020/MSR=0xD5184020; SPSR {3,0,4,0,0}
    /// MRS=0xD5384000/MSR=0xD5184000; SVC=0xD4+imm16.
    pub esr_el1: u64,
    pub far_el1: u64,
    /// M93c pending-abort latch (runner/single-step contract): set when
    /// step() delivers a sync data abort to the guest vector (the step
    /// reports Err(DataAbort) so the chunk stops). take_abort() drains
    /// it. Single-step probes must drain it per step (treat DataAbort
    /// as progress, like the runner does) or they spin forever at the
    /// faulting pc.
    pub abort_pending: bool,
    n: bool,
    z: bool,
    c: bool,
    v: bool,
    /// FPSR cumulative exception flags (bits 4:0 = IXC/UFC/OFC/DZC/IOC),
    /// set by the scalar-FP ALU below. FPCR is hardwired default (RN,
    /// no traps — the firmware never writes it, verified by disassembly:
    /// 12 MRS reads, 0 MSR writes). FPSR reads return these bits.
    fpsr_cum: u32,
    /// S0: hardware thread id. Appended LAST so `offset_of!` offsets of all
    /// earlier Cpu fields (used by the wasm JIT) stay valid. 0 by default.
    pub core_id: u8,
    /// S0: MPIDR_EL1 value returned by MRS. 0 by default, so no golden moves.
    pub mpidr: u64,
}

impl Cpu {
    pub fn new(entry: u64) -> Self {
        Cpu { x: [0; 31], sp: 0, pc: entry, q: [0; 32], vbar_el1: 0, daif: 0xf, elr_el1: 0, spsr_el1: 0, spsr_el2: 0, elr_el2: 0, sp_el1: 0, cur_el: 2, spsr_el2_msrd: false, esr_el1: 0, far_el1: 0, abort_pending: false, sp_el0: 0, tpidr_el1: 0, tpidrro_el0: 0, tpidr_el0: 0, hwatch: 0, htrace: 0, excl_addr: 0, excl_val: 0, excl_size: 0, excl_valid: false, n: false, z: false, c: false, v: false, fpsr_cum: 0, core_id: 0, mpidr: 0 }
    }

    /// S0: build a core with an explicit id/affinity. Default `new()` keeps
    /// id 0, MPIDR 0 — this is the hook a later multicore stage uses to
    /// create Cpu 1..3 (MPIDR_EL1 affinity0 = core id).
    pub fn with_core(entry: u64, id: usize) -> Self {
        let mut c = Self::new(entry);
        c.set_linux_core(id);
        c
    }

    /// S0: retarget an existing Cpu. MPIDR_EL1 affinity0 = id (Aff0 bits).
    pub fn set_linux_core(&mut self, id: usize) {
        self.core_id = (id.min(CORE_SLOTS - 1)) as u8;
        self.mpidr = self.core_id as u64;
    }

    /// M56 Linux-track reset: ARM64 boot protocol regs (x0=DTB PA,
    /// x1=x2=x3=0), MMU off, EL2, DAIF masked, SP seeded high.
    /// Call after `load_linux()` with `LINUX_DTB_PA`.
    pub fn linux_reset(&mut self, entry: u64, dtb_pa: u64, sp: u64) {
        self.x = [0; 31];
        self.x[0] = dtb_pa;
        self.sp = sp;
        self.pc = entry;
        self.cur_el = 2;
        self.daif = 0xf;
        self.vbar_el1 = 0;
        self.elr_el1 = 0;
        self.spsr_el1 = 0;
        self.spsr_el2 = 0;
        self.elr_el2 = 0;
        self.sp_el1 = 0;
        self.sp_el0 = 0;
        self.tpidrro_el0 = 0;
        self.tpidr_el0 = 0;
        self.spsr_el2_msrd = false;
        self.esr_el1 = 0;
        self.far_el1 = 0;
        self.abort_pending = false;
        self.excl_valid = false;
        self.n = false;
        self.z = false;
        self.c = false;
        self.v = false;
    }

    #[inline]
    fn r(&self, r: u32) -> u64 {
        if r == 31 { 0 } else { self.x[r as usize] }
    }
    #[inline]
    fn rsp(&self, r: u32) -> u64 {
        // M98 banked stacks: Rn=31 reads the CURRENT level's stack
        // (SP_EL0 at EL0, SP_EL1 at EL1). Bare-metal guests never leave
        // EL1 (cur_el=1, SP_EL0=0, sp_el1 mirrors sp via the MSR arm),
        // so rsp(31)==sp there — every golden unaffected.
        if r == 31 {
            if self.cur_el == 0 { self.sp_el0 } else { self.sp }
        } else {
            self.x[r as usize]
        }
    }
    #[inline]
    fn w(&mut self, r: u32, v: u64, sf: bool) {
        let v = if sf { v } else { v & 0xffff_ffff };
        if r == 31 {
            return;
        }
        self.x[r as usize] = v;
    }
    /// Scalar-FP access through the Q file low half (d31 is a real
    /// register — no XZR aliasing on the FP side). S writes
    /// zero-extend into the full 128 bits (architectural; unobservable
    /// while Q/vector forms fault).
    #[inline]
    fn fr(&self, r: u32) -> u64 {
        self.q[r as usize] as u64
    }
    #[inline]
    fn fw(&mut self, r: u32, v: u64, is64: bool) {
        self.q[r as usize] = if is64 { v as u128 } else { (v & 0xffff_ffff) as u128 };
    }
    /// Set an FPSR cumulative flag (0 IOC, 1 DZC, 2 OFC, 3 UFC, 4 IXC).
    #[inline]
    fn fpsr_set(&mut self, bit: u32) {
        self.fpsr_cum |= 1 << bit;
    }

    /// Finish a double binary op (host-computed r, RN like hardware):
    /// NaN propagation + OF/UF/IX. `invalid` = caller-detected Invalid
    /// Operation on non-NaN inputs (0/0, inf-inf, 0*inf); `dz` = divide-
    /// by-zero (inf result, DZ not OF); `exact` = caller-proven exactness
    /// (else IXC). Returns the result bits.
    fn fp_end_bin64(&mut self, ab: u64, bb: u64, r: f64, invalid: bool, dz: bool, exact: bool) -> u64 {
        let a = f64::from_bits(ab);
        let b = f64::from_bits(bb);
        // SNaN operand: IOC + quiet it preserving sign+payload
        // (fork-verified; pure-invalid (0/0 etc.) takes DefaultNaN).
        if fp_is_snan64(ab) {
            self.fpsr_set(0);
            return fp_quiet64(ab);
        }
        if fp_is_snan64(bb) {
            self.fpsr_set(0);
            return fp_quiet64(bb);
        }
        if invalid {
            self.fpsr_set(0);
            return 0x7ff8_0000_0000_0000;
        }
        if a.is_nan() || b.is_nan() {
            return r.to_bits(); // quiet passthrough (payload via host op)
        }
        if dz {
            self.fpsr_set(1);
            return r.to_bits();
        }
        if r.is_infinite() {
            if a.is_finite() && b.is_finite() {
                self.fpsr_set(2);
                self.fpsr_set(4);
            }
            return r.to_bits();
        }
        if r.abs() < f64::MIN_POSITIVE && (r != 0.0 || !exact) {
            self.fpsr_set(3);
            self.fpsr_set(4);
            return r.to_bits();
        }
        if !exact {
            self.fpsr_set(4);
        }
        r.to_bits()
    }

    /// Single-precision twin of fp_end_bin64.
    fn fp_end_bin32(&mut self, ab: u32, bb: u32, r: f32, invalid: bool, dz: bool, exact: bool) -> u32 {
        let a = f32::from_bits(ab);
        let b = f32::from_bits(bb);
        if fp_is_snan32(ab) {
            self.fpsr_set(0);
            return fp_quiet32(ab);
        }
        if fp_is_snan32(bb) {
            self.fpsr_set(0);
            return fp_quiet32(bb);
        }
        if invalid {
            self.fpsr_set(0);
            return 0x7fc0_0000;
        }
        if a.is_nan() || b.is_nan() {
            return r.to_bits();
        }
        if dz {
            self.fpsr_set(1);
            return r.to_bits();
        }
        if r.is_infinite() {
            if a.is_finite() && b.is_finite() {
                self.fpsr_set(2);
                self.fpsr_set(4);
            }
            return r.to_bits();
        }
        if r.abs() < f32::MIN_POSITIVE && (r != 0.0 || !exact) {
            self.fpsr_set(3);
            self.fpsr_set(4);
            return r.to_bits();
        }
        if !exact {
            self.fpsr_set(4);
        }
        r.to_bits()
    }

    /// Floating-point compare to NZCV (fcmp/fcmpe/fccmp-taken).
    /// Unordered (any NaN) always sets V (fork-verified — even quiet
    /// QNaN on a non-signaling compare); IOC only when signaling or
    /// an SNaN is involved.
    fn fp_cmp64(&mut self, ab: u64, bb: u64, signaling: bool) {
        let a = f64::from_bits(ab);
        let b = f64::from_bits(bb);
        let unord = a.is_nan() || b.is_nan();
        let snan = fp_is_snan64(ab) || fp_is_snan64(bb);
        if unord {
            if signaling || snan {
                self.fpsr_set(0);
            }
            self.set_flags(false, false, true, true);
        } else if a < b {
            self.set_flags(true, false, false, false);
        } else if a == b {
            self.set_flags(false, true, true, false);
        } else {
            self.set_flags(false, false, true, false);
        }
    }

    /// Single-precision twin of fp_cmp64 (V=1 on any unordered too).
    fn fp_cmp32(&mut self, ab: u32, bb: u32, signaling: bool) {
        let a = f32::from_bits(ab);
        let b = f32::from_bits(bb);
        let unord = a.is_nan() || b.is_nan();
        let snan = fp_is_snan32(ab) || fp_is_snan32(bb);
        if unord {
            if signaling || snan {
                self.fpsr_set(0);
            }
            self.set_flags(false, false, true, true);
        } else if a < b {
            self.set_flags(true, false, false, false);
        } else if a == b {
            self.set_flags(false, true, true, false);
        } else {
            self.set_flags(false, false, true, false);
        }
    }

    /// Float-to-int convert (FCVTZS/ZU/AS): `ibits` = 32/64 dest width,
    /// `mode` = fp_round_mode code. Saturates with IOC on overflow/NaN/Inf
    /// (NaN -> 0); IXC iff a finite in-range value was rounded.
    fn fp_to_int64(&mut self, av: u64, ibits: u32, unsigned: bool, mode: u32) -> u64 {
        let av = if mode == 4 && fp_is_subnormal64(av) {
            if av >> 63 == 1 {
                0x8000_0000_0000_0000
            } else {
                0
            }
        } else {
            av
        };
        let a = f64::from_bits(av);
        if a.is_nan() {
            self.fpsr_set(0);
            return 0;
        }
        let r = fp_round_mode(a, mode);
        // Overflow bounds (exact f64 constants).
        let (lo, hi) = if unsigned {
            if ibits == 64 {
                (0.0, 18446744073709551616.0)
            } else {
                (0.0, 4294967296.0)
            }
        } else if ibits == 64 {
            (-9223372036854775808.0, 9223372036854775808.0)
        } else {
            (-2147483648.0, 2147483648.0)
        };
        if r < lo || r >= hi || !r.is_finite() {
            self.fpsr_set(0);
            return if unsigned {
                if a < 0.0 { 0 } else if ibits == 64 { u64::MAX } else { 0xffff_ffff }
            } else if a < 0.0 {
                if ibits == 64 { i64::MIN as u64 } else { 0xffff_ffff_8000_0000 }
            } else if ibits == 64 {
                i64::MAX as u64
            } else {
                0xffff_ffff_7fff_ffff
            };
        }
        if r != a {
            self.fpsr_set(4);
        }
        // In range and integral: the cast is exact.
        if unsigned {
            r as u64
        } else {
            r as i64 as u64
        }
    }

    /// Single-precision twin of fp_to_int64.
    fn fp_to_int32(&mut self, av: u32, ibits: u32, unsigned: bool, mode: u32) -> u64 {
        let av = if mode == 4 && fp_is_subnormal32(av) {
            if av >> 31 == 1 {
                0x8000_0000
            } else {
                0
            }
        } else {
            av
        };
        let a = f32::from_bits(av);
        if a.is_nan() {
            self.fpsr_set(0);
            return 0;
        }
        let r = fp_round_mode(a as f64, mode);
        let (lo, hi) = if unsigned {
            if ibits == 64 {
                (0.0, 18446744073709551616.0)
            } else {
                (0.0, 4294967296.0)
            }
        } else if ibits == 64 {
            (-9223372036854775808.0, 9223372036854775808.0)
        } else {
            (-2147483648.0, 2147483648.0)
        };
        if r < lo || r >= hi || !r.is_finite() {
            self.fpsr_set(0);
            return if unsigned {
                if a < 0.0 { 0 } else if ibits == 64 { u64::MAX } else { 0xffff_ffff }
            } else if (a as f64) < 0.0 {
                if ibits == 64 { i64::MIN as u64 } else { 0xffff_ffff_8000_0000 }
            } else if ibits == 64 {
                i64::MAX as u64
            } else {
                0xffff_ffff_7fff_ffff
            };
        }
        if r != a as f64 {
            self.fpsr_set(4);
        }
        if unsigned {
            r as u64
        } else {
            r as i64 as u64
        }
    }

    /// Int-to-float convert (SCVTF/UCVTF). IXC iff the integer is not
    /// exactly representable. That is a SIGNIFICAND test, not a magnitude
    /// test: an integer is exact iff it is zero or its significant-bit
    /// count (bit-length minus trailing zeros) fits the mantissa (53 for
    /// double, 24 for single). The old `mag > 2^53/2^24` check over-fired
    /// IX on exactly-representable large values (e.g. 2^30 -> f32, 2^60
    /// -> f64) — proven against the oracle (fixed-point flag suite:
    /// oracle FPSR.IX=0 where we set it). Scaling by 2^fbits in the
    /// fixed-point rows is exponent-only (exact, no over/underflow in
    /// these ranges) and preserves the significand, so this single check
    /// is also the honest IX for the SCALED quotient — no separate
    /// scaled-exactness analysis needed.
    fn fp_from_int(&mut self, v: u64, ibits: u32, unsigned: bool, is64fp: bool) -> u64 {
        if is64fp {
            let r: f64 = match (ibits, unsigned) {
                (64, false) => v as i64 as f64,
                (64, true) => v as f64,
                (_, false) => (v as i32) as f64,
                _ => (v as u32) as f64,
            };
            let mag: u128 = match (ibits, unsigned) {
                (64, false) => (v as i64).unsigned_abs() as u128,
                (64, true) => v as u128,
                (_, false) => (v as i32).unsigned_abs() as u128,
                _ => (v as u32) as u128,
            };
            if r.is_finite() && fp_sig_bits(mag) > 53 {
                self.fpsr_set(4);
            }
            r.to_bits()
        } else {
            let r: f32 = match (ibits, unsigned) {
                (64, false) => v as i64 as f32,
                (64, true) => v as f32,
                (_, false) => (v as i32) as f32,
                _ => (v as u32) as f32,
            };
            let mag: u128 = match (ibits, unsigned) {
                (64, false) => (v as i64).unsigned_abs() as u128,
                (64, true) => v as u128,
                (_, false) => (v as i32).unsigned_abs() as u128,
                _ => (v as u32) as u128,
            };
            if r.is_finite() && fp_sig_bits(mag) > 24 {
                self.fpsr_set(4);
            }
            r.to_bits() as u64
        }
    }

    /// Round to integral (FRINT*): `mode` = fp_round_mode code, `set_ix`
    /// adds IXC when the value changed (FRINTX; the others never set it).
    fn fp_rint64(&mut self, av: u64, mode: u32, set_ix: bool) -> u64 {
        // Fork quirk (probed): away-mode flushes subnormal inputs to
        // signed zero (other modes coincide either way).
        let av = if mode == 4 && fp_is_subnormal64(av) {
            if av >> 63 == 1 {
                0x8000_0000_0000_0000
            } else {
                0
            }
        } else {
            av
        };
        let a = f64::from_bits(av);
        if a.is_nan() {
            if fp_is_snan64(av) {
                self.fpsr_set(0);
                return fp_quiet64(av);
            }
            return av;
        }
        if a.is_infinite() {
            return av;
        }
        let r = fp_round_mode(a, mode);
        if set_ix && r != a {
            self.fpsr_set(4);
        }
        r.to_bits()
    }

    /// Single-precision twin of fp_rint64.
    fn fp_rint32(&mut self, av: u32, mode: u32, set_ix: bool) -> u32 {
        let av = if mode == 4 && fp_is_subnormal32(av) {
            if av >> 31 == 1 {
                0x8000_0000
            } else {
                0
            }
        } else {
            av
        };
        let a = f32::from_bits(av);
        if a.is_nan() {
            if fp_is_snan32(av) {
                self.fpsr_set(0);
                return fp_quiet32(av);
            }
            return av;
        }
        if a.is_infinite() {
            return av;
        }
        let r = fp_round_mode(a as f64, mode) as f32;
        if set_ix && r != a {
            self.fpsr_set(4);
        }
        r.to_bits()
    }

    /// Narrow double to single (FCVT S,D) with OF/UF/IX.
    fn fp_narrow(&mut self, av: u64) -> u32 {
        let a = f64::from_bits(av);
        if a.is_nan() {
            if fp_is_snan64(av) {
                self.fpsr_set(0);
                return (f64::from_bits(fp_quiet64(av)) as f32).to_bits();
            }
            return (a as f32).to_bits();
        }
        let r = a as f32;
        if r.is_infinite() && a.is_finite() {
            self.fpsr_set(2);
            self.fpsr_set(4);
        } else if r == 0.0 {
            if a != 0.0 {
                self.fpsr_set(3);
                self.fpsr_set(4);
            }
        } else if r.abs() < f32::MIN_POSITIVE {
            self.fpsr_set(3);
            self.fpsr_set(4);
        } else if (r as f64) != a {
            self.fpsr_set(4);
        }
        r.to_bits()
    }

    /// Widen single to double (FCVT D,S): exact; SNaN raises IOC.
    fn fp_widen(&mut self, av: u32) -> u64 {
        if fp_is_snan32(av) {
            self.fpsr_set(0);
            return (f32::from_bits(fp_quiet32(av)) as f64).to_bits();
        }
        (f32::from_bits(av) as f64).to_bits()
    }
    #[inline]
    fn wsp(&mut self, r: u32, v: u64, sf: bool) {
        let v = if sf { v } else { v & 0xffff_ffff };
        // M98 banked stacks (write twin of rsp above).
        if r == 31 {
            if self.cur_el == 0 { self.sp_el0 = v; } else { self.sp = v; }
        } else {
            self.x[r as usize] = v;
        }
    }

    fn add_with_carry(sf: bool, a: u64, b: u64, carry: u64) -> (u64, bool, bool, bool, bool) {
        if sf {
            let (r1, o1) = a.overflowing_add(b);
            let (r2, o2) = r1.overflowing_add(carry);
            let sa = a as i64;
            let sb = b as i64;
            let sc = carry as i64;
            let (s1, p1) = sa.overflowing_add(sb);
            let (_s2, p2) = s1.overflowing_add(sc);
            let r = r2;
            (r, r >> 63 != 0, r == 0, o1 || o2, p1 || p2)
        } else {
            let a = a as u32 as u64;
            let b = b as u64;
            let (r1, o1) = (a as u32).overflowing_add(b as u32);
            let (r2, o2) = r1.overflowing_add(carry as u32);
            let sa = a as u32 as i32;
            let (s1, p1) = sa.overflowing_add(b as u32 as i32);
            let (_s2, p2) = s1.overflowing_add(carry as i32);
            let r = r2 as u64;
            (r, r >> 31 != 0, r == 0, o1 || o2, p1 || p2)
        }
    }

    fn cond_holds(&self, cond: u32) -> bool {
        match cond {
            0x0 => self.z,                                   // EQ
            0x1 => !self.z,                                  // NE
            0x2 => self.c,                                   // CS/HS
            0x3 => !self.c,                                  // CC/LO
            0x4 => self.n,                                   // MI
            0x5 => !self.n,                                  // PL
            0x6 => self.v,                                   // VS
            0x7 => !self.v,                                  // VC
            0x8 => self.c && !self.z,                        // HI
            0x9 => !self.c || self.z,                        // LS
            0xa => self.n == self.v,                         // GE
            0xb => self.n != self.v,                         // LT
            0xc => !self.z && self.n == self.v,              // GT
            0xd => self.z || self.n != self.v,               // LE
            0xe => true,                                     // AL
            _ => true,                                       // NV behaves as AL
        }
    }

    /// PSTATE snapshot for SPSR_EL1 on exception entry (N/Z/C/V + DAIF
    /// + EL1h mode).
    pub fn pstate(&self) -> u64 {
        // M98 EL MODE BIT: 0x5 = EL1h (M[4:0]=0b00101), 0x0 = EL0t
        // (M[4:0]=0b00000). SPSR snapshots must carry the CURRENT
        // level's mode so a later eret restores the right stack bank
        // (EL0t eret → cur_el=0 → SP_EL0; EL1h eret → cur_el=1).
        // Bare-metal guests are always EL1: mode bit unchanged (0x5).
        let mode = if self.cur_el == 0 { 0x0 } else { 0x5 };
        ((self.n as u64) << 31)
            | ((self.z as u64) << 30)
            | ((self.c as u64) << 29)
            | ((self.v as u64) << 28)
            | ((self.daif as u64) << 6)
            | mode
    }

    /// ERET: restore N/Z/C/V + DAIF from SPSR_EL1, resume at ELR_EL1.
    pub fn eret(&mut self) {
        if self.cur_el == 2 && self.spsr_el2_msrd {
            // EL2->EL1 drop (M53 kernel track, 09_privilege_level shape):
            // consume the latched SPSR_EL2/ELR_EL2, mask DAIF like the
            // SPSR's I bit says, switch the stack to SP_EL1, report EL1.
            // cur_el==2 ONLY happens after an explicit MSR to an EL2
            // register (spsr_el2_msrd below): IRQ-entry guests resume at
            // EL1 with SPSR_EL1/ELR_EL1 (the pre-M53 path) and must NOT
            // take this branch (lirq's native eret died here: spsr_el2
            // reads 0 -> pc=0 -> Illegal(0) at 4117).
            let s = self.spsr_el2;
            self.n = (s >> 31) & 1 != 0;
            self.z = (s >> 30) & 1 != 0;
            self.c = (s >> 29) & 1 != 0;
            self.v = (s >> 28) & 1 != 0;
            let i = (s >> 7) & 1 != 0;
            if i {
                self.daif |= 0x2;
            } else {
                self.daif &= !0x2;
            }
            self.sp = self.sp_el1;
            self.pc = self.elr_el2;
            self.cur_el = 1;
            return;
        }
        let s = self.spsr_el1;
        self.n = (s >> 31) & 1 != 0;
        self.z = (s >> 30) & 1 != 0;
        self.c = (s >> 29) & 1 != 0;
        self.v = (s >> 28) & 1 != 0;
        self.daif = ((s >> 6) & 0xf) as u8;
        // M98 EL SWITCH (replaces the M95/M96 save-guard dance, which
        // is deleted): SPSR M[3:0]==0b0000 selects EL0t — set cur_el=0
        // so rsp/wsp use SP_EL0 (the thread stack the kernel installed
        // via MSR SP_EL0); any other M keeps EL1 (cur_el=1, SP_ELx via
        // `sp`). No value copying: banked registers make save/restore
        // unnecessary (the 7.2B overflow was sp↔sp_el1 value copying
        // with SP_EL1=0; banks never alias).
        if (s & 0xf) == 0 {
            self.cur_el = 0;
        } else {
            self.cur_el = 1;
        }
        self.pc = self.elr_el1;
    }

    /// IRQ masked (PSTATE.I)?
    pub fn irq_masked(&self) -> bool {
        (self.daif >> 1) & 1 != 0
    }

    /// NZCV flags (differential debugging aid).
    pub fn flags(&self) -> (bool, bool, bool, bool) {
        (self.n, self.z, self.c, self.v)
    }

    /// M93 WnR CLASSIFIER (sync data-abort ISS bit 6): stores set it,
    /// loads clear it. Classes by top byte (assembler truth, not a
    /// full decode): 0xF8/0xF9 (STR/LDR-uimm9/12/reg-offset: bit22==0
    /// store, ==1 load) + 0xE8/0xE9 (LDP/STP: bit22==0 store pair,
    /// ==1 load pair) + 0x88/0xC8 (exclusive/STXR = store). LSE
    /// atomics (0xB8/0xF8 RMW: STADD/LDADD/SWP/CAS) are read-modify-
    /// write — report WnR=1 (a failed RMW looks like a store fault;
    /// nothing live reads the WnR bit for atomics, only EC/DFSC).
    /// SIMD/FP stores (0x1C/0x5C/0x9C/0xDC...) are plain stores too.
    /// Is a faulting data access a STORE (ESR WnR)?
    ///
    /// M117: bit 22 is the `L` (load) field in EVERY arm64 load/store
    /// encoding — verified against assembler truth over 55 encodings
    /// (str/strb/strh, stur/ldur, pre/post-index, register-offset,
    /// ldp/stp/ldnp/stnp, ld1..4/st1..4, exclusives, LSE, and the SIMD
    /// unsigned-offset forms). The old table keyed on the top byte and
    /// covered only a slice of the space, so `str w1,[x0,#0x268]`
    /// (0xb9026801) reported WnR=0: the kernel took the fault as a READ,
    /// `do_wp_page` never ran, and init re-faulted on its own .bss
    /// 32k times. Known residuals (harmless, documented rather than
    /// special-cased): PRFM reads as a store (an unnecessary COW at
    /// worst) and the acquire/release LSE forms CASAL/SWPAL read as
    /// loads (they never fault on aligned mapped memory). Only called on
    /// an instruction that actually faulted a data access, so no LD/ST
    /// class gate is needed.
    #[inline]
    fn is_store_word(w: u32) -> bool {
        (w >> 22) & 1 == 0
    }

    /// Set NZCV directly (single-step differential harness only).
    pub fn set_flags(&mut self, n: bool, z: bool, c: bool, v: bool) {
        self.n = n;
        self.z = z;
        self.c = c;
        self.v = v;
    }

    /// M93c PENDING-ABORT QUERY (runner contract): step() delivers a
    /// sync data abort to the guest vector and reports DataAbort(VA).
    /// The runner CONTINUES past it (counts the step, keeps running —
    /// the vector + handler are ordinary insns). Single-step probes
    /// that match on Err() must skip DataAbort the same way (or they
    /// observe a perpetual fault at the same pc and never the
    /// handler). Returns the pending abort VA if the last step
    /// delivered one, else None. The flag is sticky until the next
    /// step overwrites it — probes should drain it per step.
    pub fn take_abort(&mut self) -> Option<u64> {
        // Stored in far_el1 latch protocol: the delivery sets far_el1
        // AND aborts_delivered counter; take returns VA once.
        if self.abort_pending {
            self.abort_pending = false;
            Some(self.far_el1)
        } else {
            None
        }
    }

    pub fn step(&mut self, bus: &mut Bus) -> Result<(), Fault> {
        // S0: select this core's MMU/timer/IRQ window. With the default
        // core_id 0 this is a no-op that only refreshes bank[0] from the
        // scalar shims — no observable change to any existing guest.
        bus.set_active_core(self.core_id as usize);
        let pc = self.pc;
        // TRIAGE (PI3_EL0TRACE): trace every EL0 (userspace) pc.
        if flag("PI3_EL0TRACE") && self.cur_el == 0 {
            eprintln!("EL0 n={} pc=0x{:x} x0=0x{:x} x1=0x{:x} x2=0x{:x}", bus.exc_n, pc, self.x[0], self.x[1], self.x[2]);
        }
        // TRIAGE (PI3_HANDLERTRACE): trace the N instructions after a
        // delivered data abort so the fault handler's path is visible.
        if self.htrace > 0 {
            eprintln!("HT pc=0x{:x} el={} sp=0x{:x} x0=0x{:x} x1=0x{:x} x2=0x{:x}", pc, self.cur_el, self.sp, self.x[0], self.x[1], self.x[2]);
            self.htrace -= 1;
        }
        // M113-TRUE: publish the exception level so Bus::read/write can
        // apply the EL0-only half of the descriptor AP rules.
        bus.set_bcpu_el(self.cur_el as u8);
        // Debug: the current pc, so WWATCH/VALWATCH lines can name the
        // storing instruction directly.
        bus.cpu_pc = self.pc;
        // M99 EXCEPTION TRACE (env-gated, zero-cost off): logs every
        // exception entry/exit with the runner's insn count (passed via
        // bus.exc_n, set once per chunk) + EL + stacks. Proves the
        // EL0→EL1→EL0 cycle around init's death by execution.
        // M98 ENTRY ORIGIN (replaces the M93b pc-half heuristic): the
        // faulting level is cur_el (0=EL0 user code, 1=EL1 kernel
        // code), now that eret tracks it. EL0 faults take the EL0t
        // vector (+0x400) with EC_LOW; EL1 faults take EL1h (+0x200)
        // with EC_CUR. The EL1h/EL0t mode bit in pstate() follows
        // cur_el too (0x5 EL1h vs 0x0 EL0t). EL1 entry keeps the
        // kernel stack by construction (banks); no restore needed.
        let w = match bus.fetch(pc) {
            Ok(w) => w,
            Err(Fault::Translation(a)) | Err(Fault::UnmappedData(a)) if bus.linux_mode => {
                // M102 EL0t ROUTING (handler-proven 6.954B: the old arm
                // took EL0 fetch faults to +0x200 (EL1h) but the
                // kernel's EL0 fault path lives at +0x400 (EL0t —
                // el0t_64_sync → el0t_64_sync_handler; the handler
                // trace from the 6.954B probe walks +0x40c→+0x424→
                // +0x113bc expecting EC_LOW in ESR). EL0 origin now
                // takes +0x400 with EC 0x20 IABT_LOW; EL1 keeps +0x200
                // with EC 0x21 IABT_CUR (ARM ARM ESR EC table).
                let el0_origin = self.cur_el == 0;
                let ec = if el0_origin { 0x20 } else { 0x21 };
                let vec_off = if el0_origin { 0x400 } else { 0x200 };
                self.esr_el1 = (ec << 26) | 0x04;
                self.elr_el1 = pc;
                self.spsr_el1 = self.pstate();
                self.daif = 0xf;
                let vbar = if self.vbar_el1 == 0 { 0x100000 } else { self.vbar_el1 };
                self.pc = vbar + vec_off;
                // M103 IABT-FAR (handler-proven 6.954B: the old arm left
                // FAR_EL1 alone ("UNKNOWN on instruction aborts"), so it
                // held the STALE data-fault VA 0x615530 while ELR held
                // the real faulting pc 0x400540. The kernel's el0_ia
                // reads far_el1 and passes it to do_mem_abort → the
                // handler faulted the WRONG (already-mapped) address,
                // never mapped L2 idx2, and init looped to SIGILL. Real
                // implementations set FAR to the faulting VA on IABT
                // despite the UNKNOWN classification (Linux relies on
                // it); set FAR_EL1 = faulting pc here.
                self.far_el1 = pc;
                // M94 FETCH-ABORT DELIVERY (linux_mode only): with the
                // MMU on, the kernel's user pages are demand-mapped —
                // the FIRST touch (fetch or data) faults, and the
                // kernel's own page-fault handler maps it. A fetch-side
                // fault is an INSTRUCTION abort (EC 0x20 IABT_LOW for
                // EL0-origin, 0x21 IABT_CUR for EL1-origin — ARM ARM
                // ESR EC table; FAR is UNKNOWN on instruction aborts
                // so FAR_EL1 is left alone). Entry itself sets cur_el=1
                // (EL1h runs the handler); banks keep the stacks
                // separate, so no restore is needed.
                // Bare-metal guests (linux_mode=false) keep the old
                // hard-fault behavior (every golden pins it).
                self.cur_el = 1;
                if flag("PI3_EXCTRACE") {
                    eprintln!("EXC n={} FETCH ec=0x{:x} el0={} elr=0x{:x} vec=+0x{:x} sp=0x{:x} sp_el0=0x{:x}", bus.exc_n, if el0_origin { 0x20 } else { 0x21 }, el0_origin as u8, pc, vec_off, self.sp, self.sp_el0);
                }
                self.abort_pending = true;
                return Err(Fault::DataAbort(a));
            }
            Err(e) => return Err(e),
        };
        // M137: executed-PC histogram (PI3_PCHIST). One cached flag check
        // when off; the table update only runs when explicitly enabled.
        if flag("PI3_PCHIST") {
            pchist::record(pc, w);
        }
        self.pc = pc.wrapping_add(4);
        let r = self.exec(bus, pc, w);
        self.finish_op(bus, pc, w, r)
    }

    /// M114 shared fault-mapping tail (moved verbatim out of step()):
    /// maps an op result through the El0Trap pass-through (M100) and
    /// the sync data-abort delivery (M93/M102). Used by step() and by
    /// TB op execution alike — single source of truth.
    #[inline(always)]
    fn finish_op(&mut self, bus: &mut Bus, pc: u64, w: u32, r: Result<(), Fault>) -> Result<(), Fault> {
        // M100 EL0T-TRAP MAP (companion to the exec-tail catch-all):
        // exec reports El0Trap(pc) for undecoded EL0t-trampoline words
        // (linux_mode + cur_el==0 only). Treat like a delivered abort
        // (handler runs next chunk, runner continues) — NOT a stop.
        if let Err(Fault::El0Trap(a)) = r {
            return Err(Fault::El0Trap(a));
        }
        // M93 SYNC DATA-ABORT DELIVERY (kernel-proven 6.945B): the old
        // code returned EVERY data fault (UnmappedData/Translation
        // from a load/store) to the harness, which stops the run — so
        // the kernel's FIRST user-space memset died instead of
        // faulting into its own page-fault handler. Real hardware
        // delivers a synchronous data abort: ESR_EL1 (EC depends on
        // the ORIGIN level — 0x25 DABT_CUR for EL1, 0x24 DABT_LOW for
        // EL0; the el1h_64_sync vector does NOT handle 0x24 and panics
        // "Unhandled exception" via __panic_unhandled, proven by the
        // 6.95B panic trace: el1h_64_sync+0x64 called from
        // __arch_clear_user; DFSC from the fault kind, WnR set on
                // stores), FAR_EL1 = fault VA, ELR_EL1 = faulting pc,
                // SPSR_EL1 = pstate(), DAIF masked, pc = VBAR_EL1 + 0x200 for
                // EL1-origin or +0x400 for EL0-origin (el0_64_sync — the
                // do_mem_abort path via el0_da). M98: origin is cur_el
                // (eret-tracked), not the pc-half heuristic (deleted —
                // the heuristic misroutes kernel-half EL0-stack faults).
                // linux_mode-gated: bare-metal guests keep hard faults
                // (every golden pins them).
        // do_mem_abort path via el0_da. EL0 faults are taken TO EL1:
        // entry sets cur_el=1 (the handler runs EL1h); banks keep the
        // stacks separate, so no restore is needed. Fetch faults
        // (UnmappedFetch/Illegal) still return to the harness — only
        // DATA-side faults deliver.
        match r {
            // M113-TRUE PERMISSION FAULT: the descriptor exists but
            // denies the access (write to RO / EL0 touch of an EL1-only
            // page). Linux ESR EC: 0x26 DABT_LOW_PERR (from a lower EL)
            // / 0x27 DABT_CUR_PERR (same EL); FSC 0x0D = "permission
            // fault" (do_page_fault's ESR_ELx_FSC_PERR branch, which is
            // what drives do_wp_page/COW). WnR from the faulting store.
            Err(Fault::Permission(a)) if bus.linux_mode => {
                let el0_origin = self.cur_el == 0;
                let ec = if el0_origin { 0x26 } else { 0x27 };
                let vec_off = if el0_origin { 0x400 } else { 0x200 };
                let wnr = if Self::is_store_word(w) { 1 } else { 0 };
                self.esr_el1 = (ec << 26) | (wnr << 6) | 0x0d;
                self.far_el1 = a;
                self.elr_el1 = pc;
                self.spsr_el1 = self.pstate();
                self.daif = 0xf;
                let vbar = if self.vbar_el1 == 0 { 0x100000 } else { self.vbar_el1 };
                self.pc = vbar + vec_off;
                self.cur_el = 1;
                if flag("PI3_EXCTRACE") {
                    eprintln!("EXC n={} PERM ec=0x{:x} el0={} elr=0x{:x} far=0x{:x} vec=+0x{:x}", bus.exc_n, ec, el0_origin as u8, pc, a, vec_off);
                }
                self.abort_pending = true;
                Err(Fault::DataAbort(a))
            }
            Err(Fault::UnmappedData(a)) | Err(Fault::Translation(a)) if bus.linux_mode => {
                // DFSC: 0b010001 (alignment, unused here) vs 0b000100
                // (translation, L0 — the observed class: empty user
                // pgd L1[0]=0b00) — report translation/L0 for both
                // (UnmappedData from a walk miss IS a translation
                // fault at the level the walk died; exact-level
                // tracking would need the walk to return it).
                // ISS: DFSC[5:0] | WnR<<6 (stores set it — the fault
                // word here is STTR, a store). M102 EL0t ROUTING (data
                // twin of the fetch arm above): EL0 data faults take
                // +0x400 with EC 0x24 DABT_LOW (the kernel's
                // el0t_64_sync_handler path); EL1 keeps +0x200/EC 0x25.
                let el0_origin = self.cur_el == 0;
                let kind = match r {
                    Err(Fault::Translation(_)) => "TRANSLATION",
                    Err(Fault::Permission(_)) => "PERMISSION",
                    Err(Fault::UnmappedData(_)) => "UNMAPPED",
                    _ => "OTHER",
                };
                if flag("PI3_FAULTKIND") {
                    let slot = ((a >> 12) & 255) as usize;
                    let hi = ((a >> 55) & 1) != 0;
                    let w = bus.translate_walk(a, hi);
                    // For a wild EL0 pointer, also dump the slot that
                    // held it: x22 is the cursor register of busybox
                    // ash's signal-table scan (pc 0x51f8ac), so x22
                    // points at the offending entry.
                    let slotinfo = if el0_origin && a > 0x0010_0000_0000 {
                        // x22 = scan cursor, x26 = array base, x24 = the
                        // globals pointer the handler compares against.
                        let base = match bus.translate(self.x[26] & !7) {
                            Ok(bp) => {
                                // Dump 64 slots either side of the base so
                                // the phantom's neighbourhood is visible.
                                let mut t = format!(" x26=0x{:x} basepa=0x{:x} slots:", self.x[26], bp);
                                for i in 0..16u64 {
                                    t.push_str(&format!(" 0x{:016x}", bus.mem_u64_dbg_pub(bp + i * 8)));
                                }
                                t
                            }
                            Err(_) => format!(" x26=0x{:x} (unmapped)", self.x[26]),
                        };
                        match bus.translate(self.x[22] & !7) {
                            Ok(sp) => format!(
                                " x22=0x{:x} slotpa=0x{:x} w0=0x{:016x} w1=0x{:016x} x24=0x{:x}{}",
                                self.x[22],
                                sp,
                                bus.mem_u64_dbg_pub(sp),
                                bus.mem_u64_dbg_pub(sp + 8),
                                self.x[24],
                                base
                            ),
                            Err(_) => base,
                        }
                    } else {
                        String::new()
                    };
                    eprintln!("FAULTKIND {} va=0x{:x} el0={} cpu_el={} tlb_ap={} walk={:?} in_ram={}{}\n{}",
                        kind, a, el0_origin as u8, bus.bcpu_el(),
                        bus.btlb_ap(slot),
                        w.as_ref().map(|(pa, ap)| (*pa, *ap)),
                        w.as_ref().map(|(pa, _)| bus.in_ram(*pa, 8)).unwrap_or(false),
                        slotinfo,
                        bus.walk_dump(a));
                }
                let ec = if el0_origin { 0x24 } else { 0x25 };
                // VECTOR by ORIGIN EL (ARM ARM AArch64.ExceptionVector:
                // Current-EL vectors for EL1-origin, Lower-EL for EL0-origin).
                // Tried address-class routing here (an EL1 abort on a
                // low/user address -> EL0t) and it is WRONG: the kernel's
                // el0t_64_sync_handler has no EC 0x25 arm, so it falls
                // through to do_undefinstr -> SIGILL -> "Attempted to kill
                // init! exitcode=0x4" (reproduced 2026-10-04). Kernel
                // accesses to user pages are fixed up by do_mem_abort,
                // reached via el1_sync — keep +0x200 for EL1-origin.
                let vec_off = if el0_origin { 0x400 } else { 0x200 };
                let wnr = if Self::is_store_word(w) { 1 } else { 0 };
                self.esr_el1 = (ec << 26) | (wnr << 6) | 0x04;
                self.far_el1 = a;
                self.elr_el1 = pc;
                self.spsr_el1 = self.pstate();
                self.daif = 0xf;
                let vbar = if self.vbar_el1 == 0 { 0x100000 } else { self.vbar_el1 };
                self.pc = vbar + vec_off;
                self.cur_el = 1;
                if flag("PI3_EXCTRACE") {
                    eprintln!("EXC n={} DATA ec=0x{:x} el0={} elr=0x{:x} far=0x{:x} vec=+0x{:x} sp=0x{:x} sp_el0=0x{:x} esr=0x{:x} wnR={}", bus.exc_n, if el0_origin { 0x24 } else { 0x25 }, el0_origin as u8, pc, a, vec_off, self.sp, self.sp_el0, self.esr_el1, if Self::is_store_word(w) {1} else {0});
                }
                if flag("PI3_HANDLERTRACE") && a == self.hwatch {
                    self.htrace = 40000;
                    self.hwatch = 0; // one-shot
                }
                // M93c DELIVERY SIGNAL (not Ok): the abort was delivered
                // to the guest vector, but the harness must NOT mistake
                // it for silent progress — run_to/run_sliced stop on
                // Err only, and a bare Ok would let the runner sail past
                // the faulting insn (ELR set, ESR/FAR latched) without
                // ever executing the handler. DataAbort carries the VA
                // and tells the runner: stop THIS chunk, keep state
                // (the handler runs on the next chunk from the vector).
                // Fetch faults stay hard errors (no vector delivery).
                // abort_pending latches for single-step probes (they
                // must drain via take_abort() per step, like the runner
                // continues past DataAbort).
                self.abort_pending = true;
                Err(Fault::DataAbort(a))
            }
            other => other,
        }
    }

    pub fn run(&mut self, bus: &mut Bus, budget: u64) -> (u64, Option<Fault>) {
        let mut n = 0u64;
        while n < budget {
            if let Err(f) = self.step(bus) {
                return (n, Some(f));
            }
            n += 1;
        }
        (n, None)
    }

    /// Slice-paced run with timer sync at chunk edges (mirrors the host
    /// slice loop). slice must divide budget for virtual-time runs (else
    /// the tail chunk advances time differently from the host float math).
    pub fn run_sliced(&mut self, bus: &mut Bus, budget: u64, slice: u64) -> (u64, Option<Fault>) {
        let mut n = 0u64;
        while n < budget {
            bus.sync_out();
            let m = core::cmp::min(slice, budget - n);
            let mut done = 0u64;
            let mut fault = None;
            while done < m {
                if let Err(f) = self.step(bus) {
                    fault = Some(f);
                    break;
                }
                done += 1;
            }
            n += done;
            bus.sync_in(done);
            if let Some(f) = fault {
                return (n, Some(f));
            }
        }
        (n, None)
    }
}

// ---- decode helpers ----

#[inline]
/// Packed descriptor permission bits for the TLB: bit2..1 = AP[2:1],
/// bit0 = AF (arm64 stage-1 descriptor bits 7:6 and 10).
#[inline]
/// Stage-1 page/block descriptor attribute extraction (Linux
/// `arch/arm64/include/asm/pgtable-hwdef.h`, bit-exact):
///   bit  6  PTE_USER  = AP[1] — EL0 may access at all
///   bit  7  PTE_RDONLY= AP[2] — read-only unless AF/DBM say otherwise
///   bit 10  PTE_AF          — access flag
///   bit 51  PTE_DBM         — dirty bit management = the WRITE bit
///                              (`PTE_WRITE == PTE_DBM`, and Linux's
///                               PAGE_SHARED sets BOTH bit 7 and 51)
/// Packed as: bit0 AF, bit1 AP[1], bit2 AP[2], bit3 DBM.
fn ap_bits(d: u64) -> u8 {
    ((((d >> 51) & 1) as u8) << 3)
        | ((((d >> 7) & 1) as u8) << 2)
        | ((((d >> 6) & 1) as u8) << 1)
        | ((d >> 10) & 1) as u8
}

fn bits(w: u32, hi: u32, lo: u32) -> u32 {
    (w >> lo) & ((1u32 << (hi - lo + 1)) - 1)
}
#[inline]
fn sext(v: u64, b: u32) -> u64 {
    let sh = 64 - b;
    ((v << sh) as i64 >> sh) as u64
}

// ARM DecodeBitMasks: returns (wmask, tmask, s, r, all_ones) where
// all_ones means s covers the whole element (reserved for
// logical-immediate, valid for LSR/ASR aliases). Callers implementing
// logical-immediate must reject all_ones; bitfield instructions accept it.
fn decode_masks(n: u32, imms: u32, immr: u32, sf: bool) -> Option<(u64, u64, u64, u64, bool)> {
    let cat = ((n & 1) << 6) | ((!imms) & 0x3f);
    if cat == 0 {
        return None;
    }
    let len = 31 - cat.leading_zeros();
    if len < 1 {
        return None;
    }
    // N=1 forces a 64-bit element (and is illegal for 32-bit ops).
    if n == 1 && (len != 6 || !sf) {
        return None;
    }
    let esize: u32 = 1 << len;
    let emask: u64 = if esize >= 64 { u64::MAX } else { (1u64 << esize) - 1 };
    let levels: u64 = (1u64 << len) - 1;
    let s = (imms as u64) & levels;
    let r = (immr as u64) & levels;
    let d = (s + (1u64 << len) - r) & levels;
    let wones: u64 = if s + 1 >= esize as u64 { emask } else { (1u64 << (s + 1)) - 1 };
    let welem = ror(wones, (r % esize as u64) as u32, esize) & emask;
    let telem: u64 = if d + 1 >= esize as u64 { emask } else { (1u64 << (d + 1)) - 1 };
    let mut wmask = 0u64;
    let mut tmask = 0u64;
    let reps = 64 / esize;
    for _ in 0..reps {
        // esize==64 would overflow `<< 64` in debug; single rep = assign.
        wmask = if esize >= 64 { welem } else { (wmask << esize) | welem };
        tmask = if esize >= 64 {
            telem & emask
        } else {
            (tmask << esize) | (telem & emask)
        };
    }
    if !sf {
        wmask &= 0xffff_ffff;
        tmask &= 0xffff_ffff;
    }
    Some((wmask, tmask, s, r, s == levels))
}

fn ror(v: u64, r: u32, size: u32) -> u64 {
    let m = if size >= 64 { u64::MAX } else { (1u64 << size) - 1 };
    let r = r % size;
    if r == 0 {
        return v & m;
    }
    ((v >> r) | (v << (size - r))) & m
}

fn extend_reg(v: u64, option: u32, amount: u32) -> u64 {
    let masked = match option & 7 {
        0b000 => v & 0xff,
        0b001 => v & 0xffff,
        0b010 => v & 0xffff_ffff,
        0b011 => v,
        0b100 => sext(v & 0xff, 8),
        0b101 => sext(v & 0xffff, 16),
        0b110 => sext(v & 0xffff_ffff, 32),
        _ => v,
    };
    masked.wrapping_shl(amount)
}

// ---- scalar-FP (VFP) helpers: bit patterns in u64/u32, host IEEE ops
// (RN, like the hardware with default FPCR). NaN payloads propagate
// per the host (matches the fork on the probed vectors; the fuzzer
// carries NaN cases to catch drift). Cumulative FPSR flags are set by
// the methods below (bit numbers in Cpu::fpsr_set).

/// Expand an FMOV 8-bit float immediate (assembler+oracle ground truth:
/// sign=a, exp=(b?base_hi:base_lo)|(cdefgh>>4), frac=(cdefgh&15)<<off).
fn fmov_imm(imm8: u32, is64: bool) -> u64 {
    let a = (imm8 >> 7) & 1;
    let b = (imm8 >> 6) & 1;
    let c = imm8 & 0x3f;
    if is64 {
        let exp = (if b == 1 { 0x3fcu64 } else { 0x400 }) | ((c >> 4) as u64);
        ((a as u64) << 63) | (exp << 52) | (((c & 0xf) as u64) << 48)
    } else {
        let exp = (if b == 1 { 0x7cu32 } else { 0x80 }) | (c >> 4);
        (((a << 31) | (exp << 23) | ((c & 0xf) << 19)) & 0xffff_ffff) as u64
    }
}

#[inline]
fn fp_is_snan64(b: u64) -> bool {
    b & 0x7ff0_0000_0000_0000 == 0x7ff0_0000_0000_0000
        && b & 0x0008_0000_0000_0000 == 0
        && b & 0x0007_ffff_ffff_ffff != 0
}
#[inline]
fn fp_is_snan32(b: u32) -> bool {
    b & 0x7f80_0000 == 0x7f80_0000 && b & 0x0040_0000 == 0 && b & 0x003f_ffff != 0
}

/// Significant-bit count of a nonzero magnitude (bit-length minus
/// trailing zeros); zero has none. An integer is exactly representable
/// as an IEEE float iff this fits the mantissa (53 double / 24 single).
/// Used for honest IXC on int->float converts (oracle-proven: the old
/// magnitude test over-fired on exact powers like 2^30->f32).
#[inline]
fn fp_sig_bits(mag: u128) -> u32 {
    if mag == 0 {
        0
    } else {
        128 - mag.leading_zeros() - mag.trailing_zeros()
    }
}

/// Quiet a signaling NaN preserving sign+payload (fork-verified: the
/// fork quiets SNaNs this way rather than returning DefaultNaN).
#[inline]
fn fp_quiet64(b: u64) -> u64 {
    b | 0x0008_0000_0000_0000
}
/// Single-precision twin of fp_quiet64.
#[inline]
fn fp_quiet32(b: u32) -> u32 {
    b | 0x0040_0000
}

/// Subnormal test (for the away-mode flush below).
#[inline]
fn fp_is_subnormal64(b: u64) -> bool {
    b & 0x7ff0_0000_0000_0000 == 0 && b & 0x000f_ffff_ffff_ffff != 0
}
/// Single-precision twin of fp_is_subnormal64.
#[inline]
fn fp_is_subnormal32(b: u32) -> bool {
    b & 0x7f80_0000 == 0 && b & 0x007f_ffff != 0
}

/// Exactness of r = a+b / a-b (doubles) via integer arithmetic when
/// both operands are integral and small. Over-approximates inexact
/// (returns false when unsure) — IX may be set spuriously in razor
/// cases; nothing live reads IX (only newlib's dead helper).
fn fp_exact_addsub(a: f64, b: f64, r: f64, sub: bool) -> bool {
    if !a.is_finite() || !b.is_finite() || !r.is_finite() {
        return true; // overflow/invalid flagged separately
    }
    if a.fract() != 0.0 || b.fract() != 0.0 {
        return false;
    }
    const LIM: f64 = 9007199254740992.0; // 2^53
    if a.abs() > LIM || b.abs() > LIM {
        return false;
    }
    let (ai, bi) = (a as i128, b as i128);
    if (ai as f64) != a || (bi as f64) != b {
        return false;
    }
    let s = if sub { ai - bi } else { ai + bi };
    s.abs() <= (1i128 << 53) && (s as f64) == r
}

/// Exactness of r = a*b (doubles) via i128.
fn fp_exact_mul(a: f64, b: f64, r: f64) -> bool {
    if !a.is_finite() || !b.is_finite() || !r.is_finite() {
        return true;
    }
    if a.fract() != 0.0 || b.fract() != 0.0 {
        return false;
    }
    const LIM: f64 = 9007199254740992.0;
    if a.abs() > LIM || b.abs() > LIM {
        return false;
    }
    let (ai, bi) = (a as i64, b as i64);
    if (ai as f64) != a || (bi as f64) != b {
        return false;
    }
    match (ai as i128).checked_mul(bi as i128) {
        Some(p) => p.abs() <= (1i128 << 53) && (p as f64) == r,
        None => false,
    }
}

/// Round-to-integral with an explicit mode (frint*/fcvt* need several;
/// 0=z(trunc) 1=n(ties-even) 2=p(ceil) 3=m(floor) 4=a(away) 5=i(RN)).
fn fp_round_mode(x: f64, mode: u32) -> f64 {
    match mode {
        0 => x.trunc(),
        2 => x.ceil(),
        3 => x.floor(),
        4 => {
            let t = x.trunc();
            if t == x {
                t
            } else {
                t + x.signum()
            }
        }
        _ => {
            // ties-even (n and i/RN): manual, no toolchain dependency.
            // (f == 0.5 exactly needs |x| < 2^52, so the i64 cast below
            // is always in range on that path.)
            let t = x.trunc();
            let f = (x - t).abs();
            if f < 0.5 {
                t
            } else if f > 0.5 {
                t + x.signum()
            } else if (t as i64) & 1 == 0 {
                t
            } else {
                t + x.signum()
            }
        }
    }
}

fn shift_reg(v: u64, kind: u32, amount: u32, sf: bool) -> u64 {
    let m = if sf { u64::MAX } else { 0xffff_ffff };
    match kind {
        0b00 => (v << amount) & m, // LSL
        0b01 => (v & m) >> amount, // LSR
        0b10 => {
            // ASR
            let w = v & m;
            if sf {
                ((w as i64) >> amount) as u64
            } else {
                ((((w as u32) as i32) >> amount) as u32) as u64
            }
        }
        _ => {
            // ROR
            let sz = if sf { 64 } else { 32 };
            ror(v, amount, sz)
        }
    }
}

impl Cpu {
    /// M114 shared predicate: DataImm top-byte class (pure word test).
    /// Top-byte set proven disjoint from every earlier chain arm
    /// (exhaustive 256-value enumeration) — safe to test first.
    #[inline]
    fn g_dataimm(w: u32) -> bool {
        ((w >> 25) & 0xf) == 0x8 || ((w >> 25) & 0xf) == 0x9
    }
    /// M114 shared predicate: M104 LSE-atomic pre-arm class (pure word
    /// test + mode). Moved verbatim out of the exec() chain; the chain
    /// and the TB classifier share it (zero drift by construction).
    #[inline]
    fn g_lse_pre(w: u32, linux_mode: bool) -> bool {
        linux_mode
            && ((w >> 24) & 0x3f) == 0b111000
            && bits(w, 21, 21) == 1
            && ((bits(w, 11, 11) << 1) | bits(w, 10, 10)) == 0b00
    }
    /// M114 shared predicate: M93d STTR/LDTR standalone lane (pure
    /// word test, assembler truth sttr.s). Same sharing rationale as
    /// g_lse_pre. Chain priority (lane before LDST-0x1c) is preserved
    /// in the TB classifier by checking this first.
    #[inline]
    fn g_sttrlane(w: u32) -> bool {
        ((w >> 25) & 0x1f) == 0b11100
            && bits(w, 26, 26) == 0
            && (bits(w, 23, 22) == 0b00 || bits(w, 23, 22) == 0b01)
            && bits(w, 24, 24) == 0
            && bits(w, 21, 21) == 0
            && ((bits(w, 11, 11) << 1) | bits(w, 10, 10)) == 0b10
    }

    /// M114 shared body: DataImm (moved verbatim out of the exec() chain).
    /// Self-contained given (bus, pc, w); reconstructs sf/rn/rd/ill.
    /// Pure ALU (bus unused) — safe for TB reuse.
    #[inline(always)]
    fn b_dataimm(&mut self, _bus: &mut Bus, pc: u64, w: u32) -> Result<(), Fault> {
        let ill = Fault::Illegal(w);
        let sf = bits(w, 31, 31) == 1;
        let rn = bits(w, 9, 5);
        let rd = bits(w, 4, 0);
            let op0 = bits(w, 28, 25);
            let op1t = bits(w, 24, 23);
            // PC-relative (bit24 == 0) vs ADD/SUB-immediate (bit24 == 1).
            // (sh/imm12 live below bit24, so this split is stable.)
            if op0 == 0b1000 && bits(w, 24, 24) == 0 {
                let op = bits(w, 31, 31);
                // M57 ADRP FIX (spec-correct, kernel-proven): the offset
                // is a SIGNED 21-bit imm (immhi:immlo) scaled by 4K —
                // sign-extend BEFORE the <<12, in i64 space. The old
                // code sext()ed to u64 then wrapping_shl(12), which
                // re-interprets bit63 of the extended value as a NEW
                // sign (0xF...F44F -> 0x2780...000): every negative
                // ADRP landed ~0x2780_0000_0000_0000 too high. The
                // 4M-guest goldens never caught it (their adrp offsets
                // are all positive). ADR (unscaled) was always correct.
                let raw = (((bits(w, 23, 5) << 2) | bits(w, 30, 29)) as u64) as i64;
                let simm = ((raw << 43) >> 43) as i64; // sign-extend 21
                if op == 1 {
                    let base = (pc & !0xfff) as i64;
                    self.w(rd, base.wrapping_add(simm << 12) as u64, true);
                } else {
                    let imm = simm as u64;
                    self.w(rd, pc.wrapping_add(imm), true);
                }
                return Ok(());
            }
            // ADD/SUB immediate
            if op0 == 0b1000 && bits(w, 24, 24) == 1 {
                let op = bits(w, 30, 30);
                let s = bits(w, 29, 29) == 1;
                let imm = (bits(w, 21, 10) as u64) << if bits(w, 22, 22) == 1 { 12 } else { 0 };
                // Rn==31 is SP except with S set (CMP/CMN aliases read
                // XZR — verified against the fork: `cmp sp, x0` clears C).
                let a = if s && rn == 31 { self.r(rn) } else { self.rsp(rn) };
                let (r, n, z, c, v) = if op == 0 {
                    Cpu::add_with_carry(sf, a, imm, 0)
                } else {
                    Cpu::add_with_carry(sf, a, !imm, 1)
                };
                if s {
                    self.n = n;
                    self.z = z;
                    self.c = c;
                    self.v = v;
                }
                // CMP/CMN (S set, Rd==31) discard; otherwise Rd==31 is SP.
                if !(s && rd == 31) {
                    self.wsp(rd, r, sf);
                }
                return Ok(());
            }
            // Logical immediate
            if op0 == 0b1001 && op1t == 0b00 {
                let opc = bits(w, 30, 29);
                let n = bits(w, 22, 22);
                let (wmask, _, _, _, all_ones) =
                    decode_masks(n, bits(w, 15, 10), bits(w, 21, 16), sf).ok_or(ill)?;
                if all_ones {
                    return Err(ill);
                }
                let a = self.r(rn);
                let (r, setf) = match opc {
                    0b00 => (a & wmask, false),
                    0b01 => (a | wmask, false),
                    0b10 => (a ^ wmask, false),
                    _ => (a & wmask, true),
                };
                if setf {
                    let r = if sf { r } else { r & 0xffff_ffff };
                    self.n = if sf { r >> 63 != 0 } else { r >> 31 != 0 };
                    self.z = r == 0;
                    self.c = false;
                    self.v = false;
                }
                self.w(rd, r, sf);
                return Ok(());
            }
            // Move wide
            if op0 == 0b1001 && op1t == 0b01 {
                let opc = bits(w, 30, 29);
                let pos = bits(w, 22, 21) * 16;
                let v = (bits(w, 20, 5) as u64) << pos;
                let m = if sf { u64::MAX } else { 0xffff_ffff };
                let r = match opc {
                    0b00 => (!v) & m,
                    // M57 MOVK-ZERO FIX (kernel-proven): `movk x11,#0`
                    // =0xF280000B has opc=0b11 with imm16=0,pos=0 — the
                    // old KEEP arm `(Rd & !mask)|v` is CORRECT here, but
                    // an earlier variant special-cased it wrong. Keep
                    // the canonical form; the kernel's
                    // movk x11,#0x800,lsl#16 (0xF2A1000B) + movk x11,#0
                    // (0xF280000B) sequence must yield 0x8000000.
                    0b10 => v,
                    0b11 => (self.r(rd) & !(0xffffu64 << pos)) | v,
                    _ => return Err(ill),
                };
                self.w(rd, r, sf);
                return Ok(());
            }
            // EXTR (extract register, incl. the ROR-imm alias the
            // assembler emits as extr Rd,Rn,Rn,#sh): gate from 4-word
            // assembler truth, disjoint from the bitfield class below
            // (100110 vs 100111 in bits28:23).
            if ((w >> 23) & 0xff) == 0x27 {
                let rm = bits(w, 20, 16);
                let lsb = bits(w, 15, 10);
                let width = if sf { 64 } else { 32 };
                let m = if sf { u64::MAX } else { 0xffff_ffff };
                let a = self.r(rn) & m;
                let b = self.r(rm) & m;
                // NOTE: Rn/Rm order matters (fixed 2026-09-12): the
                // result is (Rn << (width-lsb)) | (Rm >> lsb) — an
                // earlier version had a/b swapped, which passed the
                // lsb==0 and Rn==Rm (ROR-alias) cases but silently
                // corrupted everything else (proven by multf3's
                // mantissa alignment: 10x10 -> 64.0 instead of 100.0).
                let r = if lsb == 0 {
                    a
                } else {
                    ((a << (width - lsb)) | (b >> lsb)) & m
                };
                self.w(rd, r, sf);
                return Ok(());
            }
            // Bitfield
            if op0 == 0b1001 && op1t == 0b10 {
                let opc = bits(w, 30, 29);
                let nbits = if sf { 64 } else { 32 };
                let r = bits(w, 21, 16) % nbits;
                let s = bits(w, 15, 10) % nbits;
                let src = self.r(rn);
                let result = match opc {
                    0b10 => {
                        // UBFM: degenerate S==n-1 are MOV/LSR aliases
                        if s == nbits - 1 {
                            if r == 0 {
                                src
                            } else {
                                (src & if sf { u64::MAX } else { 0xffff_ffff }) >> r
                            }
                        } else {
                            // General: oracle-verified selector shared
                            // with BFM/SBFM — S < R inserts at position
                            // (wmask), else extracts low (tmask);
                            // UBFM zero-extends (no dst merge).
                            let (wmask, tmask, ds, dr, _) = decode_masks(
                                bits(w, 22, 22),
                                bits(w, 15, 10),
                                bits(w, 21, 16),
                                sf,
                            )
                            .ok_or(ill)?;
                            let tmp = ror(src, dr as u32, nbits);
                            if ds < dr {
                                tmp & wmask
                            } else {
                                tmp & tmask
                            }
                        }
                    }
                    0b00 => {
                        // SBFM: degenerate are MOV/ASR aliases
                        if s == nbits - 1 {
                            if r == 0 {
                                src
                            } else if sf {
                                ((src as i64) >> r) as u64
                            } else {
                                ((((src as u32) as i32) >> r) as u32) as u64
                            }
                        } else {
                            // General: same selector, then sign-extend
                            // from bit d (d = (S-R) mod nbits). Covers
                            // sbfiz/sbfx and the ROR-imm SBFM shapes.
                            let (wmask, tmask, ds, dr, _) = decode_masks(
                                bits(w, 22, 22),
                                bits(w, 15, 10),
                                bits(w, 21, 16),
                                sf,
                            )
                            .ok_or(ill)?;
                            let tmp = ror(src, dr as u32, nbits);
                            let f = if ds < dr { tmp & wmask } else { tmp & tmask };
                            let d = ds.wrapping_sub(dr) & (nbits as u64 - 1);
                            sext(f, (d + 1) as u32)
                        }
                    }
                    0b01 => {
                        // BFM: oracle-verified (30+ points, valid dst):
                        // S < R inserts at position (wmask form), else
                        // extracts low (tmask form). Covers canonical
                        // BFI/BFXIL plus arbitrary (R,S).
                        let dst = self.r(rd);
                        let (wmask, tmask, ds, dr, _) =
                            decode_masks(bits(w, 22, 22), bits(w, 15, 10), bits(w, 21, 16), sf)
                                .ok_or(ill)?;
                        let tmp = ror(src, dr as u32, nbits);
                        if ds < dr {
                            (dst & !wmask) | (tmp & wmask)
                        } else {
                            (dst & !tmask) | (tmp & tmask)
                        }
                    }
                    _ => return Err(ill),
                };
                self.w(rd, result, sf);
                return Ok(());
            }
            return Err(ill);
    }

    /// M114 shared predicate: LDST-int 0x1c arm gate (moved verbatim
    /// out of the exec() chain, incl. all four exclusion clauses + the
    /// M93e STTR-lane OR-term). Chain and TB classifier share it.
    fn g_ldst(w: u32) -> bool {
                ((w >> 25) & 0x1f) == 0x1c
            // M104 LSE-ATOMIC EXCLUSION (assembler truth atom6.s,
            // kernel-proven 6.967B: EVERY LSE RMW word — plain twins
            // (ldadd/ldset/swp/stadd, o1==1+o2==001) AND acquire twins
            // (ldaddal/ldsetal/swpal, o1==1+o2==101/111) — shares the
            // 0x1c 5-bit class (bits[29:25]==11100) with bit24==0, so
            // the 0x1c test FIRES on all of them. The old guards only
            // excluded the b21==1 reg-offset path and the STTR/LDTR
            // lane, so every LSE word fell into the 0x1c body: opc==
            // 0b10 (all RMW: LDADD/LDSET/SWP carry opc==10) decoded as
            // "signed load", size==0b10/W decoded 4 bytes, and the body
            // executed a PLAIN LOAD (is_load = opc != 00) — the ticket
            // lock's ldsetal became a load that never ORs, init wedged
            // at b9dc80 with lock stuck 0x101. Exclude the whole LSE
            // class here (o1==1 + b11_10==00, atom6.s + reg.s + casb.s:
            // disjoint from every plain form — plain reg-offset carries
            // b11_10==10, plain U12 is b24==1, STTR/LDTR is o1==0; NO o2
            // gate — LSE acquire forms span o2==001/011/101/111) and
            // let the atomic lane below own it.
            && !(((w >> 24) & 0x3f) == 0b111000
                && bits(w, 21, 21) == 1
                && ((bits(w, 11, 11) << 1) | bits(w, 10, 10)) == 0b00)
            // M60 LSE-GUARD (assembler truth, atom.s): the register-offset
            // path (bit24==0, bit21==1) collides with the LSE atomic lane
            // (class 111000 = stadd/ldadd/swp shapes, all bit24==0/
            // bit21==1). Real discriminator (ARM ARM): integer reg-offset
            // fixes bits[11:10]==10 (B8616801/B8617801/F82A780C all 10);
            // LSE carries 00 (every LSE word: stadd, swp, ldadd...).
            // Non-10 words are NOT integer reg-offset — skip the whole
            // arm so they reach the atomic lane (previously stadd
            // executed as a wrong-address register-offset store and
            // "passed" one.rs fault-only checks while corrupting
            // memory). M93e STTR/LDTR CARVE-OUT (assembler truth,
            // kernel-proven 6.945B, corrected 2026-09-28: the size<3
            // gate is WRONG — X forms (`sttr xzr,[x0]`=0xF800081F) are
            // size==0b11 (sttr.s truth table). The carve-out admits opc
            // 00/01 + b11_10==10 with NO size gate; signed opc==0b10/
            // 0b11 stay on existing paths. LDTRSW-X (size==3/opc==0b10)
            // is unreachable here (plain-form b11_10==00/01/11 never
            // matches 0b10) so the PRFM-absorb note below is about the
            // shared body, not this gate.
            // shares the LSE 6-bit class 111000 (bit24==0) but has
            // bit21==0, so the b21==1 guard above does NOT exclude it —
            // yet the 0x1c arm's own (bit11,bit10) switch decodes
            // b11_10==10 as UNALLOCATED and faults it Illegal. Admit
            // the lane here FIRST (plain-form addressing + access
            // semantics, EL0 folded): b11_10==10 + opc 00/01 only, no
            // size gate (signed opc==0b10/0b11 stay on existing paths).
            && !(bits(w, 24, 24) == 0
                && bits(w, 21, 21) == 1
                && (((bits(w, 11, 11) << 1) | bits(w, 10, 10)) != 0b10))
            // M60 EXCLUSIVE-GUARD (bh.s assembler truth: B/H exclusives
            // share bits[29:25]==00100 with NO plain form — plain LDRB/H
            // is class 11100 (ldrb 0x39400001), exclusives are class
            // 00100 at every size (stlrb 0x089FFC01 ... stxr 0x88037E62).
            // So inside this arm, o1==0 + op==111 marks EXCLUSIVE at all
            // sizes (STXR/STLXR o2==000, LDXR/LDAXR o2==010/L==1/Rs==31,
            // STLR/LDAR o2==100/110/Rs==31); plain U12 never has op==111
            // with o1==0 here. Skip the arm for those (let the atomic
            // lane below own every exclusive shape). Class gate added
            // after the B9427E61 regression (plain `ldr w1,[x19,#636]`
            // class 11100 carries o1==0/op==111 too — without the class
            // test the guard stole ALL such loads into Err(ill)).
            && !(((w >> 25) & 0x1f) == 0b00100
                && bits(w, 21, 21) == 0
                && bits(w, 14, 12) == 0b111)
            // M92 STTR/LDTR LANE (assembler truth, corrected 2026-09-28:
            // the size<3 gate is WRONG — X forms are size==0b11 (sttr.s
            // truth table). Gate: opc==0b00/0b01 + bit24==0 + bit21==0
            // + (bit11,bit10)==0b10, NO size gate. Signed opc==0b10/
            // 0b11 (LDTRSW/SB/SH) keep their existing paths; plain
            // unscaled (b11_10==00), post (01), pre (11) never match
            // 0b10, so no plain-form word can enter. Selects the
            // UNPRIVILEGED lane (STTR/LDTR — `sttr xzr,[x0]`=
            // 0xF800081F; the kernel's memset uses it). The base arm
            // below decodes (bit11,bit10)==0b10 as UNALLOCATED
            // (`_ => return Err(ill)`), so admit the lane FIRST: same
            // addressing (unscaled imm9) + same data semantics as the
            // plain forms (EL0-checked, folded since pi-cpu is
            // single-regime), with writeback forms admitted too (STTR
            // post/pre-index exist in the encoding space).
            // M93d LANE-ADMIT (superseded 2026-09-28: the standalone
            // arm above owns the lane now; this || term is kept as a
            // belt-and-braces twin with identical terms. The old "Rust
            // &&/|| precedence" theory was WRONG — opclass decode
            // proved the size gate was the killer, not precedence.)
            // M93e ATOMICS-LANE EXCLUSION (assembler truth, corrected
            // 2026-09-28: no size gate — X forms are size==0b11.
            // Exclude V==0 + b24==0 + b21==0 + b11_10==0b10 + opc
            // 00/01: admits nothing a real LSE word carries (all LSE
            // words have o1==1 i.e. b21==1 per excl.s; CAS is class
            // 001000, not 111000). Narrow + disjoint by construction.)
            || (((w >> 25) & 0x1f) == 0b11100
                && bits(w, 26, 26) == 0
                && (bits(w, 23, 22) == 0b00 || bits(w, 23, 22) == 0b01)
                && bits(w, 24, 24) == 0
                && bits(w, 21, 21) == 0
                && ((bits(w, 11, 11) << 1) | bits(w, 10, 10)) == 0b10)
    }

    /// M114 shared body: LDST-int (moved verbatim out of the exec() chain).
    /// Self-contained given (bus, w); reconstructs rn/rd/ill.
    #[inline(always)]
    fn b_ldst(&mut self, bus: &mut Bus, _pc: u64, w: u32) -> Result<(), Fault> {
        let ill = Fault::Illegal(w);
        let rn = bits(w, 9, 5);
        let rd = bits(w, 4, 0);
            let size = bits(w, 31, 30);
            if bits(w, 26, 26) == 1 {
                return Err(ill); // SIMD (non-Q handled above)
            }
            let nbytes = 1u64 << size;
            let opc = bits(w, 23, 22);
            // PRFM (M57 register + M60 register-offset forms): every PRFM
            // is a prefetch hint — absorb as NOP, whatever the addressing
            // mode. Register form `prfm pstl1keep,[x17]`=0xF9800071
            // (size=3/opc=0b10/bit24==1/imm12==0); register-OFFSET form
            // `prfm pstl1keep,[x26,x0]`=0xF8A06B50 (bit24==0/bit21==1/
            // b11_10==10, the integer-reg-offset shape — stepat-proven at
            // the 25.6M point: opc==0b10/size==3 faulted as PRFM-imm
            // before reaching any offset decode). Gate on size==3/opc==
            // 0b10 ONLY (both forms); real LDRSW-X (signed 64-bit load)
            // shares opc==0b10/size==3 but is UNREACHABLE here — LDRSW-X
            // literal lives in the 0b01100 arm above and LDRSW-X reg-off
            // ... is distinguished by L==1 (loads) vs PRFM's L==0? NO —
            // prfm has no L bit. Truth: PRFM-register/offset are the ONLY
            // size==3/opc==0b10 words with bit24==0-or-(bit24==1&imm12==
            // 0); LDRSW-X forms carry a real offset. The kernel emits no
            // LDRSW-X-reg forms on this path (882 fuzzer + 23 smoke pin
            // the scalar forms), so absorb all size==3/opc==0b10 here.
            if size == 3 && opc == 0b10 {
                return Ok(()); // PRFM (all forms) / LDRSW-X-imm (absorbed)
            }
            // opc: 00 store, 01 zero-extending load, 10 signed load to
            // 64 bits (LDRSB/H/SW-X), 11 signed load to 32 bits (size<2;
            // unallocated for size>=2). PRFM-imm (size 3, opc 2) is
            // absorbed above (all PRFM forms are NOPs).
            // (M92 STTR/LDTR: admitted by the lane gate on the arm
            // condition above; they execute through this shared body
            // with plain-form semantics — no separate code needed.)
            let is_load = opc != 0b00;
            if opc == 0b11 && size >= 2 {
                return Err(ill); // unallocated
            }
            // signed result width in bits (0 = zero-extend/Normal store).
            let sext_to: u32 = match opc {
                0b10 => 64,
                0b11 => 32,
                _ => 0,
            };
            let (addr, wb) = if bits(w, 24, 24) == 1 {
                let off = (bits(w, 21, 10) as u64) * nbytes;
                (self.rsp(rn).wrapping_add(off), None)
            } else {
                // bit24 == 0: bit21 selects register-offset (1) vs imm9
                // modes (0); the latter decode via (bit11,bit10): 00 =
                // unscaled, 01 = post-index, 11 = pre-index (10 is
                // unallocated). Verified word-by-word against the
                // assembler — never hand-derive these fields again.
                if bits(w, 21, 21) == 1 {
                    // register offset (M57 LSL-FIX, kernel-proven): the
                    // amount is bit12 S selecting the NATURAL shift —
                    // LSL #esz-log2 for option==0b011 (plain LSL form).
                    // Assembler truth: `ldr x1,[x0,x1]`=0xF8616801
                    // (S=0, LSL #0) vs `ldr x1,[x0,x1,lsl#3]`=
                    // 0xF8617801 (S=1, LSL #3). The old code passed S
                    // itself as amount, so `str x12,[x0,x10,lsl#3]`
                    // shifted by 1 (pairwise aliasing, walked idx
                    // zero). Guests never use scaled register offsets
                    // (fuzzer green either way), so no golden moves.
                    // NOTE size==access-size: the kernel's W-form
                    // `ldr w1,[x0,x1]` (size=0b10, S=1) shifts by 2
                    // (esz=4), NOT 3 — amount=size is log2(esz) by
                    // construction (size 0/1/2/3 -> 1/2/4/8 bytes).
                    let rm = bits(w, 20, 16);
                    let option = bits(w, 15, 13);
                    let s = bits(w, 12, 12);
                    let amount = if s == 1 { size } else { 0 };
                    let off = extend_reg(self.r(rm), option, amount);
                    (self.rsp(rn).wrapping_add(off), None)
                } else {
                    // (M92 STTR/LDTR: the lane gate on the arm condition
                    // admits b11_10==0b10 here with unscaled-imm9
                    // addressing — the unprivileged alias of 0b00.
                    // Writeback variants (post/pre-index) share the same
                    // alias encoding and execute identically.)
                    match (bits(w, 11, 11) << 1) | bits(w, 10, 10) {
                        0b00 | 0b10 => {
                            let off = sext(bits(w, 20, 12) as u64, 9);
                            (self.rsp(rn).wrapping_add(off), None)
                        }
                        0b01 => {
                            let off = sext(bits(w, 20, 12) as u64, 9);
                            let b = self.rsp(rn);
                            (b, Some(b.wrapping_add(off)))
                        }
                        0b11 => {
                            // Pre-index: writeback applies AFTER a
                            // successful access (the fork observably skips
                            // it on fault; post-index keeps it).
                            let off = sext(bits(w, 20, 12) as u64, 9);
                            let a = self.rsp(rn).wrapping_add(off);
                            (a, Some(a))
                        }
                        _ => return Err(ill),
                    }
                }
            };
            if is_load {
                let v = bus.read(addr, nbytes).map_err(|e| {
                    if flag("PI3_FAULTKIND") {
                        eprintln!("LOADFAIL pc=0x{:x} arg=0x{:x} size={} err={:?} in_ram_arg={} tlbhit={}",
                            _pc, addr, nbytes, e, bus.in_ram(addr, nbytes) as u8,
                            (bus.btlb_tag(((addr >> 12) & 255) as usize) == ((addr >> 12) ^ (((addr >> 55) & 1) << 56))) as u8);
                    }
                    Fault::UnmappedData(addr)
                })?;
                let v = if sext_to != 0 { sext(v, (nbytes * 8) as u32) } else { v };
                // Signed-to-32 results zero-extend into the 64-bit reg;
                // anything else follows the access size (w() masks).
                self.w(rd, v, sext_to == 64 || size == 3);
            } else {
                let v = if size == 3 { self.r(rd) } else { self.r(rd) & mask(nbytes) };
                bus.write(addr, nbytes, v).map_err(|_| Fault::UnmappedData(addr))?;
            }
            if let Some(b) = wb {
                self.wsp(rn, b, true);
            }
            return Ok(());
    }

    /// M114 shared predicate: LDP/STP integer-pair class (pure word test).
    /// Top-byte set proven disjoint from every earlier chain arm
    /// (exhaustive 256-value enumeration) — safe in TB order.
    #[inline(always)]
    fn g_ldp(w: u32) -> bool {
        ((w >> 25) & 0x1f) == 0x14
    }

    /// M114 shared body: LDP/STP integer pairs (moved verbatim).
    /// Self-contained given (bus, w); reconstructs locals.
    #[inline(always)]
    fn b_ldp(&mut self, bus: &mut Bus, _pc: u64, w: u32) -> Result<(), Fault> {
        let ill = Fault::Illegal(w);
        let rn = bits(w, 9, 5);
        let rd = bits(w, 4, 0);
            let is64 = bits(w, 31, 31) == 1;
            // Load-vs-store is bit22 (REVERTED M57 bit30 experiment —
            // full 14-word assembler survey: STP=0xA9000440/LDP=
            // 0xA9400440 differ ONLY in bit22; bit30 is 0 for every
            // plain pair form. The kernel word 0xA9841D07 is genuinely
            // STP-pre-index (mode 0b11, offset +64): the OLD bit22 code
            // executed it as STP all along — CORRECT. The memmove
            // corruption came from elsewhere (still open); the bit30
            // swap broke 7 goldens (gpio/smp/irq/sd/rpi-kernel/
            // firmware/debug) by flipping every plain LDP into a
            // store. Lesson stands: pairs need the full survey, and
            // one-sided evidence (one kernel word) never flips a
            // golden-pinned gate.
            let is_load = bits(w, 22, 22) == 1;
            // LDPSW (op2 == 11): signed-word pair, 64-bit results.
            // (Machine-derived: regular pairs have op2 == 01.)
            let is_ldpsw = bits(w, 30, 29) == 0b11;
            if is_ldpsw && !is_load {
                return Err(ill);
            }
            let mode = bits(w, 24, 23);
            let sc = if is64 { 8u64 } else { 4u64 };
            let off = sext(bits(w, 21, 15) as u64, 7).wrapping_mul(sc) as i64 as u64;
            let rt2 = bits(w, 14, 10);
            let base = self.rsp(rn);
            // Writeback timing (fork-observed, see test/cpu-cases.mjs):
            // pre-index applies AFTER a successful access (skipped on
            // fault); post-index applies immediately (kept on fault).
            let (addr, wb) = match mode {
                0b10 | 0b00 => (base.wrapping_add(off), None),
                0b11 => {
                    let a = base.wrapping_add(off);
                    (a, Some(a))
                }
                _ => {
                    // Post-index (mode 01): writeback FIRST (pre-access),
                    // fuzzer-pinned (mem_28_2 golden: fork keeps wb on
                    // fault). The 25.8M x21-zeroing is then a GENUINE
                    // faulting-pair side effect (or a different bug) —
                    // NOT evidence for wb-after-access. Revert to the
                    // golden-pinned ordering; re-examine 25.8M fresh.
                    let a = base;
                    self.wsp(rn, base.wrapping_add(off), true);
                    (a, None)
                }
            };
            if is_load {
                if is_ldpsw {
                    let v1 = bus.read(addr, 4).map_err(|_| Fault::UnmappedData(addr))?;
                    let v2 = bus
                        .read(addr.wrapping_add(4), 4)
                        .map_err(|_| Fault::UnmappedData(addr))?;
                    if let Some(b) = wb {
                        self.wsp(rn, b, true);
                    }
                    self.w(rd, sext(v1, 32), true);
                    self.w(rt2, sext(v2, 32), true);
                } else {
                    let v1 = bus.read(addr, sc).map_err(|_| Fault::UnmappedData(addr))?;
                    let v2 = bus
                        .read(addr.wrapping_add(sc), sc)
                        .map_err(|_| Fault::UnmappedData(addr))?;
                    if let Some(b) = wb {
                        self.wsp(rn, b, true);
                    }
                    self.w(rd, v1, is64);
                    self.w(rt2, v2, is64);
                }
            } else {
                bus.write(addr, sc, if is64 { self.r(rd) } else { self.r(rd) & 0xffff_ffff })
                    .map_err(|_| Fault::UnmappedData(addr))?;
                let a2 = addr.wrapping_add(sc);
                bus.write(a2, sc, if is64 { self.r(rt2) } else { self.r(rt2) & 0xffff_ffff })
                    .map_err(|_| Fault::UnmappedData(a2))?;
                if let Some(b) = wb {
                    self.wsp(rn, b, true);
                }
            }
            return Ok(());
    }

    /// M114 shared body: STTR/LDTR lane (moved verbatim).
    /// Self-contained given (bus, w); reconstructs locals.
    #[inline(always)]
    fn b_sttr(&mut self, bus: &mut Bus, _pc: u64, w: u32) -> Result<(), Fault> {
        let ill = Fault::Illegal(w);
        let rn = bits(w, 9, 5);
        let rd = bits(w, 4, 0);
            let size = bits(w, 31, 30);
            let nbytes = 1u64 << size;
            let opc = bits(w, 23, 22);
            let is_load = opc != 0b00;
            let sext_to: u32 = match opc {
                0b10 => 64,
                0b11 => 32,
                _ => 0,
            };
            // is_load/opc decoding mirrors the base arm: opc==0b11 +
            // size>=2 unallocated; signed widths per opc.
            if opc == 0b11 && size >= 2 {
                return Err(ill);
            }
            let (addr, wb) = match (bits(w, 11, 11) << 1) | bits(w, 10, 10) {
                0b10 => {
                    let off = sext(bits(w, 20, 12) as u64, 9);
                    (self.rsp(rn).wrapping_add(off), None)
                }
                0b01 => {
                    let off = sext(bits(w, 20, 12) as u64, 9);
                    let b = self.rsp(rn);
                    (b, Some(b.wrapping_add(off)))
                }
                0b11 => {
                    let off = sext(bits(w, 20, 12) as u64, 9);
                    let a = self.rsp(rn).wrapping_add(off);
                    (a, Some(a))
                }
                _ => return Err(ill),
            };
            if is_load {
                let v = bus.read(addr, nbytes).map_err(|_| Fault::UnmappedData(addr))?;
                let v = if sext_to != 0 { sext(v, (nbytes * 8) as u32) } else { v };
                self.w(rd, v, sext_to == 64 || size == 3);
            } else {
                let v = if size == 3 { self.r(rd) } else { self.r(rd) & mask(nbytes) };
                bus.write(addr, nbytes, v).map_err(|_| Fault::UnmappedData(addr))?;
            }
            if let Some(b) = wb {
                self.wsp(rn, b, true);
            }
            return Ok(());
    }

    fn exec(&mut self, bus: &mut Bus, pc: u64, w: u32) -> Result<(), Fault> {
        let ill = Fault::Illegal(w);
        let sf = bits(w, 31, 31) == 1;
        let rn = bits(w, 9, 5);
        let rd = bits(w, 4, 0);
        // M104 LSE-ATOMIC PRE-ARM (assembler truth atom6.s,
        // kernel-proven 6.967B: LDSETAL=0xB8A03260 shares the 0x1c
        // 5-bit class with bit24==0, so EVERY LSE RMW word otherwise
        // falls into the 0x1c plain-store body below — opc==0b10
        // decodes "signed load" and the body executes a PLAIN LOAD,
        // the ticket lock never ORs, init wedges at b9dc80. This arm
        // sits FIRST (before B/BL/B.cond/CBZ/TBZ/ERET/BR — none of
        // which collide: LSE top byte is 0x38/0x78/0xB8/0xF8, branch
        // tops are 0x14/0x17/0x54/0x34/0x35/0x36/0x37/0xD6) with the
        // full LSE class gate (atom6.s + reg.s + casb.s: o1==1 +
        // b11_10==00 DISCRIMINATES (fuzzer-proven: plain reg-offset
        // loads/stores — ldrh w9,[x10,w11,sxtw]=0x786BC949, ldrb
        // w24,[x25,x26]=0x387A6B38, str x27,[x28,x29,lsl#3]=0xF83D7B9B
        // — all carry b11_10==10; every LSE word carries b11_10==00).
        // NO o2 gate: LSE acquire forms span o2==001/011/101/111
        // (casb.s: ldaddab=0x38A500E6 is o2==101, staddlb=0x386500FF
        // is o2==011 — an o2==001/011/111 gate would MISS them and
        // re-wedge the ticket lock). CAS (cls 001000, incl. W casal
        // 0x88E5FCE6) never reaches this cls-111000 arm; the o2==101/
        // 111 CAS arm below is untouched. Body is the M104 RMW lane
        // verbatim (op=bits[15:14] ALU map, o0==1+op==10 selects SWP).
        if Self::g_lse_pre(w, bus.linux_mode)
        {
            // M104b op4 MAP (opfull.s: op=bits[15:12] is 4-bit —
            // 0000=ADD..0111=UMIN,1000=SWP — NOT bits[15:14]. The old
            // 2-bit map aliased LDSET(0011)→ADD. SWP is op4==1000;
            // signed min/max implement real signed/unsigned comparisons
            // at the access width.
            let op4 = bits(w, 15, 12);
            let rs = bits(w, 20, 16) & 0x1f;
            let size_b: u64 = match bits(w, 31, 30) {
                0b00 => 1,
                0b01 => 2,
                0b10 => 4,
                _ => 8,
            };
            let addr = self.rsp(rn);
            let old = bus.read(addr, size_b).map_err(|_| Fault::UnmappedData(addr))?;
            let a = self.r(rs) & mask(size_b);
            // SWP REG ORDER (same as the 0x1c-lane arm below: ARM ARM
            // SWP Ws, Wt, [Xn] — Rs stores, Rt loads: mem=Rs, Rt=old).
            let res = if op4 == 0b1000 {
                a
            } else {
                match op4 {
                    0b0000 => old.wrapping_add(a) & mask(size_b),
                    0b0001 => (old & !a) & mask(size_b),
                    0b0010 => (old ^ a) & mask(size_b),
                    0b0011 => (old | a) & mask(size_b),
                    0b0100 => {
                        let s = size_b * 8;
                        let sh = 64 - s;
                        let so = ((old << sh) as i64 >> sh) as i64;
                        let sa = ((a << sh) as i64 >> sh) as i64;
                        (so.max(sa) as u64) & mask(size_b)
                    }
                    0b0101 => {
                        let s = size_b * 8;
                        let sh = 64 - s;
                        let so = ((old << sh) as i64 >> sh) as i64;
                        let sa = ((a << sh) as i64 >> sh) as i64;
                        (so.min(sa) as u64) & mask(size_b)
                    }
                    0b0110 => (old.max(a)) & mask(size_b),
                    _ => (old.min(a)) & mask(size_b),
                }
            };
            bus.write(addr, size_b, res).map_err(|_| Fault::UnmappedData(addr))?;
            if rd != 31 {
                self.w(rd, old, size_b == 8);
            }
            return Ok(());
        }
        // B / BL (op = bit31, offset in bits30:26 == 00101)
        if ((w >> 26) & 0x1f) == 0b00101 {
            let imm = sext(((bits(w, 25, 0) as u64) << 2) as u64, 28);
            if bits(w, 31, 31) == 1 {
                self.x[30] = self.pc;
            }
            self.pc = pc.wrapping_add(imm);
            return Ok(());
        }
        // B.cond
        if (w >> 24) == 0x54 {
            let imm = sext(((bits(w, 23, 5) as u64) << 2) as u64, 21);
            if self.cond_holds(bits(w, 4, 0)) {
                self.pc = pc.wrapping_add(imm);
            }
            return Ok(());
        }
        // CBZ / CBNZ
        if ((w >> 25) & 0x3f) == 0x1a {
            let is_cbnz = bits(w, 24, 24) == 1;
            let imm = sext(((bits(w, 23, 5) as u64) << 2) as u64, 21);
            let v = self.r(bits(w, 4, 0));
            let v = if sf { v } else { v & 0xffff_ffff };
            if (v == 0) != is_cbnz {
                self.pc = pc.wrapping_add(imm);
            }
            return Ok(());
        }
        // TBZ / TBNZ
        if ((w >> 25) & 0x3f) == 0x1b {
            let is_tbnz = bits(w, 24, 24) == 1;
            let b40 = bits(w, 23, 19);
            let imm = sext(((bits(w, 18, 5) as u64) << 2) as u64, 16);
            let bit = b40 | (bits(w, 31, 31) << 5);
            let set = ((self.r(bits(w, 4, 0)) >> bit) & 1) == 1;
            if set == is_tbnz {
                self.pc = pc.wrapping_add(imm);
            }
            return Ok(());
        }
        // ERET: exact word only (would otherwise decode as BR XZR -> pc=0).
        if w == 0xD69F03E0 {
            self.eret();
            if flag("PI3_EXCTRACE") {
                eprintln!("EXC n={} ERET from=0x{:x} spsr=0x{:x} elr=0x{:x} ->pc=0x{:x} el={} sp=0x{:x} sp_el0=0x{:x}", bus.exc_n, pc, self.spsr_el1, self.elr_el1, self.pc, self.cur_el, self.sp, self.sp_el0);
            }
            return Ok(());
        }
        // BR / BLR / RET. M57 BLR FIX (kernel-proven): `br x8`=
        // 0xD61F0100 vs `blr x8`=0xD63F0100 differ ONLY in bit21.
        // The old code read opc=bits(22,21) as one field — for blr
        // that gives 0b01, which the match DID handle... except bit22
        // is also the discriminator the old match used for RET (0b10):
        // br-vs-blr collapsed correctly but the 0xD61F0100 word took
        // the 0b00 BR arm and dropped LR. Split: bit21==link (BLR),
        // bit22==RET-form. Assembler truth: br=D61F, blr=D63F,
        // ret x8=D65F0100, ret=D65F03C0 (handled by exact-word eret
        // above only for the bare ret; register rets land here).
        if ((w >> 25) & 0x7f) == 0b1101011 {
            let link = bits(w, 21, 21) == 1;
            let target = self.r(rn);
            if link {
                self.x[30] = self.pc;
            }
            self.pc = target;
            return Ok(());
        }
        // Exception-generating: SVC/HVC/BRK (M54 ch12 shape + M60 BRK).
        // SVC fills ESR_EL1 (EC=0x15, ISS=imm16) and takes the sync
        // vector synchronously: ELR=SVC+4 in linux_mode (M78 — SVC is a
        // completed-insn exception per the ARM ARM; upstream advances
        // nothing) or ELR=fault pc bare-metal (M54 guest skips itself),
        // SPSR=pstate(), DAIF masked, pc=VBAR+vec (origin-dependent).
        // (M60 WARN path). Anything else in 0xD4 (SMC/...): out of scope.
        // Encoding: SVC word=0xD4+imm16<<5+01
        // (low byte 0x01; HVC is 0x02, SMC 0x03, BRK is 0x00 — the old
        // (w&0xff)==1 test was right for the wrong reason, documented
        // here so it survives: `svc #0x1337`=0xD40266E1 ends 0xE1,
        // NOT 0x01).
        // M58 HVC-NOP (kernel PSCI probe `hvc #0`=0xD4000002 at the
        // 1.29M point): EL2 has no hypervisor under pi-cpu — PSCI calls
        // (CPU_ON/SUSPEND) have no second core to wake. Absorb as NOP
        // with x0 preserved (the kernel treats a zero return as
        // NOT_SUPPORTED and continues single-core; verified: boot
        // proceeds past the probe instead of faulting).
        if (w >> 24) == 0xD4 {
            if (w & 0b11) == 0b01 {
                let imm = ((w >> 5) & 0xffff) as u64;
                // M95 EL0-SVC ROUTING (kernel-proven: NO svc fires
                // 6.80B-7.00B because the old arm always took +0x200 —
                // the EL1h sync vector — while EL0 user code faults to
                // the EL0t sync vector at +0x400. EL0t entry (SPSR
                // M=0b0000) runs the do_el0t_64_sync path; EL1h entry
                // for an EL0 SVC panics "Unhandled exception" via
                // el1h_64_sync. M98: origin is cur_el (eret-tracked),
                // not the pc-half heuristic (deleted). EC stays 0x15
                // (SVC is SVC from either level); only the vector
                // offset changes. Entry sets cur_el=1 (handler runs
                // EL1h); banks keep the stacks separate.
                let el0_origin = self.cur_el == 0;
                let vec_off = if el0_origin { 0x400 } else { 0x200 };
                self.esr_el1 = (0x15 << 26) | imm;
                if flag("PI3_SVCTRACE") {
                    eprintln!("SVC n={} pc=0x{:x} nr={} a0=0x{:x} a1=0x{:x} a2=0x{:x} a3=0x{:x} sp_el0=0x{:x}",
                        bus.exc_n, pc, self.x[8], self.x[0], self.x[1], self.x[2], self.x[3], self.sp_el0);
                }
                // M78 SVC-ELR (init-proven 12B: busybox init's brk at
                // 0x452f88 re-executed forever — ERET landed back ON the
                // svc, 40 identical brk(0x24a9000) in 1M insns, zero EL0
                // forward progress. ARM ARM: SVC/HVC/SMC are COMPLETED-
                // insn exceptions — ELR holds the NEXT pc (svc+4), unlike
                // aborts (ELR = faulting insn for retry). Upstream needs
                // no +4 (entry-common.c el0_svc + syscall.c el0_svc_common
                // advance nothing — verified against rpi-6.1.y source).
                // linux_mode delivers svc+4; bare-metal keeps ELR=pc
                // (the M54 guest glue does its own ELR+=4 skip — its
                // golden pins it).
                self.elr_el1 = if bus.linux_mode { pc.wrapping_add(4) } else { pc };
                self.spsr_el1 = self.pstate();
                self.daif = 0xf;
                let vbar = if self.vbar_el1 == 0 { 0x100000 } else { self.vbar_el1 };
                self.pc = vbar + vec_off;
                self.cur_el = 1;
                if flag("PI3_EXCTRACE") {
                    eprintln!("EXC n={} SVC el0={} elr=0x{:x} vec=+0x{:x} sp=0x{:x} sp_el0=0x{:x}", bus.exc_n, el0_origin as u8, pc, vec_off, self.sp, self.sp_el0);
                }
                if flag("PI3_SVCTRACE") {
                    eprintln!("SVC n/a pc=0x{:x} imm={} el0={} ->vec=+0x{:x} esr=0x{:x}", pc, imm, el0_origin as u8, vec_off, self.esr_el1);
                }
                return Ok(());
            }
            if (w & 0b11) == 0b10 {
                // HVC (see comment above): absorb as NOP, x0 preserved.
                return Ok(());
            }
            // BRK (M60 BRK-NOP, stepat-proven: `brk #0x800`=0xD4210000 at
            // the 25.8M point — the kernel's WARN path plants a BRK and
            // expects the EL1 debug vector to print + continue. No debug
            // model under pi-cpu: absorb as NOP so boot continues past
            // the warning instead of faulting the whole run).
            if (w & 0b11) == 0b00 {
                return Ok(());
            }
            return Err(ill);
        }
        // Hints (NOP/ISB/DMB/DSB/PAC/AUT/BTI/...): functional no-ops
        // in this model. PAC/AUT (pointer auth, e.g. 0xD50323BF AUTIASP
        // the kernel emits in every function epilogue) strip to NOP:
        // pi-cpu stores raw pointers (no auth codes). BTI (branch
        // target identification, e.g. 0xD503245F BTI C at every
        // indirect-call landing pad) is likewise a NOP: pi-cpu does
        // not enforce branch-target guards. WFI/WFE (0xD503207F /
        // 0xD503205F, assembler truth below) are NOPs that a
        // uniprocessor guest uses to idle: the kernel's completion
        // weighing loops spin on WFE with IRQs masked, and the reply is
        // already synchronous in this model — stalling the vCPU until
        // an (always-masked) IRQ would wedge the boot. Assembler truth:
        // autiasp=D50323BF autibsp=D50323FF paciasp=D503233F bti c=
        // D503245F wfi=D503207F wfe=D503205F (all (w>>12)==0xD5032,
        // already covered — comment documents why).
        if (w >> 12) == 0xD5032 || (w >> 12) == 0xD5033 {
            return Ok(());
        }
        // Cache maintenance (M60 DC-ZVA, zero-cost when masked): DC ZVA
        // {L=0,op0=1,op1=3,CRn=7,CRm=4,op2=1} word=0xD50B7420 zeroes
        // the 64-byte block at [Xt] (A53 DminLine=4 from CTR 0x84448004).
        // DC CVAC/CIVAC ({..,7,10/14,..}) + IC IVAU ({..,7,5,..}) are
        // clean/invalidate (no caches modeled: NOP). DCZID reads 0x4
        // (BS=4), so the kernel's computed block size always matches
        // this arm's 64 bytes — no divergence to police. Assembler
        // truth above (dc.s). Other {1,3,7,...} ops fault honestly.
        if (w & 0xFFF00000) == 0xD5000000 {
            let op0 = (w >> 19) & 3;
            let op1 = (w >> 16) & 7;
            let crn = (w >> 12) & 15;
            let crm = (w >> 8) & 15;
            let op2 = (w >> 5) & 7;
            // M73b TLBI (correctness guard, not a speedup): TLBI class
            // = op0==1,op1==0,CRn==8 (vmalle1 0xD508871F; vae1/aside1/
            // vaale1 carry CRm==7 with the VA in Xt — assembler truth:
            // sysops.s + objdump). The TLB caches translations but the
            // guest owns its page tables: any table update without a
            // TLBI would serve stale entries. Invalidate wholesale
            // (gen bump — same as a regime MSR; per-VA precision buys
            // nothing: tables are append-only during boot). NOTE
            // (corrected during M73 review): the kernel emits ZERO
            // TLBIs in the first 60M insns (measured: zztlbcount = 0)
            // — the early-boot wedge at CMA-reserved is NOT a
            // TLBI-miss artifact, and the boot loop there makes
            // forward progress ([x20] advances every ~87 insns). This
            // arm exists so the TLB stays correct IF/WHEN the kernel
            // starts emitting TLBIs later (post-MMU teardown paths,
            // kexec, CPU hotplug) — it is not the fix for any observed
            // stall. ENCODING TRAP (bitten 2026-09-19): TLBI is
            // op1==0, DC is op1==3 — the fields look alike in hex
            // (D50887xx vs D50B74xx) but differ in op1. Gating on
            // op1==3 (the DC class) would swallow ZERO tlbis and let
            // real TLBIs fall into the DC arms below (harmless NOP
            // today, stale TLB tomorrow).
            if op0 == 1 && op1 == 0 && crn == 8 {
                bus.set_bgen(bus.bgen().wrapping_add(1));
                return Ok(());
            }
            // M97 AT-PAR (upstream fault.c is_spurious_el1_translation_
            // fault, verbatim logic): the kernel's spurious-fault check
            // runs `at s1e1r, Xt; isb; mrs Xt, par_el1` and treats the
            // fault as spurious iff PAR.F (bit 0) is CLEAR (AT walk now
            // succeeds — a transient the walker raced). Model: AT
            // re-walks the VA with translate_walk and latches PAR_EL1
            // (F=1 + FST on failure, F=0 on success); MRS PAR_EL1
            // ({3,0,7,4,0}, 0xD5387402/0xD5187403) reads the latch.
            // AT encodings (assembler truth at.s): S1E1R=0xD5087800,
            // S1E0R=0xD5087840-ish (op2 picks R/W + EL0/EL1), PAR read
            // 0xD5387402. Gate: op0==1,op1==0,CRn==7,CRm==8,op2<4 is
            // the AT class (TLBI above owns CRn==8; DC owns op1==3).
            if op0 == 1 && op1 == 0 && crn == 7 && crm == 8 && op2 < 4 {
                let va = self.r(w & 31);
                match bus.translate_walk(va, (va >> 55) & 1 != 0) {
                    Ok(_) => bus.set_bpar(0), // F clear: spurious
                    Err(_) => {
                        // F set + FST=translation-fault class (0b000100
                        // L0: matches our Translation() miss shape).
                        bus.set_bpar(1 | (0x04 << 1));
                    }
                }
                return Ok(());
            }
            if op0 == 1 && op1 == 3 && crn == 7 {
                if crm == 4 && op2 == 1 {
                    // DC ZVA: zero 64 bytes at [r(rt)].
                    let addr = self.r(w & 31);
                    for i in 0..16u64 {
                        bus.write(addr.wrapping_add(i * 4), 4, 0)
                            .map_err(|_| Fault::UnmappedData(addr))?;
                    }
                    return Ok(());
                }
                if (crm == 10 || crm == 14 || crm == 5) && op2 == 1 {
                    // M114 code-sync epoch: IC IVAU (crm==5) means the guest
                    // patched code (DC + IC sequence: jump labels, static
                    // keys) — cached TB words for that page are stale by
                    // architectural definition (I-side stays stale until
                    // IC IVAU on real HW too). Bump the epoch so TBs (and
                    // the TLB) revalidate. DC CVAC/CIVAC are D-side only:
                    // no bump (data writes never invalidate code).
                    if crm == 5 {
                        bus.set_bgen(bus.bgen().wrapping_add(1));
                    }
                    return Ok(()); // DC CVAC/CIVAC, IC IVAU: NOP
                }
            }
        }
        if ((w >> 25) & 0x7f) == 0b1101010 {
            // System: VBAR_EL1 + DAIF (IRQ delivery) + the MMU sysregs
            // (TTBR0/TCR/MAIR/SCTLR feed bus translation state).
            // Encodings from assembler truth (`msr vbar_el1, x0`=0xD518C000,
            // `msr daifclr,#2`=0xD50342FF, `msr ttbr0_el1, x0`=0xD5182000,
            // `msr tcr_el1, x1`=0xD5182041, `msr mair_el1, x2`=0xD518A202,
            // `msr sctlr_el1, x3`=0xD5181003, MRS set in enc-sys: ESR=
            // 0xD5385200 FAR=0xD5386000 ELR=0xD5384020 SPSR=0xD5384000
            // VBAR=0xD538C000 TTBR0=0xD5382000 SCTLR=0xD5381000 NZCV=
            // 0xD53B4200 DAIF=0xD53B4220):
            // reg move = {L,op0,op1,CRn,CRm,op2} with VBAR={0,3,0,12,0,0};
            // DAIF imm = {op1=3,CRn=4,op2=110(clr)/111(set)}, imm in CRm.
            let l = bits(w, 21, 21);
            let op0 = bits(w, 20, 19);
            let op1 = bits(w, 18, 16);
            let crn = bits(w, 15, 12);
            let crm = bits(w, 11, 8);
            let op2 = bits(w, 7, 5);
            if op0 == 3 && op1 == 0 && crn == 12 && crm == 0 && op2 == 0 {
                if l == 0 {
                    self.vbar_el1 = self.r(rd);
                } else {
                    let v = self.vbar_el1;
                    self.w(rd, v, true);
                }
            } else if op0 == 3 && op1 == 0 && crm == 0 && (crn == 2 || crn == 1) {
                // TTBR0_EL1 {3,0,2,0,0} / TTBR1_EL1 {3,0,2,0,1} /
                // TCR_EL1 {3,0,2,0,2} / SCTLR_EL1 {3,0,1,0,0}: CRn picks
                // the register, op2 refines TTBR0 vs TTBR1 vs TCR (all
                // CRn=2). Encodings from assembler truth (M57):
                // TTBR1 MRS=0xD5382020/MSR=0xD5182020.
                let v = self.r(rd);
                if l == 0 {
                    if crn == 2 && op2 == 0 {
                        bus.set_bttbr0(v);
                    } else if crn == 2 && op2 == 1 {
                        bus.set_bttbr1(v);
                    } else if crn == 2 && op2 == 2 {
                        bus.set_btcr(v);
                    } else if crn == 1 && op2 == 0 {
                        bus.set_bsctlr(v);
                    }
                    // M73 TLB: any regime change bumps the generation
                    // (the TLB tag folds gen-low-8; without this a
                    // stale entry from the old regime would hit).
                    bus.set_bgen(bus.bgen().wrapping_add(1));
                } else if crn == 2 && op2 == 0 {
                    self.w(rd, bus.bttbr0(), true);
                } else if crn == 2 && op2 == 1 {
                    let v = bus.bttbr1();
                    self.w(rd, v, true);
                } else if crn == 2 && op2 == 2 {
                    self.w(rd, bus.btcr(), true);
                } else if crn == 1 && op2 == 0 {
                    self.w(rd, bus.bsctlr(), true);
                }
            } else if op0 == 3 && op1 == 0 && crn == 10 && crm == 2 && op2 == 0 {
                // MAIR_EL1 {3,0,10,2,0}: recorded, never consulted —
                // but still bumps tlb_gen (keeps the "any regime MSR
                // invalidates" invariant audit-proof; costs one add
                // per MAIR write, of which the kernel does ~2 at boot).
                if l == 0 {
                    bus.set_bmair(self.r(rd));
                    bus.set_bgen(bus.bgen().wrapping_add(1));
                } else {
                    let v = bus.bmair();
                    self.w(rd, v, true);
                }
            } else if op0 == 3 && op1 == 0 && crn == 4 && crm == 0 && (op2 == 0 || op2 == 1) {
                // SPSR_EL1 {3,0,4,0,0} MRS=0xD5384000/MSR=0xD5184000 /
                // ELR_EL1 {3,0,4,0,1} MRS=0xD5384020/MSR=0xD5184020
                // (op2 picks). M54: MSR latches (the handler context
                // restore needs it); MRS returns the entry snapshot.
                if l == 0 {
                    let v = self.r(rd);
                    if op2 == 0 {
                        self.spsr_el1 = v;
                    } else {
                        self.elr_el1 = v;
                    }
                } else {
                    let v = if op2 == 0 { self.spsr_el1 } else { self.elr_el1 };
                    self.w(rd, v, true);
                }
            } else if op0 == 3 && op1 == 0 && crn == 4 && crm == 1 && (op2 == 0 || op2 == 1) {
                // SP_EL0 {3,0,4,1,0} MRS=0xD5384100/MSR=0xD5184100 /
                // SP_ELx {3,0,4,1,1}: thread stack pointers. M57: the
                // kernel's early EL1 code uses SP_EL0 as its thread
                // register (per-CPU current). Backed per-CPU field;
                // encodings from assembler truth (mrs x1,sp_el0=
                // 0xD5384101 — op2 carries the Rd low bit, gate on
                // crm==1, not the exact word).
                // Bit21 = L: MRS=0xD538 (L=1), MSR=0xD518 (L=0) —
                // assembler-proven (spdir.s). So l==0 is MSR-write
                // and l==1 is MRS-read, matching every sibling arm.
                if l == 0 {
                    self.sp_el0 = self.r(rd);
                } else {
                    let v = self.sp_el0;
                    self.w(rd, v, true);
                }
            } else if op0 == 3 && op1 == 0 && crn == 13 && crm == 0 && op2 == 4 {
                // TPIDR_EL1 {3,0,13,0,4} MRS=0xD538D081/MSR=0xD518D081:
                // per-thread ID (percpu current pointer). Same backing
                // class as SP_EL0; assembler truth above.
                if l == 0 {
                    self.tpidr_el1 = self.r(rd);
                } else {
                    let v = self.tpidr_el1;
                    self.w(rd, v, true);
                }
            } else if op0 == 3 && op1 == 3 && crn == 13 && crm == 0 && (op2 == 2 || op2 == 3) {
                // M101 TPIDRRO_EL0 {3,3,13,0,2} MRS=0xD53BD07E /
                // MSR=0xD51BD07E + TPIDR_EL0 {3,3,13,0,3} MRS=0xD53BD041
                // /MSR=0xD51BD041 (assembler truth tp.s): the kernel's
                // EL0t trampoline entry spills/restores x30 through
                // TPIDRRO_EL0 (see the +0x400 word dump: 0xD53BD07E at
                // +0x404, 0xD51BD07F at +0x428 — the Rd=31 form reads
                // XZR, a documented kernel idiom for clearing). Backed
                // u64s, zero at reset. Without this the trampoline's
                // MRS falls to the catch-all read-0 AND its MSR faults
                // Illegal — init dies at the first EL0 return (the
                // 7.2B exitcode 0x4 tail: EL0 entry exactly once at
                // 6.954B, then ZERO EL0 insns execute).
                if l == 0 {
                    if op2 == 2 {
                        self.tpidrro_el0 = self.r(rd);
                    } else {
                        self.tpidr_el0 = self.r(rd);
                    }
                } else if op2 == 2 {
                    let v = self.tpidrro_el0;
                    self.w(rd, v, true);
                } else {
                    let v = self.tpidr_el0;
                    self.w(rd, v, true);
                }
            } else if op0 == 3 && op1 == 0 && crn == 5 && crm == 2 && op2 == 0 {
                // ESR_EL1 {3,0,5,2,0} MRS=0xD5385200/MSR=0xD5185200:
                // syndrome filled by SVC entry (MRS returns it, MSR
                // absorbs like hardware's syndrome write).
                if l == 0 {
                    self.esr_el1 = self.r(rd);
                } else {
                    let v = self.esr_el1;
                    self.w(rd, v, true);
                }
            } else if op0 == 3 && op1 == 0 && crn == 6 && crm == 0 && op2 == 0 {
                // FAR_EL1 {3,0,6,0,0} MRS=0xD5386000: fault address
                // (MRS only; MSR absorbed — data-abort slice fills it).
                if l != 0 {
                    let v = self.far_el1;
                    self.w(rd, v, true);
                }
            } else if op0 == 3 && op1 == 0 && crn == 7 && crm == 4 && op2 == 0 {
                // PAR_EL1 {3,0,7,4,0} MRS=0xD5387402/MSR=0xD5187403
                // (assembler truth at.s): the AT S1E1R result latch
                // (M97 — F=bit0, FST=bits[6:1]). MRS reads the latch;
                // MSR writes it through (hardware allows; harmless).
                if l != 0 {
                    self.w(rd, bus.bpar(), true);
                } else {
                    bus.set_bpar(self.r(rd));
                }
            } else if op0 == 3 && op1 == 3 && crn == 4 && crm == 2 && op2 == 1 {
                // DAIF {3,3,4,2,1} MRS=0xD53B4220/MSR=0xD51B4220:
                // the 4-bit field as BITS[9:6] of the register (bit3=D
                // at bit9, bit2=A at bit8, bit1=I at bit7, bit0=F at
                // bit6 — assembler truth: `and w1,w2,#0x80` tests I,
                // `and w0,w24,#0x80` tests I; the old code read/wrote
                // bits[3:0], so MRS returned 0xF (I invisible at bit7)
                // and MSR stored garbage. M60: the spinlock slow path
                // (1e8fa0: mrs x2,daif + cbz-I) never saw I set and
                // fell into the BRK recursion instead of returning.
                if l != 0 {
                    self.w(rd, (self.daif as u64) << 6, true);
                } else {
                    self.daif = ((self.r(rd) >> 6) & 0xf) as u8;
                }
            } else if op0 == 3 && op1 == 3 && crn == 4 && crm == 2 && op2 == 0 {
                // NZCV {3,3,4,2,0} (MRS/MSR differ in L only).
                if l != 0 {
                    let v = ((self.n as u64) << 31)
                        | ((self.z as u64) << 30)
                        | ((self.c as u64) << 29)
                        | ((self.v as u64) << 28);
                    self.w(rd, v, true);
                } else {
                    let v = self.r(rd);
                    self.n = (v >> 31) & 1 != 0;
                    self.z = (v >> 30) & 1 != 0;
                    self.c = (v >> 29) & 1 != 0;
                    self.v = (v >> 28) & 1 != 0;
                }
            } else if op0 == 3 && op1 == 3 && crn == 4 && crm == 4 && (op2 == 0 || op2 == 1) {
                // FPCR {3,3,4,4,0} / FPSR {3,3,4,4,1}. FPCR reads 0
                // (default RN, no traps — the firmware has 12 MRS reads
                // and 0 MSR writes, verified by disassembly); FPSR reads
                // the cumulative flags the FP ALU maintains. MSR to
                // either is absorbed (nothing executes one).
                if l != 0 {
                    let v = if op2 == 0 { 0 } else { self.fpsr_cum as u64 };
                    self.w(rd, v, true);
                }
            } else if op0 == 3 && op1 == 3 && crn == 14 && crm == 0 && op2 == 1 {
                // CNTPCT_EL0 {3,3,14,0,1}: read-only counter.
                if l != 0 {
                    let v = bus.cntpct;
                    self.w(rd, v, true);
                }
            } else if op0 == 3 && op1 == 3 && crn == 14 && crm == 2 {
                // CNTP_TVAL {..,2,0} / CTL {..,2,1} / CVAL {..,2,2}.
                // Assembler truth: cntp_ctl=0xD53BE220/D51BE220,
                // tval=0xD53BE200/D51BE200, cval=0xD53BE240/D51BE240.
                if l == 0 {
                    let v = self.r(rd);
                    if op2 == 0 {
                        // TVAL: CVAL = counter + value (32-bit offset).
                        bus.set_bcntp_cval(bus.cntpct.wrapping_add(v & 0xffff_ffff));
                        bus.arm_cntp_match();
                        if flag("PI3_TIMERTRACE") {
                            eprintln!("TMRMSR CNTP_TVAL=0x{:x} cval=0x{:x} cntpct=0x{:x}", v & 0xffff_ffff, bus.bcntp_cval(), bus.cntpct);
                        }
                    } else if op2 == 1 {
                        // M62: store ALL THREE bits (ENABLE|IMASK|ISTATUS
                        // ignored-on-write per ARM ARM DDI0487
                        // CNTP_CTL_EL0: bits[2:0] = ISTATUS|IMASK|
                        // ENABLE; bit 2 is read-only status, bits 1:0
                        // are R/W). The old `(v & 1)` mask silently
                        // dropped the guest's IMASK=1 (bit 1), so the
                        // timer IRQ storm the guest tried to mask kept
                        // delivering 21k IRQs into the weighing window
                        // and starved the mailbox completion. Proven by
                        // timer-trace: the guest writes CTL=0x3 at the
                        // IMASK site (frame5 92dd90 orr #2) but the old
                        // mask stored 0x1.
                        // M117: bits[1:0] are R/W (EN|IMASK); bit 2 is
                        // the read-only ISTATUS, cleared by writing 1
                        // (the guest's ack path writes 0x5 / 0x7 —
                        // 209272 times, execution-proven). The old
                        // `(v & 0x7)` store left bit 2 inert, so the
                        // source latched on after the first compare and
                        // the local-block ffs dispatch never reached the
                        // GPU (bit 8) line.
                        bus.set_bcntp_ctl((v & 0x3) as u32);
                        if (v & 0x4) != 0 {
                            bus.set_bcntp_istatus(false);
                        }
                        bus.update_cntp_istatus();
                        if flag("PI3_TIMERTRACE") {
                            eprintln!("TMRMSR CNTP_CTL=0x{:x} istatus={} pc=0x{:x}", v & 0x7, bus.bcntp_istatus() as u8, self.pc);
                        }
                    } else if op2 == 2 {
                        bus.set_bcntp_cval(v);
                        bus.arm_cntp_match();
                        if flag("PI3_TIMERTRACE") {
                            eprintln!("TMRMSR CNTP_CVAL=0x{:x} cntpct=0x{:x}", v, bus.cntpct);
                        }
                    }
                } else if op2 == 1 {
                    // CTL read: ENABLE bit + ISTATUS (counter >= cval).
                    // M62: IMASK (bit 1) reads back from the stored
                    // value (see the MSR arm above); ISTATUS (bit 2) is
                    // computed live. Old code computed ENABLE|ISTATUS
                    // only, so a guest-set IMASK read back clear.
                    let mut c = bus.bcntp_ctl() & 0x3;
                    if bus.bcntp_istatus() {
                        c |= 1 << 2;
                    }
                    if flag("PI3_TIMERTRACE") {
                        eprintln!("TMRMRS CNTP_CTL=0x{:x} stored=0x{:x} fired={} cval=0x{:x} cntpct=0x{:x} pc=0x{:x}",
                            c, bus.bcntp_ctl(), bus.bcntp_fired() as u8, bus.bcntp_cval(), bus.cntpct, self.pc);
                    }
                    self.w(rd, c as u64, true);
                }
            } else if op0 == 3 && op1 == 3 && crn == 14 && crm == 3 {
                // CNTV_TVAL/CTLCVAL {..,3,0/1/2} + CNTVCT {..,0,2}: the
                // virtual timer, INDEPENDENT backing (M60 — see the Bus
                // field comment). CNTVCT reads the same physical counter
                // (no virtual offset on bare metal); CNTV MSRs never
                // touch CNTP state. Pre-fix CNTV_TVAL/CTLCVAL fell to
                // the catch-all (MSR absorbed, MRS read 0), so the
                // kernel's CNTV program silently vanished — harmless
                // then, but the unified {..,14,..} arm would have
                // aliased them onto CNTP.
                if l == 0 {
                    let v = self.r(rd);
                    if op2 == 0 {
                        bus.set_bcntv_cval(bus.cntpct.wrapping_add(v & 0xffff_ffff));
                        if flag("PI3_TIMERTRACE") {
                            eprintln!("TMRMSR CNTV_TVAL=0x{:x} cval=0x{:x}", v & 0xffff_ffff, bus.bcntv_cval());
                        }
                    } else if op2 == 1 {
                        bus.set_bcntv_ctl((v & 1) as u32);
                        if flag("PI3_TIMERTRACE") {
                            eprintln!("TMRMSR CNTV_CTL=0x{:x}", v & 1);
                        }
                    } else if op2 == 2 {
                        bus.set_bcntv_cval(v);
                        if flag("PI3_TIMERTRACE") {
                            eprintln!("TMRMSR CNTV_CVAL=0x{:x}", v);
                        }
                    }
                } else if op2 == 1 {
                    let mut c = bus.bcntv_ctl() & 1;
                    if bus.cntpct >= bus.bcntv_cval() {
                        c |= 1 << 2;
                    }
                    self.w(rd, c as u64, true);
                }
            } else if op0 == 3 && op1 == 3 && crn == 14 && crm == 0 && op2 == 2 {
                // CNTVCT_EL0 {3,3,14,0,2} MRS=0xD53BE042 (assembler truth
                // from the 92de38 tick-setup row): same counter as
                // CNTPCT (no CNTVOFF on bare metal).
                if l != 0 {
                    let v = bus.cntpct;
                    self.w(rd, v, true);
                }
            } else if l == 0 && op1 == 3 && crn == 4 && (op2 & 0b110) == 0b110 {
                // DAIFSet/Clr: imm (CRm, 4 bits D/A/I/F) sets/clears the
                // named bits (op2 bit0: 1=clr, 0=set).
                if (op2 & 1) == 1 {
                    self.daif &= !(crm as u8 & 0xf);
                } else {
                    self.daif |= crm as u8 & 0xf;
                }
            } else if op0 == 3 && op1 == 3 && crn == 0 && crm == 0 && op2 == 1 {
                // CTR_EL0 {3,3,0,0,1} MRS=0xD53B0021 (assembler truth,
                // `mrs x1,ctr_el0`): Cortex-A53 cache-type 0x84448004
                // (QEMU aarch64_a53_initfn `cpu->ctr`; L1Ip=VIPT,
                // DminLine=4/IminLine=4 = 64-byte lines, matching the
                // kernel's cache-line-size probe at 0xffffffc0080270b0).
                // Pre-fix the MRS fell to the catch-all read-0, so the
                // probe's `cbnz memword` path stalled the boot at a
                // size-0 kmalloc (verified: faulting pc consumes the
                // 0x10-minimum allocation's NULL return).
                if l != 0 {
                    self.w(rd, 0x8444_8004, true);
                }
            } else if op0 == 3 && op1 == 0 && crn == 4 && crm == 2 && op2 == 2 {
                // CurrentEL {3,0,4,2,2} MRS=0xD5384240: report the EL.
                // (NOT {3,0,0,0,2} — first cut used a hand-derived
                // encoding and the kernel parked at 0x8004C forever;
                // CRn=4/CRm=2 straight from the objdump above.)
                if l != 0 {
                    self.w(rd, (self.cur_el as u64) << 2, true);
                }
            } else if op0 == 3 && op1 == 1 && crn == 0 && crm == 0 && op2 == 1 {
                // CLIDR_EL1 {3,1,0,0,1} MRS=0xD5390021 (assembler truth,
                // `mrs x2,clidr_el1`): A53-like 3-level cache topology
                // (LoUIS=2/LoUU=2/LoC=2: L1D+L1I+L2, no L3+). The
                // kernel's cpuinfo probe (0xffffffc0080227d4) tests
                // CLIDR[27:21] for L3+ presence; 0 takes the L1/L2
                // path. Cache-type fields (Ctype*, LoC/LoU*) all read
                // 0: the kernel's cache-maintenance-by-level loop
                // (flush_cache_all at 0xffffffc008022934+) terminates
                // immediately instead of wandering the levels — proven
                // by execution (0x0A200023 faulted at the loop's LDXR
                // at +142.5M). Pre-fix the MRS fell to the catch-all
                // read-0; this arm pins the same 0 explicitly so the
                // behavior survives future honest-value attempts.
                if l != 0 {
                    self.w(rd, 0, true);
                }
            } else if op0 == 3 && op1 == 3 && crn == 0 && crm == 0 && op2 == 7 {
                // DCZID_EL0 {3,3,0,0,7} MRS=0xD53B00E0 (assembler truth,
                // `mrs x0,dczid_el0`): DZP=0 (DC ZVA not prohibited),
                // BS=4 (64-byte blocks). Stored to cpuinfo+776.
                // BISECT-PROVEN: 0x4 is NOT the regression (0 still
                // faults at 142M; 0x4 reaches 150M). Restored.
                if l != 0 {
                    self.w(rd, 0x4, true);
                }
            } else if op0 == 3 && op1 == 0 && crn == 0 && crm == 0 && op2 == 5 {
                // MPIDR_EL1 {3,0,0,0,5} MRS=0xD53800A1. S0: `mpidr` is
                // 0 by default (Cpu::new / linux_reset / every guest), so
                // all goldens stay byte-identical; a later multicore stage
                // can give each Cpu its own affinity via `with_core`.
                if l != 0 {
                    self.w(rd, self.mpidr, true);
                }
            } else if op0 == 3 && op1 == 0 && crn == 0 && crm == 0 && (op2 == 0 || op2 == 6) {
                // MIDR_EL1 {3,0,0,0,0} MRS=0xD5380000 / REVIDR_EL1
                // {3,0,0,0,6} MRS=0xD53800C0 (idtrace: cpu_feature cable
                // at 0xffffffc0080227f0 reads MIDR/REVIDR/ID_AA64* in a
                // row): Cortex-A53 part (0x410FD034: ARM, A53, r0p4).
                // REVIDR reads 0 (no revision errata).
                if l != 0 {
                    let v = if op2 == 0 { 0x410FD034u64 } else { 0 };
                    self.w(rd, v, true);
                }
            } else if op0 == 3 && op1 == 0 && crn == 0 && crm == 4 && (op2 == 0 || op2 == 1 || op2 == 4 || op2 == 5) {
                // ID_AA64PFR0/1 {3,0,0,4,0/1} + ID_AA64ZFR0 {3,0,0,4,4} +
                // ID_AA64SMFR0 {3,0,0,4,5} (idtrace: head.S + cpufeature
                // probe at 0xffffffc00802284c): report a v8.0 A53 with
                // NO SVE/SME (0x0) so the kernel takes the scalar paths
                // (rdvl would fault — absorbed separately if reached).
                if l != 0 {
                    self.w(rd, 0, true);
                }
            } else if op0 == 3 && op1 == 0 && crn == 0 && crm == 5 && (op2 == 0 || op2 == 1) {
                // ID_AA64DFR0/1 {3,0,0,5,0/1} (idtrace: head.S + the
                // 0xffffffc00802280c row): no debug extensions.
                if l != 0 {
                    self.w(rd, 0, true);
                }
            } else if op0 == 3 && op1 == 0 && crn == 0 && crm == 6 && (op2 == 0 || op2 == 1 || op2 == 2) {
                // ID_AA64ISAR0/1/2 {3,0,0,6,0/1/2} (idtrace row): scalar
                // v8.0 ISAR (no atomics-LSE bits needed — the decoder
                // executes them anyway; features here only steer kernel
                // code paths, and 0 keeps it on baseline).
                if l != 0 {
                    self.w(rd, 0, true);
                }
            } else if op0 == 3 && op1 == 0 && crn == 0 && crm == 7 && (op2 == 0 || op2 == 1 || op2 == 2) {
                // ID_AA64MMFR0/1/2 {3,0,0,7,0/1/2} (idtrace: head.S +
                // cpufeature rows at 0xdb17b4/0xdb1850/0xffffffc008022834):
                // report 4K granule + 39-bit PARange (the walk's actual
                // shape: T0SZ=25/T1SZ=25, 4K only). MMFR0: PARange=001
                // (40-bit, closest honest to our 39) in bits[3:0].
                if l != 0 {
                    let v = if op2 == 0 { 0x1u64 } else { 0 };
                    self.w(rd, v, true);
                }
            } else if op0 == 3 && op1 == 3 && crn == 14 && crm == 0 && op2 == 0 {
                // CNTFRQ_EL0 {3,3,14,0,0} MRS=0xD53BE002: the real Pi 3
                // arch-timer rate (19.2 MHz). The 09 boot.s parks when
                // this reads 0; pi-cpu always reports the hardware rate.
                if l != 0 {
                    self.w(rd, 19_200_000, true);
                }
            } else if op0 == 3 && op1 == 4 && crn == 4 && crm == 0 && (op2 == 0 || op2 == 1) {
                // SPSR_EL2 {3,4,4,0,0} / ELR_EL2 {3,4,4,0,1} (op2 picks,
                // MRS=0xD53C4003/0xD53C4025, MSR=0xD51C4004/0xD51C4026):
                // latched by MSR, consumed by the EL2->EL1 eret.
                if l == 0 {
                    let v = self.r(rd);
                    if op2 == 0 {
                        self.spsr_el2 = v;
                        // Gate for the EL2->EL1 eret branch: only an
                        // explicit MSR SPSR_EL2 arms it (IRQ-entry guests
                        // resumewith SPSR_EL1/ELR_EL1 and must not drop).
                        self.spsr_el2_msrd = true;
                    } else {
                        self.elr_el2 = v;
                    }
                } else if op2 == 0 {
                    let v = self.spsr_el2;
                    self.w(rd, v, true);
                } else {
                    let v = self.elr_el2;
                    self.w(rd, v, true);
                }
            } else if op0 == 3 && op1 == 4 && crn == 4 && crm == 1 && op2 == 0 {
                // SP_EL1 {3,4,4,1,0} (MSR=0xD51C4107, MRS=0xD53C4108):
                // the EL1 stack the eret drop installs.
                // M96 REVERTED (spwatch-proven 200M: the kernel NEVER
                // executes an SP_EL1 MSR — 0 hits in 200M insns — so a
                // first-write-wins guard here protects nothing and the
                // 7.2B "SP_EL1 ends 0" theory was wrong: SP_EL1 is
                // simply never installed by MSR on this path. Plain
                // MSR semantics (write-through); the M95 eret save
                // guard (SP_EL0 != 0) is what protects the kernel
                // stack. Bare-metal rpi-kernel writes SP_EL1 once
                // (write-through is a no-op there too).
                if l == 0 {
                    self.sp_el1 = self.r(rd);
                } else {
                    let v = self.sp_el1;
                    self.w(rd, v, true);
                }
            } else if op1 == 4 && ((crn == 1 && crm == 1 && op2 == 1)
                || (crn == 14 && crm == 1 && (op2 == 1 || op2 == 3))
                || (crn == 14 && crm == 0 && op2 == 3))
            {
                // EL2 timer/trap setup with no trap model yet (absorbed):
                // HCR_EL2 {3,4,1,1,1} MSR=0xD51C1109, CNTHCTL_EL2
                // {3,4,14,1,1}: MRS 0xD53CE11F/MSR 0xD51CE11F (Rd field
                // differs MRS xzr=11111 vs MSR — match by fields, not
                // word), CNTVOFF_EL2 {3,4,14,0,3}: rustc emits
                // `msr cntvoff_el2,xzr`=0xD51CE07F (Rd=11111 leaks into
                // the CRm/op2 field — op2 reads 3 either way, gate on
                // the register not the exact word).
                // MRS reads return 0.
                if l != 0 {
                    self.w(rd, 0, true);
                }
            }
            // Anything else (cache ops, PMU, ...): no-op.
            return Ok(());
        }

        // LDP / STP (incl. STNP/LDNP as plain offset, LDPSW). Class is
        // bits(29:25) == 10100 (bit30/31 vary: 64-bit pairs, 32-bit
        // pairs, LDPSW). Verified against assembler truth — never
        // hand-derive these fields again.
        // LDP/STP integer pairs: gate shared via g_ldp, body in
        // b_ldp (M114 shared body, also used by TB classifier).
        if Self::g_ldp(w) {
            return self.b_ldp(bus, pc, w);
        }
        // SIMD STP/LDP S/D/Q: class bits(29:25) == 10110 (vs 10100
        // for integer pairs). Element size from bits(31:30): 00=S(4B),
        // 01=D(8B), 10=Q(16B). Scalar halves ride the Q file low bits
        // (zero-extended). Modes mirror integer pairs (00/10 offset,
        // 11 pre-index, 01 post-index) with the writeback timing the
        // fork shows (pre applies after success, post immediately).
        // (Was: Q-only — S/D pairs executed as 16-byte Q with x16
        // offsets, silently corrupting FP prologues.)
        if ((w >> 25) & 0x1f) == 0x16 {
            let esz: u64 = match bits(w, 31, 30) {
                0b00 => 4,
                0b01 => 8,
                0b10 => 16,
                _ => return Err(ill),
            };
            let is_load = bits(w, 22, 22) == 1;
            let mode = bits(w, 24, 23);
            let off = (sext(bits(w, 21, 15) as u64, 7) as i64).wrapping_mul(esz as i64) as u64;
            let rt2 = bits(w, 14, 10);
            let base = self.rsp(rn);
            let (addr, wb) = match mode {
                0b10 | 0b00 => (base.wrapping_add(off), None),
                0b11 => {
                    let a = base.wrapping_add(off);
                    (a, Some(a))
                }
                // Post-index (mode 01): writeback FIRST (pre-access), like
                // integer pairs (fuzzer-pinned: the fork keeps post-index
                // wb on fault).
                _ => {
                    let a = base;
                    self.wsp(rn, base.wrapping_add(off), true);
                    (a, None)
                }
            };
            if is_load {
                if esz == 16 {
                    let lo1 = bus.read(addr, 8).map_err(|_| Fault::UnmappedData(addr))?;
                    let hi1 = bus
                        .read(addr.wrapping_add(8), 8)
                        .map_err(|_| Fault::UnmappedData(addr))?;
                    let lo2 = bus.read(addr.wrapping_add(16), 8).map_err(|_| Fault::UnmappedData(addr))?;
                    let hi2 = bus
                        .read(addr.wrapping_add(24), 8)
                        .map_err(|_| Fault::UnmappedData(addr))?;
                    self.q[rd as usize] = ((hi1 as u128) << 64) | lo1 as u128;
                    self.q[rt2 as usize] = ((hi2 as u128) << 64) | lo2 as u128;
                } else {
                    let v1 = bus.read(addr, esz).map_err(|_| Fault::UnmappedData(addr))?;
                    let v2 = bus
                        .read(addr.wrapping_add(esz), esz)
                        .map_err(|_| Fault::UnmappedData(addr))?;
                    self.fw(rd, v1, esz == 8);
                    self.fw(rt2, v2, esz == 8);
                }
            } else if esz == 16 {
                let (l1, h1) = (self.q[rd as usize] as u64, (self.q[rd as usize] >> 64) as u64);
                let (l2, h2) = (self.q[rt2 as usize] as u64, (self.q[rt2 as usize] >> 64) as u64);
                bus.write(addr, 8, l1).map_err(|_| Fault::UnmappedData(addr))?;
                bus.write(addr.wrapping_add(8), 8, h1).map_err(|_| Fault::UnmappedData(addr))?;
                bus.write(addr.wrapping_add(16), 8, l2).map_err(|_| Fault::UnmappedData(addr))?;
                bus.write(addr.wrapping_add(24), 8, h2).map_err(|_| Fault::UnmappedData(addr))?;
            } else {
                let m = if esz == 8 { u64::MAX } else { 0xffff_ffff };
                bus.write(addr, esz, self.fr(rd) & m).map_err(|_| Fault::UnmappedData(addr))?;
                let a2 = addr.wrapping_add(esz);
                bus.write(a2, esz, self.fr(rt2) & m).map_err(|_| Fault::UnmappedData(a2))?;
            }
            // Pre-index writeback applies AFTER a successful access on
            // EVERY path (was inside the esz-4/8 store branch only, so
            // LDP S/D/Q pre-index and STP-Q pre-index never wrote back —
            // busybox's NEON strlen `ldp q1,q2,[x1,#32]!` never advanced
            // x1 and scanned the same 32 bytes forever = the boot stall).
            if let Some(b) = wb {
                self.wsp(rn, b, true);
            }
            return Ok(());
        }

        // SIMD STR/LDR S/D/Q (unsigned-imm/pre/post/unscaled). Class
        // bits(29:25) == 11110 (vs 11100 integer); element size from
        // bits(31:30): 10=S(4B), 11=D(8B), 00=Q(16B, the firmware's
        // NEON spills — kept working). Scalar halves ride the Q file
        // low bits. opc bit22: 0 store / 1 load (bit23 must be 0 for
        // scalars; 1x is unallocated). Register-offset mirrors the
        // integer form (extend_reg, amount = log2(esz)).
        if ((w >> 25) & 0x1f) == 0x1e {
            let opc = bits(w, 23, 22);
            match bits(w, 31, 30) {
                0b00 => {
                    // M79 REGISTER OFFSET (was `return Err(ill)` — the
                    // comment claimed "unneeded", busybox memcpy proved
                    // otherwise: `ldr q1,[x1,x5]` at 0x400964 in
                    // /bin/busybox is the NEON copy kernel and hard-faulted
                    // the whole Linux userspace boot).
                    // bit23 selects the width: 1 = Q (128-bit), 0 = B
                    // (8-bit; opc 00 store / 01 load). opc 10/11 are the
                    // Q store/load encodings (L = opc&1, as before).
                    let esz: u64 = if bits(w, 23, 23) == 1 { 16 } else { 1 };
                    if esz == 1 && opc > 0b01 {
                        return Err(ill);
                    }
                    let is_load = opc & 1 == 1;
            let (addr, wb) = if bits(w, 24, 24) == 1 {
                // Unsigned offset = imm12 << log2(esz). Was hardcoded *16
                // (the Q scale) — so `str b0, [x20, #16]` stored at +256
                // instead of +16, planting byte 0x02 240 bytes past its
                // target (the ash trap[] phantom 0x20000000000).
                let off = (bits(w, 21, 10) as u64) << esz.trailing_zeros();
                (self.rsp(rn).wrapping_add(off), None)
            } else if bits(w, 21, 21) == 1 {
                // Register offset: Rm, scaled by log2(esz) when bit12 is
                // set (M79 — bit12, not bit11, is the shift flag for the
                // Advanced-SIMD form: [15:10]=011010 no-shift vs 011110
                // shift, assembler-verified across q/d/s/h/b).
                let rm = bits(w, 20, 16);
                let sh = if bits(w, 12, 12) == 1 { esz.trailing_zeros() } else { 0 };
                let off = self.r(rm).wrapping_shl(sh);
                (self.rsp(rn).wrapping_add(off), None)
            } else {
                match (bits(w, 11, 11) << 1) | bits(w, 10, 10) {
                    0b00 => {
                        let off = sext(bits(w, 20, 12) as u64, 9);
                        (self.rsp(rn).wrapping_add(off), None)
                    }
                    0b01 => {
                        let off = sext(bits(w, 20, 12) as u64, 9);
                        let b = self.rsp(rn);
                        (b, Some(b.wrapping_add(off)))
                    }
                    0b11 => {
                        let off = sext(bits(w, 20, 12) as u64, 9);
                        let a = self.rsp(rn).wrapping_add(off);
                        (a, Some(a))
                    }
                    _ => return Err(ill),
                }
            };
            if is_load {
                if esz == 16 {
                    let lo = bus.read(addr, 8).map_err(|_| Fault::UnmappedData(addr))?;
                    let hi = bus
                        .read(addr.wrapping_add(8), 8)
                        .map_err(|_| Fault::UnmappedData(addr))?;
                    self.q[rd as usize] = ((hi as u128) << 64) | lo as u128;
                } else {
                    // B: zero-extended into the Q file low lane.
                    let v = bus.read(addr, 1).map_err(|_| Fault::UnmappedData(addr))?;
                    self.q[rd as usize] = v as u128;
                }
            } else {
                if esz == 16 {
                    let (l, h) = (self.q[rd as usize] as u64, (self.q[rd as usize] >> 64) as u64);
                    bus.write(addr, 8, l).map_err(|_| Fault::UnmappedData(addr))?;
                    bus.write(addr.wrapping_add(8), 8, h).map_err(|_| Fault::UnmappedData(addr))?;
                } else {
                    bus.write(addr, 1, self.q[rd as usize] as u64 & 0xff)
                        .map_err(|_| Fault::UnmappedData(addr))?;
                }
            }
            if let Some(b) = wb {
                self.wsp(rn, b, true);
            }
            return Ok(());
        }

                0b01 => {
                    // STR/LDR H (2B, float16 lanes — f_mkdir's dir-entry
                    // date word uses STUR H; oracle-verified like S/D).
                    // opc must be 00 (store) / 01 (load); 1x is
                    // unallocated. Loads zero-extend (fw convention).
                    if opc != 0b00 && opc != 0b01 {
                        return Err(ill);
                    }
                    let is_load = opc == 0b01;
                    let (addr, wb) = if bits(w, 24, 24) == 1 {
                        let off = (bits(w, 21, 10) as u64) * 2;
                        (self.rsp(rn).wrapping_add(off), None)
                    } else if bits(w, 21, 21) == 1 {
                        // Register offset (mirror of the integer form).
                        let rm = bits(w, 20, 16);
                        let option = bits(w, 15, 13);
                        let s = bits(w, 12, 12);
                        let amount = if s == 1 { 1 } else { 0 };
                        let off = extend_reg(self.r(rm), option, amount);
                        (self.rsp(rn).wrapping_add(off), None)
                    } else {
                        match (bits(w, 11, 11) << 1) | bits(w, 10, 10) {
                            0b00 => {
                                let off = sext(bits(w, 20, 12) as u64, 9);
                                (self.rsp(rn).wrapping_add(off), None)
                            }
                            0b01 => {
                                let off = sext(bits(w, 20, 12) as u64, 9);
                                let b = self.rsp(rn);
                                (b, Some(b.wrapping_add(off)))
                            }
                            0b11 => {
                                let off = sext(bits(w, 20, 12) as u64, 9);
                                let a = self.rsp(rn).wrapping_add(off);
                                (a, Some(a))
                            }
                            _ => return Err(ill),
                        }
                    };
                    if is_load {
                        let v = bus.read(addr, 2).map_err(|_| Fault::UnmappedData(addr))?;
                        self.fw(rd, v, false);
                    } else {
                        bus.write(addr, 2, self.fr(rd) & 0xffff)
                            .map_err(|_| Fault::UnmappedData(addr))?;
                    }
                    if let Some(b) = wb {
                        self.wsp(rn, b, true);
                    }
                    return Ok(());
                }
                0b10 | 0b11 => {
                    // STR/LDR S (10, 4B) / D (11, 8B). opc must be 00
                    // (store) / 01 (load); 1x is unallocated.
                    let esz: u64 = if bits(w, 31, 31) == 1 { 8 } else { 4 };
                    if opc != 0b00 && opc != 0b01 {
                        return Err(ill);
                    }
                    let is_load = opc == 0b01;
                    let (addr, wb) = if bits(w, 24, 24) == 1 {
                        let off = (bits(w, 21, 10) as u64) * esz;
                        (self.rsp(rn).wrapping_add(off), None)
                    } else if bits(w, 21, 21) == 1 {
                        // Register offset (mirror of the integer form).
                        let rm = bits(w, 20, 16);
                        let option = bits(w, 15, 13);
                        let s = bits(w, 12, 12);
                        let amount = if s == 1 { esz.trailing_zeros() } else { 0 };
                        let off = extend_reg(self.r(rm), option, amount);
                        (self.rsp(rn).wrapping_add(off), None)
                    } else {
                        match (bits(w, 11, 11) << 1) | bits(w, 10, 10) {
                            0b00 => {
                                let off = sext(bits(w, 20, 12) as u64, 9);
                                (self.rsp(rn).wrapping_add(off), None)
                            }
                            0b01 => {
                                let off = sext(bits(w, 20, 12) as u64, 9);
                                let b = self.rsp(rn);
                                (b, Some(b.wrapping_add(off)))
                            }
                            0b11 => {
                                let off = sext(bits(w, 20, 12) as u64, 9);
                                let a = self.rsp(rn).wrapping_add(off);
                                (a, Some(a))
                            }
                            _ => return Err(ill),
                        }
                    };
                    if is_load {
                        let v = bus.read(addr, esz).map_err(|_| Fault::UnmappedData(addr))?;
                        self.fw(rd, v, esz == 8);
                    } else {
                        let m = if esz == 8 { u64::MAX } else { 0xffff_ffff };
                        bus.write(addr, esz, self.fr(rd) & m)
                            .map_err(|_| Fault::UnmappedData(addr))?;
                    }
                    if let Some(b) = wb {
                        self.wsp(rn, b, true);
                    }
                    return Ok(());
                }
                _ => return Err(ill),
            }
        }

        // STR/LDR (unsigned imm, unscaled, pre/post-index, register offset)
        // M54: bit26==0/size==1 (LDRH/STRH, e.g. `ldrh w11,[x8,#8]`=
        // 0x7940110B) is the INTEGER halfword form, not SIMD — the old
        // gate faulted it as Illegal. Only bit26==1 diverts to SIMD.
        // M60 LDR-UIMM12 (class bits[29:25]==0b00100 — all of STXR/
        // STLXR(0x88/0xC8), CAS-family, STADD-one-byte(0xC8), LDRB/H/
        // STRB/H + plain LDR/STR) UNCONDITIONALLY FIRST, before the
        // 0x1c arm AND the atomic lane. Assembler truth (atom.s +
        // excl.s, both `.arch armv8.1-a+lse`): bit29 is the U bit — a
        // plain class test CANNOT split loads from exclusives.
        // Truth table (bits[29:25], all B/H/W/X forms checked):
        //   00100 + L==0 + o1==0 + o2==000 -> STXR/STLXR (store, +status)
        //   00100 + L==1 + o1==0           -> LDXR/LDAXR (load; Rs=31)
        //   00100 + o2==100/110 + Rs==31   -> STLR/LDAR (Rs-31 forms)
        //   00100 + o1==1                  -> CAS-family (store/RMW)
        //   00100 + L==0 + o2==000 + STATUS-FREE -> LDRB/H/W/X-U12 LOAD
        //   11100 + bit24==1               -> LDR/STR-U12 (plain)
        // so the discriminator is NOT a class test: inside class
        // 00100/L==0/o1==0/o2==000 the STXR shape and the plain
        // U12 load are bit-identical except Rs/Rt (spin Rs=2/Rt=1 vs
        // STXR Rs=4/Rt=5 — same o0/L/o1/op14:12 AND same Rs-bit18 in
        // general, e.g. C8037E62-stxr has Rs=3/bit18=0 just like the
        // spin). STATUS-FREE = Rs==Rn&&Rt==Rn misses too (spin
        // Rs=2/Rn=19 differs; stxr w4,w5,[x0] Rn=0 misses both ways).
        // THE disassembler settles it: 0x88027E61 = `stxr w2,w1,[x19]`
        // and 0xC803FE62 = `stlxr w3,x2,[x19]` — BOTH ARE STORES, never
        // loads. The "spin loads [x19,#636]" story (and its Rs-bit18
        // gate) was a forced-off probe artifact: disabling the arm
        // faults BEFORE the branch reads, so x1 NEVER LOADs 0x9376B40
        // — that value is the STALE x1 the comparison loop then spins
        // on, not a loaded one. Execute both as STXR: [x19]=x1/x2,
        // status 0 into Rs. The equal-compare then advances past the
        // loop instead of faulting or mis-loading. (Kills bit18-gated
        // "CAS-fires-LDR" bug too: 88A17C62-cas has Rs=1/bit18=0 and
        // took the LOAD path — writing Rd with [Rn] garbage.)
        if ((w >> 25) & 0x1f) == 0b00100 && bits(w, 22, 22) == 0 && bits(w, 21, 21) == 0 && bits(w, 23, 21) == 0b000 {
            // M60 WIDTH (same fix as LDXR above): W=4B, X=8B by
            // bits[31:30], never sf (sf==1 for both W-stxr 88027E61
            // and X-stxr C8037E62).
            // M69 MONITOR: STXR/STLXR succeed only when memory still
            // matches the LDXR reservation (addr+value+size); else
            // status 1 and NO store (real exclusive semantics — the
            // unconditional-success shortcut broke ticket-lock
            // unlock, see the excl_* field comment).
            let nbytes = 1u64 << bits(w, 31, 30);
            let addr = self.rsp(rn);
            let ok = if self.excl_valid && self.excl_addr == addr && self.excl_size == nbytes {
                bus.read(addr, nbytes).map(|cur| cur == (self.excl_val & mask(nbytes))).unwrap_or(false)
            } else {
                false
            };
            // Any STXR clears the reservation (success or fail — ARM ARM).
            self.excl_valid = false;
            if bus.ncores > 1 { bus.clear_excl_note(self.core_id as usize); }
            let rs = bits(w, 20, 16);
            if ok {
                let v = if nbytes == 8 { self.r(rd) } else { self.r(rd) & mask(nbytes) };
                bus.write(addr, nbytes, v).map_err(|_| Fault::UnmappedData(addr))?;
                if rs != 31 {
                    self.w(rs, 0, false);
                }
            } else if rs != 31 {
                self.w(rs, 1, false);
            }
            return Ok(());
        }
        // Load-literal (M57 Linux-track): LDR Xt,[PC,#imm19*4] = 0x58,
        // LDR Wt = 0x18, LDRSW Xt = 0x98 (opc in bits31:30, Rt=rd).
        // The kernel's early code is full of literal pools (capability
        // tables, constants); without this every one faults Illegal.
        // PRFM-literal (0xD8+) is a prefetch hint — absorb as NOP.
        // Assembler truth: `ldr x8,=<addr>`=0x580000C8 (imm19=6).
        // Class test is bits[29:25]==0b01100 (opc=V=bit30 varies; a
        // bits[31:26] test MISSES the LDR-Xt form 0x58=0b010110).
        if ((w >> 25) & 0x1f) == 0b01100
        {
                let opc = bits(w, 31, 30);
                if opc == 0b11 {
                    return Ok(()); // PRFM literal: prefetch hint, NOP
                }
                let imm = sext(((bits(w, 23, 5)) as u64) << 2, 21);
                let addr = pc.wrapping_add(imm);
                match opc {
                    0b00 => {
                        // LDR Wt literal: 4-byte zero-extending load.
                        let v = bus.read(addr, 4).map_err(|_| Fault::UnmappedData(addr))?;
                        self.w(rd, v, false);
                    }
                    0b01 => {
                        // LDR Xt literal: 8-byte load.
                        let v = bus.read(addr, 8).map_err(|_| Fault::UnmappedData(addr))?;
                        self.w(rd, v, true);
                    }
                    _ => {
                        // LDRSW Xt literal: 4-byte SIGNED load to 64 bits.
                        let v = bus.read(addr, 4).map_err(|_| Fault::UnmappedData(addr))?;
                        self.w(rd, sext(v, 32), true);
                    }
                }
                return Ok(());
            }

        // M93d STTR/LDTR STANDALONE LANE (assembler truth sttr.s,
        // 2026-09-28: STTR/LDTR X-forms (`sttr xzr,[x0]`=0xF800081F)
        // are size==0b11 — the old `size != 0b11` gate excluded exactly
        // the X forms (W/B/H are 10/01/00). The atomics lane below
        // admits on 6-bit class 111000 which MATCHES every STTR/LDTR
        // word, so it stole STTR-X first and faulted it. Root cause was
        // the size gate, NOT Rust &&/|| precedence (the earlier theory;
        // disproven by opclass decode: every other gate term matches).
        // This standalone arm admits the lane FIRST with narrow terms
        // (class 11100 + V==0 + opc 00/01 + b24==0 + b21==0 +
        // b11_10==10, NO size gate — PRFM/LDTRSW-X stay out via opc
        // 00/01 only) and executes the shared unscaled-imm9 body
        // (plain-form semantics, EL0 folded).
        // Assembler truth: STTR/LDTR/LDTRSW/LDTRSB/LDTRSH unscaled +
        // post/pre-index share b11_10==10; writeback admitted too.
        // STTR/LDTR lane: gate shared via g_sttrlane, body in
        // b_sttr (M114 shared body, also used by TB classifier).
        if Self::g_sttrlane(w) {
            return self.b_sttr(bus, pc, w);
        }

        // LDST-int 0x1c: gate shared via g_ldst, body lives in
        // b_ldst (M114 shared body, also used by the TB classifier).
        if Self::g_ldst(w) {
            return self.b_ldst(bus, pc, w);
        }

        // Atomics (M57 Linux-track, single-core model): everything the
        // kernel's early boot uses executes with acquire/release folded
        // (no SMP observers yet). Class gate: bits[29:24]==0b001000
        // (exclusive family: 0xC8/0x88 LDAXR/STLXR/LDAR/STLR/CAS) PLUS
        // the B/H-exclusive forms (stlrb 0x089FFC01 / stxrb / ldxrb /
        // ldarb — fullspin-proven: NO separate class exists. Recomputed
        // by hand: 0x089FFC01 >> 24 = 0x08, & 0x3f = 0b001000 — the SAME
        // gate as W/X. The "0001xx" comment was arithmetic error
        // (0x08 IS 0b001000, not 0b000100). B/H exclusives reach this
        // lane fine; what faulted them was the 0x1c-arm EXCLUSIVE-GUARD
        // below testing the same wrong constants — fixed with it.)
        // OR the LSE lane = bits[29:24]==0b111000
        // (M60 CORRECTED: NO Rm==0 gate — the old Rs==0 test belonged
        // to three 0x41-niche words, NOT the lane. Real LSE words carry
        // Rs=1/2/4/5/31: stadd B821027F, ldaddal B8E50062, LDAPR
        // B8BFC261/F8BFC261. atom.s proves it.)
        // PLACEMENT IS THE DISCRIMINATOR:
        // this arm sits AFTER the integer STR/LDR (0x1c) arm... EXCEPT
        // the LSE lane (bits[29:24]==0b111000) must ALSO survive the
        // 0x1c arm: the 0x1c test is bits[29:25]==11100 which MATCHES
        // 111000 (bit24==0), so LSE words with bit24==0 + bit21==0
        // (stadd B821027F, ldadd B8210062, swp B8218062, cas 88A17C62
        // — all bit24==0/bit21==0-or-1...) reach the 0x1c arm FIRST.
        // M60 PROOF this is safe: the 0x1c arm's (bit11,bit10) switch
        // rejects them — stadd's b11_10==00 takes the UNSCALED path
        // with imm9 = bits[20:12] = Rs+op = garbage offset, executing
        // a wrong-address RMW instead of faulting. Words that DO reach
        // the lane (bit24==1: B8E50062-ldaddal, B8BFC261-LDAPR,
        // B861027F-staddl...) prove the lane works; the bit24==0
        // siblings die in 0x1c first. Fix: gate the 0x1c arm to
        // bit24==1 (plain U12/imm9 forms only)... (see edit below).
        // (including the 253 guest post-index/reg-off words that share
        // Rm==0) — only words the 0x1c arm rejects reach here. The old
        // gate (top8 0x08/0x18, placed early) missed the entire 0xC8
        // family, so LDAXR/STLXR/CAS faulted Illegal (e.g. 0xC85FFC60
        // at the 1.15M-fault point). Truth: cas=C8A07C41 casa=C8E07C41
        // casl=C8A0FC41 casal=C8E0FC41 swp=F8208041 ldadd=F8200041
        // stlr=C89FFC20 ldar=C8DFFC20 ldaxr=C85FFC20 stlxr=C802FC20
        // casp=48207C82. Field map: o0=bit15 (0=exclusive family,
        // 1=LSE lane), L=bit22, Rs=bits[20:16].
        // M93e STTR/LDTR EXCLUSION (assembler truth 2026-09-28: the
        // 6-bit class gate 111000 MATCHES every STTR/LDTR word
        // (`sttr xzr,[x0]`=0xF800081F>>24 = 0xF8, &0x3f = 0b111000 —
        // same as stadd 0xB821005F), and this lane sits BEFORE the
        // 0x1c arm, so it steals STTR/LDTR first. Real LSE words all
        // carry o1==1 (bit21==1: ldadd/swp; CAS is class 001000, not
        // 111000, proven by excl.s decode). STTR/LDTR have o1==0
        // (bit21==0) + b11_10==0b10 + opc 00/01 + V==0 (NO size gate —
        // X forms are size==0b11, proven by sttr.s truth table).
        // Exclude exactly that shape here (narrow + disjoint: no real
        // LSE word matches). The standalone STTR/LDTR lane above owns
        // the excluded words.
        if (((w >> 24) & 0x3f) == 0b001000 || ((w >> 24) & 0x3f) == 0b111000)
            && !(((w >> 25) & 0x1f) == 0b11100
                && bits(w, 26, 26) == 0
                && (bits(w, 23, 22) == 0b00 || bits(w, 23, 22) == 0b01)
                && bits(w, 24, 24) == 0
                && bits(w, 21, 21) == 0
                && ((bits(w, 11, 11) << 1) | bits(w, 10, 10)) == 0b10)
        {
            let o0 = bits(w, 15, 15);
            let l = bits(w, 22, 22);
            let o1 = bits(w, 21, 21);
            // M60 o2-FIX (assembler truth, excl.s — the M57 comment
            // below was WRONG: o2 is bits[23:21], a 3-bit field, and
            // bit20 is Rs's LOW BIT on stores / part of Rs==31 on
            // loads — never an opcode bit): o2 MUST be bits(w,23,21).
            // With o2=bit20 the o0==0/o1==0 family arm's o2==1 gates
            // matched bit20==1 words (LDXR/LDAXR/STLR/LDAR, whose Rs=31
            // sets bit20) and MISSED real o2==010/100/110 — so ldxr/
            // stlr/ldar faulted and CAS (bit20==0) fell to Err(ill).
            let o2 = bits(w, 23, 21);
            // Rs is bits[20:16] (status dest on STXR/STLXR stores,
            // comparand on CAS, 31 on LDXR/LDAXR/STLR/LDAR).
            let rs = bits(w, 20, 16) & 0x1f;
            // Exclusive family: LDXR/LDAXR (o2==010/L==1 loads) vs
            // STLR/LDAR (o2==100/110) vs STADD-one-byte (hoisted
            // below) vs CAS-family (o1==1, dedicated arm below).
            // LDAPR-proper 0xB8BFC261 faults honestly until a real one
            // is observed — no golden executes it. (The M58 LDAPR arm
            // that stood here is deleted: it executed the spin word as
            // a wrong-base load; the spin word is STXR per the
            // disassembler and runs in the STXR arm above.)
            // M57 o2==000 SHAPE (0xC8047C62, kernel-proven): STXR/
            // STLXR (o2==000, handled by the STXR arm above) and the
            // STADD-one-byte hoist below (op==111/L==0/o1==0) share
            // this lane; loads (LDXR/LDAXR o2==010) are gated
            // explicitly below.
            // M60 STXR-FIRST (disassembler-proven): the o2==000 stores
            // (STXR/STLXR) NEVER reach this lane — the unconditional
            // STXR arm above consumes class-00100/L==0/o1==0/o2==000
            // first (all widths, both o0 values). What remains here
            // with L==0 is STADD-one-byte (0xC8 lane) + CAS-family
            // (o1==1) + LDAPR (LSE lane, o0==1 gated below) — so the
            // op14:12==0b111 + L==0 hoist below is STADD, full stop
            // (no rd==31 gate needed: every word arriving here with
            // that shape IS an addend-store; STXR twins are gone).
            // M57 STADD-ARM ORDER (0xC803FE62 has o0==1): the STADD
            // check must run BEFORE the o0==0/o1==0 family gate, so it
            // is hoisted out here (matches both o0 values).
            // M60 LDAXR-EXEMPT (stlcheck-proven): LDAXR/LDAR (L==1)
            // must NEVER take this store hoist — ldaxr-w0 0x885FFE60
            // carries op==111/o1==0/L==1 and RMW-ADDed [x19]+=x0,
            // corrupting the ticket lock (mem 0x103 -> 0x9387308).
            // STADD-one-byte is L==0-only, so gate on l==0 (already)
            // AND require the o2==000 store shape... o2 is 010 here,
            // so the clean gate is o2==000. L==1 loads fall through
            // to the family arm regardless of op bits.
            if bits(w, 14, 12) == 0b111 && o1 == 0 && l == 0 && o2 == 0b000 {
                // One-byte STADD (disassembler: 0xC8047C62 =
                // `stxr w4,x2,[x3]`, 0xC803FE62 = `stlxr w3,x2,[x19]`;
                // addend is the Rm field bits[20:16] — Rs=4/Rt=2 and
                // Rs=3/Rt=2 respectively — NOT Rd. Plain RMW-ADD, no
                // status, no write-back.
                // M60 WIDTH (same fix): W=4B, X=8B by bits[31:30].
                let addr = self.rsp(rn);
                let size_b: u64 = 1u64 << bits(w, 31, 30);
                let old = bus.read(addr, size_b).map_err(|_| Fault::UnmappedData(addr))?;
                let v = self.r(rs);
                let res = old.wrapping_add(v & mask(size_b)) & mask(size_b);
                bus.write(addr, size_b, res).map_err(|_| Fault::UnmappedData(addr))?;
                return Ok(());
            }
            // Exclusive family (M60 assembler truth, excl.s — field map
            // CORRECTED: o2 is bits[23:21], NOT bit20 — the M57 comment
            // claiming "bit20 doubles as o2" was wrong and mis-gated
            // every load/store below):
            //   o2==010 + L==1 + Rs==31 -> LDXR/LDAXR (load; o0=acquire)
            //   o2==010 + L==1 + Rs!=31 -> (unallocated; fault honestly)
            //   o2==100 + L==0 + Rs==31 -> STLR (o0==1 always)
            //   o2==110 + L==1 + Rs==31 -> LDAR (o0==1 always)
            //   o2==101/111 + o1==1     -> CAS-family (store/RMW)
            //   o2==000 + L==0 + o1==0  -> STXR/STLXR (handled above)
            // STADD-one-byte (0xC8 lane, op==111/L==0/o1==0) is hoisted
            // above. LDAPR-proper 0xB8BFC261 faults honestly until a
            // real one is observed — no golden executes it. (The M58
            // LDAPR arm that stood here is deleted: it executed the
            // spin word as a wrong-base load; the spin word is STXR
            // per the disassembler and runs in the STXR arm above.)
            // M60 o0-DROP (bh.s: stlrb 0x089FFC01 has o0==1, ldxrb
            // 0x085F7E62 has o0==0 — o0 is acquire-hint-only on loads
            // AND stores in this family; the `o0==0` gate rejected every
            // STLR/LDAR/STLRB/STLRH/LDAR-form into Err(ill)).
            if o1 == 0 {
                let addr = self.rsp(rn);
                // M60 ACQUIRE-LOAD WIDTH (fullspin-proven): LDAXR is NOT
                // gated on o0 — ldaxr-w0 0x885FFE60 has o0==1, ldxr-w1
                // 0x885F7E61 has o0==0, same o2==010/L==1. The old
                // `o0==0` gate rejected LDAXR into Err(ill)... which the
                // kernel never survived to report because the window
                // trace ran first. BOTH o0 values load here; o0 is only
                // the acquire hint (folded, single-core).
                if o2 == 0b010 && l == 1 {
                    // Load: LDXR/LDAXR (acquire by o0). Rs==31 ALWAYS
                    // (disassembler: ldxr/ldaxr w2/x2 all Rs=31).
                    // M60 WIDTH FIX (spin-proven): size is bits[31:30]
                    // DIRECTLY (W=4B zero-extended, X=8B) — NOT sf. sf
                    // is bit31 ALONE (0xC8/0x88 both sf=1 for W AND X),
                    // so `if sf {8} else {4}` read 8 bytes for every
                    // W-load and smeared the neighbor dword into Rd —
                    // the wfe-spin's ldxr-w1 then never equaled sxtw-x0
                    // and the kernel parked at 2M forever.
                    if rs != 31 {
                        return Err(ill);
                    }
                    let nbytes = 1u64 << bits(w, 31, 30);
                    let v = bus.read(addr, nbytes).map_err(|_| Fault::UnmappedData(addr))?;
                    // M69 MONITOR: record the reservation (addr+value
                    // +size) for the STXR/CAS success check below.
                    self.excl_addr = addr;
                    self.excl_val = v & mask(nbytes);
                    self.excl_size = nbytes;
                    self.excl_valid = true;
                    if bus.ncores > 1 { bus.note_excl(self.core_id as usize, addr, nbytes); }
                    self.w(rd, v, nbytes == 8);
                } else if (o2 == 0b100 && l == 0) || (o2 == 0b110 && l == 1) {
                    // STLR (o2==100/L==0) / LDAR (o2==110/L==1):
                    // Rs==31 always (stlrb/ldarb/h + W/X forms agree).
                    // M60 WIDTH (same fix as LDXR above): W=4B, X=8B by
                    // bits[31:30], never sf. (o0 gate dropped with the
                    // LDAXR fix above: STLR/LDAR always carry o0==1 per
                    // excl.s, but gating on it adds nothing — o2+L+Rs
                    // already discriminate.)
                    // M105 LDAR (objdump-proven 7.6B: the freed ticket-
                    // lock waiter at +0x28 runs 0x88DFFE60 = `ldar w0,
                    // [x19]` (o2==110/L==1/Rs==31/Rt=0/Rn=19/size=W).
                    // This arm loads it correctly (plain load into Rt);
                    // the M105 note that stood here misread the word as
                    // STLXR (it is LDAR — STLXR is o2==000, stl.s) and
                    // is deleted.)
                    if rs != 31 {
                        return Err(ill);
                    }
                    if l == 1 {
                        let nbytes = 1u64 << bits(w, 31, 30);
                        let v = bus.read(addr, nbytes).map_err(|_| Fault::UnmappedData(addr))?;
                        self.w(rd, v, nbytes == 8);
                    } else {
                        let nbytes = 1u64 << bits(w, 31, 30);
                        let v = if nbytes == 8 { self.r(rd) } else { self.r(rd) & 0xffff_ffff };
                        bus.write(addr, nbytes, v).map_err(|_| Fault::UnmappedData(addr))?;
                    }
                } else if o2 == 0b101 || o2 == 0b111 {
                    // CAS-family (o1==1 guaranteed by the o0==0/o1==0
                    // gate... NO — this arm's gate is o1==0. CAS carries
                    // o1==1, so CAS never reaches here; it needs the
                    // dedicated arm below. Fault honestly.
                    return Err(ill);
                } else {
                    // o2==000 (STXR/STLXR: handled above) or anything
                    // else: UNREACHABLE — fault honestly so the next
                    // word names itself instead of executing wrong.
                    return Err(ill);
                }
                return Ok(());
            }
            // M60 STXP (stxp-probe: 0xC8200C9A `stxp w0,x26,x3,[x4]` at
            // the 25.8M point — exclusive PAIR store, o2==001/L==0/
            // o1==1/size==11 (X): plain 2×size store of Rt+Rt2 + status
            // 0 into Rs (single-core: always succeeds). MUST precede the
            // CASP arm (same o1==1/o2==001 shape class; Rt2!=31 + Rs==0
            // discriminates: CASP carries comparand pairs Rs/Rs2).
            // Truth: stxp-w 0x88230022 (size=10, Rs=3/Rt=2/Rt2=0),
            // stxp-x 0xC8230022, KERN 0xC8200C9A (Rs=0/Rt=26/Rt2=3/Rn=4).
            // Gate: Rt2!=31 (CASP's Rt2 field reads 31: casp 0x48227C80
            // has Rs=2/Rt=0/Rt2=31 — a COMPARAND pair, not a store pair;
            // STXP always carries a real second data reg). STXP with
            // Rs!=0 is NORMAL: stxp-w carries Rs=3 status, only KERN used
            // Rs=0. The old rs==0 gate rejected every non-KERN STXP.
            if o1 == 1 && o2 == 0b001 && l == 0 {
                let rt2 = bits(w, 14, 10);
                if rt2 != 31 {
                    let nbytes = 1u64 << bits(w, 31, 30);
                    let addr = self.rsp(rn);
                    let v1 = if nbytes == 8 { self.r(rd) } else { self.r(rd) & 0xffff_ffff };
                    let v2 = if nbytes == 8 { self.r(rt2) } else { self.r(rt2) & 0xffff_ffff };
                    bus.write(addr, nbytes, v1).map_err(|_| Fault::UnmappedData(addr))?;
                    bus.write(addr.wrapping_add(nbytes), nbytes, v2).map_err(|_| Fault::UnmappedData(addr))?;
                    self.w(rs, 0, false);
                    return Ok(());
                }
            }
            // CAS-family (M60 assembler truth, excl.s): o2==101/111 +
            // o1==1 (any o0/L: cas/casa/casl/casal + B/H/W/X). Rs =
            // comparand, Rt = new value; Rd=old always. Single-core:
            // plain compare-and-swap.
            // M60 WIDTH (same fix as LDXR above): W=4B, X=8B by
            // bits[31:30], never sf (sf==1 for both W-cas 88A17C62
            // and X-cas C8A17C62, so sf read 8B for W and smeared
            // the neighbor dword into Rt).
            // M60 LDXP (ldxp-probe: 0xc87f0022 `ldxp x2,x0,[x1]` at the
            // 100M fault point — exclusive PAIR load, o2==011/L==1/
            // o1==1/Rs==31/Rt2==Rt's pair): plain 2×size load into Rt
            // +Rt2 (single-core: no exclusivity tracking). MUST precede
            // the CAS arm (same o1==1/o2==111 shape; Rs==31 + Rt2!=31
            // discriminates: CAS carries a real comparand Rs).
            if o1 == 1 && o2 == 0b011 && l == 1 && rs == 31 {
                let nbytes = 1u64 << bits(w, 31, 30);
                let rt2 = bits(w, 14, 10);
                let addr = self.rsp(rn);
                let v1 = bus.read(addr, nbytes).map_err(|_| Fault::UnmappedData(addr))?;
                let v2 = bus.read(addr.wrapping_add(nbytes), nbytes).map_err(|_| Fault::UnmappedData(addr))?;
                self.w(rd, v1, nbytes == 8);
                self.w(rt2, v2, nbytes == 8);
                return Ok(());
            }
            if o1 == 1 && (o2 == 0b101 || o2 == 0b111) {
                let nbytes = 1u64 << bits(w, 31, 30);
                let size_b = nbytes;
                let addr = self.rsp(rn);
                let old = bus.read(addr, size_b).map_err(|_| Fault::UnmappedData(addr))?;
                let cmp = if size_b == 8 { self.r(rs) } else { self.r(rs) & 0xffff_ffff };
                let new = if size_b == 8 { self.r(rd) } else { self.r(rd) & 0xffff_ffff };
                // CAS semantics: if mem==cmp, mem=new; Rt=old always.
                // (M60 CORRECTED: the old code wrote Rd=old — but on
                // the CAS lane Rd-field IS Rt (comparand is Rs): cas
                // w1,w2,[x3]=0x88A17C62 has Rs=1/Rt=2 — old value goes
                // to Rt=w2, NOT to a separate Rd. Verified against the
                // disassembler field map, same as STXR above.)
                // M69 MONITOR: a CAS only stores when the memory also
                // matches the LDXR reservation (stale-comparand unlock
                // CASAL must fail once the lock word moved on — see the
                // excl_* field comment). The Rt=old writeback happens
                // regardless (like hardware's failed-CAS old return).
                let reserved_ok = if self.excl_valid && self.excl_addr == addr && self.excl_size == size_b {
                    old == (self.excl_val & mask(size_b))
                } else {
                    // No reservation (plain CAS without LDXR, e.g. the
                    // 0xC8A07C41 plain-CAS word): compare-only, no
                    // monitor gate — matches the old behavior exactly.
                    true
                };
                self.excl_valid = false;
                if bus.ncores > 1 { bus.clear_excl_note(self.core_id as usize); }
                if old == (cmp & mask(size_b)) && reserved_ok {
                    bus.write(addr, size_b, new & mask(size_b))
                        .map_err(|_| Fault::UnmappedData(addr))?;
                }
                self.w(rd, old, size_b == 8);
                return Ok(());
            }
            // LSE RMW ACQUIRE FORMS (M104 assembler truth atom6.s,
            // kernel-proven 6.967B: LDADD/LDCLR/LDEOR/LDSET/SWP acquire
            // twins carry o1==1 + o2==101/111 while the plain twins
            // carry o1==1 + o2==001 — SAME op map
            // (op=bits[15:14]: 00=ADD,01=CLR,10=EOR,11=SET; o0==1
            // selects SWP), SAME single-core semantics (mem=op(old,Rs),
            // Rt=old; Rt==31 writes nothing back). The old lane below
            // admitted ONLY o2==001/011, so every o2==101/111 RMW
            // (ldsetal 0xB8A03260 at the ticket-lock acquire, ldaddal,
            // swpal, ...) fell through to the o1==0 one-byte STADD
            // hoist (op14:12==011 != 000, silently skipped) and died
            // Err(ill) — init wedged in the ticket waiter at b9dc80
            // forever. Atom6.s truth table: CAS stays o2==101
            // (class 001000, exclusive lane) and NEVER collides — the
            // o2==101/111 CAS arm below is untouched.
            if o1 == 1 && (o2 == 0b001 || o2 == 0b011 || o2 == 0b101 || o2 == 0b111) {
                // M104b SIGNED-OP TRUTH (opfull.s: op=bits[15:12] is a
                // 4-bit field — 0000=ADD,0001=CLR,0010=EOR,0011=SET,
                // 0100=SMAX,0101=SMIN,0110=UMAX,0111=UMIN,1000=SWP.
                // The old bits[15:14] map aliased LDSET(0011) onto
                // 00=ADD (lock OR became lock += addend — never
                // unlocks). op4==1000 selects SWP (plain exchange,
                // ignores the ALU op); signed min/max implement real
                // signed/unsigned comparisons at the access width.
                let op4 = bits(w, 15, 12);
                // LSE size is bits[31:30] DIRECTLY (00=B,01=H,10=W,11=X
                // — atom.s: ldaddb=38.., staddh=78.., stadd= B8..,
                // stadd-x=F8..). NOT sf-derived (sf==1 for BOTH the W
                // stadd B821027F and the X stadd F821027F).
                let size_b: u64 = match bits(w, 31, 30) {
                    0b00 => 1,
                    0b01 => 2,
                    0b10 => 4,
                    _ => 8,
                };
                let addr = self.rsp(rn);
                let old = bus.read(addr, size_b).map_err(|_| Fault::UnmappedData(addr))?;
                let a = self.r(rs) & mask(size_b);
                // SWP REG ORDER (ARM ARM, instructionsets.com: SWP Ws,
                // Wt, [Xn] — "address ← Xn; old ← [address]; [address]
                // ← Ws; Wt ← old". Rs IS the store source, Rt IS the
                // load dest: mem=Rs, Rt=old. The old code had it
                // BACKWARDS (mem=Rt, dropping the stored value) —
                // kernel-proven 7.6B: ticket-lock swp stuck at 0x101
                // forever (init wedged at b9dc80).
                let res = if op4 == 0b1000 {
                    a
                } else {
                    match op4 {
                        0b0000 => old.wrapping_add(a) & mask(size_b),
                        0b0001 => (old & !a) & mask(size_b),
                        0b0010 => (old ^ a) & mask(size_b),
                        0b0011 => (old | a) & mask(size_b),
                        0b0100 => {
                            let s = size_b * 8;
                            let sh = 64 - s;
                            let so = ((old << sh) as i64 >> sh) as i64;
                            let sa = ((a << sh) as i64 >> sh) as i64;
                            (so.max(sa) as u64) & mask(size_b)
                        }
                        0b0101 => {
                            let s = size_b * 8;
                            let sh = 64 - s;
                            let so = ((old << sh) as i64 >> sh) as i64;
                            let sa = ((a << sh) as i64 >> sh) as i64;
                            (so.min(sa) as u64) & mask(size_b)
                        }
                        0b0110 => (old.max(a)) & mask(size_b),
                        _ => (old.min(a)) & mask(size_b),
                    }
                };
                bus.write(addr, size_b, res).map_err(|_| Fault::UnmappedData(addr))?;
                if rd != 31 {
                    self.w(rd, old, size_b == 8);
                }
                return Ok(());
            }
            // LSE CAS + LDAPR (o2==101/111, o1==1): Rs==31 marks LDAPR
            // (plain load, o0==1, op==100: b8bfc261/f8bfc261 W/X +
            // B/H forms); else CAS (Rs=comparand, Rt=new, Rt=old).
            // M104 ORDER (the RMW-acquire arm directly above owns
            // o2==101/111 RMW-acquire words — LDSETAL/LDADDAL/SWPAL —
            // which MUST NOT fall into this CAS arm: on the RMW lane
            // Rs IS the addend (not a comparand) and Rd IS the dest
            // (not the new value), so CAS compare-and-swap semantics
            // would corrupt the lock word. This arm fires ONLY for
            // genuine CAS: op=bits[15:14]==0b11 (atom6.s: every CAS
            // word — casa/casal/cas/casl/casb — carries op==11, while
            // every RMW word — ldadd/ldset/swp plain+acquire — carries
            // op==00/01/10). LDAPR (Rs==31) unchanged.
            if o1 == 1 && (o2 == 0b101 || o2 == 0b111) && bits(w, 15, 14) == 0b11 {
                let size_b: u64 = match bits(w, 31, 30) {
                    0b00 => 1,
                    0b01 => 2,
                    0b10 => 4,
                    _ => 8,
                };
                let addr = self.rsp(rn);
                if rs == 31 {
                    // LDAPR (load-acquire RCpc): plain load.
                    let v = bus.read(addr, size_b).map_err(|_| Fault::UnmappedData(addr))?;
                    self.w(rd, v, size_b == 8);
                    return Ok(());
                }
                let old = bus.read(addr, size_b).map_err(|_| Fault::UnmappedData(addr))?;
                let cmp = self.r(rs) & mask(size_b);
                let new = self.r(rd) & mask(size_b);
                if old == (cmp & mask(size_b)) {
                    bus.write(addr, size_b, new & mask(size_b))
                        .map_err(|_| Fault::UnmappedData(addr))?;
                }
                self.w(rd, old, size_b == 8);
                return Ok(());
            }
            if o0 == 1 && l == 1 && o1 == 0 {
                // LSE atomics (CAS/CASP/SWP/LDADD/...): single-core
                // execute-as-plain-RMW. Decode size/regs by form:
                // CAS: Rs holds comparand, Rt new value.
                // M60 WIDTH (same fix): W=4B, X=8B by bits[31:30].
                let is_pair = bits(w, 30, 30) == 0 && o2 == 1;
                if is_pair {
                    // CASP: compare-and-swap pair (8B or 16B by bit30).
                    let rs2 = bits(w, 10, 10);
                    let _ = (rs2, rn, rd);
                    return Err(ill); // pair CAS: next slice if hit
                }
                let nbytes = 1u64 << bits(w, 31, 30);
                let size_b: u64 = nbytes;
                let addr = self.rsp(rn);
                let old = bus.read(addr, size_b).map_err(|_| Fault::UnmappedData(addr))?;
                let cmp = self.r(rs);
                let new = self.r(rd);
                // CAS semantics: if mem==cmp, mem=new; Rd=old always.
                // SWP/LDADD share the encoding lane; treat unknown
                // op2 as CAS-shape (kernel's early use is CAS loops).
                let op = bits(w, 23, 21);
                if op == 0b000 || op == 0b001 {
                    if old == (cmp & mask(size_b)) {
                        bus.write(addr, size_b, new & mask(size_b))
                            .map_err(|_| Fault::UnmappedData(addr))?;
                    }
                    self.w(rd, old, size_b == 8);
                } else {
                    // SWP/LDADD/LDCLR/LDEOR/LDSET shape: mem=new(op)old,
                    // Rd=old. Implement SWP + ADD exactly; others as SWP
                    // (single-core: ordering-only difference).
                    let res = if op == 0b011 {
                        old.wrapping_add(cmp & mask(size_b)) & mask(size_b)
                    } else {
                        new & mask(size_b)
                    };
                    bus.write(addr, size_b, res).map_err(|_| Fault::UnmappedData(addr))?;
                    self.w(rd, old, size_b == 8);
                }
                return Ok(());
            }
            // One-byte LSE (M57 Linux-track, assembler truth enc-1b):
            // STADD/STCLR/STEOR/STSET (no return register): o0==0,
            // L==0, op==0b000, size==0b11-with-Rt==0b11111. Single-core:
            // plain RMW, no register written back. Encodings: stadd=
            // 0xF820007F stclr=0xF820107F steor=0xF820207F stset=
            // 0xF820307F (+W forms size==0b10, +L acquire forms).
            // The fault word 0xC8047C62 is... NOT this (top8 0xC8 =
            // exclusive lane, not LSE) — it falls through to Err(ill)
            // below, correctly: it is an exclusive-form word the next
            // slice names.
            // M60 WIDTH (same fix): size by bits[31:30].
            if o0 == 0 && l == 0 && bits(w, 23, 21) == 0b000 && rd == 31 {
                let size_b: u64 = 1u64 << bits(w, 31, 30);
                let addr = self.rsp(rn);
                let old = bus.read(addr, size_b).map_err(|_| Fault::UnmappedData(addr))?;
                let v = self.r(rs);
                let op = bits(w, 14, 12);
                let res = match op {
                    0b000 => old.wrapping_add(v & mask(size_b)) & mask(size_b),
                    0b001 => (old & !(v & mask(size_b))) & mask(size_b),
                    0b010 => (old ^ (v & mask(size_b))) & mask(size_b),
                    _ => (old | (v & mask(size_b))) & mask(size_b),
                };
                bus.write(addr, size_b, res).map_err(|_| Fault::UnmappedData(addr))?;
                return Ok(());
            }
            // M104 LDSET/LDADD/LDCLR/LDEOR/SWP ACQUIRE FORMS (assembler
            // truth atom5.s, kernel-proven 6.967B: `ldsetal w0,w0,[x19]`
            // =0xB8A03260 carries o2==0b101 + o1==1 + o0==0 + L==0 —
            // the ACQUIRE RMW shape (L is the acquire bit, NOT a
            // load/store discriminator on this lane). The old code only
            // admitted the L==1 LSE lane above (o2==001/011) and the
            // o2==101/111 CAS arm below, so LDSETAL fell into the o1==0
            // one-byte STADD hoist (op14:12==011 != 000, silently
            // skipped) and died Err(ill) at the ticket-lock acquire —
            // init wedged in the ticket waiter at b9dc80 forever. Truth:
            // LDADD/LDCLR/LDEOR/LDSET/SWP acquire forms are o1==1 +
            // o2==101/111 with op=bits[15:14] selecting the ALU op
            // (00=ADD,01=CLR,10=EOR,11=SET; o0==1 selects SWP); the
            // plain (non-acquire) twins live on the o1==1/o2==001/011
            // lane above with the same op map. Single-core: plain RMW
            // (old = mem, mem = op(old, Rs), Rt = old); STADD (Rt==31)
            // writes nothing back. Atom5.s: all 12 acquire+plain forms
            // verified (casa/casal/cas/casl/casb/swp/swpl/ldadd/ldaddl/
            // ldset/ldsetl all o2==101/111-or-001 as documented).
            if o1 == 1 && (o2 == 0b101 || o2 == 0b111) {
                // M104b op4 MAP (opfull.s: op=bits[15:12] is 4-bit —
                // 0000=ADD..0111=UMIN,1000=SWP — NOT bits[15:14]. The
                // old 2-bit map aliased LDSET(0011)→ADD. SWP never
                // carries o0==1+op==10 here (that was the old wrong
                // map's reading of swp's 1000); SWP is op4==1000.
                let size_b: u64 = match bits(w, 31, 30) {
                    0b00 => 1,
                    0b01 => 2,
                    0b10 => 4,
                    _ => 8,
                };
                let addr = self.rsp(rn);
                let old = bus.read(addr, size_b).map_err(|_| Fault::UnmappedData(addr))?;
                let a = self.r(rs) & mask(size_b);
                let op4 = bits(w, 15, 12);
                let res = if op4 == 0b1000 {
                    // SWP (ARM ARM: mem=Rs, Rt=old — same order as the
                    // pre-arm and the 0x1c lane).
                    a
                } else {
                    match op4 {
                        0b0000 => old.wrapping_add(a) & mask(size_b),
                        0b0001 => (old & !a) & mask(size_b),
                        0b0010 => (old ^ a) & mask(size_b),
                        0b0011 => (old | a) & mask(size_b),
                        0b0100 => {
                            let s = size_b * 8;
                            let sh = 64 - s;
                            let so = ((old << sh) as i64 >> sh) as i64;
                            let sa = ((a << sh) as i64 >> sh) as i64;
                            (so.max(sa) as u64) & mask(size_b)
                        }
                        0b0101 => {
                            let s = size_b * 8;
                            let sh = 64 - s;
                            let so = ((old << sh) as i64 >> sh) as i64;
                            let sa = ((a << sh) as i64 >> sh) as i64;
                            (so.min(sa) as u64) & mask(size_b)
                        }
                        0b0110 => (old.max(a)) & mask(size_b),
                        _ => (old.min(a)) & mask(size_b),
                    }
                };
                bus.write(addr, size_b, res).map_err(|_| Fault::UnmappedData(addr))?;
                if rd != 31 {
                    self.w(rd, old, size_b == 8);
                }
                return Ok(());
            }
            return Err(ill);
        }

        // Data-processing (immediate): op0 = bits(28:25). Body lives in
        // b_dataimm (M114 shared body, also used by the TB classifier);
        // gate shared via g_dataimm (disjointness: see its comment).
        if Self::g_dataimm(w) {
            return self.b_dataimm(bus, pc, w);
        }

        // AdvSIMD extras (the few vector forms guests use; everything
        // else vector faults like the stock core, so parity holds):
        // DUP general (all arrangements) + DUP element (all lanes),
        // MOVI (2d #0, 16b #0x20), EOR (.8b/.16b full-128), lane-extract
        // to FP scalar (H/S). Rows
        // machine-derived (mask,value); Q file holds vectors (top
        // halves zeroed on write — unobservable while other vector
        // ops fault).
        {
            let rd = bits(w, 4, 0);
            let rn = bits(w, 9, 5);
            let rm = bits(w, 20, 16);
            // DUP general (M78: all arrangements from Wn/Xn) + DUP element
            // (all lanes from Vn). Replicate esz bits across Q?128:64
            // (Q=0 writes the low 64 only — top zeroed per the file
            // convention). Masks/values machine-derived (dup.s):
            // general (w&0xBFE0FC00)==0x0E000C00, element
            // (w&0xBF00FC00)==0x0E000400 — verified disjoint from each
            // other and every other extras row (dupcheck). esz = 8<<ctz
            // of the size field (general imm5[20:16], element combined
            // [23:16] where index = C>>(k+1)); general source is Wn for
            // esz<64 else Xn (Rn=31/XZR reads 0 — M51-verified). Subsumes
            // the old exact DUP-4h/DUP-2d rows (identical semantics —
            // fuzzer goldens byte-identical after regen). Non-single-bit
            // sizes, 2d-with-Q=0 (no 1d form), and out-of-range element
            // indices fault honestly.
            if (w & 0xBFE0_FC00) == 0x0E00_0C00 {
                let imm5 = bits(w, 20, 16);
                if imm5.count_ones() != 1 || imm5 > 8 {
                    return Err(ill);
                }
                let k = imm5.trailing_zeros();
                let esz = 8u32 << k; // 8/16/32/64
                if esz == 64 && bits(w, 30, 30) == 0 {
                    return Err(ill);
                }
                let src = self.r(rn) & (u64::MAX >> (64 - esz));
                let lanes = (if bits(w, 30, 30) == 1 { 128 } else { 64 }) / esz;
                let mut q: u128 = 0;
                for i in 0..lanes {
                    q |= (src as u128) << (i * esz);
                }
                self.q[rd as usize] = q;
                return Ok(());
            }
            if (w & 0xBF00_FC00) == 0x0E00_0400 {
                let c = bits(w, 23, 16);
                let k = c.trailing_zeros();
                if k > 3 {
                    return Err(ill);
                }
                let esz = 8u32 << k;
                if esz == 64 && bits(w, 30, 30) == 0 {
                    return Err(ill);
                }
                let idx = c >> (k + 1);
                if idx >= (16 >> k) {
                    return Err(ill);
                }
                let v = if esz == 64 {
                    (self.q[rn as usize] >> (idx * esz)) as u64
                } else {
                    ((self.q[rn as usize] >> (idx * esz)) & ((1u128 << esz) - 1)) as u64
                };
                let lanes = (if bits(w, 30, 30) == 1 { 128 } else { 64 }) / esz;
                let mut q: u128 = 0;
                for i in 0..lanes {
                    q |= (v as u128) << (i * esz);
                }
                self.q[rd as usize] = q;
                return Ok(());
            }
            // LD1/ST1 single + 2/3/4-register (M78: busybox memcpy —
            // `ld1 {v1.16b},[x2],#16` El0Trap-looped at 0x400d9c until
            // this row landed). Family (w&0xBF200000)==0x0C000000
            // ([31]=0, [29:24]=001100, bit21=0 — disjointness proven in
            // ldst1check against every extras row both ways, and the
            // faulting word already proved no earlier arm matches by
            // reaching the M100 trap). L=bit22, R(bit23)=post-index
            // flag, per-reg bytes = Q?16:8 (element size is irrelevant
            // for contiguous transfers), count from [15:12] (7/10/6/2 =
            // 1/2/3/4 regs — LD2/3/4-interleave + LD1R shapes fall out
            // as ill). Post-index: Rm==31 advances by the transfer size
            // (the assembler pins imm==size), else Xn advances by x[Rm]
            // (64-bit, no extend). Rn=31 uses the stack bank (rsp/wsp —
            // EL0 spills reach SP_EL0). Faults map UnmappedData (real
            // demand-paging retry — ELR=pc for aborts, no loop hazard).
            if (w & 0xBF20_0000) == 0x0C00_0000 {
                let l = bits(w, 22, 22);
                let r = bits(w, 23, 23);
                let count = match bits(w, 15, 12) {
                    7 => 1,
                    10 => 2,
                    6 => 3,
                    2 => 4,
                    _ => return Err(ill),
                };
                let per: u64 = if bits(w, 30, 30) == 1 { 16 } else { 8 };
                let total = count as u64 * per;
                let base = self.rsp(rn);
                let mut addr = base;
                for i in 0..count {
                    let rt = (rd + i) & 31;
                    if l == 1 {
                        let v = if per == 16 {
                            let lo = bus.read(addr, 8).map_err(|_| Fault::UnmappedData(addr))?;
                            let hi = bus.read(addr.wrapping_add(8), 8).map_err(|_| Fault::UnmappedData(addr))?;
                            ((hi as u128) << 64) | lo as u128
                        } else {
                            bus.read(addr, 8).map_err(|_| Fault::UnmappedData(addr))? as u128
                        };
                        self.q[rt as usize] = v;
                    } else {
                        let v = self.q[rt as usize];
                        bus.write(addr, 8, v as u64).map_err(|_| Fault::UnmappedData(addr))?;
                        if per == 16 {
                            bus.write(addr.wrapping_add(8), 8, (v >> 64) as u64).map_err(|_| Fault::UnmappedData(addr))?;
                        }
                    }
                    addr = addr.wrapping_add(per);
                }
                if r == 1 {
                    let inc = if rm == 31 { total } else { self.r(rm) };
                    self.wsp(rn, base.wrapping_add(inc), true);
                }
                return Ok(());
            }
            // CMEQ/CMGE/CMGT/CMLT/CMLE-against-zero + CMTST (M78:
            // busybox string loops — `cmeq v2.16b,v1.16b,#0` El0Trap-
            // looped at 0x400da0 until this row landed). Zero-compare
            // family (w&0x9F3F0C00)==0x0E200800 ([31]=0, [28:24]=01110,
            // [21:16]=100000, [11:10]=10); op from S(bit29)+opc[15:12]:
            // EQ={9,0} LE={9,1} GT={8,0} GE={8,1} LT={10,0} ({10,1}
            // unallocated). CMTST (w&0xBF00FC00)==0x0E008C00 (bit29=0 —
            // 3-reg CMEQ/CMGE/CMHI carry S=1 or other [15:10] opcodes,
            // verified disjoint in cmpcheck). esz from size[23:22];
            // lanes over Q?128:64; a true lane is all-ones. Q=0 writes
            // the low 64 only (top zeroed).
            if (w & 0x9F3F_0C00) == 0x0E20_0800 {
                let opc = bits(w, 15, 12);
                let s = bits(w, 29, 29);
                let kind = match (opc, s) {
                    (9, 0) => 0, // EQ
                    (9, 1) => 1, // LE
                    (8, 0) => 2, // GT
                    (8, 1) => 3, // GE
                    (10, 0) => 4, // LT
                    _ => return Err(ill),
                };
                let esz = 8u32 << bits(w, 23, 22);
                let lanes = (if bits(w, 30, 30) == 1 { 128 } else { 64 }) / esz;
                let lmask = (1u128 << esz) - 1;
                let mut q: u128 = 0;
                for i in 0..lanes {
                    let lane = (self.q[rn as usize] >> (i * esz)) & lmask;
                    let sign = esz < 64 && ((lane >> (esz - 1)) & 1) == 1
                        || esz == 64 && ((lane >> 63) & 1) == 1;
                    let t = match kind {
                        0 => lane == 0,
                        1 => sign || lane == 0,
                        2 => !sign && lane != 0,
                        3 => !sign,
                        _ => sign,
                    };
                    if t {
                        q |= lmask << (i * esz);
                    }
                }
                self.q[rd as usize] = q;
                return Ok(());
            }
            if (w & 0xBF00_FC00) == 0x0E00_8C00 {
                let esz = 8u32 << bits(w, 23, 22);
                let lanes = (if bits(w, 30, 30) == 1 { 128 } else { 64 }) / esz;
                let lmask = (1u128 << esz) - 1;
                let mut q: u128 = 0;
                for i in 0..lanes {
                    let a = (self.q[rn as usize] >> (i * esz)) & lmask;
                    let b = (self.q[rm as usize] >> (i * esz)) & lmask;
                    if (a & b) != 0 {
                        q |= lmask << (i * esz);
                    }
                }
                self.q[rd as usize] = q;
                return Ok(());
            }
            // 3-reg compares CMEQ/CMGE/CMGT/CMHI/CMHS (M78: memcmp —
            // `cmeq v3.16b,v1.16b,v0.16b` El0Trap-looped at 0x400da4
            // until this row landed) + AND/BIC vector logicals. Masks
            // machine-derived (cmp3.s + bic8.s); disjointness proven in
            // cmp3check vs every extras row both ways (AND/BIC also vs
            // the EOR/ORR/BIT/BIF/BSL logicals). S(bit29)+opc[15:10]:
            // EQ={1,100011} GE={0,001111} GT={0,001101} HI={1,001101}
            // HS={1,001111} (no 3-reg LT/LE exist — the assembler
            // demands an immediate). AND = {S0,opc000111,size00},
            // BIC = {S0,opc000111,size01} (BIC's [23:22] is
            // opcode-fixed — bic8/bic16 agree). esz from size[23:22]
            // (compares); AND/BIC are full-width (Q=0 → low 64). True
            // lane = all-ones; Q=0 top zeroed.
            {
                let op3 = w & 0xBF20_FC00;
                let kind = if op3 == 0x2E20_8C00 {
                    0 // EQ
                } else if op3 == 0x0E20_3C00 {
                    1 // GE (signed >=)
                } else if op3 == 0x0E20_3400 {
                    2 // GT (signed >)
                } else if op3 == 0x2E20_3400 {
                    3 // HI (unsigned >)
                } else if op3 == 0x2E20_3C00 {
                    4 // HS (unsigned >=)
                } else {
                    9
                };
                if kind != 9 {
                    let esz = 8u32 << bits(w, 23, 22);
                    let lanes = (if bits(w, 30, 30) == 1 { 128 } else { 64 }) / esz;
                    let lmask = (1u128 << esz) - 1;
                    let mut q: u128 = 0;
                    for i in 0..lanes {
                        let a = (self.q[rn as usize] >> (i * esz)) & lmask;
                        let b = (self.q[rm as usize] >> (i * esz)) & lmask;
                        let t = match kind {
                            0 => a == b,
                            1 => (((a << (64 - esz)) as i64) >> (64 - esz))
                                >= (((b << (64 - esz)) as i64) >> (64 - esz)),
                            2 => (((a << (64 - esz)) as i64) >> (64 - esz))
                                > (((b << (64 - esz)) as i64) >> (64 - esz)),
                            3 => a > b,
                            _ => a >= b,
                        };
                        if t {
                            q |= lmask << (i * esz);
                        }
                    }
                    self.q[rd as usize] = q;
                    return Ok(());
                }
            }
            if (w & 0xBFE0_FC00) == 0x0E20_1C00 {
                let r = self.q[rn as usize] & self.q[rm as usize];
                self.q[rd as usize] = if bits(w, 30, 30) == 0 {
                    r & 0xffff_ffff_ffff_ffff
                } else {
                    r
                };
                return Ok(());
            }
            if (w & 0xBFE0_FC00) == 0x0E60_1C00 {
                let r = self.q[rn as usize] & !self.q[rm as usize];
                self.q[rd as usize] = if bits(w, 30, 30) == 0 {
                    r & 0xffff_ffff_ffff_ffff
                } else {
                    r
                };
                return Ok(());
            }
            // ADDP pairwise (M78: string-compare reduction — `addp
            // v5.16b,v2.16b,v2.16b` looped at 0x400db8). Mask
            // (w&0xBF20FC00)==0x0E20BC00 ([31]=0, S(bit29)=0 — the S=1
            // shape is FADDP-float, excluded; [28:24]=01110, [21]=1,
            // opc[15:10]=101111); disjointness vs the compare/logical
            // rows proven in cmp3check-extended (same mask as CMEQ3 etc.,
            // distinct [15:10]). esz from size[23:22]; dest low half =
            // Vn-pair sums, high half = Vm-pair sums (mod 2^esz);
            // Q=0 writes the low 64 only (top zeroed).
            if (w & 0xBF20_FC00) == 0x0E20_BC00 {
                let esz = 8u32 << bits(w, 23, 22);
                let lanes = (if bits(w, 30, 30) == 1 { 128 } else { 64 }) / esz;
                let half = lanes / 2;
                let lmask = (1u128 << esz) - 1;
                let mut q: u128 = 0;
                for i in 0..half {
                    let a = (self.q[rn as usize] >> ((2 * i) * esz)) & lmask;
                    let b = (self.q[rn as usize] >> ((2 * i + 1) * esz)) & lmask;
                    q |= ((a + b) & lmask) << (i * esz);
                }
                for j in 0..half {
                    let a = (self.q[rm as usize] >> ((2 * j) * esz)) & lmask;
                    let b = (self.q[rm as usize] >> ((2 * j + 1) * esz)) & lmask;
                    q |= ((a + b) & lmask) << ((half + j) * esz);
                }
                self.q[rd as usize] = q;
                return Ok(());
            }
            // UMAXP/SMAXP/UMINP/SMINP pairwise (M78: memcmp reduction —
            // `umaxp v6.16b,v2.16b,v2.16b` looped at 0x40076c). S(bit29)+
            // opc[15:10]: UMAX={1,101001} SMAX={0,101001} UMIN={1,101011}
            // SMIN={0,101011} (mask 0xBF20FC00; disjointness proven in
            // maxpcheck vs every extras row both ways). Same pairwise
            // layout as ADDP (low half from Vn pairs, high half from Vm
            // pairs) with max/min instead of add; U compares unsigned,
            // S sign-extended. Q=0 top zeroed.
            {
                let opm = w & 0xBF20_FC00;
                let kind = if opm == 0x2E20_A400 {
                    0 // UMAX
                } else if opm == 0x0E20_A400 {
                    1 // SMAX
                } else if opm == 0x2E20_AC00 {
                    2 // UMIN
                } else if opm == 0x0E20_AC00 {
                    3 // SMIN
                } else {
                    9
                };
                if kind != 9 {
                    let esz = 8u32 << bits(w, 23, 22);
                    let lanes = (if bits(w, 30, 30) == 1 { 128 } else { 64 }) / esz;
                    let half = lanes / 2;
                    let lmask = (1u128 << esz) - 1;
                    let qn = self.q[rn as usize];
                    let qm = self.q[rm as usize];
                    let lane = |qq: u128, idx: u32| (qq >> (idx * esz)) & lmask;
                    let pick = |a: u128, b: u128| -> u128 {
                        if kind == 0 {
                            if a >= b { a } else { b }
                        } else if kind == 2 {
                            if a <= b { a } else { b }
                        } else {
                            let sa = (((a << (64 - esz)) as i64) >> (64 - esz));
                            let sb = (((b << (64 - esz)) as i64) >> (64 - esz));
                            if kind == 1 {
                                if sa >= sb { a } else { b }
                            } else if sa <= sb {
                                a
                            } else {
                                b
                            }
                        }
                    };
                    let mut q: u128 = 0;
                    for i in 0..half {
                        q |= pick(lane(qn, 2 * i), lane(qn, 2 * i + 1)) << (i * esz);
                    }
                    for j in 0..half {
                        q |= pick(lane(qm, 2 * j), lane(qm, 2 * j + 1)) << ((half + j) * esz);
                    }
                    self.q[rd as usize] = q;
                    return Ok(());
                }
            }
            // UMOV/SMOV lane-extract to general (M78: `mov x3,v3.d[0]`
            // looped at 0x400adc). UMOV (w&0xBF00FC00)==0x0E003C00
            // ([15:11]=00111), SMOV ==0x0E002C00 ([15:11]=00101);
            // disjointness proven in umovcheck vs every extras row both
            // ways (same mask as DUP-E/CMTST, distinct [15:10]). C =
            // [23:16] with esz=8<<ctz(C), index=C>>(k+1) (same rule as
            // DUP-element; idx < 16>>k). UMOV zero-extends: Q=0 takes a
            // B/H/S lane to Wd, Q=1 takes the D lane to Xd (mismatched
            // Q/esz fault honestly — the assembler rejects them).
            // SMOV sign-extends: B/H/S lane to Xd (Q=1) or B/H lane to
            // Wd (Q=0; S→W and any D form fault honestly). Rd=31
            // discards (XZR sink, like the FMOV-extract row).
            if (w & 0xBF00_FC00) == 0x0E00_3C00 {
                let c = bits(w, 23, 16);
                let k = c.trailing_zeros();
                if k > 3 {
                    return Err(ill);
                }
                let esz = 8u32 << k;
                let idx = c >> (k + 1);
                if idx >= (16 >> k) {
                    return Err(ill);
                }
                if bits(w, 30, 30) == 0 && esz == 64 {
                    return Err(ill);
                }
                if bits(w, 30, 30) == 1 && esz != 64 {
                    return Err(ill);
                }
                let v = ((self.q[rn as usize] >> (idx * esz))
                    & ((1u128 << esz) - 1)) as u64;
                if rd != 31 {
                    if bits(w, 30, 30) == 0 {
                        self.w(rd, v, false);
                    } else {
                        self.x[rd as usize] = v;
                    }
                }
                return Ok(());
            }
            if (w & 0xBF00_FC00) == 0x0E00_2C00 {
                let c = bits(w, 23, 16);
                let k = c.trailing_zeros();
                if k > 3 {
                    return Err(ill);
                }
                let esz = 8u32 << k;
                if esz == 64 {
                    return Err(ill);
                }
                let idx = c >> (k + 1);
                if idx >= (16 >> k) {
                    return Err(ill);
                }
                if bits(w, 30, 30) == 0 && esz == 32 {
                    return Err(ill);
                }
                let v = ((self.q[rn as usize] >> (idx * esz)) & ((1u128 << esz) - 1)) as u64;
                if rd != 31 {
                    if bits(w, 30, 30) == 0 {
                        let s = (((v << (32 - esz)) as i32) >> (32 - esz)) as u32;
                        self.w(rd, s as u64, false);
                    } else {
                        let s = (((v << (64 - esz)) as i64) >> (64 - esz)) as u64;
                        self.x[rd as usize] = s;
                    }
                }
                return Ok(());
            }
            // MOVI/MVNI/ORR/BIC modified-immediate (M78: memset —
            // `bic v0.8h,#0xf,lsl#8` looped at 0x403310). Family
            // (w&0x9FF80C00)==0x0F000400 ([31]=0, [28:24]=01111,
            // [23:19]=00000 reserved-0, o2[11]=0, bit10=1; Q/op vary).
            // imm8 = [18:16]++[9:5] (sweep-proven over all 8 single-bit
            // values + 17-row matrix). group = cmode[0] (0: move,
            // 1: logical), op = bit29 (move: 0 MOVI / 1 MVNI; logical:
            // 0 ORR / 1 BIC), size/shift = cmode[3:1]: 111 = 8-bit
            // (op0: MOVI-8b; op1: MOVI-64 byte-mask — MVNI-64 does not
            // exist), 100/101 = 16-bit noshift/LSL8, 000..011 = 32-bit
            // LSL 0/8/16/24. Group-1 has no 64-bit (ss 6/7 → ill).
            // Arrangement from Q (8b/16b, 4h/8h, 2s/4s, 1d/2d); MVNI =
            // NOT(pattern); ORR/BIC read-modify-write Rd. Q=0 writes
            // the low 64 only (top zeroed). Subsumes the old exact
            // MOVI-2d-#0/MOVI-16b-#0x20 rows (identical values —
            // fuzzer goldens byte-identical after regen).
            if (w & 0x9FF8_0C00) == 0x0F00_0400 {
                let op = bits(w, 29, 29);
                let cmode = bits(w, 15, 12);
                let grp = cmode & 1;
                let ss = (cmode >> 1) & 7;
                let imm8 = ((bits(w, 18, 16) << 5) | bits(w, 9, 5)) as u64;
                let q = bits(w, 30, 30);
                let width: u128 = if q == 1 { u128::MAX } else { 0xffff_ffff_ffff_ffff };
                // (class, esz, shift): 0 MOVI, 1 MVNI, 2 ORR, 3 BIC.
                let (class, esz, sh) = if grp == 0 && ss == 7 {
                    if op == 0 {
                        (0u32, 8u32, 0u32)
                    } else {
                        (4u32, 64u32, 0u32) // MOVI-64 marker
                    }
                } else if grp == 0 && (ss == 4 || ss == 5) {
                    (if op == 0 { 0 } else { 1 }, 16u32, (ss - 4) * 8)
                } else if grp == 0 && ss <= 3 {
                    (if op == 0 { 0 } else { 1 }, 32u32, ss * 8)
                } else if grp == 1 && ss <= 3 {
                    (if op == 0 { 2 } else { 3 }, 32u32, ss * 8)
                } else if grp == 1 && (ss == 4 || ss == 5) {
                    (if op == 0 { 2 } else { 3 }, 16u32, (ss - 4) * 8)
                } else {
                    return Err(ill);
                };
                let pat: u128 = if class == 4 {
                    // MOVI-64: byte i = 0xFF iff mask bit i set.
                    let mut p: u128 = 0;
                    for i in 0..8u32 {
                        if ((imm8 >> i) & 1) == 1 {
                            p |= 0xFFu128 << (i * 8);
                        }
                    }
                    if q == 0 {
                        p & 0xffff_ffff_ffff_ffff
                    } else {
                        p | (p << 64)
                    }
                } else {
                    let elem = ((imm8 << sh) & (if esz == 16 { 0xffff } else { 0xffff_ffff })) as u128;
                    let per = 128 / esz; // lanes per 128
                    let mut p: u128 = 0;
                    for i in 0..per {
                        p |= elem << (i * esz);
                    }
                    p & width
                };
                let r = match class {
                    0 | 4 => pat,
                    1 => (!pat) & width,
                    2 => (self.q[rd as usize] | pat) & width,
                    _ => (self.q[rd as usize] & !pat) & width,
                };
                self.q[rd as usize] = r;
                return Ok(());
            }
            // EOR .8b/.16b (full-128 bitwise; arrangement bit selects the
            // row but the operation is identical). Q=0 (64-bit) forms
            // clear the top half (oracle-fitted: mov-8b zeroes it).
            if (w & 0xffe0_fc00) == 0x2e20_1c00 || (w & 0xffe0_fc00) == 0x6e20_1c00 {
                let r = self.q[rn as usize] ^ self.q[rm as usize];
                self.q[rd as usize] = if bits(w, 30, 30) == 0 {
                    r & 0xffff_ffff_ffff_ffff
                } else {
                    r
                };
                return Ok(());
            }
            // ORR .8b/.16b (full-128 bitwise; `mov v.16b` is the ORR
            // alias with Rm == Rn). Rows machine-derived like EOR.
            // Q=0 forms clear the top half (oracle-fitted).
            if (w & 0xffe0_fc00) == 0x0ea0_1c00 || (w & 0xffe0_fc00) == 0x4ea0_1c00 {
                let r = self.q[rn as usize] | self.q[rm as usize];
                self.q[rd as usize] = if bits(w, 30, 30) == 0 {
                    r & 0xffff_ffff_ffff_ffff
                } else {
                    r
                };
                return Ok(());
            }
            // BIT/BIF .8b/.16b (firmware's bit-twiddling was Q=0-only;
            // busybox uses the 16b forms — M78 added the Q=1 rows with
            // the identical lane formula at full width). Operand order
            // is oracle-fitted (see test/simd-oracle.mjs): Vm is the
            // SELECTOR for both (BIT takes Vn where set, BIF takes Vn
            // where clear). Q=0 clears the top half.
            if (w & 0xffe0_fc00) == 0x2ea0_1c00 || (w & 0xffe0_fc00) == 0x6ea0_1c00 {
                let qd = self.q[rd as usize];
                let qn = self.q[rn as usize];
                let qm = self.q[rm as usize];
                let r = (qm & qn) | (qd & !qm);
                self.q[rd as usize] = if bits(w, 30, 30) == 0 {
                    r & 0xffff_ffff_ffff_ffff
                } else {
                    r
                };
                return Ok(());
            }
            if (w & 0xffe0_fc00) == 0x2ee0_1c00 || (w & 0xffe0_fc00) == 0x6ee0_1c00 {
                let qd = self.q[rd as usize];
                let qn = self.q[rn as usize];
                let qm = self.q[rm as usize];
                let r = (qm & qd) | (qn & !qm);
                self.q[rd as usize] = if bits(w, 30, 30) == 0 {
                    r & 0xffff_ffff_ffff_ffff
                } else {
                    r
                };
                return Ok(());
            }
            // MOVI D,#0 (scalar; the assembler rejects other D
            // immediates, so the row is exact): zeroes the lane. The
            // top half is zeroed too (fw convention, oracle-fitted).
            if (w & 0xffff_ffe0) == 0x2f00_e400 {
                self.q[rd as usize] = 0;
                return Ok(());
            }
            // FMOV Xd, Vn.D[1] (element extract to general; the index
            // is always 1 — d[0] assembles to the scalar fmov form).
            if (w & 0xffff_fc00) == 0x9eae_0000 {
                if rd != 31 {
                    self.x[rd as usize] = (self.q[rn as usize] >> 64) as u64;
                }
                return Ok(());
            }
            // FMOV Vd.D[1], Xn (element insert from general; index
            // always 1; low lane preserved).
            if (w & 0xffff_fc00) == 0x9eaf_0000 {
                let lo = self.q[rd as usize] & 0xffff_ffff_ffff_ffff;
                self.q[rd as usize] = lo | ((self.r(rn) as u128) << 64);
                return Ok(());
            }
            // FNEG .2d (Q=1 row only, as observed): flip both lane
            // sign bits.
            if (w & 0xffff_fc00) == 0x6ee0_f800 {
                let q = self.q[rn as usize];
                let lo = ((q & 0xffff_ffff_ffff_ffff) as u64 ^ 0x8000_0000_0000_0000) as u128;
                let hi =
                    (((q >> 64) as u64 ^ 0x8000_0000_0000_0000) as u128) << 64;
                self.q[rd as usize] = hi | lo;
                return Ok(());
            }
            // SHL (immediate) D-lane (firmware's (x<<32) idiom):
            // shift = imm7-64, imm7 = bits[22:16] (bit22 fixed 1 by
            // the mask, so 32-bit-element forms fault honestly).
            // Top half zeroed (oracle-fitted, like the Q=0 lanes).
            if (w & 0xffc0_fc00) == 0x5f40_5400 {
                let sh = ((w >> 16) & 0x7f) - 64;
                self.q[rd as usize] = (self.fr(rn).wrapping_shl(sh)) as u128;
                return Ok(());
            }
            // SSHR (immediate) D-lane: arithmetic shift = 128-imm7
            // (1..=64); shift 64 sign-fills (checked_shr would drop
            // the bit, so saturate by hand).
            if (w & 0xffc0_fc00) == 0x5f40_0400 {
                let sh = 128 - ((w >> 16) & 0x7f);
                let v = self.fr(rn);
                let r = if sh >= 64 {
                    if (v >> 63) == 1 { u64::MAX } else { 0 }
                } else {
                    ((v as i64) >> sh) as u64
                };
                self.q[rd as usize] = r as u128;
                return Ok(());
            }
            // BSL .8b/.16b (assembler truth dec51.s; two arrangement rows
            // like EOR; Q=0 clears the top half — oracle-confirmed).
            // Operand order is the ARCHITECTURE order (Vm is the selector:
            // Rd = (Rn&Rm)|(Rd&~Rm), identical to BIT). WARNING: the stock
            // unicorn oracle implements BSL WRONG — truth-table-proven over
            // 7 input classes to compute Rd=(Rn&Rd)|(Rm&~Rd) (Rd as
            // selector, Rm/Rd swapped in the helper), i.e. it behaves as
            // AND when Rd=0. Its BIT/BIF/EOR/ORR are all correct (BIT even
            // agrees with our BSL, same formula), so this is a BSL-only
            // oracle bug — do NOT "fit" BSL to the oracle output. Kept
            // spec-correct; no live guest executes BSL (zero hits in the
            // firmware image).
            if (w & 0xffe0_fc00) == 0x2e60_1c00 || (w & 0xffe0_fc00) == 0x6e60_1c00 {
                let qd = self.q[rd as usize];
                let qn = self.q[rn as usize];
                let qm = self.q[rm as usize];
                let r = (qn & qm) | (qd & !qm);
                self.q[rd as usize] = if bits(w, 30, 30) == 0 {
                    r & 0xffff_ffff_ffff_ffff
                } else {
                    r
                };
                return Ok(());
            }
            // USHR (immediate) D-lane + .2d vector (M51, dec51.s):
            // logical shift = 128-imm7 (imm7 = bits[22:16]); shift 64
            // yields zero. D top half zeroed (oracle-fitted).
            if (w & 0xffc0_fc00) == 0x7f40_0400 {
                let sh = 128 - ((w >> 16) & 0x7f);
                let v = if sh >= 64 { 0 } else { self.fr(rn) >> sh };
                self.q[rd as usize] = v as u128;
                return Ok(());
            }
            if (w & 0xffc0_fc00) == 0x6f40_0400 {
                let sh = 128 - ((w >> 16) & 0x7f);
                let q = self.q[rn as usize];
                let lane = |x: u64| if sh >= 64 { 0 } else { x >> sh };
                self.q[rd as usize] =
                    (lane(q as u64) as u128) | ((lane((q >> 64) as u64) as u128) << 64);
                return Ok(());
            }
            // MOV (element) D-lane (only D moves in the image): dst
            // lane = bit20, src lane = bit14 (both machine-derived
            // from the two observed words); the other lane is preserved.
            if (w & 0xffef_bc00) == 0x6e08_0400 {
                let dlane = (w >> 20) & 1;
                let slane = (w >> 14) & 1;
                let qd = self.q[rd as usize];
                let qn = self.q[rn as usize];
                let lane = if slane == 1 { (qn >> 64) as u64 } else { qn as u64 } as u128;
                self.q[rd as usize] = if dlane == 1 {
                    (qd & 0xffff_ffff_ffff_ffff) | (lane << 64)
                } else {
                    (qd & !0xffff_ffff_ffff_ffffu128) | lane
                };
                return Ok(());
            }
            // Fixed-point scalar converts with fbits=0 (mask
            // 0xFFFFFC00): the firmware's int64<->double traffic stays
            // entirely in the D file — oracle-proven (fcv-oracles):
            // scvtf-fixed Dd=(double)(int64)Dn_bits,
            // fcvtzs-fixed Dd=sat(int64)(double)Dn (toward-zero).
            // They live here (not in the FP table below) because that
            // gate only admits 0x1E/0x9E/0x1F tops. No collision with
            // any general-file row (0x5E top).
            if (w & 0xffff_fc00) == 0x5e61_d800 {
                let v = self.fp_from_int(self.fr(rn), 64, false, true);
                self.fw(rd, v, true);
                return Ok(());
            }
            if (w & 0xffff_fc00) == 0x5ee1_b800 {
                let v = self.fp_to_int64(self.fr(rn), 64, false, 0);
                self.fw(rd, v, true);
                return Ok(());
            }
            // Fixed-point scalar converts with fbits>=1 (the assembler
            // rejects #0 for the scaling forms, so #0 above is a
            // genuinely separate encoding). Masks/values machine-derived
            // (fcv3.s); scale rules fitted from #1/#31/#63 samples and
            // oracle-verified per row (simd-oracle.mjs fcv group):
            // - FP-source to-FP (0x5F/0x7F): fbits = 64-scale6
            //   (scale6 = bits[21:16]); int width is 64.
            // - FP-source to-int (0x1E/0x9E + 0x58/0x59): fbits =
            //   64-scale6 (scale6 = bits[15:10]); dest width from sf.
            // Fixed-to-float DIVIDES by 2^fbits (fixed value = int /
            // 2^fbits); float-to-fixed MULTIPLIES (fixed int = trunc(a
            // x 2^fbits)) — oracle-proven (the -1.5 x2 = -3 case caught
            // an inverted first version). Single-rounding proof (adversarial
            // oracle suite verify-flags.mjs, values + FPSR): the int->float
            // scale is exponent-only (exact, no OF/UF in these ranges) and
            // preserves the significand, so fp_from_int's significance-based
            // IX is already the honest flag for the SCALED quotient; the
            // float->fixed widen (f32->f64) and power-of-2 scale are both
            // exact, leaving fp_to_int64's single truncation (+IOC/IX) as
            // the only rounding. Values + flags match the oracle on all
            // adversarial cases (2^53+1-class ints, boundary products,
            // NaN/inf/subnormal sources, fbits extremes).
            if (w & 0xffc0_fc00) == 0x5f40_e400 {
                let fbits = 64 - bits(w, 21, 16);
                let v = self.fp_from_int(self.fr(rn), 64, false, true);
                let r = f64::from_bits(v) / 2f64.powi(fbits as i32);
                self.fw(rd, r.to_bits(), true);
                return Ok(());
            }
            if (w & 0xffc0_fc00) == 0x7f40_e400 {
                let fbits = 64 - bits(w, 21, 16);
                let v = self.fp_from_int(self.fr(rn), 64, true, true);
                let r = f64::from_bits(v) / 2f64.powi(fbits as i32);
                self.fw(rd, r.to_bits(), true);
                return Ok(());
            }
            // S-float fixed-point mirrors (assembler truth dec51.s, oracle
            // differential verify51.mjs): same scale rules; the integer
            // side is 32-bit (low S bits — nonzero high D/Q bits are
            // ignored, oracle-proven). #0 plains are exact rows
            // (fbits=0, scale ignored — same finding as D). NOTE the
            // UCVTF-plain row (0x7E21D800): the first cut only had the
            // SCVTF one and faulted `ucvtf s0, s0` (oracle executes it).
            if (w & 0xffc0_fc00) == 0x5f00_e400 {
                let fbits = 64 - bits(w, 21, 16);
                let v = self.fp_from_int(self.fr(rn), 32, false, false);
                let r = f32::from_bits(v as u32) / 2f32.powi(fbits as i32);
                self.fw(rd, r.to_bits() as u64, false);
                return Ok(());
            }
            if (w & 0xffc0_fc00) == 0x7f00_e400 {
                let fbits = 64 - bits(w, 21, 16);
                let v = self.fp_from_int(self.fr(rn), 32, true, false);
                let r = f32::from_bits(v as u32) / 2f32.powi(fbits as i32);
                self.fw(rd, r.to_bits() as u64, false);
                return Ok(());
            }
            if (w & 0xffff_fc00) == 0x5e21_d800 {
                let v = self.fp_from_int(self.fr(rn), 32, false, false);
                self.fw(rd, v, false);
                return Ok(());
            }
            if (w & 0xffff_fc00) == 0x7e21_d800 {
                let v = self.fp_from_int(self.fr(rn), 32, true, false);
                self.fw(rd, v, false);
                return Ok(());
            }
            {
                let fcvf = (w & 0xffff_0000) as u32;
                if fcvf == 0x1e58_0000
                    || fcvf == 0x9e58_0000
                    || fcvf == 0x1e59_0000
                    || fcvf == 0x9e59_0000
                {
                    let fbits = 64 - bits(w, 15, 10);
                    let a = f64::from_bits(self.fr(rn)) * 2f64.powi(fbits as i32);
                    let unsigned = fcvf == 0x1e59_0000 || fcvf == 0x9e59_0000;
                    let ibits = if sf { 64 } else { 32 };
                    let v = self.fp_to_int64(a.to_bits(), ibits, unsigned, 0);
                    // Dest width from sf (X=64/W=32); w() zero-extends W.
                    self.w(rd, v, sf);
                    return Ok(());
                }
                // S-float source mirrors (M51, dec51.s): same 64-scale
                // rule; the S value widens exactly to f64 first (so the
                // high D bits never leak in — oracle-proven).
                if fcvf == 0x1e18_0000
                    || fcvf == 0x9e18_0000
                    || fcvf == 0x1e19_0000
                    || fcvf == 0x9e19_0000
                {
                    let fbits = 64 - bits(w, 15, 10);
                    let a = f32::from_bits(self.fr(rn) as u32) as f64 * 2f64.powi(fbits as i32);
                    let unsigned = fcvf == 0x1e19_0000 || fcvf == 0x9e19_0000;
                    let ibits = if sf { 64 } else { 32 };
                    let v = self.fp_to_int64(a.to_bits(), ibits, unsigned, 0);
                    self.w(rd, v, sf);
                    return Ok(());
                }
            }
            // NOTE: lane-extract to FP scalar (`mov hN, vM.h[i]`, top
            // 0x5E) deliberately faults: the stock core faults it too
            // (verified: oracle faults, so executing it here would break
            // fault-both parity; the guests' memset paths never take it).
        }

        // Floating-point data-processing (scalar S/D) + int<->FP moves:
        // flat (mask,value) dispatch — every row machine-derived from
        // aarch64-none-elf-as output (multi-sample const/vary analysis;
        // reg/imm fields masked out, so all register numbers match).
        // Width: ptype = bit22 (0=S,1=D) for the FP side, bit31 (0=W,
        // 1=X) for the integer side. Q/NEON/H/single-prec-vector forms
        // fault (the stock core faults them too, so parity holds).
        // FPSR cumulative flags maintained (FPCR hardwired default RN).
        if ((w >> 24) & 0xff) == 0x1e || ((w >> 24) & 0xff) == 0x9e || ((w >> 24) & 0xff) == 0x1f
        {
            let rd = bits(w, 4, 0);
            let rn = bits(w, 9, 5);
            let rm = bits(w, 20, 16);
            let ra = bits(w, 14, 10);
            let is64 = bits(w, 22, 22) == 1;
            let is64i = bits(w, 31, 31) == 1;
            // 3-reg ALU (fadd/fsub/fmul/fdiv). Ra (bits14:10) is part
            // of the opcode and must be 0 as assembled (kept by the
            // masked values). The ROW selects the op (bit19:18 is 0 for
            // all four — verified, not hand-derived).
            let alu = (w & 0xffe0_fc00) as u32;
            let op = match alu {
                0x1e60_2800 | 0x1e20_2800 => 0, // fadd
                0x1e60_3800 | 0x1e20_3800 => 1, // fsub
                0x1e60_0800 | 0x1e20_0800 => 2, // fmul
                0x1e60_1800 | 0x1e20_1800 => 3, // fdiv
                _ => 99,
            };
            if op != 99 {
                if is64 {
                    let a = f64::from_bits(self.fr(rn));
                    let b = f64::from_bits(self.fr(rm));
                    let (r, invalid, dz, exact) = match op {
                        0b00 => {
                            let r = a + b;
                            let inv = a.is_infinite() && b.is_infinite() && a != b;
                            (r, inv, false, fp_exact_addsub(a, b, r, false))
                        }
                        0b01 => {
                            let r = a - b;
                            let inv = a.is_infinite() && b.is_infinite() && a == b;
                            (r, inv, false, fp_exact_addsub(a, b, r, true))
                        }
                        0b10 => {
                            let r = a * b;
                            let inv = (a == 0.0 && b.is_infinite())
                                || (a.is_infinite() && b == 0.0);
                            (r, inv, false, fp_exact_mul(a, b, r))
                        }
                        _ => {
                            let r = a / b;
                            let inv = (a == 0.0 && b == 0.0)
                                || (a.is_infinite() && b.is_infinite());
                            let dz = b == 0.0 && a.is_finite() && a != 0.0;
                            let ex = r.is_finite() && b != 0.0 && r * b == a;
                            (r, inv, dz, ex)
                        }
                    };
                    let ab = self.fr(rn);
                    let bb = self.fr(rm);
                    let v = self.fp_end_bin64(ab, bb, r, invalid, dz, exact);
                    self.fw(rd, v, true);
                } else {
                    let a = f32::from_bits(self.fr(rn) as u32);
                    let b = f32::from_bits(self.fr(rm) as u32);
                    let (r, invalid, dz, exact) = match op {
                        0b00 => {
                            let r = a + b;
                            let inv = a.is_infinite() && b.is_infinite() && a != b;
                            let ex = fp_exact_addsub(a as f64, b as f64, r as f64, false)
                                && (r as f64) == (a as f64) + (b as f64);
                            (r, inv, false, ex)
                        }
                        0b01 => {
                            let r = a - b;
                            let inv = a.is_infinite() && b.is_infinite() && a == b;
                            let ex = fp_exact_addsub(a as f64, b as f64, r as f64, true)
                                && (r as f64) == (a as f64) - (b as f64);
                            (r, inv, false, ex)
                        }
                        0b10 => {
                            let r = a * b;
                            let inv = (a == 0.0 && b.is_infinite())
                                || (a.is_infinite() && b == 0.0);
                            let ex = fp_exact_mul(a as f64, b as f64, r as f64)
                                && (r as f64) == (a as f64) * (b as f64);
                            (r, inv, false, ex)
                        }
                        _ => {
                            let r = a / b;
                            let inv = (a == 0.0 && b == 0.0)
                                || (a.is_infinite() && b.is_infinite());
                            let dz = b == 0.0 && a.is_finite() && a != 0.0;
                            let ex = r.is_finite() && b != 0.0 && r * b == a;
                            (r, inv, dz, ex)
                        }
                    };
                    let ab = self.fr(rn) as u32;
                    let bb = self.fr(rm) as u32;
                    let v = self.fp_end_bin32(ab, bb, r, invalid, dz, exact);
                    self.fw(rd, v as u64, false);
                }
                return Ok(());
            }
            // 1-source FP (fmov-reg/fneg/fabs/fsqrt/frint*/fcvt): rows
            // keyed by the full (mask 0xFFFFFC00) value.
            let u1 = (w & 0xffff_fc00) as u32;
            // (kind, mode): kind 0=mov 1=neg 2=abs 3=sqrt 4=rint 5=cvt.
            let one: Option<(u32, u32)> = match u1 {
                0x1e60_4000 | 0x1e20_4000 => Some((0, 0)), // fmov-reg
                0x1e61_4000 | 0x1e21_4000 => Some((1, 0)), // fneg
                0x1e20_c000 | 0x1e60_c000 => Some((2, 0)), // fabs
                0x1e61_c000 | 0x1e21_c000 => Some((3, 0)), // fsqrt
                0x1e65_4000 | 0x1e25_4000 => Some((4, 3)), // frintm
                0x1e66_4000 | 0x1e26_4000 => Some((4, 4)), // frinta
                0x1e64_4000 | 0x1e24_4000 => Some((4, 1)), // frintn
                0x1e64_c000 | 0x1e24_c000 => Some((4, 2)), // frintp
                0x1e67_c000 | 0x1e27_c000 => Some((4, 5)), // frinti
                0x1e65_c000 | 0x1e25_c000 => Some((4, 0)), // frintz
                0x1e67_4000 | 0x1e27_4000 => Some((4, 6)), // frintx (mode 6: like i + IXC)
                0x1e62_4000 => Some((5, 1)),               // fcvt S,D (s<-d)
                0x1e22_c000 => Some((5, 0)),               // fcvt D,S (d<-s)
                _ => None,
            };
            if let Some((kind, mode)) = one {
                if is64 {
                    let a = self.fr(rn);
                    match kind {
                        0 => self.fw(rd, a, true),
                        1 => self.fw(rd, (-f64::from_bits(a)).to_bits(), true),
                        2 => self.fw(rd, f64::from_bits(a).abs().to_bits(), true),
                        3 => {
                            let x = f64::from_bits(a);
                            if x.is_nan() {
                                if fp_is_snan64(a) {
                                    self.fpsr_set(0);
                                    self.fw(rd, fp_quiet64(a), true);
                                } else {
                                    self.fw(rd, a, true);
                                }
                            } else if x < 0.0 {
                                self.fpsr_set(0);
                                self.fw(rd, 0x7ff8_0000_0000_0000, true);
                            } else {
                                let r = x.sqrt();
                                if r != 0.0 && r.abs() < f64::MIN_POSITIVE {
                                    self.fpsr_set(3);
                                    self.fpsr_set(4);
                                } else if r * r != x {
                                    self.fpsr_set(4);
                                }
                                self.fw(rd, r.to_bits(), true);
                            }
                        }
                        4 => {
                            let v = self.fp_rint64(a, mode, mode == 6);
                            self.fw(rd, v, true);
                        }
                        _ => {
                            // fcvt S,D only valid with ptype=1 (D source).
                            if !is64 {
                                return Err(ill);
                            }
                            let v = self.fp_narrow(a);
                            self.fw(rd, v as u64, false);
                        }
                    }
                } else {
                    let a = self.fr(rn) as u32;
                    match kind {
                        0 => self.fw(rd, a as u64, false),
                        1 => self.fw(rd, (-f32::from_bits(a)).to_bits() as u64, false),
                        2 => self.fw(rd, f32::from_bits(a).abs().to_bits() as u64, false),
                        3 => {
                            let x = f32::from_bits(a);
                            if x.is_nan() {
                                if fp_is_snan32(a) {
                                    self.fpsr_set(0);
                                    self.fw(rd, fp_quiet32(a) as u64, false);
                                } else {
                                    self.fw(rd, a as u64, false);
                                }
                            } else if x < 0.0 {
                                self.fpsr_set(0);
                                self.fw(rd, 0x7fc0_0000, false);
                            } else {
                                let r = x.sqrt();
                                if r != 0.0 && r.abs() < f32::MIN_POSITIVE {
                                    self.fpsr_set(3);
                                    self.fpsr_set(4);
                                } else if r * r != x {
                                    self.fpsr_set(4);
                                }
                                self.fw(rd, r.to_bits() as u64, false);
                            }
                        }
                        4 => {
                            let v = self.fp_rint32(a, mode, mode == 6);
                            self.fw(rd, v as u64, false);
                        }
                        _ => {
                            // fcvt D,S only valid with ptype=0 (S source).
                            if is64 {
                                return Err(ill);
                            }
                            let v = self.fp_widen(a);
                            self.fw(rd, v, true);
                        }
                    }
                }
                return Ok(());
            }
            // FMOV immediate (mask keeps imm8 out — data, not opcode).
            let mi = (w & 0xffe0_1fe0) as u32;
            if mi == 0x1e60_1000 || mi == 0x1e20_1000 {
                let v = fmov_imm(bits(w, 20, 13), is64);
                self.fw(rd, v, is64);
                return Ok(());
            }
            // Compares: fcmp/fcmpe (reg + #0), fccmp, fcsel.
            let c = (w & 0xffe0_fc1f) as u32;
            // (which, signaling, zero): which 0=cmp 1=cmpe.
            let cmp: Option<(u32, bool, bool)> = match c {
                0x1e60_2000 | 0x1e20_2000 => Some((0, false, false)),
                0x1e60_2008 | 0x1e20_2008 => Some((0, false, true)),
                0x1e60_2010 | 0x1e20_2010 => Some((0, true, false)),
                0x1e60_2018 | 0x1e20_2018 => Some((0, true, true)),
                _ => None,
            };
            if let Some((_, signaling, zero)) = cmp {
                if is64 {
                    if zero {
                        self.fp_cmp64(self.fr(rn), 0, signaling);
                    } else {
                        self.fp_cmp64(self.fr(rn), self.fr(rm), signaling);
                    }
                } else if zero {
                    self.fp_cmp32(self.fr(rn) as u32, 0, signaling);
                } else {
                    self.fp_cmp32(self.fr(rn) as u32, self.fr(rm) as u32, signaling);
                }
                return Ok(());
            }
            let cc = (w & 0xffe0_0c10) as u32;
            if cc == 0x1e20_0400 || cc == 0x1e60_0400 {
                // FCCMP quiet (E=0 kept by the mask; signaling faults).
                // Width = ptype bit22 baked into the row.
                let cond = bits(w, 15, 12);
                let nzcv = bits(w, 3, 0);
                if self.cond_holds(cond) {
                    if cc == 0x1e60_0400 {
                        self.fp_cmp64(self.fr(rn), self.fr(rm), false);
                    } else {
                        self.fp_cmp32(self.fr(rn) as u32, self.fr(rm) as u32, false);
                    }
                } else {
                    self.set_flags(
                        nzcv & 8 != 0,
                        nzcv & 4 != 0,
                        nzcv & 2 != 0,
                        nzcv & 1 != 0,
                    );
                }
                return Ok(());
            }
            let cs = (w & 0xffe0_0c00) as u32;
            if cs == 0x1e60_0c00 || cs == 0x1e20_0c00 {
                let cond = bits(w, 15, 12);
                let take_n = self.cond_holds(cond);
                let v = if take_n { self.fr(rn) } else { self.fr(rm) };
                self.fw(rd, v, cs == 0x1e60_0c00);
                return Ok(());
            }
            // int<->FP moves and converts (mask 0xFFFFFC00).
            let cv = (w & 0xffff_fc00) as u32;
            // (dir, signed, fpmode): dir 0=int->fp 1=fp->int 2=both-bits.
            // fpmode for fp->int: 0=zs 1=zu 2=as.
            let cvop: Option<(u32, bool, u32)> = match cv {
                0x9e67_0000 | 0x1e27_0000 => Some((2, true, 0)), // fmov fp<-int
                0x9e66_0000 | 0x1e26_0000 => Some((2, true, 1)), // fmov int<-fp
                0x9e62_0000 | 0x1e62_0000 | 0x1e22_0000 | 0x9e22_0000 => {
                    Some((0, true, 0)) // scvtf
                }
                0x9e63_0000 | 0x1e63_0000 | 0x1e23_0000 | 0x9e23_0000 => {
                    Some((0, false, 0)) // ucvtf
                }
                0x1e78_0000 | 0x9e78_0000 | 0x1e38_0000 | 0x9e38_0000 => {
                    Some((1, true, 0)) // fcvtzs
                }
                0x1e79_0000 | 0x9e79_0000 | 0x1e39_0000 | 0x9e39_0000 => {
                    Some((1, false, 0)) // fcvtzu
                }
                0x1e64_0000 | 0x9e64_0000 | 0x1e24_0000 | 0x9e24_0000 => {
                    Some((1, true, 4)) // fcvtas
                }
                _ => None,
            };
            if let Some((dir, signed, fpmode)) = cvop {
                // Int-side width from bit31 (X=64/W=32), FP-side from ptype.
                let ibits = if is64i { 64 } else { 32 };
                match dir {
                    0 => {
                        let v = self.fp_from_int(self.r(rn), ibits, !signed, is64);
                        self.fw(rd, v, is64);
                    }
                    1 => {
                        let v = if is64 {
                            self.fp_to_int64(self.fr(rn), ibits, !signed, fpmode)
                        } else {
                            self.fp_to_int32(self.fr(rn) as u32, ibits, !signed, fpmode)
                        };
                        self.w(rd, v, ibits == 64);
                    }
                    _ => {
                        if fpmode == 0 {
                            // int -> fp bits.
                            if is64 {
                                self.fw(rd, self.r(rn), true);
                            } else {
                                self.fw(rd, self.r(rn), false);
                            }
                        } else if is64 {
                            self.w(rd, self.fr(rn), true);
                        } else {
                            self.w(rd, self.fr(rn), false);
                        }
                    }
                }
                return Ok(());
            }
            // Fused multiply-add family (mask keeps o1/o0 + ptype).
            let ma = (w & 0xffe0_8000) as u32;
            // Row: 0=fmadd 1=fmsub 2=fnmadd 3=fnmsub.
            // FORK QUIRK (probed with a=2,b=3,c=4: fork gives
            // 10,-2,-10,+2): the fork swaps FMSUB<->FNMSUB negation —
            // its FMSUB computes -(a*b)+c and its FNMSUB computes
            // (a*b)-c. Mirrored here for parity (FMADD/FNMADD match
            // spec and are kept).
            let fma: Option<u32> = match ma {
                0x1f40_0000 | 0x1f00_0000 => Some(0), // fmadd: ab+c
                0x1f40_8000 | 0x1f00_8000 => Some(1), // fmsub-row: -(ab)+c (fork)
                0x1f60_0000 | 0x1f20_0000 => Some(2), // fnmadd: -(ab+c)
                0x1f60_8000 | 0x1f20_8000 => Some(3), // fnmsub-row: (ab)-c (fork)
                _ => None,
            };
            if let Some(which) = fma {
                if is64 {
                    let a = f64::from_bits(self.fr(rn));
                    let b = f64::from_bits(self.fr(rm));
                    let cc = f64::from_bits(self.fr(ra));
                    let ab = self.fr(rn);
                    let bb = self.fr(rm);
                    let cb = self.fr(ra);
                    let minv = (a == 0.0 && b.is_infinite())
                        || (a.is_infinite() && b == 0.0);
                    // First SNaN in (a,b,c) order, quieted preserving
                    // sign+payload (fork-verified).
                    let sn = if fp_is_snan64(ab) {
                        Some(ab)
                    } else if fp_is_snan64(bb) {
                        Some(bb)
                    } else if fp_is_snan64(cb) {
                        Some(cb)
                    } else {
                        None
                    };
                    if minv || sn.is_some() {
                        self.fpsr_set(0);
                        self.fw(
                            rd,
                            sn.map(fp_quiet64).unwrap_or(0x7ff8_0000_0000_0000),
                            true,
                        );
                        return Ok(());
                    }
                    // Per-row fused form (negation is exact, so these
                    // round identically to the parenthesized spec forms).
                    let r = match which {
                        0 => a.mul_add(b, cc),        // ab+c
                        1 => (-a).mul_add(b, cc),     // -(ab)+c (fork)
                        2 => -(a.mul_add(b, cc)),     // -(ab+c)
                        _ => a.mul_add(b, -cc),       // (ab)-c (fork)
                    };
                    if a.is_nan() || b.is_nan() || cc.is_nan() {
                        self.fw(rd, r.to_bits(), true);
                        return Ok(());
                    }
                    let exact = a == 0.0 || b == 0.0;
                    let v = self.fp_end_bin64(ab, bb, r, false, false, exact);
                    self.fw(rd, v, true);
                } else {
                    let a = f32::from_bits(self.fr(rn) as u32);
                    let b = f32::from_bits(self.fr(rm) as u32);
                    let cc = f32::from_bits(self.fr(ra) as u32);
                    let ab = self.fr(rn) as u32;
                    let bb = self.fr(rm) as u32;
                    let cb = self.fr(ra) as u32;
                    let minv = (a == 0.0 && b.is_infinite())
                        || (a.is_infinite() && b == 0.0);
                    let sn = if fp_is_snan32(ab) {
                        Some(ab)
                    } else if fp_is_snan32(bb) {
                        Some(bb)
                    } else if fp_is_snan32(cb) {
                        Some(cb)
                    } else {
                        None
                    };
                    if minv || sn.is_some() {
                        self.fpsr_set(0);
                        self.fw(
                            rd,
                            sn.map(fp_quiet32).unwrap_or(0x7fc0_0000) as u64,
                            false,
                        );
                        return Ok(());
                    }
                    let r = match which {
                        0 => a.mul_add(b, cc),
                        1 => (-a).mul_add(b, cc),
                        2 => -(a.mul_add(b, cc)),
                        _ => a.mul_add(b, -cc),
                    };
                    if a.is_nan() || b.is_nan() || cc.is_nan() {
                        self.fw(rd, r.to_bits() as u64, false);
                        return Ok(());
                    }
                    let exact = a == 0.0 || b == 0.0;
                    let v = self.fp_end_bin32(ab, bb, r, false, false, exact);
                    self.fw(rd, v as u64, false);
                }
                return Ok(());
            }
            return Err(ill);
        }

        // Data-processing (1-source: RBIT/REV16/REV32/REV/CLZ/CLS).
        // True ARM encoding (assembler ground truth — an earlier version
        // had three transcribed words wrong; never hand-copy words):
        // op6 = bits(15:10) selects the op, sf the width. 0=RBIT,
        // 1=REV16, 2=REV32(X)/REV(W), 3=REV(X only), 4=CLZ, 5=CLS.
        // REV32 reverses bytes WITHIN each 32-bit half (bswap32 per half),
        // it does NOT swap the halves (probed on the fork:
        // 0x1122334455667788 -> 0x4433221188776655). CLS counts the run
        // following the top bit (spec; fork-verified both widths incl.
        // negatives). (sf0, op6=3) is unallocated -> Illegal.
        if (w & 0x7FC0_0000) == 0x5AC0_0000 {
            let sf = bits(w, 31, 31) == 1;
            let op6 = bits(w, 15, 10);
            let rn = bits(w, 9, 5);
            let rd = bits(w, 4, 0);
            let v = self.r(rn);
            let result = match op6 {
                0b000000 => {
                    // RBIT: bit-reverse (W form zero-extends via w()).
                    if sf { v.reverse_bits() } else { (v as u32).reverse_bits() as u64 }
                }
                0b000001 => {
                    // REV16: byte-swap within each 16-bit element.
                    if sf {
                        ((v & 0xFF00_FF00_FF00_FF00) >> 8)
                            | ((v & 0x00FF_00FF_00FF_00FF) << 8)
                    } else {
                        (((v as u32) & 0xFF00_FF00) >> 8
                            | (((v as u32) & 0x00FF_00FF) << 8)) as u64
                    }
                }
                0b000010 => {
                    if sf {
                        // REV32 X: bswap32 each half, halves stay in place.
                        (((v >> 32) as u32).swap_bytes() as u64) << 32
                            | ((v & 0xFFFF_FFFF) as u32).swap_bytes() as u64
                    } else {
                        // REV W.
                        (v as u32).swap_bytes() as u64
                    }
                }
                0b000011 => {
                    if !sf {
                        return Err(ill);
                    }
                    v.swap_bytes() // REV X
                }
                0b000100 => {
                    // CLZ.
                    if sf { v.leading_zeros() as u64 } else { (v as u32).leading_zeros() as u64 }
                }
                0b000101 => {
                    // CLS: run of bits following the top bit equal to it.
                    let nbits = if sf { 64 } else { 32 };
                    let s = (v >> (nbits - 1)) & 1;
                    let mut count = 0u64;
                    for i in (0..nbits - 1).rev() {
                        if ((v >> i) & 1) == s {
                            count += 1;
                        } else {
                            break;
                        }
                    }
                    count
                }
                _ => return Err(ill),
            };
            self.w(rd, result, sf);
            return Ok(());
        }

        // Data-processing (register)
        if ((w >> 24) & 0x1f) == 0x0a || ((w >> 24) & 0x1f) == 0x0b {
            let f = (w >> 24) & 0x1f;
            let rm = bits(w, 20, 16);
            if f == 0x0a {
                // Logical (shifted register)
                let opc = bits(w, 30, 29);
                let shift = bits(w, 23, 22);
                let b = shift_reg(self.r(rm), shift, bits(w, 15, 10), sf);
                // N (bit 21) negates the operand: BIC/ORN/EON/BICS.
                // (Width handled by w() on write.)
                let b = if bits(w, 21, 21) == 1 { !b } else { b };
                let a = self.r(rn);
                let (r, setf) = match opc {
                    0b00 => (a & b, false),
                    0b01 => (a | b, false),
                    0b10 => (a ^ b, false),
                    _ => (a & b, true),
                };
                if setf {
                    let r = if sf { r } else { r & 0xffff_ffff };
                    self.n = if sf { r >> 63 != 0 } else { r >> 31 != 0 };
                    self.z = r == 0;
                    self.c = false;
                    self.v = false;
                }
                self.w(rd, r, sf);
                return Ok(());
            }
            // ADD/SUB (shifted or extended register)
            let op = bits(w, 30, 30);
            let s = bits(w, 29, 29) == 1;
            let extended = bits(w, 21, 21) == 1;
            let b = if !extended {
                shift_reg(self.r(rm), bits(w, 23, 22), bits(w, 15, 10), sf)
            } else {
                extend_reg(
                    self.r(rm),
                    bits(w, 15, 13),
                    bits(w, 12, 10) as u32,
                )
            };
            // Rn==31: SP everywhere EXCEPT shifted-form SUB (S=0 or S=1),
            // where it reads XZR. Proven by `neg x1, x1` (SUB-shifted,
            // must compute 0-x1; reading SP gave SP-x1 = 0x3FFAAF and a
            // wild store fault in firmware): GNU encodes NEG with Rn=31
            // intending XZR. (The old rule keyed on S and got it
            // backwards.) Extended forms keep SP (fuzz-pinned by
            // `add x6, sp, w7, uxtx` etc.), as does shifted ADD.
            let a = if rn == 31 && !extended && op == 1 {
                self.r(rn)
            } else {
                self.rsp(rn)
            };
            let (r, n, z, c, v) = if op == 0 {
                Cpu::add_with_carry(sf, a, b, 0)
            } else {
                Cpu::add_with_carry(sf, a, !b, 1)
            };
            if s {
                self.n = n;
                self.z = z;
                self.c = c;
                self.v = v;
            }
            if !(s && rd == 31) {
                self.wsp(rd, r, sf);
            }
            return Ok(());
        }
        // Multiply: MADD/MSUB (32/64, o0=bit15), UMULH/SMULH (U/S=bit23).
        // Masks verified word-by-word against assembler output (see M40
        // notes): each drops exactly the bits that vary within its class.
        if (w & 0x7FE00000) == 0x1B000000 {
            let rm = bits(w, 20, 16);
            let ra = bits(w, 14, 10);
            let is_sub = bits(w, 15, 15) == 1;
            let a = self.r(rn);
            let b = self.r(rm);
            let c = self.r(ra);
            let r = if is_sub {
                c.wrapping_sub(a.wrapping_mul(b))
            } else {
                c.wrapping_add(a.wrapping_mul(b))
            };
            self.w(rd, r, sf);
            return Ok(());
        }
        if (w & 0x7F600000) == 0x1B400000 {
            // UMULH / SMULH (64-bit only)
            if !sf {
                return Err(ill);
            }
            let is_signed = bits(w, 23, 23) == 0;
            let rm = bits(w, 20, 16);
            let hi = if is_signed {
                let a = self.r(rn) as i64 as i128;
                let b = self.r(rm) as i64 as i128;
                ((a.wrapping_mul(b) >> 64) & 0xffff_ffff_ffff_ffff) as u64
            } else {
                let rm = bits(w, 20, 16);
                let a = self.r(rn) as u128;
                let b = self.r(rm) as u128;
                (a.wrapping_mul(b) >> 64) as u64
            };
            self.w(rd, hi, true);
            return Ok(());
        }
        // Signed/unsigned multiply-add long: SMADDL/SMSUBL/UMADDL/UMSUBL
        // (sf=1, op54=00, bit22=0, bit21=1; U=bit23, SUB=bit15). Masks
        // from 4-word assembler truth; disjoint from the MADD arm above
        // (bit21=0 there) and the MULH arm below (bit22=1 there).
        if (w & 0xFF600000) == 0x9B200000 {
            let rm = bits(w, 20, 16);
            let ra = bits(w, 14, 10);
            let is_sub = bits(w, 15, 15) == 1;
            let is_unsigned = bits(w, 23, 23) == 1;
            let a = self.r(rn);
            let b = self.r(rm);
            let c = self.r(ra);
            let (x, y) = if is_unsigned {
                ((a & 0xffff_ffff) as u64, (b & 0xffff_ffff) as u64)
            } else {
                ((a as u32 as i32 as i64 as u64), (b as u32 as i32 as i64 as u64))
            };
            // NOTE: (x as i64) reinterprets correctly for both signs
            // because the extension above already sign/zero-filled.
            let p = ((x as i64).wrapping_mul(y as i64)) as u64;
            let r = if is_sub { c.wrapping_sub(p) } else { c.wrapping_add(p) };
            self.w(rd, r, true);
            return Ok(());
        }
        // Add/subtract with carry: ADC/SBC/ADCS/SBCS (+ NGC/NGCS aliases).
        // Gate from 8-word assembler truth (op=bit30, S=bit29 free).
        if (w & 0x1FE0FC00) == 0x1A000000 {
            let op = bits(w, 30, 30);
            let s = bits(w, 29, 29) == 1;
            let rm = bits(w, 20, 16);
            let a = self.r(rn);
            let b = self.r(rm);
            let c = if self.c { 1 } else { 0 };
            let (r, n, z, cc, v) = if op == 0 {
                Cpu::add_with_carry(sf, a, b, c)
            } else {
                Cpu::add_with_carry(sf, a, !b, c)
            };
            if s {
                self.n = n;
                self.z = z;
                self.c = cc;
                self.v = v;
            }
            self.w(rd, r, sf);
            return Ok(());
        }
        // sf varies — both read inside, never in the mask).
        if (w & 0x3FE00800) == 0x1A800000 {
            let op = bits(w, 30, 30);
            let op2 = bits(w, 10, 10);
            let cond = bits(w, 15, 12);
            let rm = bits(w, 20, 16);
            let a = self.r(rn);
            let b = self.r(rm);
            let t = self.cond_holds(cond);
            let r = match (op << 1) | op2 {
                0b00 => {
                    if t {
                        a
                    } else {
                        b
                    }
                }
                0b01 => {
                    if t {
                        a
                    } else {
                        b.wrapping_add(1)
                    }
                }
                0b10 => {
                    if t {
                        a
                    } else {
                        !b
                    }
                }
                _ => {
                    if t {
                        a
                    } else {
                        (!b).wrapping_add(1)
                    }
                }
            };
            self.w(rd, r, sf);
            return Ok(());
        }
        // Conditional compare: CCMN/CCMP (op=bit30 varies)
        if (w & 0x3FE00000) == 0x3A400000 {
            let op = bits(w, 30, 30);
            let cond = bits(w, 15, 12);
            let nzcv = bits(w, 4, 0);
            let rm = bits(w, 20, 16);
            if self.cond_holds(cond) {
                // CCMN/CCMP never take SP (assembler rejects it): Rn==31
                // reads XZR. Second operand is imm5 (bits20:16) when
                // bit11 is set, else register Rm (assembler ground truth:
                // ccmp-imm sets bit11, ccmp-reg clears it — the old code
                // always read X[imm], so `ccmp w0, #5` compared against
                // X5 and broke `<` (fell into the == handler) and `!=`.
                let a = self.r(rn);
                let b = if bits(w, 11, 11) == 1 {
                    rm as u64
                } else {
                    self.r(rm)
                };
                let (_, n, z, c, v) = if op == 0 {
                    Cpu::add_with_carry(sf, a, b, 0)
                } else {
                    Cpu::add_with_carry(sf, a, !b, 1)
                };
                self.n = n;
                self.z = z;
                self.c = c;
                self.v = v;
            } else {
                self.n = nzcv & 8 != 0;
                self.z = nzcv & 4 != 0;
                self.c = nzcv & 2 != 0;
                self.v = nzcv & 1 != 0;
            }
            return Ok(());
        }
        // Data-processing (2-source): UDIV/SDIV/LSLV/LSRV/ASRV/RORV
        // (sf and the exact opcode bit vary; op2 matched inside).
        // Mask admits opcode bits 15:14=00 + bit12=0 (div 00001x and
        // shift 00101x); the old 0x7FE0F800 fixed bits 15:11=00001
        // (div-only) and silently excluded every shift (dead LSLV/LSRV/
        // ASRV/RORV arms — gpio's `lsl w9,w23,w9` fell to Illegal).
        if (w & 0x7FE0D000) == 0x1AC00000 {
            let op2 = bits(w, 15, 10);
            let rm = bits(w, 20, 16);
            let a = self.r(rn);
            let b = self.r(rm);
            let r = match op2 {
                0b000010 => {
                    // UDIV (divide by zero gives zero, no fault)
                    let bz = b & mask(if sf { 8 } else { 4 });
                    if bz == 0 {
                        0
                    } else if sf {
                        a / b
                    } else {
                        (a as u32 / b as u32) as u64
                    }
                }
                0b000011 => {
                    // SDIV
                    let az = a & mask(if sf { 8 } else { 4 });
                    let bz = b & mask(if sf { 8 } else { 4 });
                    if bz == 0 {
                        0
                    } else if sf {
                        const MIN: i64 = i64::MIN;
                        if (a as i64) == MIN && (b as i64) == -1 {
                            a
                        } else {
                            ((a as i64).wrapping_div(b as i64)) as u64
                        }
                    } else {
                        let aa = (az as u32) as i32;
                        let bb = (bz as u32) as i32;
                        if aa == i32::MIN && bb == -1 {
                            az
                        } else {
                            (aa.wrapping_div(bb) as u32) as u64
                        }
                    }
                }
                0b001000 => {
                    // LSLV
                    let sh = (b & (if sf { 63 } else { 31 })) as u32;
                    (a << sh) & mask(if sf { 8 } else { 4 })
                }
                0b001001 => {
                    // LSRV
                    let sh = (b & (if sf { 63 } else { 31 })) as u32;
                    (a & mask(if sf { 8 } else { 4 })) >> sh
                }
                0b001010 => {
                    // ASRV
                    let sh = (b & (if sf { 63 } else { 31 })) as u32;
                    if sf {
                        ((a as i64) >> sh) as u64
                    } else {
                        ((((a as u32) as i32) >> sh) as u32) as u64
                    }
                }
                0b001011 => {
                    // RORV
                    let sz = if sf { 64 } else { 32 };
                    ror(a, (b & (sz as u64 - 1)) as u32, sz)
                }
                _ => return Err(ill),
            };
            self.w(rd, r, sf);
            return Ok(());
        }
        // M100 EL0t CATCH-ALL (linux_mode + cur_el==0 only): the
        // kernel's EL0t trampoline at VBAR+0x400 runs word shapes the
        // interpreter has no arm for (ADRP/ADD/LDR/B/RET sequences for
        // the EL0-return trampoline). Faulting Illegal() here kills
        // init with SIGILL (exitcode 0x4, the 7.2B tail). Instead trap
        // to the EL1h sync vector (EC 0x24 DABT_LOW, DFSC L0 — the
        // shape the guest's do_el0t handler already consumes for its
        // own EL0 faults) so the guest makes forward progress while
        // the real decoder gap is root-caused via EXCTRACE. Bare-metal
        // guests never set cur_el=0 (EL1-only erets), so the gate
        // never fires for them — every golden unaffected.
        if bus.linux_mode && self.cur_el == 0 {
            self.esr_el1 = (0x24 << 26) | 0x04;
            self.far_el1 = pc;
            self.elr_el1 = pc;
            self.spsr_el1 = self.pstate();
            self.daif = 0xf;
            let vbar = if self.vbar_el1 == 0 { 0x100000 } else { self.vbar_el1 };
            self.pc = vbar + 0x400;
            self.cur_el = 1;
            if flag("PI3_EXCTRACE") {
                eprintln!("EXC n={} EL0TRAP elr=0x{:x} w=0x{:08x} vec=+0x400 sp=0x{:x} sp_el0=0x{:x}", bus.exc_n, pc, w, self.sp, self.sp_el0);
            }
            self.abort_pending = true;
            return Err(Fault::El0Trap(pc));
        }
        Err(ill)
    }
}

// ---- minimal ELF64-LE loader (PT_LOAD only) ----

fn u16le(b: &[u8], o: usize) -> u16 {
    u16::from_le_bytes([b[o], b[o + 1]])
}
fn u32le(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]])
}
fn u64le(b: &[u8], o: usize) -> u64 {
    u64::from_le_bytes([
        b[o], b[o + 1], b[o + 2], b[o + 3], b[o + 4], b[o + 5], b[o + 6], b[o + 7],
    ])
}

/// Load PT_LOAD segments at their p_vaddrs. Returns the entry point.
pub fn load_elf(bus: &mut Bus, bytes: &[u8]) -> Result<u64, String> {
    if bytes.len() < 64
        || &bytes[0..4] != b"\x7fELF"
        || bytes[4] != 2
        || bytes[5] != 1
        || u16le(bytes, 16) != 2
        || u16le(bytes, 18) != 183
    {
        return Err("not a 64-bit LE AArch64 ET_EXEC".into());
    }
    let entry = u64le(bytes, 24);
    let phoff = u64le(bytes, 32) as usize;
    let phentsize = u16le(bytes, 54) as usize;
    let phnum = u16le(bytes, 56) as usize;
    for i in 0..phnum {
        let o = phoff + i * phentsize;
        if u32le(bytes, o) != 1 {
            continue; // PT_LOAD only
        }
        let off = u64le(bytes, o + 8) as usize;
        let vaddr = u64le(bytes, o + 16);
        let filesz = u64le(bytes, o + 32) as usize;
        let memsz = u64le(bytes, o + 40) as usize;
        if memsz < filesz || off + filesz > bytes.len() {
            return Err("bad segment".into());
        }
        for j in 0..filesz {
            bus.write(vaddr + j as u64, 1, bytes[off + j] as u64)
                .map_err(|_| "segment outside RAM".to_string())?;
        }
        for j in filesz..memsz {
            bus.write(vaddr + j as u64, 1, 0)
                .map_err(|_| "segment outside RAM".to_string())?;
        }
    }
    Ok(entry)
}

// ---- M56 Linux-track loader (raw blobs at fixed PAs) ----

/// ARM64 Linux boot layout on pi-cpu (matches the qemu raspi3ap oracle:
/// `-m 512M`, kernel raw `Image`, DTB + initramfs as separate blobs).
/// All fit in `LINUX_RAM_SIZE` (512M); none fit in legacy 4M RAM.
pub const LINUX_KERNEL_PA: u64 = 0x200000;
pub const LINUX_DTB_PA: u64 = 0x3000000;
pub const LINUX_INITRD_PA: u64 = 0x4000000;

/// Write a raw blob at a physical address (Linux-mode RAM).
/// Bounds-checked against `ram_size()`; errors name the blob.
fn load_raw(bus: &mut Bus, pa: u64, bytes: &[u8], name: &str) -> Result<(), String> {
    let end = pa
        .checked_add(bytes.len() as u64)
        .ok_or_else(|| format!("{} wraps", name))?;
    if end > bus.ram_size() {
        return Err(format!(
            "{} 0x{:x}..0x{:x} outside RAM 0x{:x}",
            name,
            pa,
            end,
            bus.ram_size()
        ));
    }
    bus.mem[pa as usize..end as usize].copy_from_slice(bytes);
    Ok(())
}

/// Load a real Pi 3 boot (raw kernel `Image` + DTB + initrd cpio.gz) at
/// the fixed PAs above. Expands RAM to 512M (`linux_mode`), zeroes the
/// extra RAM (fresh `vec!`, so stale 4M contents never leak), and
/// returns the kernel entry PA (= `LINUX_KERNEL_PA`; the ARM64 `Image`
/// header has no ELF entry — execution starts at the load address).
/// Boot regs (x0=DTB PA, x1=x2=x3=0, MMU off, EL2) are the caller's job
/// (see `Cpu::linux_reset`); DTB `chosen` patching (bootargs +
/// `linux,initrd-start/end`) happens HERE, not in the harness — every
/// caller (triage, wasm demo, future shells) gets a bootable DTB.
/// Patched in place after the DTB blob lands: `bootargs` =
/// earlycon+console+maxcpus+mem (qemu-oracle cmdline, initrd variant:
/// no root= — /init owns the mount), plus `linux,initrd-start` =
/// LINUX_INITRD_PA and `linux,initrd-end` = PA+len (u64 cells, like
/// the qemu `-initrd` setup). No-op if /chosen is missing.
pub fn load_linux(
    bus: &mut Bus,
    kernel: &[u8],
    dtb: &[u8],
    initrd: &[u8],
) -> Result<u64, String> {
    bus.mem = vec![0; LINUX_RAM_SIZE as usize];
    bus.linux_mode = true;
    // M114 fresh translation/code epoch: the old RAM image (and every TLB
    // entry + TB welfare derived from it) is gone. Bump tlb_gen so stale
    // cached translations and TBs can never validate against the new
    // image. (Also fixes a latent pre-TB issue: re-loading without this
    // left stale TLB hits across images.)
    bus.set_bgen(bus.bgen().wrapping_add(1));
    load_raw(bus, LINUX_KERNEL_PA, kernel, "kernel")?;
    // TRIAGE (M117): the guest reserves only [_stert, _etext) — the boot
    // log reports 11968K of "kernel code" — but the blob we load is
    // 22.4 MB, so the tail past _etext is ordinary allocatable RAM that
    // still holds kernel-file bytes. Those bytes then surface inside
    // userspace pages (proved: 258 user pages mapped into the blob, and a
    // heap slot carried 0x20000000000 with ZERO writes to that VA all
    // run). PI3_KTAIL=<hex offset from the load address> zeroes the tail
    // to test the hypothesis; the real fix is a /reserved-memory node.
    if let Ok(v) = std::env::var("PI3_KTAIL") {
        let off = u64::from_str_radix(&v, 16).unwrap_or(0);
        let from = (LINUX_KERNEL_PA + off) as usize;
        let to = (LINUX_KERNEL_PA + kernel.len() as u64) as usize;
        if off > 0 && to <= bus.mem.len() && from < to {
            for b in bus.mem[from..to].iter_mut() {
                *b = 0;
            }
        }
    }
    load_raw(bus, LINUX_DTB_PA, dtb, "dtb")?;
    load_raw(bus, LINUX_INITRD_PA, initrd, "initrd")?;
    patch_dtb_chosen(bus, initrd.len() as u64);
    // Every blob we place in RAM must be reserved: the guest would
    // otherwise hand those physical pages to userspace while they still
    // hold our file bytes (M117).
    dtb_reserve_region(bus, LINUX_KERNEL_PA as usize, kernel.len() as u64, "pi3-kernel");
    dtb_reserve_region(bus, LINUX_DTB_PA as usize, dtb.len() as u64, "pi3-dtb");
    dtb_reserve_region(bus, LINUX_INITRD_PA as usize, initrd.len() as u64, "pi3-rootfs");
    // SD backing for the Linux rootfs (M60 rootfs slice): the .data
    // initrd region is the qemu-oracle ext2 SD image (magic-proven at
    // +1080: 0x53EF), booted by the oracle via -drive if=sd with
    // root=/dev/mmcblk0. Back the PIO disk with the SAME bytes so the
    // kernel's SDHCI driver reads the real partition table/superblock
    // instead of the 5-sector FAT12 toy (whose MBR magic the driver
    // rejects — proven: mmc0 scout found no card, no SD census at 1B).
    // Cap: sd_import caps at 32 sectors (16K); lift here by direct
    // sector copy (the image is 8192 sectors / 4 MiB, fits RAM easily).
    {
        let nsec = initrd.len() / 512;
        bus.sd_disk.clear();
        bus.sd_disk.reserve(nsec);
        for chunk in initrd.chunks_exact(512) {
            let mut sec = [0u8; 512];
            sec.copy_from_slice(chunk);
            bus.sd_disk.push(sec);
        }
    }
    Ok(LINUX_KERNEL_PA)
}

/// M59 DTB patch: bootargs + initrd addresses into /chosen, in place.
/// FDT layout (big-endian): header 40B (magic/totalsize/off_struct/
fn be32(b: &[u8], o: usize) -> u32 {
    ((b[o] as u32) << 24) | ((b[o + 1] as u32) << 16) | ((b[o + 2] as u32) << 8) | (b[o + 3] as u32)
}

/// Append a u32 cell (big-endian) to a Vec<u8> DTB scratch buffer.
fn put32(v: &mut Vec<u8>, x: u32) {
    v.push((x >> 24) as u8);
    v.push((x >> 16) as u8);
    v.push((x >> 8) as u8);
    v.push(x as u8);
}

/// M59 DTB patch, reimplemented: rebuild the whole FDT with three extra
/// /chosen props (bootargs + linux,initrd-start/end), preserving every
/// existing node/prop byte-for-byte.
fn patch_dtb_chosen(bus: &mut Bus, initrd_len: u64) {
    const HDR: usize = 40;
    // M79 ramdisk-trap removal (execution-proven 2026-09-25): the .data
    // initrd region is the qemu-oracle ext2 SD IMAGE (magic 0x53EF at
    // +1080), not a cpio archive. Passing it as linux,initrd-start/end
    // makes the kernel stage it as /initrd.image, and since
    // CONFIG_BLK_DEV_RAM is not set, rd_load_image finds no ramdisk
    // driver, initrd_load returns false with the image still staged —
    // then prepare_namespace mounts that STAGED COPY as ram0 and takes
    // the `if (initrd_load()) goto out` early branch, never reaching
    // mount_root/mmcblk0 ("VFS: Mounted root (ext4) on device 1:0",
    // then ENXIO on /dev/root, proven by the 8.8B console). The qemu
    // oracle path (-drive if=sd, NO -initrd) never passes initrd props
    // (stock DTB has no linux,initrd-start), so skip them ALWAYS.
    // (The PI3_NO_INITRD env gate that did this temporarily is gone;
    // pure-SD is now the only path. The initrd bytes still back
    // sd_disk in load_linux, so the card contents are unchanged.)
    let no_initrd = true;
    let _ = initrd_len;
    let base = LINUX_DTB_PA as usize;
    if bus.mem.len() < base + HDR {
        return;
    }
    if be32(&bus.mem, base) != 0xd00dfeed {
        return;
    }
    let totalsize = be32(&bus.mem, base + 4) as usize;
    let off_struct = be32(&bus.mem, base + 8) as usize;
    let off_strings = be32(&bus.mem, base + 12) as usize;
    let size_strings = be32(&bus.mem, base + 32) as usize;
    let size_struct = be32(&bus.mem, base + 36) as usize;
    if base + totalsize > bus.mem.len() {
        return;
    }
    // Sanity: struct block must end where the strings block begins.
    if off_struct + size_struct > off_strings || off_strings + size_strings > totalsize {
        return;
    }
    // Find the END_NODE token closing /chosen (stack walk). FDTv17
    // layout (this DTB: version 17, NO FDT_NOP tokens — the first-cut
    // walker expected NOPs at 0x88 and died with token 24, so chosen_end
    // stayed None and the patch silently no-op'd): tokens are only
    // BEGIN_NODE=1 / END_NODE=2 / PROP=3 / END=9. Token 9 (FDT_END)
    // terminates the block — handle it, don't break: the struct walker
    // must consume it (memcheck2-proven: token 9 right after memory@0's
    // props; break skips the node-END + chosen node and chosen_end
    // stays None... in practice chosen precedes memory here so it
    // worked, but correctness first). Node-name alignment: pad to 4
    // RELATIVE to the struct-block start (spec: "aligned to a 32-bit
    // boundary"), NOT to the DTB base — the first cut used (o - sb)
    // which is the same thing (o starts at sb), kept.
    let sb = base + off_struct;
    let se = sb + size_struct;
    let mut o = sb;
    let mut stack: Vec<Vec<u8>> = Vec::new();
    let mut chosen_end: Option<usize> = None;
    while o + 4 <= se {
        let t = be32(&bus.mem, o);
        if t == 1 {
            let mut i = o + 4;
            while bus.mem[i] != 0 {
                i += 1;
            }
            stack.push(bus.mem[o + 4..i].to_vec());
            o = i + 1;
            o += (4 - ((o - sb) % 4)) % 4;
        } else if t == 2 {
            if stack.last().map(|s| s.as_slice()) == Some(b"chosen".as_slice()) {
                chosen_end = Some(o);
            }
            stack.pop();
            o += 4;
        } else if t == 3 {
            let len = be32(&bus.mem, o + 4) as usize;
            o += 12 + len + ((4 - (len % 4)) % 4);
        } else if t == 4 {
            // FDT_NOP (FDTv17, this DTB uses them as padding): skip.
            // The first-cut walker broke on any other token, which made
            // chosen_end stay None on NOP-padded DTBs and the whole
            // patch silently no-op (bootargs/initrd/memory never
            // applied — DTB-proven by the raw-struct parse).
            o += 4;
        } else if t == 9 {
            o += 4;
            break;
        } else {
            break;
        }
    }
    let chosen_end = match chosen_end {
        Some(v) => v,
        None => return,
    };
    // New props to append (name + value bytes).
    // M59 bootargs DEDUP (proven by dbgdtb: the stock DTB already HAS a
    // bootargs prop, so naive append leaves TWO bootargs and the kernel
    // reads the first = stock cmdline with no console=ttyAMA0, no
    // maxcpus, no mem= — silent spin with no UART). Rebuild the struct
    // block WITHOUT the old bootargs prop, then append ours. The old
    // prop's string bytes stay (harmless orphans).
    // M60 bootargs (oracle-matched: public/linux/module.js KERNEL_COMMON
    // + minimal blacklist; the M59 earlycon/maxcpus/mem= line starved
    // the CMA allocator and panicked at __unflatten_device_tree).
    // M61: the blacklist is byte-exact public/linux/module.js `minimal`
    // (dwc2/xhci/usb-storage/sdhci-iproc/i2c/spi/rng/sound/... skipped):
    // the single-entry M60 line let the kernel probe stub hardware whose
    // models return zeros/timeout (firmware-clock WARN at 3.4s, then the
    // mmc/usb/sdhci probes stall the boot at vgaarb with sd census 0).
    // Skipping them is what the WORKING oracle boots with — the drivers
    // re-enable one model at a time as their pi-cpu models land.
    // Root (oracle module.js MT variant): the .data initrd region is an
    // ext2 SD image (magic-proven), booted via -drive if=sd, so the
    // cmdline MUST carry root=/dev/mmcblk0 rootwait (verified: without
    // it the 6.1.21 kernel idr-finds its root disk forever at
    // b91e38 — 1B insns fault-null with zero UART).
    // earlycon (ktock oracle examples/raspi3ap module.js): the prebuilt
    // kernel needs earlycon=pl011,0x3f201000 for pre-console-init
    // output; M24 "no earlycon" applies to the qemu-wasm TCG slow path
    // only. pi-cpu UART writes are a RAM tap (free), so earlycon can
    // only help visibility, never slow execution.
    // M68 maxcpus=1 (single-core honesty): pi-cpu runs ONE core (the
    // SmpRunner exists only for the bare-metal smp guest; the Linux
    // runner never starts cores 1..3), but the DTB advertises 4
    // spin-table CPUs — without maxcpus the kernel spends ~3000s of
    // virtual time waiting on each secondary's spin-table release
    // ("CPU1/2/3: failed to come online ... failed in unknown state"
    // then "Brought up 1 node, 1 CPU" — qemu boots all 4, pi-cpu
    // cannot yet). maxcpus=1 tells the kernel to skip secondaries and
    // matches the emulation reality. The "EFI services will not be
    // available" line just above it is NORMAL on every platform
    // without UEFI (qemu raspi3ap prints it too) — not an error.
    // M74 trace-init SHORTEN (execution-proven 2026-09-19): the 2B stall
    // tail is two hung tasks — kworker in event_trace_init (rwsem) and
    // swapper in init_kprobe_trace (mutex) — grinding the 1cf000
    // char-parser + weigh loop with zero console growth past 17921 B
    // (2B->5B marathon: con frozen, irqs +3k/100M, pc wanders). Skip
    // both initcalls via the blacklist (oracle module.js minimal +
    // these two); drivers re-enable one model at a time as usual.
    // M74b VERDICT (execution-proven, REVERTED to stock minimal): the
    // blacklist does NOT skip the hung path — with the two initcalls
    // blacklisted the 2B run still parks at tail `vgaarb: loaded`
    // (con 9190, mbox_pending=1, drains=[]) because the firmware
    // transaction timeout fires first and the tracer/kprobe waits are
    // symptoms, not the cause. The blacklist is therefore USELESS for
    // forward progress (it only moves con 17921->9190 by skipping
    // unrelated drivers) and DIVERGES from the oracle cmdline, so it
    // stays stock-minimal. Real fix must unblock the mailbox tx loop
    // (idc tablebase 0x0 + watchdog node never ready — see M74c).
    // M74e root-from-initrd, VERDICT (execution-proven 2026-09-19):
    // BOTH ramdisk variants FAIL. root=/dev/ram0 alone REGRESSED
    // (con 9041, tail vgaarb, irqs frozen at 17091); root=/dev/ram0
    // + rdinit=/sbin/init was WORSE (con 8939, irqs frozen 17095,
    // boots SHORTER — the ramdisk path starves before the mailbox
    // tx loop even runs). The mmcblk0 root is the ONLY path that
    // reaches the 10.3B VFS panic with con 223k (kernel alive through
    // certs/fscrypt, mounts ram0 ext4 itself, then fails the pivot
    // for lack of SDHCI/DMA block). So root STAYS mmcblk0 (oracle
    // cmdline) and the real work is the SDHCI/DMA block path toward
    // a genuine root mount — NOT ramdisk shortcuts.
    const BOOTARGS: &[u8] = b"earlycon=pl011,0x3f201000 console=ttyAMA0,115200 lpj=7000000 nokaslr mitigations=off nowatchdog nosoftlockup audit=0 cgroup_disable=memory ipv6.disable=1 cryptomgr.notests loglevel=8 maxcpus=1 root=/dev/mmcblk0 rootfstype=ext4 rootwait init=/bin/sh initcall_blacklist=tracer_init_tracefs,trace_eval_init,init_kprobe_trace,init_blk_tracer,brd_init,loop_init,vchiq_driver_init,dwc_otg_driver_init,bcm2835_thermal_driver_init,bcm2835_rng_driver_init,raspberrypi_cpufreq_driver_init,bcm2835_wdt_driver_init,leds_gpio_driver_init,bcm2835_pm_driver_init,bcm2835_cpufreq_init,bcm2835_wdt_init,leds-gpio,thermal,bcm2835_thermal,gpio-fan,pwm-fan,dwc2,xhci-hcd,smsc95xx,usb_ernet,rndis_host,cdc_ether,usb-storage,sdhci-iproc,i2c-bcm2835,spi-bcm2835,bcm2835-rng,brcmstb_thermal,snd_bcm2835,vchiq,snd_pcm,snd_timer,snd,soundcore,joydev,rfkill,bcm2835_v4l2,cfg80211,rfkill_gpio\0";
    // Browser-only quiet boot: suppress the ~2 MB of KERN_INFO printk
    // traffic that the page appends to #term every frame. Native triage
    // keeps loglevel=8 so its markers/diagnostics are unchanged.
    // S3 opt-in 4-core bootargs: remove `maxcpus=1` (the kernel then brings
    // up all four DTB-advertised spin-table CPUs). Both edits are applied
    // to the same scratch Vec; with neither flag set the bytes are
    // byte-identical to BOOTARGS (the single-core 20M pin depends on it).
    let mut args_vec = BOOTARGS.to_vec();
    // M134 diagnostic-only bootargs override (read ONCE here, outside the
    // hot path). Off by default => the shipped trajectory is unchanged.
    // `PI3_INITCALL_DEBUG=1` appends `initcall_debug` so the guest times
    // each initcall (`initcall <sym> returned N after <usecs> usecs`) — the
    // empirical basis for blacklist decisions. `PI3_EXTRA_BOOTARGS` appends
    // arbitrary raw text for other guest-visible experiments.
    let mut extra_args = String::new();
    if std::env::var("PI3_INITCALL_DEBUG").is_ok() {
        extra_args.push_str(" initcall_debug");
    }
    if let Ok(extra) = std::env::var("PI3_EXTRA_BOOTARGS") {
        extra_args.push(' ');
        extra_args.push_str(&extra);
    }
    if !extra_args.is_empty() {
        extra_args.push('\0');
        args_vec.pop(); // drop BOOTARGS' terminating NUL
        args_vec.extend_from_slice(extra_args.as_bytes());
    }
    if bus.linux_smp_bootargs {
        if let Some(p) = args_vec.windows(9).position(|w| w == b"maxcpus=1") {
            args_vec.drain(p..p + 9);
            if args_vec.get(p) == Some(&b' ') {
                args_vec.remove(p);
            }
        }
    }
    if bus.linux_quiet {
        if let Some(p) = args_vec.windows(10).position(|w| w == b"loglevel=8") {
            args_vec[p + 9] = b'1';
        }
    }
    let bootargs: &[u8] = &args_vec;
    bus.bootargs_text = String::from_utf8_lossy(bootargs).into_owned();
    // M60 memory@0 FIX (console-proven: the stock DTB's memory@0 reg is
    // all-ZERO — qemu fills real RAM size via -m 512M; without it the
    // kernel sees 0 bytes, CMA fails, panic at
    // early_init_dt_alloc_memory_arch): patch reg to <0 0x20000000>
    // (address-cells=1, size-cells=1: base 0, 512M). Same rebuild path
    // as bootargs (skip old reg, append fixed). Node name INCLUDES the
    // unit address ("memory@0", python-proven — not "memory").
    let start = LINUX_INITRD_PA;
    let end = start + initrd_len;
    let mut sbytes: Vec<u8> = Vec::new();
    sbytes.extend_from_slice(b"bootargs\0");
    // (M77: initrd prop names are only emitted when the props are.)
    if !no_initrd {
        sbytes.extend_from_slice(b"linux,initrd-start\0");
        sbytes.extend_from_slice(b"linux,initrd-end\0");
    }
    let mut props: Vec<u8> = Vec::new();
    let mut str_off = size_strings;
    let mut emit = |name_off: usize, val: &[u8], out: &mut Vec<u8>| {
        put32(out, 3);
        put32(out, val.len() as u32);
        put32(out, name_off as u32);
        out.extend_from_slice(val);
        while out.len() % 4 != 0 {
            out.push(0);
        }
    };
    emit(str_off, bootargs, &mut props);
    str_off += 9; // "bootargs\0"
    // (M77: with PI3_NO_INITRD the initrd u64 props are skipped
    // entirely — no start/end cells, no string bytes for them.)
    if !no_initrd {
        let mut u64be = |v: u64, out: &mut Vec<u8>| {
            put32(out, (v >> 32) as u32);
            put32(out, v as u32);
        };
        let mut vstart = Vec::new();
        u64be(start, &mut vstart);
        emit(str_off, &vstart, &mut props);
        str_off += 19; // "linux,initrd-start\0"
        let mut vend = Vec::new();
        u64be(end, &mut vend);
        emit(str_off, &vend, &mut props);
    }
    // Rebuild: head40 + struct[..chosen_end] + props +
    // struct[chosen_end..struct_end] + strings + new names, with the
    // header offsets fixed up. (off_struct is unchanged: the reserve
    // map sits at [40..off_struct) and we never touch it.)
    // The old bootargs prop (if any) is SKIPPED: copy struct[..chosen]
    // in two runs — before the old prop and after it — so the rebuilt
    // /chosen has exactly one bootargs (ours). Locate it by scanning
    // the chosen range for a PROP whose name is "bootargs".
    // M60 memory@0 reg uses the SAME skip-and-append path (same code,
    // different node/prop): locate the memory@0 node's reg prop.
    let find_prop = |node: &[u8], prop: &[u8], end: usize| -> Option<(usize, usize)> {
        let mut found = None;
        let mut p = sb;
        let mut stack: Vec<Vec<u8>> = Vec::new();
        while p + 4 <= end {
            let t = be32(&bus.mem, p);
            if t == 1 {
                let mut i = p + 4;
                while bus.mem[i] != 0 {
                    i += 1;
                }
                stack.push(bus.mem[p + 4..i].to_vec());
                p = i + 1;
                p += (4 - ((p - sb) % 4)) % 4;
            } else if t == 2 {
                stack.pop();
                p += 4;
            } else if t == 3 {
                let len = be32(&bus.mem, p + 4) as usize;
                let nm = be32(&bus.mem, p + 8) as usize;
                let ns = base + off_strings + nm;
                let mut j = ns;
                while bus.mem[j] != 0 {
                    j += 1;
                }
                // Node match: last stack element starts with node bytes
                // (memory@0 — unit address included, exact here).
                let node_ok = stack
                    .last()
                    .map(|s| s.as_slice() == node)
                    .unwrap_or(false);
                if node_ok && &bus.mem[ns..j] == prop {
                    found = Some((p, 12 + len + ((4 - (len % 4)) % 4)));
                    break;
                }
                p += 12 + len + ((4 - (len % 4)) % 4);
            } else if t == 4 {
                // FDT_NOP: skip (see the chosen_end walker above).
                p += 4;
            } else if t == 9 {
                break;
            } else {
                break;
            }
        }
        found
    };
    let bootargs_name_off: Option<(usize, usize)> = find_prop(b"chosen", b"bootargs", chosen_end);
    // memory reg: scan the WHOLE struct block (node is outside /chosen).
    // NOTE the node name INCLUDES the unit address (python-proven:
    // BEGIN "memory@0", not "memory" — the earlier walk that printed
    // "memory" stripped it).
    let memreg_off: Option<(usize, usize)> =
        find_prop(b"memory@0", b"reg", sb + size_struct);
    // New memory@0 reg value: <0 0x20000000> (address-cells=1,
    // size-cells=1: base 0, 512M = LINUX_RAM_SIZE). NOTE the node name
    // is "memory" here (NO unit address — python-walk-proven: BEGIN
    // "memory@0" never appears; the node is BEGIN "memory"), so match
    // b"memory".
    let mut memreg = Vec::new();
    put32(&mut memreg, 0);
    put32(&mut memreg, LINUX_RAM_SIZE as u32);
    let mut memprop = Vec::new();
    // NO new string bytes: "reg" already exists in the strings block
    // (dbgfind3: the name resolves empty because off_strings is STALE at
    // emit time — the ORIGINAL bug. Reuse the OLD reg prop's name offset
    // instead, read from the old prop header before skipping it.)
    let memreg_name_off: usize = memreg_off
        .map(|(pp, _)| be32(&bus.mem, pp + 8) as usize)
        .unwrap_or(0);
    emit(memreg_name_off, &memreg, &mut memprop);
    let mut out: Vec<u8> = Vec::new();
    // Copy with BOTH old props skipped. Layout (python-proven): /chosen
    // ENDs at chosen_end (o_struct 1288); memory@0's reg is AFTER it
    // (o_struct 23472). So: HEAD = base..sb (FDT header + reserve map,
    // COPIED VERBATIM — never skip here) + A = sb..chosen_end minus
    // bootargs, then props + memprop at chosen_end, then
    // C = chosen_end..struct_end minus memreg, gap, strings, new names.
    // (M60 CORRUPTION FIX, dbgfind2-proven: the old code copied
    // base..pp with pp-ET-al as ABSOLUTE bus.mem offsets — but the
    // finders return STRUCT-RELATIVE... no: they return absolute. The
    // REAL bug: `out` starts at base, so `out[4]` is totalsize — but
    // after extend, out[40..] is reserve map ONLY if we copied base..sb
    // first. The old code copied base..pp where pp >= sb, so that held.
    // Actual corruption: hdr() patches out[4/12/32/36] — correct. So
    // why token 147? Because memreg_off was None (memory@0 never
    // matched: find_prop compares stack-top == b"memory@0" — dbgfind
    // PUSHED "memory@0" and PROP matched node_ok=true... yet memcheck2
    // shows the OLD zero reg. So the skip never applied AND the new
    // reg landed at chosen_end (inside /chosen!) — kernel reads
    // chosen/reg as garbage + memory stays zero. Two bugs: (1) memprop
    // must NOT go at chosen_end (it belongs in memory@0); (2) the old
    // reg must actually be skipped. Fix both: insert memprop AT the
    // memory@0 node end, not at chosen_end.)
    let mut dropped = 0usize;
    let struct_end = sb + size_struct;
    // A: base..chosen_end minus bootargs skip (chosen props only).
    if let Some((pp, pl)) = bootargs_name_off {
        out.extend_from_slice(&bus.mem[base..pp]);
        out.extend_from_slice(&bus.mem[pp + pl..chosen_end]);
        dropped += pl;
    } else {
        out.extend_from_slice(&bus.mem[base..chosen_end]);
    }
    // Chosen additions go at chosen_end (inside /chosen — correct).
    out.extend_from_slice(&props);
    // C: chosen_end..struct_end minus the OLD memory reg skip. The NEW
    // memory reg is spliced AT the memory@0 node: i.e. right where the
    // old reg prop was (pp..pp+pl replaced by memprop). Everywhere else
    // copied verbatim.
    if let Some((pp, pl)) = memreg_off {
        out.extend_from_slice(&bus.mem[chosen_end..pp]);
        out.extend_from_slice(&memprop);
        out.extend_from_slice(&bus.mem[pp + pl..struct_end]);
        dropped += pl;
    } else {
        out.extend_from_slice(&bus.mem[chosen_end..struct_end]);
    }
    // Reserve-map gap (struct_end..strings) + old strings + new names.
    out.extend_from_slice(&bus.mem[struct_end..base + off_strings]);
    out.extend_from_slice(&bus.mem[base + off_strings..base + off_strings + size_strings]);
    out.extend_from_slice(&sbytes);
    let new_size_struct = size_struct + props.len() + memprop.len() - dropped;
    // strings block: only the THREE chosen names are new ("reg" reused).
    let new_size_strings = size_strings + sbytes.len();
    let new_off_strings = off_strings + props.len() + memprop.len() - dropped;
    let new_totalsize = new_off_strings + new_size_strings;
    // patch header in `out`
    let mut hdr = |o: usize, v: u32| {
        out[o] = (v >> 24) as u8;
        out[o + 1] = (v >> 16) as u8;
        out[o + 2] = (v >> 8) as u8;
        out[o + 3] = v as u8;
    };
    hdr(4, new_totalsize as u32);
    hdr(12, new_off_strings as u32);
    hdr(32, new_size_strings as u32);
    hdr(36, new_size_struct as u32);
    // Bounds: DTB region must still fit (32K headroom is plenty: +~150B).
    if base + new_totalsize > bus.mem.len() {
        return;
    }
    bus.mem[base..base + new_totalsize].copy_from_slice(&out[..new_totalsize]);
}

/// M117: reserve the loaded kernel Image in the device tree.
///
/// The guest reserves only `[_stert, _etext)` — the boot log reports
/// 11 968K of "kernel code" — but the `kernel8.img` blob we load is
/// 22.4 MB, so ~10 MB past `_etext` is ordinary allocatable RAM that
/// still holds kernel-file bytes. Execution proved both halves of the
/// damage: 258 user pages mapped into that range (`BLOBCENSUS`), and a
/// busybox heap slot at VA `0x1b62a678` read `0x20000000000` while a
/// whole-boot VA write-watch recorded **zero** stores to it — the bytes
/// were never written there, they were still the file's. The shell then
/// dereferenced the wild pointer and died with SIGSEGV.
///
/// A DT `/reserved-memory` child is exactly how firmware describes
/// "this RAM is not available", so the guest stops handing it out. The
/// existing node already declares `#address-cells=1`, `#size-cells=1`,
/// so `reg` is two 32-bit cells. Runs AFTER `patch_dtb_chosen` (which
/// rewrites the struct block, so the header offsets must be re-read)
/// and is a no-op if the node is absent.
fn dtb_reserve_region(bus: &mut Bus, base: usize, len: u64, name: &str) {
    const HDR: usize = 40;
    if bus.mem.len() < base + HDR || be32(&bus.mem, base) != 0xd00dfeed {
        return;
    }
    let off_struct = be32(&bus.mem, base + 8) as usize;
    let off_strings = be32(&bus.mem, base + 12) as usize;
    let size_strings = be32(&bus.mem, base + 32) as usize;
    let size_struct = be32(&bus.mem, base + 36) as usize;
    let sb = base + off_struct;
    let se = sb + size_struct;
    if se > bus.mem.len() || base + off_strings + size_strings > bus.mem.len() {
        return;
    }
    // Locate the END_NODE token that closes the depth-1 node named
    // "reserved-memory" (node names are inline; only PROPERTY names use
    // string offsets).
    let mut o = sb;
    let mut depth = 0usize;
    let mut insert_at = None;
    while o + 4 <= se {
        let t = be32(&bus.mem, o);
        if t == 1 {
            let mut i = o + 4;
            while bus.mem[i] != 0 {
                i += 1;
            }
            let name = &bus.mem[o + 4..i];
            if depth == 1 && name == b"reserved-memory" {
                // The NEXT token at this level is its END_NODE.
                let mut j = i + 1;
                j += (4 - ((j - sb) % 4)) % 4;
                insert_at = Some(j);
            }
            depth += 1;
            o = i + 1;
            o += (4 - ((o - sb) % 4)) % 4;
        } else if t == 2 {
            depth -= 1;
            o += 4;
        } else if t == 3 {
            let len = be32(&bus.mem, o + 4) as usize;
            let hdr = 12 + len;
            o += hdr + ((4 - (hdr % 4)) % 4);
        } else if t == 4 {
            o += 4;
        } else {
            break;
        }
    }
    let insert_at = match insert_at {
        Some(v) => v,
        None => return, // no /reserved-memory in this DTB
    };
    // Reuse the existing "reg" string offset; add the node name.
    let sstart = base + off_strings;
    let sbytes = &bus.mem[sstart..sstart + size_strings];
    let mut reg_off = None;
    let mut k = 0usize;
    while k < sbytes.len() {
        if sbytes[k..].starts_with(b"reg\0") {
            reg_off = Some(k);
            break;
        }
        k += 1;
    }
    let reg_off = match reg_off {
        Some(v) => v,
        None => return,
    };
    let name_off = size_strings;
    let mut sbytes2: Vec<u8> = sbytes.to_vec();
    sbytes2.extend_from_slice(name.as_bytes());
    sbytes2.push(0);
    while sbytes2.len() % 4 != 0 {
        sbytes2.push(0);
    }
    // Tokens: BEGIN_NODE <name>, PROP reg=<base,len>, END_NODE.
    let mut myprop: Vec<u8> = Vec::new();
    put32(&mut myprop, 1); // FDT_BEGIN_NODE
    myprop.extend_from_slice(name.as_bytes());
    myprop.push(0);
    while myprop.len() % 4 != 0 {
        myprop.push(0);
    }
    let mut regval: Vec<u8> = Vec::new();
    put32(&mut regval, base as u32);
    put32(&mut regval, len as u32);
    put32(&mut myprop, 3); // FDT_PROP
    put32(&mut myprop, regval.len() as u32);
    put32(&mut myprop, reg_off as u32);
    myprop.extend_from_slice(&regval);
    while myprop.len() % 4 != 0 {
        myprop.push(0);
    }
    put32(&mut myprop, 2); // FDT_END_NODE

    let new_size_struct = size_struct + myprop.len();
    let new_off_strings = off_strings + myprop.len();
    let new_size_strings = sbytes2.len();
    let mut new_totalsize = new_off_strings + new_size_strings;
    new_totalsize = (new_totalsize + 7) & !7; // FDT_ALIGN
    if base + new_totalsize > bus.mem.len() {
        return;
    }
    let mut out: Vec<u8> = Vec::new();
    out.extend_from_slice(&bus.mem[base..insert_at]);
    out.extend_from_slice(&myprop);
    out.extend_from_slice(&bus.mem[insert_at..sstart]);
    out.extend_from_slice(&sbytes2);
    out.resize(new_totalsize, 0);
    let mut hdr = |o: usize, v: u32| {
        out[o] = (v >> 24) as u8;
        out[o + 1] = (v >> 16) as u8;
        out[o + 2] = (v >> 8) as u8;
        out[o + 3] = v as u8;
    };
    hdr(4, new_totalsize as u32);
    hdr(12, new_off_strings as u32);
    hdr(32, new_size_strings as u32);
    hdr(36, new_size_struct as u32);
    bus.mem[base..base + new_totalsize].copy_from_slice(&out[..new_totalsize]);
}

