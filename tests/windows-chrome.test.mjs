import test from 'node:test';
import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { chmodSync, mkdtempSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir, userInfo } from 'node:os';
import { join } from 'node:path';
import { START_MS, findChrome, newChrome, stopChild } from '../tools/chrome.mjs';
import {
  redactor, findLink, targets, aim, laidOut, judgeSize, judgePointer, judgeClicks, judgeSession,
  runRound, startProcess,
} from '../tools/windows-chrome-round.mjs';

// The logic of tools/windows-chrome.mjs, with stand-ins for Windows, the program and Chrome.
const TOKEN = 'Zm9vYmFyLXRva2VuLTEyMw';
const OUTPUT = `tailremote 0.1.0 is listening on port 5001.
Open one of these links in a browser:
  http://127.0.0.1:5001/?token=${TOKEN}
  http://10.1.0.4:5001/?token=${TOKEN}
  http://172.20.0.1:5001/?token=${TOKEN}
A link works once. Restarting tailremote gives a new one.
`;
const ENDED = (capture, encoder = 'H264 Encoder MFT') =>
  `    12.0s session ab12 ended, whole session of 9.0 s, 120 frames: 13.3 fps, dropped 0, ` +
  `estimate 9.0 Mbps, codec H264, encoder ${encoder}, 1 picture at a time, capture ${capture}`;
const EXPECTED = 'this graphics card has no video support, so it cannot encode in hardware';
const CLICKS = { count: 100, missed: 0, p50: 40, p95: 60, values: [] };

test('Chrome: CHROME wins, then the known places of each system', () => {
  const here = 'C:\\Program Files\\Google\\Chrome\\Application\\chrome.exe';
  assert.equal(findChrome({ env: { CHROME: 'mine' }, platform: 'win32', exists: () => true }), 'mine');
  assert.equal(findChrome({ env: {}, platform: 'win32', exists: (p) => p === here }), here);
  assert.equal(findChrome({ env: {}, platform: 'win32', exists: () => false }), null);
  assert.equal(findChrome({ env: {}, platform: 'linux', onPath: (n) => n === 'google-chrome' }), 'google-chrome');
  assert.equal(findChrome({ env: {}, platform: 'linux', onPath: () => false }), null);
});

test('the link with the LAN address is read, and only from complete lines', () => {
  assert.equal(findLink(OUTPUT).url, `http://10.1.0.4:5001/?token=${TOKEN}`);
  assert.equal(findLink(OUTPUT.replace(/\n/g, '\r\n')).url, `http://10.1.0.4:5001/?token=${TOKEN}`);
  assert.equal(findLink(OUTPUT).token, TOKEN);
  // Half a token must not be used, and the list is only complete with the line after it.
  assert.equal(findLink(OUTPUT.slice(0, OUTPUT.indexOf('A link') - 5)), null);
  // Loopback alone is no LAN address.
  const own = findLink(`  http://127.0.0.1:5001/?token=${TOKEN}\nA link works once.\n`);
  assert.equal(own.url, null);
});

test('nothing printed holds the token, the user or the path of the program', () => {
  const clean = redactor(['D:\\a\\secretdir\\target\\quick', 'C:\\Users\\someone', 'someone']);
  clean.add(TOKEN);
  const text = clean(
    `${OUTPUT}log error: http://10.1.0.4:5001/?token=other123&x=1 and bare ${TOKEN}\n` +
      'cannot open D:\\a\\secretdir\\target\\quick\\tailremote-report.txt, d:/a/secretdir/target/quick/x, ' +
      'C:\\Users\\SomeOne\\AppData\\y',
  );
  assert.ok(!text.includes(TOKEN) && !text.includes('other123'), text);
  assert.ok(!/someone/i.test(text), text);
  assert.ok(!/secretdir/i.test(text), text);
  assert.ok(text.includes('http://10.1.0.4:5001/?token=<hidden>&x=1'), text);
});

