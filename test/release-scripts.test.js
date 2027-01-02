import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { after, test } from 'node:test';

import {
  bumpVersionFiles,
  computeNextVersion,
  verifyVersionSync,
} from '../scripts/bump-version.mjs';
import {
  categorizeSubject,
  compareSemver,
  generateReleaseNotes,
} from '../scripts/generate-release-notes.mjs';

const tempRoot = fs.mkdtempSync(path.join(os.tmpdir(), 'lightpad-release-test-'));
after(() => {
  fs.rmSync(tempRoot, { recursive: true, force: true });
});

function git(cwd, args) {
  return execFileSync('git', args, {
    cwd,
    encoding: 'utf8',
    env: {
      ...process.env,
      GIT_AUTHOR_NAME: 'Test',
      GIT_AUTHOR_EMAIL: 'test@example.com',
      GIT_COMMITTER_NAME: 'Test',
      GIT_COMMITTER_EMAIL: 'test@example.com',
    },
  }).trim();
}

test('computeNextVersion handles stable bumps, explicit versions, and prerelease graduation', () => {
  assert.equal(computeNextVersion('0.14.2', 'patch'), '0.14.3');
  assert.equal(computeNextVersion('0.14.2', 'minor'), '0.15.0');
  assert.equal(computeNextVersion('0.14.2', 'major'), '1.0.0');
  assert.equal(computeNextVersion('0.14.2-rc.1', 'patch'), '0.14.2');
  assert.equal(computeNextVersion('0.14.2-beta.2', 'minor'), '0.15.0');
  assert.equal(computeNextVersion('0.14.2', 'v1.2.3-beta.1'), '1.2.3-beta.1');
  assert.throws(() => computeNextVersion('0.14.2', 'invalid'), /Invalid target/);
});

test('verifyVersionSync and bumpVersionFiles update Cargo.toml and Cargo.lock together', () => {
  const dir = path.join(tempRoot, 'ver-repo');
  fs.mkdirSync(dir, { recursive: true });
  fs.writeFileSync(
    path.join(dir, 'Cargo.toml'),
    '[package]\nname = "lightpad"\nversion = "0.1.0"\n',
    'utf8',
  );
  fs.writeFileSync(
    path.join(dir, 'Cargo.lock'),
    '[[package]]\nname = "lightpad"\nversion = "0.1.0"\n',
    'utf8',
  );

  assert.equal(verifyVersionSync(dir).version, '0.1.0');
  const dry = bumpVersionFiles(dir, 'patch', { dryRun: true });
  assert.equal(dry.nextVersion, '0.1.1');
  assert.equal(verifyVersionSync(dir).version, '0.1.0');

  bumpVersionFiles(dir, 'minor');
  assert.equal(verifyVersionSync(dir).version, '0.2.0');

  fs.writeFileSync(
    path.join(dir, 'Cargo.lock'),
    '[[package]]\nname = "lightpad"\nversion = "0.9.9"\n',
    'utf8',
  );
  assert.throws(() => verifyVersionSync(dir), /out of sync/);
});

test('compareSemver orders stable and prerelease versions properly', () => {
  const v = (major, minor, patch, pre = []) => ({ major, minor, patch, pre });
  assert.ok(compareSemver(v(0, 14, 2, ['beta', 1]), v(0, 14, 2, ['beta', 2])) < 0);
  assert.ok(compareSemver(v(0, 14, 2, ['rc', 1]), v(0, 14, 2)) < 0);
  assert.ok(compareSemver(v(0, 15, 0), v(0, 14, 9)) > 0);
  assert.equal(compareSemver(v(1, 0, 0), v(1, 0, 0)), 0);
});

test('categorizeSubject maps conventional commits and skips merges', () => {
  assert.equal(categorizeSubject('Merge pull request #12 from foo/bar', 'v0.2.0'), null);
  assert.deepEqual(categorizeSubject('feat(editor): add line filter', 'v0.2.0'), {
    section: 'Features',
    line: '- **editor:** Add line filter',
  });
  assert.deepEqual(categorizeSubject('fix: avoid panic on empty file', 'v0.2.0'), {
    section: 'Bug Fixes',
    line: '- Avoid panic on empty file',
  });
  assert.deepEqual(categorizeSubject('perf(search): skip regex compile', 'v0.2.0'), {
    section: 'Improvements',
    line: '- **search:** Skip regex compile',
  });
});

test('generateReleaseNotes bounds historical tag range instead of pulling newer HEAD commits', () => {
  const dir = path.join(tempRoot, 'notes repo with spaces');
  fs.mkdirSync(dir, { recursive: true });
  git(dir, ['init']);
  fs.writeFileSync(path.join(dir, 'a.txt'), '1\n', 'utf8');
  git(dir, ['add', '.']);
  git(dir, ['commit', '-m', 'chore: initial']);
  git(dir, ['tag', 'v0.1.0']);

  fs.writeFileSync(path.join(dir, 'a.txt'), '2\n', 'utf8');
  git(dir, ['add', '.']);
  git(dir, ['commit', '-m', 'feat(ui): add toast']);
  git(dir, ['tag', 'v0.2.0']);

  fs.writeFileSync(path.join(dir, 'a.txt'), '3\n', 'utf8');
  git(dir, ['add', '.']);
  git(dir, ['commit', '-m', 'fix(core): future commit after v0.2.0']);

  const notes = generateReleaseNotes({ rootDir: dir, tag: 'v0.2.0', repo: 'nushydude/lightpad' });
  assert.match(notes, /Add toast/);
  assert.doesNotMatch(notes, /future commit after v0\.2\.0/);
  assert.match(notes, /compare\/v0\.1\.0\.\.\.v0\.2\.0/);
});
