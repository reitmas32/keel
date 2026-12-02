"use client";

import { type ReactNode, useActionState, useEffect, useRef, useState } from "react";
import { createPortal } from "react-dom";
import { IconPlus, IconRefresh, IconTrash } from "../icons";
import { ConfirmButton, TokenNotice } from "../ui-client";
import {
  createRoleAction,
  type DatabaseFormState,
  linkDatabaseAction,
  revokeRoleAction,
  rotateRoleAction,
  setAdminAction,
  updateDatabaseAction,
} from "./actions";

type Level = "read" | "write" | "readwrite" | "owner";

type Engine = "postgres" | "mongo";

const MONGO_LEVELS: { value: Level; label: string; hint: string }[] = [
  { value: "read", label: "Solo lectura", hint: "Rol read en la base." },
  {
    value: "readwrite",
    label: "Lectura y escritura",
    hint: "Rol readWrite: lee, escribe y crea colecciones e índices.",
  },
  {
    value: "owner",
    label: "Dueño de la base",
    hint: "Rol dbOwner. La base puede ser nueva: MongoDB la crea con la primera escritura.",
  },
];

const LEVELS: { value: Level; label: string; hint: string }[] = [
  { value: "read", label: "Solo lectura", hint: "SELECT en sus tablas, también las que se creen después." },
  {
    value: "write",
    label: "Sin borrar",
    hint: "SELECT, INSERT y UPDATE: lo que suele necesitar una app. Ni DELETE ni cambios al schema.",
  },
  {
    value: "readwrite",
    label: "Lectura y escritura",
    hint: "SELECT, INSERT, UPDATE y DELETE; no crea ni altera tablas.",
  },
  {
    value: "owner",
    label: "Dueño de un schema nuevo",
    hint: "keel crea el schema con CREATE SCHEMA … AUTHORIZATION: el rol corre sus migraciones ahí.",
  },
];

function FormError({ error }: { error: string | undefined }) {
  return error ? (
    <p className="error" role="alert">
      {error}
    </p>
  ) : null;
}

function Notice({ state }: { state: DatabaseFormState }) {
  return state.notice && !state.password ? (
    <p className="hint" role="status">
      {state.notice}
    </p>
  ) : null;
}

/** What keel did with a new password: where it wrote the DSN, or the password and DSN, once. */
export function SecretResult({ state }: { state: DatabaseFormState }) {
  return (
    <>
      {state.written && (
        <div className="alert" role="status">
          <strong className="alert-title">{state.notice}</strong>
          <div>
            DSN escrito en <code>{state.written}</code>, sin mostrarlo. Redespliega el servicio para que lo lea.
          </div>
        </div>
      )}
      {state.envError && (
        <p className="error" role="alert">
          {state.envError}
        </p>
      )}
      {state.password && state.dsn && (
        <TokenNotice
          token={state.dsn}
          title={`${state.notice ?? ""} Guarda el DSN ahora: no se vuelve a mostrar.`}
          hint={
            <>
              Usa la dirección interna de Dokploy: funciona desde servicios en el mismo servidor que la base. La
              contraseña sola: <code>{state.password}</code>
            </>
          }
        />
      )}
      {state.warnings && state.warnings.length > 0 && (
        <ul className="plain-list hint">
          {state.warnings.map((w) => (
            <li key={w}>⚠ {w}</li>
          ))}
        </ul>
      )}
    </>
  );
}

export function LinkDatabaseForm() {
  const [state, action, pending] = useActionState<DatabaseFormState, FormData>(linkDatabaseAction, {});
  return (
    <>
      <form action={action} className="form-stack">
        <div className="field">
          <label className="label" htmlFor="db-dokploy">
            URL o id del Postgres o MongoDB en Dokploy
          </label>
          <input
            id="db-dokploy"
            className="input"
            name="dokploy"
            required
            placeholder="https://dokploy…/services/postgres/… o …/services/mongo/…"
          />
        </div>
        <div className="field">
          <label className="label" htmlFor="db-name">
            Nombre <span className="muted">(opcional)</span>
          </label>
          <input id="db-name" className="input" name="name" placeholder="Konectus dev" />
        </div>
        <details>
          <summary className="hint">¿keel corre en otro servidor que la base?</summary>
          <div className="form-stack">
            <p className="hint">
              keel se conecta por la red interna de Dokploy, que solo alcanza bases del mismo servidor. Si la base está
              en otro (p.ej. keel en OPS y la base en DEV 1), pon una dirección que keel sí alcance: su IP de Tailscale
              y el puerto publicado de la base.
            </p>
            <div className="field">
              <label className="label" htmlFor="db-connect-host">
                Host de conexión
              </label>
              <input id="db-connect-host" className="input" name="connectHost" placeholder="100.64.0.7" />
            </div>
            <div className="field">
              <label className="label" htmlFor="db-connect-port">
                Puerto
              </label>
              <input id="db-connect-port" className="input" name="connectPort" inputMode="numeric" placeholder="5432" />
            </div>
          </div>
        </details>
        <button type="submit" className="btn" disabled={pending}>
          <IconPlus />
          {pending ? "Vinculando…" : "Vincular base de datos"}
        </button>
      </form>
      <FormError error={state.error} />
    </>
  );
}

