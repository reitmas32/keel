import { notFound } from "next/navigation";
import { getContext } from "@/lib/context";
import { browseDatabaseAs, connectAddress } from "@/lib/databases";
import { formatDate } from "@/lib/format";
import { ACCESS_LABELS } from "@/lib/pg-admin";
import { SECRETS_KEY_MISSING } from "@/lib/secrets";
import { IconDatabase, IconExternal, IconTrash } from "../../icons";
import { requireMember, viewerIsAdmin } from "../../session";
import { Card, EmptyState, Page, PageHeader, StatusBadge, When } from "../../ui";
import { ConfirmButton } from "../../ui-client";
import { clearAdminAction, unlinkDatabaseAction } from "../actions";
import {
  AdminCredentialsForm,
  DatabaseSettingsForm,
  ManagedRoleRow,
  NewRoleForm,
  type ScopeOption,
} from "../components";

export default async function DatabasePage({ params }: { params: Promise<{ id: string }> }) {
  const viewer = await requireMember();
  const admin = viewerIsAdmin(viewer);
  const { store, dokploy, keyring, pg } = await getContext();
  const database = await store.getDatabase((await params).id);
  if (!database) notFound();

  const roles = await store.listDatabaseRoles(database.id);
  const scopes: ScopeOption[] = (await store.listAllScopes()).map((s) => ({
    id: s.id,
    label: `${s.repo} · ${s.alias}`,
  }));
  const scopeLabel = new Map(scopes.map((s) => [s.id, s.label]));
  const hasAdmin = Boolean(database.adminUser);
  const manageable = admin && keyring !== null && hasAdmin;

  // Live, with the admin credentials: what the new credential form offers.
  let objects: { database: string; schemas: string[] }[] = [];
  let browseError: string | undefined;
  if (manageable) {
    try {
      objects = (await browseDatabaseAs({ store, dokploy, keyring, pg }, viewer, database.id)).filter((o) => !o.error);
    } catch (error) {
      browseError = (error as Error).message;
    }
  }
  // Whether Dokploy exposes the credentials it created the Postgres with ("usar las de Dokploy").
  let dokployHasCredentials = false;
  if (admin && keyring && !hasAdmin) {
    try {
      const service = await dokploy.findPostgres(database.dokployId);
      dokployHasCredentials = Boolean(service?.databaseUser && service.databasePassword);
    } catch {
      // Dokploy down: the form still takes them by hand.
    }
  }
  const address = connectAddress(database);

  return (
    <Page
      crumbs={[
        { label: "Apps", href: "/apps" },
        { label: "Bases de datos", href: "/apps#bases-de-datos" },
        { label: database.name },
      ]}
    >
      <PageHeader
        title={database.name}
        description={
          <>
            Postgres de Dokploy ·{" "}
            <a className="link external-link" href={database.dokployUrl} target="_blank" rel="noreferrer">
              abrir en Dokploy <IconExternal />
            </a>
          </>
        }
      />
      <div className="stack">
        {!keyring && (
          <div className="alert" role="alert">
            <strong className="alert-title">Gestión de credenciales desactivada</strong>
            <div>{SECRETS_KEY_MISSING}</div>
          </div>
        )}

        <Card title="Conexión" description="Lo que keel leyó de Dokploy (postgres.one).">
          <dl className="meta-list">
            <dt>Host interno</dt>
            <dd>
              <code>
                {database.host}:{database.port}
              </code>{" "}
              <span className="muted small">— lo que usan los DSN que keel escribe</span>
            </dd>
            <dt>Base</dt>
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
          {admin && (
            <DatabaseSettingsForm
              databaseId={database.id}
              name={database.name}
              connectHost={database.connectHost}
              connectPort={database.connectPort}
            />
          )}
        </Card>

        <Card
          title="Credenciales de admin"
          description="Con ellas keel crea, rota y revoca roles. Se guardan cifradas (AES-256-GCM con KEEL_SECRETS_KEY) y nunca se muestran. Sin ellas, esta base solo se ve."
          action={
            admin &&
            hasAdmin && (
              <form action={clearAdminAction}>
                <input type="hidden" name="databaseId" value={database.id} />
                <ConfirmButton
                  message="keel olvida las credenciales de admin. Los roles que creó siguen en Postgres, pero no podrás rotarlos ni revocarlos desde keel hasta guardarlas de nuevo."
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
              <StatusBadge tone="done">guardadas</StatusBadge> <code>{database.adminUser}</code>{" "}
              <span className="muted small">
                ({database.adminSource === "dokploy" ? "de Dokploy" : "escritas a mano"}
                {database.adminCheckedAt && (
                  <>
                    , conexión probada <When iso={database.adminCheckedAt} />
                  </>
                )}
                )
              </span>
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

        <Card
          title="Credenciales gestionadas"
          description="Roles de Postgres que keel creó en esta base. Su contraseña está cifrada en keel; no se vuelve a mostrar."
        >
          {roles.length === 0 ? (
            <EmptyState icon={<IconDatabase />} title="Sin credenciales">
              {manageable ? "Crea la primera abajo." : "Todavía no hay roles gestionados por keel."}
            </EmptyState>
          ) : (
            <div className="table-wrap">
              <table className="table">
                <thead>
                  <tr>
                    <th>Rol</th>
                    <th>Acceso</th>
                    <th>DSN en</th>
                    <th>Creado</th>
                    {manageable && (
                      <th>
                        <span className="sr-only">Acciones</span>
                      </th>
                    )}
                  </tr>
                </thead>
                <tbody>
                  {roles.map((role) => {
                    const writesTo =
                      role.scopeId && role.envVariable
                        ? `${scopeLabel.get(role.scopeId) ?? "scope"} → ${role.envVariable}`
                        : null;
                    const cells = (
                      <>
                        <td>
                          <code>{role.roleName}</code>
                        </td>
                        <td>
                          <ul className="plain-list small">
                            {role.grants.map((g) => (
                              <li key={`${g.database}.${g.schema}`}>
                                <code>
                                  {g.database}.{g.schema}
                                </code>{" "}
                                <span className="muted">{ACCESS_LABELS[g.level]}</span>
                              </li>
                            ))}
                          </ul>
                        </td>
                        <td className="small">{writesTo ?? <span className="muted">mostrado una vez</span>}</td>
                        <td className="small">
                          <When iso={role.createdAt} />
                          {role.createdBy && <div className="muted">por {role.createdBy}</div>}
                          {role.rotatedAt && (
                            <div className="muted">
                              rotada <When iso={role.rotatedAt} />
                            </div>
                          )}
                        </td>
                      </>
                    );
                    return manageable ? (
                      <ManagedRoleRow
                        key={role.id}
                        databaseId={database.id}
                        roleId={role.id}
                        roleName={role.roleName}
                        writesTo={writesTo}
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
        </Card>

        {manageable && (
          <Card
            title="Nueva credencial"
            description="Un rol de Postgres con su contraseña generada por keel y acceso a los schemas que elijas. Las bases y schemas se leen en vivo con las credenciales de admin."
          >
            {browseError ? (
              <p className="error" role="alert">
                {browseError}
              </p>
            ) : (
              <NewRoleForm
                databaseId={database.id}
                objects={objects}
                scopes={scopes}
                defaultDatabase={database.databaseName}
              />
            )}
          </Card>
        )}

        {admin && (
          <Card
            className="card-danger"
            title="Desvincular"
            description="keel olvida esta base, sus credenciales de admin y la lista de roles. Los roles siguen existiendo en Postgres: revócalos antes si ya no se usan."
            action={
              <form action={unlinkDatabaseAction}>
                <input type="hidden" name="databaseId" value={database.id} />
                <ConfirmButton message={`¿Desvincular ${database.name}? Los roles quedan en Postgres.`}>
                  <IconTrash />
                  Desvincular
                </ConfirmButton>
              </form>
            }
          />
        )}
      </div>
    </Page>
  );
}
