#!/usr/bin/env node
// Widen a wasm module's funcref table MAX so JS can `t.grow(1)` and install
// generated JIT regions (sbc-emu technique). wasm-bindgen emits min=max=76,
// which makes grow throw RangeError; a hand-rolled export-section patch
// corrupts the module, so this script rewrites ONLY the table section (id 4)
// and re-encodes the section-size LEB, then validates the result with
// WebAssembly.validate / WebAssembly.Module before writing anything.
//
// Usage: node tools/widen-table.mjs <wasm-file> [--max=4096]
import { readFileSync, writeFileSync } from 'node:fs';

function uleb(buf, off) {
  let v = 0, shift = 0, start = off;
  for (;;) {
    if (off >= buf.length) throw new Error('truncated ULEB');
    const b = buf[off++];
    v += (b & 0x7f) * 2 ** shift;
    if (!(b & 0x80)) break;
    shift += 7;
    if (shift > 63) throw new Error('ULEB too long');
  }
  return { v, next: off, start };
}
function encUleb(v) {
  if (!Number.isSafeInteger(v) || v < 0) throw new Error(`bad ULEB value ${v}`);
  const out = [];
  do {
    let b = v % 128;
    v = Math.floor(v / 128);
    if (v) b |= 0x80;
    out.push(b);
  } while (v);
  return out;
}

function sections(buf) {
  if (buf.length < 8 || buf[0] !== 0 || buf[1] !== 0x61 || buf[2] !== 0x73
      || buf[3] !== 0x6d || buf[4] !== 1 || buf[5] !== 0 || buf[6] !== 0 || buf[7] !== 0) {
    throw new Error('not a wasm 1.0 module');
  }
  const out = [];
  let off = 8;
  while (off < buf.length) {
    const id = buf[off++];
    const size = uleb(buf, off);
    const start = size.next;
    const end = start + size.v;
    if (end > buf.length) throw new Error(`section ${id} overruns the module`);
    out.push({ id, start, end, sizeStart: size.start, declared: size.v });
    off = end;
  }
  return out;
}

// Rewrite only the table payload: count / (flags, elemtype, min, [max])*.
function rewriteTable(payload, newMax) {
  let off = 0;
  const count = uleb(payload, off);
  off = count.next;
  const parts = [Buffer.from(encUleb(count.v))];
  let widened = 0, funcrefTables = 0;
  for (let i = 0; i < count.v; i++) {
    // Table type = elemtype BYTE, then limits (flags ULEB, min ULEB, [max]).
    if (off >= payload.length) throw new Error('truncated table element type');
    const et = payload[off++];
    const flags = uleb(payload, off); off = flags.next;
    const min = uleb(payload, off); off = min.next;
    let max = null;
    if (flags.v & 1) { max = uleb(payload, off); off = max.next; }
    let m = max ? max.v : null;
    if (et === 0x70) {
      funcrefTables++;
      if (m !== null && m < newMax) { m = newMax; widened++; }
    }
    const entry = [et, ...encUleb(flags.v), ...encUleb(min.v)];
    if (m !== null) entry.push(...encUleb(m));
    parts.push(Buffer.from(entry));
  }
  if (off !== payload.length) throw new Error('trailing bytes in table section');
  return { payload: Buffer.concat(parts), widened, funcrefTables };
}

const args = process.argv.slice(2);
const file = args.find((a) => !a.startsWith('--'));
const maxArg = args.find((a) => a.startsWith('--max='));
if (!file) {
  console.error('usage: node tools/widen-table.mjs <wasm-file> [--max=4096]');
  process.exit(2);
}
const newMax = maxArg ? Number(maxArg.slice('--max='.length)) : 4096;
if (!Number.isSafeInteger(newMax) || newMax < 1) throw new Error(`bad --max ${maxArg}`);

const orig = readFileSync(file);
if (!WebAssembly.validate(orig)) throw new Error(`${file}: original module does not validate`);
const secs = sections(orig);
const table = secs.find((s) => s.id === 4);
if (!table) throw new Error(`${file}: no table section — nothing to widen`);
const rw = rewriteTable(orig.subarray(table.start, table.end), newMax);
if (!rw.funcrefTables) throw new Error(`${file}: no funcref table (0x70) found`);
if (!rw.widened) {
  console.log(`${file}: funcref max already >= ${newMax}; no change`);
  process.exit(0);
}

const pieces = [orig.subarray(0, 8)];
for (const s of secs) {
  const payload = s === table ? rw.payload : orig.subarray(s.start, s.end);
  pieces.push(Buffer.from([s.id]), Buffer.from(encUleb(payload.length)), payload);
}
const patched = Buffer.concat(pieces);
if (!WebAssembly.validate(patched)) throw new Error('patched module FAILED WebAssembly.validate — file left untouched');
try { new WebAssembly.Module(patched); }
catch (e) { throw new Error(`patched module FAILED WebAssembly.Module: ${e.message}`); }

writeFileSync(file, patched);
console.log(`${file}: funcref table max widened to ${newMax} ` +
  `(section size ${table.declared} -> ${rw.payload.length}); ` +
  `${rw.widened}/${rw.funcrefTables} funcref table(s); validated`);
