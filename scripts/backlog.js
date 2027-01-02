#!/usr/bin/env node
"use strict";

const fs = require("node:fs");
const path = require("node:path");

const REPO_ROOT = path.resolve(__dirname, "..");
const DEFAULT_BACKLOG_PATH = path.join(REPO_ROOT, "BACKLOG.md");
const DEFAULT_ARCHIVE_PATH = path.join(REPO_ROOT, "docs", "BACKLOG_ARCHIVE.md");

const VALID_PRIORITIES = ["P0", "P1", "P2", "P3"];
const VALID_CATEGORIES = ["perf", "ux", "cleanup", "bug", "feature", "arch"];
const VALID_AREAS = [
  "chrome",
  "docs",
  "document",
  "editor",
  "persistence",
  "preview",
  "release",
  "scripts",
  "search",
  "shell",
  "update",
  "window",
];
const VALID_EFFORTS = ["S", "M", "L"];
const ACTIVE_STATUSES = ["open", "in-progress", "blocked"];
const CLOSED_STATUSES = ["done", "wontfix"];
const VALID_STATUSES = [...ACTIVE_STATUSES, ...CLOSED_STATUSES];

const ID_RE = /^BL-(\d{3,})$/;
const ACTIVE_HEADING = "## Active Backlog";
const COMPLETED_HEADING = "## Completed";
const ACTIVE_HEADER_CELLS = ["ID", "Priority", "Category", "Area", "Effort", "Status", "Title", "Ref / Notes"];
const COMPLETED_HEADER_CELLS = ["ID", "Priority", "Category", "Area", "Effort", "Status", "Title", "Closed / Notes"];

function loadValidAreas() {
  return [...VALID_AREAS];
}

function splitMarkdownRow(line) {
  const trimmed = String(line || "").trim();
  if (!trimmed.startsWith("|") || !trimmed.endsWith("|")) return null;
  const inner = trimmed.slice(1, -1);
  const cells = [];
  let current = "";
  for (let i = 0; i < inner.length; i += 1) {
    const ch = inner[i];
    if (ch === "\\" && i + 1 < inner.length && inner[i + 1] === "|") {
      current += "|";
      i += 1;
    } else if (ch === "|") {
      cells.push(current.trim());
      current = "";
    } else {
      current += ch;
    }
  }
  cells.push(current.trim());
  return cells;
}

function isSeparatorRow(cells) {
  return Array.isArray(cells) && cells.length > 0 && cells.every((cell) => /^:?-{3,}:?$/.test(cell));
}

function normalizeText(value) {
  return String(value ?? "")
    .replace(/\r?\n+/g, " ")
    .trim();
}

function sanitizeCell(value) {
  return normalizeText(value).replace(/\|/g, "\\|");
}

function formatTableRow(item) {
  const cols = [
    item.id,
    item.priority,
    item.category,
    item.area,
    item.effort,
    item.status,
    sanitizeCell(item.title),
    sanitizeCell(item.notes),
  ];
  return `| ${cols.join(" | ")} |`;
}

function parseTableSection(lines, heading) {
  const headingIdx = lines.findIndex((line) => line.trim() === heading);
  if (headingIdx === -1) {
    return { found: false, headerIdx: -1, sepIdx: -1, endIdx: -1, headerCells: null, rows: [] };
  }
  let idx = headingIdx + 1;
  while (idx < lines.length && lines[idx].trim() === "") idx += 1;
  const headerCells = idx < lines.length ? splitMarkdownRow(lines[idx]) : null;
  const headerIdx = idx;
  const sepCells = idx + 1 < lines.length ? splitMarkdownRow(lines[idx + 1]) : null;
  const sepIdx = isSeparatorRow(sepCells) ? idx + 1 : -1;
  if (!headerCells || sepIdx === -1) {
    return { found: true, headerIdx, sepIdx, endIdx: idx, headerCells, rows: [] };
  }
  const rows = [];
  let rowIdx = sepIdx + 1;
  while (rowIdx < lines.length) {
    const raw = lines[rowIdx];
    const trimmed = raw.trim();
    if (!trimmed) break;
    if (trimmed.startsWith("## ")) break;
    const cells = splitMarkdownRow(raw);
    if (!cells) break;
    rows.push({
      lineNumber: rowIdx + 1,
      cells,
      id: cells[0] || "",
      priority: cells[1] || "",
      category: cells[2] || "",
      area: cells[3] || "",
      effort: cells[4] || "",
      status: cells[5] || "",
      title: cells[6] || "",
      notes: cells[7] || "",
    });
    rowIdx += 1;
  }
  return { found: true, headerIdx, sepIdx, endIdx: rowIdx, headerCells, rows };
}

