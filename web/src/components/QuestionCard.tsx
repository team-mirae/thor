import { useState } from "react";
import type { ElicitAction } from "../api/types";
import { errorMessage } from "../api/client";
import { type Field, fieldsOf, initialValues, toContent } from "../lib/question";
import { useT } from "../lib/settings";
import { InlineError } from "./Status";

export interface QuestionCardProps {
  /** Who asks, e.g. `mcp github`. */
  source: string;
  message: string;
  mode: "form" | "url";
  schema?: Record<string, unknown>;
  url?: string;
  action?: ElicitAction;
  /** The turn ended without an answer. */
  expired?: boolean;
  /** Another client holds the session: the form is disabled. */
  readOnly?: boolean;
  onAnswer: (action: ElicitAction, content?: Record<string, unknown>) => Promise<void>;
}

function FieldInput(props: {
  id: string;
  field: Field;
  value: string | boolean | string[];
  disabled: boolean;
  onChange: (v: string | boolean | string[]) => void;
}) {
  const { id, field, value, disabled, onChange } = props;
  switch (field.kind) {
    case "boolean":
      return (
        <input
          id={id}
          type="checkbox"
          checked={value === true}
          disabled={disabled}
          onChange={(e) => onChange(e.target.checked)}
        />
      );
    case "choice":
      return (
        <select id={id} value={value as string} disabled={disabled} onChange={(e) => onChange(e.target.value)}>
          {!field.required && <option value="" />}
          {field.choices.map((c) => (
            <option key={c.value} value={c.value}>
              {c.label}
            </option>
          ))}
        </select>
      );
    case "choices": {
      const picked = value as string[];
      return (
        <span className="q-many" id={id} role="group">
          {field.choices.map((c) => (
            <label key={c.value}>
              <input
                type="checkbox"
                checked={picked.includes(c.value)}
                disabled={disabled}
                onChange={(e) =>
                  onChange(e.target.checked ? [...picked, c.value] : picked.filter((v) => v !== c.value))
                }
              />{" "}
              {c.label}
            </label>
          ))}
        </span>
      );
    }
    default:
      return (
        <input
          id={id}
          type={field.kind === "number" || field.kind === "integer" ? "number" : field.input}
          step={field.kind === "integer" ? 1 : field.kind === "number" ? "any" : undefined}
          value={value as string}
          required={field.required}
          disabled={disabled}
          onChange={(e) => onChange(e.target.value)}
        />
      );
  }
}

export function QuestionCard(props: QuestionCardProps) {
  const { source, message, mode, schema, url, action, expired, readOnly, onAnswer } = props;
  const t = useT();
  const fields = fieldsOf(schema);
  const [values, setValues] = useState(() => initialValues(fields));
  const [sending, setSending] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const closed = !!action || !!expired;
  const disabled = sending || !!readOnly;

  const answer = async (a: ElicitAction) => {
    if (sending || closed || readOnly) return;
    let content: Record<string, unknown> | undefined;
    if (a === "accept" && mode === "form") {
      const made = toContent(fields, values);
      if ("missing" in made) {
        setError(t("ask.missing", { field: made.missing }));
        return;
      }
      content = made.content;
    }
    setSending(true);
    setError(null);
    try {
      await onAnswer(a, content);
    } catch (e) {
      setError(errorMessage(e));
      setSending(false);
    }
  };

  const done = action
    ? action === "accept"
      ? t("ask.answered")
      : action === "decline"
        ? t("ask.declined")
        : t("ask.cancelled")
    : expired
      ? t("perm.expired")
      : null;

  return (
    <section className={done ? "ask decided" : "ask"} aria-label={t("ask.label")}>
      <div>
        <b>{t("ask.title", { source })}</b>
      </div>
      <p className="ask-cmd">{message}</p>
      {mode === "url" && url && (
        <p>
          <span className="k">{t("ask.openLink")}</span>{" "}
          <a href={url} target="_blank" rel="noopener noreferrer" className="ask-cmd">
            {url}
          </a>
        </p>
      )}
      {done ? (
        <div className="k" role="status">
          {done}
        </div>
      ) : (
        <form
          onSubmit={(e) => {
            e.preventDefault();
            void answer("accept");
          }}
        >
          {mode === "form" &&
            fields.map((f) => {
              const id = `q-${f.name}`;
              return (
                <div key={f.name} className="q-field">
                  <label htmlFor={id}>
                    {f.title}
                    {f.required && <span className="k"> · {t("ask.required")}</span>}
                  </label>
                  <FieldInput
                    id={id}
                    field={f}
                    value={values[f.name]}
                    disabled={disabled}
                    onChange={(v) => setValues((old) => ({ ...old, [f.name]: v }))}
                  />
                  {f.description && <span className="k">{f.description}</span>}
                </div>
              );
            })}
          <div className="btns">
            <button type="submit" className="btn p" disabled={disabled}>
              {mode === "url" ? t("ask.agree") : t("ask.submit")}
            </button>
            <button type="button" className="btn" onClick={() => answer("decline")} disabled={disabled}>
              {t("ask.decline")}
            </button>
            {sending && <span className="k" role="status">{t("perm.sending")}</span>}
          </div>
        </form>
      )}
      {error && <InlineError message={error} />}
    </section>
  );
}
