import { useEffect, useMemo, useRef, useState } from "react";
import { AppError, toAppError } from "@/platform/errors/AppError";
import { connectionsApi } from "@/platform/connection-registry/api";
import { useConnections } from "@/platform/connection-registry/useConnections";
import type { Connection, ConnectionUpdate } from "@/platform/connection-registry/types";
import { ContextFolderRow } from "@/modules/context/components/ContextFolderRow";
import { FormWindowSurface } from "@/platform/shell/FormWindowSurface";
import { ColorPicker } from "@/platform/connection-registry/ColorPicker";
import { AwsAuthFields } from "@/platform/aws/AwsAuthFields";
import { AWS_REGIONS, regionFromRdsHost } from "@/platform/aws/regions";
import {
  buildAwsSecret,
  emptyAwsAuthValue,
  hasAwsKeyInput,
  type AwsAuthValue,
} from "@/platform/aws/types";
import { useAwsProfiles } from "@/platform/aws/useAwsProfiles";
import { postgresApi } from "./api";
import {
  IAM_SSL_MODES,
  POSTGRES_KIND,
  SSL_MODES,
  SSM_PARAMETER_PREFIX,
  type PgAuth,
  type PgTunnel,
  type PostgresParams,
  type SslMode,
  type TestResult,
} from "./types";
import { noAutoCorrectProps } from "../shared/text-input-hygiene";
import styles from "./ConnectionForm.module.css";

type Mode = "create" | "edit" | "duplicate";
type AuthMethod = "password" | "aws_iam";
type TunnelKind = "none" | "aws_ssm";
type TunnelTargetKind = "instance" | "parameter";

const INSTANCE_ID_RE = /^(?:i|mi)-[0-9a-f]{8,17}$/;

const RDS_HOST_RE = /\.rds\.amazonaws\.com(?:\.cn)?$/i;
function isRdsHost(host: string): boolean {
  return RDS_HOST_RE.test(host.trim());
}

export interface ConnectionFormProps {
  open: boolean;
  onOpenChange: (open: boolean) => void;
  mode: Mode;
  /** Existing connection in edit/duplicate modes. */
  initial?: Connection;
  /** Notified once a connection is saved (created or updated). */
  onSaved?: (saved: Connection) => void;
  /** Notified after a successful Save & Connect — passes the newly active id. */
  onConnected?: (id: string) => void;
}

interface FormState {
  name: string;
  host: string;
  port: string;
  database: string;
  username: string;
  password: string;
  sslmode: SslMode;
  /** sslmode to restore when switching back from AWS IAM to Password. */
  passwordSslmode: SslMode;
  ssl_root_cert: string;
  authMethod: AuthMethod;
  aws: AwsAuthValue;
  region: string;
  signingHost: string;
  signingPort: string;
  tunnelKind: TunnelKind;
  tunnelTargetKind: TunnelTargetKind;
  /** Instance id, or the SSM parameter name (without the `ssm:` prefix). */
  tunnelTarget: string;
  tunnelRemoteHost: string;
  tunnelRemotePort: string;
  /** Empty = inherit from AWS IAM authentication. */
  tunnelProfile: string;
  tunnelRegion: string;
  application_name: string;
  read_only: boolean;
  color: string | null;
}

function emptyForm(): FormState {
  return {
    name: "",
    host: "",
    port: "5432",
    database: "",
    username: "",
    password: "",
    sslmode: "prefer",
    passwordSslmode: "prefer",
    ssl_root_cert: "",
    authMethod: "password",
    aws: emptyAwsAuthValue("profile"),
    region: "",
    signingHost: "",
    signingPort: "",
    tunnelKind: "none",
    tunnelTargetKind: "instance",
    tunnelTarget: "",
    tunnelRemoteHost: "",
    tunnelRemotePort: "",
    tunnelProfile: "",
    tunnelRegion: "",
    application_name: "",
    read_only: false,
    color: null,
  };
}

