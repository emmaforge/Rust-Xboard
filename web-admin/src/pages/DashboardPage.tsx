import { pollingInterval } from '@/lib/polling';
import { useQuery } from '@tanstack/react-query';
import { Link, useNavigate } from '@tanstack/react-router';
import {
  Activity,
  AlertTriangle,
  ArrowDownRight,
  ArrowRight,
  ArrowUpRight,
  Coins,
  MessageSquare,
  RefreshCw,
  Server,
  TrendingUp,
  Users,
} from 'lucide-react';
import { useMemo, useState } from 'react';
import {
  Area,
  AreaChart,
  Bar,
  BarChart,
  CartesianGrid,
  ResponsiveContainer,
  Tooltip,
  XAxis,
  YAxis,
} from 'recharts';
import { adminPathParams, apiClient, unwrapEnvelope } from '@/api/client';
import { Button } from '@/components/ui/button';
import { Input } from '@/components/ui/input';
import { Label } from '@/components/ui/label';
import { bytesToGiBNumber, formatBytes, formatCents, formatDateTime } from '@/lib/format';
import { cn } from '@/lib/utils';
import { t } from '@/i18n';

interface DailyChartPoint {
  date: string;
  paidYuan: number;
  commissionYuan: number;
  paidCount: number;
}

function parseDailyOrderPoints(rawList: unknown[]): DailyChartPoint[] {
  const out: DailyChartPoint[] = [];
  for (const item of rawList) {
    if (typeof item !== 'object' || item === null) continue;
    const rec = item as Record<string, unknown>;
    const date = typeof rec.date === 'string' ? rec.date : '';
    if (!date) continue;
    const paidCents = typeof rec.paid_total === 'number' ? rec.paid_total : 0;
    const commCents = typeof rec.commission_total === 'number' ? rec.commission_total : 0;
    const paidCount = typeof rec.paid_count === 'number' ? rec.paid_count : 0;
    out.push({
      date: date.length >= 10 ? `${date.slice(2, 4)}/${date.slice(5)}` : date,
      paidYuan: Math.round(paidCents) / 100,
      commissionYuan: Math.round(commCents) / 100,
      paidCount,
    });
  }
  return out;
}

interface UserRankPoint {
  name: string;
  uploadGB: number;
  downloadGB: number;
  totalGB: number;
  rawTotal: number;
}

function parseUserRankPoints(raw: unknown): UserRankPoint[] {
  if (!Array.isArray(raw)) return [];
  const out: UserRankPoint[] = [];
  for (const item of raw) {
    if (typeof item !== 'object' || item === null) continue;
    const rec = item as Record<string, unknown>;
    const u = typeof rec.u === 'number' ? rec.u : 0;
    const d = typeof rec.d === 'number' ? rec.d : 0;
    const total = typeof rec.total === 'number' ? rec.total : u + d;
    const email = typeof rec.email === 'string' && rec.email ? rec.email : '';
    const userId = typeof rec.user_id === 'number' ? rec.user_id : 0;
    out.push({
      name: email || (userId ? t('dashboard.k052', { v0: userId }) : t('dashboard.k001')),
      uploadGB: bytesToGiBNumber(u),
      downloadGB: bytesToGiBNumber(d),
      totalGB: bytesToGiBNumber(total),
      rawTotal: total,
    });
  }
  return out;
}

type RangeKey =
  | 'today'
  | 'yesterday'
  | 'last7'
  | 'last30'
  | 'thisMonth'
  | 'lastMonth'
  | 'custom';
type IncomeRangeKey = 'all' | RangeKey;

// 排行没有「全部」：getRanking 不传起止默认就是今日窗口，无界范围不在接口支持内。
// Range preset labels are built inside the component with t() so they follow
// the current locale (module-level constants would freeze the load-time language).

/** 浏览器本地自然日起 offset 天后的日期（YYYY-MM-DD）。与 getOrder 的 start_date/end_date 同一口径。后端把日期串按上海日解析；管理员浏览器在东八区时，本地日与上海日一致。 */
function localDayDateString(offsetDays: number): string {
  // Beijing calendar day (backend parses date strings as Shanghai days).
  const d = new Date(Date.now() + 8 * 3600 * 1000 + offsetDays * 86400 * 1000);
  const y = d.getUTCFullYear();
  const m = String(d.getUTCMonth() + 1).padStart(2, '0');
  const day = String(d.getUTCDate()).padStart(2, '0');
  return `${y}-${m}-${day}`;
}

function localMonthDateString(yearOffset: number, monthOffset: number, day: number): string {
  const nowBj = new Date(Date.now() + 8 * 3600 * 1000);
  const d = new Date(Date.UTC(nowBj.getUTCFullYear() + yearOffset, nowBj.getUTCMonth() + monthOffset, day));
  const y = d.getUTCFullYear();
  const m = String(d.getUTCMonth() + 1).padStart(2, '0');
  const dd = String(d.getUTCDate()).padStart(2, '0');
  return `${y}-${m}-${dd}`;
}

interface IncomeRangeParams {
  start_date?: string;
  end_date?: string;
}

/**
 * 共享的日期范围换算：返回闭区间 [startDate, endDate]（YYYY-MM-DD，浏览器本地自然日）。
 * 自定义需起止都填且开始不晚于结束，否则 valid=false，不发请求。
 */
