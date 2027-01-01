import { pollingInterval } from '@/lib/polling';
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query';
import { Lock, Search, Send } from 'lucide-react';
import { type FormEvent, useEffect, useMemo, useRef, useState } from 'react';
import {
  ApiRequestError,
  adminPathParams,
  apiClient,
  type Schemas,
  unwrapEnvelope,
} from '@/api/client';
import { Button } from '@/components/ui/button';
import { Input, Select, Textarea } from '@/components/ui/input';
import { TicketImageUploader } from '@/components/ticket/TicketImages';
import { formatDateTime } from '@/lib/format';
import { cn } from '@/lib/utils';
import { useToast } from '@/providers/toast';
import { QueryError } from '@/components/ui/query-state';
import { isSafeImageUrl } from '@/lib/safeUrl';
import { t } from '@/i18n';
import { useActionMutex, useMutexPendingList } from '@/lib/use-action-mutex';
import { useWriteLock } from '@/lib/use-write-lock';
import { Dialog, DialogContent, DialogTitle } from '@/components/ui/dialog';

const TICKET_PAGE_SIZE = 50;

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
  const [page, setPage] = useState(1);
  const [activeId, setActiveId] = useState<number | null>(null);
  const activeTicket = useRef<number | null>(null);
  const [replyText, setReplyText] = useState('');
  const [replyImages, setReplyImages] = useState<string[]>([]);
  const [uploaderKey, setUploaderKey] = useState(0);
  const [replyUploading, setReplyUploading] = useState(false);
  const [lightbox, setLightbox] = useState<{ urls: string[]; index: number } | null>(null);
  const [failedImages, setFailedImages] = useState<Set<string>>(new Set());
  const lightboxTrigger = useRef<HTMLButtonElement | null>(null);
  const { runWrite } = useWriteLock();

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
    queryKey: ['admin', 'tickets', statusFilter, emailSearch.trim(), page],
    queryFn: async () => {
      const raw = unwrapEnvelope(
        await apiClient.GET('/api/v2/{secure_path}/ticket/fetch', {
          params: {
            path: adminPathParams(),
            query: {
              current: page,
              page_size: TICKET_PAGE_SIZE,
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

  const pageCount = Math.max(1, Math.ceil((listQuery.data?.total ?? 0) / TICKET_PAGE_SIZE));
  useEffect(() => {
    if (!listQuery.isSuccess || listQuery.isFetching || page <= pageCount) return;
    setPage(current => current === page ? pageCount : current);
  }, [listQuery.isSuccess, listQuery.isFetching, page, pageCount]);

  const tickets = useMemo(() => [...(listQuery.data?.data ?? [])].sort((a, b) => {
    const rank = (x: AdminTicketItem) => (x.status === 0 && x.reply_status === 0 ? 0 : x.status === 0 ? 1 : 2);
    const ts = (x: AdminTicketItem) => { const n = Number(x.updated_at); return Number.isFinite(n) ? n : Date.parse(String(x.updated_at)) || 0; };
    return rank(a) - rank(b) || ts(a) - ts(b);
  }), [listQuery.data]);

  // C7-P1-2: switching tickets (manual or auto) clears the reply
  // draft so it can never be sent to the wrong user.
  const switchTicket = (id: number | null) => {
    if (activeTicket.current === id) return;
    activeTicket.current = id;
    setActiveId(id);
    setReplyText('');
    setReplyImages([]);
    setUploaderKey((k) => k + 1);
    setLightbox(null);
  };

  useEffect(() => {
    if (!listQuery.isSuccess || listQuery.isFetching || page > pageCount) return;
    if (tickets.length === 0) {
      switchTicket(null);
      return;
    }
    if (activeId === null || !tickets.some((t) => t.id === activeId)) {
      switchTicket(tickets[0]?.id ?? null);
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [activeId, tickets, listQuery.isSuccess, listQuery.isFetching, page, pageCount]);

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
      const ticket = parseTicketDetail(raw);
      if (!ticket || ticket.id !== activeId) throw new ApiRequestError(t('common.loadFailed'));
      return ticket;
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
      if (activeTicket.current === vars.id) {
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
    onSuccess: (_, id) => {
      void queryClient.invalidateQueries({ queryKey: ['admin', 'ticket-detail', id] });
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
    const vars = { id: activeId, message: replyText.trim(), images: replyImages };
    void runWrite(() => replyMutation.mutateAsync(vars));
  };
  const handleReplySubmit = (e: FormEvent) => {
    e.preventDefault();
    submitReply();
  };

  const detail = detailQuery.data;
  const conversation = useRef<HTMLElement>(null);

  return (
    <div className="space-y-5">
      <div className="flex flex-col gap-3 sm:flex-row sm:items-center sm:justify-between">
        <div>
          <h1 className="text-xl font-semibold text-foreground">{t('tickets.k004')}</h1>
          <p className="text-xs text-secondary">
            {t('tickets.k017')}
          </p>
        </div>

        <div className="flex items-center gap-2">
          <div className="relative w-56">
            <Search className="pointer-events-none absolute top-1/2 left-3 h-4 w-4 -translate-y-1/2 text-muted" />
            <Input
              placeholder={t('tickets.k005')}
              aria-label={t('tickets.k005')}
              value={emailSearch}
              onChange={(e) => { setEmailSearch(e.target.value); setPage(1); }}
              className="pl-9"
            />
          </div>
          <Select
            className="w-32"
            value={statusFilter}
            aria-label={t('tickets.statusFilter')}
            onChange={(e) => { setStatusFilter(e.target.value); setPage(1); }}
          >
            <option value="0">{t('tickets.k006')}</option>
            <option value="1">{t('tickets.k007')}</option>
            <option value="ALL">{t('tickets.k008')}</option>
          </Select>
        </div>
      </div>

      <div className="grid grid-cols-1 gap-5 lg:grid-cols-12">
        {/* Left Ticket Queue */}
        <aside className="rounded-xl border border-border bg-surface overflow-hidden lg:col-span-4">
          {listQuery.isError && listQuery.data && (
            <div className="p-3"><QueryError onRetry={() => void listQuery.refetch()} /></div>
          )}
          {listQuery.isPending ? (
            <p role="status" className="px-6 py-10 text-sm text-secondary">{t('common.loading')}</p>
          ) : listQuery.isError && !listQuery.data ? (
            <div className="px-6 py-10"><QueryError onRetry={() => void listQuery.refetch()} /></div>
          ) : tickets.length === 0 ? (
            <div className="p-8 text-center text-sm text-secondary">{t('tickets.k009')}</div>
          ) : (
            <div className="max-h-[70dvh] divide-y divide-border overflow-y-auto">
              {tickets.map((ticket) => {
                const selected = ticket.id === activeId;
                return (
                  <button
                    key={ticket.id}
                    type="button"
                    aria-controls="ticket-conversation"
                    aria-pressed={selected}
                    onClick={() => {
                      switchTicket(ticket.id);
                      if (window.matchMedia('(max-width: 1023px)').matches) {
                        conversation.current?.scrollIntoView({ block: 'start' });
                      }
                    }}
                    className={cn(
                      'flex w-full flex-col gap-1 p-3.5 text-left transition-colors duration-150 cursor-pointer',
selected ? 'bg-brand-soft' : 'hover:bg-subtle/40',
                    )}
                  >
                    <div className="flex items-center justify-between gap-2">
                      <span className="truncate text-sm font-medium text-foreground">
                        {ticket.subject}
                      </span>
                      <span
                        className={cn(
                          'shrink-0 rounded px-1.5 py-0.5 text-[10px] font-medium',
                          ticket.status === 1
                            ? 'bg-subtle text-muted'
                            : ticket.reply_status === 0
                              ? 'bg-warning/15 text-warning'
                              : 'bg-success/15 text-success',
                        )}
                      >
                        {ticket.status === 1 ? t('tickets.k007') : ticket.reply_status === 0 ? t('tickets.k010') : t('tickets.k011')}
                      </span>
                    </div>
                    <div className="flex items-center justify-between text-xs text-secondary tabular-nums">
                      <span className="truncate">{ticket.user?.email ?? `User #${ticket.user_id}`}</span>
                      <span>{formatDateTime(ticket.updated_at).slice(5)}</span>
                    </div>
                  </button>
                );
              })}
            </div>
          )}
          <nav aria-label={t('tickets.pagination')} className="flex flex-wrap items-center justify-between gap-2 border-t border-border p-3 text-xs text-secondary">
            <span>{t('dataTable.k003', { v0: page, v1: pageCount })}</span>
            <div className="flex gap-2">
              <Button type="button" variant="outline" size="sm" aria-label={t('common.prevPage')}
                disabled={page <= 1 || listQuery.isFetching} onClick={() => setPage(current => Math.max(1, current - 1))}>
                {t('common.prevPage')}
              </Button>
              <Button type="button" variant="outline" size="sm" aria-label={t('common.nextPage')}
                disabled={page >= pageCount || listQuery.isFetching || !listQuery.isSuccess}
                onClick={() => setPage(current => Math.min(pageCount, current + 1))}>
                {t('common.nextPage')}
              </Button>
            </div>
          </nav>
        </aside>

        {/* Right Conversation Workbench */}
        <section id="ticket-conversation" ref={conversation} className="flex flex-col rounded-xl border border-border bg-surface overflow-hidden lg:col-span-8 min-h-112 scroll-mt-18">
          {!detail ? (
            <div className="flex flex-1 items-center justify-center p-8 text-sm text-secondary">
              {detailQuery.isError ? (
                <QueryError onRetry={() => void detailQuery.refetch()} />
              ) : (
                detailQuery.isPending && activeId !== null ? t('common.loading') : t('tickets.k016')
              )}
            </div>
          ) : (
            <>
              {detailQuery.isError && <div className="p-3"><QueryError onRetry={() => void detailQuery.refetch()} /></div>}
              <div className="flex flex-wrap items-center justify-between gap-3 border-b border-border px-5 py-3.5">
                <div>
                  <h2 className="text-base font-semibold text-foreground">{detail.subject}</h2>
                  <p className="text-xs text-secondary tabular-nums">
                    #{detail.id} · {t('tickets.k018')}: {detail.user?.email ?? `#${detail.user_id}`}
                  </p>
                </div>

                {detail.status === 0 && (
                  <Button
                    type="button"
                    variant="outline"
                    size="sm"
                    disabled={ticketPending}
                    onClick={() => { if (!ticketPending) void runWrite(() => closeMutation.mutateAsync(detail.id)); }}
                  >
                    <Lock className="h-3.5 w-3.5" />
                    <span>{t('tickets.k012')}</span>
                  </Button>
                )}
              </div>

              <div className="flex-1 max-h-[50dvh] space-y-4 overflow-y-auto p-5">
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
                        'flex flex-col max-w-[80%]',
                        isAdminReply ? 'ml-auto items-end' : 'mr-auto items-start',
                      )}
                    >
                      <div className="mb-1 flex items-center gap-2 text-xs text-muted tabular-nums">
                        <span>{isAdminReply ? t('tickets.k013') : t('system.k001')}</span>
                        <span>{formatDateTime(msg.created_at)}</span>
                      </div>
                      <div
                        className={cn(
                          'rounded-xl px-4 py-2.5 text-sm whitespace-pre-wrap break-words leading-relaxed',
                          isAdminReply
                            ? 'bg-brand text-brand-fg'
                            : 'border border-border bg-subtle/60 text-foreground',
                        )}
                      >
                        {stripLegacyTicketImages(msg.message)}
                        {imageUrls.length > 0 && (
                          <div className="mt-2 flex flex-wrap gap-2">
                            {imageUrls.map((url, idx) =>
                              failedImages.has(url) ? (
                                <div
                                  key={url}
                                  className="flex h-20 w-20 items-center justify-center rounded-lg border border-border bg-subtle px-2 text-center text-[11px] text-muted"
                                >
                                  {t('tickets.k019')}
                                </div>
                              ) : (
                                <button
                                  key={url}
                                  type="button"
                                  aria-label={t('tickets.imageNumber', { v0: idx + 1 })}
                                  onClick={(event) => { lightboxTrigger.current = event.currentTarget; setLightbox({ urls: imageUrls, index: idx }); }}
                                  className="h-20 w-20 cursor-pointer overflow-hidden rounded-lg border border-border bg-subtle transition-opacity hover:opacity-85"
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
                  className="border-t border-border bg-subtle/25 p-4 flex flex-col gap-3"
                >
                  <label htmlFor="ticket-reply" className="text-xs font-medium">{t('tickets.replyLabel')}</label>
                  <div className="flex flex-col gap-3 sm:flex-row sm:items-end">
                    <Textarea
                      id="ticket-reply"
                      rows={3}
                      placeholder={t('tickets.k014')}
                      value={replyText}
                      onChange={(e) => setReplyText(e.target.value)}
                      onKeyDown={(e) => { if ((e.ctrlKey || e.metaKey) && e.key === 'Enter') submitReply(); }}
                      className="flex-1"
                    />
                    <Button
                      type="submit"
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
      <Dialog open={lightbox !== null} onOpenChange={(open) => { if (!open) setLightbox(null); }}>
        {lightbox && lightbox.urls[lightbox.index] && (
          <DialogContent className="max-w-3xl" aria-label={t('tickets.k020')} aria-describedby={undefined}
            onCloseAutoFocus={(event) => { event.preventDefault(); lightboxTrigger.current?.focus(); }}>
            <DialogTitle>{t('tickets.k020')} · {lightbox.index + 1} / {lightbox.urls.length}</DialogTitle>
            <img
              src={lightbox.urls[lightbox.index]}
              alt=""
              className="mx-auto max-h-[65dvh] max-w-full rounded-lg object-contain"
            />
            <a href={lightbox.urls[lightbox.index]} target="_blank" rel="noreferrer"
              className="max-w-full break-all text-sm font-medium text-brand underline">
              {lightbox.urls[lightbox.index]}
            </a>
          </DialogContent>
        )}
      </Dialog>
    </div>
  );
}
