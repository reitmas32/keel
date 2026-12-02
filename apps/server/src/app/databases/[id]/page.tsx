import Link from "next/link";
import { notFound } from "next/navigation";
import type { ReactNode } from "react";
import { getContext } from "@/lib/context";
import { browseDatabaseAs, connectAddress } from "@/lib/databases";
import { ENGINE_LABELS } from "@/lib/dokploy";
import { formatDate } from "@/lib/format";
import { ACCESS_LABELS } from "@/lib/pg-admin";
import { SECRETS_KEY_MISSING } from "@/lib/secrets";
import type { AuditEntry, DatabaseRole } from "@/lib/store";
import { IconDatabase, IconExternal, IconPlus, IconTrash } from "../../icons";
import { requireMember, viewerIsAdmin } from "../../session";
import { Card, EmptyState, Page, StatusBadge, When } from "../../ui";
import { ConfirmButton } from "../../ui-client";
import { clearAdminAction, unlinkDatabaseAction } from "../actions";
import {
  AdminCredentialsForm,
  DatabaseSettingsForm,
  ManagedRoleRow,
  NewRoleForm,
  type ScopeOption,
} from "../components";

// A database project: a header with its state (connection, admin, credentials, schemas) and one tab per concern.

const TABS = [
  { slug: "credenciales", label: "Credenciales" },
  { slug: "schemas", label: "Schemas" },
  { slug: "conexion", label: "Conexión y admin" },
  { slug: "actividad", label: "Actividad" },
  { slug: "ajustes", label: "Ajustes", admin: true },
] as const;
type Tab = (typeof TABS)[number]["slug"];

const ACTIVITY: Record<string, (d: Record<string, unknown>) => string> = {
  "database.link": () => "Vinculó la base",
  "database.update": () => "Cambió el nombre o la conexión",
  "database.unlink": () => "Desvinculó la base",
  "database.admin.set": (d) => `Guardó el admin ${String(d.user ?? "")}`.trim(),
  "database.admin.clear": (d) => `Olvidó el admin ${String(d.user ?? "")}`.trim(),
  "database.role.create": (d) => `Creó la credencial ${String(d.role ?? "")}`.trim(),
  "database.role.rotate": (d) => `Rotó la contraseña de ${String(d.role ?? "")}`.trim(),
  "database.role.revoke": (d) => `Revocó la credencial ${String(d.role ?? "")}`.trim(),
};

function Stat({ label, children, note }: { label: string; children: ReactNode; note?: ReactNode }) {
  return (
    <div className="stat-card">
      <span className="muted small">{label}</span>
      <span className="stat-value">{children}</span>
      {note && <span className="muted small">{note}</span>}
    </div>
  );
}

