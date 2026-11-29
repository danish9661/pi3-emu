// S1 triage: the opt-in quad-core Linux runner. Like `triage.rs` (argv
// DTB_END KERN_END BUDGET SLICE, slices the committed .data in-process),
// but drives `Runner4`: four Cpus + one shared Bus, round-robin 4096-insn
// slices. With the stock `maxcpus=1` bootargs only core 0 is released, so
// core 0's trajectory MUST be byte-identical to the single-core 20M pin.
//
// `PI3_S1_PROBE=1` runs a self-contained unit probe instead: it writes a
// fake spin-table release word for core 1 and checks that core 1 executes
// its own stub with MPIDR=1 / private registers, while core 0's trajectory
// is unchanged from an otherwise identical run with no release word.
use pi_cpu::runner::{Runner4, SPIN_TABLE_BASE};

fn esc(s: &[u8]) -> String {
    let mut o = String::new();
    for &b in s.iter().take(300) {
        match b {
            b'\\' => o.push_str("\\\\"),
            b'"' => o.push_str("\\\""),
            b'\n' => o.push_str("\\n"),
            b'\r' => o.push_str("\\r"),
            b'\t' => o.push_str("\\t"),
            c if (0x20..0x7f).contains(&c) => o.push(c as char),
            c => o.push_str(&format!("\\u{:04x}", c)),
        }
    }
    o
}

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

fn boot(dtb: &[u8], kernel: &[u8], initrd: &[u8], vt: u64, slice: u64, smp: bool) -> Runner4 {
    let mut r4 = Runner4::new();
    r4.bus.vt_ips = vt;
    r4.set_slice(slice);
    if smp { r4.set_smp_bootargs(true); }
    let entry = r4.load_linux(kernel, dtb, initrd).expect("load_linux");
    println!("triage4\tentry=0x{:x} ram=0x{:x} ncores={} smp={}", entry, r4.bus.ram_size(), r4.bus.ncores, smp);
    println!("BOOTARGS\t{}", r4.bus.bootargs_text);
    r4
}

/// Assembler-truth words for the secondary stub at PA 0x100000:
///   movz x1,#0x1234 / mrs x2,mpidr_el1 / b .
/// (aarch64-none-elf-as + objdump, never hand-encoded). `b .` leaves pc at
/// the branch word after pi-cpu's pre-increment, so the observed pc is +8.
const STUB_PA: u64 = 0x10_0000;
const STUB_WORDS: [u32; 3] = [0xd282_4681, 0xd538_00a2, 0x1400_0000];

