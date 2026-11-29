 // v3 snapshot differential for a real 4-core `Runner4` Linux session.
 //
 // Proves by EXECUTION (never by reading) that `snapshot::save4` +
 // `snapshot::restore4` preserve every serialized field, including the
 // per-core banks added in S0/S3, and that the restored VM resumes with a
 // byte-identical trajectory. Also pins the v3 version behaviour: v2 blobs,
 // single-core blobs and patched-version blobs reject cleanly.
 //
 //   cargo run --release --example snap4 -- 32753 22505969 200000 4096
 //   (argv: DTB_END KERN_END GLOBAL_BUDGET SLICE, same as triage4.rs)
 //
 // The blob is hashed (FNV-1a over the serialized bytes) rather than
 // compared field by field: save4() walks ALL Cpu/Bus/Runner fields, so an
 // identical digest is a full-state equality proof, including private banked
 // fields an external example cannot read directly.
 use pi_cpu::runner::{Runner4, SPIN_TABLE_BASE};
 use pi_cpu::snapshot;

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

 fn fnv(bytes: &[u8]) -> u64 {
     let mut h = 0xcbf2_9ce4_8422_2325u64;
     for &b in bytes { h = (h ^ b as u64).wrapping_mul(0x100000001b3); }
     h
 }

 fn digest(r4: &Runner4, fp: u64) -> u64 { fnv(&snapshot::save4(r4, fp)) }

 /// Assembler-truth words for the secondary stub at PA 0x100000 (same as
 /// cpu/examples/triage4.rs): movz x1,#0x1234 / mrs x2,mpidr_el1 / b .
 const STUB_PA: u64 = 0x10_0000;
 const STUB_WORDS: [u32; 3] = [0xd282_4681, 0xd538_00a2, 0x1400_0000];

 fn main() {
     let (dtb, kernel, initrd) = slices();
     let args: Vec<String> = std::env::args().collect();
     let budget: u64 = args.get(3).and_then(|s| s.parse().ok()).unwrap_or(200_000);
     let slice: u64 = args.get(4).and_then(|s| s.parse().ok()).unwrap_or(4096);
     let vt = 26_214_400u64; // LINUX_IPS, same as triage4

     let mut a = Runner4::new();
     a.bus.vt_ips = vt;
     a.set_slice(slice);
     a.load_linux(&kernel, &dtb, &initrd).expect("load_linux");
     // Release core 1 so S_CORES carries genuinely different per-core state
     // (own registers, own banked local block, own TLB generation).
     for (i, w) in STUB_WORDS.iter().enumerate() {
         a.bus.write(STUB_PA + 4 * i as u64, 4, *w as u64).expect("write stub");
     }
     a.bus.write(SPIN_TABLE_BASE + 8, 8, STUB_PA).expect("write release");
     a.budget = u64::MAX;
     a.run_to(budget);

     let fp = snapshot::build_fingerprint(
         &kernel, &dtb, &initrd, pi_cpu::LINUX_RAM_SIZE, vt, false, 4,
     );
     let blob = snapshot::save4(&a, fp);
     let d_before = digest(&a, fp);
     assert_eq!(&blob[0..8], snapshot::MAGIC, "magic");
     assert_eq!(u32::from_le_bytes([blob[8], blob[9], blob[10], blob[11]]), 3, "version");
     if !a.started[1] || a.runners[1].n == 0 {
         println!("SNAP4\tFAIL core1 not released");
         std::process::exit(1);
     }

     // Advance the original past the save point and remember its trajectory.
     let target = budget + slice * 4;
     a.run_to(target);
     let d_continue = digest(&a, fp);

     // Restore into a FRESH Runner4 (the strongest form of the test), then
     // replay the exact same continuation.
     let mut b = Runner4::new();
     snapshot::restore4(&blob, &mut b, fp).expect("restore4");
     let d_restored = digest(&b, fp);
     b.run_to(target);
     let d_replayed = digest(&b, fp);

     let mut ok = d_restored == d_before && d_replayed == d_continue;
     if d_restored != d_before {
         println!("SNAP4\tFAIL restored state differs (want {:016x} got {:016x})",
             d_before, d_restored);
     }
     if d_replayed != d_continue {
         println!("SNAP4\tFAIL resumed trajectory differs (want {:016x} got {:016x})",
             d_continue, d_replayed);
     }
     for c in 0..4 {
         if a.cpus[c].mpidr != b.cpus[c].mpidr || a.cpus[c].pc != b.cpus[c].pc
             || a.runners[c].n != b.runners[c].n || a.started[c] != b.started[c] {
             println!("SNAP4\tFAIL core{} public state differs", c);
             ok = false;
         }
     }
     if a.bus.ncores != b.bus.ncores || a.bus.pe() != b.bus.pe() || a.n != b.n {
         println!("SNAP4\tFAIL global state differs");
         ok = false;
     }

     // v2 blobs reject by version; a version-patched v3 blob rejects by
     // fingerprint; a single-core blob has no S_CORES and rejects there.
     let mut v2 = blob.clone();
     v2[8..12].copy_from_slice(&2u32.to_le_bytes());
     if snapshot::restore4(&v2, &mut b, fp).is_ok() {
         println!("SNAP4\tFAIL v2 version blob accepted"); ok = false;
     }
     let mut patched = blob.clone();
     patched[8..12].copy_from_slice(&4u32.to_le_bytes());
     if snapshot::restore4(&patched, &mut b, fp).is_ok() {
         println!("SNAP4\tFAIL wrong-version blob accepted"); ok = false;
     }
     let fp1 = snapshot::build_fingerprint(
         &kernel, &dtb, &initrd, pi_cpu::LINUX_RAM_SIZE, vt, false, 1,
     );
     let single = snapshot::save(&a.cpus[0], &a.bus, &a.runners[0], fp1);
     if snapshot::restore4(&single, &mut b, fp1).is_ok() {
         println!("SNAP4\tFAIL single-core blob accepted by restore4"); ok = false;
     }
     if snapshot::restore(&blob, &mut pi_cpu::Cpu::new(0), &mut pi_cpu::Bus::new(),
                          &mut pi_cpu::runner::Runner::new(), fp).is_ok() {
         println!("SNAP4\tFAIL 4-core blob accepted by single-core restore"); ok = false;
     }

     println!("SNAP4\t{} n={} cores={} blob={}B d0={:016x} dR={:016x} dC={:016x} dP={:016x}",
         if ok { "PASS" } else { "FAIL" }, a.n, a.bus.ncores, blob.len(),
         d_before, d_restored, d_continue, d_replayed);
     if !ok { std::process::exit(1); }
 }
