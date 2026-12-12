// @vitest-environment jsdom
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { SettingsProvider } from "../lib/settings";
import { QuestionCard, type QuestionCardProps } from "./QuestionCard";

(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

const schema = {
  type: "object",
  properties: { repo: { type: "string", title: "Repository" }, ok: { type: "boolean" } },
  required: ["repo"],
};

describe("QuestionCard", () => {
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

  function render(props: Partial<QuestionCardProps> & Pick<QuestionCardProps, "onAnswer">) {
    act(() => {
      root.render(
        <SettingsProvider>
          <QuestionCard source="mcp github" message="Which repo?" mode="form" schema={schema} {...props} />
        </SettingsProvider>,
      );
    });
  }

  const type = (el: HTMLInputElement, text: string) => {
    const set = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")?.set;
    act(() => {
      set?.call(el, text);
      el.dispatchEvent(new Event("input", { bubbles: true }));
    });
  };
  const submit = async () => {
    await act(async () => {
      host.querySelector("form")?.dispatchEvent(new Event("submit", { bubbles: true, cancelable: true }));
    });
  };

  it("sends the filled form as an accept", async () => {
    const onAnswer = vi.fn(() => Promise.resolve());
    render({ onAnswer });
    expect(host.textContent).toContain("Which repo?");
    type(host.querySelector<HTMLInputElement>("#q-repo")!, "team-mirae/thor");
    act(() => host.querySelector<HTMLInputElement>("#q-ok")!.click());
    await submit();
    expect(onAnswer).toHaveBeenCalledWith("accept", { repo: "team-mirae/thor", ok: true });
  });

  it("does not send while a required field is empty", async () => {
    const onAnswer = vi.fn(() => Promise.resolve());
    render({ onAnswer });
    await submit();
    expect(onAnswer).not.toHaveBeenCalled();
    expect(host.querySelector('[role="alert"]')?.textContent).toContain("Repository");
  });

  it("declines without content", async () => {
    const onAnswer = vi.fn(() => Promise.resolve());
    render({ onAnswer });
    await act(async () => host.querySelector<HTMLButtonElement>('.btns button[type="button"]')!.click());
    expect(onAnswer).toHaveBeenCalledWith("decline", undefined);
  });

  it("shows the link of a url question and accepts with nothing to fill in", async () => {
    const onAnswer = vi.fn(() => Promise.resolve());
    render({ onAnswer, mode: "url", schema: undefined, url: "https://example.com/login" });
    expect(host.querySelector("a")?.getAttribute("href")).toBe("https://example.com/login");
    expect(host.querySelector("input")).toBeNull();
    await submit();
    expect(onAnswer).toHaveBeenCalledWith("accept", undefined);
  });

  it("offers nothing once answered, expired or read-only", () => {
    const onAnswer = vi.fn(() => Promise.resolve());
    for (const props of [{ action: "accept" as const }, { expired: true }]) {
      render({ onAnswer, ...props });
      expect(host.querySelector("form")).toBeNull();
    }
    render({ onAnswer, readOnly: true });
    expect([...host.querySelectorAll("button")].every((b) => b.disabled)).toBe(true);
  });
});
