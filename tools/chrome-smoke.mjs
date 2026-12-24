// Opens the host's link in headless Chrome and checks that video plays.
// Usage: node tools/chrome-smoke.mjs 'http://<lan address>:7445/?token=...'
// The client connects by itself once the page loads, so nothing is clicked.
// Use the LAN address: the client refuses to view its own PC (`sameDevice`).
import { spawn, spawnSync } from 'node:child_process';
import { mkdtempSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';

const WANT_WIDTH = 640;
const WANT_FRAMES = 60;
const WINDOW_MS = 2000;
const DEADLINE_MS = 20000;

const url = process.argv[2];
if (!url) {
  console.error('Usage: node tools/chrome-smoke.mjs <url>');
  process.exit(2);
}

function findChrome() {
  if (process.env.CHROME) return process.env.CHROME;
  for (const name of ['google-chrome-stable', 'google-chrome']) {
    if (spawnSync('which', [name], { stdio: 'ignore' }).status === 0) return name;
  }
  return null;
}

const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

const chrome = findChrome();
if (!chrome) {
  console.error('FAIL: Chrome not found. Set CHROME, or install google-chrome-stable.');
  process.exit(2);
}

const profile = mkdtempSync(join(tmpdir(), 'tailremote-chrome-'));
let child;
let ws;
let pending = new Map();
let nextId = 1;
const problems = []; // uncaught page exceptions: these fail the check
const notes = []; // console errors and log errors: shown, but they do not fail it
let last = {};

function send(method, params = {}, sessionId) {
  return new Promise((resolve, reject) => {
    const id = nextId++;
    pending.set(id, { resolve, reject });
    ws.send(JSON.stringify({ id, method, params, sessionId }));
  });
}

async function readPort() {
  // Chrome prints "DevTools listening on ws://127.0.0.1:PORT/devtools/browser/ID" to stderr.
  return new Promise((resolve, reject) => {
    let text = '';
    const timer = setTimeout(() => reject(new Error('Chrome did not report its DevTools address')), 15000);
    child.stderr.on('data', (d) => {
      text += d;
      const m = text.match(/DevTools listening on (ws:\/\/\S+)/);
      if (m) {
        clearTimeout(timer);
        resolve(m[1]);
      }
    });
    child.on('exit', (code) => {
      clearTimeout(timer);
      reject(new Error(`Chrome exited early (code ${code})`));
    });
  });
}

function onEvent(msg) {
  if (msg.method === 'Runtime.exceptionThrown') {
    const d = msg.params.exceptionDetails;
    problems.push(`page exception: ${d.exception?.description ?? d.text}`);
  } else if (msg.method === 'Runtime.consoleAPICalled' && msg.params.type === 'error') {
    const text = msg.params.args.map((a) => a.value ?? a.description ?? '').join(' ');
    notes.push(`console error: ${text}`);
  } else if (msg.method === 'Log.entryAdded' && msg.params.entry.level === 'error') {
    notes.push(`log error: ${msg.params.entry.text} ${msg.params.entry.url ?? ''}`);
  }
}

const PROBE = `(() => {
  const v = document.getElementById('screen');
  if (!v) return { present: false };
  const q = v.getVideoPlaybackQuality ? v.getVideoPlaybackQuality() : {};
  return { present: true, videoWidth: v.videoWidth, videoHeight: v.videoHeight,
           frames: q.totalVideoFrames ?? 0, paused: v.paused, readyState: v.readyState,
           title: document.title };
})()`;

async function probe(sessionId) {
  const r = await send('Runtime.evaluate', { expression: PROBE, returnByValue: true }, sessionId);
  return r.result.value ?? {};
}

async function run() {
  child = spawn(
    chrome,
    [
      '--headless=new',
      '--remote-debugging-port=0',
      `--user-data-dir=${profile}`,
      '--no-first-run',
      '--no-default-browser-check',
      '--autoplay-policy=no-user-gesture-required',
      // Linux CI boxes often lack a sandbox-capable kernel setup.
      ...(process.env.CHROME_NO_SANDBOX ? ['--no-sandbox'] : []),
      'about:blank',
    ],
    { stdio: ['ignore', 'ignore', 'pipe'] },
  );
  const spawnFailed = new Promise((_, reject) =>
    child.on('error', (e) => reject(new Error(`cannot start Chrome (${chrome}): ${e.message}`))),
  );
  // Without this listener a bad CHROME path would crash Node before the cleanup.
  spawnFailed.catch(() => {});
  const wsUrl = await Promise.race([readPort(), spawnFailed]);
  ws = new WebSocket(wsUrl);
  await new Promise((resolve, reject) => {
    ws.onopen = resolve;
    ws.onerror = () => reject(new Error('Cannot connect to Chrome DevTools'));
  });
  ws.onmessage = (e) => {
    const msg = JSON.parse(e.data);
    if (msg.id && pending.has(msg.id)) {
      const p = pending.get(msg.id);
      pending.delete(msg.id);
      msg.error ? p.reject(new Error(msg.error.message)) : p.resolve(msg.result);
    } else {
      onEvent(msg);
    }
  };

  const { targetId } = await send('Target.createTarget', { url: 'about:blank' });
  const { sessionId } = await send('Target.attachToTarget', { targetId, flatten: true });
  await send('Runtime.enable', {}, sessionId);
  await send('Log.enable', {}, sessionId);
  await send('Page.enable', {}, sessionId);
  await send('Page.navigate', { url }, sessionId);

  const start = Date.now();
  // Wait for the picture, then count frames over a fixed window.
  while (Date.now() - start < DEADLINE_MS) {
    last = await probe(sessionId);
    if (last.videoWidth === WANT_WIDTH) {
      const before = last.frames;
      await sleep(WINDOW_MS);
      last = await probe(sessionId);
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
    sleep(DEADLINE_MS + 15000).then(() => {
      throw new Error('timed out');
    }),
  ]);
} catch (e) {
  problems.push(`script error: ${e.message}`);
} finally {
  try {
    ws?.close();
  } catch {}
  if (child && child.exitCode === null) {
    child.kill('SIGTERM');
    await new Promise((r) => {
      const t = setTimeout(() => {
        child.kill('SIGKILL');
        r();
      }, 3000);
      child.on('exit', () => {
        clearTimeout(t);
        r();
      });
    });
  }
  rmSync(profile, { recursive: true, force: true, maxRetries: 5, retryDelay: 200 });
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
