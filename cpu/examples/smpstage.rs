// S2 proof: boot Linux with the stock `maxcpus=1` bootargs and manually
// release three secondaries via the real ARM spin-table words. Each
// secondary runs an assembler-derived stub that:
//   - installs its own VBAR_EL1,
//   - enables ITS OWN local CNTP IRQ (LOCAL+0x40+4*core, bit 1),
//   - programs CNTP_TVAL/CNTP_CTL and unmasks DAIF.I,
//   - spins at its branch word.
// The vector at VBAR+0x280 increments a per-core RAM word and erets, so
// "each core takes its own timer IRQ" is proven by execution (counter
// words 0x107004/8/c, one per core, plus each Runner's `irqs`).
//
// All instruction words come from `aarch64-none-elf-as`/`objdump` (see the
// derivation recorded in AGENTS.md); never hand-encoded. Control run has
// no release words and must leave core 0 byte-identical.
use pi_cpu::runner::{Runner4, SPIN_TABLE_BASE};

const STUB_BASE: u64 = 0x10_0000;
const VEC_BASE: u64 = 0x10_3000;
const CNT_BASE: u64 = 0x10_7000;

/// Per-core secondary stub (13 words, assembled with CORE=n / VB=base):
/// movz/movk x0,VB; msr vbar_el1,x0; movz/movk x1,0x40000000; mov w2,#2;
/// str w2,[x1,#(0x40+4n)]; movz x2,#0x1000; msr cntp_tval_el0,x2;
/// movz x2,#1; msr cntp_ctl_el0,x2; msr daifclr,#2; b .
const STUB: [[u32; 13]; 3] = [
    [0xd288_0000, 0xf2a0_0200, 0xd518_c000, 0xd280_0001, 0xf2a8_0001,
     0x5280_0042, 0xb900_4422, 0xd282_0002, 0xd51b_e202, 0xd280_0022,
     0xd51b_e222, 0xd503_42ff, 0x1400_0000], // core 1: +0x44, VB 0x104000
    [0xd28a_0000, 0xf2a0_0200, 0xd518_c000, 0xd280_0001, 0xf2a8_0001,
     0x5280_0042, 0xb900_4822, 0xd282_0002, 0xd51b_e202, 0xd280_0022,
     0xd51b_e222, 0xd503_42ff, 0x1400_0000], // core 2: +0x48, VB 0x105000
    [0xd28c_0000, 0xf2a0_0200, 0xd518_c000, 0xd280_0001, 0xf2a8_0001,
     0x5280_0042, 0xb900_4c22, 0xd282_0002, 0xd51b_e202, 0xd280_0022,
     0xd51b_e222, 0xd503_42ff, 0x1400_0000], // core 3: +0x4c, VB 0x106000
];

/// Per-core vector (6 words) at VBAR+0x280:
/// movz/movk x0,CNT; ldr w1,[x0]; add w1,w1,#1; str w1,[x0]; eret.
const VEC: [[u32; 6]; 3] = [
    [0xd28e_0080, 0xf2a0_0200, 0xb940_0001, 0x1100_0421, 0xb900_0001, 0xd69f_03e0],
    [0xd28e_0100, 0xf2a0_0200, 0xb940_0001, 0x1100_0421, 0xb900_0001, 0xd69f_03e0],
    [0xd28e_0180, 0xf2a0_0200, 0xb940_0001, 0x1100_0421, 0xb900_0001, 0xd69f_03e0],
];

fn linux_ips() -> u64 {
    std::env::var("PI3_VTIPS").ok().and_then(|v| v.parse().ok()).unwrap_or(26214400)
}

fn slices() -> (Vec<u8>, Vec<u8>, Vec<u8>) {
    let args: Vec<String> = std::env::args().collect();
    let dtb_end: usize = args.get(1).and_then(|s| s.parse().ok()).unwrap_or(32753);
    let kern_end: usize = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(22505969);
    let data_path = std::env::var("PI3_DATA")
        .unwrap_or_else(|_| "public/linux/qemu-system-aarch64.data".into());
    let data = std::fs::read(data_path).expect("read .data");
    let (dtb, rest) = data.split_at(dtb_end);
    let (kernel, initrd) = rest.split_at(kern_end - dtb_end);
    (dtb.to_vec(), kernel.to_vec(), initrd.to_vec())
}

fn boot(dtb: &[u8], kernel: &[u8], initrd: &[u8], slice: u64, vt: u64) -> Runner4 {
    let mut r4 = Runner4::new();
    r4.bus.vt_ips = vt;
    r4.set_slice(slice);
    // NO set_smp_bootargs: control and test both boot with stock maxcpus=1.
    r4.load_linux(kernel, dtb, initrd).expect("load_linux");
    r4
}

fn release_all(r: &mut Runner4) {
    for c in 0..3 {
        put_words(r, STUB_BASE + 0x100 * (c as u64 + 1), &STUB[c]);
        put_words(r, VEC_BASE + 0x1000 * (c as u64 + 1) + 0x280, &VEC[c]);
        // SPIN_TABLE_BASE + 8*(c+1) = 0xe0/0xe8/0xf0.
        r.bus.write(SPIN_TABLE_BASE + 8 * (c as u64 + 1), 8,
            STUB_BASE + 0x100 * (c as u64 + 1)).expect("write release");
    }
}

