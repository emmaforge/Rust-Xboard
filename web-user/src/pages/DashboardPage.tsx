import { useQuery } from '@tanstack/react-query';
import { Link } from '@tanstack/react-router';
import {
  ArrowUpRight,
  Bell,
  Check,
  ChevronRight,
  Copy,
  CreditCard,
  ExternalLink,
  MessageSquare,
  QrCode,
  Receipt,
  Users,
  Wallet,
} from 'lucide-react';
import { SafeQrCode } from '@/components/SafeQrCode';
import { useEffect, useMemo, useState } from 'react';
import { Markdown } from '@/components/Markdown';
import { apiClient, type Schemas, unwrapEnvelope, unwrapRaw } from '@/api/client';
import { Button } from '@/components/ui/button';
import { Progress } from '@/components/ui/controls';
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogHeader,
  DialogTitle,
} from '@/components/ui/dialog';
import {
  buildClientSchemeUrl,
  type ClientSchemeTarget,
  formatBytes,
  formatCents,
  formatDate,
} from '@/lib/format';
import { copyTextToClipboard } from '@/lib/clipboard';
import { QueryError } from '@/components/ui/query-state';
import { isSafeImageUrl } from '@/lib/safeUrl';
import { useI18n } from '@/providers/i18n';
import { useToast } from '@/providers/toast';

const SEEN_NOTICE_STORAGE_KEY = 'xboard_seen_notice_ids';

const CLIENT_TARGETS: readonly { id: ClientSchemeTarget; label: string; platform: string }[] = [
  { id: 'clash', label: 'Clash', platform: 'Windows / macOS / Android' },
  { id: 'mihomo', label: 'Mihomo', platform: 'Clash Meta Core' },
  { id: 'singbox', label: 'Sing-box', platform: 'Universal Core' },
  { id: 'shadowrocket', label: 'Shadowrocket', platform: 'iOS / iPadOS' },
  { id: 'surge', label: 'Surge', platform: 'iOS / macOS' },
  { id: 'quantumultx', label: 'Quantumult X', platform: 'iOS / iPadOS' },
] as const;

