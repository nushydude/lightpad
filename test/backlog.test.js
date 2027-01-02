"use strict";

const assert = require("node:assert/strict");
const { spawnSync } = require("node:child_process");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");
const { after, test } = require("node:test");

const {
  addBacklogItem,
  archiveBacklogItems,
  listBacklogItems,
  updateBacklogStatus,
  validateBacklog,
} = require("../scripts/backlog.js");

const REPO = path.resolve(__dirname, "..");
const tempRoot = fs.mkdtempSync(path.join(os.tmpdir(), "lightpad-backlog-test-"));
after(() => {
  fs.rmSync(tempRoot, { recursive: true, force: true });
});

function fixtureFile(name = "BACKLOG.md", content = null) {
  const filePath = path.join(tempRoot, name);
  const seed = content ?? [
    "# Project Backlog",
    "",
    "## Active Backlog",
    "",
    "| ID | Priority | Category | Area | Effort | Status | Title | Ref / Notes |",
    "|---|---|---|---|---|---|---|---|",
    "| BL-001 | P1 | perf | editor | S | open | First item | note-1 |",
    "| BL-002 | P2 | cleanup | scripts | M | in-progress | Second item | note-2 |",
    "",
    "## Completed",
    "",
    "| ID | Priority | Category | Area | Effort | Status | Title | Closed / Notes |",
    "|---|---|---|---|---|---|---|---|",
    "| BL-005 | P3 | arch | window | L | done | Prior archived id | 2026-12-01 |",
    "",
  ].join("\n");
  fs.writeFileSync(filePath, seed, "utf8");
  return filePath;
}

test("repo BACKLOG.md validates cleanly", () => {
  const result = spawnSync(process.execPath, ["scripts/backlog.js", "check"], {
    cwd: REPO,
    encoding: "utf8",
  });
  assert.equal(result.status, 0, result.stderr || result.stdout);
  assert.match(result.stdout, /Backlog OK \(\d+ active, \d+ completed\)/);
});

test("empty backlog lifecycle allocates BL-001, closes to Completed, and reopens cleanly", () => {
  const file = fixtureFile("empty.md", [
    "# Project Backlog",
    "",
    "## Active Backlog",
    "",
    "| ID | Priority | Category | Area | Effort | Status | Title | Ref / Notes |",
    "|---|---|---|---|---|---|---|---|",
    "",
    "## Completed",
    "",
    "| ID | Priority | Category | Area | Effort | Status | Title | Closed / Notes |",
    "|---|---|---|---|---|---|---|---|",
    "",
  ].join("\n"));
  assert.equal(validateBacklog(fs.readFileSync(file, "utf8")).ok, true);

  const created = addBacklogItem(file, {
    title: "Initial item",
    priority: "P1",
    category: "bug",
    area: "chrome",
    effort: "S",
    ref: "src/chrome.rs",
  });
  assert.equal(created.id, "BL-001");
  assert.deepEqual(listBacklogItems(file).map((i) => i.id), ["BL-001"]);
  assert.equal(validateBacklog(fs.readFileSync(file, "utf8")).ok, true);

  const closed = updateBacklogStatus(file, "BL-001", "done", { note: "Shipped", today: "2026-12-17" });
  assert.equal(closed.status, "done");
  assert.equal(closed.notes, "2026-12-17: Shipped");
  assert.deepEqual(listBacklogItems(file), []);
  assert.deepEqual(listBacklogItems(file, { status: "done" }).map((i) => i.id), ["BL-001"]);
  assert.equal(validateBacklog(fs.readFileSync(file, "utf8")).ok, true);

  const reopened = updateBacklogStatus(file, "BL-001", "open", { note: "Needs follow-up" });
  assert.equal(reopened.status, "open");
  assert.equal(reopened.notes, "Needs follow-up");
  assert.deepEqual(listBacklogItems(file).map((i) => i.id), ["BL-001"]);
  assert.deepEqual(listBacklogItems(file, { status: "done" }), []);
  assert.equal(validateBacklog(fs.readFileSync(file, "utf8")).ok, true);
});

