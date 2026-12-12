import { describe, expect, it } from "vitest";
import { formatDate, formatDateTime, formatNumber, formatTime, groupByLocalDate, shortenHome, stripScheme } from "./format";

describe("dates", () => {
  // Local-time constructors keep these independent of the machine's zone.
  const d = new Date(2026, 11, 2, 9, 5, 7);

  it("formats yyyy-mm-dd", () => {
    expect(formatDate(d)).toBe("2026-12-02");
  });
  it("formats 24-hour HH:MM", () => {
    expect(formatTime(d)).toBe("09:05");
    expect(formatTime(new Date(2026, 11, 2, 23, 59))).toBe("23:59");
    expect(formatTime(new Date(2026, 11, 2, 0, 0))).toBe("00:00");
  });
  it("combines date and time", () => {
    expect(formatDateTime(d)).toBe("2026-12-02 09:05");
  });
  it("accepts RFC 3339 strings and rejects garbage", () => {
    const iso = new Date(2026, 11, 12, 14, 4).toISOString();
    expect(formatDateTime(iso)).toBe("2026-12-12 14:04");
    expect(formatDate("not a date")).toBe("");
  });
  it("groups by local date, keeping order", () => {
    const items = [
      { id: "a", at: new Date(2026, 11, 12, 14, 4).toISOString() },
      { id: "b", at: new Date(2026, 11, 12, 11, 20).toISOString() },
      { id: "c", at: new Date(2026, 11, 11, 17, 42).toISOString() },
    ];
    const groups = groupByLocalDate(items, (i) => i.at);
    expect(groups.map((g) => [g.date, g.items.map((i) => i.id)])).toEqual([
      ["2026-12-12", ["a", "b"]],
      ["2026-12-11", ["c"]],
    ]);
  });
});

describe("numbers and paths", () => {
  it("adds thousands separators", () => {
    expect(formatNumber(12431)).toBe("12,431");
    expect(formatNumber(200000)).toBe("200,000");
    expect(formatNumber(1234567)).toBe("1,234,567");
    expect(formatNumber(0)).toBe("0");
    expect(formatNumber(NaN)).toBe("–");
  });
  it("shortens home directories", () => {
    expect(shortenHome("/Users/me/Projects/atlas")).toBe("~/Projects/atlas");
    expect(shortenHome("/home/me")).toBe("~");
    expect(shortenHome("/srv/atlas")).toBe("/srv/atlas");
  });
  it("strips URL schemes", () => {
    expect(stripScheme("http://127.0.0.1:8787/v1")).toBe("127.0.0.1:8787/v1");
  });
});
