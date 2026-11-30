// Playwright verification of the minimal ANSI terminal renderer on a
// RESTORED pi-linux snapshot (default whole-VM snapshot -> `~ #` in ~2 s).
// The old path appended console bytes verbatim, so busybox `ls` colour
// escapes and ash's `ESC[J` backspace erases were visible as raw text.
//
// Asserts by execution: no ESC/CSI junk in #term.textContent, SGR colours
// become spans, backspaces leave a clean `~ # ` line, paste + typed echo
// still round-trip through the guest, prompt detection still works, and
// there are zero page errors.
//
// Requires `npx vite preview` on :5173 (or set BASE_URL).
// Usage: BASE_URL=http://127.0.0.1:5185/ node test/term-ansi.mjs
import { chromium } from 'playwright';

const BASE = process.env.BASE_URL || 'http://localhost:5173/';
const TIMEOUT = 180000;
const results = [];
const ok = (name, cond, extra = '') => {
  results.push([cond ? 'ok' : 'FAIL', name, extra]);
  console.log(cond ? 'ok' : 'FAIL', name, extra || '');
};
const termText = () => page.$eval('#term', (e) => e.textContent);
const lastLine = (t) => {
  const lines = t.split('\n');
  return lines[lines.length - 1];
};

const browser = await chromium.launch();
const page = await browser.newPage();
const errors = [];
page.on('pageerror', (e) => errors.push('PAGEERROR: ' + String(e).split('\n')[0].slice(0, 140)));
page.on('console', (m) => { if (m.type() === 'error') errors.push('CONSOLE: ' + m.text().slice(0, 140)); });
await page.goto(BASE, { waitUntil: 'networkidle', timeout: 60000 });

await page.selectOption('#prog', 'pi-linux');
await page.click('#run');
await page.waitForFunction(
  () => /booted|warn:|ERROR|guest fault/.test(document.getElementById('status').textContent),
  { timeout: TIMEOUT }
);
// The precomputed snapshot lands at the shell prompt almost immediately.
let term = '';
for (let i = 0; i < 40; i++) {
  await page.waitForTimeout(300);
  term = await termText();
  if (term.includes('~ #')) break;
}
const status = await page.$eval('#status', (e) => e.textContent);
ok('restored pi-linux prompt visible', term.includes('~ #'), status.slice(0, 90));
ok('prompt detection fired', await page.evaluate(() => window.__pi3ShellReady === true));
ok('no ESC at prompt', !/\u001b/.test(term), JSON.stringify(term.slice(-80)));

