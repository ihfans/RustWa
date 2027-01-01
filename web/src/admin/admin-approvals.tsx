import { useQueryClient } from "@tanstack/react-query";
import { useEffect, useId, useRef, useState } from "react";
import { useTranslation } from "react-i18next";
import { DateTime } from "@/components/date-time";
import { PageHeader } from "@/components/page-header";
import { PagedList } from "@/components/paged-list";
import { Alert } from "@/components/ui/alert";
import { Button } from "@/components/ui/button";
import { Label } from "@/components/ui/label";
import { Select } from "@/components/ui/select";
import { Table, Td, Th } from "@/components/ui/table";
import {
  type AccessGrant,
  APPROVAL_STATUSES,
  type Approval,
  type ApprovalList,
  adminKeys,
  type Decision,
  fetchActiveGrants,
  fetchApprovals,
} from "@/lib/admin-api";
import { approvalStatusLabel } from "@/lib/labels";
import { usePagedQuery } from "@/lib/paging";
import { authKeys, useCan, useMe } from "@/lib/session";
import { AdminNotServedHere } from "./admin-not-served-here";
import { DecisionDialog, RequestAccessDialog, RevokeDialog } from "./approval-dialogs";
import { ApprovalTable, Person } from "./approval-table";

const REFRESH_MS = 30_000;
const PERMANENT_ROLES = ["platform_owner", "platform_admin"];

type OpenDialog =
  | { kind: "request" }
  | { kind: "revoke"; grant: AccessGrant; own: boolean }
  | { kind: "decide"; list: ApprovalList; approval: Approval; decision: Decision };

