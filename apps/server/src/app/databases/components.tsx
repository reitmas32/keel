"use client";

import { type ReactNode, useActionState, useEffect, useId, useRef, useState } from "react";
import { createPortal } from "react-dom";
import { IconPencil, IconPlus, IconRefresh, IconTrash } from "../icons";
import { ConfirmButton, TokenNotice, useBackdropClose } from "../ui-client";
import {
  createRoleAction,
  type DatabaseFormState,
  linkDatabaseAction,
  revokeRoleAction,
  rotateRoleAction,
  setAdminAction,
  updateDatabaseAction,
  updateRoleAccessAction,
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
  { value: "read", label: "Lectura", hint: "SELECT en sus tablas, también las que se creen después." },
  {
    value: "write",
    label: "Escritura",
    hint: "SELECT, INSERT y UPDATE: lo que suele necesitar una app. Ni DELETE ni cambios al schema.",
  },
  {
    value: "readwrite",
    label: "Escritura y borrado",
    hint: "SELECT, INSERT, UPDATE y DELETE; no crea ni altera tablas.",
  },
  {
    value: "owner",
    label: "Dueño",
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

/** «Vincular base de datos»: a button (top right of the list) that opens the form in a dialog. On success it goes to the new database. */
export function LinkDatabaseDialog() {
  const [state, action, pending] = useActionState<DatabaseFormState, FormData>(linkDatabaseAction, {});
  const dialog = useRef<HTMLDialogElement>(null);
  useBackdropClose(dialog);
  const uid = useId();
  return (
    <>
      <button type="button" className="btn" onClick={() => dialog.current?.showModal()}>
        <IconPlus />
        Vincular base de datos
      </button>
      <dialog ref={dialog} className="dialog modal-md" aria-labelledby={`${uid}-title`}>
        <form action={action} className="drawer-form">
          <div className="drawer-head">
            <div>
              <h2 className="dialog-title" id={`${uid}-title`}>
                Vincular base de datos
              </h2>
              <p className="hint">Un Postgres o MongoDB de Dokploy, por su URL o id.</p>
            </div>
            <button
              type="button"
              className="btn btn-ghost btn-sm drawer-close"
              aria-label="Cerrar"
              onClick={() => dialog.current?.close()}
            >
              ✕
            </button>
          </div>
          <div className="drawer-body form-stack">
            <div className="field">
              <label className="label" htmlFor={`${uid}-dokploy`}>
                URL o id del Postgres o MongoDB en Dokploy
              </label>
              <input
                id={`${uid}-dokploy`}
                className="input"
                name="dokploy"
                required
                placeholder="https://dokploy…/services/postgres/… o …/services/mongo/…"
              />
            </div>
            <div className="field">
              <label className="label" htmlFor={`${uid}-name`}>
                Nombre <span className="muted">(opcional)</span>
              </label>
              <input id={`${uid}-name`} className="input" name="name" placeholder="Konectus dev" />
            </div>
            <details>
              <summary className="hint">¿keel corre en otro servidor que la base?</summary>
              <div className="form-stack">
                <p className="hint">
                  keel se conecta por la red interna de Dokploy, que solo alcanza bases del mismo servidor. Si la base
                  está en otro (p.ej. keel en OPS y la base en DEV 1), pon una dirección que keel sí alcance: su IP de
                  Tailscale y el puerto publicado de la base.
                </p>
                <div className="field">
                  <label className="label" htmlFor={`${uid}-connect-host`}>
                    Host de conexión
                  </label>
                  <input id={`${uid}-connect-host`} className="input" name="connectHost" placeholder="100.64.0.7" />
                </div>
                <div className="field">
                  <label className="label" htmlFor={`${uid}-connect-port`}>
                    Puerto
                  </label>
                  <input
                    id={`${uid}-connect-port`}
                    className="input"
                    name="connectPort"
                    inputMode="numeric"
                    placeholder="5432"
                  />
                </div>
              </div>
            </details>
            <FormError error={state.error} />
          </div>
          <div className="drawer-foot">
            <button type="button" className="btn btn-outline" onClick={() => dialog.current?.close()}>
              Cancelar
            </button>
            <button type="submit" className="btn" disabled={pending}>
              {pending ? "Vinculando…" : "Vincular"}
            </button>
          </div>
        </form>
      </dialog>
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
  /** Only these tables (a grant made by a catalog); kept as it is when editing. */
  tables?: string[];
  /** An owner of a schema that existed before (taken over, or this role's already). */
  existing?: boolean;
  /** Also CREATE on the database, to create schemas (Postgres). */
  createSchemas?: boolean;
  /** A row of the role as it is now: an owner's schema name can't change. */
  current?: boolean;
}

type Grant = {
  database: string;
  schema: string;
  level: Level;
  tables?: string[];
  existing?: boolean;
  createSchemas?: boolean;
};

/** The grants the rows stand for. In MongoDB a row is a database (an owner's may be new, by default named after the role). */
function grantsOfRows(rows: GrantRow[], mongo: boolean, roleName: string): Grant[] {
  return rows.map(({ database, schema, level, tables, existing, createSchemas }) =>
    mongo
      ? { database: level === "owner" ? schema || roleName : database, schema: "", level }
      : {
          database,
          // An owner row without a name gets the role's name, the usual convention.
          schema: level === "owner" ? schema || roleName : schema,
          level,
          ...(tables?.length && level !== "owner" ? { tables } : {}),
          ...(existing && level === "owner" ? { existing: true } : {}),
          ...(createSchemas ? { createSchemas: true } : {}),
        },
  );
}

/** One card per access: its level, the database and the schema (or, in MongoDB, the database alone). */
function AccessEditor({
  engine,
  objects,
  rows,
  setRows,
  roleName,
  nextKey,
  defaultDatabase,
}: {
  engine: Engine;
  objects: { database: string; schemas: string[] }[];
  rows: GrantRow[];
  setRows: (update: (rows: GrantRow[]) => GrantRow[]) => void;
  roleName: string;
  nextKey: { current: number };
  defaultDatabase: string;
}) {
  const mongo = engine === "mongo";
  const levels = mongo ? MONGO_LEVELS : LEVELS;
  const firstDb = defaultDatabase;
  const update = (key: number, change: Partial<GrantRow>) =>
    setRows((current) => current.map((r) => (r.key === key ? { ...r, ...change } : r)));
  const schemasOf = (database: string) => objects.find((o) => o.database === database)?.schemas ?? [];
  return (
    <div className="cred-step-body grant-rows">
      {rows.map((row) => {
        const level = levels.find((l) => l.value === row.level);
        // MongoDB: an owner row names a (new) database instead of picking one.
        const pickDatabase = !(mongo && row.level === "owner");
        // A row the role already has: its database and schema stay; only the level changes.
        const fixed = Boolean(row.current);
        const hint =
          fixed && row.level === "owner" && !mongo
            ? "El schema y lo que tiene son del rol. Quitarlo o bajarle el nivel los pasa al admin; nada se borra."
            : level?.hint;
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
                      onChange={() =>
                        update(
                          row.key,
                          fixed
                            ? { level: l.value, existing: l.value === "owner", tables: undefined }
                            : { level: l.value, schema: "" },
                        )
                      }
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
                    disabled={fixed}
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
                    {mongo ? "Base (nueva o existente)" : row.level === "owner" && !fixed ? "Schema nuevo" : "Schema"}
                  </label>
                  {fixed ? (
                    <input id={`grant-schema-${row.key}`} className="input" value={row.schema} disabled />
                  ) : row.level === "owner" ? (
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
            {row.tables?.length ? (
              <p className="field-hint">
                Solo las tablas {row.tables.join(", ")} (las de otras tablas del schema no). Para cambiarlas usa el
                catálogo de roles o <code>keel db apply</code>.
              </p>
            ) : null}
            {!row.tables?.length && <p className="field-hint">{hint}</p>}
            {!mongo && (
              <label className="grant-check">
                <input
                  type="checkbox"
                  checked={row.createSchemas === true}
                  onChange={(e) => update(row.key, { createSchemas: e.target.checked })}
                />
                <span>
                  Puede crear schemas en {row.database || "la base"}
                  <small>
                    Para apps que corren <code>CREATE SCHEMA IF NOT EXISTS</code> al arrancar: Postgres lo pide aunque
                    el schema ya exista. Los schemas que cree serán suyos.
                  </small>
                </span>
              </label>
            )}
          </div>
        );
      })}
      <button
        type="button"
        className="grant-add"
        onClick={() =>
          setRows((current) => [...current, { key: nextKey.current++, database: firstDb, schema: "", level: "read" }])
        }
      >
        <IconPlus />
        {mongo ? "Otra base" : "Otro schema"}
      </button>
    </div>
  );
}

export interface ScopeOption {
  id: string;
  label: string;
}

/**
 * The new credential: a role name, what it reaches (databases and schemas listed live with the admin credentials, one
 * row each) and where its DSN goes. keel generates the password.
 */
export function NewRoleDialog({
  databaseId,
  engine,
  objects,
  scopes,
  defaultDatabase,
  browseError,
}: {
  databaseId: string;
  engine: Engine;
  objects: { database: string; schemas: string[] }[];
  scopes: ScopeOption[];
  defaultDatabase: string;
  /** Why the databases and schemas couldn't be read: the form can't be filled. */
  browseError?: string;
}) {
  const [state, action, pending] = useActionState<DatabaseFormState, FormData>(
    createRoleAction.bind(null, databaseId),
    {},
  );
  const dialog = useRef<HTMLDialogElement>(null);
  useBackdropClose(dialog);
  const uid = useId();
  const slot = useResultSlot();
  const mongo = engine === "mongo";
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
    dialog.current?.close();
    form.current?.reset();
    setRoleName("");
    setEnvVariable("");
    setRows([{ key: 0, database: firstDb, schema: "", level: "owner" }]);
  }, [state, firstDb]);

  const grants = grantsOfRows(rows, mongo, roleName);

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
      <button type="button" className="btn" onClick={() => dialog.current?.showModal()}>
        <IconPlus />
        Nueva credencial
      </button>
      {state.ok && slot && createPortal(<SecretResult state={state} />, slot)}
      <dialog ref={dialog} className="dialog modal-lg" aria-labelledby={`${uid}-title`}>
        <div className="drawer-head">
          <div>
            <h2 className="dialog-title" id={`${uid}-title`}>
              Nueva credencial
            </h2>
            <p className="hint">
              {mongo
                ? "Un usuario de MongoDB con su contraseña generada por keel y un rol en cada base que elijas."
                : "Un rol de Postgres con su contraseña generada por keel y acceso a los schemas que elijas."}
            </p>
          </div>
          <button
            type="button"
            className="btn btn-ghost btn-sm drawer-close"
            aria-label="Cerrar"
            onClick={() => dialog.current?.close()}
          >
            ✕
          </button>
        </div>
        {browseError ? (
          <div className="drawer-body">
            <p className="error" role="alert">
              {browseError}
            </p>
          </div>
        ) : (
          <form ref={form} action={action} className="drawer-form">
            <div className="drawer-body cred-form">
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
                      {mongo
                        ? "Una fila por base que el rol puede usar."
                        : "Una fila por schema que el rol puede usar."}
                    </p>
                  </div>
                </div>
                <AccessEditor
                  engine={engine}
                  objects={objects}
                  rows={rows}
                  setRows={setRows}
                  roleName={roleName}
                  nextKey={nextKey}
                  defaultDatabase={firstDb}
                />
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

              <FormError error={state.error} />
            </div>
            <div className="drawer-foot cred-footer">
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
          </form>
        )}
      </dialog>
    </>
  );
}

/** Where a credential's result (a DSN shown once, or where keel wrote it) goes: under the table, not in a dialog. */
function useResultSlot() {
  const [slot, setSlot] = useState<HTMLElement | null>(null);
  useEffect(() => setSlot(document.getElementById(ROLE_RESULT_SLOT)), []);
  return slot;
}

/** Changes what a managed role reaches: its rows as they are now, to change, remove or add to. */
function EditAccessDialog({
  databaseId,
  roleId,
  roleName,
  engine,
  objects,
  grants,
  defaultDatabase,
}: {
  databaseId: string;
  roleId: string;
  roleName: string;
  engine: Engine;
  objects: { database: string; schemas: string[] }[];
  grants: Grant[];
  defaultDatabase: string;
}) {
  const [state, action, pending] = useActionState<DatabaseFormState, FormData>(
    updateRoleAccessAction.bind(null, databaseId, roleId),
    {},
  );
  const dialog = useRef<HTMLDialogElement>(null);
  useBackdropClose(dialog);
  const uid = useId();
  const slot = useResultSlot();
  const mongo = engine === "mongo";
  const initial = () =>
    grants.map((g, i) => ({
      key: i,
      database: g.database,
      schema: mongo ? g.database : g.schema,
      level: g.level,
      tables: g.tables,
      existing: g.level === "owner" ? true : undefined,
      createSchemas: g.createSchemas,
      current: true,
    }));
  const nextKey = useRef(grants.length);
  const [rows, setRows] = useState<GrantRow[]>(initial);
  // In MongoDB a current row is a database: its name goes in `schema` for an owner row, else it is picked.
  const next = grantsOfRows(rows, mongo, roleName);
  const changed = JSON.stringify(next) !== JSON.stringify(grantsOfRows(initial(), mongo, roleName));

  useEffect(() => {
    if (state.ok) dialog.current?.close();
  }, [state]);

  return (
    <>
      <button
        type="button"
        className="btn btn-outline btn-sm btn-icon"
        aria-label="Editar accesos"
        title="Editar accesos"
        onClick={() => {
          setRows(initial());
          dialog.current?.showModal();
        }}
      >
        <IconPencil />
      </button>
      {state.ok &&
        slot &&
        createPortal(
          <div className="alert" role="status">
            <strong className="alert-title">{state.notice}</strong>
            {state.warnings && state.warnings.length > 0 && (
              <ul className="plain-list hint">
                {state.warnings.map((w) => (
                  <li key={w}>⚠ {w}</li>
                ))}
              </ul>
            )}
          </div>,
          slot,
        )}
      <dialog ref={dialog} className="dialog modal-lg" aria-labelledby={`${uid}-title`}>
        <form action={action} className="drawer-form">
          <div className="drawer-head">
            <div>
              <h2 className="dialog-title" id={`${uid}-title`}>
                Accesos de <code>{roleName}</code>
              </h2>
              <p className="hint">
                keel quita lo que borres o cambies y da lo nuevo. La contraseña y el DSN no cambian; el servicio no
                necesita redesplegarse.
              </p>
            </div>
            <button
              type="button"
              className="btn btn-ghost btn-sm drawer-close"
              aria-label="Cerrar"
              onClick={() => dialog.current?.close()}
            >
              ✕
            </button>
          </div>
          <div className="drawer-body">
            <AccessEditor
              engine={engine}
              objects={objects}
              rows={rows}
              setRows={setRows}
              roleName={roleName}
              nextKey={nextKey}
              defaultDatabase={defaultDatabase}
            />
            <input type="hidden" name="grants" value={JSON.stringify(next)} />
            <FormError error={state.error} />
          </div>
          <div className="drawer-foot">
            <button type="button" className="btn btn-outline" onClick={() => dialog.current?.close()}>
              Cancelar
            </button>
            <button type="submit" className="btn" disabled={pending || !changed}>
              {pending ? "Guardando…" : "Guardar accesos"}
            </button>
          </div>
        </form>
      </dialog>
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
  access,
  children,
}: {
  engine: Engine;
  databaseId: string;
  roleId: string;
  roleName: string;
  /** Where its DSN lives, if keel wrote it to a scope. */
  writesTo: string | null;
  /** To edit its accesses: what it has and the databases and schemas the admin sees (none when they can't be read). */
  access?: { grants: Grant[]; objects: { database: string; schemas: string[] }[]; defaultDatabase: string };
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
            {access && (
              <EditAccessDialog
                databaseId={databaseId}
                roleId={roleId}
                roleName={roleName}
                engine={engine}
                objects={access.objects}
                grants={access.grants}
                defaultDatabase={access.defaultDatabase}
              />
            )}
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
                label={rotating ? "Rotando…" : "Rotar contraseña"}
              >
                <IconRefresh />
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
                label={revoking ? "Revocando…" : "Revocar"}
              >
                <IconTrash />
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
