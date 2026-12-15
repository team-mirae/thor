// @vitest-environment jsdom
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it } from "vitest";
import { Markdown } from "./Markdown";

(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

describe("Markdown", () => {
  let host: HTMLDivElement;
  let root: Root;
  beforeEach(() => {
    host = document.createElement("div");
    document.body.appendChild(host);
    root = createRoot(host);
  });
  afterEach(() => {
    act(() => root.unmount());
    host.remove();
  });

  const render = (text: string) => act(() => root.render(<Markdown text={text} />));

  it("renders headings below the page's own, sized by level", () => {
    render("# One\n\n### Three");
    const [one, three] = host.querySelectorAll(".md-h");
    expect([one.tagName, one.className, one.textContent]).toEqual(["H3", "md-h md-h1", "One"]);
    expect([three.tagName, three.className]).toEqual(["H5", "md-h md-h3"]);
  });

  it("renders a nested list with a code block inside its item", () => {
    render("1. Match:\n\n    ```rust\n    let x = 1;\n    ```\n   - sub\n2. Next");
    const items = host.querySelectorAll(":scope > ol > li");
    expect(items).toHaveLength(2);
    expect(items[0].querySelector("pre.md-pre")?.textContent).toBe("let x = 1;");
    expect(items[0].querySelector("ul > li")?.textContent).toBe("sub");
    // A tight item's text is not wrapped in a paragraph.
    expect(items[1].querySelector("p")).toBeNull();
  });

  it("renders task items as disabled checkboxes", () => {
    render("- [x] done\n- [ ] todo");
    const boxes = [...host.querySelectorAll<HTMLInputElement>("li.md-task input[type=checkbox]")];
    expect(boxes.map((b) => [b.checked, b.disabled])).toEqual([[true, true], [false, true]]);
    expect(host.querySelector("li.md-task")?.textContent).toBe("done");
  });

  it("renders a table with column headers and alignment", () => {
    render("| Type | Cost |\n|---|--:|\n| `Option` | 1 |");
    const table = host.querySelector(".table-scroll.md-table table");
    const head = [...(table?.querySelectorAll<HTMLElement>('th[scope="col"]') ?? [])];
    expect(head.map((h) => h.textContent)).toEqual(["Type", "Cost"]);
    expect(head[1].style.textAlign).toBe("right");
    const cells = [...(table?.querySelectorAll<HTMLElement>("tbody td") ?? [])];
    expect(cells[0].querySelector("code")?.textContent).toBe("Option");
    expect(cells[1].style.textAlign).toBe("right");
  });

  it("renders quotes, rules and inline marks", () => {
    render("> *soft* ~~old~~\n\n---");
    expect(host.querySelector("blockquote em")?.textContent).toBe("soft");
    expect(host.querySelector("blockquote del")?.textContent).toBe("old");
    expect(host.querySelector("hr")).not.toBeNull();
  });

  it("opens links in a new tab and never renders a script target or raw HTML", () => {
    render('[book](https://doc.rust-lang.org/book/) [bad](javascript:alert(1)) <img src=x onerror="alert(1)">');
    const links = [...host.querySelectorAll("a")];
    expect(links).toHaveLength(1);
    expect([links[0].getAttribute("href"), links[0].target, links[0].rel]).toEqual([
      "https://doc.rust-lang.org/book/",
      "_blank",
      "noreferrer noopener",
    ]);
    expect(host.querySelector("img")).toBeNull();
    expect(host.textContent).toContain("[bad](javascript:alert(1))");
  });
});