function resolveDateRange(
  key: RangeKey,
  customStart: string,
  customEnd: string,
): { startDate: string; endDate: string; valid: boolean } {
  const today = localDayDateString(0);
  switch (key) {
    case 'today':
      return { startDate: today, endDate: today, valid: true };
    case 'yesterday': {
      const yesterday = localDayDateString(-1);
      return { startDate: yesterday, endDate: yesterday, valid: true };
    }
    case 'last7':
      return { startDate: localDayDateString(-6), endDate: today, valid: true };
    case 'last30':
      return { startDate: localDayDateString(-29), endDate: today, valid: true };
    case 'thisMonth':
      return { startDate: localMonthDateString(0, 0, 1), endDate: today, valid: true };
    case 'lastMonth':
      return {
        startDate: localMonthDateString(0, -1, 1),
        endDate: localMonthDateString(0, 0, 0),
        valid: true,
      };
    case 'custom': {
      if (!customStart || !customEnd || customStart > customEnd) {
        return { startDate: '', endDate: '', valid: false };
      }
      return { startDate: customStart, endDate: customEnd, valid: true };
    }
  }
}

/** 收入趋势范围：全部 = 不传起止时间（与原来无参调用一致，返回全部历史日结）。 */
function resolveIncomeRange(
  key: IncomeRangeKey,
  customStart: string,
  customEnd: string,
): { params: IncomeRangeParams; valid: boolean } {
  if (key === 'all') return { params: {}, valid: true };
  const { startDate, endDate, valid } = resolveDateRange(key, customStart, customEnd);
  return { params: valid ? { start_date: startDate, end_date: endDate } : {}, valid };
}

/** 浏览器本地日期（YYYY-MM-DD）转 Unix 秒：该日本地 00:00 对应的时间戳。 */
function localDateToUnix(dateStr: string): number {
  const [y, m, d] = dateStr.split('-').map(Number);
  // Beijing midnight of that calendar day.
  return Math.floor(Date.UTC(y, m - 1, d) / 1000) - 8 * 3600;
}

/** 浏览器本地日期（YYYY-MM-DD）转 Unix 秒：次日本地 00:00 对应的时间戳。
 *  不用 `localDateToUnix(date) + 86400`——夏令时切换当天只有 23 或 25 小时，
 *  写死 86400 会让窗口差一小时；用日历加一天算下一个本地午夜。 */
function localNextDayUnix(dateStr: string): number {
  const [y, m, d] = dateStr.split('-').map(Number);
  return Math.floor(Date.UTC(y, m - 1, d + 1) / 1000) - 8 * 3600;
}

/** 排行接口（getRanking）用的 Unix 时间戳窗口 [start_at, end_at)，与后端同一口径。 */
function resolveRankRange(
  key: RangeKey,
  customStart: string,
  customEnd: string,
): { params: { start_at?: number; end_at?: number }; valid: boolean } {
  const { startDate, endDate, valid } = resolveDateRange(key, customStart, customEnd);
  if (!valid) return { params: {}, valid: false };
  // The date strings are LOCAL calendar days (see resolveDateRange), so
  // local-midnight conversion is correct here. (Previously the strings were
  // UTC dates parsed as local midnight, which skewed day boundaries by the
  // local offset — the J-L2 sibling.)
  const start_at = localDateToUnix(startDate);
  const end_at = localNextDayUnix(endDate);
  return { params: { start_at, end_at }, valid: true };
}

/** 三个区块共用的范围快捷项（收入趋势、节点排行、用户排行各用各的状态，互不联动）。 */
function RangePresetPills<T extends string>({
  presets,
  value,
  onChange,
}: {
  presets: { key: T; label: string }[];
  value: T;
  onChange: (key: T) => void;
}) {
  return (
    <div className="inline-flex flex-wrap rounded-xl border border-border/80 bg-subtle/85 p-1 text-xs">
      {presets.map(({ key, label }) => (
        <button
          key={key}
          type="button"
          onClick={() => onChange(key)}
          className={cn(
            'rounded-lg px-2.5 py-1 font-medium transition-[background-color,color,box-shadow] duration-150 cursor-pointer',
            value === key
              ? 'bg-surface text-foreground shadow-xs'
              : 'text-secondary hover:text-foreground',
          )}
        >
          {label}
        </button>
      ))}
    </div>
  );
}

function CustomDateRangeInputs({
  start,
  end,
  onStartChange,
  onEndChange,
}: {
  start: string;
  end: string;
  onStartChange: (value: string) => void;
  onEndChange: (value: string) => void;
}) {
  return (
    <div className="mb-5 flex flex-wrap items-end gap-3">
      <div className="space-y-1.5">
        <Label>{t('dashboard.k009')}</Label>
        <Input type="date" value={start} onChange={(e) => onStartChange(e.target.value)} />
      </div>
      <div className="space-y-1.5">
        <Label>{t('dashboard.k010')}</Label>
        <Input type="date" value={end} onChange={(e) => onEndChange(e.target.value)} />
      </div>
      {start && end && start > end && (
        <p className="pb-2 text-xs text-danger">{t('dashboard.k011')}</p>
      )}
    </div>
  );
}

interface ServerRankPoint {
  name: string;
  protocol: string;
  uploadGB: number;
  downloadGB: number;
  totalGB: number;
  rawTotal: number;
}

