import {
  closestCenter,
  DndContext,
  type DragEndEvent,
  KeyboardSensor,
  PointerSensor,
  useSensor,
  useSensors,
} from '@dnd-kit/core';
import {
  arrayMove,
  SortableContext,
  sortableKeyboardCoordinates,
  useSortable,
  verticalListSortingStrategy,
} from '@dnd-kit/sortable';
import { CSS } from '@dnd-kit/utilities';
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query';
import {
  AlertTriangle,
  ArrowDown,
  ArrowUp,
  ChevronsUpDown,
  Copy,
  Edit3,
  GripVertical,
  Link2,
  MoreHorizontal,
  Plus,
  RotateCcw,
  Search,
  Trash2,
  X,
} from 'lucide-react';
import { memo, useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { StickyHScroll } from '../components/StickyHScroll';
import {
  ApiRequestError,
  adminPathParams,
  apiClient,
  type Schemas,
  unwrapEnvelope,
} from '@/api/client';
import { NodeFormDrawer } from '@/components/nodes/NodeFormDrawer';
import { useActionMutex, useMutexPendingList } from '@/lib/use-action-mutex';
import { PageHero } from '@/components/layout/PageHero';
import { Button } from '@/components/ui/button';
import { Switch } from '@/components/ui/controls';
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogHeader,
  DialogTitle,
} from '@/components/ui/dialog';
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuSeparator,
  DropdownMenuTrigger,
} from '@/components/ui/dropdown';
import { Input, Select } from '@/components/ui/input';
import { copyTextToClipboard } from '@/lib/clipboard';
import { formatBytes, formatDateTime } from '@/lib/format';
import { PROTOCOL_LABELS, PROTOCOL_ORDER, protocolColor } from '@/lib/protocols';
import { cn } from '@/lib/utils';
import { useToast } from '@/providers/toast';
import { t } from '@/i18n';

interface SortableNodeRowProps {
  node: Schemas['AdminServerDto'];
  machines: Schemas['ServerMachineDto'][];
  selected: boolean;
  dragDisabled: boolean;
  actionsDisabled: boolean;
  onToggleSelect: (id: number) => void;
  onQuickUpdate: (
    id: number,
    patch: { show?: boolean; enabled?: boolean; machine_id?: number | null },
  ) => void;
  onEdit: (node: Schemas['AdminServerDto']) => void;
  onCopy: (id: number) => void;
  onCopyAddress: (node: Schemas['AdminServerDto']) => void;
  onResetTraffic: (id: number) => void;
  onDelete: (id: number) => void;
  onOpenLoadDetails: (node: Schemas['AdminServerDto']) => void;
}

function readLoadPercent(
  obj: Record<string, unknown>,
  keys: string[],
): number | null {
  for (const key of keys) {
    const v = obj[key];
    if (typeof v === 'number' && Number.isFinite(v)) return v;
  }
  return null;
}

/** Original panel load status: CPU / memory / swap / disk percentages. */
function loadStatusText(loadStatus: unknown): string | null {
  if (!loadStatus || typeof loadStatus !== 'object') return null;
  const o = loadStatus as Record<string, unknown>;
  const cpu = readLoadPercent(o, ['cpu', 'cpu_percent', 'cpu_usage']);
  const mem = readLoadPercent(o, ['mem', 'memory', 'mem_percent', 'memory_percent']);
  const parts: string[] = [];
  if (cpu !== null) parts.push(`CPU ${Math.round(cpu)}%`);
  if (mem !== null) parts.push(`${t('nodes.k110')} ${Math.round(mem)}%`);
  return parts.length > 0 ? parts.join(' · ') : null;
}

function availabilityClass(status: number): string {
  if (status === 2) return 'bg-success/15 text-success';
  if (status === 1) return 'bg-warning/15 text-warning';
  return 'bg-subtle text-secondary';
}

function availabilityLabel(status: number): string {
  if (status === 2) return t('nodes.k039');
  if (status === 1) return t('nodes.k040');
  return t('nodes.k041');
}


/** Machine picker with lazily rendered options: one <select> per node row
 * each carrying every machine as an <option> multiplies DOM size by the
 * machine count. Until focused, only the current value is rendered. */
const MachineSelect = memo(function MachineSelect({
  node,
  machines,
  onQuickUpdate,
  disabled,
}: {
  node: Schemas['AdminServerDto'];
  machines: Schemas['ServerMachineDto'][];
  onQuickUpdate: SortableNodeRowProps['onQuickUpdate'];
  disabled: boolean;
}) {
  const [expanded, setExpanded] = useState(false);
  const bound =
    node.machine_id != null ? machines.find((m) => m.id === node.machine_id) : undefined;
  return (
    <Select
      disabled={disabled}
      value={node.machine_id != null ? String(node.machine_id) : ''}
      onFocus={() => setExpanded(true)}
      onChange={(e) => {
        const raw = e.target.value;
        onQuickUpdate(node.id, {
          machine_id: raw === '' ? null : Number.parseInt(raw, 10),
        });
      }}
      className="h-11 w-44 text-sm font-medium"
    >
      <option value="">{t('nodes.k034')}</option>
      {expanded ? (
        machines.map((m) => (
          <option key={m.id} value={String(m.id)}>
            {m.name}
          </option>
        ))
      ) : bound ? (
        <option value={String(bound.id)}>{bound.name}</option>
      ) : null}
    </Select>
  );
});

