// M56 triage runner: argv DTB_END KERN_END BUDGET SLICE. Slices the
// committed .data in-process (no 26MB hex pipe), loads via load_linux(),
// resets per ARM64 boot protocol, runs Runner chunks, prints first fault.
// M57: PI3_TRACE=1 dumps the post-MMU instruction trace (pc + ESR/TCR/
// TTBRs + faulting VA + page-walk), so the next gap is root-caused by
// execution, never by reading.
use pi_cpu::{
    load_linux, pchist_count_range, pchist_enabled, pchist_misses, pchist_reset,
    pchist_top_pcs, pchist_top_pcs_for_word, pchist_top_regions, pchist_top_words,
    pchist_total, runner::Runner, Bus, Cpu, LINUX_DTB_PA,
};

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

/// M117: the Linux path runs at the real Pi 3 instruction rate (one
/// 19.2 MHz tick per instruction ~= 50 ns). Override with
/// PI3_VTIPS=<n>; the bare-metal default used to be 262144, which
/// left the arch timer chronically overdue.
fn linux_ips() -> u64 {
    std::env::var("PI3_VTIPS").ok().and_then(|v| v.parse().ok()).unwrap_or(26214400)
}

// M134: instruction counts at which boot milestones FIRST appear in the
// console. Host-side only (no guest instructions, no trajectory change).
// Only the bytes appended since the previous chunk are scanned; the 64-byte
// look-back catches a marker straddling a chunk boundary.
const MILESTONES: [&[u8]; 6] = [
    b"VFS: Mounted root",
    b"Run /bin/sh as init process",
    b"Please press Enter",
    b"~ #",
    b"Kernel panic",
    b"Segmentation fault",
];
fn scan_milestones(console: &[u8], from: usize, first_n: &mut [u64; 6], n: u64) {
    let start = from.saturating_sub(64);
    for (i, m) in MILESTONES.iter().enumerate() {
        if first_n[i] == 0 && console[start..].windows(m.len()).any(|w| w == *m) {
            first_n[i] = n;
        }
    }
}

// PIOSTAT (host-only): instruction stamp of the mmcblk0-init / ext4-mount
// console window, so the PIO first/last-n can be priced against it.
const TRACE_MARKS: [&[u8]; 3] = [b"mmc0:", b"EXT4-fs", b"mmcblk0"];
fn scan_trace_marks(console: &[u8], from: usize, first_n: &mut [u64; 3], n: u64) {
    let start = from.saturating_sub(64);
    for (i, m) in TRACE_MARKS.iter().enumerate() {
        if first_n[i] == 0 && console[start..].windows(m.len()).any(|w| w == *m) {
            first_n[i] = n;
        }
    }
}

/// M137: map an executed PC to its kernel-image offset / guest PA.
/// The pi-cpu Linux image is linked at 0xffffffc008000000 and loaded at PA
/// 0x200000; userspace (low-half) PCs have no image offset.
const KERNEL_VA_BASE: u64 = 0xffff_ffc0_0800_0000;
const KERNEL_PA_BASE: u64 = 0x20_0000;
fn pc_place(pc: u64) -> String {
    if pc >= KERNEL_VA_BASE {
        let off = pc - KERNEL_VA_BASE;
        format!("off=0x{:x} pa=0x{:x}", off, KERNEL_PA_BASE + off)
    } else {
        "off=user".to_string()
    }
}

