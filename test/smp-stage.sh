#!/usr/bin/env bash
# Convenience driver for the real 4-core Pi 3 Linux path (M131).
#   1. build release triage4 + smpstage from the current Rust sources
#   2. S2 probe: real spin-table release, per-core VBAR/timer IRQ, core-0
#      trajectory unchanged (smpstage, vt=0 control + vt=real IRQ proof)
#   3. single-core trajectory pin + 4-core Linux E2E to the shell prompt
#
# Usage:
#   bash test/smp-stage.sh                       # default 4e9 budget
#   SMP_BUDGET=12e9 bash test/smp-stage.sh       # longer run
#   S2_BUDGET=200704 SMP_SLICE=4096 bash test/smp-stage.sh
set -uo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

CARGO="${CARGO:-cargo}"
if ! command -v "$CARGO" >/dev/null 2>&1 && [ -x "$HOME/.cargo/bin/cargo" ]; then
  CARGO="$HOME/.cargo/bin/cargo"
fi
S2_BUDGET="${S2_BUDGET:-200704}"
SLICE="${SMP_SLICE:-4096}"
BUDGET="${SMP_BUDGET:-4000000000}"

printf '== build release triage4 + smpstage ==\n'
if ! "$CARGO" build --release --example triage4 --example smpstage; then
  printf 'FAIL: cargo build --release --example triage4 --example smpstage\n' >&2
  exit 1
fi

printf '== S2 probe (real spin-table release + per-core timer IRQ) ==\n'
if ./target/release/examples/smpstage 32753 22505969 "$S2_BUDGET" "$SLICE"; then
  printf 'PASS: S2 probe\n'
else
  printf 'FAIL: S2 probe\n' >&2
  exit 1
fi

printf '== single-core pin + 4-core Linux E2E (budget %s) ==\n' "$BUDGET"
if node test/linux-smp-e2e.mjs; then
  printf 'PASS: linux-smp-e2e (~ # prompt reached, all four cores fault-free)\n'
else
  printf 'FAIL: linux-smp-e2e (see JSON summary + checks above)\n' >&2
  exit 1
fi

printf 'ALL PASS\n'
