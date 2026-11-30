# RPi 3 (BCM2837) emulator spike

A Raspberry Pi 3 emulator that runs entirely in the browser — an AArch64
CPU core (unicorn.js), a minimal board model, and a **real ELF loader**:
guest programs are cross-compiled Rust binaries (`aarch64-unknown-none`)
that boot, poll the UART, echo keys, and answer commands — exactly like a
bare-metal OS would.

```
+--------------------------------------------------------------+
| Browser (page)                                               |
|   term / prog select <-> host loop (src/main.js)             |
|     loads the ELF, delivers keystrokes, drains TX, draws     |
+---------------------------+----------------------------------+
| ELF loader (packages/pi3-emu/src/elf.js)   | parses PT_LOAD segments, zeros   |
|                           | .bss, sets PC=e_entry, SP=RAM top |
+---------------------------+----------------------------------+
| Board (Rust -> wasm)      |  board/src/lib.rs                |
|   UART console FIFO       |  UART window @ 0x3F201000        |
+---------------------------+----------------------------------+
| CPU: unicorn.js (QEMU TCG AArch64 core, wasm)                |
+--------------------------------------------------------------+
```

The guest program is a live process: it runs in bounded slices from its
current PC; the host stops a slice when the guest goes quiet (i.e. it is
parked polling for input again). Echo, line buffering, command dispatch,
responses and the prompt all run inside the guest — the host only moves
bytes and counts instructions.

## Program loading

The page fetches `public/programs/<name>.elf`, maps RAM + the UART
window with unicorn, and writes each `PT_LOAD` segment at its virtual
address (zeroing the `.bss` gap). The CPU starts at `e_entry` (passed to
`emu_start`) and the guest's own `_start` sets its stack pointer — this
build of unicorn.js ignores host `reg_write` calls, so the guest is
fully self-starting. Any stripped, statically-linked AArch64 ELF linked
at `0x100000` (the runtime linker script) can run.

Programs are built out of `programs/` with plain `cargo build --release`
(same toolchain as the board wasm target, via `.cargo/config.toml`):

```sh
bash build-programs.sh   # -> public/programs/{shell,sum,fib}.elf
```

## Device window (0x3F201000, 4 KiB)

- `+0x00` — TX slot: guest `putc` writes a char then **spins until the
  host clears it** (pulse protocol, exactly one char per slice)
- `+0x80` — RX slot: host writes a byte, guest `getc` consumes it

## SMP (4 cores)

`smp` runs four AArch64 cores (four unicorn instances) on one guest
ELF. Each core has its own private RAM at the same addresses — the
"partitioned DDR" model — and its own stack top (set by a per-core
`_start`). The only shared state is the **mailbox MMIO window at
0x3F202000**, arbitrated by the host between slices, exactly like a bus
master serializing device traffic:

- `+0x00` START_ENTRY[3] — core 0 writes entry addresses for cores 1..3
- `+0x10` GO — core 0 releases the secondaries
- `+0x14` COUNTER — shared counter, device-serialized increment
- `+0x18` LOCK — spinlock flag
- `+0x1C` MSG[4] — per-core result mailbox
- `+0x30` CURRENT — running core id (host-written, observability)
- `+0x34` PARK_MASK — core i sets bit i when done
- `+0x38` CPUID — host-written core id (device-provided identity)

The host scheduler round-robins 512-instruction slices over the running
cores until every core has parked (written its PARK_MASK bit) and the
console is drained. The demo: core 0 launches cores 1..3 through
START_ENTRY, each core computes its quarter of the sum 1..100, reports
through the spinlocked UART, posts its result to MSG, increments the
device counter, and parks; core 0 tallies the mailbox and prints the
final counter.

## System timer (0x3F003000, real BCM2837 layout)

A free-running 40-bit counter ticking in microseconds of host wall clock
(the epoch resets when a program boots, so CLO starts near 0):

- `+0x00` CS — match flags M0..M3 (host sets each bit once when the
  counter first crosses the compare; guest clears by rewriting the mask —
  host-arbitrated memory can only observe byte changes, so CS is
  write-mask here rather than the real chip's W1C)
- `+0x04` CLO / `+0x08` CHI — counter low/high (host-refreshed each slice)
- `+0x0C..0x18` C0..C3 — compare registers (guest)
- `+0x20` DONE — host extension: the clock guest parks by writing 1

The `clock` program sleeps a real wall-clock second by spinning on CLO,
arms C1 for +0.5 s and polls the M1 match bit, then clears it. The shell
has a `time` command printing the live counter.

Append `?vt=1` to the page URL for **virtual time**: the counter advances
per executed instruction (~10 MIPS) instead of wall clock, so runs are
deterministic and sleeps finish instantly (`clock` parks in ~2 s wall).
The `pi3-emu` package exposes the same mode (`virtualTime: true`);
`node test/virtual-time.mjs` proves identical CLO traces across runs.

## VideoCore mailbox (0x3F00B880)

A property-tags request/response mailbox, as used by Linux to ask the
firmware (VideoCore) for board identity:

- `+0x14` MAIL1_WRITE — guest writes `buffer_addr | 8` (channel 8 =
  property tags); the host latches it at the next slice boundary
- `+0x18` MAIL1_STATUS / `+0x04` STATUS — full bit `0x80000000`:
  set when a request is pending, cleared once the host has answered
- `+0x00` MAIL0_READ — returns the request address (response address)

The guest builds a tag list in RAM (`size`, `code`, then
`id|size|code|value` triplets, `0` terminator) and spins on STATUS until
the host arbitrates. The host answers known tags — firmware revision,
board revision, board serial, ARM memory layout, MAC, power state, ARM
clock rate — writing success codes and little-endian values back into
the guest's buffer (multi-byte values are serialized byte-by-byte, so
`0x400000` survives as four bytes, not a clamped `0`). The shell's
`mbox` command queries the board:

```
> mbox
board rev:  a02082
serial:     deadbeef00000000
arm memory: 0x0 + 0x400000
arm clock:  700000000 Hz
```

The request buffer lives in its own linker section (`.mbox` at
0x300000) — the guest `.bss` had grown into the TCG env-hazard zone and
the mailbox round-trip was corrupted intermittently.

## GPIO (0x3F200000, real BCM2837 layout)

Output pins are host-arbitrated like the timer: the host pulls `GPSET0`/
`GPCLR0` out of the window after each slice (write-1 latches) and
refreshes `GPLEV0` before each slice so input pins reflect the UI. The
`gpio` program configures pins 21..28 as outputs and pin 29 as an input
with a proper `GPPUD`/`GPPUDCLK0` pull-down sequence, runs a
knight-rider chase across the 8 LEDs timed by the system timer, then
polls BTN 29 and reports each press edge:

```
> gpio
gpio: LEDs 21..28 output, BTN 29 input (pull-down)
chase:
...
chase done - hold BTN 29
button: 1 pressed
```

The page shows 8 live LED dots and a hold-button next to the terminal;
the chase is paced with `requestAnimationFrame` (slices run for ~16 ms
per frame), so the LEDs visibly blink instead of finishing inside one
synchronous run.

## Framebuffer (display via the VideoCore)

The mailbox property channel also serves as the display: the `fb`
program sends `SET_PHYSICAL_W/H`, `SET_VIRTUAL_W/H`, `SET_DEPTH` and
`SET_PIXEL_ORDER` tags, then `ALLOCATE_BUFFER` — the host carves
`0x200000` out of guest RAM (160x120x32, RGB byte order) and answers
`GET_PITCH` with `640`. The guest then writes pixels straight into the
framebuffer (little-endian `R | G<<8 | B<<16`):

```
> fb
fb: 160x120 pitch 640 @ 0x200000
pattern drawn
```

After a deterministic test pattern (red screen, blue border, yellow
ball) the guest runs a bouncing-ball animation paced by the system
timer. `fbRun()` advances slices on `requestAnimationFrame` (~16 ms per
frame, the guest never parks) and blits the framebuffer to a
`<canvas>` (scaled 3x, `image-rendering: pixelated`) after every
batch — a live display until Reboot.

## Interrupt controller (0x3F00B200)

The `irq` program demos host-assisted IRQ delivery. The BCM2837 legacy
interrupt controller window (0x3F00B200, real register layout) is
mapped read/write: the host refreshes PENDING1 (0x204) from device
state each slice and latches ENABLE_IRQS1 (0x210) when the guest arms
interrupts. The guest installs its own VBAR (vector table at
0x100280) and the host watches it: on a new delivery the next slice
starts at the vector instead of the guest's PC.

The guest never sees a real exception — no `eret` in this unicorn
build, and host writes to ELR_EL1 don't stick — so a delivery is:

1. host saves the interrupted PC (`irqElr`) and runs the next slice
   from `VBAR+0x280`;
2. the guest stub (`bl irq_handler_rust; movz/movk; str w0,[x1]; b .`)
   finishes the handler and writes a magic 1 to IC_IRQ_RET
   (0x3F00B22C, a host-only extension register);
3. the host sees the write at the next slice boundary, clears it and
   resumes the guest at `irqElr`.

