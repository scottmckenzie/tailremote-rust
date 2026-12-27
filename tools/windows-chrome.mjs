// The whole way on real Windows: screen -> encoder -> network -> Chrome, and a click in Chrome
// -> Windows -> changed picture.
// Usage: node tools/windows-chrome.mjs <tailremote.exe>
// Takes over the screen and the mouse for about 3 minutes. What it prints is meant for a public
// log: tokens, the names of the user and the PC and the paths of this PC are hidden.
import { execFile, spawn } from 'node:child_process';
import { existsSync, readFileSync } from 'node:fs';
import { createServer } from 'node:net';
import { homedir, hostname, tmpdir, userInfo } from 'node:os';
import { dirname, resolve } from 'node:path';
import { pathToFileURL } from 'node:url';
import { findChrome, newChrome } from './chrome.mjs';

const METHODS = ['wgc', 'dxgi'];
const PLACES = [0.1, 0.9, 0.5]; // along both sides of the screen; the middle last, where the pointer starts
const POINTER_OFF = 2; // pixels
const CLICKS_WANTED = 60;
const REPAINT_MS = 3000; // the flash window repaints itself for 2 s
// Hang guards, not judgements of speed.
const LINK_MS = 30000;
const CHROME_MS = 30000;
const PICTURE_MS = 60000;
const PLACE_MS = 15000;
const CLICK_TEST_MS = 240000; // about 45 s when every click is answered
const SESSION_MS = 30000;
const STEP_MS = 30000;

