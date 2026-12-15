// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (c) 2026 CrabIndex contributors

import { useCallback, useEffect, useState } from "react";
import { Trash2 } from "lucide-react";
import { clearFdbLog, getFdbLog, setFdbLog } from "../lib/api.js";
import { useConfirm } from "../components/Confirm.jsx";
import { useToast } from "../components/Toast.jsx";
import { ErrorBox, Spinner, StatusDot, Toggle } from "../components/ui.jsx";
import { formatBytes } from "../lib/format.js";
import { useT } from "../lang/index.jsx";

const LIMITS = [
  { key: "retentionDays", id: "fdb-days", label: "fdb_keep_days" },
  { key: "maxSizeMb", id: "fdb-size", label: "fdb_max_mb" },
  { key: "maxFiles", id: "fdb-files", label: "fdb_max_files" },
];
const MAX_LIMIT = 1_000_000;

/** FileDB change journal (logFdb): on/off, limits and disk usage. */
export function FdbJournalCard({ onChanged }) {
  const t = useT();
  const [st, setSt] = useState(null);
  const [loadError, setLoadError] = useState(null);
  const [form, setForm] = useState({});
  const [busy, setBusy] = useState("");
  const confirm = useConfirm();
  const toast = useToast();

  const loadLimits = useCallback((v) => {
    setSt(v);
    const entries = LIMITS.map(({ key }) => [key, String(v[key] ?? "")]);
    setForm(Object.fromEntries(entries));
  }, []);

  const load = useCallback(
    async ({ signal, keepDraft = false } = {}) => {
      setLoadError(null);
      try {
        const state = await getFdbLog({ signal });
        if (signal?.aborted) return;
        if (keepDraft) setSt(state);
        else loadLimits(state);
      } catch (e) {
        if (!signal?.aborted && e?.status !== 401) setLoadError(e);
      }
    },
    [loadLimits],
  );

  useEffect(() => {
    const request = new AbortController();
    load({ signal: request.signal });
    return () => request.abort();
  }, [load]);

  const save = async (key, patch, done) => {
    setBusy(key);
    try {
      const r = await setFdbLog(patch);
      setLoadError(null);
      if (key === "limits") loadLimits(r.state);
      else setSt(r.state);
      toast.success(done);
      onChanged?.();
    } catch (e) {
      if (e?.status !== 401)
        toast.error(t("fdb_not_saved"), e?.message || String(e));
    } finally {
      setBusy("");
    }
  };

  const toggle = async (on) => {
    if (on) {
      const ok = await confirm({
        title: t("fdb_enable_title"),
        message: t("fdb_enable_msg"),
        confirmLabel: t("enable"),
      });
      if (!ok) return;
    }
    await save(
      "toggle",
      { enabled: on },
      on ? t("fdb_on_toast") : t("fdb_off_toast"),
    );
  };

  const saveLimits = (e) => {
    e.preventDefault();
    const patch = {};
    for (const { key } of LIMITS) {
      const value = Number(form[key]);
      if (
        !form[key].trim() ||
        !Number.isInteger(value) ||
        value < 0 ||
        value > MAX_LIMIT
      ) {
        toast.error(t("fdb_check_values"), t("fdb_need_ints"));
        return;
      }
      patch[key] = value;
    }
    save("limits", patch, t("fdb_limits_saved"));
  };

  const clear = async () => {
    const ok = await confirm({
      title: t("fdb_clear_title"),
      message: t("fdb_clear_msg", { size: formatBytes(st?.totalBytes || 0) }),
      confirmLabel: t("delete"),
      danger: true,
    });
    if (!ok) return;
    setBusy("clear");
    try {
      const r = await clearFdbLog();
      toast.success(t("fdb_cleared", { files: r.files, bytes: formatBytes(r.bytes) }));
      onChanged?.();
      await load({ keepDraft: true });
    } catch (e) {
      if (e?.status !== 401) toast.error(t("fdb_not_deleted"), e?.message || String(e));
    } finally {
      setBusy("");
    }
  };

  if (loadError && !st) {
    return <ErrorBox error={loadError} onRetry={() => load()} />;
  }
  if (!st) return <Spinner label={t("loading")} />;
  const over =
    (st.maxSizeMb > 0 && st.totalBytes > st.maxSizeMb * 1024 * 1024) ||
    (st.maxFiles > 0 && st.files > st.maxFiles);

  return (
    <section className="card mb-6 p-5" aria-labelledby="fdb-journal">
      <div className="flex flex-wrap items-start justify-between gap-4">
        <div className="min-w-0">
          <h2 id="fdb-journal" className="font-semibold">
            {t("fdb_title")}
          </h2>
          <p className="mt-1 max-w-2xl text-sm text-muted">{t("fdb_desc")}</p>
        </div>
        <Toggle
          id="fdb-journal-on"
          checked={!!st.enabled}
          onChange={toggle}
          disabled={!!busy}
          label={st.enabled ? t("fdb_enabled") : t("fdb_disabled")}
        />
      </div>
      <ErrorBox
        error={loadError}
        onRetry={() => load({ keepDraft: true })}
      />
      <div className="mt-4 flex flex-wrap items-center gap-x-6 gap-y-2 text-sm">
        <StatusDot
          tone={over ? "warn" : st.totalBytes ? "brand" : "muted"}
          label={t("fdb_on_disk", { size: formatBytes(st.totalBytes), files: st.files })}
        />
        {st.oldest ? (
          <span className="text-xs text-muted">
            {st.oldest === st.newest
              ? st.oldest
              : `${st.oldest} - ${st.newest}`}
          </span>
        ) : null}
        <button
          type="button"
          className="btn btn-sm"
          onClick={clear}
          disabled={!!busy || !st.files}
        >
          {busy === "clear" ? (
            <Spinner />
          ) : (
            <Trash2 className="size-4" aria-hidden="true" />
          )}{" "}
          {t("fdb_clear_btn")}
        </button>
      </div>
      <form
        className="mt-4 flex flex-wrap items-end gap-3"
        onSubmit={saveLimits}
      >
        {LIMITS.map(({ key, id, label }) => (
          <div key={key} className="min-w-0 flex-1 basis-40">
            <label className="label" htmlFor={id}>
              {t(label)}
            </label>
            <input
              id={id}
              type="number"
              inputMode="numeric"
              required
              min="0"
              max={MAX_LIMIT}
              aria-describedby="fdb-limits-note"
              disabled={busy === "limits"}
              className="input tabular-nums"
              value={form[key]}
              onChange={(e) => setForm({ ...form, [key]: e.target.value })}
            />
          </div>
        ))}
        <button type="submit" className="btn btn-sm" disabled={!!busy}>
          {busy === "limits" ? <Spinner /> : null} {t("fdb_save_limits")}
        </button>
      </form>
      <p id="fdb-limits-note" className="mt-3 text-xs leading-relaxed text-muted">
        {t("fdb_note")}
      </p>
    </section>
  );
}
