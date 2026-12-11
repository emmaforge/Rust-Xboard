import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query';
import { Link } from '@tanstack/react-router';
import { ArrowRight, Plus } from 'lucide-react';
import { type FormEvent, useState } from 'react';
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

  const commConfigQuery = useQuery({
    queryKey: ['user', 'comm', 'config'],
    queryFn: async () => unwrapEnvelope(await apiClient.GET('/api/v1/user/comm/config')),
    staleTime: 120_000,
  });
  // Default true until the config loads (backend default is true too).
  const imageUploadEnabled = commConfigQuery.data?.ticket_image_upload_enable ?? true;

  const ticketsQuery = useQuery({
    queryKey: ['user', 'tickets'],
    queryFn: async () => {
      const res = unwrapEnvelope(await apiClient.GET('/api/v1/user/ticket/fetch'));
      return Array.isArray(res) ? res : [res];
    },
  });

  const createMutation = useMutation({
    mutationFn: async () =>
      unwrapEnvelope(
        await apiClient.POST('/api/v1/user/ticket/save', {
          body: {
            subject: subject.trim(),
            level,
            message: message.trim(),
            images: imageUrls,
          },
        }),
      ),
    onSuccess: () => {
      setCreateOpen(false);
      setSubject('');
      setLevel(0);
      setMessage('');
      setImageUrls([]);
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
    if (!subject.trim() || !message.trim()) return;
    createMutation.mutate();
  };

  const tickets = ticketsQuery.data ?? [];

  return (
    <div className="space-y-6">
      <div className="flex flex-col gap-3 sm:flex-row sm:items-end sm:justify-between">
        <div>
          <h1 className="text-2xl font-bold tracking-tight text-foreground">{t('ticket.title')}</h1>
          <p className="mt-1 text-sm text-secondary">{t('ticket.subtitle')}</p>
        </div>

        <Button type="button" onClick={() => setCreateOpen(true)}>
          <Plus className="h-4 w-4" />
          <span>{t('ticket.newTicket')}</span>
        </Button>
      </div>

      {ticketsQuery.isLoading ? (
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
      <Dialog open={createOpen} onOpenChange={setCreateOpen}>
        <DialogContent className="max-w-lg">
          <DialogHeader>
            <DialogTitle>{t('ticket.newTicket')}</DialogTitle>
            <DialogDescription>{t('ticket.subtitle')}</DialogDescription>
          </DialogHeader>

          <form onSubmit={handleSubmit} className="space-y-4">
            <div className="space-y-1.5">
              <Label htmlFor="ticket-subject">{t('ticket.subject')}</Label>
              <Input
                id="ticket-subject"
                required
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
              <Label htmlFor="ticket-msg">{t('common.submit')}</Label>
              <Textarea
                id="ticket-msg"
                rows={4}
                required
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
                  disabled={createMutation.isPending}
                />
              </div>
            )}

            <Button
              type="submit"
              className="w-full"
              disabled={createMutation.isPending}
            >
              {t('common.submit')}
            </Button>
          </form>
        </DialogContent>
      </Dialog>
    </div>
  );
}
