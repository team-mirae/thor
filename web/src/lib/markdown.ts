// A small markdown subset for assistant text.
// Blocks: paragraphs, headings, fenced code, nested ordered/unordered/task
// lists, tables, blockquotes and rules. Inline: `code`, **bold**, *italic*,
// ~~strike~~ and links. Unclosed fences (mid-stream) render as code.
// No raw HTML and no images: an image is shown as a link to it.

export type Inline =
  | { t: "text"; v: string }
  | { t: "code"; v: string }
  | { t: "bold" | "em" | "del"; v: Inline[] }
  | { t: "link"; href: string; v: Inline[] };

export type Align = "left" | "center" | "right" | null;

/** `task` is null for a plain item, else whether the box is ticked. */
export type Item = { task: boolean | null; v: Block[] };

export type Block =
  | { t: "p"; v: Inline[] }
  | { t: "h"; level: number; v: Inline[] }
  | { t: "code"; lang: string; v: string }
  | { t: "ul" | "ol"; items: Item[]; start: number }
  | { t: "quote"; v: Block[] }
  | { t: "table"; align: Align[]; head: Inline[][]; rows: Inline[][][] }
  | { t: "hr" };

const FENCE = /^(\s*)(`{3,}|~{3,})\s*([^\s`]*)[^`]*$/;
const HR = /^\s*([-*_])(?:\s*\1){2,}\s*$/;
const H = /^\s{0,3}(#{1,6})\s+(.*?)(?:\s+#+)?\s*$/;
const QUOTE = /^\s{0,3}>\s?(.*)$/;
const UL = /^(\s*)[-*+](?:(\s+)(.*))?$/;
const OL = /^(\s*)(\d{1,9})[.)](?:(\s+)(.*))?$/;
const TASK = /^\[([ xX])\](?:\s+(.*))?$/;

const indentOf = (s: string) => s.length - s.trimStart().length;
const dedent = (s: string, n: number) => s.slice(Math.min(indentOf(s), n));

export function parseBlocks(src: string): Block[] {
  const lines = src
    .replace(/\r\n?/g, "\n")
    .split("\n")
    .map((l) => l.replace(/^[ \t]+/, (ws) => ws.replace(/\t/g, "    ")));
  return parseLines(lines);
}

function parseLines(lines: string[]): Block[] {
  const out: Block[] = [];
  let para: string[] = [];
  const flush = () => {
    if (para.length) out.push({ t: "p", v: parseInline(para.join(" ")) });
    para = [];
  };

  let i = 0;
  while (i < lines.length) {
    const line = lines[i];
    if (!line.trim()) {
      flush();
      i++;
      continue;
    }

    const fence = FENCE.exec(line);
    if (fence) {
      flush();
      const [, pad, mark, lang] = fence;
      const close = new RegExp(`^\\s*${mark[0]}{${mark.length},}\\s*$`);
      const body: string[] = [];
      i++;
      while (i < lines.length && !close.test(lines[i])) {
        body.push(dedent(lines[i], pad.length));
        i++;
      }
      i++; // the closing fence, if it has arrived
      out.push({ t: "code", lang, v: body.join("\n") });
      continue;
    }

    if (HR.test(line)) {
      flush();
      out.push({ t: "hr" });
      i++;
      continue;
    }

    const h = H.exec(line);
    if (h) {
      flush();
      out.push({ t: "h", level: h[1].length, v: parseInline(h[2]) });
      i++;
      continue;
    }

    if (QUOTE.test(line)) {
      flush();
      const inner: string[] = [];
      for (let m = QUOTE.exec(lines[i]); m; m = i < lines.length ? QUOTE.exec(lines[i]) : null) {
        inner.push(m[1]);
        i++;
      }
      out.push({ t: "quote", v: parseLines(inner) });
      continue;
    }

    // A table is a row of cells followed by a |---|---| line of the same width.
    if (line.includes("|") && i + 1 < lines.length) {
      const align = delimRow(lines[i + 1]);
      const head = splitRow(line);
      if (align && align.length === head.length) {
        flush();
        const rows: Inline[][][] = [];
        i += 2;
        while (i < lines.length && lines[i].trim() && lines[i].includes("|")) {
          const cells = splitRow(lines[i]);
          rows.push(head.map((_, c) => parseInline(cells[c] ?? "")));
          i++;
        }
        out.push({ t: "table", align, head: head.map((c) => parseInline(c)), rows });
        continue;
      }
    }

    // Mid-paragraph, only "1." may open an ordered list ("2024. It was…" is prose).
    const marker = listMarker(line);
    if (marker && !(para.length && marker.kind === "ol" && marker.start !== 1)) {
      flush();
      const [list, next] = parseList(lines, i, marker);
      out.push(list);
      i = next;
      continue;
    }

    para.push(line.trim());
    i++;
  }
  flush();
  return out;
}

type Marker = { kind: "ul" | "ol"; indent: number; offset: number; start: number; rest: string };

function listMarker(line: string): Marker | null {
  const ul = UL.exec(line);
  const ol = ul ? null : OL.exec(line);
  if (!ul && !ol) return null;
  const indent = (ul ?? ol)![1].length;
  const width = ul ? 1 : ol![2].length + 1;
  const gap = (ul ? ul[2] : ol![3]) ?? " ";
  return {
    kind: ul ? "ul" : "ol",
    indent,
    // Where the item's text starts: later lines of the item lose this much indent.
    offset: indent + width + (gap.length > 4 ? 1 : gap.length),
    start: ol ? Number(ol[2]) : 1,
    rest: (ul ? ul[3] : ol![4]) ?? "",
  };
}

function parseList(lines: string[], from: number, first: Marker): [Block, number] {
  const sibling = (line: string) => {
    const m = listMarker(line);
    return m && m.kind === first.kind && m.indent < first.indent + 2 ? m : null;
  };
  const nested = (line: string) => indentOf(line) >= first.indent + 2;

  const items: Item[] = [];
  let cur: string[] = [];
  let offset = first.offset;
  let i = from;
  while (i < lines.length) {
    const line = lines[i];
    if (!line.trim()) {
      // A blank line stays in the list only if what follows still belongs to it.
      let j = i + 1;
      while (j < lines.length && !lines[j].trim()) j++;
      if (j === lines.length || !(sibling(lines[j]) || nested(lines[j]))) break;
      cur.push("");
      i++;
      continue;
    }
    const m = sibling(line);
    if (m) {
      if (i > from) items.push(toItem(cur));
      cur = [m.rest];
      offset = m.offset;
    } else if (nested(line)) {
      cur.push(dedent(line, offset));
    } else break;
    i++;
  }
  items.push(toItem(cur));
  return [{ t: first.kind, start: first.start, items }, i];
}

function toItem(lines: string[]): Item {
  const task = TASK.exec(lines[0]);
  if (!task) return { task: null, v: parseLines(lines) };
  return { task: task[1] !== " ", v: parseLines([task[2] ?? "", ...lines.slice(1)]) };
}

function splitRow(line: string): string[] {
  const s = line.trim();
  const cells: string[] = [];
  let cell = "";
  for (let i = 0; i < s.length; i++) {
    if (s[i] === "\\" && s[i + 1] === "|") {
      cell += "|";
      i++;
    } else if (s[i] === "|") {
      cells.push(cell);
      cell = "";
    } else cell += s[i];
  }
  cells.push(cell);
  if (s.startsWith("|")) cells.shift();
  if (cells.length && !cells[cells.length - 1].trim()) cells.pop();
  return cells.map((c) => c.trim());
}

function delimRow(line: string): Align[] | null {
  if (!/^[\s|:-]+$/.test(line) || !line.includes("-")) return null;
  const cells = splitRow(line);
  if (!cells.length || !cells.every((c) => /^:?-+:?$/.test(c))) return null;
  return cells.map((c) => {
    const left = c.startsWith(":");
    const right = c.endsWith(":");
    return left && right ? "center" : right ? "right" : left ? "left" : null;
  });
}

const PUNCT = /[!-/:-@[-`{-~]/;
const WORD = /[\p{L}\p{N}]/u;
const URL = /https?:\/\/[^\s<>`]+/y;
const ANGLE_URL = /<(https?:\/\/[^\s<>]+)>/y;

/** `links: false` inside a link's own label, so anchors never nest. */
export function parseInline(src: string, links = true): Inline[] {
  const out: Inline[] = [];
  let text = "";
  let i = 0;
  const push = (node: Inline, next: number) => {
    if (text) out.push({ t: "text", v: text });
    text = "";
    out.push(node);
    i = next;
  };

  while (i < src.length) {
    const ch = src[i];

    if (ch === "\\" && i + 1 < src.length && PUNCT.test(src[i + 1])) {
      text += src[i + 1];
      i += 2;
      continue;
    }

    if (ch === "`") {
      const span = codeSpan(src, i);
      if (span) {
        push({ t: "code", v: span.v }, span.end);
        continue;
      }
    }

    if (ch === "*" || ch === "_" || ch === "~") {
      let run = 1;
      while (src[i + run] === ch) run++;
      const n = run >= 2 ? 2 : 1;
      const after = src[i + n];
      // snake_case is not emphasis; a lone ~ is not a strike.
      const opens =
        after !== undefined &&
        !/\s/.test(after) &&
        !(ch === "_" && i > 0 && WORD.test(src[i - 1])) &&
        !(ch === "~" && n === 1);
      const end = opens ? findClose(src, i + n, ch, n) : -1;
      if (end > -1) {
        const t = ch === "~" ? "del" : n === 2 ? "bold" : "em";
        push({ t, v: parseInline(src.slice(i + n, end), links) }, end + n);
        continue;
      }
      text += src.slice(i, i + run);
      i += run;
      continue;
    }

    if (links && (ch === "[" || (ch === "!" && src[i + 1] === "["))) {
      const link = linkAt(src, ch === "!" ? i + 1 : i);
      if (link) {
        push({ t: "link", href: link.href, v: parseInline(link.label || link.href, false) }, link.end);
        continue;
      }
    }

    if (links && ch === "<") {
      ANGLE_URL.lastIndex = i;
      const m = ANGLE_URL.exec(src);
      if (m) {
        push({ t: "link", href: m[1], v: [{ t: "text", v: m[1] }] }, i + m[0].length);
        continue;
      }
    }

    if (links && ch === "h" && src.startsWith("http", i) && !(i > 0 && WORD.test(src[i - 1]))) {
      URL.lastIndex = i;
      const m = URL.exec(src);
      const url = m ? trimUrl(m[0]) : "";
      if (/^https?:\/\/./.test(url)) {
        push({ t: "link", href: url, v: [{ t: "text", v: url }] }, i + url.length);
        continue;
      }
    }

    text += ch;
    i++;
  }
  if (text) out.push({ t: "text", v: text });
  return out;
}

