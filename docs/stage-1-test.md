# Stage 1 test on your PC

You test the new TailRemote program (`tailremote.exe`) on your Windows PC and compare it with the
original TailRemote. Follow the steps from top to bottom.

This program has run on a test machine without a graphics card, but **no hardware encoder (the part
of the graphics card that makes the video) has run with it yet.** Something may fail. A failure with
its report is a useful result.

This first version has **no keyboard and no sound**: from the other device you can only use the
mouse. Play games with the keyboard and mouse of the PC itself.

## 1. Before you start

You need:

- the PC, with a PowerShell window, and administrator rights for two commands;
- a second computer in the same network with Chrome or Edge (the **viewer**);
- the new `tailremote.exe`, and the file `click-latency.js` (in the project folder `tools`) on the
  viewer;
- the original TailRemote installed on the PC;
- a game that can run in borderless window mode and holds at least 120 frames per second on your PC
  (vertical sync off, or lower settings). Take a single-player game or one without anti-cheat: the
  viewer's mouse sends input to it by software;
- your WireGuard connection, for one step.

| Part | Time (all are guesses) |
|---|---|
| Put it on the PC (step 2) | 10 min |
| Self-test (step 3) | 2 to 5 min |
| First connection (step 4) | 5 min |
| Capture method (step 5.1) | 5 min |
| Ten minutes in a game (step 5.2) | 15 min |
| Click delay (step 5.3) | 15 min |
| WireGuard and everyday checks (steps 5.4, 5.5) | 20 min |
| Clean up (step 7) | 2 min |

**Short of time?** Do steps 2 to 4, then 5.2, 5.3, 7 and 8, and skip the rest. The self-test alone
already helps.

At the end you send back up to three text files (step 8).

Set up once, before you begin:

- Set the PC's main display to 2560×1440 at 120 Hz, or as near as it can. Turn **HDR off**.
- Set Windows so that the PC does not sleep or lock during the test.
- On the viewer, use a display with **120 Hz or more** for the whole test, with the browser on it when
  a page loads. The program sends only as many frames per second as the slower side takes: the
  **expected fps** is 120, or 90 or 60 if the PC's or the viewer's display is that slow (below
  110 Hz counts as 90, below 82 Hz as 60; above 120 Hz still 120). If the viewer has no 120 Hz
  display, write down its refresh rate.

## 2. Put it on the PC

1. Delete any earlier `tailremote.exe`, wherever you saved it, and any earlier `C:\tailremote-test`
   folder. Use only the new build: an earlier self-test has no limit for graphics driver crashes.
2. Create the folder `C:\tailremote-test` and put the new `tailremote.exe` in it.
3. Open PowerShell and check that the file is the right one:

   ```powershell
   cd C:\tailremote-test
   (Get-FileHash .\tailremote.exe).Hash -eq "__SHA256_TO_BE_FILLED_IN__"
   ```

   Expected: `True`. If it says `False`, do not run the file.

4. Open a second PowerShell window **as administrator** and add a firewall rule. Do this before you
   start the program for the first time.

   ```powershell
   New-NetFirewallRule -DisplayName "TailRemote Rust test" -Direction Inbound -Action Allow -Profile Any `
     -Program "C:\tailremote-test\tailremote.exe" -RemoteAddress 10.0.0.0/8,172.16.0.0/12,192.168.0.0/16
   ```

   It lets devices with a private network address reach this one program, and nothing else.
   Expected: PowerShell prints the new rule, without red text.

5. In the same window, check that no other rule blocks the program:

   ```powershell
   Get-NetFirewallApplicationFilter -Program "C:\tailremote-test\tailremote.exe" | Get-NetFirewallRule | Format-Table DisplayName, Action, Enabled
   ```

   Expected: one line, `TailRemote Rust test`, `Allow`, `True`. A `Block` line wins over the allow
   rule. Remove it with the command below (it prints nothing; then run the check again):

   ```powershell
   Get-NetFirewallApplicationFilter -Program "C:\tailremote-test\tailremote.exe" | Get-NetFirewallRule | Where-Object Action -eq Block | Remove-NetFirewallRule
   ```

The program has no signature. When you first start it, Windows may show **"Windows protected your
PC"**. If you checked the hash above, choose the link for more information, then **Run anyway**.
If Windows blocks it and offers no way to run it (Smart App Control can do this), stop here and
report that; do not change Windows security settings for this test.

## 3. Self-test first

1. Save your work and close your documents: the self-test drives a hardware encoder that has never
   run. Close games and other programs that use the graphics card.
2. In the first (normal) PowerShell window:

   ```powershell
   cd C:\tailremote-test
   .\tailremote.exe selftest
   ```

3. Wait and do nothing. A small window with a moving block appears near the top left of each
   display, a few seconds at a time. A thin frame around a screen may also show up. It should take
   under a minute per display (a guess), longer if the graphics driver has trouble.

**It is done** when you see a line with `PASS:` or `FAIL:` (with the colon) that sums up, followed
by `The report is also in selftest-report.txt beside the program.` A good result looks like:

```text
  25.0s PASS: at least one capture method and at least one hardware encoder work