function fromConnection(c: Connection, mode: Mode): FormState {
  const p = c.params as Partial<PostgresParams> & Record<string, unknown>;
  const auth = p.auth;
  const iam = auth?.method === "aws_iam" ? auth : null;
  const sslmode = (p.sslmode as SslMode | undefined) ?? "prefer";
  const tunnel = p.tunnel?.kind === "aws_ssm" ? p.tunnel : null;
  const isParam = tunnel?.target.startsWith(SSM_PARAMETER_PREFIX) ?? false;
  return {
    name: mode === "duplicate" ? `${c.name} (copy)` : c.name,
    host: typeof p.host === "string" ? p.host : "",
    port: typeof p.port === "number" ? String(p.port) : "5432",
    database: typeof p.database === "string" ? p.database : "",
    username: typeof p.username === "string" ? p.username : "",
    password: "",
    sslmode,
    passwordSslmode: iam ? "prefer" : sslmode,
    ssl_root_cert: typeof p.ssl_root_cert === "string" ? p.ssl_root_cert : "",
    authMethod: iam ? "aws_iam" : "password",
    aws: {
      ...emptyAwsAuthValue(iam?.aws_auth ?? "profile"),
      profile: iam?.profile ?? "",
    },
    region: iam?.region ?? "",
    signingHost: iam?.signing_host ?? "",
    signingPort: iam?.signing_port != null ? String(iam.signing_port) : "",
    tunnelKind: tunnel ? "aws_ssm" : "none",
    tunnelTargetKind: isParam ? "parameter" : "instance",
    tunnelTarget: tunnel
      ? isParam
        ? tunnel.target.slice(SSM_PARAMETER_PREFIX.length)
        : tunnel.target
      : "",
    tunnelRemoteHost: tunnel?.remote_host ?? "",
    tunnelRemotePort: tunnel?.remote_port != null ? String(tunnel.remote_port) : "",
    tunnelProfile: tunnel?.profile ?? "",
    tunnelRegion: tunnel?.region ?? "",
    application_name:
      typeof p.application_name === "string" ? p.application_name : "",
    read_only: Boolean(p.read_only),
    color: c.color ?? null,
  };
}

interface ValidationErrors {
  name?: string;
  host?: string;
  port?: string;
  database?: string;
  username?: string;
  application_name?: string;
  region?: string;
  profile?: string;
  accessKeys?: string;
  signingPort?: string;
  tunnelTarget?: string;
  tunnelRemotePort?: string;
  tunnelProfile?: string;
  tunnelRegion?: string;
}

function validPort(raw: string): boolean {
  const n = Number(raw);
  return Number.isInteger(n) && n >= 1 && n <= 65535;
}

function validate(form: FormState, keysOptional: boolean): ValidationErrors {
  const errs: ValidationErrors = {};
  if (!form.name.trim()) errs.name = "Required";
  if (!form.host.trim()) errs.host = "Required";
  const portNum = Number(form.port);
  if (!Number.isInteger(portNum) || portNum < 1 || portNum > 65535) {
    errs.port = "Port must be 1–65535";
  }
  if (!form.database.trim()) errs.database = "Required";
  if (!form.username.trim()) errs.username = "Required";
  if (form.application_name.trim().length > 0 && form.application_name.trim().length === 0) {
    errs.application_name = "Cannot be only whitespace";
  }
  if (form.authMethod === "aws_iam") {
    if (!form.region.trim()) errs.region = "Required";
    if (form.aws.method === "profile" && !form.aws.profile) errs.profile = "Select a profile";
    if (
      form.aws.method === "access_keys" &&
      !(keysOptional && !hasAwsKeyInput(form.aws)) &&
      !(form.aws.accessKeyId.trim() && form.aws.secretAccessKey.trim())
    ) {
      errs.accessKeys = "Access key ID and secret are required";
    }
    const sp = form.signingPort.trim();
    if (sp) {
      const n = Number(sp);
      if (!Number.isInteger(n) || n < 1 || n > 65535) errs.signingPort = "Port must be 1–65535";
    }
  }
  if (form.tunnelKind === "aws_ssm") {
    const target = form.tunnelTarget.trim();
    if (!target) {
      errs.tunnelTarget = "Required";
    } else if (form.tunnelTargetKind === "instance" && !INSTANCE_ID_RE.test(target)) {
      errs.tunnelTarget = "Expected an instance id like i-0123456789abcdef0";
    }
    const rp = form.tunnelRemotePort.trim();
    if (rp && !validPort(rp)) errs.tunnelRemotePort = "Port must be 1–65535";
    // With password auth there is no IAM profile/region to inherit.
    if (form.authMethod !== "aws_iam") {
      if (!form.tunnelProfile) errs.tunnelProfile = "Select a profile";
      if (!form.tunnelRegion) errs.tunnelRegion = "Required";
    }
  }
  return errs;
}

function buildTunnel(form: FormState): PgTunnel | undefined {
  if (form.tunnelKind !== "aws_ssm") return undefined;
  const target = form.tunnelTarget.trim();
  const tunnel: PgTunnel = {
    kind: "aws_ssm",
    target: form.tunnelTargetKind === "parameter" ? `${SSM_PARAMETER_PREFIX}${target}` : target,
  };
  const rh = form.tunnelRemoteHost.trim();
  if (rh) tunnel.remote_host = rh;
  const rp = form.tunnelRemotePort.trim();
  if (rp) tunnel.remote_port = Number(rp);
  if (form.tunnelProfile) tunnel.profile = form.tunnelProfile;
  if (form.tunnelRegion) tunnel.region = form.tunnelRegion;
  return tunnel;
}

function buildAuth(form: FormState): PgAuth {
  if (form.authMethod !== "aws_iam") return { method: "password" };
  const auth: Extract<PgAuth, { method: "aws_iam" }> = {
    method: "aws_iam",
    aws_auth: form.aws.method,
    region: form.region.trim(),
  };
  if (form.aws.method === "profile" && form.aws.profile) auth.profile = form.aws.profile;
  const sh = form.signingHost.trim();
  if (sh) auth.signing_host = sh;
  const sp = form.signingPort.trim();
  if (sp) auth.signing_port = Number(sp);
  return auth;
}

