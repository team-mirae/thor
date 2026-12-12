import { Fragment, useMemo, type ReactNode } from "react";
import { parseBlocks, type Inline } from "../lib/markdown";

function renderInline(nodes: Inline[]): ReactNode {
  return nodes.map((n, i) => {
    if (n.t === "text") return <Fragment key={i}>{n.v}</Fragment>;
    if (n.t === "code") return <code key={i}>{n.v}</code>;
    return <b key={i}>{renderInline(n.v)}</b>;
  });
}

export function Markdown({ text }: { text: string }) {
  const blocks = useMemo(() => parseBlocks(text), [text]);
  return (
    <>
      {blocks.map((b, i) => {
        switch (b.t) {
          case "p":
            return <p key={i}>{renderInline(b.v)}</p>;
          case "h":
            return (
              <p key={i} className="md-h">
                <b>{renderInline(b.v)}</b>
              </p>
            );
          case "code":
            return (
              <pre key={i} className="md-pre" data-lang={b.lang || undefined}>
                <code>{b.v}</code>
              </pre>
            );
          case "ul":
            return (
              <ul key={i}>
                {b.items.map((it, j) => (
                  <li key={j}>{renderInline(it)}</li>
                ))}
              </ul>
            );
          case "ol":
            return (
              <ol key={i} start={b.start === 1 ? undefined : b.start}>
                {b.items.map((it, j) => (
                  <li key={j}>{renderInline(it)}</li>
                ))}
              </ol>
            );
        }
      })}
    </>
  );
}
