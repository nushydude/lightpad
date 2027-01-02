#!/usr/bin/env node
import { execFileSync } from 'node:child_process';
import fs from 'node:fs';
import path from 'node:path';
import { pathToFileURL } from 'node:url';

const SEMVER_RE =
  /^v?(\d+)\.(\d+)\.(\d+)(?:-([0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*))?(?:\+[0-9A-Za-z.-]+)?$/;

function parseSemver(tag) {
  const match = SEMVER_RE.exec(tag.trim());
  if (!match) return null;
  const major = Number(match[1]);
  const minor = Number(match[2]);
  const patch = Number(match[3]);
  const pre = match[4]
    ? match[4].split('.').map((p) => (/^\d+$/.test(p) ? Number(p) : p))
    : [];
  return { tag, major, minor, patch, pre };
}

function cmpPre(a, b) {
  const len = Math.max(a.length, b.length);
  for (let i = 0; i < len; i++) {
    const ai = a[i];
    const bi = b[i];
    if (ai === undefined) return -1;
    if (bi === undefined) return 1;
    if (typeof ai === 'number' && typeof bi === 'number') {
      if (ai !== bi) return ai - bi;
    } else if (typeof ai === 'number') {
      return -1;
    } else if (typeof bi === 'number') {
      return 1;
    } else if (ai !== bi) {
      return ai < bi ? -1 : 1;
    }
  }
  return 0;
}

export function compareSemver(a, b) {
  if (a.major !== b.major) return a.major - b.major;
  if (a.minor !== b.minor) return a.minor - b.minor;
  if (a.patch !== b.patch) return a.patch - b.patch;
  if (a.pre.length === 0 && b.pre.length === 0) return 0;
  if (a.pre.length === 0) return 1;
  if (b.pre.length === 0) return -1;
  return cmpPre(a.pre, b.pre);
}

function readVersionFromCargo(rootDir) {
  const cargoPath = path.join(rootDir, 'Cargo.toml');
  const text = fs.readFileSync(cargoPath, 'utf8');
  const match = text.match(/^version\s*=\s*"([^"]+)"/m);
  if (!match) {
    throw new Error('Could not find package version in Cargo.toml');
  }
  return match[1];
}

function git(rootDir, args) {
  return execFileSync('git', args, { cwd: rootDir, encoding: 'utf8' }).trim();
}

function findPreviousTag(rootDir, currentTag) {
  const current = parseSemver(currentTag);
  const rawTags = git(rootDir, ['tag', '--list', 'v*']);
  if (!rawTags) return null;

  const isStable = current ? current.pre.length === 0 : true;
  const candidates = rawTags
    .split(/\r?\n/)
    .map((t) => t.trim())
    .filter((t) => t && t !== currentTag && t !== 'app-preview-channel')
    .map(parseSemver)
    .filter(Boolean)
    .filter((parsed) => {
      if (isStable && parsed.pre.length > 0) return false;
      return current ? compareSemver(parsed, current) < 0 : true;
    })
    .sort((a, b) => compareSemver(b, a));

  return candidates[0]?.tag ?? null;
}

function cleanDescription(raw, tag) {
  let desc = raw.trim();
  const escapedTag = tag.replace(/[.*+?^${}()|[\]\\]/g, '\\$&');
  desc = desc.replace(new RegExp(`\\s*\\(${escapedTag}\\)$`), '');
  desc = desc.replace(/\s*\(v\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?\)$/, '').trim();
  if (!desc) return '';
  return desc.charAt(0).toUpperCase() + desc.slice(1);
}

export function categorizeSubject(subject, tag) {
  const trimmed = subject.trim();
  if (!trimmed || /^Merge\s+(pull request|branch)\b/i.test(trimmed)) {
    return null;
  }

  const conventional = trimmed.match(/^([a-zA-Z]+)(?:\(([^)]+)\))?(!)?:\s*(.+)$/);
  if (!conventional) {
    const cleaned = cleanDescription(trimmed, tag);
    return cleaned ? { section: 'Improvements', line: `- ${cleaned}` } : null;
  }

  const kind = conventional[1].toLowerCase();
  const scope = conventional[2]?.trim();
  const desc = cleanDescription(conventional[4], tag);
  if (!desc) return null;

  let section = 'Maintenance';
  if (kind === 'feat') {
    section = 'Features';
  } else if (kind === 'fix') {
    section = 'Bug Fixes';
  } else if (kind === 'perf' || kind === 'refactor' || kind === 'ux' || kind === 'ui') {
    section = 'Improvements';
  }

  const line = scope ? `- **${scope}:** ${desc}` : `- ${desc}`;
  return { section, line };
}

export function generateReleaseNotes({ rootDir, tag, repo }) {
  const prevTag = findPreviousTag(rootDir, tag);
  let headRef = 'HEAD';
  try {
    execFileSync('git', ['rev-parse', '--verify', '--quiet', `refs/tags/${tag}`], {
      cwd: rootDir,
      stdio: 'ignore',
    });
    headRef = tag;
  } catch {
    headRef = 'HEAD';
  }
  const range = prevTag ? `${prevTag}..${headRef}` : headRef;
  const rawLog = git(rootDir, ['log', '--no-merges', '--format=%s', range]);
  const subjects = rawLog ? rawLog.split(/\r?\n/) : [];

  const sections = {
    Features: [],
    'Bug Fixes': [],
    Improvements: [],
    Maintenance: [],
  };

  for (const subject of subjects) {
    const parsed = categorizeSubject(subject, tag);
    if (parsed) {
      sections[parsed.section].push(parsed.line);
    }
  }

  const parts = [];
  for (const heading of ['Features', 'Bug Fixes', 'Improvements', 'Maintenance']) {
    if (sections[heading].length > 0) {
      parts.push(`### ${heading}\n${sections[heading].join('\n')}`);
    }
  }

  if (parts.length === 0) {
    parts.push(`Release ${tag}.`);
  }

  if (prevTag) {
    parts.push(`Full Changelog: https://github.com/${repo}/compare/${prevTag}...${tag}`);
  }

  return `${parts.join('\n\n')}\n`;
}

function parseCliArgs(argv, rootDir) {
  let tag = null;
  let repo = 'nushydude/lightpad';
  let out = null;

  for (let i = 0; i < argv.length; i++) {
    const arg = argv[i];
    if (arg === '--tag') {
      tag = argv[++i] ?? null;
    } else if (arg === '--repo') {
      repo = argv[++i] ?? repo;
    } else if (arg === '--out') {
      out = argv[++i] ?? null;
    } else {
      throw new Error(`Unknown argument: ${arg}`);
    }
  }

  if (!tag) {
    const version = readVersionFromCargo(rootDir);
    tag = version.startsWith('v') ? version : `v${version}`;
  }

  return { tag, repo, out };
}

function main() {
  const rootDir = path.resolve(import.meta.dirname, '..');
  const { tag, repo, out } = parseCliArgs(process.argv.slice(2), rootDir);
  const notes = generateReleaseNotes({ rootDir, tag, repo });
  if (out) {
    fs.writeFileSync(path.resolve(rootDir, out), notes, 'utf8');
  } else {
    process.stdout.write(notes);
  }
}

if (process.argv[1] && import.meta.url === pathToFileURL(path.resolve(process.argv[1])).href) {
  main();
}
