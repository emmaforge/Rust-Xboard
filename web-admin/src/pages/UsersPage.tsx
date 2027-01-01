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
import { type FormEvent, type ReactNode, useCallback, useEffect, useId, useLayoutEffect, useMemo, useState, useRef } from 'react';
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
  parseStrictNonNegativeInt,
  planPeriodLabel,
  unixToDateInput,
} from '@/lib/format';
import { copyTextToClipboard } from '@/lib/clipboard';
import { downloadTextFile } from '@/lib/utils';
import { useToast } from '@/providers/toast';
import { useT } from '@/i18n';
import { ASSIGN_PERIODS, assignAmount } from '@/lib/plan-prices';
import { toggleIds, withoutIds } from '@/lib/selection';
import { useActionMutex, useMutexPendingList } from '@/lib/use-action-mutex';

import { assignOrder, ORDER_STATUS_LABELS, ORDER_TYPE_LABELS, refreshOrders } from '@/api/orders';
import { LoadError } from '@/components/LoadError';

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

// Quick expiry extensions in the edit-user drawer. A still-valid expiry
// is extended from that date (renewal semantics — clicking +30 must never
// shorten a far-future expiry); an expired or empty (long-term) value
// counts from today.
const EXPIRY_QUICK_DAYS = [7, 30, 90, 180, 365] as const;

function addExpiryDays(current: string, days: number): string {
  // Round-14 C14-P2-8: base is Beijing today (UTC+8 fixed),
  // not the browser-local day; arithmetic on UTC YMD parts.
  const bj = new Date(Date.now() + 8 * 3600 * 1000);
  const todayMs = Date.UTC(bj.getUTCFullYear(), bj.getUTCMonth(), bj.getUTCDate());
  let baseMs = todayMs;
  const m = /^(\d{4})-(\d{2})-(\d{2})$/.exec(current.trim());
  if (m) {
    const parsedMs = Date.UTC(Number(m[1]), Number(m[2]) - 1, Number(m[3]));
    if (parsedMs > todayMs) baseMs = parsedMs;
  }
  const next = new Date(baseMs + days * 86400000);
  const yyyy = next.getUTCFullYear();
  const mm = String(next.getUTCMonth() + 1).padStart(2, '0');
  const dd = String(next.getUTCDate()).padStart(2, '0');
  return `${yyyy}-${mm}-${dd}`;
}

const MENU_ITEM_CLS =
  'block w-full px-3.5 py-2 text-left text-xs font-medium text-foreground hover:bg-subtle transition-colors';
const MENU_DANGER_CLS =
  'block w-full px-3.5 py-2 text-left text-xs font-medium text-danger hover:bg-subtle transition-colors';

const batchMessages = {
  ban: ['users.k019', 'users.k021'],
  unban: ['users.k020', 'users.k021'],
  destroy: ['users.k022', 'users.k023'],
  resetSecret: ['users.k024', 'users.k025'],
  resetTraffic: ['users.k026', 'users.k027'],
};

const detailPageSize = 10;

function UserHistory({ title, email, close, restoreFocus, query, page, setPage, empty, headers, children }: {
  title: string;
  email?: string;
  close: () => void;
  restoreFocus: (event: Event) => void;
  query: { data?: { total: number; data: unknown[] }; isError: boolean; isFetching: boolean; refetch: () => Promise<unknown> };
  page: number;
  setPage: (page: number) => void;
  empty: string;
  headers: string[];
  children: ReactNode;
}) {
  const t = useT();
  const { data } = query;
  return (
    <Dialog open={email !== undefined} onOpenChange={(open) => { if (!open) close(); }}>
      <DrawerContent className="max-w-2xl" onCloseAutoFocus={restoreFocus}>
        <DialogHeader>
          <DialogTitle>{title}</DialogTitle>
          <DialogDescription className="font-mono text-xs">{email}</DialogDescription>
        </DialogHeader>
        <div className="mt-5 space-y-3 pb-6">
          {query.isError ? <LoadError query={query} /> : !data ? (
            <p className="py-8 text-center text-sm text-secondary">{t('dataTable.k001')}</p>
          ) : (
            <>
              {!data.data.length ? (
                <p className="py-8 text-center text-sm text-secondary">{empty}</p>
              ) : (
                <div className="overflow-x-auto">
                  <table className="w-full text-left text-sm">
                    <thead>
                      <tr className="border-b border-border text-xs text-secondary">
                        {headers.map(key => <th key={key} className="px-2 py-2 font-medium">{t(key)}</th>)}
                      </tr>
                    </thead>
                    <tbody className="divide-y divide-border/75">{children}</tbody>
                  </table>
                </div>
              )}
            </>
          )}
          <div className="flex items-center justify-between text-xs text-secondary">
            <span>{t('users.k157', { v0: data?.total ?? '—' })}</span>
            <div className="flex gap-2">
              <Button variant="outline" size="sm" disabled={page <= 1 || query.isFetching} onClick={() => setPage(page - 1)}>
                {t('common.prevPage')}
              </Button>
              <Button variant="outline" size="sm" disabled={query.isFetching || query.isError || !data || page * detailPageSize >= data.total} onClick={() => setPage(page + 1)}>
                {t('common.nextPage')}
              </Button>
            </div>
          </div>
        </div>
      </DrawerContent>
    </Dialog>
  );
}

