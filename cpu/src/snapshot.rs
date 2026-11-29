//! Whole-VM snapshot blob for pi-cpu (pi-linux restore-to-shell in <5 s).
//!
//! Derivation / attribution
//! ------------------------
//! Design follows the sbc-emu decision record `decisions.md` D4
//! ("snapshot file": a whole-machine image you save and hand back to the
//! emulator, not a filesystem-only disk dump). The binary format here is
//! original to pi3-emu, but the *idea* — one versioned, self-describing
//! blob carrying CPU + bus + run state, with sparse guest RAM — comes from
//! that work. sbc-emu is BSD-3-Clause licensed; thanks to its authors.
//!
//! Format (all integers little-endian, no serde, no host word sizes)
//! ---------------------------------------------------------------
//! ```text
//!  0..8    MAGIC = "PI3SNAP1"
//!  8..12   VERSION u32 (currently 3)
//! 12..20   guest_insns u64      (Runner::n  -- also used by info())
//! 20..28   vt_us       u64      (Bus::vt_us -- also used by info())
//! 28..32   ram_len     u32      (Bus::mem.len(), always explicit u32)
//! 32..40   total_len   u64      (whole blob length; early truncation check)
//! 40..48   fingerprint u64      (FNV-1a of kernel ‖ DTB ‖ initrd ‖ RAM size
//!                                ‖ virtual-time IPS ‖ quiet flag ‖ format
//!                                version ‖ core count; see build_fingerprint).
//!                                Restoring a blob from a DIFFERENT kernel/
//!                                build/core count is rejected with a clear
//!                                error instead of a half-compatible guest.
//! 48..     sections: [ tag u32 | len u32 | payload          ]
//!                    tag 1 = CPU, 2 = BUS, 3 = RAM, 4 = RUNNER,
//!                    tag 5 = CORES (v3, 4-core sessions only)
//! ```
//! v1/v2 blobs are rejected by the version check (v1 had no fingerprint;
//! v2 had no per-core state and no core count in the fingerprint) — a
//! snapshot taken against an older core/kernel legitimately cannot be
//! restored into this build. The four v2 sections keep their EXACT v2 byte
//! layout: a v3 single-core blob is those four sections plus the version
//! bump; a 4-core blob appends S_CORES after them.
//! RAM is SPARSE: only non-zero 4 KiB pages are stored, as
//! `[ page_count u32 | (page_index u32 | 4096 bytes) * count ]`. A 512 MB
//! Linux RAM image therefore produces ~30-60 MB, and neither save nor
//! restore ever allocates a second 512 MB buffer.
//!
//! Compatibility notes
//! -------------------
//! * No JIT caches, JIT hit tables or wasm region pools are serialized.
//!   `restore()` clears the public JIT handles so generated code is
//!   rebuilt (if the host enables it) against the restored state.
//! * Six `Runner` resume fields (`saved_pc`, `saved_daif`, `resume_armed`,
//!   `vector_pending`, `mbox_last_seen`, `mbox_daif_last`) are private to
//!   `runner.rs` and therefore invisible to this sibling module. They are
//!   held as reserved, zero-filled slots in the RUNNER section so the v1
//!   layout is stable; expose them (or add accessors) in `runner.rs` to
//!   make snapshots taken *mid-IRQ-delivery* fully lossless. A snapshot
//!   taken from the browser between rAF frames (the intended use) has
//!   them at their defaults, so this does not affect restore-to-shell.
//! * `AF` permission checking is not enabled in the core; nothing to do
//!   here. Everything else in Cpu/Bus is carried verbatim.
//! * FIELD CENSUS: [`snapshot_schema`] forces every field of the serialized
//!   structs to be classified `save` or `skip("reason")` at compile time
//!   (sbc-emu `snap_struct!` discipline). Adding a field without classifying
//!   it is a compile error; the generated `*_FIELDS` consts are the
//!   machine-readable schema. This changes NO bytes on the wire.

use crate::runner::{Runner, Runner4};
use crate::{Bus, Cpu, Fault};

pub const MAGIC: &[u8; 8] = b"PI3SNAP1";
/// v2 -> v3: added the S_CORES section (all four CPUs, their Runners and the
/// per-core banked Bus state) and mixed the core count into the fingerprint.
/// Old blobs reject cleanly; no attempt is made to reinterpret v2 bytes.
pub const VERSION: u32 = 3;
const HEADER_LEN: usize = 48;
const PAGE: usize = 4096;

/// FNV-1a over the pieces that determine whether a saved VM still matches
/// the binary the host is about to run it under. The kernel blob dominates,
/// but DTB (bootargs/cmdline live there), initrd/rootfs, RAM size, IPS,
/// quiet mode AND core count all change guest-visible state too. `VERSION`
/// is mixed in so a future layout change cannot collide with this one, and
/// `ncores` keeps a 4-core snapshot out of a single-core session (and vice
/// versa) even if the version bytes are patched.
pub fn build_fingerprint(
    kernel: &[u8],
    dtb: &[u8],
    initrd: &[u8],
    ram_size: u64,
    ips: u64,
    quiet: bool,
    ncores: u32,
) -> u64 {
    fn add(h: &mut u64, bytes: &[u8]) {
        for &b in bytes {
            *h = (*h ^ b as u64).wrapping_mul(0x100000001b3);
        }
    }
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    add(&mut h, b"pi3-linux-snapshot");
    add(&mut h, &VERSION.to_le_bytes());
    add(&mut h, &ncores.to_le_bytes());
    for part in [kernel, dtb, initrd] {
        add(&mut h, &(part.len() as u64).to_le_bytes());
        add(&mut h, part);
    }
    add(&mut h, &ram_size.to_le_bytes());
    add(&mut h, &ips.to_le_bytes());
    add(&mut h, &[quiet as u8]);
    h
}

/// Read the fingerprint from a blob header (no full validation). Used to
/// give a precise error on mismatch; `restore()` still validates the rest.
pub fn fingerprint(bytes: &[u8]) -> Option<u64> {
    if bytes.len() < HEADER_LEN || &bytes[0..8] != MAGIC { return None; }
    let mut b = [0u8; 8];
    b.copy_from_slice(&bytes[40..48]);
    Some(u64::from_le_bytes(b))
}

const S_CPU: u32 = 1;
const S_BUS: u32 = 2;
const S_RAM: u32 = 3;
const S_RUN: u32 = 4;
/// v3: all four CPUs + per-core Runner and banked Bus state. Present ONLY
/// in 4-core (`PiEmu4` / `Runner4`) blobs; a single-core v3 blob is exactly
/// the four v2 sections with a v3 header.
const S_CORES: u32 = 5;

// Hostile-blob caps. A real Linux snapshot has ~4 MB of SD disk, a few KB
// of FIFOs and ~30-60 MB of sparse RAM; these are generous but bounded.
// pi-linux expands Bus::mem to 512 MB (crate::LINUX_RAM_SIZE), so the
// snapshot cap must cover that; 256 MB rejected every real Linux snapshot
// with "bad snapshot header" (test/snapshot-browser.mjs).
const CAP_BYTES: usize = 512 * 1024 * 1024;
const CAP_SECTORS: usize = 65536;
const CAP_ITEMS: usize = 1 << 20;

// ---------------------------------------------------------------------------
// EXHAUSTIVE FIELD CENSUS (sbc-emu `snap_struct!` discipline)
// ---------------------------------------------------------------------------
/// Map a field classification to its documented reason. `skip` REQUIRES a
/// reason literal: a bare `skip` (or a typo like `sav`) fails to match any
/// arm, so every non-saved field must say WHY it is not in the blob.
macro_rules! snap_class {
    (save) => { "saved" };
    (skip($reason:literal)) => { concat!("skipped: ", $reason) };
}

