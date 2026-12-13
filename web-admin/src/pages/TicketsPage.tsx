import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query';
import { Lock, Search, Send, X } from 'lucide-react';
import { type FormEvent, useEffect, useState } from 'react';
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
import { t } from '@/i18n';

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
    refetchInterval: 10_000,
  });

  const tickets = listQuery.data?.data ?? [];

  useEffect(() => {
    if (tickets.length === 0) {
      setActiveId(null);
      return;
    }
    if (activeId === null || !tickets.some((t) => t.id === activeId)) {
      setActiveId(tickets[0]?.id ?? null);
    }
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
    refetchInterval: 5000,
  });

  const replyMutation = useMutation({
    mutationFn: async () => {
      if (activeId === null) throw new ApiRequestError('No ticket');
      return unwrapEnvelope(
        await apiClient.POST('/api/v2/{secure_path}/ticket/reply', {
          params: { path: adminPathParams() },
          body: { id: activeId, message: replyText.trim(), images: replyImages },
        }),
      );
    },
    onSuccess: (data) => {
      setReplyText('');
      setReplyImages([]);
      setUploaderKey((k) => k + 1);
      void queryClient.invalidateQueries({ queryKey: ['admin', 'ticket-detail', activeId] });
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

  const handleReplySubmit = (e: FormEvent) => {
    e.preventDefault();
    if (!replyText.trim()) return;
    replyMutation.mutate();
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
              value={emailSearch}
              onChange={(e) => setEmailSearch(e.target.value)}
              className="pl-9"
            />
          </div>
          <Select
            className="w-32"
            value={statusFilter}
            onChange={(e) => setStatusFilter(e.target.value)}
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
          {tickets.length === 0 ? (
            <div className="p-8 text-center text-sm text-secondary">{t('tickets.k009')}</div>
          ) : (
            <div className="max-h-[70dvh] divide-y divide-border overflow-y-auto">
              {tickets.map((ticket) => {
                const selected = ticket.id === activeId;
                return (
                  <button
                    key={ticket.id}
                    type="button"
                    onClick={() => setActiveId(ticket.id)}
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
        </aside>

        {/* Right Conversation Workbench */}
        <section className="flex flex-col rounded-xl border border-border bg-surface overflow-hidden lg:col-span-8 min-h-112">
          {!detail ? (
            <div className="flex flex-1 items-center justify-center p-8 text-sm text-secondary">
              {t('tickets.k016')}
            </div>
          ) : (
            <>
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
                    disabled={closeMutation.isPending}
                    onClick={() => closeMutation.mutate(detail.id)}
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
                  const imageUrls = [...new Set([...(msg.images ?? []), ...(msg.linked_images ?? []), ...legacyTicketImages(msg.message)])];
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
                                  onClick={() => setLightbox({ urls: imageUrls, index: idx })}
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
                  <div className="flex flex-col gap-3 sm:flex-row sm:items-end">
                    <Textarea
                      rows={3}
                      placeholder={t('tickets.k014')}
                      value={replyText}
                      onChange={(e) => setReplyText(e.target.value)}
                      className="flex-1"
                    />
                    <Button
                      type="submit"
                      disabled={!replyText.trim() || replyMutation.isPending}
                    >
                      <Send className="h-4 w-4" />
                      <span>{t('tickets.k015')}</span>
                    </Button>
                  </div>
                  {imageUploadEnabled && (
                    <TicketImageUploader
                      key={uploaderKey}
                      value={replyImages}
                      onChange={setReplyImages}
                      disabled={replyMutation.isPending}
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
            <span className="text-xs tabular-nums">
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
            className="mt-2 max-w-full truncate text-xs text-white/70 underline hover:text-white"
          >
            {lightbox.urls[lightbox.index]}
          </a>
        </div>
      )}
    </div>
  );
}
