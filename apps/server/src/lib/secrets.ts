import { createCipheriv, createDecipheriv, createHash, randomBytes } from "node:crypto";

/**
 * Encryption at rest for the secrets keel keeps in its own database (database credentials, for now): AES-256-GCM with
 * a random 12-byte IV per value. The keys come from `KEEL_SECRETS_KEY`: one or more 32-byte keys in base64, separated
 * by commas, each optionally named `id:base64`. The first one encrypts; any of them decrypts, so a key can be rotated
 * by putting the new one first and keeping the old one until keel re-encrypts what it had (it does so on start).
 *
 * A stored value looks like `v1:<keyId>:<iv>:<tag>:<ciphertext>` (base64url parts). The caller passes a context
 * string (e.g. `database:<id>:admin`) that is authenticated with the value, so a ciphertext copied to another row
 * doesn't decrypt.
 */

export const SECRET_PREFIX = "v1";

export interface SecretKey {
  id: string;
  key: Buffer;
}

const KEY_ID = /^[A-Za-z0-9_-]{1,32}$/;

/** A key's id when it has none of its own: the start of its sha256, so the same key always gets the same id. */
const derivedId = (key: Buffer) => createHash("sha256").update(key).digest("hex").slice(0, 8);

/**
 * Parses `KEEL_SECRETS_KEY`. Throws an Error that never includes a key, so the startup message can show it.
 * Returns an empty list for an empty value.
 */
export function parseSecretKeys(raw: string | undefined): SecretKey[] {
  const parts = (raw ?? "")
    .split(",")
    .map((p) => p.trim())
    .filter(Boolean);
  const keys: SecretKey[] = [];
  for (const [index, part] of parts.entries()) {
    const colon = part.indexOf(":");
    const id = colon > 0 ? part.slice(0, colon) : undefined;
    const encoded = colon > 0 ? part.slice(colon + 1) : part;
    if (id !== undefined && !KEY_ID.test(id)) {
      throw new Error(`la llave ${index + 1} tiene un id inválido (usa letras, números, - o _).`);
    }
    if (!/^[A-Za-z0-9+/_-]+={0,2}$/.test(encoded)) {
      throw new Error(`la llave ${index + 1} no está en base64.`);
    }
    const key = Buffer.from(encoded, "base64");
    if (key.length !== 32) {
      throw new Error(
        `la llave ${index + 1} debe tener 32 bytes en base64 (tiene ${key.length}). Genera una con: openssl rand -base64 32`,
      );
    }
    const keyId = id ?? derivedId(key);
    if (keys.some((k) => k.id === keyId)) throw new Error(`el id de llave ${keyId} está repetido.`);
    keys.push({ id: keyId, key });
  }
  return keys;
}

export class SecretsError extends Error {
  override name = "SecretsError";
}

const b64 = (buffer: Buffer) => buffer.toString("base64url");

/** Encrypts and decrypts with the keys of `KEEL_SECRETS_KEY`. */
export class Keyring {
  private readonly keys: readonly SecretKey[];

  constructor(keys: readonly SecretKey[]) {
    if (keys.length === 0) throw new SecretsError("Keyring sin llaves.");
    this.keys = keys;
  }

  /** The keyring for `raw`, or null when it is empty (the features that need it stay off). */
  static fromEnv(raw: string | undefined): Keyring | null {
    const keys = parseSecretKeys(raw);
    return keys.length > 0 ? new Keyring(keys) : null;
  }

  /** The id of the key that encrypts. */
  get primaryId(): string {
    return (this.keys[0] as SecretKey).id;
  }

  encrypt(plaintext: string, context: string): string {
    const { id, key } = this.keys[0] as SecretKey;
    const iv = randomBytes(12);
    const cipher = createCipheriv("aes-256-gcm", key, iv);
    cipher.setAAD(Buffer.from(context, "utf8"));
    const ciphertext = Buffer.concat([cipher.update(plaintext, "utf8"), cipher.final()]);
    return [SECRET_PREFIX, id, b64(iv), b64(cipher.getAuthTag()), b64(ciphertext)].join(":");
  }

  decrypt(stored: string, context: string): string {
    const parts = stored.split(":");
    if (parts.length !== 5 || parts[0] !== SECRET_PREFIX) {
      throw new SecretsError("El secreto guardado no tiene el formato cifrado de keel.");
    }
    const [, id, iv, tag, ciphertext] = parts as [string, string, string, string, string];
    const entry = this.keys.find((k) => k.id === id);
    if (!entry) {
      throw new SecretsError(
        `El secreto se cifró con la llave ${id}, que ya no está en KEEL_SECRETS_KEY. Vuelve a agregarla (después de la nueva).`,
      );
    }
    try {
      const decipher = createDecipheriv("aes-256-gcm", entry.key, Buffer.from(iv, "base64url"));
      decipher.setAAD(Buffer.from(context, "utf8"));
      decipher.setAuthTag(Buffer.from(tag, "base64url"));
      return Buffer.concat([decipher.update(Buffer.from(ciphertext, "base64url")), decipher.final()]).toString("utf8");
    } catch {
      throw new SecretsError(`No se pudo descifrar el secreto con la llave ${id}: la llave o el valor no coinciden.`);
    }
  }

  /** The key id a stored value was encrypted with, or undefined if it isn't one of keel's. */
  static keyIdOf(stored: string): string | undefined {
    const parts = stored.split(":");
    return parts.length === 5 && parts[0] === SECRET_PREFIX ? parts[1] : undefined;
  }

  /** Whether `stored` is encrypted with a key other than the primary one. */
  needsReencrypt(stored: string): boolean {
    return Keyring.keyIdOf(stored) !== this.primaryId;
  }
}

/** The message shown wherever database projects need `KEEL_SECRETS_KEY` and it is missing. */
export const SECRETS_KEY_MISSING =
  "Las bases de datos necesitan KEEL_SECRETS_KEY (32 bytes en base64, p.ej. openssl rand -base64 32) para cifrar sus credenciales. Sin ella keel no guarda ni gestiona credenciales.";
