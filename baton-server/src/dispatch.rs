use std::{
    collections::{HashMap, HashSet},
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};

use axum::{
    extract::State,
    http::{HeaderMap, StatusCode},
    Json,
};
use rand::{distributions::Alphanumeric, Rng};
use rusqlite::{params, Connection, OptionalExtension};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::{protocol::now_ms, ws::AppState};

type Result<T> = std::result::Result<T, &'static str>;

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Project {
    key: String,
    url_prefixes: Vec<String>,
    chat_ids: Vec<String>,
    sender_ids: Vec<String>,
    worker_ids: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    projects: Vec<Project>,
    #[serde(default, rename = "workerTokens")]
    worker_tokens: HashMap<String, String>,
}

pub struct Dispatch {
    connection: Mutex<Connection>,
    token: String,
    settings: Settings,
}

fn field<'a>(value: &'a Value, key: &str, max: usize) -> Result<&'a str> {
    value
        .get(key)
        .and_then(Value::as_str)
        .filter(|text| !text.trim().is_empty() && text.len() <= max)
        .ok_or("invalid_request")
}

fn identifier(value: &Value, key: &str) -> Result<String> {
    let text = field(value, key, 256)?;
    if !text
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    {
        return Err("invalid_request");
    }
    Ok(text.to_owned())
}

fn link(value: &str) -> Result<(String, String)> {
    if value.len() > 4096 || value.contains(['@', '\\', '#']) {
        return Err("invalid_url");
    }
    let uri = value
        .parse::<axum::http::Uri>()
        .map_err(|_| "invalid_url")?;
    if uri.scheme_str() != Some("https") || uri.port_u16().is_some_and(|port| port != 443) {
        return Err("invalid_url");
    }
    let host = uri
        .host()
        .filter(|host| !host.is_empty())
        .ok_or("invalid_url")?
        .to_ascii_lowercase();
    let path = uri.path().to_owned();
    let lower = path.to_ascii_lowercase();
    if lower.contains("%2f")
        || lower.contains("%2e")
        || path.split('/').any(|part| matches!(part, "." | ".."))
    {
        return Err("invalid_url");
    }
    Ok((host, path))
}

fn prefix_matches(prefix: &str, value: &str) -> bool {
    match (link(prefix), link(value)) {
        (Ok((prefix_host, prefix_path)), Ok((host, path))) => {
            let prefix_path = prefix_path.trim_end_matches('/');
            host == prefix_host
                && (path == prefix_path || path.starts_with(&format!("{prefix_path}/")))
        }
        _ => false,
    }
}

fn sql<T>(value: rusqlite::Result<T>) -> Result<T> {
    value.map_err(|_| "dispatch_unavailable")
}

fn source(data: &Value) -> Result<Value> {
    let value = data.get("source").ok_or("invalid_request")?;
    let mut result = json!({"chatId":identifier(value,"chatId")?,"messageId":identifier(value,"messageId")?,"senderId":identifier(value,"senderId")?});
    if value.get("rootId").is_some_and(|root| !root.is_null()) {
        result["rootId"] = json!(identifier(value, "rootId")?);
    }
    Ok(result)
}

fn job(connection: &Connection, id: &str) -> Result<Value> {
    sql(connection
        .query_row(
            "SELECT id,project,status,round,body,worker,manifest FROM dispatch_jobs WHERE id=?1",
            [id],
            |row| {
                let body: String = row.get(4)?;
                let mut value: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
                value["id"] = row.get::<_, String>(0)?.into();
                value["project"] = row.get::<_, String>(1)?.into();
                value["status"] = row.get::<_, String>(2)?.into();
                value["round"] = row.get::<_, i64>(3)?.into();
                value["worker"] =
                    serde_json::to_value(row.get::<_, Option<String>>(5)?).unwrap_or(Value::Null);
                let manifest: Option<String> = row.get(6)?;
                if let Some(manifest) = manifest {
                    value["manifest"] = serde_json::from_str(&manifest).unwrap_or(Value::Null);
                }
                Ok(value)
            },
        )
        .optional())?
    .ok_or("not_found")
}

fn event(connection: &Connection, id: &str, job: &Value, kind: &str, text: &str) -> Result<()> {
    let payload = json!({"id":id,"jobId":job["id"],"round":job["round"],"kind":kind,"text":text,"source":job["source"]});
    sql(connection.execute("INSERT INTO dispatch_events(id,job_id,payload,state,created_at) VALUES(?1,?2,?3,'pending',?4)",params![id,job["id"].as_str(),payload.to_string(),now_ms()]))?;
    Ok(())
}

fn token_matches(expected: &str, supplied: &str) -> bool {
    let expected = expected.as_bytes();
    let supplied = supplied.as_bytes();
    let mut difference = expected.len() ^ supplied.len();
    for (index, byte) in expected.iter().enumerate() {
        difference |= usize::from(*byte ^ supplied.get(index).copied().unwrap_or(0));
    }
    difference == 0
}

fn active_job(
    connection: &Connection,
    project: &str,
    source: &Value,
    url: &str,
    excluding: Option<&str>,
) -> Result<Option<Value>> {
    let mut statement = sql(connection.prepare("SELECT id FROM dispatch_jobs WHERE project=?1 AND status NOT IN ('failed','cancelled','completed','delivered') AND (?2 IS NULL OR id<>?2) ORDER BY created_at"))?;
    let ids = sql(statement.query_map(params![project, excluding], |row| row.get::<_, String>(0)))?;
    let canonical = link(url)?;
    for id in ids {
        let candidate = job(connection, &sql(id)?)?;
        if candidate["source"]["chatId"] == source["chatId"]
            && candidate["workItemUrl"]
                .as_str()
                .and_then(|url| link(url).ok())
                .as_ref()
                == Some(&canonical)
        {
            return Ok(Some(candidate));
        }
    }
    Ok(None)
}

fn validate_manifest(manifest: &Value) -> Result<()> {
    let object = manifest
        .as_object()
        .filter(|object| object.len() == 1)
        .ok_or("invalid_manifest")?;
    let repositories = object
        .get("repositories")
        .and_then(Value::as_array)
        .filter(|repositories| !repositories.is_empty() && repositories.len() <= 20)
        .ok_or("invalid_manifest")?;
    if manifest.to_string().len() > 16384 {
        return Err("invalid_manifest");
    }
    let mut keys = HashSet::new();
    for repository in repositories {
        let object = repository
            .as_object()
            .filter(|object| object.len() == 6)
            .ok_or("invalid_manifest")?;
        let key = field(repository, "key", 64).map_err(|_| "invalid_manifest")?;
        if !keys.insert(key)
            || matches!(key, "." | "..")
            || !key
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
        {
            return Err("invalid_manifest");
        }
        for name in ["baseRef", "targetRef", "branch"] {
            let reference = field(repository, name, 1024).map_err(|_| "invalid_manifest")?;
            if reference.starts_with(['/', '\\', '-'])
                || reference.contains(['\\', ':'])
                || reference
                    .chars()
                    .any(|character| character.is_control() || character.is_whitespace())
                || reference
                    .split('/')
                    .any(|segment| matches!(segment, "" | "." | ".."))
            {
                return Err("invalid_manifest");
            }
        }
        let sha = field(repository, "sha", 64).map_err(|_| "invalid_manifest")?;
        if !matches!(sha.len(), 40 | 64)
            || !sha.bytes().all(|byte| byte.is_ascii_hexdigit())
            || object.get("writable").and_then(Value::as_bool).is_none()
        {
            return Err("invalid_manifest");
        }
    }
    Ok(())
}

impl Dispatch {
    pub fn from_env(path: &Path) -> Result<Option<Arc<Self>>> {
        let token = std::env::var("BATON_BRIDGE_TOKEN")
            .ok()
            .filter(|value| !value.is_empty());
        let config = std::env::var("BATON_DISPATCH_CONFIG")
            .ok()
            .filter(|value| !value.is_empty());
        match (token, config) {
            (None, None) => Ok(None),
            (Some(token), Some(path_config)) => {
                let bytes = std::fs::read(path_config).map_err(|_| "dispatch_config_unreadable")?;
                if bytes.len() > 65536 {
                    return Err("dispatch_config_too_large");
                }
                let settings =
                    serde_json::from_slice(&bytes).map_err(|_| "dispatch_config_invalid")?;
                Ok(Some(Arc::new(Self::open(path, token, settings)?)))
            }
            _ => Err("dispatch_config_incomplete"),
        }
    }