function parseBacklog(markdown) {
  const eol = markdown.includes("\r\n") ? "\r\n" : "\n";
  const lines = markdown.split(/\r?\n/);
  const active = parseTableSection(lines, ACTIVE_HEADING);
  const completed = parseTableSection(lines, COMPLETED_HEADING);
  return { eol, lines, active, completed };
}

function priorityRank(priority) {
  const idx = VALID_PRIORITIES.indexOf(priority);
  return idx === -1 ? VALID_PRIORITIES.length : idx;
}

function numericId(id) {
  const match = ID_RE.exec(String(id || "").trim());
  return match ? Number(match[1]) : Number.MAX_SAFE_INTEGER;
}

function formatId(num) {
  return `BL-${String(num).padStart(3, "0")}`;
}

function nextBacklogId(parsed, archiveParsed = null) {
  let maxId = 0;
  const rows = [
    ...parsed.active.rows,
    ...parsed.completed.rows,
    ...(archiveParsed ? archiveParsed.completed.rows : []),
  ];
  for (const row of rows) {
    const match = ID_RE.exec(row.id);
    if (match) {
      const n = Number(match[1]);
      if (n > maxId) maxId = n;
    }
  }
  return formatId(maxId + 1);
}

function resolveArchivePath(filePath, explicitArchive = null) {
  if (explicitArchive) return path.resolve(explicitArchive);
  return path.resolve(filePath) === DEFAULT_BACKLOG_PATH ? DEFAULT_ARCHIVE_PATH : null;
}

function parseArchive(markdown) {
  const eol = markdown.includes("\r\n") ? "\r\n" : "\n";
  const lines = markdown.split(/\r?\n/);
  const completed = parseTableSection(lines, COMPLETED_HEADING);
  return { eol, lines, completed };
}

function serializeArchive(archiveParsed, completedRows) {
  const outLines = [...archiveParsed.lines];
  const formatted = completedRows.map(formatTableRow);
  outLines.splice(
    archiveParsed.completed.sepIdx + 1,
    archiveParsed.completed.endIdx - (archiveParsed.completed.sepIdx + 1),
    ...formatted,
  );
  return outLines.join(archiveParsed.eol);
}

function emptyArchiveMarkdown(eol = "\n") {
  return [
    "# Project Backlog Archive",
    "",
    "Completed items archived from [`BACKLOG.md`](../BACKLOG.md) via `node scripts/backlog.js archive`.",
    "",
    COMPLETED_HEADING,
    "",
    `| ${COMPLETED_HEADER_CELLS.join(" | ")} |`,
    "|---|---|---|---|---|---|---|---|",
    "",
  ].join(eol);
}

function sortActiveRows(rows) {
  return [...rows].sort((a, b) => {
    const pDiff = priorityRank(a.priority) - priorityRank(b.priority);
    if (pDiff !== 0) return pDiff;
    return numericId(a.id) - numericId(b.id) || a.id.localeCompare(b.id);
  });
}