/// M137: dump the PI3_PCHIST tables. Host-side only; no guest state change.
fn dump_pchist() {
    if !pchist_enabled() { return; }
    println!("pchist\ttotal={} misses={}", pchist_total(), pchist_misses());
    // M137: the whole ftrace eval-map updater (kernel VA base + 0x1cfc50
    // .. +0x1d0060, PA 0x3cfc50..0x3d0060). The per-word census only saw
    // individual hot instructions; this sums the entire function.
    let (n, pcs) = pchist_count_range(0xffff_ffc0_081c_fc50, 0xffff_ffc0_081d_0060);
    println!("pchist-range\ttrace_event_eval_update insns={} pcs={} off=0x1cfc50..0x1d0060", n, pcs);
    for (base, count) in pchist_top_regions(12) {
        println!("pchist-region\tva=0x{:x} count={} {}", base, count, pc_place(base));
    }
    for (pc, word, count) in pchist_top_pcs(16) {
        println!("pchist-pc\tpc=0x{:x} word=0x{:08x} count={} {}", pc, word, count, pc_place(pc));
    }
    for (word, count) in pchist_top_words(12) {
        println!("pchist-word\tword=0x{:08x} count={}", word, count);
        for (pc, pc_count) in pchist_top_pcs_for_word(word, 4) {
            println!("pchist-wordpc\tword=0x{:08x} pc=0x{:x} count={} {}", word, pc, pc_count, pc_place(pc));
        }
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let dtb_end: usize = args.get(1).and_then(|s| s.parse().ok()).unwrap_or(32753);
    let kern_end: usize = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(22505969);
    let budget: u64 = args.get(3).and_then(|s| s.parse().ok()).unwrap_or(200000);
    let slice: u64 = args.get(4).and_then(|s| s.parse().ok()).unwrap_or(4096);
    // PI3_DATA lets a candidate rootfs (.data) be tested without touching
    // the live shipped image (M121 /dev/console experiment).
    let data_path = std::env::var("PI3_DATA")
        .unwrap_or_else(|_| "public/linux/qemu-system-aarch64.data".into());
    let data = std::fs::read(data_path).expect("read .data");
    let (dtb, rest) = data.split_at(dtb_end);
    let (kernel, initrd) = rest.split_at(kern_end - dtb_end);
    let mut bus = Bus::new();
    let entry = load_linux(&mut bus, kernel, dtb, initrd).expect("load_linux");
    println!("triage\tentry=0x{:x} ram=0x{:x} kernel={} dtb={} initrd={}",
        entry, bus.ram_size(), kernel.len(), dtb.len(), initrd.len());
    let mut cpu = Cpu::new(entry);
    // ARM64 boot protocol: x0=DTB PA, EL2, MMU off, SP high in RAM.
    cpu.linux_reset(entry, LINUX_DTB_PA, 0x1FFF_FFF0);
    let mut runner = Runner::new();
    runner.budget = budget;
    runner.slice = slice;
    bus.vt_ips = linux_ips();
    // PI3_KEY=<byte>: push that byte into the PL011 RX FIFO every 20 M
    // instructions. busybox init's `askfirst` handler waits for a key
    // before it runs `/bin/sh`, so without this the boot stops at the
    // console prompt and the shell is never exercised.
    let key = std::env::var("PI3_KEY").ok().map(|k| k.as_bytes()[0]);
    // PI3_KEYS works on its own: the chunked key loop must run for a
    // multi-byte schedule even when no single PI3_KEY byte was given.
    let keys_env = std::env::var("PI3_KEYS").ok();
    // PI3_STUCK=<chunks>: dump the register file + memory around
    // x0/x1/x22 when the pc has been unchanged for that many chunks.
    let stuck_k: Option<u64> = std::env::var("PI3_STUCK").ok().and_then(|v| v.parse().ok());
    // PI3_SAMPLE_EVERY=N: print n/pc/x0/x30 every N insns (trajectory to
    // find where progress stops; default 0 = only the final line).
    let every: u64 = std::env::var("PI3_SAMPLE_EVERY")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    // M137: clear the PC histogram before the measurement run (env-gated).
    pchist_reset();
    // M137 host-only: PI3_CMD=<shell command> is typed into the guest's
    // PL011 one byte per chunk after PI3_CMDAT instructions (default just
    // after the shell prompt). Used to ask the guest itself for
    // /proc/kallsyms when naming a hot PC — no core/guest-visible change
    // when unset (the default path is byte-identical).
    let mut cmd_bytes: Vec<u8> = std::env::var("PI3_CMD").map(|s| {
        let mut v = s.into_bytes();
        v.push(b'\n');
        v
    }).unwrap_or_default();
    let cmd_at: u64 = std::env::var("PI3_CMDAT")
        .ok().and_then(|v| v.parse().ok()).unwrap_or(1_390_000_000);
    let cmd_len = cmd_bytes.len();
    let mut cmd_i = 0usize;
    let mut first_n = [0u64; 6];
    // PIOSTAT: opt-in host-only census of sdhost PIO vs DMA data words.
    let piostat = std::env::var("PI3_PIOSTAT").is_ok();
    let mut first_tn = [0u64; 3];
    if every == 0 {
        // With a key schedule the loop must stay chunked so the byte is
        // pushed while init is actually waiting at the console.
        if key.is_some() || keys_env.is_some() {
            // PI3_SCANPA=<hex>: poll a PA every chunk and log when it
            // changes, with the pc — catches writes that bypass every
            // instrumented path (the ash trap[] phantom at 0x13ce678).
            let scanpa: u64 = std::env::var("PI3_SCANPA").ok()
                .and_then(|v| u64::from_str_radix(v.trim_start_matches("0x"), 16).ok()).unwrap_or(0);
            let mut scan_last = if scanpa != 0 { bus.mem_u64_dbg_pub(scanpa) } else { 0 };
            // PI3_KEYS=<string>: push the string's bytes into the PL011
            // RX FIFO, one byte per 20M-insn boundary (sequential —
            // the shell reads them as a typed command). Overrides the
            // repeated single byte of PI3_KEY when both are set.
            let keys: Vec<u8> = keys_env.clone()
                .map(|s| s.into_bytes())
                .unwrap_or_else(|| vec![key.unwrap()]);
            // PI3_KEYAT=<n>: start the key schedule at insn n (0 = from
            // boot). Lets a command land whole at the shell prompt
            // instead of being scattered across the boot.
            let keyat: u64 = std::env::var("PI3_KEYAT").ok()
                .and_then(|v| v.parse().ok()).unwrap_or(0);
            while runner.n < budget && runner.fault_string().is_none() {
                let kidx = runner.n.saturating_sub(keyat) / 20_000_000;
                if runner.n >= keyat && runner.n % 20_000_000 < 4096 && (kidx as usize) < keys.len() {
                    bus.uart0_push(keys[kidx as usize]);
                }
                let clen = bus.console.len();
                runner.run_to(&mut cpu, &mut bus, (runner.n + 4096).min(budget));
                scan_milestones(&bus.console, clen, &mut first_n, runner.n);
                if piostat { scan_trace_marks(&bus.console, clen, &mut first_tn, runner.n); }
                if scanpa != 0 {
                    let cur = bus.mem_u64_dbg_pub(scanpa);
                    if cur != scan_last {
                        eprintln!("SCANPA pa=0x{:x} 0x{:x} -> 0x{:x} n={} pc=0x{:x}", scanpa, scan_last, cur, runner.n, cpu.pc);
                        scan_last = cur;
                    }
                }
            }
        } else {
            // Chunked at `runner.slice` (4096) so milestone instruction
            // counts are available; `run_to` chunks internally anyway, so
            // the guest trajectory is identical to the old single call.
            while runner.n < budget && runner.fault_string().is_none() {
                let clen = bus.console.len();
                runner.run_to(&mut cpu, &mut bus, (runner.n + 4096).min(budget));
                scan_milestones(&bus.console, clen, &mut first_n, runner.n);
                if piostat { scan_trace_marks(&bus.console, clen, &mut first_tn, runner.n); }
                if cmd_i < cmd_len && runner.n >= cmd_at {
                    for _ in 0..8 {
                        if cmd_i >= cmd_len { break; }
                        bus.uart0_push(cmd_bytes[cmd_i]);
                        cmd_i += 1;
                    }
                }
            }
        }
    } else {
        let mut done = 0u64;
        while done < budget && runner.fault_string().is_none() {
            let target = (done + every).min(budget);
            runner.run_to(&mut cpu, &mut bus, target);
            done = runner.n;
            println!("sample\tn={} pc=0x{:x} x0=0x{:x} x30=0x{:x} fault={}",
                runner.n, cpu.pc, cpu.x[0], cpu.x[30],
                runner.fault_string().unwrap_or_else(|| "null".into()));
            if runner.n < target {
                break;
            }
        }
    }
    // PI3_STUCK=<chunks>: while the chunked loop runs, report when the pc
    // has not moved for N chunks — the "where is it spinning?" answer,
    // with the register file and the bytes around x0/x1 so a string scan
    // or a pointer walk can be judged by reading the dump.
    if let (Some(k), true) = (stuck_k, key.is_some() || stuck_k.is_some()) {
        let mut same = 0u64;
        let mut last = cpu.pc >> 9;
        while runner.n < budget && runner.fault_string().is_none() {
            if runner.n % 20_000_000 < 4096 {
                if let Some(kb) = key {
                    bus.uart0_push(kb);
                }
            }
            runner.run_to(&mut cpu, &mut bus, (runner.n + 4096).min(budget));
            // Granularity matters: a tight loop cycles through several
            // pcs, so compare the pc's 512-byte page, not the pc.
            let here = cpu.pc >> 9;
            if here == last {
                same += 1;
            } else {
                same = 0;
                last = here;
            }
            if same == k {
                println!(
                    "stuck\tn={} pc=0x{:x} x0=0x{:x} x1=0x{:x} x2=0x{:x} x3=0x{:x} sp=0x{:x} x19=0x{:x} x20=0x{:x} x21=0x{:x} x22=0x{:x} el={}",
                    runner.n, cpu.pc, cpu.x[0], cpu.x[1], cpu.x[2], cpu.x[3], cpu.sp,
                    cpu.x[19], cpu.x[20], cpu.x[21], cpu.x[22], cpu.cur_el
                );
                for (label, va) in [("x0", cpu.x[0]), ("x1", cpu.x[1]), ("x22", cpu.x[22])] {
                    if va < (1 << 48) {
                        if let Ok(pa) = bus.translate(va & !0xf) {
                            let mut bytes = String::new();
                            for i in 0..32u64 {
                                bytes.push_str(&format!("{:02x}", bus.mem_u32_dbg(pa + i) as u8));
                            }
                            println!("stuckmem\t{}=0x{:x} pa=0x{:x} {}", label, va, pa, bytes);
                        }
                    }
                }
                break;
            }
        }
    }
    println!("triage\tn={} pc=0x{:x} x0=0x{:x} fault={} console={:?}",
        runner.n, cpu.pc, cpu.x[0],
        runner.fault_string().unwrap_or_else(|| "null".into()),
        esc(&bus.console));
    // M134: first-appearance instruction counts (host-side scan above).
    // `prompt n=...` is the primary "instructions to shell" metric.
    for (name, n) in MILESTONES.iter().zip(first_n.iter()) {
        println!("first\t{} n={}", String::from_utf8_lossy(name), n);
    }
    if piostat {
        for (name, n) in TRACE_MARKS.iter().zip(first_tn.iter()) {
            println!("tracemark\t{} n={}", String::from_utf8_lossy(name), n);
        }
        println!("piostat\tpio_read_words={} pio_write_words={} pio_read=[{}..{}] pio_write=[{}..{}] dma_read_words={} dma_write_words={} chains={} sd_hits={}",
            bus.pio_read_words, bus.pio_write_words,
            bus.pio_read_first_n, bus.pio_read_last_n,
            bus.pio_write_first_n, bus.pio_write_last_n,
            bus.dma_sd_read_words, bus.dma_sd_write_words,
            bus.dma_chains_run, bus.dma_sdhost_hits);
    }
    // Milestone markers, so `test/linux-triage.mjs` doubles as the
    // "how far does the boot get" check instead of needing a
    // throwaway probe. Counts are over the whole console; the tail is
    // the last few lines with the per-second noise filtered out.
    {
        let c = String::from_utf8_lossy(&bus.console);
        println!("markers\tbytes={} bb_len={:.2}", c.len(), runner.steps as f64 / runner.jumps.max(1) as f64);
        for m in [
            "Run /bin/init",
            "VFS: Mounted root",
            "EXT4-fs",
            "Please press Enter",
            "starting interactive shell",
            "~ #",
            "Segmentation fault",
            "Kernel panic",
            "malloc",
            "err -110",
            "REGISTER DUMP",
        ] {
            println!("marker\t{:<26} {}", m, c.matches(m).count());
        }
        let noise = |l: &str| l.contains("thermal_zone0") || l.contains("mmc1: Timeout");
        let lines: Vec<&str> = c
            .split(|ch| ch == '\n' || ch == '\r')
            .filter(|l| !l.is_empty() && !noise(l))
            .collect();
        for l in lines.iter().skip(lines.len().saturating_sub(8)) {
            println!("tail\t{}", &l[..l.len().min(120)]);
        }
        // Full console dump for post-boot forensics (askfirst, rcS, etc.).
        if std::env::var("PI3_CONSOLE_DUMP").is_ok() {
            println!("CONSOLE_BEGIN\n{}CONSOLE_END", c);
        }
        if std::env::var("PI3_UARTTRACE").is_ok() {
            println!("uart\timsc/pending/fifo={:?} ic_en2=0x{:x} daif=0x{:x}",
                bus.uart_rx_state_pub(), bus.ic_en2_pub(), cpu.daif);
        }
    }
    // M137: dump before any PI3_TRACE replay, so only the measured run
    // contributes to the histogram.
    dump_pchist();
    // M57 post-MMU trace: re-run step-by-step from reset and dump the
    // last K insns before the fault (pc + raw word + ESR/TCR/TTBRs),
    // plus a page-walk of the faulting VA. PI3_TRACE=1 enables.
    if std::env::var("PI3_TRACE").is_ok() {
        let n = runner.n;
        let start = n.saturating_sub(40);
        let mut bus2 = Bus::new();
        let entry2 = load_linux(&mut bus2, kernel, dtb, initrd).expect("reload");
        let mut cpu2 = Cpu::new(entry2);
        cpu2.linux_reset(entry2, LINUX_DTB_PA, 0x1FFF_FFF0);
        bus2.vt_ips = linux_ips();
        let mut r2 = Runner::new();
        r2.budget = start;
        r2.slice = slice;
        r2.run_to(&mut cpu2, &mut bus2, start);
        println!("trace\treplay to n={} pc=0x{:x}", start, cpu2.pc);
        // Decode the faulting VA from the runner fault string
        // (UnmappedData(addr) / Translation(addr) carry the PA-or-VA).
        let fstr = runner.fault_string().unwrap_or_default();
        let fva: u64 = fstr
            .trim_start_matches("UnmappedData(")
            .trim_start_matches("Translation(")
            .trim_end_matches(')')
            .parse()
            .unwrap_or(0xffffffc008ba1aa8);
        for i in start..n {
            let pc = cpu2.pc;
            let word = bus2.fetch(pc).unwrap_or(0xdead_c0de);
            let va_info = if (cpu2.pc >> 55) & 1 != 0 { "hi" } else { "lo" };
            println!("trace\t+{} pc=0x{:x} w=0x{:08x} {} sctlr=0x{:x} tcr=0x{:x} ttbr0=0x{:x} ttbr1=0x{:x}",
                i, pc, word, va_info, bus2.mmu_sctlr, bus2.mmu_tcr, bus2.mmu_ttbr0, bus2.mmu_ttbr1);
            if cpu2.step(&mut bus2).is_err() {
                println!("trace\tfault at step {} (expected {})", i, n);
                break;
            }
        }
        // Page-walk dump of the faulting VA at the fault point.
        println!("trace\twalk va=0x{:x}: {}", fva, bus2.walk_dump(fva));
        // Direct PA probe: is the walk's output PA actually in RAM?
        // (Separates walk-math bugs from missing-window bugs.)
        if let Ok(pa) = bus2.translate(fva) {
            println!("trace\ttranslate(va)=0x{:x} in_ram={}", pa, bus2.in_ram(pa, 8));
        } else {
            println!("trace\ttranslate(va) FAULTS");
        }
    }
}
