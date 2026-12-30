import {
  closestCenter,
  DndContext,
  type DragEndEvent,
  PointerSensor,
  useSensor,
  useSensors,
} from '@dnd-kit/core';
import {
  arrayMove,
  SortableContext,
  useSortable,
  verticalListSortingStrategy,
} from '@dnd-kit/sortable';
import { CSS } from '@dnd-kit/utilities';
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query';
import { Edit3, GripVertical, Plus, Trash2 } from 'lucide-react';
import { type FormEvent, useEffect, useRef, useState } from 'react';
import { Markdown } from '@/components/Markdown';
import {
  ApiRequestError,
  adminPathParams,
  apiClient,
  type Schemas,
  unwrapEnvelope,
} from '@/api/client';
import { Button } from '@/components/ui/button';
import { PageHero } from '@/components/layout/PageHero';
import { Switch } from '@/components/ui/controls';
import {
  Dialog,
  DialogDescription,
  DialogHeader,
  DialogTitle,
  DrawerContent,
} from '@/components/ui/dialog';
import { Input, Select, Textarea } from '@/components/ui/input';
import { Label } from '@/components/ui/label';
import { formatDateTime } from '@/lib/format';
import { useToast } from '@/providers/toast';
import { t } from '@/i18n';
import { useActionMutex, useMutexPendingList } from '@/lib/use-action-mutex';

interface AdminKnowledgeItem {
  id: number;
  language: string;
  category: string;
  title: string;
  body: string;
  sort?: number | null;
  show: boolean;
  created_at: number | string;
  updated_at: number | string;
}

function parseKnowledgeList(raw: unknown): AdminKnowledgeItem[] {
  if (Array.isArray(raw)) {
    return raw as AdminKnowledgeItem[];
  }
  return [];
}

function parseKnowledgeSingle(raw: unknown): AdminKnowledgeItem | null {
  if (typeof raw === 'object' && raw !== null && 'id' in raw && 'body' in raw) {
    return raw as AdminKnowledgeItem;
  }
  return null;
}

function DragHandle({ attributes, listeners }: ReturnType<typeof useSortable>) {
  return (
    <button
      type="button"
      className="flex h-11 w-11 shrink-0 cursor-grab touch-none items-center justify-center rounded-xl text-secondary hover:bg-subtle hover:text-foreground active:cursor-grabbing"
      {...attributes}
      {...listeners}
    >
      <GripVertical className="h-5 w-5" />
    </button>
  );
}

function SortableNoticeRow({
  item,
  onToggle,
  onEdit,
  onDelete,
}: {
  item: Schemas['AdminNoticeDto'];
  onToggle: (id: number) => void;
  onEdit: (item: Schemas['AdminNoticeDto']) => void;
  onDelete: (id: number) => void;
}) {
  const sortable = useSortable({ id: item.id });
  const { setNodeRef, transform, transition, isDragging } = sortable;
  return (
    <article
      ref={setNodeRef}
      style={{ transform: CSS.Transform.toString(transform), transition }}
      className={`flex gap-2 px-4 py-5 sm:px-5 ${isDragging ? 'bg-subtle opacity-80' : ''}`}
    >
      <DragHandle {...sortable} />
      <div className="min-w-0 flex-1">
        <p className="text-sm font-semibold text-secondary tabular-nums">
          #{item.id} · {formatDateTime(item.updated_at)}
        </p>
        <h3 className="mt-1 text-lg leading-snug font-[700] tracking-[-0.01em] text-foreground">
          {item.title}
        </h3>
        {item.tags.length > 0 ? (
          <div className="mt-2.5 flex flex-wrap gap-1.5">
            {item.tags.map((tag) => (
              <span
                key={tag}
                className="rounded-full border border-border bg-subtle/60 px-2.5 py-1 text-[13px] font-semibold text-foreground"
              >
                {tag}
              </span>
            ))}
          </div>
        ) : null}
        <div className="mt-3 flex flex-wrap items-center gap-2">
          <label className="inline-flex min-h-11 cursor-pointer items-center gap-2.5 rounded-xl border border-border px-3.5 text-sm font-semibold">
            <Switch checked={item.show} onCheckedChange={() => onToggle(item.id)} />
            <span>{t('plans.k015')}</span>
          </label>
          <Button type="button" variant="outline" className="h-11 px-4" onClick={() => onEdit(item)}>
            <Edit3 className="h-4 w-4" />
            <span>{t('common.actions')}</span>
          </Button>
          <Button aria-label={t('common.delete')} title={t('common.delete')} type="button" variant="ghost" size="icon" className="h-11 w-11" onClick={() => onDelete(item.id)}>
            <Trash2 className="h-4.5 w-4.5 text-danger" />
          </Button>
        </div>
      </div>
    </article>
  );
}

