// M131: repeatable, browser-free harness for the REAL 4-core Pi 3 Linux
// path. Two gates, in order:
//
//   1. single-core trajectory pin (test/linux-triage.mjs 20000000) — fail
//      loudly if the guest-visible trajectory moved (an acknowledged change
//      must be pinned here first).
//   2. `target/release/examples/triage4` with PI3_SMP=1 (real spin-table
//      release of CPUs 1..3, no maxcpus=1) over a bounded instruction
//      budget, asserting the SMP boot markers, a clean fault state on all
//      four cores, root mount / init exec, and at least one `~ #` prompt.
//
// Usage:
//   node test/linux-smp-e2e.mjs
//   SMP_BUDGET=12000000000 node test/linux-smp-e2e.mjs   # 12e9 (slow)
//   SMP_BUDGET=30000000000 node test/linux-smp-e2e.mjs   # 30e9 (very slow)
//   SMP_DTB_END=32753 SMP_KERN_END=22505969 SMP_SLICE=4096 ...
//
// The release binary is built on demand if missing. Rust sources are NOT
// edited here. All process output is decoded as latin1 (byte-preserving):
// the serial console and its tail can contain arbitrary binary bytes.
import { spawnSync } from 'node:child_process';
import { existsSync } from 'node:fs';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';

const __dirname = dirname(fileURLToPath(import.meta.url));
const ROOT = join(__dirname, '..');
const DATA = join(ROOT, 'public', 'linux', 'qemu-system-aarch64.data');
const TRIAGE4 = join(ROOT, 'target', 'release', 'examples', 'triage4');
const PIN_SCRIPT = join(ROOT, 'test', 'linux-triage.mjs');
const PIN = 'pc=0xffffffc008b583b8 x0=0xffffff801f580000 fault=null';

function envNum(name, fallback) {
  const raw = process.env[name];
  if (raw === undefined || raw === '') return fallback;
  const n = Number(raw);
  if (!Number.isSafeInteger(n) || n <= 0) {
    console.error(`FAIL: ${name}=${JSON.stringify(raw)} is not a positive integer`);
    process.exit(2);
  }
  return n;
}

const DTB_END = envNum('SMP_DTB_END', 32753);
const KERN_END = envNum('SMP_KERN_END', 22505969);
const BUDGET = envNum('SMP_BUDGET', 4_000_000_000);
const SLICE = envNum('SMP_SLICE', 4096);
if (KERN_END <= DTB_END) {
  console.error('FAIL: SMP_KERN_END must be greater than SMP_DTB_END');
  process.exit(2);
}

function spawn(cmd, args, env = {}) {
  const r = spawnSync(cmd, args, {
    cwd: ROOT,
    env: { ...process.env, ...env },
    encoding: 'buffer',
    maxBuffer: 1024 * 1024 * 1024,
  });
  return r;
}

function cargoBin() {
  const direct = process.env.CARGO || 'cargo';
  if (spawnSync(direct, ['--version'], { encoding: 'buffer' }).status === 0) return direct;
  const home = join(process.env.HOME || '', '.cargo', 'bin', 'cargo');
  if (existsSync(home)) return home;
  return null;
}

function ensureTriage4() {
  if (existsSync(TRIAGE4)) return true;
  const cargo = cargoBin();
  if (!cargo) {
    console.error('SKIP: no triage4 binary and no cargo on PATH (~/.cargo/bin/cargo also missing)');
    return false;
  }
  console.error(`building ${TRIAGE4} (cargo build --release --example triage4) ...`);
  const b = spawnSync(cargo, ['build', '--release', '--example', 'triage4'], {
    cwd: ROOT, stdio: 'inherit', encoding: 'buffer',
  });
  if (b.error || b.status !== 0) {
    console.error(`SKIP: could not build triage4 (${b.error || `exit ${b.status}`})`);
    return false;
  }
  return existsSync(TRIAGE4);
}

// byte-preserving decode; split lines without letting raw CRs confuse tabs
const text = (buf) => (buf || Buffer.alloc(0)).toString('latin1');
const linesOf = (buf) => text(buf).split(/\r?\n/);

