use std::collections::BTreeMap;
use std::time::{SystemTime, UNIX_EPOCH};

use sqlx::{PgPool, Row};
use uuid::Uuid;

use crate::schema::REGISTRY_TABLE_DDL;

/// Errors produced by the direct-PostgreSQL registry client.
#[derive(Debug, thiserror::Error)]
pub enum RegistryError {
    /// The database rejected or could not serve the operation.
    #[error("registry database error: {0}")]
    Database(#[from] sqlx::Error),
    /// A registration input is invalid.
    #[error("invalid registry input: {0}")]
    InvalidInput(String),
    /// Metadata could not be serialized.
    #[error("registry metadata serialization failed: {0}")]
    Json(#[from] serde_json::Error),
}

/// `namespace + environment` partition of one registry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegistryIdentity {
    /// Tenant or platform partition (`DISCOVERY_SPEC.md` section 4).
    pub namespace: String,
    /// Lifecycle environment such as `production`.
    pub environment: String,
}

impl RegistryIdentity {
    /// Builds a validated identity.
    pub fn new(namespace: impl Into<String>, environment: impl Into<String>) -> Self {
        Self {
            namespace: namespace.into(),
            environment: environment.into(),
        }
    }
}

/// Reported serving state of a registered instance.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegistryStatus {
    /// Fully serving traffic.
    Serving,
    /// Serving but intentionally degraded (for example during warm-up).
    Degraded,
    /// Registered but not accepting traffic.
    NotServing,
}

impl RegistryStatus {
    /// Stable wire value stored in `discovery_service_instance.status`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Serving => "serving",
            Self::Degraded => "degraded",
            Self::NotServing => "not_serving",
        }
    }

    /// Parses a stored status; unknown values are treated as not serving so a
    /// schema drift fails closed instead of routing to an unknown state.
    pub fn from_wire(value: &str) -> Self {
        match value {
            "serving" => Self::Serving,
            "degraded" => Self::Degraded,
            _ => Self::NotServing,
        }
    }

    /// Whether discovery may return this instance.
    pub fn is_discoverable(self) -> bool {
        matches!(self, Self::Serving | Self::Degraded)
    }
}

/// One HTTP instance registration request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpInstanceRegistration {
    /// Canonical service name (for example `cloudrouter`).
    pub service_name: String,
    /// Stable per-instance identity for one process and port.
    pub instance_id: String,
    /// Absolute `http(s)` base URL of the instance, no trailing slash.
    pub endpoint: String,
    /// Service binary or contract version.
    pub version: String,
    /// Deployment region.
    pub region: String,
    /// Deployment zone.
    pub zone: String,
    /// Relative traffic weight inside the same priority group.
    pub weight: u32,
    /// Lower values are preferred.
    pub priority: u32,
    /// Reported serving state.
    pub status: RegistryStatus,
    /// Structured metadata (`deployment_profile`, `runtime_target`, ...).
    pub metadata: BTreeMap<String, String>,
    /// Lease duration; the heartbeat loop renews well before it elapses.
    pub lease_ttl_seconds: u64,
    /// Transport protocol: `http` (default), `https`, `tcp` or `grpc`.
    pub protocol: String,
    /// Request serialization: `json` (default), `protobuf` or `msgpack`.
    pub serialization: String,
    /// Connection mode: `http1-keepalive` (default), `http2`, `tcp-keepalive` or `grpc`.
    pub connection_mode: String,
}

impl HttpInstanceRegistration {
    /// Builds a serving registration with the standard lease.
    pub fn serving(
        service_name: impl Into<String>,
        instance_id: impl Into<String>,
        endpoint: impl Into<String>,
        version: impl Into<String>,
        lease_ttl_seconds: u64,
    ) -> Self {
        Self {
            service_name: service_name.into(),
            instance_id: instance_id.into(),
            endpoint: endpoint.into(),
            version: version.into(),
            region: String::new(),
            zone: String::new(),
            weight: 100,
            priority: 100,
            status: RegistryStatus::Serving,
            metadata: BTreeMap::new(),
            lease_ttl_seconds,
            protocol: "http".to_owned(),
            serialization: "json".to_owned(),
            connection_mode: "http1-keepalive".to_owned(),
        }
    }

