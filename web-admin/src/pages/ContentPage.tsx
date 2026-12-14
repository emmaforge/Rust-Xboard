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
import { type FormEvent, useEffect, useState } from 'react';
import ReactMarkdown from 'react-markdown';
import remarkGfm from 'remark-gfm';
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
import { useToast } from '@/providers/toast';
import { t } from '@/i18n';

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
      className="text-muted hover:text-foreground cursor-grab active:cursor-grabbing touch-none"
      {...attributes}
      {...listeners}
    >
      <GripVertical className="h-4 w-4" />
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
    <tr
      ref={setNodeRef}
      style={{ transform: CSS.Transform.toString(transform), transition }}
      className={`hover:bg-subtle/35 ${isDragging ? 'bg-subtle opacity-80' : ''}`}
    >
      <td className="px-3 py-3 w-10"><DragHandle {...sortable} /></td>
      <td className="px-4 py-3 font-mono text-xs text-secondary">#{item.id}</td>
      <td className="px-4 py-3 font-medium text-foreground">{item.title}</td>
      <td className="px-4 py-3 text-xs text-secondary">{item.tags.join(', ') || '—'}</td>
      <td className="px-4 py-3">
        <Switch checked={item.show} onCheckedChange={() => onToggle(item.id)} />
      </td>
      <td className="px-4 py-3 text-xs text-secondary">{formatDateTime(item.updated_at)}</td>
      <td className="px-4 py-3 text-right">
        <div className="inline-flex items-center gap-1">
          <Button type="button" variant="ghost" size="icon" onClick={() => onEdit(item)}>
            <Edit3 className="h-3.5 w-3.5" />
          </Button>
          <Button type="button" variant="ghost" size="icon" onClick={() => onDelete(item.id)}>
            <Trash2 className="h-3.5 w-3.5 text-danger" />
          </Button>
        </div>
      </td>
    </tr>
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
    <tr
      ref={setNodeRef}
      style={{ transform: CSS.Transform.toString(transform), transition }}
      className={`hover:bg-subtle/35 ${isDragging ? 'bg-subtle opacity-80' : ''}`}
    >
      <td className="px-3 py-3 w-10"><DragHandle {...sortable} /></td>
      <td className="px-4 py-3 font-mono text-xs text-secondary">#{item.id}</td>
      <td className="px-4 py-3">
        <span className="rounded bg-subtle px-2 py-0.5 text-xs font-mono">{item.language}</span>
      </td>
      <td className="px-4 py-3 text-xs text-secondary">{item.category}</td>
      <td className="px-4 py-3 font-medium text-foreground">{item.title}</td>
      <td className="px-4 py-3">
        <Switch checked={item.show} onCheckedChange={() => onToggle(item.id)} />
      </td>
      <td className="px-4 py-3 text-xs text-secondary">{formatDateTime(item.updated_at)}</td>
      <td className="px-4 py-3 text-right">
        <div className="inline-flex items-center gap-1">
          <Button type="button" variant="ghost" size="icon" onClick={() => onEdit(item)}>
            <Edit3 className="h-3.5 w-3.5" />
          </Button>
          <Button type="button" variant="ghost" size="icon" onClick={() => onDelete(item.id)}>
            <Trash2 className="h-3.5 w-3.5 text-danger" />
          </Button>
        </div>
      </td>
    </tr>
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
    mutationFn: async (id: number) =>
      unwrapEnvelope(
        await apiClient.POST('/api/v2/{secure_path}/config/save', {
          params: { path: adminPathParams() },
          body: { login_popup_notice_id: id },
        }),
      ),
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

  const openNoticeEditor = (item: Schemas['AdminNoticeDto'] | null) => {
    setEditingNotice(item);
    setNTitle(item?.title ?? '');
    setNImgUrl(item?.img_url ?? '');
    setNTags(item?.tags.join(', ') ?? '');
    setNContent(item?.content ?? '');
    setNShow(item?.show ?? true);
    setNoticeOpen(true);
  };

  const openDocEditor = async (item: AdminKnowledgeItem | null) => {
    if (!item) {
      setEditingDocId(null);
      setDLang('zh-CN');
      setDCategory(t('content.k001'));
      setDTitle('');
      setDBody('');
      setDShow(true);
      setDocOpen(true);
      return;
    }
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
      if (detail) {
        setDBody(detail.body);
      }
    } catch {
      // keep existing body if fetch fails
    }
  };

  const saveNoticeMutation = useMutation({
    mutationFn: async () =>
      unwrapEnvelope(
        await apiClient.POST('/api/v2/{secure_path}/notice/save', {
          params: { path: adminPathParams() },
          body: {
            id: editingNotice?.id ?? null,
            title: nTitle.trim(),
            content: nContent,
            img_url: nImgUrl.trim() || null,
            tags: nTags
              .split(',')
              .map((t) => t.trim())
              .filter(Boolean),
            show: nShow,
          },
        }),
      ),
    onSuccess: () => {
      setNoticeOpen(false);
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
  });

  const saveDocMutation = useMutation({
    mutationFn: async () =>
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
    onSuccess: () => {
      setDocOpen(false);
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

  const handleNoticeDragEnd = (e: DragEndEvent) => {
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
    if (!nTitle.trim()) return;
    saveNoticeMutation.mutate();
  };

  const handleDocSubmit = (e: FormEvent) => {
    e.preventDefault();
    if (!dTitle.trim() || !dCategory.trim()) return;
    saveDocMutation.mutate();
  };

  return (
    <div className="space-y-5">
      <div>
        <h1 className="text-xl font-semibold text-foreground">{t('content.k006')}</h1>
        <p className="text-xs text-secondary">
          {t('content.k039')}
        </p>
      </div>

      <Tabs defaultValue="notices" className="space-y-5">
        <TabsList>
          <TabsTrigger value="notices">{t('content.k007')}</TabsTrigger>
          <TabsTrigger value="knowledge">{t('content.k008')}</TabsTrigger>
        </TabsList>

        {/* Announcements */}
        <TabsContent value="notices" className="space-y-4">
          <div className="flex flex-wrap items-end justify-between gap-3">
            <div className="space-y-1.5">
              <Label>{t('content.k041')}</Label>
              <Select
                value={String(popupNoticeId)}
                onChange={(e) => savePopupMutation.mutate(Number(e.target.value))}
              >
                <option value="-1">{t('content.k042')}</option>
                <option value="0">{t('content.k043')}</option>
                {notices.map((n) => (
                  <option key={n.id} value={String(n.id)} disabled={!n.show}>
                    {n.show ? n.title : `${n.title} (${t('content.k045')})`}
                  </option>
                ))}
              </Select>
              <p className="text-xs text-secondary">{t('content.k044')}</p>
            </div>
            <Button type="button" onClick={() => openNoticeEditor(null)}>
              <Plus className="h-4 w-4" />
              <span>{t('content.k009')}</span>
            </Button>
          </div>

          <div className="overflow-hidden rounded-xl border border-border bg-surface">
            <DndContext sensors={sensors} collisionDetection={closestCenter} onDragEnd={handleNoticeDragEnd}>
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
                {notices.length === 0 ? (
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
                        onToggle={(id) => toggleNoticeMutation.mutate(id)}
                        onEdit={openNoticeEditor}
                        onDelete={(id) => dropNoticeMutation.mutate(id)}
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
            <Button type="button" onClick={() => void openDocEditor(null)}>
              <Plus className="h-4 w-4" />
              <span>{t('content.k012')}</span>
            </Button>
          </div>

          <div className="overflow-hidden rounded-xl border border-border bg-surface">
            <DndContext sensors={sensors} collisionDetection={closestCenter} onDragEnd={handleDocDragEnd}>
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
                {docs.length === 0 ? (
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
                        onToggle={(id) => toggleDocMutation.mutate(id)}
                        onEdit={(item) => void openDocEditor(item)}
                        onDelete={(id) => dropDocMutation.mutate(id)}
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
      <Dialog open={noticeOpen} onOpenChange={setNoticeOpen}>
        <DrawerContent className="max-w-4xl" disableOverlayDismiss>
          <DialogHeader>
            <DialogTitle>{editingNotice ? t('content.k016') : t('content.k017')}</DialogTitle>
            <DialogDescription>{t('content.k018')}</DialogDescription>
          </DialogHeader>

          <form onSubmit={handleNoticeSubmit} className="mt-4 space-y-4 pb-6">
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
                <div className="xb-markdown h-80 overflow-y-auto rounded-lg border border-border bg-subtle/25 p-4 text-sm">
                  <ReactMarkdown remarkPlugins={[remarkGfm]}>{nContent}</ReactMarkdown>
                </div>
              </div>
            </div>

            <div className="flex items-center justify-between border-t border-border pt-4">
              <label className="inline-flex items-center gap-2 text-xs font-medium cursor-pointer">
                <Switch checked={nShow} onCheckedChange={setNShow} />
                <span>{t('content.k024')}</span>
              </label>
              <div className="flex items-center gap-2">
                <Button type="button" variant="outline" onClick={() => setNoticeOpen(false)}>
                  {t('users.k091')}
                </Button>
                <Button type="submit" disabled={saveNoticeMutation.isPending}>
                  {t('content.k036')}
                </Button>
              </div>
            </div>
          </form>
        </DrawerContent>
      </Dialog>

      {/* Knowledge Markdown Split Editor Drawer */}
      <Dialog open={docOpen} onOpenChange={setDocOpen}>
        <DrawerContent className="max-w-4xl" disableOverlayDismiss>
          <DialogHeader>
            <DialogTitle>{editingDocId ? t('content.k025') : t('content.k026')}</DialogTitle>
            <DialogDescription>{t('content.k027')}</DialogDescription>
          </DialogHeader>

          <form onSubmit={handleDocSubmit} className="mt-4 space-y-4 pb-6">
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
                  onChange={(e) => setDBody(e.target.value)}
                />
              </div>
              <div className="space-y-1.5">
                <Label>{t('content.k023')}</Label>
                <div className="xb-markdown h-80 overflow-y-auto rounded-lg border border-border bg-subtle/25 p-4 text-sm">
                  <ReactMarkdown remarkPlugins={[remarkGfm]}>{dBody}</ReactMarkdown>
                </div>
              </div>
            </div>

            <div className="flex items-center justify-between border-t border-border pt-4">
              <label className="inline-flex items-center gap-2 text-xs font-medium cursor-pointer">
                <Switch checked={dShow} onCheckedChange={setDShow} />
                <span>{t('content.k034')}</span>
              </label>
              <div className="flex items-center gap-2">
                <Button type="button" variant="outline" onClick={() => setDocOpen(false)}>
                  {t('users.k091')}
                </Button>
                <Button type="submit" disabled={saveDocMutation.isPending}>
                  {t('content.k035')}
                </Button>
              </div>
            </div>
          </form>
        </DrawerContent>
      </Dialog>
    </div>
  );
}