test('the three places are near two opposite corners and the middle', () => {
  const places = targets({ width: 1024, height: 768 });
  assert.deepEqual(places, [{ x: 102, y: 77 }, { x: 921, y: 690 }, { x: 512, y: 384 }]);
});

test('the point on the page and the pixel the host will make of it agree', () => {
  const size = { width: 1024, height: 768 };
  for (const frame of [
    { left: 0, top: 0, width: 1024, height: 768 },
    { left: 13.5, top: 0, width: 800, height: 600 },
  ]) {
    for (const want of targets(size)) {
      const { client, expected } = aim(frame, size, want);
      assert.ok(Number.isInteger(client.x) && Number.isInteger(client.y));
      // As the page and then the host compute it.
      const x = (client.x - frame.left) / (frame.width - 1);
      const y = (client.y - frame.top) / (frame.height - 1);
      assert.deepEqual(expected, { x: Math.round(x * 1023), y: Math.round(y * 767) });
      assert.ok(Math.abs(expected.x - want.x) <= 2 && Math.abs(expected.y - want.y) <= 2);
    }
  }
});

test('what is judged', () => {
  const screen = { width: 1024, height: 768 };
  assert.equal(judgeSize({ videoWidth: 1024, videoHeight: 768 }, screen), null);
  assert.match(judgeSize({ videoWidth: 800, videoHeight: 600 }, screen), /800x600.*1024x768/);

  const want = { x: 100, y: 100 };
  assert.equal(judgePointer(want, { x: 102, y: 98 }), null);
  assert.match(judgePointer(want, { x: 103, y: 100 }), /103,100/);
  assert.match(judgePointer(want, { x: 100, y: 97 }), /100,97/);
  assert.match(judgePointer(want, null), /not known/);

  assert.equal(judgeClicks({ ...CLICKS, count: 60, missed: 40 }), null);
  assert.match(judgeClicks({ ...CLICKS, count: 59, missed: 41 }), /59 of 100/);
  assert.match(judgeClicks({ refused: 'no picture' }), /refused: no picture/);
  assert.match(judgeClicks(undefined), /no result/);
  // A slow machine is no fault.
  assert.equal(judgeClicks({ ...CLICKS, p50: 900, p95: 2000 }), null);

  assert.equal(judgeSession(ENDED('wgc'), 'wgc'), null);
  assert.match(judgeSession(ENDED('dxgi'), 'wgc'), /capture wgc/);
  assert.match(judgeSession(ENDED('wgc', 'NVIDIA H.264 Encoder MFT'), 'wgc'), /software/);
  assert.match(judgeSession(undefined, 'wgc'), /no line/);
  assert.equal(judgeSession(`${ENDED('wgc')}, last problem: ${EXPECTED}`, 'wgc'), null);
  assert.match(judgeSession(`${ENDED('wgc')}, last problem: encoder lost`, 'wgc'), /encoder lost/);
  assert.match(judgeSession(`${ENDED('wgc')}, last problem: ${EXPECTED} and more`, 'wgc'), /and more/);
});

test('the box of the picture counts only once the page has sized it', () => {
  const stage = { left: 0, top: 0, width: 1024, height: 768 };
  const video = (width, height, left = 0, top = 0) => ({ left, top, width, height });
  const size = { videoWidth: 640, videoHeight: 360 };
  assert.equal(laidOut({ stage, screen: video(1024, 576, 0, 96), ...size }), true);
  // Before the page has sized it, and as the style sheet alone would have it.
  assert.equal(laidOut({ stage, screen: video(0, 0), ...size }), false);
  assert.equal(laidOut({ stage, screen: video(1024, 768), ...size }), false);
  // The shape is right, but it does not reach across the stage.
  assert.equal(laidOut({ stage, screen: video(640, 360), ...size }), false);
});

const BOX = { left: 0, top: 0, width: 1024, height: 768 };
const boxes = (screen, stage = BOX) => ({ stage, screen, videoWidth: 1024, videoHeight: 768 });
const UNSIZED = boxes({ left: 0, top: 0, width: 0, height: 0 });