The report is also in selftest-report.txt beside the program.
```

- A `FAIL` line for one format (`H265` or `H264`) that your graphics card does not have, or for the
  `software encoder`, is **no reason to stop**. The summary line counts.
- If the summary line says `FAIL:`, stop the test here and send `selftest-report.txt`.
- **Stop** if **more than one** line says `the graphics device was lost`, or if the PC or the
  program freezes. Press Ctrl+C (restart the PC if it is frozen) and send `selftest-report.txt`.
  It is written line by line, so it is there even then.
- If the screen went black for a moment, Windows says "Display driver stopped responding and has
  recovered", or a line says a device was lost: **wait one minute** before you start the program
  again. Its count of driver crashes starts at zero each time, but Windows keeps counting and can
  stop the whole PC.

## 4. First connection

1. Start the program:

   ```powershell
   cd C:\tailremote-test
   .\tailremote.exe
   ```

   Expected, after a second or two:

   ```text
   tailremote 0.1.0 is listening on port 7445.
   Open one of these links in a browser:
     http://<address>:7445/?token=<long code>
   A link works once. Restarting tailremote gives a new one.
   ```

   There may be several links. Use the one with the PC's address in your home network (`ipconfig`
   shows it), not a Tailscale address (those start with `100.`).

   A line `This PC cannot encode H.265, so viewers get H.264: ...` is not an error. Note it.

2. Type or copy the link into the browser on the viewer.

   Expected: you see the PC's screen, and the mouse works.

   Keep a second, empty tab open in the viewer's browser all the time. If you close the only tab,
   the browser quits and its login goes with it.

   A link works **once**. The same browser can reload the page, or open
   `http://<address>:7445/` again without the code, while the program runs. After a restart of the
   program, or of the browser, restart the program and use the new link.

   The program window then says once how the video format was chosen:

   ```text
   3.0s session 1a2b...: the page asked for H265, the browser plays H265 and H264, this PC offers H265 and H264
   ```

   Without `H265` in all three places the video is H.264. Firefox cannot play H.265 here, so use
   Chrome or Edge.

3. Move a window on the PC for a few seconds. Every 5 seconds the program window shows a line like
   this one:

   ```text
   12.0s session 1a2b...: 5.0 s so far, 400 frames, 80.0 fps, dropped 0, encode 2.0/3.0/4.0 ms, send 0.2/0.3/0.5 ms, total 2.2/3.3/4.5 ms (p50/p95/p99), estimate 90.0 Mbps, codec H265, encoder <name>, 1 picture at a time, capture wgc, graphics priority high | last interval: 400 frames, 80.0 fps, reply 2.5 ms (fastest 1.9), loss 0.0 %
   ```

   (The numbers here are made up.) Check `encoder`:

   - **`H264 Encoder MFT` is the software encoder.** Figures from it **do not count**. Note it,
     close the browser tab, wait five minutes with the program still running, and open the page
     again. If it still says so, **skip the measurements** (step 5), clean up and send the report.
   - Any other name is your graphics card. Good.

   After the name stands how many pictures the encoder may have at the same time: 1 or 2, rarely more.
   All of that is fine: the program tries out what is faster.

   `graphics priority` says whether Windows lets the program's graphics work go before the game's.
   `high` is what we want. With `refused` behind it, Windows allowed less; step 5.2 says what to do.

   `reply` is how long the viewer took to answer, and `loss` how much got lost on the way in the worst
   of the last seconds. Frames leave all at once if the fastest reply is under 15 ms and the loss
   stays under 2 %; otherwise they are spread out, and `send` is higher.

   A low `fps` while nothing moves on the screen is normal.

4. To stop: **close the browser tab first**, wait until the program shows a line with
   `session ... ended` (up to 15 seconds), then press **Ctrl+C** in PowerShell. Expected: the
   PowerShell prompt comes back.

**Reasons for a failure are in the program's window on the PC**, at the end of the `ended` line
after `last problem:`. The web page only shows general texts such as "Connection lost."

## 5. The measurements

A step that goes wrong does not spoil the others: note it and go on, except where this document says
to stop.

Keep the viewer, browser, network and display settings the same all the way through. HDR stays off.
Lines are also saved in `C:\tailremote-test\tailremote-report.txt`; each start of the program adds
to the file, so do not delete it between steps.