function serializeWithTables(parsed, activeRows, completedRows) {
  if (parsed.active.sepIdx === -1 || parsed.completed.sepIdx === -1) {
    throw new Error("BACKLOG.md is missing the Active Backlog or Completed markdown table.");
  }
  const activeBeforeCompleted = parsed.active.sepIdx < parsed.completed.sepIdx;
  const sections = activeBeforeCompleted
    ? [
      { start: parsed.active.sepIdx + 1, end: parsed.active.endIdx, rows: activeRows },
      { start: parsed.completed.sepIdx + 1, end: parsed.completed.endIdx, rows: completedRows },
    ]
    : [
      { start: parsed.completed.sepIdx + 1, end: parsed.completed.endIdx, rows: completedRows },
      { start: parsed.active.sepIdx + 1, end: parsed.active.endIdx, rows: activeRows },
    ];
  const outLines = [...parsed.lines];
  // Replace from bottom up so earlier indices remain valid.
  for (let i = sections.length - 1; i >= 0; i -= 1) {
    const sec = sections[i];
    const formatted = sec.rows.map(formatTableRow);
    outLines.splice(sec.start, sec.end - sec.start, ...formatted);
  }
  return outLines.join(parsed.eol);
}

function writeAtomic(filePath, content) {
  const dir = path.dirname(filePath);
  fs.mkdirSync(dir, { recursive: true });
  const tmpPath = path.join(dir, `.${path.basename(filePath)}.${process.pid}.tmp`);
  fs.writeFileSync(tmpPath, content, "utf8");
  fs.renameSync(tmpPath, filePath);
}

function assertValidEnum(value, allowed, label) {
  if (!allowed.includes(value)) {
    throw new Error(`Invalid ${label} "${value}". Expected one of: ${allowed.join(", ")}.`);
  }
}

function validateBacklog(markdown, { validAreas = loadValidAreas(), archiveMarkdown = null } = {}) {
  const errors = [];
  const parsed = parseBacklog(markdown);

  const checkHeader = (section, heading, expectedHeader, label = "") => {
    const prefix = label ? `${label}: ` : "";
    if (!section.found) {
      errors.push(`${prefix}Missing required section "${heading}".`);
      return;
    }
    if (section.sepIdx === -1 || !section.headerCells) {
      errors.push(`${prefix}Section "${heading}" is missing a valid Markdown table.`);
      return;
    }
    if (JSON.stringify(section.headerCells) !== JSON.stringify(expectedHeader)) {
      errors.push(`${prefix}Section "${heading}" header mismatch. Expected: ${expectedHeader.join(" | ")}`);
    }
  };

  checkHeader(parsed.active, ACTIVE_HEADING, ACTIVE_HEADER_CELLS);
  checkHeader(parsed.completed, COMPLETED_HEADING, COMPLETED_HEADER_CELLS);

  const seenIds = new Map();
  const checkRows = (rows, expectedStatuses, sectionName, label = "") => {
    const prefix = label ? `${label}: ` : "";
    for (const row of rows) {
      if (row.cells.length !== 8) {
        errors.push(`${prefix}Line ${row.lineNumber} (${sectionName}): expected 8 columns, got ${row.cells.length}.`);
        continue;
      }
      if (!ID_RE.test(row.id)) {
        errors.push(`${prefix}Line ${row.lineNumber} (${sectionName}): invalid ID "${row.id}" (expected BL-NNN).`);
      } else if (seenIds.has(row.id)) {
        errors.push(`${prefix}Line ${row.lineNumber} (${sectionName}): duplicate ID "${row.id}" (first seen at ${seenIds.get(row.id)}).`);
      } else {
        seenIds.set(row.id, label ? `${label} line ${row.lineNumber}` : `line ${row.lineNumber}`);
      }
      if (!VALID_PRIORITIES.includes(row.priority)) {
        errors.push(`${prefix}Line ${row.lineNumber} (${row.id}): invalid priority "${row.priority}".`);
      }
      if (!VALID_CATEGORIES.includes(row.category)) {
        errors.push(`${prefix}Line ${row.lineNumber} (${row.id}): invalid category "${row.category}".`);
      }
      if (!validAreas.includes(row.area)) {
        errors.push(`${prefix}Line ${row.lineNumber} (${row.id}): invalid area "${row.area}".`);
      }
      if (!VALID_EFFORTS.includes(row.effort)) {
        errors.push(`${prefix}Line ${row.lineNumber} (${row.id}): invalid effort "${row.effort}".`);
      }
      if (!VALID_STATUSES.includes(row.status)) {
        errors.push(`${prefix}Line ${row.lineNumber} (${row.id}): invalid status "${row.status}".`);
      } else if (!expectedStatuses.includes(row.status)) {
        errors.push(`${prefix}Line ${row.lineNumber} (${row.id}): status "${row.status}" is not allowed in "${sectionName}".`);
      }
      if (!row.title.trim()) {
        errors.push(`${prefix}Line ${row.lineNumber} (${row.id}): title must not be empty.`);
      }
    }
  };

  if (parsed.active.sepIdx !== -1) checkRows(parsed.active.rows, ACTIVE_STATUSES, ACTIVE_HEADING);
  if (parsed.completed.sepIdx !== -1) checkRows(parsed.completed.rows, CLOSED_STATUSES, COMPLETED_HEADING);

  let archivedCount = 0;
  if (archiveMarkdown !== null) {
    const archiveParsed = parseArchive(archiveMarkdown);
    checkHeader(archiveParsed.completed, COMPLETED_HEADING, COMPLETED_HEADER_CELLS, "archive");
    if (archiveParsed.completed.sepIdx !== -1) {
      checkRows(archiveParsed.completed.rows, CLOSED_STATUSES, COMPLETED_HEADING, "archive");
      archivedCount = archiveParsed.completed.rows.length;
    }
  }

  return {
    ok: errors.length === 0,
    errors,
    activeCount: parsed.active.rows.length,
    completedCount: parsed.completed.rows.length,
    archivedCount,
  };
}

