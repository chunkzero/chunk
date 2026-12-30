import { Code, ConnectError } from "@connectrpc/connect";
import * as stylex from "@stylexjs/stylex";
import { Link, Outlet, useParams } from "@tanstack/react-router";

import { Copy } from "../components/copy.tsx";
import { ErrorText, Page } from "../components/page.tsx";
import { Status } from "../components/status.tsx";
import { text } from "../components/styles.ts";
import { errorMessage } from "../lib/client.ts";
import { environmentStatus } from "../lib/format.ts";
import { useEnvironment, useProject } from "../lib/queries.ts";
import { colors, radii, space } from "../tokens.stylex.ts";
import { Missing } from "./missing.tsx";

const sections = [
  { to: "/p/$project/$environment", title: "Overview" },
  { to: "/p/$project/$environment/deployments", title: "Deployments" },
  { to: "/p/$project/$environment/logs", title: "Logs" },
  { to: "/p/$project/$environment/secrets", title: "Secrets" },
  { to: "/p/$project/$environment/domains", title: "Domains" },
] as const;

const styles = stylex.create({
  header: { display: "flex", flexDirection: "column", gap: space.s3 },
  heading: { display: "flex", flexWrap: "wrap", alignItems: "center", columnGap: space.s4, rowGap: space.s2 },
  title: { display: "flex", alignItems: "baseline", gap: space.s2, minWidth: 0 },
  slash: { color: colors.input },
  join: {
    display: "flex",
    alignItems: "center",
    gap: space.s2,
    minWidth: 0,
    marginInlineStart: { default: null, "@media (min-width: 48rem)": "auto" },
  },
  tabs: {
    display: "flex",
    gap: space.s5,
    overflowX: "auto",
    borderBottomWidth: "1px",
    borderBottomStyle: "solid",
    borderBottomColor: colors.border,
  },
  tab: {
    paddingBlock: space.s2,
    borderBottomWidth: "2px",
    borderBottomStyle: "solid",
    borderRadius: { default: null, ":focus-visible": radii.xs },
    outline: { default: "none", ":focus-visible": `2px solid ${colors.ring}` },
    outlineOffset: "-2px",
  },
  active: { borderBottomColor: colors.primary, fontWeight: 500 },
  inactive: {
    borderBottomColor: "transparent",
    color: { default: colors.mutedForeground, ":hover": colors.foreground },
  },
});

/** An environment's name, state and address above its sections. */
export function Environment() {
  const params = useParams({ from: "/p/$project/$environment" });
  const project = useProject(params.project);
  const { data: environment, error } = useEnvironment(params.environment);
  if (error && ConnectError.from(error).code === Code.NotFound) return <Missing />;

  return (
    <Page>
      <header {...stylex.props(styles.header)}>
        <div {...stylex.props(styles.heading)}>
          <h1 {...stylex.props(styles.title, text.title)}>
            <Link
              to="/p/$project"
              params={{ project: params.project }}
              {...stylex.props(text.muted, text.truncate, text.link)}
            >
              {project.data?.name ?? "…"}
            </Link>
            <span {...stylex.props(styles.slash)}>/</span>
            <span {...stylex.props(text.truncate)}>{environment?.name ?? "…"}</span>
          </h1>
          {environment && <Status status={environmentStatus[environment.state]} />}
          {environment?.joinAddress && (
            <span {...stylex.props(styles.join, text.body)}>
              <span {...stylex.props(text.muted)}>Join at</span>
              <Copy value={environment.joinAddress} label="join address" />
            </span>
          )}
        </div>
        <nav aria-label="Environment" {...stylex.props(styles.tabs, text.body)}>
          {sections.map((section) => (
            <Link
              key={section.to}
              to={section.to}
              params={params}
              activeOptions={{ exact: true, includeSearch: false }}
              {...stylex.props(styles.tab)}
              activeProps={stylex.props(styles.active)}
              inactiveProps={stylex.props(styles.inactive)}
            >
              {section.title}
            </Link>
          ))}
        </nav>
      </header>
      <ErrorText error={error ? errorMessage(error) : undefined} />
      <Outlet />
    </Page>
  );
}