### 5.1 Capture method (one minute each)

The program can read the screen in two ways. Find the faster one.

The figures cover everything from connecting to closing, so a menu, a loading screen or the desktop
in that time would distort them.

1. Run `.\tailremote.exe --capture wgc`.
2. Type the new link into the viewer's address bar, but do not press Enter yet.
3. Start your game in borderless mode and get into a scene that moves.
4. Only then press Enter on the viewer (the picture appears), and play for one minute.
5. Close the viewer's tab **while the game still runs**, before you go to a menu or the desktop.
6. Wait for the `ended` line and press Ctrl+C.
7. Do the same with `.\tailremote.exe --capture dxgi`, in the same scene.

In the two `ended` lines, check that they say `capture wgc` and `capture dxgi`. Compare `total`: it
has three numbers, take the **middle** one (p95). The lower one wins. Below, replace `wgc` with
`dxgi` if that won. (If you skip this step, leave out `--capture wgc`.)

### 5.2 Ten minutes in a game

The figures cover everything from connecting to closing. A pause in between (a menu, a loading
screen, the desktop) spoils them: then repeat the run.

1. Run `.\tailremote.exe --capture wgc`.
2. Type the new link into the viewer's address bar, but do not press Enter yet.
3. Start the game in borderless mode and get into a scene that moves.
4. Only then press Enter on the viewer (the picture appears), and play for **10 minutes** without a
   pause. Note what the game's own frame counter (or your graphics card's overlay) shows.
5. Close the viewer's tab **while the game still runs**, before you go to a menu or the desktop.
6. Wait for the `ended` line and press Ctrl+C.

The run counts if the `ended` line shows `whole session of` about 600 s, an `encoder` other than
`H264 Encoder MFT`, and no `last problem:`. Two `ended` lines for one run mean that the connection
dropped and came back: repeat it. For a run that is too short or has a `last problem:`: repeat it
once; if it happens again, send the report.

The pass marks, for orientation: in the running lines, the `fps` after `last interval:` stays near the
expected fps (step 1) while the game moves, and the middle number of `total` is 10 ms or less. Report
it either way, with the game's frame counter (or your graphics card's overlay): the program cannot
send more frames than the game makes.

**If the lines say `graphics priority ... (refused: ...)`**, do the run once more from a PowerShell
window that you open **as administrator**, in the same scene:

```powershell
cd C:\tailremote-test
.\tailremote.exe --capture wgc
```

Do this for the test only. Whoever has the link can then also control windows that need administrator
rights. Compare `encode` and `total` of the two `ended` lines, and the game's own frame counter: the
game may lose a few frames per second.

### 5.3 Click delay, new program against the original

This measures the time from a click to the changed picture on the viewer.

- Use the **same PC, viewer, browser, viewer display, network and window size** for both programs.
  On the viewer, use the display with the **highest refresh rate**: on a 60 Hz display the times
  fall on steps of 16.7 ms, and a difference of 5 ms between the programs can disappear.
- **Only one program streams at a time**: have only one of the two viewer pages open.
- Set the original to **Direct Network** (its panel calls the tab **LAN / VPN**), so that neither
  program goes through Tailscale. Open its link from the home network address.
- In the stream settings of both pages, keep the mode on **Maxxing** and the codec the same.

Prepare:

1. Start the original TailRemote. In PowerShell, run `.\tailremote.exe --capture wgc`.
2. Connect once to each, one after the other. Expected: both show the PC's screen. Close each tab
   again (not the empty one). Keep the two addresses.
3. In a **second** PowerShell window on the PC:

   ```powershell
   cd C:\tailremote-test
   .\tailremote.exe flash
   ```

   Expected: the whole main display turns black (or white), without a mouse pointer. Keep this
   window in front. **From now on, do not touch the mouse or keyboard of the PC.**

One run:

1. On the viewer, open the page of one program and wait for the black or white picture. It must be
   the main display. Wait **at least 3 seconds** after the flash window opened.
2. Press F12 and go to **Console**. Copy all of `click-latency.js`, paste it, press Enter. If the
   browser refuses the paste, it says what to type first (in Chrome: `allow pasting`).
3. Do not touch anything for about 45 seconds. The picture flickers between black and white.
4. Copy the line that starts with `{"count":` into a text file on the viewer named
   `click-delay.txt`, with the program's name in front:

   ```text
   new 1: {"count":100,"missed":0,"p50":...,"p95":...,"unclear":0,"jumped":2,...}
   original 1: {"count":100,...}
   ```

5. Close the tab.

Do three runs with each program, **in turn**: new, original, new, original, new, original.

