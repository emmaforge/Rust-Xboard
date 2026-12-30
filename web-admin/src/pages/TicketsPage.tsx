import { pollingInterval } from '@/lib/polling';
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query';
import { Lock, Search, Send, X } from 'lucide-react';
import { type FormEvent, useEffect, useMemo, useState } from 'react';
import {
  ApiRequestError,
  adminPathParams,
  apiClient,
  type Schemas,
  unwrapEnvelope,
} from '@/api/client';
import { Button } from '@/components/ui/button';
import { PageHero } from '@/components/layout/PageHero';
import { Input, Select, Textarea } from '@/components/ui/input';
import { TicketImageUploader } from '@/components/ticket/TicketImages';
import { formatDateTime } from '@/lib/format';
import { cn } from '@/lib/utils';
import { useToast } from '@/providers/toast';
import { QueryError } from '@/components/ui/query-state';
import { isSafeImageUrl } from '@/lib/safeUrl';
import { t } from '@/i18n';
import { useActionMutex, useMutexPendingList } from '@/lib/use-action-mutex';

interface AdminTicketMessage {
  id: number;
  user_id: number;
  ticket_id: number;
  message: string;
  is_me: boolean;
  is_admin?: boolean;
  /** Directly uploaded images (`/uploads/ticket/...` URLs). */
  images?: string[];
  /** Allowlisted image-host URLs found in the body. */
  linked_images?: string[];
  created_at: number | string;
  updated_at: number | string;
}

interface AdminTicketItem {
  id: number;
  user_id: number;
  subject: string;
  level: number;
  status: number;
  reply_status: number;
  last_reply_user_id?: number | null;
  user?: Schemas['AdminUserDto'] | null;
  created_at: number | string;
  updated_at: number | string;
}

export interface AdminTicketDetail extends AdminTicketItem {
  messages: AdminTicketMessage[];
}

function parseTicketPage(raw: unknown): {
  data: AdminTicketItem[];
  total: number;
} {
  if (typeof raw === 'object' && raw !== null && 'data' in raw) {
    const obj = raw as { data?: unknown; total?: unknown };
    if (Array.isArray(obj.data)) {
      return {
        data: obj.data as AdminTicketItem[],
        total: typeof obj.total === 'number' ? obj.total : obj.data.length,
      };
    }
  }
  return { data: [], total: 0 };
}

function isRecord(val: unknown): val is Record<string, unknown> {
  return typeof val === 'object' && val !== null && !Array.isArray(val);
}

export function parseTicketDetail(raw: unknown): AdminTicketDetail | null {
  if (!isRecord(raw)) return null;

  // Support both canonical flat `{ id, ..., messages }` and nested `{ ticket: { id, ... }, messages }`.
  const ticketSource = isRecord(raw.ticket) ? raw.ticket : raw;
  const messagesSource = Array.isArray(raw.messages)
    ? raw.messages
    : Array.isArray(ticketSource.messages)
      ? ticketSource.messages
      : Array.isArray(raw.message)
        ? raw.message
        : null;

  if (
    typeof ticketSource.id !== 'number' ||
    typeof ticketSource.user_id !== 'number' ||
    typeof ticketSource.subject !== 'string' ||
    typeof ticketSource.status !== 'number' ||
    messagesSource === null
  ) {
    return null;
  }

  return {
    ...(ticketSource as unknown as AdminTicketItem),
    messages: messagesSource as AdminTicketMessage[],
  };
}


// Legacy/EZ-theme messages embedded uploaded images as markdown in the
// body (`![image](/uploads/ticket/<32hex>.<ext>)`) instead of the
// images[] field. Render those too, strict same-site path shape only.
const LEGACY_TICKET_IMAGE_RE = /!\[[^\]]*\]\((\/uploads\/ticket\/[0-9a-f]{32}\.(?:png|jpe?g|gif|webp))\)/gi;
function legacyTicketImages(message: string): string[] {
  return [...message.matchAll(LEGACY_TICKET_IMAGE_RE)].map((m) => m[1]);
}
function stripLegacyTicketImages(message: string): string {
  return message.replace(LEGACY_TICKET_IMAGE_RE, '').replace(/\n{3,}/g, '\n\n').trim();
}

