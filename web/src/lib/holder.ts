// Session holders: one client holds a session at a time, and a claim cuts the
// old holder off. These are the pure rules the session view follows.

import { ApiError } from "../api/client";
import type { Holder, HolderChanged, HolderView } from "../api/types";
import type { MessageKey } from "../i18n";

export interface HolderState {
  holder: Holder;
  /** This tab held the session and someone else took it (cleared by holding it again). */
  cutOff: boolean;
}

export const freeHolder: HolderState = { holder: null, cutOff: false };

/**
 * The holder moved to `next`. If this tab held the session and someone else
 * holds it now, this tab has been cut off; holding it again (or the session
 * going free) clears that.
 */
export function nextHolderState(prev: HolderState, next: Holder): HolderState {
  if (!next) return { holder: null, cutOff: false };
  if (next.you) return { holder: next, cutOff: false };
  return { holder: next, cutOff: prev.cutOff || prev.holder?.you === true };
}

/** What the session view shows above the feed. */
export type HolderBannerKind = "none" | "held" | "cutOff";

export function holderBannerKind(s: HolderState): HolderBannerKind {
  if (!s.holder || s.holder.you) return "none";
  return s.cutOff ? "cutOff" : "held";
}

/** Whether this tab may send, stop, switch endpoints and answer permissions. */
export function canAct(holder: Holder | undefined): boolean {
  return !holder || holder.you;
}

/** A `holder_changed` stream message (it has no seq). */
export function isHolderChanged(msg: unknown): msg is HolderChanged {
  return (
    typeof msg === "object" &&
    msg !== null &&
    (msg as { type?: unknown }).type === "holder_changed"
  );
}

/**
 * The holder carried by a 409 from a mutating call (`{ error, holder }`), or
 * undefined when the error says nothing about the holder.
 */
export function holderFromError(e: unknown): Holder | undefined {
  if (!(e instanceof ApiError) || e.status !== 409) return undefined;
  const body = e.body;
  if (typeof body !== "object" || body === null || !("holder" in body)) return undefined;
  const h = (body as { holder: unknown }).holder;
  if (h === null) return null;
  if (typeof h === "object" && typeof (h as HolderView).description === "string") return h as HolderView;
  return undefined;
}

/** The sidebar's words for a session's holder. */
export function holderListKey(holder: Holder): MessageKey {
  if (!holder) return "holder.listFree";
  if (holder.you) return "holder.listYou";
  if (holder.interface === "cli") return "holder.listTerminal";
  if (holder.interface === "acp") return "holder.listEditor";
  return "holder.listWeb";
}
