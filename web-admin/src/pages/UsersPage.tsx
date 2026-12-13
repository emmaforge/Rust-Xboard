import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query';
import {
  Ban,
  Download,
  Filter,
  KeyRound,
  Mail,
  MoreHorizontal,
  Plus,
  RotateCcw,
  Search,
  Trash2,
  UserPlus,
} from 'lucide-react';
import { type FormEvent, useEffect, useMemo, useState } from 'react';
import {
  ApiRequestError,
  adminPathParams,
  apiClient,
  fetchAdminAttachment,
  type Schemas,
  unwrapEnvelope,
} from '@/api/client';
import { Button } from '@/components/ui/button';
import { Switch } from '@/components/ui/controls';
import { type ColumnDef, DataTable, type SortingState } from '@/components/ui/data-table';
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogHeader,
  DialogTitle,
  DrawerContent,
} from '@/components/ui/dialog';
import { Input, Select, Textarea } from '@/components/ui/input';
import { Label } from '@/components/ui/label';
import {
  bytesToGiBNumber,
  dateInputToUnix,
  daysUntilExpiry,
  formatBytes,
  formatCents,
  formatDate,
  formatDateTime,
  giBToBytes,
  planPeriodLabel,
  unixToDateInput,
} from '@/lib/format';
import { copyTextToClipboard } from '@/lib/clipboard';
import { downloadTextFile } from '@/lib/utils';
import { useToast } from '@/providers/toast';
import { t } from '@/i18n';

interface FilterRow {
  field: string;
  value: string;
}

const FILTERABLE_FIELDS = [
  { value: 'email', label: 'users.k001' },
  { value: 'id', label: 'users.k002' },
  { value: 'plan_id', label: 'users.k003' },
  { value: 'banned', label: 'users.k004' },
  { value: 'is_admin', label: 'users.k005' },
  { value: 'uuid', label: 'users.k006' },
  { value: 'token', label: 'users.k007' },
  { value: 'invite_user_id', label: 'users.k008' },
  { value: 'remarks', label: 'users.k009' },
  { value: 'transfer_enable', label: 'users.k109' },
  { value: 'total_used', label: 'users.k108' },
  { value: 'online_count', label: 'users.k105' },
  { value: 'expired_at', label: 'users.k034' },
  { value: 'invite_user.email', label: 'users.k120' },
] as const;

// Billing periods offered by the assign-order dialog (canonical keys;
// `PlanPeriod::parse_flexible` also accepts the legacy `*_price` keys).
const ASSIGN_PERIODS = [
  'monthly',
  'quarterly',
  'half_yearly',
  'yearly',
  'two_yearly',
  'three_yearly',
  'onetime',
  'reset_traffic',
] as const;

// Quick expiry extensions in the edit-user drawer. A still-valid expiry
// is extended from that date (renewal semantics — clicking +30 must never
// shorten a far-future expiry); an expired or empty (long-term) value
// counts from today.
const EXPIRY_QUICK_DAYS = [7, 30, 90, 180, 365] as const;

function addExpiryDays(current: string, days: number): string {
  const today = new Date();
  today.setHours(0, 0, 0, 0);
  let base = today;
  const m = /^(\d{4})-(\d{2})-(\d{2})$/.exec(current.trim());
  if (m) {
    const parsed = new Date(Number(m[1]), Number(m[2]) - 1, Number(m[3]));
    if (!Number.isNaN(parsed.getTime()) && parsed.getTime() > today.getTime()) {
      base = parsed;
    }
  }
  const next = new Date(base);
  next.setDate(next.getDate() + days);
  const yyyy = next.getFullYear();
  const mm = String(next.getMonth() + 1).padStart(2, '0');
  const dd = String(next.getDate()).padStart(2, '0');
  return `${yyyy}-${mm}-${dd}`;
}

const MENU_ITEM_CLS =
  'block w-full px-3.5 py-2 text-left text-xs font-medium text-foreground hover:bg-subtle transition-colors';
const MENU_DANGER_CLS =
  'block w-full px-3.5 py-2 text-left text-xs font-medium text-danger hover:bg-subtle transition-colors';

const ORDER_STATUS_LABELS: Record<number, string> = {
  0: 'orders.k001',
  1: 'orders.k002',
  2: 'orders.k003',
  3: 'orders.k004',
  4: 'orders.k005',
};

const ORDER_TYPE_LABELS: Record<number, string> = {
  1: 'orders.k006',
  2: 'orders.k007',
  3: 'orders.k008',
  4: 'orders.k009',
  5: 'orders.k048',
};

