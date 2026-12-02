import Link from "next/link";
import { type AppOverview, appOverviews, imageUrl, type ScopeAttention } from "@/lib/app-overview";
import { getContext } from "@/lib/context";
import { IconApps, LogoDocker, LogoGithub } from "../icons";
import { requireMember, viewerIsAdmin } from "../session";
import { Card, EmptyState, Page, PageHeader, When } from "../ui";
import { CreateAppForm } from "./components";

// One row per app: its tech, how many scopes it has (whatever they are called) and whether one needs attention, its
// repo and Docker image, how many versions keel has and the newest one, deployed or not.

const ATTENTION: { kind: ScopeAttention; tone: string; one: string; many: (n: number) => string }[] = [
  { kind: "failed", tone: "error", one: "1 deploy falló", many: (n) => `${n} deploys fallaron` },
  { kind: "approval", tone: "approval", one: "1 espera aprobación", many: (n) => `${n} esperan aprobación` },
  { kind: "deploying", tone: "running", one: "1 desplegando", many: (n) => `${n} desplegando` },
  { kind: "locked", tone: "locked", one: "1 bloqueado", many: (n) => `${n} bloqueados` },
];

const plural = (n: number, one: string, many: string) => (n === 1 ? `1 ${one}` : `${n} ${many}`);

function ScopeCell({ row }: { row: AppOverview }) {
  const notes = ATTENTION.filter((a) => row.attention[a.kind]);
  return (
    <Link href={`/apps/${row.app.id}/scopes`} className="cell-stack">
      <span>{plural(row.scopes, "scope", "scopes")}</span>
      {row.scopes === 0 ? (
        <span className="muted small">ninguno vinculado</span>
      ) : notes.length === 0 ? (
        <span className="muted small">sin novedad</span>
      ) : (
        notes.map((a) => {
          const n = row.attention[a.kind] ?? 0;
          return (
            <span key={a.kind} className={`small note-${a.tone}`}>
              {n === 1 ? a.one : a.many(n)}
            </span>
          );
        })
      )}
    </Link>
  );
}

function LatestCell({ row }: { row: AppOverview }) {
  if (!row.latest) return <span className="muted small">todavía no hay</span>;
  const { tag, createdAt, runningIn } = row.latest;
  return (
    <div className="cell-stack">
      <code>{tag}</code>
      <span className="muted small">
        {runningIn === 0
          ? "sin desplegar"
          : runningIn === row.scopes
            ? "en todos sus scopes"
            : `en ${runningIn} de ${row.scopes} scopes`}{" "}
        · <When iso={createdAt} />
      </span>
    </div>
  );
}

export default async function AppsPage() {
  const viewer = await requireMember();
  const admin = viewerIsAdmin(viewer);
  const { store } = await getContext();
  const rows = await appOverviews(store);

  const totals = ATTENTION.map((a) => ({
    ...a,
    n: rows.reduce((sum, r) => sum + (r.attention[a.kind] ?? 0), 0),
  })).filter((a) => a.n > 0);
  const scopeCount = rows.reduce((sum, r) => sum + r.scopes, 0);

  return (
    <Page crumbs={[{ label: "Apps" }]}>
      <PageHeader
        title="Apps"
        description="Cada app vincula un repo de GitHub con sus scopes: los servicios de Dokploy a los que puede desplegar."
      />

      {rows.length > 0 && (
        <div className="summary-chips">
          <span className="summary-chip">
            {plural(rows.length, "app", "apps")} · {plural(scopeCount, "scope", "scopes")}
          </span>
          {totals.map((a) => (
            <span key={a.kind} className={`summary-chip chip-${a.tone}`}>
              {a.n === 1 ? a.one : a.many(a.n)}
            </span>
          ))}
        </div>
      )}

      {rows.length > 0 ? (
        <div className="table-wrap">
          <table className="table apps-table">
            <thead>
              <tr>
                <th>App</th>
                <th>Tecnología</th>
                <th>Scopes</th>
                <th>Repo</th>
                <th>Imagen</th>
                <th>Versiones</th>
                <th>Última versión</th>
              </tr>
            </thead>
            <tbody>
              {rows.map((row) => {
                const { app } = row;
                const attention = Object.keys(row.attention).length > 0;
                const image = app.image ? imageUrl(app.image) : null;
                return (
                  <tr key={app.id} className={attention ? "row-attention" : undefined}>
                    <td>
                      <Link href={`/apps/${app.id}`} className="strong-link">
                        {app.name}
                      </Link>
                    </td>
                    <td>
                      {app.tech ? (
                        <span className="tech-pill">{app.tech}</span>
                      ) : (
                        <Link href={`/apps/${app.id}/settings`} className="muted small">
                          definir
                        </Link>
                      )}
                    </td>
                    <td>
                      <ScopeCell row={row} />
                    </td>
                    <td>
                      <a
                        className="logo-link"
                        href={`https://github.com/${app.repo}`}
                        target="_blank"
                        rel="noreferrer"
                        aria-label={`${app.repo} en GitHub`}
                      >
                        <LogoGithub />
                        <span>{app.repo}</span>
                      </a>
                    </td>
                    <td>
                      {app.image ? (
                        image ? (
                          <a
                            className="logo-link"
                            href={image}
                            target="_blank"
                            rel="noreferrer"
                            aria-label={`Imagen ${app.image}`}
                          >
                            <LogoDocker />
                            <code>{app.image}</code>
                          </a>
                        ) : (
                          <span className="logo-link">
                            <LogoDocker />
                            <code>{app.image}</code>
                          </span>
                        )
                      ) : (
                        <Link href={`/apps/${app.id}/settings`} className="muted small">
                          definir
                        </Link>
                      )}
                    </td>
                    <td>
                      <Link href={`/apps/${app.id}/versions`} className="underline-link">
                        {plural(row.versions, "versión", "versiones")}
                      </Link>
                    </td>
                    <td>
                      <LatestCell row={row} />
                    </td>
                  </tr>
                );
              })}
            </tbody>
          </table>
        </div>
      ) : (
        <EmptyState icon={<IconApps />} title="Todavía no hay apps">
          {admin ? "Crea la primera abajo." : "Un admin de keel puede crearlas."}
        </EmptyState>
      )}

      {admin && (
        <Card title="Nueva app" description="Pega la URL del repo. Te damos el token para su GitHub Action.">
          <CreateAppForm />
        </Card>
      )}
    </Page>
  );
}