IRQ 29 (system timer C1 match at 0x3F003014) drives a 1 s heartbeat;
IRQ 31 (UART RX slot non-empty) fires when a key arrives — the guest
handler prints `[irq key: '...']` and consumes the slot. Only one IRQ
can be in flight (nested delivery is gated on the handler's return):
in the same slice a return and a fresh pending bit can both appear —
the new IRQ is not vectored until the guest actually resumes at
`irqElr`, so the vector is never dropped. In the browser the guest
spins with IRQs unmasked, so `irqRun()` advances slices on rAF; keys
write the RX slot and the IRQ is delivered at the next slice boundary.

```
> irq
irq: BCM2835 interrupt controller @ 0x3F00B200
irq: timer C1 + UART RX armed, IRQ enabled
[irq #1 t+1s]
[irq key: 'H']
[irq #2 t+1s]
```

## MMU (0x3F00D000, host-assisted virtual memory)

This unicorn build cannot run a guest with the MMU on: writing
SCTLR_EL1 with bit 0 (M) set raises a CPU exception and MAIR_EL1
reads/writes are not implemented (both verified deterministically with
page-aligned Uint8Array buffers — plain JS arrays are silently
corrupted by `mem_write`). The `mmu` program demos host-assisted
translation instead: the guest still does the real work — it builds a
classic 4-level page table in RAM and enables the MMU by writing
`rootPa | 1` to the MMU_CTL window — and the host walks those tables
(packages/pi3-emu/src/mmu.js):

```
VA 0x00000000 - 0x3FFFFFFF  1G block  -> PA 0x00000000 (identity)
VA 0x80000000 - 0x801FFFFF  2M block  -> PA 0x00300000 (alias)
```

At enable, the host maps every non-identity block at its VA with a
shadow copy of the PA contents and installs a `HOOK_MEM_WRITE` mirror
that keeps the shadow and the PA coherent in both directions; identity
blocks need no shadow. Writes to unmapped VAs fault naturally
(`UC_ERR_READ_UNMAPPED`), so the host simply ignores the `emu_start`
error and resumes from the faulting PC — no retry logic needed.

The guest polls the reflected MMU_CTL status until the host has
enabled translation (an MMIO handshake like `getc`), then stores/
loads data through the alias, copies a 5-word function to PA 0x200200
and calls it at VA 0x80000200 (executing from the shadow copy), and
verifies every result. Like the clock, the mmu guest has silent phases
(building tables, waiting for enable) that would trip the run-until-
idle heuristic, so it finishes by writing a magic 1 to MMU_DONE
(0x3F00D004, host-only extension, same protocol as TMR_DONE) and
`runUntilMmuDone()` stops when it sees it.

```
> mmu
mmu: host-assisted MMU @ 0x3F00D000
mmu: tables at 0x280000, enabling...
mmu: enabled
mmu: alias write -> PA read OK
mmu: PA write -> alias read OK
mmu: shadow-code call OK
mmu: all checks passed
mmu: parked
```

## DMA (0x3F007000, host-arbitrated controller)

The `dma` program demos the BCM2835 DMA controller with the host
performing the transfers (the guest still does the real work: it writes
control blocks, programs the channel and arms the IRQ). Channel 0 has
the real register layout — CS at +0x00 with ACTIVE/END/INT bits,
CONBLK_AD at +0x04 — plus the real DMA_ENABLE register at 0x3F00E050.
The guest builds a 3-CB chain in RAM and starts it by writing
CS.ACTIVE; the host walks the chain between slices (packages/pi3-emu/src/dma.js), copies
or fills the buffers, latches CS.END and raises CS.INT — the INTEN bit
(31, a documented host extension) on the final CB drives the IC's DMA0
line (bit 16), and the M11 delivery path vectors the guest:

```
CB0 0x284000: copy 64 bytes  0x285000 -> 0x286000 (pattern 0x5a+i)
CB1 0x284020: copy 32 bytes  0x286000 -> 0x287000 (relay)
CB2 0x284040: fill  16 bytes 0x288000 with the byte at 0x284080
             (SRC_IGNORE, final CB sets INTEN -> completion IRQ)
```

Because the host re-asserts the DMA0 line until the guest clears CS.INT,
the guest's own code must stay interrupt-safe: `poll_end` and a small
`delay_spin` keep their state in callee-saved registers (the delivery
clobbers x0-x18), the vector glue preserves x30 (the `bl` to the Rust
handler would otherwise make the guest's next `ret` jump into the glue),
and the host masks the DMA0 pending bit once INT is cleared so a stale
window can't re-deliver after the guest has acknowledged. The guest
then verifies all three destinations and parks via the DMA_DONE
protocol (0x3F00E054, like TMR_DONE/MMU_DONE).

```
> dma
dma: BCM2835 DMA controller @ 0x3F007000
dma: channel 0 enabled, IRQ 16 armed, chain at 0x284000
[dma irq] completed
dma: chain done (END set)
dma: full copy OK (64 bytes)
dma: relay copy OK (32 bytes)
dma: fill OK (SRC_IGNORE, 16 bytes)
dma: all checks passed
dma: parked
```

## PWM audio (0x3F20C000, host-arbitrated controller)

The `pwm` program makes the emulator audible: the guest drives the
BCM2835 PWM controller in FIFO mode and the browser plays the samples
through WebAudio. The guest enables channel 1 (PWEN1) with USEF1 (FIFO
mode) + MSEN1 (M/S enabled), clears the FIFO on the CLRF1 edge, then
pushes square-wave samples for "Twinkle Twinkle Little Star" — one
fixed-point phase accumulator per note, all integer math — paced by the
FULL1/EMPT1 handshake the host refreshes in STA (the FIFO is a real
device: it fills, the guest waits, the host drains it between slices).

The controller's write-mask model (packages/pi3-emu/src/pwm.js): CTL level bits are
latched from guest writes and reflected back (write-mask semantics,
like the other windows), STA.FULL1/EMPT1 are derived from the FIFO
depth, and FIFO/DAT1 writes are captured with a range-limited
`HOOK_MEM_WRITE` — unicorn callbacks carry the written value, so two
identical samples in a row can't be missed the way a window diff would.
Each word's low 16 bits are a signed sample (the documented convention
for this model); the host drains 64 samples per slice into a ring (the
depth 256 absorbs one 512-insn slice's burst, since the guest can only
observe FULL1 at slice boundaries — the browser runs the pwm guest on
pinned 512-insn slices for exactly this reason; the 4096 default overruns
the FIFO and drops ~86% of samples) and the browser plays them through an
AudioWorklet (`public/audio-pwm.js`, ScriptProcessor fallback) at the
context rate. The guest finishes with the usual
explicit-done protocol (PWM_DONE at +0x54, like TMR_DONE/MMU_DONE).

```
> pwm
pwm: BCM2835 PWM controller @ 0x3F20C000
pwm: FIFO mode enabled (USEF1|MSEN1), FIFO cleared
pwm: note 262 Hz
pwm: note 262 Hz
pwm: note 392 Hz
pwm: note 392 Hz
pwm: note 440 Hz
pwm: note 440 Hz
pwm: note 392 Hz
pwm: note 349 Hz
pwm: note 349 Hz
pwm: note 330 Hz
pwm: note 330 Hz
pwm: note 294 Hz
pwm: note 294 Hz
pwm: note 262 Hz
pwm: all notes played (84672 samples)
pwm: parked
```

## I2C (0x3F804000, host-arbitrated sensor)

The `i2c` program reads a host-played sensor: the BCM2835 BSC master at
0x3F804000, pure window model like the DMA/IC (packages/pi3-emu/src/i2c.js) — when the
guest raises C.ST the host snapshots the FIFO window (DLEN bytes), runs
the slave, and for reads loads the response back into the FIFO window.
The slave is a classic sensor sequence: write the register address, read
the data. Registers: 0x00 WHO_AM_I = 0x68, 0x10 TEMP = 26 C (2 bytes),
0x20 COUNTER increments per read (1, 2, 3). The guest's three read
pairs verify all three; the stale-window race (a poll started in the
same slice as its own write can read the previous transfer's S.DONE)
is handled by a pre-wait loop like the SPI/SD guests. I2C_DONE at
+0x54 (explicit-done protocol).

```
> i2c
i2c: BCM2835 BSC master @ 0x3F804000
i2c: WHO_AM_I = 0x68
i2c: temp = 26 C
i2c: counter = 3 (reads 1, 2, 3)
i2c: all checks passed
i2c: parked
```

## SPI (0x3F204000, host-arbitrated flash slave)

The `spi` program drives the BCM2835 SPI0 master (packages/pi3-emu/src/spi.js) with the
host playing an SPI slave: a flash chip answering the JEDEC ID command
(0x9F) with 0xEF 0x40 0x18. The guest runs a real transaction: select
CS0, push the command bytes into the FIFO, raise TA, poll CS.DONE, read
the response, CLEAR the FIFOs — twice, and requires the two responses
to be identical (proves the CLEAR resets the session). The FIFO and CS
registers are write-hooked: a window diff only sees the last write of a
slice, so a CLEAR followed by TA in one slice would be invisible, and
identical FIFO pushes can't be told apart. (Also found: this unicorn
build's hook range end is inclusive, so the CS hook would fire for the
adjacent FIFO — the hooks guard by address.) SPI_DONE at +0x54.

```
> spi
spi: SPI0 master @ 0x3F204000
spi: JEDEC ID = 0xEF 0x40 0x18 (Winbond W25Q128)
spi: both transactions identical (CLEAR resets OK)
spi: all checks passed
spi: parked
```

## Mini UART (0x3F215000, second console)

The `uart1` program adds a second console: the BCM2835 AUX mini UART at
0x3F215000, configured like a real driver (AUX_ENABLES, 8N1 LCR, TX
enable, baud) and written through MU_IO with LSR bit 5 TX-empty pacing.
Its chars reach the same terminal tagged `[u1] ` once per line. MU_IO is
write-hooked so UART1 chars interleave with the primary UART's chars in
the exact order the guest wrote them (a slice diff would reorder chars
written in the same slice — the first symptom was a UART0 `\n` landing
after the first UART1 `u`); the primary UART got the same hook, and the
diff pump now only clears the slots (the hookless SMP cores still get
pushed by the pump). Output-only: input stays on UART0. The guest parks
on getc, so it runs under the run-until-idle heuristic.

```
> uart1
uart1: mini UART (AUX) @ 0x3F215000
uart1: UART0 console is active
uart1: starting UART1 diagnostics
[u1] uart1: hello from the mini UART
[u1] uart1: LSR TX-empty pacing works
[u1] uart1: diag line 3/3
uart1: UART1 diagnostics complete
uart1: parked
```

## SD card (0x3F300000, host-arbitrated SDHCI + FAT12)

The `sd` program boots from a microSD card: the BCM2835 SDHCI (EMMC)
controller at 0x3F300000, backed by a host-played 5-sector FAT12 disk
image holding one file, HELLO.TXT ("hello from the SD card"). The guest
runs the real init sequence (CMD0/CMD8/ACMD41/CMD2/CMD3/CMD7) with
write-1-to-clear CMD_COMPLETE polling, then CMD17 single-block reads,
parses the boot sector and root directory, finds HELLO.TXT and prints
it. CMD is write-hooked (the same CMD value recurs, so a window diff
could not detect repeats); the block is exposed at +0x100 (the real
controller pops the data FIFO at +0x20 on every read — a plain window
can't pop, so the guest walks the buffer addresses; the naive first
version exposed the block at +0x20 and collided with INTERRUPT at
+0x30). SD_DONE at +0x54.

```
> sd
sd: SDHCI (EMMC) @ 0x3F300000, FAT12 card
sd: CMD8 echo OK (v2, 3.3V)
sd: ACMD41 ready (high capacity)
sd: RCA = 0x1234
sd: card selected (R1 ready)
sd: FAT12 boot sector OK (512B, 2 FATs)
sd: HELLO.TXT found in root directory
sd: file HELLO.TXT: sd: "hello from the SD card"
sd: payload matches
sd: all checks passed
sd: parked
```

## UART0 — the PL011 (0x3F201000, real BCM2837 layout)

The main console is now the real PL011: the guest configures IBRD/FBRD/
LCRH/CR like a real driver, polls FR for TX/RX flow control, reads and
writes DR, and RXINTR (IMSC bit 4) drives the interrupt controller's
IRQ 57 line (bank 1, bit 25). This replaces the original console "slots"
window that the runtime used to know about. TX: a DR write is captured
by a HOOK_MEM_WRITE and emitted at write time (gated on CR.UARTEN read
live from the window), so console chars keep the guest's exact write
order. RX: the host pushes key bytes into a small FIFO and pre-loads
the head byte into the DR cell before every slice; delivery is split
across the FR and DR read hooks — this unicorn build runs a read hook
*before* the CPU latches the read, so a hook may never rewrite the
register being read (the FR hook only re-mirrors the DR cell with the
current FIFO head; the DR hook pops the FIFO but leaves the cell alone).
The `uart0` program verifies the whole path: config latched, FR TX-ready,
RXINTR armed, a typed key fires `RXINTR` (MIS 0x10) through the IC and
is echoed via a DR read.

```
> uart0
uart0: BCM2837 PL011 @ 0x3F201000
uart0: IBRD 1 FBRD 28 (115200 @ 3 MHz), LCRH 0x70, CR 0x301
uart0: FR shows TXFE set, TXFF clear — TX ready
uart0: RXINTR armed (IMSC bit 4) -> IRQ 57 — type a key
uart0: RXINTR fired (MIS 0x10)
uart0: [rx 'x']
```

## Programs

| Program | What it does |
|---------|--------------|
| `shell` | prompt `> `, case-insensitive commands: `hi` → `HELLO`, `rpi` → `Raspberry Pi 3`, `help`, `ver` → `pi3-emu v1.0`, `time` → live timer, `mbox` → VideoCore property query, unknown/empty → `?`/prompt |
| `sum`   | enter: prints `sum(1..10) = 55` (u64 division in guest) |
| `fib`   | enter: prints fibonacci `0..12` (13 terms) |
| `smp`   | auto-runs: 4 cores launch through the mailbox, sum quarters of 1..100, mailbox tally, joined counter (Reboot to re-run) |
| `clock` | auto-runs: real 1 s timer sleep, C1 compare + M1 match, W1C-style clear (Reboot to re-run) |
| `gpio`  | auto-runs: LED knight-rider chase on pins 21..28, then polls BTN 29 (LED panel + button in the page) |
| `fb`    | auto-runs: allocates a 160x120x32 framebuffer via mailbox, pattern + bouncing-ball animation (live canvas in the page) |
| `irq`   | auto-runs: arms the legacy interrupt controller, timer C1 heartbeat every 1 s + a UART RX IRQ per key (type to see `[irq key: '...']`) |
| `mmu`   | auto-runs: builds 4-level page tables in RAM, host walks them on MMU_CTL (0x3F00D000), alias VA 0x80000000→PA 0x200000, shadow-code call (Reboot to re-run) |
| `dma`   | auto-runs: 3-CB DMA chain (copy/relay/fill) performed by the host between slices, CS.END + CS.INT latched, completion IRQ 16 handled, destinations verified (Reboot to re-run) |
| `pwm`   | auto-runs: FIFO-mode PWM — the guest generates a square-wave "Twinkle" melody paced by the FULL1/EMPT1 handshake; the host drains the FIFO and plays it through WebAudio (Reboot to re-run) |
| `i2c`   | auto-runs: reads a host-played sensor over BSC: WHO_AM_I, TEMP, and a COUNTER that increments per read (Reboot to re-run) |
| `spi`   | auto-runs: two identical SPI0 transactions against a flash slave; JEDEC ID 0xEF 0x40 0x18, CLEAR-reset proven by r1 == r2 (Reboot to re-run) |
| `uart1` | auto-runs: second console on the AUX mini UART, output tagged `[u1] ` (Reboot to re-run) |
| `sd`    | auto-runs: SDHCI init sequence + FAT12 card read; parses boot sector/root dir, prints HELLO.TXT (Reboot to re-run) |
| `uart0` | auto-runs: real PL011 console — verifies the baud-rate config, FR flow control, RXINTR → IRQ 57 and RX echo (type a key to see `[rx 'x']`, Reboot to re-run) |

Backspace (`⌫`) sends 0x7F; the guest unwrites its line buffer and the
host trims the display. The terminal auto-focuses on boot; an on-screen
keyboard is available for mouse/touch; a live panel shows PC, SP, MIPS,
steps, instructions and timings.

## Run

```sh
npm install
npm run dev        # vite dev server -> http://localhost:5173
```

A faulting guest no longer dies silently: `uc_emu_start` failures are
decoded to PC/SP/faulting instruction/likely cause (`guest fault: ...` in
the terminal and status line; `emu.lastFault` / `window.__lastFault`).
Persistent faults halt the animation loops instead of spinning forever.

## Linux tab (real arm64 Linux in the browser)

Select **linux** from the program dropdown and press Run. This boots a real
arm64 Linux kernel (Raspberry Pi OS kernel 6.1, `raspi3ap` machine) under
qemu-wasm inside an iframe. The root filesystem is a gzipped-cpio **initramfs**
(busybox + glibc + headers + a static `tcc`), so the shell is a full
programmable Linux environment, not a toy.

Requirements: the page must be **cross-origin isolated** (the repo ships a
site-root COI service worker) so the pthread/MTTCG qemu worker can start.

- **Login**: user `root`, password `raspberry` (auto-filled). If getty isn't
  active you'll see "Please press Enter to activate this console." — just
  press Enter. Hostname is `pi3-emu`; a MOTD banner prints at boot.
- **Command box**: type a command in the toolbar `#cmd` field and press Run
  (or Enter).
- **Script runner**: click **Script** to open a multi-line editor. **Paste**
  streams the text into the console; **Save to file** writes it to
  `/root/<name>` via a quoted heredoc (safe for `$`/backticks), ready to
  `tcc -o prog prog.c && ./prog`.
- **File upload**: **Upload** reads a local file, base64-encodes it, and drops
  it into `/mnt/incoming/<name>` through busybox.
- **GPIO**: the toolbar pins **17/18/21/22** drive real emulated GPIO via sysfs
  over the serial console. The **Bridge** pins **23/24/25/26/27** are a true
  device-level bridge (`pi3-ctl`): the browser sets a GPIO *input* the guest
  reads via `GPLEV`, and guest GPIO *outputs* are forwarded back to the
  browser (readout shows `guest→browser: G<line>=<v>`). Run `bridge-demo &`
  in the guest, then click **Echo Test** to pulse pin 23 and watch pin 21 echo
  back. The `pi3-ctl: ready` badge confirms the running engine supports the
  device (the stock prebuilt engine shows `n/a`).
- **Save/Load Disk**: snapshots the initramfs image to a file + IndexedDB
  (N3). The running FS is tmpfs, so Save captures the loaded image, not live
  session edits — treat it as a disk-image swap, then Reboot.
- **Speed**: boot uses `quiet`/`loglevel=1`, `nokaslr`, `mitigations=off`,
  a comprehensive `initcall_blacklist`, and `lpj=` to skip `calibrate_delay`.
  The kernel is gzip-compressed inside `.data` (22 MB → 8 MB) for faster page
  load. 4 vCPUs under MTTCG.

Rebuild from source with `scripts/build-linux.sh` (podman), or rely on the
committed engine + `.data` under `public/linux/`.

## SharedArrayBuffer on/off (`public/sab-toggle.js`)

The pthread/MTTCG engine is ~2–4× faster than single-thread TCG (4 vCPUs in
parallel, emulation off the main thread), but it needs `SharedArrayBuffer`:
a secure context + cross-origin isolation (COOP/COEP headers or the bundled
`coi-serviceworker.js`). Platforms without it (iOS Safari, `file://`, VPNs
stripping the headers) can't run that build at all — `out.js` throws `bad
memory` instead of booting slowly.

The **threads** dropdown next to the boot config controls this:

| Setting | Behavior |
|---------|----------|
| `auto` (default) | MTTCG when shared memory is usable, else the single-thread engine. Safe for shared links — never a black screen. |
| `on` | Force multi-thread; fails loudly with the reason where isolation is missing. |
| `off` | Force single-thread; needs the ST build (`scripts/build-linux.sh --threads=st` → `public/linux-st/`), else a panel tells you how to build it. |

The boot overlay shows the live mode (`MTTCG-4` vs `single` badge), phased
progress (`download → engine → kernel → userspace → shell` with a `T+` clock,
mirrored to the parent status line), and a fallback panel with one-click
retries instead of a stuck spinner. The pick persists across sessions
(`localStorage`) and is deep-linkable (`?threads=off`, also `#threads=`).

Benchmark it yourself (needs a browser + the dev server; ~1–2 min per run):

```sh
node test/linux-boot-bench.mjs             # auto  -> MTTCG numbers (SAB on)
node test/linux-boot-bench.mjs threads=off # single-thread numbers (needs linux-st/)
node test/linux-tb-matrix.mjs 128,256,500  # tb-size sweep (?tb=, default 500)
```

Swept `tb-size` 128/256/500 on the MT engine: 38 s / 40 s / 40 s to shell —
no meaningful delta (host-load variance dominates), so the default stays
500 for translation-cache headroom. The knob remains (`?tb=`, `#tb=`,
`window.__linuxTb`) for weak devices where a smaller cache may help.

Measured here (headless Chrome, dev server, warm cache):

| Engine | Time to `~ #` shell | Status |
|--------|--------------------|--------|
| MTTCG pthread (`threads=auto`, SAB on) | **~40–70 s** (e.g. `download T+0s, engine T+0s, kernel T+38s, userspace T+38s, shell T+39s`, zero page errors) | works |
| No-proxy rebuild + `thread=single` | runs ~5 min silent, then dies on uncaught `Infinity` (see below) | blocked |
| No-proxy rebuild + `thread=multi` | never boots — 4 workers × private 2.3 GB heaps swap the machine (CDP timeouts) | blocked |

The true A/B was attempted end-to-end (`scripts/build-linux.sh --threads=st`
builds, links 1895/1895, and packages a real `public/linux-st/`, fixing three
latent bugs on the way: a hallucinated `sysbus_init_child_obj` in the
PWM/SPI/I2C bridge devices, a non-idempotent N4 patch script that triple-
applied on rebuilds, and a missing `cpio` that silently produced a 20-byte
rootfs). But the ST engine cannot execute, for two architectural reasons in
ktock's TCG→Wasm backend — both verified against source and crash logs:

1. **The JIT backend is MTTCG-only.** `init_wasm32()` (which installs the
   per-thread `Module.__wasm32_tb` every compiled TB needs) is called only
   from `mttcg_cpu_thread_fn` (`accel/tcg/tcg-accel-ops-mttcg.c`). A new
   `apply-st-patches.py` mirrors that init onto `rr_cpu_thread_fn`, which
   gets past the immediate `tb_ptr_ptr` crash — the engine then executes
   silently for ~5 min before dying on an uncaught `Infinity`, i.e. an
   escaped setjmp/longjmp (`__emscripten_throw_longjmp`; QEMU uses
   siglongjmp for CPU exception exits).
2. **Workers without SAB get private heaps.** Even RR mode spawns a host
   thread for its vCPUs, and the emscripten pool pre-spawns workers; with a
   non-shared 2.3 GB heap each, guest RAM and jmpbufs are incoherent across
   threads by construction (hence the escaped longjmp, and the 9 GB+
   swap-death under `thread=multi`).

So a no-SAB boot needs upstream work (RR-path backend init + main-thread-only
execution), not just a build flag. Until then `threads=off`/`auto`-without-SAB
shows the build panel instead of a doomed boot — the harness only routes to
`linux-st/` when it finds a `.bootable` sentinel there (proof of a verified
shell boot; `build-linux.sh` deliberately does not create it).

### Reusing this in another project

`sab-toggle.js` is dependency-free with no build step — copy the one file:

```html
<script src="./sab-toggle.js"></script>
<select id="threads">
  <option value="auto" selected>threads: auto</option>
  <option value="on">threads: on</option>
  <option value="off">threads: off</option>
</select>
<script>
  SabToggle.bindSelect("#threads"); // init from ?threads=/storage + persist
  const mode = SabToggle.resolve(); // { requested, effective: multi|single,
                                    //   sab, reason } + sab:mode event
  if (mode.effective === "multi") start pthread build (needs isolation);
  else start single-thread build (runs anywhere);
</script>
```

API: `detect()` (never-throws capability probe) · `getPreference()` /
`setPreference()` (explicit › `?threads=` › hash › `localStorage` › `auto`) ·
`decide(requested)` (pure decision for hosts with their own sources, e.g. a
parent window) · `resolve()` · `ensureIsolation(swUrl)` (registers the COI
worker only when threads could be on — skips the reload loop otherwise) ·
`probeFile()` / `pickVariant({mode, isSt, stEntry, stPage})` (redirect to the
ST build when present, else a `{missing}` signal for your fallback UI) ·
`bindSelect()` · `describe()` (badge strings). Regression test:
`node test/linux-threads-toggle.mjs` (17 checks: library on both pages,
routing, persistence, fallback, zero page errors).

## npm packages (`packages/`)

The engine ships as installable packages (monorepo, `npm workspaces`):

- **`pi3-emu`** — headless Pi 3 emulator core: AArch64 CPU (unicorn.js
  vendored, no build step) + all device models + ELF loader + a DOM-free
  `Pi3Emulator` scheduler (run slices, console, GPIO LEDs/button, I2C/SPI
  browser bridges). rp2040js-style: bring your own bare-metal ELF.
  `examples/i2c-temp-sensor/` is a reference Wokwi-style part.
  ```sh
  npm test --workspace pi3-emu   # headless shell + i2c smoke
  ```
- **`sab-toggle`** — the SharedArrayBuffer on/off switch as a dependency-free
  single file (see above).
  ```sh
  npm test --workspace sab-toggle
  ```

Publish (maintainer, needs `npm login` — both names are free):

```sh
npm publish --workspace sab-toggle
npm publish --workspace pi3-emu
```

## MicroPython (bare metal, `ports/bcm2837/`)

The MicroPython VM cross-compiled to a bare-metal AArch64 guest: boots to a
`>>>` REPL over the PL011 in milliseconds, no OS, no Linux. Integer-only
Python (no FPU bring-up), 256 KB GC heap, frozen `boot` demo module.

```sh
export PATH="$HOME/toolchains/arm-gnu-toolchain-13.2.Rel1-x86_64-aarch64-none-elf/bin:$PATH"
make -C ports/bcm2837          # needs ports/micropython submodule + mpy-cross
node test/upython-repl.mjs     # banner, arith, variables, frozen import
```

Pico compatibility note: plain `machine.*` Python (Pin/I2C/SPI/UART) will
carry over once the `machine` module lands — same API shape as RP2040 code.
`machine.Pin` already works (`Pin(21, Pin.OUT)` drives the LED panel;
`test/upython-machine.mjs` checks live registers, incl. async `Pin.irq()`
on the button), as do `machine.I2C` (sensor reads vs the built-in slave),
`machine.SPI` (flash JEDEC ID; `test/upython-i2cspi.mjs`), `machine.UART`
(PL011 + mini-UART TX; `test/upython-uart.mjs`) and FAT12 card reads
(`sdcard.ls()` / `read("HELLO.TXT")`; `test/upython-sd.mjs`). Floats work
natively (`math.sqrt(2)` verified). Frozen `boot.py` auto-runs at startup
(mounts the file list into the banner). Pico-only hardware
(`rp2.PIO`, ADC) has no BCM2837 equivalent and won't
port. See `ports/bcm2837/README.md` (build, lessons, next steps).

## Tests (no browser needed — same wasm driven from node)

```sh
npm run smoke                    # ELF program boot + all sessions, exact match
node test/stats-probe.mjs        # PC/SP/MIPS after one slice of shell.elf
node test/smp-probe.mjs          # 4-core SMP run: launch, mailbox, counter, park
node test/clock-probe.mjs        # system timer: 1 s sleep, compare/match, clear
node test/mbox-probe.mjs         # VideoCore mailbox: full property query response
node test/gpio-probe.mjs         # GPIO: LED chase toggles + button press edges
node test/fb-probe.mjs           # framebuffer: mailbox allocation, pattern pixels, ball moves
node test/irq-probe.mjs          # interrupts: timer C1 IRQ 29 + UART RX IRQ 31 delivered, both handlers run
node test/branch-probe.mjs       # condition/branch encoding probes (15)
node test/csel-probe.mjs         # csel probe (8)
node test/mmu-probe.mjs          # MMU: host-assisted translation, alias + shadow-code checks
node test/dma-probe.mjs          # DMA: host-performed 3-CB chain, END/INT latch, IRQ 16 delivered, dst verified
node test/pwm-probe.mjs          # PWM: FIFO-mode config, FULL1/EMPT1 handshake, exact 84672-sample stream
node test/i2c-probe.mjs          # I2C: sensor WHO_AM_I/TEMP/COUNTER reads, slave register select
node test/spi-probe.mjs          # SPI: JEDEC ID transaction, CLEAR resets, r1 == r2
node test/uart1-probe.mjs        # UART1: mini UART config, [u1]-tagged stream, TX-empty pacing
node test/sd-probe.mjs           # SD: init sequence, FAT12 boot/root parse, HELLO.TXT payload
node test/uart0-probe.mjs        # UART0: PL011 config latched, FR TX-ready, RXINTR via IC, RX echo
node test/linux-threads-toggle.mjs # SAB toggle: lib on both pages, routing, persistence, fallback, no errors (17)
node test/linux-boot-bench.mjs     # Linux boot benchmark: phase T+ times + time-to-shell as JSON
```

## Rebuilding the CPU core (`src/patches/`)

`public/unicorn.js` is a patched + rebuilt `AlexAltea/unicorn.js @ 8028ec43`
(single-arch aarch64): real IRQ injection (`uc_arm64_set_irq`), ARM generic
timer (`uc_arm64_timer_tick`, CNTFRQ 19.2 MHz), host debug reads
(`uc_arm64_debug`), and AArch64 fixes for bare-metal reset
(`arm_el_is_aa64`, `arm_cpu_do_interrupt`). The patch files under
`src/patches/` (with apply order + build recipe in `src/patches/README.md`)
reconstruct that set from a fresh clone — verified by rebuilding with
emsdk 6.0.6 and running the full probe battery green (lirq 14/14, mva
functional; only the by-design walk-diagnostic assertions differ).

## Build

```sh
npm run build    # build.sh (cargo board + guest programs) + vite build
```

## Layout

```
programs/             Rust workspace: runtime lib + shell/sum/fib/smp guests
  runtime/src/lib.rs  putc/puts/putu/getc + panic handler (UART I/O)
  linker.ld           entry at 0x100000, KEEP _start
  _start in each bin  naked asm: sets SP, then b rust_main (host reg
                      writes are no-ops in this unicorn build)
  smp/                4-core demo: per-core _start entries (distinct SPs),
                      mailbox protocol, spinlocks, park bits
  mmu/                virtual memory demo: builds 4-level page tables,
                      enables via MMU_CTL, tests the alias + shadow code
  dma/                DMA demo: 3-CB chain, ACTIVE start, IRQ 16 handler
  pwm/                PWM audio demo: FIFO-mode square-wave melody
  i2c/                I2C demo: BSC master, host-played sensor reads
  spi/                SPI demo: SPI0 master, flash slave JEDEC ID
  uart1/              mini UART demo: second console tagged [u1]
  sd/                 SD demo: SDHCI init + FAT12 card, prints HELLO.TXT
  uart0/              PL011 demo: baud config, FR flow control, RXINTR -> IRQ 57, RX echo
packages/pi3-emu/packages/pi3-emu/src/elf.js   ELF64 loader (PT_LOAD + bss zeroing)
packages/pi3-emu/packages/pi3-emu/src/mmu.js   host-assisted MMU: table walk, shadow mapping, mirror
packages/pi3-emu/packages/pi3-emu/src/dma.js   host-arbitrated DMA: CB chain walk + transfer engine
packages/pi3-emu/packages/pi3-emu/src/pwm.js   host-arbitrated PWM: FIFO model, drain ring, write hook
packages/pi3-emu/packages/pi3-emu/src/i2c.js   host-arbitrated I2C: BSC window, sensor slave
packages/pi3-emu/packages/pi3-emu/src/spi.js   host-arbitrated SPI: SPI0 window, flash slave
packages/pi3-emu/packages/pi3-emu/src/uart1.js mini UART model: write hook emits chars at write time
packages/pi3-emu/packages/pi3-emu/src/uart0.js PL011 model: DR/FR/RIS/MIS windows, RX FIFO, RXINTR -> IRQ 57
packages/pi3-emu/packages/pi3-emu/src/sdhci.js host-arbitrated SDHCI: block buffer, FAT12 image
src/main.js           browser host loop (device sync + scheduler + DOM);
                      engine modules live in packages/pi3-emu/src/
packages/pi3-emu/     npm package: headless core (src/index.js facade +
                      all device modules), vendored unicorn.js, demo
                      firmware, i2c-temp-sensor example
packages/sab-toggle/  npm package: sab-toggle.js + node smoke test
board/src/lib.rs      board model (UART console FIFO only)
test/smoke.mjs        guest-driven end-to-end test (node)
public/programs/*.elf built guest programs (committed)
public/pi_board.wasm  built board (committed)
public/unicorn.js     unicorn.js all-arch build (committed)
public/sab-toggle.js  reusable SharedArrayBuffer on/off (drop into any project)
dist/                 production bundle
```

## History

- M1 — unicorn.js AArch64 core + Rust wasm board, ARM32-era spike
- M2 — interactive UART console, host-scheduled guest keyboard echo
- M3 — command shell, host-dispatched, guest-printed responses
- M4 — real guest kernel: RX poll loop, echo, line buffer, dispatch,
  responses and prompt all in AArch64 guest code
- M5 — ELF loader: guest programs are cross-compiled Rust ELFs (shell,
  sum, fib) loaded into guest RAM, host runs until idle, program
  selector in the UI
- M6 — SMP: four AArch64 cores (per-core unicorn instances, partitioned
  RAM), host-arbitrated mailbox MMIO window, primary launches secondaries,
  spinlocks + shared counter + per-core reports (smp program)
- M7 — system timer: real BCM2837 timer window, host-refreshed wall-clock
  counter, compare/match bits, real 1 s guest sleep (clock program),
  `time` command in the shell
- M8 — VideoCore mailbox: property-tags request/response (channel 8),
  host answers board identity/clock queries, multi-byte values serialized
  properly (byte truncation fixed), `.mbox` linker section moves the
  buffer out of the TCG env-hazard zone, `mbox` command + probe
- M9 — GPIO: real BCM2837 GPIO window, host-arbitrated GPSET/GPCLR/
  GPLEV (write-1 latches + refreshed input levels), pull-down button,
  LED knight-rider chase timed by the system timer, rAF-paced chase so
  the page's LED panel visibly blinks, `gpio` program + probe
- M10 — framebuffer: the mailbox now runs a display — SET physical/
  virtual W/H, depth, pixel order, ALLOCATE_BUFFER (host carves
  `0x200000` out of guest RAM) and GET_PITCH tags; the `fb` program
  draws a deterministic pattern then a bouncing-ball animation paced by
  the system timer; `fbRun()` advances slices on rAF and blits the
  framebuffer to a 3x pixelated canvas — a live display, `fb` program +
  probe
- M11 — interrupts: legacy BCM2837 interrupt controller window
  (0x3F00B200), host-refreshed PENDING1/latched ENABLE_IRQS1, guest
  VBAR + vector table; host-assisted delivery (slice starts at
  `VBAR+0x280`, stub signals IC_IRQ_RET, host resumes at the saved PC)
  since there is no `eret`; timer C1 heartbeat (IRQ 29) + UART RX key
  IRQ (IRQ 31), one-IRQ-in-flight gating that never drops a vector on
  the return+pend same-slice edge; `irq` program + probe
- M12 — MMU: unicorn cannot run a guest with SCTLR.M set (verified:
  the sysreg write raises an exception and MAIR_EL1 is unimplemented),
  so translation is host-assisted; the guest builds real 4-level page
  tables and enables via MMU_CTL (0x3F00D000); the host walks the
  tables, maps non-identity blocks with shadow copies + a two-way
  write mirror (HOOK_MEM_WRITE), unmapped VAs fault naturally; the
  guest handshakes on the reflected status and finishes with an
  MMU_DONE write (0x3F00D004, like TMR_DONE); alias VA 0x80000000→
  PA 0x200000 + shadow-code call; `mmu` program + probe
- M13 — DMA: BCM2835 DMA channel 0 window (0x3F007000, real CS/
  CONBLK_AD layout + the real DMA_ENABLE at 0x3F00E050); the host
  performs the chain between slices; the guest builds a 3-CB chain
  (copy/relay/fill), INTEN (host extension, bit 31) on the final CB
  drives the IC's DMA0 line, END/INT latched in CS and INT cleared by
  write-mask; interrupt-safety fixes: the vector glue preserves x30
  (the `bl` to the Rust handler must not redirect the guest's next
  `ret`), poll/delay loops keep their state in callee-saved registers,
  and the host masks the DMA0 pending bit once INT is cleared (no
  stale-window re-delivery); DMA_DONE (0x3F00E054) protocol; `dma`
  program + probe
- M14 — PWM audio: BCM2835 PWM window (0x3F20C000), FIFO-mode model —
  CTL level bits latched with write-mask semantics, STA.FULL1/EMPT1
  derived from the FIFO depth, CLRF1 edge clears, FIFO/DAT1 pushes
  captured by a range-limited HOOK_MEM_WRITE (a window diff could not
  tell two identical samples apart); the pwm guest generates a
  square-wave "Twinkle Twinkle Little Star" with fixed-point phase
  accumulators (integer-only), paced by the FULL1/EMPT1 handshake (the
  FIFO really fills and the guest waits — depth 256 absorbs one slice's
  burst because FULL1 is only observable at slice boundaries); the host
  drains 64 samples/slice into a ring (low 16 bits = signed sample) and
  the browser plays it through WebAudio (ScriptProcessor pull at
  44.1 kHz, created on the Run click gesture); PWM_DONE (0x3F20C054)
  protocol; `pwm` program + probe + E2E
- M15 — I2C: BCM2835 BSC master window (0x3F804000) with a host-played
  sensor slave — when the guest raises C.ST the host snapshots the FIFO
  window, runs the slave (write the register address, read the data),
  and loads the response back; WHO_AM_I = 0x68, TEMP = 26 C, COUNTER
  increments per read (1, 2, 3); the guest pre-waits before each read
  because a poll started in the same slice as its own write can see the
  previous transfer's S.DONE (stale-window race); I2C_DONE (0x3F804054)
  protocol; `i2c` program + probe + browser E2E
- M16 — SPI: BCM2835 SPI0 master window (0x3F204000) with the host
  playing a flash slave answering the JEDEC ID command (0x9F → 0xEF
  0x40 0x18); the guest runs a real transaction — select CS0, push the
  command into the FIFO, raise TA, poll CS.DONE, read, CLEAR — twice,
  and requires identical responses (proves CLEAR resets the session);
  FIFO/CS are write-hooked because a window diff only sees the last
  write of a slice and identical FIFO pushes can't be told apart;
  discovered the hook range end is inclusive (the CS hook fired for the
  adjacent FIFO — guarded by address); SPI_DONE (0x3F204054); `spi`
  program + probe + browser E2E
- M17 — Mini UART: second console on the BCM2835 AUX mini UART
  (0x3F215000, real AUX_ENABLES/LCR/baud config, LSR TX-empty pacing),
  tagged `[u1] ` once per line; MU_IO is write-hooked so UART1 chars
  interleave with UART0 chars in the guest's exact write order (a slice
  diff reorders chars written in the same slice — first symptom: a
  UART0 `\n` landing after the first UART1 `u`); the primary UART got
  the same write hook and the diff pump now only clears the slots (the
  hookless SMP cores still get pushed by the pump); `uart1` program +
  probe + browser E2E