    fn validate(&self) -> Result<(), RegistryError> {
        for (field, value) in [
            ("service_name", self.service_name.as_str()),
            ("instance_id", self.instance_id.as_str()),
            ("version", self.version.as_str()),
        ] {
            if value.trim().is_empty() {
                return Err(RegistryError::InvalidInput(format!(
                    "{field} must not be empty"
                )));
            }
            if value.chars().any(char::is_control) {
                return Err(RegistryError::InvalidInput(format!(
                    "{field} must not contain control characters"
                )));
            }
        }
        if !PROTOCOLS.contains(&self.protocol.as_str()) {
            return Err(RegistryError::InvalidInput(format!(
                "protocol must be one of http, https, tcp, grpc; got `{}`",
                self.protocol
            )));
        }
        if !SERIALIZATIONS.contains(&self.serialization.as_str()) {
            return Err(RegistryError::InvalidInput(format!(
                "serialization must be one of json, protobuf, msgpack; got `{}`",
                self.serialization
            )));
        }
        if !CONNECTION_MODES.contains(&self.connection_mode.as_str()) {
            return Err(RegistryError::InvalidInput(format!(
                "connection_mode must be one of http1-keepalive, http2, tcp-keepalive, grpc; got `{}`",
                self.connection_mode
            )));
        }
        let endpoint_ok = match self.protocol.as_str() {
            "http" | "https" => is_absolute_http_origin(&self.endpoint),
            "tcp" => is_host_port_endpoint(&self.endpoint, "tcp"),
            _ => is_host_port_endpoint(&self.endpoint, "grpc") || is_host_port_endpoint(&self.endpoint, "grpcs"),
        };
        if !endpoint_ok {
            return Err(RegistryError::InvalidInput(format!(
                "endpoint `{}` is not valid for protocol `{}`",
                self.endpoint, self.protocol
            )));
        }
        if self.lease_ttl_seconds == 0 {
            return Err(RegistryError::InvalidInput(
                "lease_ttl_seconds must be greater than zero".to_owned(),
            ));
        }
        Ok(())
    }
}

/// A registration that owns a lease.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegisteredHttpInstance {
    /// Lease id to renew with [`HttpRegistry::heartbeat`].
    pub lease_id: String,
    /// Instance identity the lease belongs to.
    pub instance_id: String,
    /// Registered endpoint.
    pub endpoint: String,
    /// Absolute lease expiry in epoch milliseconds.
    pub expires_at_ms: u64,
}

/// One discoverable HTTP target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpTarget {
    /// Instance identity.
    pub instance_id: String,
    /// Absolute `http(s)` base URL.
    pub endpoint: String,
    /// Lower values are preferred.
    pub priority: u32,
    /// Relative weight inside the priority group.
    pub weight: u32,
    /// Reported serving state.
    pub status: RegistryStatus,
}

/// Shorthand alias used by callers that read as `register(...)`.
pub type RegisterHttpInstance = HttpInstanceRegistration;

/// Direct-PostgreSQL HTTP service registry.
///
/// Every method is a small, explicit SQL operation against
/// `discovery_service_instance`; there is no in-process state here. Caching and
/// failure demotion live in [`crate::HttpRegistryResolver`].
#[derive(Debug, Clone)]
pub struct HttpRegistry {
    pool: PgPool,
    identity: RegistryIdentity,
}

impl HttpRegistry {
    /// Wraps a PostgreSQL pool for one namespace/environment partition.
    pub fn new(pool: PgPool, identity: RegistryIdentity) -> Self {
        Self { pool, identity }
    }

    /// Connects to the registry database.
    ///
    /// A backend whose main pool uses a different SQLx major version, or whose
    /// registry lives in a separate database, uses this constructor instead of
    /// sharing its application pool. The pool is intentionally small: the client
    /// is registration/heartbeat plus a periodic snapshot refresh, not a
    /// per-request data path.
    pub async fn connect(
        database_url: &str,
        identity: RegistryIdentity,
        max_connections: u32,
    ) -> Result<Self, RegistryError> {
        if database_url.trim().is_empty() {
            return Err(RegistryError::InvalidInput(
                "registry database URL must not be empty".to_owned(),
            ));
        }
        let pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(max_connections.max(1))
            .connect(database_url)
            .await?;
        Ok(Self { pool, identity })
    }

    /// The partition this client reads and writes.
    pub fn identity(&self) -> &RegistryIdentity {
        &self.identity
    }

    /// Closes the underlying pool. Test/diagnostic helper; production clients
    /// live for the process lifetime.
    pub async fn close(&self) {
        self.pool.close().await;
    }

