// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (c) 2026 CrabIndex contributors

import { describe, expect, it } from "vitest";
import { render, screen } from "@testing-library/react";
import { MemoryRouter } from "react-router";
import { formatDate } from "../../lib/format.js";
import { HealthCard, SyncCheckRow } from "../Overview.jsx";

describe("HealthCard", () => {
  it("shows the local end of a Kinozal HTTP pause and links to the tracker queue", () => {
    const untilUtc = "2026-12-27T19:53:21Z";
    const issue = {
      id: "parser_source_refused",
      key: "kinozal",
      severity: "warn",
      link: "/trackers",
      params: { tracker: "kinozal", reason: "HTTP 429", untilUtc },
    };
    render(
      <MemoryRouter>
        <HealthCard issues={[issue]} />
      </MemoryRouter>,
    );
    expect(screen.getByText("kinozal вернул HTTP 429")).toBeInTheDocument();
    expect(screen.getByText(/Очередь сохранена/)).toHaveTextContent(formatDate(untilUtc));
    expect(screen.getByRole("link", { name: "Открыть" })).toHaveAttribute("href", "/trackers");
  });

  it("links a pending Kinozal login to the Cloudflare panel", () => {
    const issue = {
      id: "login_verification",
      key: "kinozal",
      severity: "warn",
      link: "/cloudflare",
      params: { tracker: "kinozal" },
    };
    render(
      <MemoryRouter>
        <HealthCard issues={[issue]} />
      </MemoryRouter>,
    );
    expect(screen.getByText("kinozal ожидает проверки Cloudflare")).toBeInTheDocument();
    expect(screen.getByRole("link", { name: "Открыть" })).toHaveAttribute("href", "/cloudflare");
  });

  it.each([
    [{ timeoutStreak: 3, okPercent: 0, requests: 3 }, /После 3 тайм-аутов подряд/],
    [{ okPercent: 25, requests: 8 }, /25% из 8 браузерных запросов/],
  ])("shows the browser pause reason and local retry time for %o", (cause, expected) => {
    const until = "2026-12-22T01:15:00Z";
    const params = { host: "slow.test", until, level: 2, ...cause };
    render(
      <MemoryRouter>
        <HealthCard issues={[{ id: "fs_backoff", key: params.host, params }]} />
      </MemoryRouter>,
    );
    const text = screen.getByText(expected);
    expect(text).toHaveTextContent(formatDate(until));
    expect(text).toHaveTextContent(/пауза №2/i);
    expect(text).toHaveTextContent("одну пробную попытку");
  });
});

function row(sync) {
  return (
    <dl>
      <SyncCheckRow sync={sync} />
    </dl>
  );
}

describe("SyncCheckRow", () => {
  it("uses the current start time and clears the previous failure style during a retry", () => {
    const check = {
      at: "2026-12-21T10:13:15Z",
      ok: false,
      error: "incomplete sync bucket response",
    };
    const { rerender } = render(row({ check }));
    expect(screen.getByText(/incomplete sync bucket response/)).toHaveClass("text-danger");

    const checkProgress = {
      startedAt: "2026-12-21T15:27:08Z",
      phase: "fetch",
      done: 10,
      total: 12,
      missing: 11,
      mismatched: 1,
      extra: 448,
    };
    rerender(row({ check, checkRunning: true, checkProgress }));

    expect(screen.queryByTitle(formatDate(check.at))).not.toBeInTheDocument();
    expect(screen.getByTitle(formatDate(checkProgress.startedAt))).toBeInTheDocument();
    const progress = screen.getByText(/докачка бакетов 10 \/ 12/);
    expect(progress).toHaveTextContent("нет 11, отличаются 1, лишних 448");
    expect(progress).not.toHaveClass("text-danger");
    expect(screen.getByRole("button", { name: "Сверить" })).toBeDisabled();
  });

  it("distinguishes retained local buckets from work left for the next run", () => {
    const check = {
      ok: true,
      missing: 11,
      mismatched: 1,
      extra: 448,
      fetchedBuckets: 12,
      deletedBuckets: 446,
      keptLocalBuckets: 2,
      remaining: 0,
    };
    const { rerender } = render(row({ check }));
    const result = screen.getByText(/Докачано бакетов: 12/);
    expect(result).toHaveTextContent("удалено лишних: 446");
    expect(result).toHaveTextContent("Оставлено локально 2");
    expect(result).toHaveTextContent("осталось на следующий раз: 0");

    rerender(row({ check: { ...check, keptLocalBuckets: undefined, remaining: 2 } }));
    expect(screen.queryByText(/Оставлено локально/)).not.toBeInTheDocument();
    expect(screen.getByText(/осталось на следующий раз: 2/)).toBeInTheDocument();
  });
});