- M18 — SD card: BCM2835 SDHCI (EMMC) window (0x3F300000) backed by a
  host-played 5-sector FAT12 disk image with HELLO.TXT; the guest runs
  the real init sequence (CMD0/CMD8/ACMD41/CMD2/CMD3/CMD7, write-1
  CMD_COMPLETE clears) then CMD17 single-block reads and parses the
  boot sector + root directory; CMD is write-hooked (the same CMD value
  recurs — a window diff could not detect repeats); the 512-byte block
  buffer sits at +0x100 because the real controller pops the data FIFO
  at +0x20 on every read — a plain window can't pop, and the first
  attempt at +0x20 collided with INTERRUPT at +0x30; FAT12 cluster low
  word read at dir entry +20; SD_DONE (0x3F300054); `sd` program +
  probe + browser E2E
- M19 — PL011 UART0: the main console is the real BCM2837 PL011
  (0x3F201000), replacing the console "slots" window — the guest
  configures IBRD/FBRD/LCRH/CR like a real driver, polls FR for TX/RX
  flow control, and RXINTR (IMSC bit 4) drives the interrupt
  controller's IRQ 57 line (bank 1, bit 25); TX is a DR write hook
  gated on CR.UARTEN, RX is a small FIFO whose head byte is pre-loaded
  into the DR cell each slice, delivered across the FR and DR read
  hooks — this unicorn build runs a read hook *before* the CPU latches
  the read, so a hook that rewrites the register being read hands the
  guest the post-hook value (first symptom: every key came back as
  0x00); the runtime lib and all programs moved to PL011 putc/getc;
  the irq guest arms IMSC and its vector glue now preserves the full
  register file (an IRQ can land mid-puts; the old glue saved only
  x29/x30); the probes resumed at a `lastPc` trace instead of the PC
  register — a boundary between `ldrb w15,[x0],#1` and its `str`
  re-executed the post-indexed load and skipped one byte per puts
  (first symptom: the irq banner lost its `:`); `uart0` program +
  probe + browser E2E
