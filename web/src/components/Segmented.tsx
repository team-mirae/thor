import type { ReactNode } from "react";

export interface SegOption<V extends string> {
  value: V;
  label: ReactNode;
  /** Tooltip; also used as the accessible description. */
  title?: string;
  ariaLabel?: string;
  lang?: string;
}

/** All choices visible at once. The active one is the red fill. */
export function Segmented<V extends string>(props: {
  label: string;
  options: SegOption<V>[];
  value: V | undefined;
  onChange: (v: V) => void;
  disabled?: boolean;
}) {
  const { label, options, value, onChange, disabled } = props;
  return (
    <div className="seg" role="group" aria-label={label}>
      {options.map((o) => (
        <button
          key={o.value}
          type="button"
          className={o.value === value ? "on" : undefined}
          aria-pressed={o.value === value}
          aria-label={o.ariaLabel}
          title={o.title}
          lang={o.lang}
          disabled={disabled}
          onClick={() => o.value !== value && onChange(o.value)}
        >
          {o.label}
        </button>
      ))}
    </div>
  );
}
