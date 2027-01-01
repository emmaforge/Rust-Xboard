import { useCommConfig, useSubscription, useUserInfo } from '@/api/queries';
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
import { useEffect, useMemo, useRef, useState } from 'react';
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

function readSeenNotices(): Record<string, number[]> {
  try {
    const data = JSON.parse(localStorage.getItem(SEEN_NOTICE_STORAGE_KEY) ?? '{}');
    if (data && typeof data === 'object' && !Array.isArray(data)) return data;
  } catch {
    // Storage may be blocked or contain malformed JSON.
  }
  return {};
}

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

  const subQuery = useSubscription();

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

  const userInfoQuery = useUserInfo();
  const commConfigQuery = useCommConfig();
  const currencySymbol = commConfigQuery.data?.currency_symbol ?? '¥';

  const notices = noticesQuery.data?.data ?? [];

  const email = subQuery.data?.email;
  useEffect(() => {
    if (!email || !notices.length) return;
    const ids = readSeenNotices()[email];
    const seen = new Set(Array.isArray(ids) ? ids : []);
    const unread = notices.find(n => !seen.has(n.id));
    if (unread) setActiveNotice(unread);
  }, [notices, email]);

  const closeNotice = () => {
    if (email && activeNotice) {
      const seen = readSeenNotices();
      const mine = Array.isArray(seen[email]) ? seen[email] : [];
      seen[email] = Array.from(new Set([...mine, activeNotice.id])).slice(-200);
      try {
        localStorage.setItem(SEEN_NOTICE_STORAGE_KEY, JSON.stringify(seen));
      } catch {
        // A blocked write must not prevent dismissal.
      }
    }
    setActiveNotice(null);
  };

  const copyTimer = useRef<number | undefined>(undefined);
  useEffect(() => () => window.clearTimeout(copyTimer.current), []);
  useEffect(() => {
    if (!subQuery.data?.subscribe_url || !subQuery.data.plan_id) setQrOpen(false);
  }, [subQuery.data?.subscribe_url, subQuery.data?.plan_id]);

  const handleCopySubUrl = async (url: string) => {
    if (await copyTextToClipboard(url)) {
      setCopiedSub(true);
      toast.success(t('common.copied'));
      window.clearTimeout(copyTimer.current);
      copyTimer.current = window.setTimeout(() => setCopiedSub(false), 2000);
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

  const stats = [
    { to: '/topup', title: 'common.balance', icon: Wallet,
      value: userInfoQuery.data ? formatCents(userInfoQuery.data.balance, currencySymbol) : null },
    { to: '/orders', title: 'dash.pendingOrders', icon: Receipt, value: statQuery.data?.[0] },
    { to: '/tickets', title: 'dash.openTickets', icon: MessageSquare, value: statQuery.data?.[1] },
    { to: '/invites', title: 'dash.invitedUsers', icon: Users, value: statQuery.data?.[2] },
  ] as const;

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
    <div className="space-y-5 sm:space-y-6">
      <header className="flex flex-wrap items-end justify-between gap-x-5 gap-y-3">
        <div className="min-w-0">
          <h1 className="font-display text-[clamp(1.5rem,3vw,2rem)] font-bold leading-tight tracking-[-0.025em] text-foreground">{t('dash.welcome')}</h1>
          {sub?.email && <p className="mt-1 break-all text-sm text-secondary"><bdi>{sub.email}</bdi></p>}
        </div>
        <div className="flex max-w-full flex-wrap gap-2">
          <Button asChild variant="outline" className="h-10">
            <Link to="/plans">
              <CreditCard className="size-4 shrink-0 text-brand" />
              <span>{t('nav.plans')}</span>
            </Link>
          </Button>
          <Button asChild variant="ghost" className="h-10">
            <Link to="/orders">
              <Receipt className="size-4 shrink-0" />
              <span>{t('nav.orders')}</span>
            </Link>
          </Button>
        </div>
      </header>

      {/* Subscription Quota & Quick Import Stage */}
      {subQuery.isError && !sub ? (
        <QueryError onRetry={() => void subQuery.refetch()} />
      ) : subQuery.isLoading ? (
        <div className="xb-surface rounded-2xl p-8 text-sm text-secondary">
          {t('common.loading')}
        </div>
      ) : !hasPlan || !sub ? (
        <div className="xb-surface rounded-2xl p-5 sm:p-7">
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
        <div className="grid min-w-0 grid-cols-1 gap-4 xl:grid-cols-12">
          {/* Left: Subscription Pass & Quota Meter */}
          <section className={sub.subscribe_url ? 'xb-surface min-w-0 p-4 sm:p-6 xl:col-span-7' : 'xb-surface min-w-0 p-4 sm:p-6 xl:col-span-full'}>
            <div className="flex flex-wrap items-start justify-between gap-3">
              <div>
                <p className="text-xs font-medium text-secondary">{t('dash.currentPlan')}</p>
                <h2 className="mt-1 text-2xl font-bold tracking-tight text-foreground [overflow-wrap:anywhere]">
                  {sub.plan?.name ?? `#${sub.plan_id}`}
                </h2>
              </div>
              <div className="min-w-0 text-start sm:text-end">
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
                  <p className="mt-0.5 text-xs font-medium text-secondary tabular-nums">
                    {t('dash.resetInDays', { days: sub.reset_day })}
                  </p>
                )}
              </div>
            </div>

            {sub.subscribe_url ? (
              <div className="mt-4 flex flex-wrap items-stretch gap-2.5" data-subscription-actions>
                <Button type="button" className="min-h-11 min-w-0 whitespace-normal" onClick={() => void handleCopySubUrl(sub.subscribe_url)}>
                  {copiedSub ? <Check className="size-4 shrink-0" /> : <Copy className="size-4 shrink-0" />}
                  <span>{t('dash.copySubLink')}</span>
                </Button>
                <Button type="button" variant="outline" className="min-h-11 min-w-0 whitespace-normal" onClick={() => setQrOpen(true)}>
                  <QrCode className="size-4 shrink-0" />
                  <span>{t('dash.showQrCode')}</span>
                </Button>
              </div>
            ) : (
              <p className="mt-4 text-sm leading-relaxed text-secondary">{t('dash.subUrlNotConfigured')}</p>
            )}

            <div className="mt-4 space-y-2.5 rounded-xl bg-subtle px-3 py-3 sm:px-4">
              <div className="flex flex-wrap items-baseline justify-between gap-x-3 gap-y-1">
                <span className="text-sm font-medium text-secondary">
                  {t('dash.remainingTraffic')}
                </span>
                <span
                  dir={unlimitedTraffic ? undefined : "ltr"}
                  className="inline-block font-display text-2xl font-bold tracking-tight text-foreground tabular-nums [overflow-wrap:anywhere] sm:text-3xl"
                >
                  {unlimitedTraffic ? t('dash.unlimitedTraffic') : formatBytes(remainingBytes)}
                </span>
              </div>

              <Progress
                value={usedPercent}
                className="h-2"
                aria-label={t('dash.remainingTraffic')}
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

            <div className="mt-4 grid grid-cols-2 gap-4 text-sm">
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

          {sub.subscribe_url && (
          <section className="xb-surface min-w-0 p-4 sm:p-6 xl:col-span-5">
            <h2 className="text-lg font-bold text-foreground">{t('dash.quickImport')}</h2>
            <p className="mt-1 text-sm leading-relaxed text-secondary">{t('dash.quickImportDesc')}</p>
            <div className="mt-4 grid grid-cols-2 gap-2.5">
              {CLIENT_TARGETS.map((client) => (
                <a
                  key={client.id}
                  href={buildClientSchemeUrl(
                    client.id,
                    sub.subscribe_url,
                    commConfigQuery.data?.app_name?.trim() || undefined,
                  )}
                  className="group flex min-h-14 min-w-0 items-center justify-between gap-2 rounded-lg border border-border bg-surface px-2.5 py-2 text-start transition-colors hover:border-brand/50 hover:bg-brand-soft sm:px-3"
                >
                  <div className="min-w-0">
                    <p className="break-words text-xs font-semibold text-foreground group-hover:text-brand">
                      {client.label}
                    </p>
                    <p dir="ltr" className="break-words text-[11px] text-secondary text-start rtl:text-end">
                      {client.platform}
                    </p>
                  </div>
                  <ExternalLink className="h-3.5 w-3.5 shrink-0 text-muted group-hover:text-brand transition-colors duration-150" />
                </a>
              ))}
            </div>
          </section>
          )}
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
      <div className="grid grid-cols-2 gap-2.5 sm:gap-4 lg:grid-cols-4">
        {stats.map(({ to, title, value, icon: Icon }) => (
          <Link key={to} to={to} className="xb-surface-interactive flex min-w-0 items-start justify-between gap-2 rounded-xl p-3 sm:p-4">
            <div>
              <p className="text-xs font-medium text-secondary">{t(title)}</p>
              <p className="mt-1 break-words font-display text-xl font-bold text-foreground tabular-nums sm:text-2xl">
                {value ?? '—'}
              </p>
              {to === '/topup' && (
                <p className="mt-1 inline-flex items-center gap-1 text-xs font-medium text-brand">
                  <Wallet className="h-3.5 w-3.5" />
                  <span>{t('topup.title')}</span>
                </p>
              )}
            </div>
            <div className="grid size-7 shrink-0 place-items-center rounded-lg bg-subtle text-secondary sm:size-8">
              <Icon className="size-4" />
            </div>
          </Link>
        ))}
      </div>

      {/* Announcements & Daily Traffic Log */}
      <div className="grid grid-cols-1 gap-4 lg:grid-cols-12">
        {/* Announcements List */}
        <section className="xb-surface min-w-0 rounded-2xl p-4 sm:p-6 lg:col-span-5">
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
        <section className="xb-surface min-w-0 rounded-2xl p-4 sm:p-6 lg:col-span-7">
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
        onOpenChange={open => { if (!open) closeNotice(); }}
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
