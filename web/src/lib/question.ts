// The form a tool's question asks for (an `elicitation` event with mode
// `form`): a flat JSON Schema of strings, numbers, booleans and choices.

export interface Choice {
  value: string;
  label: string;
}

export interface Field {
  name: string;
  title: string;
  description?: string;
  required: boolean;
  kind: "text" | "number" | "integer" | "boolean" | "choice" | "choices";
  /** The HTML input type of a text field. */
  input: "text" | "email" | "url" | "date" | "datetime-local";
  choices: Choice[];
  default?: unknown;
}

export type Values = Record<string, string | boolean | string[]>;

type Json = Record<string, unknown>;

const isObject = (v: unknown): v is Json => typeof v === "object" && v !== null && !Array.isArray(v);

function choicesOf(prop: Json): Choice[] {
  const of = prop.type === "array" && isObject(prop.items) ? prop.items : prop;
  if (Array.isArray(of.enum)) {
    const names = Array.isArray(of.enumNames) ? of.enumNames : [];
    return of.enum
      .filter((v): v is string => typeof v === "string")
      .map((value, i) => ({ value, label: typeof names[i] === "string" ? (names[i] as string) : value }));
  }
  const out: Choice[] = [];
  for (const key of ["oneOf", "anyOf"]) {
    const list = of[key];
    if (!Array.isArray(list)) continue;
    for (const c of list) {
      if (isObject(c) && typeof c.const === "string") {
        out.push({ value: c.const, label: typeof c.title === "string" ? c.title : c.const });
      }
    }
  }
  return out;
}

const INPUTS: Record<string, Field["input"]> = {
  email: "email",
  uri: "url",
  date: "date",
  "date-time": "datetime-local",
};

/** The fields of a form schema, required ones first. */
export function fieldsOf(schema: Json | undefined): Field[] {
  const props = isObject(schema?.properties) ? schema.properties : {};
  const required = Array.isArray(schema?.required) ? schema.required : [];
  const fields = Object.entries(props).map(([name, raw]): Field => {
    const prop = isObject(raw) ? raw : {};
    const choices = choicesOf(prop);
    const kind: Field["kind"] =
      prop.type === "boolean"
        ? "boolean"
        : prop.type === "array"
          ? "choices"
          : choices.length > 0
            ? "choice"
            : prop.type === "integer"
              ? "integer"
              : prop.type === "number"
                ? "number"
                : "text";
    return {
      name,
      title: typeof prop.title === "string" && prop.title ? prop.title : name,
      description: typeof prop.description === "string" ? prop.description : undefined,
      required: required.includes(name),
      kind,
      input: INPUTS[typeof prop.format === "string" ? prop.format : ""] ?? "text",
      choices,
      default: prop.default,
    };
  });
  return [...fields.filter((f) => f.required), ...fields.filter((f) => !f.required)];
}

/** What each field shows before the user touches it: its default, else empty. */
export function initialValues(fields: Field[]): Values {
  const out: Values = {};
  for (const f of fields) {
    const d = f.default;
    if (f.kind === "boolean") out[f.name] = d === true;
    else if (f.kind === "choices") out[f.name] = Array.isArray(d) ? d.filter((v): v is string => typeof v === "string") : [];
    else if (f.kind === "choice")
      out[f.name] = typeof d === "string" ? d : f.required && f.choices.length > 0 ? f.choices[0].value : "";
    else out[f.name] = typeof d === "string" || typeof d === "number" ? String(d) : "";
  }
  return out;
}

/**
 * The answer to send: each field as the type its schema asks for. Optional
 * fields left empty are left out; a required one left empty is `missing`.
 */
export function toContent(fields: Field[], values: Values): { content: Json } | { missing: string } {
  const content: Json = {};
  for (const f of fields) {
    const v = values[f.name];
    if (f.kind === "boolean") {
      content[f.name] = v === true;
      continue;
    }
    if (f.kind === "choices") {
      const picked = Array.isArray(v) ? v : [];
      if (picked.length === 0 && f.required) return { missing: f.title };
      if (picked.length > 0 || f.required) content[f.name] = picked;
      continue;
    }
    const text = typeof v === "string" ? v.trim() : "";
    if (text === "") {
      if (f.required) return { missing: f.title };
      continue;
    }
    if (f.kind === "number" || f.kind === "integer") {
      const n = Number(text);
      if (!Number.isFinite(n) || (f.kind === "integer" && !Number.isInteger(n))) return { missing: f.title };
      content[f.name] = n;
    } else {
      content[f.name] = text;
    }
  }
  return { content };
}