- M20 — the Linux boot project begins. Phase 1 rebuilt the unicorn.js
  fork (github.com/AlexAltea/unicorn.js @ 8028ec43, `python3 build.py
  --release`) with real exception injection: `uc_arm64_set_irq` asserts/
  de-asserts CPU_INTERRUPT_HARD, `uc_arm64_timer_tick` advances the ARM
  generic timer (guest TVAL → CVAL, ISTATUS + IRQ at CNTFRQ 19.2 MHz),
  `uc_arm64_debug` probes the IRQ lines/DAIF/PC; the delivery bug was
  `arm_cpu_do_interrupt` taking the AArch32 entry path (SCR_EL3.RW
  defaults 0) so PC never reached the vector — the A64 path is forced
  under TARGET_AARCH64; the `irqcore` guest verifies 13/13 (vector
  entry at VBAR+0x280, ELR_EL1/SPSR_EL1 saved, DAIF.I set, eret round
  trip, level semantics: a still-high line re-triggers after eret).
  Phase 2a: the BCM2836 local interrupt block (0x40000000) — CONTROL/
  PRESCALER/GPU+FIQ routing/per-core CORE_* registers with the real
  source layout (0 CNTPS, 1 CNTPNS, 2 CNTHP, 3 CNTV, 4-7 mailbox, 8 GPU,
  9 PMU, 10 AXI, 11 local timer); arch-timer bits are *reported* in the
  source register but never drive the host line (the gt path asserts/
  de-asserts CPU_INTERRUPT_HARD internally in real time — a host-side
  slice-boundary line would re-trigger after eret); the host line
  tracks GPU/PMU/AXI/local-timer/mailbox, delivered through
  `uc_arm64_set_irq` to a real vector; the `lirq` guest delivers
  CNTPNS (gt path) and then a system-timer compare (IRQ 29 → legacy IC
  → GPU line → local block bit 8 → real vector) whose `str wzr` TMR_CS
  write is a real-time hook that de-asserts the line, so no re-entry;
  the browser ticks the arch timer at the real 19.2 MHz rate during
   lirq runs; `lirq` program + probe (14/14) + browser E2E, full
   19-probe regression green
