import { useTranslation } from "react-i18next";
import { DateTime } from "@/components/date-time";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Table, Td, Th } from "@/components/ui/table";
import type { Approval, Decision, StaffMember } from "@/lib/admin-api";
import { approvalActionLabel, approvalStatusLabel } from "@/lib/labels";

export function Person({ person }: { person: StaffMember }) {
  return (
    <>
      <span className="font-medium">{person.name}</span>
      <span className="block text-xs text-muted-foreground">{person.email}</span>
    </>
  );
}

/** Everything that is going to be carried out, unfiltered: the approver must not miss a field. */
export function ApprovalSubject({ approval }: { approval: Approval }) {
  const { t } = useTranslation();
  return (
    <>
      <span className="font-medium">{approvalActionLabel(t, approval.action)}</span>
      <dl className="mt-1 grid grid-cols-[auto_1fr] gap-x-3 gap-y-0.5 text-xs">
        {Object.entries(approval.payload).map(([key, value]) => (
          <div key={key} className="contents">
            <dt className="font-mono text-muted-foreground">{key}</dt>
            <dd className="font-mono break-all">
              {typeof value === "string" ? value : JSON.stringify(value)}
            </dd>
          </div>
        ))}
      </dl>
    </>
  );
}

const tone = (status: string) =>
  status === "approved" ? "success" : status === "rejected" ? "danger" : "neutral";

export function ApprovalTable({
  label,
  approvals,
  onDecide,
}: {
  label: string;
  approvals: Approval[];
  onDecide: (approval: Approval, decision: Decision) => void;
}) {
  const { t } = useTranslation();
  return (
    <Table label={label}>
      <thead>
        <tr>
          <Th>{t("approvals.what")}</Th>
          <Th>{t("approvals.who")}</Th>
          <Th>{t("approvals.why")}</Th>
          <Th>{t("common.status")}</Th>
          <Th>{t("common.created")}</Th>
          <Th>{t("approvals.expires")}</Th>
          <Th>{t("common.actions")}</Th>
        </tr>
      </thead>
      <tbody>
        {approvals.map((approval) => {
          const name = approval.requested_by.name;
          return (
            <tr key={approval.id}>
              <Td>
                <ApprovalSubject approval={approval} />
              </Td>
              <Td>
                <Person person={approval.requested_by} />
              </Td>
              <Td className="max-w-80 break-words">{approval.reason}</Td>
              <Td>
                <Badge tone={tone(approval.status)}>
                  {approvalStatusLabel(t, approval.status)}
                </Badge>
                {approval.decided_by ? (
                  <span className="mt-1 block text-xs text-muted-foreground">
                    {t("approvals.decidedBy", { name: approval.decided_by.name })}
                  </span>
                ) : null}
                {approval.decision_reason ? (
                  <span className="block max-w-80 text-xs break-words">
                    {approval.decision_reason}
                  </span>
                ) : null}
              </Td>
              <Td>
                <DateTime value={approval.created_at} />
              </Td>
              <Td>
                <DateTime value={approval.expires_at} />
              </Td>
              <Td>
                {approval.can_decide ? (
                  <div className="flex gap-2">
                    <Button
                      size="sm"
                      aria-label={t("approvals.approveNamed", { name })}
                      onClick={() => onDecide(approval, "approve")}
                    >
                      {t("approvals.approve")}
                    </Button>
                    <Button
                      variant="outline"
                      size="sm"
                      aria-label={t("approvals.rejectNamed", { name })}
                      onClick={() => onDecide(approval, "reject")}
                    >
                      {t("approvals.reject")}
                    </Button>
                  </div>
                ) : null}
                {approval.can_cancel ? (
                  <div className="flex flex-col items-start gap-1">
                    <span className="text-xs text-muted-foreground">
                      {t("approvals.waitingForOther")}
                    </span>
                    <Button
                      variant="outline"
                      size="sm"
                      aria-label={t("approvals.withdrawNamed")}
                      onClick={() => onDecide(approval, "cancel")}
                    >
                      {t("approvals.withdraw")}
                    </Button>
                  </div>
                ) : null}
              </Td>
            </tr>
          );
        })}
      </tbody>
    </Table>
  );
}
