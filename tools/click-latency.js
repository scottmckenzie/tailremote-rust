// Measures the delay from a click to the changed picture, as the viewer sees it.
//
// 1. On the PC: run `tailremote flash` (a black window; it turns white or black on each left
//    click) and leave it in front, over the whole screen. Touch neither mouse nor keyboard
//    from here on.
// 2. In the browser: open the viewer page of the host, wait for the picture, open the console,
//    paste this whole file and press Enter. It takes about 45 s.
// 3. Copy the JSON line it prints. It has count, missed (clicks without a clear answer), p50 and
//    p95 in milliseconds, and every value. Two more counts say how sure the times are: `unclear`
//    is the number of answered clicks in which a picture between black and white came before the
//    clear one, and `jumped` those in which the browser skipped presented frames directly
//    before the answer. In both the time can be one frame late. Many of them make a run less reliable.
//
// It clicks 100 times in the middle of #stage, as a mouse does: mousedown, and 30 ms later
// mouseup. The delay is the time the changed picture was presented, as the browser reports it
// (requestVideoFrameCallback), minus the time just before the mousedown, both on the clock of
// performance.now(). Pictures that are neither black nor white are ignored.
(async () => {
  const CLICKS = 100;
  const HOLD_MS = 30; // mousedown to mouseup
  const GAP_MS = [300, 500]; // click to click
  const WAIT_MS = 250; // the longest wait for a change; shorter than the shortest gap
  const SETTLE_MS = 1000; // after a missed click, so that a late change cannot count for the next
  const GIVE_UP = 5; // clicks in a row without a change at the start
  const DARK = 60; // brightness (0 to 255) up to here is black, from LIGHT on it is white,
  const LIGHT = 195; // and what lies between is no clear picture
  const SIZE = 16; // pixels of the centre that are looked at
  const busy = Symbol.for('tailremote.click-latency');

  const refuse = (message) => {
    console.error(`click-latency: ${message}`);
    return { refused: message };
  };
  const stage = document.getElementById('stage');
  const video = document.getElementById('screen');
  if (!stage || !video) return refuse('this page has no #stage and #screen. Open the viewer page of a host.');
  if (stage[busy]) return refuse('it is already running on this page.');
  if (typeof video.requestVideoFrameCallback !== 'function') {
    return refuse('this browser has no requestVideoFrameCallback. Use a current Chrome, Edge, Firefox or Safari.');
  }
  if (document.visibilityState !== 'visible') return refuse('the tab must be visible. Bring it to the front.');
  if (!video.videoWidth || video.readyState < 2 || video.paused) {
    return refuse('there is no picture yet. Wait until the viewer shows the screen, then run it again.');
  }
  const box = stage.getBoundingClientRect();
  const picture = video.getBoundingClientRect();
  const x = box.left + box.width / 2;
  const y = box.top + box.height / 2;
  if (!(box.width > 0 && box.height > 0) || x < picture.left || x > picture.right || y < picture.top || y > picture.bottom) {
    return refuse('the middle of the stage is outside the picture, so the page would ignore the clicks. Reset the zoom.');
  }

  // A small copy of the centre of the picture, and its brightness (BT.709).
  const canvas = document.createElement('canvas');
  canvas.width = canvas.height = SIZE;
  const draw = canvas.getContext('2d', { willReadFrequently: true });
  const brightness = () => {
    draw.drawImage(video, video.videoWidth / 2 - SIZE / 2, video.videoHeight / 2 - SIZE / 2, SIZE, SIZE, 0, 0, SIZE, SIZE);
    const { data } = draw.getImageData(0, 0, SIZE, SIZE);
    let sum = 0;
    for (let i = 0; i < data.length; i += 4) sum += 0.2126 * data[i] + 0.7152 * data[i + 1] + 0.0722 * data[i + 2];
    return sum / (SIZE * SIZE);
  };
  const colourOf = (value) => (value <= DARK ? 'black' : value >= LIGHT ? 'white' : null);

  const first = brightness();
  if (!colourOf(first)) {
    return refuse(
      `the centre of the picture is neither black nor white (brightness ${Math.round(first)} of 255). ` +
        'Run `tailremote flash` on the PC and bring its window to the front. Does it cover the whole screen?',
    );
  }

  const timers = new Set();
  const sleep = (ms) =>
    new Promise((resolve) => {
      const id = setTimeout(() => (timers.delete(id), resolve()), ms);
      timers.add(id);
    });
  // Every frame that the video presents goes to `watcher` while a click waits for its answer.
  let watcher = null;
  let frameHandle = 0;
  let lastPresented = null;
  let sawUnclear = false;
  let timeSource = null;
  const onFrame = (now, meta) => {
    frameHandle = video.requestVideoFrameCallback(onFrame);
    // The browser gives one callback per screen refresh, however many frames it presented.
    const presented = typeof meta?.presentedFrames === 'number' ? meta.presentedFrames : null;
    const jumped = presented !== null && lastPresented !== null && presented - lastPresented > 1;
    lastPresented = presented;
    if (!watcher) return;
    const colour = colourOf(brightness());
    if (!colour) {
      sawUnclear = true;
      return;
    }
    // Firefox may not say when the frame was presented. Then the time of this call is used.
    const source = typeof meta?.presentationTime === 'number' ? 'presentationTime' : 'callbackTime';
    timeSource = timeSource && timeSource !== source ? 'mixed' : source;
    watcher(colour, source === 'presentationTime' ? meta.presentationTime : now, jumped);
  };

  const values = [];
  let missed = 0;
  let unclear = 0;
  let jumped = 0;
  let refusal = null;
  stage[busy] = true;
  frameHandle = video.requestVideoFrameCallback(onFrame);
  try {
    let next = performance.now();
    for (let n = 0; n < CLICKS && !refusal; n++) {
      if (document.visibilityState !== 'visible') {
        refusal = 'the tab went to the background. Keep it in front.';
        break;
      }
      // What the picture is now, and so what a change is. Waits while it is in between.
      let from = colourOf(brightness());
      for (let i = 0; i < 20 && !from; i++) {
        await sleep(100);
        from = colourOf(brightness());
      }
      if (!from) {
        refusal = 'the centre of the picture stayed neither black nor white.';
        break;
      }
      const changed = new Promise((resolve) => {
        watcher = (colour, time, jump) => colour !== from && resolve({ time, jump });
      });
      const spot = { clientX: x, clientY: y, button: 0, detail: 1, bubbles: true, cancelable: true, view: window };
      const down = new MouseEvent('mousedown', { ...spot, buttons: 1 });
      const up = new MouseEvent('mouseup', { ...spot, buttons: 0 });
      sawUnclear = false;
      const click = performance.now();
      stage.dispatchEvent(down);
      const released = sleep(HOLD_MS).then(() => window.dispatchEvent(up));
      const answer = await Promise.race([changed, sleep(WAIT_MS).then(() => null)]);
      const time = answer && answer.time;
      watcher = null;
      await released;
      // A picture presented before the click is not its answer, and neither is no picture.
      if (!answer || time < click) {
        missed++;
        if (!values.length && missed >= GIVE_UP) {
          refusal =
            `the picture did not change after ${GIVE_UP} clicks. Is the page connected, ` +
            'is the flash window in front on the PC, and is the mouse of the PC free?';
        }
        // A late change lands here and is not taken for the answer to the next click.
        await sleep(SETTLE_MS);
        next = performance.now();
      } else {
        values.push(Math.round((time - click) * 100) / 100);
        if (sawUnclear) unclear++;
        if (answer.jump) jumped++;
      }
      next += GAP_MS[0] + Math.random() * (GAP_MS[1] - GAP_MS[0]);
      await sleep(Math.max(0, next - performance.now()));
    }
  } finally {
    watcher = null;
    for (const id of timers) clearTimeout(id);
    video.cancelVideoFrameCallback(frameHandle);
    delete stage[busy];
  }
  if (refusal) return refuse(refusal);

  // Nearest rank: the smallest value that at least `percent` of all values do not exceed.
  const sorted = [...values].sort((a, b) => a - b);
  const percentile = (percent) => (sorted.length ? sorted[Math.ceil((sorted.length * percent) / 100) - 1] : null);
  const result = { count: values.length, missed, p50: percentile(50), p95: percentile(95), unclear, jumped, timeSource, values };
  console.log(JSON.stringify(result));
  return result;
})();