/** getRanking?type=server_traffic_rank 的返回与 getServerLastRank 同形，做同样的防御式解析。 */
function parseServerRankPoints(raw: unknown): ServerRankPoint[] {
  if (!Array.isArray(raw)) return [];
  const out: ServerRankPoint[] = [];
  for (const item of raw) {
    if (typeof item !== 'object' || item === null) continue;
    const rec = item as Record<string, unknown>;
    const u = typeof rec.u === 'number' ? rec.u : 0;
    const d = typeof rec.d === 'number' ? rec.d : 0;
    const total = typeof rec.total === 'number' ? rec.total : u + d;
    const name =
      typeof rec.server_name === 'string' && rec.server_name ? rec.server_name : t('dashboard.k012');
    const protocol =
      typeof rec.server_type === 'string' && rec.server_type
        ? rec.server_type.toUpperCase()
        : 'UNKNOWN';
    out.push({
      name,
      protocol,
      uploadGB: bytesToGiBNumber(u),
      downloadGB: bytesToGiBNumber(d),
      totalGB: bytesToGiBNumber(total),
      rawTotal: total,
    });
  }
  return out;
}

function GrowthBadge({ value }: { value: number }) {
  const positive = value >= 0;
  return (
    <span
      className={cn(
        'inline-flex items-center gap-0.5 rounded-md px-1.5 py-0.5 text-xs font-semibold tabular-nums',
        positive ? 'bg-success/12 text-success' : 'bg-danger/12 text-danger',
      )}
    >
      {positive ? (
        <ArrowUpRight className="h-3.5 w-3.5" />
      ) : (
        <ArrowDownRight className="h-3.5 w-3.5" />
      )}
      <span>
        {positive ? '+' : ''}
        {value.toFixed(1)}%
      </span>
    </span>
  );
}

