import * as React from "react";
import { FileText } from "lucide-react";
import { useClient } from "urql";
import { Button } from "@/components/ui/button";
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from "@/components/ui/dialog";
import { useJobRunToastsOptional } from "@/components/root/job-run-provider";
import { useGlobalStatus } from "@/lib/context/global-status-context";
import { useExperimentalFeaturesEnabled } from "@/lib/context/instance-features-context";
import { useTranslate } from "@/lib/context/translate-context";
import { userFacingGraphQlErrorMessage } from "@/lib/graphql/error-message";
import { JOB_RUN_FIELDS } from "@/lib/graphql/queries";
import { normalizeJobRun } from "@/lib/utils/job-runs";

const start = `mutation StartNfoGeneration($titleIds: [ID!]!, $replaceExisting: Boolean!) {
  startNfoGeneration(titleIds: $titleIds, replaceExisting: $replaceExisting) { ${JOB_RUN_FIELDS} }
}`;

/** Shown only while experimental features are on. */
export function CreateNfoButton({
  titleIds,
  disabled = false,
  className,
}: {
  titleIds: string[];
  disabled?: boolean;
  className?: string;
}) {
  const t = useTranslate();
  const client = useClient();
  const setStatus = useGlobalStatus();
  const jobRunToasts = useJobRunToastsOptional();
  const experimentalFeaturesEnabled = useExperimentalFeaturesEnabled();
  const [open, setOpen] = React.useState(false);
  const [pending, setPending] = React.useState(false);

  const submit = async (replaceExisting: boolean) => {
    setPending(true);
    try {
      const result = await client
        .mutation(start, { titleIds, replaceExisting })
        .toPromise();
      if (result.error) {
        setStatus(
          userFacingGraphQlErrorMessage(result.error, t("nfo.failed"), t),
          { level: "ERROR" },
        );
        return;
      }
      const run = normalizeJobRun(result.data?.startNfoGeneration);
      if (!run) {
        setStatus(t("nfo.failed"), { level: "ERROR" });
        return;
      }
      jobRunToasts?.registerInteractiveJobRun(run);
      setOpen(false);
    } catch {
      setStatus(t("nfo.failed"), { level: "ERROR" });
    } finally {
      setPending(false);
    }
  };

  if (!experimentalFeaturesEnabled) return null;

  return (
    <>
      <Button
        type="button"
        variant="outline"
        className={className}
        disabled={disabled || pending || titleIds.length === 0}
        onClick={() => setOpen(true)}
      >
        <FileText className="h-4 w-4" />
        {t("nfo.create")}
      </Button>
      <Dialog open={open} onOpenChange={setOpen}>
        <DialogContent>
          <DialogHeader>
            <DialogTitle>{t("nfo.create")}</DialogTitle>
            <DialogDescription>{t("nfo.replaceWarning")}</DialogDescription>
          </DialogHeader>
          <DialogFooter>
            <Button
              type="button"
              variant="outline"
              disabled={pending}
              onClick={() => void submit(false)}
            >
              {t("nfo.onlyMissing")}
            </Button>
            <Button
              type="button"
              variant="destructive"
              disabled={pending}
              onClick={() => void submit(true)}
            >
              {t("nfo.missingAndExisting")}
            </Button>
          </DialogFooter>
        </DialogContent>
      </Dialog>
    </>
  );
}
