use std::collections::HashMap;
use std::sync::{Arc, Mutex as StdMutex};

use deadpool_postgres::{Hook, HookError, Manager, ManagerConfig, Pool, RecyclingMethod};
use rustls::ClientConfig;
use serde::Serialize;
use tokio::sync::RwLock;
use tokio_postgres::Config as PgConfig;
use tokio_postgres::NoTls;
use tokio_postgres_rustls::MakeRustlsConnect;
use uuid::Uuid;

use crate::error::{AppError, AppResult};
use crate::modules::postgres::iam::{
    decorate_auth_error, signer_for, take_slot, ConnectErrorSlot, PgConnect, PgTls, TokenSigner,
    TunnelRoute,
};
use crate::modules::postgres::params::PostgresParams;
use crate::modules::postgres::tls::{apply_tls_to_pg_config, client_config_for, read_extra_ca};
use crate::modules::postgres::tunnel::{route_for, tunnel_for};
use crate::platform::aws::ssm_tunnel::SsmTunnel;
use crate::platform::{connections, secrets};

/// Maximum simultaneous connections per Postgres pool.
const POOL_MAX_SIZE: usize = 4;

/// Active pool entry. The `pool` field is intentionally pub(super) — only the
/// helpers in this module may obtain a client and run queries, which is how we
/// enforce the read-only contract module-wide.
pub(crate) struct ActivePool {
    pub(super) pool: Pool,
    pub server_version: String,
    pub read_only: bool,
    pub connected_at_unix_ms: i64,
    /// The exact rustls client config the pool was built with (`None` for
    /// `sslmode=disable`). Reused by the `pg_cancel_backend`-style cancellation
    /// path so cancel requests share the pool's trust store (RDS bundle,
    /// custom CA, verify-ca semantics) instead of rebuilding it from sslmode.
    pub(super) tls: Option<Arc<ClientConfig>>,
    /// Side channel for AWS errors raised inside the pool's `Connect`
    /// implementation (IAM signing, SSM tunnel); `None` for plain pools.
    pub(super) connect_error: Option<ConnectErrorSlot>,
    /// The connection's SSM tunnel, closed together with the pool.
    pub(super) tunnel: Option<Arc<SsmTunnel>>,
}

impl ActivePool {
    /// Check a client out of the pool. An IAM signing or tunnel failure that
    /// happened inside `PgConnect` replaces the generic pool error.
    pub(super) async fn get_client(&self) -> AppResult<deadpool_postgres::Object> {
        match self.pool.get().await {
            Ok(c) => Ok(c),
            Err(e) => Err(map_pool_error(e, self.connect_error.as_ref())),
        }
    }
}