    /// Creates the canonical registry table and indexes when a backend hosts
    /// the registry in its own schema. Idempotent.
    pub async fn ensure_schema(&self) -> Result<(), RegistryError> {
        sqlx::raw_sql(REGISTRY_TABLE_DDL)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Idempotent registration.
    ///
    /// The unique identity `(namespace, environment, service_name,
    /// instance_id)` makes repeated startup a no-op row-wise. A still-live
    /// instance keeps its existing lease id, so a heartbeat loop that races a
    /// re-register does not invalidate the lease it holds.
    pub async fn register(
        &self,
        registration: &HttpInstanceRegistration,
    ) -> Result<RegisteredHttpInstance, RegistryError> {
        registration.validate()?;
        let now_ms = now_ms();
        let ttl_ms = i64::try_from(registration.lease_ttl_seconds)
            .ok()
            .and_then(|seconds| seconds.checked_mul(1000))
            .ok_or_else(|| {
                RegistryError::InvalidInput("lease_ttl_seconds is too large".to_owned())
            })?;
        let expires_at_ms = now_ms.saturating_add(ttl_ms);
        let mut metadata = registration.metadata.clone();
        metadata
            .entry("serialization".to_owned())
            .or_insert_with(|| registration.serialization.clone());
        metadata
            .entry("connection_mode".to_owned())
            .or_insert_with(|| registration.connection_mode.clone());
        let metadata_json = serde_json::to_string(&metadata)?;
        let row = sqlx::query(REGISTER_HTTP_INSTANCE)
            .bind(Uuid::new_v4().to_string())
            .bind(&self.identity.namespace)
            .bind(&self.identity.environment)
            .bind(&registration.service_name)
            .bind(&registration.instance_id)
            .bind(&registration.endpoint)
            .bind(registration.version.as_str())
            .bind(registration.region.as_str())
            .bind(registration.zone.as_str())
            .bind(i64::from(registration.weight))
            .bind(i64::from(registration.priority))
            .bind(registration.status.as_str())
            .bind(metadata_json)
            .bind(new_lease_id())
            .bind(expires_at_ms)
            .bind(now_ms)
            .bind(now_ms)
            .bind(registration.protocol.as_str())
            .fetch_one(&self.pool)
            .await?;
        registered_from_row(&row)
    }

    /// Renews a lease.
    ///
    /// Returns `None` when the lease no longer exists or already expired; the
    /// caller must then re-register (the instance row may have been reaped).
    pub async fn heartbeat(
        &self,
        lease_id: &str,
        lease_ttl_seconds: u64,
    ) -> Result<Option<RegisteredHttpInstance>, RegistryError> {
        if lease_id.trim().is_empty() {
            return Err(RegistryError::InvalidInput(
                "lease_id must not be empty".to_owned(),
            ));
        }
        let now_ms = now_ms();
        let ttl_ms = i64::try_from(lease_ttl_seconds)
            .ok()
            .and_then(|seconds| seconds.checked_mul(1000))
            .ok_or_else(|| {
                RegistryError::InvalidInput("lease_ttl_seconds is too large".to_owned())
            })?;
        let expires_at_ms = now_ms.saturating_add(ttl_ms);
        let row = sqlx::query(HEARTBEAT_HTTP_INSTANCE)
            .bind(lease_id)
            .bind(expires_at_ms)
            .bind(now_ms)
            .bind(now_ms)
            .fetch_optional(&self.pool)
            .await?;
        row.as_ref().map(registered_from_row).transpose()
    }

    /// Soft-deletes a bounded batch of expired rows.
    ///
    /// The discovery control plane remains the authoritative reaper
    /// (`DISCOVERY_SPEC.md` §4); this producer-side sweep keeps an embedded
    /// deployment from accumulating dead rows when no control plane runs.
    pub async fn reap_expired(&self, limit: u32) -> Result<u64, RegistryError> {
        let result = sqlx::query(REAP_EXPIRED_HTTP_INSTANCES)
            .bind(now_ms())
            .bind(i64::from(limit.max(1)))
            .execute(&self.pool)
            .await?;
        Ok(result.rows_affected())
    }

    /// Idempotent soft deregistration; returns whether a live row was changed.
    pub async fn deregister(
        &self,
        service_name: &str,
        instance_id: &str,
    ) -> Result<bool, RegistryError> {
        if service_name.trim().is_empty() || instance_id.trim().is_empty() {
            return Err(RegistryError::InvalidInput(
                "service_name and instance_id must not be empty".to_owned(),
            ));
        }
        let result = sqlx::query(DEREGISTER_HTTP_INSTANCE)
            .bind(&self.identity.namespace)
            .bind(&self.identity.environment)
            .bind(service_name)
            .bind(instance_id)
            .bind(now_ms())
            .execute(&self.pool)
            .await?;
        Ok(result.rows_affected() > 0)
    }

    /// Reports the serving status of one instance (availability transition).
    pub async fn report_status(
        &self,
        service_name: &str,
        instance_id: &str,
        status: RegistryStatus,
    ) -> Result<bool, RegistryError> {
        let result = sqlx::query(REPORT_HTTP_STATUS)
            .bind(&self.identity.namespace)
            .bind(&self.identity.environment)
            .bind(service_name)
            .bind(instance_id)
            .bind(status.as_str())
            .bind(now_ms())
            .execute(&self.pool)
            .await?;
        Ok(result.rows_affected() > 0)
    }

    /// Returns every live, discoverable HTTP target for `service_name`,
    /// ordered by QoS preference (priority ascending, weight descending).
    pub async fn discover(&self, service_name: &str) -> Result<Vec<HttpTarget>, RegistryError> {
        if service_name.trim().is_empty() {
            return Err(RegistryError::InvalidInput(
                "service_name must not be empty".to_owned(),
            ));
        }
        let rows = sqlx::query(DISCOVER_HTTP_INSTANCES)
            .bind(&self.identity.namespace)
            .bind(&self.identity.environment)
            .bind(service_name)
            .bind(now_ms())
            .fetch_all(&self.pool)
            .await?;
        rows.iter().map(target_from_row).collect()
    }

    /// Transport-agnostic discovery for any registered protocol.
    ///
    /// `HttpRegistry::discover` only returns `http` rows; this returns live
    /// `serving`/`degraded` targets of the requested protocol (`http`,
    /// `https`, `tcp`, `grpc`) together with the serialization codec and
    /// connection mode recorded at registration — the data a caller needs to
    /// pick the protocol adapter for the invocation.
    pub async fn discover_protocol(
        &self,
        service_name: &str,
        protocol: &str,
    ) -> Result<Vec<RegistryEndpoint>, RegistryError> {
        if service_name.trim().is_empty() {
            return Err(RegistryError::InvalidInput(
                "service_name must not be empty".to_owned(),
            ));
        }
        if !PROTOCOLS.contains(&protocol) {
            return Err(RegistryError::InvalidInput(format!(
                "protocol must be one of http, https, tcp, grpc; got `{protocol}`"
            )));
        }
        let rows = sqlx::query(DISCOVER_PROTOCOL_INSTANCES)
            .bind(&self.identity.namespace)
            .bind(&self.identity.environment)
            .bind(service_name)
            .bind(protocol)
            .bind(now_ms())
            .fetch_all(&self.pool)
            .await?;
        rows.iter().map(endpoint_from_row).collect()
    }

    /// Lists every service name with at least one live HTTP instance.
    pub async fn discover_services(&self) -> Result<Vec<String>, RegistryError> {
        let rows = sqlx::query(DISCOVER_HTTP_SERVICES)
            .bind(&self.identity.namespace)
            .bind(&self.identity.environment)
            .bind(now_ms())
            .fetch_all(&self.pool)
            .await?;
        rows.iter()
            .map(|row| row.try_get::<String, _>("service_name").map_err(Into::into))
            .collect()
    }

    /// Lists registry rows for the admin console.
    ///
    /// Unlike [`Self::discover`], this is the **control-plane** view: it keeps
    /// every non-deleted instance of the partition — including instances whose
    /// lease has expired and whose status is not serving — so an operator can
    /// see what is registered, what is live, and what is about to be reaped.
    /// A `service_name` narrows the listing to one service.
    ///
    /// Expired rows are not deleted here; the background reaper owns cleanup.
    /// `live` is computed against the caller's clock so a page load is one
    /// consistent snapshot.
    pub async fn list_instances(
        &self,
        service_name: Option<&str>,
    ) -> Result<Vec<HttpRegistryInstance>, RegistryError> {
        let now = now_ms();
        let service = service_name.map(str::trim).filter(|value| !value.is_empty());
        let rows = match service {
            Some(service) => {
                sqlx::query(LIST_HTTP_INSTANCES_FOR_SERVICE)
                    .bind(&self.identity.namespace)
                    .bind(&self.identity.environment)
                    .bind(service)
                    .bind(now)
                    .fetch_all(&self.pool)
                    .await?
            }
            None => {
                sqlx::query(LIST_HTTP_INSTANCES)
                    .bind(&self.identity.namespace)
                    .bind(&self.identity.environment)
                    .bind(now)
                    .fetch_all(&self.pool)
                    .await?
            }
        };
        rows.iter().map(instance_from_row).collect()
    }

    /// SQL-level paginated and filtered control-plane listing.
    ///
    /// Same partition/row visibility as [`Self::list_instances`], but the
    /// service filter, free-text search and `LIMIT`/`OFFSET` run in the
    /// database so a deployment with thousands of instances never loads the
    /// whole partition into memory for one admin page. Returns the page rows
    /// and the total number of matching rows.
    ///
    /// `search` matches service name, instance id, endpoint, region and zone
    /// (case-insensitive substring).
    pub async fn list_instances_page(
        &self,
        service_name: Option<&str>,
        search: Option<&str>,
        limit: i64,
        offset: i64,
    ) -> Result<(Vec<HttpRegistryInstance>, i64), RegistryError> {
        let now = now_ms();
        let service = service_name.map(str::trim).filter(|value| !value.is_empty());
        let needle = search
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(|value| format!("%{}%", value.replace('%', "\\%").replace('_', "\\_")));
        let total: i64 = sqlx::query_scalar(LIST_HTTP_INSTANCES_COUNT)
            .bind(&self.identity.namespace)
            .bind(&self.identity.environment)
            .bind(service)
            .bind(needle.as_deref())
            .fetch_one(&self.pool)
            .await?;
        let rows = sqlx::query(LIST_HTTP_INSTANCES_PAGE)
            .bind(&self.identity.namespace)
            .bind(&self.identity.environment)
            .bind(service)
            .bind(needle.as_deref())
            .bind(limit.max(0))
            .bind(offset.max(0))
            .bind(now)
            .fetch_all(&self.pool)
            .await?;
        let items = rows.iter().map(instance_from_row).collect::<Result<Vec<_>, _>>()?;
        Ok((items, total))
    }
}

/// One registry row in the admin / control-plane listing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpRegistryInstance {
    /// Registry row identity (`uuid`), stable across re-registrations.
    pub uuid: String,
    /// Registered service name.
    pub service_name: String,
    /// Per-process instance identity.
    pub instance_id: String,
    /// Absolute `http(s)` base URL.
    pub endpoint: String,
    /// Service binary or contract version.
    pub version: String,
    /// Deployment region.
    pub region: String,
    /// Deployment zone.
    pub zone: String,
    /// Relative traffic weight inside the same priority group.
    pub weight: u32,
    /// Lower values are preferred.
    pub priority: u32,
    /// Reported serving state.
    pub status: RegistryStatus,
    /// Structured metadata (`deployment_profile`, `runtime_target`, ...).
    pub metadata_json: String,
    /// Lease id used for renewal (HttpRegistry::heartbeat).
    pub lease_id: String,
    /// Lease expiry in epoch milliseconds.
    pub expires_at_ms: u64,
    /// Whether the lease is still live at the time of the read.
    pub live: bool,
    /// Row revision (optimistic concurrency).
    pub revision: i64,
    /// Creation time as an RFC 3339-ish database text value.
    pub created_at: String,
    /// Last update time as an RFC 3339-ish database text value.
    pub updated_at: String,
}

