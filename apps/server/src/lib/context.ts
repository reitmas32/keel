import { type AccountsClient, accountsConfig, HttpAccountsClient } from "./accounts";
import { reencryptDatabaseSecrets } from "./databases";
import { openDb } from "./db";
import { type DokployClient, HttpDokployClient } from "./dokploy";
import { type Env, loadEnv } from "./env";
import { errorFields, logger } from "./log";
import { type MongoConnector, nodeMongoConnector } from "./mongo-admin";
import { type Notifier, WebhookNotifier } from "./notify";
import { tracedFetch } from "./outbound";
import { nodePgConnector, type PgConnector } from "./pg-admin";
import { Keyring } from "./secrets";
import { Store } from "./store";
import { DeployWorker } from "./worker";

export interface AppContext {
  env: Env;
  store: Store;
  dokploy: DokployClient;
  worker: DeployWorker;
  notifier: Notifier;
  /** Null unless ACCOUNTS_URL, ACCOUNTS_PUBLISHABLE_KEY and ACCOUNTS_APP_ID are set. */
  accounts: AccountsClient | null;
  /** Null without KEEL_SECRETS_KEY: database projects are off. */
  keyring: Keyring | null;
  /** Opens connections to the Postgres of database projects. */
  pg: PgConnector;
  mongo: MongoConnector;
  now: () => Date;
}

const WORKER_INTERVAL_MS = 5_000;

// Cached on globalThis so dev-mode module reloads reuse one DB connection (or pool) and one worker loop.
const globalForKeel = globalThis as typeof globalThis & {
  keel?: Promise<AppContext>;
  keelTimer?: NodeJS.Timeout;
};

async function createContext(): Promise<AppContext> {
  const env = loadEnv();
  // Opening the database also applies its pending migrations, so nothing queries an outdated schema.
  const store = new Store(await openDb(env));
  // Every call to Dokploy and Accounts leaves a line: dependency.call at debug, dependency.failed when it fails.
  const dokploy = new HttpDokployClient(env.DOKPLOY_URL, env.DOKPLOY_API_KEY, tracedFetch("dokploy"));
  const notifier = new WebhookNotifier(store, env);
  const worker = new DeployWorker(store, dokploy, {
    ciExpiryMinutes: env.KEEL_CI_EXPIRY_MINUTES,
    deployTimeoutMinutes: env.KEEL_DEPLOY_TIMEOUT_MINUTES,
    approvalExpiryMinutes: env.KEEL_APPROVAL_EXPIRY_MINUTES,
    notifier,
  });
  const accountsSettings = accountsConfig(env);
  const accounts = accountsSettings ? new HttpAccountsClient(accountsSettings, tracedFetch("accounts")) : null;
  const keyring = Keyring.fromEnv(env.KEEL_SECRETS_KEY);
  if (keyring) {
    // After a key rotation (a new key first in KEEL_SECRETS_KEY), move what the old keys encrypted to the new one.
    const reencrypted = await reencryptDatabaseSecrets(store, keyring).catch((error) => {
      logger.error("secrets.reencrypt_failed", errorFields(error));
      return 0;
    });
    if (reencrypted > 0) logger.info("secrets.reencrypted", { count: reencrypted, keyId: keyring.primaryId });
  }
  return {
    env,
    store,
    dokploy,
    worker,
    notifier,
    accounts,
    keyring,
    pg: nodePgConnector,
    mongo: nodeMongoConnector,
    now: () => new Date(),
  };
}

export function getContext(): Promise<AppContext> {
  if (!globalForKeel.keel) {
    globalForKeel.keel = createContext().catch((error) => {
      // Don't cache the failure (e.g. Postgres still starting): the next request tries again.
      globalForKeel.keel = undefined;
      throw error;
    });
  }
  return globalForKeel.keel;
}

export function startWorker(): void {
  if (globalForKeel.keelTimer) return;
  globalForKeel.keelTimer = setInterval(() => {
    getContext()
      .then(({ worker }) => worker.tick())
      .catch((error) => logger.error("worker tick falló", errorFields(error)));
  }, WORKER_INTERVAL_MS);
}
