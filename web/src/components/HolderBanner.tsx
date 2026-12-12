import { useState } from "react";
import { errorMessage } from "../api/client";
import type { Holder } from "../api/types";
import { formatTime } from "../lib/format";
import { holderBannerKind } from "../lib/holder";
import { useT } from "../lib/settings";
import { InlineError } from "./Status";

/**
 * Says who holds the session when it is not this tab: held by someone else, or
 * cut off (this tab held it and someone claimed it). Nothing when free or yours.
 */
export function HolderBanner({
  holder,
  cutOff,
  onClaim,
}: {
  holder: Holder;
  cutOff: boolean;
  onClaim: () => Promise<void>;
}) {
  const t = useT();
  const [claiming, setClaiming] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const kind = holderBannerKind({ holder, cutOff });
  if (kind === "none" || !holder) return null;

  const claim = async () => {
    if (claiming) return;
    setClaiming(true);
    setError(null);
    try {
      await onClaim();
    } catch (e) {
      setError(errorMessage(e));
    } finally {
      setClaiming(false);
    }
  };

  const vars = { description: holder.description, time: formatTime(holder.since) };
  return (
    <div className={kind === "cutOff" ? "holder cut" : "holder"}>
      <p role="status">
        {kind === "cutOff" ? (
          <>
            <span className="tag">{t("holder.cutOffTag")}</span> {t("holder.cutOffBody", vars)}
          </>
        ) : (
          <>
            <span className="okt">{t("holder.heldTag")}</span> {t("holder.heldBody", vars)}
          </>
        )}
      </p>
      <button type="button" className={kind === "cutOff" ? "btn p sm" : "btn sm"} onClick={claim} disabled={claiming}>
        {kind === "cutOff" ? t("holder.takeBack") : t("holder.claim")}
      </button>
      {claiming && (
        <span className="k" role="status">
          {t("holder.claiming")}
        </span>
      )}
      {error && <InlineError message={error} />}
    </div>
  );
}