function listBacklogItems(filePath = DEFAULT_BACKLOG_PATH, filters = {}) {
  const markdown = fs.readFileSync(filePath, "utf8");
  const parsed = parseBacklog(markdown);
  const statusFilter = filters.status ? String(filters.status).trim().toLowerCase() : "";

  let items;
  if (statusFilter === "all") {
    items = [
      ...parsed.active.rows.map((row) => ({ ...row, section: "active" })),
      ...parsed.completed.rows.map((row) => ({ ...row, section: "completed" })),
    ];
  } else if (statusFilter) {
    assertValidEnum(statusFilter, VALID_STATUSES, "status");
    const pool = CLOSED_STATUSES.includes(statusFilter)
      ? parsed.completed.rows.map((row) => ({ ...row, section: "completed" }))
      : parsed.active.rows.map((row) => ({ ...row, section: "active" }));
    items = pool.filter((row) => row.status === statusFilter);
  } else {
    items = parsed.active.rows.map((row) => ({ ...row, section: "active" }));
  }

  if (filters.priority) {
    const p = String(filters.priority).trim().toUpperCase();
    assertValidEnum(p, VALID_PRIORITIES, "priority");
    items = items.filter((row) => row.priority === p);
  }
  if (filters.category) {
    const c = String(filters.category).trim().toLowerCase();
    assertValidEnum(c, VALID_CATEGORIES, "category");
    items = items.filter((row) => row.category === c);
  }
  if (filters.area) {
    const a = String(filters.area).trim();
    const validAreas = filters.validAreas || loadValidAreas();
    assertValidEnum(a, validAreas, "area");
    items = items.filter((row) => row.area === a);
  }
  if (filters.effort) {
    const e = String(filters.effort).trim().toUpperCase();
    assertValidEnum(e, VALID_EFFORTS, "effort");
    items = items.filter((row) => row.effort === e);
  }
  if (filters.search) {
    const needle = String(filters.search).trim().toLowerCase();
    items = items.filter((row) =>
      row.id.toLowerCase().includes(needle)
      || row.title.toLowerCase().includes(needle)
      || row.notes.toLowerCase().includes(needle));
  }

  return items.map(({ id, priority, category, area, effort, status, title, notes, section }) => ({
    id, priority, category, area, effort, status, title, notes, section,
  }));
}

