import { describe, expect, it } from "vitest";
import { parseBlocks, parseInline } from "./markdown";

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
