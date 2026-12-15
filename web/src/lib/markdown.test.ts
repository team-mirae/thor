import { describe, expect, it } from "vitest";
import { parseBlocks, parseInline } from "./markdown";

const text = (v: string) => ({ t: "text", v });
const p = (v: string) => ({ t: "p", v: [text(v)] });
const item = (...v: unknown[]) => ({ task: null, v });

describe("markdown subset", () => {
  it("parses paragraphs, lists and code blocks", () => {
    const blocks = parseBlocks("atlas is **small**.\nIt has `3` crates.\n\n1. one\n2. two\n\n- a\n- b\n\n```rust\nfn main() {}\n```");
    expect(blocks.map((b) => b.t)).toEqual(["p", "ol", "ul", "code"]);
    expect(blocks[3]).toEqual({ t: "code", lang: "rust", v: "fn main() {}" });
  });
  it("treats an unclosed fence (mid-stream) as code", () => {
    expect(parseBlocks("```\nlet x")).toEqual([{ t: "code", lang: "", v: "let x" }]);
  });
  it("parses inline code and bold", () => {
    expect(parseInline("a `b` **c**")).toEqual([
      { t: "text", v: "a " },
      { t: "code", v: "b" },
      { t: "text", v: " " },
      { t: "bold", v: [{ t: "text", v: "c" }] },
    ]);
  });
});

describe("blocks", () => {
  it("keeps a fence indented under a list item inside that item", () => {
    const blocks = parseBlocks("1. Match:\n\n    ```rust\n    match x {\n        Ok(v) => v,\n    }\n    ```\n2. Next");
    expect(blocks).toEqual([
      {
        t: "ol",
        start: 1,
        items: [
          item(p("Match:"), { t: "code", lang: "rust", v: "match x {\n    Ok(v) => v,\n}" }),
          item(p("Next")),
        ],
      },
    ]);
  });
  it("closes a fence only on a fence of the same kind and length", () => {
    expect(parseBlocks("````md\n```rust\nx\n```\n````\nafter")).toEqual([
      { t: "code", lang: "md", v: "```rust\nx\n```" },
      p("after"),
    ]);
    expect(parseBlocks("~~~\n```\n~~~")).toEqual([{ t: "code", lang: "", v: "```" }]);
  });
  it("nests lists by indentation", () => {
    expect(parseBlocks("- a\n  - b\n    - c\n- d")).toEqual([
      {
        t: "ul",
        start: 1,
        items: [
          item(p("a"), { t: "ul", start: 1, items: [item(p("b"), { t: "ul", start: 1, items: [item(p("c"))] })] }),
          item(p("d")),
        ],
      },
    ]);
  });
  it("nests an unordered list under an ordered item and keeps the numbering", () => {
    const blocks = parseBlocks("1. one\n   - a\n   - b\n2. two\n\n5. five");
    expect(blocks).toEqual([
      {
        t: "ol",
        start: 1,
        items: [item(p("one"), { t: "ul", start: 1, items: [item(p("a")), item(p("b"))] }), item(p("two")), item(p("five"))],
      },
    ]);
    expect(parseBlocks("3. c\n4. d")[0]).toMatchObject({ t: "ol", start: 3 });
  });
  it("joins a wrapped item line and ends the list at unindented text", () => {
    expect(parseBlocks("- one\n  still one\n\nafter")).toEqual([
      { t: "ul", start: 1, items: [item(p("one still one"))] },
      p("after"),
    ]);
  });
  it("parses task items", () => {
    expect(parseBlocks("- [ ] todo\n- [x] done\n- plain")).toEqual([
      {
        t: "ul",
        start: 1,
        items: [{ task: false, v: [p("todo")] }, { task: true, v: [p("done")] }, item(p("plain"))],
      },
    ]);
  });
  it("parses a table with alignment and ragged rows", () => {
    expect(parseBlocks("| a | b | c |\n|:--|:-:|--:|\n| 1 | `x\\|y` |\n\nafter")).toEqual([
      {
        t: "table",
        align: ["left", "center", "right"],
        head: [[text("a")], [text("b")], [text("c")]],
        rows: [[[text("1")], [{ t: "code", v: "x|y" }], []]],
      },
      p("after"),
    ]);
  });
  it("leaves a pipe line without a delimiter row as text", () => {
    expect(parseBlocks("a | b\nc | d")).toEqual([p("a | b c | d")]);
    // The header has arrived but the delimiter row is still streaming in.
    expect(parseBlocks("| a | b |\n|--")).toEqual([p("| a | b | |--")]);
  });
  it("parses blockquotes with blocks inside", () => {
    expect(parseBlocks("> **Note**\n> - a\n\nafter")).toEqual([
      {
        t: "quote",
        v: [
          { t: "p", v: [{ t: "bold", v: [text("Note")] }] },
          { t: "ul", start: 1, items: [item(p("a"))] },
        ],
      },
      p("after"),
    ]);
  });
  it("parses rules, and bullets that only look like one", () => {
    expect(parseBlocks("a\n\n---\n\n***\n___").map((b) => b.t)).toEqual(["p", "hr", "hr", "hr"]);
    expect(parseBlocks("- - -")).toEqual([{ t: "hr" }]);
    expect(parseBlocks("* a").map((b) => b.t)).toEqual(["ul"]);
  });
  it("parses headings and needs a space after the hashes", () => {
    expect(parseBlocks("## Two ##\n#nope")).toEqual([{ t: "h", level: 2, v: [text("Two")] }, p("#nope")]);
  });
  it("does not start a list from a number that ends a sentence", () => {
    expect(parseBlocks("It shipped in\n2024. Then it grew.")).toEqual([p("It shipped in 2024. Then it grew.")]);
    expect(parseBlocks("Steps:\n1. one").map((b) => b.t)).toEqual(["p", "ol"]);
  });
  it("handles CRLF and tab indentation", () => {
    expect(parseBlocks("- a\r\n\t- b\r\n")).toEqual([
      { t: "ul", start: 1, items: [item(p("a"), { t: "ul", start: 1, items: [item(p("b"))] })] },
    ]);
  });
});

