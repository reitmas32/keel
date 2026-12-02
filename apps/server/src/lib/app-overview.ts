import { ApiError } from "./errors";
import type { App, Store } from "./store";

// The apps list: one row per app with its tech, scopes (and whether one needs attention), repo, Docker image, how many
// versions keel has and the newest one, deployed or not.

export const TECH_MAX = 40;
export const IMAGE_MAX = 200;

/** Suggestions for the tech field; any other value is fine too. */
export const TECH_SUGGESTIONS = [
  "TypeScript",
  "JavaScript",
  "Next.js",
  "Go",
  "Rust",
  "Python",
  "Java",
  "Kotlin",
  "PHP",
  "Ruby",
  "Elixir",
  ".NET",
];

/** Trims the tech; empty means unknown. */
export function parseTech(raw: string): string | null {
  const value = raw.trim().replace(/\s+/g, " ");
  if (!value) return null;
  if (value.length > TECH_MAX) throw new ApiError(400, `La tecnología admite hasta ${TECH_MAX} caracteres.`);
  return value;
}

/**
 * A Docker image reference without its tag or digest: `konectus/core-api`, `ghcr.io/org/app`,
 * `registry.example.com:5000/app`. Empty means unknown.
 */
export function parseImage(raw: string): string | null {
  let value = raw.trim().toLowerCase();
  if (!value) return null;
  value = value.replace(/@sha256:[a-f0-9]+$/, "");
  // A tag is a `:` after the last `/` (a `:` before it is a registry port).
  const slash = value.lastIndexOf("/");
  const colon = value.lastIndexOf(":");
  if (colon > slash) value = value.slice(0, colon);
  if (
    value.length > IMAGE_MAX ||
    !/^[a-z0-9]([a-z0-9._:-]*[a-z0-9])?(\/[a-z0-9]([a-z0-9._-]*[a-z0-9])?)*$/.test(value)
  ) {
    throw new ApiError(400, `Imagen inválida: ${raw.trim()}. Ejemplos: konectus/core-api, ghcr.io/org/app.`);
  }
  return value;
}

/** Where the image can be seen: Docker Hub for its images, GitHub for ghcr.io; null for a private registry. */
export function imageUrl(image: string): string | null {
  const parts = image.split("/");
  const first = parts[0] ?? "";
  const hasRegistry = parts.length > 1 && (first.includes(".") || first.includes(":") || first === "localhost");
  if (!hasRegistry || first === "docker.io" || first === "index.docker.io") {
    const path = hasRegistry ? parts.slice(1) : parts;
    if (path.length === 1 || path[0] === "library") return `https://hub.docker.com/_/${path.at(-1)}`;
    return `https://hub.docker.com/r/${path.join("/")}`;
  }
  if (first === "ghcr.io" && parts.length >= 3) {
    // ghcr.io sends a browser to the package's page on GitHub.
    return `https://${image}`;
  }
  return null;
}

export type ScopeAttention = "failed" | "approval" | "deploying" | "locked";

export interface AppOverview {
  app: App;
  scopes: number;
  /** How many scopes are in each state that needs attention. */
  attention: Partial<Record<ScopeAttention, number>>;
  versions: number;
  latest: { tag: string; createdAt: string; runningIn: number } | null;
}

/** The row of each app in the apps list. */
export async function appOverviews(store: Store): Promise<AppOverview[]> {
  const [apps, summaries] = await Promise.all([store.listApps(), store.versionSummaries()]);
  return Promise.all(
    apps.map(async (app) => {
      const scopes = await store.listScopes(app.id);
      const summary = summaries[app.repo];
      const attention: AppOverview["attention"] = {};
      const add = (kind: ScopeAttention) => {
        attention[kind] = (attention[kind] ?? 0) + 1;
      };
      let runningIn = 0;
      for (const scope of scopes) {
        const [[last], [running], lock] = await Promise.all([
          store.listDeploys({ scopeId: scope.id }, { limit: 1, newestFirst: true }),
          store.listDeploys({ scopeId: scope.id, status: "deployed" }, { limit: 1, newestFirst: true }),
          store.getScopeLock(scope.id),
        ]);
        if (lock) add("locked");
        if (last?.status === "deploy_failed") add("failed");
        else if (last?.status === "deploying") add("deploying");
        else if (last?.approval?.status === "pending") add("approval");
        if (summary && running?.tag === summary.latest) runningIn++;
      }
      return {
        app,
        scopes: scopes.length,
        attention,
        versions: summary?.count ?? 0,
        latest: summary ? { tag: summary.latest, createdAt: summary.latestAt, runningIn } : null,
      };
    }),
  );
}
