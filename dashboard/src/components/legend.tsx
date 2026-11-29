export interface StackSeries { key: string; label: string; color: string; hatched?: boolean }

export function Legend({ items }: { items: { label: string; color: string; hatched?: boolean }[] }) {
  return (
    <ul className="legend">
      {items.map((s) => <li key={s.label}><span className={s.hatched ? 'swatch is-muted' : 'swatch'} style={{ background: s.hatched ? undefined : s.color }} aria-hidden="true" />{s.label}</li>)}
    </ul>
  );
}