export default async function DatabasePage({
  params,
  searchParams,
}: {
  params: Promise<{ id: string }>;
  searchParams: Promise<{ tab?: string }>;
}) {
  const viewer = await requireMember();
  const admin = viewerIsAdmin(viewer);
  const { store, dokploy, keyring, pg, mongo: mongoConnector } = await getContext();
  const database = await store.getDatabase((await params).id);
  if (!database) notFound();
  const requested = (await searchParams).tab;
  const tab: Tab = TABS.some((t) => t.slug === requested && (admin || !("admin" in t)))
    ? (requested as Tab)
    : "credenciales";

  const roles = await store.listDatabaseRoles(database.id);
  const scopes: ScopeOption[] = (await store.listAllScopes()).map((s) => ({
    id: s.id,
    label: `${s.repo} · ${s.alias}`,
  }));
  const scopeLabel = new Map(scopes.map((s) => [s.id, s.label]));
  const hasAdmin = Boolean(database.adminUser);
  const manageable = admin && keyring !== null && hasAdmin;
  const engine = ENGINE_LABELS[database.engine];
  const mongo = database.engine === "mongo";
  const address = connectAddress(database);

  // Live, with the admin credentials: the schemas (or databases, in MongoDB) the new credential form offers.
  let objects: { database: string; schemas: string[] }[] = [];
  let browseError: string | undefined;
  if (manageable) {
    try {
      objects = (
        await browseDatabaseAs({ store, dokploy, keyring, pg, mongo: mongoConnector }, viewer, database.id)
      ).filter((o) => !o.error);
    } catch (error) {
      browseError = (error as Error).message;
    }
  }
  // Whether Dokploy exposes the credentials it created the database with ("usar las de Dokploy").
  let dokployHasCredentials = false;
  if (admin && keyring && !hasAdmin && tab === "conexion") {
    try {
      const service = await dokploy.findDatabase(database.engine, database.dokployId);
      dokployHasCredentials = Boolean(service?.databaseUser && service.databasePassword);
    } catch {
      // Dokploy down: the form still takes them by hand.
    }
  }
  const activity: AuditEntry[] = tab === "actividad" ? await store.listDatabaseAudit(database.id) : [];
  const withEnv = roles.filter((r) => r.scopeId && r.envVariable).length;
  const schemaCount = mongo ? objects.length : objects.reduce((sum, o) => sum + o.schemas.length, 0);
  const writesTo = (role: DatabaseRole) =>
    role.scopeId && role.envVariable ? `${scopeLabel.get(role.scopeId) ?? "scope"} → ${role.envVariable}` : null;

  return (
    <Page crumbs={[{ label: "Bases de datos", href: "/databases" }, { label: database.name }]}>
      <div className="db-header">
        <div className="db-title">
          <span className="db-icon">
            <IconDatabase />
          </span>
          <div className="cell-stack">
            <h1>{database.name}</h1>
            <span className="muted small">
              {engine} de Dokploy ·{" "}
              <a className="link external-link" href={database.dokployUrl} target="_blank" rel="noreferrer">
                abrir en Dokploy <IconExternal />
              </a>
            </span>
          </div>
        </div>
        {manageable && (
          <Link href={`/databases/${database.id}?tab=credenciales#nueva-credencial`} className="btn">
            <IconPlus />
            Nueva credencial
          </Link>
        )}
      </div>

      {!keyring && (
        <div className="alert" role="alert">
          <strong className="alert-title">Gestión de credenciales desactivada</strong>
          <div>{SECRETS_KEY_MISSING}</div>
        </div>
      )}

      <div className="stat-grid">
        <Stat
          label="keel se conecta a"
          note={database.connectHost ? "host de conexión propio" : "el host interno de Dokploy"}
        >
          <code>
            {address.host}:{address.port}
          </code>
        </Stat>
        <Stat
          label="Admin"
          note={
            hasAdmin ? (
              <>
                {database.adminSource === "dokploy" ? "De Dokploy" : "Escrito a mano"}
                {database.adminCheckedAt && (
                  <>
                    {" "}
                    · probado <When iso={database.adminCheckedAt} />
                  </>
                )}
              </>
            ) : (
              "Sin él la base solo se ve"
            )
          }
        >
          {hasAdmin ? (
            <StatusBadge tone="done">{database.adminUser}</StatusBadge>
          ) : (
            <StatusBadge tone="idle">sin admin</StatusBadge>
          )}
        </Stat>
        <Stat
          label="Credenciales"
          note={roles.length === 0 ? "Ninguna todavía" : `${withEnv} escriben su DSN en un scope`}
        >
          {roles.length}
        </Stat>
        <Stat
          label={mongo ? "Bases" : "Schemas"}
          note={manageable ? (browseError ? "No se pudieron leer" : "Leídos en vivo") : "Se leen con el admin"}
        >
          {manageable && !browseError ? schemaCount : "—"}
        </Stat>
      </div>

      <nav className="tabs" aria-label="Secciones de la base">
        {TABS.filter((t) => admin || !("admin" in t)).map((t) => (
          <Link
            key={t.slug}
            href={`/databases/${database.id}?tab=${t.slug}`}
            className="tab"
            aria-current={tab === t.slug ? "page" : undefined}
          >
            {t.label}
            {t.slug === "credenciales" && <span className="muted"> {roles.length}</span>}
          </Link>
        ))}
      </nav>

      {tab === "credenciales" && (
        <div className="stack">
          {roles.length === 0 ? (
            <EmptyState icon={<IconDatabase />} title="Sin credenciales">
              {manageable ? "Crea la primera abajo." : "Todavía no hay roles gestionados por keel."}
            </EmptyState>
          ) : (
            <div className="table-wrap">
              <table className="table">
                <thead>
                  <tr>
                    <th>{mongo ? "Usuario" : "Rol"}</th>
                    <th>Acceso</th>
                    <th>DSN en</th>
                    <th>Contraseña</th>
                    {manageable && (
                      <th>
                        <span className="sr-only">Acciones</span>
                      </th>
                    )}
                  </tr>
                </thead>
                <tbody>
                  {roles.map((role) => {
                    const target = writesTo(role);
                    const cells = (
                      <>
                        <td>
                          <code>{role.roleName}</code>
                        </td>
                        <td>
                          <span className="grant-list">
                            {role.grants.map((g) => (
                              <span
                                key={`${g.database}.${g.schema}`}
                                className={`grant grant-${g.level}`}
                                title={g.tables?.length ? `Solo ${g.tables.join(", ")}` : undefined}
                              >
                                {g.schema || g.database}
                                {g.tables?.length
                                  ? ` (${g.tables.length === 1 ? "1 tabla" : `${g.tables.length} tablas`})`
                                  : ""}{" "}
                                · {ACCESS_LABELS[g.level]}
                              </span>
                            ))}
                          </span>
                        </td>
                        <td className="small">{target ?? <span className="muted">mostrada una vez</span>}</td>
                        <td className="small">
                          {role.rotatedAt ? (
                            <>
                              rotada <When iso={role.rotatedAt} />
                            </>
                          ) : (
                            <>
                              creada <When iso={role.createdAt} />
                            </>
                          )}
                          {role.createdBy && <div className="muted">por {role.createdBy}</div>}
                        </td>
                      </>
                    );
                    return manageable ? (
                      <ManagedRoleRow
                        key={role.id}
                        engine={database.engine}
                        databaseId={database.id}
                        roleId={role.id}
                        roleName={role.roleName}
                        writesTo={target}
                      >
                        {cells}
                      </ManagedRoleRow>
                    ) : (
                      <tr key={role.id}>{cells}</tr>
                    );
                  })}
                </tbody>
              </table>
            </div>
          )}
          {/* ROLE_RESULT_SLOT of components.tsx: a rotation shows its result here. */}
          <div id="role-result-slot" />
          {manageable && (
            <section id="nueva-credencial">
              <Card
                title="Nueva credencial"
                description={
                  mongo
                    ? "Un usuario de MongoDB con su contraseña generada por keel y un rol en cada base que elijas."
                    : "Un rol de Postgres con su contraseña generada por keel y acceso a los schemas que elijas."
                }
              >
                {browseError ? (
                  <p className="error" role="alert">
                    {browseError}
                  </p>
                ) : (
                  <NewRoleForm
                    databaseId={database.id}
                    engine={database.engine}
                    objects={objects}
                    scopes={scopes}
                    defaultDatabase={database.databaseName}
                  />
                )}
              </Card>
            </section>
          )}
        </div>
      )}

      {tab === "schemas" && (
        <Card
          title={mongo ? "Bases" : "Bases y schemas"}
          description="Leídos en vivo con las credenciales de admin, con cuántas credenciales de keel llegan a cada uno."
        >
          {!manageable ? (
            <p className="hint">
              {hasAdmin ? "Solo un admin de keel puede leerlos." : "Guarda las credenciales de admin para leerlos."}
            </p>
          ) : browseError ? (
            <p className="error" role="alert">
              {browseError}
            </p>
          ) : (
            <div className="stack">
              {objects.map((o) => {
                const count = (schema: string) =>
                  roles.filter((r) => r.grants.some((g) => g.database === o.database && (mongo || g.schema === schema)))
                    .length;
                return (
                  <div key={o.database} className="cell-stack">
                    <strong>
                      <code>{o.database}</code>
                    </strong>
                    {mongo ? (
                      <span className="muted small">
                        {count("") === 1 ? "1 credencial" : `${count("")} credenciales`}
                      </span>
                    ) : (
                      <span className="grant-list">
                        {o.schemas.map((schema) => (
                          <span key={schema} className={count(schema) ? "grant grant-readwrite" : "grant grant-none"}>
                            {schema} · {count(schema)}
                          </span>
                        ))}
                      </span>
                    )}
                  </div>
                );
              })}
            </div>
          )}
        </Card>
      )}

      {tab === "conexion" && (
        <div className="stack">
          <Card title="Conexión" description="Lo que keel leyó de Dokploy.">
            <dl className="meta-list">
              <dt>Host interno</dt>
              <dd>
                <code>
                  {database.host}:{database.port}
                </code>{" "}
                <span className="muted small">— lo que usan los DSN que keel escribe</span>
              </dd>
              <dt>{mongo ? "Base de autenticación" : "Base"}</dt>
              <dd>
                <code>{database.databaseName}</code>
              </dd>
              <dt>keel se conecta a</dt>
              <dd>
                <code>
                  {address.host}:{address.port}
                </code>
                {!database.connectHost && (
                  <span className="muted small">
                    {" "}
                    — solo funciona si keel corre en el mismo servidor de Dokploy que la base
                  </span>
                )}
              </dd>
              <dt>Vinculada</dt>
              <dd>{formatDate(database.createdAt)}</dd>
            </dl>
          </Card>
          <Card
            title="Credenciales de admin"
            description="Con ellas keel crea, rota y revoca credenciales. Se guardan cifradas (AES-256-GCM con KEEL_SECRETS_KEY) y nunca se muestran."
            action={
              admin &&
              hasAdmin && (
                <form action={clearAdminAction}>
                  <input type="hidden" name="databaseId" value={database.id} />
                  <ConfirmButton
                    message={`keel olvida las credenciales de admin. Lo que creó sigue en ${engine}, pero no podrás rotarlo ni revocarlo desde keel hasta guardarlas de nuevo.`}
                    confirmLabel="Olvidar"
                  >
                    <IconTrash />
                    Olvidar
                  </ConfirmButton>
                </form>
              )
            }
          >
            {hasAdmin ? (
              <p>
                <StatusBadge tone="done">guardadas</StatusBadge> <code>{database.adminUser}</code>
              </p>
            ) : (
              <p className="hint">Sin credenciales de admin.</p>
            )}
            {admin && keyring && (
              <details open={!hasAdmin}>
                <summary className="hint">{hasAdmin ? "Cambiarlas" : "Guardarlas"}</summary>
                <AdminCredentialsForm databaseId={database.id} dokployHasCredentials={dokployHasCredentials} />
              </details>
            )}
            {!admin && <p className="hint">Solo un admin de keel puede gestionar las credenciales de esta base.</p>}
          </Card>
        </div>
      )}

      {tab === "actividad" &&
        (activity.length === 0 ? (
          <EmptyState icon={<IconDatabase />} title="Sin actividad">
            Lo que se haga con esta base aparece aquí.
          </EmptyState>
        ) : (
          <div className="table-wrap">
            <table className="table">
              <thead>
                <tr>
                  <th>Cuándo</th>
                  <th>Quién</th>
                  <th>Qué</th>
                  <th>Scope</th>
                </tr>
              </thead>
              <tbody>
                {activity.map((entry) => (
                  <tr key={entry.id}>
                    <td className="small">
                      <When iso={entry.at} />
                    </td>
                    <td>{entry.actor}</td>
                    <td>{ACTIVITY[entry.action]?.(entry.details ?? {}) ?? entry.action}</td>
                    <td className="small">
                      {entry.repo ? `${entry.repo} · ${entry.scope}` : <span className="muted">—</span>}
                    </td>
                  </tr>
                ))}
              </tbody>
            </table>
          </div>
        ))}

      {tab === "ajustes" && admin && (
        <div className="stack">
          <Card
            title="Nombre y conexión"
            description="El nombre en keel y, si keel no alcanza el host interno, por dónde llega."
          >
            <DatabaseSettingsForm
              databaseId={database.id}
              name={database.name}
              connectHost={database.connectHost}
              connectPort={database.connectPort}
            />
          </Card>
          <Card
            className="card-danger"
            title="Desvincular"
            description={`keel olvida esta base, sus credenciales de admin y la lista de credenciales. Siguen existiendo en ${engine}: revócalas antes si ya no se usan.`}
            action={
              <form action={unlinkDatabaseAction}>
                <input type="hidden" name="databaseId" value={database.id} />
                <ConfirmButton message={`¿Desvincular ${database.name}? Las credenciales quedan en ${engine}.`}>
                  <IconTrash />
                  Desvincular
                </ConfirmButton>
              </form>
            }
          />
        </div>
      )}
    </Page>
  );
}