const SortableNodeRow = memo(function SortableNodeRow({
  node,
  machines,
  selected,
  dragDisabled,
  actionsDisabled,
  onToggleSelect,
  onQuickUpdate,
  onEdit,
  onCopy,
  onCopyAddress,
  onResetTraffic,
  onDelete,
  onOpenLoadDetails,
}: SortableNodeRowProps) {
  const { attributes, listeners, setNodeRef, transform, transition, isDragging } = useSortable({
    id: node.id,
    disabled: dragDisabled,
  });

  const style = {
    transform: CSS.Transform.toString(transform),
    transition,
    WebkitTouchCallout: 'none' as const,
  };

  const boundMachine = node.machine_id != null ? machines.find((m) => m.id === node.machine_id) : undefined;
  const machineOnline =
    boundMachine?.is_active &&
    boundMachine.last_seen_at != null &&
    Date.now() / 1000 -
      (typeof boundMachine.last_seen_at === 'number'
        ? boundMachine.last_seen_at
        : Date.parse(boundMachine.last_seen_at) / 1000) <
      300;
  const loadText = loadStatusText(node.load_status);

  return (
    <tr
      ref={setNodeRef}
      style={style}
      className={cn(
        'group hover:bg-subtle/35 select-none',
        selected && 'bg-brand-soft/45',
        isDragging && 'bg-subtle opacity-80',
      )}
    >
      <td className="px-3 py-3.5 w-24">
        <div className="flex items-center gap-3">
          <button
            type="button"
            disabled={dragDisabled}
            className={cn(
              'flex h-11 w-11 shrink-0 items-center justify-center rounded-md text-muted hover:text-foreground cursor-grab active:cursor-grabbing select-none touch-none',
              dragDisabled && 'opacity-30 cursor-not-allowed',
            )}
            style={{ touchAction: 'none', WebkitTouchCallout: 'none' }}
            onContextMenu={(e) => e.preventDefault()}
            aria-label={t('nodes.k001')}
            {...attributes}
            {...listeners}
          >
            <GripVertical className="h-5 w-5" />
          </button>
          <input
            type="checkbox"
            checked={selected}
            onChange={() => onToggleSelect(node.id)}
            className="h-5 w-5 shrink-0 rounded border-border accent-brand cursor-pointer"
          />
        </div>
      </td>

      <td className="px-3 py-3.5 font-mono text-sm font-semibold text-secondary whitespace-nowrap">#{node.id}</td>

      <td className="px-3 py-3.5">
        <Switch
          disabled={actionsDisabled}
          checked={node.show}
          onCheckedChange={(checked) => onQuickUpdate(node.id, { show: checked })}
          style={{ backgroundColor: node.show ? protocolColor(node.type) : undefined }}
        />
      </td>

      <td className="px-3 py-3.5">
        <div className="flex items-center gap-2">
          <span
            className={cn(
              'h-3 w-3 rounded-full shrink-0 ring-4 ring-subtle',
              node.available_status === 2 &&
                'bg-success/80',
              node.available_status === 1 &&
                'bg-warning/80',
              node.available_status !== 1 &&
                node.available_status !== 2 &&
                'bg-danger/80',
            )}
            title={
              node.available_status === 2
                ? t('nodes.k039')
                : node.available_status === 1
                  ? t('nodes.k040')
                  : t('nodes.k041')
            }
          />
          <span className="text-[15px] font-semibold text-foreground whitespace-nowrap">{node.name}</span>
          {node.parent_id != null && (
            <span className="rounded-full bg-subtle px-2.5 py-1 text-xs font-semibold text-secondary whitespace-nowrap">
              {t('nodes.k036')}
            </span>
          )}
        </div>
      </td>

      <td className="px-3 py-3.5 font-mono text-sm font-semibold text-foreground whitespace-nowrap">
        {node.host}:{node.port}
      </td>

      <td className="px-3 py-3.5 font-display text-xl font-[750] text-foreground tabular-nums">
        {node.online_user_count ?? '—'}
      </td>

      <td className="px-3 py-3.5 text-[15px] font-semibold text-foreground tabular-nums">{node.rate}x</td>

      <td className="px-3 py-3.5 text-sm font-medium text-secondary whitespace-nowrap">
        <div className="tabular-nums">
          {t('nodes.k064')}: {formatBytes(node.u + node.d)}
        </div>
        {node.transfer_enable != null && node.transfer_enable > 0 ? (
          <div className="mt-0.5 tabular-nums">
            {t('nodes.k065')}: {formatBytes(node.transfer_enable)} ·{' '}
            {Math.min(100, Math.round(((node.u + node.d) / node.transfer_enable) * 100))}%
          </div>
        ) : (
          <div className="mt-0.5 text-[13px]">{t('nodes.k066')}</div>
        )}
      </td>

      <td className="px-3 py-3.5">
        {node.groups.length > 0 ? (
          <div className="flex max-w-44 flex-wrap gap-1">
            {node.groups.map((g) => (
              <span
                key={g.id}
                className="rounded-full bg-subtle px-2.5 py-1 text-xs font-semibold text-secondary whitespace-nowrap"
              >
                {g.name}
              </span>
            ))}
          </div>
        ) : (
          <span className="text-sm font-medium text-muted">--</span>
        )}
      </td>

      <td className="px-3 py-3.5 text-sm font-medium text-secondary whitespace-nowrap">
        {loadText ? (
          <button
            type="button"
            onClick={() => onOpenLoadDetails(node)}
            className="inline-flex min-h-11 cursor-pointer items-center text-left font-semibold text-secondary underline decoration-dotted underline-offset-4 hover:text-foreground"
          >
            {loadText}
          </button>
        ) : (
          t('nodes.k042')
        )}
      </td>

      <td className="px-3 py-3.5">
        {node.code ? (
          <span className="font-mono text-sm font-semibold text-foreground">{node.code}</span>
        ) : (
          <span className="text-sm font-medium text-muted">—</span>
        )}
      </td>

      <td className="px-3 py-3.5">
        <span
          className="inline-flex min-h-8 items-center rounded-full border-2 px-3 py-1 text-xs font-bold tracking-wide whitespace-nowrap"
          style={{ borderColor: protocolColor(node.type) }}
        >
          {node.type.toUpperCase()}
        </span>
      </td>

      <td className="px-3 py-3.5 text-sm font-medium text-secondary whitespace-nowrap tabular-nums">
        {formatDateTime(node.created_at)}
      </td>


      <td className="px-3 py-3.5">
        <Button
          type="button"
          variant="ghost"
          size="icon"
          className="h-11 w-11"
          onClick={() => onCopyAddress(node)}
          title={t('nodes.k037')}
        >
          <Link2 className="h-5 w-5" />
        </Button>
      </td>

      <td className="px-3 py-3.5 font-mono text-sm font-semibold text-foreground tabular-nums whitespace-nowrap">
        {node.server_port}
      </td>

      <td className="px-3 py-3.5">
        <MachineSelect node={node} machines={machines} onQuickUpdate={onQuickUpdate} disabled={actionsDisabled} />
        {boundMachine ? (
          <div className="mt-1.5 space-y-1.5">
            <div className="flex items-center gap-1.5">
              <span
                className={cn(
                  'h-2.5 w-2.5 rounded-full shrink-0',
                  !boundMachine.is_active
                    ? 'bg-muted'
                    : machineOnline
                      ? 'bg-success'
                      : 'bg-danger',
                )}
              />
              <span className="text-[13px] font-semibold text-secondary whitespace-nowrap">
                {!boundMachine.is_active
                  ? t('nodes.k079')
                  : machineOnline
                    ? t('nodes.k077')
                    : t('nodes.k078')}
              </span>
            </div>
            <label className="flex min-h-11 cursor-pointer items-center gap-2 text-sm font-semibold text-foreground whitespace-nowrap">
              <Switch
                disabled={actionsDisabled}
                checked={node.enabled}
                onCheckedChange={(checked) => onQuickUpdate(node.id, { enabled: checked })}
              />
              <span>{t('nodes.k076')}</span>
            </label>
          </div>
        ) : null}
        {!boundMachine && !node.enabled ? (
          <div className="mt-1 text-[13px] font-medium text-muted whitespace-nowrap">
            {t('nodes.k080')}
          </div>
        ) : null}
      </td>

      <td className="px-3 py-3.5">
        <span
          className={cn(
            'inline-flex min-h-8 items-center rounded-full px-3 py-1 text-[13px] font-bold whitespace-nowrap',
            availabilityClass(node.available_status),
          )}
        >
          {availabilityLabel(node.available_status)}
        </span>
      </td>

      <td className="w-[68px] min-w-[68px] border-l border-border bg-surface px-3 py-3.5 sm:sticky sm:right-0 sm:z-20">
        <DropdownMenu>
          <DropdownMenuTrigger asChild>
            <Button type="button" variant="ghost" size="icon" className="h-11 w-11">
              <MoreHorizontal className="h-5 w-5" />
            </Button>
          </DropdownMenuTrigger>
          <DropdownMenuContent align="end">
            <DropdownMenuItem disabled={actionsDisabled} onClick={() => onEdit(node)}>
              <Edit3 className="h-4 w-4" />
              {t('nodes.k004')}
            </DropdownMenuItem>
            <DropdownMenuItem disabled={actionsDisabled} onClick={() => onCopy(node.id)}>
              <Copy className="h-4 w-4" />
              {t('nodes.k005')}
            </DropdownMenuItem>
            <DropdownMenuSeparator />
            <DropdownMenuItem disabled={actionsDisabled} onClick={() => onResetTraffic(node.id)}>
              <RotateCcw className="h-4 w-4" />
              {t('nodes.k006')}
            </DropdownMenuItem>
            <DropdownMenuItem destructive disabled={actionsDisabled} onClick={() => onDelete(node.id)}>
              <Trash2 className="h-4 w-4" />
              {t('nodes.k007')}
            </DropdownMenuItem>
          </DropdownMenuContent>
        </DropdownMenu>
      </td>
    </tr>
  );
});

