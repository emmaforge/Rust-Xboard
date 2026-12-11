import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query';
import { Link } from '@tanstack/react-router';
import { ArrowLeft, Lock, Send } from 'lucide-react';
import { type FormEvent, useEffect, useRef, useState } from 'react';
import { ApiRequestError, apiClient, unwrapEnvelope } from '@/api/client';
import { Button } from '@/components/ui/button';
import {
  TicketImageLightbox,
  TicketImageUploader,
  TicketMessageImages,
} from '@/components/ticket/TicketImages';
import { Textarea } from '@/components/ui/input';
import { formatDateTime } from '@/lib/format';
import { cn } from '@/lib/utils';
import { useI18n } from '@/providers/i18n';
import { useToast } from '@/providers/toast';

export function TicketDetailPage({ ticketId }: { ticketId: number }) {
  const { t } = useI18n();
  const toast = useToast();
  const queryClient = useQueryClient();

  const [replyText, setReplyText] = useState('');
  const [replyImages, setReplyImages] = useState<string[]>([]);
  const [lightbox, setLightbox] = useState<{ urls: string[]; index: number } | null>(null);
  const bottomRef = useRef<HTMLDivElement | null>(null);

  const commConfigQuery = useQuery({
    queryKey: ['user', 'comm', 'config'],
    queryFn: async () => unwrapEnvelope(await apiClient.GET('/api/v1/user/comm/config')),
    staleTime: 120_000,
  });
  const imageUploadEnabled = commConfigQuery.data?.ticket_image_upload_enable ?? true;

  const ticketQuery = useQuery({
    queryKey: ['user', 'ticket', ticketId],
    queryFn: async () => {
      const res = unwrapEnvelope(
        await apiClient.GET('/api/v1/user/ticket/fetch', {
          params: { query: { id: ticketId } },
        }),
      );
      if (Array.isArray(res)) {
        return res.find((item) => item.id === ticketId) ?? null;
      }
      return res;
    },
    refetchInterval: (query) => (query.state.data?.status === 0 ? 5000 : false),
  });

  const ticket = ticketQuery.data;
  const messages = ticket?.message ?? [];

  useEffect(() => {
    bottomRef.current?.scrollIntoView({ behavior: 'smooth', block: 'end' });
  }, [messages.length]);

  const replyMutation = useMutation({
    mutationFn: async () =>
      unwrapEnvelope(
        await apiClient.POST('/api/v1/user/ticket/reply', {
          body: { id: ticketId, message: replyText.trim(), images: replyImages },
        }),
      ),
    onSuccess: () => {
      setReplyText('');
      setReplyImages([]);
      void queryClient.invalidateQueries({ queryKey: ['user', 'ticket', ticketId] });
      void queryClient.invalidateQueries({ queryKey: ['user', 'tickets'] });
      toast.success(t('ticket.replySent'));
    },
    onError: (err) => {
      toast.error(
        err instanceof ApiRequestError ? t(err.message) : t('Request failed, please try again later'),
      );
    },
  });

  const closeMutation = useMutation({
    mutationFn: async () =>
      unwrapEnvelope(
        await apiClient.POST('/api/v1/user/ticket/close', {
          body: { id: ticketId },
        }),
      ),
    onSuccess: () => {
      void queryClient.invalidateQueries({ queryKey: ['user', 'ticket', ticketId] });
      void queryClient.invalidateQueries({ queryKey: ['user', 'tickets'] });
      void queryClient.invalidateQueries({ queryKey: ['user', 'stat'] });
      toast.success(t('ticket.closedSuccess'));
    },
    onError: (err) => {
      toast.error(
        err instanceof ApiRequestError ? t(err.message) : t('Close failed'),
      );
    },
  });

  const handleReply = (e: FormEvent) => {
    e.preventDefault();
    if (!replyText.trim()) return;
    replyMutation.mutate();
  };

  return (
    <div className="space-y-5">
      <div className="flex flex-wrap items-center justify-between gap-3">
        <div className="flex items-center gap-3 min-w-0">
          <Button asChild variant="ghost" size="sm">
            <Link to="/tickets">
              <ArrowLeft className="h-4 w-4 rtl:rotate-180" />
              <span>{t('common.back')}</span>
            </Link>
          </Button>
          {ticket && (
            <div className="min-w-0">
              <h1 className="truncate text-lg font-semibold text-foreground">{ticket.subject}</h1>
              <p className="text-xs text-secondary tabular-nums">
                #{ticket.id} · {t(`ticket.level.${ticket.level}`)} · {t(`ticket.status.${ticket.status}`)}
              </p>
            </div>
          )}
        </div>

        {ticket?.status === 0 && (
          <Button
            type="button"
            variant="outline"
            size="sm"
            disabled={closeMutation.isPending}
            onClick={() => closeMutation.mutate()}
          >
            <Lock className="h-3.5 w-3.5" />
            <span>{t('ticket.closeTicket')}</span>
          </Button>
        )}
      </div>

      {ticketQuery.isLoading || !ticket ? (
        <div className="xb-surface rounded-2xl p-8 text-sm text-secondary">
          {t('common.loading')}
        </div>
      ) : (
        <div className="xb-surface flex flex-col rounded-2xl overflow-hidden">
          {/* Conversation Stream */}
          <div className="max-h-[62dvh] min-h-80 space-y-4 overflow-y-auto p-5 sm:p-6">
            {messages.length === 0 ? (
              <p className="py-8 text-center text-sm text-secondary">{t('common.empty')}</p>
            ) : (
              messages.map((msg) => (
                <div
                  key={msg.id}
                  className={cn(
                    'flex flex-col max-w-[85%] sm:max-w-[72%]',
                    msg.is_me ? 'ms-auto items-end' : 'me-auto items-start',
                  )}
                >
                  <div className="mb-1 flex items-center gap-2 text-xs text-muted tabular-nums">
                    <span className="font-medium text-secondary">
                      {msg.is_me ? t('ticket.me') : t('ticket.support')}
                    </span>
                    <span>{formatDateTime(msg.created_at)}</span>
                  </div>
                  <div
                    className={cn(
                      'rounded-2xl px-4 py-2.5 text-sm whitespace-pre-wrap break-words leading-relaxed shadow-xs',
                      msg.is_me
                        ? 'bg-brand text-brand-fg rounded-br-md'
                        : 'border border-border bg-subtle/65 text-foreground rounded-bl-md',
                    )}
                  >
                    {msg.message}
                    <TicketMessageImages
                      images={msg.images ?? []}
                      linkedImages={msg.linked_images ?? []}
                      onPreview={(urls, index) => setLightbox({ urls, index })}
                    />
                  </div>
                </div>
              ))
            )}
            <div ref={bottomRef} />
          </div>

          {/* Composer or Closed Notice */}
          <div className="border-t border-border/80 bg-subtle/35 p-4">
            {ticket.status === 0 ? (
              <form onSubmit={handleReply} className="flex flex-col gap-3">
                {imageUploadEnabled && (
                  <TicketImageUploader
                    value={replyImages}
                    onChange={setReplyImages}
                    disabled={replyMutation.isPending}
                  />
                )}
                <div className="flex flex-col gap-3 sm:flex-row sm:items-end">
                  <Textarea
                    rows={3}
                    required
                    value={replyText}
                    onChange={(e) => setReplyText(e.target.value)}
                    placeholder={t('ticket.messagePlaceholder')}
                    className="flex-1"
                  />
                  <Button
                    type="submit"
                    disabled={!replyText.trim() || replyMutation.isPending}
                    className="sm:shrink-0"
                  >
                    <Send className="h-4 w-4" />
                    <span>{t('ticket.sendReply')}</span>
                  </Button>
                </div>
              </form>
            ) : (
              <p className="text-center text-xs text-secondary py-2">
                {t('ticket.closedBanner')}
              </p>
            )}
          </div>
        </div>
      )}
      {lightbox && (
        <TicketImageLightbox
          urls={lightbox.urls}
          index={lightbox.index}
          onClose={() => setLightbox(null)}
          onIndexChange={(index) => setLightbox((prev) => (prev ? { ...prev, index } : prev))}
        />
      )}
    </div>
  );
}
