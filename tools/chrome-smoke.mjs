// Opens the host's link in headless Chrome and checks that video plays.
// Usage: node tools/chrome-smoke.mjs 'http://<lan address>:7445/?token=...'
// The client connects by itself once the page loads, so nothing is clicked.
// Use the LAN address: the client refuses to view its own PC (`sameDevice`).
import { START_MS, findChrome, newChrome } from './chrome.mjs';

const WANT_WIDTH = 640;
const WANT_FRAMES = 60;
const WINDOW_MS = 2000;
const DEADLINE_MS = 20000;

const url = process.argv[2];
if (!url) {
  console.error('Usage: node tools/chrome-smoke.mjs <url>');
  process.exit(2);
}

const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

const chrome = findChrome();
if (!chrome) {
  console.error('FAIL: Chrome not found. Set CHROME, or install google-chrome-stable.');
  process.exit(2);
}

const browser = newChrome(chrome);
// Page exceptions fail the check; console and log errors are shown but do not.
const { problems, notes } = browser;
let last = {};

const PROBE = `(() => {
  const v = document.getElementById('screen');
  if (!v) return { present: false };
  const q = v.getVideoPlaybackQuality ? v.getVideoPlaybackQuality() : {};
  return { present: true, videoWidth: v.videoWidth, videoHeight: v.videoHeight,
           frames: q.totalVideoFrames ?? 0, paused: v.paused, readyState: v.readyState,
           title: document.title };
})()`;

async function probe(page) {
  const r = await page.send('Runtime.evaluate', { expression: PROBE, returnByValue: true });
  return r.result.value ?? {};
}

async function run() {
  await browser.start();
  const page = await browser.open(url);

  const start = Date.now();
  // Wait for the picture, then count frames over a fixed window.
  while (Date.now() - start < DEADLINE_MS) {
    last = await probe(page);
    if (last.videoWidth === WANT_WIDTH) {
      const before = last.frames;
      await sleep(WINDOW_MS);
      last = await probe(page);
      const gained = last.frames - before;
      last.gained = gained;
      if (gained >= WANT_FRAMES && problems.length === 0) return true;
      if (gained >= WANT_FRAMES) return false;
      // Frames are too slow so far; keep trying until the deadline.
    }
    await sleep(250);
  }
  return false;
}

let ok = false;
try {
  // A Chrome that hangs must not hang the check.
  ok = await Promise.race([
    run(),
    sleep(START_MS + DEADLINE_MS).then(() => {
      throw new Error('timed out');
    }),
  ]);
} catch (e) {
  problems.push(`script error: ${e.message}`);
} finally {
  await browser.stop();
}

if (ok) {
  for (const n of notes) console.log(`info: ${n}`);
  console.log(`PASS: ${last.videoWidth}x${last.videoHeight}, ${last.gained} frames in ${WINDOW_MS / 1000} s`);
  process.exit(0);
}
console.error('FAIL');
if (last.present === undefined) console.error('- the page was never inspected');
else if (!last.present) console.error('- the page has no #screen video element');
else {
  if (last.videoWidth !== WANT_WIDTH) console.error(`- videoWidth is ${last.videoWidth}, want ${WANT_WIDTH}`);
  if (last.gained === undefined) console.error(`- no frame count taken (frames so far ${last.frames}, paused ${last.paused}, readyState ${last.readyState})`);
  else console.error(`- frames rose by ${last.gained} in ${WINDOW_MS / 1000} s, want ${WANT_FRAMES} or more`);
}
for (const p of problems) console.error(`- ${p}`);
for (const n of notes) console.error(`  info: ${n}`);
process.exit(1);
