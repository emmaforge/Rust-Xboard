export function categoryCounts(docs: readonly { category: string }[]) {
  const counts = new Map<string, number>();
  for (const { category } of docs) counts.set(category, (counts.get(category) ?? 0) + 1);
  return [...counts];
}