export function AdminApprovalsPage() {
  const { t } = useTranslation();
  const filterId = useId();
  const me = useMe();
  const canManage = useCan()("platform.access.manage");
  const queryClient = useQueryClient();
  const [status, setStatus] = useState("pending");
  const [dialog, setDialog] = useState<OpenDialog | null>(null);
  const [sent, setSent] = useState(false);

  const grants = usePagedQuery(
    adminKeys.activeGrants,
    (cursor, signal) => fetchActiveGrants(cursor, signal),
    () => REFRESH_MS,
  );
  const active = grants.data?.pages.flatMap((page) => page.items) ?? [];
  const own = active.find((grant) => grant.user.id === me?.user.id);

  // The menu and every other page follow the permissions, so read them again when own rights
  // start or end.
  const ownId = own?.id;
  const lastOwnId = useRef<string | undefined>(undefined);
  useEffect(() => {
    if (ownId === lastOwnId.current) return;
    lastOwnId.current = ownId;
    void queryClient.invalidateQueries({ queryKey: authKeys.me });
  }, [ownId, queryClient]);

  const refresh = () => queryClient.invalidateQueries({ queryKey: adminKeys.approvals });
  const canRequest =
    !own && !me?.platform_roles.some((role) => PERMANENT_ROLES.includes(role)) && grants.isSuccess;

  return (
    <div className="flex flex-col gap-6">
      <PageHeader
        title={t("admin.nav.approvals")}
        description={t("approvals.description")}
        action={
          canRequest ? (
            <Button
              size="sm"
              onClick={() => {
                setSent(false);
                setDialog({ kind: "request" });
              }}
            >
              {t("approvals.requestAccess")}
            </Button>
          ) : null
        }
      />
      {sent ? (
        <Alert>
          <span role="status">{t("approvals.requested")}</span>
        </Alert>
      ) : null}
      {own ? (
        <Alert>
          <div className="flex flex-wrap items-center justify-between gap-3">
            <div>
              <p className="font-semibold">{t("approvals.ownGrant")}</p>
              <p>
                {t("approvals.endsAt")} <DateTime value={own.expires_at} />
              </p>
            </div>
            <Button
              variant="outline"
              size="sm"
              onClick={() => setDialog({ kind: "revoke", grant: own, own: true })}
            >
              {t("approvals.endNow")}
            </Button>
          </div>
        </Alert>
      ) : null}

      <div className="flex items-center gap-2">
        <Label htmlFor={filterId}>{t("approvals.statusFilter")}</Label>
        <Select
          id={filterId}
          className="w-auto"
          value={status}
          onChange={(e) => setStatus(e.target.value)}
        >
          <option value="">{t("approvals.allStatuses")}</option>
          {APPROVAL_STATUSES.map((value) => (
            <option key={value} value={value}>
              {approvalStatusLabel(t, value)}
            </option>
          ))}
        </Select>
      </div>

      <Requests
        list="approvals"
        status={status}
        title={t("approvals.actionsTitle")}
        empty={t("approvals.noActions")}
        onDecide={setDialog}
      />
      <Requests
        list="access-requests"
        status={status}
        title={t("approvals.accessRequests")}
        description={t("approvals.accessDescription")}
        empty={t("approvals.noAccessRequests")}
        onDecide={setDialog}
      />

      {canManage ? (
        <section className="flex flex-col gap-3">
          <h2 className="text-lg font-semibold">{t("approvals.activeTitle")}</h2>
          <PagedList
            query={grants}
            empty={t("approvals.noGrants")}
            notFound={<AdminNotServedHere />}
          >
            {(items) => (
              <Table label={t("approvals.activeTitle")}>
                <thead>
                  <tr>
                    <Th>{t("users.name")}</Th>
                    <Th>{t("approvals.why")}</Th>
                    <Th>{t("approvals.grantedBy")}</Th>
                    <Th>{t("approvals.ends")}</Th>
                    <Th>{t("common.actions")}</Th>
                  </tr>
                </thead>
                <tbody>
                  {items.map((grant) => (
                    <tr key={grant.id}>
                      <Td>
                        <Person person={grant.user} />
                      </Td>
                      <Td className="max-w-80 break-words">{grant.reason}</Td>
                      <Td>{grant.granted_by?.name}</Td>
                      <Td>
                        <DateTime value={grant.expires_at} />
                      </Td>
                      <Td>
                        <Button
                          variant="outline"
                          size="sm"
                          aria-label={t("approvals.revokeNamed", { name: grant.user.name })}
                          onClick={() => setDialog({ kind: "revoke", grant, own: false })}
                        >
                          {t("approvals.revoke")}
                        </Button>
                      </Td>
                    </tr>
                  ))}
                </tbody>
              </Table>
            )}
          </PagedList>
        </section>
      ) : null}

      {dialog?.kind === "request" ? (
        <RequestAccessDialog
          onSent={() => {
            setSent(true);
            setDialog(null);
          }}
          onSettled={refresh}
          onClose={() => setDialog(null)}
        />
      ) : null}
      {dialog?.kind === "revoke" ? (
        <RevokeDialog {...dialog} onSettled={refresh} onClose={() => setDialog(null)} />
      ) : null}
      {dialog?.kind === "decide" ? (
        <DecisionDialog {...dialog} onSettled={refresh} onClose={() => setDialog(null)} />
      ) : null}
    </div>
  );
}

function Requests({
  list,
  status,
  title,
  description,
  empty,
  onDecide,
}: {
  list: ApprovalList;
  status: string;
  title: string;
  description?: string;
  empty: string;
  onDecide: (dialog: OpenDialog) => void;
}) {
  const query = usePagedQuery(
    adminKeys.approvalList(list, status),
    (cursor, signal) => fetchApprovals(list, status, cursor, signal),
    () => REFRESH_MS,
  );
  return (
    <section className="flex flex-col gap-3">
      <div>
        <h2 className="text-lg font-semibold">{title}</h2>
        {description ? <p className="text-sm text-muted-foreground">{description}</p> : null}
      </div>
      <PagedList query={query} empty={empty} notFound={<AdminNotServedHere />}>
        {(approvals) => (
          <ApprovalTable
            label={title}
            approvals={approvals}
            onDecide={(approval, decision) =>
              onDecide({ kind: "decide", list, approval, decision })
            }
          />
        )}
      </PagedList>
    </section>
  );
}