function field(line, name) {
  const i = line.indexOf(`${name}=`);
  if (i < 0) return undefined;
  return line.slice(i + name.length + 1).split(/[\s"]/)[0];
}

function count(lines, needle) {
  let n = 0;
  for (const l of lines) {
    let at = l.indexOf(needle);
    while (at !== -1) { n++; at = l.indexOf(needle, at + needle.length); }
  }
  return n;
}

// ---- gate 1: single-core pin -------------------------------------------
const pinRun = spawn(process.execPath, [PIN_SCRIPT, '20000000']);
if (pinRun.error) {
  console.error(`FAIL: cannot run the pin check: ${pinRun.error.message}`);
  process.exit(1);
}
const pinLines = [...linesOf(pinRun.stdout), ...linesOf(pinRun.stderr)];
const pinLine = pinLines.find((l) => l.startsWith('triage\tn='));
const pinOk = !!pinLine && pinLine.includes(PIN);
if (!pinOk) {
  console.error('FAIL: single-core trajectory pin moved — an acknowledged guest-visible change is required before updating test/linux-triage.mjs:');
  console.error(`  expected: ${PIN}`);
  console.error(`  actual:   ${pinLine ? pinLine.split(' console=')[0] : '<no triage line / pin script failed>'}`);
  if (pinRun.status !== 0) console.error(`  pin script exit: ${pinRun.status}`);
  console.error(text(pinRun.stderr).slice(0, 4000));
  process.exit(1);
}
console.error(`pin OK: ${pinLine.split(' console=')[0]}`);

// ---- gate 2: 4-core Linux E2E ------------------------------------------
if (!existsSync(DATA)) {
  console.error('SKIP: no .data (scripts/fetch-linux.sh first)');
  process.exit(0);
}
if (!ensureTriage4()) process.exit(0);

const args = [String(DTB_END), String(KERN_END), String(BUDGET), String(SLICE)];
console.error(`triage4: PI3_SMP=1 argv=${args.join(' ')} (this may take minutes)`);
const t0 = Date.now();
const run = spawn(TRIAGE4, args, { PI3_SMP: '1' });
const wallMs = Date.now() - t0;
if (run.error) {
  console.error(`FAIL: cannot run triage4: ${run.error.message}`);
  process.exit(1);
}
const outLines = linesOf(run.stdout);
const errLines = linesOf(run.stderr);

const triageLine = outLines.find((l) => l.startsWith('triage\tn=') && l.includes(' fault='));
const bootArgsLine = outLines.find((l) => l.startsWith('BOOTARGS\t'));
const initArg = bootArgsLine ? (bootArgsLine.match(/(?:^|\s)init=(\S+)/)?.[1] || null) : null;
const globalFault = triageLine ? field(triageLine, 'fault') : undefined;
const consoleBytes = triageLine ? Number(field(triageLine, 'conlen')) : 0;
const pc = triageLine ? field(triageLine, 'pc') : undefined;
const x0 = triageLine ? field(triageLine, 'x0') : undefined;

// triage4.rs prints `marker\t<name padded> <count>` from the FULL console
// (the `console=` field itself is truncated at 300 bytes). The exact
// "Total of 4 processors activated" phrase is only on `bootline\t` lines.
const markerCounts = {};
for (const l of outLines) {
  if (!l.startsWith('marker\t')) continue;
  const m = l.slice(7).match(/^(.*?)\s+(\d+)$/);
  if (m) markerCounts[m[1].trim()] = Number(m[2]);
}
const bootLines = outLines.filter((l) => l.startsWith('bootline\t'));
const smpPhrase = 'SMP: Total of 4 processors activated';
const markers = {
  [smpPhrase]: count(bootLines, smpPhrase),
  'Booted secondary processor': markerCounts['Booted secondary processor'] ?? 0,
  'failed to come online': markerCounts['failed to come online'] ?? 0,
  'Kernel panic': markerCounts['Kernel panic'] ?? 0,
  // triage4.rs has no marker row for this one; count it across every
  // emitted line (stderr included) rather than inventing a value.
  'Segmentation fault': count([...outLines, ...errLines], 'Segmentation fault'),
  'VFS: Mounted root': markerCounts['VFS: Mounted root'] ?? 0,
  'Run /bin/init': markerCounts['Run /bin/init'] ?? 0,
  // Informational: M126 bootargs use init=/bin/sh, but triage4.rs has no
  // marker row for this string, so it is only visible once the Rust harness
  // grows one. Kept here so a future run can report it without edits here.
  'Run /bin/sh': markerCounts['Run /bin/sh as init process'] ?? 0,
  '~ #': markerCounts['~ #'] ?? 0,
  // informational extras
  'SMP: Total of': markerCounts['SMP: Total of'] ?? 0,
  'Brought up 1 node': markerCounts['Brought up 1 node'] ?? 0,
  'Bringing up secondary CPUs': markerCounts['Bringing up secondary CPUs'] ?? 0,
  'Please press Enter': markerCounts['Please press Enter'] ?? 0,
};

const perCore = [];
for (let c = 0; c < 4; c++) {
  const l = outLines.find((x) => x.startsWith(`core${c}\t`));
  perCore.push({
    core: c,
    n: l ? Number(field(l, 'n')) : null,
    pc: l ? field(l, 'pc') : null,
    mpidr: l ? field(l, 'mpidr') : null,
    started: l ? field(l, 'started') : null,
    fault: l ? field(l, 'fault') : '<missing core line>',
  });
}

const checks = [
  ['single-core pin', pinOk],
  [`${smpPhrase} >= 1`, markers[smpPhrase] >= 1],
  ['Booted secondary processor >= 3', markers['Booted secondary processor'] >= 3],
  ['failed to come online == 0', markers['failed to come online'] === 0],
  ['Kernel panic == 0', markers['Kernel panic'] === 0],
  ['Segmentation fault == 0', markers['Segmentation fault'] === 0],
  ['global fault=null', globalFault === 'null'],
  ['all 4 core lines fault=null', perCore.length === 4 && perCore.every((p) => p.fault === 'null')],
  ['VFS: Mounted root >= 1', markers['VFS: Mounted root'] >= 1],
  ['init exec (Run /bin/sh or /bin/init) >= 1', markers['Run /bin/sh'] >= 1 || markers['Run /bin/init'] >= 1],
  ['~ # > 0', markers['~ #'] > 0],
  ['triage4 exit 0', run.status === 0],
];
const ok = checks.every(([, pass]) => pass);

// The literal `Run /bin/init` assertion is kept deliberately. Be explicit
// when it is structurally impossible with the current guest bootargs.
const notes = [];
if (initArg && initArg !== '/bin/init') {
  notes.push(`bootargs use init=${initArg}; the kernel logs "Run ${initArg} as init process". The harness accepts that or /bin/init.`);
}

console.error('--- checks ---');
for (const [name, pass] of checks) console.error(`${pass ? 'PASS' : 'FAIL'}  ${name}`);
if (!ok) {
  console.error('--- missing/failed details ---');
  for (const [name, pass] of checks) if (!pass) console.error(`  ${name}`);
  const tail = outLines.filter((l) => l.startsWith('tail\t')).slice(-4);
  if (tail.length) console.error(`  console tail:\n${tail.map((l) => `    ${l.slice(0, 200)}`).join('\n')}`);
  if (errLines.length) console.error(`  stderr:\n${errLines.slice(0, 20).map((l) => `    ${l.slice(0, 200)}`).join('\n')}`);
}

for (const note of notes) console.error(`note: ${note}`);

console.log(JSON.stringify({
  budget: BUDGET,
  wallMs,
  consoleBytes,
  markers,
  perCore,
  ok,
  // extra context for triage (not part of the required summary shape)
  dtbEnd: DTB_END,
  kernEnd: KERN_END,
  slice: SLICE,
  pinOk,
  pc,
  x0,
  globalFault: globalFault ?? '<no triage line>',
  triage4Exit: run.status,
  initArg,
  notes,
  failedChecks: checks.filter(([, pass]) => !pass).map(([name]) => name),
}));
process.exit(ok ? 0 : 1);
