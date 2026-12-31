import { createRootRoute, createRoute, createRouter } from "@tanstack/react-router";

import { Layout } from "./components/layout.tsx";
import { logSearch } from "./lib/log-search.ts";
import { Environment } from "./routes/environment.tsx";
import { Deployments } from "./routes/environment/deployments.tsx";
import { Domains } from "./routes/environment/domains.tsx";
import { Logs } from "./routes/environment/logs.tsx";
import { Overview as EnvironmentOverview } from "./routes/environment/overview.tsx";
import { Secrets } from "./routes/environment/secrets.tsx";
import { Home } from "./routes/home.tsx";
import { Login } from "./routes/login.tsx";
import { Machine } from "./routes/machine.tsx";
import { Machines } from "./routes/machines.tsx";
import { Missing } from "./routes/missing.tsx";
import { Project } from "./routes/project.tsx";
import { SignedIn, takeHandoff } from "./routes/signed-in.tsx";

const rootRoute = createRootRoute({ component: Layout, notFoundComponent: Missing });

const environmentRoute = createRoute({
  getParentRoute: () => rootRoute,
  path: "/p/$project/$environment",
  component: Environment,
});

function section(path: string, component: () => React.ReactNode) {
  return createRoute({ getParentRoute: () => environmentRoute, path, component });
}

/** How far back a page's charts reach, by a range's ID. */
const range = (search: Record<string, unknown>): { range?: string } =>
  typeof search.range === "string" ? { range: search.range } : {};

export const routeTree = rootRoute.addChildren([
  createRoute({ getParentRoute: () => rootRoute, path: "/", component: Home }),
  createRoute({
    getParentRoute: () => rootRoute,
    path: "/login",
    validateSearch: (search: Record<string, unknown>): { code?: string } =>
      typeof search.code === "string" ? { code: search.code } : {},
    component: Login,
  }),
  createRoute({
    getParentRoute: () => rootRoute,
    path: "/signed-in",
    validateSearch: (search: Record<string, unknown>): { return?: string } =>
      typeof search.return === "string" ? { return: search.return } : {},
    beforeLoad: ({ location, search }) => takeHandoff(location.hash, search.return),
    component: SignedIn,
  }),
  createRoute({ getParentRoute: () => rootRoute, path: "/p/$project", component: Project }),
  createRoute({ getParentRoute: () => rootRoute, path: "/machines", component: Machines }),
  createRoute({
    getParentRoute: () => rootRoute,
    path: "/machines/$machine",
    validateSearch: range,
    component: Machine,
  }),
  environmentRoute.addChildren([
    createRoute({
      getParentRoute: () => environmentRoute,
      path: "/",
      validateSearch: range,
      component: EnvironmentOverview,
    }),
    section("deployments", Deployments),
    createRoute({
      getParentRoute: () => environmentRoute,
      path: "logs",
      validateSearch: logSearch,
      component: Logs,
    }),
    section("secrets", Secrets),
    section("domains", Domains),
  ]),
]);

export const router = createRouter({ routeTree });

declare module "@tanstack/react-router" {
  interface Register {
    router: typeof router;
  }
}
