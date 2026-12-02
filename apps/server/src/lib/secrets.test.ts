import { randomBytes } from "node:crypto";
import { describe, expect, it } from "vitest";
import { loadEnv } from "./env";
import { Keyring, parseSecretKeys, SecretsError } from "./secrets";

const key = () => randomBytes(32).toString("base64");

describe("secrets keyring", () => {
  it("encrypts with AES-256-GCM: random IV, bound to its context, never the plaintext", () => {
    const keyring = Keyring.fromEnv(`k1:${key()}`) as Keyring;
    const a = keyring.encrypt("s3cr3t-password", "database:1:admin");
    const b = keyring.encrypt("s3cr3t-password", "database:1:admin");
    expect(a).toMatch(/^v1:k1:[A-Za-z0-9_-]{16}:[A-Za-z0-9_-]{22}:[A-Za-z0-9_-]+$/);
    expect(a).not.toBe(b);
    expect(a).not.toContain("s3cr3t");
    expect(keyring.decrypt(a, "database:1:admin")).toBe("s3cr3t-password");
    // Copied to another row, it doesn't decrypt.
    expect(() => keyring.decrypt(a, "database:2:admin")).toThrow(SecretsError);
    // Tampered, it doesn't either.
    const parts = a.split(":");
    parts[4] = Buffer.from("x").toString("base64url") + (parts[4] as string).slice(2);
    expect(() => keyring.decrypt(parts.join(":"), "database:1:admin")).toThrow(/no coinciden/);
    expect(() => keyring.decrypt("plaintext", "database:1:admin")).toThrow(/formato cifrado/);
  });

  it("rotates: the first key encrypts, every key decrypts, and a missing key says which", () => {
    const oldKey = key();
    const before = Keyring.fromEnv(`old:${oldKey}`) as Keyring;
    const stored = before.encrypt("v", "ctx");

    const after = Keyring.fromEnv(`new:${key()}, old:${oldKey}`) as Keyring;
    expect(after.primaryId).toBe("new");
    expect(after.decrypt(stored, "ctx")).toBe("v");
    expect(after.needsReencrypt(stored)).toBe(true);
    const again = after.encrypt(after.decrypt(stored, "ctx"), "ctx");
    expect(Keyring.keyIdOf(again)).toBe("new");
    expect(after.needsReencrypt(again)).toBe(false);

    const without = Keyring.fromEnv(`new:${key()}`) as Keyring;
    expect(() => without.decrypt(stored, "ctx")).toThrow(/llave old, que ya no está en KEEL_SECRETS_KEY/);
  });

  it("gives keys without an id a stable one, and rejects bad keys without echoing them", () => {
    const raw = key();
    const [first] = parseSecretKeys(raw);
    expect(first?.id).toMatch(/^[0-9a-f]{8}$/);
    expect(parseSecretKeys(raw)[0]?.id).toBe(first?.id);
    expect(parseSecretKeys("")).toEqual([]);
    expect(Keyring.fromEnv(undefined)).toBeNull();

    const short = randomBytes(16).toString("base64");
    expect(() => parseSecretKeys(short)).toThrow(/32 bytes en base64 \(tiene 16\)/);
    expect(() => parseSecretKeys("no es base64!")).toThrow(/no está en base64/);
    expect(() => parseSecretKeys(`a:${raw},a:${key()}`)).toThrow(/repetido/);

    const base = { DOKPLOY_URL: "https://d.example.com", DOKPLOY_API_KEY: "k", KEEL_ADMIN_PASSWORD: "x".repeat(12) };
    expect(loadEnv({ ...base, KEEL_SECRETS_KEY: raw }).KEEL_SECRETS_KEY).toBe(raw);
    expect(loadEnv({ ...base, KEEL_SECRETS_KEY: "" }).KEEL_SECRETS_KEY).toBeUndefined();
    let message = "";
    try {
      loadEnv({ ...base, KEEL_SECRETS_KEY: short });
    } catch (error) {
      message = (error as Error).message;
    }
    expect(message).toContain("KEEL_SECRETS_KEY: la llave 1 debe tener 32 bytes");
    expect(message).not.toContain(short);
  });
});
