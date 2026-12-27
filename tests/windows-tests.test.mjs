import test from 'node:test';
import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { chmodSync, copyFileSync, existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { dirname, join } from 'node:path';

// `tools/windows-tests.sh --selftest <program>` with a shell script for the program, in a folder
// of its own so that what it writes does not land in the repository.
const skip = process.platform === 'win32';

const REPORT = `   0.0s tailremote 0.1.0 selftest
   0.0s starting list of displays
   0.0s PASS list of displays: 1 found
   0.0s starting capture wgc on DISPLAY1
   3.0s PASS capture wgc on DISPLAY1: 141 frames
   3.0s starting capture dxgi on DISPLAY1
   6.6s PASS capture dxgi on DISPLAY1: 71 frames
   6.6s starting conversion on DISPLAY1
   6.6s PASS conversion on DISPLAY1: no difference
   6.6s starting H264 software encoder at 64 fps on DISPLAY1
   8.0s   first output is a keyframe: yes, with parameter sets: yes
  10.4s PASS H264 software encoder at 64 fps on DISPLAY1: fast
  10.4s FAIL: no hardware encoder
`;

function run(report, args = ['--selftest', 'target/release/tailremote.exe']) {
  const root = mkdtempSync(join(tmpdir(), 'tailremote-script-'));
  const put = (path, text) => {
    mkdirSync(dirname(join(root, path)), { recursive: true });
    writeFileSync(join(root, path), text);
  };
  for (const name of ['windows-tests.sh', 'test-checks.sh']) {
    mkdirSync(join(root, 'tools'), { recursive: true });
    copyFileSync(new URL(`../tools/${name}`, import.meta.url), join(root, 'tools', name));
  }
  // What the quick build of an earlier step left, which this must not touch.
  put('target/quick/tailremote.exe', 'quick');
  put('selftest-output.txt', 'of the quick build');
  put('selftest-report.txt', 'of the quick build');
  if (report !== null) {
    put('target/release/tailremote.exe', `#!/bin/sh\ncat >"$(dirname "$0")/selftest-report.txt" <<'END'\n${report}END\ncat "$(dirname "$0")/selftest-report.txt"\nexit 1\n`);
    chmodSync(join(root, 'target/release/tailremote.exe'), 0o755);
  }
  const done = spawnSync('bash', [join(root, 'tools/windows-tests.sh'), ...args], { encoding: 'utf8', timeout: 30000 });
  const read = (path) => (existsSync(join(root, path)) ? readFileSync(join(root, path), 'utf8') : null);
  const files = Object.fromEntries(
    ['selftest-output.txt', 'selftest-report.txt', 'selftest-release-output.txt', 'selftest-release-report.txt', 'target/quick/tailremote.exe']
      .map((path) => [path, read(path)]),
  );
  rmSync(root, { recursive: true, force: true });
  return { status: done.status, out: done.stdout + done.stderr, files };
}

test('the self-test of a given build is judged and named, and nothing else runs', { skip }, () => {
  const { status, out, files } = run(REPORT);
  assert.equal(status, 0, out);
  assert.match(out, /^PASS selftest \(release build\): /m);
  assert.match(out, /---- selftest \(release build\): exit code 1 /);
  // The last line must not sound as if the tests had run.
  assert.match(out, /\nwindows-tests: only the self-test of the release build ran: ok\n$/);
  assert.doesNotMatch(out, /cargo|rustc|test programs/);
  assert.equal(files['selftest-release-report.txt'], REPORT);
  assert.equal(files['selftest-release-output.txt'], REPORT);
  // The results of the quick build are kept as they are.
  assert.equal(files['selftest-output.txt'], 'of the quick build');
  assert.equal(files['selftest-report.txt'], 'of the quick build');
  assert.equal(files['target/quick/tailremote.exe'], 'quick');
});

test('it fails by the same rules', { skip }, () => {
  for (const [report, message] of [
    [REPORT.replace('PASS capture dxgi', 'FAIL capture dxgi'), /no 'PASS capture dxgi'/],
    [REPORT.replace('parameter sets: yes', 'parameter sets: no'), /no first keyframe/],
    [REPORT.replace(/.*FAIL: no hardware.*\n/, ''), /no closing line/],
    [null, /exit code 127/],
  ]) {
    const { status, out } = run(report);
    assert.equal(status, 1, out);
    assert.match(out, /^FAIL selftest \(release build\):/m);
    assert.match(out, message);
  }
});

test('an argument it does not know is refused', { skip }, () => {
  for (const args of [['--selftest'], ['--all'], ['--selftest', '']]) {
    const { status, out, files } = run(REPORT, args);
    assert.equal(status, 2, out);
    assert.equal(files['target/quick/tailremote.exe'], 'quick');
  }
});