function addBacklogItem(
  filePath = DEFAULT_BACKLOG_PATH,
  input = {},
  { validAreas = loadValidAreas(), archivePath = null } = {},
) {
  const title = normalizeText(input.title);
  if (!title) throw new Error("--title is required and cannot be empty.");
  const priority = String(input.priority || "").trim().toUpperCase();
  const category = String(input.category || "").trim().toLowerCase();
  const area = String(input.area || "").trim();
  const effort = String(input.effort || "").trim().toUpperCase();
  const status = String(input.status || "open").trim().toLowerCase();
  const notes = normalizeText(input.ref ?? input.notes ?? "");

  assertValidEnum(priority, VALID_PRIORITIES, "priority");
  assertValidEnum(category, VALID_CATEGORIES, "category");
  assertValidEnum(area, validAreas, "area");
  assertValidEnum(effort, VALID_EFFORTS, "effort");
  assertValidEnum(status, ACTIVE_STATUSES, "status for new active item");

  const markdown = fs.readFileSync(filePath, "utf8");
  const parsed = parseBacklog(markdown);
  const resolvedArchive = resolveArchivePath(filePath, archivePath);
  const archiveParsed = resolvedArchive && fs.existsSync(resolvedArchive)
    ? parseArchive(fs.readFileSync(resolvedArchive, "utf8"))
    : null;
  const id = nextBacklogId(parsed, archiveParsed);
  const item = { id, priority, category, area, effort, status, title, notes };
  const nextActive = sortActiveRows([...parsed.active.rows, item]);
  const updated = serializeWithTables(parsed, nextActive, parsed.completed.rows);
  writeAtomic(filePath, updated);
  return item;
}

function archiveBacklogItems(
  filePath = DEFAULT_BACKLOG_PATH,
  { archivePath = null, keep = 0, dryRun = false } = {},
) {
  const keepCount = Number(keep);
  if (!Number.isInteger(keepCount) || keepCount < 0) {
    throw new Error(`Invalid --keep value "${keep}". Expected a non-negative integer.`);
  }
  const targetArchive = resolveArchivePath(filePath, archivePath) || DEFAULT_ARCHIVE_PATH;
  const markdown = fs.readFileSync(filePath, "utf8");
  const parsed = parseBacklog(markdown);
  if (parsed.completed.sepIdx === -1) {
    throw new Error("BACKLOG.md is missing the Completed markdown table.");
  }

  const keptRows = parsed.completed.rows.slice(0, keepCount);
  const toMove = parsed.completed.rows.slice(keepCount);
  if (toMove.length === 0) {
    return { movedCount: 0, keptCount: keptRows.length, archivePath: targetArchive, dryRun };
  }

  const existingArchiveMd = fs.existsSync(targetArchive)
    ? fs.readFileSync(targetArchive, "utf8")
    : emptyArchiveMarkdown(parsed.eol);
  const archiveParsed = parseArchive(existingArchiveMd);
  if (archiveParsed.completed.sepIdx === -1) {
    throw new Error(`Archive file "${targetArchive}" is missing the Completed markdown table.`);
  }

  const existingIds = new Set(archiveParsed.completed.rows.map((row) => row.id));
  const uniqueToMove = toMove.filter((row) => !existingIds.has(row.id));
  const nextArchiveRows = [...uniqueToMove, ...archiveParsed.completed.rows];

  if (!dryRun) {
    writeAtomic(targetArchive, serializeArchive(archiveParsed, nextArchiveRows));
    writeAtomic(filePath, serializeWithTables(parsed, parsed.active.rows, keptRows));
  }

  return {
    movedCount: toMove.length,
    archivedNewCount: uniqueToMove.length,
    keptCount: keptRows.length,
    totalArchivedCount: nextArchiveRows.length,
    archivePath: targetArchive,
    dryRun,
  };
}