test("add allocates sequential max+1 ID across Active+Completed, escapes pipes, sorts by priority, and rejects invalid enums", () => {
  const file = fixtureFile("add.md");
  assert.throws(
    () => addBacklogItem(file, { title: "Bad", priority: "P9", category: "perf", area: "editor", effort: "S" }),
    /Invalid priority/,
  );
  assert.throws(
    () => addBacklogItem(file, { title: "Bad", priority: "P1", category: "unknown", area: "editor", effort: "S" }),
    /Invalid category/,
  );
  assert.throws(
    () => addBacklogItem(file, { title: "Bad", priority: "P1", category: "perf", area: "nope", effort: "S" }),
    /Invalid area/,
  );
  assert.throws(
    () => addBacklogItem(file, { title: "Bad", priority: "P1", category: "perf", area: "editor", effort: "XL" }),
    /Invalid effort/,
  );
  assert.throws(
    () => addBacklogItem(file, { title: "Bad", priority: "P1", category: "perf", area: "editor", effort: "S", status: "done" }),
    /Invalid status for new active item/,
  );

  const created = addBacklogItem(file, {
    title: "Urgent A | B fix\nwith newline",
    priority: "P0",
    category: "bug",
    area: "window",
    effort: "S",
    ref: "a|b",
  });
  assert.equal(created.id, "BL-006");
  const active = listBacklogItems(file);
  assert.deepEqual(active.map((i) => i.id), ["BL-006", "BL-001", "BL-002"]);
  assert.equal(active[0].title, "Urgent A | B fix with newline");
  assert.equal(active[0].notes, "a|b");
  assert.equal(validateBacklog(fs.readFileSync(file, "utf8")).ok, true);
});

test("list filters by status, priority, category, area, effort, search, and emits JSON via CLI", () => {
  const file = fixtureFile("list.md");
  assert.deepEqual(listBacklogItems(file, { status: "open" }).map((i) => i.id), ["BL-001"]);
  assert.deepEqual(listBacklogItems(file, { status: "in-progress" }).map((i) => i.id), ["BL-002"]);
  assert.deepEqual(listBacklogItems(file, { priority: "P1" }).map((i) => i.id), ["BL-001"]);
  assert.deepEqual(listBacklogItems(file, { category: "cleanup", area: "scripts", effort: "M" }).map((i) => i.id), ["BL-002"]);
  assert.deepEqual(listBacklogItems(file, { status: "done" }).map((i) => i.id), ["BL-005"]);
  assert.deepEqual(listBacklogItems(file, { status: "all", search: "archived" }).map((i) => i.id), ["BL-005"]);

  const cli = spawnSync(
    process.execPath,
    ["scripts/backlog.js", "--file", file, "list", "--status", "all", "--priority", "P3", "--json"],
    { cwd: REPO, encoding: "utf8" },
  );
  assert.equal(cli.status, 0, cli.stderr);
  const parsed = JSON.parse(cli.stdout);
  assert.equal(parsed.length, 1);
  assert.equal(parsed[0].id, "BL-005");
});

test("status moves items between Active and Completed cleanly and records close date and note", () => {
  const file = fixtureFile("status.md");
  const closed = updateBacklogStatus(file, "bl-001", "done", { note: "Fixed in abc123", today: "2026-12-16" });
  assert.equal(closed.id, "BL-001");
  assert.equal(closed.status, "done");
  assert.equal(closed.notes, "2026-12-16: Fixed in abc123");
  assert.deepEqual(listBacklogItems(file).map((i) => i.id), ["BL-002"]);
  assert.deepEqual(listBacklogItems(file, { status: "done" }).map((i) => i.id), ["BL-001", "BL-005"]);

  const reopened = updateBacklogStatus(file, "BL-001", "in-progress", { note: "Reopened" });
  assert.equal(reopened.status, "in-progress");
  assert.equal(reopened.notes, "Reopened");
  assert.deepEqual(listBacklogItems(file).map((i) => i.id), ["BL-001", "BL-002"]);
  assert.equal(validateBacklog(fs.readFileSync(file, "utf8")).ok, true);
});

