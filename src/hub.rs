mod dashboard;
mod hosts;
use hosts::{CpuGate, CpuObservation};
use crate::model::*;
use anyhow::{Context, Result, bail};
use axum::{
    Json, Router,
    body::{Body, Bytes},
    Extension,
    extract::{
        DefaultBodyLimit, Path, Query, State, WebSocketUpgrade,
        ws::{Message, WebSocket},
    },
    http::{HeaderMap, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post, put},
};
use futures_util::{SinkExt, StreamExt};
use rusqlite::{Connection, OptionalExtension, params};
#[cfg(dashboard_assets)]
use rust_embed::RustEmbed;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeSet, HashMap},
    io::BufReader,
    path::PathBuf,
    sync::{Arc, Mutex, MutexGuard},
    time::{Duration, Instant, SystemTime},
};
use tokio::{io::AsyncWriteExt, sync::{mpsc, OwnedSemaphorePermit, Semaphore}};
use tokio_util::io::ReaderStream;
use uuid::Uuid;

type Shared = Arc<Mutex<Store>>;
type ApiResult<T> = std::result::Result<T, ApiError>;

#[cfg(dashboard_assets)]
#[derive(RustEmbed)]
#[folder = "dashboard/dist/"]
struct DashboardAssets;

#[cfg(not(dashboard_assets))]
struct DashboardAssets;

#[derive(Debug)]
struct ApiError(StatusCode, String);
impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.0, Json(serde_json::json!({"error": self.1}))).into_response()
    }
}
impl From<anyhow::Error> for ApiError {
    fn from(error: anyhow::Error) -> Self {
        eprintln!("hub: {error:#}");
        Self(
            StatusCode::INTERNAL_SERVER_ERROR,
            "hub operation failed".into(),
        )
    }
}
fn invalid(error: impl ToString) -> ApiError {
    ApiError(StatusCode::UNPROCESSABLE_ENTITY, error.to_string())
}
fn missing(kind: &str) -> ApiError {
    ApiError(StatusCode::NOT_FOUND, format!("{kind} not found"))
}
fn lock(state: &Shared) -> ApiResult<MutexGuard<'_, Store>> {
    state.lock().map_err(|_| {
        ApiError(
            StatusCode::INTERNAL_SERVER_ERROR,
            "hub store unavailable".into(),
        )
    })
}

struct Session {
    id: Uuid,
    gpu: Option<(u64, f64)>,
    tx: mpsc::UnboundedSender<HubMessage>,
    /// The scoped token the worker authenticated with, so revoking it closes the session.
    token: Option<String>,
    reconciling: bool,
    missing: BTreeSet<(String, String)>,
}
/// Audit rows kept; older events are pruned so a busy pool cannot fill the disk.
const AUDIT_RETENTION: i64 = 10_000;
const SUBMISSION_RETENTION: u64 = 24 * 60 * 60;
/// Finished jobs, their logs and the files only they use are deleted after this long.
const JOB_RETENTION: Duration = Duration::from_secs(30 * 24 * 60 * 60);

struct SubmissionReceipt {
    actor: String,
    key: String,
    fingerprint: String,
    at: u64,
}
/// Worker-caused audit events (connect, rejected) allowed per token per hour.
const WORKER_AUDIT_PER_HOUR: u32 = 20;
struct Store {
    history_slots: Arc<Semaphore>,
    limits: TransferLimits,
    db: Connection,
    blobs: PathBuf,
    token: String,
    sessions: HashMap<String, Session>,
    /// Active scoped tokens by SHA-256 of their secret.
    tokens: HashMap<String, TokenInfo>,
    dashboard_access: HashMap<String, dashboard::Access>,
    /// When each token's `last_used_at` was last written, to bound writes from polling clients.
    token_used: HashMap<String, u64>,
    /// Hourly worker audit budget per actor: window start, events written, suppression noted.
    worker_audit: HashMap<String, (u64, u32, bool)>,
    /// Last audited connect signature per worker id, so steady reconnects are not re-logged.
    connect_seen: HashMap<String, String>,
    audit_inserts: u64,
    cpu_samples: HashMap<String, CpuObservation>,
    cpu_gates: HashMap<String, CpuGate>,
}
#[derive(Default, Serialize, Deserialize)]
struct WorkerSettings {
    paused: bool,
    max_jobs: Option<usize>,
    capacity: usize,
}
#[derive(Deserialize)]
struct QueuedJob {
    id: String,
    state: String,
    spec: JobSpec,
    wait_reason: Option<String>,
    wait_reason_code: Option<String>,
}
// 제출 뒤 변하지 않는 파일 목록은 수십 MB가 될 수 있다. `jobs.data`에 함께 두면 상태 하나를 바꿀 때마다
// 전부 다시 쓰고 뒤쪽 열을 읽을 때마다 전부 훑으므로 `job_inputs`에 한 번만 저장한다.
#[derive(Serialize, Deserialize)]
struct JobManifest {
    inputs: Vec<FileEntry>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    then: Vec<JobSpec>,
}
struct StoredJob {
    data: String,
    /// `None` when `data` is already complete: no inputs, or a job finished before the split.
    manifest: Option<String>,
}
impl StoredJob {
    fn decode(self) -> Result<Job> {
        let mut job: Job = serde_json::from_str(&self.data)?;
        if let Some(manifest) = self.manifest {
            let manifest: JobManifest = serde_json::from_str(&manifest)?;
            job.spec.inputs = manifest.inputs;
            job.spec.then = manifest.then;
        }
        Ok(job)
    }
}
/// Size of the rejoined job JSON: the manifest without its 13-byte `{"inputs":[]}` shell, which `data` already has.
const JOB_BYTES: &str = "octet_length(data)+COALESCE((SELECT octet_length(job_inputs.data)-13 FROM job_inputs WHERE job=jobs.id),0)";

fn identifier(value: &str) -> Result<()> {
    safe_relative(value)?;
    if value.is_empty()
        || value.len() > 128
        || !value.as_bytes()[0].is_ascii_alphanumeric()
        || !value
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"_.-".contains(&c))
    {
        bail!(
            "identifier must start with a letter or digit and contain only letters, digits, _, . or - (maximum 128 characters)"
        )
    }
    Ok(())
}
fn image_ref(image: &str) -> Result<()> {
    if image.is_empty()
        || image.len() > 2048
        || image.starts_with('-')
        || !image.bytes().all(|b| b.is_ascii_graphic())
    {
        bail!("invalid container image reference")
    }
    Ok(())
}
/// Worker resource samples older than this are deleted as new ones arrive.
const METRICS_RETENTION: u64 = 7 * 24 * 60 * 60;
fn active(state: &str) -> bool {
    matches!(state, "assigned" | "waiting" | "running" | "cancelling" | "unknown")
}
fn encode<T: Serialize>(value: &T) -> Result<String> {
    Ok(serde_json::to_string(value)?)
}
fn token_hash(secret: &str) -> String {
    hex::encode(Sha256::digest(secret.as_bytes()))
}
/// The token file the Hub was started with: full access, kept for existing single-token pools.
fn pool_principal() -> Principal {
    Principal {
        name: "pool".into(),
        role: Role::Admin,
        token_id: None,
        worker_id: None,
    }
}
fn audit_key(principal: &Principal) -> String {
    principal
        .token_id
        .clone()
        .unwrap_or_else(|| format!("name:{}", principal.name))
}