function updateBacklogStatus(
  filePath = DEFAULT_BACKLOG_PATH,
  rawId,
  rawStatus,
  { note = "", today = new Date().toISOString().slice(0, 10) } = {},
) {
  const id = String(rawId || "").trim().toUpperCase();
  if (!ID_RE.test(id)) throw new Error(`Invalid backlog ID "${rawId}". Expected format BL-NNN.`);
  const nextStatus = String(rawStatus || "").trim().toLowerCase();
  assertValidEnum(nextStatus, VALID_STATUSES, "status");

  const markdown = fs.readFileSync(filePath, "utf8");
  const parsed = parseBacklog(markdown);

  let found = parsed.active.rows.find((row) => row.id === id);
  let activeRows = [...parsed.active.rows];
  let completedRows = [...parsed.completed.rows];

  if (found) {
    activeRows = activeRows.filter((row) => row.id !== id);
  } else {
    found = completedRows.find((row) => row.id === id);
    if (found) completedRows = completedRows.filter((row) => row.id !== id);
  }
  if (!found) throw new Error(`Backlog item "${id}" not found.`);

  const cleanNote = normalizeText(note);
  let nextNotes = found.notes;
  if (CLOSED_STATUSES.includes(nextStatus)) {
    nextNotes = cleanNote
      ? `${today}: ${cleanNote}`
      : (found.notes ? `${today}: ${found.notes}` : today);
    const updatedItem = { ...found, status: nextStatus, notes: nextNotes };
    completedRows.unshift(updatedItem);
    writeAtomic(filePath, serializeWithTables(parsed, activeRows, completedRows));
    return updatedItem;
  }

  if (cleanNote) nextNotes = cleanNote;
  const updatedItem = { ...found, status: nextStatus, notes: nextNotes };
  activeRows = sortActiveRows([...activeRows, updatedItem]);
  writeAtomic(filePath, serializeWithTables(parsed, activeRows, completedRows));
  return updatedItem;
}

const BOOLEAN_FLAGS = new Set(["help", "json", "dry-run"]);
const GLOBAL_FLAGS = ["file", "archive", "help"];
const COMMAND_FLAGS = {
  check: [],
  list: ["status", "priority", "category", "area", "effort", "search", "json"],
  add: ["title", "priority", "category", "area", "effort", "status", "ref", "notes"],
  status: ["note"],
  archive: ["keep", "dry-run"],
  help: [],
};

function parseCliArgs(argv) {
  const positional = [];
  const flags = {};
  for (let i = 0; i < argv.length; i += 1) {
    const token = argv[i];
    if (token === "-h") {
      flags.help = true;
    } else if (token.startsWith("--")) {
      const eqIdx = token.indexOf("=");
      const key = eqIdx === -1 ? token.slice(2) : token.slice(2, eqIdx);
      if (!key) {
        throw new Error(`Invalid flag "${token}".`);
      }
      if (BOOLEAN_FLAGS.has(key)) {
        if (eqIdx !== -1) {
          throw new Error(`Flag --${key} does not take a value.`);
        }
        flags[key] = true;
      } else if (eqIdx !== -1) {
        flags[key] = token.slice(eqIdx + 1);
      } else if (i + 1 < argv.length) {
        flags[key] = argv[i + 1];
        i += 1;
      } else {
        throw new Error(`Flag --${key} requires a value.`);
      }
    } else {
      positional.push(token);
    }
  }
  return { positional, flags };
}

function validateCliFlags(cmd, flags) {
  const allowed = new Set([...GLOBAL_FLAGS, ...(COMMAND_FLAGS[cmd] || [])]);
  for (const key of Object.keys(flags)) {
    if (!allowed.has(key)) {
      throw new Error(`Unknown flag --${key}.`);
    }
  }
}

function printUsage() {
  console.log([
    "Usage:",
    "  node scripts/backlog.js [--file <path>] [--archive <path>] list [--status <s>|all] [--priority <P0-P3>] [--category <cat>] [--area <area>] [--effort <S|M|L>] [--search <q>] [--json]",
    "  node scripts/backlog.js [--file <path>] [--archive <path>] add --title <text> --priority <P0-P3> --category <cat> --area <area> --effort <S|M|L> [--status open|in-progress|blocked] [--ref <text>]",
    "  node scripts/backlog.js [--file <path>] status <BL-NNN> <open|in-progress|blocked|done|wontfix> [--note <text>]",
    "  node scripts/backlog.js [--file <path>] [--archive <path>] archive [--keep <N>] [--dry-run]",
    "  node scripts/backlog.js [--file <path>] [--archive <path>] check",
    "  node scripts/backlog.js --help",
  ].join("\n"));
}