function toParams(form: FormState): PostgresParams {
  const appName = form.application_name.trim();
  const caPath = form.ssl_root_cert.trim();
  const tunnel = buildTunnel(form);
  return {
    host: form.host.trim(),
    port: Number(form.port),
    database: form.database.trim(),
    username: form.username.trim(),
    sslmode: form.sslmode,
    application_name: appName.length > 0 ? appName : null,
    read_only: form.read_only,
    auth: buildAuth(form),
    ...(caPath ? { ssl_root_cert: caPath } : {}),
    ...(tunnel ? { tunnel } : {}),
  };
}

type TestState =
  | { kind: "idle" }
  | { kind: "loading" }
  | { kind: "ok"; latencyMs: number; serverVersion: string }
  | { kind: "err"; error: AppError };

type SaveState =
  | { kind: "idle" }
  | { kind: "saving" }
  | { kind: "err"; error: AppError };

export function ConnectionForm({
  open,
  onOpenChange,
  mode,
  initial,
  onSaved,
  onConnected,
}: ConnectionFormProps) {
  const { items, create, update, refresh: refreshConnections } = useConnections();
  const [view, setView] = useState<"form" | "url">("form");
  const [form, setForm] = useState<FormState>(() =>
    initial ? fromConnection(initial, mode) : emptyForm(),
  );
  const [urlInput, setUrlInput] = useState("");
  const [urlError, setUrlError] = useState<string | null>(null);
  const [test, setTest] = useState<TestState>({ kind: "idle" });
  const [save, setSave] = useState<SaveState>({ kind: "idle" });
  const [refreshing, setRefreshing] = useState(false);
  const [refreshError, setRefreshError] = useState<string | null>(null);
  const [advancedOpen, setAdvancedOpen] = useState(false);
  const [tunnelRemoteOpen, setTunnelRemoteOpen] = useState(false);

  // What the stored connection used, so edits know which secret to keep/clear.
  const storedAuth = useMemo<{ method: AuthMethod; awsAuth: AwsAuthValue["method"] | null }>(() => {
    const a = (initial?.params as Partial<PostgresParams> | undefined)?.auth;
    if (mode === "edit" && a?.method === "aws_iam") return { method: "aws_iam", awsAuth: a.aws_auth };
    return { method: "password", awsAuth: null };
  }, [initial, mode]);
  // Stored access keys can be left blank in edit mode.
  const keysOptional = mode === "edit" && storedAuth.awsAuth === "access_keys";

  // Reset state when the dialog (re)opens.
  useEffect(() => {
    if (open) {
      const next = initial ? fromConnection(initial, mode) : emptyForm();
      setForm(next);
      setAdvancedOpen(Boolean(next.signingHost || next.signingPort));
      setTunnelRemoteOpen(Boolean(next.tunnelRemoteHost || next.tunnelRemotePort));
      setUrlInput("");
      setUrlError(null);
      setTest({ kind: "idle" });
      setSave({ kind: "idle" });
      setRefreshing(false);
      setRefreshError(null);
      setView("form");
    }
  }, [open, initial, mode]);

  const errors = useMemo(() => validate(form, keysOptional), [form, keysOptional]);
  const isValid = Object.keys(errors).length === 0;
  const isIam = form.authMethod === "aws_iam";
  const hasTunnel = form.tunnelKind === "aws_ssm";

  // Profiles are needed in IAM + profile mode and for the SSM tunnel.
  const { profiles, loading: profilesLoading } = useAwsProfiles(
    open && ((isIam && form.aws.method === "profile") || hasTunnel),
    (list) => {
      const first = list[0];
      setForm((f) => {
        if (f.authMethod !== "aws_iam" || f.aws.method !== "profile") return f;
        if (f.aws.profile !== "" || !first) return f;
        return {
          ...f,
          aws: { ...f.aws, profile: first.name },
          region: f.region || first.region || "",
        };
      });
    },
  );

  /** Fill an empty region from the signing host (or host) when it is an RDS endpoint. */
  function withRegionAutofill(f: FormState): FormState {
    if (f.authMethod !== "aws_iam" || f.region.trim()) return f;
    const detected = regionFromRdsHost(f.signingHost.trim() || f.host);
    return detected ? { ...f, region: detected } : f;
  }

  function setField<K extends keyof FormState>(key: K, value: FormState[K]) {
    setForm((f) => {
      const next = { ...f, [key]: value };
      return key === "host" || key === "signingHost" ? withRegionAutofill(next) : next;
    });
    setTest({ kind: "idle" });
  }

  function setAuthMethod(method: AuthMethod) {
    setForm((f) => {
      if (f.authMethod === method) return f;
      if (method === "aws_iam") {
        return withRegionAutofill({
          ...f,
          authMethod: method,
          passwordSslmode: f.sslmode,
          sslmode: "verify-full",
        });
      }
      return { ...f, authMethod: method, sslmode: f.passwordSslmode };
    });
    setTest({ kind: "idle" });
  }

  async function handleParse() {
    setUrlError(null);
    try {
      const parsed = await postgresApi.parseUrl(urlInput);
      const p = parsed.params;
      setForm((f) => ({
        ...f,
        host: p.host,
        port: String(p.port),
        database: p.database,
        username: p.username,
        password: parsed.password ?? f.password,
        sslmode: p.sslmode,
        passwordSslmode: p.sslmode,
        authMethod: "password",
        application_name: p.application_name ?? "",
        read_only: p.read_only,
        // Default the connection name to host/database if user hasn't set one.
        name: f.name.trim().length > 0 ? f.name : `${p.host} • ${p.database}`,
      }));
      setView("form");
    } catch (e) {
      setUrlError((e as AppError).message ?? "Could not parse URL");
    }
  }

  async function handleTest() {
    if (!isValid) return;
    setTest({ kind: "loading" });
    try {
      const params = toParams(form);
      let secret: string | undefined;
      if (!isIam) {
        secret = form.password.length > 0 ? form.password : await loadExistingSecret();
      } else if (form.aws.method === "access_keys") {
        secret = buildAwsSecret(form.aws) ?? (await loadExistingSecret());
      }
      const result: TestResult = await postgresApi.testConnection(params, secret ?? null);
      if (result.ok) {
        setTest({
          kind: "ok",
          latencyMs: result.latencyMs,
          serverVersion: result.serverVersion,
        });
      } else {
        setTest({ kind: "err", error: result.error });
      }
    } catch (e) {
      setTest({ kind: "err", error: toAppError(e) });
    }
  }

  async function loadExistingSecret(): Promise<string | undefined> {
    if (mode !== "edit" || !initial) return undefined;
    try {
      const s = await connectionsApi.getSecret(initial.id);
      return s ?? undefined;
    } catch {
      return undefined;
    }
  }

  async function handleRefreshSecret() {
    if (!initial?.id || refreshing) return;
    setRefreshing(true);
    setRefreshError(null);
    try {
      const value = await connectionsApi.refreshSecret(initial.id);
      setForm((f) => ({ ...f, password: value ?? "" }));
      setTest({ kind: "idle" });
    } catch (e) {
      setRefreshError(toAppError(e).message ?? "Could not refresh from Keychain");
    } finally {
      setRefreshing(false);
    }
  }

  // Synchronous re-entry guard: `save.kind` only disables the buttons after a
  // re-render, which a fast double click can beat.
  const submittingRef = useRef(false);

  async function persist(): Promise<Connection | null> {
    if (!isValid) return null;
    setSave({ kind: "saving" });
    try {
      const params = toParams(form);
      const trimmedName = form.name.trim();
      let saved: Connection;
      if (mode === "edit" && initial) {
        const patch: ConnectionUpdate = {
          name: trimmedName,
          params: params as unknown as Record<string, unknown>,
          color: form.color,
        };
        if (!isIam) {
          // Password: pass secret only if the user typed a new one.
          if (form.password.length > 0) patch.secret = form.password;
        } else if (form.aws.method === "access_keys") {
          // Access keys: only when typed (blank keeps the stored keys).
          if (hasAwsKeyInput(form.aws)) patch.secret = buildAwsSecret(form.aws);
        } else if (storedAuth.awsAuth !== "profile") {
          // IAM + profile stores no secret: clear any old DB password / keys.
          patch.secret = null;
        }
        saved = await update(initial.id, patch);
      } else {
        const secret = !isIam
          ? form.password.length > 0
            ? form.password
            : undefined
          : buildAwsSecret(form.aws);
        saved = await create({
          name: trimmedName,
          kind: POSTGRES_KIND,
          params: params as unknown as Record<string, unknown>,
          ...(secret ? { secret } : {}),
          color: form.color,
        });
      }
      setSave({ kind: "idle" });
      onSaved?.(saved);
      return saved;
    } catch (e) {
      setSave({ kind: "err", error: toAppError(e) });
      return null;
    }
  }

  async function handleSave() {
    if (submittingRef.current) return;
    submittingRef.current = true;
    try {
      const saved = await persist();
      if (saved) onOpenChange(false);
    } finally {
      submittingRef.current = false;
    }
  }

  async function handleSaveAndConnect() {
    // A second click while saving or connecting (an SSM tunnel can take
    // seconds to open) would otherwise create a duplicate connection.
    if (submittingRef.current) return;
    submittingRef.current = true;
    try {
      const saved = await persist();
      if (!saved) return;
      setSave({ kind: "saving" });
      try {
        await postgresApi.connect(saved.id);
        setSave({ kind: "idle" });
        onConnected?.(saved.id);
        onOpenChange(false);
      } catch (e) {
        setSave({ kind: "err", error: toAppError(e) });
      }
    } finally {
      submittingRef.current = false;
    }
  }

  const title =
    mode === "edit"
      ? "Edit Postgres connection"
      : mode === "duplicate"
        ? "Duplicate Postgres connection"
        : "New Postgres connection";

  if (!open) return null;

  return (
    <FormWindowSurface title={title} description="Fill the form or paste a connection URL. Test before saving.">
          <div className={styles.tabs} role="tablist">
            <button
              type="button"
              className={styles.tab}
              data-active={view === "form"}
              onClick={() => setView("form")}
            >
              Form
            </button>
            <button
              type="button"
              className={styles.tab}
              data-active={view === "url"}
              onClick={() => setView("url")}
            >
              URL
            </button>
          </div>

          {view === "url" && (
            <div>
              <div className={styles.urlRow}>
                <input
                  {...noAutoCorrectProps}
                  className={`${styles.input} ${styles.urlInput}`}
                  placeholder="postgresql://user:pass@host:5432/database?sslmode=require"
                  value={urlInput}
                  onChange={(e) => setUrlInput(e.target.value)}
                />
                <button
                  type="button"
                  className={`${styles.button} ${styles.primary}`}
                  onClick={handleParse}
                  disabled={urlInput.trim().length === 0}
                >
                  Parse
                </button>
              </div>
              {urlError && <div className={styles.error}>{urlError}</div>}
            </div>
          )}

          {view === "form" && (
            <div className={styles.grid}>
              <div className={`${styles.field} ${styles.fieldFull}`}>
                <label className={styles.label}>Name</label>
                <input
                  {...noAutoCorrectProps}
                  className={styles.input}
                  data-error={Boolean(errors.name)}
                  value={form.name}
                  onChange={(e) => setField("name", e.target.value)}
                />
                {errors.name && <div className={styles.error}>{errors.name}</div>}
              </div>

              <div className={`${styles.field} ${styles.fieldFull}`}>
                <ColorPicker
                  label="Color"
                  value={form.color}
                  onChange={(next) => setField("color", next)}
                />
              </div>

              <div className={styles.field}>
                <label className={styles.label}>Host</label>
                <input
                  {...noAutoCorrectProps}
                  className={styles.input}
                  data-error={Boolean(errors.host)}
                  value={form.host}
                  onChange={(e) => setField("host", e.target.value)}
                  placeholder="localhost"
                />
                {errors.host && <div className={styles.error}>{errors.host}</div>}
                {hasTunnel && (
                  <span className={styles.hint}>
                    Database endpoint as seen from the tunnel target — TLS and IAM use this name.
                  </span>
                )}
              </div>

              <div className={styles.field}>
                <label className={styles.label}>Port</label>
                <input
                  {...noAutoCorrectProps}
                  className={styles.input}
                  data-error={Boolean(errors.port)}
                  value={form.port}
                  onChange={(e) => setField("port", e.target.value)}
                  inputMode="numeric"
                />
                {errors.port && <div className={styles.error}>{errors.port}</div>}
              </div>

              {isIam &&
                !hasTunnel &&
                form.host.trim() !== "" &&
                !isRdsHost(form.host) &&
                !isRdsHost(form.signingHost) && (
                  <div className={`${styles.warning} ${styles.fieldFull}`} role="note">
                    IAM tokens are signed for the RDS endpoint — set Signing host when using a
                    tunnel or CNAME.
                  </div>
                )}

              <div className={styles.field}>
                <label className={styles.label}>Database</label>
                <input
                  {...noAutoCorrectProps}
                  className={styles.input}
                  data-error={Boolean(errors.database)}
                  value={form.database}
                  onChange={(e) => setField("database", e.target.value)}
                />
                {errors.database && <div className={styles.error}>{errors.database}</div>}
              </div>

              <div className={styles.field}>
                <label className={styles.label}>Username</label>
                <input
                  {...noAutoCorrectProps}
                  className={styles.input}
                  data-error={Boolean(errors.username)}
                  value={form.username}
                  onChange={(e) => setField("username", e.target.value)}
                />
                {errors.username && <div className={styles.error}>{errors.username}</div>}
                {isIam && (
                  <span className={styles.hint}>
                    Your IAM-enabled database role (e.g. ops_yourname)
                  </span>
                )}
              </div>

              <div className={`${styles.field} ${styles.fieldFull}`}>
                <label className={styles.label} id="pg-auth-label">Authentication</label>
                <div
                  className={styles.segmented}
                  role="radiogroup"
                  aria-labelledby="pg-auth-label"
                >
                  {(
                    [
                      ["password", "Password"],
                      ["aws_iam", "AWS IAM"],
                    ] as const
                  ).map(([value, label]) => (
                    <button
                      key={value}
                      type="button"
                      role="radio"
                      aria-checked={form.authMethod === value}
                      className={styles.segment}
                      data-active={form.authMethod === value}
                      onClick={() => setAuthMethod(value)}
                    >
                      {label}
                    </button>
                  ))}
                </div>
              </div>

              {!isIam && (
                <div className={`${styles.field} ${styles.fieldFull}`}>
                  <label className={styles.label}>Password</label>
                  <div className={styles.passwordRow}>
                    <input
                      {...noAutoCorrectProps}
                      className={`${styles.input} ${styles.passwordInput}`}
                      type="password"
                      aria-label="Password"
                      value={form.password}
                      onChange={(e) => setField("password", e.target.value)}
                      placeholder={
                        mode === "edit"
                          ? "leave blank to keep existing"
                          : ""
                      }
                    />
                    {mode === "edit" && initial?.id && (
                      <button
                        type="button"
                        className={styles.iconButton}
                        onClick={handleRefreshSecret}
                        disabled={refreshing}
                        title="Re-read from Keychain"
                        aria-label="Re-read from Keychain"
                      >
                        <RefreshIcon spinning={refreshing} />
                      </button>
                    )}
                  </div>
                  {refreshError && <div className={styles.error}>{refreshError}</div>}
                </div>
              )}

              {isIam && (
                <>
                  <div className={`${styles.field} ${styles.fieldFull}`}>
                    <AwsAuthFields
                      radioName="pg-aws-auth"
                      value={form.aws}
                      onChange={(aws) => {
                        setForm((f) => ({ ...f, aws }));
                        setTest({ kind: "idle" });
                      }}
                      profiles={profiles}
                      profilesLoading={profilesLoading}
                      onProfileSelect={(info) => {
                        if (info?.region) {
                          setForm((f) => (f.region ? f : { ...f, region: info.region ?? "" }));
                        }
                      }}
                      showKeyErrors={!keysOptional}
                      secretPlaceholder={keysOptional ? "leave blank to keep" : undefined}
                      sessionTokenHint="If you paste a session token, your credentials are time-limited."
                    />
                    {errors.profile && <div className={styles.error}>{errors.profile}</div>}
                    {errors.accessKeys && <div className={styles.error}>{errors.accessKeys}</div>}
                  </div>

                  <div className={styles.field}>
                    <label className={styles.label}>Region</label>
                    <select
                      className={styles.select}
                      data-error={Boolean(errors.region)}
                      value={form.region}
                      onChange={(e) => setField("region", e.target.value)}
                    >
                      <option value="">Select region…</option>
                      {form.region && !(AWS_REGIONS as readonly string[]).includes(form.region) && (
                        <option value={form.region}>{form.region}</option>
                      )}
                      {AWS_REGIONS.map((r) => (
                        <option key={r} value={r}>
                          {r}
                        </option>
                      ))}
                    </select>
                    {errors.region && <div className={styles.error}>{errors.region}</div>}
                  </div>
                </>
              )}

              <div className={styles.field}>
                <label className={styles.label}>SSL mode</label>
                <select
                  className={styles.select}
                  value={form.sslmode}
                  onChange={(e) => setField("sslmode", e.target.value as SslMode)}
                >
                  {(isIam ? IAM_SSL_MODES : SSL_MODES).map((m) => (
                    <option key={m} value={m}>
                      {m}
                    </option>
                  ))}
                </select>
                {isIam && <span className={styles.hint}>IAM requires TLS</span>}
              </div>

              <div className={`${styles.field} ${styles.fieldFull}`}>
                <label className={styles.label}>
                  CA certificate (PEM path) <span className={styles.optional}>(optional)</span>
                </label>
                <input
                  {...noAutoCorrectProps}
                  className={styles.input}
                  value={form.ssl_root_cert}
                  onChange={(e) => setField("ssl_root_cert", e.target.value)}
                  placeholder="/path/to/ca-bundle.pem"
                />
                <span className={styles.hint}>
                  Extra trusted CA for verify-ca / verify-full, added to the built-in roots.
                </span>
              </div>

              {isIam && (
                <div className={`${styles.field} ${styles.fieldFull}`}>
                  <button
                    type="button"
                    className={styles.disclosureToggle}
                    aria-expanded={advancedOpen}
                    onClick={() => setAdvancedOpen((o) => !o)}
                  >
                    {advancedOpen ? "▾" : "▸"} Advanced
                  </button>
                  {advancedOpen && (
                    <div className={styles.advancedBody}>
                      <div className={styles.field}>
                        <label className={styles.label}>Signing host</label>
                        <input
                          {...noAutoCorrectProps}
                          className={styles.input}
                          value={form.signingHost}
                          onChange={(e) => setField("signingHost", e.target.value)}
                          placeholder={form.host || "mydb.abc.us-east-1.rds.amazonaws.com"}
                        />
                      </div>
                      <div className={styles.field}>
                        <label className={styles.label}>Signing port</label>
                        <input
                          {...noAutoCorrectProps}
                          className={styles.input}
                          data-error={Boolean(errors.signingPort)}
                          inputMode="numeric"
                          value={form.signingPort}
                          onChange={(e) => setField("signingPort", e.target.value)}
                          placeholder={form.port || "5432"}
                        />
                        {errors.signingPort && (
                          <div className={styles.error}>{errors.signingPort}</div>
                        )}
                      </div>
                      <span className={`${styles.hint} ${styles.fieldFull}`}>
                        Use when connecting through an SSM/SSH port-forward or a CNAME. The
                        token is signed for this host/port; the TCP connection still goes to
                        Host/Port.
                      </span>
                    </div>
                  )}
                </div>
              )}

              <div className={`${styles.field} ${styles.fieldFull}`}>
                <label className={styles.label} id="pg-tunnel-label">
                  Tunnel
                </label>
                <div className={styles.segmented} role="radiogroup" aria-labelledby="pg-tunnel-label">
                  {(
                    [
                      ["none", "None"],
                      ["aws_ssm", "AWS SSM"],
                    ] as const
                  ).map(([value, label]) => (
                    <button
                      key={value}
                      type="button"
                      role="radio"
                      aria-checked={form.tunnelKind === value}
                      className={styles.segment}
                      data-active={form.tunnelKind === value}
                      onClick={() => setField("tunnelKind", value)}
                    >
                      {label}
                    </button>
                  ))}
                </div>
                {hasTunnel && (
                  <span className={styles.hint}>
                    Argus opens an SSM port-forwarding session through the target while the connection
                    is open. Requires the AWS Session Manager plugin.
                  </span>
                )}
              </div>

              {hasTunnel && (
                <>
                  <div className={`${styles.field} ${styles.fieldFull}`}>
                    <label className={styles.label}>Target</label>
                    <div className={styles.segmented} role="radiogroup" aria-label="Tunnel target type">
                      {(
                        [
                          ["instance", "Instance ID"],
                          ["parameter", "SSM parameter"],
                        ] as const
                      ).map(([value, label]) => (
                        <button
                          key={value}
                          type="button"
                          role="radio"
                          aria-checked={form.tunnelTargetKind === value}
                          className={styles.segment}
                          data-active={form.tunnelTargetKind === value}
                          onClick={() => setField("tunnelTargetKind", value)}
                        >
                          {label}
                        </button>
                      ))}
                    </div>
                    <input
                      {...noAutoCorrectProps}
                      className={styles.input}
                      aria-label="Tunnel target"
                      data-error={Boolean(errors.tunnelTarget)}
                      value={form.tunnelTarget}
                      onChange={(e) => setField("tunnelTarget", e.target.value)}
                      placeholder={
                        form.tunnelTargetKind === "instance"
                          ? "i-0123456789abcdef0"
                          : "/network/bastion-instance-id"
                      }
                    />
                    {errors.tunnelTarget && <div className={styles.error}>{errors.tunnelTarget}</div>}
                    {form.tunnelTargetKind === "parameter" && (
                      <span className={styles.hint}>
                        Parameter holding the instance id; read every time the tunnel opens.
                      </span>
                    )}
                  </div>

                  <div className={styles.field}>
                    <label className={styles.label}>Tunnel profile</label>
                    <select
                      className={styles.select}
                      data-error={Boolean(errors.tunnelProfile)}
                      value={form.tunnelProfile}
                      onChange={(e) => setField("tunnelProfile", e.target.value)}
                    >
                      <option value="">
                        {isIam ? "Same as IAM authentication" : "Select a profile…"}
                      </option>
                      {form.tunnelProfile && !profiles.some((pr) => pr.name === form.tunnelProfile) && (
                        <option value={form.tunnelProfile}>{form.tunnelProfile}</option>
                      )}
                      {profiles.map((pr) => (
                        <option key={pr.name} value={pr.name}>
                          {pr.name}
                          {pr.sso ? " (SSO)" : ""}
                        </option>
                      ))}
                    </select>
                    {errors.tunnelProfile && <div className={styles.error}>{errors.tunnelProfile}</div>}
                    {profilesLoading && <span className={styles.hint}>Loading profiles…</span>}
                  </div>

                  <div className={styles.field}>
                    <label className={styles.label}>Tunnel region</label>
                    <select
                      className={styles.select}
                      data-error={Boolean(errors.tunnelRegion)}
                      value={form.tunnelRegion}
                      onChange={(e) => setField("tunnelRegion", e.target.value)}
                    >
                      <option value="">
                        {isIam ? "Same as IAM authentication" : "Select region…"}
                      </option>
                      {form.tunnelRegion &&
                        !(AWS_REGIONS as readonly string[]).includes(form.tunnelRegion) && (
                          <option value={form.tunnelRegion}>{form.tunnelRegion}</option>
                        )}
                      {AWS_REGIONS.map((r) => (
                        <option key={r} value={r}>
                          {r}
                        </option>
                      ))}
                    </select>
                    {errors.tunnelRegion && <div className={styles.error}>{errors.tunnelRegion}</div>}
                  </div>

                  <div className={`${styles.field} ${styles.fieldFull}`}>
                    <button
                      type="button"
                      className={styles.disclosureToggle}
                      aria-expanded={tunnelRemoteOpen}
                      onClick={() => setTunnelRemoteOpen((o) => !o)}
                    >
                      {tunnelRemoteOpen ? "▾" : "▸"} Remote endpoint
                    </button>
                    {tunnelRemoteOpen && (
                      <div className={styles.advancedBody}>
                        <div className={styles.field}>
                          <label className={styles.label}>Remote host</label>
                          <input
                            {...noAutoCorrectProps}
                            className={styles.input}
                            value={form.tunnelRemoteHost}
                            onChange={(e) => setField("tunnelRemoteHost", e.target.value)}
                            placeholder={form.host || "same as Host"}
                          />
                        </div>
                        <div className={styles.field}>
                          <label className={styles.label}>Remote port</label>
                          <input
                            {...noAutoCorrectProps}
                            className={styles.input}
                            data-error={Boolean(errors.tunnelRemotePort)}
                            inputMode="numeric"
                            value={form.tunnelRemotePort}
                            onChange={(e) => setField("tunnelRemotePort", e.target.value)}
                            placeholder={form.port || "5432"}
                          />
                          {errors.tunnelRemotePort && (
                            <div className={styles.error}>{errors.tunnelRemotePort}</div>
                          )}
                        </div>
                        <span className={`${styles.hint} ${styles.fieldFull}`}>
                          Where the target forwards to. Defaults to Host/Port; TLS and the IAM token
                          always use Host.
                        </span>
                      </div>
                    )}
                  </div>
                </>
              )}

              <div className={styles.field}>
                <label className={styles.label}>Application name</label>
                <input
                  {...noAutoCorrectProps}
                  className={styles.input}
                  value={form.application_name}
                  onChange={(e) => setField("application_name", e.target.value)}
                  placeholder="argus"
                />
              </div>

              <label className={`${styles.toggleRow} ${styles.fieldFull}`}>
                <input
                  type="checkbox"
                  checked={form.read_only}
                  onChange={(e) => setField("read_only", e.target.checked)}
                />
                <span>Read-only — block all writes from this connection</span>
              </label>

              {mode === "edit" && initial ? (
                <div className={`${styles.field} ${styles.fieldFull}`}>
                  <ContextFolderRow
                    connectionId={initial.id}
                    contextPath={(items.find((c) => c.id === initial.id) ?? initial).context_path ?? null}
                    onChanged={() => { void refreshConnections(); }}
                  />
                </div>
              ) : (
                <div className={`${styles.field} ${styles.fieldFull}`}>
                  <p className={styles.subtitle} style={{ margin: 0 }}>
                    Save this connection first to link a context folder.
                  </p>
                </div>
              )}
            </div>
          )}

          {test.kind === "ok" && (
            <div className={styles.testRow} data-kind="ok">
              Connected — {test.serverVersion} <span className={styles.testCode}>({test.latencyMs}ms)</span>
            </div>
          )}
          {test.kind === "err" && (
            <div className={styles.testRow} data-kind="err">
              {test.error.message}
              {test.error.postgres?.code && (
                <span className={styles.testCode}>SQLSTATE {test.error.postgres.code}</span>
              )}
            </div>
          )}
          {test.kind === "loading" && (
            <div className={styles.testRow}>Testing connection…</div>
          )}

          {save.kind === "err" && (
            <div className={styles.testRow} data-kind="err">
              Save failed: {save.error.message}
            </div>
          )}

          <div className={styles.footer}>
            <button
              type="button"
              className={styles.button}
              onClick={handleTest}
              disabled={!isValid || test.kind === "loading"}
            >
              Test
            </button>
            <div className={styles.footerRight}>
              <button
                type="button"
                className={styles.button}
                onClick={() => onOpenChange(false)}
              >
                Cancel
              </button>
              <button
                type="button"
                className={styles.button}
                onClick={handleSave}
                disabled={!isValid || save.kind === "saving"}
              >
                Save
              </button>
              <button
                type="button"
                className={`${styles.button} ${styles.primary}`}
                onClick={handleSaveAndConnect}
                disabled={!isValid || save.kind === "saving"}
              >
                Save & Connect
              </button>
            </div>
          </div>
    </FormWindowSurface>
  );
}

function RefreshIcon({ spinning }: { spinning: boolean }) {
  return (
    <svg
      role="img"
      aria-hidden="true"
      width={14}
      height={14}
      viewBox="0 0 24 24"
      fill="none"
      stroke="currentColor"
      strokeWidth={1.5}
      strokeLinecap="round"
      strokeLinejoin="round"
      className={spinning ? styles.spinning : undefined}
    >
      <path d="M21 12a9 9 0 1 1-3-6.7L21 8" />
      <path d="M21 3v5h-5" />
    </svg>
  );
}
