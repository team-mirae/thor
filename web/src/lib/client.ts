// This tab's client id, sent to thord as `X-Thor-Client` (and `?client=` on the
// event stream) so thord knows which tab holds a session. One id per tab: it
// lives in sessionStorage, which survives reloads but not other tabs.

export const CLIENT_KEY = "thor.client";

let cached: string | null = null;

function randomId(): string {
  const c = (globalThis as { crypto?: Crypto }).crypto;
  if (c && typeof c.randomUUID === "function") return c.randomUUID();
  const bytes = new Uint8Array(16);
  if (c && typeof c.getRandomValues === "function") {
    c.getRandomValues(bytes);
  } else {
    for (let i = 0; i < bytes.length; i++) bytes[i] = Math.floor(Math.random() * 256);
  }
  return Array.from(bytes, (b) => b.toString(16).padStart(2, "0")).join("");
}

/** The id of this browser tab, generated once and kept in sessionStorage. */
export function clientId(): string {
  if (cached) return cached;
  let stored: string | null = null;
  try {
    stored = sessionStorage.getItem(CLIENT_KEY);
  } catch {
    // Storage can be unavailable; the id then lasts for this page load.
  }
  if (stored) {
    cached = stored;
    return stored;
  }
  const id = randomId();
  try {
    sessionStorage.setItem(CLIENT_KEY, id);
  } catch {
    // See above.
  }
  cached = id;
  return id;
}

/** Tests only: forget the in-memory id so the next call reads sessionStorage again. */
export function resetClientIdForTests() {
  cached = null;
}
