# Change Plan: Scan Plan with Percent (progress during scanning, 100 % = all files scanned)

Source request: user — *"создай план сканирования где максимум — это
просканированы все файлы, и показывать проценты так же в процессе
сканирования"*.

Scope: `application/src-tauri/src/engine` (`analyze.rs`, `mod.rs`) +
tests. No frontend changes (the status bar already renders a numeric
percent for any non-idle phase). No new dependencies.
Status legend: ✅ already in place · ⚠️ partial · ❌ missing

## 1. Current State Analysis

| Phase | Progress today | Why |
|---|---|---|
| Executor (downloads/uploads/removals) | ✅ percent | pool total known at start, done counted per task |
| Remote scan — delta pass (stored link) | ❌ indeterminate | changed items are fetched THEN processed — the total is known after fetch but never published |
| Remote scan — first run / weekly walk | ❌ indeterminate | the recursive children-walk enumerates as it goes — no total exists |
| Remote scan — delta seed after a walk | ❌ indeterminate | the initial delta listing (whole drive, minutes) is fetched silently |
| Shared roots | ❌ indeterminate | same: walk + silent delta seed (a 7k-tree listing took ~3.5 min) |
| Shared-list entry processing | ❌ indeterminate | the merged list (894 entries) is fetched first — total known, never published |
| Local tree analyze | ❌ indeterminate | readdir + processing interleaved — no total |

Key insight: the children-walk cannot ever know its total. But the
**delta API without a stored link returns the entire drive recursively**
in a paged listing — the perfect enumeration source with a **known
total**. Today that listing is only used to *seed* the link after a walk;
the plan makes it the primary enumeration.

## 2. Design

### 2.1 Delta-first enumeration (the scan plan)

- **my-files full scan** = `fetch_delta(None, delta_start_url)` — fetch
  ALL pages first (`total = items.len()`), then process each item through
  the existing decision path → percent = processed / total. The deltaLink
  is stored at the end (the old "seed"). 100 % = **all files scanned**.
- **Shared roots** — same per root: the initial delta listing of the root
  becomes the enumeration (replaces walk-then-seed); total known,
  percent shown.
- **The recursive `analyze_children` walk** stays ONLY as the fallback:
  delta HTTP 410 (expired link), transient failures, or any path-resolution
  error → walk (indeterminate bar, labeled "Scanning <folder>") → after a
  successful fallback walk the delta link is cleared and re-seeded next
  pass.
- Exclusion handling, folder-row creation, local `create_dir_all`,
  conflict decisions — all already live in the delta path
  (`analyze_delta_root`); nothing new to port.
- Weekly integrity walk → also delta-first (the stored link's delta
  listing covers everything changed; for full drift self-heal the walk
  fallback stays available via the weekly counter).

### 2.2 Two-phase local analyze

`analyze_local_tree` currently interleaves readdir and processing. Split:

1. **Collect**: walk the directory tree collecting entries (stat-only,
   fast) → `total = entries.len()`;
2. **Process**: cheap check → hash (on demand) → enqueue/heal →
   percent = processed / total.

Cost: one extra directory iteration (stats only) — negligible; the hash
cache still prevents re-hashing unchanged files.

### 2.3 Scan counters + events

`PassProgress` gains scan fields (same event, same throttle gate):

```rust
scan_total: AtomicU64,   // items in the current scan
scan_done:  AtomicU64,   // items processed
```

- `begin_scan(total)` / `scan_finish_one()` / `scan_done_f()`;
- `emit(app, "analyze", None)` during a scan now computes the percent
  from the scan counters (numeric!); when no scan is running → null
  (indeterminate) as today;
- the throttle gate (≥150 ms, shared across threads) already exists;
- phase stays `"analyze"` — the status text ("Scanning <folder>") keeps
  disambiguating; the frontend needs **no changes** (a numeric percent in
  a non-idle phase already renders the determinate bar + label);
- phases chain honestly within one pass: `analyze` scan 0→100 % →
  `transfer` 0→100 % → idle. A long pass may contain several scans
  (my-files, shared list, shared roots, local trees) — each restarts the
  bar at 0 with its own total; the status text says which one.

