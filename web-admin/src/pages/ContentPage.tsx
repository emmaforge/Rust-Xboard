import {
  closestCenter,
  DndContext,
  KeyboardSensor,
  PointerSensor,
  useSensor,
  useSensors,
} from '@dnd-kit/core';
import {
  sortableKeyboardCoordinates,
  SortableContext,
  useSortable,
  verticalListSortingStrategy,
} from '@dnd-kit/sortable';
import { CSS } from '@dnd-kit/utilities';
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query';
import { Edit3, GripVertical, Plus, Trash2 } from 'lucide-react';
import { type FormEvent, useId, useRef, useState } from 'react';
import { LoadError } from '@/components/LoadError';
import { Markdown } from '@/components/Markdown';
import {
  ApiRequestError,
  adminPathParams,
  apiClient,
  type Schemas,
  unwrapEnvelope,
} from '@/api/client';
import { Button } from '@/components/ui/button';
import { Switch, Tabs, TabsContent, TabsList, TabsTrigger } from '@/components/ui/controls';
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
import { useWriteLock } from '@/lib/use-write-lock';
import { useToast } from '@/providers/toast';
import { t } from '@/i18n';
import { useAdminSort } from '@/lib/use-admin-sort';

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

function DragHandle({ sortable, title, disabled }: {
  sortable: ReturnType<typeof useSortable>;
  title: string;
  disabled: boolean;
}) {
  return (
    <button
      ref={sortable.setActivatorNodeRef}
      type="button"
      className="text-muted hover:text-foreground cursor-grab active:cursor-grabbing touch-none"
      {...sortable.attributes}
      {...sortable.listeners}
      aria-label={t('content.reorder', { v0: title })}
      disabled={disabled}
    >
      <GripVertical className="h-4 w-4" />
    </button>
  );
}

function SortableNoticeRow({
  item,
  busy,
  onToggle,
  onEdit,
  onDelete,
}: {
  item: Schemas['AdminNoticeDto'];
  busy: boolean;
  onToggle: (id: number) => void;
  onEdit: (item: Schemas['AdminNoticeDto'], opener: HTMLButtonElement) => void;
  onDelete: (id: number) => void;
}) {
  const sortable = useSortable({ id: item.id });
  const { setNodeRef, transform, transition, isDragging } = sortable;
  return (
    <tr
      ref={setNodeRef}
      style={{ transform: CSS.Transform.toString(transform), transition }}
      className={`hover:bg-subtle/35 ${isDragging ? 'bg-subtle opacity-80' : ''}`}
    >
      <td className="px-3 py-3 w-10"><DragHandle sortable={sortable} title={item.title} disabled={busy} /></td>
      <td className="px-4 py-3 font-mono text-xs text-secondary">#{item.id}</td>
      <td className="px-4 py-3 font-medium text-foreground">{item.title}</td>
      <td className="px-4 py-3 text-xs text-secondary">{item.tags.join(', ') || '—'}</td>
      <td className="px-4 py-3">
        <Switch aria-label={t('plans.k015')} checked={item.show} disabled={busy} onCheckedChange={() => onToggle(item.id)} />
      </td>
      <td className="px-4 py-3 text-xs text-secondary">{formatDateTime(item.updated_at)}</td>
      <td className="px-4 py-3 text-right">
        <div className="inline-flex items-center gap-1">
          <Button aria-label={t('common.edit')} title={t('common.edit')} type="button" variant="ghost" size="icon" disabled={busy} onClick={event => onEdit(item, event.currentTarget)}>
            <Edit3 className="h-3.5 w-3.5" />
          </Button>
          <Button aria-label={t('common.delete')} title={t('common.delete')} type="button" variant="ghost" size="icon" disabled={busy} onClick={() => onDelete(item.id)}>
            <Trash2 className="h-3.5 w-3.5 text-danger" />
          </Button>
        </div>
      </td>
    </tr>
  );
}