/// Declarative field census for a serialized struct. Every field must appear
/// EXACTLY once as `save` (carried by the v3 wire format — S_CPU/S_BUS/S_RAM/
/// S_RUN/S_CORES) or `skip("reason")` (deliberately not guest state). The
/// default arm destructures WITHOUT `..`: adding a field to Bus/Cpu/Runner4
/// without classifying it here is a COMPILE ERROR (E0027). `#[cfg]` entries
/// keep the wasm-only JIT uTLB / native-only Cranelift fields honest in both
/// builds. The generated `$schema` const is the machine-readable form of this
/// same census (pinned by the round-trip test).
///
/// `Runner` is defined in the sibling `runner` module and has private resume
/// fields that this module cannot name in a pattern; it uses the `@shadow`
/// arm below (all fields still classified in the const) plus a layout
/// tripwire. No wire bytes change — this is a compile-time discipline only.
macro_rules! snapshot_schema {
    ($chk:ident, $schema:ident, $ty:ident => {
        $( $(#[$cfg:meta])? $f:ident : $cls:ident $(($reason:literal))? ),* $(,)?
    }) => {
        #[allow(dead_code)]
        fn $chk(v: &$ty) {
            // Exhaustive by construction — never add `..` here.
            let $ty { $( $(#[$cfg])? $f, )* } = v;
            $( $(#[$cfg])? let _ = ($f, snap_class!($cls $(($reason))?)); )*
        }
        #[allow(dead_code)]
        pub const $schema: &[(&str, &str)] = &[
            $( $(#[$cfg])? (stringify!($f), snap_class!($cls $(($reason))?)), )*
        ];
    };
    // Shadow arm: for structs with fields private to another module. Rust
    // forbids NAMING a private field in a pattern even with `..`, so the
    // pattern list holds only accessible fields while the `schema` list
    // classifies ALL fields (including the private ones). A layout tripwire
    // (below) fails the build when the struct grows so a new field must be
    // added to both lists.
    (@shadow $chk:ident, $schema:ident, $ty:ident => {
        pattern: { $( $(#[$pcfg:meta])? $pf:ident ),* $(,)? },
        schema: {
            $( $(#[$cfg:meta])? $f:ident : $cls:ident $(($reason:literal))? ),* $(,)?
        }
    }) => {
        #[allow(dead_code)]
        fn $chk(v: &$ty) {
            // Accessible fields are consumed here; the `..` covers fields
            // private to the type's own module (classified in `$schema`).
            let $ty { $( $(#[$pcfg])? $pf, )* .. } = v;
            $( $(#[$pcfg])? let _ = $pf; )*
        }
        #[allow(dead_code)]
        pub const $schema: &[(&str, &str)] = &[
            $( $(#[$cfg])? (stringify!($f), snap_class!($cls $(($reason))?)), )*
        ];
    };
}

snapshot_schema!(check_cpu_fields, CPU_FIELDS, Cpu => {
    x: save,
    sp: save,
    pc: save,
    q: save,
    vbar_el1: save,
    daif: save,
    elr_el1: save,
    spsr_el1: save,
    spsr_el2: save,
    elr_el2: save,
    sp_el1: save,
    cur_el: save,
    spsr_el2_msrd: save,
    sp_el0: save,
    hwatch: save,
    htrace: save,
    tpidr_el1: save,
    tpidrro_el0: save,
    tpidr_el0: save,
    excl_addr: save,
    excl_val: save,
    excl_size: save,
    excl_valid: save,
    esr_el1: save,
    far_el1: save,
    abort_pending: save,
    n: save,
    z: save,
    c: save,
    v: save,
    fpsr_cum: save,
    core_id: save,
    mpidr: save,
});

snapshot_schema!(check_bus_fields, BUS_FIELDS, Bus => {
    mem: save,
    console: save,
    linux_mode: save,
    linux_quiet: save,
    linux_smp_bootargs: save,
    bootargs_text: save,
    ncores: save,
    active_core: save,
    tmr_mem: save,
    vt_ips: save,
    vt_us: save,
    tmr_compares: save,
    tmr_pending: save,
    tmr_crossed: save,
    tmr_last_cs: save,
    tmr_done: save,
    gpio_in: save,
    gpio_prev_in: save,
    gpio_out: save,
    gpio_eds: save,
    gpio_fsel: save,
    gpio_en: save,
    ic_en0: save,
    ic_en1: save,
    ic_en2: save,
    irq_ret_pending: save,
    uart0_cr: save,
    uart0_lcrh: save,
    uart0_ibrd: save,
    uart0_fbrd: save,
    uart0_imsc: save,
    uart0_rx: save,
    mmio_census: save,
    census_uart: save,
    census_tmr: save,
    census_gpio: save,
    census_ic: save,
    census_mbox: save,
    census_sd: save,
    census_local: save,
    census_miniuart: save,
    census_i2c: save,
    census_spi: save,
    census_pwm: save,
    census_smp: save,
    census_mmu: save,
    census_misc: save,
    mmu_sctlr: save,
    mmu_tcr: save,
    mmu_ttbr0: save,
    mmu_ttbr1: save,
    mmu_mair: save,
    par_el1: save,
    tlb_tag: save,
    tlb_tgen: save,
    tlb_pa: save,
    tlb_ap: save,
    tlb_gen: save,
    #[cfg(target_arch = "wasm32")] jit_utlb_gen: save,
    #[cfg(target_arch = "wasm32")] jit_utlb_tag: save,
    #[cfg(target_arch = "wasm32")] jit_utlb_delta: save,
    cpu_el: save,
    cntpct: save,
    cntp_cval: save,
    cntp_ctl: save,
    cntp_istatus: save,
    cntp_fired: save,
    cntv_cval: save,
    cntv_ctl: save,
    vt_us_f: save,
    sd_arg: save,
    sd_cmd: save,
    sd_resp0: save,
    sd_stage: save,
    sd_irpt: save,
    sd_disk: save,
    sd_done: save,
    uart1_back: save,
    uart1_enabled: save,
    uart1_line_start: save,
    rng_ctrl: save,
    mio_last: save,
    rng_avail: save,
    rng_seed: save,
    therm_ctl: save,
    uart25_back: save,
    uart25_enabled: save,
    usb_done: save,
    usb_glb: save,
    usb_hreg0: save,
    usb_hch: save,
    usb_frame: save,
    usb_sof_ticks: save,
    usb_hprt_conn: save,
    usb_mac: save,
    usb_link_up: save,
    usb_rx: save,
    usb_tx: save,
    usb_setup: save,
    usb_setup_valid: save,
    usb_loopback: save,
    i2c_back: save,
    i2c_pub_c: save,
    i2c_pub_s: save,
    spi_pub_cs: save,
    i2c_c: save,
    i2c_sdone: save,
    i2c_dlen: save,
    i2c_addr: save,
    i2c_counter: save,
    i2c_reg: save,
    i2c_resp: save,
    i2c_fifo: save,
    spi_tx: save,
    spi_rx: save,
    spi_cmd: save,
    spi_ta: save,
    spi_sdone: save,
    spi_fifo: save,
    spi_cs_dirty: save,
    spi_done: save,
    mbx_pending: save,
    mbx_addr: save,
    mbx_last_write: save,
    mbx_pub_read: save,
    mbx_pub_status: save,
    mbx_cnf_irqen: save,
    mbox_prev_live: save,
    mbox_drain_log: save,
    wwatch_on: save,
    wwatch_pa: save,
    wwatch_len: save,
    wwatch_hits: save,
    tlb_audit: save,
    tlb_audit_mismatch: save,
    local_timer_ctl0: save,
    local_mbox_ctl0: save,
    local_gpu_routing: save,
    fb_w: save,
    fb_h: save,
    fb_depth: save,
    fb_pitch: save,
    fb_ready: save,
    dma_back: save,
    dma_en_back: save,
    dma_end: save,
    dma_int: save,
    dma_end_ch: save,
    dma_int_ch: save,
    dma_ack_ch: save,
    dma_last_cs: save,
    dma_last_cs_ch: save,
    dma_chains_run: save,
    dma_sdhost_hits: save,
    pio_read_words: skip("PI3_PIOSTAT diagnostic counters, not live guest state"),
    pio_write_words: skip("PI3_PIOSTAT diagnostic counters, not live guest state"),
    pio_read_first_n: skip("PI3_PIOSTAT diagnostic counters, not live guest state"),
    pio_read_last_n: skip("PI3_PIOSTAT diagnostic counters, not live guest state"),
    pio_write_first_n: skip("PI3_PIOSTAT diagnostic counters, not live guest state"),
    pio_write_last_n: skip("PI3_PIOSTAT diagnostic counters, not live guest state"),
    dma_sd_read_words: skip("PI3_PIOSTAT diagnostic counters, not live guest state"),
    dma_sd_write_words: skip("PI3_PIOSTAT diagnostic counters, not live guest state"),
    dma_last_dst_sample: save,
    dma_last_dst_magic: save,
    dma_trace: save,
    mmu_ctl_cell: save,
    mmu_done_cell: save,
    mmu_loose: save,
    smp_mem: save,
    sdh_cmd: save,
    sdh_cmdarg: save,
    sdh_status: save,
    sdh_rsp: save,
    sdh_cfg: save,
    sdh_edm: save,
    sdh_vdd: save,
    sdh_hbct: save,
    sdh_hblc: save,
    sdh_fifo: save,
    sdh_fifo_pos: save,
    sdh_fifo_len: save,
    sdh_datacnt: save,
    sdh_app_cmd: save,
    sdh_ocr_ready: save,
    sdh_read_active: save,
    sdh_read_sec: save,
    sdh_read_off: save,
    sdh_prefill_skip: save,
    sdh_write_active: save,
    sdh_write_sec: save,
    sdh_write_off: save,
    sdh_write_buf: save,
    sdh_shadow_sec: save,
    sdh_shadow_len: save,
    sdh_shadow_buf: save,
    sdh_write_done: save,
    sdh_storm_watch: save,
    sdh_storm_count: save,
    sdh_storm_n: save,
    sdh_storm_pc: save,
    sdh_chunk_n: save,
    sdh_chunk_pc: save,
    exc_n: save,
    cpu_pc: save,
    pwm_back: save,
    pwm_ctl: save,
    pwm_last_ctl: save,
    pwm_fifo: save,
    pwm_ring: save,
    pwm_drained: save,
    mmu_sctlr_bank: save,
    mmu_tcr_bank: save,
    mmu_ttbr0_bank: save,
    mmu_ttbr1_bank: save,
    mmu_mair_bank: save,
    par_el1_bank: save,
    mmu_loose_bank: save,
    tlb_tag_bank: save,
    tlb_tgen_bank: save,
    tlb_pa_bank: save,
    tlb_ap_bank: save,
    tlb_gen_bank: save,
    cpu_el_bank: save,
    cntp_cval_bank: save,
    cntp_ctl_bank: save,
    cntp_istatus_bank: save,
    cntp_fired_bank: save,
    cntv_cval_bank: save,
    cntv_ctl_bank: save,
    local_timer_ctl_bank: save,
    local_mbox_ctl_bank: save,
    irq_ret_pending_bank: save,
    local_fiq_src_bank: save,
    local_mailbox_bank: save,
    excl_watch: save,
    excl_invalidated: save,
    #[cfg(target_arch = "wasm32")] jit_utlb: save,
});

snapshot_schema!(@shadow check_runner_fields, RUNNER_FIELDS, Runner => {
    // Pattern: fields accessible from this module (private ones are in `schema`).
    pattern: {
        budget,
        slice,
        press1,
        release1,
        press2,
        keybyte,
        keyat,
        key_done,
        keys,
        n,
        fault,
        irqs,
        irq_pcs,
        mbox_drains,
        steps,
        jumps,
        #[cfg(not(target_arch = "wasm32"))] jit,
        #[cfg(not(target_arch = "wasm32"))] jit_boundary,
        #[cfg(target_arch = "wasm32")] wasm_chain,
    },
    schema: {
    budget: save,
    slice: save,
    press1: save,
    release1: save,
    press2: save,
    keybyte: save,
    keyat: save,
    key_done: save,
    keys: save,
    n: save,
    fault: save,
    irqs: save,
    irq_pcs: save,
    mbox_drains: save,
    mbox_last_seen: skip("private resume fields: v3 emits reserved zero slots, not live values"),
    mbox_daif_last: skip("private resume fields: v3 emits reserved zero slots, not live values"),
    saved_pc: skip("private resume fields: v3 emits reserved zero slots, not live values"),
    saved_daif: skip("private resume fields: v3 emits reserved zero slots, not live values"),
    resume_armed: skip("private resume fields: v3 emits reserved zero slots, not live values"),
    vector_pending: skip("private resume fields: v3 emits reserved zero slots, not live values"),
    steps: save,
    jumps: save,
    #[cfg(not(target_arch = "wasm32"))] jit: skip("JIT cache, rebuilt from scratch on restore"),
    #[cfg(not(target_arch = "wasm32"))] jit_nzcv: skip("JIT cache, rebuilt from scratch on restore"),
    #[cfg(not(target_arch = "wasm32"))] jit_on: skip("JIT cache, rebuilt from scratch on restore"),
    #[cfg(not(target_arch = "wasm32"))] jit_boundary: skip("JIT cache, rebuilt from scratch on restore"),
    #[cfg(not(target_arch = "wasm32"))] jit_hits: skip("JIT cache, rebuilt from scratch on restore"),
    #[cfg(target_arch = "wasm32")] wasm_jit: skip("JIT cache, rebuilt from scratch on restore"),
    #[cfg(target_arch = "wasm32")] wasm_jit_on: skip("JIT cache, rebuilt from scratch on restore"),
    #[cfg(target_arch = "wasm32")] wasm_chain: skip("JIT cache, rebuilt from scratch on restore"),
    }
});

snapshot_schema!(check_runner4_fields, RUNNER4_FIELDS, Runner4 => {
    runners: save,
    cpus: save,
    bus: save,
    n: save,
    budget: save,
    slice: save,
    started: save,
    fault: save,
});


// ---------------------------------------------------------------------------
// Little-endian writer (into a Vec<u8>; no allocation per field)
// ---------------------------------------------------------------------------

trait Put {
    fn p_u8(&mut self, v: u8);
    fn p_u16(&mut self, v: u16);
    fn p_u32(&mut self, v: u32);
    fn p_u64(&mut self, v: u64);
    fn p_u128(&mut self, v: u128);
    fn p_bool(&mut self, v: bool) { self.p_u8(v as u8); }
    fn p_f64(&mut self, v: f64) { self.p_u64(v.to_bits()); }
    fn p_bytes(&mut self, v: &[u8]);
    fn p_u32s(&mut self, v: &[u32]) { for x in v { self.p_u32(*x); } }
    fn p_u64s(&mut self, v: &[u64]) { for x in v { self.p_u64(*x); } }
    fn p_u128s(&mut self, v: &[u128]) { for x in v { self.p_u128(*x); } }
    fn p_bools(&mut self, v: &[bool]) { for x in v { self.p_bool(*x); } }
    fn p_opt_u64(&mut self, v: Option<u64>) {
        self.p_bool(v.is_some());
        if let Some(x) = v { self.p_u64(x); }
    }
    fn p_str(&mut self, s: &str) {
        self.p_u32(s.len() as u32);
        self.p_bytes(s.as_bytes());
    }
}

impl Put for Vec<u8> {
    fn p_u8(&mut self, v: u8) { self.push(v); }
    fn p_u16(&mut self, v: u16) { self.extend_from_slice(&v.to_le_bytes()); }
    fn p_u32(&mut self, v: u32) { self.extend_from_slice(&v.to_le_bytes()); }
    fn p_u64(&mut self, v: u64) { self.extend_from_slice(&v.to_le_bytes()); }
    fn p_u128(&mut self, v: u128) { self.extend_from_slice(&v.to_le_bytes()); }
    fn p_bytes(&mut self, v: &[u8]) { self.extend_from_slice(v); }
}

// ---------------------------------------------------------------------------
// Bounds-checked reader. Methods return zero/default on truncation and latch
// the first error, so the field lists below stay readable. `finish()` is
// called once per section (and again at the top level).
// ---------------------------------------------------------------------------

struct R<'a> {
    d: &'a [u8],
    p: usize,
    err: Option<&'static str>,
}

impl<'a> R<'a> {
    fn new(d: &'a [u8]) -> Self { R { d, p: 0, err: None } }
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        if self.err.is_some() { return None; }
        match self.p.checked_add(n) {
            Some(e) if e <= self.d.len() => {
                let s = &self.d[self.p..e];
                self.p = e;
                Some(s)
            }
            _ => { self.err = Some("truncated snapshot"); None }
        }
    }
    fn u8(&mut self) -> u8 { self.take(1).map_or(0, |s| s[0]) }
    fn u16(&mut self) -> u16 {
        self.take(2).map_or(0, |s| u16::from_le_bytes([s[0], s[1]]))
    }
    fn u32(&mut self) -> u32 {
        self.take(4).map_or(0, |s| {
            u32::from_le_bytes([s[0], s[1], s[2], s[3]])
        })
    }
    fn u64(&mut self) -> u64 {
        self.take(8).map_or(0, |s| {
            let mut b = [0u8; 8]; b.copy_from_slice(s); u64::from_le_bytes(b)
        })
    }
    fn u128(&mut self) -> u128 {
        self.take(16).map_or(0, |s| {
            let mut b = [0u8; 16]; b.copy_from_slice(s); u128::from_le_bytes(b)
        })
    }
    fn i64(&mut self) -> i64 { self.u64() as i64 }
    fn boolean(&mut self) -> bool { self.u8() != 0 }
    fn f64(&mut self) -> f64 { f64::from_bits(self.u64()) }

    /// Exactly `n` raw bytes (for fixed-size arrays, which the writer emits
    /// WITHOUT a length prefix). Truncation latches the same error.
    fn raw(&mut self, n: usize) -> Vec<u8> {
        self.take(n).map_or_else(Vec::new, |s| s.to_vec())
    }

    /// Length-prefixed byte vector with a hard cap.
    fn bytes(&mut self, cap: usize) -> Vec<u8> {
        let n = self.u32() as usize;
        if n > cap {
            if self.err.is_none() { self.err = Some("snapshot field too large"); }
            return Vec::new();
        }
        self.take(n).map_or_else(Vec::new, |s| s.to_vec())
    }
    fn vec_u32(&mut self, cap: usize) -> Vec<u32> {
        let n = self.u32() as usize;
        if n > cap {
            if self.err.is_none() { self.err = Some("snapshot u32 array too large"); }
            return Vec::new();
        }
        let mut v = Vec::with_capacity(n);
        for _ in 0..n { v.push(self.u32()); }
        v
    }
    fn vec_u64(&mut self, cap: usize) -> Vec<u64> {
        let n = self.u32() as usize;
        if n > cap {
            if self.err.is_none() { self.err = Some("snapshot u64 array too large"); }
            return Vec::new();
        }
        let mut v = Vec::with_capacity(n);
        for _ in 0..n { v.push(self.u64()); }
        v
    }
    fn opt_u64(&mut self) -> Option<u64> {
        let present = self.boolean();
        if present { Some(self.u64()) } else { None }
    }
    fn string(&mut self) -> String {
        let b = self.bytes(4096);
        String::from_utf8_lossy(&b).into_owned()
    }
    fn finish(&self) -> Result<(), &'static str> {
        if let Some(e) = self.err { return Err(e); }
        if self.p != self.d.len() { return Err("snapshot section length mismatch"); }
        Ok(())
    }
    fn finish_allow_tail(&self) -> Result<(), &'static str> {
        self.err.map_or(Ok(()), Err)
    }
}

fn put_bytes_vec(w: &mut Vec<u8>, v: &[u8]) {
    w.p_u32(v.len() as u32);
    w.p_bytes(v);
}
fn put_u32_vec(w: &mut Vec<u8>, v: &[u32]) {
    w.p_u32(v.len() as u32);
    w.p_u32s(v);
}
fn put_u64_vec(w: &mut Vec<u8>, v: &[u64]) {
    w.p_u32(v.len() as u32);
    w.p_u64s(v);
}

// ---------------------------------------------------------------------------
// Cpu
// ---------------------------------------------------------------------------

fn put_cpu(w: &mut Vec<u8>, c: &Cpu) {
    w.p_u64s(&c.x);
    w.p_u64(c.sp);
    w.p_u64(c.pc);
    w.p_u128s(&c.q);
    w.p_u64(c.vbar_el1);
    w.p_u8(c.daif);
    w.p_u64(c.elr_el1);
    w.p_u64(c.spsr_el1);
    w.p_u64(c.spsr_el2);
    w.p_u64(c.elr_el2);
    w.p_u64(c.sp_el1);
    w.p_u8(c.cur_el);
    w.p_bool(c.spsr_el2_msrd);
    w.p_u64(c.sp_el0);
    w.p_u64(c.hwatch);
    w.p_u32(c.htrace);
    w.p_u64(c.tpidr_el1);
    w.p_u64(c.tpidrro_el0);
    w.p_u64(c.tpidr_el0);
    // Exclusive monitor (M69).
    w.p_u64(c.excl_addr);
    w.p_u64(c.excl_val);
    w.p_u64(c.excl_size);
    w.p_bool(c.excl_valid);
    w.p_u64(c.esr_el1);
    w.p_u64(c.far_el1);
    w.p_bool(c.abort_pending);
    w.p_bool(c.n);
    w.p_bool(c.z);
    w.p_bool(c.c);
    w.p_bool(c.v);
    w.p_u32(c.fpsr_cum);
}

fn get_cpu(r: &mut R, c: &mut Cpu) {
    for v in c.x.iter_mut() { *v = r.u64(); }
    c.sp = r.u64();
    c.pc = r.u64();
    for v in c.q.iter_mut() { *v = r.u128(); }
    c.vbar_el1 = r.u64();
    c.daif = r.u8();
    c.elr_el1 = r.u64();
    c.spsr_el1 = r.u64();
    c.spsr_el2 = r.u64();
    c.elr_el2 = r.u64();
    c.sp_el1 = r.u64();
    c.cur_el = r.u8();
    c.spsr_el2_msrd = r.boolean();
    c.sp_el0 = r.u64();
    c.hwatch = r.u64();
    c.htrace = r.u32();
    c.tpidr_el1 = r.u64();
    c.tpidrro_el0 = r.u64();
    c.tpidr_el0 = r.u64();
    c.excl_addr = r.u64();
    c.excl_val = r.u64();
    c.excl_size = r.u64();
    c.excl_valid = r.boolean();
    c.esr_el1 = r.u64();
    c.far_el1 = r.u64();
    c.abort_pending = r.boolean();
    c.n = r.boolean();
    c.z = r.boolean();
    c.c = r.boolean();
    c.v = r.boolean();
    c.fpsr_cum = r.u32();
}

// ---------------------------------------------------------------------------
// Bus. RAM and tmr/smp backings go in the same section (explicit lengths);
// only guest RAM is split into its own sparse section.
// ---------------------------------------------------------------------------

fn put_bus(w: &mut Vec<u8>, b: &Bus) {
    // Mode + virtual clock.
    w.p_bool(b.linux_mode);
    w.p_bool(b.linux_quiet);
    w.p_u64(b.vt_ips);
    w.p_u64(b.vt_us);
    // System timer window (own 4K backing) + compares/pending/crossed/done.
    w.p_bytes(&b.tmr_mem);
    w.p_u32s(&b.tmr_compares);
    w.p_u32(b.tmr_pending);
    w.p_bools(&b.tmr_crossed);
    w.p_u32(b.tmr_last_cs);
    w.p_bool(b.tmr_done);
    // GPIO.
    w.p_u32(b.gpio_in);
    w.p_u32(b.gpio_prev_in);
    w.p_u32(b.gpio_out);
    w.p_u32(b.gpio_eds);
    w.p_u32s(&b.gpio_fsel);
    w.p_u32s(&b.gpio_en);
    // Legacy IC + host-assisted IRQ_RET magic.
    w.p_u32(b.ic_en0);
    w.p_u32(b.ic_en1);
    w.p_u32(b.ic_en2);
    w.p_bool(b.irq_ret_pending);
    // PL011 UART0.
    w.p_u32(b.uart0_cr);
    w.p_u32(b.uart0_lcrh);
    w.p_u32(b.uart0_ibrd);
    w.p_u32(b.uart0_fbrd);
    w.p_u32(b.uart0_imsc);
    put_bytes_vec(w, &b.uart0_rx);
    // MMIO census (diagnostic counters, kept for trajectory fidelity).
    w.p_bool(b.mmio_census);
    for x in [
        b.census_uart, b.census_tmr, b.census_gpio, b.census_ic, b.census_mbox,
        b.census_sd, b.census_local, b.census_miniuart, b.census_i2c,
        b.census_spi, b.census_pwm, b.census_smp, b.census_mmu, b.census_misc,
    ] { w.p_u64(x); }
    // Stage-1 MMU + TLB (injective tag/gen, PA, AP, generation).
    w.p_u64(b.mmu_sctlr);
    w.p_u64(b.mmu_tcr);
    w.p_u64(b.mmu_ttbr0);
    w.p_u64(b.mmu_ttbr1);
    w.p_u64(b.mmu_mair);
    w.p_u64(b.par_el1);
    w.p_u64s(&b.tlb_tag);
    w.p_u64s(&b.tlb_tgen);
    w.p_u64s(&b.tlb_pa);
    w.p_bytes(&b.tlb_ap);
    w.p_u64(b.tlb_gen);
    // wasm micro-TLB: ALWAYS emitted (zeros on native) so the blob layout is
    // identical between the native harness and the browser.
    #[cfg(target_arch = "wasm32")]
    {
        w.p_u64(b.jit_utlb_gen);
        w.p_u64s(&b.jit_utlb_tag);
        for x in b.jit_utlb_delta.iter() { w.p_u64(*x as u64); }
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        w.p_u64(0);
        for _ in 0..128 { w.p_u64(0); }
        for _ in 0..128 { w.p_u64(0); }
    }
    w.p_u8(b.cpu_el);
    // ARM arch timer (CNTP + CNTV).
    w.p_u64(b.cntpct);
    w.p_u64(b.cntp_cval);
    w.p_u32(b.cntp_ctl);
    w.p_bool(b.cntp_istatus);
    w.p_bool(b.cntp_fired);
    w.p_u64(b.cntv_cval);
    w.p_u32(b.cntv_ctl);
    w.p_f64(b.vt_us_f);
    // SDHCI staging + disk (raw 512-byte sectors, length-prefixed).
    w.p_u32(b.sd_arg);
    w.p_u32(b.sd_cmd);
    w.p_u32(b.sd_resp0);
    w.p_bytes(&b.sd_stage);
    w.p_u32(b.sd_irpt);
    w.p_u32(b.sd_disk.len() as u32);
    for s in b.sd_disk.iter() { w.p_bytes(s); }
    w.p_bool(b.sd_done);
    // AUX mini UART 1.
    w.p_u32s(&b.uart1_back);
    w.p_bool(b.uart1_enabled);
    w.p_bool(b.uart1_line_start);
    // RNG / thermal / AUX UART 2-5 / USB DONE.
    w.p_u32(b.rng_ctrl);
    w.p_u64(b.mio_last);
    w.p_u8(b.rng_avail);
    w.p_u32(b.rng_seed);
    w.p_u32(b.therm_ctl);
    for a in b.uart25_back.iter() { w.p_u32s(a); }
    w.p_bools(&b.uart25_enabled);
    w.p_bool(b.usb_done);
    // DWC2 OTG core + host channels.
    w.p_u32s(&b.usb_glb);
    w.p_u32s(&b.usb_hreg0);
    for a in b.usb_hch.iter() { w.p_u32s(a); }
    w.p_u32(b.usb_frame);
    w.p_u32(b.usb_sof_ticks);
    w.p_bool(b.usb_hprt_conn);
    // LAN7800.
    w.p_bytes(&b.usb_mac);
    w.p_bool(b.usb_link_up);
    put_bytes_vec(w, &b.usb_rx);
    put_bytes_vec(w, &b.usb_tx);
    w.p_bytes(&b.usb_setup);
    w.p_bool(b.usb_setup_valid);
    put_bytes_vec(w, &b.usb_loopback);
    // I2C / SPI.
    w.p_u32s(&b.i2c_back);
    w.p_u32(b.i2c_pub_c);
    w.p_u32(b.i2c_pub_s);
    w.p_u32(b.spi_pub_cs);
    w.p_u32(b.i2c_c);
    w.p_bool(b.i2c_sdone);
    w.p_u32(b.i2c_dlen);
    w.p_u32(b.i2c_addr);
    w.p_u32(b.i2c_counter);
    w.p_u32(b.i2c_reg);
    w.p_bytes(&b.i2c_resp);
    w.p_bytes(&b.i2c_fifo);
    put_bytes_vec(w, &b.spi_tx);
    put_bytes_vec(w, &b.spi_rx);
    w.p_u8(b.spi_cmd);
    w.p_bool(b.spi_ta);
    w.p_bool(b.spi_sdone);
    w.p_bytes(&b.spi_fifo);
    w.p_bool(b.spi_cs_dirty.is_some());
    if let Some(v) = b.spi_cs_dirty { w.p_u32(v); }
    w.p_bool(b.spi_done);
    // VideoCore mailbox + framebuffer geometry.
    w.p_bool(b.mbx_pending);
    w.p_u32(b.mbx_addr);
    w.p_u32(b.mbx_last_write);
    w.p_u32(b.mbx_pub_read);
    w.p_u32(b.mbx_pub_status);
    w.p_bool(b.mbx_cnf_irqen);
    w.p_bool(b.mbox_prev_live);
    w.p_bool(b.mbox_drain_log);
    // Watch/diagnostic state (zero-cost when unarmed; kept for exactness).
    w.p_bool(b.wwatch_on);
    w.p_u64(b.wwatch_pa);
    w.p_u64(b.wwatch_len);
    w.p_u64(b.wwatch_hits);
    w.p_bool(b.tlb_audit);
    w.p_u64(b.tlb_audit_mismatch);
    // Local block latches + framebuffer.
    w.p_u32(b.local_timer_ctl0);
    w.p_u32(b.local_mbox_ctl0);
    w.p_u32(b.local_gpu_routing);
    w.p_u32(b.fb_w);
    w.p_u32(b.fb_h);
    w.p_u32(b.fb_depth);
    w.p_u32(b.fb_pitch);
    w.p_bool(b.fb_ready);
    // DMA (16 channels, ENABLE page, per-channel latches).
    w.p_u32s(&b.dma_back);
    w.p_u32s(&b.dma_en_back);
    w.p_bool(b.dma_end);
    w.p_bool(b.dma_int);
    w.p_bools(&b.dma_end_ch);
    w.p_bools(&b.dma_int_ch);
    w.p_bools(&b.dma_ack_ch);
    w.p_u32(b.dma_last_cs);
    w.p_u32s(&b.dma_last_cs_ch);
    w.p_u64(b.dma_chains_run);
    w.p_u64(b.dma_sdhost_hits);
    w.p_u32(b.dma_last_dst_sample);
    w.p_u16(b.dma_last_dst_magic);
    w.p_bool(b.dma_trace);
    // MMU_CTL compat window.
    w.p_u32(b.mmu_ctl_cell);
    w.p_u32(b.mmu_done_cell);
    w.p_bool(b.mmu_loose);
    // SMP spin-table backing (sdhost owns the address in linux_mode).
    w.p_bytes(&b.smp_mem);
    // sdhost controller state (QEMU bcm2835_sdhost.c layout).
    w.p_u32(b.sdh_cmd);
    w.p_u32(b.sdh_cmdarg);
    w.p_u32(b.sdh_status);
    w.p_u32s(&b.sdh_rsp);
    w.p_u32(b.sdh_cfg);
    w.p_u32(b.sdh_edm);
    w.p_u32(b.sdh_vdd);
    w.p_u32(b.sdh_hbct);
    w.p_u32(b.sdh_hblc);
    w.p_u32s(&b.sdh_fifo);
    w.p_u64(b.sdh_fifo_pos as u64);
    w.p_u64(b.sdh_fifo_len as u64);
    w.p_u32(b.sdh_datacnt);
    w.p_bool(b.sdh_app_cmd);
    w.p_bool(b.sdh_ocr_ready);
    w.p_bool(b.sdh_read_active);
    w.p_u64(b.sdh_read_sec as u64);
    w.p_u32(b.sdh_read_off);
    w.p_u32(b.sdh_prefill_skip);
    w.p_bool(b.sdh_write_active);
    w.p_u64(b.sdh_write_sec as u64);
    w.p_u32(b.sdh_write_off);
    w.p_bytes(&b.sdh_write_buf[..]);
    w.p_u64(b.sdh_shadow_sec as u64);
    w.p_u32(b.sdh_shadow_len);
    w.p_bytes(&b.sdh_shadow_buf[..]);
    w.p_bool(b.sdh_write_done);
    w.p_bool(b.sdh_storm_watch);
    w.p_u32(b.sdh_storm_count);
    w.p_u64(b.sdh_storm_n);
    w.p_u64(b.sdh_storm_pc);
    w.p_u64(b.sdh_chunk_n);
    w.p_u64(b.sdh_chunk_pc);
    w.p_u64(b.exc_n);
    w.p_u64(b.cpu_pc);
    // PWM.
    w.p_u32s(&b.pwm_back);
    w.p_u32(b.pwm_ctl);
    w.p_u32(b.pwm_last_ctl);
    put_u32_vec(w, &b.pwm_fifo);
    put_u32_vec(w, &b.pwm_ring);
    w.p_u64(b.pwm_drained);
    // Pending console bytes (the UI normally drains these per frame).
    put_bytes_vec(w, &b.console);
}

fn get_bus(r: &mut R, b: &mut Bus) {
    b.linux_mode = r.boolean();
    b.linux_quiet = r.boolean();
    b.vt_ips = r.u64();
    b.vt_us = r.u64();
    b.tmr_mem = r.raw(0x1000); // fixed 4096-byte timer window
    for v in b.tmr_compares.iter_mut() { *v = r.u32(); }
    b.tmr_pending = r.u32();
    for v in b.tmr_crossed.iter_mut() { *v = r.boolean(); }
    b.tmr_last_cs = r.u32();
    b.tmr_done = r.boolean();
    b.gpio_in = r.u32();
    b.gpio_prev_in = r.u32();
    b.gpio_out = r.u32();
    b.gpio_eds = r.u32();
    for v in b.gpio_fsel.iter_mut() { *v = r.u32(); }
    for v in b.gpio_en.iter_mut() { *v = r.u32(); }
    b.ic_en0 = r.u32();
    b.ic_en1 = r.u32();
    b.ic_en2 = r.u32();
    b.irq_ret_pending = r.boolean();
    b.uart0_cr = r.u32();
    b.uart0_lcrh = r.u32();
    b.uart0_ibrd = r.u32();
    b.uart0_fbrd = r.u32();
    b.uart0_imsc = r.u32();
    b.uart0_rx = r.bytes(CAP_BYTES);
    b.mmio_census = r.boolean();
    b.census_uart = r.u64();
    b.census_tmr = r.u64();
    b.census_gpio = r.u64();
    b.census_ic = r.u64();
    b.census_mbox = r.u64();
    b.census_sd = r.u64();
    b.census_local = r.u64();
    b.census_miniuart = r.u64();
    b.census_i2c = r.u64();
    b.census_spi = r.u64();
    b.census_pwm = r.u64();
    b.census_smp = r.u64();
    b.census_mmu = r.u64();
    b.census_misc = r.u64();
    b.mmu_sctlr = r.u64();
    b.mmu_tcr = r.u64();
    b.mmu_ttbr0 = r.u64();
    b.mmu_ttbr1 = r.u64();
    b.mmu_mair = r.u64();
    b.par_el1 = r.u64();
    for v in b.tlb_tag.iter_mut() { *v = r.u64(); }
    for v in b.tlb_tgen.iter_mut() { *v = r.u64(); }
    for v in b.tlb_pa.iter_mut() { *v = r.u64(); }
    for v in b.tlb_ap.iter_mut() { *v = r.u8(); }
    b.tlb_gen = r.u64();
    #[cfg(target_arch = "wasm32")]
    {
        b.jit_utlb_gen = r.u64();
        for v in b.jit_utlb_tag.iter_mut() { *v = r.u64(); }
        for v in b.jit_utlb_delta.iter_mut() { *v = r.u64() as i64; }
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let _ = r.u64();
        for _ in 0..128 { let _ = r.u64(); }
        for _ in 0..128 { let _ = r.u64(); }
    }
    b.cpu_el = r.u8();
    b.cntpct = r.u64();
    b.cntp_cval = r.u64();
    b.cntp_ctl = r.u32();
    b.cntp_istatus = r.boolean();
    b.cntp_fired = r.boolean();
    b.cntv_cval = r.u64();
    b.cntv_ctl = r.u32();
    b.vt_us_f = r.f64();
    b.sd_arg = r.u32();
    b.sd_cmd = r.u32();
    b.sd_resp0 = r.u32();
    b.sd_stage = {
        let v = r.raw(512);
        let mut a = [0u8; 512];
        if v.len() == 512 { a.copy_from_slice(&v); }
        else if !v.is_empty() && r.err.is_none() { r.err = Some("bad sd_stage size"); }
        a
    };
    b.sd_irpt = r.u32();
    let nsec = r.u32() as usize;
    if nsec > CAP_SECTORS {
        if r.err.is_none() { r.err = Some("snapshot sd_disk too large"); }
        b.sd_disk.clear();
    } else {
        b.sd_disk = Vec::with_capacity(nsec);
        for _ in 0..nsec {
            let v = r.raw(512);
            let mut s = [0u8; 512];
            if v.len() == 512 { s.copy_from_slice(&v); }
            else if !v.is_empty() && r.err.is_none() { r.err = Some("bad sd sector size"); }
            b.sd_disk.push(s);
        }
    }
    b.sd_done = r.boolean();
    for v in b.uart1_back.iter_mut() { *v = r.u32(); }
    b.uart1_enabled = r.boolean();
    b.uart1_line_start = r.boolean();
    b.rng_ctrl = r.u32();
    b.mio_last = r.u64();
    b.rng_avail = r.u8();
    b.rng_seed = r.u32();
    b.therm_ctl = r.u32();
    for a in b.uart25_back.iter_mut() { for v in a.iter_mut() { *v = r.u32(); } }
    for v in b.uart25_enabled.iter_mut() { *v = r.boolean(); }
    b.usb_done = r.boolean();
    for v in b.usb_glb.iter_mut() { *v = r.u32(); }
    for v in b.usb_hreg0.iter_mut() { *v = r.u32(); }
    for a in b.usb_hch.iter_mut() { for v in a.iter_mut() { *v = r.u32(); } }
    b.usb_frame = r.u32();
    b.usb_sof_ticks = r.u32();
    b.usb_hprt_conn = r.boolean();
    let mac = r.raw(6);
    if mac.len() == 6 { b.usb_mac.copy_from_slice(&mac); }
    b.usb_link_up = r.boolean();
    b.usb_rx = r.bytes(CAP_BYTES);
    b.usb_tx = r.bytes(CAP_BYTES);
    let setup = r.raw(8);
    if setup.len() == 8 { b.usb_setup.copy_from_slice(&setup); }
    b.usb_setup_valid = r.boolean();
    b.usb_loopback = r.bytes(CAP_BYTES);
    for v in b.i2c_back.iter_mut() { *v = r.u32(); }
    b.i2c_pub_c = r.u32();
    b.i2c_pub_s = r.u32();
    b.spi_pub_cs = r.u32();
    b.i2c_c = r.u32();
    b.i2c_sdone = r.boolean();
    b.i2c_dlen = r.u32();
    b.i2c_addr = r.u32();
    b.i2c_counter = r.u32();
    b.i2c_reg = r.u32();
    let resp = r.raw(4);
    if resp.len() == 4 { b.i2c_resp.copy_from_slice(&resp); }
    let fifo = r.raw(4);
    if fifo.len() == 4 { b.i2c_fifo.copy_from_slice(&fifo); }
    b.spi_tx = r.bytes(CAP_BYTES);
    b.spi_rx = r.bytes(CAP_BYTES);
    b.spi_cmd = r.u8();
    b.spi_ta = r.boolean();
    b.spi_sdone = r.boolean();
    let sf = r.raw(4);
    if sf.len() == 4 { b.spi_fifo.copy_from_slice(&sf); }
    b.spi_cs_dirty = if r.boolean() { Some(r.u32()) } else { None };
    b.spi_done = r.boolean();
    b.mbx_pending = r.boolean();
    b.mbx_addr = r.u32();
    b.mbx_last_write = r.u32();
    b.mbx_pub_read = r.u32();
    b.mbx_pub_status = r.u32();
    b.mbx_cnf_irqen = r.boolean();
    b.mbox_prev_live = r.boolean();
    b.mbox_drain_log = r.boolean();
    b.wwatch_on = r.boolean();
    b.wwatch_pa = r.u64();
    b.wwatch_len = r.u64();
    b.wwatch_hits = r.u64();
    b.tlb_audit = r.boolean();
    b.tlb_audit_mismatch = r.u64();
    b.local_timer_ctl0 = r.u32();
    b.local_mbox_ctl0 = r.u32();
    b.local_gpu_routing = r.u32();
    b.fb_w = r.u32();
    b.fb_h = r.u32();
    b.fb_depth = r.u32();
    b.fb_pitch = r.u32();
    b.fb_ready = r.boolean();
    for v in b.dma_back.iter_mut() { *v = r.u32(); }
    for v in b.dma_en_back.iter_mut() { *v = r.u32(); }
    b.dma_end = r.boolean();
    b.dma_int = r.boolean();
    for v in b.dma_end_ch.iter_mut() { *v = r.boolean(); }
    for v in b.dma_int_ch.iter_mut() { *v = r.boolean(); }
    for v in b.dma_ack_ch.iter_mut() { *v = r.boolean(); }
    b.dma_last_cs = r.u32();
    for v in b.dma_last_cs_ch.iter_mut() { *v = r.u32(); }
    b.dma_chains_run = r.u64();
    b.dma_sdhost_hits = r.u64();
    b.dma_last_dst_sample = r.u32();
    b.dma_last_dst_magic = r.u16();
    b.dma_trace = r.boolean();
    b.mmu_ctl_cell = r.u32();
    b.mmu_done_cell = r.u32();
    b.mmu_loose = r.boolean();
    let smp = r.raw(0x1000);
    if smp.len() == 0x1000 { b.smp_mem.copy_from_slice(&smp); }
    b.sdh_cmd = r.u32();
    b.sdh_cmdarg = r.u32();
    b.sdh_status = r.u32();
    for v in b.sdh_rsp.iter_mut() { *v = r.u32(); }
    b.sdh_cfg = r.u32();
    b.sdh_edm = r.u32();
    b.sdh_vdd = r.u32();
    b.sdh_hbct = r.u32();
    b.sdh_hblc = r.u32();
    for v in b.sdh_fifo.iter_mut() { *v = r.u32(); }
    b.sdh_fifo_pos = r.u64() as usize;
    b.sdh_fifo_len = r.u64() as usize;
    b.sdh_datacnt = r.u32();
    b.sdh_app_cmd = r.boolean();
    b.sdh_ocr_ready = r.boolean();
    b.sdh_read_active = r.boolean();
    b.sdh_read_sec = r.u64() as usize;
    b.sdh_read_off = r.u32();
    b.sdh_prefill_skip = r.u32();
    b.sdh_write_active = r.boolean();
    b.sdh_write_sec = r.u64() as usize;
    b.sdh_write_off = r.u32();
    let wb = r.raw(65536);
    if wb.len() == 65536 { b.sdh_write_buf.copy_from_slice(&wb); }
    b.sdh_shadow_sec = r.u64() as usize;
    b.sdh_shadow_len = r.u32();
    let sb = r.raw(65536);
    if sb.len() == 65536 { b.sdh_shadow_buf.copy_from_slice(&sb); }
    b.sdh_write_done = r.boolean();
    b.sdh_storm_watch = r.boolean();
    b.sdh_storm_count = r.u32();
    b.sdh_storm_n = r.u64();
    b.sdh_storm_pc = r.u64();
    b.sdh_chunk_n = r.u64();
    b.sdh_chunk_pc = r.u64();
    b.exc_n = r.u64();
    b.cpu_pc = r.u64();
    for v in b.pwm_back.iter_mut() { *v = r.u32(); }
    b.pwm_ctl = r.u32();
    b.pwm_last_ctl = r.u32();
    b.pwm_fifo = r.vec_u32(CAP_ITEMS);
    b.pwm_ring = r.vec_u32(CAP_ITEMS);
    b.pwm_drained = r.u64();
    b.console = r.bytes(CAP_BYTES);

    // Clamp host-derived indices into their model bounds so a corrupt blob
    // cannot make later reads index out of range.
    if b.sdh_fifo_pos > 16 { b.sdh_fifo_pos = 0; }
    if b.sdh_fifo_len > 16 { b.sdh_fifo_len = 0; }
    if b.sdh_read_sec > CAP_SECTORS { b.sdh_read_sec = 0; }
    if b.sdh_write_sec > CAP_SECTORS { b.sdh_write_sec = 0; }
    if b.sdh_shadow_sec > CAP_SECTORS { b.sdh_shadow_sec = 0; }
}

// ---------------------------------------------------------------------------
// Sparse RAM
// ---------------------------------------------------------------------------

fn put_ram(w: &mut Vec<u8>, b: &Bus) {
    let pages = b.mem.len().div_ceil(PAGE);
    w.p_u32(pages as u32);
    // Two passes: first count (so the header is exact), then write pages.
    let mut count = 0u32;
    for p in b.mem.chunks_exact(PAGE) {
        if p.iter().any(|x| *x != 0) { count += 1; }
    }
    w.p_u32(count);
    for (i, p) in b.mem.chunks_exact(PAGE).enumerate() {
        if p.iter().any(|x| *x != 0) {
            w.p_u32(i as u32);
            w.p_bytes(p);
        }
    }
}

fn get_ram(r: &mut R, b: &mut Bus) -> Result<(), &'static str> {
    let pages = r.u32() as usize;
    if pages == 0 || pages > (CAP_BYTES / PAGE) {
        return Err("bad snapshot RAM page count");
    }
    let need = pages.checked_mul(PAGE).ok_or("snapshot RAM too large")?;
    if b.mem.len() != need {
        // Rebuild the buffer only once, at the size the blob declares.
        b.mem = vec![0u8; need];
    } else {
        b.mem.fill(0);
    }
    let count = r.u32() as usize;
    if count > pages { return Err("bad snapshot sparse page count"); }
    for _ in 0..count {
        let idx = r.u32() as usize;
        if idx >= pages { return Err("snapshot RAM page index out of range"); }
        let off = idx * PAGE;
        let page = r.take(PAGE).ok_or("truncated snapshot RAM page")?;
        b.mem[off..off + PAGE].copy_from_slice(page);
    }
    r.finish()
}

// ---------------------------------------------------------------------------
// Runner
// ---------------------------------------------------------------------------

fn put_runner(w: &mut Vec<u8>, r: &Runner) {
    w.p_u64(r.budget);
    w.p_u64(r.slice);
    w.p_u64(r.press1);
    w.p_u64(r.release1);
    w.p_u64(r.press2);
    w.p_u64(r.keybyte);
    w.p_u64(r.keyat);
    w.p_bool(r.key_done);
    w.p_u32(r.keys.len() as u32);
    for (at, byte) in r.keys.iter() { w.p_u64(*at); w.p_u8(*byte); }
    w.p_u64(r.n);
    // Fault as a string: format-stable across versions, easy to inspect.
    match r.fault_string() {
        Some(s) => { w.p_bool(true); w.p_str(s.as_str()); }
        None => w.p_bool(false),
    }
    w.p_u64(r.irqs);
    put_u64_vec(w, &r.irq_pcs);
    put_u64_vec(w, &r.mbox_drains);
    w.p_u64(r.steps);
    w.p_u64(r.jumps);
    // Reserved slots for the private resume fields (see module header).
    // Keep the width stable so a later runner.rs change can fill them in
    // without bumping VERSION.
    w.p_opt_u64(None);  // saved_pc
    w.p_u8(0);          // saved_daif
    w.p_bool(false);    // resume_armed
    w.p_opt_u64(None);  // vector_pending
    w.p_u32(0);         // mbox_last_seen
    w.p_u8(0x0f);       // mbox_daif_last
}

fn parse_fault(s: &str) -> Option<Fault> {
    fn num(x: &str) -> Option<u64> {
        let x = x.trim().trim_end_matches(')');
        if let Some(h) = x.strip_prefix("0x") {
            u64::from_str_radix(h, 16).ok()
        } else {
            x.parse::<u64>().ok()
        }
    }
    for (pfx, f) in [
        ("Illegal(", 0u8), ("UnmappedFetch(", 1), ("UnmappedData(", 2),
        ("Translation(", 3), ("Permission(", 4), ("DataAbort(", 5),
        ("El0Trap(", 6),
    ] {
        if let Some(rest) = s.strip_prefix(pfx) {
            let v = num(rest)?;
            return Some(match f {
                0 => Fault::Illegal(v as u32),
                1 => Fault::UnmappedFetch(v),
                2 => Fault::UnmappedData(v),
                3 => Fault::Translation(v),
                4 => Fault::Permission(v),
                5 => Fault::DataAbort(v),
                _ => Fault::El0Trap(v),
            });
        }
    }
    None
}

/// Read one Runner's fields WITHOUT checking section length — used by both
/// the standalone S_RUN section and each core's record inside S_CORES.
fn get_runner_fields(r: &mut R, runner: &mut Runner) {
    runner.budget = r.u64();
    runner.slice = r.u64();
    runner.press1 = r.u64();
    runner.release1 = r.u64();
    runner.press2 = r.u64();
    runner.keybyte = r.u64();
    runner.keyat = r.u64();
    runner.key_done = r.boolean();
    let nkeys = r.u32() as usize;
    if nkeys > CAP_ITEMS {
        if r.err.is_none() { r.err = Some("snapshot key schedule too large"); }
        return;
    }
    runner.keys.clear();
    for _ in 0..nkeys { runner.keys.push((r.u64(), r.u8())); }
    runner.n = r.u64();
    runner.fault = if r.boolean() {
        let s = r.string();
        parse_fault(&s)
    } else {
        None
    };
    runner.irqs = r.u64();
    runner.irq_pcs = r.vec_u64(8);
    runner.mbox_drains = r.vec_u64(CAP_ITEMS);
    runner.steps = r.u64();
    runner.jumps = r.u64();
    // Private resume fields: read and discard (see module header).
    let _ = r.opt_u64();
    let _ = r.u8();
    let _ = r.boolean();
    let _ = r.opt_u64();
    let _ = r.u32();
    let _ = r.u8();
    // JIT caches are NOT serialized: force a rebuild against restored state.
    #[cfg(not(target_arch = "wasm32"))]
    { runner.jit = None; runner.jit_boundary = false; }
    #[cfg(target_arch = "wasm32")]
    { runner.wasm_jit_reset(); }
}

fn get_runner(r: &mut R, runner: &mut Runner) -> Result<(), &'static str> {
    get_runner_fields(r, runner);
    r.finish()
}

// ---------------------------------------------------------------------------
// v3 S_CORES: four CPUs, four Runners, per-core banked Bus state
// ---------------------------------------------------------------------------

/// Serialize the multi-core additions. The four v2 sections still describe
/// core 0 / the active-core scalar view, so the legacy layout is untouched;
/// everything that only exists per core lives here. All arrays are emitted
/// at a fixed width (no unchecked allocation on restore).
fn put_cores(w: &mut Vec<u8>, r4: &Runner4) {
    let b = &r4.bus;
    w.p_u32(b.ncores as u32);
    w.p_u32(b.active_core as u32);
    w.p_u64(r4.n);
    w.p_u64(r4.budget);
    w.p_u64(r4.slice);
    w.p_bools(&r4.started);
    match r4.fault {
        Some((c, ref f)) => { w.p_u32((c + 1) as u32); w.p_bool(true); w.p_str(&format!("{:?}", f)); }
        None => { w.p_u32(0); w.p_bool(false); }
    }
    w.p_bool(b.linux_smp_bootargs);
    w.p_str(&b.bootargs_text);
    for c in 0..4 {
        let cpu = &r4.cpus[c];
        w.p_u8(cpu.core_id);
        w.p_u64(cpu.mpidr);
        put_cpu(w, cpu);
        put_runner(w, &r4.runners[c]);
        // MMU + TLB (injective raw-VPN/generation tags; PA and AP).
        w.p_u64(b.mmu_sctlr_bank[c]);
        w.p_u64(b.mmu_tcr_bank[c]);
        w.p_u64(b.mmu_ttbr0_bank[c]);
        w.p_u64(b.mmu_ttbr1_bank[c]);
        w.p_u64(b.mmu_mair_bank[c]);
        w.p_u64(b.par_el1_bank[c]);
        w.p_bool(b.mmu_loose_bank[c]);
        w.p_u64s(&b.tlb_tag_bank[c]);
        w.p_u64s(&b.tlb_tgen_bank[c]);
        w.p_u64s(&b.tlb_pa_bank[c]);
        w.p_bytes(&b.tlb_ap_bank[c]);
        w.p_u64(b.tlb_gen_bank[c]);
        w.p_u8(b.cpu_el_bank[c]);
        // ARM arch timer (CNTP/CNTV) per core.
        w.p_u64(b.cntp_cval_bank[c]);
        w.p_u32(b.cntp_ctl_bank[c]);
        w.p_bool(b.cntp_istatus_bank[c]);
        w.p_bool(b.cntp_fired_bank[c]);
        w.p_u64(b.cntv_cval_bank[c]);
        w.p_u32(b.cntv_ctl_bank[c]);
        // BCM2836 local block + IPI mailboxes + host-assisted IRQ_RET.
        w.p_u32(b.local_timer_ctl_bank[c]);
        w.p_u32(b.local_mbox_ctl_bank[c]);
        w.p_u32(b.local_fiq_src_bank[c]);
        w.p_u32s(&b.local_mailbox_bank[c]);
        w.p_bool(b.irq_ret_pending_bank[c]);
        // S3 exclusive monitor (per-core Bus view + invalidation note).
        w.p_u64(b.excl_watch[c].0);
        w.p_u64(b.excl_watch[c].1);
        w.p_bool(b.excl_watch[c].2);
        w.p_bool(b.excl_invalidated[c]);
        // wasm micro-TLB (a cache, but emitted at the same width on native
        // so Node/native and browser blobs are byte-identical in layout).
        #[cfg(target_arch = "wasm32")]
        {
            let u = &b.jit_utlb[c];
            w.p_u64(u.gen);
            w.p_u64s(&u.tag);
            for x in u.delta.iter() { w.p_u64(*x as u64); }
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            w.p_u64(0);
            for _ in 0..128 { w.p_u64(0); }
            for _ in 0..128 { w.p_u64(0); }
        }
    }
}

fn get_cores(r: &mut R, r4: &mut Runner4) -> Result<(), &'static str> {
    let ncores = r.u32() as usize;
    if ncores == 0 || ncores > 4 { return Err("bad snapshot core count"); }
    let active = r.u32() as usize;
    if active >= 4 { return Err("bad snapshot active core"); }
    r4.bus.ncores = ncores;
    // Direct assignment, NOT set_active_core(): the scalar shims come from
    // S_BUS and the banks come from this section; switching here would
    // overwrite one with the other.
    r4.bus.active_core = active;
    r4.n = r.u64();
    r4.budget = r.u64();
    r4.slice = r.u64();
    for v in r4.started.iter_mut() { *v = r.boolean(); }
    let fc = r.u32() as usize;
    if fc > 4 { return Err("bad snapshot fault core"); }
    // The presence bool is ALWAYS emitted (even when fault is None), so it
    // must always be consumed or the following fields shift by one byte.
    let has_fault = r.boolean();
    r4.fault = if fc == 0 || !has_fault {
        None
    } else {
        let s = r.string();
        Some((fc - 1, parse_fault(&s).ok_or("bad snapshot fault")?))
    };
    r4.bus.linux_smp_bootargs = r.boolean();
    r4.bus.bootargs_text = r.string();
    for c in 0..4 {
        r4.cpus[c].core_id = r.u8();
        r4.cpus[c].mpidr = r.u64();
        get_cpu(r, &mut r4.cpus[c]);
        get_runner_fields(r, &mut r4.runners[c]);
        let b = &mut r4.bus;
        b.mmu_sctlr_bank[c] = r.u64();
        b.mmu_tcr_bank[c] = r.u64();
        b.mmu_ttbr0_bank[c] = r.u64();
        b.mmu_ttbr1_bank[c] = r.u64();
        b.mmu_mair_bank[c] = r.u64();
        b.par_el1_bank[c] = r.u64();
        b.mmu_loose_bank[c] = r.boolean();
        for v in b.tlb_tag_bank[c].iter_mut() { *v = r.u64(); }
        for v in b.tlb_tgen_bank[c].iter_mut() { *v = r.u64(); }
        for v in b.tlb_pa_bank[c].iter_mut() { *v = r.u64(); }
        for v in b.tlb_ap_bank[c].iter_mut() { *v = r.u8(); }
        b.tlb_gen_bank[c] = r.u64();
        b.cpu_el_bank[c] = r.u8();
        b.cntp_cval_bank[c] = r.u64();
        b.cntp_ctl_bank[c] = r.u32();
        b.cntp_istatus_bank[c] = r.boolean();
        b.cntp_fired_bank[c] = r.boolean();
        b.cntv_cval_bank[c] = r.u64();
        b.cntv_ctl_bank[c] = r.u32();
        b.local_timer_ctl_bank[c] = r.u32();
        b.local_mbox_ctl_bank[c] = r.u32();
        b.local_fiq_src_bank[c] = r.u32();
        for v in b.local_mailbox_bank[c].iter_mut() { *v = r.u32(); }
        b.irq_ret_pending_bank[c] = r.boolean();
        b.excl_watch[c].0 = r.u64();
        b.excl_watch[c].1 = r.u64();
        b.excl_watch[c].2 = r.boolean();
        b.excl_invalidated[c] = r.boolean();
        #[cfg(target_arch = "wasm32")]
        {
            let u = &mut b.jit_utlb[c];
            u.gen = r.u64();
            for v in u.tag.iter_mut() { *v = r.u64(); }
            for v in u.delta.iter_mut() { *v = r.u64() as i64; }
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let _ = r.u64();
            for _ in 0..128 { let _ = r.u64(); }
            for _ in 0..128 { let _ = r.u64(); }
        }
    }
    r.finish()
}

// ---------------------------------------------------------------------------
// Top-level API
// ---------------------------------------------------------------------------

fn section(tag: u32, payload: Vec<u8>) -> Vec<u8> {
    let mut out = Vec::with_capacity(payload.len() + 8);
    out.p_u32(tag);
    out.p_u32(payload.len() as u32);
    out.p_bytes(&payload);
    out
}

/// Serialize a single-core VM into a v3 blob. The four sections are the
/// EXACT v2 layout; only the header version/fingerprint changed. 4-core
/// sessions use [`save4`] instead (v2 blobs reject in both paths).
pub fn save(cpu: &Cpu, bus: &Bus, runner: &Runner, fingerprint: u64) -> Vec<u8> {
    // Instantiate the compile-time exhaustive field census (no runtime cost):
    // adding a Bus/Cpu/Runner field fails the build until it is classified.
    check_cpu_fields(cpu);
    check_bus_fields(bus);
    check_runner_fields(runner);
    let mut body = Vec::new();
    body.extend_from_slice(&section(S_CPU, {
        let mut w = Vec::new(); put_cpu(&mut w, cpu); w
    }));
    body.extend_from_slice(&section(S_BUS, {
        let mut w = Vec::new(); put_bus(&mut w, bus); w
    }));
    body.extend_from_slice(&section(S_RAM, {
        let mut w = Vec::new(); put_ram(&mut w, bus); w
    }));
    body.extend_from_slice(&section(S_RUN, {
        let mut w = Vec::new(); put_runner(&mut w, runner); w
    }));
    header(&body, runner.n, bus.vt_us, bus.mem.len(), fingerprint)
}

/// Serialize a 4-core `Runner4` session: the four v2 sections (core 0 /
/// active-core view, ONE sparse RAM copy) followed by S_CORES with every
/// core's registers, Runner and banked Bus state.
pub fn save4(r4: &Runner4, fingerprint: u64) -> Vec<u8> {
    check_cpu_fields(&r4.cpus[0]);
    check_bus_fields(&r4.bus);
    check_runner_fields(&r4.runners[0]);
    check_runner4_fields(r4);
    let mut body = Vec::new();
    body.extend_from_slice(&section(S_CPU, {
        let mut w = Vec::new(); put_cpu(&mut w, &r4.cpus[0]); w
    }));
    body.extend_from_slice(&section(S_BUS, {
        let mut w = Vec::new(); put_bus(&mut w, &r4.bus); w
    }));
    body.extend_from_slice(&section(S_RAM, {
        let mut w = Vec::new(); put_ram(&mut w, &r4.bus); w
    }));
    body.extend_from_slice(&section(S_RUN, {
        let mut w = Vec::new(); put_runner(&mut w, &r4.runners[0]); w
    }));
    body.extend_from_slice(&section(S_CORES, {
        let mut w = Vec::new(); put_cores(&mut w, r4); w
    }));
    // Header insns is the GLOBAL count: the runner's resume loop uses r4.n,
    // restored from S_CORES, so info() stays a cheap liveness readout.
    header(&body, r4.n, r4.bus.vt_us, r4.bus.mem.len(), fingerprint)
}

fn header(body: &[u8], insns: u64, vt_us: u64, ram_len: usize, fingerprint: u64) -> Vec<u8> {
    let total = HEADER_LEN + body.len();
    let mut out = Vec::with_capacity(total);
    out.p_bytes(MAGIC);
    out.p_u32(VERSION);
    out.p_u64(insns);
    out.p_u64(vt_us);
    out.p_u32(ram_len as u32);
    out.p_u64(total as u64);
    out.p_u64(fingerprint);
    out.p_bytes(body);
    out
}

/// Cheap header peek — no section parsing. Returns
/// `(guest_insns, vt_us, ram_len)` for a well-formed header.
pub fn info(bytes: &[u8]) -> Option<(u64, u64, u32)> {
    if bytes.len() < HEADER_LEN { return None; }
    if &bytes[0..8] != MAGIC { return None; }
    let mut r = R::new(&bytes[8..HEADER_LEN]);
    let version = r.u32();
    let insns = r.u64();
    let vt_us = r.u64();
    let ram_len = r.u32();
    let total = r.u64();
    if version != VERSION { return None; }
    if ram_len == 0 || ram_len as usize > CAP_BYTES { return None; }
    if total as usize != bytes.len() { return None; }
    Some((insns, vt_us, ram_len))
}

fn validate_header(bytes: &[u8], expected_fingerprint: u64) -> Result<(), &'static str> {
    if bytes.len() < HEADER_LEN || &bytes[0..8] != MAGIC {
        return Err("bad snapshot header");
    }
    // Distinguish the two "wrong build" cases before the generic header
    // validator (which would report both as "bad snapshot header").
    let version = u32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]);
    if version != VERSION {
        return Err("snapshot from a different kernel/build (incompatible snapshot version)");
    }
    if fingerprint(bytes).ok_or("bad snapshot header")? != expected_fingerprint {
        return Err("snapshot from a different kernel/build");
    }
    info(bytes).ok_or("bad snapshot header")?;
    Ok(())
}

/// Restore a single-core blob produced by [`save`]. A 4-core blob (S_CORES
/// present) is rejected here with a specific error — use [`restore4`] for
/// it. Rejects wrong magic, bad versions, a build fingerprint mismatch and
/// truncated or malformed sections cleanly with an `Err`; on error the
/// supplied state is left partially overwritten (the caller should reload
/// the guest before continuing, exactly like a failed disk image load).
pub fn restore(
    bytes: &[u8],
    cpu: &mut Cpu,
    bus: &mut Bus,
    runner: &mut Runner,
    expected_fingerprint: u64,
) -> Result<(), &'static str> {
    validate_header(bytes, expected_fingerprint)?;
    let mut r = R::new(&bytes[HEADER_LEN..]);
    let mut seen = 0u32;
    while r.p < r.d.len() && r.err.is_none() {
        let tag = r.u32();
        let len = r.u32() as usize;
        if len > CAP_BYTES { return Err("snapshot section too large"); }
        let payload = r.take(len).ok_or("truncated snapshot section")?;
        let mut s = R::new(payload);
        match tag {
            S_CPU => { get_cpu(&mut s, cpu); s.finish()?; }
            S_BUS => { get_bus(&mut s, bus); s.finish()?; }
            S_RAM => { get_ram(&mut s, bus)?; s.finish()?; }
            S_RUN => { get_runner(&mut s, runner)?; }
            S_CORES => return Err("4-core snapshot requires PiEmu4/Restore4"),
            _ => { /* unknown tag: ignore (forward compatibility) */ }
        }
        seen |= 1u32 << tag.min(31);
    }
    r.finish_allow_tail()?;
    let need = (1u32 << S_CPU) | (1u32 << S_BUS) | (1u32 << S_RAM) | (1u32 << S_RUN);
    if seen & need != need { return Err("snapshot missing a required section"); }
    Ok(())
}

/// Restore a 4-core blob produced by [`save4`] into a `Runner4`. Requires
/// S_CORES; a single-core blob is rejected instead of silently booting only
/// core 0. All four CPUs, Runners and per-core banks are overwritten, the
/// sparse RAM is installed exactly once into the shared Bus, and JIT caches
/// are cleared (see `get_runner_fields`).
pub fn restore4(
    bytes: &[u8],
    r4: &mut Runner4,
    expected_fingerprint: u64,
) -> Result<(), &'static str> {
    validate_header(bytes, expected_fingerprint)?;
    let mut r = R::new(&bytes[HEADER_LEN..]);
    let mut seen = 0u32;
    while r.p < r.d.len() && r.err.is_none() {
        let tag = r.u32();
        let len = r.u32() as usize;
        if len > CAP_BYTES { return Err("snapshot section too large"); }
        let payload = r.take(len).ok_or("truncated snapshot section")?;
        let mut s = R::new(payload);
        match tag {
            S_CPU => { get_cpu(&mut s, &mut r4.cpus[0]); s.finish()?; }
            S_BUS => { get_bus(&mut s, &mut r4.bus); s.finish()?; }
            S_RAM => { get_ram(&mut s, &mut r4.bus)?; s.finish()?; }
            S_RUN => { get_runner(&mut s, &mut r4.runners[0])?; }
            S_CORES => { get_cores(&mut s, r4)?; }
            _ => { /* unknown tag: ignore (forward compatibility) */ }
        }
        seen |= 1u32 << tag.min(31);
    }
    r.finish_allow_tail()?;
    let need = (1u32 << S_CPU) | (1u32 << S_BUS) | (1u32 << S_RAM)
        | (1u32 << S_RUN) | (1u32 << S_CORES);
    if seen & need != need { return Err("snapshot missing a required section"); }
    Ok(())
}

// Runner layout tripwire. `Runner` lives in the sibling `runner` module and
// several of its fields (the six private resume slots and the JIT caches) are
// private to that module, so the exhaustive pattern in the `@shadow` census
// cannot name them. Adding a field changes this size on at least one target
// and fails the build until it is classified in `RUNNER_FIELDS` above. Update
// both numbers when a deliberate layout change lands.
#[cfg(not(target_arch = "wasm32"))]
const _: [(); 11056] = [(); core::mem::size_of::<Runner>()];
#[cfg(target_arch = "wasm32")]
// JIT verify mode added four JitWasm bookkeeping fields to Runner's
// Option<JitWasm> on wasm (304 -> 376); JIT state is skipped in snapshots.
const _: [(); 376] = [(); core::mem::size_of::<Runner>()];
const _: [(); 8] = [(); core::mem::align_of::<Runner>()];
