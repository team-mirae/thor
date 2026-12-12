// Dates are yyyy-mm-dd, times are 24-hour HH:MM, both in the browser's local zone.
// Numbers use thousands separators.

const pad = (n: number) => String(n).padStart(2, "0");

export function toDate(value: string | number | Date): Date {
  return value instanceof Date ? value : new Date(value);
}

/** Local calendar date, e.g. `2026-12-12`. */
export function formatDate(value: string | number | Date): string {
  const d = toDate(value);
  if (Number.isNaN(d.getTime())) return "";
  return `${d.getFullYear()}-${pad(d.getMonth() + 1)}-${pad(d.getDate())}`;
}

/** Local 24-hour time, e.g. `14:04`. */
export function formatTime(value: string | number | Date): string {
  const d = toDate(value);
  if (Number.isNaN(d.getTime())) return "";
  return `${pad(d.getHours())}:${pad(d.getMinutes())}`;
}

/** `2026-12-12 14:04`. */
export function formatDateTime(value: string | number | Date): string {
  const date = formatDate(value);
  return date ? `${date} ${formatTime(value)}` : "";
}

const numberFormat = new Intl.NumberFormat("en-US", { maximumFractionDigits: 0 });

/** `12431` → `12,431`. */
export function formatNumber(n: number): string {
  return Number.isFinite(n) ? numberFormat.format(n) : "–";
}

/** Short name of the local time zone, e.g. `KST` or `GMT+9`. */
export function timeZoneName(at: Date = new Date()): string {
  try {
    const part = new Intl.DateTimeFormat("en-US", { timeZoneName: "short" })
      .formatToParts(at)
      .find((p) => p.type === "timeZoneName");
    return part?.value ?? "";
  } catch {
    return "";
  }
}

export interface DayGroup<T> {
  date: string;
  items: T[];
}

/**
 * Groups items by local date, keeping the input order within and across groups.
 * Input is expected newest first (as /api/sessions returns it).
 */
export function groupByLocalDate<T>(items: T[], at: (item: T) => string): DayGroup<T>[] {
  const groups: DayGroup<T>[] = [];
  const byDate = new Map<string, DayGroup<T>>();
  for (const item of items) {
    const date = formatDate(at(item)) || "unknown";
    let g = byDate.get(date);
    if (!g) {
      g = { date, items: [] };
      byDate.set(date, g);
      groups.push(g);
    }
    g.items.push(item);
  }
  return groups;
}

/** Replaces a leading home directory (`/Users/x`, `/home/x`) with `~`. */
export function shortenHome(path: string): string {
  return path.replace(/^\/(?:Users|home)\/[^/]+(?=\/|$)/, "~");
}

/** `https://api.anthropic.com/v1` → `api.anthropic.com/v1`. */
export function stripScheme(url: string): string {
  return url.replace(/^[a-z][a-z0-9+.-]*:\/\//i, "");
}
