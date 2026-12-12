import type { SelftestStatus } from "../api/types";

/** ok is an outline; warn and error are red fills (never red text). */
export function SelftestBadge({ status }: { status: SelftestStatus }) {
  return status === "ok" ? <span className="okt">ok</span> : <span className="tag">{status.toUpperCase()}</span>;
}
