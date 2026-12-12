import { describe, expect, it } from "vitest";
import { fieldsOf, initialValues, toContent, type Values } from "./question";

const schema = {
  type: "object",
  properties: {
    note: { type: "string", title: "Note" },
    repo: { type: "string", title: "Repository", description: "owner/name" },
    seats: { type: "integer", default: 2 },
    ok: { type: "boolean", default: true },
    view: { type: "string", oneOf: [{ const: "sea", title: "Sea view" }, { const: "city", title: "City view" }] },
    tags: { type: "array", items: { type: "string", enum: ["a", "b", "c"] } },
    mail: { type: "string", format: "email" },
  },
  required: ["repo", "view"],
};

describe("fieldsOf", () => {
  it("reads a flat schema, required fields first", () => {
    const fields = fieldsOf(schema);
    expect(fields.map((f) => f.name).slice(0, 2)).toEqual(["repo", "view"]);
    const by = Object.fromEntries(fields.map((f) => [f.name, f]));
    expect(by.repo).toMatchObject({ kind: "text", title: "Repository", description: "owner/name", required: true });
    expect(by.seats).toMatchObject({ kind: "integer", title: "seats", required: false });
    expect(by.ok.kind).toBe("boolean");
    expect(by.view.kind).toBe("choice");
    expect(by.view.choices).toEqual([
      { value: "sea", label: "Sea view" },
      { value: "city", label: "City view" },
    ]);
    expect(by.tags.kind).toBe("choices");
    expect(by.tags.choices.map((c) => c.value)).toEqual(["a", "b", "c"]);
    expect(by.mail.input).toBe("email");
  });

  it("has no fields without a schema", () => {
    expect(fieldsOf(undefined)).toEqual([]);
    expect(fieldsOf({})).toEqual([]);
  });
});

describe("toContent", () => {
  it("starts from the defaults and sends each field in its own type", () => {
    const fields = fieldsOf(schema);
    const values: Values = { ...initialValues(fields), repo: " team-mirae/thor ", tags: ["a", "c"], seats: "3" };
    expect(values.ok).toBe(true);
    expect(values.view).toBe("sea");
    expect(toContent(fields, values)).toEqual({
      content: { repo: "team-mirae/thor", view: "sea", seats: 3, ok: true, tags: ["a", "c"] },
    });
  });

  it("names the first required field left empty", () => {
    const fields = fieldsOf(schema);
    expect(toContent(fields, initialValues(fields))).toEqual({ missing: "Repository" });
  });

  it("refuses a number that is not one", () => {
    const fields = fieldsOf(schema);
    const values = { ...initialValues(fields), repo: "x" };
    expect(toContent(fields, { ...values, seats: "2.5" })).toEqual({ missing: "seats" });
    expect(toContent(fields, { ...values, seats: "many" })).toEqual({ missing: "seats" });
  });
});