describe("inline", () => {
  it("parses italic, strike and nesting", () => {
    expect(parseInline("*a* _b_ ~~c~~ ***d***")).toEqual([
      { t: "em", v: [text("a")] },
      text(" "),
      { t: "em", v: [text("b")] },
      text(" "),
      { t: "del", v: [text("c")] },
      text(" "),
      { t: "bold", v: [{ t: "em", v: [text("d")] }] },
    ]);
    expect(parseInline("*a **b** c*")).toEqual([{ t: "em", v: [text("a "), { t: "bold", v: [text("b")] }, text(" c")] }]);
  });
  it("leaves arithmetic, snake_case and stray markers alone", () => {
    for (const s of ["2 * 3 * 4", "snake_case_name", "a ~ b", "**unclosed", "~5 min", "a * b"]) {
      expect(parseInline(s)).toEqual([text(s)]);
    }
  });
  it("keeps markers inside code spans literal", () => {
    expect(parseInline("`*a*` ``b ` c``")).toEqual([{ t: "code", v: "*a*" }, text(" "), { t: "code", v: "b ` c" }]);
    expect(parseInline("**a `**` b**")).toEqual([{ t: "bold", v: [text("a "), { t: "code", v: "**" }, text(" b")] }]);
  });
  it("unescapes punctuation", () => {
    expect(parseInline("\\*a\\* 1\\. C:\\dir")).toEqual([text("*a* 1. C:\\dir")]);
  });
  it("parses links, with parentheses in the target", () => {
    expect(parseInline("see [the *book*](https://doc.rust-lang.org/book/ \"Book\").")).toEqual([
      text("see "),
      { t: "link", href: "https://doc.rust-lang.org/book/", v: [text("the "), { t: "em", v: [text("book")] }] },
      text("."),
    ]);
    expect(parseInline("[x](https://en.wikipedia.org/wiki/Rust_(language))")).toEqual([
      { t: "link", href: "https://en.wikipedia.org/wiki/Rust_(language)", v: [text("x")] },
    ]);
  });
  it("links bare and bracketed URLs without the sentence punctuation", () => {
    expect(parseInline("(see https://a.dev/x_y.) and <https://b.dev>")).toEqual([
      text("(see "),
      { t: "link", href: "https://a.dev/x_y", v: [text("https://a.dev/x_y")] },
      text(".) and "),
      { t: "link", href: "https://b.dev", v: [text("https://b.dev")] },
    ]);
  });
  it("shows an image as a link to it", () => {
    expect(parseInline("![logo](https://a.dev/l.png)")).toEqual([
      { t: "link", href: "https://a.dev/l.png", v: [text("logo")] },
    ]);
  });
  it("refuses script and relative targets, keeping the source text", () => {
    for (const s of ["[x](javascript:alert(1))", "[x](data:text/html,hi)", "[x](/etc/passwd)", "[x](JaVaScRiPt:alert(1))"]) {
      expect(JSON.stringify(parseInline(s))).not.toContain('"link"');
    }
    expect(parseInline("[x](javascript:alert(1))")).toEqual([text("[x](javascript:alert(1))")]);
  });
  it("leaves an unfinished link (mid-stream) as text", () => {
    expect(parseInline("[the book](https://doc.rust-la")).toEqual([
      text("[the book]("),
      { t: "link", href: "https://doc.rust-la", v: [text("https://doc.rust-la")] },
    ]);
    expect(parseInline("[the bo")).toEqual([text("[the bo")]);
  });
});

describe("robustness", () => {
  it("never throws on any prefix of a document (streaming)", () => {
    const doc = [
      "# Title",
      "",
      "Intro with **bold**, *em*, ~~del~~, `code` and [a link](https://a.dev/x).",
      "",
      "1. one",
      "   - [ ] nested task",
      "",
      "    ```rust",
      "    fn main() {}",
      "    ```",
      "2. two",
      "",
      "> quote",
      "> > deeper",
      "",
      "| a | b |",
      "|---|--:|",
      "| 1 | 2 |",
      "",
      "---",
    ].join("\n");
    for (let n = 0; n <= doc.length; n++) expect(() => parseBlocks(doc.slice(0, n))).not.toThrow();
  });
  it("stays fast on pathological input", () => {
    const started = performance.now();
    parseBlocks("*".repeat(20000) + "a");
    parseBlocks("[".repeat(5000));
    parseBlocks("> ".repeat(2000) + "x");
    parseBlocks(Array.from({ length: 2000 }, (_, i) => " ".repeat(i % 40) + "- x").join("\n"));
    expect(performance.now() - started).toBeLessThan(2000);
  });
});