function SortableDocRow({
  item,
  onToggle,
  onEdit,
  onDelete,
}: {
  item: AdminKnowledgeItem;
  onToggle: (id: number) => void;
  onEdit: (item: AdminKnowledgeItem) => void;
  onDelete: (id: number) => void;
}) {
  const sortable = useSortable({ id: item.id });
  const { setNodeRef, transform, transition, isDragging } = sortable;
  return (
    <article
      ref={setNodeRef}
      style={{ transform: CSS.Transform.toString(transform), transition }}
      className={`flex gap-2 px-4 py-5 sm:px-5 ${isDragging ? 'bg-subtle opacity-80' : ''}`}
    >
      <DragHandle {...sortable} />
      <div className="min-w-0 flex-1">
        <p className="flex flex-wrap items-center gap-2 text-sm font-semibold text-secondary tabular-nums">
          <span className="rounded-full bg-brand-soft px-2.5 py-1 font-mono text-[13px] font-semibold text-brand">
            {item.language}
          </span>
          <span>
            {item.category} · #{item.id} · {formatDateTime(item.updated_at)}
          </span>
        </p>
        <h3 className="mt-2 text-lg leading-snug font-[700] tracking-[-0.01em] text-foreground">
          {item.title}
        </h3>
        <div className="mt-3 flex flex-wrap items-center gap-2">
          <label className="inline-flex min-h-11 cursor-pointer items-center gap-2.5 rounded-xl border border-border px-3.5 text-sm font-semibold">
            <Switch checked={item.show} onCheckedChange={() => onToggle(item.id)} />
            <span>{t('plans.k015')}</span>
          </label>
          <Button type="button" variant="outline" className="h-11 px-4" onClick={() => onEdit(item)}>
            <Edit3 className="h-4 w-4" />
            <span>{t('common.actions')}</span>
          </Button>
          <Button aria-label={t('common.delete')} title={t('common.delete')} type="button" variant="ghost" size="icon" className="h-11 w-11" onClick={() => onDelete(item.id)}>
            <Trash2 className="h-4.5 w-4.5 text-danger" />
          </Button>
        </div>
      </div>
    </article>
  );
}