// Everything a round touches. `faults` breaks one part of it.
function world(faults = {}) {
  const said = [];
  const stopped = [];
  let pointer = { x: 512, y: 384 };
  let hostOutput = OUTPUT;
  let clock = 0;
  let unsized = faults.unsizedFor ?? 0;
  const size = { width: 1024, height: 768 };
  const proc = (name) => ({
    output: () => (name === 'host' ? hostOutput : ''),
    exited: () => (faults.exits === name ? 3 : null),
    stop: async () => {
      if (faults.stuck === name) throw new Error('process 42 did not end');
      stopped.push(name);
    },
  });
  const page = {
    probe: async () => faults.probe ?? {
      videoWidth: size.width, videoHeight: size.height, readyState: 4, connectionShown: false, connectionText: '',
    },
    boxes: async () => (unsized-- > 0 ? UNSIZED : faults.boxes ?? boxes(BOX)),
    at: async () => 'div#stage (inside the stage)',
    move: async ({ x, y }) => {
      if (!faults.deaf) pointer = { x, y };
    },
    clickTest: async () => {
      if (faults.clickThrows) throw new Error('boom in the page');
      return faults.clicks ?? CLICKS;
    },
    close: async () => {
      if (!faults.silent) hostOutput += `${faults.ended ?? ENDED('wgc')}\n`;
    },
  };
  const deps = {
    say: (text) => said.push(text),
    startHost: async () => {
      hostOutput = faults.early ? `${OUTPUT}${ENDED('wgc')}\n` : OUTPUT;
      return proc('host');
    },
    startFlash: async () => proc('flash'),
    newBrowser: () => ({
      start: async () => {
        clock += faults.startTakes ?? 0;
        if (faults.noStart) throw new Error(faults.noStart);
      },
      errors: () => ['[1:2] something from Chrome', 'and its last line'],
      open: async (url) => {
        clock += 1000;
        assert.equal(url, `http://10.1.0.4:5001/?token=${TOKEN}`);
        if (faults.open) throw new Error(faults.open);
        return page;
      },
      problems: faults.problems ?? [],
      notes: [],
      stop: async () => void stopped.push('browser'),
    }),
    screenSize: async () => size,
    pointer: async () => pointer,
    sleep: async (ms) => void (clock += ms),
    now: () => clock,
    secret: () => {},
    firewall: async () => 'Domain True, Public True',
  };
  return { deps, said, stopped };
}

test('a good round: nothing fails, everything is stopped', async () => {
  const { deps, said, stopped } = world();
  assert.deepEqual(await runRound('wgc', deps), []);
  assert.deepEqual(stopped.sort(), ['browser', 'flash', 'host']);
  const all = said.join('\n');
  assert.match(all, /first picture/);
  assert.match(all, /"count":100/);
  assert.match(all, /session ab12 ended/);
  assert.doesNotMatch(all, /the host printed/);
  assert.match(all, /^round wgc done: 0 failed$/m);
});

