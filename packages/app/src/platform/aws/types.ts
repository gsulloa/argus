export type AwsAuthMethod = "profile" | "access_keys";

export interface ProfileInfo {
  name: string;
  sso: boolean;
  region?: string;
}

/** Controlled value of the shared `<AwsAuthFields>` component. */
export interface AwsAuthValue {
  method: AwsAuthMethod;
  profile: string;
  accessKeyId: string;
  secretAccessKey: string;
  sessionToken: string;
}

export function emptyAwsAuthValue(method: AwsAuthMethod = "access_keys"): AwsAuthValue {
  return { method, profile: "", accessKeyId: "", secretAccessKey: "", sessionToken: "" };
}

/** True when any access-key field has been typed. */
export function hasAwsKeyInput(v: AwsAuthValue): boolean {
  return Boolean(v.accessKeyId.trim() || v.secretAccessKey.trim() || v.sessionToken.trim());
}

/**
 * JSON secret stored in the keychain for access-key auth
 * (`{access_key_id, secret_access_key, session_token?}`). Returns `undefined`
 * for profile auth or when no key field has been typed.
 */
export function buildAwsSecret(v: AwsAuthValue): string | undefined {
  if (v.method !== "access_keys") return undefined;
  if (!hasAwsKeyInput(v)) return undefined;
  return JSON.stringify({
    access_key_id: v.accessKeyId.trim(),
    secret_access_key: v.secretAccessKey.trim(),
    session_token: v.sessionToken.trim() || undefined,
  });
}
