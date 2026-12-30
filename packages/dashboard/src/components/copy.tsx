import { Copy01Icon, Tick02Icon } from "@hugeicons/core-free-icons";
import { HugeiconsIcon } from "@hugeicons/react";
import * as stylex from "@stylexjs/stylex";
import { useEffect, useState } from "react";

import { colors, radii, space } from "../tokens.stylex.ts";
import { text } from "./styles.ts";

const styles = stylex.create({
  copy: {
    display: "inline-flex",
    alignItems: "center",
    gap: space.s1_5,
    maxWidth: "100%",
    paddingInline: space.s1,
    marginInline: `calc(-1 * ${space.s1})`,
    borderRadius: radii.sm,
    cursor: "pointer",
    backgroundColor: { default: null, ":hover": colors.accent },
    outline: { default: "none", ":focus-visible": `2px solid ${colors.ring}` },
  },
  icon: { flexShrink: 0, width: "0.8125rem", height: "0.8125rem", color: colors.mutedForeground },
  value: { userSelect: "all" },
});

/** Text to use elsewhere, such as an address, copied on click where the browser allows it: only over HTTPS. */
export function Copy({ value, label }: { value: string; label: string }) {
  const [copied, setCopied] = useState(false);
  useEffect(() => {
    if (!copied) return;
    const timer = setTimeout(() => setCopied(false), 1500);
    return () => clearTimeout(timer);
  }, [copied]);
  const shown = <span {...stylex.props(text.mono, text.truncate, styles.value)}>{value}</span>;
  if (!navigator.clipboard) return shown;
  return (
    <button
      type="button"
      aria-label={copied ? `${label} copied` : `Copy ${label}: ${value}`}
      title={copied ? "Copied" : `Copy ${label}`}
      onClick={() => void navigator.clipboard.writeText(value).then(() => setCopied(true))}
      {...stylex.props(styles.copy)}
    >
      {shown}
      <HugeiconsIcon icon={copied ? Tick02Icon : Copy01Icon} {...stylex.props(styles.icon)} />
    </button>
  );
}