/// Convert a deadpool error into an `AppError`, preferring a stored IAM
/// signing error and keeping the SQLSTATE of backend errors.
fn map_pool_error(
    e: deadpool_postgres::PoolError,
    connect_error: Option<&ConnectErrorSlot>,
) -> AppError {
    if let Some(slot) = connect_error {
        if let Some(stored) = take_slot(slot) {
            return stored;
        }
    }
    let code = match &e {
        deadpool_postgres::PoolError::Backend(pg) => pg.code().map(|c| c.code().to_string()),
        _ => None,
    };
    let message = format!("acquire from pool: {e}");
    match code {
        Some(code) => AppError::postgres_with_code(code, message),
        None => AppError::postgres(message),
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ActivePoolSummary {
    pub id: Uuid,
    pub server_version: String,
    pub read_only: bool,
    pub connected_at_unix_ms: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct ConnectResult {
    pub server_version: String,
    pub read_only: bool,
}

/// Singleton registry of active pools, stored as Tauri state.
pub struct PgPoolRegistry {
    pools: RwLock<HashMap<Uuid, ActivePool>>,
}

impl PgPoolRegistry {
    pub fn new() -> Self {
        Self {
            pools: RwLock::new(HashMap::new()),
        }
    }

    /// Snapshot the active pools.
    pub async fn list_active(&self) -> Vec<ActivePoolSummary> {
        let guard = self.pools.read().await;
        guard
            .iter()
            .map(|(id, p)| ActivePoolSummary {
                id: *id,
                server_version: p.server_version.clone(),
                read_only: p.read_only,
                connected_at_unix_ms: p.connected_at_unix_ms,
            })
            .collect()
    }

    /// True if a pool is registered for the id.
    pub async fn is_active(&self, id: &Uuid) -> bool {
        self.pools.read().await.contains_key(id)
    }

    /// Build and register a pool, eagerly verifying the handshake.
    /// Idempotent: if a pool already exists for `id`, returns its summary.
    pub async fn connect(
        &self,
        params: PostgresParams,
        secret: Option<String>,
        id: Uuid,
    ) -> AppResult<ConnectResult> {
        // Idempotent fast path.
        {
            let guard = self.pools.read().await;
            if let Some(existing) = guard.get(&id) {
                return Ok(ConnectResult {
                    server_version: existing.server_version.clone(),
                    read_only: existing.read_only,
                });
            }
        }

        params.validate()?;
        // Built (not opened) here; opened eagerly in `connect_with_tunnel` so
        // tunnel errors are returned by Connect, and closed on any failure.
        let tunnel = tunnel_for(&params, secret.as_deref()).await?;
        let result = self
            .connect_with_tunnel(&params, secret.as_deref(), id, tunnel.clone())
            .await;
        match result {
            Ok(Some(r)) => Ok(r),
            Ok(None) => {
                // A concurrent connect registered first: keep its pool.
                if let Some(t) = &tunnel {
                    t.close().await;
                }
                let guard = self.pools.read().await;
                let existing = guard
                    .get(&id)
                    .ok_or_else(|| AppError::Internal("pool vanished during connect".into()))?;
                Ok(ConnectResult {
                    server_version: existing.server_version.clone(),
                    read_only: existing.read_only,
                })
            }
            Err(e) => {
                if let Some(t) = &tunnel {
                    t.close().await;
                }
                Err(e)
            }
        }
    }

    /// Build the pool (through `tunnel` when set), verify the handshake and
    /// register it. `Ok(None)` when another connect registered `id` first.
    async fn connect_with_tunnel(
        &self,
        params: &PostgresParams,
        secret: Option<&str>,
        id: Uuid,
        tunnel: Option<Arc<SsmTunnel>>,
    ) -> AppResult<Option<ConnectResult>> {
        let extra_ca = read_extra_ca(params.ssl_root_cert.as_deref())?;
        let tls = client_config_for(params.sslmode, extra_ca.as_deref())?;

        // IAM mode: the keychain secret is the AWS credential JSON, never a DB
        // password. Sign once eagerly so credential failures (e.g. expired
        // SSO) surface as a proper `AppError::Aws` before touching the pool.
        let signer = signer_for(params, secret).await?;
        let db_password = match &signer {
            Some(signer) => {
                signer.sign().await?;
                None
            }
            None => secret,
        };
        if let Some(t) = &tunnel {
            t.ensure_open().await?;
        }
        let pg_cfg = build_pg_config(params, db_password);
        let route = tunnel.clone().map(|t| route_for(params, db_password, t));
        let (pool, connect_error) = build_pool(pg_cfg, params, tls.clone(), signer, route)?;

        // Eagerly fetch one connection to fail fast on auth/network/handshake.
        let server_version = {
            let client = pool
                .get()
                .await
                .map_err(|e| map_pool_error(e, connect_error.as_ref()))
                .map_err(|e| decorate_auth_error(e, params))?;
            let row = client
                .query_one("SELECT version()", &[])
                .await
                .map_err(AppError::from)
                .map_err(|e| decorate_auth_error(e, params))?;
            row.get::<_, String>(0)
        };

        let now_ms = now_unix_ms();
        let active = ActivePool {
            pool,
            server_version: server_version.clone(),
            read_only: params.read_only,
            connected_at_unix_ms: now_ms,
            tls,
            connect_error,
            tunnel,
        };
        let mut guard = self.pools.write().await;
        // Re-check in case of concurrent connect.
        if guard.contains_key(&id) {
            return Ok(None);
        }
        guard.insert(id, active);
        Ok(Some(ConnectResult {
            server_version,
            read_only: params.read_only,
        }))
    }

    /// Drop the pool for `id` if its connection row no longer exists.
    ///
    /// The UI only disconnects before deleting when a connection is already
    /// active, so a connection deleted while `connect` is in flight would
    /// otherwise keep its pool (and its SSM tunnel process) alive until the
    /// workspace closes. Returns `true` when the pool was discarded.
    pub async fn discard_if_deleted(
        &self,
        db: &StdMutex<rusqlite::Connection>,
        id: Uuid,
    ) -> AppResult<bool> {
        if connection_exists(db, id)? {
            return Ok(false);
        }
        self.disconnect(&id).await;
        Ok(true)
    }

    /// Remove the pool. Idle connections close on drop; in-flight ones complete.
    /// The connection's SSM tunnel (if any) is closed after the pool is removed.
    pub async fn disconnect(&self, id: &Uuid) -> bool {
        let removed = self.pools.write().await.remove(id);
        match removed {
            Some(active) => {
                close_tunnel(active).await;
                true
            }
            None => false,
        }
    }

    /// Drain every registered pool in a single locked snapshot. Returns the
    /// number of pools that were dropped. Idle connections close on drop;
    /// in-flight ones complete.
    pub async fn disconnect_all(&self) -> usize {
        let drained: Vec<ActivePool> = {
            let mut guard = self.pools.write().await;
            guard.drain().map(|(_, p)| p).collect()
        };
        let count = drained.len();
        futures::future::join_all(drained.into_iter().map(close_tunnel)).await;
        count
    }

    /// Borrow a client from the registered pool. `pub(crate)` so only modules
    /// inside `modules::postgres` can use it (the schema browser shares one
    /// client across multiple introspection queries). External callers must go
    /// through `execute_query` / `execute_mutation`, which preserve the
    /// read-only mutation gate.
    pub(crate) async fn acquire(&self, id: &Uuid) -> AppResult<deadpool_postgres::Object> {
        let guard = self.pools.read().await;
        let entry = guard
            .get(id)
            .ok_or_else(|| AppError::NotFound(format!("no active pool for {id}")))?;
        entry.get_client().await
    }

    /// Read the stored TLS config for an active pool. Used by the cancellation
    /// path: a cancel request opens a fresh short-lived connection, which must
    /// use the same trust configuration as the original connection.
    pub(crate) async fn tls_for(&self, id: &Uuid) -> AppResult<Option<Arc<ClientConfig>>> {
        let guard = self.pools.read().await;
        let entry = guard
            .get(id)
            .ok_or_else(|| AppError::NotFound(format!("no active pool for {id}")))?;
        Ok(entry.tls.clone())
    }

    /// Run a SELECT-style query against the pool. Always allowed.
    #[allow(dead_code)]
    pub async fn execute_query(
        &self,
        id: &Uuid,
        sql: &str,
        params: &[&(dyn tokio_postgres::types::ToSql + Sync)],
    ) -> AppResult<Vec<tokio_postgres::Row>> {
        let guard = self.pools.read().await;
        let entry = guard
            .get(id)
            .ok_or_else(|| AppError::NotFound(format!("no active pool for {id}")))?;
        let client = entry.get_client().await?;
        Ok(client.query(sql, params).await?)
    }

    /// Run a DML/DDL statement. Rejected before reaching the wire if the pool
    /// is read-only.
    #[allow(dead_code)]
    pub async fn execute_mutation(
        &self,
        id: &Uuid,
        sql: &str,
        params: &[&(dyn tokio_postgres::types::ToSql + Sync)],
    ) -> AppResult<u64> {
        let guard = self.pools.read().await;
        let entry = guard
            .get(id)
            .ok_or_else(|| AppError::NotFound(format!("no active pool for {id}")))?;
        if entry.read_only {
            return Err(AppError::Validation("connection is read-only".into()));
        }
        let client = entry.get_client().await?;
        Ok(client.execute(sql, params).await?)
    }
}

impl Default for PgPoolRegistry {
    fn default() -> Self {
        Self::new()
    }
}

/// Drop the pool, then close its SSM tunnel (if any).
async fn close_tunnel(active: ActivePool) {
    let tunnel = active.tunnel.clone();
    drop(active);
    if let Some(t) = tunnel {
        t.close().await;
    }
}

/// Build a tokio-postgres Config from our typed params + optional password.
pub(super) fn build_pg_config(params: &PostgresParams, password: Option<&str>) -> PgConfig {
    let mut cfg = build_pg_config_base(params, password);
    cfg.host(&params.host).port(params.port);
    cfg
}

/// Everything but host / port (tunneled connections set those per physical
/// connection, see `TunnelRoute`).
pub(super) fn build_pg_config_base(params: &PostgresParams, password: Option<&str>) -> PgConfig {
    let mut cfg = PgConfig::new();
    cfg.dbname(&params.database)
        .user(&params.username)
        .application_name(params.effective_application_name());
    if let Some(pw) = password {
        cfg.password(pw);
    }
    apply_tls_to_pg_config(&mut cfg, params.sslmode);
    cfg
}

/// Build the deadpool pool, applying the read-only hook when needed.
///
/// With a `signer` (IAM auth) and/or a tunnel `route` the pool uses
/// `PgConnect`, which signs a fresh token and/or (re)opens the tunnel for every
/// new physical connection; otherwise the static-password
/// `Manager::from_config` path is used. `tls` is `None` for `sslmode=disable`.
fn build_pool(
    pg_cfg: PgConfig,
    params: &PostgresParams,
    tls: Option<Arc<ClientConfig>>,
    signer: Option<Arc<dyn TokenSigner>>,
    route: Option<TunnelRoute>,
) -> AppResult<(Pool, Option<ConnectErrorSlot>)> {
    let mgr_config = ManagerConfig {
        recycling_method: RecyclingMethod::Fast,
    };

    let mut connect_error = None;
    let mgr = match (signer, route, tls) {
        (Some(_), _, None) => {
            return Err(AppError::Internal(
                "IAM authentication requires a TLS configuration".into(),
            ))
        }
        (None, None, Some(rustls_cfg)) => {
            let connector = MakeRustlsConnect::new((*rustls_cfg).clone());
            Manager::from_config(pg_cfg, connector, mgr_config)
        }
        (None, None, None) => Manager::from_config(pg_cfg, NoTls, mgr_config),
        (signer, route, tls) => {
            let tls = match tls {
                Some(cfg) => PgTls::Rustls(MakeRustlsConnect::new((*cfg).clone())),
                None => PgTls::NoTls,
            };
            let connect = PgConnect::new(signer, route, tls);
            connect_error = Some(connect.error_slot());
            Manager::from_connect(pg_cfg, connect, mgr_config)
        }
    };

    let mut builder = Pool::builder(mgr).max_size(POOL_MAX_SIZE);

    if params.read_only {
        builder = builder.post_create(Hook::async_fn(|client, _| {
            Box::pin(async move {
                client
                    .batch_execute(
                        "SET SESSION default_transaction_read_only = on; \
                         SET SESSION transaction_read_only = on;",
                    )
                    .await
                    .map_err(|e| HookError::Message(format!("read-only hook: {e}").into()))?;
                Ok(())
            })
        }));
    }

    let pool = builder
        .build()
        .map_err(|e| AppError::Internal(format!("pool builder: {e}")))?;
    Ok((pool, connect_error))
}

/// Resolve a connection's params + secret from the registry, returning a tuple
/// suitable for `connect()`. Acquires the DB lock briefly.
/// True if a connection row with `id` exists.
pub fn connection_exists(db: &StdMutex<rusqlite::Connection>, id: Uuid) -> AppResult<bool> {
    let conn = db.lock().expect("db poisoned");
    let found = conn
        .query_row(
            "SELECT 1 FROM connections WHERE id = ?1",
            rusqlite::params![id.as_bytes().to_vec()],
            |_| Ok(()),
        )
        .map(|_| true)
        .or_else(|e| match e {
            rusqlite::Error::QueryReturnedNoRows => Ok(false),
            other => Err(AppError::from(other)),
        })?;
    Ok(found)
}

pub fn load_connection_input(
    db: &StdMutex<rusqlite::Connection>,
    id: Uuid,
) -> AppResult<(PostgresParams, Option<String>)> {
    let conn = db.lock().expect("db poisoned");
    let row = conn
        .query_row(
            "SELECT name, kind, params_json FROM connections WHERE id = ?1",
            rusqlite::params![id.as_bytes().to_vec()],
            |r| {
                let _name: String = r.get(0)?;
                let kind: String = r.get(1)?;
                let params_json: String = r.get(2)?;
                Ok((kind, params_json))
            },
        )
        .map_err(|e| match e {
            rusqlite::Error::QueryReturnedNoRows => {
                AppError::NotFound(format!("connection {id} not found"))
            }
            other => AppError::from(other),
        })?;
    let (kind, params_json) = row;
    if kind != "postgres" {
        return Err(AppError::Validation(format!(
            "connection {id} is kind '{kind}', not 'postgres'"
        )));
    }
    let value: serde_json::Value = serde_json::from_str(&params_json)?;
    let params = PostgresParams::from_json(&value)?;
    drop(conn);

    let secret = secrets::get(&id)?;
    Ok((params, secret))
}

/// Helper used by the connections-create flow to validate Postgres params at
/// the registry boundary before persisting.
pub fn validate_postgres_kind(input: &connections::ConnectionInput) -> AppResult<()> {
    if input.kind == "postgres" {
        let p = PostgresParams::from_json(&input.params)?;
        p.validate()?;
    }
    Ok(())
}

fn now_unix_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn list_active_initial_is_empty() {
        let reg = PgPoolRegistry::new();
        assert!(reg.list_active().await.is_empty());
    }

    fn db_with_connection(id: Uuid) -> StdMutex<rusqlite::Connection> {
        let conn = crate::platform::storage::open_in_memory().expect("open in-memory db");
        conn.execute(
            "INSERT INTO connections (id, name, kind, params_json, created_at, updated_at)
             VALUES (?1, 'pg', 'postgres', '{}', 0, 0)",
            rusqlite::params![id.as_bytes().to_vec()],
        )
        .expect("insert connection");
        StdMutex::new(conn)
    }

    #[test]
    fn connection_exists_reports_rows() {
        let id = Uuid::new_v4();
        let db = db_with_connection(id);
        assert!(connection_exists(&db, id).unwrap());
        assert!(!connection_exists(&db, Uuid::new_v4()).unwrap());
    }

    #[tokio::test]
    async fn discard_if_deleted_keeps_pools_of_existing_connections() {
        let id = Uuid::new_v4();
        let db = db_with_connection(id);
        let reg = PgPoolRegistry::new();
        assert!(!reg.discard_if_deleted(&db, id).await.unwrap());
    }

    #[tokio::test]
    async fn discard_if_deleted_drops_pools_of_deleted_connections() {
        let db = db_with_connection(Uuid::new_v4());
        let reg = PgPoolRegistry::new();
        assert!(reg.discard_if_deleted(&db, Uuid::new_v4()).await.unwrap());
    }

    #[tokio::test]
    async fn disconnect_when_absent_returns_false() {
        let reg = PgPoolRegistry::new();
        assert!(!reg.disconnect(&Uuid::new_v4()).await);
    }

    #[tokio::test]
    async fn disconnect_all_on_empty_registry_returns_zero() {
        let reg = PgPoolRegistry::new();
        assert_eq!(reg.disconnect_all().await, 0);
        assert!(reg.list_active().await.is_empty());
    }

    #[tokio::test]
    async fn execute_mutation_on_unknown_id_returns_not_found() {
        let reg = PgPoolRegistry::new();
        let err = reg
            .execute_mutation(&Uuid::new_v4(), "UPDATE x SET y=1", &[])
            .await
            .unwrap_err();
        assert!(matches!(err, AppError::NotFound(_)));
    }

    // Live tests are gated behind a feature flag so CI does not need a server.
    #[cfg(feature = "live-pg-tests")]
    mod live {
        use super::*;
        use crate::modules::postgres::params::SslMode;

        fn live_params() -> (PostgresParams, Option<String>) {
            // Expects PG_TEST_URL=postgres://user:pass@localhost:5432/postgres
            let url = std::env::var("PG_TEST_URL").expect("PG_TEST_URL");
            let parsed = crate::modules::postgres::url::parse_postgres_url(&url).unwrap();
            (parsed.params, parsed.password)
        }

        #[tokio::test]
        async fn live_connect_and_query() {
            let reg = PgPoolRegistry::new();
            let id = Uuid::new_v4();
            let (params, pw) = live_params();
            let res = reg.connect(params, pw, id).await.unwrap();
            assert!(res.server_version.starts_with("PostgreSQL"));
            let rows = reg.execute_query(&id, "SELECT 1::int", &[]).await.unwrap();
            assert_eq!(rows[0].get::<_, i32>(0), 1);
        }

        #[tokio::test]
        async fn live_disconnect_all_drops_every_pool() {
            let reg = PgPoolRegistry::new();
            let (params, pw) = live_params();
            let id1 = Uuid::new_v4();
            let id2 = Uuid::new_v4();
            reg.connect(params.clone(), pw.clone(), id1).await.unwrap();
            reg.connect(params, pw, id2).await.unwrap();
            assert_eq!(reg.list_active().await.len(), 2);

            let dropped = reg.disconnect_all().await;
            assert_eq!(dropped, 2);
            assert!(reg.list_active().await.is_empty());
        }

        #[tokio::test]
        async fn live_read_only_rejects_mutation() {
            let reg = PgPoolRegistry::new();
            let id = Uuid::new_v4();
            let (mut params, pw) = live_params();
            params.read_only = true;
            params.sslmode = SslMode::Disable;
            reg.connect(params, pw, id).await.unwrap();
            let err = reg
                .execute_mutation(&id, "CREATE TEMP TABLE _argus_ro_test (x int)", &[])
                .await
                .unwrap_err();
            match err {
                AppError::Validation(m) => assert!(m.contains("read-only")),
                other => panic!("expected validation, got {other:?}"),
            }
        }

        /// Live RDS IAM auth test (ignored by default; also needs
        /// `--features live-pg-tests`). Required env vars:
        ///
        /// - `ARGUS_PG_IAM_HOST`    RDS / Aurora / Proxy endpoint
        /// - `ARGUS_PG_IAM_PORT`    port (e.g. 5432)
        /// - `ARGUS_PG_IAM_DB`      database name
        /// - `ARGUS_PG_IAM_USER`    IAM-enabled DB role (`GRANT rds_iam TO ...`)
        /// - `ARGUS_PG_IAM_REGION`  AWS region of the instance
        /// - `ARGUS_PG_IAM_PROFILE` AWS profile (e.g. an SSO profile)
        ///
        /// Connects with `verify-full` + IAM and asserts `SELECT current_user`.
        #[tokio::test]
        #[ignore = "needs a real RDS instance with IAM auth enabled"]
        async fn live_iam_connect_verify_full() {
            use crate::modules::postgres::params::PgAuth;
            use crate::platform::aws::credentials::AwsAuthMethod;

            let var = |k: &str| std::env::var(k).unwrap_or_else(|_| panic!("{k} not set"));
            let user = var("ARGUS_PG_IAM_USER");
            let params = PostgresParams {
                host: var("ARGUS_PG_IAM_HOST"),
                port: var("ARGUS_PG_IAM_PORT").parse().expect("port"),
                database: var("ARGUS_PG_IAM_DB"),
                username: user.clone(),
                sslmode: SslMode::VerifyFull,
                application_name: None,
                read_only: true,
                auth: PgAuth::AwsIam {
                    aws_auth: AwsAuthMethod::Profile,
                    profile: Some(var("ARGUS_PG_IAM_PROFILE")),
                    region: var("ARGUS_PG_IAM_REGION"),
                    signing_host: None,
                    signing_port: None,
                },
                ssl_root_cert: None,
                tunnel: None,
            };
            let reg = PgPoolRegistry::new();
            let id = Uuid::new_v4();
            reg.connect(params, None, id).await.unwrap();
            let rows = reg
                .execute_query(&id, "SELECT current_user::text", &[])
                .await
                .unwrap();
            assert_eq!(rows[0].get::<_, String>(0), user);
        }

        /// Live SSM tunnel test (ignored by default; also needs
        /// `--features live-pg-tests` and `session-manager-plugin`). Required
        /// env vars:
        ///
        /// - `ARGUS_PG_SSM_HOST`    database endpoint as seen from the target
        /// - `ARGUS_PG_SSM_PORT`    port (e.g. 5432)
        /// - `ARGUS_PG_SSM_DB`      database name
        /// - `ARGUS_PG_SSM_USER`    IAM-enabled DB role (`GRANT rds_iam TO ...`)
        /// - `ARGUS_PG_SSM_REGION`  AWS region
        /// - `ARGUS_PG_SSM_PROFILE` AWS profile (e.g. an SSO profile)
        /// - `ARGUS_PG_SSM_TARGET`  `i-…` or `ssm:<parameter name>`
        ///
        /// Connects through the tunnel with IAM + `verify-full` against the
        /// real endpoint, asserts `SELECT current_user`, cancels nothing and
        /// writes nothing, then checks the plugin is gone after disconnect.
        #[tokio::test]
        #[ignore = "needs a private RDS instance behind an SSM target"]
        async fn live_ssm_tunnel_iam_verify_full() {
            use crate::modules::postgres::params::{PgAuth, PgTunnel};
            use crate::platform::aws::credentials::AwsAuthMethod;

            let var = |k: &str| std::env::var(k).unwrap_or_else(|_| panic!("{k} not set"));
            let user = var("ARGUS_PG_SSM_USER");
            let params = PostgresParams {
                host: var("ARGUS_PG_SSM_HOST"),
                port: var("ARGUS_PG_SSM_PORT").parse().expect("port"),
                database: var("ARGUS_PG_SSM_DB"),
                username: user.clone(),
                sslmode: SslMode::VerifyFull,
                application_name: Some("argus-live-test".into()),
                read_only: true,
                auth: PgAuth::AwsIam {
                    aws_auth: AwsAuthMethod::Profile,
                    profile: Some(var("ARGUS_PG_SSM_PROFILE")),
                    region: var("ARGUS_PG_SSM_REGION"),
                    signing_host: None,
                    signing_port: None,
                },
                ssl_root_cert: None,
                tunnel: Some(PgTunnel::AwsSsm {
                    target: var("ARGUS_PG_SSM_TARGET"),
                    remote_host: None,
                    remote_port: None,
                    profile: None,
                    region: None,
                }),
            };
            let reg = PgPoolRegistry::new();
            let id = Uuid::new_v4();
            reg.connect(params, None, id).await.unwrap();
            let tunnel = reg
                .pools
                .read()
                .await
                .get(&id)
                .unwrap()
                .tunnel
                .clone()
                .unwrap();
            assert!(tunnel.is_open().await);
            let rows = reg
                .execute_query(&id, "SELECT current_user::text", &[])
                .await
                .unwrap();
            assert_eq!(rows[0].get::<_, String>(0), user);
            assert!(reg.disconnect(&id).await);
            assert!(!tunnel.is_open().await);
        }
    }
}
