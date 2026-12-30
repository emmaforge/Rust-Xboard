import { useQuery } from '@tanstack/react-query';
import { Search } from 'lucide-react';
import { useEffect, useMemo, useState } from 'react';
import { Markdown } from '@/components/Markdown';
import { ApiRequestError, apiClient, type Schemas, unwrapEnvelope } from '@/api/client';
import { SegmentedControl } from '@/components/ui/controls';
import { Input } from '@/components/ui/input';
import { formatDate } from '@/lib/format';
import { cn } from '@/lib/utils';
import { useI18n } from '@/providers/i18n';
import { QueryError } from '@/components/ui/query-state';

function isSingleArticle(
  val: Schemas['KnowledgeFetchResponse'],
): val is Schemas['KnowledgeDto'] {
  return (
    typeof val === 'object' &&
    val !== null &&
    'id' in val &&
    typeof val.id === 'number' &&
    'title' in val &&
    typeof val.title === 'string'
  );
}

export function KnowledgePage() {
  const { locale, t } = useI18n();
  const [selectedCategory, setSelectedCategory] = useState<string>('__ALL__');
  const [keyword, setKeyword] = useState('');
  const [debouncedKeyword, setDebouncedKeyword] = useState('');
  useEffect(() => {
    const timer = window.setTimeout(() => setDebouncedKeyword(keyword.trim()), 300);
    return () => window.clearTimeout(timer);
  }, [keyword]);
  const [activeId, setActiveId] = useState<number | null>(null);

  const categoriesQuery = useQuery({
    queryKey: ['user', 'knowledge-categories'],
    queryFn: async () => unwrapEnvelope(await apiClient.GET('/api/v1/user/knowledge/getCategory')),
  });

  const listQuery = useQuery({
    queryKey: ['user', 'knowledge-list', locale, debouncedKeyword],
    queryFn: async () => {
      const data = unwrapEnvelope(
        await apiClient.GET('/api/v1/user/knowledge/fetch', {
          params: {
            query: {
              language: locale,
              keyword: debouncedKeyword || undefined,
            },
          },
        }),
      );
      if (isSingleArticle(data)) {
        return { [data.category]: [data] };
      }
      return data;
    },
  });

  const flatArticles = useMemo(() => {
    const grouped = listQuery.data ?? {};
    const items: Schemas['KnowledgeDto'][] = [];
    for (const [category, arr] of Object.entries(grouped)) {
      if (selectedCategory !== '__ALL__' && category !== selectedCategory) continue;
      if (!Array.isArray(arr)) continue;
      for (const doc of arr) {
        items.push(doc);
      }
    }
    return items;
  }, [listQuery.data, selectedCategory]);

  useEffect(() => {
    if (flatArticles.length === 0) {
      setActiveId(null);
      return;
    }
    if (activeId === null || !flatArticles.some((doc) => doc.id === activeId)) {
      setActiveId(flatArticles[0]?.id ?? null);
    }
  }, [activeId, flatArticles]);

  const articleQuery = useQuery({
    queryKey: ['user', 'knowledge-article', locale, activeId],
    queryFn: async () => {
      if (activeId === null) {
        throw new ApiRequestError('Article does not exist');
      }
      const data = unwrapEnvelope(
        await apiClient.GET('/api/v1/user/knowledge/fetch', {
          params: { query: { id: activeId } },
        }),
      );
      if (!isSingleArticle(data)) {
        throw new ApiRequestError('Article does not exist');
      }
      return data;
    },
    enabled: activeId !== null,
  });

  const categoryOptions = useMemo(() => {
    const cats =
      categoriesQuery.data && categoriesQuery.data.length > 0
        ? categoriesQuery.data
        : Object.keys(listQuery.data ?? {});
    if (cats.length === 0) return [];
    return [
      { value: '__ALL__', label: t('common.all') },
      ...cats.map((cat) => ({ value: cat, label: cat })),
    ];
  }, [categoriesQuery.data, listQuery.data, t]);

  return (
    <div className="space-y-6">
      <div className="flex flex-col gap-3 sm:flex-row sm:items-end sm:justify-between">
        <div>
          <h1 className="text-2xl font-bold tracking-tight text-foreground">{t('docs.title')}</h1>
          <p className="mt-1 text-sm text-secondary">{t('docs.subtitle')}</p>
        </div>

        <div className="relative w-full sm:w-68">
          <Search className="pointer-events-none absolute top-1/2 start-3.5 h-4 w-4 -translate-y-1/2 text-muted" />
          <Input
            value={keyword}
            onChange={(e) => setKeyword(e.target.value)}
            placeholder={t('common.search')}
            aria-label={t('common.search')}
            className="ps-9.5"
          />
        </div>
      </div>

      {categoryOptions.length > 0 && (
        <SegmentedControl
          options={categoryOptions}
          value={selectedCategory}
          onChange={setSelectedCategory}
        />
      )}

      {listQuery.isError && !listQuery.data ? (
        <QueryError onRetry={() => void listQuery.refetch()} />
      ) : listQuery.isLoading ? (
        <div className="xb-surface rounded-2xl p-8 text-sm text-secondary">
          {t('common.loading')}
        </div>
      ) : flatArticles.length === 0 ? (
        <div className="xb-surface rounded-2xl p-10 text-center text-sm text-secondary">
          {t('common.empty')}
        </div>
      ) : (
        <div className="grid grid-cols-1 gap-6 lg:grid-cols-12">
          {/* Article Sidebar */}
          <aside className="xb-surface rounded-2xl p-2.5 lg:col-span-4 h-fit space-y-1">
            {flatArticles.map((doc) => {
              const selected = doc.id === activeId;
              return (
                <button
                  key={doc.id}
                  type="button"
                  onClick={() => setActiveId(doc.id)}
                  className={cn(
                    'flex w-full flex-col gap-1 rounded-xl px-3.5 py-3 text-start transition-[background-color,color] duration-150 cursor-pointer',
                    selected
                      ? 'bg-brand-soft text-brand'
                      : 'text-foreground hover:bg-subtle/75',
                  )}
                >
                  <span className="text-sm font-semibold leading-snug">{doc.title}</span>
                  <span className="text-xs opacity-75 tabular-nums">
                    {doc.category} · {formatDate(doc.updated_at)}
                  </span>
                </button>
              );
            })}
          </aside>

          {/* Markdown Article Reader */}
          <article className="xb-surface rounded-2xl p-6 sm:p-8 lg:col-span-8 min-h-96">
            {articleQuery.isError && !articleQuery.data ? (
              <QueryError onRetry={() => void articleQuery.refetch()} />
            ) : articleQuery.isLoading ? (
              <p className="text-sm text-secondary">{t('common.loading')}</p>
            ) : articleQuery.data ? (
              <div>
                <div className="mb-6 border-b border-border/80 pb-5">
                  <h2 className="text-xl sm:text-2xl font-bold text-foreground">
                    {articleQuery.data.title}
                  </h2>
                  <p className="mt-1.5 text-xs text-secondary tabular-nums">
                    {articleQuery.data.category} · {formatDate(articleQuery.data.updated_at)}
                  </p>
                </div>

                <div className="xb-markdown">
                  <Markdown>
                    {(articleQuery.data.body ?? '').replaceAll(
                      'You must have a valid subscription to view content in this area',
                      t('knowledge.noAccess'),
                    )}
                  </Markdown>
                </div>
              </div>
            ) : (
              <p className="text-sm text-secondary">{t('common.empty')}</p>
            )}
          </article>
        </div>
      )}
    </div>
  );
}
