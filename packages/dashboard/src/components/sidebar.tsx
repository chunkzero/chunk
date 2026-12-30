import {
  Add01Icon,
  Cancel01Icon,
  DashboardSquare01Icon,
  Logout01Icon,
  Menu01Icon,
  ServerStack01Icon,
} from "@hugeicons/core-free-icons";
import { HugeiconsIcon, type IconSvgElement } from "@hugeicons/react";
import * as stylex from "@stylexjs/stylex";
import { Link, useLocation, useParams } from "@tanstack/react-router";
import { type ReactNode, useEffect, useState } from "react";

import type { Project } from "../gen/chunk/management/v1/projects_pb.ts";
import { signOut } from "../lib/client.ts";
import { environmentStatus } from "../lib/format.ts";
import { useCells, useEnvironments, usePrincipal, useProjects } from "../lib/queries.ts";
import { colors, radii, space } from "../tokens.stylex.ts";
import { CreateProjectDialog } from "./create-project.tsx";
import { Logo } from "./logo.tsx";
import { Dot } from "./status.tsx";
import { text } from "./styles.ts";
import { Button } from "./ui/button.tsx";

const wide = "@media (min-width: 60rem)";

const styles = stylex.create({
  sidebar: {
    position: { default: "static", [wide]: "sticky" },
    top: 0,
    display: "flex",
    flexDirection: "column",
    flexShrink: 0,
    width: { default: "100%", [wide]: "15.5rem" },
    height: { default: "auto", [wide]: "100svh" },
    borderInlineEndWidth: { default: 0, [wide]: "1px" },
    borderBlockEndWidth: { default: "1px", [wide]: 0 },
    borderStyle: "solid",
    borderColor: colors.border,
    backgroundColor: colors.subtle,
  },
  brand: {
    display: "flex",
    alignItems: "center",
    justifyContent: "space-between",
    gap: space.s2,
    paddingInline: space.s4,
    height: "3.25rem",
  },
  menu: { display: { default: null, [wide]: "none" } },
  body: { display: { default: "none", [wide]: "flex" }, flexDirection: "column", flex: 1, minHeight: 0 },
  open: { display: "flex" },
  nav: { flex: 1, minHeight: 0, overflowY: "auto", paddingInline: space.s2, paddingBlockEnd: space.s4 },
  heading: {
    display: "flex",
    alignItems: "center",
    justifyContent: "space-between",
    paddingInlineStart: space.s2,
    marginBlockStart: space.s5,
    marginBlockEnd: space.s1,
  },
  link: {
    display: "flex",
    alignItems: "center",
    gap: space.s2,
    minHeight: "1.875rem",
    paddingInline: space.s2,
    borderRadius: radii.md,
    outline: { default: "none", ":focus-visible": `2px solid ${colors.ring}` },
  },
  inactive: { backgroundColor: { default: null, ":hover": `color-mix(in oklab, ${colors.accent} 60%, transparent)` } },
  active: { backgroundColor: colors.accent, color: colors.accentForeground, fontWeight: 500 },
  icon: { flexShrink: 0, width: space.s4, height: space.s4, color: colors.mutedForeground },
  project: { marginBlockStart: space.s1 },
  environments: { paddingInlineStart: space.s3 },
  name: { flex: 1 },
  account: {
    display: "flex",
    alignItems: "center",
    justifyContent: "space-between",
    gap: space.s2,
    paddingInline: space.s4,
    paddingBlock: space.s2,
    borderTopWidth: "1px",
    borderTopStyle: "solid",
    borderTopColor: colors.border,
  },
});

