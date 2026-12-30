import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query';
import { Download, Edit3, Plus, Trash2 } from 'lucide-react';
import { type FormEvent, useMemo, useRef, useState } from 'react';
import {
  ApiRequestError,
  adminPathParams,
  apiClient,
  fetchAdminAttachment,
  type Schemas,
  unwrapEnvelope,
} from '@/api/client';
import { Button } from '@/components/ui/button';
import { PageHero } from '@/components/layout/PageHero';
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
  dateInputStartToUnix,
  dateInputToUnix,
  formatCents,
  formatDate,
  formatDateTime,
  parseStrictNonNegativeInt,
  parseYuanToCents,
  unixToDateInput,
} from '@/lib/format';
import { downloadTextFile } from '@/lib/utils';
import { useToast } from '@/providers/toast';
import { t } from '@/i18n';
import { useActionMutex, useMutexPendingList } from '@/lib/use-action-mutex';

export function MarketingPage() {
  const toast = useToast();
  const queryClient = useQueryClient();

  // Coupon state
  const [couponPage, setCouponPage] = useState(1);
  const [couponOpen, setCouponOpen] = useState(false);
  // Round-8 C8-P1-1: bare-async submit guards (double-click minted
  // duplicate coupon/gift-code batches).
  const [couponSaving, setCouponSaving] = useState(false);
  const couponSavingRef = useRef(false);
  // Round-14 C14-P2-6: two mutexes -- coupons and gift cards
  // are independent resources.
  const couponMutex = useActionMutex();
  const giftMutex = useActionMutex();
  const tplSessionRef = useRef(0);
  const [giftGenSaving, setGiftGenSaving] = useState(false);
  const giftGenSavingRef = useRef(false);
  const exportBatchRef = useRef(false);
  const [editingCoupon, setEditingCoupon] = useState<Schemas['AdminCouponDto'] | null>(null);
  const [cName, setCName] = useState('');
  const [cCode, setCCode] = useState('');
  const [cType, setCType] = useState<string>('1');
  const [cValueInput, setCValueInput] = useState('');
  const [cStartSec, setCStartSec] = useState<number | null>(null);
  const [cEndSec, setCEndSec] = useState<number | null>(null);
  const [cLimitUse, setCLimitUse] = useState('');
  const [cLimitPerUser, setCLimitPerUser] = useState('');
  const [cGenerateCount, setCGenerateCount] = useState('1');

  // Gift Card template form state (create + edit share one full form).
  type TplPoolRow = { kind: 'balance' | 'transfer'; value: string; weight: string; unknown?: Record<string, unknown>; raw?: unknown };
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
    themeColor: '#2459c9',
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
  // Round-25 (`round25_gift_untouched_carry`): initial
  // form snapshot so untouched fields carry stored raw
  // values (false/'yes' bools, string numbers, bad pool
  // rows, festival/new-user keys) instead of collapsing.
  const tplInitialRef = useRef<TplForm | null>(null);
  const couponInitialRef = useRef<{
    type: string; value: string; limitUse: string; limitPerUser: string;
  } | null>(null);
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
    if (couponMutex.pendingRef.current) return;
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
    // Round-24 form4: unknown coupon type echoes verbatim,
    // never silently normalized to type 1 (value would be
    // reinterpreted as money).
    setCType(item ? String(item.type) : '1');
    setCValueInput(
      item
        ? item.type === 1
          ? centsToYuanString(item.value)
          : String(item.value)
        : '10',
    );
    setCStartSec(toSec(item?.started_at) ?? nowSec);
    setCEndSec(toSec(item?.ended_at) ?? nowSec + 30 * 86400);
    setCLimitUse(item?.limit_use != null ? String(item.limit_use) : '');
    setCLimitPerUser(item?.limit_use_with_user != null ? String(item.limit_use_with_user) : '');
    setCGenerateCount('1');
    couponInitialRef.current = item
      ? {
          type: String(item.type),
          value:
            item.type === 1
              ? centsToYuanString(item.value)
              : String(item.value),
          limitUse: item.limit_use != null ? String(item.limit_use) : '',
          limitPerUser:
            item.limit_use_with_user != null
              ? String(item.limit_use_with_user)
              : '',
        }
      : null;
    setCouponOpen(true);
  };

  const handleSaveCoupon = async (e: FormEvent) => {
    e.preventDefault();
    if (couponSavingRef.current || couponMutex.pendingRef.current) return;
    const numericType = Number.parseInt(cType, 10);
    // Round-9 C9-P1-3: strict money/percent/limit parsing --
    // invalid input must error, never silently become 0/null.
    const unknownTypeUnchanged =
      editingCoupon !== null &&
      numericType === editingCoupon.type &&
      numericType !== 1 &&
      numericType !== 2 &&
      cValueInput === String(editingCoupon.value);
    // Round-25: untouched out-of-range stored value/limits
    // (0 limit, value<=0, percent>100) carry back instead
    // of blocking a rename; edited values validate loud.
    const couponInit = couponInitialRef.current;
    const valueUntouched =
      editingCoupon !== null &&
      couponInit !== null &&
      cType === couponInit.type &&
      cValueInput === couponInit.value;
    const val = unknownTypeUnchanged || valueUntouched
      ? editingCoupon!.value
      : numericType === 1
        ? parseYuanToCents(cValueInput)
        : (parseStrictNonNegativeInt(cValueInput) ?? null);
    if (
      val === null ||
      !Number.isInteger(val) ||
      (!unknownTypeUnchanged &&
        !valueUntouched &&
        (numericType === 1 ? val <= 0 : val < 1 || val > 100))
    ) {
      toast.error(t('marketing.k146'));
      return;
    }
    const parseLimit = (raw: string): number | null | undefined => {
      const n = parseStrictNonNegativeInt(raw);
      // Round-14 C14-P2-9: 0 builds an unusable coupon; empty
      // stays null (unlimited), 0 errors.
      return n === undefined ? null : n === null || n === 0 ? undefined : n;
    };
    const limitUse =
      editingCoupon && couponInit && cLimitUse === couponInit.limitUse
        ? editingCoupon.limit_use
        : parseLimit(cLimitUse);
    const limitPerUser =
      editingCoupon && couponInit && cLimitPerUser === couponInit.limitPerUser
        ? editingCoupon.limit_use_with_user
        : parseLimit(cLimitPerUser);
    if (limitUse === undefined || limitPerUser === undefined) {
      toast.error(t('marketing.k146'));
      return;
    }
    const startSec = cStartSec ?? Math.floor(Date.now() / 1000);
    const endSec = cEndSec ?? startSec + 30 * 86400;
    if (endSec <= startSec) {
      toast.error(t('marketing.k146'));
      return;
    }
    const parsedCount = editingCoupon ? 1 : parseStrictNonNegativeInt(cGenerateCount);
    if (parsedCount === null || parsedCount === undefined || parsedCount < 1 || parsedCount > 500) {
      toast.error(t('marketing.k146'));
      return;
    }
    const count = parsedCount;

    const payload = {
      id: editingCoupon?.id ?? null,
      name: cName.trim(),
      code: cCode.trim() || null,
      type: numericType,
      value: val,
      started_at: startSec,
      ended_at: endSec,
      limit_use: limitUse,
      limit_use_with_user: limitPerUser,
      generate_count: count > 1 ? count : null,
    };

    couponSavingRef.current = true;
    setCouponSaving(true);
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
    } finally {
      couponSavingRef.current = false;
      setCouponSaving(false);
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
  const readNum = (v: unknown): number | null => {
    if (typeof v === 'number' && Number.isFinite(v)) return v;
    if (typeof v === 'string' && v.trim() !== '' && Number.isFinite(Number(v))) {
      return Number(v);
    }
    return null;
  };
  const readBool = (v: unknown): boolean =>
    v === true || v === 1 || v === '1' || v === 'true';
  const readIdList = (v: unknown): number[] =>
    Array.isArray(v)
      ? v.flatMap((x) => {
          if (typeof x === 'number' && Number.isSafeInteger(x)) return [x];
          if (typeof x === 'string' && /^-?\d+$/.test(x)) {
            const n = Number(x);
            if (Number.isSafeInteger(n)) return [n];
          }
          return [];
        })
      : [];

  const openTplModal = (tpl: Schemas['GiftCardTemplateDto'] | null) => {
    if (giftMutex.pendingRef.current) return;
    tplSessionRef.current += 1;
    setEditingTpl(tpl);
    if (!tpl) {
      tplInitialRef.current = null;
      setTplForm(tplFormDefaults);
      setTplOpen(true);
      return;
    }
    const rewards = readObj(tpl.rewards);
    const conditions = readObj(tpl.conditions);
    const limits = readObj(tpl.limits);
    const special = readObj(tpl.special_config);
    const poolRaw = Array.isArray(special.random_rewards) ? special.random_rewards : [];
    const pool: TplPoolRow[] = poolRaw.map((rawRow) => {
      const row = readObj(rawRow);
      // Round-25: a pool row whose weight does not parse
      // (or a non-object row) is kept verbatim instead of
      // being filtered out at open and destroyed on save.
      if (readNum(row.weight) === null || row !== rawRow) {
        return {
          kind: 'balance' as const,
          value: '',
          weight: row.weight === undefined ? '' : String(row.weight),
          raw: rawRow,
        };
      }
      // Round-9 C9-P2-2: keep unknown pool-row keys (incl.
      // plan-reward rows) verbatim through an edit.
      // Round-25: balance+transfer coexisting keeps the
      // non-edited key in unknown instead of dropping it.
      const unknown: Record<string, unknown> = {};
      const kind = readNum(row.balance) !== null ? 'balance' : 'transfer';
      for (const [k, v] of Object.entries(row)) {
        if (k === 'weight') continue;
        if (kind === 'balance' && k === 'balance') continue;
        if (kind === 'transfer' && k === 'transfer_enable') continue;
        unknown[k] = v;
      }
      if (kind === 'balance') {
        return {
          kind: 'balance' as const,
          value: centsToYuanString(readNum(row.balance)),
          weight: String(readNum(row.weight)),
          unknown,
        };
      }
      return {
        kind: 'transfer' as const,
        value: String(readNum(row.transfer_enable) ?? ''),
        weight: String(readNum(row.weight)),
        unknown,
      };
    });
    const ratio = readNum(conditions.min_traffic_used_ratio);
    const initialForm: TplForm = {
      ...tplFormDefaults,
      name: tpl.name,
      description: tpl.description ?? '',
      type: String(tpl.type),
      status: tpl.status,
      sort: String(tpl.sort),
      icon: tpl.icon ?? '',
      themeColor: tpl.theme_color ?? '',
      backgroundImage: tpl.background_image ?? '',
      balanceYuan: centsToYuanString(readNum(rewards.balance)),
      // Round-28 C28-P2-1: non-numeric stored plan_id
      // shows as itself (extra option), not blank;
      // untouched save keeps rewards verbatim.
      planId:
        readNum(rewards.plan_id) !== null
          ? String(readNum(rewards.plan_id))
          : rewards.plan_id !== undefined && rewards.plan_id !== null
            ? JSON.stringify(rewards.plan_id)
            : '',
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
      // Round-24 form4: exact percent (0.855 -> 85.5, not
      // rounded to 86 which tightened the condition).
      minRatioPct:
        ratio !== null
          ? String(Number((ratio * 100).toFixed(10)))
          : '',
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
    };
    tplInitialRef.current = initialForm;
    setTplForm(initialForm);
    setTplOpen(true);
  };

  const saveTplMutation = useMutation({
    mutationFn: async (_session: number) => {
      const cardType = Number.parseInt(tplForm.type, 10);
      // Round-8 C8-P2-7: preserve unknown keys from the stored
      // template (newer backend fields must survive an edit here).
      const unknownFrom = (
        src: unknown,
        known: string[],
      ): Record<string, unknown> => {
        const out: Record<string, unknown> = {};
        for (const [k, v] of Object.entries(readObj(src))) {
          if (!known.includes(k)) out[k] = v;
        }
        return out;
      };
      const tplInit = tplInitialRef.current;
      const untouchedTpl = (field: keyof TplForm): boolean =>
        editingTpl !== null &&
        tplInit !== null &&
        JSON.stringify(tplForm[field]) === JSON.stringify(tplInit[field]);
      // Round-25: same-type template keeps every stored
      // reward key (cross-type known keys, type4
      // reset_traffic:false) unless its field was edited.
      const rewards: Record<string, unknown> =
        editingTpl && cardType === editingTpl.type
          ? { ...readObj(editingTpl.rewards) }
          : unknownFrom(editingTpl?.rewards, [
              'balance', 'plan_id', 'expire_days', 'transfer_enable', 'reset_traffic',
            ]);
      if (cardType === 1) {
        if (!untouchedTpl('balanceYuan')) {
          const bal = parseYuanToCents(tplForm.balanceYuan);
          if (bal === null || bal < 0) throw new ApiRequestError(t('marketing.k146'));
          rewards.balance = bal;
        }
      } else if (cardType === 2) {
        if (!untouchedTpl('planId')) {
          const planId = parseStrictNonNegativeInt(tplForm.planId);
          if (!planId) throw new ApiRequestError(t('marketing.k146'));
          rewards.plan_id = planId;
        }
        if (!untouchedTpl('expireDays')) {
          const expireDays = parseStrictNonNegativeInt(tplForm.expireDays);
          if (!expireDays) throw new ApiRequestError(t('marketing.k146'));
          rewards.expire_days = expireDays;
        }
      } else if (cardType === 3 && untouchedTpl('trafficGb')) {
        // stored transfer_enable verbatim
      } else if (cardType === 3) {
        const trafficRaw = tplForm.trafficGb.trim();
        const traffic = Number(trafficRaw);
        if (!/^\d+(?:\.\d+)?$/.test(trafficRaw) || !Number.isFinite(traffic) || traffic <= 0) {
          throw new ApiRequestError(t('marketing.k146'));
        }
        rewards.transfer_enable = traffic;
      } else if (cardType === 4) {
        if (!editingTpl || cardType !== editingTpl.type) {
          rewards.reset_traffic = true;
        }
      } else if (editingTpl && cardType === editingTpl.type) {
        // Round-24 form4: unknown template type keeps its
        // stored rewards verbatim, not reset-traffic.
        Object.assign(rewards, readObj(editingTpl.rewards));
      } else {
        throw new ApiRequestError(t('marketing.k146'));
      }

      const conditions: Record<string, unknown> = unknownFrom(editingTpl?.conditions, [
        'group_ids', 'plan_ids', 'allowed_plans', 'require_active_plan',
        'require_no_active_plan', 'registered_after', 'registered_before',
        'min_account_age_days', 'max_account_age_days', 'min_balance',
        'max_balance', 'min_used_traffic_gb', 'max_used_traffic_gb',
        'min_traffic_used_ratio', 'min_invitees', 'new_user_only',
        'new_user_max_days', 'paid_user_only', 'require_invite',
      ]);
      // Round-24 form4: dirty id elements (non-id shapes)
      // and non-boolean bool raws survive; condition
      // timestamps untouched carry back with time-of-day.
      const storedCond = readObj(editingTpl?.conditions);
      const dirtyIds = (v: unknown): unknown[] =>
        Array.isArray(v)
          ? v.filter(
              (x) =>
                !(
                  (typeof x === 'number' && Number.isSafeInteger(x)) ||
                  (typeof x === 'string' && /^-?\d+$/.test(x))
                ),
            )
          : [];
      if (untouchedTpl('groupIds')) {
        if ('group_ids' in storedCond) conditions.group_ids = storedCond.group_ids;
      } else {
        const groupOut = [...tplForm.groupIds, ...dirtyIds(storedCond.group_ids)];
        if (groupOut.length > 0) conditions.group_ids = groupOut;
      }
      if (untouchedTpl('planIds')) {
        // allowed_plans alias / string ids carry verbatim
        if ('plan_ids' in storedCond) conditions.plan_ids = storedCond.plan_ids;
        if ('allowed_plans' in storedCond) {
          conditions.allowed_plans = storedCond.allowed_plans;
        }
      } else {
        const planOut = [
          ...tplForm.planIds,
          ...dirtyIds(storedCond.plan_ids ?? storedCond.allowed_plans),
        ];
        if (planOut.length > 0) conditions.plan_ids = planOut;
      }
      const boolOut = (
        key: string,
        formVal: boolean,
        field: keyof TplForm,
      ) => {
        // Round-25: untouched false-shape bools
        // (false/0/'false'/'yes') carry raw instead of
        // the key being deleted on rename.
        if (untouchedTpl(field)) {
          if (key in storedCond) conditions[key] = storedCond[key];
          return;
        }
        if (formVal) {
          conditions[key] =
            key in storedCond && readBool(storedCond[key]) === formVal
              ? storedCond[key]
              : true;
        }
      };
      boolOut('require_active_plan', tplForm.requireActivePlan, 'requireActivePlan');
      boolOut('require_no_active_plan', tplForm.requireNoActivePlan, 'requireNoActivePlan');
      const regAfter = dateInputStartToUnix(tplForm.regAfter);
      if (untouchedTpl('regAfter') && 'registered_after' in storedCond) {
        conditions.registered_after = storedCond.registered_after;
      } else if (regAfter !== null) {
        conditions.registered_after =
          tplForm.regAfter === unixToDateInput(readNum(storedCond.registered_after)) &&
          storedCond.registered_after !== undefined
            ? storedCond.registered_after
            : regAfter;
      }
      const regBefore = dateInputToUnix(tplForm.regBefore);
      if (untouchedTpl('regBefore') && 'registered_before' in storedCond) {
        conditions.registered_before = storedCond.registered_before;
      } else if (regBefore !== null) {
        conditions.registered_before =
          tplForm.regBefore === unixToDateInput(readNum(storedCond.registered_before)) &&
          storedCond.registered_before !== undefined
            ? storedCond.registered_before
            : regBefore;
      }
      // Round-10 C10-P2-4: invalid optional numbers error here
      // with the unified toast instead of NaN->null reaching the
      // backend (or silently truncating).
      const optInt = (v: string): number | null => {
        const n = parseStrictNonNegativeInt(v);
        if (n === null) throw new ApiRequestError(t('marketing.k146'));
        return n ?? null;
      };
      const optNum = (v: string): number | null => {
        const raw = v.trim();
        if (raw === '') return null;
        if (!/^\d+(?:\.\d+)?$/.test(raw)) throw new ApiRequestError(t('marketing.k146'));
        const n = Number(raw);
        if (!Number.isFinite(n)) throw new ApiRequestError(t('marketing.k146'));
        return n;
      };
      const carryNum = (
        field: keyof TplForm,
        key: string,
        compute: () => number | null,
      ) => {
        if (untouchedTpl(field)) {
          if (key in storedCond) conditions[key] = storedCond[key];
          return;
        }
        const v = compute();
        if (v !== null) conditions[key] = v;
      };
      carryNum('minAgeDays', 'min_account_age_days', () => optInt(tplForm.minAgeDays));
      carryNum('maxAgeDays', 'max_account_age_days', () => optInt(tplForm.maxAgeDays));
      const minBal = parseYuanToCents(tplForm.minBalanceYuan);
      if (
        !untouchedTpl('minBalanceYuan') &&
        tplForm.minBalanceYuan.trim() &&
        (minBal === null || minBal < 0)
      ) {
        throw new ApiRequestError(t('marketing.k146'));
      }
      if (untouchedTpl('minBalanceYuan')) {
        if ('min_balance' in storedCond) conditions.min_balance = storedCond.min_balance;
      } else if (minBal !== null) conditions.min_balance = minBal;
      const maxBal = parseYuanToCents(tplForm.maxBalanceYuan);
      if (
        !untouchedTpl('maxBalanceYuan') &&
        tplForm.maxBalanceYuan.trim() &&
        (maxBal === null || maxBal < 0)
      ) {
        throw new ApiRequestError(t('marketing.k146'));
      }
      if (untouchedTpl('maxBalanceYuan')) {
        if ('max_balance' in storedCond) conditions.max_balance = storedCond.max_balance;
      } else if (maxBal !== null) conditions.max_balance = maxBal;
      carryNum('minUsedGb', 'min_used_traffic_gb', () => optNum(tplForm.minUsedGb));
      carryNum('maxUsedGb', 'max_used_traffic_gb', () => optNum(tplForm.maxUsedGb));
      carryNum('minRatioPct', 'min_traffic_used_ratio', () =>
        optNum(tplForm.minRatioPct) === null
          ? null
          : (optNum(tplForm.minRatioPct) ?? 0) / 100,
      );
      carryNum('minInvitees', 'min_invitees', () => optInt(tplForm.minInvitees));
      if (untouchedTpl('newUserOnly') && untouchedTpl('newUserMaxDays')) {
        if ('new_user_only' in storedCond) {
          conditions.new_user_only = storedCond.new_user_only;
        }
        if ('new_user_max_days' in storedCond) {
          conditions.new_user_max_days = storedCond.new_user_max_days;
        }
      } else if (tplForm.newUserOnly) {
        boolOut('new_user_only', true, 'newUserOnly');
        const newUserDays = parseStrictNonNegativeInt(tplForm.newUserMaxDays);
        if (!newUserDays) throw new ApiRequestError(t('marketing.k146'));
        conditions.new_user_max_days = newUserDays;
      }
      boolOut('paid_user_only', tplForm.paidOnly, 'paidOnly');
      boolOut('require_invite', tplForm.requireInvite, 'requireInvite');

      const limits: Record<string, unknown> = unknownFrom(editingTpl?.limits, [
        'max_use_per_user', 'cooldown_hours', 'max_total_uses',
      ]);
      // Round-14 C14-P2-9: gift limits of 0 error in the
      // frontend instead of a generic backend rejection.
      const optLimit = (v: string): number | null => {
        const n = optInt(v);
        if (n === 0) throw new ApiRequestError(t('marketing.k146'));
        return n;
      };
      const storedLimits = readObj(editingTpl?.limits);
      const carryLimit = (field: keyof TplForm, key: string, raw: string) => {
        if (untouchedTpl(field)) {
          if (key in storedLimits) limits[key] = storedLimits[key];
          return;
        }
        if (optLimit(raw) !== null) limits[key] = optLimit(raw);
      };
      carryLimit('maxUsePerUser', 'max_use_per_user', tplForm.maxUsePerUser);
      carryLimit('cooldownHours', 'cooldown_hours', tplForm.cooldownHours);
      carryLimit('maxTotalUses', 'max_total_uses', tplForm.maxTotalUses);

      const specialConfig: Record<string, unknown> = unknownFrom(
        editingTpl?.special_config,
        ['start_time', 'end_time', 'festival_bonus', 'random_rewards'],
      );
      const storedSpecialAll = readObj(editingTpl?.special_config);
      if (
        untouchedTpl('festivalOn') &&
        untouchedTpl('festivalStart') &&
        untouchedTpl('festivalEnd') &&
        untouchedTpl('festivalBonus')
      ) {
        for (const k of ['start_time', 'end_time', 'festival_bonus']) {
          if (k in storedSpecialAll) specialConfig[k] = storedSpecialAll[k];
        }
      } else if (tplForm.festivalOn) {
        const storedSpecial = storedSpecialAll;
        const start = dateInputStartToUnix(tplForm.festivalStart);
        const end = dateInputToUnix(tplForm.festivalEnd);
        if (start !== null) {
          specialConfig.start_time =
            tplForm.festivalStart ===
              unixToDateInput(readNum(storedSpecial.start_time)) &&
            storedSpecial.start_time !== undefined
              ? storedSpecial.start_time
              : start;
        }
        if (end !== null) {
          specialConfig.end_time =
            tplForm.festivalEnd === unixToDateInput(readNum(storedSpecial.end_time)) &&
            storedSpecial.end_time !== undefined
              ? storedSpecial.end_time
              : end;
        }
        if (untouchedTpl('festivalBonus')) {
          if ('festival_bonus' in storedSpecial) {
            specialConfig.festival_bonus = storedSpecial.festival_bonus;
          }
        } else {
          specialConfig.festival_bonus = optNum(tplForm.festivalBonus) ?? 1;
        }
      }
      // Round-10 C10-P2-4: a pool row with a bad weight errors
      // instead of being silently dropped; only fully-empty rows
      // are ignored.
      const poolRows = tplForm.pool.filter(
        (row) => row.raw !== undefined || row.value.trim() !== '' || row.weight.trim() !== '',
      );
      if (untouchedTpl('pool') && editingTpl) {
        const storedPool = readObj(editingTpl.special_config).random_rewards;
        if (storedPool !== undefined) {
          specialConfig.random_rewards = storedPool;
        }
      } else if (poolRows.length > 0) {
        specialConfig.random_rewards = poolRows.map((row) => {
          if (row.raw !== undefined) return row.raw;
          const weight = parseStrictNonNegativeInt(row.weight);
          if (!weight) throw new ApiRequestError(t('marketing.k146'));
          if (row.kind === 'balance') {
            const bal = parseYuanToCents(row.value);
            if (bal === null || bal < 0) throw new ApiRequestError(t('marketing.k146'));
            return { ...(row.unknown ?? {}), weight, balance: bal };
          }
          const transferRaw = row.value.trim();
          const transfer = Number(transferRaw);
          if (!/^\d+(?:\.\d+)?$/.test(transferRaw) || !Number.isFinite(transfer) || transfer <= 0) {
            throw new ApiRequestError(t('marketing.k146'));
          }
          return { ...(row.unknown ?? {}), weight, transfer_enable: transfer };
        });
      }

      // Round-26 C26-P2-1 form3
      // (`round26_marketing_container_preserve`):
      // non-object stored containers carry verbatim when
      // none of their fields were edited (rename must not
      // collapse them to {}/null).
      const isObj = (v: unknown): boolean =>
        !!v && typeof v === 'object' && !Array.isArray(v);
      const rewardsOut: unknown =
        editingTpl && !isObj(editingTpl.rewards) &&
        untouchedTpl('type') && untouchedTpl('balanceYuan') &&
        untouchedTpl('planId') && untouchedTpl('expireDays') &&
        untouchedTpl('trafficGb')
          ? editingTpl.rewards
          : rewards;
      const conditionsOut: unknown =
        editingTpl && !isObj(editingTpl.conditions) &&
        (Object.keys(conditions).length === 0)
          ? editingTpl.conditions
          : Object.keys(conditions).length > 0
            ? conditions
            : null;
      const limitsOut: unknown =
        editingTpl && !isObj(editingTpl.limits) &&
        untouchedTpl('maxUsePerUser') &&
        untouchedTpl('cooldownHours') &&
        untouchedTpl('maxTotalUses')
          ? editingTpl.limits
          : Object.keys(limits).length > 0
            ? limits
            : null;
      const specialOut: unknown =
        editingTpl && !isObj(editingTpl.special_config) &&
        untouchedTpl('festivalOn') &&
        untouchedTpl('festivalStart') &&
        untouchedTpl('festivalEnd') &&
        untouchedTpl('festivalBonus') &&
        untouchedTpl('pool')
          ? editingTpl.special_config
          : Object.keys(specialConfig).length > 0
            ? specialConfig
            : null;
      const base = {
        name: tplForm.name.trim(),
        description:
          editingTpl && untouchedTpl('description')
            ? editingTpl.description
            : tplForm.description.trim() || null,
        type: cardType,
        status: tplForm.status,
        rewards: rewardsOut,
        conditions: conditionsOut,
        limits: limitsOut,
        special_config: specialOut,
        icon:
          editingTpl && untouchedTpl('icon')
            ? editingTpl.icon
            : tplForm.icon.trim() || null,
        background_image:
          editingTpl && untouchedTpl('backgroundImage')
            ? editingTpl.background_image
            : tplForm.backgroundImage.trim() || null,
        theme_color:
          editingTpl && untouchedTpl('themeColor')
            ? editingTpl.theme_color
            : tplForm.themeColor.trim() || null,
        sort: (() => {
          if (editingTpl && untouchedTpl('sort')) {
            return editingTpl.sort;
          }
          const raw = tplForm.sort.trim();
          if (!raw) return 0;
          if (!/^-?\d+$/.test(raw)) throw new ApiRequestError(t('marketing.k146'));
          return Number.parseInt(raw, 10);
        })(),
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
    onSuccess: (_data, session) => {
      if (tplSessionRef.current === session) {
        setTplOpen(false);
        setEditingTpl(null);
      }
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
    if (giftGenSavingRef.current || giftMutex.pendingRef.current) return;
    giftGenSavingRef.current = true;
    setGiftGenSaving(true);
    // Round-11 C11-P2-2: cleared count/max_usage must error,
    // not silently mint a default batch of gift codes.
    const count = parseStrictNonNegativeInt(genCount);
    const maxUsage = parseStrictNonNegativeInt(genMaxUsage);
    if (
      count === null || count === undefined || count < 1 ||
      maxUsage === null || maxUsage === undefined || maxUsage < 1
    ) {
      toast.error(t('marketing.k154'));
      giftGenSavingRef.current = false;
      setGiftGenSaving(false);
      return;
    }
    const payload = {
      template_id: Number.parseInt(genTplId, 10),
      count,
      prefix: genPrefix.trim() || null,
      max_usage: maxUsage,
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
    } finally {
      giftGenSavingRef.current = false;
      setGiftGenSaving(false);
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

  const couponPending = useMutexPendingList(couponMutex, 'marketing-coupons', [
    couponSaving,
    toggleCouponMutation.isPending,
    dropCouponMutation.isPending,
  ]);
  const giftPending = useMutexPendingList(giftMutex, 'marketing-gift', [
    giftGenSaving,
    saveTplMutation.isPending,
    deleteTplMutation.isPending,
    deleteCodeMutation.isPending,
  ]);

  const handleExportBatchTxt = async (batchId: string) => {
    if (exportBatchRef.current) return;
    exportBatchRef.current = true;
    try {
      const txt = await fetchAdminAttachment('gift-card/export-codes', {
        method: 'GET',
        query: { batch_id: batchId },
      });
      downloadTextFile(`gift_cards_${batchId}.txt`, txt, 'text/plain;charset=utf-8;');
    } catch (err) {
      toast.error(err instanceof ApiRequestError ? err.message : t('common.exportFailed'));
    } finally {
      exportBatchRef.current = false;
    }
  };

  const couponColumns = useMemo<ColumnDef<Schemas['AdminCouponDto']>[]>(
    () => [
      {
        accessorKey: 'code',
        header: t('marketing.k009'),
        cell: ({ row }) => (
          <span className="font-mono text-sm font-[700] text-foreground">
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
          <span className="inline-flex min-h-8 items-center rounded-full bg-brand-soft px-3 text-sm font-[700] text-brand tabular-nums">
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
          <span className="text-sm font-medium text-secondary tabular-nums">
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
            disabled={couponPending}
            onCheckedChange={() => { if (!couponPending) toggleCouponMutation.mutate(row.original.id); }}
          />
        ),
      },
      {
        id: 'actions',
        header: t('common.actions'),
        cell: ({ row }) => (
          <div className="inline-flex items-center gap-1">
            <Button aria-label={t('common.edit')} title={t('common.edit')}
              type="button"
              variant="ghost"
              size="icon"
              className="h-11 w-11"
              onClick={() => openCouponModal(row.original)}
            >
              <Edit3 className="h-4.5 w-4.5" />
            </Button>
            <Button aria-label={t('common.delete')} title={t('common.delete')}
              type="button"
              variant="ghost"
              size="icon"
              className="h-11 w-11"
              onClick={() => { if (!couponPending && window.confirm(t('common.confirmDelete'))) dropCouponMutation.mutate(row.original.id); }}
            >
              <Trash2 className="h-4.5 w-4.5 text-danger" />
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
        cell: ({ row }) => <span className="font-mono text-sm font-[700] text-foreground">{row.original.code}</span>,
      },
      {
        accessorKey: 'template_name',
        header: t('marketing.k014'),
      },
      {
        accessorKey: 'status_name',
        header: t('marketing.k015'),
        cell: ({ row }) => (
          <span className="text-sm font-medium text-secondary tabular-nums">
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
              className="inline-flex min-h-11 items-center gap-1.5 font-mono text-sm font-semibold text-brand hover:underline cursor-pointer"
            >
              <Download className="h-3 w-3" />
              <span>{row.original.batch_id}</span>
            </button>
          ) : (
            <span className="text-sm font-medium text-secondary">—</span>
          ),
      },
      {
        accessorKey: 'created_at',
        header: t('marketing.k017'),
        cell: ({ row }) => (
          <span className="text-sm font-medium text-secondary tabular-nums">{formatDateTime(row.original.created_at)}</span>
        ),
      },
      {
        id: 'actions',
        header: t('common.actions'),
        cell: ({ row }) => (
          <Button aria-label={t('common.delete')} title={t('common.delete')}
            type="button"
            variant="ghost"
            size="icon"
            onClick={() => { if (!giftPending && window.confirm(t('common.confirmDelete'))) deleteCodeMutation.mutate(row.original.id); }}
          >
            <Trash2 className="h-4.5 w-4.5 text-danger" />
          </Button>
        ),
      },
    ],
    [deleteCodeMutation],
  );

  return (
    <div className="space-y-6">
      
      <PageHero
        title={t('marketing.k018')}
        description={t('marketing.k069')}
        statValue={couponsQuery.data?.total ?? 0}
        statLabel={t('marketing.k019')}
      />

      {/* Campaign board: every live counter on one divided strip */}
      <section className="grid grid-cols-2 divide-border overflow-hidden rounded-[1.75rem] border border-border bg-surface max-lg:gap-px lg:grid-cols-5 lg:divide-x">
        {[
          { label: t('marketing.k019'), value: couponsQuery.data?.total ?? 0 },
          { label: t('marketing.k022'), value: giftStatsQuery.data?.total_stats.templates_count ?? 0 },
          { label: t('marketing.k023'), value: giftStatsQuery.data?.total_stats.active_templates_count ?? 0 },
          { label: t('marketing.k024'), value: giftStatsQuery.data?.total_stats.codes_count ?? 0 },
          { label: t('marketing.k025'), value: giftStatsQuery.data?.total_stats.usages_count ?? 0 },
        ].map((cell) => (
          <div key={cell.label} className="px-6 py-6">
            <p className="font-display text-[2rem] leading-none font-[750] tracking-[-0.02em] text-foreground tabular-nums">
              {cell.value}
            </p>
            <p className="mt-2 text-sm font-semibold text-secondary">{cell.label}</p>
          </div>
        ))}
      </section>

      <Tabs defaultValue="coupons" className="space-y-5">
        <TabsList className="rounded-[1.25rem] p-1.5">
          <TabsTrigger value="coupons" className="min-h-11 rounded-xl px-6 text-[15px] font-semibold">
            {t('marketing.k019')}
          </TabsTrigger>
          <TabsTrigger value="giftcards" className="min-h-11 rounded-xl px-6 text-[15px] font-semibold">
            {t('marketing.k020')}
          </TabsTrigger>
        </TabsList>

        {/* Coupons Tab */}
        <TabsContent value="coupons" className="space-y-4">
          <div className="flex flex-wrap items-end justify-between gap-4">
            <div>
              <p className="font-display text-sm font-[750] tracking-[0.18em] text-brand">01</p>
              <h2 className="mt-1 text-[1.625rem] leading-tight font-[750] tracking-[-0.02em] text-foreground">
                {t('marketing.k019')}
              </h2>
            </div>
            <Button type="button" className="h-11" disabled={couponPending} onClick={() => openCouponModal(null)}>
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
          {/* Templates: campaign card wall */}
          <section className="space-y-5">
            <div className="flex flex-wrap items-end justify-between gap-4">
              <div>
                <p className="font-display text-sm font-[750] tracking-[0.18em] text-brand">02</p>
                <h2 className="mt-1 text-[1.625rem] leading-tight font-[750] tracking-[-0.02em] text-foreground">
                  {t('marketing.k026')}
                </h2>
              </div>
              <div className="flex flex-wrap items-center gap-2.5">
                <Button type="button" variant="outline" className="h-11" disabled={giftPending} onClick={() => openTplModal(null)}>
                  <Plus className="h-4 w-4" />
                  <span>{t('marketing.k027')}</span>
                </Button>
                <Button
                  type="button"
                  className="h-11"
                  disabled={giftPending || (templatesQuery.data?.data ?? []).length === 0}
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

            <div className="grid grid-cols-1 gap-5 md:grid-cols-2 xl:grid-cols-3">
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
                  <article
                    key={tpl.id}
                    className={`overflow-hidden rounded-[1.75rem] border bg-surface ${
                      tpl.status ? 'border-brand/50' : 'border-border'
                    }`}
                  >
                    <div className={`h-1.5 ${tpl.status ? 'bg-brand' : 'bg-subtle'}`} aria-hidden="true" />
                    <div className="p-6">
                    <div className="flex items-start justify-between gap-2">
                      <div className="min-w-0">
                        <div className="flex flex-wrap items-center gap-2 text-xl font-[750] tracking-[-0.02em] text-foreground">
                          {tpl.icon && <span>{tpl.icon}</span>}
                          <span className="truncate">{tpl.name}</span>
                          {!tpl.status && (
                            <span className="shrink-0 rounded-full border border-border bg-subtle/60 px-2.5 py-1 text-[13px] font-semibold text-secondary">
                              {t('marketing.k102')}
                            </span>
                          )}
                        </div>
                        <div className="mt-1.5 text-sm font-semibold text-secondary tabular-nums">
                          {t('marketing.k067', { v0: tpl.type_name, v1: tpl.used_count, v2: tpl.codes_count })}
                        </div>
                        <div className="mt-4 border-y border-border py-3.5 text-base text-foreground tabular-nums">
                          <span className="font-semibold text-secondary">{t('marketing.k103')} · </span>
                          <strong className="text-xl font-[750]">{rewardText}</strong>
                          {poolCount > 0 && ` · ${t('marketing.k104', { v0: poolCount })}`}
                        </div>
                        {condLabels.length > 0 && (
                          <div className="mt-3 text-sm font-medium text-secondary">
                            {t('marketing.k105')}: {condLabels.join('、')}
                          </div>
                        )}
                        {limitParts.length > 0 && (
                          <div className="mt-2 text-sm font-medium text-secondary">{limitParts.join(' · ')}</div>
                        )}
                        {tpl.description && (
                          <div className="mt-2 truncate text-sm font-medium text-secondary">{tpl.description}</div>
                        )}
                      </div>
                      <div className="flex shrink-0 items-center">
                        <Button aria-label={t('common.edit')} title={t('common.edit')}
                          type="button"
                          variant="ghost"
                          size="icon"
                          className="h-11 w-11"
                          onClick={() => openTplModal(tpl)}
                        >
                          <Edit3 className="h-4.5 w-4.5" />
                        </Button>
                        <Button aria-label={t('common.delete')} title={t('common.delete')}
                          type="button"
                          variant="ghost"
                          size="icon"
                          className="h-11 w-11"
                          onClick={() => { if (!giftPending && window.confirm(t('common.confirmDelete'))) deleteTplMutation.mutate(tpl.id); }}
                        >
                          <Trash2 className="h-4.5 w-4.5 text-danger" />
                        </Button>
                      </div>
                    </div>
                    </div>
                  </article>
                );
              })}
            </div>
          </section>

          {/* Codes ledger */}
          <div>
            <p className="font-display text-sm font-[750] tracking-[0.18em] text-brand">03</p>
            <h2 className="mt-1 mb-4 text-[1.625rem] leading-tight font-[750] tracking-[-0.02em] text-foreground">
              {t('marketing.k020')}
            </h2>
          </div>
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

      {/* Coupon Modal -- C15-P2-9 round15_dialog_close_guard: no close while pending */}
      <Dialog open={couponOpen} onOpenChange={(o) => { if (!o && couponPending) return; setCouponOpen(o); }}>
        <DialogContent className="max-w-md" disableOverlayDismiss>
          <DialogHeader>
            <DialogTitle>{editingCoupon ? t('marketing.k028') : t('marketing.k029')}</DialogTitle>
            <DialogDescription>{t('marketing.k030')}</DialogDescription>
          </DialogHeader>

          <form onSubmit={(e) => void handleSaveCoupon(e)} className="space-y-4">
            {/* C16-P2-3 (`round16_dialog_input_disable`): inputs are disabled while the save is in flight, so success cannot close over newer edits. */}
            <fieldset disabled={couponPending} className="space-y-4 min-w-0">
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
                  onChange={(e) => setCType(e.target.value)}
                >
                  <option value="1">{t('marketing.k034')}</option>
                  <option value="2">{t('marketing.k035')}</option>
                  {cType !== '1' && cType !== '2' && (
                    <option value={cType}>{cType}</option>
                  )}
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
              <Button type="button" variant="outline" disabled={couponPending} onClick={() => { if (!couponPending) setCouponOpen(false); }}>
                {t('users.k091')}
              </Button>
              <Button type="submit" disabled={couponPending}>{t('marketing.k042')}</Button>
            </div>
            </fieldset>
          </form>
        </DialogContent>
      </Dialog>

      {/* Create Gift Card Template Modal */}
      <Dialog open={tplOpen} onOpenChange={(o) => { if (!o && giftPending) return; setTplOpen(o); }}>
        <DialogContent className="max-w-2xl max-h-[85vh] overflow-y-auto" disableOverlayDismiss>
          <DialogHeader>
            <DialogTitle>
              {editingTpl ? t('marketing.k106') : t('marketing.k043')}
            </DialogTitle>
            <DialogDescription>{t('marketing.k044')}</DialogDescription>
          </DialogHeader>

          {/* C16-P2-3 (`round16_dialog_input_disable`): inputs are disabled while the save is in flight, so success cannot close over newer edits. */}
          <fieldset disabled={giftPending} className="space-y-5 min-w-0">
            {editingTpl &&
              [editingTpl.rewards, editingTpl.conditions,
               editingTpl.limits, editingTpl.special_config].some(
                (v) =>
                  v !== null && v !== undefined &&
                  (typeof v !== 'object' || Array.isArray(v)),
              ) && (
                <p className="rounded-xl border border-amber-500/40 bg-amber-500/10 px-4 py-3 text-sm text-amber-700 dark:text-amber-300">
                  {t('marketing.k155')}
                </p>
              )}
            {/* Basic */}
            <section className="space-y-3">
              <h3 className="text-[17px] font-bold text-foreground">{t('marketing.k107')}</h3>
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
                    {/* Round-27 C27-P2-1: unknown stored type
                        shows as itself, not the first option. */}
                    {!['1', '2', '3', '4'].includes(tplForm.type) && (
                      <option value={tplForm.type}>
                        {t('marketing.k156', { v0: tplForm.type })}
                      </option>
                    )}
                    <option value="1">{t('marketing.k048')}</option>
                    <option value="2">{t('marketing.k049')}</option>
                    <option value="3">{t('marketing.k050')}</option>
                    <option value="4">{t('marketing.k051')}</option>
                  </Select>
                </div>
                <div className="space-y-1.5">
                  <Label>{t('marketing.k111')}</Label>
                  <div className="flex min-h-11 items-center gap-2.5">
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
                      value={/^#[0-9a-fA-F]{6}$/.test(tplForm.themeColor) ? tplForm.themeColor : '#2459c9'}
                      onChange={(e) => setTpl('themeColor', e.target.value)}
                      className="h-11 w-11 shrink-0 cursor-pointer rounded-xl border border-border bg-surface"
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
              <h3 className="text-[17px] font-bold text-foreground">{t('marketing.k117')}</h3>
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
                      {tplForm.planId !== '' &&
                        !(plansQuery.data ?? []).some(
                          (p) => String(p.id) === tplForm.planId,
                        ) && (
                          <option value={tplForm.planId}>
                            {t('marketing.k156', {
                              v0: `#${tplForm.planId}`,
                            })}
                          </option>
                        )}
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
                          disabled={row.raw !== undefined}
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
                          disabled={row.raw !== undefined}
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
                          disabled={row.raw !== undefined}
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
                        <Button aria-label={t('common.delete')} title={t('common.delete')}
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
              <h3 className="text-[17px] font-bold text-foreground">{t('marketing.k127')}</h3>
              <p className="text-xs text-secondary">{t('marketing.k128')}</p>
              <div className="space-y-1.5">
                <Label>{t('marketing.k075')}</Label>
                <div className="flex flex-wrap gap-2">
                  {(groupsQuery.data ?? []).map((g) => (
                    <label key={g.id} className="flex min-h-11 cursor-pointer items-center gap-2 rounded-xl border border-border px-3.5 py-2 text-[15px] font-medium">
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
                    <label key={p.id} className="flex min-h-11 cursor-pointer items-center gap-2 rounded-xl border border-border px-3.5 py-2 text-[15px] font-medium">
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
              <h3 className="text-[17px] font-bold text-foreground">{t('marketing.k132')}</h3>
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
              <h3 className="text-[17px] font-bold text-foreground">{t('marketing.k137')}</h3>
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
              <Button type="button" variant="outline" disabled={giftPending} onClick={() => { if (!giftPending) setTplOpen(false); }}>
                {t('users.k091')}
              </Button>
              <Button
                type="button"
                disabled={!tplForm.name.trim() || giftPending}
                onClick={() => { if (!giftPending) saveTplMutation.mutate(tplSessionRef.current); }}
              >
                {t('marketing.k066')}
              </Button>
            </div>
          </fieldset>
        </DialogContent>
      </Dialog>

      {/* Generate Gift Card Codes Modal */}
      <Dialog open={genCodeOpen} onOpenChange={(o) => { if (!o && giftPending) return; setGenCodeOpen(o); }}>
        <DialogContent className="max-w-md" disableOverlayDismiss>
          <DialogHeader>
            <DialogTitle>{t('marketing.k057')}</DialogTitle>
            <DialogDescription>{t('marketing.k058')}</DialogDescription>
          </DialogHeader>

          <form onSubmit={(e) => void handleGenerateGiftCodes(e)} className="space-y-4">
            {/* C16-P2-3 (`round16_dialog_input_disable`): inputs are disabled while the save is in flight, so success cannot close over newer edits. */}
            <fieldset disabled={giftPending} className="space-y-4 min-w-0">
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

            <label className="flex min-h-11 items-center gap-2.5 text-[15px] font-medium cursor-pointer">
              <Switch checked={genCsv} onCheckedChange={setGenCsv} />
              <span>{t('marketing.k063')}</span>
            </label>

            <div className="flex justify-end gap-2">
              <Button type="button" variant="outline" disabled={giftPending} onClick={() => { if (!giftPending) setGenCodeOpen(false); }}>
                {t('users.k091')}
              </Button>
              <Button type="submit" disabled={giftPending}>{t('marketing.k064')}</Button>
            </div>
            </fieldset>
          </form>
        </DialogContent>
      </Dialog>
    </div>
  );
}