- M21 — the REAL MMU runs in the rebuilt core. The `mva` guest enables
  SCTLR_EL1.M/C/I with genuine 4K-granule LPAE stage-1 tables (T0SZ=25,
  TTBR0_EL1 at 0x280000, MAIR attr0=0xFF), keeps executing through the
  identity-mapped code path, stores via a 2M-block alias
  (L1B[0]=0x200401, VA 0x80000000 → PA 0x200000) and verifies both PAs
  agree (PASS, probe 7/7). The hunt was a walk that faulted on a valid
  chain: the alias went one level too deep — L0[2]→L1B[0]→L2[0] placed
  a 2M block at level 3, where bit1=0 is the reserved level-3 encoding
  → Translation fault. Fixing the guest tables dropped the L2
  indirection. Host side: `uc_arm64_debug` grew walk/fill/lpae
  diagnostics (sels 14-111: walk results, per-ptw-read addr/desc,
  per-fill va/access/mmu_idx/ret/fi.type, and an lpae exit ring with
  fault type, fault source (1 top-bits, 2 epd, 3 s2 startlevel, 4
  invalid desc, 5 AF, 6 permission), descriptor at fault, and exit
  level); the fork is QEMU ~4.2-era where `arm_el_is_aa64(env,1)` is
  false on bare-metal reset — the EL1 regime was being walked as
  AArch32 until cpu.h forced aa64 for el≤2; wrapper fix: the
  `uc_arm64_timer_tick` i64 param needs `BigInt(cntpct)` (ccall
  'number' throws), restoring `lirq` 14/14; full 19-probe regression
  green
- M22 — real legacy-IC IRQ semantics for the Linux-boot device set. A new
  `packages/pi3-emu/src/ic.js` models the BCM2835 interrupt controller (0x3F00B200) as a
  real 3-bank register file — IC_BASIC/IRQ1/IRQ2 pending, ENABLE_IRQS1/2
  + DISABLE_IRQS1/2, per-bank lines derived *fresh* from the device
  lines on every read (no stale windows) — with the real bank map: IRQ 1
  = timer bit 0, IRQ 7 = DMA0 bit 6 (kept at 1<<16 → bank-1 bit 16,
  host convention for our own DTB), IRQ 29 = system timer (bank-1 bit
  28 = basic bit 29), IRQ 57 = PL011 (bank-2 bit 25), IRQ 62 = SDHCI
  (bank-2 bit 30), IRQ 81/82 = GPIO banks 0/1 (bank-2 bits 17/18). The
  system-timer convention is fixed to real hardware: C1@0x10 → CS bit 1
  (the irq guest's timer line) and C3@0x18 → CS bit 3 (the lirq guest's
  Phase B — Linux's bcm2835_timer uses C3/IRQ 29). `packages/pi3-emu/src/gpio.js` is a
  full GPIO model — GPFSEL/GPSET/GPCLR W1S/W1C, host-driven GPLEV,
  GPEDS W1C, GPREN/GPFEN/GPHEN/GPLEN/GPAREN/GPAFEN, GPPUD — with
  host-side edge detection at slice boundaries and a bank IRQ line for
  any event bit covered by an enable; the guest's W1C goes through a
  write hook (a window pull would self-clear the host's own mirror —
  the probe's ev0 came back 0x0 with 0 deliveries until the hook
  handled it). PL011 gains TXIM (IRQ 57: TXINTR = TXFE&&TXIM, RXINTR =
  RXNE&&RXIM, de-armed in the handler so no post-eret storm) and real-
  time RX de-assert when the FIFO drains; SDHCI gains IRPT_EN/IRPT_MASK
  with the real line = (raw & IRPT_EN & IRPT_MASK). Guests move to the
  real offsets: irq = timer C1 (IRQ 1) + UART RX (IRQ 57), uart0 = RX
  then TXIM phases, gpio = GPREN on BTN 29 → IRQ 81 with a full vector
  + glue, lirq Phase B = C3@0x18 → IRQ 29. Delivery stays host-assisted
  for the legacy-IC guests (irqDeliver gated on DAIF.I clear, irqElr
  recorded at slice end, VBAR+0x280 vector, IRQ_RET magic at
  0x3F00B22C) and real for lirq — a discovered regression: the local
  block's `arm64_set_irq` line must fire only in LIRQ_MODE, because a
  real mid-slice entry into a legacy-IC guest left the host machinery
  without a resume point (`syncIrqRet resume 0`, the uart0 TX phase
  died). GPIO button fix: `getBtn` must return the pin bitmask
  (gpioBtn << 29). Verified: 20/20 probes + 9/9 browser E2E checks
  (phase2b-e2e.mjs covers irq/uart0/lirq/gpio)
- M23 — the Linux boot lands in the emulator itself (WIP: boot crashes
  inside the rebuilt core, fully instrumented). A new `linux` mode
  (`src/main.js`) loads a real arm64 kernel Image + stock
  bcm2837-rpi-3-b.dtb: RAM grows to 128 MB, the kernel boots per the
  arm64 protocol (x0 = DTB, x1..x3 = 0, MMU off, entry = base +
  header `text_offset`), every unmodeled peripheral window becomes a
  zero-return "black hole" map so stray driver probes fail gracefully
  instead of data-aboring, and the arch timer is ticked at the real
  19.2 MHz rate every slice with native IRQ delivery
  (CPU_INTERRUPT_HARD via the local block, like LIRQ_MODE) — the
  kernel never idles, so a fixed-budget rAF loop (`linuxRun`) replaces
  run-until-idle. PL011 gains a real earlycon fix: `DR` writes emit
  unconditionally (Linux's earlycon=pl011 writes the char without ever
  configuring CR.UARTEN), and the local block splits FIQ_ROUTING into
  the real PM_ROUTING_SET/PM_ROUTING_CLR pair. `test/linux-probe.mjs`
  boots the Image at the 2M-aligned 0x200000 (the old 0x80000 load
  made the kernel's mapping run 0x80000 off — everything faulted at
  slice 4243) with pre-seeded idmap aliases for the fork's 32-bit-
  truncated fetches. Status: the boot now reaches `early_security_init`
  (~slice 6484) where the rebuilt fork core aborts on an SVE/vector
  assert — the whole abort chain (call_indirect helper $1745 → assert
  wrapper $202, marker-instrumented across ~18 runs) is traced in
  AGENTS.md. Parallel proof-of-feasibility: a separate QEMU-wasm build
  (raspi3ap, same kernel 6.1.21-v8 + DTB + busybox initramfs) boots to
  a working busybox `~ #` shell under TCG — the root cause there was a
  dangling `/init -> busybox` symlink (busybox lives at bin/busybox)
  that tripped the rpi kernel's `init_eaccess` check and panicked in
  `prepare_namespace`; fixing `/init -> bin/busybox` boots to `~ #`. The
  unicorn-fork Linux path is abandoned (its TCI interpreter cannot
  translate NEON/SIMD — TCI has zero vector-op handlers), and this
  QEMU-wasm engine becomes the Linux boot path.
- M24 — QEMU-wasm becomes the live Linux engine. The `linux` program
  option now boots a real arm64 Linux (raspi3ap: BCM2837 / Pi 3 B+,
  4× Cortex-A53, 512 MB) via `ktock/qemu-wasm` inside an iframe
  (`runLinux()` in `src/main.js`) instead of the dead unicorn
  `linuxRun()` path. Harness in `public/linux/` (index.html, module.js,
  vendor/xterm.css). xterm + xterm-pty are vendored locally (xterm UMD →
  global `Terminal`, xterm-pty UMD → global `openpty`) so the console
  works offline; the console auto-activates by watching `.xterm-rows`
  for "Please press Enter to activate this console." and calling
  `xterm.focus()` then `xterm.paste("\r")`. Acceleration is MTTCG
  (`-accel tcg,tb-size=500,thread=multi -smp 4,sockets=4`) — single-
  thread triggers a `start is not a function` pthread-worker race. The
  whole app is cross-origin isolated (vite.config.js sets
  Cross-Origin-Opener-Policy: same-origin + Cross-Origin-Embedder-
  Policy: require-corp) so the same-origin iframe can use
  SharedArrayBuffer/pthreads; `public/linux/coi-serviceworker.js` is a
  no-op fallback for static hosts that don't send these headers.
  Verified headless: kernel boots to a busybox `~ #` on the serial
  console; typing round-trips. Tests: `test/linux-boot-vendored.mjs`,
  `test/linux-shell-interactive.mjs`, `test/linux-ui-integration.mjs`.
- M25 — From-source build + console polish. `scripts/build-linux.sh`
  rebuilds qemu-wasm + the raspi3ap kernel/rootfs from `ktock/qemu-wasm`
  via rootless podman, working end-to-end: emscripten CFLAGS/LDFLAGS are
  split (linker settings `-sWASM_BIGINT`/`-sMALLOC`/`-sASYNCIFY` belong
  in LDFLAGS), `--disable-werror` plus a two-pass configure that patches
  the `dtc` meson wrap's `werror=true` (else `-no-pie` is a hard error
  under emscripten), and a fakeroot-wrapped `mknod`/`mke2fs` so the
  rootfs image builds without `CAP_MKNOD`. The build is resumable
  (the build container and its `/build` object tree persist across
  invocations). NOTE: this ktock checkout lacks `PROXY_TO_PTHREAD`, so
  the from-source qemu is single-thread (~22 MB wasm vs the prebuilt's
  ~57 MB pthread/MTTCG binary) — the script copies its output into
  `public/linux-fromsrc/` and deliberately does NOT overwrite the live
  `public/linux/`; the prebuilt demo binary remains the deployed engine.
  `prepare_namespace`; fixed initramfs boots to the shell.
- M26–M28 — Linux UX polish (hostname/MOTD, real getty+login,
  browser→VM upload, GPIO control panel), dev rootfs with in-guest
  `tcc`, SD snapshot Save/Load, and the true `pi3-ctl` GPIO bridge
  (qemu device + sysfs path); see AGENTS.md.