export function ContentPage() {
  const toast = useToast();
  const queryClient = useQueryClient();
  const sensors = useSensors(useSensor(PointerSensor, { activationConstraint: { distance: 5 } }));
  const [notices, setNotices] = useState<Schemas['AdminNoticeDto'][]>([]);
  const [docs, setDocs] = useState<AdminKnowledgeItem[]>([]);

  // Notice Editor state
  const [noticeOpen, setNoticeOpen] = useState(false);
  const [editingNotice, setEditingNotice] = useState<Schemas['AdminNoticeDto'] | null>(null);
  const [nTitle, setNTitle] = useState('');
  const [nImgUrl, setNImgUrl] = useState('');
  const [nTags, setNTags] = useState('');
  const [nContent, setNContent] = useState('');
  const [nShow, setNShow] = useState(true);

  // Knowledge Editor state
  const [docOpen, setDocOpen] = useState(false);
  const [editingDocId, setEditingDocId] = useState<number | null>(null);
  const [dLang, setDLang] = useState('zh-CN');
  const [dCategory, setDCategory] = useState(t('content.k001'));
  const [dTitle, setDTitle] = useState('');
  const [dBody, setDBody] = useState('');
  const [dShow, setDShow] = useState(true);
  // R3 C-L9: sequence guard — a slow detail fetch for doc A must
  // not overwrite the editor after doc B was opened, nor clobber
  // text typed while it was in flight.
  const docFetchSeqRef = useRef(0);
  const noticeSessionRef = useRef(0);
  const dBodyDirtyRef = useRef(false);
  // Round-8 C8-P2-3: save disabled until the detail body arrives
  // (list rows may carry a truncated/absent body).
  const [docBodyLoaded, setDocBodyLoaded] = useState(true);
  const [docLoadFailed, setDocLoadFailed] = useState(false);
  const [docRetryPending, setDocRetryPending] = useState(false);

  const noticesQuery = useQuery({
    queryKey: ['admin', 'notices'],
    queryFn: async () =>
      unwrapEnvelope(
        await apiClient.GET('/api/v2/{secure_path}/notice/fetch', {
          params: { path: adminPathParams() },
        }),
      ),
  });

  // Login popup notice selection lives in site config:
  // -1 = latest visible (default), 0 = no popup, >0 = notice id.
  const configQuery = useQuery({
    queryKey: ['admin', 'config'],
    queryFn: async () =>
      unwrapEnvelope(
        await apiClient.GET('/api/v2/{secure_path}/config/fetch', {
          params: { path: adminPathParams() },
        }),
      ),
  });
  const popupNoticeId = (() => {
    const site = (configQuery.data as Record<string, unknown> | undefined)?.site as
      | Record<string, unknown>
      | undefined;
    const v = Number(site?.login_popup_notice_id ?? -1);
    return Number.isFinite(v) ? v : -1;
  })();
  const savePopupMutation = useMutation({
    mutationFn: async (id: number) => {
      if (!configQuery.isSuccess) throw new ApiRequestError(t('common.loadFailed'));
      return unwrapEnvelope(
        await apiClient.POST('/api/v2/{secure_path}/config/save', {
          params: { path: adminPathParams() },
          body: { login_popup_notice_id: id },
        }),
      );
    },
    onSuccess: () => {
      void queryClient.invalidateQueries({ queryKey: ['admin', 'config'] });
      toast.success(t('content.k002'));
    },
    onError: (err) => toast.error(err instanceof ApiRequestError ? err.message : t('nodeGroups.k003')),
  });

  const docsQuery = useQuery({
    queryKey: ['admin', 'knowledge'],
    queryFn: async () => {
      const raw = unwrapEnvelope(
        await apiClient.GET('/api/v2/{secure_path}/knowledge/fetch', {
          params: { path: adminPathParams() },
        }),
      );
      return parseKnowledgeList(raw);
    },
  });

  useEffect(() => {
    if (noticesQuery.data) setNotices(noticesQuery.data);
  }, [noticesQuery.data]);

  useEffect(() => {
    if (docsQuery.data) setDocs(docsQuery.data);
  }, [docsQuery.data]);

  // Round-14 C14-P2-6: one mutex for popup/notice/doc actions
  // (popup points at a notice, so they share the group).
  const contentMutex = useActionMutex();

  const openNoticeEditor = (item: Schemas['AdminNoticeDto'] | null) => {
    if (contentMutex.pendingRef.current) return;
    noticeSessionRef.current += 1;
    setEditingNotice(item);
    setNTitle(item?.title ?? '');
    setNImgUrl(item?.img_url ?? '');
    setNTags(item?.tags.join(', ') ?? '');
    setNContent(item?.content ?? '');
    setNShow(item?.show ?? true);
    setNoticeOpen(true);
  };

  const openDocEditor = async (item: AdminKnowledgeItem | null) => {
    if (contentMutex.pendingRef.current) return;
    const seq = ++docFetchSeqRef.current;
    // Round-12 C12-P2-1: a retry still in flight for the previous
    // document will never clear pending (its finally is seq-gated),
    // which wedged the retry button for the whole page session.
    setDocRetryPending(false);
    dBodyDirtyRef.current = false;
    if (!item) {
      setDocBodyLoaded(true);
      setDocLoadFailed(false);
      setEditingDocId(null);
      setDLang('zh-CN');
      setDCategory(t('content.k001'));
      setDTitle('');
      setDBody('');
      setDShow(true);
      setDocOpen(true);
      return;
    }
    setDocBodyLoaded(false);
    setDocLoadFailed(false);
    setEditingDocId(item.id);
    setDLang(item.language);
    setDCategory(item.category);
    setDTitle(item.title);
    setDBody(item.body ?? '');
    setDShow(item.show);
    setDocOpen(true);

    try {
      const raw = unwrapEnvelope(
        await apiClient.GET('/api/v2/{secure_path}/knowledge/fetch', {
          params: { path: adminPathParams(), query: { id: item.id } },
        }),
      );
      const detail = parseKnowledgeSingle(raw);
      // Round-9 C9-P2-1: loaded only when the real detail body
      // was applied -- parse-null, dirty-before-arrival, and
      // fetch failure all keep save disabled.
      if (detail && seq === docFetchSeqRef.current && !dBodyDirtyRef.current) {
        setDBody(detail.body);
        setDocBodyLoaded(true);
      } else if (seq === docFetchSeqRef.current) {
        // Round-10 C10-P2-2: surface the stuck state + retry
        // instead of a silently disabled save button.
        setDocLoadFailed(true);
      }
    } catch {
      // Detail failed: keep save disabled for existing docs so a
      // truncated list body cannot overwrite the stored one.
      if (seq === docFetchSeqRef.current) setDocLoadFailed(true);
    }
  };

  const retryDocDetail = async () => {
    if (!editingDocId || docRetryPending) return;
    // Round-11 C11-P2-5: clicking retry consents to overwriting
    // edits made BEFORE the click, not edits typed while the
    // retry is in flight. Reset the dirty flag as the snapshot;
    // typing during the fetch re-dirties it and the late
    // response must not clobber that newer text.
    dBodyDirtyRef.current = false;
    setDocRetryPending(true);
    const seq = ++docFetchSeqRef.current;
    try {
      const raw = unwrapEnvelope(
        await apiClient.GET('/api/v2/{secure_path}/knowledge/fetch', {
          params: { path: adminPathParams(), query: { id: editingDocId } },
        }),
      );
      const detail = parseKnowledgeSingle(raw);
      if (detail && seq === docFetchSeqRef.current && !dBodyDirtyRef.current) {
        setDBody(detail.body);
        setDocBodyLoaded(true);
        setDocLoadFailed(false);
      } else if (seq === docFetchSeqRef.current) {
        // Dirty-during-retry (or parse failure): keep the newer
        // edit and the warning; save stays disabled.
        setDocLoadFailed(true);
      }
    } catch {
      if (seq === docFetchSeqRef.current) setDocLoadFailed(true);
    } finally {
      if (seq === docFetchSeqRef.current) setDocRetryPending(false);
    }
  };

  const saveNoticeMutation = useMutation({
    mutationFn: async (_session: number) =>
      unwrapEnvelope(
        await apiClient.POST('/api/v2/{secure_path}/notice/save', {
          params: { path: adminPathParams() },
          body: {
            id: editingNotice?.id ?? null,
            title: nTitle.trim(),
            content: nContent,
            img_url: nImgUrl.trim() || null,
            // Round-24 form3: untouched tags carry back
            // verbatim; dirty tags survive an edit too.
            tags:
              editingNotice && nTags === editingNotice.tags.join(', ')
                ? editingNotice.tags
                : [
                    ...nTags
                      .split(',')
                      .map((t) => t.trim())
                      .filter(Boolean),
                    ...(editingNotice?.tags.filter(
                      (tg) => tg !== tg.trim() || tg.includes(',') || tg === '',
                    ) ?? []),
                  ],
            show: nShow,
          },
        }),
      ),
    onSuccess: (_data, session) => {
      if (noticeSessionRef.current === session) setNoticeOpen(false);
      void queryClient.invalidateQueries({ queryKey: ['admin', 'notices'] });
      toast.success(t('content.k002'));
    },
    onError: (err) => toast.error(err instanceof ApiRequestError ? err.message : t('nodeGroups.k003')),
  });

  const toggleNoticeMutation = useMutation({
    mutationFn: async (id: number) =>
      unwrapEnvelope(
        await apiClient.POST('/api/v2/{secure_path}/notice/show', {
          params: { path: adminPathParams() },
          body: { id },
        }),
      ),
    onSuccess: () => void queryClient.invalidateQueries({ queryKey: ['admin', 'notices'] }),
    onError: (err) => toast.error(err instanceof ApiRequestError ? err.message : t('nodeGroups.k003')),
  });

  const dropNoticeMutation = useMutation({
    mutationFn: async (id: number) =>
      unwrapEnvelope(
        await apiClient.POST('/api/v2/{secure_path}/notice/drop', {
          params: { path: adminPathParams() },
          body: { id },
        }),
      ),
    onSuccess: () => {
      void queryClient.invalidateQueries({ queryKey: ['admin', 'notices'] });
      toast.success(t('content.k003'));
    },
    onError: (err) => toast.error(err instanceof ApiRequestError ? err.message : t('nodeGroups.k003')),
  });

  const saveDocMutation = useMutation({
    mutationFn: async (_session: number) =>
      unwrapEnvelope(
        await apiClient.POST('/api/v2/{secure_path}/knowledge/save', {
          params: { path: adminPathParams() },
          body: {
            id: editingDocId,
            language: dLang,
            category: dCategory.trim(),
            title: dTitle.trim(),
            body: dBody,
            show: dShow,
          },
        }),
      ),
    onSuccess: (_data, session) => {
      if (docFetchSeqRef.current === session) setDocOpen(false);
      void queryClient.invalidateQueries({ queryKey: ['admin', 'knowledge'] });
      toast.success(t('content.k004'));
    },
    onError: (err) => toast.error(err instanceof ApiRequestError ? err.message : t('nodeGroups.k003')),
  });

  const toggleDocMutation = useMutation({
    mutationFn: async (id: number) =>
      unwrapEnvelope(
        await apiClient.POST('/api/v2/{secure_path}/knowledge/show', {
          params: { path: adminPathParams() },
          body: { id },
        }),
      ),
    onSuccess: () => void queryClient.invalidateQueries({ queryKey: ['admin', 'knowledge'] }),
    onError: (err) => toast.error(err instanceof ApiRequestError ? err.message : t('nodeGroups.k003')),
  });

  const dropDocMutation = useMutation({
    mutationFn: async (id: number) =>
      unwrapEnvelope(
        await apiClient.POST('/api/v2/{secure_path}/knowledge/drop', {
          params: { path: adminPathParams() },
          body: { id },
        }),
      ),
    onSuccess: () => {
      void queryClient.invalidateQueries({ queryKey: ['admin', 'knowledge'] });
      toast.success(t('content.k005'));
    },
    onError: (err) => toast.error(err instanceof ApiRequestError ? err.message : t('nodeGroups.k003')),
  });

  const sortNoticeMutation = useMutation({
    mutationFn: async (ids: number[]) =>
      unwrapEnvelope(
        await apiClient.POST('/api/v2/{secure_path}/notice/sort', {
          params: { path: adminPathParams() },
          body: { ids },
        }),
      ),
    onSuccess: () => {
      void queryClient.invalidateQueries({ queryKey: ['admin', 'notices'] });
      toast.success(t('content.k040'));
    },
    onError: (err) => {
      void queryClient.invalidateQueries({ queryKey: ['admin', 'notices'] });
      toast.error(err instanceof ApiRequestError ? err.message : t('nodeGroups.k003'));
    },
  });

  const sortDocMutation = useMutation({
    mutationFn: async (ids: number[]) =>
      unwrapEnvelope(
        await apiClient.POST('/api/v2/{secure_path}/knowledge/sort', {
          params: { path: adminPathParams() },
          body: { ids },
        }),
      ),
    onSuccess: () => {
      void queryClient.invalidateQueries({ queryKey: ['admin', 'knowledge'] });
      toast.success(t('content.k040'));
    },
    onError: (err) => {
      void queryClient.invalidateQueries({ queryKey: ['admin', 'knowledge'] });
      toast.error(err instanceof ApiRequestError ? err.message : t('nodeGroups.k003'));
    },
  });

  const contentPending = useMutexPendingList(contentMutex, 'content', [
    savePopupMutation.isPending,
    saveNoticeMutation.isPending,
    toggleNoticeMutation.isPending,
    dropNoticeMutation.isPending,
    saveDocMutation.isPending,
    toggleDocMutation.isPending,
    dropDocMutation.isPending,
    sortNoticeMutation.isPending,
    sortDocMutation.isPending,
  ]);

  const handleNoticeDragEnd = (e: DragEndEvent) => {
    if (contentPending) return;
    const { active, over } = e;
    if (!over || active.id === over.id) return;
    const oldIdx = notices.findIndex((i) => i.id === active.id);
    const newIdx = notices.findIndex((i) => i.id === over.id);
    if (oldIdx < 0 || newIdx < 0) return;
    const next = arrayMove(notices, oldIdx, newIdx);
    setNotices(next);
    sortNoticeMutation.mutate(next.map((i) => i.id));
  };

  const handleDocDragEnd = (e: DragEndEvent) => {
    if (contentPending) return;
    const { active, over } = e;
    if (!over || active.id === over.id) return;
    const oldIdx = docs.findIndex((i) => i.id === active.id);
    const newIdx = docs.findIndex((i) => i.id === over.id);
    if (oldIdx < 0 || newIdx < 0) return;
    const next = arrayMove(docs, oldIdx, newIdx);
    setDocs(next);
    sortDocMutation.mutate(next.map((i) => i.id));
  };

  const handleNoticeSubmit = (e: FormEvent) => {
    e.preventDefault();
    if (contentPending || !nTitle.trim()) return;
    saveNoticeMutation.mutate(noticeSessionRef.current);
  };

  const handleDocSubmit = (e: FormEvent) => {
    e.preventDefault();
    if (contentPending || !docBodyLoaded || !dTitle.trim() || !dCategory.trim()) return;
    saveDocMutation.mutate(docFetchSeqRef.current);
  };

  return (
    <div className="space-y-6">
      <PageHero
        title={t('content.k006')}
        description={t('content.k039')}
        statValue={notices.length}
        statLabel={t('content.k007')}
      />

      <div className="grid grid-cols-1 items-start gap-5 xl:grid-cols-2">
        {/* Announcements — editorial column 01 */}
        <section className="overflow-hidden rounded-[1.75rem] border border-border bg-surface">
          <header className="border-b border-border px-6 py-6 sm:px-7">
            <div className="flex flex-wrap items-start justify-between gap-4">
              <div>
                <p className="font-display text-sm font-[750] tracking-[0.18em] text-brand">01</p>
                <h2 className="mt-1 text-[1.625rem] leading-tight font-[750] tracking-[-0.02em] text-foreground">
                  {t('content.k007')}
                </h2>
                <p className="mt-1 text-sm font-semibold text-secondary tabular-nums">
                  {notices.filter((n) => n.show).length} / {notices.length} · {t('plans.k015')}
                </p>
              </div>
              <Button type="button" className="h-11" disabled={contentPending} onClick={() => openNoticeEditor(null)}>
                <Plus className="h-4 w-4" />
                <span>{t('content.k009')}</span>
              </Button>
            </div>
            <div className="mt-5 space-y-2 rounded-[1.25rem] bg-subtle/50 p-4">
              <Label>{t('content.k041')}</Label>
              <Select
                className="min-h-11 w-full"
                value={String(popupNoticeId)}
                disabled={contentPending}
                onChange={(e) => {
                  if (contentPending) return;
                  savePopupMutation.mutate(Number(e.target.value));
                }}
              >
                <option value="-1">{t('content.k042')}</option>
                <option value="0">{t('content.k043')}</option>
                {notices.map((n) => (
                  <option key={n.id} value={String(n.id)} disabled={!n.show}>
                    {n.show ? n.title : `${n.title} (${t('content.k045')})`}
                  </option>
                ))}
              </Select>
              <p className="text-sm font-medium text-secondary">{t('content.k044')}</p>
            </div>
          </header>
          {notices.length === 0 ? (
            <div className="px-6 py-16 text-center text-base font-medium text-secondary">
              {t('content.k038')}
            </div>
          ) : (
            <DndContext sensors={sensors} collisionDetection={closestCenter} onDragEnd={handleNoticeDragEnd}>
              <SortableContext items={notices.map((n) => n.id)} strategy={verticalListSortingStrategy}>
                <div className="divide-y divide-border">
                  {notices.map((n) => (
                    <SortableNoticeRow
                      key={n.id}
                      item={n}
                      onToggle={(id) => { if (!contentPending) toggleNoticeMutation.mutate(id); }}
                      onEdit={openNoticeEditor}
                      onDelete={(id) => { if (!contentPending && window.confirm(t('common.confirmDelete'))) dropNoticeMutation.mutate(id); }}
                    />
                  ))}
                </div>
              </SortableContext>
            </DndContext>
          )}
        </section>

        {/* Knowledge base — editorial column 02 */}
        <section className="overflow-hidden rounded-[1.75rem] border border-border bg-surface">
          <header className="border-b border-border px-6 py-6 sm:px-7">
            <div className="flex flex-wrap items-start justify-between gap-4">
              <div>
                <p className="font-display text-sm font-[750] tracking-[0.18em] text-brand">02</p>
                <h2 className="mt-1 text-[1.625rem] leading-tight font-[750] tracking-[-0.02em] text-foreground">
                  {t('content.k008')}
                </h2>
                <p className="mt-1 text-sm font-semibold text-secondary tabular-nums">
                  {docs.filter((d) => d.show).length} / {docs.length} · {t('plans.k015')}
                </p>
              </div>
              <Button type="button" className="h-11" disabled={contentPending} onClick={() => void openDocEditor(null)}>
                <Plus className="h-4 w-4" />
                <span>{t('content.k012')}</span>
              </Button>
            </div>
            <div className="mt-5 flex flex-wrap gap-1.5">
              {[...new Set(docs.map((d) => d.category))].map((category) => (
                <span
                  key={category}
                  className="rounded-full border border-border bg-subtle/60 px-3 py-1.5 text-[13px] font-semibold text-foreground"
                >
                  {category} · {docs.filter((d) => d.category === category).length}
                </span>
              ))}
            </div>
          </header>
          {docs.length === 0 ? (
            <div className="px-6 py-16 text-center text-base font-medium text-secondary">
              {t('content.k037')}
            </div>
          ) : (
            <DndContext sensors={sensors} collisionDetection={closestCenter} onDragEnd={handleDocDragEnd}>
              <SortableContext items={docs.map((d) => d.id)} strategy={verticalListSortingStrategy}>
                <div className="divide-y divide-border">
                  {docs.map((doc) => (
                    <SortableDocRow
                      key={doc.id}
                      item={doc}
                      onToggle={(id) => { if (!contentPending) toggleDocMutation.mutate(id); }}
                      onEdit={(item) => void openDocEditor(item)}
                      onDelete={(id) => { if (!contentPending && window.confirm(t('common.confirmDelete'))) dropDocMutation.mutate(id); }}
                    />
                  ))}
                </div>
              </SortableContext>
            </DndContext>
          )}
        </section>
      </div>

      {/* Notice Markdown Split Editor Drawer */}
      <Dialog open={noticeOpen} onOpenChange={(o) => { if (!o && saveNoticeMutation.isPending) return; setNoticeOpen(o); }}>
        <DrawerContent className="max-w-4xl" disableOverlayDismiss>
          <DialogHeader>
            <DialogTitle>{editingNotice ? t('content.k016') : t('content.k017')}</DialogTitle>
            <DialogDescription>{t('content.k018')}</DialogDescription>
          </DialogHeader>

          <form onSubmit={handleNoticeSubmit} className="mt-4 space-y-4 pb-6">
            {/* C16-P2-3 (`round16_dialog_input_disable`): inputs are disabled while the save is in flight, so success cannot close over newer edits. */}
            <fieldset disabled={saveNoticeMutation.isPending} className="space-y-4 min-w-0">
            <div className="grid grid-cols-1 gap-3 sm:grid-cols-3">
              <div className="space-y-1.5">
                <Label>{t('content.k010')}</Label>
                <Input required value={nTitle} onChange={(e) => setNTitle(e.target.value)} />
              </div>
              <div className="space-y-1.5">
                <Label>{t('content.k019')}</Label>
                <Input value={nImgUrl} onChange={(e) => setNImgUrl(e.target.value)} />
              </div>
              <div className="space-y-1.5">
                <Label>{t('content.k020')}</Label>
                <Input
                  placeholder={t('content.k021')}
                  value={nTags}
                  onChange={(e) => setNTags(e.target.value)}
                />
                {editingNotice &&
                  editingNotice.tags.some(
                    (tg) => tg !== tg.trim() || tg.includes(',') || tg === '',
                  ) && (
                    <p className="text-[11px] text-amber-600 dark:text-amber-400">
                      {t('content.k900', {
                        v0: editingNotice.tags
                          .filter(
                            (tg) =>
                              tg !== tg.trim() || tg.includes(',') || tg === '',
                          )
                          .map((tg) => JSON.stringify(tg))
                          .join(', '),
                      })}
                    </p>
                  )}
              </div>
            </div>

            <div className="grid grid-cols-1 gap-4 lg:grid-cols-2">
              <div className="space-y-1.5">
                <Label>{t('content.k022')}</Label>
                <Textarea
                  rows={14}
                  className="font-mono text-xs"
                  value={nContent}
                  onChange={(e) => setNContent(e.target.value)}
                />
              </div>
              <div className="space-y-1.5">
                <Label>{t('content.k023')}</Label>
                <div className="xb-markdown h-80 overflow-y-auto rounded-[1.25rem] border border-border bg-surface p-5 text-[15px] leading-relaxed">
                  <Markdown>{nContent}</Markdown>
                </div>
              </div>
            </div>

            <div className="flex items-center justify-between border-t border-border pt-4">
              <label className="inline-flex min-h-11 items-center gap-2.5 text-sm font-semibold cursor-pointer">
                <Switch checked={nShow} onCheckedChange={setNShow} />
                <span>{t('content.k024')}</span>
              </label>
              <div className="flex items-center gap-2">
                <Button type="button" variant="outline" disabled={saveNoticeMutation.isPending} onClick={() => { if (!saveNoticeMutation.isPending) setNoticeOpen(false); }}>
                  {t('users.k091')}
                </Button>
                <Button type="submit" disabled={contentPending}>
                  {t('content.k036')}
                </Button>
              </div>
            </div>
            </fieldset>
          </form>
        </DrawerContent>
      </Dialog>

      {/* Knowledge Markdown Split Editor Drawer */}
      <Dialog open={docOpen} onOpenChange={(o) => { if (!o && saveDocMutation.isPending) return; setDocOpen(o); }}>
        <DrawerContent className="max-w-4xl" disableOverlayDismiss>
          <DialogHeader>
            <DialogTitle>{editingDocId ? t('content.k025') : t('content.k026')}</DialogTitle>
            <DialogDescription>{t('content.k027')}</DialogDescription>
          </DialogHeader>

          <form onSubmit={handleDocSubmit} className="mt-4 space-y-4 pb-6">
            {/* C16-P2-3 (`round16_dialog_input_disable`): inputs are disabled while the save is in flight, so success cannot close over newer edits. */}
            <fieldset disabled={saveDocMutation.isPending} className="space-y-4 min-w-0">
            <div className="grid grid-cols-1 gap-3 sm:grid-cols-3">
              <div className="space-y-1.5">
                <Label>{t('content.k028')}</Label>
                <Select value={dLang} onChange={(e) => setDLang(e.target.value)}>
                  <option value="zh-CN">{t('content.k029')}</option>
                  <option value="zh-TW">{t('content.k030')}</option>
                  <option value="en-US">English (en-US)</option>
                  <option value="ru-RU">Русский (ru-RU)</option>
                </Select>
              </div>
              <div className="space-y-1.5">
                <Label>{t('content.k031')}</Label>
                <Input required value={dCategory} onChange={(e) => setDCategory(e.target.value)} />
              </div>
              <div className="space-y-1.5">
                <Label>{t('content.k032')}</Label>
                <Input required value={dTitle} onChange={(e) => setDTitle(e.target.value)} />
              </div>
            </div>

            <div className="grid grid-cols-1 gap-4 lg:grid-cols-2">
              <div className="space-y-1.5">
                <Label>{t('content.k033')}</Label>
                <Textarea
                  rows={14}
                  className="font-mono text-xs"
                  value={dBody}
                  onChange={(e) => { dBodyDirtyRef.current = true; setDBody(e.target.value); }}
                />
              </div>
              <div className="space-y-1.5">
                <Label>{t('content.k023')}</Label>
                <div className="xb-markdown h-80 overflow-y-auto rounded-[1.25rem] border border-border bg-surface p-5 text-[15px] leading-relaxed">
                  <Markdown>{dBody}</Markdown>
                </div>
              </div>
            </div>

            {docLoadFailed && !docBodyLoaded && (
              <div className="flex flex-wrap items-center justify-between gap-3 rounded-[1.25rem] border border-warning/40 bg-warning/5 px-4 py-3 text-sm font-semibold text-foreground">
                <span>{t('content.k046')}</span>
                <Button type="button" variant="outline" disabled={docRetryPending} onClick={() => void retryDocDetail()}>
                  {t('content.k047')}
                </Button>
              </div>
            )}

            <div className="flex items-center justify-between border-t border-border pt-4">
              <label className="inline-flex min-h-11 items-center gap-2.5 text-sm font-semibold cursor-pointer">
                <Switch checked={dShow} onCheckedChange={setDShow} />
                <span>{t('content.k034')}</span>
              </label>
              <div className="flex items-center gap-2">
                <Button type="button" variant="outline" disabled={saveDocMutation.isPending} onClick={() => { if (!saveDocMutation.isPending) setDocOpen(false); }}>
                  {t('users.k091')}
                </Button>
                <Button type="submit" disabled={contentPending || !docBodyLoaded}>
                  {t('content.k035')}
                </Button>
              </div>
            </div>
            </fieldset>
          </form>
        </DrawerContent>
      </Dialog>
    </div>
  );
}