// --- ls: busybox colour escapes must become styled spans, never raw text.
await page.click('#term');
await page.keyboard.type('ls');
await page.keyboard.press('Enter');
for (let i = 0; i < 20; i++) {
  await page.waitForTimeout(300);
  term = await termText();
  if (/\blost\+found\b/.test(term)) break;
}
ok('ls listing rendered', /\bbin\b/.test(term) && /\blost\+found\b/.test(term), lastLine(term));
ok('ls: zero ESC chars in textContent', !/\u001b/.test(term), JSON.stringify(term.slice(-120)));
ok('ls: no raw CSI artifacts', !/\[\d+(?:;\d+)*[A-Za-z]/.test(term.replace(/\[pi3 boot\]/g, '')),
  JSON.stringify(term.slice(-120)));
const colored = await page.$$eval('#term .ansi-bold.ansi-blue', (els) => els.length);
ok('ls: SGR bold+blue became spans', colored > 0, `${colored} spans`);
ok('ls: colour classes present in CSS',
  await page.evaluate(() => {
    const s = document.createElement('span');
    s.className = 'ansi-bold ansi-blue';
    document.body.appendChild(s);
    const cs = getComputedStyle(s);
    const out = cs.fontWeight === '700' && cs.color !== '' ;
    s.remove();
    return out;
  }));

// --- backspace: raw console is `cd \b ESC[J \b ESC[J \b ESC[J`; the editor
// must consume the ASCIIs and leave the prompt untouched.
await page.keyboard.type('cd ');
await page.keyboard.press('Backspace');
await page.keyboard.press('Backspace');
await page.keyboard.press('Backspace');
for (let i = 0; i < 10; i++) {
  await page.waitForTimeout(300);
  term = await termText();
  if (/~ # $/.test(term)) break;
}
ok('backspaces leave clean prompt', /~ # $/.test(term), JSON.stringify(lastLine(term)));
ok('backspaces emit no ESC/CSI text', !/\u001b/.test(term) && !/cd /.test(lastLine(term)),
  JSON.stringify(lastLine(term)));

// --- paste: goes into the guest via the serial queue, not the DOM.
await page.evaluate(() => {
  const dt = new DataTransfer();
  dt.setData('text', 'echo PASTED_OK');
  document.getElementById('term').dispatchEvent(
    new ClipboardEvent('paste', { clipboardData: dt, bubbles: true, cancelable: true })
  );
});
// The queue feeds one byte / ~28 ms, so wait for the guest to echo the full
// pasted line before sending its Enter (otherwise the two lines concatenate).
for (let i = 0; i < 30; i++) {
  await page.waitForTimeout(100);
  term = await termText();
  if (/~ # echo PASTED_OK\s*$/.test(term)) break;
}
await page.keyboard.press('Enter');
for (let i = 0; i < 30; i++) {
  await page.waitForTimeout(300);
  term = await termText();
  if (term.includes('PASTED_OK')) break;
}
ok('pasted command round-trips', term.includes('PASTED_OK'), JSON.stringify(term.slice(-120)));
ok('paste left no ESC in log', !/\u001b/.test(term));

// --- typed command round-trip + prompt detection still live.
await page.keyboard.type('echo TERM_OK');
await page.keyboard.press('Enter');
for (let i = 0; i < 30; i++) {
  await page.waitForTimeout(300);
  term = await termText();
  if ((term.match(/TERM_OK/g) || []).length >= 2) break;
}
ok('typed echo TERM_OK round-trips', (term.match(/TERM_OK/g) || []).length >= 2,
  JSON.stringify(term.slice(-160)));
ok('prompt still detected at end', /~ #/.test(term) &&
  await page.evaluate(() => window.__pi3ShellReady === true));

// --- slice-boundary buffering: force the core to yield ONE console byte
// per drain, splitting every ESC/CSI/SGR sequence across many draw() calls.
await page.evaluate(() => {
  const p = window.__pi3Emu;
  const orig = p.take_console.bind(p);
  let pending = new Uint8Array(0);
  p.take_console = () => {
    if (!pending.length) pending = orig();
    if (!pending.length) return pending;
    const one = pending.subarray(0, 1);
    pending = pending.subarray(1);
    return one;
  };
});
await page.keyboard.type('ls');
await page.keyboard.press('Enter');
for (let i = 0; i < 30; i++) {
  await page.waitForTimeout(300);
  term = await termText();
  if ((term.match(/\blost\+found\b/g) || []).length >= 2) break;
}
ok('split CSI/SGR still renders clean',
  (term.match(/\blost\+found\b/g) || []).length >= 2 && !/\u001b|\[1;34m/.test(term),
  JSON.stringify(term.slice(-100)));
await page.keyboard.type('cd ');
await page.keyboard.press('Backspace');
await page.keyboard.press('Backspace');
await page.keyboard.press('Backspace');
for (let i = 0; i < 20; i++) {
  await page.waitForTimeout(300);
  term = await termText();
  if (/~ # $/.test(term)) break;
}
ok('split ESC[J backspaces still clean', /~ # $/.test(term) && !/\u001b/.test(term),
  JSON.stringify(lastLine(term)));

ok('#term bounded to 2000 nodes',
  await page.$eval('#term', (e) => e.childNodes.length <= 2000),
  String(await page.$eval('#term', (e) => e.childNodes.length)));
ok('zero page errors', errors.length === 0, errors.slice(0, 5).join(' | '));

await browser.close();
const fails = results.filter(([s]) => s === 'FAIL');
console.log(`${results.length - fails.length} ok, ${fails.length} FAIL`);
process.exit(fails.length ? 1 : 0);