/** Removes tokens and the given strings from a text. */
export function redactor(secrets = []) {
  const known = new Set();
  const add = (secret) => {
    if (!secret || secret.length < 3) return;
    for (const form of [secret, secret.replaceAll('\\', '/'), secret.replaceAll('\\', '\\\\')]) known.add(form);
  };
  secrets.forEach(add);
  const clean = (text) => {
    let out = String(text).replace(/(token=)[^&\s"'<>]+/gi, '$1<hidden>');
    // The longest first, so that a path goes as a whole and not only the user's name in it.
    for (const secret of [...known].sort((a, b) => b.length - a.length)) {
      out = out.replace(new RegExp(secret.replace(/[.*+?^${}()|[\]\\]/g, '\\$&'), 'gi'), '<hidden>');
    }
    return out;
  };
  clean.add = add;
  return clean;
}

/**
 * The links in the program's output, once all of them are there. `url` is the first with a LAN
 * address, or null when there is none.
 */
export function findLink(output) {
  if (!/^A link works once\.[^\n]*\n/m.test(output)) return null;
  const links = [...output.matchAll(/^\s*(http:\/\/([\d.]+):\d+\/\?token=(\S+))\s*$/gm)];
  const lan = links.find(([, , address]) => !address.startsWith('127.') && !address.startsWith('169.254.'));
  return { url: lan?.[1] ?? null, token: links[0]?.[3], all: links.map((l) => l[1]) };
}

export function targets({ width, height }) {
  return PLACES.map((part) => ({ x: Math.round(part * (width - 1)), y: Math.round(part * (height - 1)) }));
}

/**
 * The point of the page to move to for pixel `want` of the screen, when the picture is at
 * `frame`, and the pixel that this point stands for. The page sends (point - left) / (width - 1),
 * and the host takes that part of (screen width - 1).
 */
export function aim(frame, size, want) {
  const axis = (from, length, pixels, pixel) => {
    const client = Math.round(from + (pixel / (pixels - 1)) * (length - 1));
    const part = Math.max(0, Math.min(1, (client - from) / (length - 1)));
    return [client, Math.round(part * (pixels - 1))];
  };
  const [cx, ex] = axis(frame.left, frame.width, size.width, want.x);
  const [cy, ey] = axis(frame.top, frame.height, size.height, want.y);
  return { client: { x: cx, y: cy }, expected: { x: ex, y: ey } };
}

export function judgeSize(video, screen) {
  if (video.videoWidth === screen.width && video.videoHeight === screen.height) return null;
  return `the picture is ${video.videoWidth}x${video.videoHeight}, the screen is ${screen.width}x${screen.height}`;
}

export function judgePointer(want, got) {
  if (!got) return 'where Windows has the pointer is not known';
  if (Math.abs(got.x - want.x) <= POINTER_OFF && Math.abs(got.y - want.y) <= POINTER_OFF) return null;
  return `the pointer is at ${got.x},${got.y}, not at ${want.x},${want.y}`;
}

export function judgeClicks(result) {
  if (result?.refused) return `the click test refused: ${result.refused}`;
  if (typeof result?.count !== 'number') return 'the click test gave no result';
  if (result.count >= CLICKS_WANTED) return null;
  return `only ${result.count} of 100 clicks were answered, want ${CLICKS_WANTED} or more`;
}

export function judgeSession(line, method) {
  if (!line) return 'the host printed no line about the session';
  if (!line.includes(`, capture ${method}`)) return `the session line does not name capture ${method}`;
  // Windows' own encoder, the one in software, has this name.
  if (!line.includes(', encoder H264 Encoder MFT,')) return 'the session line does not name the software encoder';
  return null;
}

/** Starts a program and keeps what it prints. */
export async function startProcess(program, args) {
  let text = '';
  const child = spawn(program, args, { stdio: ['ignore', 'pipe', 'pipe'] });
  for (const stream of [child.stdout, child.stderr]) {
    stream.setEncoding('utf8');
    stream.on('data', (d) => (text += d));
  }
  await new Promise((done, reject) => {
    child.on('spawn', done);
    child.on('error', (e) => reject(new Error(`cannot start ${program}: ${e.message}`)));
  });
  const exited = () => child.exitCode ?? child.signalCode;
  // Also when this script dies in a way that skips the cleanup.
  const last = () => child.kill();
  process.on('exit', last);
  const stop = async () => {
    process.off('exit', last);
    if (exited() !== null) return;
    const gone = new Promise((done) => child.once('exit', done));
    child.kill();
    const force = setTimeout(() => child.kill('SIGKILL'), 5000);
    await gone;
    clearTimeout(force);
  };
  return { output: () => text, exited, stop };
}

function within(promise, ms, what) {
  let timer;
  const late = new Promise((_, reject) => {
    timer = setTimeout(() => reject(new Error(`${what}: no answer after ${ms / 1000} s`)), ms);
  });
  return Promise.race([promise, late]).finally(() => clearTimeout(timer));
}

const PROBE = `(() => {
  const v = document.getElementById('screen');
  const c = document.getElementById('connection');
  const text = (id) => { const e = document.getElementById(id); return e && !e.hidden ? e.textContent.trim() : ''; };
  return {
    videoWidth: v?.videoWidth ?? null, videoHeight: v?.videoHeight ?? null, readyState: v?.readyState ?? null,
    paused: v?.paused ?? null, frames: v?.getVideoPlaybackQuality?.().totalVideoFrames ?? null,
    connectionShown: c ? !c.hidden : null,
    connectionText: c && !c.hidden ? [text('connectionTitle'), text('connectionSub')].join(' ').trim() : '',
    peers: (window.tailremotePeers ?? []).map((p) => p.connectionState + '/' + p.iceConnectionState),
  };
})()`;

// Only to say in a failure how far the connection came.
const WATCH_PEERS = `(() => {
  const Real = window.RTCPeerConnection;
  window.tailremotePeers = [];
  if (Real) window.RTCPeerConnection = class extends Real {
    constructor(...args) { super(...args); window.tailremotePeers.push(this); }
  };
})()`;

const CLICK_TEST = new URL('./click-latency.js', import.meta.url);

/** The viewer page in a headless Chrome whose window is as large as the screen. */
export function browserFor(chrome) {
  const browser = newChrome(chrome);
  async function open(url, size) {
    const tab = await browser.open(url, async (send) => {
      // Else Chrome has a screen of 800x600, and the page asks for a picture that small.
      await send('Emulation.setDeviceMetricsOverride', {
        ...size, screenWidth: size.width, screenHeight: size.height, deviceScaleFactor: 1, mobile: false,
      });
      await send('Page.addScriptToEvaluateOnNewDocument', { source: WATCH_PEERS });
    });
    if (tab.errorText) throw new Error(`the page did not load: ${tab.errorText}. Does Windows Firewall block it?`);
    const evaluate = async (expression, more) => {
      const r = await tab.send('Runtime.evaluate', { expression, returnByValue: true, ...more });
      if (r.exceptionDetails) {
        throw new Error(`in the page: ${r.exceptionDetails.exception?.description ?? r.exceptionDetails.text}`);
      }
      return r.result.value;
    };
    return {
      evaluate,
      probe: () => evaluate(PROBE),
      frame: () => evaluate(`document.getElementById('screen').getBoundingClientRect().toJSON()`),
      at: ({ x, y }) =>
        evaluate(`(() => { const e = document.elementFromPoint(${x}, ${y});
          return e ? e.tagName.toLowerCase() + '#' + e.id + (document.getElementById('stage').contains(e)
            ? ' (inside the stage)' : ' (outside the stage)') : 'nothing'; })()`),
      move: ({ x, y }) => tab.send('Input.dispatchMouseEvent', { type: 'mouseMoved', x, y }),
      clickTest: () => evaluate(readFileSync(CLICK_TEST, 'utf8'), { awaitPromise: true }),
      close: () => tab.close(),
    };
  }
  return {
    start: () => browser.start(),
    open,
    stop: () => browser.stop(),
    problems: browser.problems,
    notes: browser.notes,
  };
}

/** One capture method from start to end. Returns what failed. */
export async function runRound(method, deps) {
  const { say, sleep, now } = deps;
  const failures = [];
  const fail = (message) => {
    failures.push(message);
    say(`FAIL ${method}: ${message}`);
  };
  const step = (promise, what, ms = STEP_MS) => within(promise, ms, what);
  let host;
  let flash;
  let browser;
  let page;
  let state;
  let pictured = false;

  // Asks again until `look` gives something, a program ends, or the hang guard is reached.
  async function until(ms, look) {
    const start = now();
    for (;;) {
      if (host?.exited() != null) throw new Error(`the host ended by itself (code ${host.exited()})`);
      if (flash?.exited() != null) throw new Error(`the flash window ended by itself (code ${flash.exited()})`);
      const found = await look();
      if (found) return found;
      if (now() - start > ms) return null;
      await sleep(100);
    }
  }
  const sessions = () => host.output().split(/\r?\n/).filter((l) => /session \S+ ended,/.test(l));

  say(`---- ${method} ----`);
  try {
    const size = await step(deps.screenSize(), 'the size of the screen');
    say(`the screen is ${size.width}x${size.height}`);
    host = await deps.startHost(method);
    const link = await until(LINK_MS, () => findLink(host.output()));
    if (!link) throw new Error(`the host printed no links within ${LINK_MS / 1000} s`);
    deps.secret(link.token);
    say(`the host's links: ${link.all.join(' ')}`);
    if (!link.url) throw new Error('the host has no LAN address, and Chrome needs one to reach its video');

    flash = await deps.startFlash();
    await sleep(REPAINT_MS);
    await until(0, () => true); // neither program has ended while it repainted

    browser = await deps.startBrowser();
    const opened = now();
    page = await step(browser.open(link.url, size), 'opening the page', CHROME_MS);
    const picture = await until(PICTURE_MS, async () => {
      state = await step(page.probe(), 'the state of the video');
      return state.videoWidth > 0 && state.readyState >= 2 && !state.connectionShown;
    });
    if (!picture) {
      const own = /your own desktop/i.test(state?.connectionText)
        ? ': the page takes this machine for its own and will not view it'
        : '';
      throw new Error(`no picture within ${PICTURE_MS / 1000} s${own}`);
    }
    pictured = true;
    say(`first picture ${((now() - opened) / 1000).toFixed(1)} s after opening the page, ${state.videoWidth}x${state.videoHeight}`);
    const wrongSize = judgeSize(state, size);
    if (wrongSize) fail(wrongSize);

    const frame = await step(page.frame(), 'where the picture is');
    for (const want of targets(size)) {
      const { client, expected } = aim(frame, size, want);
      let got = null;
      const arrived = await until(PLACE_MS, async () => {
        // Again each time: the first may come before the page can send. The page itself drops a
        // movement to where it has sent one.
        await step(page.move(client), 'moving the mouse');
        got = await step(deps.pointer(), "Windows' pointer");
        return !judgePointer(expected, got);
      });
      if (arrived) say(`mouse to ${expected.x},${expected.y}: Windows has the pointer at ${got.x},${got.y}`);
      else {
        fail(`${judgePointer(expected, got)}; the page has ${await step(page.at(client), 'the element')} at that point`);
      }
    }

    const result = await step(page.clickTest(), 'the click test', CLICK_TEST_MS);
    say(`clicks: ${JSON.stringify(result)}`);
    const wrongClicks = judgeClicks(result);
    if (wrongClicks) fail(wrongClicks);

    state = await step(page.probe(), 'the state of the video');
    const before = sessions();
    for (const line of before) say(`a session ended before the page was closed: ${line}`);
    await step(page.close(), 'closing the page');
    page = null;
    const line = await until(SESSION_MS, () => sessions()[before.length]);
    if (line) say(line);
    const wrongSession = judgeSession(line, method);
    if (wrongSession) fail(wrongSession);
  } catch (e) {
    fail(e.message);
  }

  for (const problem of browser?.problems ?? []) fail(problem);
  if (failures.length) {
    if (page) state = await step(page.probe(), 'the state of the video').catch(() => state);
    say(`the video element and the connection: ${state ? JSON.stringify(state) : 'never seen'}`);
    say(`the connection text of the page: ${state?.connectionText || '(none shown)'}`);
    for (const note of browser?.notes ?? []) say(`page: ${note}`);
    if (page && !pictured) {
      const profiles = await step(deps.firewall(), 'the firewall').catch((e) => e.message);
      say(`Windows Firewall may be in the way if the connection never came up; profiles enabled: ${profiles}`);
    }
    say(`---- the host printed ----\n${host?.output() || '(nothing)'}\n---- end ----`);
    if (flash?.output()) say(`the flash window printed: ${flash.output()}`);
  }
  for (const part of [browser, flash, host]) {
    try {
      await part?.stop();
    } catch (e) {
      say(`could not clean up: ${e.message}`);
    }
  }
  return failures;
}

function freePort() {
  return new Promise((done, reject) => {
    const server = createServer();
    server.on('error', reject);
    server.listen(0, () => {
      const { port } = server.address();
      server.close(() => done(port));
    });
  });
}

/** Runs a script in Windows PowerShell and gives what it printed. */
function powershell(script) {
  // Encoded, so that no quoting on the way can change it.
  const encoded = Buffer.from(`$ErrorActionPreference = 'Stop'\n${script}`, 'utf16le').toString('base64');
  return new Promise((done, reject) => {
    execFile(
      'powershell.exe',
      ['-NoProfile', '-NonInteractive', '-EncodedCommand', encoded],
      { timeout: STEP_MS },
      (error, stdout, stderr) => (error ? reject(new Error(`PowerShell: ${stderr || error.message}`)) : done(stdout.trim())),
    );
  });
}

// Real pixels, as the program sees them, whatever the scaling of the display.
const FORMS = `
Add-Type -AssemblyName System.Windows.Forms
Add-Type -Namespace Tailremote -Name Dpi -MemberDefinition '[DllImport("user32.dll")] public static extern bool SetProcessDPIAware();'
[void][Tailremote.Dpi]::SetProcessDPIAware()
`;

async function twoNumbers(script) {
  const out = await powershell(`${FORMS}${script}`);
  const found = out.match(/^(-?\d+) (-?\d+)$/);
  if (!found) throw new Error(`PowerShell answered: ${out}`);
  return [Number(found[1]), Number(found[2])];
}

async function main() {
  const given = process.argv[2];
  if (!given) {
    console.error('Usage: node tools/windows-chrome.mjs <tailremote.exe>');
    process.exit(2);
  }
  const program = resolve(given);
  const clean = redactor([program, dirname(program), process.cwd(), homedir(), tmpdir(), userInfo().username, hostname()]);
  const say = (text) => console.log(clean(text));
  const chrome = findChrome();
  if (!existsSync(program) || !chrome) {
    say(!chrome ? 'FAIL: Chrome not found. Set CHROME.' : 'FAIL: the program is not there. Was it built?');
    process.exit(2);
  }
  const deps = {
    say,
    secret: clean.add,
    sleep: (ms) => new Promise((r) => setTimeout(r, ms)),
    now: () => performance.now(),
    startHost: async (method) =>
      startProcess(program, ['--port', String(await freePort()), '--capture', method, '--codec', 'h264']),
    startFlash: () => startProcess(program, ['flash']),
    startBrowser: async () => {
      const browser = browserFor(chrome);
      try {
        await within(browser.start(), CHROME_MS, 'starting Chrome');
      } catch (e) {
        await browser.stop();
        throw e;
      }
      return browser;
    },
    screenSize: async () => {
      const [width, height] = await twoNumbers(
        '$b = [System.Windows.Forms.Screen]::PrimaryScreen.Bounds; "$($b.Width) $($b.Height)"',
      );
      return { width, height };
    },
    pointer: async () => {
      const [x, y] = await twoNumbers('$p = [System.Windows.Forms.Cursor]::Position; "$($p.X) $($p.Y)"');
      return { x, y };
    },
    firewall: () => powershell('(Get-NetFirewallProfile | ForEach-Object { "$($_.Name) $($_.Enabled)" }) -join ", "'),
  };
  const failed = [];
  for (const method of METHODS) {
    for (const failure of await runRound(method, deps)) failed.push(`${method}: ${failure}`);
  }
  if (failed.length) {
    say(`FAIL windows-chrome:\n${failed.map((f) => `  ${f}`).join('\n')}`);
    process.exit(1);
  }
  say('windows-chrome: ok');
  process.exit(0);
}

if (process.argv[1] && import.meta.url === pathToFileURL(resolve(process.argv[1])).href) {
  main().catch((e) => {
    // Not the stack: it has the paths of this PC.
    console.error(`FAIL windows-chrome: ${redactor([process.cwd(), homedir(), tmpdir()])(e.message)}`);
    process.exit(1);
  });
}
