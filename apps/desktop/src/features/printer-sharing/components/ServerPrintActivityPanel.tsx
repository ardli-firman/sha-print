import { Activity, RefreshCw, XCircle } from "lucide-react";

import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import type { ServerPrintJob, ServerPrintJobState } from "@/api/types";
import type { ServerPrintJobsController } from "../hooks/useServerPrintJobs";

export interface ServerPrintActivityPanelProps {
  activity: ServerPrintJobsController;
  sharingRunning: boolean;
}

const STATE_LABEL: Record<ServerPrintJobState, string> = {
  pending: "Queued",
  processing: "Printing",
  completed: "Completed",
  canceled: "Cancelled",
  aborted: "Failed",
  unknown: "Unknown",
};

function badgeVariant(state: ServerPrintJobState): "default" | "secondary" | "destructive" | "outline" {
  switch (state) {
    case "pending":
    case "processing":
      return "default";
    case "completed":
      return "secondary";
    case "aborted":
      return "destructive";
    default:
      return "outline";
  }
}

function formatTime(epochMs: number): string {
  if (!epochMs) return "";
  try {
    return new Date(epochMs).toLocaleTimeString([], {
      hour: "2-digit",
      minute: "2-digit",
      second: "2-digit",
    });
  } catch {
    return "";
  }
}

function isActiveJob(job: ServerPrintJob): boolean {
  return job.state === "pending" || job.state === "processing";
}

export function ServerPrintActivityPanel({
  activity,
  sharingRunning,
}: ServerPrintActivityPanelProps) {
  const { jobs, loading, cancelingId, error, refresh, cancelJob } = activity;
  const activeCount = jobs.filter(isActiveJob).length;

  return (
    <section className="panel feature-panel space-y-4" aria-labelledby="server-activity-title">
      <div className="flex flex-wrap items-start justify-between gap-2">
        <div className="min-w-0">
          <div className="flex flex-wrap items-center gap-2">
            <h2 id="server-activity-title" className="text-base font-semibold">
              Print activity
            </h2>
            {activeCount > 0 ? (
              <Badge variant="default" className="text-[11px]">
                {activeCount} active
              </Badge>
            ) : null}
          </div>
          <p className="text-xs text-muted-foreground">
            Recent print jobs received by this server over the last hour. Document names and
            contents are never shown.
          </p>
        </div>

        <Button
          type="button"
          variant="outline"
          size="sm"
          onClick={() => void refresh()}
          disabled={loading}
          aria-label="Refresh print activity"
        >
          <RefreshCw className={`size-3.5 mr-1 ${loading ? "animate-spin" : ""}`} />
          Refresh
        </Button>
      </div>

      {error ? (
        <div
          className="rounded-lg border border-destructive/40 bg-destructive/10 p-3 text-sm text-destructive"
          role="alert"
        >
          {error.message}
        </div>
      ) : null}

      {jobs.length === 0 ? (
        <div className="rounded-lg border border-dashed p-6 text-center text-sm text-muted-foreground flex flex-col items-center gap-2">
          <Activity className="size-4 opacity-60" aria-hidden="true" />
          <p>
            {sharingRunning
              ? "No print jobs received yet while sharing is active."
              : "Start Server Sharing to accept print jobs from clients."}
          </p>
        </div>
      ) : (
        <ul className="space-y-2" aria-label="Server print jobs">
          {jobs.map((job) => {
            const busy = cancelingId === job.id;
            const timeLabel = formatTime(job.updated_at_ms || job.created_at_ms);

            return (
              <li
                key={job.id}
                className="rounded-lg border bg-card p-3 flex flex-wrap items-center justify-between gap-2"
              >
                <div className="min-w-0 flex-1 space-y-0.5">
                  <div className="flex flex-wrap items-center gap-2">
                    <span className="text-sm font-medium break-words">{job.printer_name}</span>
                    <Badge variant={badgeVariant(job.state)} className="text-[11px] shrink-0">
                      {STATE_LABEL[job.state] ?? job.state}
                    </Badge>
                  </div>
                  <div className="text-xs text-muted-foreground">
                    Job #{job.id}
                    {timeLabel ? ` · ${timeLabel}` : ""}
                  </div>
                </div>

                {job.can_cancel ? (
                  <Button
                    type="button"
                    variant="outline"
                    size="sm"
                    className="h-8 shrink-0 text-xs text-destructive hover:text-destructive hover:bg-destructive/10"
                    disabled={busy}
                    onClick={() => void cancelJob(job.id)}
                    aria-label={`Cancel print job #${job.id}`}
                  >
                    <XCircle className="size-3.5 mr-1" />
                    {busy ? "Cancelling…" : "Cancel job"}
                  </Button>
                ) : null}
              </li>
            );
          })}
        </ul>
      )}
    </section>
  );
}
