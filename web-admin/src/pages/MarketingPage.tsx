import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query';
import { Download, Edit3, Plus, Trash2 } from 'lucide-react';
import { type FormEvent, useMemo, useState } from 'react';
import {
  ApiRequestError,
  adminPathParams,
  apiClient,
  fetchAdminAttachment,
  type Schemas,
  unwrapEnvelope,
} from '@/api/client';
import { Button } from '@/components/ui/button';
import { Switch, Tabs, TabsContent, TabsList, TabsTrigger } from '@/components/ui/controls';
import { type ColumnDef, DataTable } from '@/components/ui/data-table';
import { DateTimeRangePicker } from '@/components/ui/datetime-range-picker';
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogHeader,
  DialogTitle,
} from '@/components/ui/dialog';
import { Input, Select } from '@/components/ui/input';
import { Label } from '@/components/ui/label';
import {
  centsToYuanString,
  dateInputToUnix,
  formatCents,
  formatDate,
  formatDateTime,
  parseYuanToCents,
  unixToDateInput,
} from '@/lib/format';
import { downloadTextFile } from '@/lib/utils';
import { useToast } from '@/providers/toast';
import { t } from '@/i18n';

export function MarketingPage() {
  const toast = useToast();
  const queryClient = useQueryClient();

  // Coupon state
  const [couponPage, setCouponPage] = useState(1);
  const [couponOpen, setCouponOpen] = useState(false);
  const [editingCoupon, setEditingCoupon] = useState<Schemas['AdminCouponDto'] | null>(null);
  const [cName, setCName] = useState('');
  const [cCode, setCCode] = useState('');
  const [cType, setCType] = useState<'1' | '2'>('1');
  const [cValueInput, setCValueInput] = useState('');
  const [cStartSec, setCStartSec] = useState<number | null>(null);
  const [cEndSec, setCEndSec] = useState<number | null>(null);
  const [cLimitUse, setCLimitUse] = useState('');
  const [cLimitPerUser, setCLimitPerUser] = useState('');
  const [cGenerateCount, setCGenerateCount] = useState('1');

  // Gift Card template form state (create + edit share one full form).
  type TplPoolRow = { kind: 'balance' | 'transfer'; value: string; weight: string };
  type TplForm = {
    name: string;
    description: string;
    type: string;
    status: boolean;
    sort: string;
    icon: string;
    themeColor: string;
    backgroundImage: string;
    balanceYuan: string;
    planId: string;
    expireDays: string;
    trafficGb: string;
    groupIds: number[];
    planIds: number[];
    requireActivePlan: boolean;
    requireNoActivePlan: boolean;
    regAfter: string;
    regBefore: string;
    minAgeDays: string;
    maxAgeDays: string;
    minBalanceYuan: string;
    maxBalanceYuan: string;
    minUsedGb: string;
    maxUsedGb: string;
    minRatioPct: string;
    minInvitees: string;
    newUserOnly: boolean;
    newUserMaxDays: string;
    paidOnly: boolean;
    requireInvite: boolean;
    maxUsePerUser: string;
    cooldownHours: string;
    maxTotalUses: string;
    festivalOn: boolean;
    festivalStart: string;
    festivalEnd: string;
    festivalBonus: string;
    pool: TplPoolRow[];
  };
  const tplFormDefaults: TplForm = {
    name: '',
    description: '',
    type: '1',
    status: true,
    sort: '0',
    icon: '',
    themeColor: '#1890ff',
    backgroundImage: '',
    balanceYuan: '10',
    planId: '',
    expireDays: '30',
    trafficGb: '50',
    groupIds: [],
    planIds: [],
    requireActivePlan: false,
    requireNoActivePlan: false,
    regAfter: '',
    regBefore: '',
    minAgeDays: '',
    maxAgeDays: '',
    minBalanceYuan: '',
    maxBalanceYuan: '',
    minUsedGb: '',
    maxUsedGb: '',
    minRatioPct: '',
    minInvitees: '',
    newUserOnly: false,
    newUserMaxDays: '7',
    paidOnly: false,
    requireInvite: false,
    maxUsePerUser: '',
    cooldownHours: '',
    maxTotalUses: '',
    festivalOn: false,
    festivalStart: '',
    festivalEnd: '',
    festivalBonus: '1',
    pool: [],
  };
  const [tplOpen, setTplOpen] = useState(false);
  const [editingTpl, setEditingTpl] = useState<Schemas['GiftCardTemplateDto'] | null>(null);
  const [tplForm, setTplForm] = useState<TplForm>(tplFormDefaults);
  const setTpl = <K extends keyof TplForm>(key: K, value: TplForm[K]) =>
    setTplForm((prev) => ({ ...prev, [key]: value }));

  const [genCodeOpen, setGenCodeOpen] = useState(false);
  const [genTplId, setGenTplId] = useState('');
  const [genCount, setGenCount] = useState('10');
  const [genPrefix, setGenPrefix] = useState('XB');
  const [genMaxUsage, setGenMaxUsage] = useState('1');
  const [genCsv, setGenCsv] = useState(false);

  const [codesPage, setCodesPage] = useState(1);

  const couponsQuery = useQuery({
    queryKey: ['admin', 'coupons', couponPage],
    queryFn: async () =>
      unwrapEnvelope(
        await apiClient.POST('/api/v2/{secure_path}/coupon/fetch', {
          params: { path: adminPathParams() },
          body: { current: couponPage, page_size: 15 },
        }),
      ),
  });

  const giftStatsQuery = useQuery({
    queryKey: ['admin', 'gift-stats'],
    queryFn: async () =>
      unwrapEnvelope(
        await apiClient.GET('/api/v2/{secure_path}/gift-card/statistics', {
          params: { path: adminPathParams() },
        }),
      ),
  });

  const templatesQuery = useQuery({
    queryKey: ['admin', 'gift-templates'],
    queryFn: async () =>
      unwrapEnvelope(
        await apiClient.GET('/api/v2/{secure_path}/gift-card/templates', {
          params: { path: adminPathParams(), query: { page: 1, per_page: 50 } },
        }),
      ),
  });

  const codesQuery = useQuery({
    queryKey: ['admin', 'gift-codes', codesPage],
    queryFn: async () =>
      unwrapEnvelope(
        await apiClient.GET('/api/v2/{secure_path}/gift-card/codes', {
          params: { path: adminPathParams(), query: { page: codesPage, per_page: 15 } },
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

  const groupsQuery = useQuery({
    queryKey: ['admin', 'server-groups'],
    queryFn: async () =>
      unwrapEnvelope(
        await apiClient.GET('/api/v2/{secure_path}/server/group/fetch', {
          params: { path: adminPathParams() },
        }),
      ),
  });

  const openCouponModal = (item: Schemas['AdminCouponDto'] | null) => {
    setEditingCoupon(item);
    const nowSec = Math.floor(Date.now() / 1000);
    // The DTO types started_at/ended_at as number|string; the picker works
    // in unix seconds, so coerce defensively (invalid -> fall back below).
    const toSec = (v: number | string | null | undefined): number | null => {
      if (v === null || v === undefined) return null;
      const n = typeof v === 'number' ? v : Number(v);
      return Number.isFinite(n) && n > 0 ? n : null;
    };
    setCName(item?.name ?? '');
    setCCode(item?.code ?? '');
    setCType(item?.type === 2 ? '2' : '1');
    setCValueInput(
      item
        ? item.type === 1
          ? centsToYuanString(item.value)
          : String(item.value)
        : '10',
    );
    setCStartSec(toSec(item?.started_at) ?? nowSec);
    setCEndSec(toSec(item?.ended_at) ?? nowSec + 30 * 86400);
    setCLimitUse(item?.limit_use ? String(item.limit_use) : '');
    setCLimitPerUser(item?.limit_use_with_user ? String(item.limit_use_with_user) : '');
    setCGenerateCount('1');
    setCouponOpen(true);
  };

  const handleSaveCoupon = async (e: FormEvent) => {
    e.preventDefault();
    const numericType = Number.parseInt(cType, 10);
    const val =
      numericType === 1
        ? (parseYuanToCents(cValueInput) ?? 0)
        : Number.parseInt(cValueInput, 10) || 0;
    const startSec = cStartSec ?? Math.floor(Date.now() / 1000);
    const endSec = cEndSec ?? startSec + 30 * 86400;
    if (endSec <= startSec) {
      toast.error(t('marketing.k146'));
      return;
    }
    const count = editingCoupon ? 1 : Number.parseInt(cGenerateCount, 10) || 1;

    const payload = {
      id: editingCoupon?.id ?? null,
      name: cName.trim(),
      code: cCode.trim() || null,
      type: numericType,
      value: val,
      started_at: startSec,
      ended_at: endSec,
      limit_use: cLimitUse.trim() ? Number.parseInt(cLimitUse, 10) : null,
      limit_use_with_user: cLimitPerUser.trim() ? Number.parseInt(cLimitPerUser, 10) : null,
      generate_count: count > 1 ? count : null,
    };

    try {
      if (count > 1) {
        const csv = await fetchAdminAttachment('coupon/generate', {
          method: 'POST',
          body: payload,
        });
        downloadTextFile('coupons_batch.csv', csv);
      } else {
        unwrapEnvelope(
          await apiClient.POST('/api/v2/{secure_path}/coupon/generate', {
            params: { path: adminPathParams() },
            body: payload,
          }),
        );
      }
      setCouponOpen(false);
      void queryClient.invalidateQueries({ queryKey: ['admin', 'coupons'] });
      toast.success(t('marketing.k001'));
    } catch (err) {
      toast.error(err instanceof ApiRequestError ? err.message : t('nodeGroups.k003'));
    }
  };

  const toggleCouponMutation = useMutation({
    mutationFn: async (id: number) =>
      unwrapEnvelope(
        await apiClient.POST('/api/v2/{secure_path}/coupon/show', {
          params: { path: adminPathParams() },
          body: { id },
        }),
      ),
    onSuccess: () => void queryClient.invalidateQueries({ queryKey: ['admin', 'coupons'] }),
  });

  const dropCouponMutation = useMutation({
    mutationFn: async (id: number) =>
      unwrapEnvelope(
        await apiClient.POST('/api/v2/{secure_path}/coupon/drop', {
          params: { path: adminPathParams() },
          body: { id },
        }),
      ),
    onSuccess: () => {
      void queryClient.invalidateQueries({ queryKey: ['admin', 'coupons'] });
      toast.success(t('marketing.k002'));
    },
  });

  const readObj = (v: unknown): Record<string, unknown> =>
    v && typeof v === 'object' && !Array.isArray(v) ? (v as Record<string, unknown>) : {};
  const readNum = (v: unknown): number | null =>
    typeof v === 'number' && Number.isFinite(v) ? v : null;
  const readBool = (v: unknown): boolean => v === true;
  const readIdList = (v: unknown): number[] =>
    Array.isArray(v) ? v.filter((x): x is number => typeof x === 'number') : [];

  const openTplModal = (tpl: Schemas['GiftCardTemplateDto'] | null) => {
    setEditingTpl(tpl);
    if (!tpl) {
      setTplForm(tplFormDefaults);
      setTplOpen(true);
      return;
    }
    const rewards = readObj(tpl.rewards);
    const conditions = readObj(tpl.conditions);
    const limits = readObj(tpl.limits);
    const special = readObj(tpl.special_config);
    const poolRaw = Array.isArray(special.random_rewards) ? special.random_rewards : [];
    const pool: TplPoolRow[] = poolRaw
      .map((row) => readObj(row))
      .filter((row) => readNum(row.weight) !== null)
      .map((row) => {
        if (readNum(row.balance) !== null) {
          return {
            kind: 'balance' as const,
            value: centsToYuanString(readNum(row.balance)),
            weight: String(readNum(row.weight)),
          };
        }
        return {
          kind: 'transfer' as const,
          value: String(readNum(row.transfer_enable) ?? ''),
          weight: String(readNum(row.weight)),
        };
      });
    const ratio = readNum(conditions.min_traffic_used_ratio);
    setTplForm({
      ...tplFormDefaults,
      name: tpl.name,
      description: tpl.description ?? '',
      type: String(tpl.type),
      status: tpl.status,
      sort: String(tpl.sort),
      icon: tpl.icon ?? '',
      themeColor: tpl.theme_color || '#1890ff',
      backgroundImage: tpl.background_image ?? '',
      balanceYuan: centsToYuanString(readNum(rewards.balance)),
      planId: readNum(rewards.plan_id) !== null ? String(readNum(rewards.plan_id)) : '',
      expireDays: String(readNum(rewards.expire_days) ?? 30),
      trafficGb: String(readNum(rewards.transfer_enable) ?? 50),
      groupIds: readIdList(conditions.group_ids),
      planIds: readIdList(conditions.plan_ids ?? conditions.allowed_plans),
      requireActivePlan: readBool(conditions.require_active_plan),
      requireNoActivePlan: readBool(conditions.require_no_active_plan),
      regAfter: unixToDateInput(readNum(conditions.registered_after)),
      regBefore: unixToDateInput(readNum(conditions.registered_before)),
      minAgeDays: readNum(conditions.min_account_age_days) !== null ? String(readNum(conditions.min_account_age_days)) : '',
      maxAgeDays: readNum(conditions.max_account_age_days) !== null ? String(readNum(conditions.max_account_age_days)) : '',
      minBalanceYuan: centsToYuanString(readNum(conditions.min_balance)),
      maxBalanceYuan: centsToYuanString(readNum(conditions.max_balance)),
      minUsedGb: readNum(conditions.min_used_traffic_gb) !== null ? String(readNum(conditions.min_used_traffic_gb)) : '',
      maxUsedGb: readNum(conditions.max_used_traffic_gb) !== null ? String(readNum(conditions.max_used_traffic_gb)) : '',
      minRatioPct: ratio !== null ? String(Math.round(ratio * 100)) : '',
      minInvitees: readNum(conditions.min_invitees) !== null ? String(readNum(conditions.min_invitees)) : '',
      newUserOnly: readBool(conditions.new_user_only),
      newUserMaxDays: String(readNum(conditions.new_user_max_days) ?? 7),
      paidOnly: readBool(conditions.paid_user_only),
      requireInvite: readBool(conditions.require_invite),
      maxUsePerUser: readNum(limits.max_use_per_user) !== null ? String(readNum(limits.max_use_per_user)) : '',
      cooldownHours: readNum(limits.cooldown_hours) !== null ? String(readNum(limits.cooldown_hours)) : '',
      maxTotalUses: readNum(limits.max_total_uses) !== null ? String(readNum(limits.max_total_uses)) : '',
      festivalOn: readNum(special.start_time) !== null || readNum(special.end_time) !== null,
      festivalStart: unixToDateInput(readNum(special.start_time)),
      festivalEnd: unixToDateInput(readNum(special.end_time)),
      festivalBonus: readNum(special.festival_bonus) !== null ? String(readNum(special.festival_bonus)) : '1',
      pool,
    });
    setTplOpen(true);
  };

  const saveTplMutation = useMutation({
    mutationFn: async () => {
      const cardType = Number.parseInt(tplForm.type, 10);
      const rewards: Record<string, unknown> = {};
      if (cardType === 1) {
        rewards.balance = parseYuanToCents(tplForm.balanceYuan) ?? 0;
      } else if (cardType === 2) {
        rewards.plan_id = Number.parseInt(tplForm.planId, 10) || 0;
        rewards.expire_days = Number.parseInt(tplForm.expireDays, 10) || 30;
      } else if (cardType === 3) {
        rewards.transfer_enable = Number.parseInt(tplForm.trafficGb, 10) || 0;
      } else {
        rewards.reset_traffic = true;
      }

      const conditions: Record<string, unknown> = {};
      if (tplForm.groupIds.length > 0) conditions.group_ids = tplForm.groupIds;
      if (tplForm.planIds.length > 0) conditions.plan_ids = tplForm.planIds;
      if (tplForm.requireActivePlan) conditions.require_active_plan = true;
      if (tplForm.requireNoActivePlan) conditions.require_no_active_plan = true;
      const regAfter = dateInputToUnix(tplForm.regAfter);
      if (regAfter !== null) conditions.registered_after = regAfter;
      const regBefore = dateInputToUnix(tplForm.regBefore);
      if (regBefore !== null) conditions.registered_before = regBefore + 86399;
      const optInt = (v: string): number | null =>
        v.trim() === '' ? null : Number.parseInt(v, 10);
      const optNum = (v: string): number | null =>
        v.trim() === '' ? null : Number.parseFloat(v);
      if (optInt(tplForm.minAgeDays) !== null) conditions.min_account_age_days = optInt(tplForm.minAgeDays);
      if (optInt(tplForm.maxAgeDays) !== null) conditions.max_account_age_days = optInt(tplForm.maxAgeDays);
      const minBal = parseYuanToCents(tplForm.minBalanceYuan);
      if (minBal !== null) conditions.min_balance = minBal;
      const maxBal = parseYuanToCents(tplForm.maxBalanceYuan);
      if (maxBal !== null) conditions.max_balance = maxBal;
      if (optNum(tplForm.minUsedGb) !== null) conditions.min_used_traffic_gb = optNum(tplForm.minUsedGb);
      if (optNum(tplForm.maxUsedGb) !== null) conditions.max_used_traffic_gb = optNum(tplForm.maxUsedGb);
      if (optNum(tplForm.minRatioPct) !== null) conditions.min_traffic_used_ratio = (optNum(tplForm.minRatioPct) ?? 0) / 100;
      if (optInt(tplForm.minInvitees) !== null) conditions.min_invitees = optInt(tplForm.minInvitees);
      if (tplForm.newUserOnly) {
        conditions.new_user_only = true;
        conditions.new_user_max_days = Number.parseInt(tplForm.newUserMaxDays, 10) || 7;
      }
      if (tplForm.paidOnly) conditions.paid_user_only = true;
      if (tplForm.requireInvite) conditions.require_invite = true;

      const limits: Record<string, unknown> = {};
      if (optInt(tplForm.maxUsePerUser) !== null) limits.max_use_per_user = optInt(tplForm.maxUsePerUser);
      if (optInt(tplForm.cooldownHours) !== null) limits.cooldown_hours = optInt(tplForm.cooldownHours);
      if (optInt(tplForm.maxTotalUses) !== null) limits.max_total_uses = optInt(tplForm.maxTotalUses);

      const specialConfig: Record<string, unknown> = {};
      if (tplForm.festivalOn) {
        const start = dateInputToUnix(tplForm.festivalStart);
        const end = dateInputToUnix(tplForm.festivalEnd);
        if (start !== null) specialConfig.start_time = start;
        if (end !== null) specialConfig.end_time = end + 86399;
        specialConfig.festival_bonus = optNum(tplForm.festivalBonus) ?? 1;
      }
      const poolRows = tplForm.pool.filter(
        (row) => row.value.trim() !== '' && Number.parseInt(row.weight, 10) > 0,
      );
      if (poolRows.length > 0) {
        specialConfig.random_rewards = poolRows.map((row) =>
          row.kind === 'balance'
            ? { weight: Number.parseInt(row.weight, 10), balance: parseYuanToCents(row.value) ?? 0 }
            : { weight: Number.parseInt(row.weight, 10), transfer_enable: Number.parseFloat(row.value) || 0 },
        );
      }

      const base = {
        name: tplForm.name.trim(),
        description: tplForm.description.trim() || null,
        type: cardType,
        status: tplForm.status,
        rewards,
        conditions: Object.keys(conditions).length > 0 ? conditions : null,
        limits: Object.keys(limits).length > 0 ? limits : null,
        special_config: Object.keys(specialConfig).length > 0 ? specialConfig : null,
        icon: tplForm.icon.trim() || null,
        background_image: tplForm.backgroundImage.trim() || null,
        theme_color: tplForm.themeColor.trim() || null,
        sort: Number.parseInt(tplForm.sort, 10) || 0,
      };
      if (editingTpl) {
        return unwrapEnvelope(
          await apiClient.POST('/api/v2/{secure_path}/gift-card/update-template', {
            params: { path: adminPathParams() },
            body: { ...base, id: editingTpl.id },
          }),
        );
      }
      return unwrapEnvelope(
        await apiClient.POST('/api/v2/{secure_path}/gift-card/create-template', {
          params: { path: adminPathParams() },
          body: base,
        }),
      );
    },
    onSuccess: () => {
      setTplOpen(false);
      setEditingTpl(null);
      void queryClient.invalidateQueries({ queryKey: ['admin', 'gift-templates'] });
      void queryClient.invalidateQueries({ queryKey: ['admin', 'gift-stats'] });
      toast.success(t('marketing.k003'));
    },
    onError: (err) => toast.error(err instanceof ApiRequestError ? err.message : t('marketing.k004')),
  });

  const deleteTplMutation = useMutation({
    mutationFn: async (id: number) =>
      unwrapEnvelope(
        await apiClient.POST('/api/v2/{secure_path}/gift-card/delete-template', {
          params: { path: adminPathParams() },
          body: { id },
        }),
      ),
    onSuccess: () => {
      void queryClient.invalidateQueries({ queryKey: ['admin', 'gift-templates'] });
      toast.success(t('marketing.k005'));
    },
  });

  const handleGenerateGiftCodes = async (e: FormEvent) => {
    e.preventDefault();
    const payload = {
      template_id: Number.parseInt(genTplId, 10),
      count: Number.parseInt(genCount, 10) || 10,
      prefix: genPrefix.trim() || null,
      max_usage: Number.parseInt(genMaxUsage, 10) || 1,
      download_csv: genCsv,
    };
    try {
      if (genCsv) {
        const csv = await fetchAdminAttachment('gift-card/generate-codes', {
          method: 'POST',
          body: payload,
        });
        downloadTextFile('gift_cards.csv', csv);
      } else {
        unwrapEnvelope(
          await apiClient.POST('/api/v2/{secure_path}/gift-card/generate-codes', {
            params: { path: adminPathParams() },
            body: payload,
          }),
        );
      }
      setGenCodeOpen(false);
      void queryClient.invalidateQueries({ queryKey: ['admin', 'gift-codes'] });
      void queryClient.invalidateQueries({ queryKey: ['admin', 'gift-templates'] });
      void queryClient.invalidateQueries({ queryKey: ['admin', 'gift-stats'] });
      toast.success(t('marketing.k006'));
    } catch (err) {
      toast.error(err instanceof ApiRequestError ? err.message : t('marketing.k007'));
    }
  };

  const deleteCodeMutation = useMutation({
    mutationFn: async (id: number) =>
      unwrapEnvelope(
        await apiClient.POST('/api/v2/{secure_path}/gift-card/delete-code', {
          params: { path: adminPathParams() },
          body: { id },
        }),
      ),
    onSuccess: () => {
      void queryClient.invalidateQueries({ queryKey: ['admin', 'gift-codes'] });
      toast.success(t('marketing.k008'));
    },
  });

  const handleExportBatchTxt = async (batchId: string) => {
    try {
      const txt = await fetchAdminAttachment('gift-card/export-codes', {
        method: 'GET',
        query: { batch_id: batchId },
      });
      downloadTextFile(`gift_cards_${batchId}.txt`, txt, 'text/plain;charset=utf-8;');
    } catch (err) {
      toast.error(err instanceof ApiRequestError ? err.message : t('common.exportFailed'));
    }
  };

  const couponColumns = useMemo<ColumnDef<Schemas['AdminCouponDto']>[]>(
    () => [
      {
        accessorKey: 'code',
        header: t('marketing.k009'),
        cell: ({ row }) => (
          <span className="font-mono text-xs font-semibold text-foreground">
            {row.original.code}
          </span>
        ),
      },
      {
        accessorKey: 'name',
        header: t('marketing.k010'),
      },
      {
        id: 'discount',
        header: t('marketing.k011'),
        cell: ({ row }) => (
          <span className="rounded bg-brand-soft px-2 py-0.5 text-xs font-semibold text-brand">
            {row.original.type === 1
              ? t('marketing.k070', { v0: formatCents(row.original.value) })
              : t('marketing.k065', { v0: row.original.value })}
          </span>
        ),
      },
      {
        id: 'validity',
        header: t('marketing.k012'),
        cell: ({ row }) => (
          <span className="text-xs text-secondary">
            {formatDate(row.original.started_at)} ~ {formatDate(row.original.ended_at)}
          </span>
        ),
      },
      {
        accessorKey: 'show',
        header: t('common.enable'),
        cell: ({ row }) => (
          <Switch
            checked={row.original.show}
            onCheckedChange={() => toggleCouponMutation.mutate(row.original.id)}
          />
        ),
      },
      {
        id: 'actions',
        header: t('common.actions'),
        cell: ({ row }) => (
          <div className="inline-flex items-center gap-1">
            <Button
              type="button"
              variant="ghost"
              size="icon"
              onClick={() => openCouponModal(row.original)}
            >
              <Edit3 className="h-3.5 w-3.5" />
            </Button>
            <Button
              type="button"
              variant="ghost"
              size="icon"
              onClick={() => dropCouponMutation.mutate(row.original.id)}
            >
              <Trash2 className="h-3.5 w-3.5 text-danger" />
            </Button>
          </div>
        ),
      },
    ],
    [dropCouponMutation, toggleCouponMutation],
  );

  const codeColumns = useMemo<ColumnDef<Schemas['GiftCardCodeDto']>[]>(
    () => [
      {
        accessorKey: 'code',
        header: t('marketing.k013'),
        cell: ({ row }) => <span className="font-mono text-xs font-semibold">{row.original.code}</span>,
      },
      {
        accessorKey: 'template_name',
        header: t('marketing.k014'),
      },
      {
        accessorKey: 'status_name',
        header: t('marketing.k015'),
        cell: ({ row }) => (
          <span className="text-xs text-secondary">
            {row.original.status_name} ({row.original.usage_count}/{row.original.max_usage})
          </span>
        ),
      },
      {
        accessorKey: 'batch_id',
        header: t('marketing.k016'),
        cell: ({ row }) =>
          row.original.batch_id ? (
            <button
              type="button"
              onClick={() => void handleExportBatchTxt(row.original.batch_id ?? '')}
              className="inline-flex items-center gap-1 font-mono text-xs text-brand hover:underline cursor-pointer"
            >
              <Download className="h-3 w-3" />
              <span>{row.original.batch_id}</span>
            </button>
          ) : (
            <span className="text-xs text-muted">—</span>
          ),
      },
      {
        accessorKey: 'created_at',
        header: t('marketing.k017'),
        cell: ({ row }) => (
          <span className="text-xs text-secondary">{formatDateTime(row.original.created_at)}</span>
        ),
      },
      {
        id: 'actions',
        header: t('common.actions'),
        cell: ({ row }) => (
          <Button
            type="button"
            variant="ghost"
            size="icon"
            onClick={() => deleteCodeMutation.mutate(row.original.id)}
          >
            <Trash2 className="h-3.5 w-3.5 text-danger" />
          </Button>
        ),
      },
    ],
    [deleteCodeMutation],
  );

  return (
    <div className="space-y-5">
      <div>
        <h1 className="text-xl font-semibold text-foreground">{t('marketing.k018')}</h1>
        <p className="text-xs text-secondary">
          {t('marketing.k069')}
        </p>
      </div>

      <Tabs defaultValue="coupons" className="space-y-5">
        <TabsList>
          <TabsTrigger value="coupons">{t('marketing.k019')}</TabsTrigger>
          <TabsTrigger value="giftcards">{t('marketing.k020')}</TabsTrigger>
        </TabsList>

        {/* Coupons Tab */}
        <TabsContent value="coupons" className="space-y-4">
          <div className="flex justify-end">
            <Button type="button" onClick={() => openCouponModal(null)}>
              <Plus className="h-4 w-4" />
              <span>{t('marketing.k021')}</span>
            </Button>
          </div>

          <DataTable
            columns={couponColumns}
            data={couponsQuery.data?.data ?? []}
            isLoading={couponsQuery.isLoading}
            pagination={{
              page: couponPage,
              pageSize: 15,
              total: couponsQuery.data?.total ?? 0,
              onPageChange: setCouponPage,
            }}
          />
        </TabsContent>

        {/* Gift Cards Tab */}
        <TabsContent value="giftcards" className="space-y-5">
          <div className="grid grid-cols-2 gap-3 sm:grid-cols-4">
            <div className="rounded-xl border border-border bg-surface p-4">
              <span className="text-xs text-secondary">{t('marketing.k022')}</span>
              <p className="mt-1 text-xl font-semibold tabular-nums">
                {giftStatsQuery.data?.total_stats.templates_count ?? 0}
              </p>
            </div>
            <div className="rounded-xl border border-border bg-surface p-4">
              <span className="text-xs text-secondary">{t('marketing.k023')}</span>
              <p className="mt-1 text-xl font-semibold tabular-nums">
                {giftStatsQuery.data?.total_stats.active_templates_count ?? 0}
              </p>
            </div>
            <div className="rounded-xl border border-border bg-surface p-4">
              <span className="text-xs text-secondary">{t('marketing.k024')}</span>
              <p className="mt-1 text-xl font-semibold tabular-nums">
                {giftStatsQuery.data?.total_stats.codes_count ?? 0}
              </p>
            </div>
            <div className="rounded-xl border border-border bg-surface p-4">
              <span className="text-xs text-secondary">{t('marketing.k025')}</span>
              <p className="mt-1 text-xl font-semibold text-brand tabular-nums">
                {giftStatsQuery.data?.total_stats.usages_count ?? 0}
              </p>
            </div>
          </div>

          {/* Templates Strip */}
          <div className="rounded-xl border border-border bg-surface p-5 space-y-4">
            <div className="flex flex-wrap items-center justify-between gap-2">
              <h2 className="text-sm font-semibold text-foreground">{t('marketing.k026')}</h2>
              <div className="flex items-center gap-2">
                <Button type="button" variant="outline" size="sm" onClick={() => openTplModal(null)}>
                  <Plus className="h-3.5 w-3.5" />
                  <span>{t('marketing.k027')}</span>
                </Button>
                <Button
                  type="button"
                  size="sm"
                  disabled={(templatesQuery.data?.data ?? []).length === 0}
                  onClick={() => {
                    const firstId = templatesQuery.data?.data[0]?.id;
                    if (firstId) setGenTplId(String(firstId));
                    setGenCodeOpen(true);
                  }}
                >
                  {t('marketing.k068')}
                </Button>
              </div>
            </div>

            <div className="grid grid-cols-1 gap-3 sm:grid-cols-2 lg:grid-cols-3">
              {(templatesQuery.data?.data ?? []).map((tpl) => {
                const rewards = readObj(tpl.rewards);
                const conditions = readObj(tpl.conditions);
                const limits = readObj(tpl.limits);
                const special = readObj(tpl.special_config);
                const rewardText =
                  tpl.type === 1
                    ? formatCents(readNum(rewards.balance) ?? 0)
                    : tpl.type === 2
                      ? `${(plansQuery.data ?? []).find((p) => p.id === readNum(rewards.plan_id))?.name ?? ''} · ${t('marketing.k098', { v0: readNum(rewards.expire_days) ?? 0 })}`
                      : tpl.type === 3
                        ? `${readNum(rewards.transfer_enable) ?? 0} GB`
                        : t('marketing.k051');
                const condLabels: string[] = [];
                if (readIdList(conditions.group_ids).length > 0) condLabels.push(t('marketing.k075'));
                if (readIdList(conditions.plan_ids ?? conditions.allowed_plans).length > 0) condLabels.push(t('marketing.k076'));
                if (readBool(conditions.require_active_plan)) condLabels.push(t('marketing.k078'));
                if (readBool(conditions.require_no_active_plan)) condLabels.push(t('marketing.k079'));
                if (readNum(conditions.registered_after) !== null || readNum(conditions.registered_before) !== null) condLabels.push(t('marketing.k080'));
                if (readNum(conditions.min_account_age_days) !== null || readNum(conditions.max_account_age_days) !== null) condLabels.push(t('marketing.k083'));
                if (readNum(conditions.min_balance) !== null || readNum(conditions.max_balance) !== null) condLabels.push(t('marketing.k086'));
                if (readNum(conditions.min_used_traffic_gb) !== null || readNum(conditions.max_used_traffic_gb) !== null || readNum(conditions.min_traffic_used_ratio) !== null) condLabels.push(t('marketing.k089'));
                if (readNum(conditions.min_invitees) !== null) condLabels.push(t('marketing.k130'));
                if (readBool(conditions.new_user_only)) condLabels.push(t('marketing.k093'));
                if (readBool(conditions.paid_user_only)) condLabels.push(t('marketing.k095'));
                if (readBool(conditions.require_invite)) condLabels.push(t('marketing.k096'));
                const limitParts: string[] = [];
                if (readNum(limits.max_use_per_user) !== null) limitParts.push(t('marketing.k099', { v0: readNum(limits.max_use_per_user) ?? 0 }));
                if (readNum(limits.cooldown_hours) !== null) limitParts.push(t('marketing.k100', { v0: readNum(limits.cooldown_hours) ?? 0 }));
                if (readNum(limits.max_total_uses) !== null) limitParts.push(t('marketing.k101', { v0: readNum(limits.max_total_uses) ?? 0 }));
                const poolCount = Array.isArray(special.random_rewards) ? special.random_rewards.length : 0;
                return (
                  <div
                    key={tpl.id}
                    className="rounded-lg border border-border bg-subtle/25 p-3.5 text-sm"
                    style={tpl.theme_color ? { borderTop: `3px solid ${tpl.theme_color}` } : undefined}
                  >
                    <div className="flex items-start justify-between gap-2">
                      <div className="min-w-0">
                        <div className="flex items-center gap-1.5 font-medium text-foreground">
                          {tpl.icon && <span>{tpl.icon}</span>}
                          <span className="truncate">{tpl.name}</span>
                          {!tpl.status && (
                            <span className="shrink-0 rounded bg-surface px-1.5 py-0.5 text-[10px] text-secondary border border-border">
                              {t('marketing.k102')}
                            </span>
                          )}
                        </div>
                        <div className="mt-0.5 text-xs text-secondary tabular-nums">
                          {t('marketing.k067', { v0: tpl.type_name, v1: tpl.used_count, v2: tpl.codes_count })}
                        </div>
                        <div className="mt-1 text-xs text-foreground tabular-nums">
                          {t('marketing.k103')}: {rewardText}
                          {poolCount > 0 && ` · ${t('marketing.k104', { v0: poolCount })}`}
                        </div>
                        {condLabels.length > 0 && (
                          <div className="mt-1 text-xs text-secondary">
                            {t('marketing.k105')}: {condLabels.join('、')}
                          </div>
                        )}
                        {limitParts.length > 0 && (
                          <div className="mt-1 text-xs text-secondary">{limitParts.join(' · ')}</div>
                        )}
                        {tpl.description && (
                          <div className="mt-1 truncate text-xs text-secondary">{tpl.description}</div>
                        )}
                      </div>
                      <div className="flex shrink-0 items-center">
                        <Button
                          type="button"
                          variant="ghost"
                          size="icon"
                          onClick={() => openTplModal(tpl)}
                        >
                          <Edit3 className="h-3.5 w-3.5" />
                        </Button>
                        <Button
                          type="button"
                          variant="ghost"
                          size="icon"
                          onClick={() => deleteTplMutation.mutate(tpl.id)}
                        >
                          <Trash2 className="h-3.5 w-3.5 text-danger" />
                        </Button>
                      </div>
                    </div>
                  </div>
                );
              })}
            </div>
          </div>

          {/* Codes Table */}
          <DataTable
            columns={codeColumns}
            data={codesQuery.data?.data ?? []}
            isLoading={codesQuery.isLoading}
            pagination={{
              page: codesPage,
              pageSize: 15,
              total: codesQuery.data?.total ?? 0,
              onPageChange: setCodesPage,
            }}
          />
        </TabsContent>
      </Tabs>

      {/* Coupon Modal */}
      <Dialog open={couponOpen} onOpenChange={setCouponOpen}>
        <DialogContent className="max-w-md" disableOverlayDismiss>
          <DialogHeader>
            <DialogTitle>{editingCoupon ? t('marketing.k028') : t('marketing.k029')}</DialogTitle>
            <DialogDescription>{t('marketing.k030')}</DialogDescription>
          </DialogHeader>

          <form onSubmit={(e) => void handleSaveCoupon(e)} className="space-y-4">
            <div className="space-y-1.5">
              <Label>{t('marketing.k010')}</Label>
              <Input required value={cName} onChange={(e) => setCName(e.target.value)} />
            </div>

            <div className="grid grid-cols-2 gap-3">
              <div className="space-y-1.5">
                <Label>{t('marketing.k031')}</Label>
                <Input
                  className="font-mono"
                  value={cCode}
                  onChange={(e) => setCCode(e.target.value)}
                />
              </div>
              {!editingCoupon && (
                <div className="space-y-1.5">
                  <Label>{t('marketing.k032')}</Label>
                  <Input
                    type="number"
                    min={1}
                    max={500}
                    value={cGenerateCount}
                    onChange={(e) => setCGenerateCount(e.target.value)}
                  />
                </div>
              )}
            </div>

            <div className="grid grid-cols-2 gap-3">
              <div className="space-y-1.5">
                <Label>{t('marketing.k033')}</Label>
                <Select
                  value={cType}
                  onChange={(e) => setCType(e.target.value as '1' | '2')}
                >
                  <option value="1">{t('marketing.k034')}</option>
                  <option value="2">{t('marketing.k035')}</option>
                </Select>
              </div>
              <div className="space-y-1.5">
                <Label>{cType === '1' ? t('marketing.k036') : t('marketing.k037')}</Label>
                <Input
                  required
                  value={cValueInput}
                  onChange={(e) => setCValueInput(e.target.value)}
                />
              </div>
            </div>

            <div className="space-y-1.5">
              <Label>{t('marketing.k142')}</Label>
              <DateTimeRangePicker
                value={{ start: cStartSec, end: cEndSec }}
                onChange={({ start, end }) => {
                  setCStartSec(start);
                  setCEndSec(end);
                }}
              />
            </div>

            <div className="grid grid-cols-2 gap-3">
              <div className="space-y-1.5">
                <Label>{t('marketing.k040')}</Label>
                <Input
                  type="number"
                  value={cLimitUse}
                  onChange={(e) => setCLimitUse(e.target.value)}
                />
              </div>
              <div className="space-y-1.5">
                <Label>{t('marketing.k041')}</Label>
                <Input
                  type="number"
                  value={cLimitPerUser}
                  onChange={(e) => setCLimitPerUser(e.target.value)}
                />
              </div>
            </div>

            <div className="flex justify-end gap-2">
              <Button type="button" variant="outline" onClick={() => setCouponOpen(false)}>
                {t('users.k091')}
              </Button>
              <Button type="submit">{t('marketing.k042')}</Button>
            </div>
          </form>
        </DialogContent>
      </Dialog>

      {/* Create Gift Card Template Modal */}
      <Dialog open={tplOpen} onOpenChange={setTplOpen}>
        <DialogContent className="max-w-2xl max-h-[85vh] overflow-y-auto" disableOverlayDismiss>
          <DialogHeader>
            <DialogTitle>
              {editingTpl ? t('marketing.k106') : t('marketing.k043')}
            </DialogTitle>
            <DialogDescription>{t('marketing.k044')}</DialogDescription>
          </DialogHeader>

          <div className="space-y-5">
            {/* Basic */}
            <section className="space-y-3">
              <h3 className="text-sm font-semibold text-foreground">{t('marketing.k107')}</h3>
              <div className="grid grid-cols-2 gap-3">
                <div className="space-y-1.5">
                  <Label>{t('marketing.k045')}</Label>
                  <Input
                    placeholder={t('marketing.k046')}
                    value={tplForm.name}
                    onChange={(e) => setTpl('name', e.target.value)}
                  />
                </div>
                <div className="space-y-1.5">
                  <Label>{t('marketing.k108')}</Label>
                  <Input
                    type="number"
                    min={0}
                    value={tplForm.sort}
                    onChange={(e) => setTpl('sort', e.target.value)}
                  />
                </div>
              </div>
              <div className="space-y-1.5">
                <Label>{t('marketing.k109')}</Label>
                <Input
                  placeholder={t('marketing.k110')}
                  value={tplForm.description}
                  onChange={(e) => setTpl('description', e.target.value)}
                />
              </div>
              <div className="grid grid-cols-2 gap-3">
                <div className="space-y-1.5">
                  <Label>{t('marketing.k047')}</Label>
                  <Select value={tplForm.type} onChange={(e) => setTpl('type', e.target.value)}>
                    <option value="1">{t('marketing.k048')}</option>
                    <option value="2">{t('marketing.k049')}</option>
                    <option value="3">{t('marketing.k050')}</option>
                    <option value="4">{t('marketing.k051')}</option>
                  </Select>
                </div>
                <div className="space-y-1.5">
                  <Label>{t('marketing.k111')}</Label>
                  <div className="flex h-9 items-center gap-2">
                    <Switch
                      checked={tplForm.status}
                      onCheckedChange={(v) => setTpl('status', v)}
                    />
                    <span className="text-xs text-secondary">
                      {tplForm.status ? t('marketing.k112') : t('marketing.k102')}
                    </span>
                  </div>
                </div>
              </div>
              <div className="grid grid-cols-3 gap-3">
                <div className="space-y-1.5">
                  <Label>{t('marketing.k113')}</Label>
                  <Input
                    placeholder={t('marketing.k114')}
                    value={tplForm.icon}
                    onChange={(e) => setTpl('icon', e.target.value)}
                  />
                </div>
                <div className="space-y-1.5">
                  <Label>{t('marketing.k115')}</Label>
                  <div className="flex items-center gap-2">
                    <input
                      type="color"
                      value={/^#[0-9a-fA-F]{6}$/.test(tplForm.themeColor) ? tplForm.themeColor : '#1890ff'}
                      onChange={(e) => setTpl('themeColor', e.target.value)}
                      className="h-9 w-9 shrink-0 cursor-pointer rounded border border-border bg-surface"
                    />
                    <Input
                      value={tplForm.themeColor}
                      onChange={(e) => setTpl('themeColor', e.target.value)}
                    />
                  </div>
                </div>
                <div className="space-y-1.5">
                  <Label>{t('marketing.k116')}</Label>
                  <Input
                    placeholder="https://…"
                    value={tplForm.backgroundImage}
                    onChange={(e) => setTpl('backgroundImage', e.target.value)}
                  />
                </div>
              </div>
            </section>

            {/* Rewards */}
            <section className="space-y-3 border-t border-border pt-4">
              <h3 className="text-sm font-semibold text-foreground">{t('marketing.k117')}</h3>
              {tplForm.type === '1' && (
                <div className="space-y-1.5">
                  <Label>{t('marketing.k052')}</Label>
                  <Input
                    value={tplForm.balanceYuan}
                    onChange={(e) => setTpl('balanceYuan', e.target.value)}
                  />
                </div>
              )}
              {tplForm.type === '2' && (
                <div className="grid grid-cols-2 gap-3">
                  <div className="space-y-1.5">
                    <Label>{t('marketing.k053')}</Label>
                    <Select value={tplForm.planId} onChange={(e) => setTpl('planId', e.target.value)}>
                      <option value="">{t('marketing.k054')}</option>
                      {(plansQuery.data ?? []).map((p) => (
                        <option key={p.id} value={String(p.id)}>
                          {p.name}
                        </option>
                      ))}
                    </Select>
                  </div>
                  <div className="space-y-1.5">
                    <Label>{t('marketing.k055')}</Label>
                    <Input
                      type="number"
                      value={tplForm.expireDays}
                      onChange={(e) => setTpl('expireDays', e.target.value)}
                    />
                  </div>
                </div>
              )}
              {tplForm.type === '3' && (
                <div className="space-y-3">
                  <div className="space-y-1.5">
                    <Label>{t('marketing.k056')}</Label>
                    <Input
                      type="number"
                      value={tplForm.trafficGb}
                      onChange={(e) => setTpl('trafficGb', e.target.value)}
                    />
                    <p className="text-xs text-secondary">{t('marketing.k118')}</p>
                  </div>
                  <div className="space-y-2">
                    <Label>{t('marketing.k119')}</Label>
                    <p className="text-xs text-secondary">{t('marketing.k120')}</p>
                    {tplForm.pool.map((row, idx) => (
                      <div key={idx} className="flex items-center gap-2">
                        <Select
                          value={row.kind}
                          onChange={(e) =>
                            setTpl(
                              'pool',
                              tplForm.pool.map((r, i) =>
                                i === idx
                                  ? { ...r, kind: e.target.value as 'balance' | 'transfer' }
                                  : r,
                              ),
                            )
                          }
                        >
                          <option value="balance">{t('marketing.k121')}</option>
                          <option value="transfer">{t('marketing.k122')}</option>
                        </Select>
                        <Input
                          type="number"
                          placeholder={t('marketing.k123')}
                          value={row.value}
                          onChange={(e) =>
                            setTpl(
                              'pool',
                              tplForm.pool.map((r, i) => (i === idx ? { ...r, value: e.target.value } : r)),
                            )
                          }
                        />
                        <Input
                          type="number"
                          placeholder={t('marketing.k124')}
                          value={row.weight}
                          onChange={(e) =>
                            setTpl(
                              'pool',
                              tplForm.pool.map((r, i) => (i === idx ? { ...r, weight: e.target.value } : r)),
                            )
                          }
                        />
                        <Button
                          type="button"
                          variant="ghost"
                          size="icon"
                          onClick={() => setTpl('pool', tplForm.pool.filter((_, i) => i !== idx))}
                        >
                          <Trash2 className="h-3.5 w-3.5 text-danger" />
                        </Button>
                      </div>
                    ))}
                    <Button
                      type="button"
                      variant="outline"
                      size="sm"
                      onClick={() =>
                        setTpl('pool', [...tplForm.pool, { kind: 'balance', value: '', weight: '1' }])
                      }
                    >
                      <Plus className="h-3.5 w-3.5" />
                      <span>{t('marketing.k125')}</span>
                    </Button>
                  </div>
                </div>
              )}
              {tplForm.type === '4' && (
                <p className="text-xs text-secondary">{t('marketing.k126')}</p>
              )}
            </section>

            {/* Conditions */}
            <section className="space-y-3 border-t border-border pt-4">
              <h3 className="text-sm font-semibold text-foreground">{t('marketing.k127')}</h3>
              <p className="text-xs text-secondary">{t('marketing.k128')}</p>
              <div className="space-y-1.5">
                <Label>{t('marketing.k075')}</Label>
                <div className="flex flex-wrap gap-2">
                  {(groupsQuery.data ?? []).map((g) => (
                    <label key={g.id} className="flex cursor-pointer items-center gap-1.5 rounded-md border border-border px-2.5 py-1.5 text-xs">
                      <input
                        type="checkbox"
                        checked={tplForm.groupIds.includes(g.id)}
                        onChange={(e) =>
                          setTpl(
                            'groupIds',
                            e.target.checked
                              ? [...tplForm.groupIds, g.id]
                              : tplForm.groupIds.filter((id) => id !== g.id),
                          )
                        }
                      />
                      {g.name}
                    </label>
                  ))}
                  {(groupsQuery.data ?? []).length === 0 && (
                    <span className="text-xs text-secondary">{t('marketing.k129')}</span>
                  )}
                </div>
              </div>
              <div className="space-y-1.5">
                <Label>{t('marketing.k076')}</Label>
                <div className="flex flex-wrap gap-2">
                  {(plansQuery.data ?? []).map((p) => (
                    <label key={p.id} className="flex cursor-pointer items-center gap-1.5 rounded-md border border-border px-2.5 py-1.5 text-xs">
                      <input
                        type="checkbox"
                        checked={tplForm.planIds.includes(p.id)}
                        onChange={(e) =>
                          setTpl(
                            'planIds',
                            e.target.checked
                              ? [...tplForm.planIds, p.id]
                              : tplForm.planIds.filter((id) => id !== p.id),
                          )
                        }
                      />
                      {p.name}
                    </label>
                  ))}
                </div>
              </div>
              <div className="grid grid-cols-2 gap-3">
                <label className="flex items-center gap-2 text-sm">
                  <Switch
                    checked={tplForm.requireActivePlan}
                    onCheckedChange={(v) => {
                      setTpl('requireActivePlan', v);
                      if (v) setTpl('requireNoActivePlan', false);
                    }}
                  />
                  {t('marketing.k078')}
                </label>
                <label className="flex items-center gap-2 text-sm">
                  <Switch
                    checked={tplForm.requireNoActivePlan}
                    onCheckedChange={(v) => {
                      setTpl('requireNoActivePlan', v);
                      if (v) setTpl('requireActivePlan', false);
                    }}
                  />
                  {t('marketing.k079')}
                </label>
              </div>
              <div className="grid grid-cols-2 gap-3">
                <div className="space-y-1.5">
                  <Label>{t('marketing.k080')}</Label>
                  <Input
                    type="date"
                    value={tplForm.regAfter}
                    onChange={(e) => setTpl('regAfter', e.target.value)}
                  />
                </div>
                <div className="space-y-1.5">
                  <Label>{t('marketing.k081')}</Label>
                  <Input
                    type="date"
                    value={tplForm.regBefore}
                    onChange={(e) => setTpl('regBefore', e.target.value)}
                  />
                </div>
                <div className="space-y-1.5">
                  <Label>{t('marketing.k083')}</Label>
                  <Input
                    type="number"
                    min={0}
                    placeholder={t('marketing.k084')}
                    value={tplForm.minAgeDays}
                    onChange={(e) => setTpl('minAgeDays', e.target.value)}
                  />
                </div>
                <div className="space-y-1.5">
                  <Label>{t('marketing.k085')}</Label>
                  <Input
                    type="number"
                    min={0}
                    placeholder={t('marketing.k084')}
                    value={tplForm.maxAgeDays}
                    onChange={(e) => setTpl('maxAgeDays', e.target.value)}
                  />
                </div>
                <div className="space-y-1.5">
                  <Label>{t('marketing.k086')}</Label>
                  <Input
                    placeholder={t('marketing.k087')}
                    value={tplForm.minBalanceYuan}
                    onChange={(e) => setTpl('minBalanceYuan', e.target.value)}
                  />
                </div>
                <div className="space-y-1.5">
                  <Label>{t('marketing.k088')}</Label>
                  <Input
                    placeholder={t('marketing.k087')}
                    value={tplForm.maxBalanceYuan}
                    onChange={(e) => setTpl('maxBalanceYuan', e.target.value)}
                  />
                </div>
                <div className="space-y-1.5">
                  <Label>{t('marketing.k089')}</Label>
                  <Input
                    type="number"
                    min={0}
                    step="any"
                    placeholder={t('marketing.k090')}
                    value={tplForm.minUsedGb}
                    onChange={(e) => setTpl('minUsedGb', e.target.value)}
                  />
                </div>
                <div className="space-y-1.5">
                  <Label>{t('marketing.k091')}</Label>
                  <Input
                    type="number"
                    min={0}
                    step="any"
                    placeholder={t('marketing.k090')}
                    value={tplForm.maxUsedGb}
                    onChange={(e) => setTpl('maxUsedGb', e.target.value)}
                  />
                </div>
                <div className="space-y-1.5">
                  <Label>{t('marketing.k092')}</Label>
                  <Input
                    type="number"
                    min={0}
                    placeholder={t('marketing.k090')}
                    value={tplForm.minRatioPct}
                    onChange={(e) => setTpl('minRatioPct', e.target.value)}
                  />
                </div>
                <div className="space-y-1.5">
                  <Label>{t('marketing.k130')}</Label>
                  <Input
                    type="number"
                    min={1}
                    placeholder={t('marketing.k131')}
                    value={tplForm.minInvitees}
                    onChange={(e) => setTpl('minInvitees', e.target.value)}
                  />
                </div>
              </div>
              <div className="space-y-2">
                <label className="flex items-center gap-2 text-sm">
                  <Switch
                    checked={tplForm.newUserOnly}
                    onCheckedChange={(v) => setTpl('newUserOnly', v)}
                  />
                  {t('marketing.k093')}
                </label>
                {tplForm.newUserOnly && (
                  <div className="w-40 space-y-1.5">
                    <Label>{t('marketing.k094')}</Label>
                    <Input
                      type="number"
                      min={1}
                      value={tplForm.newUserMaxDays}
                      onChange={(e) => setTpl('newUserMaxDays', e.target.value)}
                    />
                  </div>
                )}
                <label className="flex items-center gap-2 text-sm">
                  <Switch checked={tplForm.paidOnly} onCheckedChange={(v) => setTpl('paidOnly', v)} />
                  {t('marketing.k095')}
                </label>
                <label className="flex items-center gap-2 text-sm">
                  <Switch
                    checked={tplForm.requireInvite}
                    onCheckedChange={(v) => setTpl('requireInvite', v)}
                  />
                  {t('marketing.k096')}
                </label>
              </div>
            </section>

            {/* Limits */}
            <section className="space-y-3 border-t border-border pt-4">
              <h3 className="text-sm font-semibold text-foreground">{t('marketing.k132')}</h3>
              <div className="grid grid-cols-3 gap-3">
                <div className="space-y-1.5">
                  <Label>{t('marketing.k133')}</Label>
                  <Input
                    type="number"
                    min={0}
                    placeholder={t('marketing.k134')}
                    value={tplForm.maxUsePerUser}
                    onChange={(e) => setTpl('maxUsePerUser', e.target.value)}
                  />
                </div>
                <div className="space-y-1.5">
                  <Label>{t('marketing.k135')}</Label>
                  <Input
                    type="number"
                    min={0}
                    placeholder={t('marketing.k134')}
                    value={tplForm.cooldownHours}
                    onChange={(e) => setTpl('cooldownHours', e.target.value)}
                  />
                </div>
                <div className="space-y-1.5">
                  <Label>{t('marketing.k136')}</Label>
                  <Input
                    type="number"
                    min={0}
                    placeholder={t('marketing.k134')}
                    value={tplForm.maxTotalUses}
                    onChange={(e) => setTpl('maxTotalUses', e.target.value)}
                  />
                </div>
              </div>
            </section>

            {/* Festival */}
            <section className="space-y-3 border-t border-border pt-4">
              <h3 className="text-sm font-semibold text-foreground">{t('marketing.k137')}</h3>
              <label className="flex items-center gap-2 text-sm">
                <Switch
                  checked={tplForm.festivalOn}
                  onCheckedChange={(v) => setTpl('festivalOn', v)}
                />
                {t('marketing.k138')}
              </label>
              {tplForm.festivalOn && (
                <div className="grid grid-cols-3 gap-3">
                  <div className="space-y-1.5">
                    <Label>{t('marketing.k139')}</Label>
                    <Input
                      type="date"
                      value={tplForm.festivalStart}
                      onChange={(e) => setTpl('festivalStart', e.target.value)}
                    />
                  </div>
                  <div className="space-y-1.5">
                    <Label>{t('marketing.k140')}</Label>
                    <Input
                      type="date"
                      value={tplForm.festivalEnd}
                      onChange={(e) => setTpl('festivalEnd', e.target.value)}
                    />
                  </div>
                  <div className="space-y-1.5">
                    <Label>{t('marketing.k141')}</Label>
                    <Input
                      type="number"
                      min={0}
                      step="any"
                      value={tplForm.festivalBonus}
                      onChange={(e) => setTpl('festivalBonus', e.target.value)}
                    />
                  </div>
                </div>
              )}
            </section>

            <div className="flex justify-end gap-2 border-t border-border pt-4">
              <Button type="button" variant="outline" onClick={() => setTplOpen(false)}>
                {t('users.k091')}
              </Button>
              <Button
                type="button"
                disabled={!tplForm.name.trim() || saveTplMutation.isPending}
                onClick={() => saveTplMutation.mutate()}
              >
                {t('marketing.k066')}
              </Button>
            </div>
          </div>
        </DialogContent>
      </Dialog>

      {/* Generate Gift Card Codes Modal */}
      <Dialog open={genCodeOpen} onOpenChange={setGenCodeOpen}>
        <DialogContent className="max-w-md" disableOverlayDismiss>
          <DialogHeader>
            <DialogTitle>{t('marketing.k057')}</DialogTitle>
            <DialogDescription>{t('marketing.k058')}</DialogDescription>
          </DialogHeader>

          <form onSubmit={(e) => void handleGenerateGiftCodes(e)} className="space-y-4">
            <div className="space-y-1.5">
              <Label>{t('marketing.k059')}</Label>
              <Select value={genTplId} onChange={(e) => setGenTplId(e.target.value)}>
                {(templatesQuery.data?.data ?? []).map((t) => (
                  <option key={t.id} value={String(t.id)}>
                    {t.name}
                  </option>
                ))}
              </Select>
            </div>

            <div className="grid grid-cols-3 gap-2">
              <div className="space-y-1.5">
                <Label>{t('marketing.k060')}</Label>
                <Input
                  type="number"
                  min={1}
                  max={1000}
                  value={genCount}
                  onChange={(e) => setGenCount(e.target.value)}
                />
              </div>
              <div className="space-y-1.5">
                <Label>{t('marketing.k061')}</Label>
                <Input value={genPrefix} onChange={(e) => setGenPrefix(e.target.value)} />
              </div>
              <div className="space-y-1.5">
                <Label>{t('marketing.k062')}</Label>
                <Input
                  type="number"
                  min={1}
                  value={genMaxUsage}
                  onChange={(e) => setGenMaxUsage(e.target.value)}
                />
              </div>
            </div>

            <label className="flex items-center gap-2 text-xs font-medium cursor-pointer">
              <Switch checked={genCsv} onCheckedChange={setGenCsv} />
              <span>{t('marketing.k063')}</span>
            </label>

            <div className="flex justify-end gap-2">
              <Button type="button" variant="outline" onClick={() => setGenCodeOpen(false)}>
                {t('users.k091')}
              </Button>
              <Button type="submit">{t('marketing.k064')}</Button>
            </div>
          </form>
        </DialogContent>
      </Dialog>
    </div>
  );
}
