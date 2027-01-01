type TaskIdMatch<T> = { match?: T; ambiguous?: string };

/**
 * Finds the one task a typed ID prefix names. Generated IDs mix cases, so a unique exact-case
 * match wins, then a unique match in any case; several matches name nothing.
 */
export function matchTaskId<T extends { id: string }>(tasks: readonly T[], target: string): TaskIdMatch<T> {
  const folded = target.toLowerCase();
  const matches = tasks.filter(({ id }) => id.toLowerCase().startsWith(folded));
  const exact = matches.filter(({ id }) => id.startsWith(target));
  const match = matches.find(({ id }) => id === target) ?? (exact.length === 1 ? exact[0] : undefined);
  if (match) return { match };
  if (matches.length < 2) return { match: matches[0] };
  const shown = Math.max(8, target.length + 4);
  const ids = matches.map(({ id }) => id.slice(0, shown)).join(', ');
  return { ambiguous: `"${target}" matches more than one task: ${ids}. Nothing was stopped. Type more of the ID.` };
}
