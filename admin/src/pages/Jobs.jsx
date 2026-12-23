// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (c) 2026 CrabIndex contributors

import { useState } from "react";
import { PlayCircle, RefreshCw } from "lucide-react";
import {
  getBackgroundJobs,
  getParseAllStatus,
  resumeParseAll,
} from "../lib/api.js";
import { usePolling } from "../hooks/usePolling.js";
import { useResult } from "../components/ResultDrawer.jsx";
import {
  ErrorBox,
  PageHeader,
  ProgressBar,
  Spinner,
  StatusDot,
  Toggle,
} from "../components/ui.jsx";
import { JobList } from "./Overview.jsx";
import { parseAllProgress } from "./Trackers.jsx";
import { formatDate, formatNumber } from "../lib/format.js";
import { useT } from "../lang/index.jsx";

function cycleStatus(job) {
  if (job.disabled) return { tone: "muted", label: "tr_off" };
  if (job.running) return { tone: "brand", label: "job_running" };
  if (job.pending > 0 && job.retryAtUtc) {
    return {
      tone: "warn",
      label: "job_paused_until",
      vars: { time: formatDate(job.retryAtUtc) },
    };
  }
  if (job.pending > 0) return { tone: "warn", label: "job_paused" };
  return { tone: "muted", label: "job_no_cycle" };
}

export function JobsPage() {
  const t = useT();
  const [live, setLive] = useState(true);
  const jobs = usePolling(getBackgroundJobs, 5000, { enabled: live });
  const pa = usePolling(getParseAllStatus, 5000, { enabled: live });
  const { run } = useResult();
  const [busy, setBusy] = useState(false);

  const reload = () => {
    jobs.reload();
    pa.reload();
  };

  const resume = async () => {
    setBusy(true);
    await run(t("jobs_resume_parseall"), () => resumeParseAll());
    setBusy(false);
    reload();
  };

  const list = Array.isArray(pa.data) ? pa.data : [];

  return (
    <>
      <PageHeader
        title={t("nav_jobs")}
        description={t("jobs_desc")}
        actions={
          <>
            <Toggle
              id="jobs-live"
              checked={live}
              onChange={setLive}
              label={t("auto_refresh")}
            />
            <button type="button" className="btn btn-sm" onClick={reload}>
              <RefreshCw className="size-4" aria-hidden="true" /> {t("refresh")}
            </button>
            <button
              type="button"
              className="btn btn-primary btn-sm"
              onClick={resume}
              disabled={busy}
            >
              {busy ? (
                <Spinner />
              ) : (
                <PlayCircle className="size-4" aria-hidden="true" />
              )}
              {t("jobs_resume_parseall")}
            </button>
          </>
        }
      />
      <ErrorBox error={jobs.error || pa.error} onRetry={reload} />
      <div className="grid gap-6 lg:grid-cols-2">
        <section className="card p-5" aria-labelledby="jobs-active">
          <h2 id="jobs-active" className="mb-4 font-semibold">
            {t("jobs_active")}
          </h2>
          {jobs.loading && !jobs.data ? (
            <Spinner label={t("loading")} />
          ) : (
            <JobList jobs={jobs.data?.jobs} />
          )}
        </section>
        <section className="card p-5" aria-labelledby="jobs-pa">
          <h2 id="jobs-pa" className="mb-4 font-semibold">
            ParseAll
          </h2>
          {pa.loading && !pa.data ? (
            <Spinner label={t("loading")} />
          ) : list.length ? (
            <>
              {list.every((p) => !p.mapCount) ? (
                <p className="mb-4 rounded-lg border border-border bg-surface-2 px-3 py-2 text-xs text-muted">
                  {t("jobs_pa_no_maps")}
                </p>
              ) : null}
              <ul className="space-y-4">
                {list.map((p) => {
                  const pct = parseAllProgress(p);
                  const status = cycleStatus(p);
                  return (
                    <li key={p.tracker}>
                      <div className="mb-1.5 flex flex-wrap items-baseline justify-between gap-x-2 gap-y-1 text-sm">
                        <span className="flex items-center gap-2 font-medium">
                          <StatusDot tone={status.tone} />
                          {p.tracker}
                        </span>
                        <span className="text-xs text-muted tabular-nums">
                          {t(status.label, status.vars)}{" "}
                          · {formatNumber(p.pending)} /{" "}
                          {formatNumber(p.mapCount)}
                        </span>
                      </div>
                      <ProgressBar
                        value={pct ?? 0}
                        label={`ParseAll ${p.tracker}`}
                      />
                    </li>
                  );
                })}
              </ul>
            </>
          ) : (
            <p className="text-sm text-muted">{t("no_data")}</p>
          )}
        </section>
      </div>
    </>
  );
}