export function UsersPage() {
  const t = useT();
  const toast = useToast();
  const queryClient = useQueryClient();
  const fieldId = useId();
  const filterTrigger = useRef<HTMLButtonElement>(null);
  const userSearch = useRef<HTMLInputElement>(null);
  const menuPanel = useRef<HTMLDivElement>(null);
  const rowTriggerId = useRef<string>(null);
  const restoreMenuFocus = useRef(false);
  const focusRowTrigger = useCallback(() => {
    const trigger = rowTriggerId.current && document.getElementById(rowTriggerId.current);
    (trigger || userSearch.current)?.focus({ preventScroll: true });
  }, []);
  const restoreRowFocus = (event: Event) => { event.preventDefault(); focusRowTrigger(); };

  const [page, setPage] = useState(1);
  const [sorting, setSorting] = useState<SortingState>([{ id: 'id', desc: true }]);
  const [quickEmail, setQuickEmail] = useState('');
  const [appliedFilters, setAppliedFilters] = useState<Schemas['FilterItem'][]>([]);

  // Row selection: kept by stable user id, so it survives page/filter changes
  // (never silently dropped, never mis-applied to a different row).
  const [selectedIds, setSelectedIds] = useState<number[]>([]);
  // Pending batch action awaiting confirmation.
  // R3 P1-15: filtered-scope batch actions (ban/mail/export)
  // require a count confirmation — they used to fire on one click
  // with no preview of how many users the filter matched.
  const [filteredConfirm, setFilteredConfirm] = useState<null | 'ban' | 'mail' | 'export'>(null);
  const [confirmAction, setConfirmAction] = useState<null | {
    kind: keyof typeof batchMessages;
    ids: number[];
  }>(null);

  // Row action menu (single floating menu anchored to the clicked button).
  const [menuAnchor, setMenuAnchor] = useState<{
    userId: number;
    x: number;
    y: number;
  } | null>(null);

  // Assign-order dialog (original `OrderController@assign`: create a pending
  // order for the user; admin marks it paid from the order list).
  const [assignUser, setAssignUser] = useState<Schemas['AdminUserDto'] | null>(null);
  const [assignPlanId, setAssignPlanId] = useState('');
  const [assignPeriod, setAssignPeriod] = useState<string>('monthly');
  const [manualAmount, setManualAmount] = useState<string | null>(null);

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
  const [genSaving, setGenSaving] = useState(false);
  const genSavingRef = useRef(false);
  // Round-14 C14-P2-6: one mutex for every user mutation
  // (filtered ban/mail vs selected unban included).
  const userMutex = useActionMutex();
  const editSessionRef = useRef(0);
  const exportCsvRef = useRef(false);
  const [genPrefix, setGenPrefix] = useState('');
  const [genSuffix, setGenSuffix] = useState('example.com');
  const [genCount, setGenCount] = useState('1');
  const [genPlanId, setGenPlanId] = useState('');
  const [genDownloadCsv, setGenDownloadCsv] = useState(false);

  const [mailOpen, setMailOpen] = useState(false);
  const [mailSubject, setMailSubject] = useState('');
  const [mailBody, setMailBody] = useState('');

  // Round-8 C8-P2-8: filter changes reset to page 1 so the count
  // and rows always describe the same scope.
  useEffect(() => {
    setPage(1);
  }, [quickEmail, appliedFilters]);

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

  useEffect(() => {
    if (!usersQuery.isSuccess || usersQuery.isFetching) return;
    const lastPage = Math.max(1, Math.ceil(usersQuery.data.total / 15));
    if (page > lastPage) setPage(lastPage);
  }, [page, usersQuery.data, usersQuery.isFetching, usersQuery.isSuccess]);

  const invalidateUsers = () => queryClient.invalidateQueries({ queryKey: ['admin', 'users'] });

  const users = usersQuery.isError ? undefined : usersQuery.data;
  const pageUsers = useMemo(() => users?.data ?? [], [users]);
  const menuUser = menuAnchor && pageUsers.find(u => u.id === menuAnchor.userId);
  useEffect(() => {
    if (menuAnchor && !menuUser) setMenuAnchor(null);
  }, [menuAnchor, menuUser]);
  const selection = useMemo(() => new Set(selectedIds), [selectedIds]);
  const allPageSelected =
    pageUsers.length > 0 && pageUsers.every((u) => selection.has(u.id));
  const somePageSelected = pageUsers.some((u) => selection.has(u.id));

  const toggleSelect = useCallback((id: number) =>
    setSelectedIds((prev) =>
      prev.includes(id) ? prev.filter((x) => x !== id) : [...prev, id],
    ), []);

  const toggleSelectPage = useCallback(() => {
    const ids = pageUsers.map((u) => u.id);
    setSelectedIds((prev) => toggleIds(prev, ids));
  }, [pageUsers]);

  const openEditUser = (u: Schemas['AdminUserDto']) => {
    // C15-P2-3 (`round15_users_entry_guard`): no new edit
    // session while a user mutation is in flight.
    if (userMutex.pendingRef.current) return;
    rowTriggerId.current = `${fieldId}-user-${u.id}`;
    editSessionRef.current += 1;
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
    setEditSpeedLimit(u.speed_limit != null ? String(u.speed_limit) : '');
    setEditDeviceLimit(u.device_limit != null ? String(u.device_limit) : '');
    setEditRemarks(u.remarks ?? '');
    setEditBanned(u.banned);
    setEditIsAdmin(u.is_admin);
    setEditIsStaff(u.is_staff);
  };

  const updateUserMutation = useMutation({
    mutationFn: async (_session: number) => {
      if (!editingUser) throw new ApiRequestError('No user');
      // R3 P1-14 (C-M3/A3-3): dirty-only payload. The old save
      // rewrote EVERY field from the opened snapshot: quota/u/d
      // were rounded to 0.01 GiB on open (open+save silently
      // changed them), balance/commission overwrote concurrent
      // credits, and invalid numeric input became 0. Now a field
      // is sent only when it differs from the opened value, and
      // an invalid edited number aborts the save.
      const u = editingUser;
      const body: Record<string, unknown> = { id: u.id };
      const invalid = () => {
        throw new ApiRequestError(t('users.k164'));
      };
      if (editEmail.trim() !== u.email) body.email = editEmail.trim();
      // Passwords are exact: never trim (leading/trailing spaces
      // are significant and login matches exactly).
      if (editPassword) body.password = editPassword;
      const yuanField = (raw: string, cents: number, key: string) => {
        if (raw.trim() === (cents / 100).toFixed(2)) return;
        if (!/^-?\d+(\.\d{1,2})?$/.test(raw.trim())) invalid();
        body[key] = raw.trim();
        // Field-level optimistic lock: backend 409s if a
        // concurrent credit changed this balance since open.
        body[`expected_${key}_cents`] = cents;
      };
      yuanField(editBalanceYuan, u.balance_cents, 'balance');
      yuanField(editCommYuan, u.commission_balance_cents, 'commission_balance');
      const intOrNullField = (
        raw: string,
        orig: number | null | undefined,
        key: string,
      ) => {
        const origStr = orig !== null && orig !== undefined ? String(orig) : '';
        if (raw.trim() === origStr) return;
        if (raw.trim() === '') {
          body[key] = null;
          return;
        }
        const v = Number.parseInt(raw, 10);
        if (!Number.isFinite(v) || String(v) !== raw.trim()) invalid();
        body[key] = v;
      };
      // Round-14 C14-P2-9: commission_rate/discount are
      // percents, 0..100 only (negatives/>100 rejected here).
      const pctField = (
        raw: string,
        orig: number | null | undefined,
        key: string,
      ) => {
        intOrNullField(raw, orig, key);
        const v = body[key];
        if (typeof v === 'number' && (v < 0 || v > 100)) invalid();
      };
      pctField(editCommRate, u.commission_rate, 'commission_rate');
      pctField(editDiscount, u.discount, 'discount');
      const gbField = (raw: string, bytes: number, key: string) => {
        if (raw.trim() === String(bytesToGiBNumber(bytes))) return;
        if (!/^\d+(\.\d+)?$/.test(raw.trim())) invalid();
        const v = Number.parseFloat(raw);
        if (!Number.isFinite(v) || v < 0) invalid();
        const convertedBytes = giBToBytes(v);
        // Every JS safe integer also fits the backend's signed i64 byte fields.
        if (!Number.isSafeInteger(convertedBytes) || convertedBytes < 0) invalid();
        body[key] = convertedBytes;
      };
      gbField(editQuotaGb, u.transfer_enable, 'transfer_enable');
      gbField(editUploadGb, u.u, 'u');
      gbField(editDownloadGb, u.d, 'd');
      const origPlan = u.plan_id ? String(u.plan_id) : '';
      if (editPlanId !== origPlan) {
        body.plan_id = editPlanId ? Number.parseInt(editPlanId, 10) : null;
      }
      if (editExpireDate !== unixToDateInput(u.expired_at)) {
        const expiry = editExpireDate ? dateInputToUnix(editExpireDate) : null;
        if (editExpireDate && expiry === null) throw new ApiRequestError(t('users.invalidExpiry'));
        body.expired_at = expiry;
      }
      // Empty (or 0) = unlimited: explicit null clears the limit,
      // but only when the admin actually changed the field.
      const limitField = (raw: string, orig: number | null | undefined, key: string) => {
        const origStr = orig != null ? String(orig) : '';
        if (raw.trim() === origStr) return;
        // Round-11 C11-P2-1: strict parse -- parseInt truncated
        // "0.5" to 0 = unlimited, silently widening the limit.
        const v = parseStrictNonNegativeInt(raw);
        if (v === null) {
          invalid();
          return;
        }
        body[key] = v !== undefined && v > 0 ? v : null;
      };
      limitField(editSpeedLimit, u.speed_limit, 'speed_limit');
      limitField(editDeviceLimit, u.device_limit, 'device_limit');
      if (editRemarks.trim() !== (u.remarks ?? '')) {
        body.remarks = editRemarks.trim() || null;
      }
      if (editBanned !== u.banned) body.banned = editBanned;
      if (editIsAdmin !== u.is_admin) body.is_admin = editIsAdmin;
      if (editIsStaff !== u.is_staff) body.is_staff = editIsStaff;
      return unwrapEnvelope(
        await apiClient.POST('/api/v2/{secure_path}/user/update', {
          params: { path: adminPathParams() },
          body: body as never,
        }),
      );
    },
    onSuccess: (_data, session) => {
      // Round-9 C9-P1-2: only close the same open session.
      if (editSessionRef.current === session) setEditingUser(null);
      invalidateUsers();
      toast.success(t('users.k010'));
    },
    onError: (err) => {
      toast.error(err instanceof ApiRequestError ? err.message : t('users.k011'));
    },
  });

  const dismissRowMenu = useCallback(() => {
    restoreMenuFocus.current = true;
    setMenuAnchor(null);
  }, []);

  // Closing the menu can replace the row action button as its column rerenders.
  useLayoutEffect(() => {
    if (menuAnchor || !restoreMenuFocus.current) return;
    restoreMenuFocus.current = false;
    focusRowTrigger();
  }, [focusRowTrigger, menuAnchor]);

  useEffect(() => {
    if (!menuAnchor) return;
    menuPanel.current?.querySelector<HTMLButtonElement>('button:not(:disabled)')?.focus({ preventScroll: true });
    const onKey = (e: KeyboardEvent) => {
      if (e.key === 'Escape' || e.key === 'Tab') {
        e.preventDefault();
        dismissRowMenu();
      }
    };
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
  }, [dismissRowMenu, menuAnchor]);

  // Null follows the plan price as data loads. A manual edit (including
  // clearing the input) survives refetches until the selection changes.
  const assignAmountYuan = manualAmount ?? (assignPlanId
    ? assignAmount(plansQuery.data?.find((p) => String(p.id) === assignPlanId)?.prices, assignPeriod)
    : '');

  const assignOrderMutation = useMutation({
    // C16-P2-3 (`round16_dialog_input_disable`): vars snapshot
    // the assignee identity; success closes only that dialog.
    mutationFn: async (vars: {
      assignUserId: number;
      email: string;
      planId: string;
      period: string;
      amountYuan: string;
    }) => assignOrder(vars.email, vars.planId, vars.period, vars.amountYuan, t('users.k137')),
    onSettled: () => refreshOrders(queryClient),
    onSuccess: (tradeNo, vars) => {
      setAssignUser((cur) => (cur?.id === vars.assignUserId ? null : cur));
      toast.success(t('users.k136', { v0: tradeNo }));
    },
    onError: (err) => {
      toast.error(err instanceof ApiRequestError ? err.message : t('users.k137'));
    },
  });

  const handleCopySubscribeUrl = async (user: Schemas['AdminUserDto']) => {
    if (usersQuery.isFetching || usersQuery.isError || userMutex.pending) return;
    if (!user.subscribe_url?.trim()) {
      toast.error(t('users.linkUnavailable'));
      return;
    }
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
            page_size: detailPageSize,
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
            page_size: detailPageSize,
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
          body: { user_id: trafficUser.id, current: trafficPage, page_size: detailPageSize },
        }),
      );
    },
    enabled: trafficUser !== null,
  });

  const handleExportCsv = async () => {
    if (exportCsvRef.current) return;
    exportCsvRef.current = true;
    try {
      const csv = await fetchAdminAttachment('user/dumpCSV', {
        method: 'POST',
        body: { scope: 'filtered', filter: combinedFilters, sort: sortPayload },
      });
      downloadTextFile('xboard_users.csv', csv);
      toast.success(t('users.k014'));
    } catch (err) {
      toast.error(err instanceof ApiRequestError ? err.message : t('common.exportFailed'));
    } finally {
      exportCsvRef.current = false;
    }
  };

  const handleGenerateUsers = async (e: FormEvent) => {
    e.preventDefault();
    if (genSavingRef.current || userMutex.pendingRef.current) return;
    genSavingRef.current = true;
    setGenSaving(true);
    // Round-11 C11-P2-2: cleared count must error, not
    // silently generate a default batch.
    const count = parseStrictNonNegativeInt(genCount);
    if (count === null || count === undefined || count < 1) {
      toast.error(t('users.k164'));
      genSavingRef.current = false;
      setGenSaving(false);
      return;
    }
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
    } finally {
      genSavingRef.current = false;
      setGenSaving(false);
    }
  };

  const sendMailMutation = useMutation({
    // C15-P2-9 (`round15_snapshot_clear`): snapshot vars; only
    // clear/close values that did not change during flight.
    mutationFn: async (vars: { subject: string; body: string }) =>
      unwrapEnvelope(
        await apiClient.POST('/api/v2/{secure_path}/user/sendMail', {
          params: { path: adminPathParams() },
          body: {
            subject: vars.subject.trim(),
            content: vars.body.trim(),
            scope: 'filtered',
            filter: combinedFilters,
          },
        }),
      ),
    onSuccess: (data, vars) => {
      const sent = (data as unknown as { sent?: number } | null)?.sent ?? 0;
      setMailSubject((prev) => (prev === vars.subject ? '' : prev));
      setMailBody((prev) => (prev === vars.body ? '' : prev));
      if (mailSubject === vars.subject && mailBody === vars.body) setMailOpen(false);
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
    setSelectedIds((prev) => withoutIds(prev, succeededIds));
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

  const batchMutation = useMutation({
    mutationFn: async ({ kind, ids }: NonNullable<typeof confirmAction>) => {
      const params = { path: adminPathParams() };
      switch (kind) {
        case 'ban':
        case 'unban':
          return unwrapEnvelope(await apiClient.POST('/api/v2/{secure_path}/user/batchSetBanned', {
            params, body: { ids, banned: kind === 'ban' },
          }));
        case 'destroy':
          return unwrapEnvelope(await apiClient.POST('/api/v2/{secure_path}/user/batchDestroy', {
            params, body: { ids, confirm_destroy: true },
          }));
        case 'resetSecret':
          return unwrapEnvelope(await apiClient.POST('/api/v2/{secure_path}/user/batchResetSecret', {
            params, body: { ids },
          }));
        case 'resetTraffic':
          return unwrapEnvelope(await apiClient.POST('/api/v2/{secure_path}/user/batchResetTraffic', {
            params, body: { ids },
          }));
      }
    },
    onSuccess: (result, { kind }) => handleBatchResult(result, t(batchMessages[kind][0])),
    onError: (err, { kind }) =>
      toast.error(err instanceof ApiRequestError ? err.message : t(batchMessages[kind][1])),
    onSettled: invalidateUsers,
  });

  const userPending = useMutexPendingList(userMutex, 'users', [
    genSaving,
    updateUserMutation.isPending,
    assignOrderMutation.isPending,
    sendMailMutation.isPending,
    batchBanMutation.isPending,
    batchMutation.isPending,
  ]);

  // Register synchronously. A second click can arrive before React renders isPending.
  const submit = async (operation: () => Promise<unknown>) => {
    if (userPending || userMutex.pending || genSavingRef.current) return;
    userMutex.register('submit', true);
    try {
      await operation();
    } catch {
      // The mutation's onError or the global mutation cache displays the error.
    } finally {
      userMutex.register('submit', false);
    }
  };

  const runConfirmAction = () => {
    if (!confirmAction) return;
    void submit(() => {
      setConfirmAction(null);
      return batchMutation.mutateAsync(confirmAction);
    });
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
            checked={selection.has(row.original.id)}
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
            id={`${fieldId}-user-${row.original.id}`}
            aria-expanded={menuAnchor?.userId === row.original.id}
            onClick={(e) => {
              const r = e.currentTarget.getBoundingClientRect();
              rowTriggerId.current = e.currentTarget.id;
              setMenuAnchor({ userId: row.original.id, x: r.right, y: r.bottom });
            }}
          >
            <MoreHorizontal className="h-4 w-4" />
          </Button>
        ),
      },
    ],
    [
      allPageSelected,
      fieldId,
      menuAnchor,
      pageUsers,
      selection,
      somePageSelected,
      t,
      toggleSelect,
      toggleSelectPage,
    ],
  );

  const pageStats = [
    { label: t('operator.online'), value: pageUsers.filter((u) => u.online_count > 0).length, cls: '' },
    { label: t('operator.banned'), value: pageUsers.filter((u) => u.banned).length, cls: 'text-danger' },
    { label: t('operator.overDevice'), value: pageUsers.filter((u) => u.device_limit != null && u.device_limit > 0 && u.online_count > u.device_limit).length, cls: 'text-danger' },
    { label: t('operator.expiring7'), value: pageUsers.filter((u) => { const d = u.expired_at ? daysUntilExpiry(u.expired_at) : null; return d !== null && d >= 0 && d <= 7; }).length, cls: 'text-warning' },
  ];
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
          <Button type="button" variant="outline" size="sm" disabled={userPending} onClick={() => { if (!userPending) setMailOpen(true); }}>
            <Mail className="h-3.5 w-3.5" />
            <span>{t('users.k041')}</span>
          </Button>
          <Button type="button" variant="outline" size="sm" onClick={() => setFilteredConfirm('export')}>
            <Download className="h-3.5 w-3.5" />
            <span>{t('users.k042')}</span>
          </Button>
          {appliedFilters.length > 0 && (
            <Button
              type="button"
              variant="danger"
              size="sm"
              disabled={userPending}
              onClick={() => { if (!userPending) setFilteredConfirm('ban'); }}
            >
              <Ban className="h-3.5 w-3.5" />
              <span>{t('users.k043')}</span>
            </Button>
          )}
          <Button type="button" size="sm" disabled={userPending} onClick={() => { if (!userPending) setGenerateOpen(true); }}>
            <UserPlus className="h-3.5 w-3.5" />
            <span>{t('users.k044')}</span>
          </Button>
        </div>
      </div>

      <div className="grid grid-cols-2 gap-3 sm:grid-cols-4" aria-label={t('operator.thisPage')}>
        {pageStats.map((cell) => (
          <div key={cell.label} className="rounded-xl border border-border bg-surface p-4">
            <span className="text-xs text-secondary">{t('operator.thisPage')} · {cell.label}</span>
            <p className={`mt-1 text-xl font-semibold tabular-nums ${cell.value > 0 ? cell.cls : ''}`}>
              {users ? cell.value : '—'}
            </p>
          </div>
        ))}
      </div>

      {/* Search & Filter Bar */}
      <div className="flex flex-wrap items-center justify-between gap-3">
        <div className="relative w-full sm:w-72">
          <Search aria-hidden="true" className="pointer-events-none absolute top-1/2 left-3 h-4 w-4 -translate-y-1/2 text-muted" />
          <Input
            ref={userSearch}
            type="search"
            aria-label={t('users.k045')}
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
          <span className="hidden text-xs text-secondary lg:inline">{t('operator.clickRowEdit')}</span>
          {appliedFilters.length > 0 && (
            <Button
              type="button"
              variant="ghost"
              size="sm"
              onClick={() => { setAppliedFilters([]); setPage(1); }}
            >
              {t('users.k100', { v0: appliedFilters.length })}
            </Button>
          )}
          <Button
            type="button"
            variant="outline"
            size="sm"
            disabled={userPending}
            onClick={(event) => {
              if (!userPending) { filterTrigger.current = event.currentTarget; setFilterDrawerOpen(true); }
            }}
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
              disabled={userPending}
              onClick={() => setConfirmAction({ kind: 'ban', ids: selectedIds })}
            >
              <Ban className="h-3.5 w-3.5" />
              <span>{t('users.k019')}</span>
            </Button>
            <Button
              type="button"
              variant="outline"
              size="sm"
              disabled={userPending}
              onClick={() => setConfirmAction({ kind: 'unban', ids: selectedIds })}
            >
              <Ban className="h-3.5 w-3.5" />
              <span>{t('users.k020')}</span>
            </Button>
            <Button
              type="button"
              variant="outline"
              size="sm"
              disabled={userPending}
              onClick={() => setConfirmAction({ kind: 'resetTraffic', ids: selectedIds })}
            >
              <RotateCcw className="h-3.5 w-3.5" />
              <span>{t('users.k026')}</span>
            </Button>
            <Button
              type="button"
              variant="outline"
              size="sm"
              disabled={userPending}
              onClick={() => setConfirmAction({ kind: 'resetSecret', ids: selectedIds })}
            >
              <KeyRound className="h-3.5 w-3.5" />
              <span>{t('users.k024')}</span>
            </Button>
            <Button
              type="button"
              variant="danger"
              size="sm"
              disabled={userPending}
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

      {usersQuery.isError ? <LoadError query={usersQuery} /> : <DataTable
        columns={columns}
        data={pageUsers}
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
        onRowClick={openEditUser}
      />}

      {/* Advanced Filter Drawer */}
      <Dialog open={filterDrawerOpen} onOpenChange={setFilterDrawerOpen}>
        <DrawerContent className="max-w-lg" disableOverlayDismiss onCloseAutoFocus={(event) => {
          if (filterTrigger.current && !filterTrigger.current.disabled) { event.preventDefault(); filterTrigger.current.focus(); }
        }}>
          <DialogHeader>
            <DialogTitle>{t('users.k047')}</DialogTitle>
            <DialogDescription>{t('users.k048')}</DialogDescription>
          </DialogHeader>

          <div className="mt-5 space-y-3">
            {draftFilters.map((row, idx) => (
              <div key={idx} className="flex items-center gap-2">
                <Select
                  className="w-48 shrink-0"
                  aria-label={t('users.filterField', { v0: idx + 1 })}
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
                  aria-label={t('users.filterValue', { v0: idx + 1 })}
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
                    aria-label={t('users.removeFilter', { v0: idx + 1 })}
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
                  setPage(1);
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
          // Round-17 C17-P2-1: no close while save in flight.
          if (!open && !updateUserMutation.isPending) setEditingUser(null);
        }}
      >
        <DrawerContent className="max-w-xl" disableOverlayDismiss onCloseAutoFocus={restoreRowFocus}>
          {editingUser && (
            <>
              <DialogHeader>
                <DialogTitle>{t('users.k095', { v0: editingUser.id })}</DialogTitle>
                <DialogDescription className="font-mono text-xs">
                  UUID: {editingUser.uuid}
                </DialogDescription>
              </DialogHeader>

              <fieldset
                disabled={updateUserMutation.isPending}
                className="mt-5 min-w-0 space-y-4 pb-6"
              >
                <div className="grid grid-cols-1 gap-4 sm:grid-cols-2">
                  <div className="space-y-1.5">
                    <Label htmlFor={`${fieldId}-051`}>{t('users.k051')}</Label>
                    <Input id={`${fieldId}-051`} value={editEmail} onChange={(e) => setEditEmail(e.target.value)} />
                  </div>
                  <div className="space-y-1.5">
                    <Label htmlFor={`${fieldId}-052`}>{t('users.k052')}</Label>
                    <Input id={`${fieldId}-052`}
                      type="password"
                      placeholder={t('users.k053')}
                      value={editPassword}
                      onChange={(e) => setEditPassword(e.target.value)}
                    />
                  </div>

                  <div className="space-y-1.5">
                    <Label htmlFor={`${fieldId}-054`}>{t('users.k054')}</Label>
                    {plansQuery.isError && <LoadError query={plansQuery} compact />}
                    <Select id={`${fieldId}-054`} disabled={!plansQuery.isSuccess} value={editPlanId} onChange={(e) => setEditPlanId(e.target.value)}>
                      <option value="">{t('users.k055')}</option>
                      {(plansQuery.data ?? []).map((p) => (
                        <option key={p.id} value={String(p.id)}>
                          {p.name}
                        </option>
                      ))}
                    </Select>
                  </div>

                  <div className="space-y-1.5">
                    <Label htmlFor={`${fieldId}-056`}>{t('users.k056')}</Label>
                    <Input id={`${fieldId}-056`}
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
                    <Label htmlFor={`${fieldId}-057`}>{t('users.k057')}</Label>
                    <Input id={`${fieldId}-057`}
                      type="number"
                      step="0.01"
                      className="tabular-nums"
                      value={editQuotaGb}
                      onChange={(e) => setEditQuotaGb(e.target.value)}
                    />
                  </div>

                  <div className="grid grid-cols-2 gap-2">
                    <div className="space-y-1.5">
                      <Label htmlFor={`${fieldId}-153`}>{t('users.k153')}</Label>
                      <Input id={`${fieldId}-153`}
                        type="number"
                        step="0.01"
                        className="tabular-nums"
                        value={editUploadGb}
                        onChange={(e) => setEditUploadGb(e.target.value)}
                      />
                    </div>
                    <div className="space-y-1.5">
                      <Label htmlFor={`${fieldId}-154`}>{t('users.k154')}</Label>
                      <Input id={`${fieldId}-154`}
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
                      <Label htmlFor={`${fieldId}-058`}>{t('users.k058')}</Label>
                      <Input id={`${fieldId}-058`}
                        inputMode="decimal"
                        className="tabular-nums"
                        value={editBalanceYuan}
                        onChange={(e) => setEditBalanceYuan(e.target.value)}
                      />
                    </div>
                    <div className="space-y-1.5">
                      <Label htmlFor={`${fieldId}-059`}>{t('users.k059')}</Label>
                      <Input id={`${fieldId}-059`}
                        inputMode="decimal"
                        className="tabular-nums"
                        value={editCommYuan}
                        onChange={(e) => setEditCommYuan(e.target.value)}
                      />
                    </div>
                  </div>

                  <div className="grid grid-cols-2 gap-2">
                    <div className="space-y-1.5">
                      <Label htmlFor={`${fieldId}-060`}>{t('users.k060')}</Label>
                      <Input id={`${fieldId}-060`}
                        type="number"
                        placeholder={t('users.k061')}
                        value={editCommRate}
                        onChange={(e) => setEditCommRate(e.target.value)}
                      />
                    </div>
                    <div className="space-y-1.5">
                      <Label htmlFor={`${fieldId}-062`}>{t('users.k062')}</Label>
                      <Input id={`${fieldId}-062`}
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
                        <Label htmlFor={`${fieldId}-064`}>{t('users.k064')}</Label>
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
                      <Input id={`${fieldId}-064`}
                        type="number"
                        min="0"
                        placeholder={t('users.k118')}
                        value={editSpeedLimit}
                        onChange={(e) => setEditSpeedLimit(e.target.value)}
                      />
                    </div>
                    <div className="space-y-1.5">
                      <div className="flex items-center justify-between">
                        <Label htmlFor={`${fieldId}-065`}>{t('users.k065')}</Label>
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
                      <Input id={`${fieldId}-065`}
                        type="number"
                        min="0"
                        placeholder={t('users.k118')}
                        value={editDeviceLimit}
                        onChange={(e) => setEditDeviceLimit(e.target.value)}
                      />
                    </div>
                  </div>

                  <div className="space-y-1.5 sm:col-span-2">
                    <Label htmlFor={`${fieldId}-066`}>{t('users.k066')}</Label>
                    <Textarea id={`${fieldId}-066`}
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
                  <Button type="button" variant="outline" disabled={updateUserMutation.isPending} onClick={() => { if (!updateUserMutation.isPending) setEditingUser(null); }}>
                    {t('users.k091')}
                  </Button>
                  <Button
                    type="button"
                    disabled={userPending}
                    onClick={() => { void submit(() => updateUserMutation.mutateAsync(editSessionRef.current)); }}
                  >
                    {t('users.k094')}
                  </Button>
                </div>
              </fieldset>
            </>
          )}
        </DrawerContent>
      </Dialog>

      {/* Batch Generate Users Modal */}
      <Dialog
        open={generateOpen}
        onOpenChange={(open) => {
          if (!open && genSaving) return;
          setGenerateOpen(open);
        }}
      >
        <DialogContent className="max-w-md" disableOverlayDismiss>
          <DialogHeader>
            <DialogTitle>{t('users.k070')}</DialogTitle>
            <DialogDescription>{t('users.k071')}</DialogDescription>
          </DialogHeader>

          <form onSubmit={(e) => void handleGenerateUsers(e)} className="space-y-4">
            <fieldset disabled={genSaving} className="min-w-0 space-y-4">
            <div className="grid grid-cols-2 gap-3">
              <div className="space-y-1.5">
                <Label htmlFor={`${fieldId}-072`}>{t('users.k072')}</Label>
                <Input id={`${fieldId}-072`} value={genPrefix} onChange={(e) => setGenPrefix(e.target.value)} />
              </div>
              <div className="space-y-1.5">
                <Label htmlFor={`${fieldId}-073`}>{t('users.k073')}</Label>
                <Input id={`${fieldId}-073`} required value={genSuffix} onChange={(e) => setGenSuffix(e.target.value)} />
              </div>
            </div>

            <div className="grid grid-cols-2 gap-3">
              <div className="space-y-1.5">
                <Label htmlFor={`${fieldId}-074`}>{t('users.k074')}</Label>
                <Input id={`${fieldId}-074`}
                  type="number"
                  min={1}
                  max={500}
                  value={genCount}
                  onChange={(e) => setGenCount(e.target.value)}
                />
              </div>
              <div className="space-y-1.5">
                <Label htmlFor={`${fieldId}-075`}>{t('users.k075')}</Label>
                {plansQuery.isError && <LoadError query={plansQuery} compact />}
                <Select id={`${fieldId}-075`} disabled={!plansQuery.isSuccess} value={genPlanId} onChange={(e) => setGenPlanId(e.target.value)}>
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
              <Button type="button" variant="outline" disabled={genSaving} onClick={() => { if (!genSaving) setGenerateOpen(false); }}>
                {t('users.k091')}
              </Button>
              <Button type="submit" disabled={userPending}>{t('users.k077')}</Button>
            </div>
            </fieldset>
          </form>
        </DialogContent>
      </Dialog>

      {/* Mass Send Mail Modal */}
      <Dialog open={mailOpen} onOpenChange={setMailOpen}>
        <DialogContent className="max-w-lg" disableOverlayDismiss>
          <DialogHeader>
            <DialogTitle>{t('users.k078')}</DialogTitle>
            <DialogDescription>
              {t('users.k093', { v0: users?.total ?? '—' })}
            </DialogDescription>
          </DialogHeader>

          <div className="space-y-4">
            <div className="space-y-1.5">
              <Label htmlFor={`${fieldId}-079`}>{t('users.k079')}</Label>
              <Input id={`${fieldId}-079`} value={mailSubject} onChange={(e) => setMailSubject(e.target.value)} />
            </div>
            <div className="space-y-1.5">
              <Label htmlFor={`${fieldId}-080`}>{t('users.k080')}</Label>
              <Textarea id={`${fieldId}-080`} rows={5} value={mailBody} onChange={(e) => setMailBody(e.target.value)} />
            </div>
            <div className="flex justify-end gap-2">
              <Button type="button" variant="outline" onClick={() => setMailOpen(false)}>
                {t('users.k091')}
              </Button>
              <Button
                type="button"
                disabled={!mailSubject.trim() || !mailBody.trim() || userPending}
                onClick={() => setFilteredConfirm('mail')}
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
              disabled={userPending}
              onClick={runConfirmAction}
            >
              {t('users.k090')}
            </Button>
          </div>
        </DialogContent>
      </Dialog>

      {/* R3 P1-15: filtered-scope confirmation with matched count */}
      <Dialog
        open={filteredConfirm !== null}
        onOpenChange={(open) => {
          if (!open) setFilteredConfirm(null);
        }}
      >
        <DialogContent className="max-w-md">
          <DialogHeader>
            <DialogTitle>{t('users.k165')}</DialogTitle>
            <DialogDescription>
              {filteredConfirm === 'ban' &&
                t('users.k161', { v0: users?.total ?? '—' })}
              {filteredConfirm === 'export' &&
                t('users.k162', { v0: users?.total ?? '—' })}
              {filteredConfirm === 'mail' &&
                t('users.k163', { v0: users?.total ?? '—' })}
            </DialogDescription>
          </DialogHeader>
          <div className="flex justify-end gap-2">
            <Button type="button" variant="outline" onClick={() => setFilteredConfirm(null)}>
              {t('users.k091')}
            </Button>
            <Button
              type="button"
              variant={filteredConfirm === 'ban' ? 'danger' : undefined}
              disabled={userPending || usersQuery.isFetching || !users}
              onClick={() => {
                if (!users || usersQuery.isFetching) return;
                const kind = filteredConfirm;
                setFilteredConfirm(null);
                if (userPending) return;
                if (kind === 'ban') void submit(() => batchBanMutation.mutateAsync());
                else if (kind === 'export') void handleExportCsv();
                else if (kind === 'mail') void submit(() => sendMailMutation.mutateAsync({ subject: mailSubject, body: mailBody }));
              }}
            >
              {t('users.k090')}
            </Button>
          </div>
        </DialogContent>
      </Dialog>

      {/* Row action menu: the original 9 items, in the original order. */}
      {menuAnchor && menuUser && (
        <div className="fixed inset-0 z-50" onClick={dismissRowMenu}>
          <div
            ref={menuPanel}
            className="absolute max-h-[calc(100dvh-1rem)] w-52 overflow-y-auto overscroll-contain rounded-xl border border-border bg-surface py-1 shadow-xl"
            style={{
              left: Math.max(8, Math.min(menuAnchor.x - 208, window.innerWidth - 216)),
              top: Math.max(8, Math.min(menuAnchor.y + 6, window.innerHeight - 380)),
            }}
            onClick={(e) => e.stopPropagation()}
          >
            <button
              type="button"
              className={MENU_ITEM_CLS}
              disabled={userPending}
              onClick={() => {
                const u = menuUser;
                setMenuAnchor(null);
                openEditUser(u);
              }}
            >
              {t('users.k121')}
            </button>
            <button
              type="button"
              className={MENU_ITEM_CLS}
              disabled={userPending}
              onClick={() => {
                const u = menuUser;
                setMenuAnchor(null);
                setAssignUser(u);
                setAssignPlanId('');
                setAssignPeriod('monthly');
                setManualAmount(null);
              }}
            >
              {t('users.k122')}
            </button>
            <button
              type="button"
              className={MENU_ITEM_CLS}
              disabled={userPending || usersQuery.isFetching}
              onClick={() => {
                setMenuAnchor(null);
                void handleCopySubscribeUrl(menuUser);
              }}
            >
              {t('users.k123')}
            </button>
            <button
              type="button"
              className={MENU_ITEM_CLS}
              disabled={userPending}
              onClick={() => {
                const u = menuUser;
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
                const u = menuUser;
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
                const u = menuUser;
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
                const u = menuUser;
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
              disabled={userPending}
              onClick={() => {
                const u = menuUser;
                setMenuAnchor(null);
                setConfirmAction({ kind: 'resetTraffic', ids: [u.id] });
              }}
            >
              {t('users.k128')}
            </button>
            <button
              type="button"
              className={MENU_DANGER_CLS}
              disabled={userPending}
              onClick={() => {
                const u = menuUser;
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
          if (!open && !assignOrderMutation.isPending) setAssignUser(null);
        }}
      >
        <DialogContent className="max-w-md" disableOverlayDismiss onCloseAutoFocus={restoreRowFocus}>
          <DialogHeader>
            <DialogTitle>{t('users.k132')}</DialogTitle>
            <DialogDescription className="font-mono text-xs">
              {assignUser?.email}
            </DialogDescription>
          </DialogHeader>
          {/* C16-P2-3 (`round16_dialog_input_disable`): inputs are disabled while the save is in flight, so success cannot close over newer edits. */}
          <fieldset disabled={assignOrderMutation.isPending} className="space-y-4 min-w-0">
            <div className="space-y-1.5">
              <Label htmlFor={`${fieldId}-133`}>{t('users.k133')}</Label>
              {plansQuery.isError && <LoadError query={plansQuery} />}
              <Select id={`${fieldId}-133`} value={assignPlanId} onChange={(e) => { setAssignPlanId(e.target.value); setManualAmount(null); }}>
                <option value="">{t('users.k155')}</option>
                {(plansQuery.data ?? []).map((p) => (
                  <option key={p.id} value={String(p.id)}>
                    {p.name}
                  </option>
                ))}
              </Select>
            </div>
            <div className="space-y-1.5">
              <Label htmlFor={`${fieldId}-134`}>{t('users.k134')}</Label>
              <Select id={`${fieldId}-134`} value={assignPeriod} onChange={(e) => { setAssignPeriod(e.target.value); setManualAmount(null); }}>
                {ASSIGN_PERIODS.map((p) => (
                  <option key={p} value={p}>
                    {planPeriodLabel(p)}
                  </option>
                ))}
              </Select>
            </div>
            <div className="space-y-1.5">
              <Label htmlFor={`${fieldId}-135`}>{t('users.k135')}</Label>
              <Input id={`${fieldId}-135`}
                inputMode="decimal"
                className="tabular-nums"
                value={assignAmountYuan}
                onChange={(e) => setManualAmount(e.target.value)}
              />
            </div>
            <p className="text-xs text-secondary">{t('users.k158')}</p>
            <div className="flex justify-end gap-2">
              <Button type="button" variant="outline" disabled={assignOrderMutation.isPending} onClick={() => { if (!assignOrderMutation.isPending) setAssignUser(null); }}>
                {t('users.k091')}
              </Button>
              <Button
                type="button"
                disabled={!assignPlanId || userPending || plansQuery.isError}
                onClick={() => {
                  if (!assignUser || plansQuery.isError) return;
                  void submit(() => assignOrderMutation.mutateAsync({
                    assignUserId: assignUser.id,
                    email: assignUser.email,
                    planId: assignPlanId,
                    period: assignPeriod,
                    amountYuan: assignAmountYuan,
                  }));
                }}
              >
                {t('users.k090')}
              </Button>
            </div>
          </fieldset>
        </DialogContent>
      </Dialog>

      <UserHistory
        title={t('users.k138')}
        email={ordersUser?.email}
        close={() => setOrdersUser(null)}
        restoreFocus={restoreRowFocus}
        query={ordersQuery}
        page={ordersPage}
        setPage={setOrdersPage}
        empty={t('users.k146')}
        headers={['users.k141', 'users.k142', 'users.k143', 'users.k106', 'users.k145']}
      >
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
      </UserHistory>

      <UserHistory
        title={t('users.k139')}
        email={invitesUser?.email}
        close={() => setInvitesUser(null)}
        restoreFocus={restoreRowFocus}
        query={invitesQuery}
        page={invitesPage}
        setPage={setInvitesPage}
        empty={t('users.k147')}
        headers={['users.k029', 'users.k030', 'users.k034', 'users.k111']}
      >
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
      </UserHistory>

      <UserHistory
        title={t('users.k140')}
        email={trafficUser?.email}
        close={() => setTrafficUser(null)}
        restoreFocus={restoreRowFocus}
        query={trafficQuery}
        page={trafficPage}
        setPage={setTrafficPage}
        empty={t('users.k148')}
        headers={['users.k149', 'users.k150', 'users.k151', 'users.k152']}
      >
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
      </UserHistory>
    </div>
  );
}