function readMetricString(obj: Record<string, unknown>, keys: string[]): string | null {
  for (const key of keys) {
    const v = obj[key];
    if (typeof v === 'string' && v !== '') return v;
    if (typeof v === 'number' && Number.isFinite(v)) return String(v);
  }
  return null;
}

function readMemDisk(obj: Record<string, unknown>, keys: string[]): string | null {
  for (const key of keys) {
    const v = obj[key];
    if (typeof v === 'number' && Number.isFinite(v)) return `${Math.round(v)}%`;
    if (v && typeof v === 'object') {
      const o = v as Record<string, unknown>;
      const total = o.total ?? o.total_bytes;
      const used = o.used ?? o.used_bytes;
      if (typeof total === 'number' && typeof used === 'number' && total > 0) {
        return `${formatBytes(used)} / ${formatBytes(total)} · ${Math.round((used / total) * 100)}%`;
      }
      const pct = readLoadPercent(o, ['percent', 'usage', 'rate']);
      if (pct !== null) return `${Math.round(pct)}%`;
    }
  }
  return null;
}

/** Clickable sortable column header (server-side sort). Click cycles:
 * default direction → reverse → cleared (back to manual drag-sort order). */
function SortableTh({
  id,
  label,
  sort,
  onSort,
}: {
  id: string;
  label: string;
  sort: { id: string; desc: boolean } | null;
  onSort: (id: string) => void;
}) {
  const active = sort?.id === id;
  return (
    <th className="px-3 py-2.5">
      <button
        type="button"
        onClick={() => onSort(id)}
        className={cn(
          'inline-flex min-h-11 cursor-pointer items-center gap-1.5 text-[13px] font-semibold transition-colors hover:text-foreground',
          active ? 'text-foreground' : 'text-secondary',
        )}
      >
        {label}
        {active ? (
          sort.desc ? (
            <ArrowDown className="h-4 w-4" />
          ) : (
            <ArrowUp className="h-4 w-4" />
          )
        ) : (
          <ChevronsUpDown className="h-4 w-4 opacity-50" />
        )}
      </button>
    </th>
  );
}

function LoadDetailsDialog({
  node,
  onClose,
}: {
  node: Schemas['AdminServerDto'] | null;
  onClose: () => void;
}) {
  if (!node) return null;
  const load = (node.load_status ?? {}) as Record<string, unknown>;
  const metrics = (node.metrics ?? {}) as Record<string, unknown>;
  const cpu = readLoadPercent(load, ['cpu', 'cpu_percent', 'cpu_usage']);
  const mem = readMemDisk(load, ['mem', 'memory']);
  const swap = readMemDisk(load, ['swap']);
  const disk = readMemDisk(load, ['disk']);
  const net = load.net as Record<string, unknown> | undefined;
  const netIn = net ? readMetricString(net, ['in_speed', 'in', 'download']) : null;
  const netOut = net ? readMetricString(net, ['out_speed', 'out', 'upload']) : null;
  const metricDefs: [string, string[]][] = [
    [t('nodes.k082'), ['uptime']],
    [t('nodes.k083'), ['connections', 'conns', 'conn']],
    [t('nodes.k084'), ['speed', 'rate', 'net_speed']],
    [t('nodes.k085'), ['api', 'api_status']],
    [t('nodes.k086'), ['kernel', 'kernel_status']],
    [t('nodes.k087'), ['gc', 'gc_pause']],
    [t('nodes.k088'), ['limit', 'limited_users']],
    [t('nodes.k089'), ['ws', 'websocket']],
    [t('nodes.k090'), ['goroutines']],
    [t('nodes.k091'), ['load', 'system_load']],
    [t('nodes.k092'), ['users', 'online_users']],
  ];
  const metricRows = metricDefs
    .map(([label, keys]) => ({ label, value: readMetricString(metrics, keys) }))
    .filter((r) => r.value !== null);
  const updatedAt =
    typeof load.updated_at === 'string' || typeof load.updated_at === 'number'
      ? load.updated_at
      : node.last_check_at;

  return (
    <Dialog open onOpenChange={(open) => !open && onClose()}>
      <DialogContent className="max-w-md">
        <DialogHeader>
          <DialogTitle>
            {t('nodes.k081')} · {node.name}
          </DialogTitle>
          <DialogDescription>
            {t('nodes.k020')}: {node.host}:{node.port}
          </DialogDescription>
        </DialogHeader>
        <div className="space-y-0 text-[15px]">
          <div className="flex items-baseline justify-between gap-6 border-b border-border py-3.5">
            <span className="font-medium text-secondary">{t('nodes.k097')}</span>
            <span className="font-display text-lg font-[750] tabular-nums">{cpu !== null ? `${Math.round(cpu)}%` : '—'}</span>
          </div>
          <div className="flex items-baseline justify-between gap-6 border-b border-border py-3.5">
            <span className="font-medium text-secondary">{t('nodes.k096')}</span>
            <span className="font-display text-lg font-[750] tabular-nums">{mem ?? '—'}</span>
          </div>
          <div className="flex items-baseline justify-between gap-6 border-b border-border py-3.5">
            <span className="font-medium text-secondary">{t('nodes.k094')}</span>
            <span className="font-display text-lg font-[750] tabular-nums">{swap ?? '—'}</span>
          </div>
          <div className="flex items-baseline justify-between gap-6 border-b border-border py-3.5">
            <span className="font-medium text-secondary">{t('nodes.k095')}</span>
            <span className="font-display text-lg font-[750] tabular-nums">{disk ?? '—'}</span>
          </div>
          {(netIn !== null || netOut !== null) && (
            <div className="flex items-baseline justify-between gap-6 border-b border-border py-3.5">
              <span className="font-medium text-secondary">{t('nodes.k084')}</span>
              <span className="font-display text-lg font-[750] tabular-nums">
                ↓ {netIn ?? '—'} · ↑ {netOut ?? '—'}
              </span>
            </div>
          )}
          {metricRows.length > 0 && (
            <>
              <div className="pt-5 pb-1 text-sm font-bold tracking-wide text-foreground">
                {t('nodes.k098')}
              </div>
              {metricRows.map((r) => (
                <div key={r.label} className="flex items-baseline justify-between gap-6 border-b border-border py-3.5">
                  <span className="font-medium text-secondary">{r.label}</span>
                  <span className="font-display text-lg font-[750] tabular-nums">{r.value}</span>
                </div>
              ))}
            </>
          )}
          <div className="flex items-baseline justify-between gap-6 py-3.5">
            <span className="font-medium text-secondary">{t('nodes.k093')}</span>
            <span className="font-semibold tabular-nums">
              {updatedAt ? formatDateTime(updatedAt) : t('nodes.k042')}
            </span>
          </div>
        </div>
      </DialogContent>
    </Dialog>
  );
}

