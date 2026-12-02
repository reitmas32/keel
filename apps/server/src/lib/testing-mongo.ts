import type { Document } from "mongodb";
import { type MongoConnector, nodeMongoConnector } from "./mongo-admin";
import type { PgConnection } from "./pg-admin";

/**
 * A MongoDB for the database-project tests: the server at TEST_MONGO_URL when it is set (its root user in the URL),
 * else an in-memory fake that answers the commands keel sends like MongoDB does.
 */
export interface TestMongoServer {
  connector: MongoConnector;
  /** Every connection keel asked for. */
  requested: PgConnection[];
  /** The root user's real connection. */
  admin: PgConnection;
  real: boolean;
  failWith?: Error & { code?: number };
  /** The users and their roles, as MongoDB has them (`usersInfo`). */
  users(): Promise<{ user: string; roles: { role: string; db: string }[] }[]>;
  /** Signs in as `user` with `password` (true when MongoDB accepts them). */
  canSignIn(user: string, password: string): Promise<boolean>;
  /** Creates a database (with one collection) so the admin lists it. */
  createDatabase(name: string): Promise<void>;
}

const mongoError = (message: string, code: number) =>
  Object.assign(new Error(message), { name: "MongoServerError", code });

export async function openTestMongoServer(): Promise<TestMongoServer> {
  const url = process.env.TEST_MONGO_URL;
  const requested: PgConnection[] = [];
  let server: TestMongoServer;

  if (url) {
    const parsed = new URL(url);
    const admin: PgConnection = {
      host: parsed.hostname,
      port: Number(parsed.port || 27017),
      user: decodeURIComponent(parsed.username),
      password: decodeURIComponent(parsed.password),
      database: "admin",
    };
    const asAdmin = async <T>(fn: (command: (db: string, c: Document) => Promise<Document>) => Promise<T>) => {
      const session = await nodeMongoConnector(admin);
      try {
        return await fn(session.command);
      } finally {
        await session.end();
      }
    };
    server = {
      requested,
      admin,
      real: true,
      connector: async (c) => {
        requested.push(c);
        if (server.failWith) throw server.failWith;
        return nodeMongoConnector({ ...admin, user: c.user, password: c.password });
      },
      users: () => asAdmin(async (command) => (await command("admin", { usersInfo: 1 })).users),
      canSignIn: async (user, password) => {
        try {
          await (await nodeMongoConnector({ ...admin, user, password })).end();
          return true;
        } catch {
          return false;
        }
      },
      createDatabase: (name) =>
        asAdmin(async (command) => {
          await command(name, { create: `c_${Date.now()}` });
        }),
    };
    return server;
  }

  const admin: PgConnection = {
    host: "mongo-fake",
    port: 27017,
    user: "mongo",
    password: "test-root-password",
    database: "admin",
  };
  const users = new Map<string, { pwd: string; roles: { role: string; db: string }[] }>([
    [admin.user, { pwd: admin.password, roles: [{ role: "root", db: "admin" }] }],
  ]);
  const databases = new Set(["admin", "config", "local"]);
  const fake =
    (signedIn: string) =>
    async (db: string, c: Document): Promise<Document> => {
      if (db !== "admin") throw mongoError(`fake: command on ${db}`, 2);
      if (c.connectionStatus) return { authInfo: { authenticatedUserRoles: users.get(signedIn)?.roles ?? [] }, ok: 1 };
      if (c.buildInfo) return { version: "7.0.0-fake", ok: 1 };
      if (c.listDatabases) return { databases: [...databases].map((name) => ({ name })), ok: 1 };
      if (c.usersInfo) {
        const wanted = typeof c.usersInfo === "object" ? c.usersInfo.user : undefined;
        return {
          users: [...users]
            .filter(([user]) => wanted === undefined || user === wanted)
            .map(([user, u]) => ({ user, db: "admin", roles: u.roles })),
          ok: 1,
        };
      }
      if (c.createUser) {
        if (users.has(c.createUser)) throw mongoError(`User "${c.createUser}@admin" already exists`, 51003);
        users.set(c.createUser, { pwd: c.pwd, roles: c.roles });
        return { ok: 1 };
      }
      if (c.updateUser) {
        const user = users.get(c.updateUser);
        if (!user) throw mongoError(`Could not find user "${c.updateUser}" for db "admin"`, 11);
        user.pwd = c.pwd;
        return { ok: 1 };
      }
      if (c.dropUser) {
        if (!users.delete(c.dropUser)) throw mongoError(`User '${c.dropUser}@admin' not found`, 11);
        return { ok: 1 };
      }
      throw mongoError(`fake: unknown command ${Object.keys(c)[0]}`, 59);
    };
  server = {
    requested,
    admin,
    real: false,
    connector: async (c) => {
      requested.push(c);
      if (server.failWith) throw server.failWith;
      const user = users.get(c.user);
      if (!user || user.pwd !== c.password) {
        throw mongoError("Authentication failed.", 18);
      }
      return { command: fake(c.user), end: async () => {} };
    },
    users: async () => [...users].map(([user, u]) => ({ user, roles: u.roles })),
    canSignIn: async (user, password) => users.get(user)?.pwd === password,
    createDatabase: async (name) => {
      databases.add(name);
    },
  };
  return server;
}