export function TicketsPage() {
  const toast = useToast();
  const queryClient = useQueryClient();

  const [statusFilter, setStatusFilter] = useState<string>('0');
  const [emailSearch, setEmailSearch] = useState('');
  const [activeId, setActiveId] = useState<number | null>(null);
  const [replyText, setReplyText] = useState('');
  const [replyImages, setReplyImages] = useState<string[]>([]);
  const [uploaderKey, setUploaderKey] = useState(0);
  const [replyUploading, setReplyUploading] = useState(false);
  const [lightbox, setLightbox] = useState<{ urls: string[]; index: number } | null>(null);
  const [failedImages, setFailedImages] = useState<Set<string>>(new Set());

  // Global `ticket_image_upload_enable` switch (same `['admin', 'config']`
  // query as SettingsPage, so the value is cached/shared). Defaults to
  // true while loading; the upload endpoint enforces the switch anyway.
  const configQuery = useQuery({
    queryKey: ['admin', 'config'],
    queryFn: async () =>
      unwrapEnvelope(
        await apiClient.GET('/api/v2/{secure_path}/config/fetch', {
          params: { path: adminPathParams() },
        }),
      ),
  });
  const imageUploadEnabled =
    (configQuery.data as unknown as {
      site?: { ticket_image_upload_enable?: boolean };
    } | null)?.site?.ticket_image_upload_enable ?? true;

  const listQuery = useQuery({
    queryKey: ['admin', 'tickets', statusFilter, emailSearch.trim()],
    queryFn: async () => {
      const raw = unwrapEnvelope(
        await apiClient.GET('/api/v2/{secure_path}/ticket/fetch', {
          params: {
            path: adminPathParams(),
            query: {
              current: 1,
              page_size: 50,
              status: statusFilter === 'ALL' ? undefined : Number.parseInt(statusFilter, 10),
              email: emailSearch.trim() || undefined,
            },
          },
        }),
      );
      return parseTicketPage(raw);
    },
    refetchInterval: pollingInterval(10_000),
  });

  const tickets = useMemo(() => [...(listQuery.data?.data ?? [])].sort((a, b) => {
    const rank = (x: AdminTicketItem) => (x.status === 0 && x.reply_status === 0 ? 0 : x.status === 0 ? 1 : 2);
    const ts = (x: AdminTicketItem) => { const n = Number(x.updated_at); return Number.isFinite(n) ? n : Date.parse(String(x.updated_at)) || 0; };
    return rank(a) - rank(b) || ts(a) - ts(b);
  }), [listQuery.data]);

  // C7-P1-2: switching tickets (manual or auto) clears the reply
  // draft so it can never be sent to the wrong user.
  const switchTicket = (id: number | null) => {
    setActiveId((prev) => {
      if (prev !== id) {
        setReplyText('');
        setReplyImages([]);
        setUploaderKey((k) => k + 1);
        setLightbox(null);
      }
      return id;
    });
  };

  useEffect(() => {
    if (tickets.length === 0) {
      switchTicket(null);
      return;
    }
    if (activeId === null || !tickets.some((t) => t.id === activeId)) {
      switchTicket(tickets[0]?.id ?? null);
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [activeId, tickets]);

  const detailQuery = useQuery({
    queryKey: ['admin', 'ticket-detail', activeId],
    queryFn: async () => {
      if (activeId === null) return null;
      const raw = unwrapEnvelope(
        await apiClient.GET('/api/v2/{secure_path}/ticket/fetch', {
          params: {
            path: adminPathParams(),
            query: { id: activeId },
          },
        }),
      );
      return parseTicketDetail(raw);
    },
    enabled: activeId !== null,
    refetchInterval: pollingInterval(5000),
  });

  const replyMutation = useMutation({
    mutationFn: async (vars: { id: number; message: string; images: string[] }) =>
      unwrapEnvelope(
        await apiClient.POST('/api/v2/{secure_path}/ticket/reply', {
          params: { path: adminPathParams() },
          body: { id: vars.id, message: vars.message, images: vars.images },
        }),
      ),
    onSuccess: (data, vars) => {
      // Round-14 C14-P2-7: clear only if still on the replied
      // ticket AND the draft still equals the sent snapshot
      // (switch away/back + new draft must survive).
      if (activeId === vars.id) {
        setReplyText((cur) => (cur.trim() === vars.message ? '' : cur));
        setReplyImages((cur) =>
          JSON.stringify(cur) === JSON.stringify(vars.images) ? [] : cur,
        );
        setUploaderKey((k) => k + 1);
      }
      void queryClient.invalidateQueries({ queryKey: ['admin', 'ticket-detail', vars.id] });
      void queryClient.invalidateQueries({ queryKey: ['admin', 'tickets'] });
      // The reply is saved either way; only the notification mail can
      // fail — surface that instead of a plain success. `mail_sent` is
      // tri-state: `false` = attempted and failed, `null` = no mail
      // attempted at all (throttled, or the owner could not be loaded) —
      // both deserve a warning, with distinct strings.
      if (data?.mail_sent === false) {
        toast.warning(t('tickets.k029'));
      } else if (data?.mail_sent == null) {
        toast.warning(t('tickets.k030'));
      } else {
        toast.success(t('tickets.k001'));
      }
    },
    onError: (err) => toast.error(err instanceof ApiRequestError ? err.message : t('tickets.k002')),
  });

  const closeMutation = useMutation({
    mutationFn: async (id: number) =>
      unwrapEnvelope(
        await apiClient.POST('/api/v2/{secure_path}/ticket/close', {
          params: { path: adminPathParams() },
          body: { id },
        }),
      ),
    onSuccess: () => {
      void queryClient.invalidateQueries({ queryKey: ['admin', 'ticket-detail', activeId] });
      void queryClient.invalidateQueries({ queryKey: ['admin', 'tickets'] });
      toast.success(t('tickets.k003'));
    },
  });

  // Round-14 C14-P2-7: reply/close share one mutex.
  const ticketMutex = useActionMutex();
  const ticketPending = useMutexPendingList(ticketMutex, 'admin-tickets', [
    replyMutation.isPending,
    closeMutation.isPending,
  ]);

  const submitReply = () => {
    if (activeId === null || !replyText.trim() || replyUploading || ticketPending) return;
    replyMutation.mutate({ id: activeId, message: replyText.trim(), images: replyImages });
  };
  const handleReplySubmit = (e: FormEvent) => {
    e.preventDefault();
    submitReply();
  };

  useEffect(() => {
    if (!lightbox) return;
    const onKey = (e: KeyboardEvent) => {
      if (e.key === 'Escape') setLightbox(null);
    };
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
  }, [lightbox]);

  const detail = detailQuery.data;
  const waitingCount = tickets.filter((ticket) => ticket.status === 0 && ticket.reply_status === 0).length;

  return (
    <div className="space-y-6">
      <PageHero
        title={t('tickets.k004')}
        description={t('tickets.k017')}
        statValue={waitingCount}
        statLabel={t('tickets.k010')}
      />

      <div className="grid grid-cols-1 items-start gap-5 lg:grid-cols-[380px_minmax(0,1fr)] xl:grid-cols-[420px_minmax(0,1fr)]">
        {/* Left Ticket Queue */}
        <aside className="overflow-hidden rounded-[1.75rem] border border-border bg-surface">
          <header className="space-y-4 border-b border-border px-5 py-5">
            <div className="flex items-baseline justify-between gap-3">
              <h2 className="text-xl font-[750] tracking-[-0.02em] text-foreground">
                {t('tickets.k004')}
              </h2>
              <p className="text-sm font-semibold text-secondary tabular-nums">
                <span className="text-lg font-[750] text-brand">{waitingCount}</span> {t('tickets.k010')}
                {' · '}
                {tickets.length} {t('tickets.k008')}
              </p>
            </div>
            <div className="flex gap-2.5">
              <div className="relative min-w-0 flex-1">
                <Search className="pointer-events-none absolute top-1/2 left-3.5 h-4.5 w-4.5 -translate-y-1/2 text-secondary" />
                <Input
                  placeholder={t('tickets.k005')}
                  value={emailSearch}
                  onChange={(e) => setEmailSearch(e.target.value)}
                  className="min-h-11 pl-10 text-sm"
                />
              </div>
              <Select
                className="min-h-11 w-32 shrink-0"
                value={statusFilter}
                onChange={(e) => setStatusFilter(e.target.value)}
              >
                <option value="0">{t('tickets.k006')}</option>
                <option value="1">{t('tickets.k007')}</option>
                <option value="ALL">{t('tickets.k008')}</option>
              </Select>
            </div>
          <p className="text-xs font-medium text-secondary">{t('operator.waitingFirst')}</p>
          </header>
          {listQuery.isError && !listQuery.data ? (
            <div className="px-6 py-10"><QueryError onRetry={() => void listQuery.refetch()} /></div>
          ) : tickets.length === 0 ? (
            <div className="px-6 py-16 text-center text-base font-medium text-secondary">{t('tickets.k009')}</div>
          ) : (
            <div className="max-h-[70dvh] divide-y divide-border overflow-y-auto">
              {tickets.map((ticket) => {
                const selected = ticket.id === activeId;
                return (
                  <button
                    key={ticket.id}
                    type="button"
                    onClick={() => switchTicket(ticket.id)}
                    className={cn(
                      'flex min-h-[84px] w-full flex-col justify-center gap-1.5 border-l-4 px-5 py-4 text-left transition-colors duration-150 cursor-pointer',
                      selected
                        ? 'border-brand bg-brand-soft'
                        : 'border-transparent hover:bg-subtle/40',
                    )}
                  >
                    <div className="flex items-center justify-between gap-2">
                      <span className="truncate text-[15px] font-[700] text-foreground">
                        {ticket.subject}
                      </span>
                      <span
                        className={cn(
                          'inline-flex min-h-7 shrink-0 items-center rounded-full px-2.5 text-[13px] font-semibold',
                          ticket.status === 1
                            ? 'bg-subtle text-secondary'
                            : ticket.reply_status === 0
                              ? 'bg-warning/15 text-warning'
                              : 'bg-success/15 text-success',
                        )}
                      >
                        {ticket.status === 1 ? t('tickets.k007') : ticket.reply_status === 0 ? t('tickets.k010') : t('tickets.k011')}
                      </span>
                    </div>
                    <div className="flex items-center justify-between gap-3 text-sm font-medium text-secondary tabular-nums">
                      <span className="truncate">{ticket.user?.email ?? `User #${ticket.user_id}`}</span>
                      <span>{formatDateTime(ticket.updated_at).slice(5)}</span>
                    </div>
                  </button>
                );
              })}
            </div>
          )}
        </aside>

        {/* Right Conversation Workbench */}
        <section className="flex min-h-[640px] flex-col overflow-hidden rounded-[1.75rem] border border-border bg-surface">
          {!detail ? (
            <div className="flex flex-1 items-center justify-center p-8 text-base font-medium text-secondary">
              {detailQuery.isError ? (
                <QueryError onRetry={() => void detailQuery.refetch()} />
              ) : (
                t('tickets.k016')
              )}
            </div>
          ) : (
            <>
              <div className="flex flex-wrap items-center justify-between gap-4 border-b border-border px-6 py-5 sm:px-7">
                <div>
                  <h2 className="text-[1.375rem] leading-tight font-[750] tracking-[-0.02em] text-foreground">{detail.subject}</h2>
                  <p className="mt-1 text-sm font-semibold text-secondary tabular-nums">
                    #{detail.id} · {t('tickets.k018')}: {detail.user?.email ?? `#${detail.user_id}`}
                  </p>
                </div>

                {detail.status === 0 && (
                  <Button
                    type="button"
                    variant="outline"
                    className="h-11 px-4"
                    disabled={ticketPending}
                    onClick={() => { if (!ticketPending) closeMutation.mutate(detail.id); }}
                  >
                    <Lock className="h-4 w-4" />
                    <span>{t('tickets.k012')}</span>
                  </Button>
                )}
              </div>

              <div className="max-h-[58dvh] flex-1 space-y-6 overflow-y-auto bg-subtle/25 px-6 py-6 sm:px-8">
                {detail.messages.map((msg) => {
                  const isAdminReply =
                    typeof msg.is_admin === 'boolean'
                      ? msg.is_admin
                      : msg.user_id !== detail.user_id;
                  const imageUrls = [...new Set([...(msg.images ?? []), ...(msg.linked_images ?? []), ...legacyTicketImages(msg.message)])].filter(isSafeImageUrl);
                  return (
                    <div
                      key={msg.id}
                      className={cn(
                        'flex max-w-[78%] flex-col sm:max-w-[72%]',
                        isAdminReply ? 'ml-auto items-end' : 'mr-auto items-start',
                      )}
                    >
                      <div className="mb-1.5 flex items-center gap-2 text-[13px] font-semibold text-secondary tabular-nums">
                        <span>{isAdminReply ? t('tickets.k013') : t('system.k001')}</span>
                        <span>{formatDateTime(msg.created_at)}</span>
                      </div>
                      <div
                        className={cn(
                          'rounded-[1.25rem] px-5 py-3.5 text-[15px] whitespace-pre-wrap break-words leading-relaxed',
                          isAdminReply
                            ? 'bg-brand text-brand-fg'
                            : 'border border-border bg-surface text-foreground',
                        )}
                      >
                        {stripLegacyTicketImages(msg.message)}
                        {imageUrls.length > 0 && (
                          <div className="mt-2 flex flex-wrap gap-2">
                            {imageUrls.map((url, idx) =>
                              failedImages.has(url) ? (
                                <div
                                  key={url}
                                  className="flex h-24 w-24 items-center justify-center rounded-xl border border-border bg-subtle px-2 text-center text-[13px] font-semibold text-secondary"
                                >
                                  {t('tickets.k019')}
                                </div>
                              ) : (
                                <button
                                  key={url}
                                  type="button"
                                  onClick={() => setLightbox({ urls: imageUrls, index: idx })}
                                  className="h-24 w-24 cursor-pointer overflow-hidden rounded-xl border border-border bg-subtle transition-opacity hover:opacity-85"
                                >
                                  <img
                                    src={url}
                                    alt=""
                                    loading="lazy"
                                    onError={() =>
                                      setFailedImages((prev) => new Set(prev).add(url))
                                    }
                                    className="h-full w-full object-cover"
                                  />
                                </button>
                              ),
                            )}
                          </div>
                        )}
                      </div>
                    </div>
                  );
                })}
              </div>

              {detail.status === 0 && (
                <form
                  onSubmit={handleReplySubmit}
                  className="flex flex-col gap-3 border-t border-border bg-surface px-6 py-5 sm:px-7"
                >
                  <div className="flex flex-col gap-3 sm:flex-row sm:items-end">
                    <Textarea
                      rows={3}
                      placeholder={t('tickets.k014')}
                      value={replyText}
                      onChange={(e) => setReplyText(e.target.value)}
                      onKeyDown={(e) => { if ((e.ctrlKey || e.metaKey) && e.key === 'Enter') submitReply(); }}
                      className="min-h-24 flex-1 text-[15px]"
                    />
                    <Button
                      type="submit"
                      className="h-11 px-6"
                      disabled={!replyText.trim() || ticketPending || replyUploading}
                    >
                      <Send className="h-4 w-4" />
                      <span>{t('tickets.k015')} · {t('operator.ctrlEnter')}</span>
                    </Button>
                  </div>
                  {imageUploadEnabled && (
                    <TicketImageUploader
                      key={uploaderKey}
                      onUploadingChange={setReplyUploading}
                      value={replyImages}
                      onChange={setReplyImages}
                      disabled={ticketPending}
                    />
                  )}
                </form>
              )}
            </>
          )}
        </section>
      </div>
      {lightbox && lightbox.urls[lightbox.index] && (
        <div
          className="fixed inset-0 z-50 flex flex-col items-center justify-center bg-black/85 p-4 [touch-action:pinch-zoom]"
          onClick={() => setLightbox(null)}
          role="dialog"
          aria-label={t('tickets.k020')}
        >
          <div className="flex w-full max-w-3xl items-center justify-between text-white">
            <span className="text-sm font-semibold tabular-nums">
              {lightbox.index + 1} / {lightbox.urls.length}
            </span>
            <Button
              variant="ghost"
              size="sm"
              onClick={() => setLightbox(null)}
              className="text-white hover:bg-white/15"
            >
              <X className="h-4 w-4" />
              <span>{t('common.close')}</span>
            </Button>
          </div>
          <div
            className="flex min-h-0 flex-1 items-center justify-center"
            onClick={(e) => e.stopPropagation()}
          >
            <img
              src={lightbox.urls[lightbox.index]}
              alt=""
              className="max-h-[80dvh] max-w-full rounded-lg object-contain"
            />
          </div>
          <a
            href={lightbox.urls[lightbox.index]}
            target="_blank"
            rel="noreferrer"
            onClick={(e) => e.stopPropagation()}
            className="mt-2 max-w-full truncate text-sm font-medium text-white/80 underline hover:text-white"
          >
            {lightbox.urls[lightbox.index]}
          </a>
        </div>
      )}
    </div>
  );
}