impl Store {
    fn open(data: PathBuf, token: String) -> Result<Self> {
        let limits = TransferLimits::from_env()?;
        crate::worker::private_dir(&data)?;
        crate::worker::private_dir(&data.join("blobs"))?;
        let mut db = Connection::open(data.join("hub.sqlite"))?;
        db.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL; PRAGMA busy_timeout=5000;
            CREATE TABLE IF NOT EXISTS jobs (id TEXT PRIMARY KEY, data TEXT NOT NULL, environment TEXT, cancel_requested INTEGER NOT NULL DEFAULT 0);
            CREATE TABLE IF NOT EXISTS job_inputs (job TEXT PRIMARY KEY, data TEXT NOT NULL);
            CREATE TABLE IF NOT EXISTS job_submissions (
                actor TEXT NOT NULL, request_key TEXT NOT NULL, fingerprint TEXT NOT NULL,
                job_id TEXT NOT NULL, expires_at INTEGER NOT NULL, PRIMARY KEY(actor,request_key));
            CREATE INDEX IF NOT EXISTS job_submissions_expiry ON job_submissions(expires_at);
            CREATE INDEX IF NOT EXISTS jobs_state_worker ON jobs(json_extract(data,'$.state'),json_extract(data,'$.worker_id'));
            CREATE TABLE IF NOT EXISTS workers (id TEXT PRIMARY KEY, data TEXT NOT NULL);
            CREATE TABLE IF NOT EXISTS hosts (id TEXT PRIMARY KEY, data TEXT NOT NULL);
            CREATE TABLE IF NOT EXISTS worker_settings (id TEXT PRIMARY KEY, data TEXT NOT NULL);
            CREATE TABLE IF NOT EXISTS environments (id TEXT PRIMARY KEY, data TEXT NOT NULL);
            CREATE TABLE IF NOT EXISTS environment_revisions (id TEXT NOT NULL, revision TEXT NOT NULL, data TEXT NOT NULL, PRIMARY KEY(id, revision));
            CREATE TABLE IF NOT EXISTS environment_status (worker TEXT NOT NULL, environment TEXT NOT NULL, revision TEXT NOT NULL, data TEXT NOT NULL, PRIMARY KEY(worker, environment, revision));
            CREATE TABLE IF NOT EXISTS logs (job TEXT NOT NULL, attempt TEXT NOT NULL, seq INTEGER NOT NULL, data TEXT NOT NULL, PRIMARY KEY(job, attempt, seq));
            CREATE TABLE IF NOT EXISTS tokens (id TEXT PRIMARY KEY, hash TEXT NOT NULL UNIQUE, data TEXT NOT NULL);
            CREATE TABLE IF NOT EXISTS dashboard_sessions (hash TEXT PRIMARY KEY, password_hash TEXT NOT NULL, expires_at INTEGER NOT NULL);
            CREATE TABLE IF NOT EXISTS audit (seq INTEGER PRIMARY KEY AUTOINCREMENT, data TEXT NOT NULL);
            CREATE TABLE IF NOT EXISTS metrics (worker TEXT NOT NULL, at INTEGER NOT NULL, cpu REAL NOT NULL, memory_used INTEGER NOT NULL, memory_total INTEGER NOT NULL, load REAL NOT NULL, disk REAL NOT NULL, PRIMARY KEY(worker, at)) WITHOUT ROWID;")?;
        // Existing history has no byte counts; zero keeps those samples explicitly unknown.
        for (column, kind) in [
            ("disk_used", "INTEGER NOT NULL DEFAULT 0"),
            ("disk_total", "INTEGER NOT NULL DEFAULT 0"),
            ("gpu", "REAL"),
        ] {
            if !db.prepare("SELECT name FROM pragma_table_info('metrics') WHERE name=?1")?
                .exists([column])? {
                db.execute(&format!("ALTER TABLE metrics ADD COLUMN {column} {kind}"), [])?;
            }
        }
        // 끝난 작업은 다시 쓰지 않으므로 그대로 둔다. 전체를 옮기면 큰 DB에서 시작이 몇 분씩 걸린다.
        let inline = "json_extract(data,'$.state') IN ('queued','assigned','waiting','running','cancelling','unknown')
            AND (json_array_length(data,'$.spec.inputs')>0 OR json_array_length(data,'$.spec.then')>0)";
        let tx = db.transaction()?;
        // `json_patch` drops the null that a missing `then` leaves.
        tx.execute(&format!("INSERT OR REPLACE INTO job_inputs(job,data) SELECT id, json_patch('{{}}',json_object(
            'inputs',json_extract(data,'$.spec.inputs'),'then',json_extract(data,'$.spec.then')))
            FROM jobs WHERE {inline}"), [])?;
        tx.execute(&format!("UPDATE jobs SET data=json_remove(json_set(data,'$.spec.inputs',json('[]')),'$.spec.then') WHERE {inline}"), [])?;
        tx.commit()?;
        let mut store = Self {
            limits,
            db,
            history_slots: Arc::new(Semaphore::new(2)),
            blobs: data.join("blobs"),
            token,
            sessions: HashMap::new(),
            tokens: HashMap::new(),
            dashboard_access: HashMap::new(),
            token_used: HashMap::new(),
            worker_audit: HashMap::new(),
            connect_seen: HashMap::new(),
            audit_inserts: 0,
            cpu_samples: HashMap::new(),
            cpu_gates: HashMap::new(),
        };
        {
            let mut statement = store.db.prepare("SELECT hash, data FROM tokens")?;
            let rows = statement.query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?;
            for row in rows {
                let (hash, data) = row?;
                let info: TokenInfo = serde_json::from_str(&data)?;
                if info.revoked_at.is_none() {
                    store.tokens.insert(hash, info);
                }
            }
        }
        for mut worker in store.workers()? {
            worker.online = false;
            let settings = store.worker_settings(&worker)?;
            worker.paused = settings.paused;
            worker.max_jobs = settings
                .max_jobs
                .unwrap_or(settings.capacity)
                .min(settings.capacity);
            store.save_worker(&worker)?;
        }
        store.db.execute(
            "UPDATE jobs SET data=json_set(data,'$.state','unknown','$.wait_reason',NULL,'$.wait_reason_code',NULL,'$.error',?1,'$.updated_at',?2)
             WHERE json_extract(data,'$.state') IN ('assigned','waiting','running','cancelling','unknown')",
            params!["hub restarted; awaiting worker reconciliation, no automatic retry", now() as i64],
        )?;
        for mut status in store.statuses()? {
            if status.state == "preparing" {
                status.state = "unknown".into();
                status.error = Some(
                    "hub restarted during preparation; reconnect or explicitly prepare again"
                        .into(),
                );
                store.save_status(&status)?;
            }
        }
        Ok(store)
    }
    fn rows<T: DeserializeOwned>(&self, sql: &str) -> Result<Vec<T>> {
        let mut statement = self.db.prepare(sql)?;
        let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
        rows.map(|row| Ok(serde_json::from_str(&row?)?)).collect()
    }
    fn one<T: DeserializeOwned>(&self, sql: &str, id: &str) -> Result<Option<T>> {
        let value: Option<String> = self.db.query_row(sql, [id], |r| r.get(0)).optional()?;
        value.map(|v| Ok(serde_json::from_str(&v)?)).transpose()
    }
    fn workers(&self) -> Result<Vec<WorkerInfo>> {
        self.rows("SELECT data FROM workers ORDER BY id")
    }
    fn queued_jobs(&self) -> Result<Vec<QueuedJob>> {
        self.rows("SELECT json_object('id',id,'state',json_extract(data,'$.state'),
            'spec',json_remove(json_extract(data,'$.spec'),'$.inputs','$.outputs'),
            'wait_reason',json_extract(data,'$.wait_reason'),
            'wait_reason_code',json_extract(data,'$.wait_reason_code'))
            FROM jobs WHERE json_extract(data,'$.state')='queued' ORDER BY rowid")
    }
    fn worker_attempts(&self, worker: &str) -> Result<BTreeSet<(String, String)>> {
        let mut statement = self.db.prepare(
            "SELECT id,json_extract(data,'$.attempt_id') FROM jobs
             WHERE json_extract(data,'$.state') IN ('assigned','waiting','running','cancelling','unknown')
             AND json_extract(data,'$.worker_id')=?1 ORDER BY rowid"
        )?;
        let rows = statement.query_map([worker], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }
    // 구형 클라이언트는 전체 목록을 업데이트와 정리 판단에 쓴다. 절대 일부만 반환하지 않는다.
    fn history_bytes(&self, query: JobsQuery, budget: usize) -> ApiResult<Vec<u8>> {
        let (order, limit, offset) = match query.limit {
            Some(limit @ 1..=500) if query.offset.unwrap_or(0) <= i64::MAX as usize =>
                ("DESC", limit, query.offset.unwrap_or(0)),
            Some(_) => return Err(invalid("limit must be 1..500 and offset must fit a signed 64-bit integer")),
            None if query.offset.is_none() => ("ASC", 501, 0),
            None => return Err(invalid("offset requires limit")),
        };
        let too_large = || invalid("full job history exceeds 500 jobs or 32 MiB; use /v1/jobs/summary, smaller pages or jobs show ID");
        // 크기를 먼저 조회해 거대한 매니페스트를 역직렬화하거나 복제하지 않는다.
        let mut sizes = self.db.prepare(&format!(
            "SELECT rowid, {JOB_BYTES} FROM jobs ORDER BY rowid {order} LIMIT ?1 OFFSET ?2"
        )).map_err(anyhow::Error::from)?;
        let rows = sizes.query_map(params![limit, offset], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, usize>(1)?))
        }).map_err(anyhow::Error::from)?;
        let mut ids = Vec::new();
        let mut size = 2usize;
        for row in rows {
            let (id, bytes) = row.map_err(anyhow::Error::from)?;
            size = size.saturating_add(bytes).saturating_add(usize::from(!ids.is_empty()));
            if ids.len() == 500 || size > budget { return Err(too_large()); }
            ids.push(id);
        }
        let mut select = self.db.prepare(
            "SELECT CASE WHEN job IS NULL THEN jobs.data ELSE json_patch(jobs.data,'{\"spec\":'||job_inputs.data||'}') END
             FROM jobs LEFT JOIN job_inputs ON job=id WHERE jobs.rowid=?1"
        ).map_err(anyhow::Error::from)?;
        let mut json = Vec::with_capacity(size);
        json.push(b'[');
        for id in ids {
            if json.len() > 1 { json.push(b','); }
            select.query_row([id], |row| {
                json.extend_from_slice(row.get_ref(0)?.as_str()?.as_bytes());
                Ok(())
            }).map_err(anyhow::Error::from)?;
        }
        json.push(b']');
        Ok(json)
    }
    fn job_summaries(&self, query: &JobListQuery) -> Result<JobList> {
        let limit = query.limit.unwrap_or(50);
        let offset = query.offset.unwrap_or(0);
        let state = query.state.as_deref().unwrap_or("");
        let worker = query.worker.as_deref().unwrap_or("");
        let needle = query.q.as_deref().unwrap_or("").trim();
        let filtered = !state.is_empty() || !worker.is_empty() || !needle.is_empty();
        let mut predicates = Vec::new();
        let mut values: Vec<rusqlite::types::Value> = Vec::new();
        let command = "(SELECT group_concat(value,' ' ORDER BY key) FROM json_each(jobs.data,'$.spec.command'))";
        if state == "active" {
            predicates.push("json_extract(data,'$.state') IN ('assigned','waiting','running','cancelling','unknown')".into());
        } else if !state.is_empty() {
            predicates.push("json_extract(data,'$.state')=?".into());
            values.push(state.to_owned().into());
        }
        if !worker.is_empty() {
            predicates.push("json_extract(data,'$.worker_id')=?".into());
            values.push(worker.to_owned().into());
        }
        if !needle.is_empty() {
            predicates.push(format!("instr(lower(id || ' ' || json_extract(data,'$.state') || ' ' || COALESCE(json_extract(data,'$.worker_id'),'') || ' ' || COALESCE(environment,'') || ' ' || COALESCE(json_extract(data,'$.submitted_by'),'') || ' ' || COALESCE({command},'')),lower(?))>0"));
            values.push(needle.to_owned().into());
        }
        let predicate = if filtered { predicates.join(" AND ") } else { "1".into() };
        let total = if filtered {
            self.db.query_row(&format!("SELECT COUNT(*) FROM jobs WHERE {predicate}"), rusqlite::params_from_iter(values.iter()), |row| row.get(0))?
        } else {
            self.db.query_row("SELECT COUNT(*) FROM jobs", [], |row| row.get(0))?
        };
        let mut statement = self.db.prepare(&format!("SELECT json_object(
            'id',id,'state',json_extract(data,'$.state'),
            'stored_bytes',{JOB_BYTES},'command',COALESCE(substr({command},1,241),''),
            'environment',json_extract(data,'$.spec.environment'),
            'worker_id',json_extract(data,'$.worker_id'),
            'created_at',json_extract(data,'$.created_at'),'updated_at',json_extract(data,'$.updated_at'),
            'submitted_by',json_extract(data,'$.submitted_by'),
            'wait_reason',json_extract(data,'$.wait_reason'),
            'wait_reason_code',json_extract(data,'$.wait_reason_code'))
            FROM jobs WHERE {predicate} ORDER BY rowid DESC LIMIT ? OFFSET ?"))?;
        values.extend([rusqlite::types::Value::Integer(limit as i64), rusqlite::types::Value::Integer(offset as i64)]);
        let rows = statement.query_map(rusqlite::params_from_iter(values.iter()), |row| row.get::<_, String>(0))?;
        let mut jobs = Vec::new();
        for row in rows {
            let mut job: JobSummary = serde_json::from_str(&row?)?;
            if job.command.chars().count() > 240 {
                job.command = job.command.chars().take(240).chain(['…']).collect();
            }
            jobs.push(job);
        }
        let stats = if !filtered && offset == 0 {
            let mut stats = JobStats::default();
            let mut statement = self.db.prepare("SELECT json_extract(data,'$.state'),json_extract(data,'$.worker_id'),COUNT(*) FROM jobs GROUP BY 1,2")?;
            let mut rows = statement.query([])?;
            while let Some(row) = rows.next()? {
                let state: String = row.get(0)?;
                let worker: Option<String> = row.get(1)?;
                let count: usize = row.get(2)?;
                *stats.states.entry(state.clone()).or_default() += count;
                if let Some(worker) = worker {
                    let counts = stats.workers.entry(worker).or_default();
                    counts.total += count;
                    if matches!(state.as_str(), "assigned" | "waiting" | "running") { counts.active += count; }
                }
            }
            Some(stats)
        } else { None };
        Ok(JobList { jobs, total, stats })
    }
    fn environments(&self) -> Result<Vec<Environment>> {
        self.rows("SELECT data FROM environments ORDER BY id")
    }
    fn statuses(&self) -> Result<Vec<EnvironmentStatus>> {
        self.rows("SELECT data FROM environment_status ORDER BY worker, environment, revision")
    }
    fn job(&self, id: &str) -> Result<Option<Job>> {
        self.stored_job(id)?.map(StoredJob::decode).transpose()
    }
    fn stored_job(&self, id: &str) -> Result<Option<StoredJob>> {
        Ok(self.db.query_row(
            "SELECT jobs.data, job_inputs.data FROM jobs LEFT JOIN job_inputs ON job=id WHERE id=?1",
            [id], |row| Ok(StoredJob { data: row.get(0)?, manifest: row.get(1)? }),
        ).optional()?)
    }

    fn delete_job(&mut self, id: &str) -> ApiResult<()> {
        let state: Option<String> = self.one(
            "SELECT json_quote(json_extract(data,'$.state')) FROM jobs WHERE id=?1",
            id,
        )?;
        if state.is_some_and(|state| !job_is_terminal(&state)) {
            return Err(ApiError(StatusCode::CONFLICT, "only finished jobs can be deleted".into()));
        }
        let tx = self.db.transaction().map_err(anyhow::Error::from)?;
        tx.execute("DELETE FROM jobs WHERE id=?1", [id]).map_err(anyhow::Error::from)?;
        tx.execute("DELETE FROM job_inputs WHERE job=?1", [id]).map_err(anyhow::Error::from)?;
        tx.execute("DELETE FROM logs WHERE job=?1", [id]).map_err(anyhow::Error::from)?;
        tx.commit().map_err(anyhow::Error::from)?;
        Ok(())
    }
    fn environment(&self, id: &str) -> Result<Option<Environment>> {
        self.one("SELECT data FROM environments WHERE id=?1", id)
    }
    fn job_environment(&self, id: &str) -> Result<Option<Environment>> {
        let value: Option<String> =
            self.db
                .query_row("SELECT environment FROM jobs WHERE id=?1", [id], |row| {
                    row.get(0)
                })?;
        value.map(|v| Ok(serde_json::from_str(&v)?)).transpose()
    }
    /// Saves the fields the Hub changes after submission; everything else keeps its stored value.
    fn save_job(&mut self, job: &Job) -> Result<()> {
        self.db.execute(
            "UPDATE jobs SET data=json_set(data,'$.state',?2,'$.worker_id',?3,'$.error',?4,'$.wait_reason',?5,
             '$.wait_reason_code',?6,'$.spec.priority',?7,'$.updated_at',?8) WHERE id=?1",
            params![job.id, job.state, job.worker_id, job.error, job.wait_reason, job.wait_reason_code,
                job.spec.priority, job.updated_at as i64],
        )?;
        Ok(())
    }
    fn save_worker(&mut self, worker: &WorkerInfo) -> Result<()> {
        self.db.execute("INSERT INTO workers(id,data) VALUES(?1,?2) ON CONFLICT(id) DO UPDATE SET data=excluded.data", params![worker.id, encode(worker)?])?;
        Ok(())
    }
    fn delete_worker(&mut self, id: &str) -> Result<()> {
        self.db.execute("DELETE FROM worker_settings WHERE id=?1", [id])?;
        self.db.execute("DELETE FROM workers WHERE id=?1", [id])?;
        self.db.execute("DELETE FROM metrics WHERE worker=?1", [id])?;
        Ok(())
    }
    /// Averages samples from the last `range` seconds into at most about 300 points.
    fn metrics(&self, worker: &str, range: u64) -> Result<Vec<WorkerMetrics>> {
        let range = range.clamp(60, METRICS_RETENTION);
        let step = (range / 300).max(15) as i64;
        let mut statement = self.db.prepare(
            "SELECT at/?3*?3, avg(cpu), avg(memory_used), max(memory_total), avg(load), avg(disk),
                    coalesce(avg(CASE WHEN disk_total>0 THEN disk_used END), 0), max(disk_total), avg(gpu)
             FROM metrics WHERE worker=?1 AND at>=?2 GROUP BY at/?3 ORDER BY 1",
        )?;
        let rows = statement.query_map(params![worker, (now() - range) as i64, step], |r| {
            Ok(WorkerMetrics {
                at: r.get::<_, i64>(0)? as u64,
                cpu_percent: r.get(1)?,
                cpu_valid: None,
                memory_used: r.get::<_, f64>(2)? as u64,
                memory_total: r.get::<_, i64>(3)? as u64,
                load: r.get(4)?,
                disk_percent: r.get(5)?,
                disk_used: r.get::<_, f64>(6)? as u64,
                disk_total: r.get::<_, i64>(7)? as u64,
                gpu_percent: r.get(8)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }
    /// Removes an environment with its revisions, worker statuses and preparation logs.
    /// Deleting a missing id succeeds so retries are idempotent; jobs that still use it block deletion.
    fn delete_environment(&mut self, id: &str) -> Result<(), ApiError> {
        if self.db.query_row(
            "SELECT EXISTS(SELECT 1 FROM jobs WHERE json_extract(data,'$.state') IN ('queued','assigned','waiting','running','cancelling') AND json_extract(data,'$.spec.environment')=?1)",
            [id], |r| r.get::<_, bool>(0),
        ).map_err(anyhow::Error::from)? {
            return Err(invalid("environment is used by queued or active jobs; wait or cancel them first"));
        }
        let tx = self.db.transaction().map_err(anyhow::Error::from)?;
        tx.execute("DELETE FROM environments WHERE id=?1", [id]).map_err(anyhow::Error::from)?;
        tx.execute("DELETE FROM environment_revisions WHERE id=?1", [id]).map_err(anyhow::Error::from)?;
        tx.execute("DELETE FROM environment_status WHERE environment=?1", [id]).map_err(anyhow::Error::from)?;
        tx.execute("DELETE FROM logs WHERE substr(job, 1, length(?1)) = ?1", [format!("environment:{id}:")]).map_err(anyhow::Error::from)?;
        tx.commit().map_err(anyhow::Error::from)?;
        Ok(())
    }

    /// Maps a bearer secret to its identity; the pool token is compared in constant time and
    /// scoped tokens are found by the SHA-256 of the secret, which reveals nothing by timing.
    fn resolve(&mut self, bearer: &str) -> Option<Principal> {
        if bearer.len() == self.token.len()
            && bearer
                .bytes()
                .zip(self.token.bytes())
                .fold(0u8, |acc, (left, right)| acc | left ^ right)
                == 0
        {
            return Some(pool_principal());
        }
        let mut hash = token_hash(bearer);
        if bearer.starts_with(dashboard::ACCESS_PREFIX) {
            let access = self.dashboard_access.get(&hash)?;
            if access.expires_at <= now() {
                return None;
            }
            hash = access.password_hash.clone();
        }
        let info = self.tokens.get_mut(&hash)?;
        let principal = Principal {
            name: info.name.clone(),
            role: info.role,
            token_id: Some(info.id.clone()),
            worker_id: info.worker_id.clone(),
        };
        let time = now();
        info.last_used_at = Some(time);
        if self
            .token_used
            .get(&info.id)
            .is_none_or(|written| time.saturating_sub(*written) >= 60)
        {
            self.token_used.insert(info.id.clone(), time);
            if let Ok(data) = encode(&*info)
                && let Err(error) = self.db.execute(
                    "UPDATE tokens SET data=?2 WHERE id=?1",
                    params![info.id, data],
                )
            {
                eprintln!("hub: token last-used update failed: {error:#}");
            }
        }
        Some(principal)
    }
    fn create_token(&mut self, request: TokenRequest, by: &Principal) -> ApiResult<CreatedToken> {
        identifier(&request.name).map_err(invalid)?;
        if request.name == "pool" {
            return Err(invalid("token name pool is reserved for the Hub's token file"));
        }
        match (request.role, &request.worker_id) {
            (Role::Worker, Some(worker)) => identifier(worker).map_err(invalid)?,
            (Role::Worker, None) => return Err(invalid("worker tokens require worker_id")),
            (_, Some(_)) => return Err(invalid("only worker tokens are bound to a worker_id")),
            (_, None) => {}
        }
        if self.tokens.values().any(|token| token.name == request.name) {
            return Err(ApiError(
                StatusCode::CONFLICT,
                "an active token already has this name; revoke it or choose another".into(),
            ));
        }
        let secret = format!(
            "ylcc_{}{}",
            Uuid::new_v4().simple(),
            Uuid::new_v4().simple()
        );
        let info = TokenInfo {
            id: format!("t{}", &Uuid::new_v4().simple().to_string()[..12]),
            name: request.name,
            role: request.role,
            worker_id: request.worker_id,
            created_at: now(),
            created_by: by.name.clone(),
            last_used_at: None,
            revoked_at: None,
        };
        let hash = token_hash(&secret);
        self.db
            .execute(
                "INSERT INTO tokens(id,hash,data) VALUES(?1,?2,?3)",
                params![info.id, hash, encode(&info)?],
            )
            .map_err(anyhow::Error::from)?;
        self.tokens.insert(hash, info.clone());
        self.record(
            by,
            "token.create",
            &info.id,
            Some(format!(
                "{} {}{}",
                info.name,
                info.role,
                info.worker_id
                    .as_deref()
                    .map(|worker| format!(" worker={worker}"))
                    .unwrap_or_default()
            )),
        );
        Ok(CreatedToken { token: info, secret })
    }
    fn list_tokens(&self) -> Result<Vec<TokenInfo>> {
        let mut tokens: Vec<TokenInfo> = self.rows("SELECT data FROM tokens ORDER BY rowid")?;
        // In-memory use times are fresher than the throttled database copy.
        for token in &mut tokens {
            if let Some(active) = self.tokens.values().find(|active| active.id == token.id) {
                token.last_used_at = active.last_used_at;
            }
        }
        Ok(tokens)
    }
    /// Revokes a token and closes worker sessions opened with it; repeating it is harmless.
    fn revoke_token(&mut self, id: &str, by: &Principal) -> ApiResult<TokenInfo> {
        let mut info = self
            .one::<TokenInfo>("SELECT data FROM tokens WHERE id=?1", id)?
            .ok_or_else(|| missing("token"))?;
        if info.revoked_at.is_some() {
            return Ok(info);
        }
        info.revoked_at = Some(now());
        self.db
            .execute(
                "UPDATE tokens SET data=?2 WHERE id=?1",
                params![info.id, encode(&info)?],
            )
            .map_err(anyhow::Error::from)?;
        self.tokens.retain(|_, token| token.id != id);
        if id == dashboard::PASSWORD_ID {
            self.dashboard_access.clear();
            self.db.execute("DELETE FROM dashboard_sessions", []).map_err(anyhow::Error::from)?;
        }
        self.token_used.remove(id);
        self.worker_audit.remove(id);
        let sessions: Vec<(String, Uuid)> = self
            .sessions
            .iter()
            .filter(|(_, session)| session.token.as_deref() == Some(id))
            .map(|(worker, session)| (worker.clone(), session.id))
            .collect();
        for (worker, session) in sessions {
            self.disconnect(&worker, session)?;
        }
        self.record(by, "token.revoke", &info.id, Some(info.name.clone()));
        Ok(info)
    }

    fn set_dashboard_password(&mut self, password: &str, by: &Principal) -> ApiResult<()> {
        if password.len() != 64 || !password.chars().all(|c| c.is_ascii_hexdigit()) {
            return Err(invalid("password must be a 64-character SHA-256 hex digest"));
        }
        let hash = token_hash(password);
        if self.tokens.contains_key(&hash) {
            return Err(invalid("this password collides with an existing credential; choose another"));
        }
        let tx = self.db.transaction().map_err(anyhow::Error::from)?;
        dashboard::remove_password(&tx)?;
        let info = TokenInfo {
            id: dashboard::PASSWORD_ID.into(),
            name: dashboard::PASSWORD_ID.into(),
            role: Role::Admin,
            worker_id: None,
            created_at: now(),
            created_by: by.name.clone(),
            last_used_at: None,
            revoked_at: None,
        };
        tx.execute(
            "INSERT INTO tokens(id,hash,data) VALUES(?1,?2,?3)",
            params![info.id, hash, encode(&info)?],
        ).map_err(anyhow::Error::from)?;
        tx.commit().map_err(anyhow::Error::from)?;
        self.dashboard_access.clear();
        self.tokens.retain(|_, token| token.id != dashboard::PASSWORD_ID);
        self.token_used.remove(dashboard::PASSWORD_ID);
        self.tokens.insert(hash, info.clone());
        self.record(by, "dashboard_password.set", dashboard::PASSWORD_ID, None);
        Ok(())
    }

    fn delete_dashboard_password(&mut self, by: &Principal) -> ApiResult<()> {
        let tx = self.db.transaction().map_err(anyhow::Error::from)?;
        dashboard::remove_password(&tx)?;
        tx.commit().map_err(anyhow::Error::from)?;
        self.dashboard_access.clear();
        self.tokens.retain(|_, token| token.id != dashboard::PASSWORD_ID);
        self.token_used.remove(dashboard::PASSWORD_ID);
        self.record(by, "dashboard_password.delete", dashboard::PASSWORD_ID, None);
        Ok(())
    }

    fn has_dashboard_password(&self) -> bool {
        self.tokens.values().any(|t| t.id == dashboard::PASSWORD_ID)
    }
    fn audit(
        &mut self,
        principal: &Principal,
        action: &str,
        target: &str,
        detail: Option<String>,
    ) -> Result<()> {
        let event = AuditEvent {
            seq: 0,
            at: now(),
            actor: principal.name.clone(),
            actor_token_id: principal.token_id.clone(),
            role: principal.role,
            action: action.into(),
            target: target.into(),
            detail,
        };
        self.db
            .execute("INSERT INTO audit(data) VALUES(?1)", [encode(&event)?])?;
        self.audit_inserts += 1;
        if self.audit_inserts.is_multiple_of(100) {
            self.db.execute(
                "DELETE FROM audit WHERE seq <= (SELECT MAX(seq) FROM audit) - ?1",
                [AUDIT_RETENTION],
            )?;
        }
        Ok(())
    }
    /// Audits after a change is already committed: a failed audit write is logged rather than
    /// reported, so a client never retries (and duplicates) a change that took effect.
    fn record(&mut self, principal: &Principal, action: &str, target: &str, detail: Option<String>) {
        if let Err(error) = self.audit(principal, action, target, detail) {
            eprintln!("hub: audit {action} {target} failed: {error:#}");
        }
    }
    /// Audits an event a worker connection can trigger at will, within a per-token hourly budget,
    /// so one worker token cannot push older events out of the retention window.
    fn audit_worker(
        &mut self,
        principal: &Principal,
        action: &str,
        target: &str,
        detail: Option<String>,
    ) -> Result<()> {
        let time = now();
        // Scoped tokens share one budget whatever id they claim; the pool token (admin, and
        // often every worker's credential in older pools) gets one per worker id.
        let key = match &principal.token_id {
            Some(_) => audit_key(principal),
            None => format!("{}:{target}", audit_key(principal)),
        };
        let budget = self
            .worker_audit
            .entry(key)
            .or_insert((time, 0, false));
        if time.saturating_sub(budget.0) >= 3600 {
            *budget = (time, 0, false);
        }
        if budget.1 >= WORKER_AUDIT_PER_HOUR {
            if !budget.2 {
                budget.2 = true;
                return self.audit(
                    principal,
                    "worker.audit_suppressed",
                    target,
                    Some(format!("more than {WORKER_AUDIT_PER_HOUR} worker events this hour")),
                );
            }
            return Ok(());
        }
        budget.1 += 1;
        self.audit(principal, action, target, detail)
    }
    fn audit_events(&self, limit: usize, before: Option<i64>) -> Result<Vec<AuditEvent>> {
        let mut statement = self.db.prepare(
            "SELECT seq, data FROM audit WHERE seq < ?1 ORDER BY seq DESC LIMIT ?2",
        )?;
        let rows = statement.query_map(
            params![before.unwrap_or(i64::MAX), limit.clamp(1, 1000) as i64],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?)),
        )?;
        rows.map(|row| {
            let (seq, data) = row?;
            let mut event: AuditEvent = serde_json::from_str(&data)?;
            event.seq = seq;
            Ok(event)
        })
        .collect()
    }
    fn worker_settings(&self, worker: &WorkerInfo) -> Result<WorkerSettings> {
        Ok(self
            .one("SELECT data FROM worker_settings WHERE id=?1", &worker.id)?
            .unwrap_or(WorkerSettings {
                paused: worker.paused,
                capacity: worker.max_jobs,
                ..Default::default()
            }))
    }
    fn save_worker_settings(&mut self, id: &str, settings: &WorkerSettings) -> Result<()> {
        self.db.execute("INSERT INTO worker_settings(id,data) VALUES(?1,?2) ON CONFLICT(id) DO UPDATE SET data=excluded.data", params![id, encode(settings)?])?;
        Ok(())
    }
    fn control_worker(&mut self, id: &str, control: WorkerControl) -> ApiResult<WorkerInfo> {
        let mut worker = self
            .one::<WorkerInfo>("SELECT data FROM workers WHERE id=?1", id)?
            .ok_or_else(|| missing("worker"))?;
        if control.paused.is_none() && control.max_jobs.is_none() {
            return Err(invalid("specify paused or max_jobs"));
        }
        let mut settings = self.worker_settings(&worker)?;
        if let Some(limit) = control.max_jobs {
            if !(1..=256).contains(&limit) {
                return Err(invalid("max_jobs must be between 1 and 256"));
            }
            if limit > settings.capacity {
                return Err(invalid(format!(
                    "max_jobs cannot exceed worker's advertised capacity of {}; restart the worker with a higher --max-jobs first",
                    settings.capacity
                )));
            }
            settings.max_jobs = Some(limit);
        }
        if let Some(paused) = control.paused {
            settings.paused = paused;
        }
        worker.paused = settings.paused;
        worker.max_jobs = settings
            .max_jobs
            .unwrap_or(settings.capacity)
            .min(settings.capacity);
        self.save_worker_settings(id, &settings)?;
        self.save_worker(&worker)?;
        self.schedule()?;
        Ok(worker)
    }
    fn start_worker_update(&mut self, id: &str, version: String) -> ApiResult<WorkerInfo> {
        if !valid_release_version(&version) {
            return Err(invalid("version must be a release tag such as v0.5.7"));
        }
        let mut worker = self.one::<WorkerInfo>("SELECT data FROM workers WHERE id=?1", id)?
            .ok_or_else(|| missing("worker"))?;
        let refusal = if worker.capabilities.containerized {
            Some("container workers require recreation from the new release image")
        } else if worker.capabilities.policy.as_ref().is_some_and(|policy| !policy.self_update) {
            Some("self-update is disabled by this worker's policy")
        } else if !worker.online {
            Some("worker is offline")
        } else if worker.version.is_empty() {
            Some("upgrade this older worker locally before using remote updates")
        } else if worker.updating.as_ref().is_some_and(|target| target != &version) {
            Some("worker is already updating to another version")
        } else { None };
        if let Some(error) = refusal { return Err(ApiError(StatusCode::CONFLICT, error.into())); }
        if worker.updating.is_some() || worker.version == version.trim_start_matches('v') {
            return Ok(worker);
        }
        let tx = self.sessions.get(id).ok_or_else(|| ApiError(StatusCode::CONFLICT, "worker connection closed".into()))?.tx.clone();
        // Persist the scheduling hold before delivery; it survives browser and Hub restarts.
        worker.updating = Some(version.clone());
        worker.update_error = None;
        self.save_worker(&worker)?;
        if tx.send(HubMessage::Update { version }).is_err() {
            worker.updating = None;
            worker.update_error = Some("worker connection closed before update delivery".into());
            self.save_worker(&worker)?;
            return Err(ApiError(StatusCode::CONFLICT, worker.update_error.unwrap()));
        }
        Ok(worker)
    }
    fn set_priority(&mut self, id: &str, priority: i32) -> ApiResult<Job> {
        validate_priority(priority).map_err(invalid)?;
        let mut job = self.job(id)?.ok_or_else(|| missing("job"))?;
        if job.state != "queued" {
            return Err(ApiError(
                StatusCode::CONFLICT,
                "priority can only be changed for a queued job".into(),
            ));
        }
        job.spec.priority = priority;
        job.updated_at = now();
        self.save_job(&job)?;
        self.schedule()?;
        Ok(self.job(id)?.expect("saved job"))
    }
    fn save_status(&mut self, status: &EnvironmentStatus) -> Result<()> {
        self.db.execute("INSERT INTO environment_status(worker,environment,revision,data) VALUES(?1,?2,?3,?4) ON CONFLICT(worker,environment,revision) DO UPDATE SET data=excluded.data", params![status.worker_id, status.environment_id, status.revision, encode(status)?])?;
        Ok(())
    }
    fn cancel_requested(&self, id: &str) -> Result<bool> {
        Ok(self.db.query_row(
            "SELECT cancel_requested FROM jobs WHERE id=?1",
            [id],
            |row| row.get(0),
        )?)
    }
    fn status(&self, worker: &str, environment: &Environment) -> Result<Option<EnvironmentStatus>> {
        let value: Option<String> = self.db.query_row("SELECT data FROM environment_status WHERE worker=?1 AND environment=?2 AND revision=?3", params![worker, environment.id, environment.revision], |row| row.get(0)).optional()?;
        value.map(|v| Ok(serde_json::from_str(&v)?)).transpose()
    }
    fn validate_files(&self, entries: &[FileEntry]) -> Result<()> {
        let mut paths = BTreeSet::new();
        for file in entries {
            safe_relative(&file.path)?;
            validate_hash(&file.hash)?;
            if !paths.insert(file.path.as_str()) {
                bail!("duplicate file path: {}", file.path)
            }
            let metadata = std::fs::metadata(self.blobs.join(&file.hash))
                .with_context(|| format!("blob missing for {}", file.path))?;
            if !metadata.is_file() || metadata.len() != file.size {
                bail!("blob size mismatch for {}", file.path)
            }
            keep_blob(&self.blobs.join(&file.hash), &metadata)?;
        }
        for path in &paths {
            let mut ancestor = path.rsplit_once('/').map(|(parent, _)| parent);
            while let Some(parent) = ancestor {
                if paths.contains(parent) {
                    bail!("input file also used as a directory: {parent}")
                }
                ancestor = parent.rsplit_once('/').map(|(ancestor, _)| ancestor);
            }
        }
        Ok(())
    }
    #[cfg(test)]
    fn add_job(&mut self, spec: JobSpec, submitted_by: Option<String>) -> ApiResult<Job> {
        let job = self.insert_job(spec, submitted_by, None)?;
        self.schedule()?;
        Ok(self.job(&job.id)?.expect("inserted job"))
    }

    fn submit_job(&mut self, spec: JobSpec, principal: &Principal, key: Option<Uuid>) -> ApiResult<Job> {
        let receipt = if let Some(key) = key {
            let actor = audit_key(principal);
            let key = key.to_string();
            let fingerprint = hex::encode(Sha256::digest(encode(&spec)?.as_bytes()));
            let at = now();
            let previous: Option<(String, String)> = self.db.query_row(
                "SELECT fingerprint, job_id FROM job_submissions
                 WHERE actor=?1 AND request_key=?2 AND expires_at>?3",
                params![actor, key, at],
                |row| Ok((row.get(0)?, row.get(1)?)),
            ).optional().map_err(anyhow::Error::from)?;
            if let Some((original, id)) = previous {
                if original != fingerprint {
                    return Err(ApiError(StatusCode::CONFLICT, "request key already used for a different job spec".into()));
                }
                return self.job(&id)?.ok_or_else(|| ApiError(StatusCode::GONE, "submitted job was deleted".into()));
            }
            Some(SubmissionReceipt { actor, key, fingerprint, at })
        } else {
            None
        };
        let job = self.insert_job(spec, Some(principal.name.clone()), receipt)?;
        let mut detail = job.spec.command[0].clone();
        if let Some(image) = &job.spec.container {
            detail.push_str(&format!(" container={image}"));
        }
        if let Some(environment) = &job.spec.environment {
            detail.push_str(&format!(" environment={environment}"));
        }
        self.record(principal, "job.submit", &job.id, Some(detail));
        self.schedule()?;
        Ok(self.job(&job.id)?.expect("inserted job"))
    }

    fn insert_job(
        &mut self,
        spec: JobSpec,
        submitted_by: Option<String>,
        receipt: Option<SubmissionReceipt>,
    ) -> ApiResult<Job> {
        spec.validate().map_err(invalid)?;
        let environment = self.check_spec(&spec)?;
        let job = Job {
            id: Uuid::new_v4().to_string(),
            attempt_id: Uuid::new_v4().to_string(),
            state: "queued".into(),
            spec,
            worker_id: None,
            created_at: now(),
            updated_at: now(),
            exit_code: None,
            error: None,
            results: vec![],
            submitted_by,
            started_at: None,
            wait_reason: None,
            wait_reason_code: None,
            last_output_at: None,
            parent: None,
            followups: vec![],
            followup_error: None,
        };
        self.store_job(job, environment, receipt)
    }
    /// Checks a spec and its follow-ups against stored blobs, environments and workers.
    fn check_spec(&self, spec: &JobSpec) -> ApiResult<Option<Environment>> {
        self.validate_files(&spec.inputs).map_err(invalid)?;
        if let Some(image) = &spec.container {
            image_ref(image).map_err(invalid)?;
        }
        let environment = spec
            .environment
            .as_deref()
            .map(|id| {
                identifier(id).map_err(invalid)?;
                self.environment(id)?.ok_or_else(|| missing("environment"))
            })
            .transpose()?;
        if let (Some(image), Some(env_image)) = (
            &spec.container,
            environment.as_ref().and_then(|e| e.image.as_ref()),
        ) && image != env_image
        {
            return Err(invalid(
                "job container differs from pinned environment image",
            ));
        }
        let workers = self.workers()?;
        let reasons = incompatibilities(&workers, spec, environment.as_ref());
        if workers.is_empty() || reasons.len() == workers.len() {
            return Err(invalid(format!(
                "no compatible registered worker: {}",
                if workers.is_empty() {
                    "register a worker first".into()
                } else {
                    reasons.join("; ")
                }
            )));
        }
        for next in &spec.then {
            self.check_spec(next)?;
        }
        Ok(environment)
    }
    fn store_job(
        &mut self,
        mut job: Job,
        environment: Option<Environment>,
        receipt: Option<SubmissionReceipt>,
    ) -> ApiResult<Job> {
        let manifest = JobManifest {
            inputs: std::mem::take(&mut job.spec.inputs),
            then: std::mem::take(&mut job.spec.then),
        };
        let tx = self.db.transaction().map_err(anyhow::Error::from)?;
        tx.execute(
            "INSERT INTO jobs(id,data,environment) VALUES(?1,?2,?3)",
            params![job.id, encode(&job)?, environment.as_ref().map(encode).transpose()?],
        ).map_err(anyhow::Error::from)?;
        if !manifest.inputs.is_empty() || !manifest.then.is_empty() {
            tx.execute("INSERT INTO job_inputs(job,data) VALUES(?1,?2)", params![job.id, encode(&manifest)?])
                .map_err(anyhow::Error::from)?;
        }
        if let Some(SubmissionReceipt { actor, key, fingerprint, at }) = receipt {
            tx.execute("DELETE FROM job_submissions WHERE expires_at<=?1", [at])
                .map_err(anyhow::Error::from)?;
            tx.execute(
                "INSERT INTO job_submissions(actor,request_key,fingerprint,job_id,expires_at)
                 VALUES(?1,?2,?3,?4,?5)",
                params![actor, key, fingerprint, job.id, at + SUBMISSION_RETENTION],
            ).map_err(anyhow::Error::from)?;
        }
        tx.commit().map_err(anyhow::Error::from)?;
        job.spec.inputs = manifest.inputs;
        job.spec.then = manifest.then;
        Ok(job)
    }
    fn schedule(&mut self) -> Result<()> { self.schedule_at(now()) }
    fn schedule_at(&mut self, at: u64) -> Result<()> {
        let workers = self.workers()?;
        let mut jobs = self.queued_jobs()?;
        let mut counts = self.host_job_counts()?;
        // Stable ordering retains the database creation order for equal priorities.
        jobs.sort_by_key(|job| std::cmp::Reverse(job.spec.priority));
        for job in &mut jobs {
            if job.state == "queued" && self.cancel_requested(&job.id)? {
                job.state = "cancelled".into();
                self.db.execute("UPDATE jobs SET data=json_set(data,'$.state','cancelled','$.wait_reason',NULL,'$.wait_reason_code',NULL,'$.updated_at',?2) WHERE id=?1", params![job.id, now() as i64])?;
            }
        }
        let mut hosts = self.host_infos(at)?;
        let mut statuses = self.statuses()?;
        let worker_used = |id: &str, counts: &HashMap<String, usize>| counts.get(id).copied().unwrap_or_default();
        // Preparation waits for the worker to drain, and an unknown attempt never drains: waiting for it
        // would hold every job behind a pending environment until an operator resolves the attempt.
        let unknown = self.unknown_job_counts()?;
        let draining = |id: &str, counts: &HashMap<String, usize>| worker_used(id, counts) > unknown.get(id).copied().unwrap_or_default();
        let host_index = |id: &str, hosts: &[HostInfo]| hosts.iter().position(|h| h.config.workers.iter().any(|w| w == id)).expect("every worker has a host");
        // Explicit and previously queued preparations share the same host admission budget.
        let mut pending: Vec<_> = statuses.iter().filter(|s| s.state == "pending" && workers.iter().any(|w| w.id == s.worker_id)).cloned().collect();
        pending.sort_by(|a, b| {
            let ah = &hosts[host_index(&a.worker_id, &hosts)];
            let bh = &hosts[host_index(&b.worker_id, &hosts)];
            host_score(ah).total_cmp(&host_score(bh)).then_with(|| a.worker_id.cmp(&b.worker_id))
        });
        for mut status in pending {
            let Some(worker) = workers.iter().find(|w| w.id == status.worker_id) else { continue; };
            let index = host_index(&worker.id, &hosts);
            if !worker.online || worker.paused || worker.updating.is_some()
                || self.sessions.get(&worker.id).is_none_or(|s| s.reconciling)
                || !hosts[index].schedulable || hosts[index].available_slots == 0
                || draining(&worker.id, &counts)
                || statuses.iter().any(|s| s.worker_id == worker.id && matches!(s.state.as_str(), "preparing" | "unknown")) {
                continue;
            }
            if let Some(environment) = self.environment_revision(&status.environment_id, &status.revision)? {
                self.dispatch_prepare(worker, &mut status, environment)?;
                if let Some(current) = statuses.iter_mut().find(|s| s.worker_id == status.worker_id && s.environment_id == status.environment_id && s.revision == status.revision) {
                    *current = status;
                }
                reserve_host(&mut hosts[index]);
            }
        }
        // Choose again after each assignment; reservations count before processes start.
        for job_index in 0..jobs.len() {
            if jobs[job_index].state != "queued" { continue; }
            let environment = self.job_environment(&jobs[job_index].id)?;
            use WaitReasonCode::*;
            let mut reason = (NoCompatibleWorker, "No compatible registered worker".to_string());
            let mut note = |code, text| {
                if code > reason.0 {
                    reason = (code, text);
                }
            };
            let mut candidates = Vec::new();
            for worker in &workers {
                if !candidate(worker, &jobs[job_index].spec, environment.as_ref()).is_empty() {
                    continue;
                }
                if !worker.online {
                    note(WorkerOffline, "Waiting for a compatible worker to come online".into());
                } else if worker.paused {
                    note(WorkerPaused, "Waiting for a compatible worker to resume".into());
                } else if worker.updating.is_some() {
                    note(WorkerUpdating, "Waiting for a compatible worker to finish updating".into());
                } else if self.sessions.get(&worker.id).is_none_or(|session| session.reconciling) {
                    note(WorkerReconciling, "Waiting for a compatible worker to reconcile after reconnecting".into());
                } else {
                    candidates.push(worker);
                }
            }
            candidates.sort_by(|a, b| {
                let ah = &hosts[host_index(&a.id, &hosts)];
                let bh = &hosts[host_index(&b.id, &hosts)];
                host_score(ah).total_cmp(&host_score(bh))
                    .then_with(|| (worker_used(&a.id, &counts) as f64 / a.max_jobs as f64)
                        .total_cmp(&(worker_used(&b.id, &counts) as f64 / b.max_jobs as f64)))
                    .then_with(|| a.id.cmp(&b.id))
            });
            for worker in candidates {
                let index = host_index(&worker.id, &hosts);
                let preparing = statuses.iter().any(|s| s.worker_id == worker.id
                    && matches!(s.state.as_str(), "pending" | "preparing" | "unknown"));
                if let Some(blocked) = &hosts[index].wait_reason {
                    if hosts[index].cpu_blocked {
                        note(HostCpuLimit, blocked.clone());
                    } else if preparing {
                        note(EnvironmentPreparation, "Waiting for environment preparation or reconciliation".into());
                    } else {
                        note(NoSlots, blocked.clone());
                    }
                    continue;
                }
                let used = worker_used(&worker.id, &counts);
                if hosts[index].available_slots == 0 || used >= worker.max_jobs {
                    note(NoSlots, "Waiting for host or worker concurrency slots".into());
                    continue;
                }
                if preparing {
                    note(EnvironmentPreparation, "Waiting for environment preparation or reconciliation".into());
                    continue;
                }
                if let Some(environment) = &environment {
                    match self.status(&worker.id, environment)? {
                        Some(status) if status.state == "ready" => {}
                        Some(status) if matches!(status.state.as_str(), "failed" | "unknown") => {
                            note(EnvironmentPreparation, format!("Waiting for environment {} to become ready", environment.id));
                            continue;
                        }
                        _ => {
                            let mut status = EnvironmentStatus {
                                worker_id: worker.id.clone(), environment_id: environment.id.clone(),
                                revision: environment.revision.clone(), state: "pending".into(), error: None,
                            };
                            self.save_status(&status)?;
                            if !draining(&worker.id, &counts) {
                                self.dispatch_prepare(worker, &mut status, environment.clone())?;
                                reserve_host(&mut hosts[index]);
                            }
                            statuses.push(status);
                            note(EnvironmentPreparation, format!("Waiting for environment {} preparation", environment.id));
                            break;
                        }
                    }
                }
                let queued = &mut jobs[job_index];
                let mut job = self.job(&queued.id)?.context("queued job disappeared")?;
                job.state = "waiting".into();
                job.wait_reason = Some("Waiting for worker admission".into());
                job.wait_reason_code = Some(WorkerStart.as_str().into());
                job.worker_id = Some(worker.id.clone());
                job.updated_at = now();
                self.save_job(&job)?;
                queued.state = job.state.clone();
                // A lost delivery remains an unknown attempt; never retry it on another host.
                // Follow-ups stay on the Hub; the worker needs only this job.
                let mut sent = job.clone();
                sent.spec.then.clear();
                if self.sessions[&worker.id].tx.send(HubMessage::Run {
                    job: Box::new(sent), environment: environment.clone(),
                }).is_err() {
                    job.state = "unknown".into();
                    job.error = Some("worker connection lost during assignment".into());
                    job.wait_reason = None;
                    job.wait_reason_code = None;
                    self.save_job(&job)?;
                }
                *counts.entry(worker.id.clone()).or_default() += 1;
                reserve_host(&mut hosts[index]);
                break;
            }
            let job = &mut jobs[job_index];
            let (code, text) = reason;
            let code = code.as_str();
            if job.state == "queued" && (job.wait_reason.as_deref() != Some(&text)
                || job.wait_reason_code.as_deref() != Some(code)) {
                self.db.execute(
                    "UPDATE jobs SET data=json_set(data,'$.wait_reason',?2,'$.wait_reason_code',?3) WHERE id=?1",
                    params![job.id, text, code],
                )?;
            }
        }
        // Failed setup is actionable; only an explicit prepare call can retry that revision.
        for job in jobs.into_iter().filter(|job| job.state == "queued") {
            let Some(environment) = self.job_environment(&job.id)? else {
                continue;
            };
            let candidates: Vec<_> = workers
                .iter()
                .filter(|w| candidate(w, &job.spec, Some(&environment)).is_empty())
                .collect();
            if !candidates.is_empty()
                && candidates.iter().all(|w| {
                    self.status(&w.id, &environment)
                        .ok()
                        .flatten()
                        .is_some_and(|s| s.state == "failed")
                })
            {
                let error = format!(
                    "environment {} revision {} preparation failed; inspect status and explicitly prepare to retry",
                    environment.id, environment.revision
                );
                self.db.execute("UPDATE jobs SET data=json_set(data,'$.state','failed','$.error',?2,'$.wait_reason',NULL,'$.wait_reason_code',NULL,'$.updated_at',?3) WHERE id=?1", params![job.id, error, now() as i64])?;
            }
        }
        Ok(())
    }
    fn dispatch_prepare(&mut self, worker: &WorkerInfo, status: &mut EnvironmentStatus, environment: Environment) -> Result<()> {
        status.state = "preparing".into();
        self.save_status(status)?;
        // Persist before delivery: interrupted setup is never silently rerun.
        if self.sessions[&worker.id].tx.send(HubMessage::Prepare { environment }).is_err() {
            status.state = "unknown".into();
            status.error = Some("worker connection lost before preparation acknowledgement".into());
            self.save_status(status)?;
        }
        Ok(())
    }
    fn environment_revision(&self, id: &str, revision: &str) -> Result<Option<Environment>> {
        // A deleted id has no catalogue entry and no job can use it again, so stale worker statuses
        // and replayed logs are rejected here before the job-history scan below.
        if self.environment(id)?.is_none() {
            return Ok(None);
        }
        let stored: Option<String> = self
            .db
            .query_row(
                "SELECT data FROM environment_revisions WHERE id=?1 AND revision=?2",
                params![id, revision],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(stored) = stored {
            return Ok(Some(serde_json::from_str(&stored)?));
        }
        if let Some(environment) = self.environment(id)?
            && environment.revision == revision
        {
            return Ok(Some(environment));
        }
        let mut statement = self.db.prepare(
            "SELECT environment FROM jobs WHERE environment IS NOT NULL ORDER BY rowid DESC",
        )?;
        for row in statement.query_map([], |r| r.get::<_, String>(0))? {
            let environment: Environment = serde_json::from_str(&row?)?;
            if environment.id == id && environment.revision == revision {
                return Ok(Some(environment));
            }
        }
        Ok(None)
    }
    fn assigned(&self, worker: &str, job_id: &str, attempt: &str) -> Result<Job> {
        let job = self.job(job_id)?.context("unknown job")?;
        if job.worker_id.as_deref() != Some(worker) || job.attempt_id != attempt {
            bail!("worker/attempt does not own job")
        }
        Ok(job)
    }
    fn assignment_state(&self, worker: &str, job_id: &str, attempt: &str) -> Result<Option<String>> {
        Ok(self.db.query_row(
            "SELECT json_extract(data,'$.state') FROM jobs WHERE id=?1 AND json_extract(data,'$.worker_id')=?2 AND json_extract(data,'$.attempt_id')=?3",
            params![job_id, worker, attempt], |r| r.get(0),
        ).optional()?)
    }
    fn report_state(&self, worker: &str, job_id: &str, attempt: &str) -> Result<Option<String>> {
        let assignment = self.assignment_state(worker, job_id, attempt)?;
        if assignment.is_none() && self.db.query_row(
            "SELECT EXISTS(SELECT 1 FROM jobs WHERE id=?1)", [job_id], |row| row.get::<_, bool>(0),
        )? {
            bail!("worker/attempt does not own job");
        }
        Ok(assignment)
    }
    /// Queues `spec.then` with the parent's results as inputs. A follow-up that cannot be
    /// submitted is recorded on the parent instead of failing the worker's report.
    fn submit_followups(&mut self, parent_id: &str, results: &[FileEntry]) -> Result<()> {
        let parent = self.job(parent_id)?.context("unknown job")?;
        let mut ids = vec![];
        let mut errors = vec![];
        for mut spec in parent.spec.then {
            // A result replaces an input at the same path; inputs that clash as file/directory go.
            let clashes = |path: &str| results.iter().any(|r| {
                r.path == path || path.starts_with(&format!("{}/", r.path)) || r.path.starts_with(&format!("{path}/"))
            });
            spec.inputs.retain(|input| !clashes(&input.path));
            spec.inputs.extend(results.iter().cloned());
            match self.insert_job(spec, parent.submitted_by.clone(), None) {
                Ok(job) => {
                    self.db.execute("UPDATE jobs SET data=json_set(data,'$.parent',?2) WHERE id=?1", params![job.id, parent_id])?;
                    ids.push(job.id);
                }
                Err(ApiError(_, error)) => errors.push(error),
            }
        }
        self.db.execute("UPDATE jobs SET data=json_set(data,'$.followups',json(?2),'$.followup_error',?3) WHERE id=?1",
            params![parent_id, encode(&ids)?, (!errors.is_empty()).then(|| errors.join("; "))])?;
        Ok(())
    }
    fn report(&mut self, worker: &str, report: AttemptReport) -> Result<()> {
        let Some(state) = self.report_state(worker, &report.job_id, &report.attempt_id)? else {
            return Ok(());
        };
        if job_is_terminal(&state) {
            return Ok(());
        }
        if !active(&state) {
            bail!("job is not assigned")
        }
        if report.state == "unknown" {
            let error = report.error.unwrap_or_else(|| "worker cannot establish the attempt outcome; no automatic retry".into());
            self.db.execute("UPDATE jobs SET data=json_set(data,'$.state','unknown','$.wait_reason',NULL,'$.wait_reason_code',NULL,'$.error',?2,'$.updated_at',?3) WHERE id=?1",
                params![report.job_id, error, now() as i64])?;
        } else if matches!(report.state.as_str(), "running" | "assigned" | "cancelling") {
            let state = if self.cancel_requested(&report.job_id)? { "cancelling" }
                else if report.state == "assigned" { "waiting" } else { "running" };
            self.db.execute("UPDATE jobs SET data=json_set(data,'$.state',?2,'$.error',NULL,'$.wait_reason',CASE WHEN ?2='waiting' THEN COALESCE(json_extract(data,'$.wait_reason'),'Waiting for worker admission') ELSE NULL END,
                '$.wait_reason_code',CASE WHEN ?2='waiting' THEN ?4 ELSE NULL END,'$.updated_at',?3) WHERE id=?1",
                params![report.job_id, state, now() as i64, WaitReasonCode::WorkerStart.as_str()])?;
        } else if job_is_terminal(&report.state) {
            let mut state = report.state;
            let mut error = report.error;
            let mut results = report.results;
            if state == "succeeded" && report.exit_code != Some(0) {
                state = "failed".into();
                error = Some("worker reported success without exit code 0".into());
            }
            match self.validate_files(&results) {
                Ok(()) => {
                    let outputs: Vec<String> = self.one("SELECT COALESCE(json_extract(data,'$.spec.outputs'),'[]') FROM jobs WHERE id=?1", &report.job_id)?.context("unknown job")?;
                    if !results.iter().all(|file| outputs.iter().any(|output| {
                        file.path == *output || file.path.starts_with(&format!("{output}/"))
                    })) {
                        state = "failed".into();
                        error = Some("worker returned a result outside declared outputs".into());
                        results.clear();
                    }
                }
                Err(invalid) => {
                    state = "failed".into();
                    error = Some(format!("invalid result manifest: {invalid:#}"));
                    results.clear();
                }
            }
            self.db.execute("UPDATE jobs SET data=json_set(data,'$.state',?2,'$.wait_reason',NULL,'$.wait_reason_code',NULL,'$.exit_code',?3,'$.error',?4,'$.results',json(?5),'$.updated_at',?6) WHERE id=?1",
                params![report.job_id, state, report.exit_code, error, encode(&results)?, now() as i64])?;
            if state == "succeeded" {
                self.submit_followups(&report.job_id, &results)?;
            }
        } else {
            bail!("unsupported attempt report state")
        }
        Ok(())
    }

    fn receive_status(&mut self, worker: &str, status: EnvironmentStatus) -> Result<()> {
        if status.worker_id != worker {
            bail!("environment status belongs to a different worker")
        }
        identifier(&status.environment_id)?;
        identifier(&status.revision)?;
        if status.state == "evicted" {
            // The worker reclaimed the revision's disk space; the next job prepares it again.
            self.db.execute(
                "DELETE FROM environment_status WHERE worker=?1 AND environment=?2 AND revision=?3",
                params![worker, status.environment_id, status.revision],
            )?;
            return Ok(());
        }
        if !matches!(status.state.as_str(), "ready" | "failed" | "preparing") {
            bail!("invalid worker environment state")
        }
        if self
            .environment_revision(&status.environment_id, &status.revision)?
            .is_none()
        {
            bail!("unknown environment revision")
        }
        self.save_status(&status)
    }
    #[allow(clippy::too_many_arguments)]
    fn connect(
        &mut self,
        id: String,
        mut capabilities: Capabilities,
        max_jobs: usize,
        attempts: Vec<AttemptReport>,
        environments: Vec<EnvironmentStatus>,
        version: String,
        tx: mpsc::UnboundedSender<HubMessage>,
        principal: &Principal,
        incremental: bool,
    ) -> Result<Uuid> {
        identifier(&id)?;
        match principal.role {
            Role::Requester => bail!("requester tokens cannot connect workers"),
            Role::Worker if principal.worker_id.as_deref() != Some(id.as_str()) => bail!(
                "worker token is bound to worker {}",
                principal.worker_id.as_deref().unwrap_or("(none)")
            ),
            _ => {}
        }
        // The token was valid at the upgrade; re-check under the lock in case it was revoked
        // while the hello was pending.
        if let Some(token) = &principal.token_id
            && !self.tokens.values().any(|active| &active.id == token)
        {
            bail!("token was revoked")
        }
        if max_jobs == 0 || max_jobs > 256 {
            bail!("max_jobs must be between 1 and 256")
        }
        if !matches!(capabilities.os.as_str(), "linux" | "macos" | "windows") {
            bail!("unsupported worker OS")
        }
        capabilities.arch = normalize_arch(&capabilities.arch);
        if !matches!(capabilities.arch.as_str(), "x86_64" | "aarch64") {
            bail!("unsupported worker architecture")
        }
        self.cpu_samples.remove(&id);
        let session = Uuid::new_v4();
        let previous = self.one::<WorkerInfo>("SELECT data FROM workers WHERE id=?1", &id)?;
        let updating = previous.as_ref().and_then(|worker| worker.updating.clone())
            .filter(|target| version != target.trim_start_matches('v'));
        let update_error = previous.as_ref()
            .filter(|worker| worker.version == version)
            .and_then(|worker| worker.update_error.clone());
        let mut settings = match previous {
            Some(worker) => self.worker_settings(&worker)?,
            None => WorkerSettings::default(),
        };
        settings.capacity = max_jobs;
        self.save_worker_settings(&id, &settings)?;
        let missing = if incremental {
            self.worker_attempts(&id)?
        } else { BTreeSet::new() };
        self.sessions.insert(
            id.clone(),
            Session {
                id: session,
                gpu: None,
                tx,
                token: principal.token_id.clone(),
                reconciling: incremental,
                missing,
            },
        );
        self.save_worker(&WorkerInfo {
            id: id.clone(),
            capabilities,
            max_jobs: settings.max_jobs.unwrap_or(max_jobs).min(max_jobs),
            paused: settings.paused,
            online: true,
            last_seen: now(),
            gpu_percent: None,
            version,
            updating,
            update_error,
        })?;
        let reported: BTreeSet<_> = attempts
            .iter()
            .map(|report| (report.job_id.clone(), report.attempt_id.clone()))
            .collect();
        for report in attempts {
            if let Err(error) = self.report(&id, report) {
                eprintln!("ignored worker reconciliation report: {error:#}");
            }
        }
        for (job_id, attempt_id) in self.worker_attempts(&id)? {
            if !incremental && !reported.contains(&(job_id.clone(), attempt_id.clone())) {
                self.db.execute(
                    "UPDATE jobs SET data=json_set(data,'$.state','unknown','$.wait_reason',NULL,'$.wait_reason_code',NULL,'$.error',?2,'$.updated_at',?3) WHERE id=?1",
                    params![job_id, "worker did not report this attempt; cancel explicitly before retrying", now() as i64],
                )?;
            }
            if self.cancel_requested(&job_id)? {
                let _ = self.sessions[&id].tx.send(HubMessage::Cancel { job_id, attempt_id });
            }
        }
        for status in environments { self.reconcile_status(&id, status)?; }
        self.schedule()?;
        Ok(session)
    }
    fn reconcile_status(&mut self, worker: &str, status: EnvironmentStatus) -> Result<()> {
            if let Some(environment) =
                self.environment_revision(&status.environment_id, &status.revision)?
                && self
                    .status(worker, &environment)?
                    .is_some_and(|current| current.state == "pending")
                && matches!(status.state.as_str(), "ready" | "failed")
            {
                // A reconnect may replay the previous result after a new explicit prepare was queued.
                return Ok(());
            }
            if let Err(error) = self.receive_status(worker, status) {
                eprintln!("ignored environment reconciliation status: {error:#}");
            }
        Ok(())
    }
    fn receive(&mut self, worker: &str, session: Uuid, message: WorkerMessage) -> Result<()> {
        if self.sessions.get(worker).is_none_or(|s| s.id != session) {
            bail!("superseded worker connection")
        }
        if let Some(mut info) =
            self.one::<WorkerInfo>("SELECT data FROM workers WHERE id=?1", worker)?
        {
            info.last_seen = now();
            self.save_worker(&info)?;
        }
        // Logs never change scheduling; skipping `schedule` keeps reconnect log replay linear.
        let reschedule = !matches!(message, WorkerMessage::Log { .. } | WorkerMessage::Inventory { .. });
        match message {
            WorkerMessage::Hello { .. } => bail!("hello already received"),
            WorkerMessage::Metadata { .. } => bail!("nested metadata is not allowed"),
            WorkerMessage::Inventory { job_id, attempt_id, state: reported_state } => {
                if matches!(reported_state.as_str(), "assigned" | "waiting" | "running" | "cancelling" | "unknown")
                    && self.assignment_state(worker, &job_id, &attempt_id)?.is_some() {
                    self.report(worker, AttemptReport { job_id: job_id.clone(), attempt_id: attempt_id.clone(), state: reported_state, exit_code: None, error: None, results: vec![] })?;
                }
                let (done, discard) = if let Some(environment) = job_id.strip_prefix("environment:") {
                    let (id, revision) = environment.split_once(':').context("invalid environment log ID")?;
                    identifier(id)?;
                    identifier(revision)?;
                    anyhow::ensure!(attempt_id == format!("environment:{worker}:{id}:{revision}"), "environment log ownership mismatch");
                    (false, self.environment_revision(id, revision)?.is_none())
                } else {
                    match self.assignment_state(worker, &job_id, &attempt_id)? {
                        Some(state) => (job_is_terminal(&state), false),
                        _ => (true, true), // Locally retained history may outlive an explicit Hub deletion/retry.
                    }
                };
                let session = self.sessions.get_mut(worker).unwrap();
                anyhow::ensure!(session.reconciling, "inventory already completed");
                session.missing.remove(&(job_id.clone(), attempt_id.clone()));
                // Only a contiguous prefix is safe when upgrading from legacy out-of-order replay.
                let mut after = 0u64;
                let mut statement = self.db.prepare("SELECT seq FROM logs WHERE job=?1 AND attempt=?2 ORDER BY seq")?;
                for seq in statement.query_map(params![job_id, attempt_id], |r| r.get::<_, u64>(0))? {
                    let seq = seq?;
                    if seq != after + 1 { break; }
                    after = seq;
                }
                session.tx.send(HubMessage::Resume { job_id, attempt_id, after, terminal: done, discard })?;
            }
            WorkerMessage::Ready => {
                let session = self.sessions.get_mut(worker).unwrap();
                anyhow::ensure!(session.reconciling, "inventory already completed");
                session.reconciling = false;
                let missing = std::mem::take(&mut session.missing);
                session.tx.send(HubMessage::Ready)?;
                for (id, attempt) in missing {
                    if self.report_state(worker, &id, &attempt)?.is_some_and(|state| active(&state)) {
                        self.db.execute("UPDATE jobs SET data=json_set(data,'$.state','unknown','$.wait_reason',NULL,'$.wait_reason_code',NULL,'$.error',?2,'$.updated_at',?3) WHERE id=?1",
                            params![id, "worker did not report this attempt; cancel explicitly before retrying", now() as i64])?;
                    }
                }
            }
            WorkerMessage::Started { job_id, attempt_id } => {
                if self.report_state(worker, &job_id, &attempt_id)?.is_some_and(|state| active(&state)) {
                    let state = if self.cancel_requested(&job_id)? {
                        "cancelling"
                    } else {
                        "running"
                    };
                    self.db.execute("UPDATE jobs SET data=json_set(data,'$.state',?2,'$.error',NULL,'$.wait_reason',NULL,'$.wait_reason_code',NULL,'$.updated_at',?3,'$.started_at',?3,'$.last_output_at',NULL) WHERE id=?1",
                        params![job_id, state, now() as i64])?;
                }
            }
            WorkerMessage::Waiting { job_id, attempt_id, reason } => {
                anyhow::ensure!(reason.len() <= 128, "waiting reason is too long");
                if self.report_state(worker, &job_id, &attempt_id)?.is_none() {
                    return Ok(());
                }
                self.db.execute("UPDATE jobs SET data=json_set(data,'$.state','waiting','$.wait_reason',?2,'$.wait_reason_code',?4,'$.updated_at',?3) WHERE id=?1 AND json_extract(data,'$.state') IN ('assigned','waiting') AND json_extract(data,'$.started_at') IS NULL",
                    params![job_id, reason, now() as i64, WaitReasonCode::WorkerStart.as_str()])?;
            }
            WorkerMessage::Log { entry } => {
                let is_job = if let Some(environment) = entry.job_id.strip_prefix("environment:") {
                    let (id, revision) = environment
                        .split_once(':')
                        .context("invalid environment log ID")?;
                    identifier(id)?;
                    identifier(revision)?;
                    // Workers replay preparation logs on every reconnect; rejecting a deleted
                    // environment's log would drop the connection and loop forever.
                    if self.environment(id)?.is_none() {
                        return Ok(());
                    }
                    let environment = self
                        .environment_revision(id, revision)?
                        .context("unknown environment log revision")?;
                    if self.status(worker, &environment)?.is_none() {
                        bail!("worker has no preparation for this environment")
                    }
                    let stable = format!("environment:{worker}:{id}:{revision}");
                    if entry.attempt_id != stable && Uuid::parse_str(&entry.attempt_id).is_err() {
                        bail!("invalid preparation log attempt")
                    }
                    false
                } else {
                    if self.report_state(worker, &entry.job_id, &entry.attempt_id)?.is_none() {
                        return Ok(());
                    }
                    true
                };
                if entry.seq > i64::MAX as u64
                    || !matches!(entry.stream.as_str(), "stdout" | "stderr" | "system")
                    || entry.text.len() > 1024 * 1024
                {
                    bail!("invalid log entry")
                }
                let inserted = self.db.execute(
                    "INSERT OR IGNORE INTO logs(job,attempt,seq,data) VALUES(?1,?2,?3,?4)",
                    params![
                        entry.job_id,
                        entry.attempt_id,
                        entry.seq as i64,
                        encode(&entry)?
                    ],
                )? == 1;
                // Throttled so streaming output does not rewrite the job on every chunk; replays are skipped.
                if is_job && inserted && entry.stream != "system" {
                    let at = now();
                    self.db.execute("UPDATE jobs SET data=json_set(data,'$.last_output_at',?2) WHERE id=?1 AND json_extract(data,'$.state') IN ('assigned','waiting','running','cancelling','unknown') AND (json_extract(data,'$.last_output_at') IS NULL OR json_extract(data,'$.last_output_at')<=?3)",
                        params![entry.job_id, at as i64, at.saturating_sub(5) as i64])?;
                }
            }
            WorkerMessage::Finished { report } => self.report(worker, report)?,
            WorkerMessage::Environment { status } => {
                if self.sessions[worker].reconciling { self.reconcile_status(worker, status)?; }
                else { self.receive_status(worker, status)?; }
            },
            WorkerMessage::Heartbeat => {}
            WorkerMessage::Metrics { metrics: m } => {
                let at = now() as i64;
                let gpu = m.gpu_percent.filter(|v| (0.0..=100.0).contains(v));
                self.sessions.get_mut(worker).unwrap().gpu = gpu.map(|v| (at as u64, v));
                self.cpu_samples.insert(worker.into(), CpuObservation {
                    at: at as u64,
                    percent: (m.cpu_valid == Some(true) && m.cpu_percent.is_finite() && (0.0..=100.0).contains(&m.cpu_percent)).then_some(m.cpu_percent),
                });
                self.db.execute(
                    "INSERT OR REPLACE INTO metrics(worker,at,cpu,memory_used,memory_total,load,disk,disk_used,disk_total,gpu) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)",
                    params![worker, at, m.cpu_percent, m.memory_used as i64, m.memory_total as i64, m.load, m.disk_percent, m.disk_used as i64, m.disk_total as i64, gpu],
                )?;
                self.db.execute(
                    "DELETE FROM metrics WHERE worker=?1 AND at<?2",
                    params![worker, at - METRICS_RETENTION as i64],
                )?;
            }
            WorkerMessage::UpdateFailed { error } => {
                if let Some(mut info) = self.one::<WorkerInfo>("SELECT data FROM workers WHERE id=?1", worker)? {
                    info.updating = None;
                    info.update_error = Some(error);
                    self.save_worker(&info)?;
                }
            }
        }
        if reschedule {
            self.schedule()?;
        }
        Ok(())
    }
    fn disconnect(&mut self, worker: &str, session: Uuid) -> Result<()> {
        if self.sessions.get(worker).is_none_or(|s| s.id != session) {
            return Ok(());
        }
        self.sessions.remove(worker);
        if let Some(mut info) =
            self.one::<WorkerInfo>("SELECT data FROM workers WHERE id=?1", worker)?
        {
            info.online = false;
            info.last_seen = now();
            self.save_worker(&info)?;
        }
        self.db.execute(
            "UPDATE jobs SET data=json_set(data,'$.state','unknown','$.wait_reason',NULL,'$.wait_reason_code',NULL,'$.error',?2,'$.updated_at',?3)
             WHERE json_extract(data,'$.worker_id')=?1 AND json_extract(data,'$.state') IN ('assigned','waiting','running','cancelling','unknown')",
            params![worker, "worker disconnected; awaiting reconciliation, no automatic retry", now() as i64],
        )?;
        for mut status in self.statuses()? {
            if status.worker_id == worker && status.state == "preparing" {
                status.state = "unknown".into();
                status.error = Some(
                    "worker disconnected during preparation; reconnect or explicitly prepare again"
                        .into(),
                );
                self.save_status(&status)?;
            }
        }
        self.schedule()
    }
}

fn host_score(host: &HostInfo) -> f64 {
    (host.occupied as f64 / host.config.max_jobs as f64).max(host.cpu_percent.unwrap_or_default() / 100.0)
}
fn reserve_host(host: &mut HostInfo) {
    host.occupied += 1;
    host.available_slots = host.available_slots.saturating_sub(1);
    if host.available_slots == 0 {
        host.schedulable = false;
        host.wait_reason = Some("Waiting for host concurrency slots".into());
    }
}
fn candidate(
    worker: &WorkerInfo,
    spec: &JobSpec,
    environment: Option<&Environment>,
) -> Vec<String> {
    let container = spec
        .container
        .as_ref()
        .or(environment.and_then(|environment| environment.image.as_ref()));
    let mut capabilities = worker.capabilities.clone();
    let mut reasons = vec![];
    if spec
        .requirements
        .worker
        .as_ref()
        .is_some_and(|id| id != &worker.id)
    {
        reasons.push("not the requested worker".into());
    }
    if container.is_some() {
        if !capabilities
            .runtimes
            .iter()
            .any(|runtime| matches!(runtime.as_str(), "docker" | "podman"))
        {
            reasons.push("no usable Docker/Podman runtime".into());
        }
        let native_os = capabilities.os.clone();
        capabilities.os = "linux".into();
        if native_os != "linux" {
            // Desktop runtimes execute in a VM; host CPU feature probes are not VM evidence.
            capabilities.cpu_features.clear();
        }
        capabilities.abi.clear();
        capabilities.tools.clear();
        capabilities
            .gpu
            .retain(|gpu| native_os == "linux" && matches!(gpu.as_str(), "cuda" | "rocm"));
        if let Some(environment) = environment {
            capabilities.abi = environment.requirements.abi.clone().unwrap_or_default();
            capabilities.tools = environment.requirements.tools.clone();
        }
    } else if let Some(environment) = environment {
        capabilities
            .tools
            .extend(environment.requirements.tools.clone());
    }
    if let Some(target) =
        environment.and_then(|environment| environment.requirements.build_target.as_ref())
    {
        // A recipe declares the target; the worker must link a probe before publishing ready.
        capabilities
            .tools
            .insert(format!("target:{target}"), "ready".into());
    }
    if let Some(environment) = environment {
        let mut requirements = environment.requirements.clone();
        // Tools are installed/verified during preparation; OS, CPU and native ABI cannot be claimed by a recipe.
        requirements.tools.clear();
        reasons.extend(
            capabilities
                .mismatch(&requirements)
                .into_iter()
                .map(|reason| format!("environment: {reason}")),
        );
    }
    reasons.extend(capabilities.mismatch(&spec.requirements));
    // Routing only: the worker enforces its policy again before running anything.
    if let Some(policy) = &worker.capabilities.policy
        && let Err(reason) = policy.check_job(spec, environment)
    {
        reasons.push(reason);
    }
    if let Some(target) = &spec.requirements.build_target
        && capabilities
            .tools
            .get(&format!("target:{target}"))
            .is_none_or(|state| state != "ready")
    {
        reasons.push(format!(
            "build target {target} has no verified compiler/linker probe"
        ));
    }
    reasons
}
fn incompatibilities(
    workers: &[WorkerInfo],
    spec: &JobSpec,
    environment: Option<&Environment>,
) -> Vec<String> {
    workers
        .iter()
        .filter_map(|worker| {
            let reasons = candidate(worker, spec, environment);
            (!reasons.is_empty()).then(|| format!("{}: {}", worker.id, reasons.join(", ")))
        })
        .collect()
}

/// Restarts a stored file's retention: a job is about to use it, but no job row names it yet.
fn keep_blob(path: &std::path::Path, metadata: &std::fs::Metadata) -> std::io::Result<()> {
    let now = SystemTime::now();
    // A day of slack avoids rewriting timestamps on every submission of the same project.
    if now.duration_since(metadata.modified()?).is_ok_and(|age| age > Duration::from_secs(24 * 60 * 60)) {
        std::fs::File::options().write(true).open(path)?.set_modified(now)?;
    }
    Ok(())
}
fn store_blob(file: tempfile::NamedTempFile, path: &std::path::Path) -> std::io::Result<()> {
    match file.persist_noclobber(path) {
        Err(error) if error.error.kind() == std::io::ErrorKind::AlreadyExists => keep_blob(path, &std::fs::metadata(path)?),
        result => result.map(drop).map_err(|error| error.error),
    }
}
/// A separate connection, so that reading gigabytes of job rows does not block the Hub.
fn read_only_db(state: &Shared) -> Result<Connection> {
    let path = state.lock().map_err(|_| anyhow::anyhow!("hub store unavailable"))?.blobs.with_file_name("hub.sqlite");
    let db = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    db.busy_timeout(Duration::from_secs(5))?;
    Ok(db)
}
/// Deletes the records and logs of jobs that finished before `cutoff`.
fn expire_jobs(state: &Shared, cutoff: SystemTime) -> Result<usize> {
    let since = cutoff.duration_since(SystemTime::UNIX_EPOCH)?.as_secs() as i64;
    let ids = read_only_db(state)?
        .prepare("SELECT id FROM jobs WHERE json_extract(data,'$.updated_at')<?1 AND json_extract(data,'$.state') IN ('succeeded','failed','cancelled')")?
        .query_map([since], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut deleted = 0;
    for id in ids {
        // One short transaction per job keeps the Hub responsive.
        match state.lock().map_err(|_| anyhow::anyhow!("hub store unavailable"))?.delete_job(&id) {
            Ok(()) => deleted += 1,
            Err(ApiError(StatusCode::CONFLICT, _)) => {} // Retried since the query.
            Err(error) => bail!("delete job {id}: {}", error.1),
        }
    }
    Ok(deleted)
}
/// Deletes files older than `cutoff` that no unfinished job, or job updated since then, refers to.
fn expire_blobs(state: &Shared, cutoff: SystemTime) -> Result<(usize, u64)> {
    let blobs = state.lock().map_err(|_| anyhow::anyhow!("hub store unavailable"))?.blobs.clone();
    let mut expired = std::collections::HashSet::new();
    for entry in std::fs::read_dir(&blobs)? {
        let entry = entry?;
        // An upload may rename its temporary file while the directory is being read.
        let Ok(metadata) = entry.metadata() else { continue };
        if metadata.is_file() && metadata.modified()? < cutoff && let Ok(name) = entry.file_name().into_string() {
            expired.insert(name);
        }
    }
    let db = read_only_db(state)?;
    let live = "(json_extract(jobs.data,'$.updated_at')>=?1 OR json_extract(jobs.data,'$.state') NOT IN ('succeeded','failed','cancelled'))";
    let since = cutoff.duration_since(SystemTime::UNIX_EPOCH)?.as_secs() as i64;
    for query in [
        format!("SELECT data FROM jobs WHERE {live}"),
        format!("SELECT job_inputs.data FROM job_inputs JOIN jobs ON id=job WHERE {live}"),
    ] {
        let mut statement = db.prepare(&query)?;
        let mut rows = statement.query([since])?;
        while let Some(row) = rows.next()? {
            // Any 64-digit hex string counts as a reference, wherever a job row holds it.
            for word in row.get_ref(0)?.as_str()?.split(|c: char| !c.is_ascii_hexdigit()) {
                if word.len() == 64 { expired.remove(word); }
            }
        }
    }
    let (mut files, mut bytes) = (0, 0);
    for name in expired {
        let path = blobs.join(name);
        // Submissions call `keep_blob` under this lock, so a file they just claimed is seen here.
        let _store = state.lock().map_err(|_| anyhow::anyhow!("hub store unavailable"))?;
        let Ok(metadata) = std::fs::metadata(&path) else { continue };
        if metadata.modified()? < cutoff {
            std::fs::remove_file(&path)?;
            files += 1;
            bytes += metadata.len();
        }
    }
    Ok((files, bytes))
}

pub async fn run(listen: String, data_dir: PathBuf, token_file: PathBuf) -> Result<()> {
    let token = crate::client::read_token(&token_file)?;
    let state = Arc::new(Mutex::new(Store::open(data_dir, token)?));
    let app = router(state.clone());
    let listener = tokio::net::TcpListener::bind(&listen).await?;
    eprintln!("YLCC hub listening on {listen}");
    let scheduler = state.clone();
    let task = tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(15));
        loop {
            tick.tick().await;
            if let Ok(mut store) = scheduler.lock()
                && let Err(error) = store.schedule() { eprintln!("hub scheduler: {error:#}"); }
        }
    });
    let cleaner = state.clone();
    let cleanup = tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(24 * 60 * 60));
        loop {
            tick.tick().await;
            let state = cleaner.clone();
            match tokio::task::spawn_blocking(move || {
                let cutoff = SystemTime::now() - JOB_RETENTION;
                let jobs = expire_jobs(&state, cutoff)?;
                expire_blobs(&state, cutoff).map(|(files, bytes)| (jobs, files, bytes))
            }).await {
                Ok(Ok((jobs, files, bytes))) => eprintln!("hub cleanup: removed {jobs} expired jobs and {files} files, {} MiB", bytes >> 20),
                Ok(Err(error)) => eprintln!("hub cleanup: {error:#}"),
                Err(error) => eprintln!("hub cleanup: {error}"),
            }
        }
    });
    let result = axum::serve(listener, app)
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await;
    task.abort();
    cleanup.abort();
    result?;
    Ok(())
}
fn router(state: Shared) -> Router {
    let limits = state.lock().unwrap().limits;
    // Session exchange authenticates the original password or the refresh cookie plus its
    // browser nonce. Every other /v1 route belongs to exactly one Bearer role group.
    let admin = Router::new()
        .route("/v1/hosts/{id}", put(hosts::set_host).delete(hosts::delete_host))
        .route("/v1/workers/{id}", axum::routing::delete(delete_worker))
        .route("/v1/workers/{id}/control", post(control_worker))
        .route("/v1/workers/{id}/update", post(update_worker))
        .route("/v1/releases/latest", get(latest_release))
        .route("/v1/environments/{id}", axum::routing::delete(delete_environment))
        .route("/v1/tokens", get(tokens).post(create_token))
        .route("/v1/jobs/{id}", axum::routing::delete(delete_job))
        .route("/v1/tokens/{id}", axum::routing::delete(revoke_token))
        .route("/v1/dashboard-password", get(get_dashboard_password).post(set_dashboard_password).delete(delete_dashboard_password))
        .route("/v1/audit", get(audit))
        .route_layer(middleware::from_fn_with_state(state.clone(), admin_only));
    let requester = Router::new()
        .route("/v1/hosts", get(hosts::hosts))
        .route("/v1/workers", get(workers))
        .route("/v1/workers/{id}/metrics", get(worker_metrics))
        .route("/v1/blobs/missing", post(missing_blobs))
        .route("/v1/jobs", post(submit).get(jobs))
        .route(IDEMPOTENT_JOBS_PATH, post(submit_idempotent))
        .route("/v1/jobs/summary", get(job_summaries))
        .route("/v1/jobs/{id}", get(job))
        .route("/v1/jobs/{id}/logs", get(logs))
        .route("/v1/jobs/{id}/cancel", post(cancel))
        .route("/v1/jobs/{id}/priority", post(set_priority))
        .route(
            "/v1/environments",
            get(environments).post(upsert_environment),
        )
        .route("/v1/environments/status", get(statuses))
        .route("/v1/environments/{id}/prepare", post(prepare))
        .route("/v1/environments/{id}/logs", get(environment_logs))
        .route_layer(middleware::from_fn_with_state(state.clone(), requester_only));
    let blobs = Router::new()
        .route("/v1/blobs/{hash}", put(put_blob).get(get_blob))
        .route("/v1/whoami", get(whoami))
        .route_layer(middleware::from_fn_with_state(state.clone(), any_role));
    let worker = Router::new()
        .route("/v1/worker/ws", get(worker_socket))
        .route_layer(middleware::from_fn_with_state(state.clone(), worker_only));
    let protected = admin.merge(requester).merge(blobs).merge(worker);
    Router::new()
        .route("/", get(dashboard_index))
        .route("/{*path}", get(dashboard_asset))
        .route(
            "/health",
            get(move || async move {
                Json(serde_json::json!({
                    "status":"ok",
                    "version":crate::VERSION,
                    "transfer_limits":limits,
                    "capabilities":["host_scheduling", "job_priority", "worker_control", "scoped_tokens", "audit_log", "command_policy", "job_worker", "worker_metrics", "incremental_reconnect", "worker_updates", IDEMPOTENT_SUBMIT, FOLLOWUPS]
                }))
            }),
        )
        .merge(dashboard::routes())
        .merge(protected)
        .layer(DefaultBodyLimit::max(limits.http_json))
        .with_state(state)
}
async fn dashboard_index() -> Response {
    dashboard_asset(Path("index.html".into())).await
}
#[cfg(dashboard_assets)]
async fn dashboard_asset(Path(path): Path<String>) -> Response {
    if path == "v1" || path.starts_with("v1/") {
        return StatusCode::NOT_FOUND.into_response();
    }
    let path = if path.is_empty() { "index.html" } else { &path };
    // A client route such as `/jobs` serves index.html, and its type must follow that file.
    let (path, asset) = match DashboardAssets::get(path) {
        Some(asset) => (path, asset),
        None if !path.contains('.') && !path.starts_with("assets/") => match DashboardAssets::get("index.html") {
            Some(asset) => ("index.html", asset),
            None => return StatusCode::NOT_FOUND.into_response(),
        },
        None => return StatusCode::NOT_FOUND.into_response(),
    };
    let content_type = match path.rsplit('.').next().unwrap_or("") {
        "html" => "text/html; charset=utf-8",
        "js" => "text/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "svg" => "image/svg+xml",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        _ => "application/octet-stream",
    };
    let mut response = Response::new(Body::from(asset.data.into_owned()));
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        content_type.parse().expect("valid content type"),
    );
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        "no-cache".parse().expect("valid cache control"),
    );
    response.headers_mut().insert(
        "x-content-type-options",
        "nosniff".parse().expect("valid security header"),
    );
    response.headers_mut().insert(
        header::CONTENT_SECURITY_POLICY,
        "default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data:; font-src 'self' data:; connect-src 'self'; frame-ancestors 'none'; base-uri 'self'; form-action 'self'"
            .parse()
            .expect("valid content security policy"),
    );
    response
}
async fn admin_only(State(state): State<Shared>, request: axum::extract::Request, next: Next) -> Response {
    authorize(state, request, next, &[Role::Admin]).await
}
async fn requester_only(State(state): State<Shared>, request: axum::extract::Request, next: Next) -> Response {
    authorize(state, request, next, &[Role::Admin, Role::Requester]).await
}
async fn worker_only(State(state): State<Shared>, request: axum::extract::Request, next: Next) -> Response {
    authorize(state, request, next, &[Role::Admin, Role::Worker]).await
}
async fn any_role(State(state): State<Shared>, request: axum::extract::Request, next: Next) -> Response {
    authorize(state, request, next, &[Role::Admin, Role::Requester, Role::Worker]).await
}
/// Resolves the bearer token to a `Principal` for handlers, or answers 401 (unknown token) or
/// 403 (known token whose role cannot use this route).
async fn authorize(
    state: Shared,
    mut request: axum::extract::Request,
    next: Next,
    allowed: &[Role],
) -> Response {
    let principal = {
        let Ok(mut store) = state.lock() else {
            return ApiError(
                StatusCode::INTERNAL_SERVER_ERROR,
                "hub store unavailable".into(),
            )
            .into_response();
        };
        request
            .headers()
            .get(header::AUTHORIZATION)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.strip_prefix("Bearer "))
            .and_then(|value| {
                let principal = store.resolve(value)?;
                // A user-supplied pool token can also start with the access-token prefix.
                if request.uri().path() == "/v1/worker/ws"
                    && principal.token_id.as_deref() == Some(dashboard::PASSWORD_ID)
                    && value.starts_with(dashboard::ACCESS_PREFIX)
                {
                    return None;
                }
                Some(principal)
            })
    };
    let Some(principal) = principal else {
        return ApiError(
            StatusCode::UNAUTHORIZED,
            "valid Bearer token required".into(),
        )
        .into_response();
    };
    if !allowed.contains(&principal.role) {
        return ApiError(
            StatusCode::FORBIDDEN,
            format!("this token's role ({}) cannot use this endpoint", principal.role),
        )
        .into_response();
    }
    request.extensions_mut().insert(principal);
    next.run(request).await
}
async fn whoami(Extension(principal): Extension<Principal>) -> Json<Principal> {
    Json(principal)
}
async fn tokens(State(state): State<Shared>) -> ApiResult<Json<Vec<TokenInfo>>> {
    Ok(Json(lock(&state)?.list_tokens()?))
}
async fn create_token(
    State(state): State<Shared>,
    Extension(principal): Extension<Principal>,
    Json(request): Json<TokenRequest>,
) -> ApiResult<Json<CreatedToken>> {
    Ok(Json(lock(&state)?.create_token(request, &principal)?))
}
async fn revoke_token(
    State(state): State<Shared>,
    Extension(principal): Extension<Principal>,
    Path(id): Path<String>,
) -> ApiResult<Json<TokenInfo>> {
    Ok(Json(lock(&state)?.revoke_token(&id, &principal)?))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DashboardPasswordRequest {
    password: String,
}

async fn get_dashboard_password(
    State(state): State<Shared>,
) -> ApiResult<Json<serde_json::Value>> {
    Ok(Json(serde_json::json!({ "set": lock(&state)?.has_dashboard_password() })))
}

async fn set_dashboard_password(
    State(state): State<Shared>,
    Extension(principal): Extension<Principal>,
    Json(request): Json<DashboardPasswordRequest>,
) -> ApiResult<StatusCode> {
    lock(&state)?.set_dashboard_password(&request.password, &principal)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn delete_dashboard_password(
    State(state): State<Shared>,
    Extension(principal): Extension<Principal>,
) -> ApiResult<StatusCode> {
    lock(&state)?.delete_dashboard_password(&principal)?;
    Ok(StatusCode::NO_CONTENT)
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AuditQuery {
    limit: Option<usize>,
    before: Option<i64>,
}
async fn audit(
    State(state): State<Shared>,
    Query(query): Query<AuditQuery>,
) -> ApiResult<Json<Vec<AuditEvent>>> {
    Ok(Json(
        lock(&state)?.audit_events(query.limit.unwrap_or(200), query.before)?,
    ))
}
async fn workers(State(state): State<Shared>) -> ApiResult<Json<Vec<WorkerInfo>>> {
    let store = lock(&state)?;
    let mut workers = store.workers()?;
    let time = now();
    for worker in &mut workers {
        worker.gpu_percent = store.sessions.get(&worker.id).and_then(|s| s.gpu)
            .filter(|(at, _)| time >= *at && time - at <= 60)
            .map(|(_, percent)| percent);
    }
    Ok(Json(workers))
}
#[derive(Deserialize)]
struct MetricsQuery {
    #[serde(default = "default_metrics_range")]
    range: u64,
}
fn default_metrics_range() -> u64 {
    3600
}
async fn worker_metrics(
    State(state): State<Shared>,
    Path(id): Path<String>,
    Query(query): Query<MetricsQuery>,
) -> ApiResult<Json<Vec<WorkerMetrics>>> {
    Ok(Json(lock(&state)?.metrics(&id, query.range)?))
}
async fn delete_worker(
    State(state): State<Shared>,
    Extension(principal): Extension<Principal>,
    Path(id): Path<String>,
) -> ApiResult<StatusCode> {
    let mut guard = lock(&state)?;
    if guard.host_configs()?.iter().any(|(_, h)| h.workers.contains(&id)) {
        return Err(ApiError(StatusCode::CONFLICT, "remove this worker from its host before deleting it".into()));
    }
    // Deleting a missing worker succeeds so retries are idempotent.
    if guard.db.query_row(
        "SELECT EXISTS(SELECT 1 FROM jobs WHERE json_extract(data,'$.state') IN ('assigned','waiting','running') AND json_extract(data,'$.worker_id')=?1)",
        [&id], |r| r.get::<_, bool>(0),
    ).map_err(anyhow::Error::from)? {
        return Err(invalid("worker has active jobs; drain it first"));
    }
    guard.delete_worker(&id)?;
    guard.record(&principal, "worker.delete", &id, None);
    Ok(StatusCode::NO_CONTENT)
}

async fn control_worker(
    State(state): State<Shared>,
    Extension(principal): Extension<Principal>,
    Path(id): Path<String>,
    Json(control): Json<WorkerControl>,
) -> ApiResult<Json<WorkerInfo>> {
    let mut store = lock(&state)?;

    let detail = encode(&control)?;
    let worker = store.control_worker(&id, control)?;
    store.record(&principal, "worker.control", &id, Some(detail));
    Ok(Json(worker))
}
async fn update_worker(
    State(state): State<Shared>,
    Extension(principal): Extension<Principal>,
    Path(id): Path<String>,
    Json(request): Json<UpdateRequest>,
) -> ApiResult<Json<WorkerInfo>> {
    let mut store = lock(&state)?;
    let worker = store.start_worker_update(&id, request.version.clone())?;
    store.record(&principal, "worker.update", &id, Some(request.version));
    Ok(Json(worker))
}
async fn latest_release() -> ApiResult<Json<UpdateRequest>> {
    static CACHE: std::sync::LazyLock<tokio::sync::Mutex<Option<(Instant, String)>>> =
        std::sync::LazyLock::new(|| tokio::sync::Mutex::new(None));
    let mut cache = CACHE.lock().await;
    if let Some((_, version)) = cache.as_ref().filter(|(at, _)| at.elapsed() < Duration::from_secs(300)) {
        return Ok(Json(UpdateRequest { version: version.clone() }));
    }
    let version = crate::client::resolve_latest_release_version().await
        .map_err(|error| ApiError(StatusCode::BAD_GATEWAY, format!("cannot check the latest release: {error:#}")))?;
    *cache = Some((Instant::now(), version.clone()));
    Ok(Json(UpdateRequest { version }))
}
async fn set_priority(
    State(state): State<Shared>,
    Extension(principal): Extension<Principal>,
    Path(id): Path<String>,
    Json(request): Json<PriorityRequest>,
) -> ApiResult<Json<Job>> {
    let mut store = lock(&state)?;
    let unchanged = store.job(&id)?.is_some_and(|job| job.spec.priority == request.priority);
    let job = store.set_priority(&id, request.priority)?;
    if unchanged {
        return Ok(Json(job));
    }
    store.record(&principal, "job.priority", &id, Some(request.priority.to_string()));
    Ok(Json(job))
}
#[derive(Serialize, Deserialize)]
pub struct JobSummary {
    pub id: String,
    pub state: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stored_bytes: Option<u64>,
    command: String,
    environment: Option<String>,
    worker_id: Option<String>,
    pub created_at: u64,
    pub updated_at: u64,
    submitted_by: Option<String>,
    wait_reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    wait_reason_code: Option<String>,
}
#[derive(Default, Serialize, Deserialize)]
struct WorkerJobCounts { total: usize, active: usize }
#[derive(Default, Serialize, Deserialize)]
pub struct JobStats {
    pub states: HashMap<String, usize>,
    workers: HashMap<String, WorkerJobCounts>,
}
#[derive(Serialize, Deserialize)]
pub struct JobList {
    pub jobs: Vec<JobSummary>,
    pub total: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stats: Option<JobStats>,
}
#[derive(Deserialize, Default)]
struct JobListQuery {
    limit: Option<usize>,
    offset: Option<usize>,
    state: Option<String>,
    worker: Option<String>,
    q: Option<String>,
}
async fn job_summaries(State(state): State<Shared>, Query(query): Query<JobListQuery>) -> ApiResult<Json<JobList>> {
    if !(1..=50).contains(&query.limit.unwrap_or(50)) || query.offset.unwrap_or(0) > i64::MAX as usize {
        return Err(invalid("limit must be between 1 and 50; offset must fit a signed 64-bit integer"));
    }
    Ok(Json(lock(&state)?.job_summaries(&query)?))
}
#[derive(Deserialize, Default)]
struct JobsQuery {
    limit: Option<usize>,
    offset: Option<usize>,
}

// 느린 연결에서도 응답의 마지막 참조가 사라져야 다음 목록을 할당할 수 있다.
struct HistoryBody {
    json: Vec<u8>,
    _slot: OwnedSemaphorePermit,
}
impl AsRef<[u8]> for HistoryBody {
    fn as_ref(&self) -> &[u8] { &self.json }
}
async fn jobs(
    State(state): State<Shared>,
    Query(query): Query<JobsQuery>,
) -> ApiResult<Response> {
    let store = lock(&state)?;
    let slot = store.history_slots.clone().try_acquire_owned()
        .map_err(|_| ApiError(StatusCode::TOO_MANY_REQUESTS, "full job history busy; use /v1/jobs/summary".into()))?;
    let json = store.history_bytes(query, 32 * 1024 * 1024)?;
    let bytes = Bytes::from_owner(HistoryBody { json, _slot: slot });
    Ok(([(header::CONTENT_TYPE, "application/json")], bytes).into_response())
}
async fn job(State(state): State<Shared>, Path(id): Path<String>) -> ApiResult<Json<Job>> {
    // `jobs wait` polls this; decode the manifest only after the store lock is released.
    let stored = lock(&state)?.stored_job(&id)?.ok_or_else(|| missing("job"))?;
    Ok(Json(stored.decode()?))
}

async fn delete_job(State(state): State<Shared>, Path(id): Path<String>) -> ApiResult<StatusCode> {
    lock(&state)?.delete_job(&id)?;
    Ok(StatusCode::NO_CONTENT)
}
async fn submit(
    State(state): State<Shared>,
    Extension(principal): Extension<Principal>,
    Json(spec): Json<JobSpec>,
) -> ApiResult<Json<Job>> {
    Ok(Json(lock(&state)?.submit_job(spec, &principal, None)?))
}
async fn submit_idempotent(
    State(state): State<Shared>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
    Json(spec): Json<JobSpec>,
) -> ApiResult<Json<Job>> {
    let all_keys = headers.get_all("idempotency-key");
    let mut keys = all_keys.iter();
    let key = keys.next()
        .and_then(|value| value.to_str().ok())
        .and_then(|value| Uuid::parse_str(value).ok())
        .filter(|_| keys.next().is_none())
        .ok_or_else(|| ApiError(StatusCode::BAD_REQUEST, "expected one UUID Idempotency-Key".into()))?;
    Ok(Json(lock(&state)?.submit_job(spec, &principal, Some(key))?))
}
#[derive(Deserialize)]
struct LogQuery {
    #[serde(default)]
    after: u64,
}
async fn logs(
    State(state): State<Shared>,
    Path(id): Path<String>,
    Query(query): Query<LogQuery>,
) -> ApiResult<Json<Vec<LogEntry>>> {
    let store = lock(&state)?;
    if !store.db.query_row("SELECT EXISTS(SELECT 1 FROM jobs WHERE id=?1)", [&id], |r| r.get::<_, bool>(0)).map_err(anyhow::Error::from)? {
        return Err(missing("job"));
    }
    let mut statement = store
        .db
        .prepare("SELECT data FROM logs WHERE job=?1 AND seq>?2 ORDER BY seq")
        .map_err(anyhow::Error::from)?;
    let mut entries = vec![];
    for row in statement
        .query_map(params![id, query.after.min(i64::MAX as u64) as i64], |r| {
            r.get::<_, String>(0)
        })
        .map_err(anyhow::Error::from)?
    {
        entries.push(
            serde_json::from_str(&row.map_err(anyhow::Error::from)?)
                .map_err(anyhow::Error::from)?,
        );
    }
    Ok(Json(entries))
}
async fn cancel(
    State(state): State<Shared>,
    Extension(principal): Extension<Principal>,
    Path(id): Path<String>,
) -> ApiResult<Json<Job>> {
    let mut store = lock(&state)?;
    let mut job = store.job(&id)?.ok_or_else(|| missing("job"))?;
    if !job_is_terminal(&job.state) {
        store
            .db
            .execute("UPDATE jobs SET cancel_requested=1 WHERE id=?1", [&id])
            .map_err(anyhow::Error::from)?;
        if job.state == "queued" {
            job.state = "cancelled".into();
        } else if let Some(session) = job
            .worker_id
            .as_deref()
            .and_then(|worker| store.sessions.get(worker))
        {
            job.state = "cancelling".into();
            if session
                .tx
                .send(HubMessage::Cancel {
                    job_id: job.id.clone(),
                    attempt_id: job.attempt_id.clone(),
                })
                .is_err()
            {
                job.state = "unknown".into();
                job.error = Some("cancel recorded; awaiting worker reconnection".into());
            }
        } else {
            job.state = "unknown".into();
            job.error = Some("cancel recorded; awaiting worker reconnection".into());
        }
        job.updated_at = now();
        job.wait_reason = None;
        job.wait_reason_code = None;
        store.save_job(&job)?;
        store.schedule()?;
        store.record(&principal, "job.cancel", &id, None);
    }
    Ok(Json(job))
}
async fn missing_blobs(
    State(state): State<Shared>,
    Json(request): Json<MissingBlobs>,
) -> ApiResult<Json<MissingBlobs>> {
    let store = lock(&state)?;
    let mut hashes = BTreeSet::new();
    for hash in request.hashes {
        validate_hash(&hash).map_err(invalid)?;
        let path = store.blobs.join(&hash);
        match std::fs::metadata(&path) {
            Ok(metadata) if metadata.is_file() => keep_blob(&path, &metadata).map_err(anyhow::Error::from)?,
            _ => { hashes.insert(hash); }
        }
    }
    Ok(Json(MissingBlobs {
        hashes: hashes.into_iter().collect(),
    }))
}
async fn put_blob(
    State(state): State<Shared>,
    Path(hash): Path<String>,
    body: Body,
) -> ApiResult<StatusCode> {
    validate_hash(&hash).map_err(invalid)?;
    let directory = lock(&state)?.blobs.clone();
    let temporary = tempfile::NamedTempFile::new_in(&directory).map_err(anyhow::Error::from)?;
    let mut file = tokio::fs::File::from_std(temporary.reopen().map_err(anyhow::Error::from)?);
    let mut digest = Sha256::new();
    let mut stream = body.into_data_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|error| ApiError(StatusCode::BAD_REQUEST, error.to_string()))?;
        digest.update(&chunk);
        file.write_all(&chunk).await.map_err(anyhow::Error::from)?;
    }
    file.flush().await.map_err(anyhow::Error::from)?;
    file.sync_all().await.map_err(anyhow::Error::from)?;
    if hex::encode(digest.finalize()) != hash {
        return Err(invalid("body does not match requested SHA-256"));
    }
    drop(file);
    store_blob(temporary, &directory.join(&hash)).map_err(anyhow::Error::from)?;
    Ok(StatusCode::CREATED)
}
async fn get_blob(State(state): State<Shared>, Path(hash): Path<String>) -> ApiResult<Response> {
    validate_hash(&hash).map_err(invalid)?;
    let path = lock(&state)?.blobs.join(hash);
    let file = tokio::fs::File::open(path).await.map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            ApiError(StatusCode::NOT_FOUND, "file not found; the Hub deletes job files 30 days after their last use".into())
        } else {
            anyhow::Error::from(error).into()
        }
    })?;
    let length = file.metadata().await.map_err(anyhow::Error::from)?.len();
    let mut headers = HeaderMap::new();
    headers.insert(
        header::CONTENT_TYPE,
        "application/octet-stream".parse().expect("static header"),
    );
    headers.insert(header::CONTENT_LENGTH, length.into());
    Ok((headers, Body::from_stream(ReaderStream::new(file))).into_response())
}
async fn environments(State(state): State<Shared>) -> ApiResult<Json<Vec<Environment>>> {
    Ok(Json(lock(&state)?.environments()?))
}
async fn statuses(State(state): State<Shared>) -> ApiResult<Json<Vec<EnvironmentStatus>>> {
    Ok(Json(lock(&state)?.statuses()?))
}
async fn delete_environment(
    State(state): State<Shared>,
    Extension(principal): Extension<Principal>,
    Path(id): Path<String>,
) -> ApiResult<StatusCode> {
    identifier(&id).map_err(invalid)?;
    let mut store = lock(&state)?;
    store.delete_environment(&id)?;
    store.record(&principal, "environment.delete", &id, None);
    // Offline workers miss this and reclaim the files through their unused-age collection.
    for session in store.sessions.values() {
        let _ = session.tx.send(HubMessage::Evict { environment_id: id.clone() });
    }
    Ok(StatusCode::NO_CONTENT)
}
async fn environment_logs(
    State(state): State<Shared>,
    Path(id): Path<String>,
) -> ApiResult<Json<Vec<LogEntry>>> {
    identifier(&id).map_err(invalid)?;
    let store = lock(&state)?;
    if store.environment(&id)?.is_none() {
        return Err(missing("environment"));
    }
    let mut entries = vec![];
    let mut statement = store
        .db
        .prepare("SELECT data FROM logs WHERE substr(job, 1, length(?1)) = ?1 ORDER BY rowid")
        .map_err(anyhow::Error::from)?;
    for row in statement
        .query_map([format!("environment:{id}:")], |r| r.get::<_, String>(0))
        .map_err(anyhow::Error::from)?
    {
        entries.push(
            serde_json::from_str(&row.map_err(anyhow::Error::from)?)
                .map_err(anyhow::Error::from)?,
        );
    }
    Ok(Json(entries))
}
async fn upsert_environment(
    State(state): State<Shared>,
    Extension(principal): Extension<Principal>,
    Json(environment): Json<Environment>,
) -> ApiResult<Json<Environment>> {
    identifier(&environment.id).map_err(invalid)?;
    identifier(&environment.revision).map_err(invalid)?;
    if environment.requirements.emulation {
        return Err(invalid("emulation is not implemented"));
    }
    if let Some(image) = &environment.image {
        image_ref(image).map_err(invalid)?;
        let (repository, digest) = image.rsplit_once("@sha256:").ok_or_else(|| {
            invalid("catalogue images require an immutable repository@sha256:digest reference")
        })?;
        if repository.is_empty() {
            return Err(invalid("image repository is required"));
        }
        validate_hash(digest).map_err(invalid)?;
        if !environment.setup.is_empty() {
            return Err(invalid(
                "image setup is not persistent; build a custom image or use a native setup recipe",
            ));
        }
    }
    for key in environment.env.keys() {
        validate_env_key(key).map_err(invalid)?;
    }
    let mut store = lock(&state)?;
    if let Some(previous) = store.environment_revision(&environment.id, &environment.revision)?
        && encode(&previous)? != encode(&environment)?
    {
        return Err(ApiError(
            StatusCode::CONFLICT,
            "environment revisions are immutable; choose a new revision".into(),
        ));
    }
    let inserted = store
        .db
        .execute(
            "INSERT OR IGNORE INTO environment_revisions(id,revision,data) VALUES(?1,?2,?3)",
            params![environment.id, environment.revision, encode(&environment)?],
        )
        .map_err(anyhow::Error::from)?;
    if inserted > 0 {
        store.record(
            &principal,
            "environment.upsert",
            &format!("{}@{}", environment.id, environment.revision),
            None,
        );
    }
    store.db.execute("INSERT INTO environments(id,data) VALUES(?1,?2) ON CONFLICT(id) DO UPDATE SET data=excluded.data", params![environment.id, encode(&environment)?]).map_err(anyhow::Error::from)?;
    store.schedule()?;
    Ok(Json(environment))
}
async fn prepare(
    State(state): State<Shared>,
    Extension(principal): Extension<Principal>,
    Path(id): Path<String>,
    Json(request): Json<PrepareRequest>,
) -> ApiResult<Json<Vec<EnvironmentStatus>>> {
    let mut store = lock(&state)?;
    let environment = store
        .environment(&id)?
        .ok_or_else(|| missing("environment"))?;
    let workers: Vec<_> = store
        .workers()?
        .into_iter()
        .filter(|worker| request.worker_id.as_ref().is_none_or(|id| id == &worker.id))
        .collect();
    if workers.is_empty() {
        return Err(missing("worker"));
    }
    let spec = JobSpec::default();
    let mut result = vec![];
    let mut reasons = vec![];
    for worker in workers {
        let mismatch = candidate(&worker, &spec, Some(&environment));
        if !mismatch.is_empty() {
            reasons.push(format!("{}: {}", worker.id, mismatch.join(", ")));
            continue;
        }
        if let Some(status) = store.status(&worker.id, &environment)?
            && (status.state == "preparing" || status.state == "pending")
        {
            result.push(status);
            continue;
        }
        let status = EnvironmentStatus {
            worker_id: worker.id,
            environment_id: id.clone(),
            revision: environment.revision.clone(),
            state: "pending".into(),
            error: None,
        };
        store.save_status(&status)?;
        result.push(status);
    }
    if result.is_empty() {
        return Err(invalid(format!(
            "no compatible worker: {}",
            reasons.join("; ")
        )));
    }
    store.schedule()?;
    store.record(
        &principal,
        "environment.prepare",
        &format!("{id}@{}", environment.revision),
        Some(
            result
                .iter()
                .map(|status| status.worker_id.as_str())
                .collect::<Vec<_>>()
                .join(","),
        ),
    );
    for status in &mut result {
        *status = store
            .status(&status.worker_id, &environment)?
            .expect("saved status");
    }
    Ok(Json(result))
}
async fn worker_socket(
    State(state): State<Shared>,
    Extension(principal): Extension<Principal>,
    ws: WebSocketUpgrade,
    headers: HeaderMap,
) -> Response {
    let peer_metadata = match headers.get(METADATA_LIMIT_HEADER) {
        None => LEGACY_METADATA_BYTES,
        Some(value) => match value.to_str().ok().and_then(|value| value.parse::<usize>().ok()).filter(|bytes| *bytes > 0 && *bytes <= isize::MAX as usize) {
            Some(bytes) => bytes,
            None => return invalid("invalid worker metadata receive limit").into_response(),
        },
    };
    let limits = match lock(&state) { Ok(store) => store.limits, Err(error) => return error.into_response() };
    // Legacy snapshots stay compatible; modern peers stream large metadata separately.
    ws.max_message_size(limits.websocket).max_frame_size(limits.websocket)
        .on_upgrade(move |socket| socket_loop(state, socket, principal, peer_metadata))
}
async fn socket_loop(state: Shared, mut socket: WebSocket, principal: Principal, peer_metadata: usize) {
    let hello = tokio::time::timeout(Duration::from_secs(15), socket.recv()).await;
    let Ok(Some(Ok(Message::Text(text)))) = hello else {
        return;
    };
    let (worker_id, capabilities, max_jobs, attempts, environments, version, incremental) =
        match serde_json::from_str(&text) {
            Ok(WorkerMessage::Hello {
                incremental,
                worker_id,
                capabilities,
                max_jobs,
                attempts,
                environments,
                version,
            }) => (worker_id, capabilities, max_jobs, attempts, environments, version, incremental),
            Ok(_) => {
                eprintln!("worker connection rejected: first message was not hello");
                return;
            }
            Err(error) => {
                eprintln!("worker hello rejected: {error:#}");
                return;
            }
        };
    let (tx, mut rx) = mpsc::unbounded_channel();
    let session = {
        let Ok(mut store) = state.lock() else { return };
        let signature = format!(
            "{}|{}|{version}",
            principal.name,
            principal.token_id.as_deref().unwrap_or("")
        );
        let session = match store.connect(
            worker_id.clone(),
            capabilities,
            max_jobs,
            attempts,
            environments,
            version.clone(),
            tx,
            &principal,
            incremental,
        ) {
            Ok(session) => {
                if store.connect_seen.get(&worker_id) != Some(&signature) {
                    store.connect_seen.insert(worker_id.clone(), signature);
                    let mut detail = format!("version={version}");
                    if principal.role == Role::Admin {
                        detail.push_str(" (admin token used as a worker credential)");
                    }
                    if let Err(error) =
                        store.audit_worker(&principal, "worker.connect", &worker_id, Some(detail))
                    {
                        eprintln!("hub: audit failed: {error:#}");
                    }
                }
                session
            }
            Err(error) => {
                eprintln!("worker hello rejected: {error:#}");
                if let Err(error) = store.audit_worker(
                    &principal,
                    "worker.rejected",
                    &worker_id,
                    Some(format!("{error:#}")),
                ) {
                    eprintln!("hub: audit failed: {error:#}");
                }
                return;
            }
        };
        session
    };
    let (blobs, limits) = match state.lock() { Ok(store) => (store.blobs.clone(), store.limits), Err(_) => return };
    let (mut sink, mut stream) = socket.split();
    let (pong_tx, mut pong_rx) = mpsc::channel(8);
    let writer = async {
        let send_metadata = limits.metadata.min(peer_metadata);
        let mut ticker = tokio::time::interval(Duration::from_secs(15));
        loop {
            let message = tokio::select! {
                outgoing = rx.recv() => {
                    let Some(outgoing) = outgoing else { break };
                    let (file, hash) = crate::snapshot::json_blob(&blobs, &outgoing)?;
                    let size = file.as_file().metadata()?.len();
                    if size > send_metadata as u64 {
                        let mut store = state.lock().map_err(|_| anyhow::anyhow!("hub store unavailable"))?;
                        let reason = metadata_error(send_metadata);
                        match &outgoing {
                            HubMessage::Run { job, .. } => {
                                let mut current = store.assigned(&worker_id, &job.id, &job.attempt_id)?;
                                if active(&current.state) { current.state = "failed".into(); current.error = Some(reason.into()); current.updated_at = now(); store.save_job(&current)?; }
                            },
                            HubMessage::Prepare { environment } => store.save_status(&EnvironmentStatus { worker_id: worker_id.clone(), environment_id: environment.id.clone(), revision: environment.revision.clone(), state: "failed".into(), error: Some(reason.into()) })?,
                            _ => bail!("oversized hub control message"),
                        }
                        store.schedule()?;
                        continue;
                    }
                    let text = if incremental && size > WS_INLINE_BYTES as u64 {
                        anyhow::ensure!(matches!(outgoing, HubMessage::Run { .. } | HubMessage::Prepare { .. }), "unsupported large hub message");
                        store_blob(file, &blobs.join(&hash))?;
                        let reference = match outgoing {
                            HubMessage::Run { job, .. } => HubMessage::RunRef { job_id: job.id, attempt_id: job.attempt_id, hash },
                            _ => HubMessage::Metadata { hash },
                        };
                        serde_json::to_string(&reference)?
                    } else {
                        if !incremental && size > 16 * 1024 * 1024 {
                            let mut store = state.lock().map_err(|_| anyhow::anyhow!("hub store unavailable"))?;
                            let reason = "worker predates streamed metadata; update the worker to run this manifest";
                            match outgoing {
                                HubMessage::Run { job, .. } => {
                                    let mut current = store.assigned(&worker_id, &job.id, &job.attempt_id)?;
                                    if active(&current.state) {
                                        current.state = "failed".into(); current.error = Some(reason.into()); current.updated_at = now(); store.save_job(&current)?;
                                    }
                                },
                                HubMessage::Prepare { environment } => store.save_status(&EnvironmentStatus { worker_id: worker_id.clone(), environment_id: environment.id, revision: environment.revision, state: "failed".into(), error: Some(reason.into()) })?,
                                _ => bail!("oversized legacy control message"),
                            }
                            store.schedule()?;
                            continue;
                        }
                        std::fs::read_to_string(file.path())?
                    };
                    Message::Text(text.into())
                },
                pong = pong_rx.recv() => { let Some(bytes) = pong else { break }; Message::Pong(bytes) },
                _ = ticker.tick() => Message::Ping(Vec::new().into()),
            };
            sink.send(message).await?;
        }
        Ok::<_, anyhow::Error>(())
    };
    let reader = async {
        loop {
            let incoming = tokio::time::timeout(Duration::from_secs(90), stream.next()).await?;
            match incoming {
                Some(Ok(Message::Text(text))) => {
                    let mut message: WorkerMessage = serde_json::from_str(&text)?;
                    if let WorkerMessage::Metadata { hash } = message {
                        anyhow::ensure!(incremental, "metadata transport was not negotiated");
                        validate_hash(&hash)?;
                        let path = blobs.join(&hash);
                        message = tokio::task::spawn_blocking(move || -> Result<WorkerMessage> {
                            anyhow::ensure!(std::fs::metadata(&path)?.len() <= limits.metadata as u64, "{}", metadata_error(limits.metadata));
                            anyhow::ensure!(crate::snapshot::hash_file(&path)? == hash, "metadata SHA-256 mismatch");
                            let message = serde_json::from_reader(BufReader::new(std::fs::File::open(path)?))?;
                            anyhow::ensure!(matches!(message, WorkerMessage::Finished { .. } | WorkerMessage::Environment { .. } | WorkerMessage::UpdateFailed { .. }), "unsupported metadata message");
                            Ok(message)
                        }).await??;
                    }
                    state.lock().map_err(|_| anyhow::anyhow!("hub store unavailable"))?.receive(&worker_id, session, message)?;
                },
                Some(Ok(Message::Ping(bytes))) => pong_tx.send(bytes).await?,
                Some(Ok(Message::Pong(_))) => {},
                Some(Ok(Message::Close(_))) | None => break,
                Some(Err(error)) => return Err(error.into()),
                _ => bail!("unsupported websocket frame"),
            }
        }
        Ok::<_, anyhow::Error>(())
    };
    let result = tokio::select! { result = writer => result, result = reader => result };
    if let Err(error) = result { eprintln!("worker connection: {error:#}"); }
    if let Ok(mut store) = state.lock()
        && let Err(error) = store.disconnect(&worker_id, session)
    {
        eprintln!("worker disconnect: {error:#}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    fn test_store() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().into(), "test-token-long-enough".into()).unwrap();
        (dir, store)
    }
    #[tokio::test]
    async fn dropped_and_concurrent_submission_responses_create_one_job_per_key() {
        use std::io::Write;
        use std::sync::atomic::{AtomicBool, Ordering};

        let dir = tempfile::tempdir().unwrap();
        let secret = "a".repeat(64);
        // A closed file: Windows refuses to reopen a NamedTempFile that is still held open.
        let token = dir.path().join("token");
        let mut file = std::fs::File::create(&token).unwrap();
        crate::platform::protect_file(&file).unwrap();
        writeln!(file, "{secret}").unwrap();
        drop(file);

        let mut store = Store::open(dir.path().into(), secret.clone()).unwrap();
        let (_, _worker) = worker(&mut store, "one");
        let state = Arc::new(Mutex::new(store));
        let dropped = Arc::new(AtomicBool::new(false));
        let drop_first_response = {
            let dropped = dropped.clone();
            middleware::from_fn(move |request: axum::extract::Request, next: Next| {
                let dropped = dropped.clone();
                async move {
                    let keyed = request.uri().path() == IDEMPOTENT_JOBS_PATH;
                    let response = next.run(request).await;
                    if keyed && response.status().is_success() && !dropped.swap(true, Ordering::SeqCst) {
                        let interrupted = futures_util::stream::once(async {
                            Err::<axum::body::Bytes, _>(std::io::Error::other("response lost after Hub commit"))
                        });
                        return (StatusCode::OK, Body::from_stream(interrupted)).into_response();
                    }
                    response
                }
            })
        };
        let app = router(state.clone()).layer(drop_first_response);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = crate::client::Client::new(&address, &token).unwrap();
        assert!(client.hub_capabilities().await.unwrap().contains(&IDEMPOTENT_SUBMIT.to_string()));
        let job = client.submit_job(&spec(), true).await.unwrap();
        assert!(dropped.load(Ordering::SeqCst));
        assert_eq!(state.lock().unwrap().rows::<Job>("SELECT data FROM jobs ORDER BY rowid").unwrap().len(), 1);
        assert!(state.lock().unwrap().job(&job.id).unwrap().is_some());

        let key = Uuid::new_v4().to_string();
        let post = || client.request(reqwest::Method::POST, IDEMPOTENT_JOBS_PATH)
            .header("Idempotency-Key", key.as_str()).json(&spec()).send();
        let (first, second) = tokio::join!(post(), post());
        let first: Job = first.unwrap().error_for_status().unwrap().json().await.unwrap();
        let second: Job = second.unwrap().error_for_status().unwrap().json().await.unwrap();
        assert_eq!(first.id, second.id);
        assert_eq!(first.attempt_id, second.attempt_id);
        assert_ne!(job.id, second.id);
        assert_eq!(state.lock().unwrap().rows::<Job>("SELECT data FROM jobs ORDER BY rowid").unwrap().len(), 2);
        server.abort();
    }

    #[test]
    fn submission_receipt_survives_restart_and_job_deletion() {
        let (dir, mut store) = test_store();
        let (_, _worker) = worker(&mut store, "one");
        let actor = pool_principal();
        let key = Uuid::new_v4();
        let job = store.submit_job(spec(), &actor, Some(key)).unwrap();
        let other_actor = Principal { token_id: Some("other-token".into()), ..pool_principal() };
        let other_job = store.submit_job(spec(), &other_actor, Some(key)).unwrap();
        assert_ne!(job.id, other_job.id);
        drop(store);

        let mut store = Store::open(dir.path().into(), "test-token-long-enough".into()).unwrap();
        let recovered = store.submit_job(spec(), &actor, Some(key)).unwrap();
        assert_eq!(recovered.id, job.id);
        assert_eq!(recovered.attempt_id, job.attempt_id);
        assert_eq!(recovered.state, "unknown");

        let changed = JobSpec { priority: 10, ..spec() };
        assert_eq!(store.submit_job(changed, &actor, Some(key)).unwrap_err().0, StatusCode::CONFLICT);
        let mut finished = recovered;
        finished.state = "succeeded".into();
        finished.spec.priority = 5;
        store.save_job(&finished).unwrap();
        assert_eq!(store.submit_job(spec(), &actor, Some(key)).unwrap().spec.priority, 5);
        store.delete_job(&job.id).unwrap();
        assert_eq!(store.submit_job(spec(), &actor, Some(key)).unwrap_err().0, StatusCode::GONE);
        assert_eq!(store.rows::<Job>("SELECT data FROM jobs ORDER BY rowid").unwrap().len(), 1);

        store.db.execute("UPDATE job_submissions SET expires_at=0 WHERE actor=?1", [audit_key(&actor)]).unwrap();
        assert_ne!(store.submit_job(spec(), &actor, Some(key)).unwrap().id, job.id);
    }

    #[test]
    fn queue_reason_reports_the_worker_closest_to_running() {
        let (_dir, mut store) = test_store();
        let (session_a, _a) = worker(&mut store, "a");
        let (session_b, _b) = worker(&mut store, "b");
        let active_job = store.add_job(JobSpec {
            requirements: Requirements { worker: Some("a".into()), ..Default::default() },
            ..spec()
        }, None).unwrap();
        assert_eq!(active_job.wait_reason_code.as_deref(), Some("worker_start"));
        store.disconnect("b", session_b).unwrap();
        let job = store.add_job(spec(), None).unwrap();
        assert_eq!(job.wait_reason_code.as_deref(), Some("no_slots"));

        let current_reason = |store: &Store| store.job(&job.id).unwrap().unwrap().wait_reason_code;
        store.control_worker("a", WorkerControl { paused: Some(true), ..Default::default() }).unwrap();
        assert_eq!(current_reason(&store).as_deref(), Some("worker_paused"));
        store.sessions.get_mut("a").unwrap().reconciling = true;
        store.control_worker("a", WorkerControl { paused: Some(false), ..Default::default() }).unwrap();
        assert_eq!(current_reason(&store).as_deref(), Some("worker_reconciling"));
        let summaries = store.job_summaries(&JobListQuery::default()).unwrap();
        let summary = summaries.jobs.iter().find(|summary| summary.id == job.id).unwrap();
        assert_eq!(summary.wait_reason_code.as_deref(), Some("worker_reconciling"));
        store.disconnect("a", session_a).unwrap();
        assert_eq!(current_reason(&store).as_deref(), Some("worker_offline"));
    }

    #[test]
    fn metadata_queries_keep_queue_order_and_all_active_reservations() {
        let (_dir, mut store) = test_store();
        let (_session, _rx) = worker(&mut store, "one");
        store.control_worker("one", WorkerControl { paused: Some(true), ..Default::default() }).unwrap();
        let mut queued = Vec::new();
        let mut attempts = BTreeSet::new();
        let mut history = Vec::new();
        for state in ["succeeded", "queued", "assigned", "failed", "queued", "waiting", "running", "cancelling", "cancelled", "unknown"] {
            let mut job = store.add_job(spec(), None).unwrap();
            job.state = state.into();
            if active(state) {
                job.worker_id = Some("one".into());
                attempts.insert((job.id.clone(), job.attempt_id.clone()));
            }
            store.save_job(&job).unwrap();
            if state == "queued" { queued.push(job.id.clone()); }
            history.push(job.id);
        }
        assert_eq!(store.queued_jobs().unwrap().into_iter().map(|j| j.id).collect::<Vec<_>>(), queued);
        assert_eq!(store.worker_attempts("one").unwrap(), attempts);
        assert!(store.worker_attempts("other").unwrap().is_empty());
        assert_eq!(store.host_job_counts().unwrap()["one"], attempts.len());
        assert_eq!(store.rows::<Job>("SELECT data FROM jobs ORDER BY rowid").unwrap().into_iter().map(|j| j.id).collect::<Vec<_>>(), history);
    }
    #[test]
    fn scheduling_and_reconciliation_do_not_decode_terminal_manifests() {
        let (dir, mut store) = test_store();
        let mut history = Vec::new();
        for state in ["succeeded", "failed", "cancelled"] {
            // A deliberately undecodable manifest proves exclusion happens before deserialization.
            let data = serde_json::json!({"state": state, "spec": {"inputs": "not a manifest"}}).to_string();
            store.db.execute("INSERT INTO jobs(id,data) VALUES(?1,?2)", params![state, data]).unwrap();
            history.push(data);
        }
        assert!(store.rows::<Job>("SELECT data FROM jobs ORDER BY rowid").is_err());
        store.schedule().unwrap();
        let (tx, _rx) = mpsc::unbounded_channel();
        let session = store.connect("one".into(), caps(), 1, vec![], vec![], String::new(), tx, &pool_principal(), true).unwrap();
        store.receive("one", session, WorkerMessage::Heartbeat).unwrap();
        store.disconnect("one", session).unwrap();
        drop(store);
        let store = Store::open(dir.path().into(), "test-token-long-enough".into()).unwrap();
        assert!(store.queued_jobs().unwrap().is_empty());
        assert!(store.worker_attempts("one").unwrap().is_empty());
        let mut statement = store.db.prepare("SELECT data FROM jobs ORDER BY rowid").unwrap();
        let preserved = statement.query_map([], |r| r.get::<_, String>(0)).unwrap().collect::<rusqlite::Result<Vec<_>>>().unwrap();
        assert_eq!(preserved, history);
    }
    #[test]
    fn scheduling_projects_manifests_but_delivers_and_preserves_the_full_job() {
        let (_dir, mut store) = test_store();
        let (_session, mut rx) = worker(&mut store, "one");
        store.control_worker("one", WorkerControl { paused: Some(true), ..Default::default() }).unwrap();
        let mut job = store.add_job(spec(), None).unwrap();
        job.spec.inputs = (0..10_000).map(|i| FileEntry { path: format!("input/{i}"), hash: "a".repeat(64), size: 1, mode: 0o644 }).collect();
        job.spec.outputs = (0..10_000).map(|i| format!("output/{i}")).collect();
        job.results = job.spec.inputs[..1].to_vec();
        job.wait_reason = None;
        store_inline(&store, &job);
        store.schedule().unwrap();
        let projection = store.queued_jobs().unwrap().remove(0);
        assert!(projection.spec.inputs.is_empty() && projection.spec.outputs.is_empty());
        assert!(encode(&projection.spec).unwrap().len() < 1024);
        assert_eq!(encode(&store.job(&job.id).unwrap().unwrap().spec).unwrap(), encode(&job.spec).unwrap());
        let mut cancelled = store.add_job(spec(), None).unwrap();
        cancelled.spec = job.spec.clone();
        store_inline(&store, &cancelled);
        store.db.execute("UPDATE jobs SET cancel_requested=1 WHERE id=?1", [&cancelled.id]).unwrap();
        store.schedule().unwrap();
        let cancelled = store.job(&cancelled.id).unwrap().unwrap();
        assert_eq!(cancelled.state, "cancelled");
        assert_eq!(encode(&cancelled.spec).unwrap(), encode(&job.spec).unwrap());
        store.control_worker("one", WorkerControl { paused: Some(false), ..Default::default() }).unwrap();
        let HubMessage::Run { job: delivered, .. } = rx.try_recv().unwrap() else { panic!("expected assignment") };
        assert_eq!(encode(&delivered.spec).unwrap(), encode(&job.spec).unwrap());
        assert_eq!(encode(&delivered.results).unwrap(), encode(&job.results).unwrap());
        assert_eq!(encode(&store.job(&job.id).unwrap().unwrap().spec).unwrap(), encode(&job.spec).unwrap());
    }
    #[tokio::test]
    async fn ownership_and_reconciliation_leave_opaque_manifests_untouched() {
        let (dir, mut store) = test_store();
        let (session, _rx) = worker(&mut store, "one");
        let job = store.add_job(spec(), None).unwrap();
        store.db.execute("UPDATE jobs SET data=json_set(data,'$.spec.inputs','opaque inputs','$.spec.outputs','opaque outputs','$.results','opaque results') WHERE id=?1", [&job.id]).unwrap();
        assert!(store.job(&job.id).is_err());
        assert!(store.assignment_state("other", &job.id, &job.attempt_id).unwrap().is_none());
        assert!(store.assignment_state("one", &job.id, "other-attempt").unwrap().is_none());
        store.receive("one", session, WorkerMessage::Waiting { job_id: job.id.clone(), attempt_id: job.attempt_id.clone(), reason: "admission".into() }).unwrap();
        store.receive("one", session, WorkerMessage::Started { job_id: job.id.clone(), attempt_id: job.attempt_id.clone() }).unwrap();
        store.receive("one", session, WorkerMessage::Log { entry: LogEntry { job_id: job.id.clone(), attempt_id: job.attempt_id.clone(), seq: 1, stream: "stdout".into(), text: "output".into() } }).unwrap();
        for state in ["assigned", "running", "unknown"] {
            store.report("one", AttemptReport { job_id: job.id.clone(), attempt_id: job.attempt_id.clone(), state: state.into(), exit_code: None, error: None, results: vec![] }).unwrap();
        }
        store.schedule().unwrap();
        let (tx, _rx) = mpsc::unbounded_channel();
        let session = store.connect("one".into(), caps(), 1, vec![], vec![], String::new(), tx, &pool_principal(), true).unwrap();
        store.receive("one", session, WorkerMessage::Ready).unwrap();
        store.disconnect("one", session).unwrap();
        drop(store);
        let mut store = Store::open(dir.path().into(), "test-token-long-enough".into()).unwrap();
        assert_eq!(store.assignment_state("one", &job.id, &job.attempt_id).unwrap().as_deref(), Some("unknown"));
        store.db.execute("UPDATE jobs SET data=json_set(data,'$.state','succeeded') WHERE id=?1", [&job.id]).unwrap();
        let (tx, _rx) = mpsc::unbounded_channel();
        let session = store.connect("one".into(), caps(), 1, vec![], vec![], String::new(), tx, &pool_principal(), true).unwrap();
        store.receive("one", session, WorkerMessage::Inventory { job_id: job.id.clone(), attempt_id: job.attempt_id.clone(), state: "running".into() }).unwrap();
        let data: String = store.db.query_row("SELECT data FROM jobs WHERE id=?1", [&job.id], |r| r.get(0)).unwrap();
        let data: serde_json::Value = serde_json::from_str(&data).unwrap();
        assert_eq!(data["spec"]["inputs"], "opaque inputs");
        assert_eq!(data["spec"]["outputs"], "opaque outputs");
        assert_eq!(data["results"], "opaque results");
        assert!(data["last_output_at"].as_u64().is_some());
        let Json(entries) = logs(State(Arc::new(Mutex::new(store))), Path(job.id), Query(LogQuery { after: 0 })).await.unwrap();
        assert_eq!(entries.len(), 1);
    }
    fn host_config(ids: &[&str], max_jobs: usize) -> HostConfig {
        HostConfig { workers: ids.iter().map(|id| id.to_string()).collect(), max_jobs, cpu_guard: None }
    }
    fn capable_worker(store: &mut Store, id: &str, max_jobs: usize) -> (Uuid, mpsc::UnboundedReceiver<HubMessage>) {
        let (tx, rx) = mpsc::unbounded_channel();
        let mut capabilities = caps();
        capabilities.cpu_metrics = true;
        let session = store.connect(id.into(), capabilities, max_jobs, vec![], vec![], String::new(), tx, &pool_principal(), false).unwrap();
        (session, rx)
    }
    #[test]
    fn shared_host_reserves_before_starting_and_keeps_unknown_occupied() {
        let (_dir, mut store) = test_store();
        let (_, _a) = capable_worker(&mut store, "a", 2);
        let (_, _b) = capable_worker(&mut store, "b", 2);
        store.set_host_config("shared", host_config(&["a", "b"], 1)).unwrap();
        let first = store.add_job(spec(), None).unwrap();
        let second = store.add_job(spec(), None).unwrap();
        assert_eq!(second.state, "queued");
        assert!(second.worker_id.is_none());
        let host = store.host_infos(now()).unwrap().remove(0);
        assert_eq!((host.occupied, host.available_slots), (1, 0));
        for state in ["unknown", "cancelling", "assigned", "running"] {
            let mut unresolved = first.clone();
            unresolved.state = state.into();
            store.save_job(&unresolved).unwrap();
            store.schedule().unwrap();
            assert_eq!(store.job(&second.id).unwrap().unwrap().state, "queued");
            assert_eq!(store.host_infos(now()).unwrap()[0].occupied, 1);
        }
        finish(&mut store, &first);
        assert_eq!(store.job(&second.id).unwrap().unwrap().state, "waiting");
    }
    #[test]
    fn distribution_uses_reservations_and_fresh_cpu_ties() {
        let (_dir, mut store) = test_store();
        let (_, _a) = capable_worker(&mut store, "a", 4);
        let (_, _b) = capable_worker(&mut store, "b", 4);
        store.cpu_samples.insert("a".into(), CpuObservation { at: now(), percent: Some(80.0) });
        store.cpu_samples.insert("b".into(), CpuObservation { at: now(), percent: Some(10.0) });
        assert_eq!(store.add_job(spec(), None).unwrap().worker_id.as_deref(), Some("b"));
        store.cpu_samples.clear();
        let jobs: Vec<_> = (0..5).map(|_| store.add_job(spec(), None).unwrap()).collect();
        let a = jobs.iter().filter(|j| j.worker_id.as_deref() == Some("a")).count();
        let b = jobs.iter().filter(|j| j.worker_id.as_deref() == Some("b")).count();
        assert_eq!((a, b), (3, 2));
    }
    #[test]
    fn host_membership_and_limits_persist_and_busy_changes_are_rejected() {
        let (dir, mut store) = test_store();
        let (_, _a) = capable_worker(&mut store, "a", 3);
        let (_, _b) = capable_worker(&mut store, "b", 3);
        store.set_host_config("shared", host_config(&["a", "b"], 3)).unwrap();
        let mut first = store.add_job(spec(), None).unwrap();
        let second = store.add_job(spec(), None).unwrap();
        store.set_host_config("shared", host_config(&["a", "b"], 1)).unwrap();
        let third = store.add_job(spec(), None).unwrap();
        assert_eq!(third.state, "queued");
        first.state = "unknown".into(); store.save_job(&first).unwrap();
        assert_eq!(store.delete_host_config("shared").unwrap_err().0, StatusCode::CONFLICT);
        assert_eq!(store.set_host_config("shared", host_config(&["b"], 1)).unwrap_err().0, StatusCode::CONFLICT);
        drop(store);
        let mut store = Store::open(dir.path().into(), "test-token-long-enough".into()).unwrap();
        assert_eq!(store.host_configs().unwrap(), vec![("shared".into(), host_config(&["a", "b"], 1))]);
        assert_eq!(store.host_infos(now()).unwrap()[0].occupied, 2);
        assert!(active(&store.job(&second.id).unwrap().unwrap().state));
    }
    #[test]
    fn host_validates_membership_thresholds_and_measurement_support() {
        let (_dir, mut store) = test_store();
        let (_, _a) = capable_worker(&mut store, "a", 2);
        let (_, _b) = worker(&mut store, "b");
        assert!(store.set_host_config("bad", host_config(&[], 1)).is_err());
        assert!(store.set_host_config("bad", host_config(&["a", "a"], 1)).is_err());
        assert!(store.set_host_config("bad", host_config(&["missing"], 1)).is_err());
        assert!(store.set_host_config("bad", host_config(&["a"], 0)).is_err());
        store.set_host_config("first", host_config(&["a"], 1)).unwrap();
        assert!(store.set_host_config("second", host_config(&["a"], 1)).is_err());
        let mut config = host_config(&["b"], 1);
        config.cpu_guard = Some(CpuGuard { metrics_worker: "b".into(), pause_above: 90.0, resume_below: 75.0 });
        assert!(store.set_host_config("legacy", config.clone()).is_err());
        config.cpu_guard.as_mut().unwrap().metrics_worker = "a".into();
        assert!(store.set_host_config("external", config).is_err());
        let mut config = host_config(&["a"], 1);
        config.cpu_guard = Some(CpuGuard { metrics_worker: "a".into(), pause_above: 75.0, resume_below: 75.0 });
        assert!(store.set_host_config("first", config.clone()).is_err());
        config.cpu_guard.as_mut().unwrap().pause_above = 90.0;
        let mut a = store.workers().unwrap().into_iter().find(|w| w.id == "a").unwrap();
        a.capabilities.containerized = true; store.save_worker(&a).unwrap();
        assert!(store.set_host_config("first", config).is_err());
    }
    #[test]
    fn cpu_guard_blocks_until_recovery_and_rechecks_after_disconnect_and_restart() {
        let (dir, mut store) = test_store();
        let (session, _rx) = capable_worker(&mut store, "a", 2);
        let mut config = host_config(&["a"], 2);
        config.cpu_guard = Some(CpuGuard { metrics_worker: "a".into(), pause_above: 90.0, resume_below: 75.0 });
        store.set_host_config("guarded", config).unwrap();
        let job = store.add_job(spec(), None).unwrap();
        assert_eq!(job.state, "queued");
        assert!(job.wait_reason.unwrap().contains("CPU"));
        assert_eq!(job.wait_reason_code.as_deref(), Some("host_cpu_limit"));
        let base = now();
        for offset in [0, 15, 30] {
            store.cpu_samples.insert("a".into(), CpuObservation { at: base + offset, percent: Some(50.0) });
            store.schedule_at(base + offset).unwrap();
        }
        let running = store.job(&job.id).unwrap().unwrap();
        assert_eq!(running.state, "waiting");
        store.disconnect("a", session).unwrap();
        assert!(!store.host_infos(base + 30).unwrap()[0].schedulable);
        drop(store);
        let mut store = Store::open(dir.path().into(), "test-token-long-enough".into()).unwrap();
        let (_, _rx) = capable_worker(&mut store, "a", 2);
        let host = store.host_infos(base + 30).unwrap().remove(0);
        assert!(!host.schedulable);
        assert!(host.wait_reason.unwrap().contains("CPU"));
    }
    #[tokio::test]
    async fn host_endpoints_are_role_scoped_and_changes_are_audited() {
        let (_dir, mut store) = test_store();
        let (_, _rx) = capable_worker(&mut store, "a", 1);
        let requester = store.create_token(TokenRequest { name: "host-reader".into(), role: Role::Requester, worker_id: None }, &pool_principal()).unwrap();
        let worker = store.create_token(TokenRequest { name: "host-worker".into(), role: Role::Worker, worker_id: Some("a".into()) }, &pool_principal()).unwrap();
        let state = Arc::new(Mutex::new(store));
        let app = router(state.clone());
        use tower::ServiceExt;
        for (token, method, path, expected) in [
            (requester.secret.as_str(), "GET", "/v1/hosts", StatusCode::OK),
            (worker.secret.as_str(), "GET", "/v1/hosts", StatusCode::FORBIDDEN),
            ("test-token-long-enough", "PUT", "/v1/hosts/shared", StatusCode::OK),
            (requester.secret.as_str(), "PUT", "/v1/hosts/shared", StatusCode::FORBIDDEN),
            (requester.secret.as_str(), "DELETE", "/v1/hosts/shared", StatusCode::FORBIDDEN),
            ("", "GET", "/v1/hosts", StatusCode::UNAUTHORIZED),
        ] {
            let request = axum::http::Request::builder().method(method).uri(path).header("Authorization", format!("Bearer {token}")).header("Content-Type", "application/json").body(Body::from(r#"{"workers":["a"]}"#)).unwrap();
            assert_eq!(app.clone().oneshot(request).await.unwrap().status(), expected);
        }
        let _ = hosts::set_host(State(state.clone()), Extension(pool_principal()), Path("shared".into()), Json(host_config(&["a"], 1))).await.unwrap();
        let store = state.lock().unwrap();
        assert!(store.audit_events(20, None).unwrap().iter().any(|e| e.action == "host.set"));
    }
    #[tokio::test]
    async fn grouped_workers_can_still_pause_resume_and_limit_but_not_be_deleted() {
        let (_dir, mut store) = test_store();
        let (_, _rx) = capable_worker(&mut store, "a", 2);
        store.set_host_config("shared", host_config(&["a"], 1)).unwrap();
        let state = Arc::new(Mutex::new(store));
        for paused in [true, false] {
            let result = control_worker(State(state.clone()), Extension(pool_principal()), Path("a".into()), Json(WorkerControl { paused: Some(paused), max_jobs: Some(1) })).await.unwrap();
            assert_eq!(result.0.paused, paused);
        }
        assert_eq!(delete_worker(State(state.clone()), Extension(pool_principal()), Path("a".into())).await.unwrap_err().0, StatusCode::CONFLICT);
    }
    #[tokio::test]
    async fn explicit_and_automatic_preparations_share_the_host_budget() {
        let (_dir, mut store) = test_store();
        let (_, mut a) = capable_worker(&mut store, "a", 2);
        let (_, mut b) = capable_worker(&mut store, "b", 2);
        store.set_host_config("shared", host_config(&["a", "b"], 1)).unwrap();
        let state = Arc::new(Mutex::new(store));
        let environment = Environment { id: "tools".into(), revision: "v1".into(), ..Default::default() };
        let _ = upsert_environment(State(state.clone()), Extension(pool_principal()), Json(environment.clone())).await.unwrap();
        let _ = prepare(State(state.clone()), Extension(pool_principal()), Path("tools".into()), Json(PrepareRequest { worker_id: None })).await.unwrap();
        assert!(matches!(a.try_recv().unwrap(), HubMessage::Prepare { .. }));
        assert!(b.try_recv().is_err());
        let mut store = state.lock().unwrap();
        assert_eq!(store.host_infos(now()).unwrap()[0].occupied, 1);
        let queued = store.add_job(spec(), None).unwrap();
        assert_eq!(queued.state, "queued");
        store.receive_status("a", EnvironmentStatus { worker_id: "a".into(), environment_id: "tools".into(), revision: "v1".into(), state: "ready".into(), error: None }).unwrap();
        store.schedule().unwrap();
        assert!(matches!(b.try_recv().unwrap(), HubMessage::Prepare { .. }));
        assert_eq!(store.job(&queued.id).unwrap().unwrap().state, "queued");
        store.receive_status("b", EnvironmentStatus { worker_id: "b".into(), environment_id: "tools".into(), revision: "v1".into(), state: "ready".into(), error: None }).unwrap();
        store.schedule().unwrap();
        assert_eq!(store.job(&queued.id).unwrap().unwrap().state, "waiting");
    }
    #[test]
    fn one_scheduling_pass_spreads_a_priority_sorted_batch_without_overbooking_hosts() {
        let (_dir, mut store) = test_store();
        let (_, _a) = capable_worker(&mut store, "a", 3);
        let (_, _b) = capable_worker(&mut store, "b", 3);
        let (_, _c) = capable_worker(&mut store, "c", 3);
        store.set_host_config("shared", host_config(&["a", "b"], 2)).unwrap();
        for mut worker in store.workers().unwrap() { worker.paused = true; store.save_worker(&worker).unwrap(); }
        let jobs: Vec<_> = [0, 20, 10, 20, 0, -1].into_iter().map(|priority| store.add_job(JobSpec { priority, ..spec() }, None).unwrap()).collect();
        for mut worker in store.workers().unwrap() { worker.paused = false; store.save_worker(&worker).unwrap(); }
        store.schedule().unwrap();
        let hosts = store.host_infos(now()).unwrap();
        assert_eq!(hosts.iter().find(|h| h.id == "shared").unwrap().occupied, 2);
        assert_eq!(hosts.iter().find(|h| h.id == "worker:c").unwrap().occupied, 3);
        for job in &jobs[..5] { assert_eq!(store.job(&job.id).unwrap().unwrap().state, "waiting"); }
        assert_eq!(store.job(&jobs[5].id).unwrap().unwrap().state, "queued");
        assert_eq!(store.job(&jobs[1].id).unwrap().unwrap().worker_id.as_deref(), Some("a"));
        assert_eq!(store.job(&jobs[3].id).unwrap().unwrap().worker_id.as_deref(), Some("c"));
    }
    #[test]
    fn stale_orphan_preparation_status_does_not_panic_scheduling() {
        let (_dir, mut store) = test_store();
        store.save_status(&EnvironmentStatus { worker_id: "removed".into(), environment_id: "old".into(), revision: "1".into(), state: "pending".into(), error: None }).unwrap();
        store.save_status(&EnvironmentStatus { worker_id: "another-removed".into(), environment_id: "old".into(), revision: "1".into(), state: "pending".into(), error: None }).unwrap();
        store.schedule().unwrap();
    }
    fn entries(count: usize, file: &FileEntry) -> Vec<FileEntry> {
        (0..count).map(|i| FileEntry { path: format!("입력/\"{i}\"\t\u{1}"), ..file.clone() }).collect()
    }
    fn row(store: &Store, id: &str) -> (String, Option<String>) {
        store.db.query_row("SELECT jobs.data, job_inputs.data FROM jobs LEFT JOIN job_inputs ON job=id WHERE id=?1", [id],
            |r| Ok((r.get(0)?, r.get(1)?))).unwrap()
    }
    #[test]
    fn manifests_are_stored_once_and_rejoined_for_readers() {
        let (dir, mut store) = test_store();
        let (session, mut rx) = worker(&mut store, "one");
        store.control_worker("one", WorkerControl { paused: Some(true), ..Default::default() }).unwrap();
        let file = blob(&store, "x", b"x");
        let next = JobSpec { command: vec!["next".into()], inputs: entries(2_000, &file), ..spec() };
        let sent = JobSpec { inputs: entries(5_000, &file), then: vec![next], ..spec() };
        let key = Some(Uuid::new_v4());
        let job = store.submit_job(sent.clone(), &pool_principal(), key).unwrap();
        assert_eq!(encode(&job.spec).unwrap(), encode(&sent).unwrap());
        assert_eq!(store.submit_job(sent.clone(), &pool_principal(), key).unwrap().id, job.id);
        assert!(row(&store, &job.id).0.len() < 1024);
        let plain = store.add_job(spec(), None).unwrap();
        assert!(row(&store, &plain.id).1.is_none());

        // The rejoined history is byte for byte what an inline row returns, and so is its size.
        let page = |store: &Store| store.history_bytes(JobsQuery { limit: Some(1), offset: Some(1) }, usize::MAX).unwrap();
        let summary = |store: &Store| store.job_summaries(&JobListQuery::default()).unwrap().jobs.remove(1).stored_bytes.unwrap();
        let split = (page(&store), summary(&store));
        assert_eq!(split.1 as usize, split.0.len() - 2);
        assert!(store.history_bytes(JobsQuery { limit: Some(1), offset: Some(1) }, split.0.len() - 1).is_err());
        let layout = row(&store, &job.id);
        store.db.execute("UPDATE jobs SET data=?2 WHERE id=?1", params![job.id, std::str::from_utf8(&split.0[1..split.0.len() - 1]).unwrap()]).unwrap();
        store.db.execute("DELETE FROM job_inputs", []).unwrap();
        assert_eq!((page(&store), summary(&store)), split);
        store.db.execute("UPDATE jobs SET data=?2 WHERE id=?1", params![job.id, layout.0]).unwrap();
        store.db.execute("INSERT INTO job_inputs(job,data) VALUES(?1,?2)", params![job.id, layout.1]).unwrap();

        // Every change after submission leaves the manifest alone, and the row it rewrites stays small.
        store.db.execute_batch("CREATE TRIGGER immutable BEFORE UPDATE ON job_inputs BEGIN SELECT RAISE(ABORT,'manifest rewritten'); END;
            CREATE TRIGGER small AFTER UPDATE ON jobs WHEN octet_length(new.data)>2048 BEGIN SELECT RAISE(ABORT,'manifest inlined'); END;").unwrap();
        store.set_priority(&job.id, 7).unwrap();
        store.control_worker("one", WorkerControl { paused: Some(false), ..Default::default() }).unwrap();
        let HubMessage::Run { job: delivered, .. } = rx.try_recv().unwrap() else { panic!("expected assignment") };
        assert_eq!(encode(&delivered.spec.inputs).unwrap(), encode(&sent.inputs).unwrap());
        store.receive("one", session, WorkerMessage::Started { job_id: job.id.clone(), attempt_id: job.attempt_id.clone() }).unwrap();
        store.receive("one", session, WorkerMessage::Log { entry: LogEntry { job_id: job.id.clone(), attempt_id: job.attempt_id.clone(), seq: 1, stream: "stdout".into(), text: "output".into() } }).unwrap();
        store.disconnect("one", session).unwrap();
        drop(store);
        let mut store = Store::open(dir.path().into(), "test-token-long-enough".into()).unwrap();
        assert_eq!(row(&store, &job.id).1, layout.1);
        let (_session, _rx) = worker(&mut store, "one");
        let unknown = store.job(&job.id).unwrap().unwrap();
        assert_eq!(unknown.state, "unknown");
        report_done(&mut store, &unknown, "succeeded", vec![]);
        let finished = store.job(&job.id).unwrap().unwrap();
        assert_eq!(encode(&finished.spec).unwrap(), encode(&JobSpec { priority: 7, ..sent.clone() }).unwrap());
        let child = store.job(&finished.followups[0]).unwrap().unwrap();
        assert_eq!(encode(&child.spec).unwrap(), encode(&sent.then[0]).unwrap());

        store.delete_job(&job.id).unwrap();
        assert_eq!(store.db.query_row("SELECT group_concat(job) FROM job_inputs", [], |r| r.get::<_, String>(0)).unwrap(), child.id);
    }
    #[test]
    fn opening_an_older_database_moves_only_unfinished_manifests() {
        let (dir, mut store) = test_store();
        let (_session, _rx) = worker(&mut store, "one");
        store.control_worker("one", WorkerControl { paused: Some(true), ..Default::default() }).unwrap();
        let file = blob(&store, "x", b"x");
        let mut jobs = vec![];
        for (index, state) in ["queued", "assigned", "waiting", "running", "cancelling", "unknown", "succeeded", "failed", "cancelled"].into_iter().enumerate() {
            let next = JobSpec { command: vec!["next".into()], inputs: entries(3, &file), ..spec() };
            // Alternate shapes: inputs only, and inputs with follow-ups.
            let then = if index % 2 == 0 { vec![] } else { vec![next] };
            let mut job = store.add_job(JobSpec { inputs: entries(100, &file), then, ..spec() }, None).unwrap();
            job.state = state.into();
            store_inline(&store, &job);
            jobs.push((job.clone(), encode(&job).unwrap()));
        }
        // What an older Hub's database looks like.
        store.db.execute("DROP TABLE job_inputs", []).unwrap();
        drop(store);
        for _ in 0..2 {
            let mut store = Store::open(dir.path().into(), "test-token-long-enough".into()).unwrap();
            for (job, inline) in &jobs {
                let (data, manifest) = row(&store, &job.id);
                if job_is_terminal(&job.state) {
                    assert_eq!((&data, &manifest), (inline, &None));
                } else {
                    assert!(data.len() < 1024);
                    let expected = JobManifest { inputs: job.spec.inputs.clone(), then: job.spec.then.clone() };
                    assert_eq!(manifest.unwrap(), encode(&expected).unwrap());
                }
                assert_eq!(encode(&store.job(&job.id).unwrap().unwrap().spec).unwrap(), encode(&job.spec).unwrap());
            }
            let history: Vec<Job> = serde_json::from_slice(&store.history_bytes(JobsQuery { limit: None, offset: None }, usize::MAX).unwrap()).unwrap();
            for (stored, (job, _)) in history.iter().zip(&jobs) {
                assert_eq!(encode(&stored.spec).unwrap(), encode(&job.spec).unwrap());
            }
            store.schedule().unwrap();
        }
        let mut store = Store::open(dir.path().into(), "test-token-long-enough".into()).unwrap();
        store.delete_job(&jobs[6].0.id).unwrap();
        assert!(store.job(&jobs[6].0.id).unwrap().is_none());
        let plan: String = store.db.query_row("EXPLAIN QUERY PLAN SELECT id FROM jobs WHERE json_extract(data,'$.state') IN ('queued','assigned','waiting','running','cancelling','unknown')
            AND (json_array_length(data,'$.spec.inputs')>0 OR json_array_length(data,'$.spec.then')>0)", [], |row| row.get(3)).unwrap();
        assert!(plan.contains("SEARCH jobs USING INDEX jobs_state_worker"), "{plan}");
    }

    /// Writes the whole job into its row, the layout used before `job_inputs`.
    fn store_inline(store: &Store, job: &Job) {
        store.db.execute("UPDATE jobs SET data=?2 WHERE id=?1", params![job.id, encode(job).unwrap()]).unwrap();
        store.db.execute("DELETE FROM job_inputs WHERE job=?1", [&job.id]).unwrap();
    }
    fn caps() -> Capabilities {
        Capabilities {
            os: "linux".into(),
            arch: "x86_64".into(),
            abi: "gnu".into(),
            cpus: 4,
            ..Default::default()
        }
    }
    fn spec() -> JobSpec {
        JobSpec {
            command: vec!["true".into()],
            ..Default::default()
        }
    }
    fn worker(store: &mut Store, id: &str) -> (Uuid, mpsc::UnboundedReceiver<HubMessage>) {
        let (tx, rx) = mpsc::unbounded_channel();
        let session = store
            .connect(id.into(), caps(), 1, vec![], vec![], String::new(), tx, &pool_principal(), false)
            .unwrap();
        (session, rx)
    }
    fn finish(store: &mut Store, job: &Job) {
        store
            .report(
                job.worker_id.as_deref().unwrap(),
                AttemptReport {
                    job_id: job.id.clone(),
                    attempt_id: job.attempt_id.clone(),
                    state: "succeeded".into(),
                    exit_code: Some(0),
                    error: None,
                    results: vec![],
                },
            )
            .unwrap();
        store.schedule().unwrap();
    }

    fn blob(store: &Store, path: &str, body: &[u8]) -> FileEntry {
        let hash = hex::encode(Sha256::digest(body));
        std::fs::write(store.blobs.join(&hash), body).unwrap();
        FileEntry { path: path.into(), hash, size: body.len() as u64, mode: 0o644 }
    }
    fn report_done(store: &mut Store, job: &Job, state: &str, results: Vec<FileEntry>) {
        store.report(job.worker_id.as_deref().unwrap(), AttemptReport {
            job_id: job.id.clone(), attempt_id: job.attempt_id.clone(), state: state.into(),
            exit_code: Some(if state == "succeeded" { 0 } else { 1 }), error: None, results,
        }).unwrap();
    }
    #[test]
    fn followups_run_after_success_with_the_parent_results_as_inputs() {
        let (_dir, mut store) = test_store();
        let (_session, mut rx) = worker(&mut store, "one");
        let script = blob(&store, "deploy.sh", b"old");
        let stale = blob(&store, "dist", b"a file where results put a directory");
        let deploy = JobSpec { command: vec!["deploy".into()], inputs: vec![script, stale], ..spec() };
        let parent = store.add_job(JobSpec { outputs: vec!["dist".into()], then: vec![deploy], ..spec() }, Some("ci".into())).unwrap();
        let HubMessage::Run { job: sent, .. } = rx.try_recv().unwrap() else { panic!("expected assignment") };
        assert!(sent.spec.then.is_empty(), "workers never receive follow-ups");
        let built = blob(&store, "dist/app", b"binary");
        report_done(&mut store, &parent, "succeeded", vec![built.clone()]);
        let parent = store.job(&parent.id).unwrap().unwrap();
        assert_eq!(parent.followups.len(), 1);
        assert!(parent.followup_error.is_none());
        let child = store.job(&parent.followups[0]).unwrap().unwrap();
        assert_eq!(child.parent.as_deref(), Some(parent.id.as_str()));
        assert_eq!(child.submitted_by.as_deref(), Some("ci"));
        let paths: Vec<_> = child.spec.inputs.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(paths, ["deploy.sh", "dist/app"]);

        let (_session, _rx) = worker(&mut store, "two");
        let failing = store.add_job(JobSpec { then: vec![spec()], ..spec() }, None).unwrap();
        let failing = store.job(&failing.id).unwrap().unwrap();
        report_done(&mut store, &failing, "failed", vec![]);
        assert!(store.job(&failing.id).unwrap().unwrap().followups.is_empty());
    }
    #[test]
    fn followups_are_checked_at_submit_and_failures_are_recorded_on_the_parent() {
        let (_dir, mut store) = test_store();
        let (_session, _rx) = worker(&mut store, "one");
        let unsatisfiable = JobSpec { requirements: Requirements { os: Some("macos".into()), ..Default::default() }, ..spec() };
        assert!(store.add_job(JobSpec { then: vec![unsatisfiable.clone()], ..spec() }, None).is_err());
        let parent = store.add_job(JobSpec { then: vec![spec()], ..spec() }, None).unwrap();
        // The follow-up's worker disappears while the parent runs.
        let mut stored = store.job(&parent.id).unwrap().unwrap();
        stored.spec.then = vec![unsatisfiable];
        store_inline(&store, &stored);
        report_done(&mut store, &stored, "succeeded", vec![]);
        let parent = store.job(&parent.id).unwrap().unwrap();
        assert_eq!(parent.state, "succeeded");
        assert!(parent.followups.is_empty());
        assert!(parent.followup_error.unwrap().contains("no compatible registered worker"));
    }

    #[test]
    fn updates_hold_assignments_survive_restart_and_preserve_operator_pause() {
        for paused in [false, true] {
            let (dir, mut store) = test_store();
            let (_session, mut rx) = worker(&mut store, "one");
            let mut info = store.workers().unwrap().remove(0);
            info.version = "0.5.5".into();
            store.save_worker(&info).unwrap();
            let running = store.add_job(spec(), None).unwrap();
            assert!(matches!(rx.try_recv().unwrap(), HubMessage::Run { .. }));
            store.control_worker("one", WorkerControl { paused: Some(paused), ..Default::default() }).unwrap();
            store.start_worker_update("one", "v0.5.7".into()).unwrap();
            assert!(matches!(rx.try_recv().unwrap(), HubMessage::Update { version } if version == "v0.5.7"));
            store.start_worker_update("one", "v0.5.7".into()).unwrap();
            assert!(rx.try_recv().is_err());
            assert_eq!(store.start_worker_update("one", "v0.5.8".into()).unwrap_err().0, StatusCode::CONFLICT);
            let queued = store.add_job(spec(), None).unwrap();
            finish(&mut store, &running);
            assert_eq!(store.job(&queued.id).unwrap().unwrap().state, "queued");
            assert!(rx.try_recv().is_err());
            drop(store);
            let mut store = Store::open(dir.path().into(), "test-token-long-enough".into()).unwrap();
            assert_eq!(store.workers().unwrap()[0].updating.as_deref(), Some("v0.5.7"));
            // A network reconnect on the old version is not update completion.
            let (tx, mut rx) = mpsc::unbounded_channel();
            store.connect("one".into(), caps(), 1, vec![], vec![], "0.5.5".into(), tx, &pool_principal(), false).unwrap();
            assert!(store.workers().unwrap()[0].updating.is_some());
            assert!(rx.try_recv().is_err());
            let (tx, mut rx) = mpsc::unbounded_channel();
            store.connect("one".into(), caps(), 1, vec![], vec![], "0.5.7".into(), tx, &pool_principal(), false).unwrap();
            let info = store.workers().unwrap().remove(0);
            assert!(info.updating.is_none());
            assert_eq!(info.paused, paused);
            assert_eq!(store.job(&queued.id).unwrap().unwrap().state, if paused { "queued" } else { "waiting" });
            assert_eq!(rx.try_recv().is_ok(), !paused);
        }
    }

    #[test]
    fn failed_updates_release_the_hold_and_refuse_unsupported_workers() {
        let (_dir, mut store) = test_store();
        let (session, mut rx) = worker(&mut store, "one");
        let mut info = store.workers().unwrap().remove(0);
        info.version = "0.5.5".into();
        store.save_worker(&info).unwrap();
        for tag in ["", "v", "../v1", "v1/../../x", "v한글"] {
            assert_eq!(store.start_worker_update("one", tag.into()).unwrap_err().0, StatusCode::UNPROCESSABLE_ENTITY);
        }
        store.start_worker_update("one", "v0.5.7".into()).unwrap();
        assert!(matches!(rx.try_recv().unwrap(), HubMessage::Update { .. }));
        let queued = store.add_job(spec(), None).unwrap();
        store.receive("one", session, WorkerMessage::UpdateFailed { error: "checksum mismatch".into() }).unwrap();
        let mut info = store.workers().unwrap().remove(0);
        assert!(info.updating.is_none());
        assert_eq!(info.update_error.as_deref(), Some("checksum mismatch"));
        assert_eq!(store.job(&queued.id).unwrap().unwrap().state, "waiting");
        assert!(matches!(rx.try_recv().unwrap(), HubMessage::Run { .. }));
        for (online, containerized) in [(false, false), (true, true)] {
            info.online = online;
            info.capabilities.containerized = containerized;
            store.save_worker(&info).unwrap();
            assert_eq!(store.start_worker_update("one", "v0.5.7".into()).unwrap_err().0, StatusCode::CONFLICT);
        }
        info.online = true;
        info.capabilities.containerized = false;
        info.capabilities.policy = Some(crate::policy::Policy::parse("version: 1\nself_update: false\n").unwrap());
        store.save_worker(&info).unwrap();
        assert_eq!(store.start_worker_update("one", "v0.5.7".into()).unwrap_err().0, StatusCode::CONFLICT);
        assert!(rx.try_recv().is_err());
        let (tx, _rx) = mpsc::unbounded_channel();
        store.connect("one".into(), caps(), 1, vec![], vec![], "0.5.5".into(), tx, &pool_principal(), false).unwrap();
        assert_eq!(store.workers().unwrap()[0].update_error.as_deref(), Some("checksum mismatch"));
        let (tx, _rx) = mpsc::unbounded_channel();
        store.connect("one".into(), caps(), 1, vec![], vec![], "0.5.7".into(), tx, &pool_principal(), false).unwrap();
        assert!(store.workers().unwrap()[0].update_error.is_none());
    }

    #[test]
    fn job_summaries_page_filter_and_exclude_detail_payloads() {
        let (_dir, mut store) = test_store();
        let (_session, _rx) = worker(&mut store, "one");
        store.control_worker("one", WorkerControl { paused: Some(true), ..Default::default() }).unwrap();
        let mut ids = Vec::new();
        for index in 0..123 {
            let mut job = store.add_job(spec(), Some("requester".into())).unwrap();
            job.state = if index % 2 == 0 { "running" } else { "succeeded" }.into();
            job.worker_id = Some("one".into());
            job.spec.command = vec!["echo".into(), format!("needle-{index} {}", "가".repeat(500))];
            store_inline(&store, &job);
            ids.push(job.id);
        }
        let mut full = store.job(&ids[122]).unwrap().unwrap();
        full.spec.env.insert("PRIVATE".into(), "detail-only".repeat(100_000));
        full.results = vec![FileEntry { path: "answer".into(), hash: "0".repeat(64), size: 3, mode: 420 }];
        store_inline(&store, &full);
        let first = store.job_summaries(&JobListQuery::default()).unwrap();
        assert_eq!(first.total, 123);
        assert_eq!(first.jobs.len(), 50);
        assert_eq!(first.jobs[0].id, ids[122]);
        assert_eq!(first.jobs[0].stored_bytes, Some(encode(&full).unwrap().len() as u64));
        assert!(first.jobs[0].command.ends_with('…'));
        assert_eq!(first.jobs[0].command.chars().count(), 241);
        let stats = first.stats.as_ref().unwrap();
        assert_eq!(stats.states["running"], 62);
        assert_eq!(stats.workers["one"].total, 123);
        assert_eq!(stats.workers["one"].active, 62);
        let encoded = serde_json::to_string(&first).unwrap();
        assert!(!encoded.contains("detail-only"));
        assert!(!encoded.contains("results"));
        assert!(!encoded.contains("spec"));
        assert!(encoded.len() < 60_000);
        let second = store.job_summaries(&JobListQuery { offset: Some(50), ..Default::default() }).unwrap();
        let third = store.job_summaries(&JobListQuery { offset: Some(100), ..Default::default() }).unwrap();
        assert_eq!(second.jobs.len(), 50);
        assert_eq!(third.jobs.len(), 23);
        assert!(second.stats.is_none());
        let combined: BTreeSet<_> = first.jobs.iter().chain(&second.jobs).chain(&third.jobs).map(|j| &j.id).collect();
        assert_eq!(combined.len(), 123);
        let filtered = store.job_summaries(&JobListQuery { state: Some("active".into()), worker: Some("one".into()), q: Some("echo needle-12".into()), ..Default::default() }).unwrap();
        assert_eq!(filtered.total, 3); // 12, 120, 122
        assert_eq!(filtered.jobs.len(), 3);
        assert!(store.job_summaries(&JobListQuery { q: Some("does-not-exist".into()), ..Default::default() }).unwrap().jobs.is_empty());
        assert_eq!(store.job(&ids[122]).unwrap().unwrap().spec.env["PRIVATE"], full.spec.env["PRIVATE"]);
        let plan: String = store.db.query_row("EXPLAIN QUERY PLAN SELECT json_extract(data,'$.state'),json_extract(data,'$.worker_id'),COUNT(*) FROM jobs GROUP BY 1,2", [], |row| row.get(3)).unwrap();
        assert!(plan.contains("jobs_state_worker"), "{plan}");
    }

    #[test]
    fn history_preserves_order_and_refuses_partial_or_oversized_results() {
        let (_dir, mut store) = test_store();
        let (_session, _rx) = worker(&mut store, "one");
        let a = store.add_job(spec(), None).unwrap();
        let b = store.add_job(spec(), None).unwrap();
        let query = |limit, offset| JobsQuery { limit, offset };
        let json = store.history_bytes(query(None, None), usize::MAX).unwrap();
        let all: Vec<Job> = serde_json::from_slice(&json).unwrap();
        assert_eq!((&all[0].id, &all[1].id), (&a.id, &b.id));
        assert!(store.history_bytes(query(None, None), json.len() - 1).is_err());
        assert_eq!(store.history_bytes(query(None, None), json.len()).unwrap(), json);
        for (limit, offset) in [(None, Some(1)), (Some(0), None), (Some(501), None),
                                (Some(usize::MAX), None), (Some(1), Some(usize::MAX))] {
            assert!(store.history_bytes(query(limit, offset), 4096).is_err());
        }
        for (offset, expected) in [(0, b.id), (1, a.id)] {
            let bytes = store.history_bytes(query(Some(1), Some(offset)), 4096).unwrap();
            let page: Vec<Job> = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(page[0].id, expected);
        }
        store.db.execute("WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<499)
            INSERT INTO jobs(id,data) SELECT i, '{}' FROM n", []).unwrap();
        assert!(store.history_bytes(query(None, None), usize::MAX).is_err());
    }

    #[tokio::test]
    async fn full_history_capacity_returns_after_the_last_response_reference() {
        let (_dir, mut store) = test_store();
        let (_session, _rx) = worker(&mut store, "one");
        store.add_job(spec(), None).unwrap();
        let state = Arc::new(Mutex::new(store));
        let get = || jobs(State(state.clone()), Query(JobsQuery { limit: None, offset: None }));
        let first = get().await.unwrap();
        assert_eq!(first.headers()[header::CONTENT_TYPE], "application/json");
        let body = axum::body::to_bytes(first.into_body(), 8192).await.unwrap();
        let held = body.clone();
        drop(body);
        let second = get().await.unwrap();
        assert_eq!(get().await.unwrap_err().0, StatusCode::TOO_MANY_REQUESTS);
        drop(held);
        assert!(get().await.is_ok());
        drop(second);
        assert_eq!(state.lock().unwrap().history_slots.available_permits(), 2);
    }

    #[tokio::test]
    async fn job_summaries_require_auth_and_bound_page_size() {
        use tower::ServiceExt;
        let (_dir, store) = test_store();
        let app = router(Arc::new(Mutex::new(store)));
        let response = app.clone().oneshot(axum::http::Request::builder().uri("/v1/jobs/summary").body(Body::empty()).unwrap()).await.unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        for limit in [0, 51] {
            let response = app.clone().oneshot(axum::http::Request::builder().uri(format!("/v1/jobs/summary?limit={limit}")).header(header::AUTHORIZATION, "Bearer test-token-long-enough").body(Body::empty()).unwrap()).await.unwrap();
            assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
        }
        let response = app.oneshot(axum::http::Request::builder().uri("/v1/jobs/summary?limit=50").header(header::AUTHORIZATION, "Bearer test-token-long-enough").body(Body::empty()).unwrap()).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn job_deletion_requires_a_confirmed_terminal_state() {
        use tower::ServiceExt;
        let (_dir, mut store) = test_store();
        let (session, _rx) = worker(&mut store, "one");
        let mut job = store.add_job(spec(), None).unwrap();
        let log = WorkerMessage::Log { entry: LogEntry {
            job_id: job.id.clone(), attempt_id: job.attempt_id.clone(), seq: 1,
            stream: "stdout".into(), text: "output".into(),
        } };
        store.receive("one", session, log.clone()).unwrap();
        let state = Arc::new(Mutex::new(store));
        let app = router(state.clone());
        for status in ["queued", "assigned", "waiting", "running", "cancelling", "unknown", "succeeded"] {
            job.state = status.into();
            state.lock().unwrap().save_job(&job).unwrap();
            let request = axum::http::Request::builder()
                .method("DELETE")
                .uri(format!("/v1/jobs/{}", job.id))
                .header(header::AUTHORIZATION, "Bearer test-token-long-enough")
                .body(Body::empty()).unwrap();
            let response = app.clone().oneshot(request).await.unwrap();
            let finished = status == "succeeded";
            assert_eq!(response.status(), if finished { StatusCode::NO_CONTENT } else { StatusCode::CONFLICT }, "{status}");
            assert_eq!(state.lock().unwrap().job(&job.id).unwrap().is_none(), finished);
        }
        let mut store = state.lock().unwrap();
        store.receive("one", session, log).unwrap();
        let retained: i64 = store.db.query_row("SELECT COUNT(*) FROM logs WHERE job=?1", [&job.id], |row| row.get(0)).unwrap();
        assert_eq!(retained, 0);
    }

    #[cfg(dashboard_assets)]
    #[tokio::test]
    async fn dashboard_serves_embedded_assets_but_not_unknown_api_paths() {
        let index = dashboard_index().await;
        assert_eq!(index.status(), StatusCode::OK);
        assert_eq!(
            index.headers().get(header::CONTENT_TYPE).unwrap(),
            "text/html; charset=utf-8"
        );
        let html = axum::body::to_bytes(index.into_body(), 1024 * 1024)
            .await
            .unwrap();
        assert!(html.starts_with(b"<!doctype html>"));

        let script = dashboard_asset(Path("assets/dashboard.js".into())).await;
        assert_eq!(script.status(), StatusCode::OK);
        assert_eq!(
            script.headers().get(header::CONTENT_TYPE).unwrap(),
            "text/javascript; charset=utf-8"
        );

        let route = dashboard_asset(Path("jobs".into())).await;
        assert_eq!(route.status(), StatusCode::OK);
        assert_eq!(
            route.headers().get(header::CONTENT_TYPE).unwrap(),
            "text/html; charset=utf-8",
            "a reloaded client route must render, not download"
        );

        let unknown_api = dashboard_asset(Path("v1/not-a-route".into())).await;
        assert_eq!(unknown_api.status(), StatusCode::NOT_FOUND);
    }

    #[cfg(dashboard_assets)]
    #[tokio::test]
    async fn dashboard_is_public_but_worker_api_requires_authentication() {
        use tower::ServiceExt;

        let (_dir, store) = test_store();
        let app = router(Arc::new(Mutex::new(store)));
        let home = app
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .uri("/")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(home.status(), StatusCode::OK);

        let workers = app
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .uri("/v1/workers")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(workers.status(), StatusCode::UNAUTHORIZED);

        let unknown_api = app
            .oneshot(
                axum::http::Request::builder()
                    .uri("/v1/not-a-route")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unknown_api.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn catalogue_rejects_reserved_environment_keys_in_every_case() {
        let (_dir, store) = test_store();
        let state = Arc::new(Mutex::new(store));
        for key in [
            "",
            "YLCC_JOB_ID",
            "ylcc_job_id",
            "YlCc_attempt_id",
            "bad=name",
            "bad\0name",
        ] {
            let environment = Environment {
                id: "native".into(),
                revision: "v1".into(),
                requirements: Requirements::default(),
                setup: vec![],
                verify: vec![],
                image: None,
                env: BTreeMap::from([(key.into(), "value".into())]),
            };
            let error = upsert_environment(State(state.clone()), Extension(pool_principal()), Json(environment))
                .await
                .unwrap_err();
            assert_eq!(error.0, StatusCode::UNPROCESSABLE_ENTITY);
        }
        let environment = Environment {
            id: "native".into(),
            revision: "v1".into(),
            requirements: Requirements::default(),
            setup: vec![],
            verify: vec![],
            image: None,
            env: BTreeMap::from([("PATH".into(), "tools".into())]),
        };
        assert!(
            upsert_environment(State(state), Extension(pool_principal()), Json(environment))
                .await
                .is_ok()
        );
    }

    #[tokio::test]
    async fn environment_delete_is_idempotent_and_waits_for_jobs() {
        let (_dir, mut store) = test_store();
        let (_session, mut rx) = worker(&mut store, "one");
        let state = Arc::new(Mutex::new(store));
        let environment = Environment {
            id: "native".into(),
            revision: "v1".into(),
            requirements: Requirements::default(),
            setup: vec![],
            verify: vec![],
            image: None,
            env: BTreeMap::new(),
        };
        assert!(
            upsert_environment(State(state.clone()), Extension(pool_principal()), Json(environment.clone()))
                .await
                .is_ok()
        );
        let job = lock(&state)
            .unwrap()
            .add_job(JobSpec {
                environment: Some("native".into()),
                ..spec()
            }, None)
            .unwrap();
        let blocked = delete_environment(State(state.clone()), Extension(pool_principal()), Path("native".into()))
            .await
            .unwrap_err();
        assert_eq!(blocked.0, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(job.state, "queued");
        let cancelled = cancel(State(state.clone()), Extension(pool_principal()), Path(job.id.clone())).await.unwrap();
        assert_eq!(cancelled.0.state, "cancelled");
        for _ in 0..2 {
            assert_eq!(
                delete_environment(State(state.clone()), Extension(pool_principal()), Path("native".into()))
                    .await
                    .unwrap(),
                StatusCode::NO_CONTENT
            );
        }
        {
            let mut store = lock(&state).unwrap();
            assert!(store.environments().unwrap().is_empty());
            let stale = EnvironmentStatus {
                worker_id: "one".into(),
                environment_id: "native".into(),
                revision: "v1".into(),
                state: "ready".into(),
                error: None,
            };
            assert!(store.receive_status("one", stale.clone()).is_err());
            let evicted = EnvironmentStatus { state: "evicted".into(), ..stale };
            assert!(store.receive_status("one", evicted).is_ok());
            let mut evicts = 0;
            while let Ok(message) = rx.try_recv() {
                evicts += matches!(message, HubMessage::Evict { ref environment_id } if environment_id == "native") as usize;
            }
            assert_eq!(evicts, 2, "each delete tells connected workers to free the files");
            let session = store.sessions["one"].id;
            let replayed = LogEntry {
                job_id: "environment:native:v1".into(),
                attempt_id: "environment:one:native:v1".into(),
                seq: 1,
                stream: "system".into(),
                text: "replayed".into(),
            };
            assert!(store
                .receive("one", session, WorkerMessage::Log { entry: replayed })
                .is_ok());
            assert!(store.statuses().unwrap().is_empty());
        }
        // A deleted id can be registered again.
        assert!(upsert_environment(State(state), Extension(pool_principal()), Json(environment)).await.is_ok());
    }

    #[test]
    fn waiting_reason_is_visible_until_the_worker_starts() {
        let (_dir, mut store) = test_store();
        let (session, _rx) = worker(&mut store, "one");
        let job = store.add_job(spec(), None).unwrap();
        assert_eq!(job.state, "waiting");
        assert!(job.started_at.is_none());
        store.receive("one", session, WorkerMessage::Waiting {
            job_id: job.id.clone(), attempt_id: job.attempt_id.clone(),
            reason: "Waiting for disk cleanup".into(),
        }).unwrap();
        let waiting = store.job(&job.id).unwrap().unwrap();
        assert_eq!(waiting.wait_reason.as_deref(), Some("Waiting for disk cleanup"));
        assert!(waiting.started_at.is_none());
        store.receive("one", session, WorkerMessage::Started {
            job_id: job.id.clone(), attempt_id: job.attempt_id.clone(),
        }).unwrap();
        let running = store.job(&job.id).unwrap().unwrap();
        assert_eq!(running.state, "running");
        assert!(running.started_at.is_some());
        assert!(running.wait_reason.is_none());
        assert!(running.wait_reason_code.is_none());
    }
    #[test]
    fn pause_drains_active_jobs_and_resume_assigns_queued_work() {
        let (_dir, mut store) = test_store();
        let (_session, mut rx) = worker(&mut store, "one");
        let first = store.add_job(spec(), None).unwrap();
        assert!(matches!(rx.try_recv().unwrap(), HubMessage::Run { .. }));
        let paused = store
            .control_worker(
                "one",
                WorkerControl {
                    paused: Some(true),
                    ..Default::default()
                },
            )
            .unwrap();
        assert!(paused.paused);
        let second = store.add_job(spec(), None).unwrap();
        assert_eq!(second.state, "queued");
        assert_eq!(store.job(&first.id).unwrap().unwrap().state, "waiting");
        assert!(rx.try_recv().is_err());
        finish(&mut store, &first);
        assert_eq!(store.job(&second.id).unwrap().unwrap().state, "queued");
        assert!(rx.try_recv().is_err());
        store
            .control_worker(
                "one",
                WorkerControl {
                    paused: Some(false),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(store.job(&second.id).unwrap().unwrap().state, "waiting");
        assert!(matches!(rx.try_recv().unwrap(), HubMessage::Run { .. }));
    }

    #[test]
    fn pause_also_defers_environment_preparation() {
        let (_dir, mut store) = test_store();
        let (_session, mut rx) = worker(&mut store, "one");
        store
            .control_worker(
                "one",
                WorkerControl {
                    paused: Some(true),
                    ..Default::default()
                },
            )
            .unwrap();
        let environment = Environment {
            id: "rust".into(),
            revision: "v1".into(),
            setup: vec!["true".into()],
            ..Default::default()
        };
        store
            .db
            .execute(
                "INSERT INTO environments(id,data) VALUES(?1,?2)",
                params![environment.id, encode(&environment).unwrap()],
            )
            .unwrap();
        store
            .save_status(&EnvironmentStatus {
                worker_id: "one".into(),
                environment_id: environment.id.clone(),
                revision: environment.revision.clone(),
                state: "pending".into(),
                error: None,
            })
            .unwrap();
        let job = store
            .add_job(JobSpec {
                environment: Some(environment.id.clone()),
                ..spec()
            }, None)
            .unwrap();
        assert_eq!(job.state, "queued");
        assert_eq!(
            store.status("one", &environment).unwrap().unwrap().state,
            "pending"
        );
        assert!(rx.try_recv().is_err());
        store
            .control_worker(
                "one",
                WorkerControl {
                    paused: Some(false),
                    ..Default::default()
                },
            )
            .unwrap();
        assert!(matches!(rx.try_recv().unwrap(), HubMessage::Prepare { .. }));
    }

    #[test]
    fn controls_survive_reconnect_restart_and_changing_worker_capacity() {
        let (dir, mut store) = test_store();
        let (tx, _rx) = mpsc::unbounded_channel();
        store
            .connect("one".into(), caps(), 4, vec![], vec![], String::new(), tx, &pool_principal(), false)
            .unwrap();
        let info = store
            .control_worker(
                "one",
                WorkerControl {
                    paused: Some(true),
                    max_jobs: Some(3),
                },
            )
            .unwrap();
        assert_eq!(info.max_jobs, 3);
        drop(store);
        let mut store = Store::open(dir.path().into(), "test-token-long-enough".into()).unwrap();
        let restored = store.workers().unwrap().remove(0);
        assert!(restored.paused);
        assert!(!restored.online);
        assert_eq!(restored.max_jobs, 3);
        for (advertised, expected) in [(4, 3), (2, 2), (4, 3)] {
            let (tx, _rx) = mpsc::unbounded_channel();
            store
                .connect("one".into(), caps(), advertised, vec![], vec![], String::new(), tx, &pool_principal(), false)
                .unwrap();
            let info = store.workers().unwrap().remove(0);
            assert!(info.paused);
            assert_eq!(info.max_jobs, expected);
        }
        for invalid_limit in [0, 5, 257] {
            assert_eq!(
                store
                    .control_worker(
                        "one",
                        WorkerControl {
                            max_jobs: Some(invalid_limit),
                            ..Default::default()
                        }
                    )
                    .unwrap_err()
                    .0,
                StatusCode::UNPROCESSABLE_ENTITY
            );
        }
        assert_eq!(
            store
                .control_worker(
                    "missing",
                    WorkerControl {
                        paused: Some(true),
                        ..Default::default()
                    }
                )
                .unwrap_err()
                .0,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            store
                .control_worker("one", WorkerControl::default())
                .unwrap_err()
                .0,
            StatusCode::UNPROCESSABLE_ENTITY
        );
    }

    #[test]
    fn decreasing_concurrency_drains_without_cancelling_running_jobs() {
        let (_dir, mut store) = test_store();
        let (tx, mut rx) = mpsc::unbounded_channel();
        store
            .connect("one".into(), caps(), 2, vec![], vec![], String::new(), tx, &pool_principal(), false)
            .unwrap();
        let first = store.add_job(spec(), None).unwrap();
        let second = store.add_job(spec(), None).unwrap();
        rx.try_recv().unwrap();
        rx.try_recv().unwrap();
        store
            .control_worker(
                "one",
                WorkerControl {
                    max_jobs: Some(1),
                    ..Default::default()
                },
            )
            .unwrap();
        let third = store.add_job(spec(), None).unwrap();
        assert_eq!(third.state, "queued");
        assert_eq!(store.job(&first.id).unwrap().unwrap().state, "waiting");
        assert_eq!(store.job(&second.id).unwrap().unwrap().state, "waiting");
        assert!(rx.try_recv().is_err());
        finish(&mut store, &first);
        assert_eq!(store.job(&third.id).unwrap().unwrap().state, "queued");
        finish(&mut store, &second);
        assert_eq!(store.job(&third.id).unwrap().unwrap().state, "waiting");
        assert!(matches!(rx.try_recv().unwrap(), HubMessage::Run { .. }));
        store
            .control_worker(
                "one",
                WorkerControl {
                    max_jobs: Some(2),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(store.add_job(spec(), None).unwrap().state, "waiting");
    }

    #[test]
    fn priorities_schedule_highest_first_and_equal_priorities_stay_fifo() {
        let (_dir, mut store) = test_store();
        let (_session, mut rx) = worker(&mut store, "one");
        store
            .control_worker(
                "one",
                WorkerControl {
                    paused: Some(true),
                    ..Default::default()
                },
            )
            .unwrap();
        let first = store.add_job(spec(), None).unwrap();
        let second = store
            .add_job(JobSpec {
                priority: 10,
                ..spec()
            }, None)
            .unwrap();
        let third = store
            .add_job(JobSpec {
                priority: 10,
                ..spec()
            }, None)
            .unwrap();
        let fourth = store.add_job(spec(), None).unwrap();
        store.set_priority(&fourth.id, 20).unwrap();
        assert_eq!(
            store.set_priority(&first.id, 101).unwrap_err().0,
            StatusCode::UNPROCESSABLE_ENTITY
        );
        assert_eq!(
            store.set_priority("missing", 0).unwrap_err().0,
            StatusCode::NOT_FOUND
        );
        let original_order: Vec<_> = store.rows::<Job>("SELECT data FROM jobs ORDER BY rowid").unwrap().into_iter().map(|j| j.id).collect();
        assert_eq!(
            original_order,
            [
                first.id.clone(),
                second.id.clone(),
                third.id.clone(),
                fourth.id.clone()
            ]
        );
        store
            .control_worker(
                "one",
                WorkerControl {
                    paused: Some(false),
                    ..Default::default()
                },
            )
            .unwrap();
        for expected in [&fourth, &second, &third, &first] {
            let HubMessage::Run { job, .. } = rx.try_recv().unwrap() else {
                panic!("expected run");
            };
            assert_eq!(job.id, expected.id);
            assert_eq!(
                store.set_priority(&job.id, 0).unwrap_err().0,
                StatusCode::CONFLICT
            );
            finish(&mut store, &job);
            assert_eq!(
                store.set_priority(&job.id, 0).unwrap_err().0,
                StatusCode::CONFLICT
            );
        }
        assert!(rx.try_recv().is_err());
    }

    #[cfg(unix)]
    #[test]
    fn hub_data_is_private_and_directory_aliases_work() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let parent = tempfile::tempdir().unwrap();
        let data = parent.path().join("data");
        std::fs::create_dir(&data).unwrap();
        std::fs::set_permissions(&data, std::fs::Permissions::from_mode(0o755)).unwrap();
        let alias = parent.path().join("alias");
        symlink(&data, &alias).unwrap();
        let store = Store::open(alias, "test-token-long-enough".into()).unwrap();
        assert_eq!(
            std::fs::metadata(&data).unwrap().permissions().mode() & 0o7777,
            0o700
        );
        assert_eq!(
            std::fs::metadata(&store.blobs)
                .unwrap()
                .permissions()
                .mode()
                & 0o7777,
            0o700
        );
        assert!(data.join("hub.sqlite").is_file());
    }

    #[test]
    fn windows_workers_register_and_receive_matching_jobs_but_unknown_os_is_rejected() {
        let (_dir, mut store) = test_store();
        let (tx, _rx) = mpsc::unbounded_channel();
        let error = store
            .connect(
                "unknown".into(),
                Capabilities {
                    os: "unknown".into(),
                    ..caps()
                },
                1,
                vec![],
                vec![],
                String::new(),
                tx, &pool_principal()
            , false)
            .unwrap_err();
        assert!(error.to_string().contains("unsupported worker OS"));
        assert!(store.workers().unwrap().is_empty());

        let (tx, mut rx) = mpsc::unbounded_channel();
        store
            .connect(
                "windows".into(),
                Capabilities {
                    os: "windows".into(),
                    abi: "msvc".into(),
                    ..caps()
                },
                1,
                vec![],
                vec![],
                String::new(),
                tx, &pool_principal()
            , false)
            .unwrap();
        let job = store
            .add_job(JobSpec {
                requirements: Requirements {
                    os: Some("windows".into()),
                    arch: Some("x86_64".into()),
                    ..Default::default()
                },
                ..spec()
            }, None)
            .unwrap_or_else(|e| panic!("{}", e.1));
        assert_eq!(job.worker_id.as_deref(), Some("windows"));
        assert_eq!(job.state, "waiting");
        assert!(matches!(rx.try_recv().unwrap(), HubMessage::Run { .. }));
    }
    #[test]
    fn queues_busy_worker_and_rejects_incompatible_platform() {
        let (_dir, mut store) = test_store();
        let (_session, mut rx) = worker(&mut store, "one");
        let first = store.add_job(spec(), None).unwrap_or_else(|e| panic!("{}", e.1));
        assert_eq!(first.state, "waiting");
        assert!(matches!(rx.try_recv().unwrap(), HubMessage::Run { .. }));
        assert_eq!(
            store
                .add_job(spec(), None)
                .unwrap_or_else(|e| panic!("{}", e.1))
                .state,
            "queued"
        );
        let bad = JobSpec {
            requirements: Requirements {
                os: Some("macos".into()),
                ..Default::default()
            },
            ..spec()
        };
        assert_eq!(
            store.add_job(bad, None).err().unwrap().0,
            StatusCode::UNPROCESSABLE_ENTITY
        );
    }
    #[test]
    fn disconnect_never_requeues_and_old_session_cannot_disconnect_replacement() {
        let (_dir, mut store) = test_store();
        let (old, _rx) = worker(&mut store, "one");
        let job = store.add_job(spec(), None).unwrap_or_else(|e| panic!("{}", e.1));
        store.disconnect("one", old).unwrap();
        assert_eq!(store.job(&job.id).unwrap().unwrap().state, "unknown");
        let (new, _rx) = worker(&mut store, "one");
        store.disconnect("one", old).unwrap();
        assert!(store.workers().unwrap()[0].online);
        assert!(store.receive("one", old, WorkerMessage::Heartbeat).is_err());
        store
            .receive(
                "one",
                new,
                WorkerMessage::Finished {
                    report: AttemptReport {
                        job_id: job.id.clone(),
                        attempt_id: job.attempt_id,
                        state: "succeeded".into(),
                        exit_code: Some(0),
                        error: None,
                        results: vec![],
                    },
                },
            )
            .unwrap();
        assert_eq!(store.job(&job.id).unwrap().unwrap().state, "succeeded");
    }
    #[test]
    fn logs_are_deduplicated_and_foreign_attempts_rejected() {
        let (_dir, mut store) = test_store();
        let (session, _rx) = worker(&mut store, "one");
        let job = store.add_job(spec(), None).unwrap_or_else(|e| panic!("{}", e.1));
        let entry = LogEntry {
            job_id: job.id.clone(),
            attempt_id: job.attempt_id.clone(),
            seq: 1,
            stream: "stdout".into(),
            text: "hello".into(),
        };
        for _ in 0..2 {
            store
                .receive(
                    "one",
                    session,
                    WorkerMessage::Log {
                        entry: entry.clone(),
                    },
                )
                .unwrap();
        }
        let count: u64 = store
            .db
            .query_row("SELECT COUNT(*) FROM logs", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 1);
        assert!(
            store
                .report(
                    "other",
                    AttemptReport {
                        job_id: job.id,
                        attempt_id: job.attempt_id,
                        state: "succeeded".into(),
                        exit_code: Some(0),
                        error: None,
                        results: vec![]
                    }
                )
                .is_err()
        );
    }
    #[test]
    fn restarts_preserve_assignment_and_environment_snapshot() {
        let (dir, mut store) = test_store();
        let (_session, _rx) = worker(&mut store, "one");
        let job = store.add_job(spec(), None).unwrap_or_else(|e| panic!("{}", e.1));
        drop(store);
        let store = Store::open(dir.path().into(), "test-token-long-enough".into()).unwrap();
        let restored = store.job(&job.id).unwrap().unwrap();
        assert_eq!(restored.state, "unknown");
        assert_eq!(restored.attempt_id, job.attempt_id);
        assert!(!store.workers().unwrap()[0].online);
    }
    #[test]
    fn image_jobs_do_not_inherit_host_tools_or_metal() {
        let mut capabilities = caps();
        capabilities.os = "macos".into();
        capabilities.runtimes.push("docker".into());
        capabilities.tools.insert("rustc".into(), "1.96.1".into());
        capabilities.gpu.push("metal".into());
        let worker = WorkerInfo {
            id: "one".into(),
            capabilities,
            max_jobs: 1,
            paused: false,
            online: true,
            last_seen: now(),
            gpu_percent: None,
            version: String::new(),
            updating: None,
            update_error: None,
        };
        let mut job = spec();
        job.container = Some("example/image@sha256:abc".into());
        job.requirements.os = Some("linux".into());
        assert!(candidate(&worker, &job, None).is_empty());
        job.requirements
            .tools
            .insert("rustc".into(), "1.96.1".into());
        assert!(!candidate(&worker, &job, None).is_empty());
        job.requirements.tools.clear();
        job.requirements.gpu = Some("metal".into());
        assert!(!candidate(&worker, &job, None).is_empty());
    }
    #[test]
    fn worker_metrics_are_stored_bucketed_and_pruned() {
        let (_dir, mut store) = test_store();
        let (session, _rx) = worker(&mut store, "one");
        let old = (now() - METRICS_RETENTION - 60) as i64;
        store
            .db
            .execute("INSERT INTO metrics(worker,at,cpu,memory_used,memory_total,load,disk) VALUES('one',?1,1,1,1,1,1)", [old])
            .unwrap();
        let metrics = WorkerMetrics { cpu_percent: 40.0, gpu_percent: Some(0.0), memory_used: 2, memory_total: 8, disk_percent: 50.0, disk_used: 40, disk_total: 80, ..Default::default() };
        store.receive("one", session, WorkerMessage::Metrics { metrics }).unwrap();
        let total: i64 = store.db.query_row("SELECT count(*) FROM metrics", [], |r| r.get(0)).unwrap();
        assert_eq!(total, 1, "samples older than the retention are deleted");
        // Two samples inside one 15 s bucket average into one point.
        let bucket = (now() as i64 - 600) / 15 * 15;
        for (offset, cpu, used) in [(1, 10.0, 20), (2, 30.0, 40)] {
            store.db.execute("INSERT INTO metrics(worker,at,cpu,memory_used,memory_total,load,disk,disk_used,disk_total,gpu) VALUES('one',?1,?2,2,8,0,50,?3,80,?3)", params![bucket + offset, cpu, used]).unwrap();
        }
        // An older worker in the same bucket must not dilute known byte counts.
        store.db.execute("INSERT INTO metrics(worker,at,cpu,memory_used,memory_total,load,disk) VALUES('one',?1,20,2,8,0,50)", [bucket + 3]).unwrap();
        let samples = store.metrics("one", 3600).unwrap();
        assert_eq!(samples.len(), 2);
        assert_eq!((samples[0].disk_used, samples[0].disk_total), (30, 80));
        assert_eq!((samples[1].disk_used, samples[1].disk_total), (40, 80));
        assert_eq!((samples[0].gpu_percent, samples[1].gpu_percent), (Some(30.0), Some(0.0)));
        assert_eq!((samples[0].at as i64, samples[0].cpu_percent), (bucket, 20.0));
        assert_eq!((samples[1].cpu_percent, samples[1].memory_total), (40.0, 8));
        store.delete_worker("one").unwrap();
        assert!(store.metrics("one", 3600).unwrap().is_empty());
    }
    #[test]
    fn legacy_metrics_history_survives_upgrade_and_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let db = Connection::open(dir.path().join("hub.sqlite")).unwrap();
        db.execute_batch("CREATE TABLE metrics (worker TEXT NOT NULL, at INTEGER NOT NULL, cpu REAL NOT NULL, memory_used INTEGER NOT NULL, memory_total INTEGER NOT NULL, load REAL NOT NULL, disk REAL NOT NULL, PRIMARY KEY(worker,at)) WITHOUT ROWID;").unwrap();
        db.execute("INSERT INTO metrics VALUES('old',?1,10,2,8,1,25)", [now() as i64]).unwrap();
        drop(db);
        for _ in 0..2 {
            let store = Store::open(dir.path().to_path_buf(), "token".into()).unwrap();
            let samples = store.metrics("old", 3600).unwrap();
            assert_eq!(samples.len(), 1);
            assert_eq!((samples[0].memory_used, samples[0].memory_total, samples[0].disk_percent), (2, 8, 25.0));
            assert_eq!((samples[0].disk_used, samples[0].disk_total), (0, 0));
            assert_eq!(samples[0].gpu_percent, None);
        }
    }
    #[tokio::test]
    async fn worker_list_reports_only_fresh_valid_gpu_samples_from_this_connection() {
        let (_dir, mut store) = test_store();
        let (session, _rx) = worker(&mut store, "one");
        let state = Arc::new(Mutex::new(store));
        let latest = || async { workers(State(state.clone())).await.unwrap().0[0].gpu_percent };
        let send = |percent| {
            let metrics = WorkerMetrics { gpu_percent: percent, ..Default::default() };
            state.lock().unwrap().receive("one", session, WorkerMessage::Metrics { metrics }).unwrap();
        };
        assert_eq!(latest().await, None);
        send(Some(0.0));
        assert_eq!(latest().await, Some(0.0));
        send(Some(101.0));
        assert_eq!(latest().await, None);
        let stored: Option<f64> = state.lock().unwrap().db.query_row(
            "SELECT gpu FROM metrics WHERE worker='one' ORDER BY at DESC LIMIT 1",
            [],
            |row| row.get(0),
        ).unwrap();
        assert_eq!(stored, None);
        send(Some(75.0));
        state.lock().unwrap().sessions.get_mut("one").unwrap().gpu = Some((now() - 61, 75.0));
        assert_eq!(latest().await, None);
        send(Some(44.5));
        assert_eq!(latest().await, Some(44.5));
        state.lock().unwrap().disconnect("one", session).unwrap();
        assert_eq!(latest().await, None);
    }
    #[test]
    fn worker_requirement_selects_only_that_worker() {
        let worker = WorkerInfo {
            id: "one".into(),
            capabilities: caps(),
            max_jobs: 1,
            paused: false,
            online: true,
            last_seen: now(),
            gpu_percent: None,
            version: String::new(),
            updating: None,
            update_error: None,
        };
        let mut job = spec();
        job.requirements.worker = Some("one".into());
        assert!(candidate(&worker, &job, None).is_empty());
        job.requirements.worker = Some("two".into());
        assert!(!candidate(&worker, &job, None).is_empty());
    }
    #[test]
    fn environment_preparation_drains_and_failed_setup_is_not_retried() {
        let (_dir, mut store) = test_store();
        let (_session, mut rx) = worker(&mut store, "one");
        let environment = Environment {
            id: "python".into(),
            revision: "v1".into(),
            requirements: Requirements {
                tools: BTreeMap::from([("python3".into(), "3.14.0".into())]),
                ..Default::default()
            },
            setup: vec!["true".into()],
            verify: vec!["true".into()],
            image: None,
            env: BTreeMap::new(),
        };
        store
            .db
            .execute(
                "INSERT INTO environments(id,data) VALUES(?1,?2)",
                params![environment.id, encode(&environment).unwrap()],
            )
            .unwrap();
        let first = store.add_job(spec(), None).unwrap_or_else(|e| panic!("{}", e.1));
        rx.try_recv().unwrap();
        let second = store
            .add_job(JobSpec {
                environment: Some(environment.id.clone()),
                ..spec()
            }, None)
            .unwrap_or_else(|e| panic!("{}", e.1));
        assert_eq!(second.state, "queued");
        assert!(rx.try_recv().is_err());
        store
            .report(
                "one",
                AttemptReport {
                    job_id: first.id,
                    attempt_id: first.attempt_id,
                    state: "succeeded".into(),
                    exit_code: Some(0),
                    error: None,
                    results: vec![],
                },
            )
            .unwrap();
        store.schedule().unwrap();
        assert!(matches!(rx.try_recv().unwrap(), HubMessage::Prepare { .. }));
        store
            .receive_status(
                "one",
                EnvironmentStatus {
                    worker_id: "one".into(),
                    environment_id: environment.id,
                    revision: environment.revision,
                    state: "failed".into(),
                    error: Some("install failed".into()),
                },
            )
            .unwrap();
        store.schedule().unwrap();
        assert_eq!(store.job(&second.id).unwrap().unwrap().state, "failed");
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn an_unknown_attempt_does_not_hold_environment_preparation() {
        let (_dir, mut store) = test_store();
        let (tx, mut rx) = mpsc::unbounded_channel();
        store.connect("one".into(), caps(), 2, vec![], vec![], String::new(), tx, &pool_principal(), false).unwrap();
        let environment = Environment {
            id: "python".into(), revision: "v1".into(), requirements: Requirements::default(),
            setup: vec!["true".into()], verify: vec!["true".into()], image: None, env: BTreeMap::new(),
        };
        store.db.execute("INSERT INTO environments(id,data) VALUES(?1,?2)", params![environment.id, encode(&environment).unwrap()]).unwrap();
        let lost = store.add_job(spec(), None).unwrap_or_else(|e| panic!("{}", e.1));
        rx.try_recv().unwrap();
        store.report("one", AttemptReport { job_id: lost.id.clone(), attempt_id: lost.attempt_id, state: "unknown".into(), exit_code: None, error: None, results: vec![] }).unwrap();
        store.add_job(JobSpec { environment: Some(environment.id.clone()), ..spec() }, None).unwrap_or_else(|e| panic!("{}", e.1));
        assert!(matches!(rx.try_recv().unwrap(), HubMessage::Prepare { .. }));
        assert_eq!(store.job(&lost.id).unwrap().unwrap().state, "unknown");
    }

    #[test]
    fn queued_cancel_survives_crash_before_state_update() {
        let (_dir, mut store) = test_store();
        let (_session, _rx) = worker(&mut store, "one");
        let _running = store.add_job(spec(), None).unwrap();
        let queued = store.add_job(spec(), None).unwrap();
        store
            .db
            .execute(
                "UPDATE jobs SET cancel_requested=1 WHERE id=?1",
                [&queued.id],
            )
            .unwrap();
        store.schedule().unwrap();
        assert_eq!(store.job(&queued.id).unwrap().unwrap().state, "cancelled");
    }

    #[test]
    fn incremental_inventory_restores_state_and_cursor_before_scheduling() {
        let (_dir, mut store) = test_store();
        let (old, _rx) = worker(&mut store, "one");
        let first = store.add_job(spec(), None).unwrap();
        let absent = store.add_job(spec(), None).unwrap();
        store.disconnect("one", old).unwrap();
        for seq in [1, 3, 5] {
            let entry = LogEntry { job_id: first.id.clone(), attempt_id: first.attempt_id.clone(), seq, stream: "stdout".into(), text: "old".into() };
            store.db.execute("INSERT INTO logs(job,attempt,seq,data) VALUES(?1,?2,?3,?4)", params![entry.job_id, entry.attempt_id, seq as i64, encode(&entry).unwrap()]).unwrap();
        }
        let (tx, mut rx) = mpsc::unbounded_channel();
        let session = store.connect("one".into(), caps(), 2, vec![], vec![], "new".into(), tx, &pool_principal(), true).unwrap();
        assert_eq!(store.job(&first.id).unwrap().unwrap().state, "unknown");
        assert_eq!(store.job(&absent.id).unwrap().unwrap().state, "queued");
        store.receive("one", session, WorkerMessage::Inventory { job_id: first.id.clone(), attempt_id: first.attempt_id.clone(), state: "running".into() }).unwrap();
        assert!(matches!(rx.try_recv().unwrap(), HubMessage::Resume { after: 1, terminal: false, discard: false, .. }));
        assert_eq!(store.job(&first.id).unwrap().unwrap().state, "running");
        assert!(rx.try_recv().is_err());
        store.receive("one", session, WorkerMessage::Ready).unwrap();
        assert!(matches!(rx.try_recv().unwrap(), HubMessage::Ready));
        assert!(matches!(rx.try_recv().unwrap(), HubMessage::Run { job, .. } if job.id == absent.id));
        assert!(store.receive("one", old, WorkerMessage::Ready).is_err());
    }

    #[tokio::test]
    async fn legacy_reconnect_and_large_live_messages_preserve_outcomes() {
        use tokio_tungstenite::tungstenite::{Message as ClientMessage, client::IntoClientRequest};

        let (_dir, mut store) = test_store();
        let (tx, _rx) = mpsc::unbounded_channel();
        let session = store.connect("one".into(), caps(), 4, vec![], vec![], "old".into(), tx, &pool_principal(), false).unwrap();
        let reports: Vec<_> = (0..4).map(|_| {
            let job = store.add_job(spec(), None).unwrap();
            AttemptReport {
                job_id: job.id,
                attempt_id: job.attempt_id,
                state: "failed".into(),
                exit_code: Some(1),
                error: Some("x".repeat(768 * 1024)),
                results: vec![],
            }
        }).collect();
        store.disconnect("one", session).unwrap();
        store.limits.websocket = 4 * 1024 * 1024;
        let state = Arc::new(Mutex::new(store));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut request = format!("ws://{}/v1/worker/ws", listener.local_addr().unwrap()).into_client_request().unwrap();
        request.headers_mut().insert("Authorization", "Bearer test-token-long-enough".parse().unwrap());
        let server_state = state.clone();
        let server = tokio::spawn(async move { axum::serve(listener, router(server_state)).await.unwrap() });
        let (mut socket, _) = tokio_tungstenite::connect_async(request).await.unwrap();
        let hello = encode(&WorkerMessage::Hello { incremental: false,
            worker_id: "one".into(), capabilities: caps(), max_jobs: 4,
            attempts: reports.clone(), environments: vec![], version: "new".into(),
        }).unwrap();
        assert!(hello.len() > 2 * 1024 * 1024);
        socket.send(ClientMessage::Text(hello.into())).await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while !state.lock().unwrap().workers().unwrap()[0].online {
                tokio::task::yield_now().await;
            }
        }).await.expect("a recent result snapshot must not prevent reconnecting");
        for report in &reports {
            let job = state.lock().unwrap().job(&report.job_id).unwrap().unwrap();
            assert_eq!(job.state, "failed");
            assert_eq!(job.error, report.error);
        }

        let oversized = encode(&WorkerMessage::UpdateFailed { error: "x".repeat(3 * 1024 * 1024) }).unwrap();
        socket.send(ClientMessage::Text(oversized.into())).await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while state.lock().unwrap().workers().unwrap()[0].update_error.is_none() {
                tokio::task::yield_now().await;
            }
        }).await.expect("valid live metadata must not be rejected by the removed 2 MiB guard");
        assert!(state.lock().unwrap().workers().unwrap()[0].online);
        let above_configured_limit = encode(&WorkerMessage::UpdateFailed { error: "x".repeat(5 * 1024 * 1024) }).unwrap();
        let _ = socket.send(ClientMessage::Text(above_configured_limit.into())).await;
        tokio::time::timeout(Duration::from_secs(5), async {
            while state.lock().unwrap().workers().unwrap()[0].online { tokio::task::yield_now().await; }
        }).await.expect("configured WebSocket limit must reject an oversized frame");
        server.abort();
    }

    #[tokio::test]
    async fn authenticated_http_verifies_and_streams_immutable_blobs() {
        let (_dir, store) = test_store();
        let state = Arc::new(Mutex::new(store));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        let task = tokio::spawn(async move { axum::serve(listener, router(state)).await.unwrap() });
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let token = "test-token-long-enough";
        assert_eq!(
            client
                .get(format!("{address}/health"))
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::OK
        );
        assert_eq!(
            client
                .get(format!("{address}/v1/workers"))
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::UNAUTHORIZED
        );
        let bytes = b"a frozen source snapshot\n";
        let hash = hex::encode(Sha256::digest(bytes));
        let url = format!("{address}/v1/blobs/{hash}");
        assert_eq!(
            client
                .put(&url)
                .bearer_auth(token)
                .body("wrong")
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::UNPROCESSABLE_ENTITY
        );
        assert_eq!(
            client
                .get(&url)
                .bearer_auth(token)
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::NOT_FOUND
        );
        for _ in 0..2 {
            assert_eq!(
                client
                    .put(&url)
                    .bearer_auth(token)
                    .body(bytes.to_vec())
                    .send()
                    .await
                    .unwrap()
                    .status(),
                StatusCode::CREATED
            );
        }
        let response = client.get(&url).bearer_auth(token).send().await.unwrap();
        assert_eq!(response.content_length(), Some(bytes.len() as u64));
        assert_eq!(response.bytes().await.unwrap().as_ref(), bytes);
        let missing: MissingBlobs = client
            .post(format!("{address}/v1/blobs/missing"))
            .bearer_auth(token)
            .json(&MissingBlobs { hashes: vec![hash] })
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(missing.hashes.is_empty());
        task.abort();
    }

    fn requester() -> TokenRequest {
        TokenRequest { name: "laptop".into(), role: Role::Requester, worker_id: None }
    }
    fn bound(worker: &str) -> TokenRequest {
        TokenRequest { name: format!("{worker}-token"), role: Role::Worker, worker_id: Some(worker.into()) }
    }

    #[test]
    fn scoped_tokens_resolve_until_revoked_and_store_only_hashes() {
        let (dir, mut store) = test_store();
        assert_eq!(store.resolve("test-token-long-enough"), Some(pool_principal()));
        assert_eq!(store.resolve("nope"), None);
        let created = store.create_token(requester(), &pool_principal()).unwrap();
        assert!(created.secret.starts_with("ylcc_") && created.secret.len() == 69);
        let principal = store.resolve(&created.secret).unwrap();
        assert_eq!(principal.role, Role::Requester);
        assert_eq!(principal.token_id.as_deref(), Some(created.token.id.as_str()));
        let stored: String = store
            .db
            .query_row("SELECT hash || data FROM tokens", [], |row| row.get(0))
            .unwrap();
        assert!(!stored.contains(&created.secret));
        assert!(store.create_token(requester(), &pool_principal()).is_err(), "duplicate active name");
        store.revoke_token(&created.token.id, &pool_principal()).unwrap();
        assert_eq!(store.resolve(&created.secret), None);
        assert!(store.revoke_token(&created.token.id, &pool_principal()).is_ok(), "idempotent");
        // Revocation survives a Hub restart.
        drop(store);
        let mut store = Store::open(dir.path().into(), "test-token-long-enough".into()).unwrap();
        assert_eq!(store.resolve(&created.secret), None);
        assert!(store.list_tokens().unwrap()[0].revoked_at.is_some());
    }

    #[test]
    fn token_requests_are_validated_and_pool_is_reserved() {
        let (_dir, mut store) = test_store();
        let by = pool_principal();
        let reserved = TokenRequest { name: "pool".into(), ..requester() };
        assert!(store.create_token(reserved, &by).is_err());
        let unbound = TokenRequest { worker_id: None, ..bound("w") };
        assert!(store.create_token(unbound, &by).is_err());
        let misbound = TokenRequest { worker_id: Some("w".into()), ..requester() };
        assert!(store.create_token(misbound, &by).is_err());
        let invalid_name = TokenRequest { name: "../x".into(), ..requester() };
        assert!(store.create_token(invalid_name, &by).is_err());
    }

    #[test]
    fn worker_tokens_connect_only_as_their_worker() {
        let (_dir, mut store) = test_store();
        let created = store.create_token(bound("builder"), &pool_principal()).unwrap();
        let principal = store.resolve(&created.secret).unwrap();
        let (tx, _rx) = mpsc::unbounded_channel();
        let error = store
            .connect("other".into(), caps(), 1, vec![], vec![], String::new(), tx, &principal, false)
            .unwrap_err();
        assert!(error.to_string().contains("bound to worker builder"));
        let (tx, _rx) = mpsc::unbounded_channel();
        store
            .connect("builder".into(), caps(), 1, vec![], vec![], String::new(), tx, &principal, false)
            .unwrap();
        let laptop = store.create_token(requester(), &pool_principal()).unwrap();
        let laptop = store.resolve(&laptop.secret).unwrap();
        let (tx, _rx) = mpsc::unbounded_channel();
        assert!(store
            .connect("x".into(), caps(), 1, vec![], vec![], String::new(), tx, &laptop, false)
            .is_err());
    }

    #[test]
    fn revoking_a_worker_token_disconnects_it_and_blocks_a_pending_hello() {
        let (_dir, mut store) = test_store();
        let created = store.create_token(bound("builder"), &pool_principal()).unwrap();
        let principal = store.resolve(&created.secret).unwrap();
        let (tx, mut rx) = mpsc::unbounded_channel();
        store
            .connect("builder".into(), caps(), 1, vec![], vec![], String::new(), tx, &principal, false)
            .unwrap();
        let job = store.add_job(spec(), None).unwrap();
        assert!(matches!(rx.try_recv(), Ok(HubMessage::Run { .. })));
        store.revoke_token(&created.token.id, &pool_principal()).unwrap();
        assert!(!store.sessions.contains_key("builder"));
        assert!(!store.workers().unwrap()[0].online);
        assert_eq!(store.job(&job.id).unwrap().unwrap().state, "unknown");
        // A socket authenticated before the revoke cannot complete its hello afterwards.
        let (tx, _rx) = mpsc::unbounded_channel();
        let error = store
            .connect("builder".into(), caps(), 1, vec![], vec![], String::new(), tx, &principal, false)
            .unwrap_err();
        assert!(error.to_string().contains("revoked"));
    }

    #[test]
    fn audit_records_actions_and_throttles_worker_events_per_token() {
        let (_dir, mut store) = test_store();
        let by = pool_principal();
        let created = store.create_token(bound("builder"), &by).unwrap();
        let principal = store.resolve(&created.secret).unwrap();
        for attempt in 0..(WORKER_AUDIT_PER_HOUR + 10) {
            store
                .audit_worker(&principal, "worker.rejected", &format!("id-{attempt}"), None)
                .unwrap();
        }
        let events = store.audit_events(1000, None).unwrap();
        let rejected = events.iter().filter(|e| e.action == "worker.rejected").count();
        assert_eq!(rejected, WORKER_AUDIT_PER_HOUR as usize);
        assert_eq!(events.iter().filter(|e| e.action == "worker.audit_suppressed").count(), 1);
        let created_event = events.iter().find(|e| e.action == "token.create").unwrap();
        assert_eq!(created_event.actor, "pool");
        assert_eq!(created_event.target, created.token.id);
        assert_eq!(events[0].seq, events.iter().map(|e| e.seq).max().unwrap(), "newest first");
        let older = store.audit_events(5, Some(events[0].seq)).unwrap();
        assert!(older.iter().all(|e| e.seq < events[0].seq) && older.len() == 5);
    }

    #[test]
    fn expired_jobs_go_with_the_files_only_they_used() {
        let (_dir, mut store) = test_store();
        let _worker = worker(&mut store, "one");
        let age = |store: &Store, file: &FileEntry| std::fs::File::options().write(true).open(store.blobs.join(&file.hash))
            .unwrap().set_modified(SystemTime::now() - 2 * JOB_RETENTION).unwrap();
        let names = ["unused", "queued", "then", "recent", "old", "fresh"];
        let [unused, queued, then, recent, old, fresh] = names.map(|name| blob(&store, name, name.as_bytes()));
        let next = JobSpec { inputs: vec![then.clone()], ..spec() };
        store.add_job(JobSpec { inputs: vec![queued.clone()], then: vec![next], ..spec() }, None).unwrap();
        for (file, updated) in [(&recent, now()), (&old, now() - 2 * JOB_RETENTION.as_secs())] {
            let job = store.add_job(JobSpec { inputs: vec![file.clone()], ..spec() }, None).unwrap();
            store.db.execute("UPDATE jobs SET data=json_set(data,'$.state','succeeded','$.updated_at',?2) WHERE id=?1",
                params![job.id, updated as i64]).unwrap();
        }
        for file in [&unused, &queued, &then, &recent, &old] { age(&store, file); }
        store.db.execute("INSERT INTO logs(job,attempt,seq,data) SELECT id,'a',1,'{}' FROM jobs", []).unwrap();
        let blobs = store.blobs.clone();
        let state = Arc::new(Mutex::new(store));
        assert_eq!(expire_jobs(&state, SystemTime::now() - JOB_RETENTION).unwrap(), 1);
        for table in ["jobs", "job_inputs", "logs"] {
            let left: i64 = state.lock().unwrap().db.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0)).unwrap();
            assert_eq!(left, 2, "{table}: only the unfinished and recent jobs stay");
        }
        let removed = expire_blobs(&state, SystemTime::now() - JOB_RETENTION).unwrap();
        assert_eq!(removed, (2, unused.size + old.size));
        for file in [&queued, &then, &recent, &fresh] { assert!(blobs.join(&file.hash).is_file(), "{}", file.path); }
        for file in [&unused, &old] { assert!(!blobs.join(&file.hash).exists(), "{}", file.path); }
        // Submitting again restarts the retention of a file that only old jobs used.
        age(&state.lock().unwrap(), &recent);
        state.lock().unwrap().validate_files(std::slice::from_ref(&recent)).unwrap();
        state.lock().unwrap().db.execute("DELETE FROM jobs", []).unwrap();
        expire_blobs(&state, SystemTime::now() - JOB_RETENTION).unwrap();
        assert!(blobs.join(&recent.hash).is_file());
    }

    #[test]
    fn audit_prunes_to_retention() {
        let (_dir, mut store) = test_store();
        for _ in 0..(AUDIT_RETENTION + 150) {
            store.audit(&pool_principal(), "job.cancel", "x", None).unwrap();
        }
        let count: i64 = store.db.query_row("SELECT COUNT(*) FROM audit", [], |r| r.get(0)).unwrap();
        assert!(count <= AUDIT_RETENTION + 100, "{count}");
    }

    async fn call(app: &Router, method: &str, uri: &str, token: Option<&str>, body: &str) -> (StatusCode, serde_json::Value) {
        use tower::ServiceExt;
        let mut request = axum::http::Request::builder().method(method).uri(uri);
        if let Some(token) = token {
            request = request.header(header::AUTHORIZATION, format!("Bearer {token}"));
        }
        if !body.is_empty() {
            request = request.header(header::CONTENT_TYPE, "application/json");
        }
        let response = app.clone().oneshot(request.body(Body::from(body.to_string())).unwrap()).await.unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
        (status, serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null))
    }

    #[tokio::test]
    async fn worker_socket_accepts_a_pool_token_with_the_dashboard_access_prefix() {
        let (_dir, mut store) = test_store();
        let token = "ylcc_access_example_pool_token";
        store.token = token.into();
        let app = router(Arc::new(Mutex::new(store)));
        let (status, _) = call(&app, "GET", "/v1/worker/ws", Some(token), "").await;
        // Authentication succeeds and the WebSocket extractor rejects the missing upgrade.
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn password_session_survives_restart_and_revokes_only_its_own_access_on_logout() {
        use tower::ServiceExt;
        let (dir, mut store) = test_store();
        let digest = "a".repeat(64);
        store.set_dashboard_password(&digest, &pool_principal()).unwrap();
        let state = Arc::new(Mutex::new(store));
        let app = router(state.clone());
        let path = "/v1/dashboard-session";
        let who = "/v1/whoami";
        let exchange = |method: &str, id: &str, cookie: &str| {
            let request = axum::http::Request::builder().method(method).uri(path)
                .header("x-ylcc-session", id).header(header::COOKIE, cookie)
                .body(Body::empty()).unwrap();
            app.clone().oneshot(request)
        };
        let sign_in = || {
            let request = axum::http::Request::post(path)
                .header(header::AUTHORIZATION, format!("Bearer {digest}"))
                .header(header::ORIGIN, "https://example.org")
                .body(Body::empty()).unwrap();
            app.clone().oneshot(request)
        };
        let body = |r: Response| async move {
            let bytes = axum::body::to_bytes(r.into_body(), 4096).await.unwrap();
            serde_json::from_slice::<serde_json::Value>(&bytes).unwrap()
        };
        for bad in [None, Some("test-token-long-enough"), Some("incorrect")] {
            assert_eq!(call(&app, "POST", path, bad, "").await.0, StatusCode::UNAUTHORIZED);
        }
        let login = sign_in().await.unwrap();
        assert_eq!(login.status(), StatusCode::OK);
        assert_eq!(login.headers()[header::CACHE_CONTROL], "no-store");
        let cookie = login.headers()[header::SET_COOKIE].to_str().unwrap().to_owned();
        for part in ["HttpOnly", "Secure", "SameSite=Strict", "Path=/v1/dashboard-session", "Max-Age=31536000"] {
            assert!(cookie.contains(part), "{part}");
        }
        let cookie = cookie.split(';').next().unwrap();
        let login = body(login).await;
        let id = login["id"].as_str().unwrap();
        let access = login["access_token"].as_str().unwrap();
        assert_eq!(login["expires_in"], 900);
        assert!(!login.to_string().contains(cookie.split_once('=').unwrap().1));
        let (status, principal) = call(&app, "GET", who, Some(access), "").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(principal["name"], "dashboard-password");
        for (method, url) in [("POST", path), ("GET", "/v1/worker/ws")] {
            assert_eq!(call(&app, method, url, Some(access), "").await.0, StatusCode::UNAUTHORIZED);
        }
        assert_eq!(call(&app, "GET", who, Some(cookie.split_once('=').unwrap().1), "").await.0, StatusCode::UNAUTHORIZED);
        for (nonce, value) in [("", cookie), (id, ""), ("00000000000000000000000000000000", cookie)] {
            assert_eq!(exchange("PUT", nonce, value).await.unwrap().status(), StatusCode::UNAUTHORIZED);
        }
        {
            let mut store = state.lock().unwrap();
            store.dashboard_access.get_mut(&token_hash(access)).unwrap().expires_at = now();
            store.db.execute("UPDATE dashboard_sessions SET expires_at=?1", [now() + 60]).unwrap();
        }
        assert_eq!(call(&app, "GET", who, Some(access), "").await.0, StatusCode::UNAUTHORIZED);
        let renewed = exchange("PUT", id, cookie).await.unwrap();
        assert_eq!(renewed.status(), StatusCode::OK);
        assert!(renewed.headers()[header::SET_COOKIE].to_str().unwrap().contains("Max-Age=31536000"));
        let expiry: u64 = state.lock().unwrap().db.query_row("SELECT expires_at FROM dashboard_sessions", [], |row| row.get(0)).unwrap();
        assert!(expiry > now() + 364 * 86400);
        *state.lock().unwrap() = Store::open(dir.path().into(), "test-token-long-enough".into()).unwrap();
        let tab1 = body(exchange("PUT", id, cookie).await.unwrap()).await;
        let tab2 = body(exchange("PUT", id, cookie).await.unwrap()).await;
        let other = body(sign_in().await.unwrap()).await;
        for tab in [&tab1, &tab2, &other] {
            assert_eq!(call(&app, "GET", who, tab["access_token"].as_str(), "").await.0, StatusCode::OK);
        }
        let logout = exchange("DELETE", id, cookie).await.unwrap();
        assert_eq!(logout.status(), StatusCode::NO_CONTENT);
        assert!(logout.headers()[header::SET_COOKIE].to_str().unwrap().contains("Max-Age=0;"));
        for tab in [&tab1, &tab2] {
            assert_eq!(call(&app, "GET", who, tab["access_token"].as_str(), "").await.0, StatusCode::UNAUTHORIZED);
        }
        assert_eq!(exchange("PUT", id, cookie).await.unwrap().status(), StatusCode::UNAUTHORIZED);
        assert_eq!(call(&app, "GET", who, other["access_token"].as_str(), "").await.0, StatusCode::OK);
    }

    #[tokio::test]
    async fn password_change_removal_revocation_and_inactivity_end_refresh() {
        use tower::ServiceExt;
        for reason in ["change", "delete", "revoke", "expire"] {
            let (_dir, mut store) = test_store();
            let digest = "a".repeat(64);
            let admin = pool_principal();
            store.set_dashboard_password(&digest, &admin).unwrap();
            let state = Arc::new(Mutex::new(store));
            let app = router(state.clone());
            let path = "/v1/dashboard-session";
            let request = axum::http::Request::post(path).header(header::AUTHORIZATION, format!("Bearer {digest}"))
                .body(Body::empty()).unwrap();
            let login = app.clone().oneshot(request).await.unwrap();
            let cookie = login.headers()[header::SET_COOKIE].to_str().unwrap().split(';').next().unwrap().to_string();
            let bytes = axum::body::to_bytes(login.into_body(), 4096).await.unwrap();
            let data: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            {
                let mut store = state.lock().unwrap();
                match reason {
                    "change" => store.set_dashboard_password(&"b".repeat(64), &admin).unwrap(),
                    "delete" => store.delete_dashboard_password(&admin).unwrap(),
                    "revoke" => {store.revoke_token(dashboard::PASSWORD_ID, &admin).unwrap();}
                    _ => {store.db.execute("UPDATE dashboard_sessions SET expires_at=?1", [now()]).unwrap();}
                }
                if reason != "expire" {
                    store.set_dashboard_password(&digest, &admin).unwrap();
                    assert!(store.resolve(data["access_token"].as_str().unwrap()).is_none());
                }
            }
            let request = axum::http::Request::put(path).header("x-ylcc-session", data["id"].as_str().unwrap())
                .header(header::COOKIE, cookie).body(Body::empty()).unwrap();
            assert_eq!(app.oneshot(request).await.unwrap().status(), StatusCode::UNAUTHORIZED, "{reason}");
        }
    }

    #[tokio::test]
    async fn roles_gate_endpoints_and_submissions_record_the_token_name() {
        let (_dir, mut store) = test_store();
        let laptop = store.create_token(requester(), &pool_principal()).unwrap().secret;
        let builder = store.create_token(bound("builder"), &pool_principal()).unwrap().secret;
        worker(&mut store, "w1");
        let state = Arc::new(Mutex::new(store));
        let app = router(state.clone());
        let pool = Some("test-token-long-enough");
        let hash = "0".repeat(64);
        let blob = format!("/v1/blobs/{hash}");
        for (method, uri, token, expected) in [
            ("GET", "/v1/workers", None, StatusCode::UNAUTHORIZED),
            ("GET", "/v1/workers", Some("wrong"), StatusCode::UNAUTHORIZED),
            ("GET", "/v1/workers", pool, StatusCode::OK),
            ("GET", "/v1/workers", Some(laptop.as_str()), StatusCode::OK),
            ("GET", "/v1/workers", Some(builder.as_str()), StatusCode::FORBIDDEN),
            ("GET", "/v1/jobs", Some(builder.as_str()), StatusCode::FORBIDDEN),
            ("DELETE", "/v1/workers/w1", Some(laptop.as_str()), StatusCode::FORBIDDEN),
            ("DELETE", "/v1/environments/x", Some(laptop.as_str()), StatusCode::FORBIDDEN),
            ("GET", "/v1/tokens", Some(laptop.as_str()), StatusCode::FORBIDDEN),
            ("GET", "/v1/audit", Some(laptop.as_str()), StatusCode::FORBIDDEN),
            ("GET", "/v1/releases/latest", None, StatusCode::UNAUTHORIZED),
            ("GET", "/v1/releases/latest", Some(laptop.as_str()), StatusCode::FORBIDDEN),
            ("GET", "/v1/releases/latest", Some(builder.as_str()), StatusCode::FORBIDDEN),
            ("GET", "/v1/tokens", pool, StatusCode::OK),
            ("GET", "/v1/audit?limit=5", pool, StatusCode::OK),
            ("GET", "/v1/audit?bogus=1", pool, StatusCode::BAD_REQUEST),
            ("GET", blob.as_str(), Some(builder.as_str()), StatusCode::NOT_FOUND),
            ("GET", blob.as_str(), Some(laptop.as_str()), StatusCode::NOT_FOUND),
            ("GET", "/v1/worker/ws", Some(laptop.as_str()), StatusCode::FORBIDDEN),
            ("GET", "/v1/whoami", Some(builder.as_str()), StatusCode::OK),
        ] {
            let (status, body) = call(&app, method, uri, token, "").await;
            assert_eq!(status, expected, "{method} {uri} with {token:?}: {body}");
        }
        for token in [Some(laptop.as_str()), Some(builder.as_str())] {
            assert_eq!(call(&app, "POST", "/v1/workers/w1/update", token, r#"{"version":"v0.5.7"}"#).await.0, StatusCode::FORBIDDEN);
        }
        let (status, body) = call(&app, "GET", "/v1/whoami", Some(&laptop), "").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["name"], "laptop");
        assert_eq!(body["role"], "requester");
        let (status, body) = call(&app, "GET", "/v1/workers", Some(&builder), "").await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert!(body["error"].as_str().unwrap().contains("role (worker)"));

        // The submitter comes from the token, never from the request body.
        let (status, job) = call(&app, "POST", "/v1/jobs", Some(&laptop), r#"{"command":["true"],"environment":null,"container":null,"timeout_secs":null,"submitted_by":"someone-else"}"#).await;
        assert_eq!(status, StatusCode::OK, "{job}");
        assert_eq!(job["submitted_by"], "laptop");
        let events = state.lock().unwrap().audit_events(10, None).unwrap();
        let submit = events.iter().find(|e| e.action == "job.submit").unwrap();
        assert_eq!((submit.actor.as_str(), submit.target.as_str()), ("laptop", job["id"].as_str().unwrap()));

        // Token management round trip through the API.
        let (status, created) = call(&app, "POST", "/v1/tokens", pool, r#"{"name":"ci","role":"requester"}"#).await;
        assert_eq!(status, StatusCode::OK, "{created}");
        let secret = created["secret"].as_str().unwrap().to_string();
        let id = created["token"]["id"].as_str().unwrap().to_string();
        assert_eq!(call(&app, "GET", "/v1/jobs", Some(&secret), "").await.0, StatusCode::OK);
        let (status, revoked) = call(&app, "DELETE", &format!("/v1/tokens/{id}"), pool, "").await;
        assert_eq!(status, StatusCode::OK);
        assert!(revoked["revoked_at"].is_u64());
        assert_eq!(call(&app, "GET", "/v1/jobs", Some(&secret), "").await.0, StatusCode::UNAUTHORIZED);
        let (_, listed) = call(&app, "GET", "/v1/tokens", pool, "").await;
        assert!(listed.as_array().unwrap().iter().all(|t| t.get("secret").is_none() && t.get("hash").is_none()));
    }

    #[tokio::test]
    async fn hub_routes_around_worker_policies_and_rejects_jobs_no_worker_allows() {
        let (_dir, mut store) = test_store();
        let mut restricted = caps();
        restricted.policy = Some(crate::policy::Policy::parse("version: 1\ncommands: [[\"true\"]]\nenvironments: []\n").unwrap());
        let (tx, mut strict_rx) = mpsc::unbounded_channel();
        store
            .connect("strict".into(), restricted, 1, vec![], vec![], String::new(), tx, &pool_principal(), false)
            .unwrap();
        let denied = JobSpec { command: vec!["sh".into(), "-c".into(), "x".into()], ..spec() };
        let error = store.add_job(denied.clone(), None).unwrap_err();
        assert!(error.1.contains("strict: command [\"sh\",\"-c\",\"x\"] is not allowed by worker policy"), "{}", error.1);
        let allowed = store.add_job(JobSpec { command: vec!["true".into()], ..spec() }, None).unwrap();
        assert!(matches!(strict_rx.try_recv(), Ok(HubMessage::Run { job, .. }) if job.id == allowed.id));
        let (_open, mut open_rx) = worker(&mut store, "open");
        let routed = store.add_job(denied, None).unwrap();
        assert!(matches!(open_rx.try_recv(), Ok(HubMessage::Run { job, .. }) if job.id == routed.id));
        assert!(strict_rx.try_recv().is_err());

        // Explicit preparation checks only the environment against each worker's policy.
        let state = Arc::new(Mutex::new(store));
        let environment = Environment { id: "native".into(), revision: "1".into(), setup: vec!["true".into()], ..Default::default() };
        let _ = upsert_environment(State(state.clone()), Extension(pool_principal()), Json(environment)).await.unwrap();
        let prepared = prepare(State(state.clone()), Extension(pool_principal()), Path("native".into()), Json(PrepareRequest::default()))
            .await
            .unwrap();
        assert_eq!(prepared.0.iter().map(|s| s.worker_id.as_str()).collect::<Vec<_>>(), ["open"]);
        let error = prepare(State(state), Extension(pool_principal()), Path("native".into()), Json(PrepareRequest { worker_id: Some("strict".into()) }))
            .await
            .unwrap_err();
        assert!(error.1.contains("environment native"), "{}", error.1);
    }
}

#[cfg(not(dashboard_assets))]
async fn dashboard_asset(Path(_path): Path<String>) -> Response {
    StatusCode::NOT_FOUND.into_response()
}