function SortableDocRow({
  item,
  busy,
  onToggle,
  onEdit,
  onDelete,
}: {
  item: AdminKnowledgeItem;
  busy: boolean;
  onToggle: (id: number) => void;
  onEdit: (item: AdminKnowledgeItem, opener: HTMLButtonElement) => void;
  onDelete: (id: number) => void;
}) {
  const sortable = useSortable({ id: item.id });
  const { setNodeRef, transform, transition, isDragging } = sortable;
  return (
    <tr
      ref={setNodeRef}
      style={{ transform: CSS.Transform.toString(transform), transition }}
      className={`hover:bg-subtle/35 ${isDragging ? 'bg-subtle opacity-80' : ''}`}
    >
      <td className="px-3 py-3 w-10"><DragHandle sortable={sortable} title={item.title} disabled={busy} /></td>
      <td className="px-4 py-3 font-mono text-xs text-secondary">#{item.id}</td>
      <td className="px-4 py-3">
        <span className="rounded bg-subtle px-2 py-0.5 text-xs font-mono">{item.language || '—'}</span>
      </td>
      <td className="px-4 py-3 text-xs text-secondary">{item.category}</td>
      <td className="px-4 py-3 font-medium text-foreground">{item.title}</td>
      <td className="px-4 py-3">
        <Switch aria-label={t('plans.k015')} checked={item.show} disabled={busy} onCheckedChange={() => onToggle(item.id)} />
      </td>
      <td className="px-4 py-3 text-xs text-secondary">{formatDateTime(item.updated_at)}</td>
      <td className="px-4 py-3 text-right">
        <div className="inline-flex items-center gap-1">
          <Button aria-label={t('common.edit')} title={t('common.edit')} type="button" variant="ghost" size="icon" disabled={busy} onClick={event => onEdit(item, event.currentTarget)}>
            <Edit3 className="h-3.5 w-3.5" />
          </Button>
          <Button aria-label={t('common.delete')} title={t('common.delete')} type="button" variant="ghost" size="icon" disabled={busy} onClick={() => onDelete(item.id)}>
            <Trash2 className="h-3.5 w-3.5 text-danger" />
          </Button>
        </div>
      </td>
    </tr>
  );
}

