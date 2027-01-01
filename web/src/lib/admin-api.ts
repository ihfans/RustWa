import { apiRequest, withQuery } from "./api";
import { fetchPage, type Page } from "./paging";
import type { AuditEntry } from "./tenant-api";

export interface Tenant {
  id: string;
  name: string;
  slug: string;
  status: string;
  country: string | null;
  default_timezone: string;
  default_locale: string;
  created_at: string;
  member_count: number;
}

/** A null limit means unlimited. */
export interface Quota {
  key: string;
  plan_limit: number | null;
  overridden: boolean;
  override_limit: number | null;
  effective_limit: number | null;
  used: number;
  /** When `used` starts again at zero, for quotas per period. */
  resets_at: string | null;
}

export interface TenantQuotas {
  plan: { code: string; name: string };
  quotas: Quota[];
}

export interface QuotaChange {
  /** New overrides; null means unlimited. */
  set: Record<string, number | null>;
  /** Quotas that go back to the plan. */
  reset: string[];
  reason: string;
}

export interface PlatformUser {
  id: string;
  email: string;
  name: string;
  status: string;
  platform_role: string | null;
  two_factor_enabled: boolean;
  tenant_count: number;
  last_login_at: string | null;
  created_at: string;
}

/** Kill switch of a provider. It works for a tenant only while both scopes are on. */
export interface FeatureFlag {
  key: string;
  provider: string;
  scope: string;
  /** Null for the switch that counts for everybody. */
  tenant_id: string | null;
  tenant_name: string | null;
  enabled: boolean;
  updated_by: string | null;
  /** Null when it was never changed. */
  updated_at: string | null;
}

export type SwitchChange = { provider: string; enabled: boolean; reason: string } & (
  | { scope: "global" }
  | { scope: "tenant"; tenant_id: string }
);

export const USER_STATUSES = ["active", "disabled"] as const;
export const USER_QUERY_MAX = 200;

export interface UserFilter {
  query?: string;
  status?: string;
}

/** The scope of the platform's own audit entries; tenants use their ID. */
export const PLATFORM_SCOPE = "platform";

export const AUDIT_ACTION_MAX = 128;

export interface AuditFilter {
  scope?: string;
  action?: string;
}

/** `tenant_id` is null for entries of the platform itself. */
export type PlatformAuditEntry = AuditEntry & {
  tenant_id: string | null;
  /** Free text typed by a person. */
  reason: string | null;
};

export interface AuditVerification {
  scope: string;
  valid: boolean;
  entries_checked: number;
  /** Entries without a hash; nothing vouches for them. */
  unchained_entries: number;
  checkpoints_checked: number;
  /** Signed with a key this server does not have. */
  checkpoints_unchecked: number;
  problem: { kind: string; seq: number | null } | null;
  verified_at: string;
}

export interface StaffMember {
  id: string;
  name: string;
  email: string;
}

/** Something that a second person decides about. */
export interface Approval {
  id: string;
  action: string;
  /** Exactly this is carried out after the approval. */
  payload: Record<string, unknown>;
  reason: string;
  status: string;
  requested_by: StaffMember;
  decided_by: StaffMember | null;
  decision_reason: string | null;
  decided_at: string | null;
  created_at: string;
  expires_at: string;
  can_decide: boolean;
  can_cancel: boolean;
}

/** Temporary platform rights. */
export interface AccessGrant {
  id: string;
  user: StaffMember;
  role: string;
  reason: string;
  granted_by: StaffMember | null;
  starts_at: string;
  expires_at: string;
}

/** Requests for temporary rights are a list of their own. */
export type ApprovalList = "approvals" | "access-requests";
export type Decision = "approve" | "reject" | "cancel";

export const APPROVAL_STATUSES = [
  "pending",
  "approved",
  "rejected",
  "cancelled",
  "expired",
] as const;
export const ACCESS_MINUTES = [15, 30, 60, 120, 240] as const;

export const adminKeys = {
  approvals: ["admin", "approvals"] as const,
  approvalList: (list: ApprovalList, status: string) =>
    ["admin", "approvals", list, status] as const,
  activeGrants: ["admin", "approvals", "grants"] as const,
  tenants: ["admin", "tenants"] as const,
  tenantList: (status: string) => ["admin", "tenants", status] as const,
  tenantSuggestions: ["admin", "tenants", "list", "suggestions"] as const,
  tenant: (id: string) => ["admin", "tenants", "detail", id] as const,
  quotas: (id: string) => ["admin", "tenants", "detail", id, "quotas"] as const,
  allFlags: ["admin", "flags"] as const,
  flags: (scope: string) => ["admin", "flags", scope] as const,
  users: (filter: UserFilter) =>
    ["admin", "users", filter.query ?? "", filter.status ?? ""] as const,
  audit: (filter: AuditFilter) =>
    ["admin", "audit", filter.scope ?? "", filter.action ?? ""] as const,
};