export function DatabaseSettingsForm({
  databaseId,
  name,
  connectHost,
  connectPort,
}: {
  databaseId: string;
  name: string;
  connectHost: string | null;
  connectPort: number | null;
}) {
  const [state, action, pending] = useActionState<DatabaseFormState, FormData>(
    updateDatabaseAction.bind(null, databaseId),
    {},
  );
  return (
    <form action={action} className="form-panel">
      <div className="form-grid">
        <div className="field span-4">
          <label className="label" htmlFor="dbs-name">
            Nombre
          </label>
          <input id="dbs-name" className="input" name="name" defaultValue={name} />
        </div>
        <div className="field span-5">
          <label className="label" htmlFor="dbs-host">
            Host de conexión de keel
          </label>
          <input
            id="dbs-host"
            className="input"
            name="connectHost"
            defaultValue={connectHost ?? ""}
            placeholder="vacío: la dirección interna"
          />
        </div>
        <div className="field span-3">
          <label className="label" htmlFor="dbs-port">
            Puerto
          </label>
          <input
            id="dbs-port"
            className="input"
            name="connectPort"
            inputMode="numeric"
            defaultValue={connectPort ?? ""}
            placeholder="5432"
          />
        </div>
      </div>
      <div className="form-actions">
        <Notice state={state} />
        <button type="submit" className="btn btn-outline" disabled={pending}>
          {pending ? "Guardando…" : "Guardar"}
        </button>
      </div>
      <FormError error={state.error} />
    </form>
  );
}

export function AdminCredentialsForm({
  databaseId,
  dokployHasCredentials,
}: {
  databaseId: string;
  /** Whether Dokploy's postgres.one exposes the user and password it created the service with. */
  dokployHasCredentials: boolean;
}) {
  const [state, action, pending] = useActionState<DatabaseFormState, FormData>(
    setAdminAction.bind(null, databaseId),
    {},
  );
  const [source, setSource] = useState<"dokploy" | "manual">(dokployHasCredentials ? "dokploy" : "manual");
  return (
    <form action={action} className="form-stack">
      <div className="segmented" role="radiogroup" aria-label="Origen de las credenciales">
        <label>
          <input
            type="radio"
            name="source"
            value="dokploy"
            checked={source === "dokploy"}
            disabled={!dokployHasCredentials}
            onChange={() => setSource("dokploy")}
          />
          Usar las de Dokploy
        </label>
        <label>
          <input
            type="radio"
            name="source"
            value="manual"
            checked={source === "manual"}
            onChange={() => setSource("manual")}
          />
          Escribirlas
        </label>
      </div>
      {source === "dokploy" ? (
        <p className="hint">
          keel lee el usuario y la contraseña con que Dokploy creó la base (su superusuario), prueba la conexión y los
          guarda cifrados.
        </p>
      ) : (
        <div className="form-grid">
          <div className="field span-6">
            <label className="label" htmlFor="dba-user">
              Usuario
            </label>
            <input id="dba-user" className="input" name="user" required autoComplete="off" />
          </div>
          <div className="field span-6">
            <label className="label" htmlFor="dba-password">
              Contraseña
            </label>
            <input
              id="dba-password"
              className="input"
              name="password"
              type="password"
              required
              autoComplete="new-password"
            />
          </div>
        </div>
      )}
      <div className="form-actions">
        <Notice state={state} />
        <button type="submit" className="btn" disabled={pending}>
          {pending ? "Probando conexión…" : "Probar y guardar"}
        </button>
      </div>
      <FormError error={state.error} />
    </form>
  );
}

interface GrantRow {
  key: number;
  database: string;
  schema: string;
  level: Level;
}

export interface ScopeOption {
  id: string;
  label: string;
}