    fn open(path: impl AsRef<Path>, token: String, settings: Value) -> Result<Self> {
        if token.len() < 32 {
            return Err("dispatch_token_invalid");
        }
        let settings: Settings =
            serde_json::from_value(settings).map_err(|_| "dispatch_config_invalid")?;
        if settings.projects.len() > 20 {
            return Err("dispatch_config_invalid");
        }
        let mut keys = std::collections::HashSet::new();
        for project in &settings.projects {
            if project.key.is_empty()
                || project.key.len() > 64
                || !keys.insert(&project.key)
                || !project
                    .key
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
                || [
                    &project.chat_ids,
                    &project.sender_ids,
                    &project.worker_ids,
                    &project.url_prefixes,
                ]
                .iter()
                .any(|items| items.is_empty() || items.len() > 100)
                || project
                    .url_prefixes
                    .iter()
                    .any(|prefix| link(prefix).is_err())
                || project.worker_ids.iter().any(|worker| {
                    settings
                        .worker_tokens
                        .get(worker)
                        .is_none_or(|token| token.trim().chars().count() < 32)
                })
            {
                return Err("dispatch_config_invalid");
            }
        }
        let connection = sql(Connection::open(path))?;
        sql(connection.busy_timeout(Duration::from_millis(500)))?;
        sql(connection.execute_batch("PRAGMA journal_mode=WAL;
          CREATE TABLE IF NOT EXISTS dispatch_jobs(id TEXT PRIMARY KEY,project TEXT NOT NULL,status TEXT NOT NULL,round INTEGER NOT NULL,body TEXT NOT NULL,worker TEXT,manifest TEXT,created_at INTEGER NOT NULL,updated_at INTEGER NOT NULL);
          CREATE TABLE IF NOT EXISTS dispatch_requests(id TEXT PRIMARY KEY,job_id TEXT NOT NULL,body TEXT NOT NULL);
          CREATE TABLE IF NOT EXISTS dispatch_inputs(id TEXT PRIMARY KEY,job_id TEXT NOT NULL,round INTEGER NOT NULL,text TEXT NOT NULL,acked INTEGER NOT NULL DEFAULT 0);
          CREATE TABLE IF NOT EXISTS dispatch_events(id TEXT PRIMARY KEY,job_id TEXT NOT NULL,payload TEXT NOT NULL,state TEXT NOT NULL,created_at INTEGER NOT NULL);
          CREATE TABLE IF NOT EXISTS dispatch_replies(chat_id TEXT NOT NULL,message_id TEXT NOT NULL,job_id TEXT NOT NULL,PRIMARY KEY(chat_id,message_id));
          CREATE INDEX IF NOT EXISTS dispatch_job_queue ON dispatch_jobs(status,created_at);
          CREATE INDEX IF NOT EXISTS dispatch_notifications ON dispatch_events(state,created_at);"))?;
        Ok(Self {
            connection: Mutex::new(connection),
            token,
            settings,
        })
    }

    fn project(&self, key: &str) -> Result<&Project> {
        self.settings
            .projects
            .iter()
            .find(|project| project.key == key)
            .ok_or("project_not_configured")
    }

    fn authorize(&self, project: &Project, source: &Value) -> Result<()> {
        if !project
            .chat_ids
            .iter()
            .any(|id| Some(id.as_str()) == source["chatId"].as_str())
            || !project
                .sender_ids
                .iter()
                .any(|id| Some(id.as_str()) == source["senderId"].as_str())
        {
            return Err("forbidden");
        }
        Ok(())
    }

    fn request_existing(connection: &Connection, id: &str, data: &Value) -> Result<Option<Value>> {
        let existing: Option<(String, String)> = sql(connection
            .query_row(
                "SELECT job_id,body FROM dispatch_requests WHERE id=?1",
                [id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional())?;
        match existing {
            Some((job_id, body))
                if serde_json::from_str::<Value>(&body).ok().as_ref() == Some(data) =>
            {
                Ok(Some(job(connection, &job_id)?))
            }
            Some(_) => Err("conflict"),
            None => Ok(None),
        }
    }

    pub fn bridge(&self, action: &str, data: Value) -> Result<Value> {
        if data.to_string().len() > 32768 {
            return Err("invalid_request");
        }
        let mut connection = self.connection.lock().map_err(|_| "dispatch_unavailable")?;
        match action {
            "submit" => {
                let source = source(&data)?;
                let request = identifier(&data, "requestId")?;
                let text = field(&data, "text", 8192)?;
                let url = field(&data, "workItemUrl", 4096)?;
                link(url)?;
                let candidates: Vec<_> = self
                    .settings
                    .projects
                    .iter()
                    .filter(|project| {
                        project
                            .url_prefixes
                            .iter()
                            .any(|prefix| prefix_matches(prefix, url))
                    })
                    .collect();
                if candidates.len() != 1 {
                    return Err("project_not_configured");
                }
                let project = candidates[0];
                self.authorize(project, &source)?;
                let transaction =
                    sql(connection
                        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate))?;
                if let Some(job) = Self::request_existing(&transaction, &request, &data)? {
                    return Ok(json!({"job":job,"created":false}));
                }
                let existing = active_job(&transaction, &project.key, &source, url, None)?;
                let (job, created) = if let Some(job) = existing {
                    (job, false)
                } else {
                    let count:i64=sql(transaction.query_row("SELECT COUNT(*) FROM dispatch_jobs WHERE status NOT IN ('completed','cancelled','failed','delivered')",[],|row|row.get(0)))?;
                    if count >= 200 {
                        return Err("capacity_exceeded");
                    }
                    let suffix: String = rand::thread_rng()
                        .sample_iter(&Alphanumeric)
                        .take(20)
                        .map(char::from)
                        .collect();
                    let id = format!("job-{suffix}");
                    let body = json!({"text":text,"workItemUrl":url,"source":source});
                    sql(transaction.execute(
                        "INSERT INTO dispatch_jobs VALUES(?1,?2,'queued',1,?3,NULL,NULL,?4,?4)",
                        params![id, project.key, body.to_string(), now_ms()],
                    ))?;
                    (job(&transaction, &id)?, true)
                };
                sql(transaction.execute(
                    "INSERT INTO dispatch_requests VALUES(?1,?2,?3)",
                    params![request, job["id"].as_str(), data.to_string()],
                ))?;
                sql(transaction.execute(
                    "INSERT OR IGNORE INTO dispatch_replies VALUES(?1,?2,?3)",
                    params![
                        source["chatId"].as_str(),
                        source["messageId"].as_str(),
                        job["id"].as_str()
                    ],
                ))?;
                sql(transaction.commit())?;
                Ok(json!({"job":job,"created":created}))
            }
            "input" | "status" => {
                let source = source(&data)?;
                let transaction =
                    sql(connection.transaction_with_behavior(if action == "status" {
                        rusqlite::TransactionBehavior::Deferred
                    } else {
                        rusqlite::TransactionBehavior::Immediate
                    }))?;
                let explicit = data
                    .get("jobId")
                    .filter(|value| !value.is_null())
                    .map(|_| identifier(&data, "jobId"))
                    .transpose()?;
                let reply = if data.get("replyTo").is_some_and(|value| !value.is_null()) {
                    let reply = identifier(&data, "replyTo")?;
                    Some(sql(transaction.query_row("SELECT job_id FROM dispatch_replies WHERE chat_id=?1 AND message_id=?2",params![source["chatId"].as_str(),reply],|row|row.get::<_,String>(0)).optional())?.ok_or("not_found")?)
                } else {
                    None
                };
                let id = match (explicit, reply) {
                    (Some(explicit), Some(reply)) if explicit != reply => return Err("conflict"),
                    (Some(id), _) | (_, Some(id)) => id,
                    (None, None) => return Err("invalid_request"),
                };
                let current = job(&transaction, &id)?;
                self.authorize(
                    self.project(current["project"].as_str().ok_or("dispatch_unavailable")?)?,
                    &source,
                )?;
                if current["source"]["chatId"] != source["chatId"] {
                    return Err("forbidden");
                }
                if action == "status" {
                    if current["source"]["senderId"] != source["senderId"] {
                        return Err("forbidden");
                    }
                    let mut metadata = json!({"id":current["id"],"project":current["project"],"status":current["status"],"round":current["round"]});
                    let latest: Option<String> = sql(transaction.query_row(
                        "SELECT payload FROM dispatch_events WHERE job_id=?1 ORDER BY created_at DESC,rowid DESC LIMIT 1",
                        [&id], |row| row.get(0),
                    ).optional())?;
                    if let Some(latest) =
                        latest.and_then(|payload| serde_json::from_str::<Value>(&payload).ok())
                    {
                        if latest["jobId"] == current["id"]
                            && latest["round"] == current["round"]
                            && (latest["kind"] == current["status"]
                                || (current["status"] == "needs_review"
                                    && latest["kind"] == "failed"))
                            && matches!(
                                current["status"].as_str(),
                                Some(
                                    "claimed"
                                        | "running"
                                        | "awaiting_input"
                                        | "needs_review"
                                        | "delivered"
                                        | "failed"
                                        | "cancelled"
                                )
                            )
                        {
                            if let Ok(text) = field(&latest, "text", 12000) {
                                metadata["text"] = json!(text);
                            }
                        }
                    }
                    return Ok(json!({"job":metadata}));
                }
                let request = identifier(&data, "requestId")?;
                let text = field(&data, "text", 8192)?;
                if let Some(existing) = Self::request_existing(&transaction, &request, &data)? {
                    return Ok(json!({"job":existing}));
                }
                if !matches!(
                    current["status"].as_str(),
                    Some("awaiting_input" | "delivered" | "failed")
                ) {
                    return Err("job_busy");
                }
                if active_job(
                    &transaction,
                    current["project"].as_str().ok_or("dispatch_unavailable")?,
                    &source,
                    current["workItemUrl"]
                        .as_str()
                        .ok_or("dispatch_unavailable")?,
                    Some(&id),
                )?
                .is_some()
                {
                    return Err("conflict");
                }
                let round = current["round"].as_i64().ok_or("dispatch_unavailable")? + 1;
                sql(transaction.execute(
                    "INSERT INTO dispatch_inputs VALUES(?1,?2,?3,?4,0)",
                    params![request, id, round, text],
                ))?;
                sql(transaction.execute(
                    "INSERT INTO dispatch_requests VALUES(?1,?2,?3)",
                    params![request, id, data.to_string()],
                ))?;
                sql(transaction.execute(
                    "INSERT OR IGNORE INTO dispatch_replies VALUES(?1,?2,?3)",
                    params![source["chatId"].as_str(), source["messageId"].as_str(), id],
                ))?;
                sql(transaction.execute(
                    "UPDATE dispatch_jobs SET status='queued',round=?1,updated_at=?2 WHERE id=?3",
                    params![round, now_ms(), id],
                ))?;
                let job = job(&transaction, &id)?;
                sql(transaction.commit())?;
                Ok(json!({"job":job}))
            }
            "bind" => {
                let source = source(&data)?;
                let id = identifier(&data, "jobId")?;
                let message = identifier(&data, "messageId")?;
                let current = job(&connection, &id)?;
                self.authorize(
                    self.project(current["project"].as_str().ok_or("dispatch_unavailable")?)?,
                    &source,
                )?;
                if current["source"]["chatId"] != source["chatId"] {
                    return Err("forbidden");
                }
                sql(connection.execute(
                    "INSERT OR IGNORE INTO dispatch_replies VALUES(?1,?2,?3)",
                    params![source["chatId"].as_str(), message, id],
                ))?;
                Ok(json!({"ok":true}))
            }
            "notifications" => {
                let limit = data
                    .get("limit")
                    .and_then(Value::as_i64)
                    .unwrap_or(20)
                    .clamp(1, 20);
                let mut statement=sql(connection.prepare("SELECT id,job_id,payload FROM dispatch_events WHERE state='pending' ORDER BY created_at,rowid"))?;
                let rows = sql(statement.query_map([], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                    ))
                }))?;
                let mut events = Vec::new();
                let mut bytes = "{\"events\":[]}".len();
                for row in rows {
                    let (id, job_id, text) = sql(row)?;
                    let Ok(value) = serde_json::from_str::<Value>(&text) else {
                        continue;
                    };
                    if identifier(&value, "id").as_deref() != Ok(id.as_str())
                        || identifier(&value, "jobId").as_deref() != Ok(job_id.as_str())
                        || value["round"].as_u64().is_none_or(|round| round == 0)
                        || !matches!(
                            value["kind"].as_str(),
                            Some(
                                "claimed"
                                    | "running"
                                    | "awaiting_input"
                                    | "needs_review"
                                    | "delivered"
                                    | "failed"
                                    | "cancelled"
                            )
                        )
                        || field(&value, "text", 16 * 1024).is_err()
                        || source(&value).is_err()
                    {
                        continue;
                    }
                    let size = value.to_string().len() + usize::from(!events.is_empty());
                    if size > 240 * 1024 - "{\"events\":[]}".len() {
                        continue;
                    }
                    if bytes + size > 240 * 1024 {
                        break;
                    }
                    bytes += size;
                    events.push(value);
                    if events.len() >= limit as usize {
                        break;
                    }
                }
                Ok(json!({"events":events}))
            }
            "notificationClaim" => {
                let id = identifier(&data, "eventId")?;
                let changed = sql(connection.execute(
                    "UPDATE dispatch_events SET state='sending' WHERE id=?1 AND state='pending'",
                    [id],
                ))?;
                Ok(json!({"claimed":changed==1}))
            }
            "notificationRetry" => {
                let id = identifier(&data, "eventId")?;
                sql(connection.execute(
                    "UPDATE dispatch_events SET state='pending' WHERE id=?1 AND state='sending'",
                    [id],
                ))?;
                Ok(json!({"ok":true}))
            }
            "ack" => {
                let id = identifier(&data, "eventId")?;
                let transaction = sql(connection.transaction())?;
                let (payload, job_id): (String, String) = sql(transaction
                    .query_row(
                        "SELECT payload,job_id FROM dispatch_events WHERE id=?1",
                        [&id],
                        |row| Ok((row.get(0)?, row.get(1)?)),
                    )
                    .optional())?
                .ok_or("not_found")?;
                if let Some(message) = data.get("messageId").filter(|message| !message.is_null()) {
                    let message = message
                        .as_str()
                        .filter(|text| !text.is_empty() && text.len() <= 256)
                        .ok_or("invalid_request")?;
                    let payload: Value =
                        serde_json::from_str(&payload).map_err(|_| "dispatch_unavailable")?;
                    sql(transaction.execute(
                        "INSERT OR IGNORE INTO dispatch_replies VALUES(?1,?2,?3)",
                        params![payload["source"]["chatId"].as_str(), message, job_id],
                    ))?;
                }
                sql(transaction
                    .execute("UPDATE dispatch_events SET state='sent' WHERE id=?1", [id]))?;
                sql(transaction.commit())?;
                Ok(json!({"ok":true}))
            }
            _ => Err("invalid_action"),
        }
    }

