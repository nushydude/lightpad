#!/usr/bin/env node
import fs from 'node:fs';
import path from 'node:path';
import { pathToFileURL } from 'node:url';

const SEMVER_RE =
  /^(\d+)\.(\d+)\.(\d+)(?:-([0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*))?(?:\+([0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*))?$/;

export function computeNextVersion(currentVersion, target) {
  const match = SEMVER_RE.exec(currentVersion);
  if (!match) {
    throw new Error(`Invalid current semver version: "${currentVersion}"`);
  }
  const major = Number(match[1]);
  const minor = Number(match[2]);
  const patch = Number(match[3]);

  if (target === 'patch') {
    // Graduate a prerelease (e.g. 0.14.2-rc.1) to its stable counterpart (0.14.2).
    if (match[4]) return `${major}.${minor}.${patch}`;
    return `${major}.${minor}.${patch + 1}`;
  }
  if (target === 'minor') return `${major}.${minor + 1}.0`;
  if (target === 'major') return `${major + 1}.0.0`;

  const cleaned = target.startsWith('v') ? target.slice(1) : target;
  if (!SEMVER_RE.test(cleaned)) {
    throw new Error(
      `Invalid target "${target}". Use patch, minor, major, or an explicit semver like 0.2.0.`
    );
  }
  return cleaned;
}

function escapeRegExp(value) {
  return value.replace(/[.*+?^${}()|[\]\\]/g, '\\$&');
}

function replaceOnce(content, pattern, replacement, label) {
  if (!pattern.test(content)) {
    throw new Error(`Could not locate version entry in ${label}`);
  }
  return content.replace(pattern, replacement);
}

function readPackageVersions(rootDir) {
  const cargoTomlPath = path.join(rootDir, 'Cargo.toml');
  const cargoLockPath = path.join(rootDir, 'Cargo.lock');

  const cargoTomlText = fs.readFileSync(cargoTomlPath, 'utf8');
  const cargoLockText = fs.readFileSync(cargoLockPath, 'utf8');

  const cargoName = cargoTomlText.match(/^name\s*=\s*"([^"]+)"/m)?.[1];
  const cargoVersion = cargoTomlText.match(/^version\s*=\s*"([^"]+)"/m)?.[1];
  if (!cargoName) {
    throw new Error('Could not find package name in Cargo.toml');
  }

  const lockPattern = new RegExp(
    `(name = "${escapeRegExp(cargoName)}"\\r?\\nversion = )"([^"]+)"`,
    'm'
  );
  const lockVersion = cargoLockText.match(lockPattern)?.[2];

  return {
    cargoName,
    lockPattern,
    files: { cargoTomlPath, cargoLockPath },
    texts: { cargoTomlText, cargoLockText },
    versions: {
      'Cargo.toml': cargoVersion,
      'Cargo.lock': lockVersion,
    },
  };
}

export function verifyVersionSync(rootDir) {
  const state = readPackageVersions(rootDir);
  const distinct = new Set(Object.values(state.versions));
  const missing = Object.entries(state.versions).filter(([, v]) => !v);
  if (missing.length > 0 || distinct.size !== 1) {
    const details = Object.entries(state.versions)
      .map(([file, version]) => `  ${file}: ${version ?? 'missing'}`)
      .join('\n');
    throw new Error(`Version sources are out of sync:\n${details}`);
  }
  const version = [...distinct][0];
  if (!SEMVER_RE.test(version)) {
    throw new Error(`Invalid semver version: "${version}"`);
  }
  return { state, version };
}

export function bumpVersionFiles(rootDir, target, { dryRun = false } = {}) {
  const { state, version: currentVersion } = verifyVersionSync(rootDir);
  const nextVersion = computeNextVersion(currentVersion, target);
  if (nextVersion === currentVersion) {
    throw new Error(`Version is already ${currentVersion}`);
  }

  const escapedOld = escapeRegExp(currentVersion);
  const updatedCargoToml = replaceOnce(
    state.texts.cargoTomlText,
    new RegExp(`(^version\\s*=\\s*)"${escapedOld}"`, 'm'),
    `$1"${nextVersion}"`,
    'Cargo.toml'
  );
  const updatedCargoLock = replaceOnce(
    state.texts.cargoLockText,
    state.lockPattern,
    `$1"${nextVersion}"`,
    'Cargo.lock'
  );

  if (!dryRun) {
    fs.writeFileSync(state.files.cargoTomlPath, updatedCargoToml, 'utf8');
    fs.writeFileSync(state.files.cargoLockPath, updatedCargoLock, 'utf8');
  }

  return { currentVersion, nextVersion, dryRun };
}

function main() {
  const args = process.argv.slice(2);
  const rootDir = path.resolve(import.meta.dirname, '..');

  if (args.includes('--check')) {
    const { version } = verifyVersionSync(rootDir);
    if (args.includes('--print')) {
      console.log(version);
    } else {
      console.log(`Versions in sync: ${version}`);
    }
    return;
  }

  const dryRun = args.includes('--dry-run');
  const positional = args.filter((arg) => !arg.startsWith('--'));
  const target = positional[0];

  if (!target) {
    console.error('Usage: node scripts/bump-version.mjs <patch|minor|major|x.y.z> [--dry-run]');
    console.error('       node scripts/bump-version.mjs --check [--print]');
    process.exit(1);
  }

  const result = bumpVersionFiles(rootDir, target, { dryRun });
  const prefix = result.dryRun ? '[dry-run] Would bump' : 'Bumped';
  console.log(`${prefix} version: ${result.currentVersion} -> ${result.nextVersion}`);
}

if (process.argv[1] && import.meta.url === pathToFileURL(path.resolve(process.argv[1])).href) {
  main();
}