fn instance_from_row(row: &sqlx::postgres::PgRow) -> Result<HttpRegistryInstance, RegistryError> {
    let status: String = row.try_get("status")?;
    let expires_raw: i64 = row.try_get("expires_at_ms")?;
    let live: bool = row.try_get("live")?;
    Ok(HttpRegistryInstance {
        uuid: row.try_get("uuid")?,
        service_name: row.try_get("service_name")?,
        instance_id: row.try_get("instance_id")?,
        endpoint: row.try_get("endpoint")?,
        version: row.try_get("service_version")?,
        region: row.try_get("region")?,
        zone: row.try_get("zone")?,
        weight: u32::try_from(row.try_get::<i32, _>("weight")?).unwrap_or(100),
        priority: u32::try_from(row.try_get::<i32, _>("priority")?).unwrap_or(100),
        status: RegistryStatus::from_wire(&status),
        metadata_json: row.try_get("metadata_json")?,
        lease_id: row.try_get("lease_id")?,
        expires_at_ms: u64::try_from(expires_raw).unwrap_or(0),
        live,
        revision: row.try_get("revision")?,
        created_at: row.try_get("created_at")?,
        updated_at: row.try_get("updated_at")?,
    })
}

/// One live target of a concrete transport protocol.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegistryEndpoint {
    /// Instance identity.
    pub instance_id: String,
    /// Protocol-specific address (http base URL, `tcp://host:port`, ...).
    pub endpoint: String,
    /// Transport protocol.
    pub protocol: String,
    /// Serialization codec (`json`, `protobuf`, `msgpack`).
    pub serialization: String,
    /// Connection mode (`http1-keepalive`, `http2`, `tcp-keepalive`, `grpc`).
    pub connection_mode: String,
    /// Lower values are preferred.
    pub priority: u32,
    /// Relative weight inside the priority group.
    pub weight: u32,
    /// Reported serving state.
    pub status: RegistryStatus,
}

