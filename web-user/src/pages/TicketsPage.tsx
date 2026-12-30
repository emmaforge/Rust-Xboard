import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query';
import { Link } from '@tanstack/react-router';
import { ArrowRight, Plus } from 'lucide-react';
import { type FormEvent, useRef, useState } from 'react';
import { ApiRequestError, apiClient, unwrapEnvelope } from '@/api/client';
import { Button } from '@/components/ui/button';
import { TicketImageUploader } from '@/components/ticket/TicketImages';
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogHeader,
  DialogTitle,
} from '@/components/ui/dialog';
import { Input, Textarea } from '@/components/ui/input';
import { Label } from '@/components/ui/label';
import { formatDateTime } from '@/lib/format';
import { cn } from '@/lib/utils';
import { QueryError } from '@/components/ui/query-state';
import { useI18n } from '@/providers/i18n';
import { useToast } from '@/providers/toast';

export function TicketsPage() {
  const { t } = useI18n();
  const toast = useToast();
  const queryClient = useQueryClient();

  const [createOpen, setCreateOpen] = useState(false);
  const [subject, setSubject] = useState('');
  const [level, setLevel] = useState<number>(0);
  const [message, setMessage] = useState('');
  const [imageUrls, setImageUrls] = useState<string[]>([]);
  const [imagesUploading, setImagesUploading] = useState(false);
  // C16-P2-4 (`round16_dialog_session`)
  const createSessionRef = useRef(0);

  const commConfigQuery = useQuery({
    queryKey: ['user', 'comm', 'config'],
    queryFn: async () => unwrapEnvelope(await apiClient.GET('/api/v1/user/comm/config')),
    staleTime: 120_000,
  });
  // Default true until the config loads (backend default is true too).
  const imageUploadEnabled = commConfigQuery.data?.ticket_image_upload_enable ?? false;

  const ticketsQuery = useQuery({
    queryKey: ['user', 'tickets'],
    queryFn: async () => {
      const res = unwrapEnvelope(await apiClient.GET('/api/v1/user/ticket/fetch'));
      return Array.isArray(res) ? res : [res];
    },
  });

  const createMutation = useMutation({
    mutationFn: async (vars: {
      session: number;
      subject: string;
      level: number;
      message: string;
      imageUrls: string[];
    }) =>
      unwrapEnvelope(
        await apiClient.POST('/api/v1/user/ticket/save', {
          body: {
            subject: vars.subject.trim(),
            level: vars.level,
            message: vars.message.trim(),
            images: vars.imageUrls,
          },
        }),
      ),
    onSuccess: (_data, vars) => {
      if (createSessionRef.current === vars.session) {
        setCreateOpen(false);
        setSubject((cur) => (cur === vars.subject ? '' : cur));
        setLevel((cur) => (cur === vars.level ? 0 : cur));
        setMessage((cur) => (cur === vars.message ? '' : cur));
        setImageUrls((cur) =>
          JSON.stringify(cur) === JSON.stringify(vars.imageUrls) ? [] : cur,
        );
      }
      void queryClient.invalidateQueries({ queryKey: ['user', 'tickets'] });
      void queryClient.invalidateQueries({ queryKey: ['user', 'stat'] });
      toast.success(t('ticket.createdSuccess'));
    },
    onError: (err) => {
      toast.error(
        err instanceof ApiRequestError ? t(err.message) : t('Request failed, please try again later'),
      );
    },
  });

  const handleSubmit = (e: FormEvent) => {
    e.preventDefault();
    if (createMutation.isPending || !subject.trim() || !message.trim()) return;
    createMutation.mutate({
      session: createSessionRef.current,
      subject,
      level,
      message,
      imageUrls: [...imageUrls],
    });
  };

  const tickets = ticketsQuery.data ?? [];

  return (
    <div className="space-y-6">
      <div className="flex flex-col gap-3 sm:flex-row sm:items-end sm:justify-between">
        <div>
          <h1 className="text-2xl font-bold tracking-tight text-foreground">{t('ticket.title')}</h1>
          <p className="mt-1 text-sm text-secondary">{t('ticket.subtitle')}</p>
        </div>

        <Button type="button" disabled={createMutation.isPending} onClick={() => { if (createMutation.isPending) return; createSessionRef.current += 1; setCreateOpen(true); }}>
          <Plus className="h-4 w-4" />
          <span>{t('ticket.newTicket')}</span>
        </Button>
      </div>

      {ticketsQuery.isError && !ticketsQuery.data ? (
        <QueryError onRetry={() => void ticketsQuery.refetch()} />
      ) : ticketsQuery.isLoading ? (
        <div className="xb-surface rounded-2xl p-8 text-sm text-secondary">
          {t('common.loading')}
        </div>
      ) : tickets.length === 0 ? (
        <div className="xb-surface rounded-2xl p-10 text-center text-sm text-secondary">
          {t('common.empty')}
        </div>
      ) : (
        <div className="xb-surface overflow-hidden rounded-2xl">
          <div className="overflow-x-auto">
            <table className="w-full text-start text-sm">
              <thead>
                <tr className="border-b border-border bg-subtle/40 text-xs font-medium text-secondary">
                  <th className="px-4 py-3">#</th>
                  <th className="px-4 py-3">{t('ticket.subject')}</th>
                  <th className="px-4 py-3">{t('ticket.level')}</th>
                  <th className="px-4 py-3">{t('common.status')}</th>
                  <th className="px-4 py-3">{t('order.createdAt')}</th>
                  <th className="px-4 py-3 text-end">{t('common.actions')}</th>
                </tr>
              </thead>
              <tbody className="divide-y divide-border tabular-nums">
                {tickets.map((ticket) => (
                  <tr
                    key={ticket.id}
                    className="hover:bg-subtle/30 transition-colors duration-150"
                  >
                    <td className="px-4 py-3.5 font-mono text-xs text-secondary">#{ticket.id}</td>
                    <td className="px-4 py-3.5 font-medium text-foreground">{ticket.subject}</td>
                    <td className="px-4 py-3.5">
                      <span
                        className={cn(
                          'inline-flex rounded-md px-2 py-0.5 text-xs font-medium',
                          ticket.level === 2
                            ? 'bg-danger/15 text-danger'
                            : ticket.level === 1
                              ? 'bg-warning/15 text-warning'
                              : 'bg-subtle text-secondary',
                        )}
                      >
                        {t(`ticket.level.${ticket.level}`)}
                      </span>
                    </td>
                    <td className="px-4 py-3.5">
                      <span
                        className={cn(
                          'inline-flex rounded-md px-2 py-0.5 text-xs font-medium',
                          ticket.status === 1
                            ? 'bg-subtle text-muted'
                            : ticket.reply_status === 1
                              ? 'bg-success/15 text-success'
                              : 'bg-brand-soft text-brand',
                        )}
                      >
                        {ticket.status === 1
                          ? t('ticket.status.1')
                          : t(`ticket.replyStatus.${ticket.reply_status}`)}
                      </span>
                    </td>
                    <td className="px-4 py-3.5 text-xs text-secondary">
                      {formatDateTime(ticket.updated_at)}
                    </td>
                    <td className="px-4 py-3.5 text-end">
                      <Button asChild variant="outline" size="sm">
                        <Link
                          to="/tickets/$ticketId"
                          params={{ ticketId: String(ticket.id) }}
                        >
                          <span>{t('dash.viewNotice')}</span>
                          <ArrowRight className="h-3.5 w-3.5 rtl:rotate-180" />
                        </Link>
                      </Button>
                    </td>
                  </tr>
                ))}
              </tbody>
            </table>
          </div>
        </div>
      )}

      {/* Create Ticket Modal */}
      <Dialog open={createOpen} onOpenChange={(o) => { if (!o && createMutation.isPending) return; if (!o) createSessionRef.current += 1; setCreateOpen(o); }}>
        <DialogContent className="max-w-lg">
          <DialogHeader>
            <DialogTitle>{t('ticket.newTicket')}</DialogTitle>
            <DialogDescription>{t('ticket.subtitle')}</DialogDescription>
          </DialogHeader>

          <form onSubmit={handleSubmit} className="space-y-4">
            {/* C16-P2-3 (`round16_dialog_input_disable`) */}
            <fieldset disabled={createMutation.isPending} className="space-y-4 min-w-0">
            <div className="space-y-1.5">
              <Label htmlFor="ticket-subject">{t('ticket.subject')}</Label>
              <Input
                id="ticket-subject"
                required
                maxLength={200}
                value={subject}
                onChange={(e) => setSubject(e.target.value)}
                placeholder={t('ticket.subject')}
              />
            </div>

            <div className="space-y-1.5">
              <Label>{t('ticket.level')}</Label>
              <div className="grid grid-cols-3 gap-2">
                {([0, 1, 2] as const).map((lvl) => (
                  <button
                    key={lvl}
                    type="button"
                    onClick={() => setLevel(lvl)}
                    className={cn(
                      'rounded-lg border py-2 text-xs font-medium transition-colors duration-150 cursor-pointer',
                      level === lvl
                        ? 'border-brand bg-brand-soft text-brand'
                        : 'border-border bg-surface text-secondary hover:text-foreground',
                    )}
                  >
                    {t(`ticket.level.${lvl}`)}
                  </button>
                ))}
              </div>
            </div>

            <div className="space-y-1.5">
              <Label htmlFor="ticket-msg">{t('ticket.messagePlaceholder')}</Label>
              <Textarea
                id="ticket-msg"
                rows={4}
                required
                maxLength={10000}
                value={message}
                onChange={(e) => setMessage(e.target.value)}
                placeholder={t('ticket.messagePlaceholder')}
              />
            </div>

            {imageUploadEnabled && (
              <div className="space-y-1.5">
                <Label>{t('ticket.image.add')}</Label>
                <TicketImageUploader
                  value={imageUrls}
                  onChange={setImageUrls}
                  onUploadingChange={setImagesUploading}
                  disabled={createMutation.isPending}
                />
              </div>
            )}

            <Button
              type="submit"
              className="w-full"
              disabled={createMutation.isPending || imagesUploading}
            >
              {t('common.submit')}
            </Button>
            </fieldset>
          </form>
        </DialogContent>
      </Dialog>
    </div>
  );
}
