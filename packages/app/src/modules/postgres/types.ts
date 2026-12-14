import type { AppError } from "@/platform/errors/AppError";
import type { AwsAuthMethod } from "@/platform/aws/types";

export type SslMode = "disable" | "prefer" | "require" | "verify-ca" | "verify-full";

export const SSL_MODES: SslMode[] = [
  "disable",
  "prefer",
  "require",
  "verify-ca",
  "verify-full",
];

export type PgAuth =
  | { method: "password" }
  | {
      method: "aws_iam";
      aws_auth: AwsAuthMethod;
      profile?: string;
      region: string;
      signing_host?: string;
      signing_port?: number;
    };

/**
 * How the connection reaches the server. Absent = direct TCP to host:port.
 * `target` is an instance / managed-node id (`i-…`, `mi-…`) or
 * `ssm:<parameter name>` holding that id.
 */
export type PgTunnel = {
  kind: "aws_ssm";
  target: string;
  remote_host?: string;
  remote_port?: number;
  profile?: string;
  region?: string;
};

/** Prefix of a tunnel target read from an SSM parameter. */
export const SSM_PARAMETER_PREFIX = "ssm:";

/** SSL modes allowed when authenticating with AWS IAM (TLS is mandatory). */
export const IAM_SSL_MODES: SslMode[] = ["require", "verify-ca", "verify-full"];

export interface PostgresParams {
  host: string;
  port: number;
  database: string;
  username: string;
  sslmode: SslMode;
  application_name?: string | null;
  read_only: boolean;
  auth?: PgAuth;
  /** Path to a PEM CA bundle added to the trust store (any auth mode). */
  ssl_root_cert?: string;
  /** Optional AWS SSM tunnel opened by Argus for this connection. */
  tunnel?: PgTunnel;
}

export type TestResult =
  | { ok: true; latencyMs: number; serverVersion: string }
  | { ok: false; error: AppError };

export interface ActiveConnection {
  id: string;
  server_version: string;
  read_only: boolean;
  connected_at_unix_ms: number;
}

export interface ConnectResult {
  server_version: string;
  read_only: boolean;
}

export interface ParseUrlResult {
  params: PostgresParams;
  password: string | null;
}

export const POSTGRES_KIND = "postgres";
