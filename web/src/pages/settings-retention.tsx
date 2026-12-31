import { useQuery, useQueryClient } from "@tanstack/react-query";
import { type FormEvent, useState } from "react";
import { useTranslation } from "react-i18next";
import { ErrorDetails } from "@/components/error-details";
import { Alert } from "@/components/ui/alert";
import { Button } from "@/components/ui/button";
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from "@/components/ui/card";
import { Field } from "@/components/ui/field";
import { Input } from "@/components/ui/input";
import { useCan, useMe } from "@/lib/session";
import {
  fetchRetentionSettings,
  type RetentionSettings,
  tenantKeys,
  updateRetentionSettings,
} from "@/lib/tenant-api";
import { useAction } from "@/lib/use-action";
import { useFormatDate } from "@/lib/use-format-date";
import { parseLimit } from "./settings-security";

const MIN_DAYS = 1;
const MAX_DAYS = 3650;

/** How long the active workspace keeps messages, for those who may change it. */
export function RetentionCard() {
  const { t } = useTranslation();
  const me = useMe();
  const can = useCan();
  const tenant = me?.tenant;
  const blocked = Boolean(tenant?.require_2fa && !me?.session.mfa_method);
  const enabled = can("security.manage") && tenant?.status === "active" && !blocked;
  const query = useQuery({
    queryKey: tenantKeys.retention(tenant?.id ?? ""),
    queryFn: ({ signal }) => fetchRetentionSettings(signal),
    enabled,
    // The form keeps what is being typed.
    refetchOnWindowFocus: false,
  });
  if (!enabled || !tenant) return null;
  return (
    <Card>
      <CardHeader>
        <CardTitle>{t("retention.title")}</CardTitle>
        <CardDescription>{t("retention.description")}</CardDescription>
      </CardHeader>
      <CardContent>
        {query.error ? <ErrorDetails error={query.error} title={t("errors.loadFailed")} /> : null}
        {query.isPending ? <p role="status">{t("common.loading")}</p> : null}
        {query.data ? (
          <RetentionForm key={tenant.id} tenantId={tenant.id} settings={query.data} />
        ) : null}
      </CardContent>
    </Card>
  );
}

function RetentionForm({ tenantId, settings }: { tenantId: string; settings: RetentionSettings }) {
  const { t } = useTranslation();
  const queryClient = useQueryClient();
  const action = useAction(updateRetentionSettings);
  const formatDate = useFormatDate();
  const starts = settings.deletion_starts_at ? formatDate(settings.deletion_starts_at) : null;
  const [contents, setContents] = useState(settings.contents_days.toString());
  const [metadata, setMetadata] = useState(settings.metadata_days.toString());
  const [submitted, setSubmitted] = useState(false);
  const [saved, setSaved] = useState(false);
  const contentsDays = parseLimit(contents, MIN_DAYS, MAX_DAYS);
  const metadataDays = parseLimit(metadata, MIN_DAYS, MAX_DAYS);
  const tooLong = Boolean(contentsDays && metadataDays && contentsDays > metadataDays);
  const shorter =
    Boolean(contentsDays && contentsDays < settings.contents_days) ||
    Boolean(metadataDays && metadataDays < settings.metadata_days);
  const range = { min: MIN_DAYS, max: MAX_DAYS };

  const submit = async (event: FormEvent) => {
    event.preventDefault();
    setSubmitted(true);
    setSaved(false);
    if (!contentsDays || !metadataDays || tooLong) return;
    const result = await action.run({ contents_days: contentsDays, metadata_days: metadataDays });
    if (!result.ok) return;
    queryClient.setQueryData(tenantKeys.retention(tenantId), result.data);
    setSaved(true);
  };

  return (
    <form noValidate className="flex max-w-md flex-col gap-4" onSubmit={submit}>
      {starts ? <Alert>{t("retention.starts", { date: starts })}</Alert> : null}
      <Field
        label={t("retention.contents")}
        hint={t("retention.contentsHint")}
        error={
          !submitted
            ? undefined
            : !contentsDays
              ? t("retention.invalid", range)
              : tooLong
                ? t("retention.tooLong")
                : undefined
        }
      >
        {(control) => (
          <Input
            {...control}
            inputMode="numeric"
            value={contents}
            onChange={(event) => setContents(event.target.value)}
          />
        )}
      </Field>
      <Field
        label={t("retention.metadata")}
        hint={t("retention.metadataHint")}
        error={submitted && !metadataDays ? t("retention.invalid", range) : undefined}
      >
        {(control) => (
          <Input
            {...control}
            inputMode="numeric"
            value={metadata}
            onChange={(event) => setMetadata(event.target.value)}
          />
        )}
      </Field>
      {shorter ? (
        <Alert>
          {starts ? t("retention.shorterLater", { date: starts }) : t("retention.shorter")}
        </Alert>
      ) : null}
      <Button type="submit" className="self-start" aria-disabled={action.pending || undefined}>
        {action.pending ? t("common.working") : t("retention.save")}
      </Button>
      {saved ? <Alert tone="success">{t("retention.saved")}</Alert> : null}
      {action.error ? <ErrorDetails error={action.error} title={t("errors.actionFailed")} /> : null}
    </form>
  );
}