export function UsersPage() {
  const toast = useToast();
  const queryClient = useQueryClient();

  const [page, setPage] = useState(1);
  const [sorting, setSorting] = useState<SortingState>([{ id: 'id', desc: true }]);
  const [quickEmail, setQuickEmail] = useState('');
  const [appliedFilters, setAppliedFilters] = useState<Schemas['FilterItem'][]>([]);

  // Row selection: kept by stable user id, so it survives page/filter changes
  // (never silently dropped, never mis-applied to a different row).
  const [selectedIds, setSelectedIds] = useState<number[]>([]);
  // Pending batch action awaiting confirmation.
  const [confirmAction, setConfirmAction] = useState<null | {
    kind: 'ban' | 'unban' | 'destroy' | 'resetSecret' | 'resetTraffic';
    ids: number[];
  }>(null);

  // Row action menu (single floating menu anchored to the clicked button).
  const [menuAnchor, setMenuAnchor] = useState<{
    user: Schemas['AdminUserDto'];
    x: number;
    y: number;
  } | null>(null);

  // Assign-order dialog (original `OrderController@assign`: create a pending
  // order for the user; admin marks it paid from the order list).
  const [assignUser, setAssignUser] = useState<Schemas['AdminUserDto'] | null>(null);
  const [assignPlanId, setAssignPlanId] = useState('');
  const [assignPeriod, setAssignPeriod] = useState<string>('monthly');
  const [assignAmountYuan, setAssignAmountYuan] = useState('');

  // "TA的订单 / 邀请 / 流量记录" drawers.
  const [ordersUser, setOrdersUser] = useState<Schemas['AdminUserDto'] | null>(null);
  const [ordersPage, setOrdersPage] = useState(1);
  const [invitesUser, setInvitesUser] = useState<Schemas['AdminUserDto'] | null>(null);
  const [invitesPage, setInvitesPage] = useState(1);
  const [trafficUser, setTrafficUser] = useState<Schemas['AdminUserDto'] | null>(null);
  const [trafficPage, setTrafficPage] = useState(1);

  // Drawers & Modals
  const [filterDrawerOpen, setFilterDrawerOpen] = useState(false);
  const [draftFilters, setDraftFilters] = useState<FilterRow[]>([
    { field: 'email', value: '' },
  ]);

  const [editingUser, setEditingUser] = useState<Schemas['AdminUserDto'] | null>(null);
  const [editEmail, setEditEmail] = useState('');
  const [editPassword, setEditPassword] = useState('');
  const [editBalanceYuan, setEditBalanceYuan] = useState('0');
  const [editCommYuan, setEditCommYuan] = useState('0');
  const [editCommRate, setEditCommRate] = useState('');
  const [editDiscount, setEditDiscount] = useState('');
  const [editQuotaGb, setEditQuotaGb] = useState('0');
  const [editUploadGb, setEditUploadGb] = useState('0');
  const [editDownloadGb, setEditDownloadGb] = useState('0');
  const [editPlanId, setEditPlanId] = useState('');
  const [editExpireDate, setEditExpireDate] = useState('');
  const [editSpeedLimit, setEditSpeedLimit] = useState('');
  const [editDeviceLimit, setEditDeviceLimit] = useState('');
  const [editRemarks, setEditRemarks] = useState('');
  const [editBanned, setEditBanned] = useState(false);
  const [editIsAdmin, setEditIsAdmin] = useState(false);
  const [editIsStaff, setEditIsStaff] = useState(false);

  const [generateOpen, setGenerateOpen] = useState(false);
  const [genPrefix, setGenPrefix] = useState('');
  const [genSuffix, setGenSuffix] = useState('example.com');
  const [genCount, setGenCount] = useState('1');
  const [genPlanId, setGenPlanId] = useState('');
  const [genDownloadCsv, setGenDownloadCsv] = useState(false);

  const [mailOpen, setMailOpen] = useState(false);
  const [mailSubject, setMailSubject] = useState('');
  const [mailBody, setMailBody] = useState('');

  const combinedFilters = useMemo(() => {
    const list = [...appliedFilters];
    if (quickEmail.trim()) {
      list.push({ id: 'email', value: quickEmail.trim() });
    }
    return list;
  }, [appliedFilters, quickEmail]);

  const sortPayload = useMemo<Schemas['SortClause'][]>(
    () => sorting.map((s) => ({ id: s.id, desc: s.desc })),
    [sorting],
  );

  const usersQuery = useQuery({
    queryKey: ['admin', 'users', page, combinedFilters, sortPayload],
    queryFn: async () =>
      unwrapEnvelope(
        await apiClient.POST('/api/v2/{secure_path}/user/fetch', {
          params: { path: adminPathParams() },
          body: {
            current: page,
            page_size: 15,
            filter: combinedFilters,
            sort: sortPayload,
          },
        }),
      ),
  });

  const plansQuery = useQuery({
    queryKey: ['admin', 'plans'],
    queryFn: async () =>
      unwrapEnvelope(
        await apiClient.GET('/api/v2/{secure_path}/plan/fetch', {
          params: { path: adminPathParams() },
        }),
      ),
  });

  const invalidateUsers = () => {
    void queryClient.invalidateQueries({ queryKey: ['admin', 'users'] });
  };

  const pageUsers = useMemo(() => usersQuery.data?.data ?? [], [usersQuery.data]);
  const allPageSelected =
    pageUsers.length > 0 && pageUsers.every((u) => selectedIds.includes(u.id));
  const somePageSelected = pageUsers.some((u) => selectedIds.includes(u.id));

  const toggleSelect = (id: number) =>
    setSelectedIds((prev) =>
      prev.includes(id) ? prev.filter((x) => x !== id) : [...prev, id],
    );

  const toggleSelectPage = () =>
    setSelectedIds((prev) => {
      const pageIds = pageUsers.map((u) => u.id);
      if (pageIds.every((id) => prev.includes(id))) {
        return prev.filter((id) => !pageIds.includes(id));
      }
      return [...prev, ...pageIds.filter((id) => !prev.includes(id))];
    });

  const openEditUser = (u: Schemas['AdminUserDto']) => {
    setEditingUser(u);
    setEditEmail(u.email);
    setEditPassword('');
    setEditBalanceYuan((u.balance_cents / 100).toFixed(2));
    setEditCommYuan((u.commission_balance_cents / 100).toFixed(2));
    setEditCommRate(u.commission_rate !== null && u.commission_rate !== undefined ? String(u.commission_rate) : '');
    setEditDiscount(u.discount !== null && u.discount !== undefined ? String(u.discount) : '');
    setEditQuotaGb(String(bytesToGiBNumber(u.transfer_enable)));
    setEditUploadGb(String(bytesToGiBNumber(u.u)));
    setEditDownloadGb(String(bytesToGiBNumber(u.d)));
    setEditPlanId(u.plan_id ? String(u.plan_id) : '');
    setEditExpireDate(unixToDateInput(u.expired_at));
    setEditSpeedLimit(u.speed_limit ? String(u.speed_limit) : '');
    setEditDeviceLimit(u.device_limit ? String(u.device_limit) : '');
    setEditRemarks(u.remarks ?? '');
    setEditBanned(u.banned);
    setEditIsAdmin(u.is_admin);
    setEditIsStaff(u.is_staff);
  };

  const updateUserMutation = useMutation({
    mutationFn: async () => {
      if (!editingUser) throw new ApiRequestError('No user');
      const gbNum = Number.parseFloat(editQuotaGb);
      const upNum = Number.parseFloat(editUploadGb);
      const downNum = Number.parseFloat(editDownloadGb);
      return unwrapEnvelope(
        await apiClient.POST('/api/v2/{secure_path}/user/update', {
          params: { path: adminPathParams() },
          body: {
            id: editingUser.id,
            email: editEmail.trim(),
            ...(editPassword.trim() ? { password: editPassword.trim() } : {}),
            balance: editBalanceYuan.trim() || '0',
            commission_balance: editCommYuan.trim() || '0',
            commission_rate: editCommRate.trim() ? Number.parseInt(editCommRate, 10) : null,
            discount: editDiscount.trim() ? Number.parseInt(editDiscount, 10) : null,
            transfer_enable: Number.isFinite(gbNum) ? giBToBytes(gbNum) : 0,
            u: Number.isFinite(upNum) ? giBToBytes(upNum) : 0,
            d: Number.isFinite(downNum) ? giBToBytes(downNum) : 0,
            plan_id: editPlanId ? Number.parseInt(editPlanId, 10) : null,
            expired_at: editExpireDate ? dateInputToUnix(editExpireDate) : null,
            // Empty (or 0) = unlimited, like the original panel: send
            // explicit null so the backend clears any previous limit.
            speed_limit: (() => {
              const v = Number.parseInt(editSpeedLimit, 10);
              return Number.isFinite(v) && v > 0 ? v : null;
            })(),
            device_limit: (() => {
              const v = Number.parseInt(editDeviceLimit, 10);
              return Number.isFinite(v) && v > 0 ? v : null;
            })(),
            remarks: editRemarks.trim() || null,
            banned: editBanned,
            is_admin: editIsAdmin,
            is_staff: editIsStaff,
          },
        }),
      );
    },
    onSuccess: () => {
      setEditingUser(null);
      invalidateUsers();
      toast.success(t('users.k010'));
    },
    onError: (err) => {
      toast.error(err instanceof ApiRequestError ? err.message : t('users.k011'));
    },
  });

  // Close the floating row menu on Escape.
  useEffect(() => {
    if (!menuAnchor) return;
    const onKey = (e: KeyboardEvent) => {
      if (e.key === 'Escape') setMenuAnchor(null);
    };
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
  }, [menuAnchor]);

  // Prefill the assign-order amount from the selected plan's price for the
  // chosen period (prices are cents in `AdminPlanDto.prices`).
  useEffect(() => {
    if (!assignUser || !assignPlanId) return;
    const plan = (plansQuery.data ?? []).find((p) => String(p.id) === assignPlanId);
    const priceCents = plan?.prices?.[assignPeriod];
    if (typeof priceCents === 'number') {
      setAssignAmountYuan((priceCents / 100).toFixed(2));
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [assignPlanId, assignPeriod, assignUser]);

  const assignOrderMutation = useMutation({
    mutationFn: async () => {
      if (!assignUser) throw new ApiRequestError('No user');
      const cents = Math.round(Number.parseFloat(assignAmountYuan) * 100);
      if (!assignPlanId || !Number.isFinite(cents) || cents < 0) {
        throw new ApiRequestError(t('users.k137'));
      }
      return unwrapEnvelope(
        await apiClient.POST('/api/v2/{secure_path}/order/assign', {
          params: { path: adminPathParams() },
          body: {
            email: assignUser.email,
            plan_id: Number.parseInt(assignPlanId, 10),
            period: assignPeriod,
            total_amount: cents,
          },
        }),
      );
    },
    onSuccess: (tradeNo) => {
      setAssignUser(null);
      toast.success(t('users.k136', { v0: tradeNo }));
    },
    onError: (err) => {
      toast.error(err instanceof ApiRequestError ? err.message : t('users.k137'));
    },
  });

  const handleCopySubscribeUrl = async (user: Schemas['AdminUserDto']) => {
    const ok = await copyTextToClipboard(user.subscribe_url);
    if (ok) {
      toast.success(t('users.k130'));
    } else {
      toast.error(t('users.k131'));
    }
  };

  // "TA的订单" drawer: admin order list filtered to this user.
  const ordersQuery = useQuery({
    queryKey: ['admin', 'user-orders', ordersUser?.id, ordersPage],
    queryFn: async () => {
      if (!ordersUser) throw new ApiRequestError('No user');
      return unwrapEnvelope(
        await apiClient.POST('/api/v2/{secure_path}/order/fetch', {
          params: { path: adminPathParams() },
          body: {
            current: ordersPage,
            page_size: 10,
            filter: [{ id: 'user_id', value: ordersUser.id }],
            sort: [{ id: 'created_at', desc: true }],
          },
        }),
      );
    },
    enabled: ordersUser !== null,
  });

  // "TA的邀请" drawer: users whose inviter is this user.
  const invitesQuery = useQuery({
    queryKey: ['admin', 'user-invites', invitesUser?.id, invitesPage],
    queryFn: async () => {
      if (!invitesUser) throw new ApiRequestError('No user');
      return unwrapEnvelope(
        await apiClient.POST('/api/v2/{secure_path}/user/fetch', {
          params: { path: adminPathParams() },
          body: {
            current: invitesPage,
            page_size: 10,
            filter: [{ id: 'invite_user_id', value: invitesUser.id }],
            sort: [{ id: 'id', desc: true }],
          },
        }),
      );
    },
    enabled: invitesUser !== null,
  });

  // "TA的流量记录" drawer: per-user daily traffic records.
  const trafficQuery = useQuery({
    queryKey: ['admin', 'user-traffic', trafficUser?.id, trafficPage],
    queryFn: async () => {
      if (!trafficUser) throw new ApiRequestError('No user');
      return unwrapEnvelope(
        await apiClient.POST('/api/v2/{secure_path}/stat/getStatUser', {
          params: { path: adminPathParams() },
          body: { user_id: trafficUser.id, current: trafficPage, page_size: 10 },
        }),
      );
    },
    enabled: trafficUser !== null,
  });

  const handleExportCsv = async () => {
    try {
      const csv = await fetchAdminAttachment('user/dumpCSV', {
        method: 'POST',
        body: { scope: 'filtered', filter: combinedFilters, sort: sortPayload },
      });
      downloadTextFile('xboard_users.csv', csv);
      toast.success(t('users.k014'));
    } catch (err) {
      toast.error(err instanceof ApiRequestError ? err.message : t('common.exportFailed'));
    }
  };

  const handleGenerateUsers = async (e: FormEvent) => {
    e.preventDefault();
    const count = Number.parseInt(genCount, 10) || 1;
    try {
      const payload = {
        email_prefix: genPrefix.trim() || null,
        email_suffix: genSuffix.trim(),
        plan_id: genPlanId ? Number.parseInt(genPlanId, 10) : null,
        generate_count: count,
        download_csv: genDownloadCsv,
      };
      if (genDownloadCsv) {
        const csv = await fetchAdminAttachment('user/generate', {
          method: 'POST',
          body: payload,
        });
        downloadTextFile('generated_users.csv', csv);
      } else {
        unwrapEnvelope(
          await apiClient.POST('/api/v2/{secure_path}/user/generate', {
            params: { path: adminPathParams() },
            body: payload,
          }),
        );
      }
      setGenerateOpen(false);
      invalidateUsers();
      toast.success(t('users.k015'));
    } catch (err) {
      toast.error(err instanceof ApiRequestError ? err.message : t('users.k016'));
    }
  };

  const sendMailMutation = useMutation({
    mutationFn: async () =>
      unwrapEnvelope(
        await apiClient.POST('/api/v2/{secure_path}/user/sendMail', {
          params: { path: adminPathParams() },
          body: {
            subject: mailSubject.trim(),
            content: mailBody.trim(),
            scope: 'filtered',
            filter: combinedFilters,
          },
        }),
      ),
    onSuccess: (data) => {
      const sent = (data as unknown as { sent?: number } | null)?.sent ?? 0;
      setMailOpen(false);
      setMailSubject('');
      setMailBody('');
      toast.success(t('users.k017', { count: sent }));
    },
  });

  const batchBanMutation = useMutation({
    mutationFn: async () =>
      unwrapEnvelope(
        await apiClient.POST('/api/v2/{secure_path}/user/ban', {
          params: { path: adminPathParams() },
          body: {
            scope: 'filtered',
            filter: combinedFilters,
          },
        }),
      ),
    onSuccess: (data) => {
      const affected = (data as unknown as { affected?: number } | null)?.affected ?? 0;
      invalidateUsers();
      toast.success(t('users.k018', { count: affected }));
    },
  });

  // Shared batch-result handling: drop succeeded ids from the selection so
  // failed ones stay selected for retry, refresh the list, toast a summary.
  const handleBatchResult = (result: Schemas['BatchUserResult'], label: string) => {
    const succeededIds = result.items.filter((i) => i.success).map((i) => i.id);
    setSelectedIds((prev) => prev.filter((id) => !succeededIds.includes(id)));
    invalidateUsers();
    if (result.failed === 0) {
      toast.success(t('users.k084', { v0: label, v1: result.succeeded }));
    } else {
      const firstFailure = result.items.find((i) => !i.success);
      toast.error(
        t('users.k085', { v0: label, v1: result.succeeded, v2: result.failed }) +
          (firstFailure?.error ? `（#${firstFailure.id}：${firstFailure.error}）` : ''),
      );
    }
  };

  const batchSetBannedMutation = useMutation({
    mutationFn: async ({ ids, banned }: { ids: number[]; banned: boolean }) =>
      unwrapEnvelope(
        await apiClient.POST('/api/v2/{secure_path}/user/batchSetBanned', {
          params: { path: adminPathParams() },
          body: { ids, banned },
        }),
      ),
    onSuccess: (result, variables) =>
      handleBatchResult(result, variables.banned ? t('users.k019') : t('users.k020')),
    onError: (err) => {
      toast.error(err instanceof ApiRequestError ? err.message : t('users.k021'));
    },
  });

  const batchDestroyMutation = useMutation({
    mutationFn: async (ids: number[]) =>
      unwrapEnvelope(
        await apiClient.POST('/api/v2/{secure_path}/user/batchDestroy', {
          params: { path: adminPathParams() },
          body: { ids },
        }),
      ),
    onSuccess: (result) => handleBatchResult(result, t('users.k022')),
    onError: (err) => {
      toast.error(err instanceof ApiRequestError ? err.message : t('users.k023'));
    },
  });

  const batchResetSecretMutation = useMutation({
    mutationFn: async (ids: number[]) =>
      unwrapEnvelope(
        await apiClient.POST('/api/v2/{secure_path}/user/batchResetSecret', {
          params: { path: adminPathParams() },
          body: { ids },
        }),
      ),
    onSuccess: (result) => handleBatchResult(result, t('users.k024')),
    onError: (err) => {
      toast.error(err instanceof ApiRequestError ? err.message : t('users.k025'));
    },
  });

  const batchResetTrafficMutation = useMutation({
    mutationFn: async (ids: number[]) =>
      unwrapEnvelope(
        await apiClient.POST('/api/v2/{secure_path}/user/batchResetTraffic', {
          params: { path: adminPathParams() },
          body: { ids },
        }),
      ),
    onSuccess: (result) => handleBatchResult(result, t('users.k026')),
    onError: (err) => {
      toast.error(err instanceof ApiRequestError ? err.message : t('users.k027'));
    },
  });

  const batchPending =
    batchSetBannedMutation.isPending ||
    batchDestroyMutation.isPending ||
    batchResetSecretMutation.isPending ||
    batchResetTrafficMutation.isPending;

  const runConfirmAction = () => {
    if (!confirmAction) return;
    const { kind, ids } = confirmAction;
    setConfirmAction(null);
    if (kind === 'ban' || kind === 'unban') {
      batchSetBannedMutation.mutate({ ids, banned: kind === 'ban' });
    } else if (kind === 'destroy') {
      batchDestroyMutation.mutate(ids);
    } else if (kind === 'resetSecret') {
      batchResetSecretMutation.mutate(ids);
    } else {
      batchResetTrafficMutation.mutate(ids);
    }
  };

  const applyAdvancedFilters = () => {
    const valid = draftFilters
      .filter((r) => r.value.trim().length > 0)
      .map((r) => ({ id: r.field, value: r.value.trim() }));
    setAppliedFilters(valid);
    setPage(1);
    setFilterDrawerOpen(false);
  };

  const columns = useMemo<ColumnDef<Schemas['AdminUserDto']>[]>(
    () => [
      {
        id: 'select',
        header: () => (
          <input
            type="checkbox"
            checked={allPageSelected}
            disabled={pageUsers.length === 0}
            ref={(el) => {
              if (el) el.indeterminate = !allPageSelected && somePageSelected;
            }}
            onChange={toggleSelectPage}
            title={t('users.k028')}
            className="h-4 w-4 rounded border-border accent-brand cursor-pointer"
          />
        ),
        enableSorting: false,
        cell: ({ row }) => (
          <input
            type="checkbox"
            checked={selectedIds.includes(row.original.id)}
            onChange={() => toggleSelect(row.original.id)}
            title={t('users.k104', { v0: row.original.id })}
            className="h-4 w-4 rounded border-border accent-brand cursor-pointer"
          />
        ),
      },
      {
        accessorKey: 'id',
        header: 'ID',
        cell: ({ row }) => <span className="font-mono text-xs">{row.original.id}</span>,
      },
      {
        accessorKey: 'email',
        header: t('users.k029'),
        enableSorting: false,
        cell: ({ row }) => (
          <div>
            <div className="flex items-center gap-1.5 font-medium text-foreground">
              <span>{row.original.email}</span>
              {row.original.is_admin && (
                <span className="rounded bg-brand-soft px-1.5 py-0.5 text-[10px] font-semibold text-brand">
                  ADMIN
                </span>
              )}
            </div>
            {row.original.remarks && (
              <div className="text-xs text-muted truncate max-w-52">{row.original.remarks}</div>
            )}
          </div>
        ),
      },
      {
        accessorKey: 'online_count',
        header: t('users.k105'),
        cell: ({ row }) => (
          <div>
            <span
              className={`text-xs font-semibold${
                row.original.device_limit != null &&
                row.original.device_limit > 0 &&
                row.original.online_count > row.original.device_limit
                  ? ' text-danger'
                  : ''
              }`}
            >
              {row.original.online_count}
              {' / '}
              {row.original.device_limit != null && row.original.device_limit > 0
                ? row.original.device_limit
                : t('users.k118')}
            </span>
            <div className="text-xs text-secondary">
              {row.original.online_count > 0
                ? t('users.k113')
                : row.original.last_online_at
                  ? t('users.k115', { v0: formatDateTime(row.original.last_online_at) })
                  : t('users.k114')}
            </div>
          </div>
        ),
      },
      {
        accessorKey: 'banned',
        header: t('users.k106'),
        cell: ({ row }) =>
          row.original.banned ? (
            <span className="rounded bg-danger/15 px-1.5 py-0.5 text-[10px] font-semibold text-danger">
              {t('users.k102')}
            </span>
          ) : (
            <span className="rounded bg-success/12 px-1.5 py-0.5 text-[10px] font-semibold text-success">
              {t('users.k112')}
            </span>
          ),
      },
      {
        id: 'plan',
        header: t('users.k030'),
        enableSorting: false,
        cell: ({ row }) => (
          <span className="text-xs text-secondary">{row.original.plan?.name ?? t('users.k031')}</span>
        ),
      },
      {
        id: 'group',
        header: t('users.k107'),
        enableSorting: false,
        cell: ({ row }) => (
          <span className="text-xs text-secondary">{row.original.group?.name ?? '—'}</span>
        ),
      },
      {
        accessorKey: 'total_used',
        header: t('users.k108'),
        cell: ({ row }) => (
          <span className="text-xs">{formatBytes(row.original.total_used)}</span>
        ),
      },
      {
        accessorKey: 'transfer_enable',
        header: t('users.k109'),
        cell: ({ row }) => (
          <span className="text-xs">{formatBytes(row.original.transfer_enable)}</span>
        ),
      },
      {
        accessorKey: 'expired_at',
        header: t('users.k034'),
        cell: ({ row }) => {
          const exp = row.original.expired_at;
          if (!exp) {
            return <span className="text-xs text-secondary">{t('users.k035')}</span>;
          }
          // Days via daysUntilExpiry (seconds-aware): a future date must
          // never render as expired — the original admin showed 2027
          // dates as "expired 20775 days" by feeding seconds to new Date().
          const days = daysUntilExpiry(exp);
          if (days === null) {
            return <span className="text-xs text-secondary">{t('users.k035')}</span>;
          }
          return (
            <div>
              <span className="text-xs text-secondary">{formatDate(exp)}</span>
              <div className={days < 0 ? 'text-xs text-danger' : 'text-xs text-success'}>
                {days < 0 ? t('users.k117', { v0: -days }) : t('users.k116', { v0: days })}
              </div>
            </div>
          );
        },
      },
      {
        id: 'balance',
        accessorKey: 'balance_cents',
        header: t('users.k033'),
        cell: ({ row }) => (
          <span className="text-xs">{formatCents(row.original.balance_cents)}</span>
        ),
      },
      {
        id: 'commission_balance',
        accessorKey: 'commission_balance_cents',
        header: t('users.k110'),
        cell: ({ row }) => (
          <span className="text-xs">{formatCents(row.original.commission_balance_cents)}</span>
        ),
      },
      {
        accessorKey: 'created_at',
        header: t('users.k111'),
        enableSorting: false,
        cell: ({ row }) => (
          <span className="text-xs text-secondary">{formatDate(row.original.created_at)}</span>
        ),
      },
      {
        id: 'actions',
        header: t('common.actions'),
        enableSorting: false,
        meta: { pinnedRight: true },
        cell: ({ row }) => (
          <Button
            type="button"
            variant="ghost"
            size="icon"
            title={t('common.actions')}
            onClick={(e) => {
              const r = e.currentTarget.getBoundingClientRect();
              setMenuAnchor({ user: row.original, x: r.right, y: r.bottom });
            }}
          >
            <MoreHorizontal className="h-4 w-4" />
          </Button>
        ),
      },
    ],
    [
      allPageSelected,
      pageUsers,
      selectedIds,
      somePageSelected,
      toggleSelect,
      toggleSelectPage,
    ],
  );

  return (
    <div className="space-y-5">
      <div className="flex flex-col gap-3 sm:flex-row sm:items-center sm:justify-between">
        <div>
          <h1 className="text-xl font-semibold text-foreground">{t('users.k040')}</h1>
          <p className="text-xs text-secondary">
            {t('users.k101')}
          </p>
        </div>

        <div className="flex flex-wrap items-center gap-2">
          <Button type="button" variant="outline" size="sm" onClick={() => setMailOpen(true)}>
            <Mail className="h-3.5 w-3.5" />
            <span>{t('users.k041')}</span>
          </Button>
          <Button type="button" variant="outline" size="sm" onClick={() => void handleExportCsv()}>
            <Download className="h-3.5 w-3.5" />
            <span>{t('users.k042')}</span>
          </Button>
          {appliedFilters.length > 0 && (
            <Button
              type="button"
              variant="danger"
              size="sm"
              onClick={() => batchBanMutation.mutate()}
            >
              <Ban className="h-3.5 w-3.5" />
              <span>{t('users.k043')}</span>
            </Button>
          )}
          <Button type="button" size="sm" onClick={() => setGenerateOpen(true)}>
            <UserPlus className="h-3.5 w-3.5" />
            <span>{t('users.k044')}</span>
          </Button>
        </div>
      </div>

      {/* Search & Filter Bar */}
      <div className="flex flex-wrap items-center justify-between gap-3">
        <div className="relative w-full sm:w-72">
          <Search className="pointer-events-none absolute top-1/2 left-3 h-4 w-4 -translate-y-1/2 text-muted" />
          <Input
            placeholder={t('users.k045')}
            value={quickEmail}
            onChange={(e) => {
              setQuickEmail(e.target.value);
              setPage(1);
            }}
            className="pl-9"
          />
        </div>

        <div className="flex items-center gap-2">
          {appliedFilters.length > 0 && (
            <Button
              type="button"
              variant="ghost"
              size="sm"
              onClick={() => setAppliedFilters([])}
            >
              {t('users.k100', { v0: appliedFilters.length })}
            </Button>
          )}
          <Button
            type="button"
            variant="outline"
            size="sm"
            onClick={() => setFilterDrawerOpen(true)}
          >
            <Filter className="h-3.5 w-3.5" />
            <span>{t('users.k046')}</span>
          </Button>
        </div>
      </div>

      {/* Batch Action Bar (appears when rows are selected) */}
      {selectedIds.length > 0 && (
        <div className="flex flex-wrap items-center gap-2 rounded-xl border border-border bg-surface px-4 py-3">
          <span className="text-xs font-medium text-foreground">
            {t('users.k099', { v0: selectedIds.length })}
          </span>
          <div className="flex flex-wrap items-center gap-2">
            <Button
              type="button"
              variant="outline"
              size="sm"
              disabled={batchPending}
              onClick={() => setConfirmAction({ kind: 'ban', ids: selectedIds })}
            >
              <Ban className="h-3.5 w-3.5" />
              <span>{t('users.k019')}</span>
            </Button>
            <Button
              type="button"
              variant="outline"
              size="sm"
              disabled={batchPending}
              onClick={() => setConfirmAction({ kind: 'unban', ids: selectedIds })}
            >
              <Ban className="h-3.5 w-3.5" />
              <span>{t('users.k020')}</span>
            </Button>
            <Button
              type="button"
              variant="outline"
              size="sm"
              disabled={batchPending}
              onClick={() => setConfirmAction({ kind: 'resetTraffic', ids: selectedIds })}
            >
              <RotateCcw className="h-3.5 w-3.5" />
              <span>{t('users.k026')}</span>
            </Button>
            <Button
              type="button"
              variant="outline"
              size="sm"
              disabled={batchPending}
              onClick={() => setConfirmAction({ kind: 'resetSecret', ids: selectedIds })}
            >
              <KeyRound className="h-3.5 w-3.5" />
              <span>{t('users.k024')}</span>
            </Button>
            <Button
              type="button"
              variant="danger"
              size="sm"
              disabled={batchPending}
              onClick={() => setConfirmAction({ kind: 'destroy', ids: selectedIds })}
            >
              <Trash2 className="h-3.5 w-3.5" />
              <span>{t('users.k022')}</span>
            </Button>
            <Button
              type="button"
              variant="ghost"
              size="sm"
              onClick={() => setSelectedIds([])}
            >
              {t('users.k098')}
            </Button>
          </div>
        </div>
      )}

      <DataTable
        columns={columns}
        data={usersQuery.data?.data ?? []}
        isLoading={usersQuery.isLoading}
        sorting={sorting}
        onSortingChange={setSorting}
        manualSorting
        pagination={{
          page,
          pageSize: 15,
          total: usersQuery.data?.total ?? 0,
          onPageChange: setPage,
        }}
      />

      {/* Advanced Filter Drawer */}
      <Dialog open={filterDrawerOpen} onOpenChange={setFilterDrawerOpen}>
        <DrawerContent className="max-w-lg" disableOverlayDismiss>
          <DialogHeader>
            <DialogTitle>{t('users.k047')}</DialogTitle>
            <DialogDescription>{t('users.k048')}</DialogDescription>
          </DialogHeader>

          <div className="mt-5 space-y-3">
            {draftFilters.map((row, idx) => (
              <div key={idx} className="flex items-center gap-2">
                <Select
                  className="w-48 shrink-0"
                  value={row.field}
                  onChange={(e) =>
                    setDraftFilters((prev) =>
                      prev.map((item, i) =>
                        i === idx ? { ...item, field: e.target.value } : item,
                      ),
                    )
                  }
                >
                  {FILTERABLE_FIELDS.map((f) => (
                    <option key={f.value} value={f.value}>
                      {t(f.label)}
                    </option>
                  ))}
                </Select>
                <Input
                  placeholder={t('users.k049')}
                  value={row.value}
                  onChange={(e) =>
                    setDraftFilters((prev) =>
                      prev.map((item, i) =>
                        i === idx ? { ...item, value: e.target.value } : item,
                      ),
                    )
                  }
                />
                {draftFilters.length > 1 && (
                  <Button
                    type="button"
                    variant="ghost"
                    size="icon"
                    onClick={() =>
                      setDraftFilters((prev) => prev.filter((_, i) => i !== idx))
                    }
                  >
                    <Trash2 className="h-4 w-4 text-danger" />
                  </Button>
                )}
              </div>
            ))}

            <Button
              type="button"
              variant="outline"
              size="sm"
              onClick={() =>
                setDraftFilters((prev) => [...prev, { field: 'plan_id', value: '' }])
              }
            >
              <Plus className="h-3.5 w-3.5" />
              <span>{t('users.k050')}</span>
            </Button>

            <div className="flex justify-end gap-2 border-t border-border pt-4">
              <Button
                type="button"
                variant="outline"
                onClick={() => {
                  setDraftFilters([{ field: 'email', value: '' }]);
                  setAppliedFilters([]);
                  setFilterDrawerOpen(false);
                }}
              >
                {t('users.k097')}
              </Button>
              <Button type="button" onClick={applyAdvancedFilters}>
                {t('users.k096')}
              </Button>
            </div>
          </div>
        </DrawerContent>
      </Dialog>

      {/* Edit User Drawer */}
      <Dialog
        open={editingUser !== null}
        onOpenChange={(open) => {
          if (!open) setEditingUser(null);
        }}
      >
        <DrawerContent className="max-w-xl" disableOverlayDismiss>
          {editingUser && (
            <>
              <DialogHeader>
                <DialogTitle>{t('users.k095', { v0: editingUser.id })}</DialogTitle>
                <DialogDescription className="font-mono text-xs">
                  UUID: {editingUser.uuid}
                </DialogDescription>
              </DialogHeader>

              <div className="mt-5 space-y-4 pb-6">
                <div className="grid grid-cols-1 gap-4 sm:grid-cols-2">
                  <div className="space-y-1.5">
                    <Label>{t('users.k051')}</Label>
                    <Input value={editEmail} onChange={(e) => setEditEmail(e.target.value)} />
                  </div>
                  <div className="space-y-1.5">
                    <Label>{t('users.k052')}</Label>
                    <Input
                      type="password"
                      placeholder={t('users.k053')}
                      value={editPassword}
                      onChange={(e) => setEditPassword(e.target.value)}
                    />
                  </div>

                  <div className="space-y-1.5">
                    <Label>{t('users.k054')}</Label>
                    <Select value={editPlanId} onChange={(e) => setEditPlanId(e.target.value)}>
                      <option value="">{t('users.k055')}</option>
                      {(plansQuery.data ?? []).map((p) => (
                        <option key={p.id} value={String(p.id)}>
                          {p.name}
                        </option>
                      ))}
                    </Select>
                  </div>

                  <div className="space-y-1.5">
                    <Label>{t('users.k056')}</Label>
                    <Input
                      type="date"
                      value={editExpireDate}
                      onChange={(e) => setEditExpireDate(e.target.value)}
                    />
                    <div className="flex flex-wrap gap-1.5 pt-0.5">
                      {EXPIRY_QUICK_DAYS.map((days) => (
                        <Button
                          key={days}
                          type="button"
                          variant="outline"
                          size="sm"
                          className="h-7 px-2 text-xs tabular-nums"
                          title={t('users.k160')}
                          onClick={() =>
                            setEditExpireDate((cur) => addExpiryDays(cur, days))
                          }
                        >
                          {t('users.k159', { v0: days })}
                        </Button>
                      ))}
                      <Button
                        type="button"
                        variant={editExpireDate ? 'outline' : 'secondary'}
                        size="sm"
                        className="h-7 px-2 text-xs"
                        onClick={() => setEditExpireDate('')}
                      >
                        {t('users.k035')}
                      </Button>
                    </div>
                    <p className="text-[11px] leading-snug text-secondary">
                      {t('users.k160')}
                    </p>
                  </div>

                  <div className="space-y-1.5">
                    <Label>{t('users.k057')}</Label>
                    <Input
                      type="number"
                      step="0.01"
                      className="tabular-nums"
                      value={editQuotaGb}
                      onChange={(e) => setEditQuotaGb(e.target.value)}
                    />
                  </div>

                  <div className="grid grid-cols-2 gap-2">
                    <div className="space-y-1.5">
                      <Label>{t('users.k153')}</Label>
                      <Input
                        type="number"
                        step="0.01"
                        className="tabular-nums"
                        value={editUploadGb}
                        onChange={(e) => setEditUploadGb(e.target.value)}
                      />
                    </div>
                    <div className="space-y-1.5">
                      <Label>{t('users.k154')}</Label>
                      <Input
                        type="number"
                        step="0.01"
                        className="tabular-nums"
                        value={editDownloadGb}
                        onChange={(e) => setEditDownloadGb(e.target.value)}
                      />
                    </div>
                  </div>

                  <div className="grid grid-cols-2 gap-2">
                    <div className="space-y-1.5">
                      <Label>{t('users.k058')}</Label>
                      <Input
                        inputMode="decimal"
                        className="tabular-nums"
                        value={editBalanceYuan}
                        onChange={(e) => setEditBalanceYuan(e.target.value)}
                      />
                    </div>
                    <div className="space-y-1.5">
                      <Label>{t('users.k059')}</Label>
                      <Input
                        inputMode="decimal"
                        className="tabular-nums"
                        value={editCommYuan}
                        onChange={(e) => setEditCommYuan(e.target.value)}
                      />
                    </div>
                  </div>

                  <div className="grid grid-cols-2 gap-2">
                    <div className="space-y-1.5">
                      <Label>{t('users.k060')}</Label>
                      <Input
                        type="number"
                        placeholder={t('users.k061')}
                        value={editCommRate}
                        onChange={(e) => setEditCommRate(e.target.value)}
                      />
                    </div>
                    <div className="space-y-1.5">
                      <Label>{t('users.k062')}</Label>
                      <Input
                        type="number"
                        placeholder={t('users.k063')}
                        value={editDiscount}
                        onChange={(e) => setEditDiscount(e.target.value)}
                      />
                    </div>
                  </div>

                  <div className="grid grid-cols-2 gap-2">
                    <div className="space-y-1.5">
                      <div className="flex items-center justify-between">
                        <Label>{t('users.k064')}</Label>
                        {editSpeedLimit ? (
                          <button
                            type="button"
                            className="text-xs text-primary hover:underline"
                            onClick={() => setEditSpeedLimit('')}
                          >
                            {t('users.k118')}
                          </button>
                        ) : null}
                      </div>
                      <Input
                        type="number"
                        min="0"
                        placeholder={t('users.k118')}
                        value={editSpeedLimit}
                        onChange={(e) => setEditSpeedLimit(e.target.value)}
                      />
                    </div>
                    <div className="space-y-1.5">
                      <div className="flex items-center justify-between">
                        <Label>{t('users.k065')}</Label>
                        {editDeviceLimit ? (
                          <button
                            type="button"
                            className="text-xs text-primary hover:underline"
                            onClick={() => setEditDeviceLimit('')}
                          >
                            {t('users.k118')}
                          </button>
                        ) : null}
                      </div>
                      <Input
                        type="number"
                        min="0"
                        placeholder={t('users.k118')}
                        value={editDeviceLimit}
                        onChange={(e) => setEditDeviceLimit(e.target.value)}
                      />
                    </div>
                  </div>

                  <div className="space-y-1.5 sm:col-span-2">
                    <Label>{t('users.k066')}</Label>
                    <Textarea
                      rows={2}
                      value={editRemarks}
                      onChange={(e) => setEditRemarks(e.target.value)}
                    />
                  </div>
                </div>

                <div className="flex flex-wrap gap-6 border-t border-border pt-4">
                  <label className="inline-flex items-center gap-2 text-xs font-medium text-danger cursor-pointer">
                    <Switch checked={editBanned} onCheckedChange={setEditBanned} />
                    <span>{t('users.k067')}</span>
                  </label>
                  <label className="inline-flex items-center gap-2 text-xs font-medium cursor-pointer">
                    <Switch checked={editIsAdmin} onCheckedChange={setEditIsAdmin} />
                    <span>{t('users.k068')}</span>
                  </label>
                  <label className="inline-flex items-center gap-2 text-xs font-medium cursor-pointer">
                    <Switch checked={editIsStaff} onCheckedChange={setEditIsStaff} />
                    <span>{t('users.k069')}</span>
                  </label>
                </div>

                <div className="flex justify-end gap-2 border-t border-border pt-4">
                  <Button type="button" variant="outline" onClick={() => setEditingUser(null)}>
                    {t('users.k091')}
                  </Button>
                  <Button
                    type="button"
                    disabled={updateUserMutation.isPending}
                    onClick={() => updateUserMutation.mutate()}
                  >
                    {t('users.k094')}
                  </Button>
                </div>
              </div>
            </>
          )}
        </DrawerContent>
      </Dialog>

      {/* Batch Generate Users Modal */}
      <Dialog open={generateOpen} onOpenChange={setGenerateOpen}>
        <DialogContent className="max-w-md" disableOverlayDismiss>
          <DialogHeader>
            <DialogTitle>{t('users.k070')}</DialogTitle>
            <DialogDescription>{t('users.k071')}</DialogDescription>
          </DialogHeader>

          <form onSubmit={(e) => void handleGenerateUsers(e)} className="space-y-4">
            <div className="grid grid-cols-2 gap-3">
              <div className="space-y-1.5">
                <Label>{t('users.k072')}</Label>
                <Input value={genPrefix} onChange={(e) => setGenPrefix(e.target.value)} />
              </div>
              <div className="space-y-1.5">
                <Label>{t('users.k073')}</Label>
                <Input required value={genSuffix} onChange={(e) => setGenSuffix(e.target.value)} />
              </div>
            </div>

            <div className="grid grid-cols-2 gap-3">
              <div className="space-y-1.5">
                <Label>{t('users.k074')}</Label>
                <Input
                  type="number"
                  min={1}
                  max={500}
                  value={genCount}
                  onChange={(e) => setGenCount(e.target.value)}
                />
              </div>
              <div className="space-y-1.5">
                <Label>{t('users.k075')}</Label>
                <Select value={genPlanId} onChange={(e) => setGenPlanId(e.target.value)}>
                  <option value="">{t('users.k055')}</option>
                  {(plansQuery.data ?? []).map((p) => (
                    <option key={p.id} value={String(p.id)}>
                      {p.name}
                    </option>
                  ))}
                </Select>
              </div>
            </div>

            <label className="flex items-center gap-2 text-xs font-medium cursor-pointer">
              <Switch checked={genDownloadCsv} onCheckedChange={setGenDownloadCsv} />
              <span>{t('users.k076')}</span>
            </label>

            <div className="flex justify-end gap-2">
              <Button type="button" variant="outline" onClick={() => setGenerateOpen(false)}>
                {t('users.k091')}
              </Button>
              <Button type="submit">{t('users.k077')}</Button>
            </div>
          </form>
        </DialogContent>
      </Dialog>

      {/* Mass Send Mail Modal */}
      <Dialog open={mailOpen} onOpenChange={setMailOpen}>
        <DialogContent className="max-w-lg" disableOverlayDismiss>
          <DialogHeader>
            <DialogTitle>{t('users.k078')}</DialogTitle>
            <DialogDescription>
              {t('users.k093', { v0: usersQuery.data?.total ?? 0 })}
            </DialogDescription>
          </DialogHeader>

          <div className="space-y-4">
            <div className="space-y-1.5">
              <Label>{t('users.k079')}</Label>
              <Input value={mailSubject} onChange={(e) => setMailSubject(e.target.value)} />
            </div>
            <div className="space-y-1.5">
              <Label>{t('users.k080')}</Label>
              <Textarea rows={5} value={mailBody} onChange={(e) => setMailBody(e.target.value)} />
            </div>
            <div className="flex justify-end gap-2">
              <Button type="button" variant="outline" onClick={() => setMailOpen(false)}>
                {t('users.k091')}
              </Button>
              <Button
                type="button"
                disabled={!mailSubject.trim() || !mailBody.trim() || sendMailMutation.isPending}
                onClick={() => sendMailMutation.mutate()}
              >
                {t('users.k092')}
              </Button>
            </div>
          </div>
        </DialogContent>
      </Dialog>
      {/* Batch Confirm Dialog */}
      <Dialog
        open={confirmAction !== null}
        onOpenChange={(open) => {
          if (!open) setConfirmAction(null);
        }}
      >
        <DialogContent className="max-w-md">
          <DialogHeader>
            <DialogTitle>
              {confirmAction?.kind === 'ban' && t('users.k081')}
              {confirmAction?.kind === 'unban' && t('users.k082')}
              {confirmAction?.kind === 'destroy' && t('users.k039')}
              {confirmAction?.kind === 'resetSecret' && t('users.k024')}
              {confirmAction?.kind === 'resetTraffic' && t('users.k026')}
            </DialogTitle>
            <DialogDescription>
              {confirmAction?.kind === 'ban' &&
                t('users.k103', { v0: confirmAction.ids.length })}
              {confirmAction?.kind === 'unban' &&
                t('users.k086', { v0: confirmAction.ids.length })}
              {confirmAction?.kind === 'destroy' &&
                (confirmAction.ids.length === 1
                  ? t('users.k083')
                  : t('users.k087', { v0: confirmAction.ids.length }))}
              {confirmAction?.kind === 'resetSecret' &&
                t('users.k088', { v0: confirmAction.ids.length })}
              {confirmAction?.kind === 'resetTraffic' &&
                t('users.k089', { v0: confirmAction.ids.length })}
            </DialogDescription>
          </DialogHeader>
          <div className="flex justify-end gap-2">
            <Button type="button" variant="outline" onClick={() => setConfirmAction(null)}>
              {t('users.k091')}
            </Button>
            <Button
              type="button"
              variant={confirmAction?.kind === 'destroy' ? 'danger' : undefined}
              disabled={batchPending}
              onClick={runConfirmAction}
            >
              {t('users.k090')}
            </Button>
          </div>
        </DialogContent>
      </Dialog>

      {/* Row action menu: the original 9 items, in the original order. */}
      {menuAnchor && (
        <div className="fixed inset-0 z-50" onClick={() => setMenuAnchor(null)}>
          <div
            className="absolute w-52 overflow-hidden rounded-xl border border-border bg-surface py-1 shadow-xl"
            style={{
              left: Math.max(8, Math.min(menuAnchor.x - 208, window.innerWidth - 216)),
              top: Math.max(8, Math.min(menuAnchor.y + 6, window.innerHeight - 380)),
            }}
            onClick={(e) => e.stopPropagation()}
          >
            <button
              type="button"
              className={MENU_ITEM_CLS}
              onClick={() => {
                const u = menuAnchor.user;
                setMenuAnchor(null);
                openEditUser(u);
              }}
            >
              {t('users.k121')}
            </button>
            <button
              type="button"
              className={MENU_ITEM_CLS}
              onClick={() => {
                const u = menuAnchor.user;
                setMenuAnchor(null);
                setAssignUser(u);
                setAssignPlanId('');
                setAssignPeriod('monthly');
                setAssignAmountYuan('');
              }}
            >
              {t('users.k122')}
            </button>
            <button
              type="button"
              className={MENU_ITEM_CLS}
              onClick={() => {
                const u = menuAnchor.user;
                setMenuAnchor(null);
                void handleCopySubscribeUrl(u);
              }}
            >
              {t('users.k123')}
            </button>
            <button
              type="button"
              className={MENU_ITEM_CLS}
              onClick={() => {
                const u = menuAnchor.user;
                setMenuAnchor(null);
                setConfirmAction({ kind: 'resetSecret', ids: [u.id] });
              }}
            >
              {t('users.k124')}
            </button>
            <button
              type="button"
              className={MENU_ITEM_CLS}
              onClick={() => {
                const u = menuAnchor.user;
                setMenuAnchor(null);
                setOrdersPage(1);
                setOrdersUser(u);
              }}
            >
              {t('users.k125')}
            </button>
            <button
              type="button"
              className={MENU_ITEM_CLS}
              onClick={() => {
                const u = menuAnchor.user;
                setMenuAnchor(null);
                setInvitesPage(1);
                setInvitesUser(u);
              }}
            >
              {t('users.k126')}
            </button>
            <button
              type="button"
              className={MENU_ITEM_CLS}
              onClick={() => {
                const u = menuAnchor.user;
                setMenuAnchor(null);
                setTrafficPage(1);
                setTrafficUser(u);
              }}
            >
              {t('users.k127')}
            </button>
            <button
              type="button"
              className={MENU_ITEM_CLS}
              onClick={() => {
                const u = menuAnchor.user;
                setMenuAnchor(null);
                setConfirmAction({ kind: 'resetTraffic', ids: [u.id] });
              }}
            >
              {t('users.k128')}
            </button>
            <button
              type="button"
              className={MENU_DANGER_CLS}
              onClick={() => {
                const u = menuAnchor.user;
                setMenuAnchor(null);
                setConfirmAction({ kind: 'destroy', ids: [u.id] });
              }}
            >
              {t('users.k129')}
            </button>
          </div>
        </div>
      )}

      {/* Assign Order Dialog */}
      <Dialog
        open={assignUser !== null}
        onOpenChange={(open) => {
          if (!open) setAssignUser(null);
        }}
      >
        <DialogContent className="max-w-md" disableOverlayDismiss>
          <DialogHeader>
            <DialogTitle>{t('users.k132')}</DialogTitle>
            <DialogDescription className="font-mono text-xs">
              {assignUser?.email}
            </DialogDescription>
          </DialogHeader>
          <div className="space-y-4">
            <div className="space-y-1.5">
              <Label>{t('users.k133')}</Label>
              <Select value={assignPlanId} onChange={(e) => setAssignPlanId(e.target.value)}>
                <option value="">{t('users.k155')}</option>
                {(plansQuery.data ?? []).map((p) => (
                  <option key={p.id} value={String(p.id)}>
                    {p.name}
                  </option>
                ))}
              </Select>
            </div>
            <div className="space-y-1.5">
              <Label>{t('users.k134')}</Label>
              <Select value={assignPeriod} onChange={(e) => setAssignPeriod(e.target.value)}>
                {ASSIGN_PERIODS.map((p) => (
                  <option key={p} value={p}>
                    {planPeriodLabel(p)}
                  </option>
                ))}
              </Select>
            </div>
            <div className="space-y-1.5">
              <Label>{t('users.k135')}</Label>
              <Input
                inputMode="decimal"
                className="tabular-nums"
                value={assignAmountYuan}
                onChange={(e) => setAssignAmountYuan(e.target.value)}
              />
            </div>
            <p className="text-xs text-secondary">{t('users.k158')}</p>
            <div className="flex justify-end gap-2">
              <Button type="button" variant="outline" onClick={() => setAssignUser(null)}>
                {t('users.k091')}
              </Button>
              <Button
                type="button"
                disabled={!assignPlanId || assignOrderMutation.isPending}
                onClick={() => assignOrderMutation.mutate()}
              >
                {t('users.k090')}
              </Button>
            </div>
          </div>
        </DialogContent>
      </Dialog>

      {/* "TA的订单" Drawer */}
      <Dialog
        open={ordersUser !== null}
        onOpenChange={(open) => {
          if (!open) setOrdersUser(null);
        }}
      >
        <DrawerContent className="max-w-2xl">
          <DialogHeader>
            <DialogTitle>{t('users.k138')}</DialogTitle>
            <DialogDescription className="font-mono text-xs">
              {ordersUser?.email}
            </DialogDescription>
          </DialogHeader>
          <div className="mt-5 space-y-3 pb-6">
            {ordersQuery.isLoading ? (
              <p className="py-8 text-center text-sm text-secondary">{t('dataTable.k001')}</p>
            ) : (ordersQuery.data?.data ?? []).length === 0 ? (
              <p className="py-8 text-center text-sm text-secondary">{t('users.k146')}</p>
            ) : (
              <table className="w-full text-left text-sm">
                <thead>
                  <tr className="border-b border-border text-xs text-secondary">
                    <th className="px-2 py-2 font-medium">{t('users.k141')}</th>
                    <th className="px-2 py-2 font-medium">{t('users.k142')}</th>
                    <th className="px-2 py-2 font-medium">{t('users.k143')}</th>
                    <th className="px-2 py-2 font-medium">{t('users.k106')}</th>
                    <th className="px-2 py-2 font-medium">{t('users.k145')}</th>
                  </tr>
                </thead>
                <tbody className="divide-y divide-border/75">
                  {(ordersQuery.data?.data ?? []).map((o) => (
                    <tr key={o.id}>
                      <td className="px-2 py-2 font-mono text-xs">{o.trade_no}</td>
                      <td className="px-2 py-2 text-xs">
                        {o.type === 5
                          ? t('orders.k048')
                          : (o.plan?.name ?? `#${o.plan_id}`)}{' '}
                        <span className="text-secondary">
                          ({o.type === 5 ? '—' : planPeriodLabel(o.period)} ·{' '}
                          {ORDER_TYPE_LABELS[o.type]
                            ? t(ORDER_TYPE_LABELS[o.type])
                            : o.type}
                          )
                        </span>
                      </td>
                      <td className="px-2 py-2 text-xs font-semibold">
                        {formatCents(o.total_amount)}
                      </td>
                      <td className="px-2 py-2 text-xs text-secondary">
                        {ORDER_STATUS_LABELS[o.status]
                          ? t(ORDER_STATUS_LABELS[o.status])
                          : o.status}
                      </td>
                      <td className="px-2 py-2 text-xs text-secondary">
                        {formatDate(o.created_at)}
                      </td>
                    </tr>
                  ))}
                </tbody>
              </table>
            )}
            <div className="flex items-center justify-between text-xs text-secondary">
              <span>{t('users.k157', { v0: ordersQuery.data?.total ?? 0 })}</span>
              <div className="flex gap-2">
                <Button
                  type="button"
                  variant="outline"
                  size="sm"
                  disabled={ordersPage <= 1}
                  onClick={() => setOrdersPage(ordersPage - 1)}
                >
                  {t('common.prevPage')}
                </Button>
                <Button
                  type="button"
                  variant="outline"
                  size="sm"
                  disabled={(ordersQuery.data?.data ?? []).length < 10}
                  onClick={() => setOrdersPage(ordersPage + 1)}
                >
                  {t('common.nextPage')}
                </Button>
              </div>
            </div>
          </div>
        </DrawerContent>
      </Dialog>

      {/* "TA的邀请" Drawer */}
      <Dialog
        open={invitesUser !== null}
        onOpenChange={(open) => {
          if (!open) setInvitesUser(null);
        }}
      >
        <DrawerContent className="max-w-2xl">
          <DialogHeader>
            <DialogTitle>{t('users.k139')}</DialogTitle>
            <DialogDescription className="font-mono text-xs">
              {invitesUser?.email}
            </DialogDescription>
          </DialogHeader>
          <div className="mt-5 space-y-3 pb-6">
            {invitesQuery.isLoading ? (
              <p className="py-8 text-center text-sm text-secondary">{t('dataTable.k001')}</p>
            ) : (invitesQuery.data?.data ?? []).length === 0 ? (
              <p className="py-8 text-center text-sm text-secondary">{t('users.k147')}</p>
            ) : (
              <table className="w-full text-left text-sm">
                <thead>
                  <tr className="border-b border-border text-xs text-secondary">
                    <th className="px-2 py-2 font-medium">{t('users.k029')}</th>
                    <th className="px-2 py-2 font-medium">{t('users.k030')}</th>
                    <th className="px-2 py-2 font-medium">{t('users.k034')}</th>
                    <th className="px-2 py-2 font-medium">{t('users.k111')}</th>
                  </tr>
                </thead>
                <tbody className="divide-y divide-border/75">
                  {(invitesQuery.data?.data ?? []).map((u) => (
                    <tr key={u.id}>
                      <td className="px-2 py-2 text-xs font-medium">{u.email}</td>
                      <td className="px-2 py-2 text-xs text-secondary">
                        {u.plan?.name ?? t('users.k031')}
                      </td>
                      <td className="px-2 py-2 text-xs text-secondary">
                        {u.expired_at ? formatDate(u.expired_at) : t('users.k035')}
                      </td>
                      <td className="px-2 py-2 text-xs text-secondary">
                        {formatDate(u.created_at)}
                      </td>
                    </tr>
                  ))}
                </tbody>
              </table>
            )}
            <div className="flex items-center justify-between text-xs text-secondary">
              <span>{t('users.k157', { v0: invitesQuery.data?.total ?? 0 })}</span>
              <div className="flex gap-2">
                <Button
                  type="button"
                  variant="outline"
                  size="sm"
                  disabled={invitesPage <= 1}
                  onClick={() => setInvitesPage(invitesPage - 1)}
                >
                  {t('common.prevPage')}
                </Button>
                <Button
                  type="button"
                  variant="outline"
                  size="sm"
                  disabled={(invitesQuery.data?.data ?? []).length < 10}
                  onClick={() => setInvitesPage(invitesPage + 1)}
                >
                  {t('common.nextPage')}
                </Button>
              </div>
            </div>
          </div>
        </DrawerContent>
      </Dialog>

      {/* "TA的流量记录" Drawer */}
      <Dialog
        open={trafficUser !== null}
        onOpenChange={(open) => {
          if (!open) setTrafficUser(null);
        }}
      >
        <DrawerContent className="max-w-2xl">
          <DialogHeader>
            <DialogTitle>{t('users.k140')}</DialogTitle>
            <DialogDescription className="font-mono text-xs">
              {trafficUser?.email}
            </DialogDescription>
          </DialogHeader>
          <div className="mt-5 space-y-3 pb-6">
            {trafficQuery.isLoading ? (
              <p className="py-8 text-center text-sm text-secondary">{t('dataTable.k001')}</p>
            ) : (trafficQuery.data?.data ?? []).length === 0 ? (
              <p className="py-8 text-center text-sm text-secondary">{t('users.k148')}</p>
            ) : (
              <table className="w-full text-left text-sm">
                <thead>
                  <tr className="border-b border-border text-xs text-secondary">
                    <th className="px-2 py-2 font-medium">{t('users.k149')}</th>
                    <th className="px-2 py-2 font-medium">{t('users.k150')}</th>
                    <th className="px-2 py-2 font-medium">{t('users.k151')}</th>
                    <th className="px-2 py-2 font-medium">{t('users.k152')}</th>
                  </tr>
                </thead>
                <tbody className="divide-y divide-border/75">
                  {(trafficQuery.data?.data ?? []).map((r) => (
                    <tr key={r.id}>
                      <td className="px-2 py-2 text-xs">{formatDate(r.record_at)}</td>
                      <td className="px-2 py-2 text-xs">{formatBytes(r.u)}</td>
                      <td className="px-2 py-2 text-xs">{formatBytes(r.d)}</td>
                      <td className="px-2 py-2 text-xs font-semibold">
                        {formatBytes(r.u + r.d)}
                      </td>
                    </tr>
                  ))}
                </tbody>
              </table>
            )}
            <div className="flex items-center justify-between text-xs text-secondary">
              <span>{t('users.k157', { v0: trafficQuery.data?.total ?? 0 })}</span>
              <div className="flex gap-2">
                <Button
                  type="button"
                  variant="outline"
                  size="sm"
                  disabled={trafficPage <= 1}
                  onClick={() => setTrafficPage(trafficPage - 1)}
                >
                  {t('common.prevPage')}
                </Button>
                <Button
                  type="button"
                  variant="outline"
                  size="sm"
                  disabled={(trafficQuery.data?.data ?? []).length < 10}
                  onClick={() => setTrafficPage(trafficPage + 1)}
                >
                  {t('common.nextPage')}
                </Button>
              </div>
            </div>
          </div>
        </DrawerContent>
      </Dialog>
    </div>
  );
}
