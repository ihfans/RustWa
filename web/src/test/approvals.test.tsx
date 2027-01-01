import { screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { describe, expect, it } from "vitest";
import i18n from "@/i18n";
import { mockFetch } from "./fetch";
import { renderAt } from "./render";
import { fail, makeMe, ok } from "./session";

const created = "2027-01-01T00:00:00Z";
const person = (name: string) => ({
  id: `usr_${name}`,
  name,
  email: `${name.toLowerCase()}@example.com`,
});
const approval = (overrides = {}) => ({
  id: "apr_1",
  action: "tenant.rename",
  payload: { name: "New", limits: { users: 5 } },
  reason: "typo in the name",
  status: "pending",
  requested_by: person("Ann"),
  decided_by: null,
  decision_reason: null,
  decided_at: null,
  created_at: created,
  expires_at: "2027-01-02T00:00:00Z",
  can_decide: true,
  can_cancel: false,
  ...overrides,
});
const elevation = (overrides = {}) =>
  approval({
    id: "arq_1",
    action: "platform.access.elevate",
    payload: { role: "platform_admin", duration_minutes: 60 },
    reason: "incident 7",
    ...overrides,
  });
const grant = (holder = "1") => ({
  id: "agr_1",
  user: { ...person("Sam"), id: `usr_${holder}` },
  role: "platform_admin",
  reason: "incident 7",
  granted_by: person("Olga"),
  starts_at: created,
  expires_at: "2027-01-01T01:00:00Z",
});

const owner = () =>
  makeMe({
    platform_roles: ["platform_owner"],
    permissions: ["platform.approval.request", "platform.access.manage"],
  });
const support = () =>
  makeMe({ platform_roles: ["platform_support"], permissions: ["platform.approval.request"] });

const ACTIONS = "/admin/v1/approvals";
const REQUESTS = "/admin/v1/access-requests";
const GRANTS = "/admin/v1/access-grants";

type Lists = { actions?: object[]; requests?: object[]; grants?: object[] };
async function open(
  lists: Lists,
  me = owner(),
  routes: Record<string, (url: string, init?: RequestInit) => Response> = {},
) {
  const fetchMock = mockFetch({
    [`GET ${ACTIONS}?status=pending`]: () => ok(lists.actions ?? []),
    [`GET ${REQUESTS}?status=pending`]: () => ok(lists.requests ?? []),
    [`GET ${GRANTS}?status=active`]: () => ok(lists.grants ?? []),
    "GET /v1/auth/me": () => ok(me),
    ...routes,
  });
  const view = await renderAt("/admin/approvals", { me });
  await screen.findByRole("heading", { name: "Approvals" });
  const sent = () =>
    fetchMock.mock.calls
      .filter(([, init]) => init?.method === "POST")
      .map(([url, init]) => [String(url), init?.body ? JSON.parse(String(init.body)) : null]);
  return { ...view, fetchMock, sent, user: userEvent.setup() };
}

describe("approvals", () => {
  it("shows the whole payload and approves with an optional note", async () => {
    const lists: Lists = { actions: [approval()] };
    const { user, sent } = await open(lists, owner(), {
      [`POST ${ACTIONS}/apr_1/approve`]: () => {
        lists.actions = [];
        return ok(approval({ status: "approved" }));
      },
    });
    const table = within(await screen.findByRole("table", { name: "Actions" }));
    expect(table.getByText("tenant.rename")).toBeInTheDocument();
    expect(table.getByText("ann@example.com")).toBeInTheDocument();
    expect(table.getByText('{"users":5}')).toBeInTheDocument();

    await user.click(table.getByRole("button", { name: "Approve the request of Ann" }));
    const dialog = within(screen.getByRole("dialog"));
    for (const text of ["tenant.rename", "New", '{"users":5}', "typo in the name"]) {
      expect(dialog.getByText(text)).toBeInTheDocument();
    }
    await user.click(dialog.getByRole("button", { name: "Approve" }));
    expect(await screen.findByText("No actions here.")).toBeInTheDocument();
    expect(screen.queryByRole("dialog")).not.toBeInTheDocument();
    expect(sent()).toEqual([[`${ACTIONS}/apr_1/approve`, {}]]);
  });

  it("needs a reason to reject", async () => {
    const { user, sent } = await open({ requests: [elevation()] }, owner(), {
      [`POST ${REQUESTS}/arq_1/reject`]: () => ok(elevation({ status: "rejected" })),
    });
    const table = within(await screen.findByRole("table", { name: "Requests for admin rights" }));
    expect(table.getByText("Temporary admin rights")).toBeInTheDocument();
    expect(table.getByText("60")).toBeInTheDocument();
    await user.click(table.getByRole("button", { name: "Reject the request of Ann" }));
    const dialog = within(screen.getByRole("dialog"));
    await user.click(dialog.getByRole("button", { name: "Reject" }));
    expect(dialog.getByText("Reason is required.")).toBeInTheDocument();
    expect(sent()).toEqual([]);
    await user.type(dialog.getByLabelText("Reason"), " not now ");
    await user.click(dialog.getByRole("button", { name: "Reject" }));
    await waitFor(() => expect(screen.queryByRole("dialog")).not.toBeInTheDocument());
    expect(sent()).toEqual([[`${REQUESTS}/arq_1/reject`, { reason: "not now" }]]);
  });

  it("explains a request that somebody else decided first, and reloads", async () => {
    const lists: Lists = { actions: [approval()] };
    const { user } = await open(lists, owner(), {
      [`POST ${ACTIONS}/apr_1/approve`]: () => {
        lists.actions = [];
        return fail(409, "APPROVAL_CLOSED", { status: "approved" });
      },
    });
    await user.click(await screen.findByRole("button", { name: "Approve the request of Ann" }));
    const dialog = within(screen.getByRole("dialog"));
    await user.click(dialog.getByRole("button", { name: "Approve" }));
    expect(await dialog.findByRole("alert")).toHaveTextContent("APPROVAL_CLOSED");
    expect(screen.getByText("No actions here.")).toBeInTheDocument();
  });

  it("offers an own request only to withdraw", async () => {
    const own = approval({ can_decide: false, can_cancel: true });
    const { user, sent } = await open({ actions: [own] }, owner(), {
      [`POST ${ACTIONS}/apr_1/cancel`]: () => ok({ ...own, status: "cancelled" }),
    });
    expect(await screen.findByText("Waiting for someone else")).toBeInTheDocument();
    expect(screen.queryByRole("button", { name: /^Approve/ })).not.toBeInTheDocument();
    await user.click(screen.getByRole("button", { name: "Withdraw your request" }));
    await user.click(within(screen.getByRole("dialog")).getByRole("button", { name: "Withdraw" }));
    await waitFor(() => expect(sent()).toEqual([[`${ACTIONS}/apr_1/cancel`, null]]));
  });

  it("filters both lists by status", async () => {
    const rejected = approval({
      status: "rejected",
      can_decide: false,
      decided_by: person("Olga"),
      decision_reason: "no",
    });
    const { user } = await open({}, owner(), {
      [`GET ${ACTIONS}?status=rejected`]: () => ok([rejected]),
      [`GET ${REQUESTS}?status=rejected`]: () => ok([]),
    });
    await user.selectOptions(screen.getByLabelText("Requests"), "Rejected");
    expect(await screen.findByText("Decided by Olga")).toBeInTheDocument();
    expect(screen.getByText("no")).toBeInTheDocument();
  });
});

describe("temporary admin rights", () => {
  it("can be requested with a duration and a reason", async () => {
    const answers = [
      () => fail(409, "CONFLICT", { reason: "already_requested" }),
      () => ok(elevation(), {}, 201),
    ];
    const { user, sent } = await open({}, support(), {
      [`POST ${REQUESTS}`]: () => (answers.shift() as () => Response)(),
    });
    await user.click(await screen.findByRole("button", { name: "Request admin rights" }));
    const dialog = within(screen.getByRole("dialog"));
    await user.selectOptions(dialog.getByLabelText("How long"), "240 minutes");
    await user.type(dialog.getByLabelText("Reason"), "incident 7");
    await user.click(dialog.getByRole("button", { name: "Send request" }));
    expect(await dialog.findByText("You already have an open request.")).toBeInTheDocument();
    await user.click(dialog.getByRole("button", { name: "Send request" }));
    expect(await screen.findByText("Your request was sent.")).toBeInTheDocument();
    const body = { duration_minutes: 240, reason: "incident 7" };
    expect(sent()).toEqual([
      [REQUESTS, body],
      [REQUESTS, body],
    ]);
  });

  it("are not offered to people who have them for good", async () => {
    await open({});
    await screen.findByText("Nobody has temporary rights right now.");
    expect(screen.queryByRole("button", { name: "Request admin rights" })).not.toBeInTheDocument();
  });

  it("show when they end, can be given up, and update the permissions", async () => {
    const lists: Lists = { grants: [grant()] };
    const { user, sent, fetchMock } = await open(lists, support(), {
      [`POST ${GRANTS}/agr_1/revoke`]: () => {
        lists.grants = [];
        return ok(grant());
      },
    });
    expect(await screen.findByText(/You have temporary platform admin/)).toBeInTheDocument();
    expect(document.querySelector('time[datetime="2027-01-01T01:00:00Z"]')).not.toBeNull();
    expect(screen.queryByRole("button", { name: "Request admin rights" })).not.toBeInTheDocument();
    expect(screen.queryByRole("heading", { name: "Active now" })).not.toBeInTheDocument();
    const reads = () => fetchMock.mock.calls.filter(([url]) => url === "/v1/auth/me").length;
    await waitFor(() => expect(reads()).toBe(1));

    await user.click(screen.getByRole("button", { name: "End now" }));
    await user.click(within(screen.getByRole("dialog")).getByRole("button", { name: "End now" }));
    expect(await screen.findByRole("button", { name: "Request admin rights" })).toBeVisible();
    expect(sent()).toEqual([[`${GRANTS}/agr_1/revoke`, {}]]);
    await waitFor(() => expect(reads()).toBe(2));
  });

  it("of others can be revoked by an owner", async () => {
    const { user, sent } = await open({ grants: [grant("sam")] }, owner(), {
      [`POST ${GRANTS}/agr_1/revoke`]: () => ok(grant("sam")),
    });
    await user.click(await screen.findByRole("button", { name: "Revoke the rights of Sam" }));
    const dialog = within(screen.getByRole("dialog"));
    await user.type(dialog.getByLabelText("Note (optional)"), "over");
    await user.click(dialog.getByRole("button", { name: "Revoke" }));
    await waitFor(() => expect(sent()).toEqual([[`${GRANTS}/agr_1/revoke`, { reason: "over" }]]));
  });

  it("are explained in Indonesian, with the badge and a menu entry", async () => {
    await i18n.changeLanguage("id");
    try {
      mockFetch({
        [`GET ${ACTIONS}?status=pending`]: () => ok([]),
        [`GET ${REQUESTS}?status=pending`]: () => ok([elevation()]),
        [`GET ${GRANTS}?status=active`]: () => ok([]),
      });
      await renderAt("/admin/approvals", { me: owner() });
      expect(await screen.findByRole("heading", { name: "Persetujuan" })).toBeInTheDocument();
      expect(await screen.findByText("Hak admin sementara")).toBeInTheDocument();
      expect(screen.getByRole("link", { name: "Persetujuan" })).toBeInTheDocument();
      expect(screen.getByTestId("powered-by")).toHaveTextContent("by:sumberdev");
    } finally {
      await i18n.changeLanguage("en");
    }
  });
});