export function ContentPage() {
  const toast = useToast();
  const [activeTab, setActiveTab] = useState('notices');
  const queryClient = useQueryClient();
  const sensors = useSensors(
    useSensor(PointerSensor, { activationConstraint: { distance: 5 } }),
    useSensor(KeyboardSensor, { coordinateGetter: sortableKeyboardCoordinates }),
  );
  const fieldId = useId();
  const { writing, runWrite } = useWriteLock();
  const editorOpener = useRef<HTMLButtonElement | null>(null);
  const noticesTab = useRef<HTMLButtonElement | null>(null);
  const knowledgeTab = useRef<HTMLButtonElement | null>(null);
  const restoreEditorFocus = (event: Event) => {
    event.preventDefault();
    const opener = editorOpener.current;
    if (opener?.isConnected && !opener.disabled) opener.focus();
    else (activeTab === 'notices' ? noticesTab : knowledgeTab).current?.focus();
  };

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

  const openNoticeEditor = (item: Schemas['AdminNoticeDto'] | null, opener: HTMLButtonElement) => {
    if (writing.current) return;
    editorOpener.current = opener;
    noticeSessionRef.current += 1;
    setEditingNotice(item);
    setNTitle(item?.title ?? '');
    setNImgUrl(item?.img_url ?? '');
    setNTags(item?.tags.join(', ') ?? '');
    setNContent(item?.content ?? '');
    setNShow(item?.show ?? true);
    setNoticeOpen(true);
  };

  const openDocEditor = async (item: AdminKnowledgeItem | null, opener: HTMLButtonElement) => {
    if (writing.current) return;
    editorOpener.current = opener;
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

    await loadDocBody(item.id, seq);
  };

  const loadDocBody = async (id: number, seq: number) => {
    try {
      const raw: unknown = unwrapEnvelope(
        await apiClient.GET('/api/v2/{secure_path}/knowledge/fetch', {
          params: { path: adminPathParams(), query: { id } },
        }),
      );
      if (seq !== docFetchSeqRef.current) return;
      if (
        !dBodyDirtyRef.current && raw && typeof raw === 'object' &&
        'id' in raw && raw.id === id && 'body' in raw && typeof raw.body === 'string'
      ) {
        setDBody(raw.body);
        setDocBodyLoaded(true);
        setDocLoadFailed(false);
      } else {
        setDocLoadFailed(true);
      }
    } catch {
      if (seq === docFetchSeqRef.current) setDocLoadFailed(true);
    } finally {
      if (seq === docFetchSeqRef.current) setDocRetryPending(false);
    }
  };

  const retryDocDetail = async () => {
    if (editingDocId === null || docRetryPending) return;
    // A retry replaces earlier edits only. Typing while it runs takes precedence.
    dBodyDirtyRef.current = false;
    setDocRetryPending(true);
    await loadDocBody(editingDocId, ++docFetchSeqRef.current);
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

  const sortNoticeMutation = useAdminSort(noticesQuery.data, {
    queryKey: ['admin', 'notices'],
    resource: 'notice',
    success: () => t('content.k040'),
    empty: t('nodeGroups.k003'),
    failure: t('nodeGroups.k003'),
  });
  const sortDocMutation = useAdminSort(docsQuery.data, {
    queryKey: ['admin', 'knowledge'],
    resource: 'knowledge',
    success: () => t('content.k040'),
    empty: t('nodeGroups.k003'),
    failure: t('nodeGroups.k003'),
  });
  const notices = sortNoticeMutation.rows;
  const docs = sortDocMutation.rows;

  const contentPending = [
    savePopupMutation.isPending,
    saveNoticeMutation.isPending,
    toggleNoticeMutation.isPending,
    dropNoticeMutation.isPending,
    saveDocMutation.isPending,
    toggleDocMutation.isPending,
    dropDocMutation.isPending,
    sortNoticeMutation.isPending,
    sortDocMutation.isPending,
  ].some(Boolean);

  const handleNoticeSubmit = (e: FormEvent) => {
    e.preventDefault();
    if (contentPending || !nTitle.trim()) return;
    void runWrite(() => saveNoticeMutation.mutateAsync(noticeSessionRef.current));
  };

  const handleDocSubmit = (e: FormEvent) => {
    e.preventDefault();
    if (contentPending || !docBodyLoaded || !dTitle.trim() || !dCategory.trim()) return;
    void runWrite(() => saveDocMutation.mutateAsync(docFetchSeqRef.current));
  };

  return (
    <div className="space-y-5">
      <div>
        <h1 className="text-xl font-semibold text-foreground">{t('content.k006')}</h1>
        <p className="text-xs text-secondary">
          {t('content.k039')}
        </p>
      </div>

      <Tabs value={activeTab} onValueChange={setActiveTab} className="space-y-5">
        <TabsList>
          <TabsTrigger ref={noticesTab} value="notices">{t('content.k007')}</TabsTrigger>
          <TabsTrigger ref={knowledgeTab} value="knowledge">{t('content.k008')}</TabsTrigger>
        </TabsList>

        {/* Announcements */}
        <TabsContent value="notices" className="space-y-4">
          <div className="flex flex-wrap items-end justify-between gap-3">
            <div className="space-y-1.5">
              <Label htmlFor={`${fieldId}-popup`}>{t('content.k041')}</Label>
              <Select
                id={`${fieldId}-popup`}
                aria-describedby={`${fieldId}-popup-help`}
                value={String(popupNoticeId)}
                disabled={contentPending || !configQuery.isSuccess}
                onChange={(e) => {
                  if (contentPending || !configQuery.isSuccess) return;
                  const id = Number(e.target.value);
                  void runWrite(() => savePopupMutation.mutateAsync(id));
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
              <p id={`${fieldId}-popup-help`} className="text-xs text-secondary">{t('content.k044')}</p>
              {configQuery.isError && <LoadError query={configQuery} compact />}
            </div>
            <Button type="button" disabled={contentPending} onClick={event => openNoticeEditor(null, event.currentTarget)}>
              <Plus className="h-4 w-4" />
              <span>{t('content.k009')}</span>
            </Button>
          </div>

          {noticesQuery.isError && <LoadError query={noticesQuery} />}
          <div className="overflow-hidden rounded-xl border border-border bg-surface">
            <DndContext sensors={sensors} collisionDetection={closestCenter} onDragEnd={event => { if (!contentPending) void runWrite(() => sortNoticeMutation.move(event)); }}>
            <table className="w-full text-left text-sm">
              <thead>
                <tr className="border-b border-border bg-subtle/45 text-xs font-medium text-secondary">
                  <th className="px-3 py-3 w-10" />
                  <th className="px-4 py-3">ID</th>
                  <th className="px-4 py-3">{t('content.k010')}</th>
                  <th className="px-4 py-3">{t('content.k011')}</th>
                  <th className="px-4 py-3">{t('plans.k015')}</th>
                  <th className="px-4 py-3">{t('nodeGroups.k008')}</th>
                  <th className="px-4 py-3 text-right">{t('common.actions')}</th>
                </tr>
              </thead>
              <tbody className="divide-y divide-border tabular-nums">
                {!noticesQuery.data && noticesQuery.isPending ? (
                  <tr>
                    <td colSpan={7} className="px-4 py-10 text-center text-secondary">
                      <span role="status">{t('common.loading')}</span>
                    </td>
                  </tr>
                ) : notices.length === 0 ? (
                  <tr>
                    <td colSpan={7} className="px-4 py-10 text-center text-secondary">
                      {t('content.k038')}
                    </td>
                  </tr>
                ) : (
                  <SortableContext items={notices.map((n) => n.id)} strategy={verticalListSortingStrategy}>
                    {notices.map((n) => (
                      <SortableNoticeRow
                        key={n.id}
                        item={n}
                        busy={contentPending}
                        onToggle={(id) => void runWrite(() => toggleNoticeMutation.mutateAsync(id))}
                        onEdit={openNoticeEditor}
                        onDelete={(id) => void runWrite(() => window.confirm(t('common.confirmDelete')) ? dropNoticeMutation.mutateAsync(id) : undefined)}
                      />
                    ))}
                  </SortableContext>
                )}
              </tbody>
            </table>
            </DndContext>
          </div>
        </TabsContent>

        {/* Knowledge Base */}
        <TabsContent value="knowledge" className="space-y-4">
          <div className="flex justify-end">
            <Button type="button" disabled={contentPending} onClick={event => void openDocEditor(null, event.currentTarget)}>
              <Plus className="h-4 w-4" />
              <span>{t('content.k012')}</span>
            </Button>
          </div>

          {docsQuery.isError && <LoadError query={docsQuery} />}
          <div className="overflow-hidden rounded-xl border border-border bg-surface">
            <DndContext sensors={sensors} collisionDetection={closestCenter} onDragEnd={event => { if (!contentPending) void runWrite(() => sortDocMutation.move(event)); }}>
            <table className="w-full text-left text-sm">
              <thead>
                <tr className="border-b border-border bg-subtle/45 text-xs font-medium text-secondary">
                  <th className="px-3 py-3 w-10" />
                  <th className="px-4 py-3">ID</th>
                  <th className="px-4 py-3">{t('content.k013')}</th>
                  <th className="px-4 py-3">{t('content.k014')}</th>
                  <th className="px-4 py-3">{t('content.k015')}</th>
                  <th className="px-4 py-3">{t('plans.k015')}</th>
                  <th className="px-4 py-3">{t('nodeGroups.k008')}</th>
                  <th className="px-4 py-3 text-right">{t('common.actions')}</th>
                </tr>
              </thead>
              <tbody className="divide-y divide-border tabular-nums">
                {!docsQuery.data && docsQuery.isPending ? (
                  <tr>
                    <td colSpan={8} className="px-4 py-10 text-center text-secondary">
                      <span role="status">{t('common.loading')}</span>
                    </td>
                  </tr>
                ) : docs.length === 0 ? (
                  <tr>
                    <td colSpan={8} className="px-4 py-10 text-center text-secondary">
                      {t('content.k037')}
                    </td>
                  </tr>
                ) : (
                  <SortableContext items={docs.map((d) => d.id)} strategy={verticalListSortingStrategy}>
                    {docs.map((doc) => (
                      <SortableDocRow
                        key={doc.id}
                        item={doc}
                        busy={contentPending}
                        onToggle={(id) => void runWrite(() => toggleDocMutation.mutateAsync(id))}
                        onEdit={(item, opener) => void openDocEditor(item, opener)}
                        onDelete={(id) => void runWrite(() => window.confirm(t('common.confirmDelete')) ? dropDocMutation.mutateAsync(id) : undefined)}
                      />
                    ))}
                  </SortableContext>
                )}
              </tbody>
            </table>
            </DndContext>
          </div>
        </TabsContent>
      </Tabs>

      {/* Notice Markdown Split Editor Drawer */}
      <Dialog open={noticeOpen} onOpenChange={open => { if (open || !writing.current) setNoticeOpen(open); }}>
        <DrawerContent className="max-w-4xl" disableOverlayDismiss onCloseAutoFocus={restoreEditorFocus}>
          <DialogHeader>
            <DialogTitle>{editingNotice ? t('content.k016') : t('content.k017')}</DialogTitle>
            <DialogDescription>{t('content.k018')}</DialogDescription>
          </DialogHeader>

          <form onSubmit={handleNoticeSubmit} className="mt-4 space-y-4 pb-6">
            {/* C16-P2-3 (`round16_dialog_input_disable`): inputs are disabled while the save is in flight, so success cannot close over newer edits. */}
            <fieldset disabled={saveNoticeMutation.isPending} className="space-y-4 min-w-0">
            <div className="grid grid-cols-1 gap-3 sm:grid-cols-3">
              <div className="space-y-1.5">
                <Label htmlFor={`${fieldId}-notice-title`}>{t('content.k010')}</Label>
                <Input id={`${fieldId}-notice-title`} required value={nTitle} onChange={(e) => setNTitle(e.target.value)} />
              </div>
              <div className="space-y-1.5">
                <Label htmlFor={`${fieldId}-notice-image`}>{t('content.k019')}</Label>
                <Input id={`${fieldId}-notice-image`} value={nImgUrl} onChange={(e) => setNImgUrl(e.target.value)} />
              </div>
              <div className="space-y-1.5">
                <Label htmlFor={`${fieldId}-notice-tags`}>{t('content.k020')}</Label>
                <Input
                  id={`${fieldId}-notice-tags`}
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
                <Label htmlFor={`${fieldId}-notice-body`}>{t('content.k022')}</Label>
                <Textarea
                  id={`${fieldId}-notice-body`}
                  rows={14}
                  className="font-mono text-xs"
                  value={nContent}
                  onChange={(e) => setNContent(e.target.value)}
                />
              </div>
              <div className="space-y-1.5">
                <Label>{t('content.k023')}</Label>
                <div className="xb-markdown h-80 overflow-y-auto rounded-lg border border-border bg-subtle/25 p-4 text-sm">
                  <Markdown>{nContent}</Markdown>
                </div>
              </div>
            </div>

            <div className="flex items-center justify-between border-t border-border pt-4">
              <label className="inline-flex items-center gap-2 text-xs font-medium cursor-pointer">
                <Switch checked={nShow} onCheckedChange={setNShow} />
                <span>{t('content.k024')}</span>
              </label>
              <div className="flex items-center gap-2">
                <Button type="button" variant="outline" disabled={saveNoticeMutation.isPending} onClick={() => { if (!writing.current) setNoticeOpen(false); }}>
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
      <Dialog open={docOpen} onOpenChange={open => { if (open || !writing.current) setDocOpen(open); }}>
        <DrawerContent className="max-w-4xl" disableOverlayDismiss onCloseAutoFocus={restoreEditorFocus}>
          <DialogHeader>
            <DialogTitle>{editingDocId ? t('content.k025') : t('content.k026')}</DialogTitle>
            <DialogDescription>{t('content.k027')}</DialogDescription>
          </DialogHeader>

          <form onSubmit={handleDocSubmit} className="mt-4 space-y-4 pb-6">
            {/* C16-P2-3 (`round16_dialog_input_disable`): inputs are disabled while the save is in flight, so success cannot close over newer edits. */}
            <fieldset disabled={saveDocMutation.isPending} className="space-y-4 min-w-0">
            <div className="grid grid-cols-1 gap-3 sm:grid-cols-3">
              <div className="space-y-1.5">
                <Label htmlFor={`${fieldId}-doc-language`}>{t('content.k028')}</Label>
                <Select id={`${fieldId}-doc-language`} value={dLang} onChange={(e) => setDLang(e.target.value)}>
                  <option value="zh-CN">{t('content.k029')}</option>
                  <option value="zh-TW">{t('content.k030')}</option>
                  <option value="en-US">English (en-US)</option>
                  <option value="ru-RU">Русский (ru-RU)</option>
                </Select>
              </div>
              <div className="space-y-1.5">
                <Label htmlFor={`${fieldId}-doc-category`}>{t('content.k031')}</Label>
                <Input id={`${fieldId}-doc-category`} required value={dCategory} onChange={(e) => setDCategory(e.target.value)} />
              </div>
              <div className="space-y-1.5">
                <Label htmlFor={`${fieldId}-doc-title`}>{t('content.k032')}</Label>
                <Input id={`${fieldId}-doc-title`} required value={dTitle} onChange={(e) => setDTitle(e.target.value)} />
              </div>
            </div>

            <div className="grid grid-cols-1 gap-4 lg:grid-cols-2">
              <div className="space-y-1.5">
                <Label htmlFor={`${fieldId}-doc-body`}>{t('content.k033')}</Label>
                <Textarea
                  id={`${fieldId}-doc-body`}
                  rows={14}
                  className="font-mono text-xs"
                  value={dBody}
                  onChange={(e) => { dBodyDirtyRef.current = true; setDBody(e.target.value); }}
                />
              </div>
              <div className="space-y-1.5">
                <Label>{t('content.k023')}</Label>
                <div className="xb-markdown h-80 overflow-y-auto rounded-lg border border-border bg-subtle/25 p-4 text-sm">
                  <Markdown>{dBody}</Markdown>
                </div>
              </div>
            </div>

            {docLoadFailed && !docBodyLoaded && (
              <div className="flex flex-wrap items-center justify-between gap-3 rounded-xl border border-warning/40 bg-warning/5 px-4 py-3 text-sm font-semibold text-foreground">
                <span>{t('content.k046')}</span>
                <Button type="button" variant="outline" disabled={docRetryPending} onClick={() => void retryDocDetail()}>
                  {t('content.k047')}
                </Button>
              </div>
            )}

            <div className="flex items-center justify-between border-t border-border pt-4">
              <label className="inline-flex items-center gap-2 text-xs font-medium cursor-pointer">
                <Switch checked={dShow} onCheckedChange={setDShow} />
                <span>{t('content.k034')}</span>
              </label>
              <div className="flex items-center gap-2">
                <Button type="button" variant="outline" disabled={saveDocMutation.isPending} onClick={() => { if (!writing.current) setDocOpen(false); }}>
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