function codeSpan(src: string, i: number): { v: string; end: number } | null {
  let ticks = 1;
  while (src[i + ticks] === "`") ticks++;
  const close = src.indexOf("`".repeat(ticks), i + ticks);
  if (close < 0) return null;
  return { v: src.slice(i + ticks, close).replace(/^ (.*) $/, "$1"), end: close + ticks };
}

/** Index of the closing run of `n` × `ch`, skipping escapes and code spans. */
function findClose(src: string, from: number, ch: string, n: number): number {
  let j = from;
  while (j < src.length) {
    const c = src[j];
    if (c === "\\") {
      j += 2;
      continue;
    }
    if (c === "`") {
      const span = codeSpan(src, j);
      if (span) {
        j = span.end;
        continue;
      }
    }
    if (c === ch) {
      let run = 1;
      while (src[j + run] === ch) run++;
      // A single marker passes over the ** of bold nested inside it.
      const fits = n === 2 ? run >= 2 : run !== 2;
      const tail = src[j + run];
      const midWord = ch === "_" && tail !== undefined && WORD.test(tail);
      if (fits && j > from && !/\s/.test(src[j - 1]) && !midWord) return j + run - n;
      j += run;
      continue;
    }
    j++;
  }
  return -1;
}

/** `[label](href "title")` starting at `[`. Only http(s) and mailto become links. */
function linkAt(src: string, open: number): { label: string; href: string; end: number } | null {
  const close = matching(src, open, "[", "]");
  if (close < 0 || src[close + 1] !== "(") return null;
  const paren = matching(src, close + 1, "(", ")");
  if (paren < 0) return null;
  const dest = /^(?:<([^>]*)>|(\S*))(?:\s+(?:"[^"]*"|'[^']*'))?$/.exec(src.slice(close + 2, paren).trim());
  const href = dest ? (dest[1] ?? dest[2]) : "";
  if (!/^(?:https?:\/\/|mailto:)\S/i.test(href)) return null;
  return { label: src.slice(open + 1, close), href, end: paren + 1 };
}

function matching(src: string, open: number, l: string, r: string): number {
  let depth = 0;
  for (let j = open; j < src.length; j++) {
    const c = src[j];
    if (c === "\\") j++;
    else if (c === "`") {
      const span = codeSpan(src, j);
      if (span) j = span.end - 1;
    } else if (c === l) depth++;
    else if (c === r && --depth === 0) return j;
  }
  return -1;
}

/** Drop sentence punctuation that trails a bare URL, and a `)` it never opened. */
function trimUrl(url: string): string {
  for (;;) {
    const last = url[url.length - 1];
    const stray = last === ")" && url.split(")").length > url.split("(").length;
    if (!stray && !/[.,;:!?'"*_~\]]/.test(last ?? "")) return url;
    url = url.slice(0, -1);
  }
}
