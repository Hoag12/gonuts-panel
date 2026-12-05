//! One-minute pricing-sync operation manager.
//!
//! Port of `panel/internal/web/pricing_sync.go`. A scan samples every online
//! eligible account, picks only sustained booked-profit growth, exports the
//! winning account's pricing rules through the relay, and applies them to the
//! remaining accounts with a status document for the dashboard to poll.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use serde::Serialize;

use super::Server;
use crate::pricing::{
    PricingScanTrack, PricingScanWinner, evaluate_pricing_scan, has_pricing_sync_capability,
    scan_offsets, valid_pricing_profit,
};

const MAX_TARGETS: usize = 20;
const MAX_CODE_LENGTH: usize = 32_000;
const APPLY_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, Clone)]
pub struct PricingScanConfig {
    pub duration: Duration,
    pub interval: Duration,
    pub min_samples: usize,
    pub min_span: Duration,
    pub max_telemetry_age: Duration,
    pub operation_ttl: Duration,
}

impl Default for PricingScanConfig {
    fn default() -> Self {
        PricingScanConfig {
            duration: Duration::from_secs(60),
            interval: Duration::from_secs(5),
            min_samples: 8,
            min_span: Duration::from_secs(50),
            max_telemetry_age: Duration::from_secs(30),
            operation_ttl: Duration::from_secs(5 * 60),
        }
    }
}

#[derive(Debug)]
pub enum StartError {
    Active,
    Candidates,
    TooMany,
    Store(String),
}

