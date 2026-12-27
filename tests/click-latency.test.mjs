import test from 'node:test';
import assert from 'node:assert/strict';
import vm from 'node:vm';
import { readFileSync } from 'node:fs';

// tools/click-latency.js runs against a simulated page and a simulated clock. Nothing waits.
const source = readFileSync(new URL('../tools/click-latency.js', import.meta.url), 'utf8');

const BLACK = 10;
const WHITE = 245;
const PLAIN = () => ({ delay: 50 });

// Builds a page whose host answers each mousedown as `host(n)` says: `{ delay }` for a change
// that long after the click, `{ delay, grey: [ms before the change, ...] }` with pictures in
// between, `null` for a click that is lost.
function makePage({ host = PLAIN, luma = BLACK, seed = 1, videoWidth = 1280, hidden = false, noStage = false } = {}) {
  let now = 1000;
  let nextId = 1;
  const queue = []; // { at, id, fn, mine }
  const frameCallbacks = new Map();
  const downs = [];
  const ups = [];
  const logs = [];
  const errors = [];
  let listeners = 0;
  let clicks = 0;
  let truth = luma; // what the host shows now
  let presented = 0; // the video's count of presented frames

  const add = (fn, ms, mine) => {
    const id = nextId++;
    queue.push({ at: now + ms, id, fn, mine });
    return id;
  };
  const video = {
    videoWidth,
    videoHeight: 720,
    readyState: 4,
    paused: false,
    luma,
    getBoundingClientRect: () => ({ left: 100, top: 50, width: 1280, height: 720 }),
    requestVideoFrameCallback(fn) {
      const id = nextId++;
      frameCallbacks.set(id, fn);
      return id;
    },
    cancelVideoFrameCallback: (id) => frameCallbacks.delete(id),
  };
  // A new picture on the screen and the frame that reports it.
  const show = (value, at = now, skipped = 0) => {
    video.luma = value;
    presented += 1 + skipped;
    const callbacks = [...frameCallbacks.values()];
    frameCallbacks.clear();
    for (const fn of callbacks) fn(now + 4, { presentationTime: at, presentedFrames: presented });
  };
  const stage = {
    getBoundingClientRect: () => ({ left: 100, top: 50, width: 1280, height: 720 }),
    addEventListener: () => listeners++,
    dispatchEvent(event) {
      assert.equal(event.type, 'mousedown');
      downs.push({ at: now, ...event });
      const n = clicks++;
      const answer = host(n);
      if (!answer) return true;
      truth = truth === BLACK ? WHITE : BLACK;
      const target = truth;
      // A frame like the one before, which the browser reports after skipping some.
      if (answer.skipBefore) {
        const unchanged = target === BLACK ? WHITE : BLACK;
        add(() => show(unchanged, now, 1), answer.delay - answer.skipBefore, false);
      }
      for (const before of answer.grey ?? []) {
        add(() => show(100 + before), answer.delay - before, false);
      }
      add(() => show(target, answer.stale ? downs.at(-1).at - 1 : now, answer.jump ? 1 : 0), answer.delay, false);
      return true;
    },
  };
  const canvas = () => ({
    getContext: () => ({
      drawImage(source, ...args) {
        this.last = { args, luma: source.luma };
      },
      getImageData(x, y, w, h) {
        const data = new Uint8ClampedArray(w * h * 4).fill(this.last.luma);
        return { data };
      },
    }),
  });
  const context = vm.createContext({
    document: {
      visibilityState: hidden ? 'hidden' : 'visible',
      getElementById: (id) => (id === 'stage' && !noStage ? stage : id === 'screen' ? video : null),
      createElement: (name) => {
        assert.equal(name, 'canvas');
        return canvas();
      },
    },
    performance: { now: () => now },
    setTimeout: (fn, ms) => add(fn, ms, true),
    clearTimeout: (id) => {
      const i = queue.findIndex((t) => t.id === id);
      if (i >= 0) queue.splice(i, 1);
    },
    console: { log: (m) => logs.push(m), error: (m) => errors.push(m) },
    MouseEvent: class {
      constructor(type, init) {
        this.type = type;
        Object.assign(this, init);
      }
    },
    HTMLVideoElement: class {},
  });
  context.window = context;
  context.dispatchEvent = (event) => {
    assert.equal(event.type, 'mouseup');
    ups.push({ at: now, ...event });
    return true;
  };
  context.addEventListener = () => listeners++;
  // A fixed series of "random" numbers.
  let state = seed;
  vm.runInContext('Math', context).random = () => ((state = (state * 48271) % 2147483647) / 2147483647);

  // Runs the clock until the script's promise has settled.
  async function run() {
    let done = false;
    const promise = vm.runInContext(source, context);
    promise.then(() => (done = true), () => (done = true));
    while (!done) {
      await new Promise((resolve) => setImmediate(resolve));
      if (done) break;
      queue.sort((a, b) => a.at - b.at || a.id - b.id);
      const next = queue.shift();
      assert.ok(next, 'nothing is scheduled and the script has not ended');
      now = Math.max(now, next.at);
      next.fn();
    }
    // Objects of the script's realm have other prototypes than the test's.
    return JSON.parse(JSON.stringify(await promise));
  }
  const left = () => ({
    timers: queue.filter((t) => t.mine).length,
    frameCallbacks: frameCallbacks.size,
    listeners,
  });
  return { run, context, downs, ups, logs, errors, left, video, stage, setLuma: (v) => (video.luma = v), now: () => now };
}

