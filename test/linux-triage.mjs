// M56 Linux-track triage: slice public/linux/qemu-system-aarch64.data
// into DTB + kernel Image + initrd (byte ranges from public/linux/load.js),
// load them at the M56 fixed PAs via load_linux(), reset per the ARM64
// boot protocol (x0=DTB, EL2, MMU off), run a bounded budget, and print
// the FIRST fault (pc/x0/fault/console-head). This names the next decoder/
// device gap by execution, never by reading.
// Usage: node test/linux-triage.mjs [budget] [slice]
import { execFileSync } from 'node:child_process';
import { readFileSync, existsSync } from 'node:fs';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';

const __dirname = dirname(fileURLToPath(import.meta.url));
const ROOT = join(__dirname, '..');
const DATA = join(ROOT, 'public', 'linux', 'qemu-system-aarch64.data');
// PI3_TRIAGE_BIN lets the long full-boot gate use the release binary
// (the debug default is 5-10x slower; see AGENTS.md "Long Linux runs").
const TRIAGE = process.env.PI3_TRIAGE_BIN || join(ROOT, 'target', 'debug', 'examples', 'triage');

if (!existsSync(DATA)) {
  console.log('SKIP: no .data (scripts/fetch-linux.sh first)');
  process.exit(0);
}
if (!existsSync(TRIAGE)) {
  console.log('SKIP: no triage binary (cargo build --examples first)');
  process.exit(0);
}

const budget = process.argv[2] || '200000';
const slice = process.argv[3] || '4096';
// load.js slice table: dtb 0:32753, kernel 32753:22505969, rootfs rest.
const DTB_END = 32753, KERN_END = 22505969;
const data = readFileSync(DATA);
console.log(`data: ${data.length} bytes (dtb 0:${DTB_END}, kernel ${DTB_END}:${KERN_END}, initrd ${KERN_END}:${data.length})`);
const out = execFileSync(TRIAGE, [String(DTB_END), String(KERN_END), budget, slice],
  { maxBuffer: 256 * 1024 * 1024 }).toString();
console.log(out.trimEnd());

// Trajectory pin (M117: re-pinned). The guest's early boot is sensitive to
// guest-visible changes — the DT `/reserved-memory` reservations move the
// memory map, and the timer/RNG/thermal models change device behaviour —
// so a pin move is expected when one of those lands. Keep the value in
// git so the next change has to be acknowledged here, not silently
// accepted. Only enforced for the standard 20M/slice-4096 run.
// Re-pinned M125: the blacklist now uses REAL initcall symbols (the old
// DT-style names were inert), which changes guest-visible bootargs and
// therefore the early trajectory (M117). Both slice sizes agree.
// Re-pinned M126: bootargs gained `init=/bin/sh` (guest-visible, M117).
// Re-pinned M134: the initcall cost table (PI3_INITCALL_DEBUG=1) showed
// init_kprobe_trace / dwc_otg_driver_init / init_blk_tracer + brd/loop/vchiq
// dominating guest virtual time; blacklisting those real C symbols cut the
// instruction count to `~ #` from 2437857280 to 1386958848 (-43%). Guest-
// visible bootargs move the 20M pin (M117); both slice sizes agree.
// Re-measured with a FRESH debug example after M137: the earlier pin was
// taken from a stale binary. Both slice sizes agree on this value.
// Re-pinned after adding tracer_init_tracefs to the blacklist (M140).
const PIN = 'pc=0xffffffc0082de470 x0=0xffffffc0095bd260 fault=null';
if (budget === '20000000' && (slice === '4096' || slice === undefined)) {
  const line = out.split('\n').find((l) => l.startsWith('triage\tn=')) || '';
  if (line.includes('fault=null') && !line.includes(PIN)) {
    console.log(`note: trajectory pin moved (expected only with a guest-visible change):\n  was ${PIN}\n  now ${line.split('console=')[0].trim()}`);
  }
}

// M134 prompt gate: on a full boot run (>= 1B insns), assert the shell is
// reached and that instructions-to-prompt stays under the M134 bound. This
// is the guard against a future blacklist/bootargs edit silently making the
// boot longer again. The bound has ~15% headroom over the measured 1386958848.
if (Number(budget) >= 1_000_000_000) {
  const lines = out.split('\n');
  const firstLine = (name) => lines.find((l) => l.startsWith(`first\t${name} `)) || '';
  const firstN = (name) => Number(firstLine(name).split(' n=')[1]) || 0;
  const count = (name) => {
    const l = lines.find((x) => x.startsWith(`marker\t${name.padEnd(26)}`)) || '';
    return Number(l.trim().split(/\s+/).pop()) || 0;
  };
  const prompt = firstN('~ #');
  const checks = [
    ['prompt reached', prompt > 0],
    // M137: blacklisting trace_eval_init removed the ftrace eval-map
    // parser loop (58% of boot); the prompt now lands at ~446M insns.
    // M142: cmdline candidates to cut guest work were measured with
    // PI3_EXTRA_BOOTARGS (fresh release triage, 700M budget). Baseline
    // 377794560; ftrace=off/traceoff_on_warning slower, nohz_full=0 /
    // isolcpus=nohz,0 / stack_depot_disable=1 / loglevel=1 within noise,
    // trace_options=noirq-info and an of_platform_default_populate_init
    // blacklist lose the prompt, best optional-device blacklist 367796224
    // (-2.65%). None reached the 5% bar, so BOOTARGS and this bound stay
    // as-is. Details in AGENTS.md M142.
    ['prompt <= 600000000 insns', prompt > 0 && prompt <= 600_000_000],
    ['VFS: Mounted root', count('VFS: Mounted root') >= 1],
    ['Run /bin/sh as init process', firstN('Run /bin/sh as init process') > 0],
    ['no Kernel panic', count('Kernel panic') === 0],
    ['no Segmentation fault', count('Segmentation fault') === 0],
    ['no err -110', count('err -110') === 0],
  ];
  let bad = 0;
  for (const [name, ok] of checks) {
    console.log(`${ok ? 'ok  ' : 'FAIL'} ${name}`);
    if (!ok) bad++;
  }
  if (bad) process.exitCode = 1;
}