- M29–M32 — PWM/SPI/I2C bridges (JS + QEMU C devices), SAB on/off
  toggle with an ST-build attempt (blocked: wasm32 JIT needs MTTCG),
  npm workspaces (`pi3-emu` facade + `sab-toggle`).
- M33–M39 — `pi3-emu` headless core, virtual time, AudioWorklet PWM,
  fork patches reconstructed, MicroPython bare-metal port (REPL,
  `machine` UART/Pin/I2C/SPI/IRQ, FAT12/VFS `/sd`, time/Timer) in
  `ports/bcm2837`.
- M40–M48 — `cpu/` (`pi-cpu`): own zero-dependency AArch64 interpreter
  (~150× the fork's speed), virtual-time timer, BFM, GPIO IRQ, UART0,
  1-source class + 756-case assembler-truth fuzzer, scalar VFP, wasm
  build, and full device-model parity (uart1/i2c/spi/dma/pwm/mbox+FB/
  mmu-ctl/sd/SMP); see AGENTS.md M40–M48.
- M49 — unicorn.js deleted; pi-cpu is the only core. The demo page runs
  `PiEmu`/`PiSmp` (wasm) for all 20 programs; `public/linux/` unchanged.
  Fixed en route: the mailbox window shadowed by the IC range (fb),
  8 SIMD + 8 fixed-point rows for firmware floats (all oracle-fitted),
  and a swapped EXTR Rn/Rm (multf3 mantissa loss). Tests:
  `test/pi-cpu-smoke.mjs` (22 goldens), `test/cpu-cases.mjs` (819),
  9 upython suites via `test/pi-sess.mjs`; oracles archived under
  `test/archive/`.
- M50 — M30 peripheral windows in `Bus`: RNG (CTRL latch + fixed
  45000 temp), zero CLK/I2S/BSC0 windows, AUX UART2–5 (ENABLES latch +
  live LSR), USB GSNPSID (`0x4F54280A`, the one revision both guests
  accept) + DONE park (`done_flag` sel 7). Debug guest's four stale
  expectations fixed to real-HW values (CLO mask, FR `0x90`,
  MAIL1_STATUS 0, SPI CS `0x40000`). Result: periphs ALL PASS, debug
  22/22, fault null — every program green; Playwright 27/27.
- M51 — decoder completions: S-fixed-point converts, BSL/DUP/USHR
  vector rows, exact IXC significance test (fixed a real over-fire on
  exact large ints). One genuine oracle divergence kept spec-correct:
  the stock fork's BSL uses Rd-as-selector (truth-table-proven fork
  bug, zero hits in any guest). Fuzzer 882/882, smoke 22/22.
- M52 — own-kernel track opens + single-thread Linux gets its own boot
  entry: `ports/rpi-kernel/` (standalone crate, `kernel.ld` at the real
  Pi boot address `0x80000`, `_start` sets SP + zeroes `.bss`, PL011
  print + `Echoing input now` echo loop — the 05_gpio_uart milestone
  shape) runs first-try green on pi-cpu (banner + `[echo 'H']`, fault
  null), wired as the `rpikernel` demo program + smoke golden via
  `build-kernel.sh` (hooked into `build.sh`). The demo also gains a
  separate `linux-st` option that boots `public/linux-st/` directly
  (threads forced off, initramfs path) instead of only via the
  sentinel-gated auto-handoff; no `.bootable` sentinel is created —
  ST deep execution stays upstream-blocked (49a56a7: dies on escaped
  setjmp/longjmp), so the entry is an explicit attempt/observe path
  for real browsers, verified here for wiring only.
- M53 — own-kernel track, second blood (EL2→EL1 drop, UNCOMMITTED):
  `ports/rpi-kernel/` now boots the 09_privilege_level shape — `_start`
  checks CurrentEL==EL2 + MPIDR core 0 + CNTFRQ≠0, then `rust_main`
  drops via SPSR_EL2/ELR_EL2/SP_EL1 + `eret`; `kernel_el1` prints
  CurrentEL, the 19.2 MHz timer freq, spins 1 s on CNTPCT, then echoes
  (`Echoing input now` + `[echo 'c']`). pi-cpu gained CurrentEL,
  MPIDR_EL1, CNTFRQ_EL0 reads + SPSR_EL2/ELR_EL2/SP_EL1 latches +
  HCR/CNTHCTL/CNTVOFF absorbs + a real EL2→EL1 `eret` (all encodings
  from assembler truth). The reference tutorial
  (`ports/rust-raspberrypi-OS-tutorials/`, .git stripped so git tracks
  it as plain files) is vendored for the porting work. Verified:
  native run prints EL2 banner + EL1/freq/spin/echo, fault null;
  fuzzer 882/882, smoke 23/23, browser rpikernel (banner/EL1/echo,
  zero page errors).
- M54 — own-kernel bring-up batch (UNCOMMITTED): driver structure
  (NullLock + DriverManager + console/print! + PL011/GPIO BSP,
  dep-free on stable, UART CR=0/ICR/IBRD=1/FBRD=40/LCRH/CR=0x301) +
  sync SVC round-trip (VBAR+0x200 entry, EC 0x15/ISS 0x1337/ELR
  print, ELR+=4 skip, native eret) + 4K identity MMU
  (L1[0]=0x401 1G block, TTBR0=0x280000, TCR=0x3519, MAIR=0xFF,
  SCTLR.M, MMIO bypass) + 3 arch-timer IRQs (VBAR+0x280, TVAL
  re-arm, CTL=0 conclude, SRC 0x2). Core: ESR/FAR/DAIF MRS+MSR,
  SPSR/ELR_EL1 MSR latch (was no-op), SVC sync entry, LDRH/STRH
  integer-halfword fix (was Illegal), CNTVOFF `msr xzr` absorb.
  Kernel POST: EL2 banner → VBAR → EL1 → freq → drivers → SVC →
  MMU → 3×timer → echo. Smoke golden updated (16 console strings).
- M56 — real-Linux track opens (UNCOMMITTED): pi-cpu grows 512M
  `linux_mode` RAM + `load_linux()` (kernel8.img @0x200000, DTB
  @0x3000000, initrd @0x4000000) + `Cpu::linux_reset()` (x0=DTB,
  EL2, MMU off) + `test/linux-triage.mjs` triage harness. First
  fault by execution: the kernel enables its MMU then touches a
  `0xffffffc0…` high-half VA pi-cpu cannot walk (TTBR0-only) —
  next slice is TTBR1. Regression green (smoke 23/23, fuzzer
  882/882). qemu-wasm stays the reference oracle only.
- M57 — real-Linux track: 200M fault-null (UNCOMMITTED). The triage
  fault chain closed slice by slice, all by execution: TTBR1
  high-half walk (+TG1-inverted encoding, bit55 select), block/L3
  output masking (AF/attr bits leaked into PAs), load-literal class
  (`0b01100`), PRFM-register NOP, ADRP i64 sign fix, LSL-amount
  fix, atomics lane (exclusive + LSE-by-placement), SP_EL0/TPIDR
  backing, STADD one-byte. **The real kernel8.img runs 200M
  instructions fault-null** (early boot: fixup/reloc, page tables,
  percpu; console still silent — UART is next). Regression green
  (smoke 23/23, fuzzer 882/882).
- M61 -- real-Linux mailbox-IRQ bring-up batch: 2B fault-null stall at
  pc=0xffffffc0080c1804 (daif=0x3, console 9322 B, tail `vgaarb: loaded`
  after `Firmware transaction timeout` @3.4s). Mailbox multi-shot + real
  layout (MAIL1_WRT +0x20 dual-decoded with legacy +0x14, VC bus alias
  mask 0x3FFFFFFF, +0x00 drain-on-read, STA busy-while-pending); MAIL0
  IRQ completion path (CNF +0x1C latch, mbox_pending0, BASIC bit 1,
  bank-0 enable +0x18/+0x24 per upstream irq-bcm2835.c); local block
  (+0x0C routing, +0x40/+0x50 CTLs, +0x60 cntp-gate linux_mode-only with
  bare-metal compat); DTB routing verified (mailbox bank-0 bit 1) +
  FDT_NOP-tolerant walkers + oracle-minimal blacklist; clock/voltage/
  turbo tag nominals (live tags @2B: 0x1/0x3/0x30046); Runner.irqs/
  irq_pcs/mbox_drains + MBOXTAG/PI3_TIMERTRACE triage harness.
  Smoke 23/23, fuzzer 882/882.
- M62 -- CNTP IMASK-honor + dispatch-walk diagnosis: IMASK stored/honored
  (`cntp_ctl=7 cntp_line=0` at stall, storm theory dead but fix stays);
  slice 512 parks earlier (triage knob, not cure); full chain disassembled
  (EL1h -> dispatch -> irqentry -> genhandle -> armctrl -> waiter
  `...0c1804` weighing `[sp_el0+8]=0x00010001`); value-trace proves guest
  sees LOCALRD 0x102 x11358 yet ICRD=0 any-offset; irqwin=0 live+unmasked
  windows in 2B; DTB oracle (timer=local PPIs). Next: sync-completion vs
  dispatch parity. Smoke 23/23, fuzzer 882/882.
- M63-M65 -- write-watch kills inline completion; scheduler wait found:
  PA 0x1e28008 is a task refcount (not a completion word), so no mbox
  handler can complete it inline (ICRD=0 corroborates); kept fixes are
  live-word drain + reqlen-bit-clear (FULL=1 reverted: single-flight).
  The real waiter is the scheduler loop at 0x120f78 (console done by
  1.5B, runqueue never schedules holder; IMASK tick starvation leads).
  Smoke 23/23, fuzzer 882/882.