// Nearest rank, the method of net/src/latency.rs.
function rank(values, percent) {
  const sorted = [...values].sort((a, b) => a - b);
  return sorted[Math.ceil((sorted.length * percent) / 100) - 1];
}

test('a constant delay is reported exactly, and the clicks are what the page needs', async () => {
  const page = makePage();
  const result = await page.run();
  assert.equal(result.count, 100);
  assert.equal(result.missed, 0);
  assert.equal(result.p50, 50);
  assert.equal(result.p95, 50);
  assert.equal(result.unclear, 0);
  assert.equal(result.jumped, 0);
  assert.deepEqual(result.values, Array(100).fill(50));
  // One object, printed once, that can be copied.
  assert.equal(page.logs.length, 1);
  assert.deepEqual(JSON.parse(page.logs[0]), result);

  assert.equal(page.downs.length, 100);
  assert.equal(page.ups.length, 100);
  for (const [i, down] of page.downs.entries()) {
    // The middle of #stage, a left button held down, as a mouse makes it.
    assert.equal(down.clientX, 100 + 640);
    assert.equal(down.clientY, 50 + 360);
    assert.equal(down.button, 0);
    assert.equal(down.buttons, 1);
    assert.equal(down.detail, 1);
    assert.equal(down.bubbles, true);
    const up = page.ups[i];
    assert.equal(up.at - down.at, 30);
    assert.equal(up.button, 0);
    assert.equal(up.buttons, 0);
    assert.equal(up.clientX, down.clientX);
    assert.equal(up.clientY, down.clientY);
    assert.equal(up.bubbles, true);
    if (i > 0) {
      const gap = down.at - page.downs[i - 1].at;
      assert.ok(gap >= 300 && gap <= 500, `gap ${gap}`);
    }
  }
  // The gaps are random, not all the same.
  assert.ok(new Set(page.downs.slice(1).map((d, i) => d.at - page.downs[i].at)).size > 20);
});

test('known varying delays give the right p50 and p95', async () => {
  // 1 to 100 ms in a mixed order.
  const delays = Array.from({ length: 100 }, (_, i) => ((i * 37) % 100) + 1);
  const page = makePage({ host: (n) => ({ delay: delays[n] }) });
  const result = await page.run();
  assert.deepEqual(result.values, delays);
  assert.equal(result.p50, rank(delays, 50));
  assert.equal(result.p95, rank(delays, 95));
  assert.equal(result.p50, 50);
  assert.equal(result.p95, 95);
});

test('a lost click is missed and does not disturb the others', async () => {
  const lost = new Set([0, 17, 18, 60]);
  const page = makePage({ host: (n) => (lost.has(n) ? null : { delay: 20 + (n % 7) }) });
  const result = await page.run();
  assert.equal(result.missed, 4);
  assert.equal(result.count, 96);
  assert.equal(result.count + result.missed, 100);
  const expected = Array.from({ length: 100 }, (_, n) => 20 + (n % 7)).filter((_, n) => !lost.has(n));
  assert.deepEqual(result.values, expected);
});

test('a change that comes after the wait is never counted, not for its click and not for the next', async () => {
  // The change of click 5 comes 350 ms later, of click 30 after 600 ms, of click 31 after 1100:
  // each is later than the next click would have been, and a change of that click would have
  // looked like a quick answer to the next one.
  const late = new Map([[5, 350], [30, 600], [31, 1100]]);
  const page = makePage({ host: (n) => ({ delay: late.get(n) ?? 60 }) });
  const result = await page.run();
  assert.equal(result.missed, 3);
  assert.equal(result.count, 97);
  assert.deepEqual(result.values, Array(97).fill(60));
  assert.equal(result.p50, 60);
});

