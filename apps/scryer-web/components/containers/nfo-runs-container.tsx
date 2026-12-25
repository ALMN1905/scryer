import * as React from "react";
import { useClient } from "urql";

import { Button } from "@/components/ui/button";
import { Card } from "@/components/ui/card";
import { useGlobalStatus } from "@/lib/context/global-status-context";
import { useTranslate } from "@/lib/context/translate-context";
import { userFacingGraphQlErrorMessage } from "@/lib/graphql/error-message";
import {
  activityJobRunEventsSubscription,
  jobRunsQuery,
} from "@/lib/graphql/queries";
import { useDeferredWsSubscription } from "@/lib/hooks/use-deferred-ws-subscription";
import {
  NFO_JOB_KEY,
  nfoRunEventChangesList,
  nfoRuns,
  type NfoRun,
} from "@/lib/utils/nfo-runs";

const RUN_LIMIT = 30;

const cancelRun = `mutation CancelNfoGeneration($runId: ID!) {
  cancelNfoGeneration(runId: $runId)
}`;

/** The NFO runs an operator started, with the outcome for each title. */
export function NfoRunsContainer() {
  const t = useTranslate();
  const client = useClient();
  const [runs, setRuns] = React.useState<NfoRun[] | null>(null);
  const [error, setError] = React.useState<string | null>(null);
  const [canceling, setCanceling] = React.useState<string | null>(null);
  const setStatus = useGlobalStatus();
  const request = React.useRef(0);

  const load = React.useCallback(async () => {
    const requestId = ++request.current;
    const { data, error: queryError } = await client
      .query(
        jobRunsQuery,
        { jobKey: NFO_JOB_KEY, limit: RUN_LIMIT },
        { requestPolicy: "network-only" },
      )
      .toPromise();
    if (requestId !== request.current) return;
    if (queryError) {
      setError(
        userFacingGraphQlErrorMessage(queryError, t("status.failedToLoad"), t),
      );
      return;
    }
    setError(null);
    setRuns(nfoRuns(data?.jobRuns));
  }, [client, t]);

  const cancel = React.useCallback(
    async (runId: string) => {
      setCanceling(runId);
      try {
        const result = await client.mutation(cancelRun, { runId }).toPromise();
        if (result.error) {
          setStatus(
            userFacingGraphQlErrorMessage(
              result.error,
              t("nfo.cancelFailed"),
              t,
            ),
            { level: "ERROR" },
          );
          return;
        }
        await load();
      } catch {
        setStatus(t("nfo.cancelFailed"), { level: "ERROR" });
      } finally {
        setCanceling(null);
      }
    },
    [client, load, setStatus, t],
  );

  useDeferredWsSubscription<{ data?: { jobRunEvents?: unknown } }>({
    requestKey: "jobRunEvents.nfoRuns",
    request: { query: activityJobRunEventsSubscription },
    startDelayMs: 0,
    onStart: () => void load(),
    onNext(result) {
      if (nfoRunEventChangesList(runs, result.data?.jobRunEvents)) void load();
    },
    onError(subscriptionError) {
      console.error("[nfo-runs] subscription error:", subscriptionError);
    },
  });

  return (
    <Card className="space-y-3">
      {error && (
        <p role="alert" className="text-[var(--scry-danger-text)]">
          {error}
        </p>
      )}
      {runs === null && !error && <p>{t("label.loading")}</p>}
      {runs?.length === 0 && <p>{t("nfo.runsEmpty")}</p>}
      {runs?.map((run) => (
        <details key={run.id} className="rounded-md border p-3">
          <summary className="cursor-pointer">
            <span className="font-medium">
              {new Date(run.startedAt).toLocaleString()}
            </span>
            <span className="ml-3 text-sm">
              {run.running
                ? t("nfo.running")
                : run.stopped
                  ? t("nfo.runFailed")
                  : t("nfo.counts", {
                      written: run.written,
                      skipped: run.skipped,
                      failed: run.failed,
                    })}
              {run.canceled ? ` (${t("nfo.canceled")})` : ""}
            </span>
            {run.running && (
              <Button
                type="button"
                variant="outline"
                size="sm"
                className="ml-3"
                disabled={canceling === run.id}
                onClick={(event) => {
                  event.preventDefault();
                  void cancel(run.id);
                }}
              >
                {t("label.cancel")}
              </Button>
            )}
          </summary>
          {run.titlesTotal > 0 && (
            <p className="mt-2 text-sm">
              {t("nfo.titlesTotal", { count: run.titlesTotal })}
              {run.reasonCounts.map((reason) => (
                <span key={reason.key} className="ml-3">
                  {t(reason.key)}: {reason.count}
                </span>
              ))}
            </p>
          )}
          <ul className="mt-2 divide-y text-sm">
            {run.titles.map((title) => (
              <li key={title.titleId} className="flex flex-wrap gap-x-3 py-1">
                <span className="min-w-0 flex-1 break-words">{title.name}</span>
                <span>
                  {t("nfo.counts", {
                    written: title.written,
                    skipped: title.skipped,
                    failed: title.failed,
                  })}
                </span>
                {title.reasonKeys.map((key) => (
                  <span
                    key={key}
                    className={
                      title.failed > 0 ? "text-[var(--scry-danger-text)]" : ""
                    }
                  >
                    {t(key)}
                  </span>
                ))}
              </li>
            ))}
          </ul>
          {run.titlesOmitted > 0 && (
            <p className="mt-2 text-sm">
              {t("nfo.moreTitles", { count: run.titlesOmitted })}
            </p>
          )}
        </details>
      ))}
    </Card>
  );
}
