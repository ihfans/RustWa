import { useQuery, useQueryClient } from "@tanstack/react-query";
import { Link } from "@tanstack/react-router";
import type { TFunction } from "i18next";
import { type ReactNode, useState } from "react";
import { useTranslation } from "react-i18next";
import { ConfirmDialog } from "@/components/confirm-dialog";
import { DateTime } from "@/components/date-time";
import { ErrorDetails } from "@/components/error-details";
import { PageHeader } from "@/components/page-header";
import { PagedList } from "@/components/paged-list";
import { Alert } from "@/components/ui/alert";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Table, Td, Th } from "@/components/ui/table";
import { adminKeys, type FeatureFlag, fetchFlags, setKillSwitch } from "@/lib/admin-api";
import { isNotFound } from "@/lib/api";
import { providerLabel } from "@/lib/labels";
import { usePagedQuery } from "@/lib/paging";
import { useCan } from "@/lib/session";
import { AdminNotServedHere } from "./admin-not-served-here";
import { ReasonField } from "./reason-field";

const REASON_MAX = 500;

const useFlags = (scope: string) =>
  useQuery({
    queryKey: adminKeys.flags(scope),
    queryFn: async ({ signal }) => (await fetchFlags(scope, null, signal)).items,
  });

/** Kill switches of the providers: for everybody, and those of single tenants. */
export function AdminSwitchesPage() {
  const { t } = useTranslation();
  const global = useFlags("global");
  const tenants = usePagedQuery(adminKeys.flags("tenant"), (cursor, signal) =>
    fetchFlags("tenant", cursor, signal),
  );
  const header = (
    <PageHeader title={t("admin.nav.switches")} description={t("adminSwitches.description")} />
  );
  if (!global.data && isNotFound(global.error)) {
    return (
      <div className="flex flex-col gap-4">
        {header}
        <AdminNotServedHere />
      </div>
    );
  }
  return (
    <div className="flex flex-col gap-6">
      {header}
      <Section id="switches-global" title={t("adminSwitches.everybody")}>
        <Loaded query={global}>
          {(flags) => <SwitchTable label={t("adminSwitches.everybody")} flags={flags} />}
        </Loaded>
      </Section>
      <Section
        id="switches-tenants"
        title={t("adminSwitches.singleTenants")}
        description={t("adminSwitches.singleTenantsHint")}
      >
        <PagedList query={tenants} empty={t("adminSwitches.noTenants")}>
          {(flags) => (
            <SwitchTable label={t("adminSwitches.singleTenants")} flags={flags} withTenant />
          )}
        </PagedList>
      </Section>
    </div>
  );
}

/** The switches of one tenant, on its page. */
export function TenantSwitchPanel({ tenantId }: { tenantId: string }) {
  const { t } = useTranslation();
  const own = useFlags(tenantId);
  const global = useFlags("global");
  const offForAll = (global.data ?? []).filter((flag) => !flag.enabled);
  return (
    <Section
      id="switches-tenant"
      title={t("adminSwitches.ofTenant")}
      description={t("adminSwitches.ofTenantHint")}
    >
      {offForAll.length > 0 ? (
        <Alert>
          {t("adminSwitches.offForAll", {
            providers: offForAll.map((flag) => providerLabel(t, flag.provider)).join(", "),
          })}
        </Alert>
      ) : null}
      {global.error ? (
        <ErrorDetails error={global.error} title={t("adminSwitches.globalUnknown")} />
      ) : null}
      <Loaded query={own}>
        {(flags) => <SwitchTable label={t("adminSwitches.ofTenant")} flags={flags} />}
      </Loaded>
    </Section>
  );
}

function Section({
  id,
  title,
  description,
  children,
}: {
  id: string;
  title: string;
  description?: string;
  children: ReactNode;
}) {
  return (
    <section aria-labelledby={id} className="flex flex-col gap-3">
      <div>
        <h2 id={id} className="text-lg font-semibold">
          {title}
        </h2>
        {description ? <p className="text-sm text-muted-foreground">{description}</p> : null}
      </div>
      {children}
    </section>
  );
}

function Loaded({
  query,
  children,
}: {
  query: ReturnType<typeof useFlags>;
  children: (flags: FeatureFlag[]) => ReactNode;
}) {
  const { t } = useTranslation();
  if (query.isPending) {
    return (
      <p role="status" className="text-sm text-muted-foreground">
        {t("common.loading")}
      </p>
    );
  }
  return (
    <>
      {query.error ? (
        <>
          <ErrorDetails error={query.error} title={t("errors.loadFailed")} />
          <Button
            variant="outline"
            size="sm"
            className="self-start"
            onClick={() => void query.refetch()}
          >
            {t("common.retry")}
          </Button>
        </>
      ) : null}
      {query.data?.length === 0 ? (
        <p className="text-sm text-muted-foreground">{t("adminSwitches.noProviders")}</p>
      ) : null}
      {query.data && query.data.length > 0 ? children(query.data) : null}
    </>
  );
}