export function NodesPage() {
  const toast = useToast();
  const queryClient = useQueryClient();

  const [protocolFilter, setProtocolFilter] = useState<string>('ALL');
  const [machineFilter, setMachineFilter] = useState<string>('ALL');
  const [groupFilter, setGroupFilter] = useState<string>('ALL');
  const [keyword, setKeyword] = useState('');
  const [healthFilter, setHealthFilter] = useState<'ALL'|'ABNORMAL'|'HEALTHY'|'UNBOUND'>('ALL');
  // Server-side column sort (null = manual drag-sort order). The original
  // panel only sorts `id` and `online` client-side; the fork sorts
  // server-side for the columns below, per the node-list sorting request.
  const [sort, setSort] = useState<{ id: string; desc: boolean } | null>(null);
  const cycleSort = (id: string) => {
    setSort((prev) => {
      if (prev?.id !== id) {
        // First click: newest/highest first, except name (A→Z).
        return { id, desc: id !== 'name' };
      }
      if (prev.desc) return { id, desc: false };
      return null;
    });
  };
  const [orderedNodes, setOrderedNodes] = useState<Schemas['AdminServerDto'][]>([]);
  const [selectedIds, setSelectedIds] = useState<number[]>([]);
  const [drawerOpen, setDrawerOpen] = useState(false);
  const [editingNode, setEditingNode] = useState<Schemas['AdminServerDto'] | null>(null);
  const [loadDetailsNode, setLoadDetailsNode] = useState<Schemas['AdminServerDto'] | null>(null);
  const [confirmDeleteId, setConfirmDeleteId] = useState<number | null>(null);
  const [confirmResetId, setConfirmResetId] = useState<number | null>(null);
  const [confirmBatch, setConfirmBatch] = useState<'delete' | 'reset' | null>(null);

  const sensors = useSensors(
    useSensor(PointerSensor, { activationConstraint: { distance: 5 } }),
    useSensor(KeyboardSensor, { coordinateGetter: sortableKeyboardCoordinates }),
  );

  const nodesQuery = useQuery({
    queryKey: ['admin', 'nodes', sort?.id ?? '', sort?.desc ?? false],
    queryFn: async () =>
      unwrapEnvelope(
        await apiClient.GET('/api/v2/{secure_path}/server/manage/getNodes', {
          params: {
            path: adminPathParams(),
            query: sort
              ? { sort_by: sort.id, sort_dir: sort.desc ? 'desc' : 'asc' }
              : {},
          },
        }),
      ),
  });

  const groupsQuery = useQuery({
    queryKey: ['admin', 'server-groups'],
    queryFn: async () =>
      unwrapEnvelope(
        await apiClient.GET('/api/v2/{secure_path}/server/group/fetch', {
          params: { path: adminPathParams() },
        }),
      ),
  });

  const routesQuery = useQuery({
    queryKey: ['admin', 'server-routes'],
    queryFn: async () =>
      unwrapEnvelope(
        await apiClient.GET('/api/v2/{secure_path}/server/route/fetch', {
          params: { path: adminPathParams() },
        }),
      ),
  });

  const machinesQuery = useQuery({
    queryKey: ['admin', 'server-machines'],
    queryFn: async () =>
      unwrapEnvelope(
        await apiClient.GET('/api/v2/{secure_path}/server/machine/fetch', {
          params: { path: adminPathParams() },
        }),
      ),
  });

  // Audit #16: warn when nodes exist without a bound machine while the
  // machine-token requirement is off. The F-05 global default stays false
  // (flipping it would drop live unbound nodes) — the risk is surfaced
  // here instead, with the count of affected nodes.
  const serverConfigQuery = useQuery({
    queryKey: ['admin', 'config', 'server'],
    queryFn: async () =>
      unwrapEnvelope(
        await apiClient.GET('/api/v2/{secure_path}/config/fetch', {
          params: { path: adminPathParams(), query: { key: 'server' } },
        }),
      ),
  });
  const requireMachineToken =
    (serverConfigQuery.data as { server?: { node_auth_require_machine_token?: unknown } } | null | undefined)
      ?.server?.node_auth_require_machine_token === true;
  const unboundNodeCount = (nodesQuery.data ?? []).filter((n) => n.machine_id == null).length;
  const showUnboundWarning = !requireMachineToken && unboundNodeCount > 0;

  useEffect(() => {
    if (nodesQuery.data) {
      setOrderedNodes(nodesQuery.data);
    }
  }, [nodesQuery.data]);

  const invalidateNodes = () => {
    void queryClient.invalidateQueries({ queryKey: ['admin', 'nodes'] });
  };

  const sortMutation = useMutation({
    mutationFn: async (ids: number[]) =>
      unwrapEnvelope(
        await apiClient.POST('/api/v2/{secure_path}/server/manage/sort', {
          params: { path: adminPathParams() },
          body: { ids },
        }),
      ),
    onSuccess: (affected) => {
      invalidateNodes();
      if (affected === 0) {
        toast.error(t('nodes.k109'));
        return;
      }
      toast.success(t('nodes.k008', { count: affected }));
    },
    onError: (err) => {
      invalidateNodes();
      toast.error(err instanceof ApiRequestError ? err.message : t('nodes.k009'));
    },
  });

  const quickUpdateMutation = useMutation({
    mutationFn: async ({
      id,
      patch,
    }: {
      id: number;
      patch: { show?: boolean; enabled?: boolean; machine_id?: number | null };
    }) =>
      unwrapEnvelope(
        await apiClient.POST('/api/v2/{secure_path}/server/manage/update', {
          params: { path: adminPathParams() },
          body: { id, ...patch },
        }),
      ),
    onSuccess: invalidateNodes,
    onError: (err) => {
      toast.error(err instanceof ApiRequestError ? err.message : t('nodes.k010'));
    },
  });

  const batchUpdateMutation = useMutation({
    mutationFn: async ({
      ids,
      action,
    }: {
      ids: number[];
      action: 'show' | 'hide' | 'enable' | 'disable';
    }) => {
      const body: { ids: number[]; show?: boolean; enabled?: boolean } = { ids };
      if (action === 'show') body.show = true;
      if (action === 'hide') body.show = false;
      if (action === 'enable') body.enabled = true;
      if (action === 'disable') body.enabled = false;
      return unwrapEnvelope(
        await apiClient.POST('/api/v2/{secure_path}/server/manage/batchUpdate', {
          params: { path: adminPathParams() },
          body,
        }),
      );
    },
    onSuccess: (affected, vars) => {
      setSelectedIds((prev) => prev.filter((id) => !vars.ids.includes(id)));
      invalidateNodes();
      // The endpoint answers `data: number` — the count of rows actually
      // updated. 0 means the whole selection vanished concurrently (the
      // old `ok === false` guard could never fire: the store always
      // returned `true`). Never toast "batch done" on a 0.
      if (affected === 0) {
        toast.error(t('nodes.k052'));
        return;
      }
      const key =
        vars.action === 'show'
          ? 'nodes.k048'
          : vars.action === 'hide'
            ? 'nodes.k049'
            : vars.action === 'enable'
              ? 'nodes.k050'
              : 'nodes.k051';
      toast.success(t(key, { count: affected }));
    },
    onError: (err) => {
      toast.error(err instanceof ApiRequestError ? err.message : t('nodes.k052'));
    },
  });

  const copyMutation = useMutation({
    mutationFn: async (id: number) =>
      unwrapEnvelope(
        await apiClient.POST('/api/v2/{secure_path}/server/manage/copy', {
          params: { path: adminPathParams() },
          body: { id },
        }),
      ),
    onSuccess: () => {
      invalidateNodes();
      toast.success(t('nodes.k011'));
    },
  });

  const resetTrafficMutation = useMutation({
    mutationFn: async (id: number) =>
      unwrapEnvelope(
        await apiClient.POST('/api/v2/{secure_path}/server/manage/resetTraffic', {
          params: { path: adminPathParams() },
          body: { id },
        }),
      ),
    onSuccess: () => {
      invalidateNodes();
      toast.success(t('nodes.k012'));
    },
  });

  const deleteMutation = useMutation({
    mutationFn: async (id: number) =>
      unwrapEnvelope(
        await apiClient.POST('/api/v2/{secure_path}/server/manage/drop', {
          params: { path: adminPathParams() },
          body: { id },
        }),
      ),
    onSuccess: () => {
      invalidateNodes();
      toast.success(t('nodes.k013'));
    },
  });

  const batchDeleteMutation = useMutation({
    mutationFn: async (ids: number[]) =>
      unwrapEnvelope(
        await apiClient.POST('/api/v2/{secure_path}/server/manage/batchDelete', {
          params: { path: adminPathParams() },
          body: { ids },
        }),
      ),
    onSuccess: (affected, ids) => {
      setSelectedIds((prev) => prev.filter((id) => !ids.includes(id)));
      invalidateNodes();
      if (affected === 0) {
        toast.error(t('nodes.k107'));
        return;
      }
      toast.success(t('nodes.k014', { count: affected }));
    },
  });

  const batchResetMutation = useMutation({
    mutationFn: async (ids: number[]) =>
      unwrapEnvelope(
        await apiClient.POST('/api/v2/{secure_path}/server/manage/batchResetTraffic', {
          params: { path: adminPathParams() },
          body: { ids },
        }),
      ),
    onSuccess: (affected, ids) => {
      setSelectedIds((prev) => prev.filter((id) => !ids.includes(id)));
      invalidateNodes();
      if (affected === 0) {
        toast.error(t('nodes.k108'));
        return;
      }
      toast.success(t('nodes.k015', { count: affected }));
    },
  });

  // Round-14 C14-P2-2: generic mutex -- batch + row actions
  // registered here, drawer save registers itself; edit/new
  // entries check the same set.
  const nodeMutex = useActionMutex();
  const nodeActionPending = useMutexPendingList(nodeMutex, 'nodes', [
    batchUpdateMutation.isPending,
    batchDeleteMutation.isPending,
    batchResetMutation.isPending,
    quickUpdateMutation.isPending,
    copyMutation.isPending,
    deleteMutation.isPending,
    resetTrafficMutation.isPending,
    sortMutation.isPending,
  ]);
  const batchPending = nodeActionPending;
  const nodeActionPendingRef = nodeMutex.pendingRef;

  const isFiltered =
    protocolFilter !== 'ALL' ||
    machineFilter !== 'ALL' ||
    groupFilter !== 'ALL' ||
    keyword.trim().length > 0 ||
    healthFilter !== 'ALL';

  const visibleNodes = useMemo(() => {
    const kw = keyword.trim().toLowerCase();
    const filtered = orderedNodes.filter((n) => {
      if (healthFilter === 'ABNORMAL' && n.available_status === 2) return false;
      if (healthFilter === 'HEALTHY' && n.available_status !== 2) return false;
      if (healthFilter === 'UNBOUND' && n.machine_id != null) return false;
      if (protocolFilter !== 'ALL' && n.type !== protocolFilter) return false;
      if (machineFilter === 'NONE' && n.machine_id != null) return false;
      if (machineFilter !== 'ALL' && machineFilter !== 'NONE') {
        if (n.machine_id !== Number.parseInt(machineFilter, 10)) return false;
      }
      if (
        groupFilter !== 'ALL' &&
        !n.groups.some((g) => g.id === Number.parseInt(groupFilter, 10))
      )
        return false;
      if (!kw) return true;
      return (
        n.name.toLowerCase().includes(kw) ||
        n.host.toLowerCase().includes(kw) ||
        n.tags.some((t) => t.toLowerCase().includes(kw))
      );
    });
    // Exception-first: abnormal view puts down nodes before degraded.
    return healthFilter === 'ABNORMAL'
      ? [...filtered].sort((a, b) => a.available_status - b.available_status)
      : filtered;
  }, [groupFilter, healthFilter, keyword, machineFilter, orderedNodes, protocolFilter]);

  const copyConnectionAddress = async (node: Schemas['AdminServerDto']) => {
    const text = `${node.host}:${node.port}`;
    try {
      if (!(await copyTextToClipboard(text))) throw new Error('copy failed');
      toast.success(t('nodes.k038'));
    } catch {
      toast.error(t('settings.k102'));
    }
  };

  const handleDragEnd = (event: DragEndEvent) => {
    if (nodeActionPendingRef.current) return;
    const { active, over } = event;
    if (!over || active.id === over.id) return;
    const oldIndex = orderedNodes.findIndex((item) => item.id === active.id);
    const newIndex = orderedNodes.findIndex((item) => item.id === over.id);
    if (oldIndex < 0 || newIndex < 0) return;

    const next = arrayMove(orderedNodes, oldIndex, newIndex);
    setOrderedNodes(next);
    sortMutation.mutate(next.map((item) => item.id));
  };

  const toggleSelect = useCallback((id: number) => {
    setSelectedIds((prev) =>
      prev.includes(id) ? prev.filter((i) => i !== id) : [...prev, id],
    );
  }, []);

  // Stable row callbacks so memoized rows skip re-render when unrelated
  // page state changes (selection, chunk growth, drawer open...).
  const rowQuickUpdate = useCallback(
    (id: number, patch: { show?: boolean; enabled?: boolean; machine_id?: number | null }) => {
      if (!nodeActionPendingRef.current) quickUpdateMutation.mutate({ id, patch });
    },
    // eslint-disable-next-line react-hooks/exhaustive-deps
    [quickUpdateMutation.mutate],
  );
  const rowEdit = useCallback((n: Schemas['AdminServerDto']) => {
    if (nodeActionPendingRef.current) return;
    setEditingNode(n);
    setDrawerOpen(true);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);
  const rowCopy = useCallback(
    (id: number) => { if (!nodeActionPendingRef.current) copyMutation.mutate(id); },
    // eslint-disable-next-line react-hooks/exhaustive-deps
    [copyMutation.mutate],
  );
  const rowCopyAddress = useCallback(
    (n: Schemas['AdminServerDto']) => void copyConnectionAddress(n),
    // eslint-disable-next-line react-hooks/exhaustive-deps
    [toast],
  );
  const rowResetTraffic = useCallback((id: number) => {
    if (!nodeActionPendingRef.current) setConfirmResetId(id);
  }, []);
  const rowDelete = useCallback((id: number) => {
    if (!nodeActionPendingRef.current) setConfirmDeleteId(id);
  }, []);
  const rowLoadDetails = useCallback(
    (n: Schemas['AdminServerDto']) => setLoadDetailsNode(n),
    [],
  );
  const machines = useMemo(() => machinesQuery.data ?? [], [machinesQuery.data]);

  // Chunked rendering: 94 rows x 18 heavy cells (switches, selects, menus,
  // dnd-kit sortable) is ~10k DOM nodes; rasterizing that layer makes
  // fast horizontal flings jank on mobile. Render 30 rows, append as the
  // sentinel approaches. Drag-sort still operates on the full ordered
  // list; both drag endpoints are rendered rows by construction.
  const CHUNK = 30;
  const [renderedCount, setRenderedCount] = useState(CHUNK);
  useEffect(() => {
    setRenderedCount(CHUNK);
  }, [protocolFilter, machineFilter, groupFilter, keyword, sort, healthFilter]);
  const renderedNodes = useMemo(
    () => visibleNodes.slice(0, renderedCount),
    [visibleNodes, renderedCount],
  );
  const sentinelRef = useRef<HTMLDivElement>(null);
  useEffect(() => {
    const el = sentinelRef.current;
    if (!el || renderedCount >= visibleNodes.length) return;
    const observer = new IntersectionObserver(
      (entries) => {
        if (entries.some((e) => e.isIntersecting)) {
          setRenderedCount((c) => c + CHUNK);
        }
      },
      { rootMargin: '800px' },
    );
    observer.observe(el);
    return () => observer.disconnect();
  }, [renderedCount, visibleNodes.length]);

  // Derived display values for the status board (loaded data only).
  const healthyCount = orderedNodes.filter((n) => n.available_status === 2).length;
  const degradedCount = orderedNodes.filter((n) => n.available_status === 1).length;
  const downCount = orderedNodes.length - healthyCount - degradedCount;
  const onlineUserTotal = orderedNodes.reduce(
    (sum, n) => sum + (n.online_user_count ?? 0),
    0,
  );
  const protocolTally = PROTOCOL_ORDER.map((proto) => ({
    proto,
    count: orderedNodes.filter((n) => n.type === proto).length,
  })).filter((entry) => entry.count > 0);
  const boardCells = [
    { key: 'healthy', label: t('nodes.k039'), value: healthyCount, dot: 'bg-success-bright' },
    { key: 'degraded', label: t('nodes.k040'), value: degradedCount, dot: 'bg-warning-bright' },
    { key: 'down', label: t('nodes.k041'), value: downCount, dot: 'bg-danger-bright' },
  ];

  return (
    <div className="space-y-6">
      <PageHero
        title={t('nodes.k016')}
        description={t('nodes.k029')}
        statValue={visibleNodes.length}
        statLabel={t('nodes.k016')}
        actions={
        <Button
          type="button"
          disabled={nodeActionPending}
          onClick={() => {
            if (nodeActionPending) return;
            setEditingNode(null);
            setDrawerOpen(true);
          }}
        >
          <Plus className="h-4 w-4" />
          <span>{t('nodes.k017')}</span>
        </Button>
        }
      />

      {/* Status board: fleet health at a glance, from loaded nodes */}
      <section className="xb-soft-panel overflow-hidden rounded-[1.25rem]">
        <div className="grid gap-6 p-5 sm:p-8 lg:grid-cols-[minmax(0,1fr)_auto] lg:items-end">
          <div className="min-w-0">
            <div className="mb-5 h-1 w-12 rounded-full bg-brand" aria-hidden="true" />
            <p className="text-sm font-semibold opacity-70">{t('common.status')}</p>
            <div className="mt-2 flex flex-wrap items-baseline gap-x-4 gap-y-1">
              <span className="font-display text-[3rem] leading-none sm:text-[3.5rem] font-[750] tracking-[-0.03em] tabular-nums">
                {healthyCount}
                <span className="opacity-45"> / {orderedNodes.length}</span>
              </span>
              <span className="text-base font-semibold opacity-80">{t('nodes.k039')}</span>
            </div>
            <div
              className="mt-6 flex h-2.5 overflow-hidden rounded-full bg-white/12"
              aria-hidden="true"
            >
              {orderedNodes.length > 0 && (
                <>
                  <span
                    className="h-full bg-success-bright"
                    style={{ width: `${(healthyCount / orderedNodes.length) * 100}%` }}
                  />
                  <span
                    className="h-full bg-warning-bright"
                    style={{ width: `${(degradedCount / orderedNodes.length) * 100}%` }}
                  />
                  <span
                    className="h-full bg-danger-bright"
                    style={{ width: `${(downCount / orderedNodes.length) * 100}%` }}
                  />
                </>
              )}
            </div>
            {protocolTally.length > 0 && (
              <div className="mt-6 flex flex-wrap gap-2">
                {protocolTally.map((entry) => (
                  <span
                    key={entry.proto}
                    className="inline-flex min-h-9 items-center gap-2 rounded-full bg-white/6 px-3.5 py-1.5 text-sm font-semibold tabular-nums"
                  >
                    <span
                      className="h-2.5 w-2.5 rounded-full"
                      style={{ background: protocolColor(entry.proto) }}
                      aria-hidden="true"
                    />
                    {(Object.hasOwn(PROTOCOL_LABELS, entry.proto) ? PROTOCOL_LABELS[entry.proto] : undefined) ?? entry.proto.toUpperCase()} {entry.count}
                  </span>
                ))}
              </div>
            )}
          </div>
          <dl className="grid grid-cols-2 gap-x-10 gap-y-6 sm:grid-cols-4 lg:grid-cols-2 xl:grid-cols-4">
            {boardCells.map((cell) => (
              <div key={cell.key}>
                <dt className="flex items-center gap-2 text-sm font-semibold opacity-70">
                  <span className={`h-2.5 w-2.5 rounded-full ${cell.dot}`} aria-hidden="true" />
                  {cell.label}
                </dt>
                <dd className="mt-1.5 font-display text-4xl font-[750] tracking-[-0.02em] tabular-nums">
                  {cell.value}
                </dd>
              </div>
            ))}
            <div>
              <dt className="text-sm font-semibold opacity-70">{t('nodes.k030')}</dt>
              <dd className="mt-1.5 font-display text-4xl font-[750] tracking-[-0.02em] tabular-nums">
                {onlineUserTotal}
              </dd>
            </div>
          </dl>
        </div>
      </section>

      {showUnboundWarning && (
        <div
          role="alert"
          className="flex items-start gap-3.5 rounded-[1.75rem] border border-warning/40 bg-warning/10 px-6 py-5 text-[15px] leading-relaxed font-medium text-warning"
        >
          <AlertTriangle className="mt-0.5 h-5 w-5 shrink-0" />
          <p>{t('nodes.k106', { v0: unboundNodeCount })}</p>
        </div>
      )}

      <div className="xb-seg" role="group" aria-label={t('common.status')}>
        {([
          ['ALL', t('operator.all'), orderedNodes.length],
          ['ABNORMAL', t('operator.abnormal'), degradedCount + downCount],
          ['HEALTHY', t('operator.healthy'), healthyCount],
          ['UNBOUND', t('operator.unbound'), unboundNodeCount],
        ] as const).map(([key, label, count]) => (
          <button key={key} type="button" aria-pressed={healthFilter === key}
            onClick={() => setHealthFilter(key)}>{label}<span className="n">{count}</span></button>
        ))}
      </div>
      {/* Filter & Batch Bar */}
      <div className="flex flex-col gap-4 rounded-[1.75rem] border border-border bg-surface p-5 sm:p-6 xl:flex-row xl:items-center xl:justify-between">
        <div className="flex flex-wrap items-center gap-2.5">
          <div className="relative w-full sm:w-72">
            <Search className="pointer-events-none absolute top-1/2 left-3.5 h-5 w-5 -translate-y-1/2 text-muted" />
            <Input
              value={keyword}
              onChange={(e) => setKeyword(e.target.value)}
              placeholder={t('nodes.k018')}
              className="h-11 pl-11 text-[15px] font-medium"
            />
          </div>
          <DropdownMenu>
            <DropdownMenuTrigger asChild>
              <Button type="button" variant="outline" className="h-11 px-4 text-sm">
                {protocolFilter === 'ALL' ? (
                  t('nodes.k099')
                ) : (
                  <span className="flex items-center gap-1.5">
                    <span
                      className="h-2.5 w-2.5 rounded-full shrink-0"
                      style={{ background: protocolColor(protocolFilter) }}
                    />
                    {(Object.hasOwn(PROTOCOL_LABELS, protocolFilter) ? PROTOCOL_LABELS[protocolFilter] : undefined) ?? protocolFilter.toUpperCase()}
                  </span>
                )}
              </Button>
            </DropdownMenuTrigger>
            <DropdownMenuContent align="start">
              <DropdownMenuItem onClick={() => setProtocolFilter('ALL')}>
                {t('nodes.k099')}
              </DropdownMenuItem>
              {PROTOCOL_ORDER.map((proto) => (
                <DropdownMenuItem key={proto} onClick={() => setProtocolFilter(proto)}>
                  <span
                    className="h-2.5 w-2.5 rounded-full shrink-0"
                    style={{ background: protocolColor(proto) }}
                  />
                  {Object.hasOwn(PROTOCOL_LABELS, proto) ? PROTOCOL_LABELS[proto] : proto.toUpperCase()}
                </DropdownMenuItem>
              ))}
            </DropdownMenuContent>
          </DropdownMenu>
          <Select
            value={machineFilter}
            onChange={(e) => setMachineFilter(e.target.value)}
            className="h-11 w-48 text-sm font-medium"
            aria-label={t('nodes.k053')}
          >
            <option value="ALL">{t('nodes.k054')}</option>
            <option value="NONE">{t('nodes.k055')}</option>
            {(machinesQuery.data ?? []).map((m) => (
              <option key={m.id} value={String(m.id)}>
                {m.name}
              </option>
            ))}
          </Select>
          <Select
            value={groupFilter}
            onChange={(e) => setGroupFilter(e.target.value)}
            className="h-11 w-44 text-sm font-medium"
            aria-label={t('nodes.k072')}
          >
            <option value="ALL">{t('nodes.k105')}</option>
            {(groupsQuery.data ?? []).map((g) => (
              <option key={g.id} value={String(g.id)}>
                {g.name}
              </option>
            ))}
          </Select>
          {(keyword || protocolFilter !== 'ALL' || machineFilter !== 'ALL' || groupFilter !== 'ALL' || healthFilter !== 'ALL') && (
            <Button
              type="button"
              variant="ghost"
              className="h-11 px-3 text-sm"
              onClick={() => {
                setKeyword('');
                setProtocolFilter('ALL');
                setMachineFilter('ALL');
                setGroupFilter('ALL');
                setHealthFilter('ALL');
              }}
            >
              <X className="h-4 w-4" />
              {t('nodes.k101')}
            </Button>
          )}
          {sort !== null && (
            <Button
              type="button"
              variant="ghost"
              className="h-11 px-3 text-sm"
              onClick={() => setSort(null)}
            >
              <X className="h-4 w-4" />
              {t('nodes.k103')}
            </Button>
          )}
        </div>

        <DropdownMenu>
          <DropdownMenuTrigger asChild>
            <Button
              type="button"
              variant="outline"
              className="h-11 shrink-0 px-5 text-sm xl:border-l xl:border-border"
              disabled={selectedIds.length === 0 || batchPending}
            >
              {t('nodes.k043')}
              {selectedIds.length > 0 ? ` (${selectedIds.length})` : ''}
            </Button>
          </DropdownMenuTrigger>
          <DropdownMenuContent align="end">
            <DropdownMenuItem
              disabled={selectedIds.length === 0 || batchPending}
              onClick={() => {
                if (batchPending) return;
                batchUpdateMutation.mutate({ ids: selectedIds, action: 'show' });
              }}
            >
              {t('nodes.k044')}
            </DropdownMenuItem>
            <DropdownMenuItem
              disabled={selectedIds.length === 0 || batchPending}
              onClick={() => {
                if (batchPending) return;
                batchUpdateMutation.mutate({ ids: selectedIds, action: 'hide' });
              }}
            >
              {t('nodes.k045')}
            </DropdownMenuItem>
            <DropdownMenuItem
              disabled={selectedIds.length === 0 || batchPending}
              onClick={() => {
                if (batchPending) return;
                batchUpdateMutation.mutate({ ids: selectedIds, action: 'enable' });
              }}
            >
              {t('nodes.k046')}
            </DropdownMenuItem>
            <DropdownMenuItem
              disabled={selectedIds.length === 0 || batchPending}
              onClick={() => {
                if (batchPending) return;
                batchUpdateMutation.mutate({ ids: selectedIds, action: 'disable' });
              }}
            >
              {t('nodes.k047')}
            </DropdownMenuItem>
            <DropdownMenuSeparator />
            <DropdownMenuItem
              disabled={selectedIds.length === 0 || batchPending}
              onClick={() => {
                if (batchPending) return;
                setConfirmBatch('reset');
              }}
            >
              <RotateCcw className="h-4 w-4" />
              {t('nodes.k027', { v0: selectedIds.length })}
            </DropdownMenuItem>
            <DropdownMenuItem
              destructive
              disabled={selectedIds.length === 0 || batchPending}
              onClick={() => {
                if (batchPending) return;
                setConfirmBatch('delete');
              }}
            >
              <Trash2 className="h-4 w-4" />
              {t('nodes.k026', { v0: selectedIds.length })}
            </DropdownMenuItem>
          </DropdownMenuContent>
        </DropdownMenu>
      </div>

      {/* Drag-Sortable Nodes Table */}
      <section className="overflow-hidden rounded-[1.75rem] border border-border bg-surface">
        <div className="flex flex-wrap items-end justify-between gap-x-6 gap-y-2 px-6 pt-6 pb-4">
          <h2 className="text-2xl font-[750] tracking-[-0.02em] text-foreground">
            {t('nodes.k016')}
          </h2>
          <p className="text-sm font-semibold text-secondary tabular-nums">
            {visibleNodes.length} / {orderedNodes.length}
            {sort !== null && <span className="ml-3 text-brand">{t('nodes.k104')}</span>}
          </p>
        </div>
        <StickyHScroll>
          <DndContext
            sensors={sensors}
            collisionDetection={closestCenter}
            onDragEnd={handleDragEnd}
          >
            <table className="w-full text-left text-sm">
              <thead>
                <tr className="border-y border-border bg-subtle/45 text-[13px] font-semibold text-secondary whitespace-nowrap">
                  <th className="px-3 py-2.5 w-24">
                    <input
                      type="checkbox"
                      checked={
                        visibleNodes.length > 0 &&
                        visibleNodes.every((n) => selectedIds.includes(n.id))
                      }
                      onChange={(e) =>
                        setSelectedIds(
                          e.target.checked ? visibleNodes.map((n) => n.id) : [],
                        )
                      }
                      className="ml-6 h-5 w-5 rounded border-border accent-brand cursor-pointer"
                    />
                  </th>
                  <SortableTh id="id" label="ID" sort={sort} onSort={cycleSort} />
                  <th className="px-3 py-2.5">{t('nodes.k071')}</th>
                  <SortableTh id="name" label={t('nodes.k070')} sort={sort} onSort={cycleSort} />
                  <th className="px-3 py-2.5">{t('nodes.k020')}</th>
                  <SortableTh id="online" label={t('nodes.k030')} sort={sort} onSort={cycleSort} />
                  <SortableTh id="rate" label={t('nodes.k021')} sort={sort} onSort={cycleSort} />
                  <SortableTh id="traffic" label={t('nodes.k031')} sort={sort} onSort={cycleSort} />
                  <th className="px-3 py-2.5">{t('nodes.k072')}</th>
                  <th className="px-3 py-2.5">{t('nodes.k032')}</th>
                  <th className="px-3 py-2.5">{t('nodes.k073')}</th>
                  <th className="px-3 py-2.5">{t('nodes.k074')}</th>
                  <SortableTh id="created_at" label={t('nodes.k102')} sort={sort} onSort={cycleSort} />
                  <th className="px-3 py-2.5">{t('nodes.k037')}</th>
                  <th className="px-3 py-2.5">{t('nodes.k035')}</th>
                  <th className="px-3 py-2.5">{t('nodes.k033')}</th>
                  <SortableTh id="available_status" label={t('common.status')} sort={sort} onSort={cycleSort} />
                  <th className="w-[68px] min-w-[68px] border-l border-border bg-surface px-3 py-2.5 whitespace-nowrap sm:sticky sm:right-0 sm:z-20">
                    {t('common.actions')}
                  </th>
                </tr>
              </thead>
              <tbody className="divide-y divide-border tabular-nums">
                {nodesQuery.isLoading ? (
                  <tr>
                    <td colSpan={18} className="px-4 py-14 text-center text-base font-medium text-secondary">
                      {t('nodes.k025')}
                    </td>
                  </tr>
                ) : visibleNodes.length === 0 ? (
                  <tr>
                    <td colSpan={18} className="px-4 py-14 text-center text-base font-medium text-secondary">
                      {t('nodes.k024')}
                    </td>
                  </tr>
                ) : (
                  <SortableContext
                    items={renderedNodes.map((n) => n.id)}
                    strategy={verticalListSortingStrategy}
                  >
                    {renderedNodes.map((node) => (
                      <SortableNodeRow
                        key={node.id}
                        node={node}
                        machines={machines}
                        selected={selectedIds.includes(node.id)}
                        dragDisabled={isFiltered || sort !== null || nodeActionPending}
                        actionsDisabled={nodeActionPending}
                        onToggleSelect={toggleSelect}
                        onQuickUpdate={rowQuickUpdate}
                        onEdit={rowEdit}
                        onCopy={rowCopy}
                        onCopyAddress={rowCopyAddress}
                        onResetTraffic={rowResetTraffic}
                        onDelete={rowDelete}
                        onOpenLoadDetails={rowLoadDetails}
                      />
                    ))}
                  </SortableContext>
                )}
              </tbody>
            </table>
          </DndContext>
        </StickyHScroll>
      </section>
      {renderedCount < visibleNodes.length && (
        <div ref={sentinelRef} aria-hidden="true" className="h-1" />
      )}

      <LoadDetailsDialog node={loadDetailsNode} onClose={() => setLoadDetailsNode(null)} />

      <NodeFormDrawer
        open={drawerOpen}
        onOpenChange={setDrawerOpen}
        actionMutex={nodeMutex}
        editingNode={editingNode}
        allNodes={orderedNodes}
        groups={groupsQuery.data ?? []}
        routes={routesQuery.data ?? []}
        machines={machinesQuery.data ?? []}
      />

      {/* Confirm: delete single node */}
      <Dialog open={confirmDeleteId !== null} onOpenChange={(open) => !open && setConfirmDeleteId(null)}>
        <DialogContent>
          <DialogHeader>
            <DialogTitle>{t('nodes.k056')}</DialogTitle>
            <DialogDescription>{t('nodes.k057')}</DialogDescription>
          </DialogHeader>
          <div className="flex justify-end gap-2">
            <Button type="button" variant="outline" onClick={() => setConfirmDeleteId(null)}>
              {t('users.k091')}
            </Button>
            <Button
              type="button"
              variant="danger"
              disabled={nodeActionPending}
              onClick={() => {
                if (nodeActionPending) return;
                if (confirmDeleteId !== null) deleteMutation.mutate(confirmDeleteId);
                setConfirmDeleteId(null);
              }}
            >
              {t('common.delete')}
            </Button>
          </div>
        </DialogContent>
      </Dialog>

      {/* Confirm: reset single node traffic */}
      <Dialog open={confirmResetId !== null} onOpenChange={(open) => !open && setConfirmResetId(null)}>
        <DialogContent>
          <DialogHeader>
            <DialogTitle>{t('nodes.k058')}</DialogTitle>
            <DialogDescription>{t('nodes.k059')}</DialogDescription>
          </DialogHeader>
          <div className="flex justify-end gap-2">
            <Button type="button" variant="outline" onClick={() => setConfirmResetId(null)}>
              {t('users.k091')}
            </Button>
            <Button
              type="button"
              disabled={nodeActionPending}
              onClick={() => {
                if (nodeActionPending) return;
                if (confirmResetId !== null) resetTrafficMutation.mutate(confirmResetId);
                setConfirmResetId(null);
              }}
            >
              {t('nodes.k068')}
            </Button>
          </div>
        </DialogContent>
      </Dialog>

      {/* Confirm: batch delete / reset */}
      <Dialog open={confirmBatch !== null} onOpenChange={(open) => !open && setConfirmBatch(null)}>
        <DialogContent>
          <DialogHeader>
            <DialogTitle>
              {confirmBatch === 'delete' ? t('nodes.k060') : t('nodes.k062')}
            </DialogTitle>
            <DialogDescription>
              {confirmBatch === 'delete'
                ? t('nodes.k061', { v0: selectedIds.length })
                : t('nodes.k063', { v0: selectedIds.length })}
            </DialogDescription>
          </DialogHeader>
          <div className="flex justify-end gap-2">
            <Button type="button" variant="outline" onClick={() => setConfirmBatch(null)}>
              {t('users.k091')}
            </Button>
            <Button
              type="button"
              variant={confirmBatch === 'delete' ? 'danger' : 'default'}
              disabled={batchPending}
              onClick={() => {
                if (batchPending) return;
                if (confirmBatch === 'delete') batchDeleteMutation.mutate(selectedIds);
                if (confirmBatch === 'reset') batchResetMutation.mutate(selectedIds);
                setConfirmBatch(null);
              }}
            >
              {confirmBatch === 'delete' ? t('common.delete') : t('nodes.k068')}
            </Button>
          </div>
        </DialogContent>
      </Dialog>
    </div>
  );
}