- M66 -- tx-spin + idc-table + EMPTY=1 verdicts: the stall is the
  `...0206c4` tx-loop spinning 166460x on the pre-send idc-miss (never
  reaching MBOXWR #4); the idc table is kernel-filled at runtime
  (table-base 0x0 at 2nd send) and holds fn-pointers, not kinds (seed
  removed); EMPTY=1-always changes nothing. Next: post-send idc-match
  inputs. Smoke 23/23, fuzzer 882/882.
- M67 -- DWC2 OTG + LAN7800 ethernet path: complete USB/ethernet
  device protocol in pi-cpu (DWC2 core at 0x3F980000 with QEMU reset
  values + verbatim write arms, sync transfer completion with EP0
  setup-latch + GET_DESCRIPTOR 0424:7800, bulk TX/RX + loopback, IRQ as
  GPU IRQ 9 bank-1 bit 9) + LAN7800 (MAC b8:27:eb:de:ad:be, link up,
  RX/TX harness hooks) + `usb`/`eth` demo guests (14 + 7 checks ALL
  PASS) + smoke/UI wiring. DTB-surveyed (usb424:7800 on usb-port@1),
  upstream-grounded (qemu-wasm tree in-repo). Linux 2B stall unchanged
  (still blacklists dwc2 — un-blacklisting is next). Smoke 25/25,
  fuzzer 882/882.
- M68 -- single-core honesty (UNCOMMITTED): `maxcpus=1` in the pi-cpu
  DTB bootargs kills the ~3000s-per-core CPU1-3 spin-table wait
  (`failed to come online` lines gone; `Brought up 1 node, 1 CPU`);
  the `EFI services will not be available` line is normal (no UEFI,
  qemu prints it too). 2B moves `...0c1804`/9322 → `...b92e44`/9044.
  Smoke 25/25, fuzzer 882/882.
- M69 -- exclusive monitor (UNCOMMITTED): `Cpu::excl_*` reservation
  tracking (LDXR records, STXR/CAS succeed-if-match) stops the
  ticket-lock unlock CASAL from clobbering the lock word. w4 refcount
  collapses (0x0/0x100/0x2), console 9044 → 17921, tail `vgaarb:
  loaded` → hung-task `Call trace` (rwsem/mutex initcalls now run),
  mailbox drains, no firmware timeout. Smoke 25/25, fuzzer 882/882.
- M70 -- copyable terminal + Copy Log button (UNCOMMITTED): Ctrl/⌘+C
  no longer swallowed by the key handler (`handleKey` returns early on
  Ctrl/Meta), `#term` gets `user-select: text`, and a `Copy Log`
  button copies the log via clipboard API + execCommand fallback.
  Smoke 25/25, fuzzer 882/882.
- M71 -- pi-linux UX (UNCOMMITTED): scrollable log (`termStick` flag
  — `draw()` autoscrolls only at the bottom, so reading early boot
  lines no longer snaps back) + 7× frame budget for pi-linux
  (`PI_LINUX_FRAME_MS` = 110 ms wall-clock slices/frame — the kernel
  was never stuck, just slow at 1 slice/frame ≈ 1M insns/s).
  Smoke 25/25, `npx vite build` clean.
- M72 -- pi-linux speed (UNCOMMITTED): batch count, never size
  (`runSliceN` + 64×4K/frame ≈ 2–4M insns/s in wasm; slice size is
  NOT free — native bisect proves 8192+ diverges the trajectory, so
  4K stays); workers/SAB honestly NO (same single-threaded
  interpreter, no extra MIPS — only UI smoothness, which rAF yields
  already give); stats row shows `boot XM insns / Y chars` liveness.
  Smoke 25/25, `npx vite build` clean.
- M73 -- interpreter speed (UNCOMMITTED): 256-entry TLB (VA-page →
  PA-page, full-gen tag, gen bumps on every regime MSR) takes kernel
  20M 0.73s → 0.30s (27 → 65 MIPS); opt-3/fat-LTO tried, reverted
  (~10% gain, not worth binary size); write-watch check reordered to
  zero-cost. Trajectories pinned (20M/500M byte-identical). Smoke
  25/25, fuzzer 882/882.
- M74 -- unmodeled-peripheral faults + dead-end verdicts
  (UNCOMMITTED): 5.6B breakthrough (con 17921→19772, `Freeing initrd
  memory`) then 3 `UnmappedData` faults fixed by execution — clk block
  `0x3f100000..0x3f103000` (7.6B, clk-bcm2835 2nd window) + peripheral
  umbrella `0x3f000000/0x300000` (6.69B dwc_otg MPHI + 6.71B thermal
  tsens); `PERIPHTRACE` env gates logging. NEGATIVE verdicts kept as
  record: trace-init blacklist (con 9190, still vgaarb-parked) and
  ramdisk roots (ram0 9041 / rdinit 8939, both starve) — do NOT retry.
  Smoke 25/25, fuzzer 882/882.
- M75 -- sdhost@3F202000 model (UNCOMMITTED): Pi 3 boots from sdhost
  (DTB `mmc@7e202000`, qemu `MMCI0_OFFSET`), not SDHCI (regs
  permanently zero) — shares the page with the SMP spin-table
  mailbox, split by `linux_mode` (sdhost arms precede SMP;
  `SDTRACE`-gated). IRQ bank fix (PENDING2 bit 24 + BASIC bit 18 =
  GPU IRQ 56; first cut gated PENDING1/DMA — line never delivered).
  Card model (QEMU sd.c: APP_CMD latch, ACMD41 OCR busy→ready,
  illegal SDIO/MMC FAIL+TIME_OUT, CSD v2.0 C_SIZE=7, R1
  TRAN+READY, ACMD51 SCR, SDEDM fifo-count/DATAMODE, SDIO recompute,
  BUSY_IRPT) + DMA bridge (`dma_sdhost_transfer` for SDDATA CBs) +
  `sdh_pending2` in PENDING2/BASIC/`legacy_line()`. Timeouts/-22
  GONE; card clean-enumerates (`new SD card at address 1234`) but no
  `mmcblk0` yet (zero CMD17/18 READs — card-reg phase incomplete).
  Smoke 25/25, fuzzer 882/882.
- M76 -- sdhost block path (UNCOMMITTED): conductor enumerated, first
  CMD18 works end-to-end (ch4 DMA CB → 38 dma_p1 deliveries → CMD12 →
  drain), then a 1909x CMD13 poll loop + VFS `mmcblk0` panic. Fixes:
  umbrella LAST (smp died silently mid-chain), CID/CSD LSB-first,
  full v2.0 CSD (C_SIZE=7 → `4.00 MiB`), CMD1/CMD5 fall-through,
  ACMD41 latch-aware OCR, CMD55 sticky-TIME_OUT clear, SCR LE,
  CMD6 arg-decoded payloads, ACMD6 R1-only, CMD12 plain TRAN+READY,
  refill-on-pop + cursor advance + FIFO reset, DMA all-16-channel +
  bus→phys + INT/INC both conventions + CONBLK-consume + write-event
  ACK, sdh IRQ as live DATA_FLAG level. Open edge: sdh_p2 deliveries
  stop after CMD12 (level dies on W1C) — next dual trace must prove
  the resumed level collapses the CMD13 count. Smoke 25/25, fuzzer
  882/882.
- M115 -- userspace corruption root-caused (UNCOMMITTED): three real
  core bugs, all found by execution. (1) Every 64-bit-lane SIMD family
  used `lmask = u128::MAX`, so lane 0 compared the full 128-bit
  register and any hit wrote all 128 bits -- caught by a NEW permanent
  differential rig (`test/simd-diff.mjs`) that diffs each assembled row
  against an independent JS spec implementation, because the fuzzer
  goldens were regenerated with those rows and only prove
  self-consistency. (2) The M73 TLB tag folded VPN+generation with XOR,
  which is NOT injective: a stale entry from an older generation can
  match a new lookup whose VPN differs by `d ^ (d*PHI)` -- now two
  separately-compared fields (raw VPN + generation). (3) The core had
  NO PTE permission model at all: writes to read-only mappings never
  faulted, so Linux never took its COW path and the guest wrote
  straight into shared page-cache pages -- which put one physical page
  at both busybox's .bss and glibc's freshly brk'd heap, and the heap
  memset then cleared glibc's `ptmalloc_initialized`, re-running
  `ptmalloc_init` and aborting with `malloc(): corrupted top size`.
  With AP[2:1] enforced (`Fault::Permission`, EC 0x26/0x27, FSC 0x0D
  = the branch that drives `do_wp_page`) the corruption and the
  `Attempted to kill init!` panic are GONE: console 125 KB @7.1B ->
  1.95 MB @20B insns and still booting. Next blocker is the sdhost
  read path (`mmc0 ... err -110`), i.e. the M76/M77 open edge.
  Smoke 25/25, fuzzer 1173/1173, simd-diff 309/309, Linux 20M pin
  unchanged.
- M117 — **userspace runs**: seven core fixes take the real `kernel8.img`
  from "root mounted" to busybox `init` executing at EL0 — the kernel
  mounts the ext4 root, execs `/bin/init` with the right arguments and
  environment, and init's own code runs (previously it never got past
  `_start`). With `PI3_KEY=H node test/linux-triage.mjs 3400000000`:
  `VFS: Mounted root` 1, `EXT4-fs` 1, `Segmentation fault` 0,
  `Kernel panic` 0, `malloc` 0, `err -110` 0, `REGISTER DUMP` 0, final pc
  inside busybox. Not yet: init does not reach the `askfirst` prompt and
  `/bin/sh` never gets a shell (an intermediate build of this milestone
  printed "Please press Enter to activate this console." and then spawned
  a shell that died on a wild pointer — see AGENTS.md M117). (1) The ESR `WnR` bit came from a top-byte table
  covering only a slice of the LD/ST space, so `str w1,[x0,#0x268]`
  reported a *read* fault and `do_wp_page` never ran -- init re-faulted
  on its own `.bss` 32 751 times. Rewritten after checking **assembler
  truth across 55 encodings**: bit 22 is the `L` (load) field in *every*
  arm64 load/store encoding. (2) `CNTP_CTL_EL0` bit 2 (ISTATUS) is now an
  event latch (the guest acks it 209 272 times per boot). (3) The BCM2835
  RNG reports words-available in STATUS bits 27:24, which stops
  `bcm2835_rng_read` from spinning 7 352 times per read and starving the
  boot. (4) A `brcm,bcm2837-thermal` model (TSENSSTAT VALID = bit 10).
  (5) The stage-1 permission decode was rewritten against Linux's
  `pgtable-hwdef.h` (AP[1] = bit 6, AP[2] = bit 7, AF = bit 10,
  **DBM = bit 51**); the old code read AP[2:1] as one field, so ordinary
  user RW pages looked EL1-only and init's stack page livelocked with
  900 877 EL0 faults. (6) The Linux path now runs at a realistic
  `LINUX_IPS = 26214400` (one 19.2 MHz tick per instruction) instead of
  the bare-metal guests' 262144 -- at the old rate the arch timer was
  chronically overdue and `irq-bcm2836.c`'s one-source-per-entry dispatch
  let CNTP starve the DMA line, which is what produced every
  `mmc err -110`. (7) Every blob we place in RAM (kernel Image, DTB,
  rootfs image) is now reserved in the device tree via
  `/reserved-memory`, because the guest only reserves `[_stert, _etext)`
  (11 968K of "kernel code") while the Image blob is 22.4 MB -- ~10 MB
  past `_etext` was allocatable RAM still holding kernel-file bytes
  (measured: 258-316 user pages mapped into it). Also new: a permanent
  stage-1/TLB differential test (`node test/mmu-tlb.mjs`) that checks
  `translate()` cold, on a TLB hit and after evicting the direct-mapped
  slot, over 4K pages, 2M/1G blocks and both halves of a 39-bit VA space.
  Battery: smoke 25/25, fuzzer 1173/1173, mmu-tlb 18/18, Linux 20M pin
  byte-identical at slices 4096 and 65536. Open: `/bin/sh` does not reach
  a prompt yet, and the boot's trajectory depends on the *binary* (adding
  an inert branch to a hot path moves it) -- see AGENTS.md M117 for the
  instruments (whole-boot TLB audit: 0 stale hits; VA write-watch; wild
  value hunt) and the exact next step.
