import { Fragment, useMemo, type ReactNode } from "react";
import { parseBlocks, type Block, type Inline, type Item } from "../lib/markdown";

function renderInline(nodes: Inline[]): ReactNode {
  return nodes.map((n, i) => {
    switch (n.t) {
      case "text":
        return <Fragment key={i}>{n.v}</Fragment>;
      case "code":
        return <code key={i}>{n.v}</code>;
      case "bold":
        return <b key={i}>{renderInline(n.v)}</b>;
      case "em":
        return <em key={i}>{renderInline(n.v)}</em>;
      case "del":
        return <del key={i}>{renderInline(n.v)}</del>;
      case "link":
        return (
          <a key={i} href={n.href} target="_blank" rel="noreferrer noopener">
            {renderInline(n.v)}
          </a>
        );
    }
  });
}

/** An item's opening paragraph sits on the marker's line, without a <p> of its own. */
function renderItem(item: Item, key: number): ReactNode {
  const [first, ...rest] = item.v;
  const body =
    first?.t === "p" ? (
      <>
        {renderInline(first.v)}
        {renderBlocks(rest)}
      </>
    ) : (
      renderBlocks(item.v)
    );
  if (item.task === null) return <li key={key}>{body}</li>;
  return (
    <li key={key} className="md-task">
      <input type="checkbox" checked={item.task} disabled readOnly />
      <div>{body}</div>
    </li>
  );
}

// Message headings start below the page's own h1 and h2.
const HEADING = ["h3", "h4", "h5", "h6", "h6", "h6"] as const;

function renderBlocks(blocks: Block[]): ReactNode {
  return blocks.map((b, i) => {
    switch (b.t) {
      case "p":
        return <p key={i}>{renderInline(b.v)}</p>;
      case "h": {
        const Tag = HEADING[b.level - 1];
        return (
          <Tag key={i} className={`md-h md-h${Math.min(b.level, 4)}`}>
            {renderInline(b.v)}
          </Tag>
        );
      }
      case "code":
        return (
          <pre key={i} className="md-pre" data-lang={b.lang || undefined}>
            <code>{b.v}</code>
          </pre>
        );
      case "ul":
        return <ul key={i}>{b.items.map(renderItem)}</ul>;
      case "ol":
        return (
          <ol key={i} start={b.start === 1 ? undefined : b.start}>
            {b.items.map(renderItem)}
          </ol>
        );
      case "quote":
        return <blockquote key={i}>{renderBlocks(b.v)}</blockquote>;
      case "hr":
        return <hr key={i} />;
      case "table":
        return (
          <div key={i} className="table-scroll md-table">
            <table>
              <thead>
                <tr>
                  {b.head.map((cell, c) => (
                    <th key={c} scope="col" style={{ textAlign: b.align[c] ?? undefined }}>
                      {renderInline(cell)}
                    </th>
                  ))}
                </tr>
              </thead>
              <tbody>
                {b.rows.map((row, r) => (
                  <tr key={r}>
                    {row.map((cell, c) => (
                      <td key={c} style={{ textAlign: b.align[c] ?? undefined }}>
                        {renderInline(cell)}
                      </td>
                    ))}
                  </tr>
                ))}
              </tbody>
            </table>
          </div>
        );
    }
  });
}

export function Markdown({ text }: { text: string }) {
  const blocks = useMemo(() => parseBlocks(text), [text]);
  return <>{renderBlocks(blocks)}</>;
}