/**
 * The new credential: a role name, what it reaches (databases and schemas listed live with the admin credentials, one
 * row each) and where its DSN goes. keel generates the password.
 */
export function NewRoleForm({
  databaseId,
  engine,
  objects,
  scopes,
  defaultDatabase,
}: {
  databaseId: string;
  engine: Engine;
  objects: { database: string; schemas: string[] }[];
  scopes: ScopeOption[];
  defaultDatabase: string;
}) {
  const [state, action, pending] = useActionState<DatabaseFormState, FormData>(
    createRoleAction.bind(null, databaseId),
    {},
  );
  const mongo = engine === "mongo";
  const levels = mongo ? MONGO_LEVELS : LEVELS;
  const variable = mongo ? "MONGO_URL" : "POSTGRES_DSN";
  const firstDb = objects.find((o) => o.database === defaultDatabase)?.database ?? objects[0]?.database ?? "";
  const nextKey = useRef(1);
  const [roleName, setRoleName] = useState("");
  const [rows, setRows] = useState<GrantRow[]>([{ key: 0, database: firstDb, schema: "", level: "owner" }]);
  const [target, setTarget] = useState<"scope" | "show">(scopes.length > 0 ? "scope" : "show");
  const [scopeId, setScopeId] = useState(scopes[0]?.id ?? "");
  const [envVariable, setEnvVariable] = useState("");
  const form = useRef<HTMLFormElement>(null);

  useEffect(() => {
    if (!state.ok) return;
    form.current?.reset();
    setRoleName("");
    setEnvVariable("");
    setRows([{ key: 0, database: firstDb, schema: "", level: "owner" }]);
  }, [state, firstDb]);

  const update = (key: number, change: Partial<GrantRow>) =>
    setRows((current) => current.map((r) => (r.key === key ? { ...r, ...change } : r)));
  const schemasOf = (database: string) => objects.find((o) => o.database === database)?.schemas ?? [];
  // In MongoDB a row is a database (an owner's may be new, by default named after the role) and there is no schema.
  const grants = rows.map(({ database, schema, level }) =>
    mongo
      ? { database: level === "owner" ? schema || roleName : database, schema: "", level }
      : {
          database,
          // An owner row without a name gets the role's name, the usual convention.
          schema: level === "owner" ? schema || roleName : schema,
          level,
        },
  );

  const scopeLabel = scopes.find((s) => s.id === scopeId)?.label;
  const levelWord = {
    read: "lectura en",
    write: "escritura sin borrar en",
    readwrite: "lectura y escritura en",
    owner: "dueño de",
  } as const;
  const summary = grants
    .filter((g) => g.database && (mongo || g.schema))
    .map((g) => `${levelWord[g.level]} ${mongo ? g.database : `${g.database}.${g.schema}`}`);

  return (
    <>
      <form ref={form} action={action} className="form-panel cred-form">
        <section className="cred-step">
          <div className="cred-step-head">
            <span className="cred-step-num">1</span>
            <div>
              <h4 className="cred-step-title">Rol</h4>
              <p className="hint">Minúsculas, números y _. keel genera la contraseña.</p>
            </div>
          </div>
          <div className="cred-step-body">
            <input
              id="role-name"
              aria-label="Nombre del rol"
              className="input cred-role-input"
              name="roleName"
              required
              pattern="[a-z_][a-z0-9_]*"
              maxLength={63}
              value={roleName}
              onChange={(e) => setRoleName(e.target.value)}
              placeholder="webhooks_dev"
            />
          </div>
        </section>

        <section className="cred-step">
          <div className="cred-step-head">
            <span className="cred-step-num">2</span>
            <div>
              <h4 className="cred-step-title">Acceso</h4>
              <p className="hint">
                {mongo ? "Una fila por base que el rol puede usar." : "Una fila por schema que el rol puede usar."}
              </p>
            </div>
          </div>
          <div className="cred-step-body grant-rows">
            {rows.map((row) => {
              const level = levels.find((l) => l.value === row.level);
              // MongoDB: an owner row names a (new) database instead of picking one.
              const pickDatabase = !(mongo && row.level === "owner");
              return (
                <div key={row.key} className="grant-row">
                  <div className="grant-row-top">
                    <div className="segmented" role="radiogroup" aria-label="Nivel de acceso">
                      {levels.map((l) => (
                        <label key={l.value}>
                          <input
                            type="radio"
                            name={`grant-level-${row.key}`}
                            value={l.value}
                            checked={row.level === l.value}
                            onChange={() => update(row.key, { level: l.value, schema: "" })}
                          />
                          {l.label}
                        </label>
                      ))}
                    </div>
                    <button
                      type="button"
                      className="btn btn-ghost btn-sm"
                      aria-label="Quitar acceso"
                      title="Quitar acceso"
                      disabled={rows.length === 1}
                      onClick={() => setRows((current) => current.filter((r) => r.key !== row.key))}
                    >
                      <IconTrash />
                    </button>
                  </div>
                  <div className="grant-row-fields">
                    {pickDatabase && (
                      <div className="field">
                        <label className="label" htmlFor={`grant-db-${row.key}`}>
                          Base
                        </label>
                        <select
                          id={`grant-db-${row.key}`}
                          className="input"
                          value={row.database}
                          onChange={(e) => update(row.key, { database: e.target.value, schema: "" })}
                        >
                          {objects.map((o) => (
                            <option key={o.database} value={o.database}>
                              {o.database}
                            </option>
                          ))}
                        </select>
                      </div>
                    )}
                    {(!mongo || row.level === "owner") && (
                      <div className="field">
                        <label className="label" htmlFor={`grant-schema-${row.key}`}>
                          {mongo ? "Base (nueva o existente)" : row.level === "owner" ? "Schema nuevo" : "Schema"}
                        </label>
                        {row.level === "owner" ? (
                          <input
                            id={`grant-schema-${row.key}`}
                            className="input"
                            pattern={mongo ? undefined : "[a-z_][a-z0-9_]*"}
                            value={row.schema}
                            onChange={(e) => update(row.key, { schema: e.target.value })}
                            placeholder={roleName || "webhooks"}
                          />
                        ) : (
                          <select
                            id={`grant-schema-${row.key}`}
                            className="input"
                            required
                            value={row.schema}
                            onChange={(e) => update(row.key, { schema: e.target.value })}
                          >
                            <option value="">Elige…</option>
                            {schemasOf(row.database).map((s) => (
                              <option key={s} value={s}>
                                {s}
                              </option>
                            ))}
                          </select>
                        )}
                      </div>
                    )}
                  </div>
                  <p className="field-hint">{level?.hint}</p>
                </div>
              );
            })}
            <button
              type="button"
              className="grant-add"
              onClick={() =>
                setRows((current) => [
                  ...current,
                  { key: nextKey.current++, database: firstDb, schema: "", level: "read" },
                ])
              }
            >
              <IconPlus />
              {mongo ? "Otra base" : "Otro schema"}
            </button>
          </div>
        </section>
        <input type="hidden" name="grants" value={JSON.stringify(grants)} />

        <section className="cred-step">
          <div className="cred-step-head">
            <span className="cred-step-num">3</span>
            <div>
              <h4 className="cred-step-title">{mongo ? "URL de conexión" : "DSN"}</h4>
              <p className="hint">Dónde deja keel la cadena de conexión con la contraseña.</p>
            </div>
          </div>
          <div className="cred-step-body">
            <div className="choice-cards" role="radiogroup" aria-label="Qué hacer con el DSN">
              <label className="choice-card">
                <input
                  type="radio"
                  name="target"
                  value="scope"
                  checked={target === "scope"}
                  disabled={scopes.length === 0}
                  onChange={() => setTarget("scope")}
                />
                <span className="choice-card-title">En el env de un scope</span>
                <span className="choice-card-text">
                  {scopes.length === 0
                    ? "No hay scopes donde escribirlo."
                    : "keel lo escribe en Dokploy sin mostrarlo. Nadie lo ve."}
                </span>
              </label>
              <label className="choice-card">
                <input
                  type="radio"
                  name="target"
                  value="show"
                  checked={target === "show"}
                  onChange={() => setTarget("show")}
                />
                <span className="choice-card-title">Mostrarlo una vez</span>
                <span className="choice-card-text">Lo copias tú; keel no lo vuelve a mostrar.</span>
              </label>
            </div>
            {target === "scope" && (
              <>
                <div className="form-grid">
                  <div className="field span-7">
                    <label className="label" htmlFor="role-scope">
                      Scope
                    </label>
                    <select
                      id="role-scope"
                      className="input"
                      name="scopeId"
                      required
                      value={scopeId}
                      onChange={(e) => setScopeId(e.target.value)}
                    >
                      {scopes.map((s) => (
                        <option key={s.id} value={s.id}>
                          {s.label}
                        </option>
                      ))}
                    </select>
                  </div>
                  <div className="field span-5">
                    <label className="label" htmlFor="role-variable">
                      Variable
                    </label>
                    <input
                      id="role-variable"
                      className="input"
                      name="envVariable"
                      pattern="[A-Za-z_][A-Za-z0-9_]*"
                      placeholder={variable}
                      value={envVariable}
                      onChange={(e) => setEnvVariable(e.target.value)}
                    />
                  </div>
                </div>
                <p className="field-hint">
                  En un Compose, la variable debe llegar al contenedor (<code>env_file</code> o{" "}
                  <code>${`{${envVariable || variable}}`}</code>). Redespliega el servicio para que la tome.
                </p>
              </>
            )}
          </div>
        </section>

        <div className="cred-footer">
          <p className="cred-summary">
            {roleName && summary.length > 0 ? (
              <>
                Se crea <code>{roleName}</code> con {summary.join(", ")}
                {target === "scope" && scopeLabel ? (
                  <>
                    {" "}
                    · {envVariable || variable} en {scopeLabel}
                  </>
                ) : (
                  " · el DSN se muestra una vez"
                )}
                .
              </>
            ) : (
              <span className="muted">Pon un nombre y elige a qué tiene acceso.</span>
            )}
          </p>
          <button type="submit" className="btn" disabled={pending || objects.length === 0}>
            <IconPlus />
            {pending ? "Creando…" : "Crear credencial"}
          </button>
        </div>
        <FormError error={state.error} />
      </form>
      <SecretResult state={state} />
    </>
  );
}

