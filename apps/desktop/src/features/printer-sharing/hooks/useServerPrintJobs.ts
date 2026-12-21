import { useCallback, useEffect, useRef, useState } from "react";

import { cancelServerPrintJob, listServerPrintJobs } from "@/api/ipc";
import { toAppError, type AppError, type ServerPrintJob } from "@/api/types";

export interface ServerPrintJobsController {
  jobs: ServerPrintJob[];
  loading: boolean;
  cancelingId: number | null;
  error: AppError | null;
  refresh: () => Promise<void>;
  cancelJob: (jobId: number) => Promise<void>;
}

const POLL_INTERVAL_MS = 3000;

/**
 * Tracks active and recent print jobs handled by the Server sharing endpoint.
 *
 * Polls while `active` is true (e.g., when the user is viewing the Share printers page while
 * Server Sharing is running) and supports manual refresh and cancelling pending jobs.
 */
export function useServerPrintJobs(active: boolean): ServerPrintJobsController {
  const [jobs, setJobs] = useState<ServerPrintJob[]>([]);
  const [loading, setLoading] = useState(false);
  const [cancelingId, setCancelingId] = useState<number | null>(null);
  const [error, setError] = useState<AppError | null>(null);
  const mountedRef = useRef(true);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  const refresh = useCallback(async () => {
    setLoading(true);
    try {
      const next = await listServerPrintJobs();
      if (!mountedRef.current) return;
      setJobs(next);
      setError(null);
    } catch (cause) {
      if (!mountedRef.current) return;
      setError(toAppError(cause));
    } finally {
      if (mountedRef.current) {
        setLoading(false);
      }
    }
  }, []);

  useEffect(() => {
    if (!active) {
      return;
    }
    void refresh();
    const timer = window.setInterval(() => {
      void refresh();
    }, POLL_INTERVAL_MS);
    return () => {
      window.clearInterval(timer);
    };
  }, [active, refresh]);

  const cancelJob = useCallback(
    async (jobId: number) => {
      setCancelingId(jobId);
      setError(null);
      try {
        const updated = await cancelServerPrintJob(jobId);
        if (!mountedRef.current) return;
        setJobs((prev) => prev.map((job) => (job.id === updated.id ? updated : job)));
      } catch (cause) {
        if (!mountedRef.current) return;
        setError(toAppError(cause));
        await refresh();
      } finally {
        if (mountedRef.current) {
          setCancelingId(null);
        }
      }
    },
    [refresh],
  );

  return {
    jobs,
    loading,
    cancelingId,
    error,
    refresh,
    cancelJob,
  };
}
