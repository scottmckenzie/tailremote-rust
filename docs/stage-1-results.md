# Stage 1 results

Measured on 2026-12-30 with the build of commit d03e3ce, as `docs/stage-1-test.md` describes.

**Decision: go.** The Rust host with `str0m` stays, and stage 2 can be planned. One of the four
marks was missed; the four changes below answer that and what else the test showed.

## Set-up

- PC: Windows 11, AMD Radeon RX 6800 XT, one display of 3440x1440 at 100 Hz. That is 34 % more
  pixels than the 2560x1440 the marks were made for.
- Viewer: a Mac at 60 Hz. The long run was in Firefox, which has no H.265 in WebRTC, so it was
  H.264. The click runs were in Chrome with H.265, for both programs.
- The original was version 2.5.1.

## Marks

| Check | Pass mark | Result | |
|---|---|---|---|
| Frame rate | The display's limit for 10 minutes | 59.9 fps for 17.6 minutes at the viewer's 60 Hz, no 5 s below 59 | Passed |
| Host delay | 95 % of frames within 10 ms | 21.1 ms | **Missed** |
| Click to screen | Within 5 ms of the original | 37.6 ms against 79.7 ms, so 42 ms faster | Passed |
| Program size, compressed | 2 MB or less | 1.32 MB | Passed |

## Figures

Host delay in ms, as p50/p95/p99:

| Run | Encode | Send | Total |
|---|---|---|---|
| wgc, 17.6 min | 11.5/16.7/19.3 | 3.7/5.7/9.7 | 15.4/21.1/27.0 |
| wgc, 2.6 min | | | 15.3/22.4/28.4 |
| dxgi, 6.3 min | | | 15.5/24.6/33.1 |

Click to screen in ms, three runs of 100 clicks each, in turn. No click was missed:

| | p50 | p95 |
|---|---|---|
| New | 38.7, 36.6, 37.6 | 57.8, 60.1, 60.3 |
| Original | 80.5, 74.9, 85.3 | 102.7, 96.7, 102.8 |

The click test shows a still window that changes at once, not a game. Why the original is so much
slower there is only partly known: on a still screen it can take up to 16 ms to see a change. It
also sends sound, which this version does not, so repeat the test once it does.

Encoders in the self-test, 240 frames at 100 fps, HDR on and off:

| | p50 | p95 | Frames per second |
|---|---|---|---|
| H.265 | 8.8, 8.3 | 10.7, 11.0 | 100 |
| H.264 | 9.8, 9.6 | 13.0, 13.1 | 91 |

## What follows

| Finding | Change |
|---|---|
| `str0m` spreads each frame out, which took 3.7 ms although the network had room for more | A near viewer on a clean network gets whole frames at once |
| Both encoders sent 59 Mbit/s for a target of 40, because they take the buffer size for bytes | The buffer size is given in bytes, which gave 40 to 43 Mbit/s at the same delay |
| The report did not say why a session had H.264 | Each session begins with a line that does |
| Encoding is most of the delay, with the same settings as the original | The self-test compares faster settings |

## Second run, with these changes

The same PC on 2026-12-30 with the build of commit 7072885, HDR off, Chrome with H.265, wgc, a game
for 10.9 minutes. Host delay in ms, as p50/p95/p99:

| Run | Encode | Send | Total |
|---|---|---|---|
| Before: H.264, Firefox | 11.5/16.7/19.3 | 3.7/5.7/9.7 | 15.4/21.1/27.0 |
| After: H.265, Chrome | 8.8/14.3/16.4 | 0.7/1.0/7.6 | 9.6/15.4/18.2 |

- **Host delay** is better, but the mark of 10 ms at p95 is still missed. Encoding alone takes
  14.3 ms at p95, against 10.0 ms in the self-test without a game. The format, the browser and the
  sending changed together, so the two runs do not show the share of each in the encoding.
- **Sending** took under 1 ms for most frames. About the first 620 frames, ten seconds, were still
  spread out, and they make up the slow end of the figures. The report does not show why: the
  viewer answered slowly or packets were lost. With Chrome on the same machine as the host neither
  happens.
- **Frame rate** was 60 fps, with five drops to 39 to 53 fps for 5 to 10 s. No more pictures than
  usual were left out during them, so the screen itself seems to have changed less often.
- **Bitrate** in the self-test: 43.5 Mbit/s with H.265 and 41.1 with H.264 for a target of 40.
- **Faster encoder settings** make no difference on this card: p50 8.8, 8.7 and 8.7 ms with H.265
  and 9.4 ms three times with H.264. The setting stays as it is.

What follows from this run, not measured on the PC yet:

| Finding | Change |
|---|---|
| Encoding takes longer while a game uses the graphics card | The program asks Windows to put its graphics work first, and the report says what Windows allowed |
| The report does not show why the first frames were spread out | It has the viewer's reply time and the lost packets |

## Not tested yet

- WireGuard from outside the home network
- Everyday checks: reload, Wi-Fi off and on, a second device, an idle desktop
