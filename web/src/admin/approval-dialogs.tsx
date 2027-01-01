import { useState } from "react";
import { useTranslation } from "react-i18next";
import { ConfirmDialog } from "@/components/confirm-dialog";
import { Field } from "@/components/ui/field";
import { Input } from "@/components/ui/input";
import { Select } from "@/components/ui/select";
import {
  ACCESS_MINUTES,
  type AccessGrant,
  type Approval,
  type ApprovalList,
  type Decision,
  decideApproval,
  requestAccess,
  revokeGrant,
} from "@/lib/admin-api";
import { ApprovalSubject, Person } from "./approval-table";
import { ReasonField } from "./reason-field";

/** Refreshes the lists after a failure too: somebody else may have been faster. */
async function settle(action: Promise<void>, onSettled: () => Promise<void>): Promise<void> {
  try {
    await action;
  } finally {
    await onSettled();
  }
}

function NoteField({ value, onChange }: { value: string; onChange: (value: string) => void }) {
  const { t } = useTranslation();
  return (
    <Field label={t("approvals.optionalNote")} hint={t("adminTenants.reasonHint")}>
      {(control) => (
        <Input
          {...control}
          data-autofocus
          autoComplete="off"
          maxLength={500}
          value={value}
          onChange={(e) => onChange(e.target.value)}
        />
      )}
    </Field>
  );
}

export function RequestAccessDialog({
  onSent,
  onSettled,
  onClose,
}: {
  onSent: () => void;
  onSettled: () => Promise<void>;
  onClose: () => void;
}) {
  const { t } = useTranslation();
  const [minutes, setMinutes] = useState<number>(60);
  const [reason, setReason] = useState("");
  const [missing, setMissing] = useState(false);
  return (
    <ConfirmDialog
      title={t("approvals.requestAccess")}
      description={t("approvals.requestDescription")}
      confirmLabel={t("approvals.send")}
      destructive={false}
      validate={() => {
        setMissing(!reason.trim());
        return Boolean(reason.trim());
      }}
      onConfirm={() => settle(requestAccess(minutes, reason.trim()), onSettled)}
      onSuccess={onSent}
      onClose={onClose}
    >
      <div className="flex flex-col gap-4">
        <Field label={t("approvals.duration")}>
          {(control) => (
            <Select
              {...control}
              value={minutes}
              onChange={(e) => setMinutes(Number(e.target.value))}
            >
              {ACCESS_MINUTES.map((value) => (
                <option key={value} value={value}>
                  {t("approvals.minutes", { value })}
                </option>
              ))}
            </Select>
          )}
        </Field>
        <ReasonField
          value={reason}
          onChange={setReason}
          error={missing ? t("adminTenants.reasonRequired") : undefined}
          autoFocus
        />
      </div>
    </ConfirmDialog>
  );
}

export function RevokeDialog({
  grant,
  own,
  onSettled,
  onClose,
}: {
  grant: AccessGrant;
  own: boolean;
  onSettled: () => Promise<void>;
  onClose: () => void;
}) {
  const { t } = useTranslation();
  const [note, setNote] = useState("");
  return (
    <ConfirmDialog
      title={
        own ? t("approvals.endOwnTitle") : t("approvals.revokeNamed", { name: grant.user.name })
      }
      description={t("approvals.revokeDescription")}
      confirmLabel={own ? t("approvals.endNow") : t("approvals.revoke")}
      onConfirm={() => settle(revokeGrant(grant.id, note.trim()), onSettled)}
      onClose={onClose}
    >
      <NoteField value={note} onChange={setNote} />
    </ConfirmDialog>
  );
}

const TEXTS = {
  approve: ["approveNamed", "approveDescription", "approve"],
  reject: ["rejectNamed", "rejectDescription", "reject"],
  cancel: ["withdrawNamed", "withdrawDescription", "withdraw"],
} as const;

export function DecisionDialog({
  list,
  approval,
  decision,
  onSettled,
  onClose,
}: {
  list: ApprovalList;
  approval: Approval;
  decision: Decision;
  onSettled: () => Promise<void>;
  onClose: () => void;
}) {
  const { t } = useTranslation();
  const [reason, setReason] = useState("");
  const [missing, setMissing] = useState(false);
  const [title, description, confirm] = TEXTS[decision];
  return (
    <ConfirmDialog
      title={t(`approvals.${title}`, { name: approval.requested_by.name })}
      description={t(`approvals.${description}`)}
      confirmLabel={t(`approvals.${confirm}`)}
      destructive={decision !== "approve"}
      validate={() => {
        const incomplete = decision === "reject" && !reason.trim();
        setMissing(incomplete);
        return !incomplete;
      }}
      onConfirm={() =>
        settle(decideApproval(list, approval.id, decision, reason.trim()), onSettled)
      }
      onClose={onClose}
    >
      <div className="flex flex-col gap-4 text-sm">
        <div className="rounded-md border p-3">
          <ApprovalSubject approval={approval} />
        </div>
        <div>
          <Person person={approval.requested_by} />
          <p className="mt-1 break-words">{approval.reason}</p>
        </div>
        {decision === "approve" ? <NoteField value={reason} onChange={setReason} /> : null}
        {decision === "reject" ? (
          <ReasonField
            value={reason}
            onChange={setReason}
            error={missing ? t("adminTenants.reasonRequired") : undefined}
            autoFocus
          />
        ) : null}
      </div>
    </ConfirmDialog>
  );
}