function runCli(argv = process.argv.slice(2)) {
  const { positional, flags } = parseCliArgs(argv);
  const cmd = positional[0];
  const filePath = flags.file ? path.resolve(flags.file) : DEFAULT_BACKLOG_PATH;
  const archivePath = resolveArchivePath(filePath, flags.archive || null);

  if (flags.help || !cmd || cmd === "help") {
    printUsage();
    return 0;
  }

  if (!Object.prototype.hasOwnProperty.call(COMMAND_FLAGS, cmd)) {
    throw new Error(`Unknown subcommand "${cmd}".`);
  }
  validateCliFlags(cmd, flags);

  if (cmd === "check") {
    const markdown = fs.readFileSync(filePath, "utf8");
    const archiveMarkdown = archivePath && fs.existsSync(archivePath)
      ? fs.readFileSync(archivePath, "utf8")
      : null;
    const result = validateBacklog(markdown, { archiveMarkdown });
    if (!result.ok) {
      for (const err of result.errors) console.error(`ERROR: ${err}`);
      return 1;
    }
    const suffix = archiveMarkdown !== null ? `; archive OK (${result.archivedCount} archived)` : "";
    console.log(`Backlog OK (${result.activeCount} active, ${result.completedCount} completed)${suffix}`);
    return 0;
  }

  if (cmd === "list") {
    const items = listBacklogItems(filePath, {
      status: flags.status,
      priority: flags.priority,
      category: flags.category,
      area: flags.area,
      effort: flags.effort,
      search: flags.search,
    });
    if (flags.json) {
      console.log(JSON.stringify(items, null, 2));
      return 0;
    }
    if (!items.length) {
      console.log("No matching backlog items.");
      return 0;
    }
    for (const item of items) {
      console.log(`${item.id} [${item.priority}] (${item.category}/${item.area}, ${item.effort}, ${item.status}) ${item.title}${item.notes ? ` -- ${item.notes}` : ""}`);
    }
    return 0;
  }

  if (cmd === "add") {
    const item = addBacklogItem(filePath, {
      title: flags.title,
      priority: flags.priority,
      category: flags.category,
      area: flags.area,
      effort: flags.effort,
      status: flags.status,
      ref: flags.ref,
      notes: flags.notes,
    }, { archivePath });
    console.log(`Added ${item.id}: ${formatTableRow(item)}`);
    return 0;
  }

  if (cmd === "status") {
    const [, id, nextStatus] = positional;
    if (!id || !nextStatus) throw new Error("Usage: backlog.js status <BL-NNN> <new-status> [--note <text>]");
    const updated = updateBacklogStatus(filePath, id, nextStatus, { note: flags.note || "" });
    console.log(`Updated ${updated.id} -> ${updated.status}: ${formatTableRow(updated)}`);
    return 0;
  }

  if (cmd === "archive") {
    const result = archiveBacklogItems(filePath, {
      archivePath: flags.archive || null,
      keep: flags.keep !== undefined ? Number(flags.keep) : 0,
      dryRun: Boolean(flags["dry-run"]),
    });
    if (result.movedCount === 0) {
      console.log(`Nothing to archive (${result.keptCount} completed kept).`);
      return 0;
    }
    const prefix = result.dryRun ? "[dry-run] Would archive" : "Archived";
    console.log(`${prefix} ${result.movedCount} item(s) to ${path.relative(REPO_ROOT, result.archivePath) || result.archivePath} (${result.keptCount} kept).`);
    return 0;
  }

  throw new Error(`Unknown subcommand "${cmd}".`);
}

if (require.main === module) {
  try {
    process.exit(runCli());
  } catch (error) {
    console.error(error.message);
    process.exit(1);
  }
}

module.exports = {
  VALID_PRIORITIES,
  VALID_CATEGORIES,
  VALID_AREAS,
  VALID_EFFORTS,
  ACTIVE_STATUSES,
  CLOSED_STATUSES,
  VALID_STATUSES,
  loadValidAreas,
  parseBacklog,
  formatId,
  nextBacklogId,
  validateBacklog,
  listBacklogItems,
  addBacklogItem,
  updateBacklogStatus,
  archiveBacklogItems,
  runCli,
};