export function DashboardPage() {
  const { t } = useI18n();
  const toast = useToast();

  const [copiedSub, setCopiedSub] = useState(false);
  const [qrOpen, setQrOpen] = useState(false);
  const [activeNotice, setActiveNotice] = useState<Schemas['NoticeDto'] | null>(null);

  const subQuery = useQuery({
    queryKey: ['user', 'subscribe'],
    queryFn: async () => unwrapEnvelope(await apiClient.GET('/api/v1/user/getSubscribe')),
  });

  const statQuery = useQuery({
    queryKey: ['user', 'stat'],
    queryFn: async () => unwrapEnvelope(await apiClient.GET('/api/v1/user/getStat')),
  });

  const noticesQuery = useQuery({
    queryKey: ['user', 'notices'],
    queryFn: async () => unwrapRaw(await apiClient.GET('/api/v1/user/notice/fetch')),
  });

  const trafficQuery = useQuery({
    queryKey: ['user', 'traffic-log'],
    queryFn: async () => unwrapEnvelope(await apiClient.GET('/api/v1/user/stat/getTrafficLog')),
  });

  const userInfoQuery = useQuery({
    queryKey: ['user', 'info'],
    queryFn: async () => unwrapEnvelope(await apiClient.GET('/api/v1/user/info')),
  });
  const commConfigQuery = useQuery({
    queryKey: ['user', 'comm', 'config'],
    queryFn: async () => unwrapEnvelope(await apiClient.GET('/api/v1/user/comm/config')),
    staleTime: 120_000,
  });
  const currencySymbol = commConfigQuery.data?.currency_symbol ?? '¥';

  const notices = noticesQuery.data?.data ?? [];

  // Auto-popup unread latest announcement once per notice ID
  useEffect(() => {
    // Seen notices are scoped per account email so identity switches on
    // a shared browser do not hide/show another user's announcements.
    const email = subQuery.data?.email;
    if (!email || notices.length === 0) return;
    try {
      const raw = window.localStorage.getItem(SEEN_NOTICE_STORAGE_KEY);
      const parsed: unknown = raw ? JSON.parse(raw) : {};
      const seen: Record<string, number[]> =
        typeof parsed === 'object' && parsed !== null ? (parsed as Record<string, number[]>) : {};
      const mine = Array.isArray(seen[email]) ? seen[email] : [];
      const unread = notices.filter((n) => !mine.includes(n.id));
      if (unread.length > 0) setActiveNotice(unread[0] ?? null);
    } catch {
      // ignore storage failure
    }
  }, [notices, subQuery.data?.email]);

  const handleCopySubUrl = async (url: string) => {
    if (await copyTextToClipboard(url)) {
      setCopiedSub(true);
      toast.success(t('common.copied'));
      window.setTimeout(() => setCopiedSub(false), 2000);
    } else {
      toast.error(t('Request failed, please try again later'));
    }
  };

  const sub = subQuery.data;
  const hasPlan = Boolean(sub?.plan_id);
  const usedBytes = sub ? Math.max(0, sub.u) + Math.max(0, sub.d) : 0;
  const totalBytes = sub?.transfer_enable ?? 0;
  const unlimitedTraffic = hasPlan && totalBytes === 0;
  const remainingBytes = Math.max(0, totalBytes - usedBytes);
  const usedPercent = totalBytes > 0 ? Math.min(100, (usedBytes / totalBytes) * 100) : 0;
  const isExpired =
    sub?.expired_at !== null &&
    sub?.expired_at !== undefined &&
    sub.expired_at > 0 &&
    sub.expired_at * 1000 <= Date.now();

  const progressTone =
    usedPercent >= 92 ? 'bg-danger' : usedPercent >= 78 ? 'bg-warning' : 'bg-brand';

  const pendingOrders = statQuery.data?.[0] ?? 0;
  const openTickets = statQuery.data?.[1] ?? 0;
  const invitedUsers = statQuery.data?.[2] ?? 0;

  const trafficLogs = useMemo(
    () => [...(trafficQuery.data ?? [])].sort((a, b) => b.record_at - a.record_at).slice(0, 10),
    [trafficQuery.data],
  );
  const maxDailyTraffic = useMemo(() => {
    let peak = 1;
    for (const item of trafficLogs) {
      const sum = item.u + item.d;
      if (sum > peak) peak = sum;
    }
    return peak;
  }, [trafficLogs]);

  return (
    <div className="space-y-7">
      {/* Page Header */}
      <div className="flex flex-col gap-3 sm:flex-row sm:items-end sm:justify-between">
        <div>
          <h1 className="text-2xl font-bold tracking-tight text-foreground">{t('dash.welcome')}</h1>
          {sub?.email && <p className="mt-1 text-sm text-secondary">{sub.email}</p>}
        </div>
        <Button asChild variant="outline" size="sm">
          <Link to="/plans">
            <CreditCard className="h-4 w-4 text-brand" />
            <span>{t('nav.plans')}</span>
          </Link>
        </Button>
      </div>

      {/* Subscription Quota & Quick Import Stage */}
      {subQuery.isError && !sub ? (
        <QueryError onRetry={() => void subQuery.refetch()} />
      ) : subQuery.isLoading ? (
        <div className="xb-surface rounded-2xl p-8 text-sm text-secondary">
          {t('common.loading')}
        </div>
      ) : !hasPlan || !sub ? (
        <div className="xb-surface relative overflow-hidden rounded-2xl p-7 sm:p-9">
          <div
            className="pointer-events-none absolute -top-24 -right-24 h-64 w-64 rounded-full bg-brand/10 blur-3xl"
            aria-hidden="true"
          />
          <h2 className="text-xl font-bold text-foreground">{t('dash.noPlanTitle')}</h2>
          <p className="mt-2 max-w-xl text-sm text-secondary leading-relaxed">
            {t('dash.noPlanDesc')}
          </p>
          <div className="mt-6">
            <Button asChild>
              <Link to="/plans">
                <span>{t('dash.buyPlanCta')}</span>
                <ArrowUpRight className="h-4 w-4" />
              </Link>
            </Button>
          </div>
        </div>
      ) : (
        <div className="grid grid-cols-1 gap-6 lg:grid-cols-12">
          {/* Left: Subscription Pass & Quota Meter */}
          <section className="xb-surface relative overflow-hidden rounded-2xl p-6 sm:p-7 lg:col-span-7 flex flex-col justify-between gap-7">
            <div
              className="pointer-events-none absolute inset-x-0 top-0 h-28 bg-gradient-to-b from-brand/[0.06] to-transparent"
              aria-hidden="true"
            />

            <div className="relative flex flex-wrap items-start justify-between gap-4">
              <div>
                <p className="text-xs font-medium text-secondary">{t('dash.currentPlan')}</p>
                <h2 className="mt-1 text-2xl font-bold text-foreground">
                  {sub.plan?.name ?? `#${sub.plan_id}`}
                </h2>
              </div>
              <div className="text-start sm:text-end">
                <p className="text-xs font-medium text-secondary">{t('dash.expireAt')}</p>
                <p className="mt-1 text-sm font-semibold text-foreground tabular-nums">
                  {sub.expired_at ? formatDate(sub.expired_at) : t('dash.permanent')}
                  {isExpired && (
                    <span className="ms-2 rounded-md bg-danger/15 px-2 py-0.5 text-xs font-medium text-danger">
                      {t('dash.expired')}
                    </span>
                  )}
                </p>
                {sub.reset_day !== null && sub.reset_day !== undefined && sub.reset_day > 0 && (
                  <p className="mt-0.5 text-xs font-medium text-brand tabular-nums">
                    {t('dash.resetInDays', { days: sub.reset_day })}
                  </p>
                )}
              </div>
            </div>

            <div className="relative space-y-3">
              <div className="flex items-baseline justify-between gap-3">
                <span className="text-sm font-medium text-secondary">
                  {t('dash.remainingTraffic')}
                </span>
                <span
                  dir="ltr"
                  className="inline-block font-display text-3xl sm:text-4xl font-bold tracking-tight text-foreground tabular-nums"
                >
                  {unlimitedTraffic ? t('dash.unlimitedTraffic') : formatBytes(remainingBytes)}
                </span>
              </div>

              <Progress
                value={usedPercent}
                className="h-3"
                indicatorClassName={progressTone}
              />

              <div className="flex flex-wrap items-center justify-between gap-2 text-xs text-secondary tabular-nums">
                <span>
                  {t('dash.usedTraffic', {
                    used: formatBytes(usedBytes),
                    total: unlimitedTraffic ? t('dash.unlimitedTraffic') : formatBytes(totalBytes),
                  })}
                </span>
                <span>
                  {t('dash.uploadDownload', {
                    up: formatBytes(sub.u),
                    down: formatBytes(sub.d),
                  })}
                </span>
              </div>
            </div>

            <div className="relative grid grid-cols-2 gap-4 border-t border-border/80 pt-4 text-sm">
              <div>
                <span className="text-xs text-secondary">{t('dash.speedLimit')}</span>
                <p className="mt-0.5 font-semibold text-foreground tabular-nums">
                  {sub.speed_limit && sub.speed_limit > 0 ? (
                    <span dir="ltr" className="inline-block">
                      {`${sub.speed_limit} Mbps`}
                    </span>
                  ) : (
                    t('dash.unlimitedSpeed')
                  )}
                </p>
              </div>
              <div>
                <span className="text-xs text-secondary">{t('dash.deviceLimit')}</span>
                <p className="mt-0.5 font-semibold text-foreground tabular-nums">
                  {sub.device_limit && sub.device_limit > 0 ? String(sub.device_limit) : t('dash.unlimitedDevices')}
                </p>
              </div>
            </div>
          </section>

          {/* Right: One-Click Client Launchpad */}
          <section className="xb-surface rounded-2xl p-6 sm:p-7 lg:col-span-5 flex flex-col justify-between gap-5">
            <div>
              <h2 className="text-lg font-bold text-foreground">{t('dash.quickImport')}</h2>
              <p className="mt-1 text-sm text-secondary leading-relaxed">
                {t('dash.quickImportDesc')}
              </p>

              {sub.subscribe_url ? (
                <>
                  <div className="mt-5 flex items-center gap-2.5">
                    <Button
                      type="button"
                      className="flex-1"
                      onClick={() => void handleCopySubUrl(sub.subscribe_url)}
                    >
                      {copiedSub ? <Check className="h-4 w-4" /> : <Copy className="h-4 w-4" />}
                      <span>{t('dash.copySubLink')}</span>
                    </Button>
                    <Button
                      type="button"
                      variant="outline"
                      onClick={() => setQrOpen(true)}
                    >
                      <QrCode className="h-4 w-4" />
                      <span>{t('dash.showQrCode')}</span>
                    </Button>
                  </div>
                </>
              ) : (
                <p className="mt-5 text-sm text-secondary leading-relaxed">
                  {t('dash.subUrlNotConfigured')}
                </p>
              )}
            </div>

            {sub.subscribe_url && (
              <div className="grid grid-cols-2 gap-2.5">
              {CLIENT_TARGETS.map((client) => (
                <a
                  key={client.id}
                  href={buildClientSchemeUrl(
                    client.id,
                    sub.subscribe_url,
                    commConfigQuery.data?.app_name?.trim() || undefined,
                  )}
                  className="group flex items-center justify-between rounded-xl border border-border/85 bg-subtle/45 px-3.5 py-2.5 text-start transition-[border-color,background-color] duration-180 ease-[cubic-bezier(0.22,1,0.36,1)] hover:border-brand/50 hover:bg-brand-soft"
                >
                  <div className="min-w-0">
                    <p className="truncate text-xs font-semibold text-foreground group-hover:text-brand">
                      {client.label}
                    </p>
                    <p dir="ltr" className="truncate text-[11px] text-muted text-start rtl:text-end">
                      {client.platform}
                    </p>
                  </div>
                  <ExternalLink className="h-3.5 w-3.5 shrink-0 text-muted group-hover:text-brand transition-colors duration-150" />
                </a>
              ))}
              </div>
            )}
          </section>
        </div>
      )}

      {(statQuery.isError || userInfoQuery.isError) && (
        <QueryError
          onRetry={() => {
            void statQuery.refetch();
            void userInfoQuery.refetch();
          }}
        />
      )}
      {/* Interactive Stat Strip */}
      <div className="grid grid-cols-1 gap-4 sm:grid-cols-2 lg:grid-cols-4">
        <Link
          to="/topup"
          className="xb-surface-interactive flex items-center justify-between rounded-2xl p-5"
        >
          <div>
            <p className="text-xs font-medium text-secondary">{t('common.balance')}</p>
            <p className="mt-1.5 font-display text-2xl font-bold text-foreground tabular-nums">
              {formatCents(userInfoQuery.data?.balance ?? 0, currencySymbol)}
            </p>
            <p className="mt-1 inline-flex items-center gap-1 text-xs font-medium text-brand">
              <Wallet className="h-3.5 w-3.5" />
              <span>{t('topup.title')}</span>
            </p>
          </div>
          <div className="flex h-10 w-10 items-center justify-center rounded-xl bg-brand-soft text-brand">
            <Wallet className="h-4.5 w-4.5" />
          </div>
        </Link>

        <Link
          to="/orders"
          className="xb-surface-interactive flex items-center justify-between rounded-2xl p-5"
        >
          <div>
            <p className="text-xs font-medium text-secondary">{t('dash.pendingOrders')}</p>
            <p className="mt-1.5 font-display text-2xl font-bold text-foreground tabular-nums">
              {pendingOrders}
            </p>
          </div>
          <div className="flex h-10 w-10 items-center justify-center rounded-xl bg-brand-soft text-brand">
            <Receipt className="h-4.5 w-4.5" />
          </div>
        </Link>

        <Link
          to="/tickets"
          className="xb-surface-interactive flex items-center justify-between rounded-2xl p-5"
        >
          <div>
            <p className="text-xs font-medium text-secondary">{t('dash.openTickets')}</p>
            <p className="mt-1.5 font-display text-2xl font-bold text-foreground tabular-nums">
              {openTickets}
            </p>
          </div>
          <div className="flex h-10 w-10 items-center justify-center rounded-xl bg-brand-soft text-brand">
            <MessageSquare className="h-4.5 w-4.5" />
          </div>
        </Link>

        <Link
          to="/invites"
          className="xb-surface-interactive flex items-center justify-between rounded-2xl p-5"
        >
          <div>
            <p className="text-xs font-medium text-secondary">{t('dash.invitedUsers')}</p>
            <p className="mt-1.5 font-display text-2xl font-bold text-foreground tabular-nums">
              {invitedUsers}
            </p>
          </div>
          <div className="flex h-10 w-10 items-center justify-center rounded-xl bg-brand-soft text-brand">
            <Users className="h-4.5 w-4.5" />
          </div>
        </Link>
      </div>

      {/* Announcements & Daily Traffic Log */}
      <div className="grid grid-cols-1 gap-6 lg:grid-cols-12">
        {/* Announcements List */}
        <section className="xb-surface rounded-2xl p-6 lg:col-span-5">
          <div className="flex items-center gap-2.5 mb-4">
            <Bell className="h-4.5 w-4.5 text-brand" />
            <h2 className="text-base font-bold text-foreground">{t('dash.announcements')}</h2>
          </div>

          {noticesQuery.isError ? (
            <QueryError onRetry={() => void noticesQuery.refetch()} />
          ) : notices.length === 0 ? (
            <p className="py-8 text-center text-sm text-secondary">{t('common.empty')}</p>
          ) : (
            <div className="divide-y divide-border/80">
              {notices.map((notice) => (
                <button
                  key={notice.id}
                  type="button"
                  onClick={() => setActiveNotice(notice)}
                  className="group flex w-full items-center justify-between gap-3 py-3.5 text-start transition-colors duration-150 cursor-pointer"
                >
                  <div className="min-w-0">
                    <p className="truncate text-sm font-medium text-foreground group-hover:text-brand transition-colors duration-150">
                      {notice.title}
                    </p>
                    <p className="mt-1 truncate text-xs text-muted tabular-nums">
                      {formatDate(notice.created_at)}
                      {notice.tags.length > 0 ? ` · ${notice.tags.join(' · ')}` : ''}
                    </p>
                  </div>
                  <ChevronRight className="h-4 w-4 shrink-0 text-muted rtl:rotate-180 group-hover:translate-x-0.5 rtl:group-hover:-translate-x-0.5 group-hover:text-brand transition-[transform,color] duration-150" />
                </button>
              ))}
            </div>
          )}
        </section>

        {/* Daily Traffic Log */}
        <section className="xb-surface rounded-2xl p-6 lg:col-span-7">
          <h2 className="mb-4 text-base font-bold text-foreground">
            {t('dash.trafficLogTitle')}
          </h2>

          {trafficQuery.isError ? (
            <QueryError onRetry={() => void trafficQuery.refetch()} />
          ) : trafficLogs.length === 0 ? (
            <p className="py-8 text-center text-sm text-secondary">{t('common.empty')}</p>
          ) : (
            <div className="overflow-x-auto">
              <table className="w-full text-start text-sm">
                <thead>
                  <tr className="border-b border-border text-xs font-medium text-secondary">
                    <th className="pb-3 pe-4">{t('dash.recordDate')}</th>
                    <th className="pb-3 pe-4">↑</th>
                    <th className="pb-3 pe-4">↓</th>
                    <th className="pb-3 text-end">{t('dash.rate')}</th>
                  </tr>
                </thead>
                <tbody className="divide-y divide-border/75 tabular-nums">
                  {trafficLogs.map((log, idx) => {
                    const daySum = log.u + log.d;
                    const ratio = daySum <= 0 ? 0 : Math.max(4, Math.round((daySum / maxDailyTraffic) * 100));
                    return (
                      <tr
                        key={`${log.record_at}-${log.server_rate}-${idx}`}
                        className="hover:bg-subtle/35 transition-colors duration-150"
                      >
                        <td className="py-3 pe-4">
                          <div className="text-foreground font-medium">
                            {formatDate(log.record_at)}
                          </div>
                          <div className="mt-1.5 h-1 w-24 overflow-hidden rounded-full bg-subtle">
                            <div
                              className="h-full rounded-full bg-brand/70"
                              style={{ width: `${ratio}%` }}
                            />
                          </div>
                        </td>
                        <td className="py-3 pe-4 text-secondary">{formatBytes(log.u)}</td>
                        <td className="py-3 pe-4 text-secondary">{formatBytes(log.d)}</td>
                        <td className="py-3 text-end font-semibold text-foreground">
                          {String(log.server_rate)}x
                        </td>
                      </tr>
                    );
                  })}
                </tbody>
              </table>
            </div>
          )}
        </section>
      </div>

      {/* Subscription QR Code Modal */}
      <Dialog open={qrOpen} onOpenChange={setQrOpen}>
        <DialogContent className="max-w-sm">
          <DialogHeader>
            <DialogTitle>{t('dash.qrDialogTitle')}</DialogTitle>
            <DialogDescription>{t('dash.qrDialogDesc')}</DialogDescription>
          </DialogHeader>
          {sub?.subscribe_url && (
            <div className="flex flex-col items-center gap-4 py-2">
              <div className="rounded-2xl border border-border bg-white p-3.5 shadow-xs">
                <SafeQrCode value={sub.subscribe_url} size={208} level="M" />
              </div>
              <p
                dir="ltr"
                className="w-full break-all rounded-xl bg-subtle p-3 text-left text-xs font-mono text-secondary"
              >
                {sub.subscribe_url}
              </p>
            </div>
          )}
        </DialogContent>
      </Dialog>

      {/* Announcement Popup Modal */}
      <Dialog
        open={activeNotice !== null}
        onOpenChange={(open) => {
          if (!open) {
            const email = subQuery.data?.email;
            if (email && activeNotice) {
              try {
                const raw = window.localStorage.getItem(SEEN_NOTICE_STORAGE_KEY);
                const parsed: unknown = raw ? JSON.parse(raw) : {};
                const seen: Record<string, number[]> =
                  typeof parsed === 'object' && parsed !== null
                    ? (parsed as Record<string, number[]>)
                    : {};
                const mine = Array.isArray(seen[email]) ? seen[email] : [];
                seen[email] = Array.from(new Set([...mine, activeNotice.id])).slice(-200);
                window.localStorage.setItem(SEEN_NOTICE_STORAGE_KEY, JSON.stringify(seen));
              } catch {
                // ignore storage failure
              }
            }
            setActiveNotice(null);
          }
        }}
      >
        <DialogContent className="max-w-xl max-h-[85dvh] overflow-y-auto">
          {activeNotice && (
            <>
              <DialogHeader>
                <DialogTitle>{activeNotice.title}</DialogTitle>
                <DialogDescription className="tabular-nums">
                  {formatDate(activeNotice.created_at)}
                </DialogDescription>
              </DialogHeader>
              {isSafeImageUrl(activeNotice.img_url) && (
                <img
                  src={activeNotice.img_url}
                  alt={activeNotice.title}
                  className="max-h-56 w-full rounded-xl object-cover border border-border"
                  referrerPolicy="no-referrer"
                />
              )}
              <div className="xb-markdown text-sm">
                <Markdown>{activeNotice.content}</Markdown>
              </div>
            </>
          )}
        </DialogContent>
      </Dialog>
    </div>
  );
}