test('a frame that was shown before the click is not an answer', async () => {
  const page = makePage({ host: (n) => ({ delay: 40, stale: n % 10 === 3 }) });
  const result = await page.run();
  assert.equal(result.missed, 10);
  assert.deepEqual(result.values, Array(90).fill(40));
});

test('grey at the start is refused and nothing is clicked', async () => {
  for (const grey of [128, 100, 190, 61]) {
    const page = makePage({ luma: grey });
    const result = await page.run();
    assert.match(result.refused, /neither black nor white/);
    assert.equal(page.downs.length, 0);
    assert.equal(page.errors.length, 1);
    assert.match(page.errors[0], /neither black nor white/);
    assert.deepEqual(page.left(), { timers: 0, frameCallbacks: 0, listeners: 0 });
  }
  // White at the start is as good as black.
  const page = makePage({ luma: WHITE });
  assert.equal((await page.run()).count, 100);
});

test('pictures between black and white are ignored', async () => {
  // Grey frames 12 and 6 ms before every change, and 30 ms before every tenth one.
  const page = makePage({ host: (n) => ({ delay: 55, grey: n % 10 === 0 ? [30, 12, 6] : [12, 6] }) });
  const result = await page.run();
  assert.equal(result.missed, 0);
  assert.deepEqual(result.values, Array(100).fill(55));
  // Every click had one before the clear picture: its time may be a frame late.
  assert.equal(result.unclear, 100);
});

test('clicks with an in-between picture or skipped frames before the answer are counted', async () => {
  const page = makePage({
    host: (n) => ({ delay: 40, grey: n % 10 === 0 ? [12] : [], jump: n % 4 === 1 }),
  });
  const result = await page.run();
  assert.equal(result.count, 100);
  assert.equal(result.unclear, 10);
  assert.equal(result.jumped, 25);
  assert.deepEqual(result.values, Array(100).fill(40));
});

test('a skip before an unchanged picture is not counted', async () => {
  const page = makePage({ host: () => ({ delay: 40, skipBefore: 10 }) });
  const result = await page.run();
  assert.equal(result.count, 100);
  assert.equal(result.jumped, 0);
  assert.deepEqual(result.values, Array(100).fill(40));
});

test('a second and a third run work, and nothing is left behind', async () => {
  const page = makePage();
  const before = Object.keys(page.context).sort();
  const firstValues = [];
  for (let round = 0; round < 3; round++) {
    const result = await page.run();
    assert.equal(result.count, 100, `round ${round}`);
    assert.equal(result.p50, 50);
    firstValues.push(result.values.length);
    assert.deepEqual(Object.keys(page.context).sort(), before, 'a global was left');
    assert.deepEqual(page.left(), { timers: 0, frameCallbacks: 0, listeners: 0 });
    assert.deepEqual(Object.getOwnPropertySymbols(page.stage), []);
  }
  assert.equal(page.downs.length, 300);
  // The simulated clock goes on after the end: no timer of the script fires.
  const quiet = page.now();
  assert.ok(quiet > 1000);
});

test('it refuses with a clear message where it cannot work', async () => {
  const cases = [
    [{ noStage: true }, /#stage/],
    [{ videoWidth: 0 }, /no picture/],
    [{ hidden: true }, /visible/],
  ];
  for (const [options, message] of cases) {
    const page = makePage(options);
    const result = await page.run();
    assert.match(result.refused, message);
    assert.equal(page.downs.length, 0);
    assert.equal(page.errors.length, 1);
    assert.deepEqual(page.left(), { timers: 0, frameCallbacks: 0, listeners: 0 });
  }
  // A host that never answers: it gives up after a few clicks instead of measuring nothing.
  const page = makePage({ host: () => null });
  const result = await page.run();
  assert.match(result.refused, /did not change/);
  assert.ok(page.downs.length <= 6, `${page.downs.length} clicks`);
  assert.deepEqual(page.left(), { timers: 0, frameCallbacks: 0, listeners: 0 });
});

test('two runs at the same time are refused', async () => {
  const page = makePage();
  const first = page.run();
  const second = vm.runInContext(source, page.context);
  assert.match((await second).refused, /already running/);
  assert.equal((await first).count, 100);
  assert.equal(page.downs.length, 100);
});
