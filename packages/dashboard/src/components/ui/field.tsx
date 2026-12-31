import * as stylex from "@stylexjs/stylex";
import type { ReactNode } from "react";

import { space } from "../../tokens.stylex.ts";
import { text } from "../styles.ts";
import { Label } from "./label.tsx";

const styles = stylex.create({
  field: { display: "flex", flexDirection: "column", gap: space.s2 },
});

/** A labelled form control, whose own ID is `id`; a hint's is `<id>-hint`, for the control's `aria-describedby`. */
export function Field({
  id,
  label,
  hint,
  children,
}: {
  id: string;
  label: string;
  hint?: ReactNode;
  children: ReactNode;
}) {
  return (
    <div {...stylex.props(styles.field)}>
      <Label htmlFor={id}>{label}</Label>
      {children}
      {hint && (
        <p id={`${id}-hint`} {...stylex.props(text.small, text.muted)}>
          {hint}
        </p>
      )}
    </div>
  );
}