export function DashboardPage() {
  const navigate = useNavigate();
  // Queue-status cards "近期已处理任务" / "异常失败任务" jump to the
  // persistent job-run log (system logs page, runs tab) with the
  // success/failure filter preset — including when the failure count is 0
  // (the runs tab then shows its "暂无失败任务" empty state).
  const openJobRuns = (success: boolean) =>
    navigate({ to: '/system/logs', search: { tab: 'runs', success } });
  // 收入趋势默认「全部」，与原来无参调用一致（返回全部历史日结）。
  const [incomeRange, setIncomeRange] = useState<IncomeRangeKey>('all');
  const [customStartDate, setCustomStartDate] = useState('');
  const [customEndDate, setCustomEndDate] = useState('');
  // 两个排行默认「今日」，与原来今日/昨日切换的默认项一致；三个区块的范围各自独立。
  const [nodeRankRange, setNodeRankRange] = useState<RangeKey>('today');
  const [nodeCustomStart, setNodeCustomStart] = useState('');
  const [nodeCustomEnd, setNodeCustomEnd] = useState('');
  const [userRankRange, setUserRankRange] = useState<RangeKey>('today');
  const [userCustomStart, setUserCustomStart] = useState('');
  const [userCustomEnd, setUserCustomEnd] = useState('');

  const INCOME_RANGE_LABELS: { key: IncomeRangeKey; label: string }[] = [
    { key: 'all', label: t('common.all') },
    { key: 'today', label: t('dashboard.k002') },
    { key: 'yesterday', label: t('dashboard.k003') },
    { key: 'last7', label: t('dashboard.k004') },
    { key: 'last30', label: t('dashboard.k005') },
    { key: 'thisMonth', label: t('dashboard.k006') },
    { key: 'lastMonth', label: t('dashboard.k007') },
    { key: 'custom', label: t('dashboard.k008') },
  ];

  const RANK_RANGE_LABELS: { key: RangeKey; label: string }[] = [
    { key: 'today', label: t('dashboard.k002') },
    { key: 'yesterday', label: t('dashboard.k003') },
    { key: 'last7', label: t('dashboard.k004') },
    { key: 'last30', label: t('dashboard.k005') },
    { key: 'thisMonth', label: t('dashboard.k006') },
    { key: 'lastMonth', label: t('dashboard.k007') },
    { key: 'custom', label: t('dashboard.k008') },
  ];

  const statsQuery = useQuery({
    queryKey: ['admin', 'stat', 'dashboard'],
    queryFn: async () =>
      unwrapEnvelope(
        await apiClient.GET('/api/v2/{secure_path}/stat/getStats', {
          params: { path: adminPathParams() },
        }),
      ),
    refetchInterval: pollingInterval(30_000),
  });

  const incomeRangeResolved = useMemo(
    () => resolveIncomeRange(incomeRange, customStartDate, customEndDate),
    [incomeRange, customStartDate, customEndDate],
  );

  const orderTrendQuery = useQuery({
    queryKey: ['admin', 'stat', 'order-trend', incomeRangeResolved.params],
    queryFn: async () =>
      unwrapEnvelope(
        await apiClient.GET('/api/v2/{secure_path}/stat/getOrder', {
          params: {
            path: adminPathParams(),
            query: { ...incomeRangeResolved.params },
          },
        }),
      ),
    enabled: incomeRangeResolved.valid,
  });

  const nodeRankResolved = useMemo(
    () => resolveRankRange(nodeRankRange, nodeCustomStart, nodeCustomEnd),
    [nodeRankRange, nodeCustomStart, nodeCustomEnd],
  );

  // 节点排行走 getRanking?type=server_traffic_rank：与原来的
  // getServerLastRank/getServerYesterdayRank 同一聚合（v2_stat_server 日聚合，
  // [start_at, end_at) 本地自然日窗口），但支持任意范围。
  // 注意 type 取值是 server_traffic_rank（statistical.rs 实际 match 的字符串），
  // 接口文档之前写的 server_rank 是错的，已随本次一起修正。
  const nodeRankQuery = useQuery({
    queryKey: ['admin', 'stat', 'node-rank', nodeRankResolved.params],
    queryFn: async () =>
      unwrapEnvelope(
        await apiClient.GET('/api/v2/{secure_path}/stat/getRanking', {
          params: {
            path: adminPathParams(),
            query: { type: 'server_traffic_rank', limit: 10, ...nodeRankResolved.params },
          },
        }),
      ),
    enabled: nodeRankResolved.valid,
  });

  // 用户流量排行：与节点排行同一口径（v2_stat_user 日聚合，u/d/total 字段，Top 10）。
  // 选 getRanking?type=user_consumption_rank 而不是 getTrafficRank?type=user：
  // 后者默认 7 天窗口且只给单值 total，没有 u/d 分拆，画不出与节点排行一致的上下行堆叠条形图。
  // 另注意：之前昨日查询传的是 start_time/end_time，但后端 StatRankingQuery 的字段名
  // 是 start_at/end_at，旧参数会被静默忽略、实际一直查的今日窗口；本次改用正确的参数名。
  const userRankResolved = useMemo(
    () => resolveRankRange(userRankRange, userCustomStart, userCustomEnd),
    [userRankRange, userCustomStart, userCustomEnd],
  );

  const userRankQuery = useQuery({
    queryKey: ['admin', 'stat', 'user-rank', userRankResolved.params],
    queryFn: async () =>
      unwrapEnvelope(
        await apiClient.GET('/api/v2/{secure_path}/stat/getRanking', {
          params: {
            path: adminPathParams(),
            query: { type: 'user_consumption_rank', limit: 10, ...userRankResolved.params },
          },
        }),
      ),
    enabled: userRankResolved.valid,
  });

  const systemStatusQuery = useQuery({
    queryKey: ['admin', 'system', 'status'],
    queryFn: async () =>
      unwrapEnvelope(
        await apiClient.GET('/api/v2/{secure_path}/system/getSystemStatus', {
          params: { path: adminPathParams() },
        }),
      ),
  });

  // 队列状态：与 /system 页同一接口、同一口径（SystemPage 的状态卡片只画了其中三项）。
  const queueStatsQuery = useQuery({
    queryKey: ['admin', 'system', 'queue-stats'],
    queryFn: async () =>
      unwrapEnvelope(
        await apiClient.GET('/api/v2/{secure_path}/system/getQueueStats', {
          params: { path: adminPathParams() },
        }),
      ),
    refetchInterval: pollingInterval(30_000),
  });

  const failedJobsQuery = useQuery({
    queryKey: ['admin', 'system', 'failed-jobs', 1],
    queryFn: async () =>
      unwrapEnvelope(
        await apiClient.GET('/api/v2/{secure_path}/system/getHorizonFailedJobs', {
          params: { path: adminPathParams(), query: { current: 1, page_size: 5 } },
        }),
      ),
    refetchInterval: pollingInterval(30_000),
  });

  const s = statsQuery.data;
  const orderChartData = useMemo(
    () => parseDailyOrderPoints(orderTrendQuery.data?.list ?? []),
    [orderTrendQuery.data?.list],
  );

  const nodeRankChartData = useMemo(
    () => parseServerRankPoints(nodeRankQuery.data).slice(0, 10),
    [nodeRankQuery.data],
  );

  const userRankChartData = useMemo(
    () => parseUserRankPoints(userRankQuery.data).slice(0, 10),
    [userRankQuery.data],
  );

  const handleRefreshAll = () => {
    void statsQuery.refetch();
    void orderTrendQuery.refetch();
    void nodeRankQuery.refetch();
    void userRankQuery.refetch();
    void queueStatsQuery.refetch();
    void failedJobsQuery.refetch();
    void systemStatusQuery.refetch();
  };

  return (
    <div className="space-y-6">
      {/* Hero masthead: soft pine-tinted paper (round 5). The KPI strip
          directly below carries every figure once, correctly labelled --
          the old ink slab duplicated today-income/online/tickets and
          showed totalUsers under the "new users this month" label.
          Unique hero content kept: scheduler state + refresh. */}
      <section className="xb-soft-panel overflow-hidden rounded-[1.25rem]">
        <div className="grid gap-4 p-5 sm:p-6 lg:grid-cols-[minmax(0,1fr)_auto] lg:items-end">
          <div className="min-w-0">
            <div className="mb-3 h-1 w-10 rounded-full bg-brand" aria-hidden="true" />
            <h1 className="text-[26px] leading-[1.2] font-[750] tracking-[-0.02em] text-foreground">{t('dashboard.k013')}</h1>
            <p className="mt-2 max-w-xl text-sm leading-relaxed text-secondary">
              {t('dashboard.k068')}
            </p>
          </div>
          <div className="flex shrink-0 flex-wrap items-center gap-2.5">
            {systemStatusQuery.data && (
              <span className="inline-flex min-h-11 shrink-0 items-center gap-2 whitespace-nowrap rounded-xl border border-border bg-surface px-3.5 py-1.5 text-sm font-medium text-secondary shadow-2xs">
                <span
                  className={cn(
                    'h-2 w-2 rounded-full',
                    systemStatusQuery.data.schedule ? 'bg-success' : 'bg-warning',
                  )}
                />
                <span>{t('dashboard.k067', { v0: systemStatusQuery.data.schedule ? t('dashboard.k014') : t('dashboard.k015') })}</span>
              </span>
            )}
            <Button
              type="button"
              variant="outline"
              size="sm"
              disabled={statsQuery.isFetching}
              onClick={handleRefreshAll}
              className="min-h-11 shrink-0"
            >
              <RefreshCw className={cn('h-3.5 w-3.5', statsQuery.isFetching && 'animate-spin')} />
              <span>{t('dashboard.k016')}</span>
            </Button>
          </div>
        </div>
      </section>

      {/* KPI ledger strip: asymmetric, month income leads */}
      <div className="grid grid-cols-1 gap-4 sm:grid-cols-2 lg:grid-cols-12">
        <div className="xb-surface rounded-2xl p-5 lg:col-span-3">
          <div className="flex items-center justify-between text-xs font-medium text-secondary">
            <span>{t('dashboard.k017')}</span>
            <div className="flex h-8 w-8 items-center justify-center rounded-lg bg-brand-soft text-brand">
              <Coins className="h-4 w-4" />
            </div>
          </div>
          <div className="mt-3 flex items-baseline justify-between gap-2">
            <span className="font-display text-2xl font-bold text-foreground tabular-nums">
              {formatCents(s?.todayIncome)}
            </span>
            {s && <GrowthBadge value={s.dayIncomeGrowth} />}
          </div>
          <p className="mt-2.5 text-xs text-muted tabular-nums">
            {t('dashboard.k066', { v0: formatBytes(s?.todayTraffic.total) })}
          </p>
        </div>

        <div className="xb-surface rounded-2xl p-5 lg:col-span-4">
          <div className="flex items-center justify-between text-xs font-medium text-secondary">
            <span>{t('dashboard.k018')}</span>
            <div className="flex h-8 w-8 items-center justify-center rounded-lg bg-success/12 text-success">
              <TrendingUp className="h-4 w-4" />
            </div>
          </div>
          <div className="mt-3 flex items-baseline justify-between gap-2">
            <span className="font-display text-2xl font-bold text-foreground tabular-nums">
              {formatCents(s?.currentMonthIncome)}
            </span>
            {s && <GrowthBadge value={s.monthIncomeGrowth} />}
          </div>
          <p className="mt-2.5 text-xs text-muted tabular-nums">
            {t('dashboard.k065', { v0: formatCents(s?.lastMonthIncome), v1: formatCents(s?.commissionPendingTotal) })}
          </p>
        </div>

        <div className="xb-surface rounded-2xl p-5 lg:col-span-2">
          <div className="flex items-center justify-between text-xs font-medium text-secondary">
            <span>{t('dashboard.k019')}</span>
            <div className="flex h-8 w-8 items-center justify-center rounded-lg bg-brand-soft text-brand">
              <Users className="h-4 w-4" />
            </div>
          </div>
          <div className="mt-3 flex items-baseline justify-between gap-2">
            <span className="font-display text-2xl font-bold text-foreground tabular-nums">
              {s?.currentMonthNewUsers ?? 0}
            </span>
            {s && <GrowthBadge value={s.userGrowth} />}
          </div>
          <p className="mt-2.5 text-xs text-muted tabular-nums">
            {t('dashboard.k064', { v0: s?.totalUsers ?? 0, v1: s?.activeUsers ?? 0 })}
          </p>
        </div>

        <div className="xb-surface rounded-2xl p-5 lg:col-span-3">
          <div className="flex items-center justify-between text-xs font-medium text-secondary">
            <span>{t('dashboard.k020')}</span>
            <div className="flex h-8 w-8 items-center justify-center rounded-lg bg-brand-soft text-brand">
              <Activity className="h-4 w-4" />
            </div>
          </div>
          <div className="mt-3 flex items-baseline justify-between gap-2 tabular-nums">
            <span className="font-display text-2xl font-bold text-foreground">
              {s?.onlineUsers ?? 0}{' '}
              <span className="font-sans text-xs font-normal text-secondary">{t('dashboard.k021')}</span>
            </span>
            <span className="text-xs font-medium text-secondary">{t('dashboard.k063', { v0: s?.onlineNodes ?? 0 })}</span>
          </div>
          <div className="mt-2.5 flex items-center justify-between text-xs text-muted tabular-nums">
            <span>{t('dashboard.k062', { v0: s?.onlineDevices ?? 0 })}</span>
            <Link to="/tickets" className="inline-flex items-center gap-1 font-medium text-brand hover:underline">
              <MessageSquare className="h-3 w-3" />
              <span>{t('dashboard.k061', { v0: s?.ticketPendingTotal ?? 0 })}</span>
            </Link>
          </div>
        </div>
      </div>

      {/* Charts Row: Revenue Trend + Node Traffic Ranking */}
      <div className="grid grid-cols-1 gap-6 lg:grid-cols-12">
        {/* Daily Revenue & Commission Trend */}
        <section className="xb-surface min-w-0 overflow-hidden rounded-2xl p-6 lg:col-span-8">
          <div className="mb-5 flex flex-wrap items-center justify-between gap-2">
            <div>
              <h2 className="text-base font-bold text-foreground">{t('dashboard.k022')}</h2>
              <p className="mt-0.5 text-xs text-secondary tabular-nums">
                {t('dashboard.k060', { v0: formatCents(orderTrendQuery.data?.summary.paid_total), v1: orderTrendQuery.data?.summary.paid_count ?? 0, v2: formatCents(orderTrendQuery.data?.summary.commission_total) })}
              </p>
            </div>

            <RangePresetPills
              presets={INCOME_RANGE_LABELS}
              value={incomeRange}
              onChange={setIncomeRange}
            />
          </div>

          {incomeRange === 'custom' && (
            <CustomDateRangeInputs
              start={customStartDate}
              end={customEndDate}
              onStartChange={setCustomStartDate}
              onEndChange={setCustomEndDate}
            />
          )}

          {!incomeRangeResolved.valid ? (
            <div className="flex h-72 items-center justify-center text-sm text-secondary">
              {customStartDate && customEndDate
                ? t('dashboard.k011')
                : t('dashboard.k023')}
            </div>
          ) : orderChartData.length === 0 ? (
            <div className="flex h-72 items-center justify-center text-sm text-secondary">
              {t('dashboard.k059')}
            </div>
          ) : (
            <div className="h-72 w-full min-w-0">
              <ResponsiveContainer width="100%" height="100%" minWidth={0}>
                <AreaChart data={orderChartData} margin={{ top: 8, right: 12, left: 0, bottom: 0 }}>
                  <defs>
                    <linearGradient id="paidFill" x1="0" y1="0" x2="0" y2="1">
                      <stop offset="5%" stopColor="var(--brand)" stopOpacity={0.28} />
                      <stop offset="95%" stopColor="var(--brand)" stopOpacity={0} />
                    </linearGradient>
                    <linearGradient id="commFill" x1="0" y1="0" x2="0" y2="1">
                      <stop offset="5%" stopColor="var(--success)" stopOpacity={0.18} />
                      <stop offset="95%" stopColor="var(--success)" stopOpacity={0} />
                    </linearGradient>
                  </defs>
                  <CartesianGrid strokeDasharray="3 3" stroke="var(--border)" vertical={false} />
                  <XAxis dataKey="date" tick={{ fontSize: 11, fill: 'var(--secondary)' }} axisLine={false} tickLine={false} />
                  <YAxis tick={{ fontSize: 11, fill: 'var(--secondary)' }} axisLine={false} tickLine={false} />
                  <Tooltip
                    contentStyle={{
                      backgroundColor: 'var(--surface)',
                      borderColor: 'var(--border)',
                      borderRadius: '0.75rem',
                      boxShadow: 'var(--shadow-elevated)',
                      fontSize: '12px',
                    }}
                  />
                  <Area
                    type="monotone"
                    dataKey="paidYuan"
                    name={t('dashboard.k024')}
                    stroke="var(--brand)"
                    strokeWidth={2.2}
                    fill="url(#paidFill)"
                  />
                  <Area
                    type="monotone"
                    dataKey="commissionYuan"
                    name={t('dashboard.k025')}
                    stroke="var(--success)"
                    strokeWidth={1.8}
                    fill="url(#commFill)"
                  />
                </AreaChart>
              </ResponsiveContainer>
            </div>
          )}
        </section>

        {/* Node Traffic Ranking Bar Chart */}
        <section className="xb-surface min-w-0 overflow-hidden rounded-2xl p-6 lg:col-span-4">
          <div className="mb-5 flex flex-wrap items-center justify-between gap-2">
            <div className="flex items-center gap-2">
              <Server className="h-4 w-4 text-brand" />
              <h2 className="text-base font-bold text-foreground">{t('dashboard.k026')}</h2>
            </div>

            <RangePresetPills
              presets={RANK_RANGE_LABELS}
              value={nodeRankRange}
              onChange={setNodeRankRange}
            />
          </div>

          {nodeRankRange === 'custom' && (
            <CustomDateRangeInputs
              start={nodeCustomStart}
              end={nodeCustomEnd}
              onStartChange={setNodeCustomStart}
              onEndChange={setNodeCustomEnd}
            />
          )}

          {!nodeRankResolved.valid ? (
            <div className="flex h-72 items-center justify-center text-sm text-secondary">
              {nodeCustomStart && nodeCustomEnd
                ? t('dashboard.k011')
                : t('dashboard.k023')}
            </div>
          ) : nodeRankChartData.length === 0 ? (
            <div className="flex h-72 items-center justify-center text-sm text-secondary">
              {t('dashboard.k058')}
            </div>
          ) : (
            <div className="h-72 w-full min-w-0">
              <ResponsiveContainer width="100%" height="100%" minWidth={0}>
                <BarChart
                  data={nodeRankChartData}
                  layout="vertical"
                  margin={{ top: 4, right: 16, left: 8, bottom: 4 }}
                >
                  <CartesianGrid strokeDasharray="3 3" stroke="var(--border)" horizontal={false} />
                  <XAxis type="number" tick={{ fontSize: 11, fill: 'var(--secondary)' }} axisLine={false} tickLine={false} />
                  <YAxis
                    type="category"
                    dataKey="name"
                    width={108}
                    interval={0}
                    tick={{ fontSize: 11, fill: 'var(--fg)' }}
                    axisLine={false}
                    tickLine={false}
                  />
                  <Tooltip
                    contentStyle={{
                      backgroundColor: 'var(--surface)',
                      borderColor: 'var(--border)',
                      borderRadius: '0.75rem',
                      boxShadow: 'var(--shadow-elevated)',
                      fontSize: '12px',
                    }}
                  />
                  <Bar
                    dataKey="downloadGB"
                    name={t('dashboard.k027')}
                    stackId="traffic"
                    fill="var(--brand)"
                    radius={[0, 0, 0, 0]}
                  />
                  <Bar
                    dataKey="uploadGB"
                    name={t('dashboard.k028')}
                    stackId="traffic"
                    fill="var(--chart-2)"
                    radius={[0, 5, 5, 0]}
                  />
                </BarChart>
              </ResponsiveContainer>
            </div>
          )}
        </section>
      </div>

      {/* User ranking beside traffic totals */}
      <div className="grid grid-cols-1 gap-6 lg:grid-cols-12">
      <section className="xb-surface min-w-0 overflow-hidden rounded-2xl p-6 lg:col-span-8">
        <div className="mb-5 flex flex-wrap items-center justify-between gap-2">
          <div className="flex items-center gap-2">
            <Users className="h-4 w-4 text-brand" />
            <h2 className="text-base font-bold text-foreground">{t('dashboard.k029')}</h2>
          </div>
          <RangePresetPills
            presets={RANK_RANGE_LABELS}
            value={userRankRange}
            onChange={setUserRankRange}
          />
        </div>

        {userRankRange === 'custom' && (
          <CustomDateRangeInputs
            start={userCustomStart}
            end={userCustomEnd}
            onStartChange={setUserCustomStart}
            onEndChange={setUserCustomEnd}
          />
        )}

        {!userRankResolved.valid ? (
          <div className="flex h-72 items-center justify-center text-sm text-secondary">
            {userCustomStart && userCustomEnd
              ? t('dashboard.k011')
              : t('dashboard.k023')}
          </div>
        ) : userRankChartData.length === 0 ? (
          <div className="flex h-72 items-center justify-center text-sm text-secondary">
            {t('dashboard.k057')}
          </div>
        ) : (
          <div className="h-72 w-full min-w-0">
            <ResponsiveContainer width="100%" height="100%" minWidth={0}>
              <BarChart
                data={userRankChartData}
                layout="vertical"
                margin={{ top: 4, right: 16, left: 8, bottom: 4 }}
              >
                <CartesianGrid strokeDasharray="3 3" stroke="var(--border)" horizontal={false} />
                <XAxis type="number" tick={{ fontSize: 11, fill: 'var(--secondary)' }} axisLine={false} tickLine={false} />
                <YAxis
                  type="category"
                  dataKey="name"
                  width={220}
                  interval={0}
                  tick={{ fontSize: 11, fill: 'var(--fg)' }}
                  tickFormatter={(value: string) =>
                    value.length > 28 ? `${value.slice(0, 28)}…` : value
                  }
                  axisLine={false}
                  tickLine={false}
                />
                <Tooltip
                  contentStyle={{
                    backgroundColor: 'var(--surface)',
                    borderColor: 'var(--border)',
                    borderRadius: '0.75rem',
                    boxShadow: 'var(--shadow-elevated)',
                    fontSize: '12px',
                  }}
                />
                <Bar
                  dataKey="downloadGB"
                  name={t('dashboard.k027')}
                  stackId="traffic"
                  fill="var(--brand)"
                  radius={[0, 0, 0, 0]}
                />
                <Bar
                  dataKey="uploadGB"
                  name={t('dashboard.k028')}
                  stackId="traffic"
                  fill="var(--chart-2)"
                  radius={[0, 5, 5, 0]}
                />
              </BarChart>
            </ResponsiveContainer>
          </div>
        )}
      </section>

      <div className="grid grid-cols-1 gap-4 lg:col-span-4">
        <div className="xb-surface rounded-2xl p-5 tabular-nums">
          <span className="text-xs font-medium text-secondary">{t('dashboard.k030')}</span>
          <p className="mt-1.5 font-display text-lg font-bold text-foreground">
            {formatBytes(s?.todayTraffic.total)}
          </p>
          <p className="mt-1 text-xs text-muted">
            ↑ {formatBytes(s?.todayTraffic.upload)} · ↓ {formatBytes(s?.todayTraffic.download)}
          </p>
        </div>

        <div className="xb-surface rounded-2xl p-5 tabular-nums">
          <span className="text-xs font-medium text-secondary">{t('dashboard.k031')}</span>
          <p className="mt-1.5 font-display text-lg font-bold text-foreground">
            {formatBytes(s?.monthTraffic.total)}
          </p>
          <p className="mt-1 text-xs text-muted">
            ↑ {formatBytes(s?.monthTraffic.upload)} · ↓ {formatBytes(s?.monthTraffic.download)}
          </p>
        </div>

        <div className="xb-surface rounded-2xl p-5 tabular-nums">
          <span className="text-xs font-medium text-secondary">{t('dashboard.k032')}</span>
          <p className="mt-1.5 font-display text-lg font-bold text-foreground">
            {formatBytes(s?.totalTraffic.total)}
          </p>
          <p className="mt-1 text-xs text-muted">
            {t('dashboard.k056', { v0: formatCents(s?.currentMonthCommissionPayout) })}
          </p>
        </div>
      </div>

      </div>

      {/* Queue + failed jobs side by side */}
      <div className="grid grid-cols-1 gap-6 xl:grid-cols-2">
      {/* Queue Status: same endpoints and wording as /system (SystemPage) */}
      <section className="xb-surface min-w-0 overflow-hidden rounded-2xl p-6">
        <div className="mb-5 flex flex-wrap items-center justify-between gap-2">
          <div className="flex items-center gap-2">
            <Activity className="h-4 w-4 text-brand" />
            <h2 className="text-base font-bold text-foreground">{t('dashboard.k033')}</h2>
          </div>
          {queueStatsQuery.data && (
            <span className="inline-flex items-center gap-2 rounded-xl border border-border bg-surface px-3 py-1.5 text-xs font-medium text-secondary">
              <span
                className={cn(
                  'h-2 w-2 rounded-full',
                  queueStatsQuery.data.status ? 'bg-success' : 'bg-warning',
                )}
              />
              <span>{t('dashboard.k055', { v0: queueStatsQuery.data.status ? t('dashboard.k034') : t('dashboard.k015') })}</span>
            </span>
          )}
        </div>

        {queueStatsQuery.isError ? (
          <p className="text-sm text-secondary">{t('dashboard.k035')}</p>
        ) : (
          <div className="grid grid-cols-2 gap-4 sm:grid-cols-3">
            <div className="rounded-xl border border-border bg-surface p-4">
              <span className="text-xs text-secondary">{t('dashboard.k036')}</span>
              <p className="mt-1 text-lg font-semibold text-foreground">
                {queueStatsQuery.data?.status ? t('dashboard.k034') : t('dashboard.k015')}
              </p>
            </div>
            <div className="rounded-xl border border-border bg-surface p-4 tabular-nums">
              <span className="text-xs text-secondary">{t('dashboard.k037')}</span>
              <p className="mt-1 text-lg font-semibold text-foreground">
                {queueStatsQuery.data?.processes ?? 0}
              </p>
            </div>
            <div className="rounded-xl border border-border bg-surface p-4 tabular-nums">
              <span className="text-xs text-secondary">{t('dashboard.k038')}</span>
              <p className="mt-1 text-lg font-semibold text-foreground">
                {Math.round(queueStatsQuery.data?.jobsPerMinute ?? 0)}
              </p>
            </div>
            <div
              role="button"
              tabIndex={0}
              onClick={() => openJobRuns(true)}
              onKeyDown={(e) => {
                if (e.key === 'Enter' || e.key === ' ') {
                  e.preventDefault();
                  openJobRuns(true);
                }
              }}
              className="rounded-xl border border-border bg-surface p-4 tabular-nums cursor-pointer transition-colors hover:border-brand/60 hover:bg-brand-soft/40"
            >
              <span className="text-xs text-secondary">{t('dashboard.k039')}</span>
              <p className="mt-1 text-lg font-semibold text-foreground">
                {queueStatsQuery.data?.recentJobs ?? 0}
              </p>
            </div>
            <div
              role="button"
              tabIndex={0}
              onClick={() => openJobRuns(false)}
              onKeyDown={(e) => {
                if (e.key === 'Enter' || e.key === ' ') {
                  e.preventDefault();
                  openJobRuns(false);
                }
              }}
              className="rounded-xl border border-border bg-surface p-4 tabular-nums cursor-pointer transition-colors hover:border-brand/60 hover:bg-brand-soft/40"
            >
              <span className="text-xs text-secondary">{t('dashboard.k040')}</span>
              <p className="mt-1 text-lg font-semibold text-danger">
                {queueStatsQuery.data?.failedJobs ?? 0}
              </p>
            </div>
          </div>
        )}

      </section>

      {/* Job Details: recent failed jobs */}
      <section className="xb-surface min-w-0 overflow-hidden rounded-2xl p-6">
        <div className="mb-5 flex flex-wrap items-center justify-between gap-2">
          <div className="flex items-center gap-2">
            <AlertTriangle className="h-4 w-4 text-brand" />
            <h2 className="text-base font-bold text-foreground">{t('dashboard.k048')}</h2>
            <span className="text-xs text-secondary">{t('dashboard.k049')}</span>
          </div>
          <Link
            to="/system"
            className="inline-flex items-center gap-1 text-xs font-medium text-brand hover:underline"
          >
            <span>{t('dashboard.k050')}</span>
            <ArrowRight className="h-3.5 w-3.5" />
          </Link>
        </div>

        {failedJobsQuery.isError ? (
          <p className="text-sm text-secondary">{t('dashboard.k051')}</p>
        ) : (failedJobsQuery.data?.data.length ?? 0) === 0 ? (
          <div className="flex h-24 items-center justify-center text-sm text-secondary">
            {t('dashboard.k053')}
          </div>
        ) : (
          <ul className="divide-y divide-border/60">
            {failedJobsQuery.data?.data.map((job) => (
              <li key={job.id} className="py-3 first:pt-0 last:pb-0">
                <div className="flex flex-wrap items-baseline justify-between gap-2">
                  <span className="min-w-0 truncate text-sm font-medium text-foreground">
                    {job.name}
                  </span>
                  <span className="shrink-0 text-xs text-secondary tabular-nums">
                    {formatDateTime(job.failed_at)}
                  </span>
                </div>
                <p className="mt-0.5 text-xs text-secondary">
                  {t('dashboard.k044')} <span className="font-mono">{job.queue}</span>
                </p>
                {job.exception && (
                  <p className="mt-1 line-clamp-2 text-xs text-muted">{job.exception}</p>
                )}
              </li>
            ))}
          </ul>
        )}
      </section>
      </div>
    </div>
  );
}