fn probe(dtb: &[u8], kernel: &[u8], initrd: &[u8], slice: u64) {
    const BASE: u64 = 200_000;
    // Round-robin consumes whole slices per core per round, so compare at
    // the same core-0 instruction count: round up BASE to a slice boundary.
    let per_core = (BASE + slice - 1) / slice * slice;
    // vt=0 makes both runs independent of virtual-time advance (there is no
    // arch timer in either), so the only changed input is the release word.
    let mut control = boot(dtb, kernel, initrd, 0, slice, false);
    control.budget = per_core;
    control.run_to(per_core);

    let mut test = boot(dtb, kernel, initrd, 0, slice, false);
    for (i, w) in STUB_WORDS.iter().enumerate() {
        test.bus.write(STUB_PA + 4 * i as u64, 4, *w as u64).expect("write stub");
    }
    // PA 0xe0 is core 1's spin-table slot (SPIN_TABLE_BASE + 8*1).
    test.bus.write(SPIN_TABLE_BASE + 8, 8, STUB_PA).expect("write release");
    test.budget = 2 * per_core;
    test.run_to(2 * per_core);

    let c0 = &control.cpus[0];
    let t0 = &test.cpus[0];
    let t1 = &test.cpus[1];
    let core0_same = c0.pc == t0.pc && c0.x[0] == t0.x[0]
        && control.runners[0].n == test.runners[0].n
        && control.bus.console == test.bus.console;
    let core1_ok = test.started[1]
        && test.runners[1].n > 0
        && t1.pc == STUB_PA + 8
        && t1.x[1] == 0x1234
        && t1.x[2] == 1
        && t1.mpidr == 1
        && t1.core_id == 1
        && t1.cur_el == 2
        && t1.daif == 0xf
        && t1.sp == 0x1FFF_FFF0 - 0x1_0000
        && test.fault.is_none();
    println!("probe\tcore0_same={} core1_ok={} n0={} n1={} pc1=0x{:x} x1=0x{:x} mpidr={} sp1=0x{:x} fault={:?}",
        core0_same, core1_ok,
        test.runners[0].n, test.runners[1].n, t1.pc, t1.x[1], t1.mpidr, t1.sp,
        test.fault.as_ref().map(|(c, f)| format!("{}:{:?}", c, f)));
    println!("S1_PROBE\t{}", if core0_same && core1_ok { "PASS" } else { "FAIL" });
    if !(core0_same && core1_ok) {
        std::process::exit(1);
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let budget: u64 = args.get(3).and_then(|s| s.parse().ok()).unwrap_or(200000);
    let slice: u64 = args.get(4).and_then(|s| s.parse().ok()).unwrap_or(4096);
    let (dtb, kernel, initrd) = slices();

    if std::env::var("PI3_S1_PROBE").is_ok() {
        probe(&dtb, &kernel, &initrd, slice);
        return;
    }

    // S3 opt-in (native): `PI3_SMP=1` drops `maxcpus=1` so the kernel
    // releases all four spin-table CPUs. Default is unchanged (S1/S2).
    let smp = std::env::var("PI3_SMP").is_ok();
    let mut r4 = boot(&dtb, &kernel, &initrd, linux_ips(), slice, smp);
    r4.budget = budget;
    r4.run_to(budget);
    // Same first line shape as `triage.rs`, so the 20M pin checker reads
    // core 0's trajectory from this binary unchanged.
    println!("triage\tn={} pc=0x{:x} x0=0x{:x} fault={} conlen={} console={:?}",
        r4.n, r4.cpus[0].pc, r4.cpus[0].x[0],
        r4.fault_string().unwrap_or_else(|| "null".into()),
        r4.bus.console.len(),
        esc(&r4.bus.console));
    for c in 0..4 {
        println!("core{}\tn={} pc=0x{:x} x0=0x{:x} sp=0x{:x} mpidr={} started={} fault={}",
            c, r4.runners[c].n, r4.cpus[c].pc, r4.cpus[c].x[0], r4.cpus[c].sp,
            r4.cpus[c].mpidr, r4.started[c],
            r4.fault.as_ref().filter(|(i, _)| *i == c).map(|(_, f)| format!("{:?}", f))
                .unwrap_or_else(|| "null".into()));
    }
    let c = String::from_utf8_lossy(&r4.bus.console);
    for m in ["Booting Linux on physical CPU", "Bringing up secondary CPUs",
              "Booted secondary processor", "failed to come online",
              "Brought up 1 node", "SMP: Total of", "Run /bin/init",
              "Run /bin/sh as init process",
              "VFS: Mounted root", "Please press Enter", "~ #", "Kernel panic"] {
        println!("marker\t{:<28} {}", m, c.matches(m).count());
    }
    // Last 400 bytes of the console (printable) — proves the tail position
    // even when the bottom-of-scrollback markers have scrolled away.
    let tail = &c[c.len().saturating_sub(400)..];
    println!("tail\t{}", tail.chars().filter(|ch| *ch != '\r' && *ch != '\n').collect::<String>());
    for line in c.lines() {
        let l = line.trim();
        if l.contains("Brought up") || l.contains("SMP: Total") || l.contains("secondary")
           || l.contains("Booting Linux on physical CPU") {
            println!("bootline\t{}", l);
        }
    }
}