fn put_words(r: &mut Runner4, pa: u64, words: &[u32]) {
    for (i, w) in words.iter().enumerate() {
        r.bus.write(pa + 4 * i as u64, 4, *w as u64).expect("write word");
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let slice: u64 = args.get(4).and_then(|s| s.parse().ok()).unwrap_or(4096);
    // Slice-align the budget: a round-robin super-chunk runs one FULL slice
    // per core, so an unaligned budget leaves core 0 with a partial final
    // slice and an unequal instruction count (the earlier pc "divergence"
    // was exactly this: 102400 vs 100000 — both inside the same spin loop).
    let budget: u64 = args.get(3).and_then(|s| s.parse().ok()).unwrap_or(200_704);
    let budget = ((budget + slice - 1) / slice) * slice;
    let (dtb, kernel, initrd) = slices();

    // (1) Trajectory control: vt=0 so the global counter never fires — the
    // ONLY changed input is the release words, and core 0 must be identical
    // at equal per-core instruction counts. Round-robin splits the global
    // budget across four cores, so the released test gets 4x the budget.
    let mut control = boot(&dtb, &kernel, &initrd, slice, 0);
    control.budget = budget;
    control.run_to(budget);

    let mut traj = boot(&dtb, &kernel, &initrd, slice, 0);
    release_all(&mut traj);
    // One super-chunk = 4 slices = one slice per core. Stop as soon as
    // core 0 has executed exactly `budget` instructions (same as control).
    traj.budget = u64::MAX;
    while traj.runners[0].n < budget {
        let before = traj.n;
        traj.run_to(before + 4 * slice);
        if traj.n == before { break; }
    }
    let tb = traj.n;

    let core0_same = control.cpus[0].pc == traj.cpus[0].pc
        && control.cpus[0].x[0] == traj.cpus[0].x[0]
        && control.runners[0].n == traj.runners[0].n
        && control.bus.console == traj.bus.console;

    println!("control\tn={} pc=0x{:x} x0=0x{:x} con={} irqs={} x1=0x{:x} x2=0x{:x} daif=0x{:x} el={}",
        control.runners[0].n, control.cpus[0].pc, control.cpus[0].x[0], control.bus.console.len(),
        control.runners[0].irqs, control.cpus[0].x[1], control.cpus[0].x[2],
        control.cpus[0].daif, control.cpus[0].cur_el);
    println!("traj\tn={} pc=0x{:x} x0=0x{:x} con={} irqs={} x1=0x{:x} x2=0x{:x} daif=0x{:x} el={}",
        traj.runners[0].n, traj.cpus[0].pc, traj.cpus[0].x[0], traj.bus.console.len(),
        traj.runners[0].irqs, traj.cpus[0].x[1], traj.cpus[0].x[2],
        traj.cpus[0].daif, traj.cpus[0].cur_el);

    // (2) IRQ proof: same stubs with the real Linux virtual-time rate, so
    // each secondary's CNTP fires and its own vector increments a private
    // RAM word. Core 0 naturally takes a different trajectory here (the
    // system counter now advances for all four cores) — that is PHYSICAL,
    // not a regression; the trajectory gate is (1).
    let mut irqrun = boot(&dtb, &kernel, &initrd, slice, linux_ips());
    release_all(&mut irqrun);
    irqrun.budget = tb;
    irqrun.run_to(tb);

    let mut all_ok = core0_same && traj.fault.is_none() && irqrun.fault.is_none();
    for c in 1..4 {
        let cpu = &traj.cpus[c];
        let cnt = irqrun.bus.mem_u32_dbg(CNT_BASE + 4 * c as u64);
        let timer_ctl = traj.bus.local_timer_ctl_for(c);
        let ok = traj.started[c]
            && traj.runners[c].n > 0
            && cpu.mpidr == c as u64
            && cpu.core_id == c as u8
            && cpu.sp == 0x1FFF_FFF0u64 - 0x1_0000 * c as u64
            && cpu.pc == STUB_BASE + 0x100 * c as u64 + 0x30
            && cpu.x[2] == 1
            && (timer_ctl & 2) != 0
            && cnt > 0
            && irqrun.runners[c].irqs > 0;
        all_ok &= ok;
        println!("core{}\tn={} ok={} pc=0x{:x} mpidr={} cid={} sp=0x{:x} x2={} tctl=0x{:x} irqcnt={} irqs={} fault={}",
            c, traj.runners[c].n, ok, cpu.pc, cpu.mpidr, cpu.core_id, cpu.sp, cpu.x[2],
            timer_ctl, cnt, irqrun.runners[c].irqs,
            traj.fault.as_ref().filter(|(f, _)| *f == c).map(|(_, f)| format!("{:?}", f))
                .unwrap_or_else(|| "null".into()));
    }
    println!("S2_STAGE\t{} core0_same={} fault={:?}/{:?}",
        if all_ok { "PASS" } else { "FAIL" }, core0_same,
        traj.fault.as_ref().map(|(c, f)| format!("{}:{:?}", c, f)),
        irqrun.fault.as_ref().map(|(c, f)| format!("{}:{:?}", c, f)));
    if !all_ok {
        std::process::exit(1);
    }
}