    pub fn worker_authenticated(
        &self,
        worker: &str,
        action: &str,
        mut data: Value,
    ) -> Result<Value> {
        if data.to_string().len() > 32768 {
            return Err("invalid_request");
        }
        let supplied = data
            .as_object_mut()
            .ok_or("invalid_request")?
            .remove("workerToken")
            .ok_or("auth_failed")?;
        let supplied = supplied.as_str().ok_or("auth_failed")?;
        let expected = self
            .settings
            .worker_tokens
            .get(worker)
            .ok_or("auth_failed")?;
        if !token_matches(expected, supplied) {
            return Err("auth_failed");
        }
        self.worker(worker, action, data)
    }

    pub fn worker(&self, worker: &str, action: &str, data: Value) -> Result<Value> {
        if data.to_string().len() > 32768 {
            return Err("invalid_request");
        }
        let allowed: Vec<_> = self
            .settings
            .projects
            .iter()
            .filter(|project| project.worker_ids.iter().any(|id| id == worker))
            .map(|project| project.key.as_str())
            .collect();
        if allowed.is_empty() {
            return Err("forbidden");
        }
        let mut connection = self.connection.lock().map_err(|_| "dispatch_unavailable")?;
        if action == "claim" {
            let projects = data
                .get("projects")
                .and_then(Value::as_array)
                .filter(|projects| projects.len() <= 20)
                .ok_or("invalid_request")?;
            if projects.iter().any(|project| project.as_str().is_none()) {
                return Err("invalid_request");
            }
            let maximum = match data.get("maxConcurrentJobs") {
                None => 1,
                Some(value) => value
                    .as_u64()
                    .filter(|limit| (1..=4).contains(limit))
                    .ok_or("invalid_request")?,
            };
            let known = data
                .get("knownJobs")
                .map(|value| {
                    let ids = value
                        .as_array()
                        .filter(|ids| ids.len() <= 200)
                        .ok_or("invalid_request")?;
                    ids.iter()
                        .map(|id| identifier(&json!({"id":id}), "id"))
                        .collect::<Result<HashSet<_>>>()
                })
                .transpose()?;
            let transaction = sql(
                connection.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            )?;
            let mut statement = sql(transaction.prepare("SELECT id FROM dispatch_jobs WHERE worker=?1 AND status IN ('claimed','running','awaiting_input','needs_review') ORDER BY created_at,rowid"))?;
            let active = sql(statement.query_map([worker], |row| row.get::<_, String>(0)))?
                .collect::<rusqlite::Result<Vec<_>>>();
            let active = sql(active)?;
            drop(statement);
            for id in active {
                if known.as_ref().is_some_and(|known| known.contains(&id)) {
                    continue;
                }
                let current = job(&transaction, &id)?;
                if !allowed.contains(&current["project"].as_str().unwrap_or("")) {
                    return Err("forbidden");
                }
                if known.is_some()
                    && !projects
                        .iter()
                        .any(|project| project == &current["project"])
                {
                    continue;
                }
                return Ok(json!({"job":current,"recovery":true}));
            }
            let executing: u64 = sql(transaction.query_row("SELECT COUNT(*) FROM dispatch_jobs WHERE worker=?1 AND status IN ('claimed','running')", [worker], |row| row.get(0)))?;
            if executing >= maximum {
                return Ok(json!({"job":null}));
            }
            let mut statement=sql(transaction.prepare("SELECT id FROM dispatch_jobs WHERE status='queued' AND (worker IS NULL OR worker=?1) ORDER BY created_at LIMIT 200"))?;
            let ids = sql(statement.query_map([worker], |row| row.get::<_, String>(0)))?
                .collect::<rusqlite::Result<Vec<_>>>();
            let ids = sql(ids)?;
            drop(statement);
            for id in ids {
                let current = job(&transaction, &id)?;
                let project = current["project"].as_str().ok_or("dispatch_unavailable")?;
                if !allowed.contains(&project)
                    || !projects.iter().any(|value| value.as_str() == Some(project))
                {
                    continue;
                }
                sql(transaction.execute("UPDATE dispatch_jobs SET worker=?1,status='claimed',updated_at=?2 WHERE id=?3 AND status='queued'",params![worker,now_ms(),id]))?;
                let current = job(&transaction, &id)?;
                event(
                    &transaction,
                    &format!("{}-claimed-{}", id, current["round"]),
                    &current,
                    "claimed",
                    "本机 Agent 已接单，正在准备独立工作区。",
                )?;
                sql(transaction.commit())?;
                return Ok(json!({"job":current,"recovery":false}));
            }
            return Ok(json!({"job":null}));
        }
        if action == "list" {
            if data.get("jobId").is_some() {
                let id = identifier(&data, "jobId")?;
                let current = job(&connection, &id)?;
                if current["worker"].as_str() != Some(worker)
                    || !allowed.contains(&current["project"].as_str().unwrap_or(""))
                {
                    return Err("forbidden");
                }
                return Ok(json!({"jobs":[current]}));
            }
            let placeholders = vec!["?"; allowed.len()].join(",");
            let query = format!("SELECT id FROM dispatch_jobs WHERE worker=? AND project IN ({placeholders}) ORDER BY created_at DESC LIMIT 20");
            let mut statement = sql(connection.prepare(&query))?;
            let parameters = std::iter::once(worker).chain(allowed.iter().copied());
            let ids = sql(
                statement.query_map(rusqlite::params_from_iter(parameters), |row| {
                    row.get::<_, String>(0)
                }),
            )?
            .collect::<rusqlite::Result<Vec<_>>>();
            return Ok(
                json!({"jobs":sql(ids)?.iter().map(|id|job(&connection,id)).collect::<Result<Vec<_>>>()?}),
            );
        }
        let id = identifier(&data, "jobId")?;
        let transaction =
            sql(connection.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate))?;
        let current = job(&transaction, &id)?;
        if current["worker"].as_str() != Some(worker)
            || !allowed.contains(&current["project"].as_str().unwrap_or(""))
        {
            return Err("forbidden");
        }
        match action {
            "update" | "cancel" => {
                let round = data
                    .get("round")
                    .and_then(Value::as_i64)
                    .ok_or("invalid_request")?;
                if current["round"].as_i64() != Some(round) {
                    return Err("stale_round");
                }
                let event_id = identifier(&data, "eventId")?;
                let (status, text, manifest) = if action == "cancel" {
                    (
                        "cancelled",
                        "任务已由本机操作者结束，可重新发送工作项链接创建新任务。",
                        None,
                    )
                } else {
                    (
                        field(&data, "status", 32)?,
                        field(&data, "text", 12000)?,
                        data.get("manifest"),
                    )
                };
                let kind = status;
                if let Some(manifest) = manifest {
                    validate_manifest(manifest)?;
                    if current.get("manifest").is_some_and(|old| old != manifest) {
                        return Err("baseline_changed");
                    }
                }
                let existing: Option<String> = sql(transaction
                    .query_row(
                        "SELECT payload FROM dispatch_events WHERE id=?1",
                        [&event_id],
                        |row| row.get(0),
                    )
                    .optional())?;
                if let Some(existing) = existing {
                    let value: Value =
                        serde_json::from_str(&existing).map_err(|_| "dispatch_unavailable")?;
                    if value["jobId"] != current["id"]
                        || value["round"] != round
                        || (value["kind"] != kind
                            && !(status == "needs_review" && value["kind"] == "failed"))
                        || value["text"] != text
                        || (manifest.is_some() && current.get("manifest") != manifest)
                        || (action == "cancel" && current["status"] != "cancelled")
                    {
                        return Err("conflict");
                    }
                    return Ok(json!({"job":current}));
                }
                let previous = current["status"].as_str().unwrap_or("");
                let valid = match status {
                    "running" => matches!(previous, "claimed" | "running"),
                    "awaiting_input" | "failed" | "needs_review" => {
                        matches!(previous, "claimed" | "running" | "awaiting_input")
                    }
                    "delivered" => previous == "running",
                    "cancelled" => {
                        action == "cancel"
                            && matches!(
                                previous,
                                "claimed" | "running" | "awaiting_input" | "needs_review"
                            )
                    }
                    _ => false,
                };
                if !valid {
                    return Err("invalid_transition");
                }
                if let Some(manifest) = manifest {
                    sql(transaction.execute(
                        "UPDATE dispatch_jobs SET manifest=?1 WHERE id=?2",
                        params![manifest.to_string(), id],
                    ))?;
                }
                sql(transaction.execute(
                    "UPDATE dispatch_jobs SET status=?1,updated_at=?2 WHERE id=?3",
                    params![status, now_ms(), id],
                ))?;
                let current = job(&transaction, &id)?;
                event(&transaction, &event_id, &current, kind, text)?;
                sql(transaction.commit())?;
                Ok(json!({"job":current}))
            }
            "inputs" => {
                let mut statement=sql(transaction.prepare("SELECT id,text,round FROM dispatch_inputs WHERE job_id=?1 AND acked=0 ORDER BY round LIMIT 20"))?;
                let rows=sql(statement.query_map([&id],|row|Ok(json!({"id":row.get::<_,String>(0)?,"text":row.get::<_,String>(1)?,"round":row.get::<_,i64>(2)?}))))?.collect::<rusqlite::Result<Vec<_>>>();
                Ok(json!({"inputs":sql(rows)?}))
            }
            "inputAck" => {
                let input = identifier(&data, "inputId")?;
                let changed = sql(transaction.execute(
                    "UPDATE dispatch_inputs SET acked=1 WHERE id=?1 AND job_id=?2",
                    params![input, id],
                ))?;
                if changed != 1 {
                    return Err("not_found");
                }
                sql(transaction.commit())?;
                Ok(json!({"ok":true}))
            }
            _ => Err("invalid_action"),
        }
    }
}

