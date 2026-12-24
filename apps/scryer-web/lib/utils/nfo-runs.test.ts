import assert from "node:assert/strict";
import { test } from "node:test";

import { nfoRunEventChangesList, nfoRuns } from "./nfo-runs.ts";

test("reads per-title results and maps reason codes to keys", () => {
  const [run] = nfoRuns([
    {
      id: "run-1",
      startedAt: "2026-01-02T03:04:05Z",
      completedAt: "2026-01-02T03:04:06Z",
      summaryJson: {
        written: 3,
        skipped: 4,
        failed: 0,
        titles: [
          {
            titleId: "title-1",
            name: "A series",
            written: 0,
            skipped: 0,
            failed: 0,
            reasons: ["no_files", "something_newer"],
          },
        ],
      },
    },
  ]);
  assert.equal(run.running, false);
  assert.equal(run.written, 3);
  assert.deepEqual(run.titles[0].reasonKeys, ["nfo.reason.noFiles"]);
});

test("a running run and a run without title rows stay readable", () => {
  const [run] = nfoRuns([{ id: "run-2", startedAt: "2026-01-02T03:04:05Z" }]);
  assert.equal(run.running, true);
  assert.deepEqual(run.titles, []);
});

test("a run that stopped with an error reads as failed, not as an empty success", () => {
  const [run] = nfoRuns([
    {
      id: "run-3",
      startedAt: "2026-01-02T03:04:05Z",
      completedAt: "2026-01-02T03:04:06Z",
      status: "FAILED",
      summaryJson: { reason: "JOB_NFO_QUEUE_FULL" },
    },
  ]);
  assert.equal(run.running, false);
  assert.equal(run.stopped, true);
  assert.equal(run.written, 0);
});

test("the busy, missing on disk and unavailable reasons have keys", () => {
  const [run] = nfoRuns([
    {
      id: "run-4",
      startedAt: "2026-01-02T03:04:05Z",
      completedAt: "2026-01-02T03:04:06Z",
      status: "WARNING",
      summaryJson: {
        titles: [
          {
            titleId: "t",
            name: "A title",
            failed: 3,
            reasons: ["busy", "missing_on_disk", "unavailable"],
          },
        ],
      },
    },
  ]);
  assert.equal(run.stopped, false);
  assert.deepEqual(run.titles[0].reasonKeys, [
    "nfo.reason.busy",
    "nfo.reason.missingOnDisk",
    "nfo.reason.unavailable",
  ]);
});

test("a run that lists only part of its problem titles reports how many are not listed", () => {
  const [run] = nfoRuns([
    {
      id: "run-5",
      startedAt: "2026-01-02T03:04:05Z",
      completedAt: "2026-01-02T03:04:06Z",
      summaryJson: {
        written: 10,
        failed: 700,
        titlesTotal: 710,
        titlesOmitted: 200,
        reasonTitles: { write_failed: 700, unknown_new: 3 },
        titles: [],
      },
    },
  ]);
  assert.equal(run.titlesOmitted, 200);
  assert.equal(run.titlesTotal, 710);
  assert.deepEqual(run.reasonCounts, [
    { key: "nfo.reason.writeFailed", count: 700 },
  ]);
  assert.equal(run.failed, 700);
});

test("an event reloads the list only when an NFO run starts or ends", () => {
  const runs = nfoRuns([
    { id: "running", startedAt: "2026-01-02T03:04:05Z", completedAt: null },
    {
      id: "ended",
      startedAt: "2026-01-02T03:04:05Z",
      completedAt: "2026-01-02T03:04:06Z",
    },
  ]);
  const event = (id: string, completedAt: string | null) => ({
    jobKey: "NFO_GENERATION",
    id,
    completedAt,
  });
  assert.equal(nfoRunEventChangesList(runs, event("new", null)), true);
  assert.equal(nfoRunEventChangesList(runs, event("running", null)), false);
  assert.equal(
    nfoRunEventChangesList(runs, event("running", "2026-01-02T03:04:07Z")),
    true,
  );
  assert.equal(
    nfoRunEventChangesList(runs, event("ended", "2026-01-02T03:04:06Z")),
    false,
  );
  // The list is not loaded yet: read it again, the first answer may be older.
  assert.equal(nfoRunEventChangesList(null, event("new", null)), true);
  assert.equal(
    nfoRunEventChangesList(runs, { ...event("new", null), jobKey: "RSS_SYNC" }),
    false,
  );
  assert.equal(nfoRunEventChangesList(runs, undefined), false);
});