test('each thing that is judged fails the round, which still stops everything', async () => {
  const cases = [
    [{ probe: { videoWidth: 0, readyState: 0, connectionShown: true, connectionText: 'Connecting' } }, /no picture/],
    [{ probe: { videoWidth: 800, videoHeight: 600, readyState: 4, connectionShown: false } }, /800x600/],
    [{ deaf: true }, /pointer/],
    [{ clicks: { refused: 'grey' } }, /refused: grey/],
    [{ clicks: { ...CLICKS, count: 10, missed: 90 } }, /10 of 100/],
    [{ clickThrows: true }, /boom in the page/],
    [{ problems: ['page exception: bad'] }, /page exception: bad/],
    [{ silent: true }, /no line about the session/],
    [{ ended: ENDED('dxgi') }, /capture wgc/],
    [{ open: 'net::ERR_CONNECTION_TIMED_OUT' }, /ERR_CONNECTION_TIMED_OUT/],
    [{ exits: 'host' }, /ended by itself/],
    [{ exits: 'flash' }, /flash window ended/],
    [{ early: true }, /ended before the page was closed/],
    [{ noStart: 'Chrome did not report its DevTools address' }, /DevTools address/],
    [{ ended: `${ENDED('wgc')}, last problem: encoder lost` }, /encoder lost/],
    [{ boxes: UNSIZED }, /never sized.*"width":0/],
    [{ boxes: boxes({ ...BOX, width: 4, height: 3 }, { ...BOX, width: 4, height: 3 }) }, /edge of the screen.*"width":4/],
  ];
  for (const [faults, message] of cases) {
    const { deps, said, stopped } = world(faults);
    const failures = await runRound('wgc', deps);
    assert.match(failures.join('\n'), message, JSON.stringify(faults));
    assert.ok(stopped.includes('host'), JSON.stringify(faults));
    // Where Chrome was started at all.
    if (!faults.exits) assert.match(said.join('\n'), /Chrome printed[^]*and its last line/, JSON.stringify(faults));
    // A failure comes with what explains it.
    assert.match(said.join('\n'), /the host printed/, JSON.stringify(faults));
  }
  const { deps, said, stopped } = world({ probe: { videoWidth: 0, connectionShown: true, connectionText: 'Connecting' } });
  await runRound('wgc', deps);
  assert.deepEqual(stopped.sort(), ['browser', 'flash', 'host']);
  assert.match(said.join('\n'), /Connecting/);
  assert.match(said.join('\n'), /Firewall/);
});

test('a program that does not stop fails the round, and the rest is still stopped', async () => {
  for (const [stuck, message] of [['host', /the host did not stop.*42/], ['flash', /the flash window did not stop.*42/]]) {
    const { deps, said, stopped } = world({ stuck });
    const failures = await runRound('wgc', deps);
    assert.match(failures.join('\n'), message);
    assert.equal(stopped.length, 2);
    assert.match(said.join('\n'), /^round wgc done: 1 failed$/m);
  }
});

test('the time Chrome takes to start is printed, and is not counted to the first picture', async () => {
  const { deps, said } = world({ startTakes: 40000 });
  assert.deepEqual(await runRound('wgc', deps), []);
  assert.match(said.join('\n'), /^Chrome started in 40\.0 s$/m);
  assert.match(said.join('\n'), /^first picture 1\.0 s after opening the page/m);
  assert.doesNotMatch(said.join('\n'), /Chrome printed/);
});

test('the box is waited for, not read once: the page sizes it after the video has its size', async () => {
  const { deps, said } = world({ unsizedFor: 5 });
  assert.deepEqual(await runRound('wgc', deps), []);
  assert.match(said.join('\n'), /mouse to 102,77[^]*mouse to 921,690[^]*mouse to 512,384/);
});

test('the page that takes this machine for its own is named', async () => {
  const { deps, said } = world({
    probe: { videoWidth: 0, connectionShown: true, connectionText: 'This is your own desktop. Choose another.' },
  });
  await runRound('wgc', deps);
  assert.match(said.join('\n'), /takes this machine for its own/);
});

test('a real process is read while it runs and is gone after stop', async () => {
  const code = `console.log('ready'); console.error('warned'); setInterval(() => {}, 1000)`;
  const proc = await startProcess(process.execPath, ['-e', code]);
  const end = Date.now() + 10000;
  while (!(proc.output().includes('ready') && proc.output().includes('warned')) && Date.now() < end) {
    await new Promise((r) => setTimeout(r, 20));
  }
  assert.match(proc.output(), /ready/);
  assert.match(proc.output(), /warned/);
  assert.equal(proc.exited(), null);
  await proc.stop();
  assert.notEqual(proc.exited(), null);
  await assert.rejects(startProcess('/nonexistent/program', []), /cannot start/);
});

test('stopping a process gives up on one that will not end', async () => {
  const signals = [];
  const stuck = { exitCode: null, signalCode: null, kill: (s) => signals.push(s ?? 'SIGTERM'), once: () => {}, off: () => {} };
  assert.equal(await stopChild(stuck, 20), false);
  assert.deepEqual(signals, ['SIGTERM', 'SIGKILL']);
  assert.equal(await stopChild({ ...stuck, exitCode: 0 }, 20), true);
});

