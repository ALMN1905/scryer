export const NFO_JOB_KEY = "NFO_GENERATION";

/** One NFO run as the Activity > NFO list shows it. */
export type NfoRunTitle = {
  titleId: string;
  name: string;
  written: number;
  skipped: number;
  failed: number;
  reasonKeys: string[];
};

export type NfoRun = {
  id: string;
  startedAt: string;
  running: boolean;
  /** The run stopped with an error before it finished; its summary has no counts. */
  stopped: boolean;
  canceled: boolean;
  written: number;
  skipped: number;
  failed: number;
  /** Titles with a problem that the list does not show (the run keeps the first rows only). */
  titlesOmitted: number;
  /** Titles the run covered. */
  titlesTotal: number;
  /** Reason label key and the number of titles it applies to, for every title of the run. */
  reasonCounts: { key: string; count: number }[];
  titles: NfoRunTitle[];
};

const REASON_KEYS: Record<string, string> = {
  no_files: "nfo.reason.noFiles",
  outside_library: "nfo.reason.outsideLibrary",
  write_failed: "nfo.reason.writeFailed",
  render_failed: "nfo.reason.renderFailed",
  busy: "nfo.reason.busy",
  missing_on_disk: "nfo.reason.missingOnDisk",
  unavailable: "nfo.reason.unavailable",
  no_folder: "nfo.reason.noFolder",
  file_gone: "nfo.reason.fileGone",
  not_reached: "nfo.reason.notReached",
};

function record(value: unknown): Record<string, unknown> {
  if (typeof value === "string") {
    try {
      return record(JSON.parse(value));
    } catch {
      return {};
    }
  }
  return value && typeof value === "object" && !Array.isArray(value)
    ? (value as Record<string, unknown>)
    : {};
}

function count(value: unknown): number {
  return typeof value === "number" && Number.isFinite(value) ? value : 0;
}

function title(value: unknown): NfoRunTitle | null {
  const row = record(value);
  if (typeof row.titleId !== "string" || typeof row.name !== "string") {
    return null;
  }
  const reasons = Array.isArray(row.reasons) ? row.reasons : [];
  return {
    titleId: row.titleId,
    name: row.name,
    written: count(row.written),
    skipped: count(row.skipped),
    failed: count(row.failed),
    reasonKeys: reasons.flatMap((reason) =>
      typeof reason === "string" && REASON_KEYS[reason]
        ? [REASON_KEYS[reason]]
        : [],
    ),
  };
}

/** Reads the `jobRuns` payload; runs written before per-title results have none. */
export function nfoRuns(value: unknown): NfoRun[] {
  if (!Array.isArray(value)) return [];
  return value.flatMap((entry) => {
    const run = record(entry);
    if (typeof run.id !== "string" || typeof run.startedAt !== "string") {
      return [];
    }
    const summary = record(run.summaryJson);
    const titles = Array.isArray(summary.titles) ? summary.titles : [];
    return [
      {
        id: run.id,
        startedAt: run.startedAt,
        running: run.completedAt == null,
        stopped: run.status === "FAILED",
        canceled: summary.canceled === true,
        written: count(summary.written),
        skipped: count(summary.skipped),
        failed: count(summary.failed),
        titlesOmitted: count(summary.titlesOmitted),
        titlesTotal: count(summary.titlesTotal),
        reasonCounts: Object.entries(record(summary.reasonTitles)).flatMap(
          ([reason, titles]) =>
            REASON_KEYS[reason] && count(titles) > 0
              ? [{ key: REASON_KEYS[reason], count: count(titles) }]
              : [],
        ),
        titles: titles.flatMap((row) => title(row) ?? []),
      },
    ];
  });
}

/**
 * Whether a job run event means the list must be read again: an NFO run the
 * list does not have yet, or one that ended. Progress of a listed run does not.
 */
export function nfoRunEventChangesList(
  runs: readonly NfoRun[] | null,
  event: unknown,
): boolean {
  const run = record(event);
  if (run.jobKey !== NFO_JOB_KEY || typeof run.id !== "string") return false;
  const listed = runs?.find((entry) => entry.id === run.id);
  return !listed || listed.running !== (run.completedAt == null);
}