test("validateBacklog rejects duplicate IDs, invalid enums, bad columns, empty titles, header errors, and mismatched statuses", () => {
  const dup = fixtureFile("dup.md", [
    "## Active Backlog",
    "",
    "| ID | Priority | Category | Area | Effort | Status | Title | Ref / Notes |",
    "|---|---|---|---|---|---|---|---|",
    "| BL-001 | P1 | perf | editor | S | done | Closed in active | - |",
    "| BL-001 | P9 | badcat | badarea | XL | open | Dup and bad enums | - |",
    "| BL-002 | P2 | bug | chrome | S | open | | - |",
    "| BL-003 | P2 | bug |",
    "",
    "## Completed",
    "",
    "| ID | Priority | Category | Area | Effort | Status | Title | Closed / Notes |",
    "|---|---|---|---|---|---|---|---|",
    "| BL-004 | P1 | bug | window | S | open | Active in completed | - |",
    "",
  ].join("\n"));
  const res = validateBacklog(fs.readFileSync(dup, "utf8"));
  assert.equal(res.ok, false);
  assert.ok(res.errors.some((e) => /not allowed in "## Active Backlog"/.test(e)));
  assert.ok(res.errors.some((e) => /not allowed in "## Completed"/.test(e)));
  assert.ok(res.errors.some((e) => /duplicate ID "BL-001"/.test(e)));
  assert.ok(res.errors.some((e) => /invalid priority "P9"/.test(e)));
  assert.ok(res.errors.some((e) => /invalid category "badcat"/.test(e)));
  assert.ok(res.errors.some((e) => /invalid area "badarea"/.test(e)));
  assert.ok(res.errors.some((e) => /invalid effort "XL"/.test(e)));
  assert.ok(res.errors.some((e) => /title must not be empty/.test(e)));
  assert.ok(res.errors.some((e) => /expected 8 columns, got 3/.test(e)));

  const badHeader = fixtureFile("bad-header.md", [
    "## Active Backlog",
    "",
    "| ID | Priority |",
    "|---|---|",
    "",
  ].join("\n"));
  const headerRes = validateBacklog(fs.readFileSync(badHeader, "utf8"));
  assert.equal(headerRes.ok, false);
  assert.ok(headerRes.errors.some((e) => /header mismatch/.test(e)));
  assert.ok(headerRes.errors.some((e) => /Missing required section "## Completed"/.test(e)));
});

test("CLI supports --help/-h, rejects unknown flags, and allows --prefixed values", () => {
  for (const flag of ["--help", "-h"]) {
    const res = spawnSync(process.execPath, ["scripts/backlog.js", flag], {
      cwd: REPO,
      encoding: "utf8",
    });
    assert.equal(res.status, 0, res.stderr || res.stdout);
    assert.match(res.stdout, /Usage:/);
  }

  const badFlag = spawnSync(process.execPath, ["scripts/backlog.js", "list", "--prio", "P1"], {
    cwd: REPO,
    encoding: "utf8",
  });
  assert.notEqual(badFlag.status, 0);
  assert.match(badFlag.stderr, /Unknown flag --prio/);

  const file = fixtureFile("flags.md");
  const prefixed = spawnSync(
    process.execPath,
    ["scripts/backlog.js", "--file", file, "status", "BL-001", "open", "--note", "--flag test"],
    { cwd: REPO, encoding: "utf8" },
  );
  assert.equal(prefixed.status, 0, prefixed.stderr || prefixed.stdout);
  assert.equal(listBacklogItems(file).find((i) => i.id === "BL-001").notes, "--flag test");

  const eqFlag = spawnSync(
    process.execPath,
    ["scripts/backlog.js", "--file", file, "list", "--priority=P1", "--json"],
    { cwd: REPO, encoding: "utf8" },
  );
  assert.equal(eqFlag.status, 0, eqFlag.stderr || eqFlag.stdout);
  assert.equal(JSON.parse(eqFlag.stdout).length, 1);
});

test("archiveBacklogItems moves completed rows, preserves max+1 IDs, and validates cross-archive duplicates", () => {
  const file = fixtureFile("archive-main.md");
  const archive = path.join(tempRoot, "archive-done.md");

  const moved = archiveBacklogItems(file, { archivePath: archive });
  assert.equal(moved.movedCount, 1);
  assert.equal(moved.keptCount, 0);
  assert.equal(listBacklogItems(file, { status: "done" }).length, 0);

  const archiveMd = fs.readFileSync(archive, "utf8");
  assert.match(archiveMd, /BL-005/);
  assert.equal(
    validateBacklog(fs.readFileSync(file, "utf8"), { archiveMarkdown: archiveMd }).ok,
    true,
  );

  const created = addBacklogItem(
    file,
    {
      title: "After archive",
      priority: "P2",
      category: "cleanup",
      area: "scripts",
      effort: "S",
    },
    { archivePath: archive },
  );
  assert.equal(created.id, "BL-006");

  const dupMain = fixtureFile("archive-dup.md", [
    "## Active Backlog",
    "",
    "| ID | Priority | Category | Area | Effort | Status | Title | Ref / Notes |",
    "|---|---|---|---|---|---|---|---|",
    "| BL-005 | P1 | bug | window | S | open | Collides with archive | - |",
    "",
    "## Completed",
    "",
    "| ID | Priority | Category | Area | Effort | Status | Title | Closed / Notes |",
    "|---|---|---|---|---|---|---|---|",
    "",
  ].join("\n"));
  const dupRes = validateBacklog(fs.readFileSync(dupMain, "utf8"), { archiveMarkdown: archiveMd });
  assert.equal(dupRes.ok, false);
  assert.ok(dupRes.errors.some((e) => /duplicate ID "BL-005"/.test(e)));
});