fn endpoint_from_row(row: &sqlx::postgres::PgRow) -> Result<RegistryEndpoint, RegistryError> {
    let status: String = row.try_get("status")?;
    let protocol: String = row.try_get("protocol")?;
    let metadata_raw: String = row.try_get("metadata_json")?;
    let metadata: serde_json::Value = serde_json::from_str(&metadata_raw).unwrap_or(serde_json::Value::Null);
    let preference = |key: &str, fallback: &str| {
        metadata
            .get(key)
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned)
            .unwrap_or_else(|| fallback.to_owned())
    };
    let default_connection = if protocol == "tcp" { "tcp-keepalive" } else { "http1-keepalive" };
    Ok(RegistryEndpoint {
        instance_id: row.try_get("instance_id")?,
        endpoint: row.try_get("endpoint")?,
        serialization: preference("serialization", "json"),
        connection_mode: preference("connection_mode", default_connection),
        protocol,
        priority: u32::try_from(row.try_get::<i32, _>("priority")?).unwrap_or(100),
        weight: u32::try_from(row.try_get::<i32, _>("weight")?).unwrap_or(100),
        status: RegistryStatus::from_wire(&status),
    })
}

fn registered_from_row(
    row: &sqlx::postgres::PgRow,
) -> Result<RegisteredHttpInstance, RegistryError> {
    Ok(RegisteredHttpInstance {
        lease_id: row.try_get("lease_id")?,
        instance_id: row.try_get("instance_id")?,
        endpoint: row.try_get("endpoint")?,
        expires_at_ms: u64::try_from(row.try_get::<i64, _>("expires_at_ms")?).unwrap_or(0),
    })
}