/** Everything the caller reaches: the overview, the machines for operators, and each project's environments. */
export function Sidebar() {
  const principal = usePrincipal();
  const projects = useProjects();
  // Only callers that reach every project see the install's machines.
  const machines = useCells().isSuccess;
  const path = useLocation({ select: (location) => location.pathname });
  const [open, setOpen] = useState(false);
  const [creating, setCreating] = useState(false);
  useEffect(() => setOpen(false), [path]);

  return (
    <div {...stylex.props(styles.sidebar)}>
      <div {...stylex.props(styles.brand)}>
        <Link to="/" aria-label="chunk overview">
          <Logo />
        </Link>
        <Button
          variant="ghost"
          size="icon-sm"
          icon={open ? Cancel01Icon : Menu01Icon}
          aria-label="Menu"
          aria-expanded={open}
          style={styles.menu}
          onClick={() => setOpen((shown) => !shown)}
        />
      </div>
      <div {...stylex.props(styles.body, open && styles.open)}>
        <nav aria-label="Main" {...stylex.props(styles.nav, text.body)}>
          <NavLink to="/" icon={DashboardSquare01Icon} active={path === "/"}>
            Overview
          </NavLink>
          {machines && (
            <NavLink to="/machines" icon={ServerStack01Icon} active={path.startsWith("/machines")}>
              Machines
            </NavLink>
          )}
          <div {...stylex.props(styles.heading, text.small, text.muted, text.strong)}>
            Projects
            <Button
              variant="ghost"
              size="icon-xs"
              icon={Add01Icon}
              aria-label="New project"
              title="New project"
              onClick={async () => {
                // Memberships may have changed since the principal was loaded; the dialog starts from the current ones.
                await principal.refetch();
                setCreating(true);
              }}
            />
          </div>
          {projects.data?.map((project) => (
            <ProjectLinks key={project.id} project={project} />
          ))}
        </nav>
        <div {...stylex.props(styles.account, text.body)}>
          <span {...stylex.props(text.truncate)}>{principal.data?.principal?.displayName}</span>
          <Button
            variant="ghost"
            size="icon-xs"
            icon={Logout01Icon}
            aria-label="Sign out"
            title="Sign out"
            onClick={signOut}
          />
        </div>
      </div>
      {creating && <CreateProjectDialog owners={principal.data?.owners ?? []} onClose={() => setCreating(false)} />}
    </div>
  );
}

function NavLink({
  to,
  icon,
  active,
  children,
}: {
  to: "/" | "/machines";
  icon: IconSvgElement;
  active: boolean;
  children: ReactNode;
}) {
  return (
    <Link to={to} {...stylex.props(styles.link, active ? styles.active : styles.inactive)}>
      <HugeiconsIcon icon={icon} {...stylex.props(styles.icon)} />
      {children}
    </Link>
  );
}

function ProjectLinks({ project }: { project: Project }) {
  const params = useParams({ strict: false });
  const environments = useEnvironments(project.id);
  const active = params.project === project.id && params.environment === undefined;
  return (
    <div {...stylex.props(styles.project)}>
      <Link
        to="/p/$project"
        params={{ project: project.id }}
        {...stylex.props(styles.link, text.strong, active ? styles.active : styles.inactive)}
      >
        <span {...stylex.props(text.truncate)}>{project.name}</span>
      </Link>
      <ul {...stylex.props(styles.environments)}>
        {environments.data?.map((environment) => {
          const status = environmentStatus[environment.state];
          return (
            <li key={environment.id}>
              <Link
                to="/p/$project/$environment"
                params={{ project: project.id, environment: environment.id }}
                {...stylex.props(styles.link, params.environment === environment.id ? styles.active : styles.inactive)}
              >
                <Dot tone={status.tone} label={status.label} />
                <span {...stylex.props(text.truncate, styles.name)}>{environment.name}</span>
                {environment.onlinePlayers > 0 && (
                  <span
                    title={`${environment.onlinePlayers} online`}
                    {...stylex.props(text.small, text.muted, text.number)}
                  >
                    {environment.onlinePlayers}
                  </span>
                )}
              </Link>
            </li>
          );
        })}
      </ul>
    </div>
  );
}