/**
 * A managed role's row with its rotate and revoke buttons. The cells come from the server; a rotation's result (the
 * new DSN, shown once, or where keel wrote it) shows under the table, in `ROLE_RESULT_SLOT`, so a long DSN doesn't
 * widen it.
 */
export const ROLE_RESULT_SLOT = "role-result-slot";

export function ManagedRoleRow({
  engine,
  databaseId,
  roleId,
  roleName,
  writesTo,
  children,
}: {
  engine: Engine;
  databaseId: string;
  roleId: string;
  roleName: string;
  /** Where its DSN lives, if keel wrote it to a scope. */
  writesTo: string | null;
  /** The row's other cells. */
  children: ReactNode;
}) {
  const [rotated, rotate, rotating] = useActionState<DatabaseFormState, FormData>(
    rotateRoleAction.bind(null, databaseId, roleId),
    {},
  );
  const [revoked, revoke, revoking] = useActionState<DatabaseFormState, FormData>(
    revokeRoleAction.bind(null, databaseId, roleId),
    {},
  );
  const error = rotated.error ?? revoked.error;
  const showResult = Boolean(error || rotated.password || rotated.written || rotated.envError);
  const [slot, setSlot] = useState<HTMLElement | null>(null);
  useEffect(() => setSlot(document.getElementById(ROLE_RESULT_SLOT)), []);
  return (
    <>
      <tr>
        {children}
        <td>
          <div className="row-actions">
            <form action={rotate}>
              <ConfirmButton
                variant="outline"
                size="sm"
                disabled={rotating}
                title={`¿Rotar la contraseña de ${roleName}?`}
                message={
                  writesTo
                    ? `La actual deja de funcionar ya. keel escribe el DSN nuevo en ${writesTo}; redespliega el servicio después.`
                    : "La actual deja de funcionar ya. keel te muestra la nueva una sola vez."
                }
                confirmLabel="Rotar"
              >
                <IconRefresh />
                {rotating ? "Rotando…" : "Rotar"}
              </ConfirmButton>
            </form>
            <form action={revoke}>
              <ConfirmButton
                size="sm"
                disabled={revoking}
                title={`¿Revocar ${roleName}?`}
                message={
                  engine === "mongo"
                    ? "keel borra el usuario en MongoDB (dropUser). Sus bases y datos se quedan. El DSN que quede en un env deja de funcionar."
                    : "keel le quita todos los permisos y borra el rol en Postgres (REVOKE + DROP ROLE). Lo que el rol era dueño (sus schemas y datos) pasa al admin; no se borra. El DSN que quede en un env deja de funcionar."
                }
                confirmLabel="Revocar"
              >
                <IconTrash />
                {revoking ? "Revocando…" : "Revocar"}
              </ConfirmButton>
            </form>
          </div>
        </td>
      </tr>
      {showResult &&
        slot &&
        createPortal(
          <div className="stack" style={{ gap: "0.5rem" }}>
            <FormError error={error} />
            <SecretResult state={rotated} />
          </div>,
          slot,
        )}
    </>
  );
}