impl std::fmt::Display for StartError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            StartError::Active => "a pricing scan is already running",
            StartError::Candidates => "at least two online accounts must support pricing sync",
            StartError::TooMany => "pricing sync is limited to 20 target accounts",
            StartError::Store(message) => message,
        })
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SourceView {
    pub id: i64,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub profit1h: Option<i64>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TargetView {
    pub id: i64,
    pub name: String,
    pub status: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub reason: String,
    #[serde(skip_serializing_if = "is_zero_usize")]
    pub applied: usize,
}

fn is_zero_usize(value: &usize) -> bool {
    *value == 0
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Operation {
    pub id: String,
    pub status: String,
    pub started_at: i64,
    pub updated_at: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<i64>,
    pub duration_ms: i64,
    pub elapsed_ms: i64,
    pub samples: usize,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scan: Option<PricingScanWinner>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<SourceView>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub targets: Vec<TargetView>,
    #[serde(skip)]
    owner: String,
    #[serde(skip)]
    candidate_ids: Vec<i64>,
}

/// In-memory one-scan-per-owner coordinator.
pub struct PricingSyncManager {
    cfg: PricingScanConfig,
    ops: Mutex<HashMap<String, Operation>>,
    active: Mutex<HashMap<String, String>>,
}

impl PricingSyncManager {
    pub fn new(cfg: PricingScanConfig) -> PricingSyncManager {
        PricingSyncManager {
            cfg,
            ops: Mutex::new(HashMap::new()),
            active: Mutex::new(HashMap::new()),
        }
    }

    pub fn duration_ms(&self) -> i64 {
        self.cfg.duration.as_millis() as i64
    }

    /// Starts one scan for `owner`, or reports why it cannot.
    pub fn start(
        self: &Arc<Self>,
        server: Arc<Server>,
        owner: String,
    ) -> Result<String, StartError> {
        let installations = server.store.installations(&owner);
        let mut candidates: Vec<_> = installations
            .into_iter()
            .filter(|installation| {
                server.hub.online(installation.id) && has_pricing_sync_capability(installation)
            })
            .collect();
        if candidates.len() < 2 {
            return Err(StartError::Candidates);
        }
        if candidates.len() > MAX_TARGETS + 1 {
            return Err(StartError::TooMany);
        }
        candidates.sort_by_key(|installation| installation.id);
        let token = crate::crypto::random_token(12)
            .map_err(|error| StartError::Store(error.to_string()))?;
        let id = format!("ps_{token}");
        let now = unix_millis(SystemTime::now());
        let operation = Operation {
            id: id.clone(),
            status: "scanning".into(),
            started_at: now,
            updated_at: now,
            finished_at: None,
            duration_ms: self.duration_ms(),
            elapsed_ms: 0,
            samples: 0,
            message: String::new(),
            scan: None,
            source: None,
            targets: Vec::new(),
            owner: owner.clone(),
            candidate_ids: candidates
                .iter()
                .map(|installation| installation.id)
                .collect(),
        };
        {
            let mut ops = lock(&self.ops);
            cleanup(&mut ops, &self.cfg, SystemTime::now());
            let mut active = lock(&self.active);
            if active.contains_key(&owner) {
                return Err(StartError::Active);
            }
            active.insert(owner, id.clone());
            ops.insert(id.clone(), operation);
        }
        let manager = Arc::clone(self);
        let run_id = id.clone();
        tokio::spawn(async move {
            manager.run(server, run_id).await;
        });
        Ok(id)
    }

    /// Returns one owner-scoped operation clone.
    pub fn get(&self, owner: &str, id: &str) -> Option<Operation> {
        let mut ops = lock(&self.ops);
        cleanup(&mut ops, &self.cfg, SystemTime::now());
        ops.get(id)
            .filter(|operation| operation.owner == owner)
            .cloned()
    }

    async fn run(self: Arc<Self>, server: Arc<Server>, id: String) {
        let (owner, candidate_ids) = {
            let ops = lock(&self.ops);
            let Some(operation) = ops.get(&id) else {
                return;
            };
            (operation.owner.clone(), operation.candidate_ids.clone())
        };
        let started = tokio::time::Instant::now();
        let offsets = scan_offsets(self.cfg.duration, self.cfg.interval);
        let mut tracks: HashMap<i64, PricingScanTrack> = candidate_ids
            .iter()
            .map(|id| {
                (
                    *id,
                    PricingScanTrack {
                        id: *id,
                        eligible: true,
                        ..Default::default()
                    },
                )
            })
            .collect();

        for (index, offset) in offsets.iter().enumerate() {
            if index > 0 {
                tokio::time::sleep_until(started + *offset).await;
            }
            self.sample(&server, &owner, &candidate_ids, &mut tracks);
            self.progress(&id, index + 1, offset.as_millis() as i64);
        }

        let ordered: Vec<PricingScanTrack> = candidate_ids
            .iter()
            .filter_map(|id| tracks.get(id).cloned())
            .collect();
        let winner = match evaluate_pricing_scan(&ordered, self.cfg.min_samples, self.cfg.min_span)
        {
            Ok(winner) => winner,
            Err(reason) => {
                self.finish(&id, "failed", reason);
                return;
            }
        };
        let Some(source) = server.store.installation(winner.id) else {
            self.finish(
                &id,
                "failed",
                "the winning account changed before pricing could be applied",
            );
            return;
        };
        let Some(profit) = valid_pricing_profit(
            &source,
            server.hub.online(source.id),
            unix_millis(SystemTime::now()),
            self.cfg.max_telemetry_age,
        ) else {
            self.finish(
                &id,
                "failed",
                "the winning account changed before pricing could be applied",
            );
            return;
        };
        {
            let mut ops = lock(&self.ops);
            if let Some(operation) = ops.get_mut(&id) {
                operation.status = "applying".into();
                operation.scan = Some(winner.clone());
                operation.source = Some(SourceView {
                    id: source.id,
                    name: source.name.clone(),
                    profit1h: Some(profit),
                });
                operation.samples = offsets.len();
                operation.elapsed_ms = self.cfg.duration.as_millis() as i64;
                operation.updated_at = unix_millis(SystemTime::now());
            }
        }
        if let Some(reason) = self.apply(&server, &id, &source).await {
            self.finish(&id, "failed", &reason);
            return;
        }
        self.finish(&id, "completed", "");
    }

    fn sample(
        &self,
        server: &Server,
        owner: &str,
        candidate_ids: &[i64],
        tracks: &mut HashMap<i64, PricingScanTrack>,
    ) {
        let installations: HashMap<i64, _> = server
            .store
            .installations(owner)
            .into_iter()
            .map(|installation| (installation.id, installation))
            .collect();
        let now = SystemTime::now();
        for id in candidate_ids {
            let Some(track) = tracks.get_mut(id) else {
                continue;
            };
            let Some(installation) = installations.get(id) else {
                track.eligible = false;
                continue;
            };
            let Some(value) = valid_pricing_profit(
                installation,
                server.hub.online(*id),
                unix_millis(now),
                self.cfg.max_telemetry_age,
            ) else {
                track.eligible = false;
                continue;
            };
            track.last_at = unix_millis(now);
            if track.values.is_empty() {
                track.first_at = track.last_at;
            }
            track.values.push(value);
        }
    }

    fn progress(&self, id: &str, samples: usize, elapsed_ms: i64) {
        let mut ops = lock(&self.ops);
        if let Some(operation) = ops.get_mut(id) {
            operation.samples = samples;
            operation.elapsed_ms = elapsed_ms;
            operation.updated_at = unix_millis(SystemTime::now());
        }
    }

    async fn apply(
        &self,
        server: &Arc<Server>,
        _id: &str,
        source: &crate::model::Installation,
    ) -> Option<String> {
        let mut targets: Vec<_> = server
            .store
            .installations(&source.discord_id)
            .into_iter()
            .filter(|installation| installation.id != source.id)
            .collect();
        targets.sort_by_key(|installation| installation.id);
        let mut results = Vec::with_capacity(targets.len());
        let mut eligible = Vec::new();
        for (index, installation) in targets.iter().enumerate() {
            let (status, reason) = if !server.hub.online(installation.id) {
                ("offline", String::new())
            } else if !has_pricing_sync_capability(installation) {
                ("unsupported", String::new())
            } else {
                eligible.push(index);
                ("pending", String::new())
            };
            results.push(TargetView {
                id: installation.id,
                name: installation.name.clone(),
                status: status.into(),
                reason,
                applied: 0,
            });
        }
        if eligible.is_empty() {
            return Some("no other online account supports pricing sync".into());
        }
        if eligible.len() > MAX_TARGETS {
            return Some("pricing sync is limited to 20 target accounts".into());
        }
        if !server.allow_commands(
            &format!("command:{}", source.discord_id),
            1 + eligible.len(),
        ) {
            return Some("too many commands".into());
        }

        let exported = match tokio::time::timeout(
            APPLY_TIMEOUT,
            server
                .hub
                .panel_request(source.id, serde_json::json!({"op": "pricing_export"})),
        )
        .await
        {
            Ok(Ok(result)) if result.status == 200 => result,
            _ => return Some("could not export pricing rules from the source account".into()),
        };
        let Ok(export) = serde_json::from_slice::<PricingExport>(&exported.body) else {
            return Some("the source account returned invalid pricing rules".into());
        };
        if !export.ok || export.code.len() > MAX_CODE_LENGTH || !valid_pricing_code(&export.code) {
            return Some("the source account returned invalid pricing rules".into());
        }

        let futures = eligible.iter().map(|index| {
            let hub = Arc::clone(&server.hub);
            let code = export.code.clone();
            let target_id = targets[*index].id;
            async move {
                let result = tokio::time::timeout(
                    APPLY_TIMEOUT,
                    hub.panel_request(
                        target_id,
                        serde_json::json!({"op": "pricing_apply", "code": code}),
                    ),
                )
                .await;
                (result, target_id)
            }
        });
        let outcomes = futures_util::future::join_all(futures).await;
        for (outcome, target_id) in outcomes {
            let Some(index) = targets
                .iter()
                .position(|installation| installation.id == target_id)
            else {
                continue;
            };
            match outcome {
                Ok(Ok(result)) if result.status == 200 => {
                    match serde_json::from_slice::<PricingApply>(&result.body) {
                        Ok(apply) if apply.ok => {
                            results[index].status = "applied".into();
                            results[index].applied = apply.applied;
                        }
                        Ok(apply) => {
                            let reason = if apply.note.trim().is_empty() {
                                "client rejected pricing rules".to_owned()
                            } else {
                                crate::protocol::truncate(apply.note.trim(), 160)
                            };
                            results[index].status = "failed".into();
                            results[index].reason = reason;
                        }
                        Err(_) => {
                            results[index].status = "failed".into();
                            results[index].reason = "client rejected pricing rules".into();
                        }
                    }
                }
                _ => {
                    results[index].status = "failed".into();
                    results[index].reason = "client did not answer".into();
                }
            }
        }
        {
            let mut ops = lock(&self.ops);
            if let Some(operation) = ops.get_mut(_id) {
                operation.targets = results;
                operation.updated_at = unix_millis(SystemTime::now());
            }
        }
        None
    }

    fn finish(&self, id: &str, status: &str, message: &str) {
        let mut ops = lock(&self.ops);
        if let Some(operation) = ops.get_mut(id) {
            operation.status = status.into();
            operation.message = message.into();
            operation.finished_at = Some(unix_millis(SystemTime::now()));
            operation.updated_at = operation.finished_at.unwrap_or(0);
            lock(&self.active).remove(&operation.owner);
        }
    }
}

#[derive(serde::Deserialize)]
struct PricingExport {
    #[serde(default)]
    ok: bool,
    #[serde(default)]
    code: String,
}

#[derive(serde::Deserialize)]
struct PricingApply {
    #[serde(default)]
    ok: bool,
    #[serde(default)]
    applied: usize,
    #[serde(default)]
    note: String,
}

fn valid_pricing_code(code: &str) -> bool {
    let Some(rest) = code.strip_prefix("DB1-") else {
        return false;
    };
    if rest.is_empty() {
        return false;
    }
    rest.split('-').all(|group| {
        !group.is_empty()
            && group
                .chars()
                .all(|character| character.is_ascii_uppercase() || ('2'..='7').contains(&character))
    })
}

fn cleanup(ops: &mut HashMap<String, Operation>, cfg: &PricingScanConfig, now: SystemTime) {
    let now = unix_millis(now);
    let ttl = cfg.operation_ttl.as_millis() as i64;
    ops.retain(|_, operation| {
        operation
            .finished_at
            .is_none_or(|finished| now - finished <= ttl)
    });
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

fn unix_millis(time: SystemTime) -> i64 {
    time.duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as i64)
        .unwrap_or(0)
}
