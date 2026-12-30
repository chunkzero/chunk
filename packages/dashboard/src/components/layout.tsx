import * as stylex from "@stylexjs/stylex";
import { Outlet, useLocation } from "@tanstack/react-router";

import { useToken } from "../lib/session.ts";
import { SignIn } from "../routes/sign-in.tsx";
import { space } from "../tokens.stylex.ts";
import { Sidebar } from "./sidebar.tsx";
import { text } from "./styles.ts";

const wide = "@media (min-width: 60rem)";

const styles = stylex.create({
  framed: { padding: space.s6 },
  shell: { display: "flex", flexDirection: { default: "column", [wide]: "row" }, minHeight: "100svh" },
  content: { flex: 1, minWidth: 0 },
});

// Another site could frame the dashboard to disguise clicks on Approve, Promote or Delete.
const framed = window.self !== window.top;

export function Layout() {
  const token = useToken();
  const signingIn = useLocation({ select: (location) => location.pathname === "/signed-in" });
  if (framed) {
    return (
      <p {...stylex.props(styles.framed, text.body, text.muted)}>
        The chunk dashboard does not run inside another page. Open {window.location.origin} directly.
      </p>
    );
  }
  // An install's sign-in flow returns to /signed-in, which stands alone.
  if (signingIn) return <Outlet />;
  if (token === null) return <SignIn />;
  return (
    <div {...stylex.props(styles.shell)}>
      <Sidebar />
      <div {...stylex.props(styles.content)}>
        <Outlet />
      </div>
    </div>
  );
}