fn target_from_row(row: &sqlx::postgres::PgRow) -> Result<HttpTarget, RegistryError> {
    let status: String = row.try_get("status")?;
    Ok(HttpTarget {
        instance_id: row.try_get("instance_id")?,
        endpoint: row.try_get("endpoint")?,
        priority: u32::try_from(row.try_get::<i32, _>("priority")?).unwrap_or(100),
        weight: u32::try_from(row.try_get::<i32, _>("weight")?).unwrap_or(100),
        status: RegistryStatus::from_wire(&status),
    })
}

/// Epoch milliseconds, saturating at zero before the Unix epoch.
pub(crate) fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| i64::try_from(duration.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

fn new_lease_id() -> String {
    format!("lease-{}", Uuid::new_v4())
}

/// Supported transport protocols in the registry instance model.
pub const PROTOCOLS: [&str; 4] = ["http", "https", "tcp", "grpc"];
/// Supported request serialization codecs.
pub const SERIALIZATIONS: [&str; 3] = ["json", "protobuf", "msgpack"];
/// Supported connection / long-connection modes.
pub const CONNECTION_MODES: [&str; 4] = ["http1-keepalive", "http2", "tcp-keepalive", "grpc"];

/// `scheme://host:port` with a non-empty host and a numeric port.
fn is_host_port_endpoint(value: &str, scheme: &str) -> bool {
    let Some(rest) = value.trim().strip_prefix(scheme).and_then(|rest| rest.strip_prefix("://")) else {
        return false;
    };
    if rest.is_empty() || rest.contains('/') || rest.chars().any(char::is_whitespace) {
        return false;
    }
    let Some((host, port)) = rest.rsplit_once(':') else {
        return false;
    };
    !host.is_empty() && !port.is_empty() && port.chars().all(|ch| ch.is_ascii_digit())
}

fn is_absolute_http_origin(value: &str) -> bool {
    let trimmed = value.trim();
    let Some(rest) = trimmed
        .strip_prefix("http://")
        .or_else(|| trimmed.strip_prefix("https://"))
    else {
        return false;
    };
    !rest.is_empty()
        && !rest.starts_with('/')
        && !rest.chars().any(char::is_whitespace)
        && !trimmed.ends_with('/')
}

const REGISTER_HTTP_INSTANCE: &str = r#"
INSERT INTO discovery_service_instance (
    uuid,
    namespace,
    environment,
    service_name,
    instance_id,
    endpoint,
    protocol,
    service_version,
    region,
    zone,
    weight,
    priority,
    status,
    metadata_json,
    lease_id,
    expires_at_ms,
    revision
) VALUES (
    $1, $2, $3, $4, $5, $6, $18, $7, $8, $9, $10, $11, $12, $13::jsonb, $14, $15, $16
)
ON CONFLICT ON CONSTRAINT uk_discovery_service_instance_identity
DO UPDATE SET
    endpoint = EXCLUDED.endpoint,
    protocol = EXCLUDED.protocol,
    service_version = EXCLUDED.service_version,
    region = EXCLUDED.region,
    zone = EXCLUDED.zone,
    weight = EXCLUDED.weight,
    priority = EXCLUDED.priority,
    status = EXCLUDED.status,
    metadata_json = EXCLUDED.metadata_json,
    lease_id = CASE
        WHEN discovery_service_instance.deleted_at IS NULL
         AND discovery_service_instance.expires_at_ms > $17
        THEN discovery_service_instance.lease_id
        ELSE EXCLUDED.lease_id
    END,
    expires_at_ms = EXCLUDED.expires_at_ms,
    revision = GREATEST(discovery_service_instance.revision + 1, EXCLUDED.revision),
    updated_at = now(),
    version = discovery_service_instance.version + 1,
    deleted_at = NULL
RETURNING lease_id, instance_id, endpoint, expires_at_ms
"#;

const HEARTBEAT_HTTP_INSTANCE: &str = r#"
UPDATE discovery_service_instance
SET expires_at_ms = $2,
    revision = GREATEST(revision + 1, $3),
    updated_at = now(),
    version = version + 1
WHERE lease_id = $1
  AND deleted_at IS NULL
  AND expires_at_ms > $4
RETURNING lease_id, instance_id, endpoint, expires_at_ms
"#;

const DEREGISTER_HTTP_INSTANCE: &str = r#"
UPDATE discovery_service_instance
SET deleted_at = now(),
    revision = GREATEST(revision + 1, $5),
    updated_at = now(),
    version = version + 1
WHERE namespace = $1
  AND environment = $2
  AND service_name = $3
  AND instance_id = $4
  AND deleted_at IS NULL
"#;

const REPORT_HTTP_STATUS: &str = r#"
UPDATE discovery_service_instance
SET status = $5,
    revision = GREATEST(revision + 1, $6),
    updated_at = now(),
    version = version + 1
WHERE namespace = $1
  AND environment = $2
  AND service_name = $3
  AND instance_id = $4
  AND deleted_at IS NULL
"#;

const DISCOVER_HTTP_INSTANCES: &str = r#"
SELECT instance_id, endpoint, priority, weight, status
FROM discovery_service_instance
WHERE namespace = $1
  AND environment = $2
  AND service_name = $3
  AND protocol = 'http'
  AND deleted_at IS NULL
  AND expires_at_ms > $4
  AND status IN ('serving', 'degraded')
ORDER BY priority ASC, weight DESC, instance_id ASC
"#;

const DISCOVER_PROTOCOL_INSTANCES: &str = r#"
SELECT instance_id, endpoint, protocol, metadata_json::text AS metadata_json,
       priority, weight, status
FROM discovery_service_instance
WHERE namespace = $1
  AND environment = $2
  AND service_name = $3
  AND protocol = $4
  AND deleted_at IS NULL
  AND expires_at_ms > $5
  AND status IN ('serving', 'degraded')
ORDER BY priority ASC, weight DESC, instance_id ASC
"#;

const DISCOVER_HTTP_SERVICES: &str = r#"
SELECT DISTINCT service_name
FROM discovery_service_instance
WHERE namespace = $1
  AND environment = $2
  AND protocol = 'http'
  AND deleted_at IS NULL
  AND expires_at_ms > $3
  AND status IN ('serving', 'degraded')
ORDER BY service_name ASC
"#;

const LIST_HTTP_INSTANCES: &str = r#"
SELECT uuid, service_name, instance_id, endpoint, service_version, region, zone,
       weight, priority, status, metadata_json::text AS metadata_json, lease_id, expires_at_ms,
       (expires_at_ms > $3) AS live, revision,
       created_at::text AS created_at, updated_at::text AS updated_at
FROM discovery_service_instance
WHERE namespace = $1
  AND environment = $2
  AND protocol = 'http'
  AND deleted_at IS NULL
ORDER BY service_name ASC, priority ASC, weight DESC, instance_id ASC
"#;

const LIST_HTTP_INSTANCES_FOR_SERVICE: &str = r#"
SELECT uuid, service_name, instance_id, endpoint, service_version, region, zone,
       weight, priority, status, metadata_json::text AS metadata_json, lease_id, expires_at_ms,
       (expires_at_ms > $4) AS live, revision,
       created_at::text AS created_at, updated_at::text AS updated_at
FROM discovery_service_instance
WHERE namespace = $1
  AND environment = $2
  AND service_name = $3
  AND protocol = 'http'
  AND deleted_at IS NULL
ORDER BY priority ASC, weight DESC, instance_id ASC
"#;

// Shared predicate of the SQL-level admin listing: partition + http protocol
// + not deleted + optional service + optional case-insensitive search.
const LIST_HTTP_INSTANCES_PAGE: &str = r#"
SELECT uuid, service_name, instance_id, endpoint, service_version, region, zone,
       weight, priority, status, metadata_json::text AS metadata_json, lease_id, expires_at_ms,
       (expires_at_ms > $7) AS live, revision,
       created_at::text AS created_at, updated_at::text AS updated_at
FROM discovery_service_instance
WHERE namespace = $1
  AND environment = $2
  AND protocol = 'http'
  AND deleted_at IS NULL
  AND ($3::text IS NULL OR service_name = $3)
  AND ($4::text IS NULL
       OR service_name ILIKE $4 ESCAPE '\'
       OR instance_id ILIKE $4 ESCAPE '\'
       OR endpoint ILIKE $4 ESCAPE '\'
       OR region ILIKE $4 ESCAPE '\'
       OR zone ILIKE $4 ESCAPE '\')
ORDER BY service_name ASC, priority ASC, weight DESC, instance_id ASC
LIMIT $5 OFFSET $6
"#;

const LIST_HTTP_INSTANCES_COUNT: &str = r#"
SELECT COUNT(*) AS total
FROM discovery_service_instance
WHERE namespace = $1
  AND environment = $2
  AND protocol = 'http'
  AND deleted_at IS NULL
  AND ($3::text IS NULL OR service_name = $3)
  AND ($4::text IS NULL
       OR service_name ILIKE $4 ESCAPE '\'
       OR instance_id ILIKE $4 ESCAPE '\'
       OR endpoint ILIKE $4 ESCAPE '\'
       OR region ILIKE $4 ESCAPE '\'
       OR zone ILIKE $4 ESCAPE '\')
"#;

const REAP_EXPIRED_HTTP_INSTANCES: &str = r#"
UPDATE discovery_service_instance
SET deleted_at = now(),
    updated_at = now(),
    version = version + 1
WHERE id IN (
    SELECT id
    FROM discovery_service_instance
    WHERE deleted_at IS NULL
      AND expires_at_ms <= $1
    ORDER BY expires_at_ms ASC
    LIMIT $2
)
"#;

#[cfg(test)]
mod protocol_model_tests {
    use super::*;

    fn serving(endpoint: &str) -> HttpInstanceRegistration {
        HttpInstanceRegistration::serving(
            "cloudrouter",
            "instance-1",
            endpoint,
            "1.0.0",
            30,
        )
    }

    #[test]
    fn default_protocol_preferences_remain_http_json_keepalive() {
        let registration = serving("https://api-1.example.com");
        assert_eq!(registration.protocol, "http");
        assert_eq!(registration.serialization, "json");
        assert_eq!(registration.connection_mode, "http1-keepalive");
        assert!(registration.validate().is_ok());
    }

    #[test]
    fn tcp_and_grpc_endpoints_with_codecs_validate() {
        let mut tcp = serving("tcp://10.0.0.5:9000");
        tcp.protocol = "tcp".to_owned();
        tcp.serialization = "protobuf".to_owned();
        tcp.connection_mode = "tcp-keepalive".to_owned();
        assert!(tcp.validate().is_ok());

        let mut grpc = serving("grpc://10.0.0.6:9090");
        grpc.protocol = "grpc".to_owned();
        grpc.serialization = "protobuf".to_owned();
        grpc.connection_mode = "grpc".to_owned();
        assert!(grpc.validate().is_ok());

        let mut msgpack = serving("https://api-2.example.com");
        msgpack.serialization = "msgpack".to_owned();
        msgpack.connection_mode = "http2".to_owned();
        assert!(msgpack.validate().is_ok());
    }

    #[test]
    fn unsupported_protocol_codec_or_mismatched_endpoint_is_rejected() {
        let mut bad_protocol = serving("https://api-1.example.com");
        bad_protocol.protocol = "carrier-pigeon".to_owned();
        assert!(matches!(bad_protocol.validate(), Err(RegistryError::InvalidInput(_))));

        let mut bad_codec = serving("https://api-1.example.com");
        bad_codec.serialization = "yaml".to_owned();
        assert!(matches!(bad_codec.validate(), Err(RegistryError::InvalidInput(_))));

        let mut mismatched = serving("https://api-1.example.com");
        mismatched.protocol = "tcp".to_owned();
        assert!(matches!(mismatched.validate(), Err(RegistryError::InvalidInput(_))));

        let mut tcp_http_endpoint = serving("http://10.0.0.5:9000");
        tcp_http_endpoint.protocol = "tcp".to_owned();
        assert!(matches!(tcp_http_endpoint.validate(), Err(RegistryError::InvalidInput(_))));
    }
}