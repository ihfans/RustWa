import { screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { describe, expect, it } from "vitest";
import { mockFetch } from "./fetch";
import { renderAt } from "./render";
import { fail, makeMe, ok } from "./session";

const created = "2026-12-01T00:00:00Z";
const TENANT = "ten_01JFZ8Y3W1N4V9Q2K7T5M6R0AB";
const FLAGS = "/admin/v1/feature-flags";
const staff = (...extra: string[]) =>
  makeMe({
    platform_roles: ["platform_admin"],
    permissions: ["platform.tenant.read", ...extra],
  });
const operator = () => staff("platform.killswitch");

const flag = (overrides = {}) => ({
  key: "provider.sandbox",
  provider: "sandbox",
  scope: "global",
  tenant_id: null,
  tenant_name: null,
  enabled: true,
  updated_by: null,
  updated_at: null,
  ...overrides,
});
const ofTenant = (overrides = {}) =>
  flag({ scope: "tenant", tenant_id: TENANT, tenant_name: "Initech", ...overrides });
const off = { enabled: false, updated_by: "usr_9", updated_at: created };

const sent = (fetchMock: ReturnType<typeof mockFetch>) =>
  fetchMock.mock.calls
    .filter(([url]) => String(url) === "/admin/v1/kill-switch")
    .map(([, init]) => JSON.parse(String(init?.body)));

describe("provider switches", () => {
  it("turns a provider off for everybody, with a reason", async () => {
    let current = flag();
    const fetchMock = mockFetch({
      [`GET ${FLAGS}?scope=global`]: () => ok([current]),
      [`GET ${FLAGS}?scope=tenant`]: () => ok([]),
      "POST /admin/v1/kill-switch": () => {
        current = flag(off);
        return ok(current);
      },
    });
    await renderAt("/admin/switches", { me: operator() });
    const user = userEvent.setup();
    const table = await screen.findByRole("table", { name: "For everybody" });
    expect(within(table).getByText("Never changed")).toBeInTheDocument();
    expect(await screen.findByText(/No switch was changed for a single tenant/)).toBeVisible();

    await user.click(screen.getByRole("button", { name: "Turn off Sandbox for everybody" }));
    const dialog = within(screen.getByRole("dialog"));
    await user.click(dialog.getByRole("button", { name: "Turn off" }));
    expect(dialog.getByText("Reason is required.")).toBeInTheDocument();
    const reason = dialog.getByLabelText("Reason");
    await user.click(reason);
    await user.paste("x".repeat(501));
    await user.click(dialog.getByRole("button", { name: "Turn off" }));
    expect(dialog.getByText("Use at most 500 characters.")).toBeInTheDocument();
    expect(sent(fetchMock)).toEqual([]);

    await user.clear(reason);
    await user.type(reason, " spam wave ");
    await user.click(dialog.getByRole("button", { name: "Turn off" }));
    expect(await screen.findByText("Sandbox was turned off.")).toBeInTheDocument();
    expect(screen.queryByRole("dialog")).not.toBeInTheDocument();
    expect(sent(fetchMock)).toEqual([
      { provider: "sandbox", scope: "global", enabled: false, reason: "spam wave" },
    ]);
    // What is shown was loaded again.
    expect(
      await screen.findByRole("button", { name: "Turn on Sandbox for everybody" }),
    ).toBeInTheDocument();
    expect(screen.getByText("usr_9")).toBeInTheDocument();
  });

  it("lists single tenants and says when someone else was faster", async () => {
    const fetchMock = mockFetch({
      [`GET ${FLAGS}?scope=global`]: () => ok([flag()]),
      [`GET ${FLAGS}?scope=tenant`]: () => ok([ofTenant(off)]),
      "POST /admin/v1/kill-switch": () => fail(409, "CONFLICT", { reason: "already_on" }),
    });
    await renderAt("/admin/switches", { me: operator() });
    const user = userEvent.setup();
    const table = await screen.findByRole("table", { name: "Single tenants" });
    expect(within(table).getByRole("link", { name: "Initech" })).toHaveAttribute(
      "href",
      `/admin/tenants/${TENANT}`,
    );
    await user.click(within(table).getByRole("button", { name: "Turn on Sandbox for Initech" }));
    const dialog = within(screen.getByRole("dialog"));
    await user.type(dialog.getByLabelText("Reason"), "resolved");
    await user.click(dialog.getByRole("button", { name: "Turn on" }));
    expect(await dialog.findByText(/server says CONFLICT/)).toBeInTheDocument();
    expect(sent(fetchMock)).toEqual([
      {
        provider: "sandbox",
        scope: "tenant",
        tenant_id: TENANT,
        enabled: true,
        reason: "resolved",
      },
    ]);
  });

  it("only shows the switches without the permission to change them", async () => {
    mockFetch({
      [`GET ${FLAGS}?scope=global`]: () => ok([flag()]),
      [`GET ${FLAGS}?scope=tenant`]: () => ok([ofTenant(off)]),
    });
    await renderAt("/admin/switches", { me: staff() });
    await screen.findByRole("table", { name: "Single tenants" });
    expect(screen.queryByRole("button", { name: /Turn o/ })).not.toBeInTheDocument();
  });

  it("explains an address without the admin console", async () => {
    mockFetch({
      [`GET ${FLAGS}?scope=global`]: () => fail(404, "NOT_FOUND"),
      [`GET ${FLAGS}?scope=tenant`]: () => fail(404, "NOT_FOUND"),
    });
    await renderAt("/admin/switches", { me: operator() });
    expect(
      await screen.findByText("The admin console is not available at this address"),
    ).toBeInTheDocument();
  });

  it("shows both scopes on the page of a tenant", async () => {
    const tenant = {
      id: TENANT,
      name: "Initech",
      slug: "initech",
      status: "active",
      country: null,
      default_timezone: "UTC",
      default_locale: "en",
      created_at: created,
      member_count: 1,
    };
    const fetchMock = mockFetch({
      [`GET /admin/v1/tenants/${TENANT}`]: () => ok(tenant),
      [`GET /admin/v1/tenants/${TENANT}/quotas`]: () =>
        ok({ plan: { code: "s", name: "S" }, quotas: [] }),
      [`GET ${FLAGS}?scope=global`]: () => ok([flag(off)]),
      [`GET ${FLAGS}?scope=${TENANT}`]: () => ok([ofTenant()]),
      "POST /admin/v1/kill-switch": () => ok(ofTenant(off)),
    });
    await renderAt(`/admin/tenants/${TENANT}`, { me: operator() });
    const user = userEvent.setup();
    expect(
      await screen.findByText("Turned off for everybody, whatever is set here: Sandbox."),
    ).toBeInTheDocument();
    await user.click(await screen.findByRole("button", { name: "Turn off Sandbox for Initech" }));
    const dialog = within(screen.getByRole("dialog"));
    await user.type(dialog.getByLabelText("Reason"), "x");
    await user.click(dialog.getByRole("button", { name: "Turn off" }));
    await waitFor(() =>
      expect(sent(fetchMock)[0]).toMatchObject({ scope: "tenant", tenant_id: TENANT }),
    );
  });
});
