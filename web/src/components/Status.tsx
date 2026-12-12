import { useT } from "../lib/settings";

/** An error shown in place, next to what caused it. Red is a fill, never text. */
export function InlineError({ message, onRetry }: { message: string; onRetry?: () => void }) {
  const t = useT();
  return (
    <div className="inline-error" role="alert">
      <span className="tag">{t("common.error").toUpperCase()}</span>
      <span>{message}</span>
      {onRetry && (
        <button type="button" className="btn sm" onClick={onRetry}>
          {t("common.retry")}
        </button>
      )}
    </div>
  );
}

/** Placeholder rows shown while loading (no spinners). */
export function Placeholder({ rows = 3, label }: { rows?: number; label?: string }) {
  const t = useT();
  const widths = [72, 54, 63, 41, 58, 47];
  return (
    <div className="ph" role="status" aria-label={label ?? t("common.loading")}>
      {Array.from({ length: rows }, (_, i) => (
        <span key={i} className="ph-row" style={{ width: `${widths[i % widths.length]}%` }} />
      ))}
    </div>
  );
}
