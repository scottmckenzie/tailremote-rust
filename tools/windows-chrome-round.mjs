// One round of tools/windows-chrome.mjs: one capture method from the start of the program to
// the end of its session. Everything outside it (Windows, the program, Chrome) is handed in, so
// that tests can stand in for it.
import { spawn } from 'node:child_process';
import { readFileSync } from 'node:fs';
import { START_MS, newChrome, stopChild } from './chrome.mjs';

const PLACES = [0.1, 0.9, 0.5]; // along both sides of the screen; the middle last, where the pointer starts
const POINTER_OFF = 2; // pixels
const CLICKS_WANTED = 60;
const REPAINT_MS = 3000; // the flash window repaints itself for 2 s
// Hang guards, not judgements of speed.
const LINK_MS = 30000;
const CHROME_MS = 30000;
const PICTURE_MS = 60000;
const PLACE_MS = 15000;
// About 45 s when every click is answered, and 90 s when only just enough of them are. Both
// rounds must fit into the step's limit even when something hangs in each.
const CLICK_TEST_MS = 120000;
const SESSION_MS = 30000;
export const STEP_MS = 30000;
// What the program says on a machine whose graphics card cannot encode, like GitHub's.
const EXPECTED_PROBLEM = 'this graphics card has no video support, so it cannot encode in hardware';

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

/**
 * Whether the page has sized the picture: it fits it into the stage when it learns the size of
 * the video, and until then the box of #screen is empty or whatever the style sheet makes it.
 */
export function laidOut({ stage, screen, videoWidth, videoHeight }) {
  if (!(screen.width > 0 && screen.height > 0 && videoWidth > 0 && videoHeight > 0)) return false;
  const shaped = Math.abs(screen.width * videoHeight - screen.height * videoWidth) <= Math.max(videoWidth, videoHeight);
  const across = Math.abs(screen.width - stage.width) < 1 || Math.abs(screen.height - stage.height) < 1;
  return shaped && across;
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
  const problem = line.match(/, last problem: (.*)$/)?.[1];
  if (problem !== undefined && problem !== EXPECTED_PROBLEM) return `the session ended with a problem: ${problem}`;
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
    if (!(await stopChild(child, 5000))) throw new Error(`process ${child.pid} did not end`);
    process.off('exit', last);
  };
  return { output: () => text, exited, stop };
}

export function within(promise, ms, what) {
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
      boxes: () =>
        evaluate(`(() => { const video = document.getElementById('screen');
          const box = (e) => e.getBoundingClientRect().toJSON();
          return { stage: box(document.getElementById('stage')), screen: box(video),
            videoWidth: video.videoWidth, videoHeight: video.videoHeight }; })()`),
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
    errors: browser.errors,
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

    // Kept before it is started, so that what a failed start printed can be shown.
    browser = deps.newBrowser();
    const starting = now();
    // Longer than Chrome's own limit, whose message says more.
    await step(browser.start(), 'starting Chrome', START_MS + 10000);
    say(`Chrome started in ${((now() - starting) / 1000).toFixed(1)} s`);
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

    for (const want of targets(size)) {
      let boxes;
      let aimed;
      let got = null;
      const atEdge = () => {
        const { x, y } = aimed.expected;
        return x <= 0 || y <= 0 || x >= size.width - 1 || y >= size.height - 1;
      };
      const arrived = await until(PLACE_MS, async () => {
        // Measured each time, and only once the page has sized the picture.
        boxes = await step(page.boxes(), 'where the picture is');
        aimed = laidOut(boxes) ? aim(boxes.screen, size, want) : null;
        if (!aimed) return false;
        // No place is meant to be there, and a pointer stuck at an edge would pass for it.
        if (atEdge()) return true;
        // Again each time: the first may come before the page can send. The page itself drops a
        // movement to where it has sent one.
        await step(page.move(aimed.client), 'moving the mouse');
        got = await step(deps.pointer(), "Windows' pointer");
        return !judgePointer(aimed.expected, got);
      });
      const measured = `boxes: ${JSON.stringify(boxes)}`;
      if (!aimed) fail(`the page never sized the picture; ${measured}`);
      else if (atEdge()) {
        const { x, y } = aimed.expected;
        fail(`the place ${want.x},${want.y} comes out at the edge of the screen (${x},${y}); ${measured}`);
      } else if (arrived) {
        say(`mouse to ${aimed.expected.x},${aimed.expected.y}: Windows has the pointer at ${got.x},${got.y}`);
      } else {
        const there = await step(page.at(aimed.client), 'the element');
        fail(`${judgePointer(aimed.expected, got)}; the page has ${there} at that point`);
      }
    }

    const result = await step(page.clickTest(), 'the click test', CLICK_TEST_MS);
    say(`clicks: ${JSON.stringify(result)}`);
    const wrongClicks = judgeClicks(result);
    if (wrongClicks) fail(wrongClicks);

    state = await step(page.probe(), 'the state of the video');
    const before = sessions();
    for (const line of before) fail(`a session ended before the page was closed: ${line.trim()}`);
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
  // Read while the browser is still there.
  if (failures.length && page) state = await step(page.probe(), 'the state of the video').catch(() => state);
  // Before the report, so that a program that does not stop is a failure like any other.
  for (const [name, program] of [['the flash window', flash], ['the host', host]]) {
    try {
      await program?.stop();
    } catch (e) {
      fail(`${name} did not stop: ${e.message}`);
    }
  }
  if (failures.length) {
    say(`the video element and the connection: ${state ? JSON.stringify(state) : 'never seen'}`);
    say(`the connection text of the page: ${state?.connectionText || '(none shown)'}`);
    for (const note of browser?.notes ?? []) say(`page: ${note}`);
    const chromes = browser?.errors() ?? [];
    if (chromes.length) say(`---- Chrome printed (last lines) ----\n${chromes.join('\n')}\n---- end ----`);
    if (page && !pictured) {
      const profiles = await step(deps.firewall(), 'the firewall').catch((e) => e.message);
      say(`Windows Firewall may be in the way if the connection never came up; profiles enabled: ${profiles}`);
    }
    say(`---- the host printed ----\n${host?.output() || '(nothing)'}\n---- end ----`);
    if (flash?.output()) say(`the flash window printed: ${flash.output()}`);
  }
  try {
    await browser?.stop();
  } catch (e) {
    // Chrome is not what is tested here.
    say(`could not clean up Chrome: ${e.message}`);
  }
  // The workflow looks for this line of each method: a log without it must not pass.
  say(`round ${method} done: ${failures.length} failed`);
  return failures;
}