- M134 — **instructions-to-shell cut 43% by a measured initcall blacklist.** Added `PI3_INITCALL_DEBUG=1` bootargs injection (diagnostic only, off by default) and a host-side milestone scanner to `triage.rs`; the real kernel's `initcall <sym> returned N after <usecs> usecs` lines ranked `init_kprobe_trace` (40.6 M us ≈ 780 M instructions), `dwc_otg_driver_init` (36.6 M us ≈ 703 M) and `init_blk_tracer` (40.2 M us, revealed after the first two were skipped) as ~90% of all initcall time. Blacklisting those three real C symbols plus the log-verified, unused `brd_init`, `loop_init` and `vchiq_driver_init` took the single-core boot from **2 437 857 280 → 1 386 958 848 instructions to `~ #`** (≈70 s → ≈40 s at 35 MIPS in-browser), with `VFS: Mounted root`, `Run /bin/sh as init process`, `~ #` all present and zero panics/SIGSEGV/`err -110`. Two tempting MMC blacklists (`sdhci_iproc_driver_init`, `bcm2835_mmc_driver_init`) were measured at <0.5% and merely moved the ~35 s SD/ext4 wait between initcalls, so they were reverted. `test/linux-triage.mjs` gained a full-boot prompt gate and a re-pinned 20M trajectory; battery green (25/25, 1218/1218 both modes, 309/309, 18/18), wasm build clean.
- M142 note — **guest-work bootargs sweep: negative, no behavior change.** Following sbc-emu's "cut GUEST work, not host cycles" lesson, all cmdline candidates were first checked against the real 6.1.21 kernel's `__setup`/`early_param` table and Image strings, then measured by execution (`PI3_EXTRA_BOOTARGS`, fresh release `triage`, 700 M budget). Baseline `~ #` = 377 794 560 instructions. Honored but ineffective/regressive: `ftrace=off` 380 M, `traceoff_on_warning` 380 M, `nohz_full=0` 377 M, `isolcpus=nohz,0` 378 M, `stack_depot_disable=1` 376 M, `loglevel=1` 374 M (but VFS/init markers vanish), `trace_options=noirq-info` no prompt by 700 M. Real-symbol initcall trims: `of_platform_default_populate_init` stalls before root; the best set (`bcm2708_fb_init,armv8_pmu_driver_init,vcio_driver_init,rpi_exp_gpio_driver_init,rpi_power_driver_init,bcm2835_gpiomem_driver_init,genpd_debug_init,irq_debugfs_init`) reaches `~ #` at 367 796 224 (−2.65%, verified twice, no panics) — below the 5% bar, so not kept. `trace_off`, `preempt=none`, `rcu_nocbs=0`, `tsc=unstable`, `trace_options=norecord` are not honored by this kernel build and were not run. A fresh `initcall_debug` census shows all remaining optional device initcalls together are only ~14.6 M instructions (~4%), so the ~220 M unwind storm is compiled-in kernel behavior, not reachable from the cmdline. 20 M pin, snapshot and battery (25/25, 1218/1218 both, 309/309, 18/18) untouched.
- M141 — **snapshots hardened: exhaustive field census + CI-verified checksummed asset.** Following sbc-emu's `snap_struct!` discipline, `snapshot.rs` now forces every field of the serialized Bus/Cpu/Runner/Runner4 structs (308 total) to be explicitly `save` or `skip("reason")` at compile time: a new field breaks the build until classified, and a `skip` without a reason has no macro arm. The v3 wire format is unchanged (regeneration produced byte-identical output). `Runner`'s private fields are classified in the schema const and guarded by a layout tripwire, since a sibling module cannot name them in a pattern. The shipped default snapshot now carries a SHA-256 in `manifest.json`, and Pages rebuilds it after `npm run build` with `PI3_SNAP_CHECK=1`, failing on any size/digest/fingerprint/rev drift. Asset: 49,000,851 bytes, SHA-256 `3892f82ab9740abe18d043b38d999788a40350c83107afb7d6345b8f66e6e19e`.
- M144 — **terminal rendering fixed:** busybox ANSI colours and shell backspaces no longer leak raw `ESC[...]` / `ESC[J` bytes into `#term`; the renderer handles CSI SGR/erase/cursor control with cross-slice buffering while keeping Copy Log and `~ #` detection plain-text. 18/18 dedicated checks plus all browser suites green.
- M143 — **wasm JIT verify mode:** `PI3_JIT_VERIFY=1` replays every compiled region against an interpreter shadow with store rollback, comparing registers/NZCV per instruction and a RAM-write checksum at exit; verified 11/11 programs with 11,524 replays and zero mismatches. Default-off and zero-cost when disabled. Evidence-based tuning of hot threshold / region cap / chain cap found no ≥10% win, so those constants were left unchanged.
- M139 — **instant shell by default.** A precomputed 54 MB whole-VM snapshot (taken at the busybox `~ #`) ships as `public/snapshots/`; pi-linux auto-restores it when the build revision and fingerprint match, so Run reaches a working shell in ~2 s instead of ~22 s. It is clearly labelled RESTORED, not a cold boot; `?coldboot=1` and a Cold boot button still run the real boot. Named Save/Restore/Delete snapshots remain.
- M137 — **cold boot now ~22 s in-browser.** A PC histogram traced 58% of the boot to one kernel function — `trace_event_eval_update`, the ftrace eval-map parser scanning `print_fmt` strings byte-by-byte. Adding `trace_eval_init` to the initcall blacklist cut instructions-to-shell from 1.39 B to 446 M (−68%) with no kernel rebuild and no change to the 20M pin; snapshot restore still ~3 s. Compiler/wasm flag A/B (SIMD, opt=z, panic=abort, native target-cpu) found no reliable win; the next host-MIPS experiment from research is full-page wasm JIT compilation.
- M135 — **browser UX fixed: labelled boot progress lines, working typing/paste/Backspace, named snapshot dropdown.** The quiet kernel console no longer looks dead — emulator-generated `[pi3 boot]` lines show stage/insns/PC/MIPS while `#term` stays under ~3 KB. Linux modes hide the bare-metal shortcut keys; copy/paste and Backspace work. Multiple named snapshots can be saved, chosen from a dropdown, restored and deleted; legacy Save/Restore still works. Cold boot is now ~55 s (M134) and restore ~2.7 s; all browser suites green.
- M133 — **4-core Linux is usable in the browser.** An opt-in `pi-linux-smp` option boots the real image on all four pi-cpu cores with per-core stats; E2E 13/13 reaches `~ #` at 7.7 B global instructions with `echo SMP_OK` round-tripping and zero page errors. Snapshot format v3 stores four CPUs plus all per-core banked state (sparse RAM once); native SNAP4 round-trip is byte-identical, single-core restore still <5 s, and every default-mode suite stays green.
- M131 — **four-core Linux reaches a real busybox shell.** The post-SMP stall was a truncated local-mailbox decode: the kernel's IPI CALL_FUNC writes to `0x90/0xa0/0xb0` (secondaries) fell through because the model only covered `0x80..0x8f`. Widening SET/CLR to the real 16-byte core stride fixed `stop_machine()`; at 8 B global instructions the 4-core run shows `VFS: Mounted root`, `Run /bin/sh as init process` and `~ #` with all four cores fault-free and zero panics. `test/linux-smp-e2e.mjs` (12/12 checks) and `test/smp-stage.sh` are the permanent regression gates; all single-core pins and batteries remain byte-identical/green.
- M130 — **100 MIPS reached, and all four Pi 3 CPUs now boot online.** Native RET/BLR/BR, CMP/CMN/ADDS/SUBS and SP-based LDP/STP in the wasm JIT lifted it from ~54 to **123–125 MIPS in the browser** (four consistent interleaved pairs, full REPL, zero errors), guided by the fallback histogram. On the multicore side, S2/S3 landed: spin-table release, real per-core local interrupts/IPIs and opt-in bootargs without `maxcpus=1`; the kernel reports `Brought up 1 node, 4 CPUs` and `SMP: Total of 4 processors activated` with zero failures and fault null. A 4-core shell prompt is not yet proven (12 B global instructions still stop at secondary bring-up); snapshot v3 and browser UI for the 4-core engine remain. All single-core pins and batteries are byte-identical/green.
- M128 — **four CPU objects now exist and share one RAM/Bus.** An opt-in `Runner4`/`PiEmu4` runs up to four cores round-robin in 4096-insn slices with spin-table release words; core0's trajectory stays byte-identical and a probe proves a released core1 has its own MPIDR/SP/registers. Default single-core path unchanged; `maxcpus=1` still suppresses Linux secondaries (S2/S3 next). Cold boot measured at 7 B insns takes 174.9 s natively (64–98 s in-browser); snapshot restore to a working shell is ~2 s. Battery and browser suites green.
- M127 — **real 4-core work started (S0 scaffolding); JIT regions now wasm-resident.** The first stage of proper Pi 3 SMP is in: per-core state scaffolding (`active_core`, banked MMU/TLB/timer/local-IC/MPIDR, per-core wasm uTLB with binary-compatible layout), verified byte-identical — all pins, smoke/fuzzer/simd/mmu unchanged. Designs for spin-table bring-up and round-robin scheduling are complete; the real DTB already advertises four CPUs at `0xd8/e0/e8/f0`, and only `maxcpus=1` suppresses them. Separately, JIT-generated regions are now installed into the core's funcref table (widened safely from 76 to 4096 by `tools/widen-table.mjs`) and called with `call_indirect`, so there are no JS frames per region call; a `PI3_FBSTAT` histogram identifies the hottest fallback words (RET, LDP/STP pairs, CMP). Measured upython: ~54 MIPS interpreter → ~67.7 MIPS direct JIT (JS-shim path ~51). 100 MIPS is still open. Browser E2E re-run was blocked by another session's memory usage (Chromium SIGTRAP); native battery fully green.
- M126 — **shell prompt fixed, true wasm JIT win, snapshot restore under 5 s.** pi-linux now boots with `init=/bin/sh`, which gives a real busybox `~ #` prompt without the askfirst deadlock (the M121 regression is closed for our engine); `-i -I` was tried and reverted after it panicked. The wasm JIT's host helpers now run INSIDE wasm via `wasm_bindgen::function_table()` + `call_indirect` (no JS callback per fallback), regions grew to 24 basic blocks, and a `br_table` dispatcher replaced the linear one: 11/11 differential programs exact, ~61–70 MIPS on the REPL and 51.5 on pi-linux (vs 43.9 interpreter). It stays opt-in because enabling during boot changes the trajectory, and post-boot auto-enable was measured as a loss on the shell loop. Whole-VM snapshot restore is proven end-to-end: 60–70 s cold boot → **1.8–2.7 s to a working prompt** with a typed command, with a 512 MB RAM cap fix and a kernel-image fingerprint guard. A Web Worker mode (`?worker=1`) keeps the UI responsive but adds no throughput (52.1 main vs 53.6 worker vs 56.5 worker+SAB MIPS median); four workers per core were researched and rejected — the guest runs one core and the boot is serial. Battery: 25/25, 1218/1218 (both modes), 309/309, 18/18, browser 29/29 + 8/8.
- M125 — **correct initcall blacklist + quiet browser boot + snapshot infrastructure; JIT correctness fixed but still slower.** Most `initcall_blacklist` entries were DT names that the kernel cannot match as C symbols; adding the real symbols (`bcm2835_thermal_driver_init`, `bcm2835_rng_driver_init`, cpufreq, watchdog, LEDs) removed the once-per-second `thermal_zone0: failed to read out thermal zone (-5)` spam and cut qemu-wasm browser boot to **46 s** (from ~68 s). The 20M trajectory pin moved (guest-visible bootargs) and was re-pinned. Browser pi-linux now boots with `loglevel=1` (457 console chars instead of thousands). The wasm JIT's inline uTLB had three real arithmetic bugs (flat-vs-interleaved layout, encoded-vs-byte size, unsigned `imm7`); fixed, and now 12/12 differential programs exact — but the JS fallback call still makes it slower than the interpreter (32–43 vs 42–45 MIPS in-browser), so it stays default-off. A whole-VM snapshot system (sparse RAM + device state, IndexedDB, Save/Restore buttons) is in place and round-trip verified; it is the only credible path to a <5 s restore, pending the M121 prompt fix. Lazy-NZCV was measured neutral and reverted. Battery: 25/25, 1218/1218 (both modes), 309/309, 18/18, browser 29/29 + 8/8.
- M121/M122 — **measured speed wins plus an honest wasm-JIT experiment.** Removing the per-RAM-store `std::env::var("PI3_PAWATCH")` (the last instance of the M118 getenv bug) sped the 20M kernel boot from 0.608s to 0.445s (**~33 → 45 MIPS, +27%**); skipping redundant word fetches for cached JIT blocks added **+15%** on compute loops. `#[inline(always)]` on the translation hot path was measured and reverted (noise). A wasm-emitting JIT was built (region chaining, inline page-delta micro-TLB, JS glue, `?wasmjit=1`) and proven correct in-browser (180 blocks, 3.5 guest insns per call, zero page errors) — but it is a **net loss** (31.6 vs 49.3 MIPS) because most instructions still fall back to the interpreter through a JS call, so it stays default-off. Scratch artifacts now live in repo-local `.scratch/` so app crashes can't wipe them. The M121 shell-prompt regression remains open: `Please press Enter` prints but `~ #` does not; late key injection and adding `/dev/console` nodes both failed and were not shipped. Battery green: smoke 25/25, fuzzer 1218/1218 (both modes), simd 309/309, mmu-tlb 18/18, browser 29/29 + 8/8, 20M pin unchanged at both slice sizes.
- M120 — **USERSPACE SHELL: the real kernel8.img boots to a busybox
  `~ #` prompt on pi-cpu, zero segfaults.** Two SIMD decoder bugs,
  each found by execution: (1) SIMD *pair* pre-index writeback was
  applied on only one store path, so `ldp q1,q2,[x1,#32]!` never
  advanced `x1` and busybox's NEON `strlen` looped forever (init
  stalled before the askfirst prompt); (2) `str b`'s unsigned offset
  was scaled ×16 instead of ×1, so `str b0,[x20,#16]` stored a byte
  240 bytes past its target — planting `0x02<<40 = 0x20000000000`
  into ash's `trap[]` array, the wild pointer that segfaulted the
  shell. Fixes pinned with 45 new fuzzer cases (1218 total, green on
  interpreter + JIT). Forensics: PA write-watch + whole-boot value
  hunt + per-step PA poll triangulated the exact writer pc; the
  `flag()` NAMES-list bug that silently disabled new trace flags was
  found and fixed along the way. Result at 7B instructions:
  `Run /bin/init` 1, `VFS: Mounted root` 1, `Please press Enter` 1,
  `~ #` 231, `Segmentation fault` 0, `Kernel panic` 0.
- M118b/M119 — **Cranelift JIT (native, 2.5x on compute loops,
  kernel-safe)**: `cpu/src/jit.rs` compiles hot straight-line integer
  blocks to native code (`cranelift-jit`, native-only; the wasm build is
  unaffected) and a fib-style loop runs **2.5x faster than the
  interpreter** (89.5 vs 35.4 MIPS, identical result). Runner hook behind
  `PI3_JIT` (off by default), with cached bails and Cranelift-panic
  guards. The arm subset is now **fuzzer-clean**: `node
  test/cpu-cases.mjs --jit` runs all 1173 snippets through
  `cpu/examples/jit-one.rs` and diffs against the interpreter goldens
  (signed loads, pair writeback, NZCV width, bitfield insert/extract
  forms, the unscaled-STUR address — all fixed against assembler truth).
  The kernel boot with `PI3_JIT=1` **completes** (hit-counted compile,
  32 hits before JITing a block) but is honestly a net loss there
  (~5–11s vs 0.91s interpreted — the kernel's hot code is
  memory/IRQ-heavy, so the memory callbacks dominate and the
  fetch/decode win never materializes). The interpreter stays the right
  engine for the kernel boot; the JIT pays off for compute-dense loops.
  The shipped speedup is M118's env-flag fix (3.9x native, ~4x wasm),
  default on.