function SwitchTable({
  label,
  flags,
  withTenant = false,
}: {
  label: string;
  flags: FeatureFlag[];
  withTenant?: boolean;
}) {
  const { t } = useTranslation();
  const canSwitch = useCan()("platform.killswitch");
  const queryClient = useQueryClient();
  const [changing, setChanging] = useState<FeatureFlag | null>(null);
  const [saved, setSaved] = useState<FeatureFlag | null>(null);
  const refresh = () => queryClient.invalidateQueries({ queryKey: adminKeys.allFlags });
  return (
    <>
      {saved ? (
        <Alert tone="success">
          {t(saved.enabled ? "adminSwitches.savedOn" : "adminSwitches.savedOff", {
            provider: providerLabel(t, saved.provider),
          })}
        </Alert>
      ) : null}
      <Table label={label}>
        <thead>
          <tr>
            <Th>{t("adminSwitches.provider")}</Th>
            {withTenant ? <Th>{t("adminTenants.name")}</Th> : null}
            <Th>{t("common.status")}</Th>
            <Th>{t("adminSwitches.changed")}</Th>
            {canSwitch ? <Th>{t("common.actions")}</Th> : null}
          </tr>
        </thead>
        <tbody>
          {flags.map((flag) => (
            <tr key={`${flag.key} ${flag.tenant_id}`}>
              <Td className="font-medium">{providerLabel(t, flag.provider)}</Td>
              {withTenant && flag.tenant_id ? (
                <Td>
                  <Link
                    to="/admin/tenants/$tenantId"
                    params={{ tenantId: flag.tenant_id }}
                    className="underline underline-offset-2 focus-visible:outline-2 focus-visible:outline-ring"
                  >
                    <bdi>{flag.tenant_name ?? flag.tenant_id}</bdi>
                  </Link>
                </Td>
              ) : null}
              <Td>
                <Badge tone={flag.enabled ? "success" : "danger"}>
                  {t(flag.enabled ? "adminSwitches.on" : "adminSwitches.off")}
                </Badge>
              </Td>
              <Td className="text-xs">
                {flag.updated_at ? (
                  <>
                    <DateTime value={flag.updated_at} />
                    {flag.updated_by ? (
                      <span className="block font-mono text-muted-foreground">
                        {flag.updated_by}
                      </span>
                    ) : null}
                  </>
                ) : (
                  t("adminSwitches.never")
                )}
              </Td>
              {canSwitch ? (
                <Td>
                  <Button
                    variant="outline"
                    size="sm"
                    aria-label={dialogTitle(t, flag)}
                    onClick={() => {
                      setSaved(null);
                      setChanging(flag);
                    }}
                  >
                    {t(flag.enabled ? "adminSwitches.turnOff" : "adminSwitches.turnOn")}
                  </Button>
                </Td>
              ) : null}
            </tr>
          ))}
        </tbody>
      </Table>
      {changing ? (
        <SwitchDialog
          flag={changing}
          onSaved={async (flag) => {
            await refresh();
            setSaved(flag);
            setChanging(null);
          }}
          onClose={() => {
            setChanging(null);
            // It may have been refused because someone else was faster.
            void refresh();
          }}
        />
      ) : null}
    </>
  );
}

function dialogTitle(t: TFunction, flag: FeatureFlag): string {
  const provider = providerLabel(t, flag.provider);
  if (flag.tenant_id) {
    const tenant = flag.tenant_name ?? flag.tenant_id;
    return flag.enabled
      ? t("adminSwitches.turnOffTenant", { provider, tenant })
      : t("adminSwitches.turnOnTenant", { provider, tenant });
  }
  return flag.enabled
    ? t("adminSwitches.turnOffAll", { provider })
    : t("adminSwitches.turnOnAll", { provider });
}

function SwitchDialog({
  flag,
  onSaved,
  onClose,
}: {
  flag: FeatureFlag;
  onSaved: (flag: FeatureFlag) => void;
  onClose: () => void;
}) {
  const { t } = useTranslation();
  const [reason, setReason] = useState("");
  const [problem, setProblem] = useState<string>();
  const turnOff = flag.enabled;
  return (
    <ConfirmDialog
      title={dialogTitle(t, flag)}
      description={t(turnOff ? "adminSwitches.turnOffHint" : "adminSwitches.turnOnHint")}
      confirmLabel={t(turnOff ? "adminSwitches.turnOff" : "adminSwitches.turnOn")}
      destructive={turnOff}
      validate={() => {
        const length = [...reason.trim()].length;
        const found =
          length === 0
            ? t("adminTenants.reasonRequired")
            : length > REASON_MAX
              ? t("adminTenants.reasonTooLong")
              : undefined;
        setProblem(found);
        return !found;
      }}
      onConfirm={() =>
        setKillSwitch({
          provider: flag.provider,
          enabled: !flag.enabled,
          reason: reason.trim(),
          ...(flag.tenant_id
            ? { scope: "tenant", tenant_id: flag.tenant_id }
            : { scope: "global" }),
        })
      }
      onSuccess={onSaved}
      onClose={onClose}
    >
      <ReasonField value={reason} onChange={setReason} error={problem} autoFocus />
    </ConfirmDialog>
  );
}
