"use server";

import { revalidatePath } from "next/cache";
import { redirect } from "next/navigation";
import { getContext } from "@/lib/context";
import {
  type AdminInput,
  clearDatabaseAdminAs,
  createDatabaseRoleAs,
  type DatabaseDeps,
  linkDatabaseAs,
  type NewRoleInput,
  type RoleSecretResult,
  revokeDatabaseRoleAs,
  rotateDatabaseRoleAs,
  setDatabaseAdminAs,
  unlinkDatabaseAs,
  updateDatabaseAs,
  updateDatabaseRoleAccessAs,
} from "@/lib/databases";
import { ApiError } from "@/lib/errors";
import { rejectedAction } from "@/lib/log";
import { requireMember, type Viewer } from "../session";

export interface DatabaseFormState {
  error?: string;
  ok?: boolean;
  notice?: string;
  /** A generated password and its DSN: shown once, right after keel creates or rotates a credential. */
  password?: string;
  dsn?: string;
  written?: string;
  envError?: string;
  warnings?: string[];
}

const field = (form: FormData, name: string) => String(form.get(name) ?? "").trim();

const deps = async (): Promise<DatabaseDeps & { now: () => Date }> => {
  const { store, dokploy, keyring, pg, mongo, now } = await getContext();
  return { store, dokploy, keyring, pg, mongo, now };
};

/** Like the apps' `attempt`: expected errors (403, 409, an unreachable Postgres…) become form state. */
async function attempt(fn: (viewer: Viewer) => Promise<DatabaseFormState>): Promise<DatabaseFormState> {
  const viewer = await requireMember();
  try {
    return await fn(viewer);
  } catch (error) {
    if (error instanceof ApiError) return rejectedAction("databases", error);
    throw error;
  }
}

const secretState = (result: RoleSecretResult, notice: string): DatabaseFormState => ({
  ok: true,
  notice,
  ...(result.password && { password: result.password }),
  ...(result.dsn && { dsn: result.dsn }),
  ...(result.written && { written: result.written }),
  ...(result.envError && { envError: result.envError }),
  warnings: result.warnings,
});

export async function linkDatabaseAction(_state: DatabaseFormState, form: FormData): Promise<DatabaseFormState> {
  let id: string | undefined;
  const state = await attempt(async (viewer) => {
    const d = await deps();
    const database = await linkDatabaseAs(
      d,
      viewer,
      {
        dokploy: field(form, "dokploy"),
        name: field(form, "name"),
        connectHost: field(form, "connectHost"),
        connectPort: field(form, "connectPort"),
      },
      d.now(),
    );
    id = database.id;
    revalidatePath("/databases");
    return { ok: true };
  });
  if (id) redirect(`/databases/${id}`);
  return state;
}

export async function updateDatabaseAction(
  databaseId: string,
  _state: DatabaseFormState,
  form: FormData,
): Promise<DatabaseFormState> {
  return attempt(async (viewer) => {
    const d = await deps();
    await updateDatabaseAs(
      d,
      viewer,
      databaseId,
      { name: field(form, "name"), connectHost: field(form, "connectHost"), connectPort: field(form, "connectPort") },
      d.now(),
    );
    revalidatePath(`/databases/${databaseId}`);
    return { ok: true, notice: "Guardado." };
  });
}

export async function setAdminAction(
  databaseId: string,
  _state: DatabaseFormState,
  form: FormData,
): Promise<DatabaseFormState> {
  return attempt(async (viewer) => {
    const d = await deps();
    const input: AdminInput =
      field(form, "source") === "dokploy"
        ? { source: "dokploy" }
        : { source: "manual", user: field(form, "user"), password: String(form.get("password") ?? "") };
    const check = await setDatabaseAdminAs(d, viewer, databaseId, input, d.now());
    revalidatePath(`/databases/${databaseId}`);
    return {
      ok: true,
      notice: `Conectado como ${check.user}${check.superuser ? " (superusuario)" : ""} a Postgres ${check.serverVersion}. Credenciales guardadas cifradas.`,
    };
  });
}

export async function createRoleAction(
  databaseId: string,
  _state: DatabaseFormState,
  form: FormData,
): Promise<DatabaseFormState> {
  return attempt(async (viewer) => {
    const d = await deps();
    let grants: { database: string; schema: string; level: string }[];
    try {
      grants = JSON.parse(String(form.get("grants") ?? "[]"));
    } catch {
      throw new ApiError(400, "Accesos inválidos.");
    }
    const writeToScope = field(form, "target") === "scope";
    const result = await createDatabaseRoleAs(
      d,
      viewer,
      databaseId,
      {
        roleName: field(form, "roleName"),
        grants,
        scopeId: writeToScope ? field(form, "scopeId") || null : null,
        envVariable: field(form, "envVariable"),
      },
      d.now(),
    );
    revalidatePath(`/databases/${databaseId}`);
    return secretState(result, `Rol ${result.role.roleName} creado.`);
  });
}

export async function updateRoleAccessAction(
  databaseId: string,
  roleId: string,
  _state: DatabaseFormState,
  form: FormData,
): Promise<DatabaseFormState> {
  return attempt(async (viewer) => {
    const d = await deps();
    let grants: NewRoleInput["grants"];
    try {
      grants = JSON.parse(String(form.get("grants") ?? "[]"));
    } catch {
      throw new ApiError(400, "Accesos inválidos.");
    }
    const result = await updateDatabaseRoleAccessAs(d, viewer, databaseId, roleId, { grants }, d.now());
    revalidatePath(`/databases/${databaseId}`);
    return {
      ok: true,
      notice: result.changed ? `Accesos de ${result.role.roleName} actualizados.` : "Sin cambios.",
      warnings: result.warnings,
    };
  });
}

export async function rotateRoleAction(
  databaseId: string,
  roleId: string,
  _state: DatabaseFormState,
): Promise<DatabaseFormState> {
  return attempt(async (viewer) => {
    const d = await deps();
    const result = await rotateDatabaseRoleAs(d, viewer, databaseId, roleId, d.now());
    revalidatePath(`/databases/${databaseId}`);
    return secretState(result, `Contraseña de ${result.role.roleName} rotada.`);
  });
}

export async function revokeRoleAction(
  databaseId: string,
  roleId: string,
  _state: DatabaseFormState,
): Promise<DatabaseFormState> {
  return attempt(async (viewer) => {
    const d = await deps();
    await revokeDatabaseRoleAs(d, viewer, databaseId, roleId, d.now());
    revalidatePath(`/databases/${databaseId}`);
    return { ok: true };
  });
}

// No form state to show an error in: their buttons only render for admins.

export async function clearAdminAction(form: FormData): Promise<void> {
  const viewer = await requireMember();
  const d = await deps();
  const databaseId = field(form, "databaseId");
  await clearDatabaseAdminAs(d, viewer, databaseId, d.now());
  revalidatePath(`/databases/${databaseId}`);
}

export async function unlinkDatabaseAction(form: FormData): Promise<void> {
  const viewer = await requireMember();
  const d = await deps();
  await unlinkDatabaseAs(d, viewer, field(form, "databaseId"), d.now());
  revalidatePath("/databases");
  redirect("/databases");
}
