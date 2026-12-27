// The whole way on real Windows: screen -> encoder -> network -> Chrome, and a click in Chrome
// -> Windows -> changed picture.
// Usage: node tools/windows-chrome.mjs <tailremote.exe>
// Takes over the screen and the mouse for about 3 minutes. What it prints is meant for a public
// log: tokens, the names of the user and the PC and the paths of this PC are hidden.
//
// This file always runs `main`; what tests can import is in windows-chrome-round.mjs.
import { execFile } from 'node:child_process';
import { existsSync } from 'node:fs';
import { createServer } from 'node:net';
import { homedir, hostname, tmpdir, userInfo } from 'node:os';
import { dirname, resolve } from 'node:path';
import { findChrome } from './chrome.mjs';
import { STEP_MS, browserFor, redactor, runRound, startProcess, within } from './windows-chrome-round.mjs';

const METHODS = ['wgc', 'dxgi'];
const CHROME_MS = 30000;

const program = process.argv[2] ? resolve(process.argv[2]) : '';
// One filter for every way out.
const clean = redactor([
  program, program && dirname(program), process.cwd(), homedir(), tmpdir(), userInfo().username, hostname(),
]);
const say = (text) => console.log(clean(text));

// Node's own report of an error would show the paths of this PC.
function lastResort(error) {
  say(`FAIL windows-chrome: ${error?.stack ?? error}`);
  process.exit(1);
}
process.on('uncaughtException', lastResort);
process.on('unhandledRejection', lastResort);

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
  if (!program) {
    console.error('Usage: node tools/windows-chrome.mjs <tailremote.exe>');
    process.exit(2);
  }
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

main().catch(lastResort);
