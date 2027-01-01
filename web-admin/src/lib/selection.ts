// Keep the order of unaffected selections across pages and partial retries.
export function withoutIds(selected: readonly number[], completed: readonly number[]): number[] {
  const removed = new Set(completed);
  return selected.filter((id) => !removed.has(id));
}

export function toggleIds(selected: readonly number[], page: readonly number[]): number[] {
  const all = new Set(selected);
  if (page.every((id) => all.has(id))) return withoutIds(selected, page);
  for (const id of page) all.add(id);
  return [...all];
}