pub async fn handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> std::result::Result<Json<Value>, (StatusCode, Json<Value>)> {
    let failure = |code: &'static str| {
        let status = match code {
            "forbidden" | "auth_failed" => StatusCode::FORBIDDEN,
            "not_found" => StatusCode::NOT_FOUND,
            "dispatch_unavailable" => StatusCode::SERVICE_UNAVAILABLE,
            "conflict" | "job_busy" => StatusCode::CONFLICT,
            _ => StatusCode::BAD_REQUEST,
        };
        (status, Json(json!({"error":code})))
    };
    let dispatch = state
        .dispatch
        .clone()
        .ok_or_else(|| failure("dispatch_disabled"))?;
    let supplied = headers
        .get("authorization")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .unwrap_or("");
    let expected = dispatch.token.as_bytes();
    let supplied = supplied.as_bytes();
    let mut difference = expected.len() ^ supplied.len();
    for (index, byte) in expected.iter().enumerate() {
        difference |= usize::from(*byte ^ supplied.get(index).copied().unwrap_or(0));
    }
    if difference != 0 {
        return Err(failure("auth_failed"));
    }
    let action = field(&body, "action", 32).map_err(failure)?.to_owned();
    let data = body.get("data").cloned().unwrap_or(json!({}));
    let result = tokio::task::spawn_blocking(move || dispatch.bridge(&action, data))
        .await
        .map_err(|_| failure("dispatch_unavailable"))?;
    result.map(Json).map_err(failure)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn service() -> Dispatch {
        Dispatch::open(
            ":memory:",
            "test-bridge-key-of-at-least-32-bytes".into(),
            json!({"projects":[{
                "key":"demo","urlPrefixes":["https://project.feishu.cn/demo/"],
                "chatIds":["chat-a"],"senderIds":["user-a"],"workerIds":["worker-a","worker-b"]
            }],"workerTokens":{"worker-a":"a".repeat(40),"worker-b":"b".repeat(40)}}),
        )
        .unwrap()
    }

    fn submit(service: &Dispatch, key: &str) -> Value {
        service.bridge("submit", json!({"requestId":key,"source":{"chatId":"chat-a","messageId":key,"senderId":"user-a"},
            "text":"处理这个缺陷","workItemUrl":"https://project.feishu.cn/demo/issue/detail/123"})).unwrap()
    }

    #[test]
    fn rejects_gateway_incompatible_event_ids_without_persisting_updates() {
        let service = service();
        let id = submit(&service, "request")["job"]["id"]
            .as_str()
            .unwrap()
            .to_owned();
        service
            .worker("worker-a", "claim", json!({"projects":["demo"]}))
            .unwrap();
        for event_id in ["run:1", "run.1"] {
            assert_eq!(service.worker("worker-a", "update", json!({"jobId":id,"round":1,"eventId":event_id,"status":"running","text":"running"})), Err("invalid_request"));
        }
        assert_eq!(
            job(&service.connection.lock().unwrap(), &id).unwrap()["status"],
            "claimed"
        );
        let events = service
            .bridge("notifications", json!({"limit":20}))
            .unwrap();
        assert_eq!(events["events"].as_array().unwrap().len(), 1);
        assert_eq!(events["events"][0]["kind"], "claimed");
        assert!(service.worker("worker-a", "update", json!({"jobId":id,"round":1,"eventId":"run_1-ABC","status":"running","text":"running"})).is_ok());
    }

    fn manifest() -> Value {
        json!({"repositories":[{"key":"web","baseRef":"refs/remotes/origin/main","targetRef":"refs/heads/main","sha":"a".repeat(40),"branch":"baton/job/web","writable":true}]})
    }

    fn insert_job(
        service: &Dispatch,
        id: &str,
        project: &str,
        status: &str,
        worker: &str,
        created: i64,
    ) {
        let body = json!({"text":"synthetic task","source":{"chatId":"chat-a","messageId":id,"senderId":"user-a"},"workItemUrl":"https://project.feishu.cn/demo/issue/detail/123"});
        service
            .connection
            .lock()
            .unwrap()
            .execute(
                "INSERT INTO dispatch_jobs VALUES(?1,?2,?3,1,?4,?5,NULL,?6,?6)",
                params![id, project, status, body.to_string(), worker, created],
            )
            .unwrap();
    }

    #[test]
    fn upgraded_claims_recover_unknown_jobs_then_fill_only_execution_capacity() {
        let service = service();
        for (id, state, created) in [
            ("waiting", "awaiting_input", 1),
            ("review", "needs_review", 2),
            ("running", "running", 3),
            ("resumed", "queued", 4),
            ("next", "queued", 5),
        ] {
            insert_job(&service, id, "demo", state, "worker-a", created);
        }
        let mut request = json!({"projects":["demo"],"maxConcurrentJobs":2,"knownJobs":[]});
        for id in ["waiting", "review", "running", "resumed"] {
            let claimed = service
                .worker("worker-a", "claim", request.clone())
                .unwrap();
            assert_eq!(claimed["job"]["id"], id);
            assert_eq!(claimed["recovery"], id != "resumed");
            request["knownJobs"].as_array_mut().unwrap().push(json!(id));
        }
        assert_eq!(
            service
                .worker("worker-a", "claim", request.clone())
                .unwrap()["job"],
            Value::Null
        );
        request["maxConcurrentJobs"] = json!(3);
        assert_eq!(
            service.worker("worker-a", "claim", request).unwrap()["job"]["id"],
            "next"
        );
        assert_eq!(
            job(&service.connection.lock().unwrap(), "waiting").unwrap()["worker"],
            "worker-a"
        );
    }

    #[test]
    fn claims_validate_options_and_known_jobs_do_not_block_queued_claims() {
        let service = service();
        insert_job(&service, "known", "demo", "queued", "worker-a", 1);
        insert_job(&service, "other", "demo", "queued", "worker-a", 2);
        for (key, value) in [
            ("maxConcurrentJobs", json!(0)),
            ("maxConcurrentJobs", json!(5)),
            ("maxConcurrentJobs", json!(1.5)),
            ("maxConcurrentJobs", json!("2")),
            ("maxConcurrentJobs", Value::Null),
            ("knownJobs", Value::Null),
            ("knownJobs", json!({})),
            ("knownJobs", json!(["bad/id"])),
            ("knownJobs", json!([""])),
            ("knownJobs", json!([12])),
            ("knownJobs", json!(vec!["id"; 201])),
        ] {
            let mut request = json!({"projects":["demo"]});
            request[key] = value;
            assert_eq!(
                service.worker("worker-a", "claim", request),
                Err("invalid_request")
            );
        }
        let request = json!({"projects":["demo"],"knownJobs":["known"]});
        assert_eq!(
            service
                .worker("worker-a", "claim", request.clone())
                .unwrap()["job"]["id"],
            "known"
        );
        assert_eq!(
            service.worker("worker-a", "claim", request).unwrap()["job"],
            Value::Null
        );
        assert_eq!(
            job(&service.connection.lock().unwrap(), "other").unwrap()["status"],
            "queued"
        );
    }

    #[test]
    fn known_checkpoint_jobs_can_claim_a_new_round_after_input() {
        for status in ["awaiting_input", "delivered", "failed"] {
            let service = service();
            let id = submit(&service, "request")["job"]["id"]
                .as_str()
                .unwrap()
                .to_owned();
            service
                .worker("worker-a", "claim", json!({"projects":["demo"]}))
                .unwrap();
            service.worker("worker-a", "update", json!({"jobId":id,"round":1,"eventId":"running","status":"running","text":"running"})).unwrap();
            service.worker("worker-a", "update", json!({"jobId":id,"round":1,"eventId":"result","status":status,"text":"round one result"})).unwrap();
            let resumed = service.bridge("input", json!({"requestId":"followup","jobId":id,"source":{"chatId":"chat-a","messageId":"followup","senderId":"user-a"},"text":"continue with this input"})).unwrap();
            assert_eq!(resumed["job"]["status"], "queued");
            assert_eq!(resumed["job"]["round"], 2);
            let request = json!({"projects":["demo"],"knownJobs":[id]});
            let claimed = service
                .worker("worker-a", "claim", request.clone())
                .unwrap();
            assert_eq!(claimed["job"]["id"], id);
            assert_eq!(claimed["job"]["round"], 2);
            assert_eq!(claimed["job"]["status"], "claimed");
            assert_eq!(claimed["recovery"], false);
            assert_eq!(
                service.worker("worker-a", "claim", request).unwrap()["job"],
                Value::Null
            );
        }
    }

    #[test]
    fn legacy_claims_preserve_recovery_barrier_even_with_a_larger_limit() {
        for state in ["claimed", "running", "awaiting_input", "needs_review"] {
            let service = service();
            insert_job(&service, "active", "demo", state, "worker-a", 1);
            insert_job(&service, "next", "demo", "queued", "worker-a", 2);
            for options in [
                json!({"projects":["demo"]}),
                json!({"projects":["demo"],"maxConcurrentJobs":4}),
            ] {
                let claimed = service.worker("worker-a", "claim", options).unwrap();
                assert_eq!(claimed["job"]["id"], "active");
                assert_eq!(claimed["recovery"], true);
            }
        }
    }

    #[test]
    fn recoveries_respect_project_selection_grants_and_worker_ownership() {
        let mut service = service();
        insert_job(&service, "foreign", "demo", "running", "worker-b", 1);
        insert_job(&service, "owned", "demo", "running", "worker-a", 2);
        assert_eq!(
            service
                .worker("worker-a", "claim", json!({"projects":[],"knownJobs":[]}))
                .unwrap()["job"],
            Value::Null
        );
        assert_eq!(
            service
                .worker(
                    "worker-a",
                    "claim",
                    json!({"projects":["demo"],"knownJobs":[]})
                )
                .unwrap()["job"]["id"],
            "owned"
        );
        revoke_demo(&mut service);
        assert_eq!(
            service.worker(
                "worker-a",
                "claim",
                json!({"projects":["demo","other"],"knownJobs":[]})
            ),
            Err("forbidden")
        );
    }

    #[test]
    fn simultaneous_claims_never_exceed_capacity_or_repeat_known_jobs() {
        let service = Arc::new(service());
        for number in 0..12 {
            insert_job(
                &service,
                &format!("queue-{number}"),
                "demo",
                "queued",
                "worker-a",
                number,
            );
        }
        let handles: Vec<_> = (0..12)
            .map(|_| {
                let service = service.clone();
                std::thread::spawn(move || {
                    service
                        .worker(
                            "worker-a",
                            "claim",
                            json!({"projects":["demo"],"maxConcurrentJobs":4,"knownJobs":[]}),
                        )
                        .unwrap()
                })
            })
            .collect();
        for handle in handles {
            assert!(!handle.join().unwrap()["job"].is_null());
        }
        let mut known = Vec::new();
        for _ in 0..4 {
            let response = service
                .worker(
                    "worker-a",
                    "claim",
                    json!({"projects":["demo"],"maxConcurrentJobs":4,"knownJobs":known}),
                )
                .unwrap();
            let id = response["job"]["id"].clone();
            assert!(!known.contains(&id));
            known.push(id);
        }
        assert_eq!(
            service
                .worker(
                    "worker-a",
                    "claim",
                    json!({"projects":["demo"],"maxConcurrentJobs":4,"knownJobs":known})
                )
                .unwrap()["job"],
            Value::Null
        );
        assert_eq!(
            service
                .connection
                .lock()
                .unwrap()
                .query_row(
                    "SELECT COUNT(*) FROM dispatch_jobs WHERE status='claimed'",
                    [],
                    |row| row.get::<_, i64>(0)
                )
                .unwrap(),
            4
        );
    }

    #[test]
    fn status_is_authorized_metadata_only_and_never_advances_round() {
        let mut service = service();
        let id = submit(&service, "request")["job"]["id"]
            .as_str()
            .unwrap()
            .to_owned();
        service
            .worker("worker-a", "claim", json!({"projects":["demo"]}))
            .unwrap();
        service.worker("worker-a", "update", json!({"jobId":id,"round":1,"eventId":"waiting","status":"awaiting_input","text":"请补充验收条件","manifest":manifest()})).unwrap();
        let query = json!({"jobId":id,"source":{"chatId":"chat-a","senderId":"user-a","messageId":"status-query"}});
        let expected = json!({"job":{"id":id,"project":"demo","status":"awaiting_input","round":1,"text":"请补充验收条件"}});
        assert_eq!(service.bridge("status", query.clone()).unwrap(), expected);
        let mut reply_query = query.clone();
        reply_query.as_object_mut().unwrap().remove("jobId");
        reply_query["replyTo"] = json!("request");
        assert_eq!(
            service.bridge("status", reply_query.clone()).unwrap(),
            expected
        );
        reply_query["jobId"] = json!("other");
        assert_eq!(service.bridge("status", reply_query), Err("conflict"));
        service.settings.projects[0].chat_ids.push("chat-b".into());
        service.settings.projects[0]
            .sender_ids
            .push("user-b".into());
        for (key, value) in [
            ("chatId", "chat-b"),
            ("senderId", "user-b"),
            ("senderId", "outsider"),
        ] {
            let mut unauthorized = query.clone();
            unauthorized["source"][key] = json!(value);
            assert_eq!(service.bridge("status", unauthorized), Err("forbidden"));
        }
        let connection = service.connection.lock().unwrap();
        assert_eq!(job(&connection, &id).unwrap()["round"], 1);
        for table in [
            "dispatch_inputs",
            "dispatch_requests",
            "dispatch_events",
            "dispatch_replies",
        ] {
            let count: i64 = connection
                .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
                    row.get(0)
                })
                .unwrap();
            assert_eq!(
                count,
                match table {
                    "dispatch_inputs" => 0,
                    "dispatch_events" => 2,
                    _ => 1,
                }
            );
        }
        drop(connection);
        service.settings.projects[0].sender_ids.clear();
        assert_eq!(service.bridge("status", query), Err("forbidden"));
    }

    #[test]
    fn status_omits_stale_text_and_input_rejects_each_non_resumable_state() {
        for state in [
            "queued",
            "claimed",
            "running",
            "needs_review",
            "completed",
            "cancelled",
        ] {
            let service = service();
            insert_job(&service, "state-job", "demo", state, "worker-a", 1);
            let source = json!({"chatId":"chat-a","senderId":"user-a","messageId":"query"});
            assert_eq!(service.bridge("input", json!({"jobId":"state-job","requestId":"query","source":source,"text":"supplement"})), Err("job_busy"));
            let connection = service.connection.lock().unwrap();
            let mut old = job(&connection, "state-job").unwrap();
            old["round"] = json!(0);
            event(&connection, "old", &old, state, "stale text").unwrap();
            drop(connection);
            assert_eq!(
                service
                    .bridge("status", json!({"jobId":"state-job","source":source}))
                    .unwrap(),
                json!({"job":{"id":"state-job","project":"demo","status":state,"round":1}})
            );
            assert_eq!(
                job(&service.connection.lock().unwrap(), "state-job").unwrap()["round"],
                1
            );
        }
    }

    #[test]
    fn needs_review_is_persisted_with_its_own_notification_kind() {
        let service = service();
        insert_job(&service, "review", "demo", "running", "worker-a", 1);
        let update = json!({"jobId":"review","round":1,"eventId":"review-event","status":"needs_review","text":"完成结果待人工确认"});
        service
            .worker("worker-a", "update", update.clone())
            .unwrap();
        service.worker("worker-a", "update", update).unwrap();
        let events = service.bridge("notifications", json!({})).unwrap();
        assert_eq!(events["events"][0]["kind"], "needs_review");
        assert_eq!(events["events"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn bad_pending_events_do_not_block_valid_result_notifications_or_get_acknowledged() {
        let service = service();
        insert_job(&service, "result", "demo", "delivered", "worker-a", 1);
        {
            let connection = service.connection.lock().unwrap();
            for number in 0..24 {
                let payload = match number % 3 {
                    0 => "invalid json".to_owned(),
                    1 => json!({"id":format!("bad-{number}"),"jobId":"result","kind":"unknown","round":1,"text":"bad","source":{"chatId":"chat-a","messageId":"result","senderId":"user-a"}}).to_string(),
                    _ => json!({"id":format!("bad-{number}"),"jobId":"result","kind":"delivered","round":1,"text":"bad","source":{"chatId":"chat-a","messageId":"../unsafe","senderId":"user-a"}}).to_string(),
                };
                connection
                    .execute(
                        "INSERT INTO dispatch_events VALUES(?1,'result',?2,'pending',1)",
                        params![format!("bad-{number}"), payload],
                    )
                    .unwrap();
            }
            event(
                &connection,
                "good-result",
                &job(&connection, "result").unwrap(),
                "delivered",
                "结果已保存，等待验收",
            )
            .unwrap();
        }
        let expected = service.bridge("notifications", json!({"limit":1})).unwrap();
        assert_eq!(expected["events"].as_array().unwrap().len(), 1);
        assert_eq!(expected["events"][0]["id"], "good-result");
        assert_eq!(
            service.bridge("notifications", json!({"limit":1})).unwrap(),
            expected
        );
        assert_eq!(
            service
                .bridge("notificationClaim", json!({"eventId":"good-result"}))
                .unwrap()["claimed"],
            true
        );
        service
            .bridge(
                "ack",
                json!({"eventId":"good-result","messageId":"bot-result"}),
            )
            .unwrap();
        assert_eq!(
            service
                .connection
                .lock()
                .unwrap()
                .query_row(
                    "SELECT COUNT(*) FROM dispatch_events WHERE state='pending'",
                    [],
                    |row| row.get::<_, i64>(0)
                )
                .unwrap(),
            24
        );
    }

    #[test]
    fn parallel_claims_share_the_last_slot_and_recover_before_capacity_checks() {
        let service = Arc::new(service());
        for number in 0..8 {
            insert_job(
                &service,
                &format!("parallel-{number}"),
                "demo",
                if number < 3 { "running" } else { "queued" },
                "worker-a",
                number,
            );
        }
        let request = json!({"projects":["demo"],"maxConcurrentJobs":4,"knownJobs":["parallel-0","parallel-1","parallel-2"]});
        let handles: Vec<_> = (0..8)
            .map(|_| {
                let service = service.clone();
                let request = request.clone();
                std::thread::spawn(move || service.worker("worker-a", "claim", request).unwrap())
            })
            .collect();
        let results: Vec<_> = handles
            .into_iter()
            .map(|handle| handle.join().unwrap())
            .collect();
        assert!(results
            .iter()
            .all(|response| response["job"]["id"] == "parallel-3"));
        assert_eq!(
            results
                .iter()
                .filter(|response| response["recovery"] == false)
                .count(),
            1
        );
        assert_eq!(
            service
                .connection
                .lock()
                .unwrap()
                .query_row(
                    "SELECT COUNT(*) FROM dispatch_jobs WHERE status IN ('running','claimed')",
                    [],
                    |row| row.get::<_, i64>(0)
                )
                .unwrap(),
            4
        );
    }

    #[test]
    fn cancel_active_jobs_is_idempotent_and_preserves_ownership_manifest_and_audit() {
        for status in ["claimed", "running", "awaiting_input", "needs_review"] {
            let service = service();
            insert_job(&service, "job-a", "demo", status, "worker-a", 1);
            {
                let connection = service.connection.lock().unwrap();
                connection
                    .execute(
                        "UPDATE dispatch_jobs SET manifest=?1 WHERE id='job-a'",
                        [manifest().to_string()],
                    )
                    .unwrap();
                event(
                    &connection,
                    "prior-event",
                    &job(&connection, "job-a").unwrap(),
                    "running",
                    "prior audit",
                )
                .unwrap();
            }
            let data = json!({"jobId":"job-a","round":1,"eventId":"cancel-a","workerToken":"a".repeat(40)});
            let cancelled = service
                .worker_authenticated("worker-a", "cancel", data.clone())
                .unwrap();
            assert_eq!(cancelled["job"]["status"], "cancelled");
            assert_eq!(cancelled["job"]["worker"], "worker-a");
            assert_eq!(cancelled["job"]["project"], "demo");
            assert_eq!(cancelled["job"]["round"], 1);
            assert_eq!(cancelled["job"]["manifest"], manifest());
            service
                .bridge("notificationClaim", json!({"eventId":"cancel-a"}))
                .unwrap();
            service
                .bridge("ack", json!({"eventId":"cancel-a"}))
                .unwrap();
            assert_eq!(
                service
                    .worker_authenticated("worker-a", "cancel", data)
                    .unwrap(),
                cancelled
            );
            let connection = service.connection.lock().unwrap();
            let (payload, state): (String, String) = connection
                .query_row(
                    "SELECT payload,state FROM dispatch_events WHERE id='cancel-a'",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .unwrap();
            let payload: Value = serde_json::from_str(&payload).unwrap();
            assert_eq!(
                payload,
                json!({"id":"cancel-a","jobId":"job-a","round":1,"kind":"cancelled","text":"任务已由本机操作者结束，可重新发送工作项链接创建新任务。","source":cancelled["job"]["source"]})
            );
            assert_eq!(state, "sent");
            assert_eq!(
                connection
                    .query_row("SELECT COUNT(*) FROM dispatch_events", [], |row| row
                        .get::<_, i64>(0))
                    .unwrap(),
                2
            );
            assert!(connection
                .query_row(
                    "SELECT payload FROM dispatch_events WHERE id='prior-event'",
                    [],
                    |row| row.get::<_, String>(0)
                )
                .unwrap()
                .contains("prior audit"));
        }
    }

    #[test]
    fn cancel_requires_installation_token_ownership_project_and_valid_round_event() {
        let mut service = service();
        insert_job(&service, "job-a", "demo", "needs_review", "worker-a", 1);
        let data =
            json!({"jobId":"job-a","round":1,"eventId":"cancel-a","workerToken":"a".repeat(40)});
        for token in [None, Some(json!("wrong")), Some(json!("b".repeat(40)))] {
            let mut invalid = data.clone();
            invalid.as_object_mut().unwrap().remove("workerToken");
            if let Some(token) = token {
                invalid["workerToken"] = token;
            }
            assert_eq!(
                service.worker_authenticated("worker-a", "cancel", invalid),
                Err("auth_failed")
            );
        }
        let mut other_worker = data.clone();
        other_worker["workerToken"] = json!("b".repeat(40));
        assert_eq!(
            service.worker_authenticated("worker-b", "cancel", other_worker),
            Err("forbidden")
        );
        for round in [json!(0), json!(2), json!(-1)] {
            let mut invalid = data.clone();
            invalid["round"] = round;
            assert_eq!(
                service.worker_authenticated("worker-a", "cancel", invalid),
                Err("stale_round")
            );
        }
        for (key, value) in [
            ("round", Value::Null),
            ("round", json!("1")),
            ("round", json!(1.5)),
            ("eventId", Value::Null),
            ("eventId", json!("")),
            ("eventId", json!("cancel:1")),
            ("eventId", json!("x".repeat(257))),
        ] {
            let mut invalid = data.clone();
            invalid[key] = value;
            assert_eq!(
                service.worker_authenticated("worker-a", "cancel", invalid),
                Err("invalid_request")
            );
        }
        for key in ["round", "eventId"] {
            let mut invalid = data.clone();
            invalid.as_object_mut().unwrap().remove(key);
            assert_eq!(
                service.worker_authenticated("worker-a", "cancel", invalid),
                Err("invalid_request")
            );
        }
        revoke_demo(&mut service);
        assert_eq!(
            service.worker_authenticated("worker-a", "cancel", data),
            Err("forbidden")
        );
        let connection = service.connection.lock().unwrap();
        assert_eq!(job(&connection, "job-a").unwrap()["status"], "needs_review");
        assert_eq!(
            connection
                .query_row("SELECT COUNT(*) FROM dispatch_events", [], |row| row
                    .get::<_, i64>(0))
                .unwrap(),
            0
        );
    }

    #[test]
    fn cancel_event_id_collisions_reject_without_partial_writes() {
        for (key, value) in [
            ("jobId", json!("other-job")),
            ("round", json!(2)),
            ("kind", json!("failed")),
            ("text", json!("other text")),
        ] {
            let service = service();
            insert_job(&service, "job-a", "demo", "needs_review", "worker-a", 1);
            let mut payload = json!({"id":"collision","jobId":"job-a","round":1,"kind":"cancelled","text":"任务已由本机操作者结束，可重新发送工作项链接创建新任务。"});
            payload[key] = value;
            service
                .connection
                .lock()
                .unwrap()
                .execute(
                    "INSERT INTO dispatch_events VALUES('collision',?1,?2,'pending',1)",
                    params![payload["jobId"].as_str(), payload.to_string()],
                )
                .unwrap();
            let data = json!({"jobId":"job-a","round":1,"eventId":"collision","workerToken":"a".repeat(40)});
            assert_eq!(
                service.worker_authenticated("worker-a", "cancel", data.clone()),
                Err("conflict")
            );
            let mut stale = data;
            stale["round"] = json!(2);
            assert_eq!(
                service.worker_authenticated("worker-a", "cancel", stale),
                Err("stale_round")
            );
            let connection = service.connection.lock().unwrap();
            assert_eq!(job(&connection, "job-a").unwrap()["status"], "needs_review");
            assert_eq!(
                connection
                    .query_row(
                        "SELECT payload FROM dispatch_events WHERE id='collision'",
                        [],
                        |row| row.get::<_, String>(0)
                    )
                    .unwrap(),
                payload.to_string()
            );
        }
    }

    #[test]
    fn cancel_rejects_queued_and_terminal_jobs_without_a_matching_cancel_event() {
        for status in ["queued", "delivered", "failed", "completed", "cancelled"] {
            let service = service();
            insert_job(&service, "job-a", "demo", status, "worker-a", 1);
            assert_eq!(service.worker_authenticated("worker-a", "cancel", json!({"jobId":"job-a","round":1,"eventId":"cancel-a","workerToken":"a".repeat(40)})), Err("invalid_transition"));
            let connection = service.connection.lock().unwrap();
            assert_eq!(job(&connection, "job-a").unwrap()["status"], status);
            assert_eq!(
                connection
                    .query_row("SELECT COUNT(*) FROM dispatch_events", [], |row| row
                        .get::<_, i64>(0))
                    .unwrap(),
                0
            );
        }
    }

    #[test]
    fn cancel_releases_url_and_worker_without_reopening_old_submits_or_followups() {
        let service = service();
        let id = submit(&service, "old-request")["job"]["id"]
            .as_str()
            .unwrap()
            .to_owned();
        service
            .worker("worker-a", "claim", json!({"projects":["demo"]}))
            .unwrap();
        service.worker("worker-a", "update", json!({"jobId":id,"round":1,"eventId":"running","status":"running","text":"running","manifest":manifest()})).unwrap();
        service.worker("worker-a", "update", json!({"jobId":id,"round":1,"eventId":"waiting","status":"awaiting_input","text":"waiting"})).unwrap();
        let old_input = json!({"requestId":"old-input","replyTo":"old-request","source":{"chatId":"chat-a","messageId":"old-input","senderId":"user-a"},"text":"continue"});
        service.bridge("input", old_input.clone()).unwrap();
        service
            .worker("worker-a", "claim", json!({"projects":["demo"]}))
            .unwrap();
        service.worker("worker-a", "update", json!({"jobId":id,"round":2,"eventId":"review","status":"needs_review","text":"needs review"})).unwrap();
        let cancel =
            json!({"jobId":id,"round":2,"eventId":"cancel-a","workerToken":"a".repeat(40)});
        let cancelled = service
            .worker_authenticated("worker-a", "cancel", cancel.clone())
            .unwrap()["job"]
            .clone();
        assert_eq!(
            service.bridge("input", old_input).unwrap()["job"],
            cancelled
        );
        for target in [
            json!({"jobId":id}),
            json!({"replyTo":"old-request"}),
            json!({"replyTo":"old-input"}),
        ] {
            let mut input = json!({"requestId":"late-input","source":{"chatId":"chat-a","messageId":"late-input","senderId":"user-a"},"text":"late followup"});
            input
                .as_object_mut()
                .unwrap()
                .extend(target.as_object().unwrap().clone());
            assert_eq!(service.bridge("input", input), Err("job_busy"));
        }
        let next = submit(&service, "new-request");
        assert_eq!(next["created"], true);
        assert_ne!(next["job"]["id"], id);
        assert_eq!(next["job"]["round"], 1);
        assert_eq!(next["job"]["status"], "queued");
        assert_eq!(next["job"]["workItemUrl"], cancelled["workItemUrl"]);
        assert_eq!(
            submit(&service, "old-request"),
            json!({"job":cancelled,"created":false})
        );
        let claimed = service
            .worker("worker-a", "claim", json!({"projects":["demo"]}))
            .unwrap();
        assert_eq!(claimed["job"]["id"], next["job"]["id"]);
        assert_eq!(claimed["recovery"], false);
        assert_eq!(
            service
                .worker_authenticated("worker-a", "cancel", cancel)
                .unwrap()["job"],
            cancelled
        );
        assert_eq!(
            service.worker_authenticated(
                "worker-a",
                "cancel",
                json!({"jobId":id,"round":1,"eventId":"cancel-a","workerToken":"a".repeat(40)})
            ),
            Err("stale_round")
        );
        assert_eq!(
            service.worker_authenticated(
                "worker-a",
                "cancel",
                json!({"jobId":id,"round":2,"eventId":"new-cancel","workerToken":"a".repeat(40)})
            ),
            Err("invalid_transition")
        );
        assert_eq!(service.worker("worker-a", "update", json!({"jobId":id,"round":2,"eventId":"late-update","status":"running","text":"late"})), Err("invalid_transition"));
        let connection = service.connection.lock().unwrap();
        assert_eq!(job(&connection, &id).unwrap(), cancelled);
        for (table, count) in [
            ("dispatch_jobs", 2),
            ("dispatch_inputs", 1),
            ("dispatch_requests", 3),
            ("dispatch_replies", 3),
            ("dispatch_events", 7),
        ] {
            assert_eq!(
                connection
                    .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| row
                        .get::<_, i64>(0))
                    .unwrap(),
                count,
                "{table}"
            );
        }
    }

    #[test]
    fn cancel_releases_server_capacity_at_the_active_job_limit() {
        let service = service();
        insert_job(&service, "job-a", "demo", "needs_review", "worker-a", 1);
        for number in 0..199 {
            insert_job(
                &service,
                &format!("active-{number}"),
                "demo",
                "running",
                "worker-b",
                number,
            );
        }
        let request = json!({"requestId":"new-url","source":{"chatId":"chat-a","messageId":"new-url","senderId":"user-a"},"text":"new task","workItemUrl":"https://project.feishu.cn/demo/issue/detail/456"});
        assert_eq!(
            service.bridge("submit", request.clone()),
            Err("capacity_exceeded")
        );
        service.worker_authenticated("worker-a", "cancel", json!({"jobId":"job-a","round":1,"eventId":"cancel-a","workerToken":"a".repeat(40)})).unwrap();
        assert_eq!(service.bridge("submit", request).unwrap()["created"], true);
    }

    #[test]
    fn delivered_jobs_release_url_dedup_and_active_capacity() {
        let service = service();
        let first = submit(&service, "first");
        let id = first["job"]["id"].as_str().unwrap();
        service
            .worker("worker-a", "claim", json!({"projects":["demo"]}))
            .unwrap();
        service.worker("worker-a", "update", json!({"jobId":id,"round":1,"eventId":"running","status":"running","text":"running"})).unwrap();
        service.worker("worker-a", "update", json!({"jobId":id,"round":1,"eventId":"delivered","status":"delivered","text":"done"})).unwrap();
        assert_eq!(submit(&service, "first")["job"]["id"], id);
        let next = submit(&service, "new-request");
        assert_eq!(next["created"], true);
        assert_ne!(next["job"]["id"], id);
        for number in 0..200 {
            insert_job(
                &service,
                &format!("done-{number}"),
                "demo",
                "delivered",
                "worker-b",
                number,
            );
        }
        assert!(service.bridge("submit", json!({"requestId":"another-url","source":{"chatId":"chat-a","messageId":"another-url","senderId":"user-a"},"text":"another task","workItemUrl":"https://project.feishu.cn/demo/issue/detail/456"})).is_ok());
    }

    #[test]
    fn reopening_terminal_jobs_rejects_another_active_canonical_url_without_partial_writes() {
        for terminal in ["failed", "delivered"] {
            let service = service();
            let id = submit(&service, "old-request")["job"]["id"]
                .as_str()
                .unwrap()
                .to_owned();
            service
                .connection
                .lock()
                .unwrap()
                .execute(
                    "UPDATE dispatch_jobs SET status=?1 WHERE id=?2",
                    params![terminal, id],
                )
                .unwrap();
            insert_job(&service, "replacement", "demo", "queued", "worker-b", 1);
            let replacement_body = json!({"text":"replacement","source":{"chatId":"chat-a","messageId":"replacement","senderId":"user-a"},"workItemUrl":"https://PROJECT.FEISHU.CN:443/demo/issue/detail/123?view=other"});
            service
                .connection
                .lock()
                .unwrap()
                .execute(
                    "UPDATE dispatch_jobs SET body=?1 WHERE id='replacement'",
                    [replacement_body.to_string()],
                )
                .unwrap();
            let input = json!({"requestId":"new-input","jobId":id,"source":{"chatId":"chat-a","messageId":"new-input","senderId":"user-a"},"text":"resume"});
            assert_eq!(service.bridge("input", input.clone()), Err("conflict"));
            let connection = service.connection.lock().unwrap();
            assert_eq!(job(&connection, &id).unwrap()["status"], terminal);
            assert_eq!(job(&connection, &id).unwrap()["round"], 1);
            for table in ["dispatch_inputs", "dispatch_requests"] {
                let count: i64 = connection
                    .query_row(
                        &format!("SELECT COUNT(*) FROM {table} WHERE id='new-input'"),
                        [],
                        |row| row.get(0),
                    )
                    .unwrap();
                assert_eq!(count, 0);
            }
            connection
                .execute(
                    "UPDATE dispatch_jobs SET status='failed' WHERE id='replacement'",
                    [],
                )
                .unwrap();
            drop(connection);
            assert_eq!(service.bridge("input", input).unwrap()["job"]["round"], 2);
        }
    }

    #[test]
    fn conflicting_explicit_and_reply_targets_are_rejected() {
        let service = service();
        let id = submit(&service, "source-a")["job"]["id"]
            .as_str()
            .unwrap()
            .to_owned();
        service
            .worker("worker-a", "claim", json!({"projects":["demo"]}))
            .unwrap();
        service.worker("worker-a", "update", json!({"jobId":id,"round":1,"eventId":"waiting","status":"awaiting_input","text":"waiting"})).unwrap();
        service.bridge("submit", json!({"requestId":"source-b","source":{"chatId":"chat-a","messageId":"source-b","senderId":"user-a"},"text":"other task","workItemUrl":"https://project.feishu.cn/demo/issue/detail/456"})).unwrap();
        let mut input = json!({"requestId":"followup","jobId":id,"replyTo":"source-b","source":{"chatId":"chat-a","messageId":"followup","senderId":"user-a"},"text":"continue"});
        assert_eq!(service.bridge("input", input.clone()), Err("conflict"));
        input["replyTo"] = json!("unknown-message");
        assert_eq!(service.bridge("input", input.clone()), Err("not_found"));
        input["replyTo"] = json!("source-a");
        assert_eq!(service.bridge("input", input).unwrap()["job"]["round"], 2);
    }

    fn revoke_demo(service: &mut Dispatch) {
        service.settings.projects[0].worker_ids = vec!["worker-b".into()];
        service.settings.projects.push(serde_json::from_value(json!({"key":"other","urlPrefixes":["https://project.feishu.cn/other/"],"chatIds":["chat-a"],"senderIds":["user-a"],"workerIds":["worker-a"]})).unwrap());
    }

    #[test]
    fn recovery_refuses_jobs_from_revoked_projects() {
        let mut service = service();
        submit(&service, "request");
        service
            .worker("worker-a", "claim", json!({"projects":["demo"]}))
            .unwrap();
        revoke_demo(&mut service);
        assert_eq!(
            service.worker("worker-a", "claim", json!({"projects":["other"]})),
            Err("forbidden")
        );
        assert_eq!(
            service.worker("worker-a", "list", json!({})).unwrap()["jobs"],
            json!([])
        );
    }

    #[test]
    fn job_list_filters_current_projects_before_enforcing_twenty_job_limit() {
        let mut service = service();
        revoke_demo(&mut service);
        for number in 0..30 {
            insert_job(
                &service,
                &format!("allowed-{number}"),
                "other",
                "delivered",
                "worker-a",
                number,
            );
            insert_job(
                &service,
                &format!("revoked-{number}"),
                "demo",
                "delivered",
                "worker-a",
                number + 100,
            );
        }
        let result = service.worker("worker-a", "list", json!({})).unwrap();
        let jobs = result["jobs"].as_array().unwrap();
        assert_eq!(jobs.len(), 20);
        assert!(jobs.iter().all(|job| job["project"] == "other"));
        assert_eq!(jobs[0]["id"], "allowed-29");
    }

    #[test]
    fn keyed_job_list_returns_an_older_continuation_outside_the_recent_twenty() {
        let service = service();
        insert_job(&service, "older-job", "demo", "queued", "worker-a", 1);
        service
            .connection
            .lock()
            .unwrap()
            .execute("UPDATE dispatch_jobs SET round=2 WHERE id='older-job'", [])
            .unwrap();
        for number in 0..25 {
            insert_job(
                &service,
                &format!("newer-{number}"),
                "demo",
                "delivered",
                "worker-a",
                number + 2,
            );
        }
        let recent = service.worker("worker-a", "list", json!({})).unwrap();
        assert_eq!(recent["jobs"].as_array().unwrap().len(), 20);
        assert!(recent["jobs"]
            .as_array()
            .unwrap()
            .iter()
            .all(|job| job["id"] != "older-job"));
        let expected = job(&service.connection.lock().unwrap(), "older-job").unwrap();
        assert_eq!(expected["round"], 2);
        assert_eq!(expected["status"], "queued");
        assert_eq!(
            service
                .worker_authenticated(
                    "worker-a",
                    "list",
                    json!({"jobId":"older-job","workerToken":"a".repeat(40)})
                )
                .unwrap(),
            json!({"jobs":[expected]})
        );
    }

    #[test]
    fn keyed_job_list_requires_worker_ownership_and_current_project_grant() {
        let mut service = service();
        insert_job(&service, "owned-job", "demo", "running", "worker-a", 1);
        insert_job(&service, "foreign-job", "demo", "running", "worker-b", 2);
        let request = json!({"jobId":"owned-job","workerToken":"a".repeat(40)});
        assert_eq!(
            service.worker_authenticated(
                "worker-a",
                "list",
                json!({"jobId":"foreign-job","workerToken":"a".repeat(40)})
            ),
            Err("forbidden")
        );
        assert_eq!(
            service.worker_authenticated(
                "worker-b",
                "list",
                json!({"jobId":"owned-job","workerToken":"b".repeat(40)})
            ),
            Err("forbidden")
        );
        assert_eq!(
            service.worker_authenticated(
                "worker-a",
                "list",
                json!({"jobId":"owned-job","workerToken":"b".repeat(40)})
            ),
            Err("auth_failed")
        );
        revoke_demo(&mut service);
        assert_eq!(
            service.worker_authenticated("worker-a", "list", request),
            Err("forbidden")
        );
    }

    #[test]
    fn keyed_job_list_validates_identifiers_and_reports_missing_jobs() {
        let service = service();
        for id in [
            json!(""),
            json!("bad/id"),
            json!("x".repeat(257)),
            json!(42),
            Value::Null,
        ] {
            assert_eq!(
                service.worker("worker-a", "list", json!({"jobId":id})),
                Err("invalid_request")
            );
        }
        assert_eq!(
            service.worker("worker-a", "list", json!({"jobId":"missing-job"})),
            Err("not_found")
        );
    }

    #[test]
    fn manifest_schema_rejects_private_metadata_paths_and_invalid_baselines_even_on_retries() {
        let service = service();
        let id = submit(&service, "request")["job"]["id"]
            .as_str()
            .unwrap()
            .to_owned();
        service
            .worker("worker-a", "claim", json!({"projects":["demo"]}))
            .unwrap();
        let update = json!({"jobId":id,"round":1,"eventId":"run","status":"running","text":"running","manifest":manifest()});
        service
            .worker("worker-a", "update", update.clone())
            .unwrap();
        let mut invalid = vec![
            Value::Null,
            json!({"repositories":[]}),
            json!({"repositories":manifest()["repositories"],"sessionId":"private"}),
        ];
        for (key, value) in [
            ("key", json!("C:\\work\\repo")),
            ("baseRef", json!("/private/repo")),
            ("targetRef", json!("\\\\server\\share")),
            ("branch", json!("file:///private/repo")),
            ("sha", json!("abc123")),
            ("writable", json!("yes")),
            ("session", json!("private")),
        ] {
            let mut changed = manifest();
            changed["repositories"][0][key] = value;
            invalid.push(changed);
        }
        for missing in ["key", "baseRef", "targetRef", "sha", "branch", "writable"] {
            let mut changed = manifest();
            changed["repositories"][0]
                .as_object_mut()
                .unwrap()
                .remove(missing);
            invalid.push(changed);
        }
        for invalid_manifest in invalid {
            let mut changed = update.clone();
            changed["manifest"] = invalid_manifest;
            assert_eq!(
                service.worker("worker-a", "update", changed),
                Err("invalid_manifest")
            );
        }
        let mut changed = update;
        changed["manifest"]["repositories"][0]["sha"] = json!("b".repeat(40));
        assert_eq!(
            service.worker("worker-a", "update", changed),
            Err("baseline_changed")
        );
    }

    #[test]
    fn notification_batches_fit_240_kib_with_json_escaping_and_remain_pending() {
        let service = service();
        let id = submit(&service, "request")["job"]["id"]
            .as_str()
            .unwrap()
            .to_owned();
        service
            .worker("worker-a", "claim", json!({"projects":["demo"]}))
            .unwrap();
        for number in 0..20 {
            service.worker("worker-a", "update", json!({"jobId":id,"round":1,"eventId":format!("run-{number}"),"status":"running","text":"\0".repeat(4000)})).unwrap();
        }
        let first = service
            .bridge("notifications", json!({"limit":20}))
            .unwrap();
        assert!(first.to_string().len() <= 240 * 1024);
        let events = first["events"].as_array().unwrap();
        assert!(!events.is_empty());
        assert!(events.len() < 20);
        assert_eq!(
            service
                .bridge("notifications", json!({"limit":20}))
                .unwrap(),
            first
        );
        for event in events {
            assert_eq!(
                service
                    .bridge("notificationClaim", json!({"eventId":event["id"]}))
                    .unwrap()["claimed"],
                true
            );
        }
        let next = service
            .bridge("notifications", json!({"limit":20}))
            .unwrap();
        assert!(!next["events"].as_array().unwrap().is_empty());
        assert!(next.to_string().len() <= 240 * 1024);
    }

    #[test]
    fn worker_credentials_are_required_only_when_projects_are_enabled() {
        assert!(Dispatch::open(":memory:", "x".repeat(40), json!({"projects":[]})).is_ok());
        let mut settings = json!({"projects":[{"key":"demo","urlPrefixes":["https://project.feishu.cn/demo/"],"chatIds":["chat-a"],"senderIds":["user-a"],"workerIds":["worker-a"]}]});
        assert!(matches!(
            Dispatch::open(":memory:", "x".repeat(40), settings.clone()),
            Err("dispatch_config_invalid")
        ));
        settings["workerTokens"] = json!({"worker-a":"short"});
        assert!(Dispatch::open(":memory:", "x".repeat(40), settings.clone()).is_err());
        settings["workerTokens"]["worker-a"] = json!("a".repeat(40));
        assert!(Dispatch::open(":memory:", "x".repeat(40), settings.clone()).is_ok());
        settings["projects"][0]["workerIds"] = json!(["worker-a", "worker-b"]);
        assert!(Dispatch::open(":memory:", "x".repeat(40), settings.clone()).is_err());
        settings["workerTokens"]["worker-b"] = json!("b".repeat(32));
        assert!(Dispatch::open(":memory:", "x".repeat(40), settings).is_ok());
    }

    #[tokio::test]
    async fn websocket_dispatch_requires_installation_token_on_every_job_action() {
        use futures_util::{SinkExt, StreamExt};
        use std::net::SocketAddr;
        use tokio_tungstenite::{
            connect_async, tungstenite::Message, MaybeTlsStream, WebSocketStream,
        };

        async fn call(
            client: &mut WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>,
            action: &str,
            data: Value,
        ) -> Value {
            client
                .send(Message::Text(
                    json!({"id":"request","type":action,"data":data}).to_string(),
                ))
                .await
                .unwrap();
            loop {
                let message = tokio::time::timeout(Duration::from_secs(5), client.next())
                    .await
                    .unwrap()
                    .unwrap()
                    .unwrap();
                if let Message::Text(text) = message {
                    let value: Value = serde_json::from_str(&text).unwrap();
                    if value["id"] == "request" {
                        return value;
                    }
                }
            }
        }

        let worker = "00000000-0000-0000-0000-00000000000a";
        let other = "00000000-0000-0000-0000-00000000000b";
        let worker_token = "a".repeat(40);
        let other_token = "b".repeat(40);
        let settings = json!({"projects":[{"key":"demo","urlPrefixes":["https://project.feishu.cn/demo/"],"chatIds":["chat-a"],"senderIds":["user-a"],"workerIds":[worker,other]}],"workerTokens":{(worker):worker_token,(other):other_token}});
        let dispatch = Arc::new(Dispatch::open(":memory:", "bridge".repeat(8), settings).unwrap());
        let id = submit(&dispatch, "source")["job"]["id"]
            .as_str()
            .unwrap()
            .to_owned();
        let store = Arc::new(crate::store::Store::open(Path::new(":memory:")).unwrap());
        let (_shutdown, shutdown_rx) = tokio::sync::watch::channel(false);
        let mut state = AppState::new(store, "s".repeat(40).into(), Vec::new(), shutdown_rx);
        state.dispatch = Some(dispatch.clone());
        let app = axum::Router::new()
            .route("/ws", axum::routing::get(crate::ws::ws_handler))
            .with_state(Arc::new(state));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .unwrap()
        });
        let (mut client, _) = connect_async(format!("ws://{address}/ws")).await.unwrap();
        assert_eq!(call(&mut client,"hello",json!({"protocolVersion":1,"secret":"s".repeat(40),"userId":worker,"displayName":"synthetic"})).await["type"], "ok");
        for action in [
            "job.claim",
            "job.update",
            "job.cancel",
            "job.inputs",
            "job.inputAck",
            "job.list",
        ] {
            for supplied in [Value::Null, json!("wrong"), json!(other_token)] {
                let mut data = json!({"projects":["demo"],"jobId":id});
                if !supplied.is_null() {
                    data["workerToken"] = supplied;
                }
                let response = call(&mut client, action, data).await;
                assert_eq!(response["code"], "forbidden");
                assert!(!response.to_string().contains(&other_token));
            }
        }
        assert_eq!(
            call(&mut client, "room.create", json!({"name":"legacy room"})).await["type"],
            "ok"
        );
        assert_eq!(
            call(
                &mut client,
                "job.claim",
                json!({"projects":["demo"],"workerToken":worker_token})
            )
            .await["data"]["job"]["id"],
            id
        );
        assert_eq!(call(&mut client,"job.update",json!({"jobId":id,"round":1,"eventId":"waiting","status":"awaiting_input","text":"waiting","workerToken":worker_token})).await["type"], "ok");
        dispatch.bridge("input",json!({"requestId":"input","jobId":id,"source":{"chatId":"chat-a","messageId":"input","senderId":"user-a"},"text":"continue"})).unwrap();
        assert_eq!(
            call(
                &mut client,
                "job.claim",
                json!({"projects":["demo"],"workerToken":worker_token})
            )
            .await["data"]["job"]["round"],
            2
        );
        let inputs = call(
            &mut client,
            "job.inputs",
            json!({"jobId":id,"workerToken":worker_token}),
        )
        .await;
        assert_eq!(inputs["data"]["inputs"][0]["id"], "input");
        assert_eq!(
            call(
                &mut client,
                "job.inputAck",
                json!({"jobId":id,"inputId":"input","workerToken":worker_token})
            )
            .await["data"]["ok"],
            true
        );
        let listed = call(&mut client, "job.list", json!({"workerToken":worker_token})).await;
        assert_eq!(listed["data"]["jobs"][0]["id"], id);
        assert!(!listed.to_string().contains(&worker_token));
        assert!(!listed.to_string().contains("workerToken"));
        let cancelled = call(
            &mut client,
            "job.cancel",
            json!({"jobId":id,"round":2,"eventId":"cancel-ws","workerToken":worker_token}),
        )
        .await;
        assert_eq!(cancelled["data"]["job"]["status"], "cancelled");
        assert!(!cancelled.to_string().contains(&worker_token));
        assert!(!cancelled.to_string().contains("workerToken"));
        client.close(None).await.unwrap();
        server.abort();
    }

    #[test]
    fn validates_source_and_exact_project_boundary() {
        let service = service();
        for (url, sender) in [
            ("https://project.feishu.cn/demo-other/issue/123", "user-a"),
            ("https://project.feishu.cn/demo/issue/123", "other-user"),
            (
                "https://project.feishu.cn.evil.test/demo/issue/123",
                "user-a",
            ),
        ] {
            assert!(service.bridge("submit", json!({"requestId":"r1","source":{"chatId":"chat-a","messageId":"m1","senderId":sender},"text":"task","workItemUrl":url})).is_err());
        }
        assert!(service
            .worker("outsider", "claim", json!({"projects":["demo"]}))
            .is_err());
    }

    #[test]
    fn deduplicates_and_atomically_claims_one_task() {
        let service = service();
        let first = submit(&service, "request-1");
        assert_eq!(submit(&service, "request-1")["created"], false);
        assert_eq!(
            submit(&service, "request-2")["job"]["id"],
            first["job"]["id"]
        );
        let claimed = service
            .worker("worker-a", "claim", json!({"projects":["demo"]}))
            .unwrap();
        assert_eq!(claimed["job"]["id"], first["job"]["id"]);
        assert!(service
            .worker("worker-b", "claim", json!({"projects":["demo"]}))
            .unwrap()["job"]
            .is_null());
        assert_eq!(
            service
                .worker("worker-a", "claim", json!({"projects":["demo"]}))
                .unwrap()["recovery"],
            true
        );
    }

    #[test]
    fn checks_ownership_rounds_and_delivery_transitions() {
        let service = service();
        let job = submit(&service, "r1")["job"]["id"]
            .as_str()
            .unwrap()
            .to_owned();
        service
            .worker("worker-a", "claim", json!({"projects":["demo"]}))
            .unwrap();
        let update = json!({"jobId":job,"round":1,"eventId":"running-1","status":"running","text":"开始执行"});
        assert!(service
            .worker("worker-b", "update", update.clone())
            .is_err());
        service
            .worker("worker-a", "update", update.clone())
            .unwrap();
        service.worker("worker-a", "update", update).unwrap();
        service.worker("worker-a","update",json!({"jobId":job,"round":1,"eventId":"deliver-1","status":"delivered","text":"检查通过，等待验收"})).unwrap();
        assert!(service
            .worker(
                "worker-a",
                "update",
                json!({"jobId":job,"round":1,"eventId":"late","status":"running","text":"late"})
            )
            .is_err());
        assert!(service.bridge("input",json!({"requestId":"other","jobId":job,"source":{"chatId":"other-chat","messageId":"other","senderId":"user-a"},"text":"hijack"})).is_err());
        let input = json!({"requestId":"followup","jobId":job,"source":{"chatId":"chat-a","messageId":"m2","senderId":"user-a"},"text":"补充边界测试"});
        assert_eq!(
            service.bridge("input", input.clone()).unwrap()["job"]["round"],
            2
        );
        assert_eq!(service.bridge("input", input).unwrap()["job"]["round"], 2);
        let next = service
            .worker("worker-a", "claim", json!({"projects":["demo"]}))
            .unwrap();
        assert_eq!(next["job"]["round"], 2);
        let inputs = service
            .worker("worker-a", "inputs", json!({"jobId":job}))
            .unwrap();
        assert_eq!(inputs["inputs"].as_array().unwrap().len(), 1);
        assert!(service
            .worker(
                "worker-a",
                "update",
                json!({"jobId":job,"round":1,"eventId":"stale","status":"delivered","text":"stale"})
            )
            .is_err());
    }

    #[test]
    fn persists_notification_claims_and_maps_reply_ids() {
        let service = service();
        let job = submit(&service, "r1")["job"]["id"].clone();
        service
            .worker("worker-a", "claim", json!({"projects":["demo"]}))
            .unwrap();
        let events = service
            .bridge("notifications", json!({"limit":20}))
            .unwrap();
        let event = events["events"][0]["id"].clone();
        assert_eq!(
            service
                .bridge("notificationClaim", json!({"eventId":event}))
                .unwrap()["claimed"],
            true
        );
        assert_eq!(
            service
                .bridge("notificationClaim", json!({"eventId":event}))
                .unwrap()["claimed"],
            false
        );
        assert!(
            service.bridge("notifications", json!({})).unwrap()["events"]
                .as_array()
                .unwrap()
                .is_empty()
        );
        service
            .bridge("ack", json!({"eventId":event,"messageId":"bot-message"}))
            .unwrap();
        service.worker("worker-a","update",json!({"jobId":job,"round":1,"eventId":"waiting","status":"awaiting_input","text":"需要补充"})).unwrap();
        let next=service.bridge("input",json!({"requestId":"r2","replyTo":"bot-message","source":{"chatId":"chat-a","messageId":"m2","senderId":"user-a"},"text":"补充说明"})).unwrap();
        assert_eq!(next["job"]["id"], job);
        assert_eq!(next["job"]["round"], 2);
    }

    #[test]
    fn preserves_baseline_and_does_not_reexecute_uncertain_work_after_restart() {
        let path = std::env::temp_dir().join(format!(
            "baton-dispatch-{}-{}.db",
            std::process::id(),
            rand::random::<u64>()
        ));
        let settings = json!({"projects":[{"key":"demo","urlPrefixes":["https://project.feishu.cn/demo/"],"chatIds":["chat-a"],"senderIds":["user-a"],"workerIds":["worker-a"]}],"workerTokens":{"worker-a":"a".repeat(40)}});
        let token = "x".repeat(40);
        let service = Dispatch::open(&path, token.clone(), settings.clone()).unwrap();
        let id = submit(&service, "r1")["job"]["id"].clone();
        service
            .worker("worker-a", "claim", json!({"projects":["demo"]}))
            .unwrap();
        service.worker("worker-a","update",json!({"jobId":id,"round":1,"eventId":"run","status":"running","text":"running","manifest":manifest()})).unwrap();
        assert!(service.worker("worker-a","update",json!({"jobId":id,"round":1,"eventId":"change","status":"running","text":"running","manifest":{"repositories":[]}})).is_err());
        let event = service.bridge("notifications", json!({})).unwrap()["events"][0]["id"].clone();
        service
            .bridge("notificationClaim", json!({"eventId":event}))
            .unwrap();
        drop(service);
        let reopened = Dispatch::open(&path, token, settings).unwrap();
        let recovered = reopened
            .worker("worker-a", "claim", json!({"projects":["demo"]}))
            .unwrap();
        assert_eq!(recovered["recovery"], true);
        assert_eq!(recovered["job"]["status"], "running");
        assert_eq!(
            recovered["job"]["manifest"]["repositories"][0]["sha"],
            "a".repeat(40)
        );
        assert!(
            reopened.bridge("notifications", json!({})).unwrap()["events"]
                .as_array()
                .unwrap()
                .iter()
                .all(|item| item["id"] != event)
        );
        drop(reopened);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn concurrent_workers_cannot_both_receive_the_task() {
        let service = Arc::new(service());
        submit(&service, "r1");
        let handles: Vec<_> = ["worker-a", "worker-b"]
            .into_iter()
            .map(|worker| {
                let service = service.clone();
                std::thread::spawn(move || {
                    service
                        .worker(worker, "claim", json!({"projects":["demo"]}))
                        .unwrap()
                })
            })
            .collect();
        let claims: Vec<_> = handles
            .into_iter()
            .map(|handle| handle.join().unwrap())
            .collect();
        assert_eq!(
            claims
                .iter()
                .filter(|reply| !reply["job"].is_null())
                .count(),
            1
        );
    }

    #[tokio::test]
    async fn bridge_http_requires_its_own_token() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let (_shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
        let store = Arc::new(crate::store::Store::open(Path::new(":memory:")).unwrap());
        let mut state = AppState::new(store, "s".repeat(40).into(), Vec::new(), shutdown_rx);
        state.dispatch = Some(Arc::new(service()));
        let app = axum::Router::new()
            .route("/api/dispatch", axum::routing::post(handler))
            .with_state(Arc::new(state));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        for (token, expected) in [
            ("wrong", "403"),
            ("test-bridge-key-of-at-least-32-bytes", "200"),
        ] {
            let body = r#"{"action":"notifications","data":{}}"#;
            let request=format!("POST /api/dispatch HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len());
            let mut stream = tokio::net::TcpStream::connect(address).await.unwrap();
            stream.write_all(request.as_bytes()).await.unwrap();
            let mut response = String::new();
            stream.read_to_string(&mut response).await.unwrap();
            assert!(response.starts_with(&format!("HTTP/1.1 {expected}")));
            assert!(!response.contains(token));
        }
        server.abort();
    }
}
