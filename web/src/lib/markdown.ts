// A deliberately small markdown subset for assistant text:
// paragraphs, headings, fenced code blocks, ordered and unordered lists,
// inline `code` and **bold**. Unclosed fences (mid-stream) render as code.

export type Inline =
  | { t: "text"; v: string }
  | { t: "code"; v: string }
  | { t: "bold"; v: Inline[] };

export type Block =
  | { t: "p"; v: Inline[] }
  | { t: "h"; level: number; v: Inline[] }
  | { t: "code"; lang: string; v: string }
  | { t: "ul" | "ol"; items: Inline[][]; start: number };

const FENCE = /^\s{0,3}(```|~~~)\s*([\w+-]*)\s*$/;
const UL = /^\s{0,3}[-*+]\s+(.*)$/;
const OL = /^\s{0,3}(\d{1,9})[.)]\s+(.*)$/;
const H = /^\s{0,3}(#{1,6})\s+(.*?)\s*#*\s*$/;

export function parseBlocks(src: string): Block[] {
  const lines = src.replace(/\r\n?/g, "\n").split("\n");
  const out: Block[] = [];
  let para: string[] = [];
  const flush = () => {
    if (para.length) out.push({ t: "p", v: parseInline(para.join(" ")) });
    para = [];
  };

  for (let i = 0; i < lines.length; i++) {
    const line = lines[i];
    const fence = FENCE.exec(line);
    if (fence) {
      flush();
      const body: string[] = [];
      i++;
      while (i < lines.length && !new RegExp(`^\\s{0,3}${fence[1]}\\s*$`).test(lines[i])) {
        body.push(lines[i]);
        i++;
      }
      out.push({ t: "code", lang: fence[2], v: body.join("\n") });
      continue;
    }
    if (!line.trim()) {
      flush();
      continue;
    }
    const h = H.exec(line);
    if (h) {
      flush();
      out.push({ t: "h", level: h[1].length, v: parseInline(h[2]) });
      continue;
    }
    const ul = UL.exec(line);
    const ol = OL.exec(line);
    if (ul || ol) {
      flush();
      const kind = ul ? "ul" : "ol";
      const start = ol ? Number(ol[1]) : 1;
      const items: string[] = [];
      while (i < lines.length) {
        const m = kind === "ul" ? UL.exec(lines[i]) : OL.exec(lines[i]);
        if (m) {
          items.push(kind === "ul" ? m[1] : m[2]);
        } else if (items.length && /^\s{2,}\S/.test(lines[i])) {
          items[items.length - 1] += " " + lines[i].trim(); // continuation line
        } else break;
        i++;
      }
      i--;
      out.push({ t: kind, start, items: items.map(parseInline) });
      continue;
    }
    para.push(line.trim());
  }
  flush();
  return out;
}

export function parseInline(src: string): Inline[] {
  const out: Inline[] = [];
  let text = "";
  const pushText = () => {
    if (text) out.push({ t: "text", v: text });
    text = "";
  };
  let i = 0;
  while (i < src.length) {
    const ch = src[i];
    if (ch === "`") {
      let ticks = 1;
      while (src[i + ticks] === "`") ticks++;
      const fence = "`".repeat(ticks);
      const end = src.indexOf(fence, i + ticks);
      if (end > -1) {
        pushText();
        out.push({ t: "code", v: src.slice(i + ticks, end).replace(/^ (.*) $/, "$1") });
        i = end + ticks;
        continue;
      }
      text += fence;
      i += ticks;
      continue;
    }
    if (ch === "*" && src[i + 1] === "*") {
      const end = src.indexOf("**", i + 2);
      if (end > i + 2) {
        pushText();
        out.push({ t: "bold", v: parseInline(src.slice(i + 2, end)) });
        i = end + 2;
        continue;
      }
    }
    text += ch;
    i++;
  }
  pushText();
  return out;
}