Check each line: **repeat a run with more than 5 `missed` or more than 10 `jumped`** (keep both).
Also compare `missed`, `jumped` and `unclear` between the two programs: if one has many more, note
it. The pass mark is that the middle delay (`p50`) of the new program is at most 5 ms worse than
that of the original.

When you are done, press **Esc** on the PC to close the flash window (if nothing happens, click
once first). Then stop the program with Ctrl+C. Expected: the window is gone and the prompt is back.

### 5.4 WireGuard

1. Take the viewer out of your home network, and connect WireGuard. The firewall rule only lets in
   addresses that start with `10.`, `192.168.`, or `172.16.` to `172.31.`, so the viewer's
   WireGuard address must be one of these.
2. Run `.\tailremote.exe --capture wgc`. Type the link with the address of the PC that you can reach
   through WireGuard into the viewer's address bar, start a game, then press Enter.
   Expected: the picture appears and the mouse works.
3. Play for 2 minutes. Close the tab, wait for the `ended` line, press Ctrl+C.

This only checks that it works. The pass marks above are for the home network.

Then disconnect WireGuard and bring the viewer back to your home network before step 5.5.

### 5.5 Everyday checks

Run `.\tailremote.exe --capture wgc`, connect from the viewer, and do these one by one. Write the
results at the end of `click-delay.txt`.

| Do this | Expected |
|---|---|
| Reload the page | The picture comes back |
| Turn the viewer's Wi-Fi off for 10 seconds, then on | The picture comes back (give it half a minute) |
| Leave the desktop idle for 2 minutes, then move a window | The picture is there and moves |

Then close the tab, wait for the `ended` line and stop the program with Ctrl+C.

## 6. If something goes wrong

| What you see | What it means | What to do |
|---|---|---|
| The page does not load | Wrong address, or the firewall | Use the home network address; check steps 2.4 and 2.5 |
| The page asks for an access token | The link was used already, or the program or browser was restarted | Restart the program, use the new link |
| `Port 7445 is already in use` | The program is already running | Close the other PowerShell window or press Ctrl+C there |
| "Couldn't connect" or "Connection lost" | A general text | Read `last problem:` in the program's window; send the report |
| `encoder H264 Encoder MFT` | Software encoder; figures do not count | Note it, reconnect after five minutes; if it stays, skip step 5 and send the report |
| Black screen for a moment, "Display driver stopped responding and has recovered", or a message that begins with `The graphics driver` | A graphics driver crash, or a driver that hangs | Press Ctrl+C, **wait one minute**, start again. If it happens again, stop and send the reports |
| The PC or the program freezes | A serious fault | Restart the PC, send the reports, do not go on |
| The mouse from the viewer does nothing in one window | That window probably runs as administrator | Close it or use another one |
| Keys typed on the viewer do nothing, no sound | Not in this version | Use the PC's keyboard |
| `click-latency: the centre of the picture is neither black nor white` | The flash window is not in front, or the page shows another display | Fix that and run it again |
| `click-latency: the picture did not change after 5 clicks` | The clicks do not reach the flash window | Check the connection and that the flash window is in front; do not touch the PC's mouse |
| Another `click-latency:` message | It says what is wrong | Do what it says |
| Any other error text in the program's window | | Copy only the error lines, never the lines with the links; send them with the reports |

## 7. Clean up

1. Stop the program and the flash window. Put the original back to the network setting you had.
2. Copy the files of step 8 somewhere else.
3. In an administrator PowerShell, remove the firewall rule:

   ```powershell
   Remove-NetFirewallRule -DisplayName "TailRemote Rust test"
   ```

   Expected: nothing is printed.

4. Delete the folder `C:\tailremote-test` (close PowerShell windows that are in it first).

## 8. What to send back

| File | Where | What it says about your PC and network |
|---|---|---|
| `selftest-report.txt` | `C:\tailremote-test` | Windows version; each display's size, refresh rate and HDR setting; graphics card and driver version; encoder names and timings, also with faster settings. Nothing from your screen |
| `tailremote-report.txt` | `C:\tailremote-test` | Program version, port and options; per connection a random number, frame counts, delays, estimated network speed, the video formats of browser and PC, encoder, capture method, graphics priority, how fast the viewer answered, lost packets and failure reasons. No addresses and no link |
| `click-delay.txt` | On the viewer, made by you | Click delays in milliseconds and counts, plus what you wrote yourself |

Read them before you send them. Do **not** send screenshots or copies of the program's window: it
shows your addresses and the link. Error lines without links are fine (step 6).

Also say in a few words: the viewer's browser and refresh rate, cable or Wi-Fi (for both devices),
the game and its frame counter, the PC's resolution and refresh rate if not 1440p at 120 Hz, which
capture method won, whether the game felt different between the two programs, and anything that went
wrong.
