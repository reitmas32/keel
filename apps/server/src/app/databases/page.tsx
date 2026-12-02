import Link from "next/link";
import { getContext } from "@/lib/context";
import { connectAddress } from "@/lib/databases";
import { ENGINE_LABELS } from "@/lib/dokploy";
import { SECRETS_KEY_MISSING } from "@/lib/secrets";
import { IconDatabase } from "../icons";
import { requireMember, viewerIsAdmin } from "../session";
import { Card, EmptyState, Page, PageHeader, StatusBadge, When } from "../ui";
import { LinkDatabaseForm } from "./components";

export default async function DatabasesPage() {
  const viewer = await requireMember();
  const admin = viewerIsAdmin(viewer);
  const { store, keyring } = await getContext();
  const databases = await store.listDatabases();
  const roleCounts = await store.countDatabaseRoles();

  return (
    <Page crumbs={[{ label: "Bases de datos" }]}>
      <PageHeader
        title="Bases de datos"
        description="Postgres y MongoDB de Dokploy cuyos usuarios gestiona keel: crea credenciales con acceso por schema (o por base, en MongoDB), las escribe en el env de un scope sin mostrarlas, las rota y las revoca."
      />

      {!keyring && (databases.length > 0 || admin) && (
        <div className="alert" role="status">
          <strong className="alert-title">Desactivado</strong>
          <div>{SECRETS_KEY_MISSING}</div>
        </div>
      )}

      {databases.length > 0 ? (
        <div className="table-wrap">
          <table className="table plain-links">
            <thead>
              <tr>
                <th>Base</th>
                <th>Motor</th>
                <th>keel se conecta a</th>
                <th>Admin</th>
                <th>Credenciales</th>
                <th>Vinculada</th>
              </tr>
            </thead>
            <tbody>
              {databases.map((database) => {
                const address = connectAddress(database);
                const roles = roleCounts[database.id] ?? 0;
                return (
                  <tr key={database.id}>
                    <td>
                      <Link href={`/databases/${database.id}`} className="strong-link">
                        {database.name}
                      </Link>
                    </td>
                    <td>
                      <span className="tech-pill">{ENGINE_LABELS[database.engine]}</span>
                    </td>
                    <td>
                      <code>
                        {address.host}:{address.port}
                      </code>
                    </td>
                    <td>
                      {database.adminUser ? (
                        <StatusBadge tone="done">{database.adminUser}</StatusBadge>
                      ) : (
                        <StatusBadge tone="idle">solo lectura</StatusBadge>
                      )}
                    </td>
                    <td>
                      <Link href={`/databases/${database.id}`} className="underline-link">
                        {roles === 1 ? "1 credencial" : `${roles} credenciales`}
                      </Link>
                    </td>
                    <td className="muted small">
                      <When iso={database.createdAt} />
                    </td>
                  </tr>
                );
              })}
            </tbody>
          </table>
        </div>
      ) : (
        <EmptyState icon={<IconDatabase />} title="Todavía no hay bases de datos vinculadas">
          {admin ? "Vincula la primera abajo." : "Un admin de keel puede vincularlas."}
        </EmptyState>
      )}

      {admin && keyring && (
        <Card title="Vincular base de datos" description="Un Postgres o MongoDB de Dokploy, por su URL o id.">
          <LinkDatabaseForm />
        </Card>
      )}
    </Page>
  );
}