// The command itself, on Linux, where there is no PowerShell: each round fails at its first step.
const command = (args, more = []) =>
  spawnSync(process.execPath, [...more, 'tools/windows-chrome.mjs', ...args], {
    cwd: new URL('..', import.meta.url),
    env: { ...process.env, CHROME: 'no-chrome' },
    encoding: 'utf8',
    timeout: 30000,
  });
const notLinux = process.platform === 'win32';
const root = new URL('..', import.meta.url).pathname.replace(/\/$/, '');

test('the command runs both rounds and says so', { skip: notLinux }, () => {
  const run = command([process.execPath]);
  const out = run.stdout + run.stderr;
  assert.equal(run.status, 1, out);
  assert.match(out, /^windows-chrome: testing the \S+ build$/m);
  assert.match(out, /^FAIL windows-chrome \(\S+ build\):$/m);
  assert.match(out, /^round wgc done: 1 failed$/m);
  assert.match(out, /^round dxgi done: 1 failed$/m);
  assert.match(out, /PowerShell/);
});

test('an error that nothing catches is filtered like all other output', { skip: notLinux }, () => {
  // Throws from an event, once the command has its handlers in place.
  const throwing = `process.on('newListener', (name) => { if (name === 'uncaughtException') process.nextTick(() => {
    throw new Error('boom in ' + process.cwd() + '/x by ' + process.env.HOME + ' token=' + 'abcdef'.repeat(2)); }); });`;
  const run = command([process.execPath], ['--import', `data:text/javascript,${encodeURIComponent(throwing)}`]);
  const out = run.stdout + run.stderr;
  assert.equal(run.status, 1, out);
  assert.match(out, /FAIL windows-chrome:.*boom in <hidden>/);
  assert.ok(!out.includes(root) && !out.includes(process.env.HOME) && !out.includes('abcdefabcdef'), out);
  assert.ok(!out.toLowerCase().includes(userInfo().username.toLowerCase()), out);
});

// A stand-in for Chrome: prints some lines, after `late` ms its DevTools address, and answers
// the opening of the WebSocket there.
function lateChrome(late) {
  const folder = mkdtempSync(join(tmpdir(), 'tailremote-stand-in-'));
  const path = join(folder, 'chrome.cjs');
  writeFileSync(path, `#!${process.execPath}
const server = require('node:http').createServer();
server.on('upgrade', (request, socket) => {
  const accept = require('node:crypto').createHash('sha1')
    .update(request.headers['sec-websocket-key'] + '258EAFA5-E914-47DA-95CA-C5AB0DC85B11').digest('base64');
  socket.write('HTTP/1.1 101 Switching Protocols\\r\\nUpgrade: websocket\\r\\nConnection: Upgrade\\r\\nSec-WebSocket-Accept: ' + accept + '\\r\\n\\r\\n');
});
for (let i = 1; i <= 30; i++) console.error('line ' + i);
server.listen(0, () => setTimeout(() => console.error('DevTools listening on ws://127.0.0.1:' + server.address().port + '/x'), ${late}));
`);
  chmodSync(path, 0o755);
  return { path, remove: () => rmSync(folder, { recursive: true, force: true }) };
}

test('a Chrome that is slow to start is waited for, one that stays silent is not for ever', { skip: notLinux }, async () => {
  assert.equal(START_MS, 60000);
  // The limit of the silent one also has to cover Node starting on a slow machine.
  for (const [late, startMs, message] of [[500, 20000, null], [20000, 5000, /DevTools address after 5 s/]]) {
    const stand = lateChrome(late);
    const browser = newChrome(stand.path, { startMs });
    try {
      if (message) await assert.rejects(browser.start(), message);
      else await browser.start();
      // The last lines only, to tell a fault from slowness.
      const lines = browser.errors();
      assert.ok(lines.includes('line 30') && !lines.includes('line 1'), lines.join());
      assert.ok(lines.length <= 20);
    } finally {
      await browser.stop();
      stand.remove();
    }
  }
});
