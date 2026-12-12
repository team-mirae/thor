import type { Decision } from "../api/types";

export interface KeyLike {
  key: string;
  metaKey?: boolean;
  ctrlKey?: boolean;
  altKey?: boolean;
  shiftKey?: boolean;
  repeat?: boolean;
  isComposing?: boolean;
  target?: EventTarget | null;
}

/** True when the key press is going into a text field and must not trigger shortcuts. */
export function isTypingTarget(target: EventTarget | null | undefined): boolean {
  if (!target || typeof (target as Element).tagName !== "string") return false;
  const el = target as HTMLElement;
  const tag = el.tagName.toUpperCase();
  if (tag === "TEXTAREA" || tag === "SELECT") return true;
  if (tag === "INPUT") {
    const type = ((el as HTMLInputElement).type || "text").toLowerCase();
    return !["button", "checkbox", "radio", "submit", "reset"].includes(type);
  }
  return el.isContentEditable === true;
}

/** A plain shortcut key: no modifiers, not repeating, not typed into a field. */
export function isPlainKey(e: KeyLike): boolean {
  return !(e.metaKey || e.ctrlKey || e.altKey || e.repeat || e.isComposing) && !isTypingTarget(e.target);
}

/**
 * Permission card shortcuts: A allows once, D denies. "Always allow" has no key on
 * purpose, so a stray key press can never widen the rules.
 */
export function decisionForKey(e: KeyLike): Decision | null {
  if (!isPlainKey(e) || e.shiftKey) return null;
  const k = e.key.toLowerCase();
  if (k === "a") return "allow_once";
  if (k === "d") return "deny";
  return null;
}

/** Whether a keydown in the composer should send, given the user's setting. */
export function isSendKey(e: KeyLike, sendWith: "mod-enter" | "enter"): boolean {
  if (e.key !== "Enter" || e.isComposing) return false;
  if (sendWith === "enter") return !e.shiftKey && !e.altKey && !e.metaKey && !e.ctrlKey;
  return (e.metaKey === true || e.ctrlKey === true) && !e.altKey;
}
