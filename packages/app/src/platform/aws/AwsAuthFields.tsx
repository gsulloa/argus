import type { ReactNode, Ref } from "react";
import { noAutoCorrectProps } from "@/modules/shared/text-input-hygiene";
import type { AwsAuthMethod, AwsAuthValue, ProfileInfo } from "./types";
import styles from "./AwsAuthFields.module.css";

export interface AwsAuthFieldsProps {
  value: AwsAuthValue;
  onChange: (value: AwsAuthValue) => void;
  profiles: ProfileInfo[];
  profilesLoading: boolean;
  profilesError?: string;
  disabled?: boolean;
  /**
   * Placeholder for the access key id / secret inputs (e.g. "leave blank to
   * keep" in edit mode). Defaults to "AKIA…" / empty.
   */
  secretPlaceholder?: string;
  /** Mark empty key inputs as errors (new connections). */
  showKeyErrors?: boolean;
  sessionTokenPlaceholder?: string;
  sessionTokenHint?: ReactNode;
  sessionTokenRef?: Ref<HTMLInputElement>;
  /** Radio group `name` — must be unique per form instance. */
  radioName?: string;
  /**
   * `all` renders the method radios plus the credential fields in a grid.
   * `method` / `credentials` render only one half, so a host form can place
   * the credential fields inside its own two-column grid.
   */
  part?: "all" | "method" | "credentials";
  /** Called when the user picks a profile (e.g. to default the region). */
  onProfileSelect?: (profile: ProfileInfo | undefined) => void;
  /** Hide the method radios' trailing border (when embedded in a bigger form). */
  methodLabels?: { access_keys: string; profile: string };
}

export function AwsAuthFields({
  value,
  onChange,
  profiles,
  profilesLoading,
  profilesError,
  disabled,
  secretPlaceholder,
  showKeyErrors = false,
  sessionTokenPlaceholder = "Paste if using temporary credentials",
  sessionTokenHint,
  sessionTokenRef,
  radioName = "auth",
  part = "all",
  onProfileSelect,
  methodLabels = { access_keys: "Access Keys", profile: "AWS Profile" },
}: AwsAuthFieldsProps) {
  const selectedProfile = profiles.find((p) => p.name === value.profile);
  const selectedProfileIsSso = selectedProfile?.sso ?? false;

  function setMethod(method: AwsAuthMethod) {
    onChange({ ...value, method });
  }

  const method = (
    <div className={styles.authRadioGroup}>
      <label className={styles.authRadioLabel}>
        <input
          type="radio"
          name={radioName}
          value="access_keys"
          checked={value.method === "access_keys"}
          onChange={() => setMethod("access_keys")}
          disabled={disabled}
        />
        {methodLabels.access_keys}
      </label>
      <label className={styles.authRadioLabel}>
        <input
          type="radio"
          name={radioName}
          value="profile"
          checked={value.method === "profile"}
          onChange={() => setMethod("profile")}
          disabled={disabled}
        />
        {methodLabels.profile}
      </label>
    </div>
  );

  const credentials = (
    <>
      {value.method === "access_keys" && (
        <>
          <div className={styles.field}>
            <label className={styles.label}>Access Key ID</label>
            <input
              {...noAutoCorrectProps}
              className={styles.input}
              data-error={
                showKeyErrors && value.accessKeyId.trim() === "" ? "true" : undefined
              }
              value={value.accessKeyId}
              onChange={(e) => onChange({ ...value, accessKeyId: e.target.value })}
              placeholder={secretPlaceholder ?? "AKIA…"}
              disabled={disabled}
            />
          </div>

          <div className={styles.field}>
            <label className={styles.label}>Secret Access Key</label>
            <input
              {...noAutoCorrectProps}
              className={styles.input}
              type="password"
              value={value.secretAccessKey}
              onChange={(e) => onChange({ ...value, secretAccessKey: e.target.value })}
              placeholder={secretPlaceholder ?? ""}
              disabled={disabled}
            />
          </div>

          <div className={`${styles.field} ${styles.fieldFull}`}>
            <label className={styles.label}>
              Session Token <span className={styles.optional}>(optional)</span>
            </label>
            <input
              {...noAutoCorrectProps}
              ref={sessionTokenRef}
              className={styles.input}
              type="password"
              value={value.sessionToken}
              onChange={(e) => onChange({ ...value, sessionToken: e.target.value })}
              placeholder={sessionTokenPlaceholder}
              disabled={disabled}
            />
            {sessionTokenHint && <span className={styles.hint}>{sessionTokenHint}</span>}
          </div>
        </>
      )}

      {value.method === "profile" && (
        <div className={`${styles.field} ${styles.fieldFull}`}>
          <label className={styles.label}>AWS Profile</label>
          <select
            className={styles.select}
            value={value.profile}
            onChange={(e) => {
              const name = e.target.value;
              onChange({ ...value, profile: name });
              onProfileSelect?.(profiles.find((p) => p.name === name));
            }}
            disabled={disabled || profilesLoading}
          >
            {profilesLoading ? (
              <option value="">Loading…</option>
            ) : profiles.length === 0 ? (
              <option value="">No profiles found in ~/.aws/</option>
            ) : (
              profiles.map((p) => (
                <option key={p.name} value={p.name}>
                  {p.name}
                  {p.sso ? " (SSO)" : ""}
                </option>
              ))
            )}
          </select>
          {profilesError && <div className={styles.error}>{profilesError}</div>}
          {selectedProfileIsSso && (
            <span className={styles.ssoHint}>
              <span className={styles.ssoBadge}>SSO</span> SSO profile detected — requires{" "}
              <code>aws sso login --profile {value.profile}</code> to be active in your
              terminal.
            </span>
          )}
        </div>
      )}
    </>
  );

  if (part === "method") return method;
  if (part === "credentials") return credentials;
  return (
    <div>
      {method}
      <div className={styles.grid}>{credentials}</div>
    </div>
  );
}
