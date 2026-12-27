// Drives a headless Chrome through the DevTools protocol, for tools/chrome-smoke.mjs and
// tools/windows-chrome.mjs.
import { spawn, spawnSync } from 'node:child_process';
import { existsSync, mkdtempSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';

// How long Chrome may take to report its DevTools address. A hang guard: its first start on a
// fresh Windows machine has taken more than 15 s.
export const START_MS = 60000;
const KEPT_LINES = 20; // of Chrome's error output, to say why it failed

const WINDOWS_CHROME = 'C:\\Program Files\\Google\\Chrome\\Application\\chrome.exe';

/** `CHROME` wins; else the usual place of the system. Null when there is none. */
export function findChrome({
  env = process.env,
  platform = process.platform,
  exists = existsSync,
  onPath = (name) => spawnSync('which', [name], { stdio: 'ignore' }).status === 0,
} = {}) {
  if (env.CHROME) return env.CHROME;
  if (platform === 'win32') return exists(WINDOWS_CHROME) ? WINDOWS_CHROME : null;
  return ['google-chrome-stable', 'google-chrome'].find((name) => onPath(name)) ?? null;
}

/**
 * Ends a child process and waits for that: after `grace` ms by force, and after as long again
 * not at all. False when it is still there.
 */
export function stopChild(child, grace) {
  const ended = () => child.exitCode !== null || child.signalCode !== null;
  if (ended()) return Promise.resolve(true);
  return new Promise((resolve) => {
    let force;
    let giveUp;
    const done = (gone) => {
      clearTimeout(force);
      clearTimeout(giveUp);
      child.off('exit', onExit);
      resolve(gone);
    };
    const onExit = () => done(true);
    child.once('exit', onExit);
    child.kill();
    force = setTimeout(() => child.kill('SIGKILL'), grace);
    giveUp = setTimeout(() => done(false), 2 * grace);
  });
}

/**
 * A Chrome with a profile folder of its own. Call `stop` however `start` ended: it ends the
 * process and removes the folder.
 */
export function newChrome(chrome, { startMs = START_MS } = {}) {
  const profile = mkdtempSync(join(tmpdir(), 'tailremote-chrome-'));
  let child;
  let ws;
  const pending = new Map();
  let nextId = 1;
  const problems = []; // uncaught page exceptions
  const notes = []; // console errors and log errors
  // Whole lines, so that nothing is cut where the filter would no longer know it.
  const printed = [];
  let unfinished = '';
  const errors = () => [...printed, ...(unfinished ? [unfinished] : [])].slice(-KEPT_LINES);

  function send(method, params = {}, sessionId) {
    return new Promise((resolve, reject) => {
      const id = nextId++;
      pending.set(id, { resolve, reject });
      ws.send(JSON.stringify({ id, method, params, sessionId }));
    });
  }

  function readPort() {
    // Chrome prints "DevTools listening on ws://127.0.0.1:PORT/devtools/browser/ID" to stderr.
    return new Promise((resolve, reject) => {
      let text = '';
      const timer = setTimeout(
        () => reject(new Error(`Chrome did not report its DevTools address after ${startMs / 1000} s`)),
        startMs,
      );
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

  async function start() {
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
    child.stderr.setEncoding('utf8');
    child.stderr.on('data', (d) => {
      const lines = (unfinished + d).split(/\r?\n/);
      unfinished = lines.pop();
      printed.push(...lines);
      printed.splice(0, printed.length - KEPT_LINES);
    });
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
  }

  /**
   * Opens `url` in a new tab. `prepare` runs before the page loads. `errorText` is set when
   * the page did not load.
   */
  async function open(url, prepare) {
    const { targetId } = await send('Target.createTarget', { url: 'about:blank' });
    const { sessionId } = await send('Target.attachToTarget', { targetId, flatten: true });
    const inPage = (method, params) => send(method, params, sessionId);
    await inPage('Runtime.enable');
    await inPage('Log.enable');
    await inPage('Page.enable');
    await prepare?.(inPage);
    const { errorText } = await inPage('Page.navigate', { url });
    return { send: inPage, errorText, close: () => send('Target.closeTarget', { targetId }) };
  }

  async function stop() {
    try {
      ws?.close();
    } catch {}
    if (child && child.exitCode === null) {
      // On Windows a signal ends only the first process, and the others keep the profile open.
      if (process.platform === 'win32') {
        spawnSync('taskkill', ['/T', '/F', '/PID', String(child.pid)], { stdio: 'ignore', timeout: 10000 });
      }
      await stopChild(child, 3000);
    }
    rmSync(profile, { recursive: true, force: true, maxRetries: 5, retryDelay: 200 });
  }

  return { start, open, stop, errors, problems, notes };
}
