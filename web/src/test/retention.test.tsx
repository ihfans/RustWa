import { screen } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { describe, expect, it } from "vitest";
import { mockFetch } from "./fetch";
import { renderAt } from "./render";
import { fail, makeMe, noFactors, ok, setCsrfCookie } from "./session";

describe("retention periods", () => {
  it("warns before data is lost, checks the periods, and saves", async () => {
    setCsrfCookie("c");
    const sent: unknown[] = [];
    const me = makeMe({ permissions: ["security.manage"] });
    mockFetch({
      "GET /v1/auth/me": () => ok(me),
      "GET /v1/auth/sessions": () => ok([]),
      "GET /v1/auth/mfa": () => ok(noFactors),
      "GET /v1/security/settings": () => fail(503, "SERVICE_UNAVAILABLE"),
      "GET /v1/retention/settings": () =>
        ok({ contents_days: 90, metadata_days: 730, deletion_starts_at: null }),
      "PATCH /v1/retention/settings": (_url, init) => {
        sent.push(JSON.parse(String(init?.body)));
        return ok({ contents_days: 30, metadata_days: 730, deletion_starts_at: null });
      },
    });
    const user = userEvent.setup();
    await renderAt("/settings", { me });
    const contents = await screen.findByLabelText("Contents and files (days)");
    const save = screen.getByRole("button", { name: "Save periods" });
    expect(screen.queryByText(/removed for good/)).not.toBeInTheDocument();

    await user.clear(contents);
    await user.type(contents, "731");
    await user.click(save);
    expect(await screen.findByText(/cannot be kept longer/)).toBeInTheDocument();
    await user.clear(contents);
    await user.click(save);
    expect(await screen.findByText(/whole number from 1 to 3650/)).toBeInTheDocument();
    expect(sent).toHaveLength(0);

    await user.type(contents, "30");
    expect(await screen.findByText(/removed for good/)).toBeInTheDocument();
    await user.click(save);
    expect(await screen.findByText("Retention periods saved.")).toBeInTheDocument();
    expect(sent).toEqual([{ contents_days: 30, metadata_days: 730 }]);
    expect(screen.queryByText(/removed for good/)).not.toBeInTheDocument();
    expect(screen.queryByText(/Nothing is deleted before/)).not.toBeInTheDocument();
  });

  it("says when deleting starts after an upgrade", async () => {
    setCsrfCookie("c");
    const me = makeMe({ permissions: ["security.manage"] });
    const starts = "2027-01-31T10:00:00Z";
    mockFetch({
      "GET /v1/auth/me": () => ok(me),
      "GET /v1/auth/sessions": () => ok([]),
      "GET /v1/auth/mfa": () => ok(noFactors),
      "GET /v1/security/settings": () => fail(503, "SERVICE_UNAVAILABLE"),
      "GET /v1/retention/settings": () =>
        ok({ contents_days: 90, metadata_days: 730, deletion_starts_at: starts }),
    });
    const user = userEvent.setup();
    await renderAt("/settings", { me });
    expect(await screen.findByText(/Nothing is deleted before .*2027/)).toBeInTheDocument();
    const contents = await screen.findByLabelText("Contents and files (days)");
    await user.clear(contents);
    await user.type(contents, "30");
    expect(await screen.findByText(/^From .*2027.*removed for good/)).toBeInTheDocument();
    expect(screen.queryByText(/within about an hour/)).not.toBeInTheDocument();
  });
});
