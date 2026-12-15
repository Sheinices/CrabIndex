// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (c) 2026 CrabIndex contributors

import { afterEach, describe, expect, it, vi } from "vitest";
import { render, screen, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { ConfirmProvider } from "../../components/Confirm.jsx";
import { setBaseForTests } from "../../lib/base.js";
import { ClientsPage } from "../Clients.jsx";

describe("ClientsPage", () => {
  afterEach(() => vi.unstubAllGlobals());

  it("keeps a failed save visible after reloading the in-memory revocation", async () => {
    setBaseForTests("/admin");
    const user = userEvent.setup();
    let disabled = false;
    vi.stubGlobal("fetch", async (url, init) => {
      if (url.endsWith("/keys/revoke?name=home")) {
        disabled = init.method === "POST";
        return Response.json({ ok: false, error: "disk error" }, { status: 503 });
      }
      if (url.endsWith("/keys")) {
        return Response.json({
          ok: true,
          keys: [{ name: "home", key: "abcd…wxyz", disabled, createdAt: "2026-01-01T00:00:00Z" }],
        });
      }
      return Response.json({ peers: [] });
    });

    render(
      <ConfirmProvider>
        <ClientsPage />
      </ConfirmProvider>,
    );
    await user.click(await screen.findByRole("button", { name: "Отозвать" }));
    const dialog = await screen.findByRole("dialog");
    await user.click(within(dialog).getByRole("button", { name: "Выполнить" }));

    expect(await screen.findByRole("button", { name: "Вернуть" })).toBeEnabled();
    expect(screen.getByRole("alert")).toHaveTextContent("Data/temp");
  });
});