export function fetchTenants(
  status: string,
  cursor: string | null,
  signal?: AbortSignal,
): Promise<Page<Tenant>> {
  return fetchPage(withQuery("/admin/v1/tenants", { status, cursor }), signal);
}

export async function fetchTenant(id: string, signal?: AbortSignal): Promise<Tenant> {
  const res = await apiRequest<Tenant>(
    `/admin/v1/tenants/${encodeURIComponent(id)}`,
    signal ? { signal } : {},
  );
  return res.data;
}

export async function suspendTenant(id: string, reason: string): Promise<void> {
  await apiRequest(`/admin/v1/tenants/${encodeURIComponent(id)}/suspend`, {
    method: "POST",
    body: { reason },
  });
}

export async function reactivateTenant(id: string): Promise<void> {
  await apiRequest(`/admin/v1/tenants/${encodeURIComponent(id)}/reactivate`, { method: "POST" });
}

/** The newest tenants, to suggest while choosing one. */
export async function fetchTenantSuggestions(signal?: AbortSignal): Promise<Tenant[]> {
  return (await fetchPage<Tenant>(withQuery("/admin/v1/tenants", { limit: "100" }), signal)).items;
}

export async function fetchQuotas(tenantId: string, signal?: AbortSignal): Promise<TenantQuotas> {
  const res = await apiRequest<TenantQuotas>(
    `/admin/v1/tenants/${encodeURIComponent(tenantId)}/quotas`,
    signal ? { signal } : {},
  );
  return res.data;
}

export async function updateQuotas(tenantId: string, change: QuotaChange): Promise<TenantQuotas> {
  const res = await apiRequest<TenantQuotas>(
    `/admin/v1/tenants/${encodeURIComponent(tenantId)}/quotas`,
    { method: "PATCH", body: change },
  );
  return res.data;
}

/** `scope` is `global`, `tenant` for the switches of all tenants, or a tenant ID. */
export function fetchFlags(
  scope: string,
  cursor: string | null,
  signal?: AbortSignal,
): Promise<Page<FeatureFlag>> {
  return fetchPage(withQuery("/admin/v1/feature-flags", { scope, cursor }), signal);
}

export async function setKillSwitch(change: SwitchChange): Promise<FeatureFlag> {
  const res = await apiRequest<FeatureFlag>("/admin/v1/kill-switch", {
    method: "POST",
    body: change,
  });
  return res.data;
}

export function fetchPlatformUsers(
  { query, status }: UserFilter,
  cursor: string | null,
  signal?: AbortSignal,
): Promise<Page<PlatformUser>> {
  return fetchPage(withQuery("/admin/v1/users", { query, status, cursor }), signal);
}

export function fetchPlatformAuditLogs(
  { scope, action }: AuditFilter,
  cursor: string | null,
  signal?: AbortSignal,
): Promise<Page<PlatformAuditEntry>> {
  return fetchPage(withQuery("/admin/v1/audit-logs", { scope, action, cursor }), signal);
}

export async function verifyAuditLog(scope: string): Promise<AuditVerification> {
  const res = await apiRequest<AuditVerification>("/admin/v1/audit-logs/verify", {
    method: "POST",
    body: { scope },
  });
  return res.data;
}

export function fetchApprovals(
  list: ApprovalList,
  status: string,
  cursor: string | null,
  signal?: AbortSignal,
): Promise<Page<Approval>> {
  return fetchPage(withQuery(`/admin/v1/${list}`, { status, cursor }), signal);
}

export async function decideApproval(
  list: ApprovalList,
  id: string,
  decision: Decision,
  reason: string,
): Promise<void> {
  await apiRequest(`/admin/v1/${list}/${encodeURIComponent(id)}/${decision}`, {
    method: "POST",
    ...(decision === "cancel" ? {} : { body: reason ? { reason } : {} }),
  });
}

export async function requestAccess(minutes: number, reason: string): Promise<void> {
  await apiRequest("/admin/v1/access-requests", {
    method: "POST",
    body: { duration_minutes: minutes, reason },
  });
}

/** All of them for platform owners, otherwise one's own. */
export function fetchActiveGrants(
  cursor: string | null,
  signal?: AbortSignal,
): Promise<Page<AccessGrant>> {
  return fetchPage(withQuery("/admin/v1/access-grants", { status: "active", cursor }), signal);
}

export async function revokeGrant(id: string, reason: string): Promise<void> {
  await apiRequest(`/admin/v1/access-grants/${encodeURIComponent(id)}/revoke`, {
    method: "POST",
    body: reason ? { reason } : {},
  });
}