### 2.4 Shared-list processing

`build_shared_list` returns the full list → `total = list.len()` → per
entry `scan_finish_one()` → percent during the (potentially network-bound)
entry loop. The cold rebuild itself (Graph pages) stays indeterminate
("shared folders list" label).

## 3. Implementation Steps

### Phase A — scan counters

1. **A1** `engine/mod.rs`: `PassProgress` scan fields +
   `begin_scan/scan_finish_one/scan_percent`; the emit path prefers scan
   percent while a scan is active; `end_scan()`.
2. **A2** `analyze.rs`: `emit_scanning` gains the counter tick (replaces
   the bare event for counted scans); phase-level `emit_scan_phase` stays
   for uncounted phases.

### Phase B — delta-first enumeration

1. **B1** `analyze_delta_root` refactored: `link: Option<String>`
   parameter — None = initial enumeration (fetch first, publish total,
   process with percent, store link); Some = incremental delta (same).
   Both paths share the item-processing loop with percent.
2. **B2** `analyze_remote_me`: no stored link → B1 initial enumeration
   (replaces "full walk + seed"); stored link → incremental delta;
   weekly-walk counter forces B1-enumeration too; walk only on failure.
3. **B3** `analyze_shared_folder`: same — initial delta listing as the
   enumeration per root (kills the silent 3.5-min seed); walk fallback.
4. **B4** The walk (`analyze_children`) keeps its scan events but stays
   indeterminate (fallback-only).

### Phase C — counted local + shared-list scans

1. **C1** `analyze_local_tree` two-phase (collect → process with
   percent).
2. **C2** `analyze_view` shared-entry loop with percent.
3. **C3** Tests:
   - scan counters: `begin_scan(3)` + 3×`scan_finish_one` → percent 33/66/100,
     reset between scans;
   - delta-first first-run: mock Graph — the initial delta listing
     enqueues the same decisions the walk did (rows + downloads), and the
     bar's total matches the listing size;
   - fallback: delta failure → walk still completes the pass;
   - local two-phase: every entry processed exactly once, percent ends at
     100.
4. **C4** Manual matrix: first sync on the real tenant (scan percent
   during the initial listing), a no-change pass (fast scan, no
   regressions), a big shared root (no more silent 3.5-min phases).

## 4. Invariants Checklist

- [ ] 100 % of a scan means **every enumerated file/folder was processed**
      — the total is the real listing size, never an estimate.
- [ ] Scans are countable ONLY where the total is known (delta listings,
      collected local entries, the shared list); everything else stays
      indeterminate — the number never lies.
- [ ] The walk remains the fallback and produces the same decisions as
      the delta enumeration (same decision path, same exclusion filters).
- [ ] Delta links are still stored after a successful enumeration — the
      next pass is incremental.
- [ ] Event contract unchanged (`sync-progress-percent`, phase
      `"analyze"`/`"transfer"`/`"idle"`); the frontend renders the new
      numeric percent without changes.
- [ ] Scan events stay throttled (≥150 ms) — a 9k-item scan emits ~60
      events, not 9k.
- [ ] Cancellation: every scan loop keeps its `ctx.cancelled()` checks.
- [ ] All prior safety invariants (verified baselines, row-drop-before-
      delete, exclusion enforcement) are untouched — the enumeration only
      changes WHERE items come from, not how they are decided.

## 5. Rollout Order & Estimate

1. **Phase A** (scan counters) — foundation, testable alone.
2. **Phase B** (delta-first enumeration) — the core change; the mock
   scenario suite (53 tests) guards the decision-path equivalence.
3. **Phase C** (counted local + shared scans, tests).

Touch estimate: `engine/mod.rs` (~50), `engine/analyze.rs` (~180),
tests (~120). No new dependencies, no frontend changes.

## 6. Deferred (record)

- **Per-file sync status** (the "why is THIS file not syncing" click-through
  plan from the previous revision) — dropped for now; revisit if the
  status-bar progress is not enough for diagnostics.
