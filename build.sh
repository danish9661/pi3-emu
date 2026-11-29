#!/usr/bin/env bash
set -euo pipefail

cd "$(dirname "$0")"

# pi-cpu (the only CPU core): Rust -> wasm browser build. public/pi_cpu is
# gitignored (wasm-pack writes its own .gitignore there); every build
# regenerates it, so a missing wasm-pack is a hard error, not a fallback.
wasm-pack build cpu --target web --out-dir ../public/pi_cpu
# Widen the funcref table max (wasm-bindgen emits min=max=76). The wasm JIT
# installs generated regions with Table.grow(1); the script rewrites ONLY the
# table section's max LEB and validates with WebAssembly.validate. Safe to run
# twice (no-op when already widened).
node tools/widen-table.mjs public/pi_cpu/pi_cpu_bg.wasm
bash build-programs.sh
bash build-kernel.sh

echo "built: public/pi_cpu (pi-cpu wasm), public/programs/*.elf"
