//! CodecTrans — video transcoding service (Rust/axum + ffmpeg).
//!
//! MVP (increment 1):
//!   - upload an input media file
//!   - start a transcode job (target video/audio codec + container)
//!   - poll job progress (parsed from ffmpeg stderr)
//!   - list jobs, download the produced file
//!   - serve the React frontend from /
//!
//! Layout (relative to CWD):
//!   uploads/  input files
//!   outputs/  transcoded files
//!   frontend/dist  built React app (served at /)

#![allow(non_snake_case, unused)]

use axum::{
    body::Bytes,
    extract::{
        multipart::Multipart,
        path::Path as UrlPath,
        Query,
        DefaultBodyLimit,
        State,
    },
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{delete, get, post},
    Json,
    Router,
};
use futures_util::StreamExt;
use mdns_sd::{ServiceDaemon, ServiceEvent, ServiceInfo, ResolvedService, IfKind};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::net::{IpAddr, UdpSocket};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::io::AsyncWriteExt;
use tokio::process::Command;
use tower_http::services::ServeDir;
use tower_http::cors::CorsLayer;
use axum::middleware::Next;
use axum::extract::{ConnectInfo, Request};
use axum::http::header;

// ============================================================
//  Paths / config
// ============================================================

fn base_dir() -> PathBuf {
    std::env::var("CT_BASE").map(PathBuf::from).unwrap_or_else(|_| {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).parent().unwrap_or(PathBuf::from(".").as_path()).to_path_buf()
    })
}

fn uploads_dir() -> PathBuf {
    let d = base_dir().join("uploads");
    let _ = std::fs::create_dir_all(&d);
    d
}
fn outputs_dir() -> PathBuf {
    let d = base_dir().join("outputs");
    let _ = std::fs::create_dir_all(&d);
    d
}
fn frontend_dir() -> PathBuf {
    // CT_FRONTEND overrides the built-UI location (Docker: the image bakes
    // dist in while CT_BASE points at a data volume).
    std::env::var("CT_FRONTEND")
        .map(PathBuf::from)
        .unwrap_or_else(|_| base_dir().join("frontend").join("dist"))
}

/// Max upload size in bytes. `Multipart` defaults to 2MB, which silently breaks
/// real video uploads ("Failed to fetch" in the browser). Override with
/// CT_MAX_UPLOAD_MB (default 8192 MB = 8GB).
fn max_upload_bytes() -> usize {
    let mb: usize = std::env::var("CT_MAX_UPLOAD_MB")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(8192);
    mb.saturating_mul(1024 * 1024)
}

fn now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

/// Best-effort LAN IPv4 of this host (egress interface). Used for mDNS TXT.
fn lan_ip() -> String {
    if let Ok(sock) = UdpSocket::bind("0.0.0.0:0") {
        // "connect" to a public address picks the egress interface without
        // sending any packet.
        if sock.connect("8.8.8.8:80").is_ok() {
            if let Ok(addr) = sock.local_addr() {
                return addr.ip().to_string();
            }
        }
    }
    "127.0.0.1".to_string()
}
/// mDNS/`.local.` hostname for this host (used in the A/AAAA record).
fn mdns_hostname() -> String {
    let base = std::env::var("HOSTNAME")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            std::fs::read_to_string("/etc/hostname")
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_else(|| "host".into());
    format!("{base}.local.")
}

// ============================================================
//  Job model + store
// ============================================================

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Job {
    pub id: String,
    pub input_file: String,
    pub output_file: String,
    pub video_codec: String,
    /// Encoder the node actually runs — may be an HW-accelerated variant of
    /// `video_codec` chosen at dispatch time (e.g. h264 -> h264_nvenc).
    pub effective_video_codec: String,
    pub audio_codec: String,
    pub container: String,
    pub crf: Option<u32>,
    /// Target video bitrate in kbps (set when the user picks "% of source"
    /// mode). Wins over `crf` when present: `-b:v` + `-maxrate` + `-bufsize`.
    pub video_bitrate: Option<u32>,
    /// The source-video percentage the user requested (100 = same bitrate).
    pub bitrate_pct: Option<u32>,
    /// Source video bitrate in bits/s (from ffprobe) — for UI display.
    pub source_bit_rate: Option<u64>,
    pub status: String,          // queued | dispatched | running | done | error
    pub progress: f64,           // 0.0 .. 1.0
    pub created_at: i64,
    pub started_at: Option<i64>,
    /// When the node CLAIMED this job (queued -> dispatched). The
    /// stuck-dispatched self-heal must age from THIS, not created_at: a job
    /// that sat in the queue for 9 minutes must not be re-queued 30 seconds
    /// after a legitimate claim (that steals an in-flight encode).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dispatched_at: Option<i64>,
    pub finished_at: Option<i64>,
    pub error: Option<String>,
    pub input_size: Option<u64>,
    pub output_size: Option<u64>,
    /// Which node this job is (or was) dispatched to. None = run on the server.
    pub node_id: Option<String>,
    /// "server" or the node name that executes/ran the job.
    pub executed_by: String,
    /// true when effective_video_codec was auto-rewritten to an HW encoder.
    pub accelerated: bool,
    /// Set for library-automation jobs: path relative to the storage root, so
    /// the node can pull the source and the result lands next to it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lib_path: Option<String>,
    /// Multi-GPU: the physical device index (0-based within its kind, as
    /// reported in `accels`) the node must pin this encode to
    /// (CUDA_VISIBLE_DEVICES / -vaapi_device / -qsv_device). None = let the
    /// backend pick (single-device machines, software).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gpu_device: Option<u32>,
    /// Post-encode plan — the ops chained on the encode node's output
    /// port (verify/replace/saveHere/requeue), executed in order when the
    /// result arrives. Empty = plain encode (output lands next to source).
    #[serde(default)]
    pub post: Vec<PostOp>,
    /// Absolute path of the source file ON THE SERVER'S HOST. A node whose
    /// filesystem shares that path (a node container on the same NAS) reads
    /// the input directly — skipping the multi-GB loopback download.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_input: Option<String>,
    /// "encode" (default) | "health" — a pre-encode source-integrity spot
    /// check executed by a node that shares the source's filesystem (its
    /// `mounts` cover `local_input`), so the decode cost lands on the node
    /// instead of the server. Carries precomputed decode windows.
    #[serde(default = "default_job_kind")]
    pub kind: String,
    /// Precomputed decode windows for kind="health" jobs: (seek s, len s,
    /// per-window timeout s, full-file "all" mode). The node runs each
    /// window with `-ss/-t [-frames:v 120] -f null` and reports the verdict.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub health_windows: Option<Vec<HealthWindow>>,
    /// The node's verdict for kind="health": true = source decodes clean in
    /// every window. Set only on terminal statuses.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub healthy: Option<bool>,
    /// Absolute path of the server's outputs/ staging dir ON THE SERVER'S
    /// HOST. A node sharing that filesystem moves its finished file straight
    /// there (a same-FS rename) and reports `localStage` instead of uploading.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_output: Option<String>,
}

fn default_job_kind() -> String {
    "encode".into()
}

/// One decode window of a health-check job (server-side computation of the
/// srcHealth graph node's mode/percentage, so the node stays dumb).
#[derive(Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HealthWindow {
    pub seek: f64,
    pub len: f64,
    pub timeout_s: u64,
    pub full_check: bool,
}

/// One accelerator as reported by a node: a physical device (GPU or iGPU)
/// + backend + the encoders that actually work on it. The UI groups these as
/// "GPU #0", "CPU #0", ...
#[derive(Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct Accel {
    pub kind: String,     // "gpu" (discrete) | "cpu" (iGPU)
    pub device: u32,      // 0-based index within its kind
    pub name: String,
    pub backend: String,  // "nvenc" | "qsv" | "vaapi"
    pub encoders: Vec<String>,
}

/// A registered transcoding node and its ffmpeg acceleration capabilities.
#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Node {
    pub id: String,
    pub name: String,
    /// UI display-name override (rename from the dashboard gear). None = use
    /// the registration name (which the node itself keeps sending).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    pub ffmpeg_version: String,
    /// HW acceleration methods from `ffmpeg -haccels` (cuda, vaapi, qsv, ...).
    pub haccels: Vec<String>,
    /// Encoders that are HW-accelerated (h264_nvenc, hevc_vaapi, ...).
    pub hw_encoders: Vec<String>,
    /// Grouped per physical device (GPU #0 nvenc, CPU #0 qsv/vaapi, ...).
    pub accels: Vec<Accel>,
    /// Startup diagnostics from the node (probe failure reasons, driver
    /// state) — how headless/container nodes get debugged.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub diag: Vec<String>,
    /// Worker-resource selection (dashboard gear): which accel backends this
    /// node may be used for (e.g. disable the Intel iGPU because its encodes
    /// contend with the dGPU for CPU). `None` (key absent = never configured)
    /// = all backends; `Some(list)` = exactly that list — an empty list
    /// disables ALL HW workers (software only if `allow_software`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled_backends: Option<Vec<String>>,
    /// When false, the node is never given a software-encoder fallback job.
    #[serde(default = "default_true")]
    pub allow_software: bool,
    /// How many jobs the node may run at once (e.g. a 2-slice NVENC GPU can
    /// do 2-3 encodes without losing throughput). Default 1.
    #[serde(default = "default_one")]
    pub max_jobs: u32,
    /// Concurrent PRE-ENCODE health checks this node may run (scan phase 2):
    /// source-integrity decodes for files on filesystems the node shares
    /// (see `mounts`), offloading the decode cost from the server. Separate
    /// from `max_jobs` — health checks never block an encode slot. 0 (default)
    /// = the node takes no health jobs.
    #[serde(default)]
    pub health_workers: u32,
    /// Absolute mount roots on the node's filesystem that also exist on the
    /// server (e.g. ["/media"] for a node container on the same NAS). Health
    /// jobs are only routed to nodes whose mounts cover the source path —
    /// the node reads the file directly, no download.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mounts: Vec<String>,
    pub status: String,          // online | offline
    pub last_heartbeat: i64,
    /// When this node was first seen in the registry (epoch ms; persisted in Redis).
    pub first_seen: i64,
    pub current_job: Option<String>,
    // ── live stats (latest heartbeat) ──
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cpu_pct: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ram_used_mb: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ram_total_mb: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gpu_temp: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gpu_util: Option<u64>,
}

/// The name shown in the UI: display override, else the registration name.
impl Node {
    pub fn display(&self) -> &str {
        self.display_name.as_deref().filter(|s| !s.is_empty()).unwrap_or(&self.name)
    }
}

/// A node seen via mDNS LAN discovery (may not have registered yet).
#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Discovered {
    pub name: String,
    pub ip: String,
    pub port: u16,
    pub hw_encoders: Vec<String>,
    pub ffmpeg_version: String,
    pub last_seen: i64,
}

/// One video in the storage library (scanned by the server, read-only).
#[derive(Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct LibraryEntry {
    pub path: String,          // relative to the folder (or storage root for ad-hoc)
    pub name: String,          // base filename
    /// Registered folder id this entry belongs to (None = ad-hoc root scan).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder: Option<String>,
    pub size: u64,
    pub duration: Option<f64>, // seconds
    pub video_codec: Option<String>,
    pub audio_codec: Option<String>,
    pub container: Option<String>,
    // source analysis (task: show what's in each file before re-encoding)
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub fps: Option<f64>,
    pub video_bit_rate: Option<u64>, // bits/s
    pub audio_bit_rate: Option<u64>, // bits/s
    pub pix_fmt: Option<String>,
    pub status: String,        // pending | queued | done | skipped | error
    pub reencoded: Option<String>, // output filename (staged next to the source)
    pub new_size: Option<u64>,
    /// Effective video codec of the finished output (e.g. "hevc_nvenc").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new_codec: Option<String>,
    pub error: Option<String>,
    /// Persisted encode decision (SavedDecision JSON) from the last scan
    /// evaluation — lets a rescan re-DISPATCH a still-pending entry without
    /// re-running the probe + srcHealth decode (the 5-minute auto-scan would
    /// otherwise re-decode every queued-waiting file, burning the whole CPU
    /// for no reason). Cleared whenever the entry leaves "pending" for
    /// anything other than a failed dispatch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decision: Option<String>,
    /// logic_version of the config when `decision` was made. Decisions
    /// older than the current version are RE-EVALUATED on the next scan —
    /// the logic changed in between, so a blind re-dispatch would keep
    /// applying the pre-change decision forever (stale filter).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decision_version: Option<u64>,
    /// Consecutive re-queues by a post-encode requeue node. Capped at
    /// MAX_REQUEUE_ATTEMPTS — a DETERMINISTIC post-encode failure (e.g. the
    /// srcHealth gate on a corrupted source) would otherwise re-encode the
    /// same file forever: the saved decision replays encode+requeue on
    /// every scan. Reset on fresh scan evaluation and on manual ⟳.
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub requeue_count: u32,
    /// Last pre-encode source-health verdict (scan phase 2): Some(true) =
    /// the srcHealth spot decode(s) passed, Some(None) = never checked
    /// (no srcHealth gate in the file's logic, or the check is disabled).
    /// The phase-3 graph evaluation feeds this value into the srcHealth
    /// condition instead of decoding again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub src_health: Option<bool>,
    /// Last ffprobe attempt could not read the file at all (I/O error /
    /// unreadable header). Such a file is NOT "notvideo": it stays
    /// pending and is re-probed on the next scan, so a transient read
    /// failure can't permanently mislabel it.
    #[serde(default)]
    pub probe_failed: bool,
    /// Display pipeline stage (computed, not persisted):
    /// pending → pre-checking (health decode in flight) → queuing →
    /// transcoding → done/skipped. Empty = same as `status`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub stage: String,
}

/// Default post-encode requeue cap (overridable via the settings tab,
/// LibraryConfig.requeue_limit).
const DEFAULT_REQUEUE_LIMIT: u32 = 3;

/// Effective requeue cap from the persisted settings (0/absent → default).
fn effective_requeue_limit() -> u32 {
    load_lib_cfg()
        .requeue_limit
        .filter(|v| *v > 0)
        .unwrap_or(DEFAULT_REQUEUE_LIMIT)
        .max(1)
}

fn is_zero_u32(v: &u32) -> bool {
    *v == 0
}

/// The outcome of a scan's graph evaluation for one file — persisted on the
/// entry so later scans can re-dispatch (queue) it without re-evaluating.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SavedDecision {
    pub target: TargetCfg,
    pub post: Vec<PostOp>,
    pub hw_only: bool,
}

impl LibraryEntry {
    /// Catalog key: unique across folders ("{folder_id}/{rel}", or the
    /// relative path itself for ad-hoc root scans). Also stored on the job
    /// as `lib_path` so the node can fetch the source and the result is
    /// placed next to it.
    pub fn key(&self) -> String {
        match &self.folder {
            Some(f) => format!("{f}/{}", self.path),
            None => self.path.clone(),
        }
    }
}

/// Queue pause control (worker pause / pause-all). A paused node keeps its
/// RUNNING jobs but receives no NEW work: dispatch never targets it and its
/// poll returns no jobs. Persisted to queue_state.json so a server restart
/// does not silently resume a paused farm.
#[derive(Clone, Default, Serialize, Deserialize)]
pub struct PauseState {
    #[serde(default)]
    pub all: bool,
    #[serde(default)]
    pub nodes: Vec<String>, // node ids
}

impl PauseState {
    pub fn node_paused(&self, id: &str) -> bool {
        self.all || self.nodes.iter().any(|n| n == id)
    }
}

fn pause_path() -> PathBuf {
    base_dir().join("queue_state.json")
}
fn load_pause_state() -> PauseState {
    std::fs::read_to_string(pause_path())
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}
fn save_pause_state(p: &PauseState) {
    let _ = std::fs::write(pause_path(), serde_json::to_string(p).unwrap_or_default());
}

/// Drop paused nodes from a candidate list (dispatch gates). Paused nodes
/// stay ONLINE in the registry/UI — they simply take no new work.
fn pause_filter(online: Vec<Node>, store: &Store) -> Vec<Node> {
    let p = store.lock().unwrap_or_else(|p2| p2.into_inner()).pause.clone();
    online.into_iter().filter(|n| !p.node_paused(&n.id)).collect()
}

pub struct JobStore {
    jobs: HashMap<String, Job>,
    discovered: HashMap<String, Discovered>,
    library: HashMap<String, LibraryEntry>, // keyed by relative path
    storage_root: String,
    /// Node registry lives in Redis (persistent identity + liveness); this is
    /// the shared connection handle.
    redis: RConn,
    /// Worker pause state (persisted — see PauseState).
    pub pause: PauseState,
}

impl JobStore {
    pub fn new(redis: RConn) -> Self {
        JobStore {
            jobs: HashMap::new(),
            discovered: HashMap::new(),
            library: HashMap::new(),
            storage_root: String::new(),
            redis,
            pause: load_pause_state(),
        }
    }
    /// Clone the Redis handle out (drop any store guard before awaiting on it).
    pub fn redis(&self) -> RConn {
        self.redis.clone()
    }
    pub fn insert(&mut self, j: Job) {
        self.jobs.insert(j.id.clone(), j);
    }
    pub fn update<F: FnOnce(&mut Job)>(&mut self, id: &str, f: F) -> Option<Job> {
        if let Some(j) = self.jobs.get_mut(id) {
            f(j);
            self.jobs.get(id).cloned()
        } else {
            None
        }
    }
    pub fn remove(&mut self, id: &str) -> Option<Job> {
        self.jobs.remove(id)
    }
    pub fn get(&self, id: &str) -> Option<Job> {
        self.jobs.get(id).cloned()
    }
    pub fn list(&self) -> Vec<Job> {
        let mut v: Vec<Job> = self.jobs.values().cloned().collect();
        v.sort_by(|a, b| b.created_at.cmp(&a.created_at));
        v
    }

    /// Terminal-state jobs (done/error/cancelled) accumulate forever — the UI
    /// history is fed from them and the 2s /api/jobs poll serializes the whole
    /// map. Keep only the most recent `keep`; the rest are dropped so memory
    /// and poll cost stay flat no matter how long the server runs.
    pub fn prune_terminal(&mut self, keep: usize) -> usize {
        let done: Vec<(i64, String)> = self
            .jobs
            .values()
            .filter(|j| matches!(j.status.as_str(), "done" | "error" | "cancelled"))
            .map(|j| (j.finished_at.unwrap_or(j.created_at), j.id.clone()))
            .collect();
        if done.len() <= keep {
            return 0;
        }
        let mut done = done;
        done.sort_by_key(|(t, _)| *t);
        let drop = done.len() - keep;
        for (_, id) in done.into_iter().take(drop) {
            self.jobs.remove(&id);
        }
        drop
    }

    // ---- nodes: see the Redis node registry section below ----
    /// Atomically claim the oldest queued job destined for `node_id`.
    /// Finds the best id first, clones ONLY that job (not every candidate —
    /// this runs per poll per node, and Job is a fat struct).
    pub fn claim_for_node(&mut self, node_id: &str) -> Option<Job> {
        let best_id: Option<String> = self
            .jobs
            .values()
            .filter(|j| j.kind == "encode" && j.status == "queued" && j.node_id.as_deref() == Some(node_id))
            .map(|j| (&j.created_at, &j.id))
            .min()
            .map(|(_, id)| id.clone());
        let Some(id) = best_id else { return None };
        let mut j = self.jobs.get(&id)?.clone();
        j.status = "dispatched".into();
        j.dispatched_at = Some(now_ms());
        self.jobs.insert(j.id.clone(), j.clone());
        Some(j)
    }

    /// Health-check job variant: same claim semantics, kind filter — and
    /// ONLY called when the node still has a free health slot (the poll
    /// handler checks that against the node's configured healthWorkers).
    pub fn claim_health_for_node(&mut self, node_id: &str) -> Option<Job> {
        let best_id: Option<String> = self
            .jobs
            .values()
            .filter(|j| j.kind == "health" && j.status == "queued" && j.node_id.as_deref() == Some(node_id))
            .map(|j| (&j.created_at, &j.id))
            .min()
            .map(|(_, id)| id.clone());
        let Some(id) = best_id else { return None };
        let mut j = self.jobs.get(&id)?.clone();
        j.status = "dispatched".into();
        j.dispatched_at = Some(now_ms());
        self.jobs.insert(j.id.clone(), j.clone());
        Some(j)
    }

    // ---- discovered (mDNS LAN discovery) ----
    /// Record / refresh a node seen on the LAN. Keyed by name.
    pub fn upsert_discovered(&mut self, d: Discovered) {
        self.discovered.insert(d.name.clone(), d);
    }
    /// Drop discovered entries not seen within the last `ttl_ms`.
    pub fn prune_discovered(&mut self, ttl_ms: i64) {
        let cutoff = now_ms() - ttl_ms;
        self.discovered
            .retain(|_, d| d.last_seen >= cutoff);
    }
    pub fn list_discovered(&self) -> Vec<Discovered> {
        let mut v: Vec<Discovered> = self.discovered.values().cloned().collect();
        v.sort_by(|a, b| a.name.cmp(&b.name));
        v
    }

    // ---- library (storage catalog, server-side, read-only scan) ----
    pub fn storage_root(&self) -> &str {
        &self.storage_root
    }
    pub fn set_storage_root(&mut self, root: String) {
        self.storage_root = root;
    }
    pub fn list_library(&self) -> Vec<LibraryEntry> {
        let mut v: Vec<LibraryEntry> = self.library.values().cloned().collect();
        v.sort_by(|a, b| a.path.cmp(&b.path));
        v
    }
    /// Replace the whole catalog (after a scan).
    pub fn set_library(&mut self, entries: Vec<LibraryEntry>) {
        self.library.clear();
        for e in entries {
            self.library.insert(e.key(), e);
        }
    }
    pub fn get_library_entry(&self, path: &str) -> Option<LibraryEntry> {
        self.library.get(path).cloned()
    }
    pub fn update_library_entry<F: FnOnce(&mut LibraryEntry)>(
        &mut self,
        path: &str,
        f: F,
    ) -> Option<LibraryEntry> {
        if let Some(e) = self.library.get_mut(path) {
            f(e);
            self.library.get(path).cloned()
        } else {
            None
        }
    }
}

type Store = Arc<Mutex<JobStore>>;

// ============================================================
//  Node registry — Redis (persistent identity + liveness)
//
//  The node map used to live in memory: a server restart wiped it (fresh
//  UUIDs → orphaned queued jobs, offline history lost, no filtering). The
//  registry now lives in Redis:
//
//    ct:node:{id}          HASH  name, ffmpegVersion, haccels, hwEncoders,
//                                accels (JSON), firstSeen, lastHeartbeat,
//                                currentJob
//    ct:node:name:{name}   STRING -> id     (idempotent re-register by name)
//    ct:node:ids           SET of all node ids
//    ct:online:{id}        STRING "1" + TTL (refreshed by register/heartbeat)
//
//  Jobs stay in memory (ephemeral); the registry is the only persisted state.
// ============================================================

const ONLINE_TTL_SECS: u64 = 20;
const RK_IDS: &str = "ct:node:ids";

fn rk_node(id: &str) -> String {
    format!("ct:node:{}", id)
}
fn rk_online(id: &str) -> String {
    format!("ct:online:{}", id)
}
fn rk_name(name: &str) -> String {
    format!("ct:node:name:{}", name)
}

type RConn = redis::aio::MultiplexedConnection;

type NodeHash = HashMap<String, String>;

fn hash_get<'a>(h: &'a NodeHash, k: &str) -> Option<&'a str> {
    h.get(k).map(|s| s.as_str())
}

fn parse_node(id: &str, h: &NodeHash, online: bool) -> Option<Node> {
    let name = hash_get(h, "name")?.to_string();
    let mut accels: Vec<Accel> = serde_json::from_str(hash_get(h, "accels").unwrap_or("[]")).unwrap_or_default();
    let diag: Vec<String> = serde_json::from_str(hash_get(h, "diag").unwrap_or("[]")).unwrap_or_default();
    let hw_encoders: Vec<String> = serde_json::from_str(hash_get(h, "hwEncoders").unwrap_or("[]")).unwrap_or_default();
    let haccels: Vec<String> = serde_json::from_str(hash_get(h, "haccels").unwrap_or("[]")).unwrap_or_default();
    let enabled_backends: Option<Vec<String>> = hash_get(h, "enabledBackends")
        .map(|s| serde_json::from_str(s).unwrap_or_default());
    let first_seen = hash_get(h, "firstSeen").and_then(|s| s.parse::<i64>().ok()).unwrap_or_else(now_ms);
    let last_heartbeat = hash_get(h, "lastHeartbeat").and_then(|s| s.parse::<i64>().ok()).unwrap_or_else(now_ms);
    let cur = hash_get(h, "currentJob").unwrap_or("");
    let display_name = hash_get(h, "displayName").map(|s| s.to_string()).filter(|s| !s.is_empty());
    let allow_software = hash_get(h, "allowSoftware").map(|s| s == "true").unwrap_or(true);
    let max_jobs = hash_get(h, "maxJobs").and_then(|s| s.parse::<u32>().ok()).unwrap_or(1).clamp(1, 16);
    let health_workers = hash_get(h, "healthWorkers").and_then(|s| s.parse::<u32>().ok()).unwrap_or(0).clamp(0, 16);
    let mounts: Vec<String> = serde_json::from_str(hash_get(h, "mounts").unwrap_or("[]")).unwrap_or_default();
    let stat_u64 = |k: &str| -> Option<u64> { hash_get(h, k).and_then(|s| s.parse::<u64>().ok()) };
    let stat_f64 = |k: &str| -> Option<f64> { hash_get(h, k).and_then(|s| s.parse::<f64>().ok()) };
    accels.sort_by(|a, b| a.backend.cmp(&b.backend));
    Some(Node {
        id: id.to_string(),
        name,
        display_name,
        ffmpeg_version: hash_get(h, "ffmpegVersion").unwrap_or("").to_string(),
        hw_encoders,
        haccels,
        accels,
        diag,
        enabled_backends,
        allow_software,
        max_jobs,
        health_workers,
        mounts,
        status: if online { "online".into() } else { "offline".into() },
        last_heartbeat,
        first_seen,
        current_job: if cur.is_empty() { None } else { Some(cur.to_string()) },
        cpu_pct: stat_f64("cpuPct"),
        ram_used_mb: stat_u64("ramUsedMb"),
        ram_total_mb: stat_u64("ramTotalMb"),
        gpu_temp: stat_u64("gpuTemp"),
        gpu_util: stat_u64("gpuUtil"),
    })
}

async fn hgetall_node(c: RConn, id: &str) -> Option<Node> {
    let mut c = c;
    let h: NodeHash = redis::cmd("HGETALL")
        .arg(rk_node(id))
        .query_async(&mut c)
        .await
        .ok()?;
    let ttl: i64 = redis::cmd("TTL")
        .arg(rk_online(id))
        .query_async(&mut c)
        .await
        .ok()
        .flatten()
        .unwrap_or(-2);
    parse_node(id, &h, ttl > 0)
}

/// Register (or re-register) a node by name. A node that registered under the
/// same name before keeps its id across restarts — that is what lets queued
/// jobs survive a server restart instead of becoming orphans.
async fn reg_node(
    c: RConn,
    name: &str,
    ffmpeg_version: &str,
    haccels: &[String],
    hw_encoders: &[String],
    accels: &[Accel],
    diag: &[String],
    mounts: &[String],
    health_workers: Option<u32>,
) -> Result<Node, String> {
    let mut c = c;
    let now = now_ms();
    let existing: Option<String> = redis::cmd("GET")
        .arg(rk_name(name))
        .query_async(&mut c)
        .await
        .ok()
        .flatten();
    let (id, is_new) = match existing {
        Some(i) if !i.is_empty() => (i, false),
        _ => (uuid::Uuid::new_v4().to_string(), true),
    };
    let first_seen = if is_new {
        now
    } else {
        hgetall_node(c.clone(), &id).await.map(|n| n.first_seen).unwrap_or(now)
    };
    let mut pipe = redis::pipe();
    pipe.atomic();
    if is_new {
        pipe.cmd("SET").arg(rk_name(name)).arg(&id);
        pipe.cmd("SADD").arg(RK_IDS).arg(&id);
    }
    pipe.cmd("HSET")
        .arg(rk_node(&id))
        .arg("name").arg(name)
        .arg("ffmpegVersion").arg(ffmpeg_version)
        .arg("haccels").arg(serde_json::to_string(haccels).unwrap_or_else(|_| "[]".into()))
        .arg("hwEncoders").arg(serde_json::to_string(hw_encoders).unwrap_or_else(|_| "[]".into()))
        .arg("accels").arg(serde_json::to_string(accels).unwrap_or_else(|_| "[]".into()))
        .arg("diag").arg(serde_json::to_string(diag).unwrap_or_else(|_| "[]".into()))
        .arg("mounts").arg(serde_json::to_string(mounts).unwrap_or_else(|_| "[]".into()))
        .arg("firstSeen").arg(first_seen)
        .arg("lastHeartbeat").arg(now);
    // Health worker budget: seeded from the node's CT_HEALTH_WORKERS when
    // the registry has no value yet (new node, or a node restarted with a
    // new env before the UI field existed). Once set (UI or seed), the
    // stored value wins — re-registration must never clobber user settings.
    let hw_existing: Option<String> = redis::cmd("HGET")
        .arg(rk_node(&id))
        .arg("healthWorkers")
        .query_async(&mut c)
        .await
        .ok()
        .flatten();
    if hw_existing.as_deref().map(str::is_empty).unwrap_or(true) {
        let hw: u32 = health_workers.unwrap_or(0).clamp(0, 16);
        pipe.cmd("HSET").arg(rk_node(&id)).arg("healthWorkers").arg(hw);
    }
    // Registration = (re)start: whatever job the old process "had" is gone.
    pipe.cmd("HSET").arg(rk_node(&id)).arg("currentJob").arg("");
    pipe.cmd("SETEX").arg(rk_online(&id)).arg(ONLINE_TTL_SECS).arg("1");
    // A Redis blip must NOT panic the handler (a panic here would also risk
    // poisoning the shared store mutex that a dozen handlers hold): the node
    // re-registers on its next heartbeat, so just report 502 upstream.
    let r: Result<(), redis::RedisError> = pipe.query_async(&mut c).await;
    if let Err(e) = r {
        return Err(format!("redis register failed: {e}"));
    }
    Ok(hgetall_node(c.clone(), &id).await.unwrap_or(Node {
        id,
        name: name.to_string(),
        display_name: None,
        ffmpeg_version: ffmpeg_version.to_string(),
        hw_encoders: hw_encoders.to_vec(),
        haccels: haccels.to_vec(),
        accels: accels.to_vec(),
        diag: diag.to_vec(),
        enabled_backends: None,
        allow_software: true,
        max_jobs: 1,
        health_workers: 0,
        mounts: mounts.to_vec(),
        status: "online".into(),
        last_heartbeat: now,
        first_seen,
        current_job: None,
        cpu_pct: None,
        ram_used_mb: None,
        ram_total_mb: None,
        gpu_temp: None,
        gpu_util: None,
    }))
}

/// Heartbeat: refresh liveness + last_heartbeat + optional live stats
/// (CPU/RAM/GPU sampled by the node). None if the node is unknown.
#[derive(serde::Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct HeartbeatStats {
    pub cpu_pct: Option<f64>,
    pub ram_used_mb: Option<u64>,
    pub ram_total_mb: Option<u64>,
    pub gpu_temp: Option<u64>,
    pub gpu_util: Option<u64>,
}

async fn beat_node(c: RConn, id: &str, stats: &HeartbeatStats) -> Option<Node> {
    let mut pipe = redis::pipe();
    pipe.cmd("HSET").arg(rk_node(id)).arg("lastHeartbeat").arg(now_ms());
    // Stats: report when present, clear when the node stopped reporting
    // (older node binary) so the dashboard doesn't show stale numbers.
    pipe.cmd("HSET")
        .arg(rk_node(id))
        .arg("cpuPct")
        .arg(stats.cpu_pct.map(|x| format!("{x:.1}")).unwrap_or_default());
    pipe.cmd("HSET")
        .arg(rk_node(id))
        .arg("ramUsedMb")
        .arg(stats.ram_used_mb.map(|x| x.to_string()).unwrap_or_default());
    pipe.cmd("HSET")
        .arg(rk_node(id))
        .arg("ramTotalMb")
        .arg(stats.ram_total_mb.map(|x| x.to_string()).unwrap_or_default());
    pipe.cmd("HSET")
        .arg(rk_node(id))
        .arg("gpuTemp")
        .arg(stats.gpu_temp.map(|x| x.to_string()).unwrap_or_default());
    pipe.cmd("HSET")
        .arg(rk_node(id))
        .arg("gpuUtil")
        .arg(stats.gpu_util.map(|x| x.to_string()).unwrap_or_default());
    pipe.cmd("SETEX").arg(rk_online(id)).arg(ONLINE_TTL_SECS).arg("1");
    let mut c = c;
    let _: () = pipe.query_async(&mut c).await.ok()?;
    hgetall_node(c.clone(), id).await
}

async fn set_current_job(c: RConn, id: &str, job: Option<&str>) {
    let v = job.unwrap_or("");
    let mut c = c;
    let _ = redis::cmd("HSET")
        .arg(rk_node(id))
        .arg("currentJob")
        .arg(v)
        .query_async::<i32>(&mut c)
        .await;
}

/// jobId -> {node_id, lib_path} claim mapping. In-memory jobs are VOLATILE
/// (a server restart wipes them) but a node can keep encoding for minutes
/// after one — with this mapping the finished artifact can still be routed
/// next to its source instead of orphaning in outputs/.
async fn set_job_mapping(c: RConn, job_id: &str, lib_path: Option<&str>, node_id: &str) {
    let key = format!("ct:job:{job_id}");
    let mut c = c;
    let mut cmd = redis::cmd("HSET");
    cmd.arg(key.clone());
    cmd.arg("node_id");
    cmd.arg(node_id);
    if let Some(lp) = lib_path.filter(|l| !l.is_empty()) {
        cmd.arg("lib_path");
        cmd.arg(lp);
    }
    let _ = cmd.query_async::<i32>(&mut c).await;
    let _ = redis::cmd("EXPIRE")
        .arg(key)
        .arg(86_400)
        .query_async::<i32>(&mut c)
        .await;
}

async fn get_job_mapping(c: RConn, job_id: &str) -> Option<Vec<(String, String)>> {
    let mut c = c;
    let v: Vec<redis::Value> = redis::cmd("HGETALL")
        .arg(format!("ct:job:{job_id}"))
        .query_async(&mut c)
        .await
        .ok()?;
    if v.is_empty() {
        return None;
    }
    let val_to_s = |v: &redis::Value| match v {
        redis::Value::BulkString(b) => String::from_utf8_lossy(b).to_string(),
        redis::Value::Int(n) => n.to_string(),
        other => format!("{other:?}"),
    };
    let mut out = Vec::new();
    let mut i = 0;
    while i + 1 < v.len() {
        out.push((val_to_s(&v[i]), val_to_s(&v[i + 1])));
        i += 2;
    }
    Some(out)
}

/// All nodes, filtered. status: "online" (default) | "offline" | "all";
/// backend: only nodes exposing that HW acceleration (nvenc/qsv/…);
/// family: only nodes with an HW encoder for that codec family.
async fn list_nodes_redis(c: RConn, status: &str, backend: Option<&str>, family: Option<&str>) -> Vec<Node> {
    // ONE round-trip for all node state (was: SMEMBERS + HGETALL+TTL per
    // node, serialized — 3 nodes = 7 RTT, and this runs on every 2s UI poll
    // and every dispatch).
    let mut c = c;
    let ids: Vec<String> = redis::cmd("SMEMBERS")
        .arg(RK_IDS)
        .query_async(&mut c)
        .await
        .unwrap_or_default();
    let mut out = Vec::new();
    if ids.is_empty() {
        return out;
    }
    let mut pipe = redis::pipe();
    for id in &ids {
        pipe.cmd("HGETALL").arg(rk_node(id));
        pipe.cmd("TTL").arg(rk_online(id));
    }
    let res: Vec<redis::Value> = match pipe.query_async(&mut c).await {
        Ok(v) => v,
        Err(e) => {
            eprintln!("[CodecTrans] list_nodes pipeline failed: {e}");
            return out;
        }
    };
    for (i, id) in ids.iter().enumerate() {
        let (Some(hv), Some(tv)) = (res.get(i * 2), res.get(i * 2 + 1)) else {
            break;
        };
        let Ok(h) = <NodeHash as redis::FromRedisValue>::from_redis_value(hv) else { continue };
        let ttl: i64 = <i64 as redis::FromRedisValue>::from_redis_value(tv).unwrap_or(-2);
        if let Some(n) = parse_node(id, &h, ttl > 0) {
            let on = n.status == "online";
            match status {
                "online" if !on => continue,
                "offline" if on => continue,
                _ => {}
            }
            if let Some(b) = backend {
                if !n.accels.iter().any(|a| a.backend == b) {
                    continue;
                }
            }
            if let Some(f) = family {
                if !n.hw_encoders.iter().any(|h| codec_family(h) == f) {
                    continue;
                }
            }
            out.push(n);
        }
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

/// Auto-pick a node: prefer an online node with an HW encoder for the
/// requested codec family, else any online node.
/// Pick a node index from the online list: a node with FREE capacity (its
/// overall active jobs < its maxJobs) that has an HW encoder for the family
/// (respecting the per-node worker-resource selection) is preferred; else
/// any free node.
fn pick_node_idx(online: &[Node], counts: &std::collections::HashMap<String, u32>, family: &str) -> Option<usize> {
    let load = |n: &Node| counts.get(&n.id).copied().unwrap_or(0);
    // 1) free node with a hardware encoder of the family,
    // 2) any free node (software fallback),
    // 3) ALL BUSY — still queue on the least-loaded capable node. The node
    //    enforces its own max_jobs (claim_for_node only hands a job out when
    //    the node asks), so queued work just waits its turn. Without this,
    //    large scans leave thousands of entries stuck "pending" until the
    //    next scan happens to run with free capacity.
    online
        .iter()
        .position(|n| load(n) < n.max_jobs && usable_hw_encoders(n).iter().any(|h| codec_family(h) == family))
        .or_else(|| online.iter().position(|n| load(n) < n.max_jobs))
        .or_else(|| {
            online
                .iter()
                .enumerate()
                .filter(|(_, n)| usable_hw_encoders(n).iter().any(|h| codec_family(h) == family))
                .min_by_key(|(_, n)| load(n))
                .map(|(i, _)| i)
        })
        .or_else(|| online.iter().enumerate().min_by_key(|(_, n)| load(n)).map(|(i, _)| i))
}

/// Forced codec (forceCodec=true): pick a node that actually has this exact
/// encoder within its enabled backends (e.g. forced hevc_vaapi must not go to
/// a node with VA-API disabled or without it).
fn pick_node_encoder_idx(online: &[Node], counts: &std::collections::HashMap<String, u32>, encoder: &str) -> Option<usize> {
    let free = |n: &Node| counts.get(&n.id).copied().unwrap_or(0) < n.max_jobs;
    for (i, n) in online.iter().enumerate() {
        if free(n) && usable_hw_encoders(n).iter().any(|h| h == encoder) {
            return Some(i);
        }
    }
    online.iter().position(|n| free(n))
}

// ============================================================
//  ffmpeg helpers
// ============================================================

/// ffprobe with a hard timeout — a stalled NFS handle or a corrupt file must
/// never wedge the scan pipeline (the collector awaits every probe task while
/// holding SCAN_LOCK; one stuck probe would freeze ALL scanning until restart,
/// exactly the decode_window_ok failure mode that already has a timeout).
async fn ffprobe_out(args: &[&str], path: &str) -> Option<String> {
    // Explicit spawn + wait + kill-on-timeout. The old `timeout(60s,
    // cmd.output())` DROPPED the future on expiry, orphaning the ffprobe
    // child: it kept reading the (stalling) NAS file with the pipe ends
    // dead, and the drop also meant the output was never collected. A
    // wedged probe could then sit on the scan's 3-permit semaphore
    // forever (2026-10-26 stall: 790 probe tasks parked, 0 child procs).
    let mut child = match tokio::process::Command::new("ffprobe")
        .args(args)
        .arg(path)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
    {
        Ok(c) => c,
        Err(e) => {
            eprintln!("[CodecTrans] ffprobe failed {path}: {e}");
            return None;
        }
    };
    match tokio::time::timeout(std::time::Duration::from_secs(60), child.wait()).await {
        Ok(Ok(_)) => {
            // wait finished — drain the remaining buffered output.
            match child.wait_with_output().await {
                Ok(o) => Some(String::from_utf8_lossy(&o.stdout).into_owned()),
                Err(e) => {
                    eprintln!("[CodecTrans] ffprobe drain failed {path}: {e}");
                    None
                }
            }
        }
        Ok(Err(e)) => {
            eprintln!("[CodecTrans] ffprobe failed {path}: {e}");
            None
        }
        Err(_) => {
            // KILL + reap so the child (and its stalled NAS read) is
            // actually gone before the next probe starts.
            let _ = child.kill().await;
            let _ = child.wait().await;
            eprintln!("[CodecTrans] ffprobe TIMEOUT(60s) {path} — killed, treated as unreadable");
            None
        }
    }
}

/// Duration of a media file in seconds (ffprobe), or 0.0 on failure.
async fn probe_duration(path: &str) -> f64 {
    let Some(s) = ffprobe_out(
        &["-v", "error", "-show_entries", "format=duration", "-of", "default=nw=1:nk=1"],
        path,
    )
    .await
    else {
        return 0.0
    };
    s.trim().parse::<f64>().unwrap_or(0.0)
}

/// ffprobe a file -> (video_codec, audio_codec, duration_seconds).
async fn probe_media(path: &str) -> (Option<String>, Option<String>, f64) {
    let Some(out) = ffprobe_out(
        &[
            "-v", "error",
            "-show_entries", "stream=codec_type,codec_name",
            "-show_entries", "format=duration",
            "-of", "json",
        ],
        path,
    )
    .await
    else {
        return (None, None, 0.0)
    };
    let Ok(v) = serde_json::from_str::<Value>(&out) else { return (None, None, 0.0) };
    let mut vc: Option<String> = None;
    let mut ac: Option<String> = None;
    if let Some(streams) = v.get("streams").and_then(|s| s.as_array()) {
        for st in streams {
            let ct = st.get("codec_type").and_then(|x| x.as_str()).unwrap_or("");
            let cn = st.get("codec_name").and_then(|x| x.as_str()).map(|s| s.to_string());
            match ct {
                "video" if vc.is_none() => vc = cn,
                "audio" if ac.is_none() => ac = cn,
                _ => {}
            }
        }
    }
    let dur = v
        .get("format")
        .and_then(|f| f.get("duration"))
        .and_then(|d| d.as_str())
        .and_then(|s| s.parse::<f64>().ok())
        .unwrap_or(0.0);
    (vc, ac, dur)
}

/// Full media analysis (ffprobe): what the user asked for in the UI —
/// bitrate, codecs, resolution, fps, duration, audio layout.
#[derive(Clone, Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct MediaInfo {
    pub duration: Option<f64>,         // seconds
    pub size: Option<u64>,             // bytes
    pub container: Option<String>,     // mp4, mov, avi, ...
    pub bit_rate: Option<u64>,         // overall, bits/s
    pub video_codec: Option<String>,   // h264, hevc, av1, ...
    pub video_profile: Option<String>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub pix_fmt: Option<String>,       // yuv420p, p010le, ...
    pub fps: Option<f64>,
    pub video_bit_rate: Option<u64>,   // bits/s
    pub audio_codec: Option<String>,
    pub audio_sample_rate: Option<u32>,
    pub audio_channels: Option<u32>,
    pub audio_bit_rate: Option<u64>,
}

/// ffprobe a file into full MediaInfo (best-effort: fields are None on failure).
async fn probe_full(path: &str) -> MediaInfo {
    let mut info = MediaInfo::default();
    let Some(out) = ffprobe_out(
        &[
            "-v", "error",
            "-show_entries",
            "stream=codec_type,codec_name,profile,width,height,pix_fmt,avg_frame_rate,sample_rate,channels,bit_rate,duration",
            "-show_entries", "format=duration,size,bit_rate,format_name",
            "-of", "json",
        ],
        path,
    )
    .await
    else {
        return info
    };
    let Ok(v) = serde_json::from_str::<Value>(&out) else { return info };

    let u32f = |st: &Value, k: &str| st.get(k).and_then(|x| x.as_u64()).map(|n| n as u32);
    let f64f = |st: &Value, k: &str| st.get(k).and_then(|x| x.as_f64());
    let mut video_stream_dur: Option<f64> = None;
    if let Some(streams) = v.get("streams").and_then(|s| s.as_array()) {
        for st in streams {
            let ct = st.get("codec_type").and_then(|x| x.as_str()).unwrap_or("");
            let cn = st.get("codec_name").and_then(|x| x.as_str()).map(|s| s.to_string());
            let br = st.get("bit_rate").and_then(|x| x.as_str()).and_then(|s| s.parse::<u64>().ok());
            match ct {
                "video" if info.video_codec.is_none() => {
                    info.video_codec = cn;
                    if video_stream_dur.is_none() {
                        video_stream_dur = f64f(st, "duration");
                    }
                    info.video_profile = st.get("profile").and_then(|x| x.as_str()).map(|s| s.to_string());
                    info.width = u32f(st, "width");
                    info.height = u32f(st, "height");
                    info.pix_fmt = st.get("pix_fmt").and_then(|x| x.as_str()).map(|s| s.to_string());
                    info.video_bit_rate = br;
                    // avg_frame_rate is "num/den"
                    if let Some(rate) = st.get("avg_frame_rate").and_then(|x| x.as_str()) {
                        if let Some((n, d)) = rate.split_once('/') {
                            if let (Ok(n), Ok(d)) = (n.parse::<f64>(), d.parse::<f64>()) {
                                if d != 0.0 {
                                    info.fps = Some(n / d);
                                }
                            }
                        }
                    }
                }
                "audio" if info.audio_codec.is_none() => {
                    info.audio_codec = cn;
                    info.audio_sample_rate = u32f(st, "sample_rate");
                    info.audio_channels = u32f(st, "channels");
                    info.audio_bit_rate = br;
                }
                _ => {}
            }
            let _ = f64f; // (kept for future numeric stream fields)
        }
    }
    if let Some(f) = v.get("format") {
        info.duration = f.get("duration").and_then(|x| x.as_str()).and_then(|s| s.parse::<f64>().ok());
        info.size = f.get("size").and_then(|x| x.as_str()).and_then(|s| s.parse::<u64>().ok());
        info.bit_rate = f.get("bit_rate").and_then(|x| x.as_str()).and_then(|s| s.parse::<u64>().ok());
        info.container = f.get("format_name").and_then(|x| x.as_str()).map(|s| s.to_string());
    }
    // Format-level duration is often missing/zero for MPEG-PS (.mpg/.mpeg
    // VCD-style) and raw elementary streams — fall back to the video
    // stream's own duration so real videos aren't mis-gated as non-video.
    if info.duration.map_or(true, |d| d < 1.0) {
        if let Some(sd) = video_stream_dur {
            if sd >= 1.0 {
                info.duration = Some(sd);
            }
        }
    }
    info
}

/// ffprobe the first video stream's pix_fmt (None on failure / no video).
async fn probe_video_pix_fmt(path: &str) -> Option<String> {
    let out = ffprobe_out(
        &[
            "-v", "error",
            "-select_streams", "v:0",
            "-show_entries", "stream=pix_fmt",
            "-of", "default=nw=1:nk=1",
        ],
        path,
    )
    .await?;
    out.trim().lines().next().filter(|s| !s.is_empty() && *s != "N/A").map(|s| s.to_string())
}

/// First /dev/dri/renderD* node, lowest number first (VA-API device pinning).
fn first_render_node() -> Option<String> {
    let dir = std::fs::read_dir("/dev/dri").ok()?;
    let mut nums: Vec<(u32, String)> = Vec::new();
    for e in dir.flatten() {
        let n = e.file_name().to_string_lossy().to_string();
        if let Some(s) = n.strip_prefix("renderD") {
            if let Ok(i) = s.parse::<u32>() {
                nums.push((i, format!("/dev/dri/{}", n)));
            }
        }
    }
    nums.sort_by_key(|(i, _)| *i);
    nums.into_iter().next().map(|(_, p)| p)
}

/// av1_nvenc on Blackwell (driver 595.x) only accepts 4:2:0 input: the driver
/// reports NV_ENC_CAPS_SUPPORT_YUV444_ENCODE=0 for AV1. If the source is
/// 4:4:4/4:2:2/RGB, ffmpeg negotiates YUV444P and the encoder is rejected with
/// "YUV444P not supported" -> "No capable devices found". Return a format
/// filter that forces NV12 when needed (empty for normal 4:2:0 sources).
async fn nvenc_av1_fmt_guard(encoder: &str, path: &str) -> Vec<String> {
    if encoder != "av1_nvenc" {
        return Vec::new();
    }
    let pf = probe_video_pix_fmt(path).await.unwrap_or_default();
    let ok_420 = matches!(pf.as_str(), "yuv420p" | "nv12" | "p010le" | "yuv420p10le" | "");
    if ok_420 {
        Vec::new()
    } else {
        vec!["-vf".into(), "format=nv12".into()]
    }
}

/// Is this file extension a video container we should scan?
fn is_video_ext(ext: Option<&str>) -> bool {
    match ext {
        Some(e) => [
            "mp4", "mkv", "avi", "mov", "ts", "webm", "m4v", "mpg", "mpeg", "wmv", "flv",
            "3gp", "mts", "m2ts", "ogv", "divx", "m2v", "psv", "evo", "vob",
        ]
        .contains(&e.to_ascii_lowercase().as_str()),
        None => false,
    }
}

/// Recursively collect video files under `cur` (relative to `root`), up to `limit`.
fn walk_videos(
    cur: &std::path::Path,
    root: &std::path::Path,
    out: &mut Vec<PathBuf>,
    failed: &mut bool,
    limit: usize,
) {
    if out.len() >= limit {
        return;
    }
    let Ok(rd) = std::fs::read_dir(cur) else {
        // A directory that cannot be listed loses its ENTIRE subtree from
        // the plan — mark the walk incomplete so the scan's final catalog
        // write can preserve the existing entries for files we could not
        // see instead of erasing their records (a blind replacement
        // silently drops every entry under a momentarily unreadable dir).
        *failed = true;
        eprintln!("[walk] read_dir failed — subtree skipped: {}", cur.display());
        return;
    };
    for e in rd.flatten() {
        if out.len() >= limit {
            break;
        }
        let p = e.path();
        // Prefer d_type from the dirent itself — is_dir()/is_file() would
        // stat every single entry, doubling a full-library walk's NAS I/O
        // (2026-10-27: repeated full rescans were the wedge trigger).
        // ZFS provides d_type, so regular files/dirs cost nothing; only
        // symlinks (rare here) fall back to a follow-stat.
        let Ok(ft) = e.file_type() else {
            *failed = true;
            continue;
        };
        if ft.is_dir() {
            // Skip hidden dirs and NAS metadata/thumbnail caches (QNAP
            // .@__thumb is full of mjpeg "thumbnails" that would flood the
            // library as non-video garbage; @eaDir is QNAP metadata).
            let name = e.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') || name == "@eaDir" || name == "@Recycle" || name.starts_with('!') {
                continue;
            }
            walk_videos(&p, root, out, failed, limit);
        } else if is_video_ext(p.extension().and_then(|x| x.to_str()))
            && (ft.is_file() || (ft.is_symlink() && p.is_file()))
        {
            if let Ok(rel) = p.strip_prefix(root) {
                out.push(rel.to_path_buf());
            }
        }
    }
}

/// Parse "time=HH:MM:SS.xx" from an ffmpeg stderr line -> seconds.
fn parse_time(s: &str) -> Option<f64> {
    let key = "time=";
    let idx = s.find(key)? + key.len();
    let rest = &s[idx..];
    let rest = rest.split_whitespace().next()?;
    let parts: Vec<&str> = rest.split(':').collect();
    if parts.len() != 3 {
        return None;
    }
    let h: f64 = parts[0].parse().ok()?;
    let m: f64 = parts[1].parse().ok()?;
    let sec: f64 = parts[2].parse().ok()?;
    Some(h * 3600.0 + m * 60.0 + sec)
}

/// Validate a requested video encoder exists in this ffmpeg build.
fn encoder_exists(name: &str) -> bool {
    ffmpeg_encoders().contains(name)
}

// ============================================================
//  Static codec / container catalog
// ============================================================

fn codec_catalog() -> Value {
    json!({
        "videoCodecs": [
            {"id": "libx264",     "label": "H.264 (AVC)",     "note": "best compatibility"},
            {"id": "libx265",     "label": "H.265 (HEVC)",    "note": "smaller files, slower"},
            {"id": "libvpx-vp9",  "label": "VP9",             "note": "web-friendly"},
            {"id": "libvpx",      "label": "VP8",             "note": "webm legacy"},
            {"id": "libsvtav1",   "label": "AV1 (SVT)",       "note": "next-gen, fast"},
            {"id": "libaom-av1",  "label": "AV1 (AOM)",       "note": "next-gen, best quality, slow"},
            {"id": "mpeg4",       "label": "MPEG-4 Part 2",   "note": "legacy"}
        ],
        "audioCodecs": [
            {"id": "aac",         "label": "AAC",             "note": "default"},
            {"id": "libmp3lame",  "label": "MP3",             "note": ""},
            {"id": "libopus",     "label": "Opus",            "note": "webm/opus"},
            {"id": "copy",        "label": "Copy (no re-encode)", "note": "stream copy"}
        ],
        "containers": [
            {"id": "mp4",  "label": "MP4"},
            {"id": "mkv",  "label": "MKV"},
            {"id": "webm", "label": "WebM"},
            {"id": "mov",  "label": "QuickTime MOV"},
            {"id": "avi",  "label": "AVI"}
        ]
    })
}

// ---- codec family + HW-acceleration helpers (for node auto-selection) ----

/// Target video bitrate (kbps) = source video bitrate x pct/100.
/// None when the source bitrate is unknown or pct is 0/absent.
/// Floored at 100 kbps so a tiny percentage can't produce an unplayable file.
fn target_kbps(src_bps: Option<u64>, pct: Option<u32>) -> Option<u32> {
    let (bps, p) = (src_bps?, pct?);
    if p == 0 {
        return None;
    }
    // bps -> kbps (the ffmpeg args are built as "{kbps}k").
    let t = bps as f64 * (p as f64) / 100.0 / 1000.0;
    Some((t as u32).max(100))
}

/// Map any encoder name to a logical codec family so HW variants can be matched
/// to the codec the user asked for (libx264 and h264_nvenc are both "h264").
fn codec_family(enc: &str) -> String {
    let e = enc.to_lowercase();
    if e.contains("h264") || e.contains("x264") || e.contains("avc") {
        "h264".into()
    } else if e.contains("hevc") || e.contains("h265") || e.contains("x265") {
        "h265".into()
    } else if e.contains("vp9") {
        "vp9".into()
    } else if e.contains("vp8") {
        "vp8".into()
    } else if e.contains("av1") {
        "av1".into()
    } else if e.contains("mpeg4") {
        "mpeg4".into()
    } else {
        "other".into()
    }
}

/// True if the encoder name is a known HW-accelerated variant.
#[allow(dead_code)]
fn is_hw_encoder(enc: &str) -> bool {
    let e = enc.to_lowercase();
    e.ends_with("_nvenc")
        || e.ends_with("_vaapi")
        || e.ends_with("_qsv")
        || e.ends_with("_amf")
        || e.ends_with("_mft")
        || e.ends_with("_vt") // videotoolbox (macOS): h264_vt, hevc_vt, mjpeg_vt
        || e.contains("videotoolbox")
}

/// Rank a HW encoder by backend preference (lower = faster on typical media):
/// nvenc > vaapi > qsv > amf > mft > videotoolbox. Suffix-based so names like
/// `hevc_vt` / `hevc_videotoolbox` map to the videotoolbox rank.
fn backend_rank(enc: &str) -> usize {
    let e = enc.to_lowercase();
    let pref = ["nvenc", "vaapi", "qsv", "amf", "mft", "vt"];
    if e.contains("videotoolbox") {
        return 5;
    }
    pref.iter()
        .position(|p| e.ends_with(&format!("_{p}")))
        .unwrap_or(99)
}

/// Pick the best accelerated encoder for a family from a node's HW encoders.
fn best_hw_encoder(hw: &[String], family: &str) -> Option<String> {
    let mut cands: Vec<&String> = hw.iter().filter(|h| codec_family(h) == family).collect();
    cands.sort_by(|a, b| {
        backend_rank(a)
            .cmp(&backend_rank(b))
            .then_with(|| a.cmp(b))
    });
    cands.first().map(|s| s.to_string())
}

/// Canonical software encoder for a logical family (used when a node has no
/// working HW encoder for that family).
fn family_default_encoder(family: &str) -> Option<&'static str> {
    match family {
        "h264" => Some("libx264"),
        "h265" => Some("libx265"),
        "vp9" => Some("libvpx-vp9"),
        "vp8" => Some("libvpx"),
        "av1" => Some("libsvtav1"),
        "mpeg4" => Some("mpeg4"),
        _ => None,
    }
}

/// True for short logical codec names that need mapping to a concrete encoder.
fn is_logical_name(enc: &str) -> bool {
    matches!(
        enc.to_lowercase().as_str(),
        "h264" | "h265" | "hevc" | "avc" | "vp8" | "vp9" | "av1" | "mpeg4" | "mpeg2" | "h263"
    )
}

/// Choose the encoder a node should run: the best working HW encoder for the
/// requested family, else the requested name, else (for logical names) the
/// family's canonical software encoder. Returns (encoder, accelerated).
fn resolve_video_codec(requested: &str, hw: &[String]) -> (String, bool) {
    let family = codec_family(requested);
    if let Some(h) = best_hw_encoder(hw, &family) {
        return (h, true);
    }
    if is_logical_name(requested) {
        if let Some(def) = family_default_encoder(&family) {
            return (def.to_string(), false);
        }
    }
    (requested.to_string(), false)
}

// ============================================================
//  Transcode worker
// ============================================================

/// Encoders in our catalog that accept `-crf`. HW NVENC encoders use
/// `-qp`/`-cq` instead — sending them `-crf` fails, so we skip it.
const CRF_ENCODERS: [&str; 6] = [
    "libx264",
    "libx265",
    "libvpx",
    "libvpx-vp9",
    "libsvtav1",
    "libaom-av1",
];

async fn run_transcode(store: Store, job: Job) {
    // mark running
    {
        let mut s = store.lock().unwrap_or_else(|p| p.into_inner());
        let _ = s.update(&job.id, |j| {
            j.status = "running".into();
            j.started_at = Some(now_ms());
        });
    }

    let input_path = uploads_dir().join(&job.input_file);
    let output_path = outputs_dir().join(&job.output_file);

    // build ffmpeg args
    let mut args: Vec<String> = vec![
        "-hide_banner".into(),
        "-nostdin".into(),
        "-i".into(),
        input_path.to_string_lossy().to_string(),
    ];
    // av1_nvenc guard: force NV12 for 4:4:4/4:2:2/RGB sources (see fn docs).
    let guard = nvenc_av1_fmt_guard(&job.video_codec, &input_path.to_string_lossy()).await;
    args.extend(guard);
    // VA-API encoders need an explicit hwupload: ffmpeg's auto_scale can't
    // convert sw frames to the VA-API hw format on this build (ENOSYS), and
    // hwupload needs a device reference, so pin -vaapi_device to the first
    // /dev/dri render node.
    if job.video_codec.ends_with("_vaapi") {
        args.push("-vf".into());
        args.push("format=nv12,hwupload".into());
        if let Some(dev) = first_render_node() {
            args.push("-vaapi_device".into());
            args.push(dev);
        }
    }
    // video codec
    args.push("-c:v".into());
    args.push(job.video_codec.clone());
    if job.video_codec != "copy" {
        if let Some(kbps) = job.video_bitrate {
            // Capped VBR ("% of source" mode): -b:v sets the target and
            // -maxrate/-bufsize hard-cap the output. That cap is what keeps a
            // misconfigured percentage from bloating the file past its target
            // (the failure mode of bare CRF on hard-to-compress content).
            args.push("-b:v".into());
            args.push(format!("{kbps}k"));
            args.push("-maxrate".into());
            args.push(format!("{}k", (kbps as u64) * 120 / 100)); // 1.2x target
            args.push("-bufsize".into());
            args.push(format!("{}k", (kbps as u64) * 2)); // 2x target
        } else if let Some(crf) = job.crf {
            if CRF_ENCODERS.contains(&job.video_codec.as_str()) {
                args.push("-crf".into());
                args.push(crf.to_string());
            }
        }
        // Per-encoder preset — each family accepts different names:
        // libsvtav1 takes ints (0..=13), NVENC takes p1..p7, the rest accept
        // "veryfast". (Passing "veryfast" to nvenc/svtav1 fails at open.)
        let preset = if job.video_codec == "libsvtav1" {
            "4"
        } else if job.video_codec.ends_with("_nvenc") {
            "p5"
        } else {
            "veryfast"
        };
        args.push("-preset".into());
        args.push(preset.into());
    }
    // audio codec — the built-in `opus` is experimental in this ffmpeg build;
    // libopus is the stable encoder.
    let acodec = if job.audio_codec == "opus" { "libopus" } else { job.audio_codec.as_str() };
    args.push("-c:a".into());
    args.push(acodec.to_string());
    if job.audio_codec == "aac" {
        args.push("-b:a".into());
        args.push("128k".into());
    }
    // container is inferred from output extension; force with -f for webm/mov
    if job.container == "webm" {
        args.push("-f".into());
        args.push("webm".into());
    }
    args.push("-y".into());
    args.push(output_path.to_string_lossy().to_string());

    // total duration for progress
    let total = probe_duration(&input_path.to_string_lossy()).await;

    let mut child = match Command::new("ffmpeg").args(&args).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::piped()).spawn() {
        Ok(c) => c,
        Err(e) => {
            let _ = store.lock().unwrap_or_else(|p| p.into_inner()).update(&job.id, |j| { j.status = "error".into(); j.error = Some(format!("spawn ffmpeg failed: {e}")); j.finished_at = Some(now_ms()); });
            return;
        }
    };

    // read stderr, update progress.
    // ffmpeg writes progress updates with '\r' (carriage return, same-line
    // overwrite), NOT '\n'. Line-based reading (BufReader::lines) lumps every
    // update into ONE line delivered only when ffmpeg finally emits '\n' at the
    // end -> progress stuck at 0 until done. Read in chunks and split on BOTH
    // '\r' and '\n' so each update is processed live.
    use tokio::io::AsyncReadExt;
    let mut stderr = match child.stderr.take() {
        Some(s) => s,
        None => {
            let _ = child.wait().await;
            return;
        }
    };
    let mut buf = [0u8; 8192];
    let mut pending = String::new();
    let mut last_err_line: Option<String> = None;
    // Watchdog: kill ffmpeg when it goes silent — a stalled NFS read or a
    // wedged muxer must not occupy a worker slot forever. stderr is ffmpeg's
    // only live signal here, so budget = max(10min, 8x source duration).
    let silent_budget =
        std::time::Duration::from_secs((total.max(60.0) * 8.0) as u64).max(std::time::Duration::from_secs(600));
    let mut last_activity = tokio::time::Instant::now();
    loop {
        let n = tokio::select! {
            r = stderr.read(&mut buf) => match r {
                Ok(0) => break,
                Ok(n) => n,
                Err(_) => break,
            },
            _ = tokio::time::sleep_until(last_activity + silent_budget) => {
                eprintln!("[CodecTrans] ffmpeg SILENT {} on {} — killing (stalled input or muxer)", silent_budget.as_secs(), input_path.display());
                let _ = child.kill().await;
                let _ = child.wait().await;
                let _ = store
                    .lock().unwrap_or_else(|p| p.into_inner())
                    .update(&job.id, |j| {
                        j.status = "error".into();
                        j.error = Some("ffmpeg went silent (stalled input?) — killed by watchdog".into());
                        j.finished_at = Some(now_ms());
                    });
                return;
            }
        };
        last_activity = tokio::time::Instant::now();
        pending.push_str(&String::from_utf8_lossy(&buf[..n]));
        while let Some(pos) = pending.find(|c| c == '\r' || c == '\n') {
            let seg = pending[..pos].to_string();
            pending = pending[pos + 1..].to_string();
            if seg.is_empty() {
                continue;
            }
            if let Some(t) = parse_time(&seg) {
                let prog = if total > 0.0 {
                    (t / total).clamp(0.0, 0.999)
                } else {
                    0.0
                };
                let _ = store
                    .lock().unwrap_or_else(|p| p.into_inner())
                    .update(&job.id, |j| {
                        j.progress = prog;
                    });
            }
            if seg.contains("Error")
                || seg.contains("Invalid")
                || seg.contains("does not contain any stream")
            {
                last_err_line = Some(seg.trim().to_string());
            }
        }
    }
    // flush any trailing segment without a terminator
    if !pending.is_empty() {
        if let Some(t) = parse_time(&pending) {
            let prog = if total > 0.0 {
                (t / total).clamp(0.0, 0.999)
            } else {
                0.0
            };
            let _ = store
                .lock().unwrap_or_else(|p| p.into_inner())
                .update(&job.id, |j| {
                    j.progress = prog;
                });
        }
        if pending.contains("Error")
            || pending.contains("Invalid")
            || pending.contains("does not contain any stream")
        {
            last_err_line = Some(pending.trim().to_string());
        }
    }

    let status = child.wait().await.map(|s| s.success()).unwrap_or(false);

    // finalise
    let out_size = std::fs::metadata(&output_path).map(|m| m.len()).ok();
    let in_size = std::fs::metadata(&input_path).map(|m| m.len()).ok();
    {
        let mut s = store.lock().unwrap_or_else(|p| p.into_inner());
        let _ = s.update(&job.id, |j| {
            j.finished_at = Some(now_ms());
            j.input_size = in_size;
            j.output_size = out_size;
            if status {
                j.status = "done".into();
                j.progress = 1.0;
            } else {
                j.status = "error".into();
                j.error = last_err_line.or_else(|| Some("ffmpeg exited with non-zero status".into()));
            }
        });
    }
}

// ============================================================
//  Dashboard server stats (CPU/RAM of the server host)
// ============================================================

fn read_cpu_times() -> Option<(u64, u64)> {
    // (idle, total) jiffies from /proc/stat's aggregate "cpu" line
    let s = std::fs::read_to_string("/proc/stat").ok()?;
    let line = s.lines().find(|l| l.starts_with("cpu "))?;
    let f: Vec<u64> = line.split_whitespace().skip(1).filter_map(|x| x.parse().ok()).collect();
    let total = f.iter().sum::<u64>();
    let idle = f.get(3).copied().unwrap_or(0) + f.get(4).copied().unwrap_or(0); // idle + iowait
    Some((idle, total))
}

fn read_mem() -> Option<(u64, u64)> {
    // (total_bytes, available_bytes) from /proc/meminfo
    let s = std::fs::read_to_string("/proc/meminfo").ok()?;
    let get = |k: &str| -> Option<u64> {
        s.lines().find_map(|l| {
            let (a, b) = l.split_once(':')?;
            (a.trim() == k)
                .then(|| b.trim().trim_end_matches(" kB").parse::<u64>().ok())
                .flatten()
        })
        .map(|kb| kb * 1024)
    };
    Some((get("MemTotal")?, get("MemAvailable").unwrap_or(0)))
}

/// GET /api/server-stats — CPU% (sampled over ~250 ms) + RAM totals for the
/// dashboard. Non-Linux hosts report nulls rather than failing.
async fn server_stats() -> impl IntoResponse {
    let (cpu_pct, cores) = {
        let cores = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1);
        let a = read_cpu_times();
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        let b = read_cpu_times();
        let pct = match (a, b) {
            (Some((ia, ta)), Some((ib, tb))) if tb > ta => {
                (100.0 * (tb - ta - ib.saturating_sub(ia)) as f64 / (tb - ta) as f64).min(100.0)
            }
            _ => 0.0,
        };
        (pct, cores)
    };
    let (ram_total, ram_used, ram_pct) = match read_mem() {
        Some((t, a)) => {
            let u = t.saturating_sub(a);
            (
                Some(t),
                Some(u),
                Some(if t > 0 { 100.0 * u as f64 / t as f64 } else { 0.0 }),
            )
        }
        None => (None, None, None),
    };
    Json(json!({
        "cpuPct": cpu_pct,
        "cores": cores,
        "ramTotal": ram_total,
        "ramUsed": ram_used,
        "ramPct": ram_pct,
    }))
}

// ============================================================
//  Library automation — saved settings + auto-queue on scan
// ============================================================

#[derive(Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct AutoConfig {
    #[serde(default)]
    pub enabled: bool,
    /// Logical video codec (h264/h265/av1/...); rewritten per-node by the
    /// usual HW-encoder resolution.
    #[serde(default)]
    pub video_codec: Option<String>,
    #[serde(default)]
    pub audio_codec: Option<String>,
    #[serde(default)]
    pub container: Option<String>,
    /// "crf" | "pct" (percent of source bitrate).
    #[serde(default)]
    pub mode: Option<String>,
    #[serde(default)]
    pub crf: Option<u32>,
    #[serde(default)]
    pub bitrate_pct: Option<u32>,
}

fn auto_cfg_path() -> PathBuf {
    base_dir().join("auto.json")
}

fn load_auto() -> AutoConfig {
    std::fs::read_to_string(auto_cfg_path())
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn save_auto(c: &AutoConfig) -> std::io::Result<()> {
    std::fs::write(auto_cfg_path(), serde_json::to_string_pretty(c)?)
}

// ── folders + logic blocks (persisted in library.json) ──────────

/// One entry of an ordered encoder-preference list (`TargetCfg.choices`).
/// The server walks the list in order and uses the FIRST choice the selected
/// node can actually run (HW), so a folder can say "av1 on the GPU, else
/// hevc" or "hevc on the nvenc box, h264 on the Mac" without per-node graphs.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct TargetChoice {
    /// Logical video codec (h264/h265/av1/...).
    #[serde(default)]
    pub video_codec: Option<String>,
    /// Accelerator constraint for this choice:
    ///  - a specific backend: "nvenc" | "vaapi" | "qsv" | "amf" | "mft" |
    ///    "videotoolbox" (alias "vt")
    ///  - a device class: "gpu" | "cpu"
    ///  - None = any HW accelerator that can do the codec.
    #[serde(default)]
    pub accel: Option<String>,
    #[serde(default)]
    pub audio_codec: Option<String>,
    #[serde(default)]
    pub container: Option<String>,
    /// "crf" | "pct" (percent of source bitrate).
    #[serde(default)]
    pub mode: Option<String>,
    #[serde(default)]
    pub crf: Option<u32>,
    #[serde(default)]
    pub bitrate_pct: Option<u32>,
}

/// Encoding target for a folder or a logic block.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct TargetCfg {
    /// Logical video codec (h264/h265/av1/...); rewritten per-node to the
    /// actual HW encoder at dispatch time. Ignored when `choices` is set.
    #[serde(default)]
    pub video_codec: Option<String>,
    #[serde(default)]
    pub audio_codec: Option<String>,
    #[serde(default)]
    pub container: Option<String>,
    /// "crf" | "pct" (percent of source bitrate).
    #[serde(default)]
    pub mode: Option<String>,
    #[serde(default)]
    pub crf: Option<u32>,
    #[serde(default)]
    pub bitrate_pct: Option<u32>,
    /// Ordered encoder preferences. When non-empty this takes precedence over
    /// the single `video_codec`: the server picks a node that can run at least
    /// one choice, then resolves the first choice that node can run.
    #[serde(default)]
    pub choices: Vec<TargetChoice>,
    /// Post-encode health check: ffprobe the finished file (video stream
    /// present, duration within 50% of the source). On failure the output is
    /// deleted and the entry marked error (requeue retries it).
    #[serde(default)]
    pub verify_output: bool,
    /// Replace the original: the finished file takes the source's path and
    /// the original is DELETED — full replace, no backup, so the disk space
    /// actually shrinks. Library jobs only.
    #[serde(default)]
    pub replace_original: bool,
}

impl From<AutoConfig> for TargetCfg {
    fn from(a: AutoConfig) -> Self {
        TargetCfg {
            video_codec: a.video_codec,
            audio_codec: a.audio_codec,
            container: a.container,
            mode: a.mode,
            crf: a.crf,
            bitrate_pct: a.bitrate_pct,
            choices: Vec::new(),
            verify_output: false,
            replace_original: false,
        }
    }
}

/// A watched library folder + its default encoding target.
#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FolderRule {
    pub id: String,
    pub path: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub target: TargetCfg,
    /// Named-logic reference (dashboard "로직" selector): when set, this
    /// folder's new files are processed by that saved logic graph. None =
    /// bulk-apply the folder's default target below.
    #[serde(default)]
    pub logic_id: Option<String>,
    /// Per-folder node graph — takes precedence over the global library
    /// graph when it has condition/action nodes (empty = inherit global).
    /// Legacy: superseded by `logic_id` + the named-logic store.
    #[serde(default)]
    pub graph: WorkflowGraph,
}

fn default_true() -> bool {
    true
}
fn default_one() -> u32 {
    1
}

/// Block condition — which newly found files the block applies to.
#[derive(Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct Condition {
    /// "always" | "srcCodec" | "sizeGt" | "sizeLt" | "heightGte" |
    /// "bitrateGt" | "bitrateLt" | "nodeHasHw" | "nameContains"
    #[serde(default)]
    pub kind: String,
    /// srcCodec (legacy): single source codec name to match (h264, hevc,
    /// av1, ...). Kept for saved-logic compat — merged with `codecs`.
    #[serde(default)]
    pub codec: Option<String>,
    /// srcCodec (multi-select): the source codec FAMILIES to match —
    /// h264, hevc (h265), av1, vp9, mpeg4. Matches when the entry's
    /// probed codec normalizes (codec_family) to ANY selected one.
    /// Empty/absent = any codec.
    #[serde(default)]
    pub codecs: Vec<String>,
    /// sizeGt/sizeLt: threshold in MB; bitrateGt/bitrateLt: Mbps
    #[serde(default)]
    pub value: Option<f64>,
    /// nameContains: substring the file name must contain (case-insensitive)
    #[serde(default)]
    pub pattern: Option<String>,
    /// nodeHasHw: codec family that must have an HW encoder on some online
    /// node (h264, h265, av1, vp9)
    #[serde(default)]
    pub hw_family: Option<String>,
    /// nodeHasHw: device class filter — "gpu" | "cpu" (None = either),
    /// e.g. "av1 must be HW-encoded on a GPU (nvenc/videotoolbox), not
    /// on an iGPU path (qsv/vaapi)".
    #[serde(default)]
    pub accel_class: Option<String>,
    /// "srcHealth": check depth — "front" (default: decode the first
    /// `health_value`% of the duration) | "random" (front window PLUS one
    /// random-position window, each `health_value`% of the duration) |
    /// "all" (decode the entire file). Every file is checked; the mode
    /// controls how deep into each file.
    #[serde(default)]
    pub health_mode: Option<String>,
    /// "srcHealth": window size, % of duration, for "front"/"random"
    /// (default 10, clamped 1..=100).
    #[serde(default)]
    pub health_value: Option<u32>,
    // ── plugin (extensible) conditions ─────────────────────────────
    /// "field": which probed attribute to compare — "duration" (s) |
    /// "size" (MB) | "bitrate" (Mbps) | "height" (px) | "width" (px) |
    /// "fps" (numeric) or "name" | "codec" (family) | "container" |
    /// "pixFmt" (text).
    #[serde(default)]
    pub field: Option<String>,
    /// "field": operator — "gt" | "gte" | "lt" | "lte" (numeric fields,
    /// threshold in `value`) or "eq" | "neq" | "contains" |
    /// "startsWith" | "endsWith" (text fields, pattern in `pattern`,
    /// case-insensitive).
    #[serde(default)]
    pub op: Option<String>,
    /// "cmd" condition / "postCmd" action: a shell command (user
    /// extension hook). Available env vars: CT_FILE (absolute source
    /// path), CT_NAME, CT_DIR, CT_SIZE_MB, CT_DURATION_S, CT_CODEC,
    /// CT_WIDTH, CT_HEIGHT, CT_FPS, CT_BITRATE_MBPS, CT_CONTAINER,
    /// CT_PIXFMT — plus for postCmd: CT_OUTPUT, CT_OUTPUT_NAME,
    /// CT_OUTPUT_SIZE_MB, CT_INPUT, CT_INPUT_NAME, CT_STATUS.
    /// "cmd" condition: exit code 0 = ✓ (true), anything else = ✗.
    #[serde(default)]
    pub cmd: Option<String>,
    /// "cmd" / "postCmd": timeout in seconds (default 30, clamped 1..=300).
    /// On timeout the condition fails (✗) / the post command is abandoned.
    #[serde(default)]
    pub cmd_timeout: Option<u32>,
}

/// Block action — what to do with matching files.
#[derive(Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct Action {
    /// "encode" | "skip" | "healthcheck"
    /// post-encode (chain on the encode output port):
    /// "verify" | "replace" | "saveHere" | "requeue"
    #[serde(default)]
    pub kind: String,
    /// "encode": the target to use (None = folder default)
    #[serde(default)]
    pub target: Option<TargetCfg>,
    /// "encode": never send to a node without a working HW encoder for
    /// this target's codec family — no software fallback, no other-node
    /// fallback. When nothing online can do it, the entry errors out
    /// (a later rescan retries it).
    #[serde(default)]
    pub hw_only: bool,
    /// "verify": which subset to health-check — "all" (default) | "pct"
    /// (random `verify_value`%) | "every" (every `verify_value`th file).
    #[serde(default)]
    pub verify_mode: Option<String>,
    /// "verify": the number for pct/every.
    #[serde(default)]
    pub verify_value: Option<u32>,
    /// "verify": what a failed check does — "error" (default) |
    /// "requeue" (entry goes back to the queue for another attempt).
    #[serde(default)]
    pub verify_on_failure: Option<String>,
    // ── plugin (extensible) action: "postCmd" ───────────────────
    /// "postCmd": shell command run after the encode (in chain order).
    /// Env vars: CT_OUTPUT, CT_OUTPUT_NAME, CT_OUTPUT_SIZE_MB, CT_INPUT,
    /// CT_INPUT_NAME, CT_STATUS plus the source metadata vars (CT_NAME,
    /// CT_SIZE_MB, CT_CODEC, CT_HEIGHT, … — see Condition.cmd docs).
    /// Non-fatal: a failing command logs a warning, the chain continues.
    #[serde(default)]
    pub cmd: Option<String>,
    /// "postCmd": timeout in seconds (default 30, clamped 1..=300).
    #[serde(default)]
    pub cmd_timeout: Option<u32>,
}

/// One automation block: condition → action. Blocks are evaluated in order,
/// top to bottom; the first match wins.
#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LogicBlock {
    pub id: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub condition: Condition,
    #[serde(default)]
    pub action: Action,
    #[serde(default)]
    pub label: Option<String>,
}

/// One saved (named) logic graph, picked from the library tab per folder.
#[derive(Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct NamedLogic {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub graph: WorkflowGraph,
}

#[derive(Clone, Serialize, Deserialize, Default)]
pub struct LibraryConfig {
    #[serde(default)]
    pub folders: Vec<FolderRule>,
    #[serde(default)]
    pub blocks: Vec<LogicBlock>,
    /// ComfyUI-style node graph (nodes + directed edges). When it has
    /// nodes, evaluation uses the graph; the legacy `blocks` list is a
    /// linear-chain fallback (auto-migrated for display).
    #[serde(default)]
    pub graph: WorkflowGraph,
    /// Saved named logics — the library tab assigns one (or none) per folder.
    #[serde(default)]
    pub logics: Vec<NamedLogic>,
    /// Basenames of re-encoded outputs ever produced (tombstone). Skipped by
    /// rescans so a folder removed+re-added (or a server restart) never
    /// picks up our own outputs and re-encodes them.
    #[serde(default)]
    pub tombstone: Vec<String>,
    /// Failure-quarantine folder (settings tab). Files that fail a source
    /// health check or a post-encode verify (on_failure = "failFolder") are
    /// MOVED here as `<failDir>/<library folder name>/<original relative
    /// path>`, with a `<name>.ctfail.json` sidecar (original path + reason)
    /// so the dashboard's 보관함 tab can list/restore/delete them.
    #[serde(default)]
    pub fail_dir: Option<String>,
    /// Auto-rescan every N minutes to pick up NEW files dropped into the
    /// registered folders (0 = off). Skipped while a scan or a library job
    /// is in flight.
    #[serde(default)]
    pub auto_scan_minutes: u32,
    /// UI language: "ko" (default) | "en". Client-rendered, so it lives
    /// here (server-level) and is picked up by GET /api/settings.
    #[serde(default)]
    pub language: Option<String>,
    /// Post-encode requeue cap (settings tab): max CONSECUTIVE re-queues per
    /// entry before it is parked as "error" for review. A deterministic
    /// post-encode failure (e.g. the srcHealth gate on a corrupted source)
    /// would otherwise re-encode the same file forever. None = default
    /// DEFAULT_REQUEUE_LIMIT.
    #[serde(default)]
    pub requeue_limit: Option<u32>,
    /// Pre-encode source health check (settings tab, scan phase 2): decode
    /// the srcHealth spot windows BEFORE the encode is queued, on a node
    /// that shares the file's filesystem when one is online, else on the
    /// server. Default on; off = the srcHealth gate evaluates as healthy
    /// (corrupt sources are no longer quarantined pre-encode).
    #[serde(default = "default_true")]
    pub pre_health_check: bool,
    /// How much of each source the pre-encode check decodes (settings
    /// tab): percent 1..=100, overriding every srcHealth gate's own
    /// value. None = use the value each logic's srcHealth gate defines.
    #[serde(default)]
    pub pre_health_depth: Option<u8>,
    /// Bumped on EVERY settings save (logic / graph / folders / …). Saved
    /// encode decisions carry the version they were made with; a scan
    /// re-evaluates any decision whose version is older than this, so an
    /// edited filter re-decides already-pending files instead of
    /// re-dispatching stale decisions forever.
    #[serde(default = "default_logic_version")]
    pub logic_version: u64,
}

fn default_logic_version() -> u64 {
    1
}

/// One quarantined file under `fail_dir` (dashboard 보관함 tab).
#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FailItem {
    /// Relative to fail_dir: "<library>/<rel>" — the API call payload.
    pub path: String,
    /// First path segment — the library (registered folder) name.
    pub library: String,
    /// File name without the sidecar.
    pub name: String,
    pub size: u64,
    /// File mtime (ms).
    pub mtime: i64,
    /// Sidecar: where the file came from (absolute).
    pub original_path: Option<String>,
    /// Sidecar: why it was quarantined.
    pub reason: Option<String>,
    /// Sidecar: moved timestamp (ms).
    pub moved_at: Option<i64>,
}

// ── node-graph workflow (ComfyUI style) ─────────────────────────
/// One node on the automation canvas.
#[derive(Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct GraphNode {
    pub id: String,
    /// "start" | "condition" | "action"
    #[serde(default)]
    pub kind: String,
    /// condition nodes: which files pass
    #[serde(default)]
    pub condition: Condition,
    /// action nodes: what to do (encode/skip/healthcheck)
    #[serde(default)]
    pub action: Action,
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Optional user-set header title (falls back to an auto-generated
    /// description of the condition/action).
    #[serde(default)]
    pub label: Option<String>,
    #[serde(default)]
    pub x: f64,
    #[serde(default)]
    pub y: f64,
}

/// A directed edge. `from_port` is "true"/"false" on condition nodes
/// (which branch the file takes); absent for the single start output.
#[derive(Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct GraphEdge {
    pub from: String,
    #[serde(default)]
    pub from_port: Option<String>,
    pub to: String,
}

#[derive(Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct WorkflowGraph {
    #[serde(default)]
    pub nodes: Vec<GraphNode>,
    #[serde(default)]
    pub edges: Vec<GraphEdge>,
}

/// A post-encode operation — chained on the encode action's OUTPUT port.
/// The server executes the whole plan (in chain order) when the finished
/// file arrives in `node_result`. The node never sees it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", tag = "op")]
pub enum PostOp {
    /// ffprobe the output: video stream present, positive duration, at
    /// least half the source's length. `mode`: "all" (default) | "pct"
    /// (random `value`%) | "every" (every Nth file by key hash — cheap
    /// sampling so a big folder isn't probed file by file).
    /// `on_failure`: "error" (default) | "requeue" (back to the queue).
    Verify {
        #[serde(default)]
        mode: Option<String>,
        #[serde(default)]
        value: Option<u32>,
        #[serde(default)]
        on_failure: Option<String>,
    },
    /// The finished file takes the SOURCE path; the original is deleted
    /// (full replace, no backup — the space savings are real).
    Replace,
    /// Explicit "keep the output next to the source" step (already true
    /// for library jobs — makes it a visible node on the graph).
    SaveHere,
    /// Put the entry back in the queue (status pending) after the rest of
    /// the plan ran. A rescan re-dispatches it — combine with a different
    /// folder logic to reprocess, or expect a re-encode loop if the same
    /// logic applies.
    Requeue,
    /// User extension hook: run a shell command after the encode (in chain
    /// order, with CT_OUTPUT / CT_INPUT / CT_STATUS env vars). Non-fatal —
    /// a failing or timed-out command logs a warning and the chain
    /// continues (it must never hold the file hostage).
    Cmd {
        #[serde(default)]
        cmd: String,
        #[serde(default)]
        timeout: u32,
    },
}

/// FNV-1a — stable across restarts (unlike a counter) so "every Nth"
/// sampling picks the SAME files on every scan.
fn fnv1a(s: &str) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in s.bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

/// Does this entry get a health check, given the sampling mode?
fn verify_selected(key: &str, mode: Option<&str>, value: Option<u32>) -> bool {
    let h = fnv1a(key);
    match mode {
        Some("pct") => {
            let p = value.unwrap_or(100).clamp(1, 100);
            h % 100u64 < p as u64
        }
        Some("every") => {
            let n = value.unwrap_or(1).max(1);
            h % (n as u64) == 0
        }
        _ => true, // "all" / unset
    }
}

/// Every enabled `srcHealth` condition's (mode, pct) across the given
/// graphs. Mode defaults to "front", pct to 10 (clamped 1..=100). An empty
/// result means no graph health-checks sources.
fn src_health_depths(graphs: &[&WorkflowGraph]) -> Vec<(String, u32)> {
    let mut out = Vec::new();
    for g in graphs {
        for n in g.nodes.iter().filter(|n| n.kind == "condition" && n.enabled) {
            if n.condition.kind == "srcHealth" {
                let m = n
                    .condition
                    .health_mode
                    .clone()
                    .unwrap_or_else(|| "front".into());
                out.push((m, n.condition.health_value.unwrap_or(10).clamp(1, 100)));
            }
        }
    }
    out
}

// ============================================================
//  CUDA — server-side GPU decode for the scan's health check
// ============================================================

/// Bundled NVIDIA userland libdir matching the host driver (set at
/// startup). When set, the scan's health decodes run on the GPU
/// (-hwaccel cuda) — the 4K source decode hits the NVDEC engine instead
/// of burning CPU cores, so the scan can run 4 health decodes in
/// parallel at ~0 CPU cost.
static CUDA_LIBDIR: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

fn cuda_libdir() -> Option<String> {
    CUDA_LIBDIR.lock().unwrap_or_else(|p| p.into_inner()).clone()
}

/// Read the host NVIDIA kernel driver version. /sys/module/nvidia/version
/// is just the version string; /proc/driver/nvidia/version is the NVRM
/// banner. Neither is namespaced — both report the HOST from a container.
fn host_nvidia_driver_version() -> Option<String> {
    for p in ["/sys/module/nvidia/version", "/proc/driver/nvidia/version"] {
        if let Ok(s) = std::fs::read_to_string(p) {
            if let Some(line) = s.lines().next() {
                let t = line.trim().to_string();
                if !t.is_empty() {
                    return Some(t);
                }
            }
        }
    }
    None
}

/// Major series number (e.g. 575) out of a version string like "575.64.03"
/// or an NVRM banner line.
fn nv_major(line: &str) -> Option<u32> {
    for t in line.split_whitespace() {
        if let Some(m) = t.split('.').next() {
            if let Ok(n) = m.parse::<u32>() {
                if n >= 300 && n <= 999 {
                    return Some(n);
                }
            }
        }
    }
    None
}

/// Probe + select the bundled NVIDIA userland series that matches the host
/// kernel driver (same pattern as the node image: a NAS passes /dev/nvidia*
/// but does NOT inject the host driver userland into containers, and a
/// version-skewed userland fails cuInit with SYSTEM_DRIVER_MISMATCH).
/// Best effort — any failure leaves the health check as a CPU decode.
fn init_cuda() {
    let root = std::path::PathBuf::from("/opt/nvidia-userland");
    if !root.exists() {
        return; // no bundled series (bare host / non-NVIDIA box)
    }
    let host = host_nvidia_driver_version();
    let host_major = host.as_deref().and_then(nv_major);
    if let Some(h) = &host {
        eprintln!("[CodecTrans] host NVIDIA kernel driver: {h}");
    }
    let mut series: Vec<u32> = host_major.into_iter().collect();
    let mut others: Vec<u32> = Vec::new();
    if let Ok(rd) = std::fs::read_dir(&root) {
        for e in rd.filter_map(|e| e.ok()) {
            if let Some(v) = e.file_name().to_str().and_then(|s| s.parse::<u32>().ok()) {
                if !series.contains(&v) {
                    others.push(v);
                }
            }
        }
    }
    others.sort_by(|a, b| b.cmp(a));
    series.append(&mut others);
    for v in series {
        let lib = root.join(v.to_string()).join("lib");
        if !lib.is_dir() {
            continue;
        }
        // A 2-frame NVENC one-shot exercises the whole cuda userland
        // (cuInit against the host kernel driver) — if it encodes, the
        // cuvid decode path works with the same series.
        let probe = std::path::PathBuf::from("/tmp/ct_cuda_probe.mp4");
        let _ = std::fs::remove_file(&probe);
        let out = std::process::Command::new("ffmpeg")
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "testsrc=duration=0.1:size=320x240:rate=10",
                "-vf",
                "format=nv12",
                "-frames:v",
                "2",
                "-c:v",
                "h264_nvenc",
            ])
            .arg(probe.to_string_lossy().to_string())
            .env("LD_LIBRARY_PATH", lib.to_string_lossy().to_string())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .output();
        let ok = out
            .as_ref()
            .map(|o| o.status.success())
            .unwrap_or(false)
            && std::fs::metadata(&probe).map(|m| m.len() > 0).unwrap_or(false);
        let _ = std::fs::remove_file(&probe);
        if ok {
            eprintln!(
                "[CodecTrans] CUDA userland series {v} OK — scan health decode runs on the GPU ({})",
                lib.display()
            );
            *CUDA_LIBDIR.lock().unwrap_or_else(|p| p.into_inner()) = Some(lib.to_string_lossy().to_string());
            return;
        }
        eprintln!("[CodecTrans] CUDA userland series {v}: probe failed (driver mismatch?)");
    }
    eprintln!("[CodecTrans] no bundled NVIDIA userland matched the host driver — scan health decode stays on CPU.");
}

/// Decode-based source integrity check for ONE file (per-file, every file
/// is checked — `depths` only controls how deep). Builds the decode
/// windows: "all" short-circuits to a full-file decode (it subsumes any
/// window), "front" decodes the first pct%, "random" decodes the front
/// pct% PLUS one random-position pct% window (the front is always part of
/// the random check). Healthy = every window decodes without ffmpeg errors.
///
/// Compute the decode windows for a srcHealth check from the file's graph
/// depths — SHARED by the server-side check and the node health jobs (the
/// node stays dumb: it just runs each window with -ss/-t -f null).
/// `duration` may be UNKNOWN (None) — webm/matroska captures frequently
/// carry no duration metadata. An unknown duration is NOT corruption: fall
/// back to a fixed 3s front window (enough to exercise the decode
/// pipeline) instead of auto-failing the file. `path` seeds the "random"
/// window's re-seed (different spots get spot-checked over time).
fn health_windows_for(duration: Option<f64>, depths: &[(String, u32)], path: &str) -> Vec<HealthWindow> {
    const UNKNOWN_WINDOW_S: f64 = 3.0;
    let known = duration.map_or(false, |d| d > 0.0);
    let d = duration.unwrap_or(0.0);
    // Absolute cap for spot-check windows: the point is to exercise the
    // decode pipeline, not to watch the movie. Without it a 10% window on
    // a 3-hour file means 18 minutes of CPU decoding per file and the scan
    // crawls. "all" mode (explicit full-file verification) stays uncapped.
    const MAX_WINDOW_S: f64 = 15.0;
    let mut windows: Vec<(f64, f64)> = Vec::new(); // (seek, len)
    for (m, pct) in depths {
        let pct_win = if known {
            d * ((*pct as f64) / 100.0)
        } else {
            UNKNOWN_WINDOW_S
        };
        match m.as_str() {
            "all" => {
                if known {
                    windows = vec![(0.0, d)];
                } else {
                    // Unknown length: can't decode "all" — best effort is
                    // the front window.
                    windows.push((0.0, UNKNOWN_WINDOW_S));
                }
                break;
            }
            "random" => {
                let win = pct_win.min(MAX_WINDOW_S);
                windows.push((0.0, win));
                if known && d > 2.0 * win {
                    // Random window inside the remainder — re-seeded per
                    // scan, so different spots get spot-checked over time.
                    let span = (d - 2.0 * win) as u64;
                    if span > 0 {
                        let now = std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .map(|d| d.as_nanos() as u64)
                            .unwrap_or(0);
                        let start = (fnv1a(path) ^ now) % span;
                        windows.push((start as f64 + win, win));
                    } else {
                        // Remainder under 1s truncates span to 0, so a random
                        // spot would be a % 0 panic. Cover the tail instead.
                        windows.push((d - win, win));
                    }
                } else if known && d > win {
                    // Too short for front + separate window — one tail
                    // window covers the rest of the file.
                    windows.push((d - win, win));
                }
            }
            _ => windows.push((0.0, pct_win.min(MAX_WINDOW_S))), // "front"
        }
    }
    if windows.is_empty() {
        return Vec::new();
    }
    // Merge overlapping windows (several nodes may request the same span).
    windows.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
    let mut merged: Vec<(f64, f64)> = Vec::new();
    for (s, l) in windows {
        if let Some(last) = merged.last_mut() {
            if s <= last.0 + last.1 {
                last.1 = (last.0 + last.1).max(s + l) - last.0;
                continue;
            }
        }
        merged.push((s, l));
    }
    // Timeouts scale with the decode length: ~8x realtime (slow-CPU
    // software decode), clamped. Window decodes max out at 15 min; a
    // full-file "all" decode at 1 hour.
    merged
        .iter()
        .map(|&(seek, len)| {
            let scaled = (len * 8.0) as u64;
            let full_check = known && len >= d - 0.5;
            let timeout_s = if full_check {
                scaled.clamp(30, 3600)
            } else {
                scaled.clamp(30, 900)
            };
            HealthWindow {
                seek,
                len,
                timeout_s,
                full_check,
            }
        })
        .collect()
}

/// Server-side source health check: run every window on this host (GPU
/// decode when the container carries a bundled NVIDIA userland).
async fn decode_health_check(path: &str, duration: Option<f64>, depths: &[(String, u32)]) -> bool {
    let windows = health_windows_for(duration, depths, path);
    if windows.is_empty() {
        return true;
    }
    for w in &windows {
        if !decode_window_ok(path, w.seek, w.len, w.timeout_s, w.full_check).await {
            return false;
        }
    }
    true
}

/// Decode the [seek, seek+len] window to null. Healthy = clean exit AND no
/// error output — `-v error` makes ffmpeg print only real errors. A
/// TIMEOUT is not proof of corruption: under CPU load (parallel health
/// checks, 4K/10-bit material) the realtime budget blows — retry once at
/// 3x before declaring the source broken. `full_check` = explicit
/// "all"-mode full-file verification (kept uncapped in frames).
async fn decode_window_ok(path: &str, seek: f64, len: f64, timeout_s: u64, full_check: bool) -> bool {
    // GPU decode when the container carries a bundled NVIDIA userland that
    // matches the host driver (set by init_cuda at startup): the 4K source
    // decode then hits the NVDEC engine instead of the CPU — that is what
    // lets the scan run several health decodes in parallel for ~0 CPU cost.
    let cuda = cuda_libdir();
    let build = || {
        let mut c = tokio::process::Command::new("ffmpeg");
        c.arg("-v").arg("error").arg("-nostdin");
        if let Some(lib) = &cuda {
            c.arg("-hwaccel").arg("cuda");
            c.env("LD_LIBRARY_PATH", lib.clone());
        } else {
            // -threads 2 (not 4): the scan runs up to 4 health decodes in
            // parallel — 4 x 2 threads fills an 8-core box exactly instead of
            // 4 x 4 oversubscribing it into thrash.
            c.arg("-threads").arg("2");
        }
        if seek > 0.0 {
            c.arg("-ss").arg(format!("{seek:.3}"));
        }
        c.arg("-i").arg(path);
        c.arg("-t").arg(format!("{len:.3}"));
        // Memory guard (QNAP wedge 2026-10-26): on a memory-starved host the
        // hwaccel frame pool can accumulate hundreds of decoded 4K frames
        // while the consumer stalls — one 15s window ballooned to 4.2GB on
        // a 32GB box and helped trigger a ZFS ARC reclaim storm that froze
        // all host I/O (server + sshd wedged for minutes). Cap how many
        // frames a spot-check window may decode; explicit "all" (full-file)
        // verification stays uncapped.
        if !full_check {
            c.args(["-frames:v", "120"]);
        }
        c.args(["-f", "null", "-"]);
        c.stdout(std::process::Stdio::piped());
        c.stderr(std::process::Stdio::piped());
        c
    };
    // One attempt: spawn, wait with the timeout — and, crucially, KILL the
    // child when it expires. A bare `timeout(f, cmd.output())` drops the
    // future and ORPHANS the ffmpeg process: it keeps decoding for minutes
    // (a stalled consumer under host memory pressure), pinning GBs of
    // frame memory on an already starved box — the 2026-10-26 QNAP wedge
    // ran two such orphaned 4GB decodes alongside the live one.
    async fn run_once(
        build: &impl Fn() -> tokio::process::Command,
        timeout_s: u64,
    ) -> Result<std::process::Output, ()> {
        let mut child = match build().spawn() {
            Ok(c) => c,
            Err(e) => {
                eprintln!("[CodecTrans] health decode spawn error: {e}");
                return Err(());
            }
        };
        // wait() borrows (&mut self) — the timeout can drop the future and
        // we still own the child to KILL it. (wait_with_output takes self
        // BY VALUE: on timeout the future is dropped and the ffmpeg process
        // is orphaned — the exact wedge seen on the QNAP.)
        let stderr = child.stderr.take();
        match tokio::time::timeout(
            std::time::Duration::from_secs(timeout_s),
            child.wait(),
        )
        .await
        {
            Ok(status) => {
                let status = match status {
                    Ok(s) => s,
                    Err(_) => return Err(()),
                };
                // Drain the (small, `-v error`) stderr after exit.
                let mut errbuf = String::new();
                if let Some(mut se) = stderr {
                    use tokio::io::AsyncReadExt;
                    let _ = se.read_to_string(&mut errbuf).await;
                }
                Ok(std::process::Output {
                    status,
                    stdout: Vec::new(),
                    stderr: errbuf.into_bytes(),
                })
            }
            Err(_) => {
                let _ = child.kill().await;
                let _ = child.wait().await; // reap the killed child
                Err(())
            }
        }
    }
    let r = run_once(&build, timeout_s).await;
    if let Ok(o) = r {
        let err = String::from_utf8_lossy(&o.stderr);
        let (ok, real_err) = decode_stderr_real(&err, o.status.success());
        if !ok {
            eprintln!(
                "[CodecTrans] health decode FAILED window({seek:.3}+{len:.3}) of {path}: exit={:?} stderr={}",
                o.status.code(),
                real_err.lines().take(3).collect::<Vec<_>>().join(" | ")
            );
        }
        return ok;
    }
    eprintln!(
        "[CodecTrans] health decode TIMEOUT({timeout_s}s) window({seek:.3}+{len:.3}) of {path} — retrying at {}s",
        timeout_s.saturating_mul(3).max(60)
    );
    // Timeout (or a transient spawn hiccup) — retry once, 3x the budget.
    let retry_s = timeout_s.saturating_mul(3).max(60);
    match run_once(&build, retry_s).await {
        Ok(o) => {
            let err = String::from_utf8_lossy(&o.stderr);
            let (ok, real_err) = decode_stderr_real(&err, o.status.success());
            if !ok {
                eprintln!(
                    "[CodecTrans] health decode RETRY FAILED window({seek:.3}+{len:.3}) of {path}: exit={:?} stderr={}",
                    o.status.code(),
                    real_err.lines().take(3).collect::<Vec<_>>().join(" | ")
                );
            }
            ok
        }
        _ => {
            // Double-timeout is NOT corruption — the decode was starved (node
            // or server under load, slow NFS source), not failed. Returning
            // false here false-quarantined healthy heavy sources: e.g.
            // video_2023-06-06_20-01-33.mp4, a 15s h264 window that burned
            // 120s+360s under scan load, then "source marked broken". The graph
            // treats an unverifiable verdict as healthy anyway, and a genuinely
            // corrupt file fails fast with exit != 0 (the Ok arms above), so
            // treat a double-timeout as healthy and let the file queue/encode.
            eprintln!(
                "[CodecTrans] health decode RETRY TIMEOUT({retry_s}s) window({seek:.3}+{len:.3}) of {path} — unverifiable (double-timeout), treating as healthy",
            );
            true
        }
    }
}

/// Filter ffmpeg decode stderr down to REAL errors. Mid-file input seeks
/// (`-ss` before `-i`) make the (even null) muxer complain about
/// "non monotonically increasing dts" — pure seek artifact, the decode
/// itself is fine. Treating that as corruption false-quarantined healthy
/// 4K/10-bit HEVC sources.
fn decode_stderr_real(err: &str, exit_ok: bool) -> (bool, String) {
    // Benign h264 decoder messages that do NOT indicate real corruption.
    // They appear on valid captures/streaming files around random-access
    // points, edits and stream discontinuities — ffmpeg still exits 0 and
    // the content plays fine. Treating them as failures quarantined good
    // files (observed: whole "정태현 덤벼" set, exit=0).
    let is_benign = |l: &str| {
        l.contains("non monotonically increasing dts")
            || l.contains("monotonically increasing dts")
            || l.contains("Application provided invalid")
            || l.contains("co located POCs unavailable")
            || l.contains("mmco: unref short failure")
            || l.contains("mmco: unref long failure")
            || l.contains("estimating timebase from")
            || l.contains("dts is unset in packet")
            // AAC audio-decoder quirks in chat-app captures (LINE / kakaotalk /
            // mobizen): the decode exits 0 and the video stream is fine, but the
            // audio stream trips these. Without whitelisting them the health
            // check quarantined 101 healthy files on 2026-12-16.
            || l.contains("Input buffer exhausted before END element")
            || l.contains("Error submitting packet to decoder")
            // ffmpeg rate-limit counter after a repeated line; the real message is always emitted on its own line, so filtering this never masks a genuine error
            || l.contains("Last message repeated")
            // 2026-12-17 canary re-quarantine triage: h264 reference-frame
            // warnings emitted after a mid-GOP input seek (random health
            // windows start mid-GOP); same seek-artifact family as the
            // "co located POCs unavailable" line above. rc=0 proves the
            // decode completed, so on an exit-0 file these are noise.
            || l.contains("reference picture missing")
            || l.contains("Missing reference picture")
            // AAC channel-config quirks (same chat-capture family as above):
            // unallocated channel elements, reserved ms_present, oversized
            // scalefactor groups. decode exits 0 and the audio is usable.
            || l.contains("channel element")
            || l.contains("ms_present")
            || l.contains("scalefactor bands")
            // mp3 frame-header gaps at seek points (exit-0): decodable.
            || l.contains("Header missing")
            // AAC band-type quirk in captured streams (exit-0): decodable.
            || l.contains("invalid band type")
            // h264 slice-header error after a mid-file random-access seek
            // (health windows seek mid-GOP; the decoder resyncs on the next
            // keyframe). exit=0 proves the decode completed — same seek-artifact
            // family as "reference picture missing" above. Observed 2026-12-17:
            // server ffmpeg 6.1.1 emitted this x3 (exit=0) on a file that
            // ffmpeg 9.0.2 on the node decodes cleanly -> version-dependent
            // false quarantine (the "deong" music-video canary).
            || l.contains("decode_slice_header error")
    };
    let filtered: String = err
        .lines()
        .filter(|l| !is_benign(l))
        .collect::<Vec<_>>()
        .join("\n");
    // exit-code-based verdict (2026-12-17): exit 0 = healthy, exit != 0 = corrupt.
    // Non-benign stderr on an exit-0 file is a version-dependent decoder warning
    // (server ffmpeg 6.1.1 emits "TNS filter order"/"decode_slice_header" where the
    // nodes' ffmpeg 9.0.2 stays silent) — not corruption. `filtered` stays for logging.
    (exit_ok, filtered)
}

/// Legacy `blocks` → linear graph: start → c1 →a1; c1(false) → c2 →a2; …
/// so an old block list and its migrated graph mean exactly the same thing.
fn migrate_blocks_to_graph(blocks: &[LogicBlock]) -> WorkflowGraph {
    let live: Vec<&LogicBlock> = blocks.iter().filter(|b| b.enabled).collect();
    let mut nodes = vec![GraphNode {
        id: "start".into(),
        kind: "start".into(),
        enabled: true,
        x: 40.0,
        y: 160.0,
        ..Default::default()
    }];
    let mut edges = Vec::new();
    let mut prev_false: Option<String> = None;
    for (i, b) in live.iter().enumerate() {
        let cid = format!("c{}", i + 1);
        let aid = format!("a{}", i + 1);
        nodes.push(GraphNode {
            id: cid.clone(),
            kind: "condition".into(),
            condition: b.condition.clone(),
            enabled: true,
            x: 340.0,
            y: 30.0 + (i as f64) * 200.0,
            ..Default::default()
        });
        nodes.push(GraphNode {
            id: aid.clone(),
            kind: "action".into(),
            action: b.action.clone(),
            enabled: true,
            x: 660.0,
            y: 30.0 + (i as f64) * 200.0,
            ..Default::default()
        });
        let from = prev_false.clone().unwrap_or_else(|| "start".into());
        // start→c1 is portless; cN(false)→cN+1 rides the ✗ branch
        let port = if prev_false.is_some() { Some("false".into()) } else { None };
        edges.push(GraphEdge { from, from_port: port, to: cid.clone() });
        edges.push(GraphEdge { from: cid.clone(), from_port: Some("true".into()), to: aid });
        prev_false = Some(cid);
    }
    WorkflowGraph { nodes, edges }
}

fn lib_cfg_path() -> PathBuf {
    base_dir().join("library.json")
}

/// In-memory cache of library.json — handlers (folders/logics/settings)
/// re-read the NAS file on EVERY call, and the UI polls several of them per
/// second. Writers go through save_lib_cfg (in-process only), which drops
/// the cache, so readers never see stale data.
static LIB_CFG_CACHE: std::sync::Mutex<Option<LibraryConfig>> = std::sync::Mutex::new(None);

fn load_lib_cfg() -> LibraryConfig {
    {
        let c = LIB_CFG_CACHE.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(cfg) = c.as_ref() {
            return cfg.clone();
        }
    }
    let parsed = match std::fs::read_to_string(lib_cfg_path())
        .ok()
        .and_then(|s| serde_json::from_str::<LibraryConfig>(&s).ok())
    {
        Some(c) => c,
        None => {
            if std::fs::metadata(lib_cfg_path()).is_ok() {
                eprintln!("[CodecTrans] library.json is corrupt — falling back to library.json.bak");
            }
            std::fs::read_to_string(lib_cfg_path().with_extension("json.bak"))
                .ok()
                .and_then(|s| serde_json::from_str::<LibraryConfig>(&s).ok())
                .unwrap_or_default()
        }
    };
    *LIB_CFG_CACHE.lock().unwrap_or_else(|p| p.into_inner()) = Some(parsed.clone());
    parsed
}

/// Process-wide lock for library.json read-modify-write cycles. The file is
/// written whole (folders + logics + blocks + tombstones) by several handlers,
/// so without this a concurrent scan's `persist_catalog` can commit a stale
/// snapshot and silently delete logics/folders added in the meantime.
static LIB_CFG_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Live progress of the running (or last finished) library scan — polled by
/// the UI so a long scan shows "123/1500" instead of a silent spinner.
#[derive(Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct ScanState {
    /// A scan is running right now.
    active: bool,
    /// Current pipeline phase: "index" (walk+probe, list fills live) |
    /// "health" (pre-encode source integrity) | "logic" (evaluate+queue).
    phase: String,
    /// Files probed so far (this run).
    scanned: usize,
    /// Total files to probe (known after the directory walk).
    total: usize,
    /// Unix ms when the current/last run started.
    started_at: i64,
    /// Human scope: "all folders" | "folder: /path" | ad-hoc root.
    scope: String,
    /// Files whose logic actually needs a srcHealth decode (phase 2).
    health_total: usize,
    /// Phase-2 files checked so far (verdict stored on the entry).
    health_done: usize,
    /// Files skipped in phase 2 (no srcHealth gate, or the gate can't
    /// change the outcome for that file — decode would be pure waste).
    health_skipped: usize,
    /// Per-NODE pre-check progress for the current run: node id → [done,
    /// total] (a node that claimed N health jobs and finished M of them).
    /// Feeds the green per-worker progress bar on the dashboard. Reset per
    /// run; server-side fallback decodes are not attributed to a node.
    /// (Option because a `static` initializer can't call HashMap::new().)
    health_node: Option<std::collections::HashMap<String, [usize; 2]>>,
    /// Result of the last finished run (kept for the UI after it ends).
    finished_queued: usize,
    finished_skipped: usize,
}

static SCAN_STATE: std::sync::Mutex<ScanState> = std::sync::Mutex::new(ScanState {
    active: false,
    phase: String::new(),
    scanned: 0,
    total: 0,
    started_at: 0,
    scope: String::new(),
    health_total: 0,
    health_done: 0,
    health_skipped: 0,
    health_node: None,
    finished_queued: 0,
    finished_skipped: 0,
});

/// Paths of probes currently RUNNING (under the probe semaphore). A
/// diagnostic watchdog dumps this list while a scan is active — if the
/// list is non-empty but no ffprobe processes exist (or vice versa), the
/// probe future is wedged, which parked the 2026-10-26 scan for 40+ min.
static PROBE_INFLIGHT: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

/// How many probe tasks have REACHED their first line (polled by a
/// worker). Distinguishes "spawned but never polled" from "queued on the
/// semaphore" when the scan stalls.
static PROBE_TASKS_STARTED: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

/// Current phase of every not-yet-finished probe task, keyed by path.
/// The watchdog dumps the phase histogram: with 3 permits, tasks in
/// "work"/"probe" are the permit holders — if the ledger says 0 permits
/// free but no task shows in a holding phase, the permit is leaked.
/// (Vec, not HashMap: HashMap::new is not const-evaluable in statics.)
static TASK_PHASES: std::sync::Mutex<Vec<(String, &'static str)>> =
    std::sync::Mutex::new(Vec::new());

/// RAII: marks a path as probe-in-flight while a probe task runs (dropped
/// when the task ends — every path, including panics).
struct ProbeInflightGuard(String);
impl ProbeInflightGuard {
    fn new(p: String) -> Self {
        PROBE_INFLIGHT.lock().unwrap_or_else(|x| x.into_inner()).push(p.clone());
        ProbeInflightGuard(p)
    }
}
impl Drop for ProbeInflightGuard {
    fn drop(&mut self) {
        if let Ok(mut v) = PROBE_INFLIGHT.lock() {
            v.retain(|q| q != &self.0);
        }
        TASK_PHASES
            .lock()
            .unwrap_or_else(|x| x.into_inner())
            .retain(|(k, _)| k != &self.0);
    }
}

fn phase_set(p: &str, ph: &'static str) {
    let mut v = TASK_PHASES.lock().unwrap_or_else(|x| x.into_inner());
    v.retain(|(k, _)| k != p);
    v.push((p.to_string(), ph));
}

/// Real HTTP liveness probe (used by the wedge-watch std thread). A TCP
/// connect alone is useless — the kernel finishes the handshake on the
/// listen backlog even when the server never accepts(). We send a minimal
/// GET and require a response starting with "HTTP/1.1 200" within `to`.
fn http_probe(target: &std::net::SocketAddr, to: std::time::Duration) -> bool {
    use std::io::{Read, Write};
    let mut st = match std::net::TcpStream::connect_timeout(target, to) {
        Ok(s) => s,
        Err(_) => return false,
    };
    let _ = st.set_read_timeout(Some(to));
    let req = format!(
        "GET /api/health HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nConnection: close\r\n\r\n",
        target.port()
    );
    if st.write_all(req.as_bytes()).is_err() {
        return false;
    }
    let mut buf = [0u8; 32];
    let n = match st.read(&mut buf) {
        Ok(n) if n > 0 => n,
        _ => return false,
    };
    String::from_utf8_lossy(&buf[..n]).starts_with("HTTP/1.1 200")
}

/// Boot instant — the scan gate (see `BOOT_SCAN_GRACE_S`) compares against
/// this so a scan POSTed seconds after a container start can't race the
/// runtime's first connections (the 2026-10-27 wedge trigger pattern:
/// an mDNS-resubscribing client re-POSTs a folder scan at T0+3s and the
/// server wedges).
static BOOT_TS: std::sync::LazyLock<std::time::Instant> =
    std::sync::LazyLock::new(std::time::Instant::now);
const BOOT_SCAN_GRACE_S: u64 = 120;

/// The runtime handle, captured at startup so the wedge-watch std thread
/// can inject a task into a wedged runtime. tokio #8342: a host-side
/// freeze/thaw (a QNAP ZFS ARC stall freezes every container thread in
/// the kernel at once) can land in the multi_thread scheduler's
/// park/driver-handoff window, leaving the IO/timer driver UNOWNED —
/// every worker parked, no timers, no I/O, accept loop dead, no panic.
/// A remote wake (an external thread injecting a task and unparking a
/// worker) was observed to re-run the park protocol and re-elect a
/// driver owner, reviving the runtime without a restart. This is that
/// remote wake, on demand.
static RUNTIME_HANDLE: std::sync::LazyLock<std::sync::Mutex<Option<tokio::runtime::Handle>>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(None));

/// Inject a no-op task into the runtime (from the wedge-watch thread).
/// Returns Ok(()) when the runtime accepted the task (= at least one
/// worker will be woken and re-park, re-running the driver handoff).
fn nudge_runtime() -> Result<(), String> {
    let guard = RUNTIME_HANDLE.lock().unwrap_or_else(|x| x.into_inner());
    let h = guard
        .as_ref()
        .ok_or_else(|| "no runtime handle captured".to_string())?;
    h.spawn(async {
        // Intentionally a no-op. Its existence is the nudge.
    });
    Ok(())
}

/// Full-process state dump for the wedge forensics. Runs on a dedicated
/// std::thread (NOT the tokio runtime — a wedged runtime would never poll
/// a tokio watchdog). Called when 3 consecutive 10s listener probes fail.
/// The 2026-10-27 wedge: all tokio workers parked on futex, the accept
/// queue filling, nothing logged — this dump is what the post-mortem
/// waits for.
fn wedge_dump(port: u16) {
    eprintln!("[wedge-watch] ===== state dump (listener :{} unresponsive) =====", port);
    // 1. Every thread: state + kernel wchan.
    let mut threads = Vec::new();
    if let Ok(rd) = std::fs::read_dir("/proc/self/task") {
        for e in rd.flatten() {
            let tid = e.file_name().to_string_lossy().to_string();
            let stat = std::fs::read_to_string(format!("/proc/self/task/{tid}/stat")).ok();
            let wchan = std::fs::read_to_string(format!("/proc/self/task/{tid}/wchan")).ok();
            if let Some(s) = stat {
                // stat: pid (comm) state ppid ...  — comm may contain spaces.
                let close = s.rfind(')').unwrap_or(0);
                let state = s.get(close + 2..close + 3).unwrap_or("?");
                let name = &s[1..close];
                threads.push(format!(
                    "  tid={tid} comm={name} state={state} wchan={:?}",
                    wchan.map(|w| w.trim().to_string())
                ));
            }
        }
    }
    eprintln!("[wedge-watch] threads ({}):", threads.len());
    for t in &threads {
        eprintln!("[wedge-watch] {t}");
    }
    // 2. The listener's accept queue (Recv-Q on the LISTEN socket) + our
    //    open fd census (a vanished listener fd = a dead accept loop).
    let nfd = std::fs::read_dir("/proc/self/fd")
        .ok()
        .map(|d| d.count())
        .unwrap_or(0);
    eprintln!("[wedge-watch] open fds: {nfd}");
    if let Ok(tcp) = std::fs::read_to_string("/proc/net/tcp") {
        let hexport = format!("{:04X}", port);
        for line in tcp.lines().skip(1) {
            let f: Vec<&str> = line.split_whitespace().collect();
            if f.len() > 3 && f[1].ends_with(&format!(":{hexport}")) && f[3] == "0A" {
                eprintln!("[wedge-watch] LISTEN :{} accept-queue(Recv-Q)={} send-Q={}", port, f[2], f[4].split_whitespace().next().unwrap_or("?"));
            }
        }
    }
    // 3. Scan + probe ledger.
    let st = SCAN_STATE.lock().unwrap_or_else(|x| x.into_inner()).clone();
    eprintln!("[wedge-watch] SCAN_STATE: active={} scanned={} total={}", st.active, st.scanned, st.total);
    let infl = PROBE_INFLIGHT.lock().unwrap_or_else(|x| x.into_inner()).clone();
    let started = PROBE_TASKS_STARTED.load(std::sync::atomic::Ordering::Relaxed);
    let ph = TASK_PHASES.lock().unwrap_or_else(|x| x.into_inner()).clone();
    let mut counts: std::collections::HashMap<&'static str, usize> = std::collections::HashMap::new();
    for (_, v) in &ph {
        *counts.entry(v).or_insert(0) += 1;
    }
    eprintln!("[wedge-watch] probe ledger: started={started} inflight={} phases={:?}", infl.len(), counts);
    for (k, v) in ph.iter().take(8) {
        eprintln!("[wedge-watch]   phase[{v}]: {k}");
    }
    // 4. Jobs + library (short locks, clone counts only — never hold the
    //    store guard across any await, and this is a std thread anyway).
    {
        let guard = WEDGE_STORE.lock().unwrap_or_else(|x| x.into_inner());
        if let Some(st) = guard.as_ref() {
            if let Ok(s) = std::sync::Mutex::lock(st) {
                let n_jobs = s.jobs.len();
                let n_lib = s.library.len();
                let running = s.jobs.values().filter(|j| j.status == "running").count();
                eprintln!("[wedge-watch] store: jobs={n_jobs} (running={running}) library={n_lib}");
            }
        }
    }
    // 5. Child processes (ffprobe/ffmpeg) on this host.
    if let Ok(rd) = std::fs::read_dir("/proc") {
        for d in rd.flatten() {
            let p = d.path();
            let Some(c) = std::fs::read_to_string(p.join("comm")).ok() else { continue };
            let c = c.trim();
            if c.starts_with("ffmpeg") || c.starts_with("ffprobe") {
                let state = std::fs::read_to_string(p.join("stat"))
                    .ok()
                    .and_then(|stat| {
                        stat.rfind(')')
                            .and_then(|i| stat.get(i + 2..i + 3).map(|x| x.to_string()))
                    })
                    .unwrap_or_default();
                let cmd = std::fs::read_to_string(p.join("cmdline"))
                    .ok()
                    .map(|c| c.replace('\0', " "))
                    .unwrap_or_default();
                eprintln!(
                    "[wedge-watch]   child {} {c} state={state} {cmd}",
                    p.file_name().unwrap_or_default().to_string_lossy()
                );
            }
        }
    }
    // 6. Our own memory.
    if let Ok(status) = std::fs::read_to_string("/proc/self/status") {
        for line in status.lines() {
            if line.starts_with("VmRSS") || line.starts_with("Threads") {
                eprintln!("[wedge-watch] {line}");
            }
        }
    }
    eprintln!("[wedge-watch] ===== end state dump =====");
}

/// Store handle kept for wedge_dump (the dump runs on a plain std thread
/// that cannot reach main's locals). Set once in main.
static WEDGE_STORE: std::sync::Mutex<Option<std::sync::Arc<std::sync::Mutex<JobStore>>>> =
    std::sync::Mutex::new(None);

/// Monotonic catalog revision — bumped every time the catalog hits disk.
/// Lets GET /api/library answer 304 Not Modified to the UI's 2s poll (the
/// full 4k-entry JSON body is ~1MB; 304 is 0 bytes) without any content
/// hashing on the hot path.
static CATALOG_VERSION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// One library scan at a time — a second request gets a visible
/// "already running" reply (with the live progress) instead of silently
/// overwriting SCAN_STATE and making the first scan's progress vanish.
static SCAN_LOCK: std::sync::LazyLock<tokio::sync::Mutex<()>> =
    std::sync::LazyLock::new(|| tokio::sync::Mutex::new(()));

fn scan_scope_label(roots: &[(Option<String>, PathBuf)], libcfg: &LibraryConfig) -> String {
    if roots.iter().any(|(f, _)| f.is_none()) {
        return roots[0].1.display().to_string();
    }
    if roots.len() == 1 {
        let fid = roots[0].0.clone().unwrap_or_default();
        return libcfg
            .folders
            .iter()
            .find(|f| f.id == fid)
            .map(|f| format!("folder: {}", f.path))
            .unwrap_or_else(|| "folder".into());
    }
    format!("{} folders", roots.len())
}

fn save_lib_cfg(c: &LibraryConfig) -> std::io::Result<()> {
    // Every settings save invalidates saved decisions: persist the config
    // with a bumped logic_version so the next scan re-evaluates pending
    // entries against the NEW logic (a blind re-dispatch would otherwise
    // keep applying pre-change decisions forever — a newly added codec
    // filter would never skip files decided before the edit).
    let mut c = c.clone();
    c.logic_version = c.logic_version.saturating_add(1);
    // Atomic (mirrors persist_catalog_locked): serialize first, keep the
    // previous generation as .bak, stage to a temp file, rename over. A power
    // loss mid-write must never corrupt the folders/logics/settings file.
    let json = serde_json::to_string_pretty(&c)?;
    let p = lib_cfg_path();
    let bak = p.with_extension("json.bak");
    if let Ok(old) = std::fs::read(&p) {
        if !old.is_empty() {
            let _ = std::fs::write(&bak, old);
        }
    }
    let tmp = p.with_extension("json.tmp");
    std::fs::write(&tmp, json)?;
    std::fs::rename(&tmp, &p)?;
    // Refresh the in-memory cache IN PLACE (not a drop): dropping it forces
    // the next load_lib_cfg into a synchronous 38KB NAS read on whatever
    // tokio worker runs it — one more stall point per settings save.
    *LIB_CFG_CACHE.lock().unwrap_or_else(|p| p.into_inner()) = Some(c.clone());
    Ok(())
}

/// Same atomic write as save_lib_cfg, WITHOUT bumping logic_version.
/// For the catalog-persist tombstone upkeep (no logic changed — a bump
/// there would invalidate all saved decisions on every job completion).
fn save_lib_cfg_quiet(c: &LibraryConfig) -> std::io::Result<()> {
    let json = serde_json::to_string_pretty(c)?;
    let p = lib_cfg_path();
    let bak = p.with_extension("json.bak");
    if let Ok(old) = std::fs::read(&p) {
        if !old.is_empty() {
            let _ = std::fs::write(&bak, old);
        }
    }
    let tmp = p.with_extension("json.tmp");
    std::fs::write(&tmp, json)?;
    std::fs::rename(&tmp, &p)?;
    // In-place cache refresh (a drop = next load reads the NAS on a worker).
    *LIB_CFG_CACHE.lock().unwrap_or_else(|p| p.into_inner()) = Some(c.clone());
    Ok(())
}

fn catalog_path() -> PathBuf {
    base_dir().join("catalog.json")
}

fn load_catalog() -> Vec<LibraryEntry> {
    let mut raw: Vec<LibraryEntry> = if let Ok(s) = std::fs::read_to_string(catalog_path()) {
        if let Ok(v) = serde_json::from_str::<Vec<LibraryEntry>>(&s) {
            v
        } else {
            eprintln!("[CodecTrans] catalog.json is corrupt — trying catalog.json.bak");
            Vec::new()
        }
    } else {
        Vec::new()
    };
    if raw.is_empty() {
        raw = std::fs::read_to_string(catalog_path().with_extension("json.bak"))
            .ok()
            .and_then(|s| serde_json::from_str::<Vec<LibraryEntry>>(&s).ok())
            .unwrap_or_default();
    }
    // Drop junk entries whose relative path lives in a hidden/NAS-metadata
    // directory (QNAP .@__thumb is full of mjpeg thumbnails that once
    // flooded the library). The walk skips these dirs now; this purges the
    // stale entries already on disk.
    let junk = raw
        .iter()
        .filter(|e| {
            e.path
                .rsplit('/')
                .any(|seg| seg.starts_with('.') || seg == "@eaDir" || seg.starts_with('!'))
        })
        .count();
    if junk > 0 {
        eprintln!("[CodecTrans] purging {} junk (hidden-dir) catalog entries", junk);
        raw.retain(|e| {
            !e.path
                .rsplit('/')
                .any(|seg| seg.starts_with('.') || seg == "@eaDir" || seg.starts_with('!'))
        });
    }
    raw
}

/// Persist the in-memory catalog to disk and grow the re-encoded-name
/// tombstone (see LibraryConfig::tombstone). Atomic: serialize first (a
/// serialize failure must NEVER truncate the live file), stage to a temp
/// file, keep the previous generation as .bak, then rename over.
fn persist_catalog(store: &Store) {
    // Snapshot under the store lock ONLY — no file I/O while a global lock
    // is held. Under memory pressure a 5MB catalog write can take seconds on
    // ZFS; holding a lock across it stalled every settings save and every
    // other persist (one of the wedge amplifiers of 2026-10-26).
    let entries = store.lock().unwrap_or_else(|p| p.into_inner()).list_library();
    persist_catalog_snapshot(&entries);
}

/// Run the catalog I/O OFF the tokio workers. The persist is up to ~200KB of
/// synchronous ZFS I/O (serialize + .bak + tmp + rename + config
/// read-modify-write) and can stall for seconds under ARC pressure. 20+
/// async handlers call persist directly, so a burst (scan finish + job
/// completion + a folders POST — the user's enable/disable habit) stalled
/// every worker and killed the listener: the recurring scan/enable wedge of
/// 2026-10-27. Fire-and-forget: callers don't need the write to have landed
/// (the next persist converges, jobs are also tracked in Redis), and a
/// dedicated lock keeps overlapping snapshots in rename order.
fn persist_catalog_snapshot(entries: &[LibraryEntry]) {
    let entries = entries.to_vec();
    if let Some(handle) = RUNTIME_HANDLE.lock().unwrap_or_else(|p| p.into_inner()).clone() {
        let _ = handle.spawn_blocking(move || persist_catalog_io(&entries));
        return;
    }
    persist_catalog_io(&entries);
}

// Serializes the whole I/O sequence of a persist (see persist_catalog_io).
static PERSIST_IO_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn persist_catalog_io(entries: &[LibraryEntry]) {
    let _io = PERSIST_IO_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    /// Persist a catalog snapshot. No global locks are held for the heavy I/O
    /// (serialize + .bak + tmp + rename of the multi-MB catalog); only the
    /// short tombstone-upkeep section takes LIB_CFG_LOCK (small file, shared
    /// with the settings-save handlers). Concurrent persists converge: writes
    /// are atomic and last-writer-wins (I/O serialized by PERSIST_IO_LOCK).
    let json = match serde_json::to_string(entries) {
        Ok(j) => j,
        Err(e) => {
            eprintln!("[CodecTrans] persist_catalog: serialize failed ({e}) — on-disk catalog untouched");
            return;
        }
    };
    let path = catalog_path();
    let bak = path.with_extension("json.bak");
    // Back up the current generation before overwriting — but only when the
    // on-disk file actually changed since the last persist (otherwise the
    // .bak already IS that generation; skipping saves a full read+write of
    // the catalog on every job completion).
    let sig: Option<(u64, i64)> = std::fs::metadata(&path).ok().map(|m| {
        (
            m.len(),
            m.modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_nanos() as i64)
                .unwrap_or(0),
        )
    });
    static LAST_SIG: std::sync::Mutex<Option<(u64, i64)>> = std::sync::Mutex::new(None);
    let mut last = LAST_SIG.lock().unwrap_or_else(|p| p.into_inner());
    if sig.as_ref() != last.as_ref() {
        if sig.is_some() {
            if let Ok(old) = std::fs::read(&path) {
                if !old.is_empty() {
                    let _ = std::fs::write(&bak, &old);
                }
            }
        }
        *last = sig;
    }
    let tmp = path.with_extension("json.tmp");
    match std::fs::write(&tmp, json) {
        Ok(()) => {
            if std::fs::rename(&tmp, &path).is_err() {
                let _ = std::fs::remove_file(&tmp);
                eprintln!("[CodecTrans] persist_catalog: rename failed — on-disk catalog untouched");
            }
        }
        Err(e) => {
            let _ = std::fs::remove_file(&tmp);
            eprintln!("[CodecTrans] persist_catalog: temp write failed ({e}) — on-disk catalog untouched");
        }
    }
    // Tombstone upkeep — short critical section (small file) against the
    // settings-save handlers, which hold the same lock. QUIET save: this
    // persist changes NO logic — bumping logic_version here would invalidate
    // every saved decision and cancel freshly-queued jobs after each scan
    // (the "stale queued ... logic changed" self-cancellation loop).
    let _g = LIB_CFG_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let mut c = load_lib_cfg();
    let mut seen: std::collections::HashSet<String> =
        c.tombstone.iter().cloned().collect();
    for e in entries {
        if let Some(r) = &e.reencoded {
            seen.insert(r.clone());
        }
    }
    c.tombstone = seen.into_iter().collect();
    c.tombstone.sort();
    let _ = save_lib_cfg_quiet(&c);
    CATALOG_VERSION.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct FoldersBody {
    folders: Vec<FolderRule>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct BlocksBody {
    blocks: Option<Vec<LogicBlock>>,
    #[serde(default)]
    graph: Option<WorkflowGraph>,
}

/// GET /api/library/blocks — returns the legacy list AND the node graph
/// (auto-migrated from the legacy list when no graph is stored yet).
async fn blocks_get(State(_store): State<Store>) -> impl IntoResponse {
    let c = load_lib_cfg();
    let graph = if c.graph.nodes.is_empty() && !c.blocks.is_empty() {
        migrate_blocks_to_graph(&c.blocks)
    } else {
        c.graph
    };
    Json(json!({ "blocks": c.blocks, "graph": graph }))
}

/// POST /api/library/blocks — save the block list and/or the node graph.
/// A saved non-empty graph takes precedence at evaluation time.
async fn blocks_post(State(_store): State<Store>, Json(b): Json<BlocksBody>) -> Response {
    let _g = LIB_CFG_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let mut c = load_lib_cfg();
    if let Some(blocks) = b.blocks.clone() {
        c.blocks = blocks;
    }
    if let Some(graph) = b.graph.clone() {
        c.graph = graph;
    }
    match save_lib_cfg(&c) {
        Ok(_) => Json(json!({ "ok": true, "blocks": c.blocks, "graph": c.graph })).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e.to_string() }))).into_response(),
    }
}

/// GET /api/library/folders/:id/blocks — the per-folder node graph (empty =
/// inherit the global library graph).
async fn folder_blocks_get(
    State(_store): State<Store>,
    UrlPath(id): UrlPath<String>,
) -> Response {
    let c = load_lib_cfg();
    match c.folders.iter().find(|f| f.id == id) {
        Some(f) => Json(json!({ "blocks": Vec::<LogicBlock>::new(), "graph": f.graph })).into_response(),
        None => (StatusCode::NOT_FOUND, Json(json!({ "error": "folder not found" })))
            .into_response(),
    }
}

/// POST /api/library/folders/:id/blocks — save a folder's own node graph.
/// An empty graph clears the override (the folder inherits the global graph).
async fn folder_blocks_post(
    State(_store): State<Store>,
    UrlPath(id): UrlPath<String>,
    Json(b): Json<BlocksBody>,
) -> Response {
    let _g = LIB_CFG_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let mut c = load_lib_cfg();
    match c.folders.iter_mut().find(|f| f.id == id) {
        Some(f) => {
            if let Some(graph) = b.graph {
                f.graph = graph;
            }
            let g_saved = f.graph.clone();
            match save_lib_cfg(&c) {
                Ok(_) => Json(json!({ "ok": true, "graph": g_saved })).into_response(),
                Err(e) => (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({ "error": e.to_string() })),
                )
                    .into_response(),
            }
        }
        None => (StatusCode::NOT_FOUND, Json(json!({ "error": "folder not found" })))
            .into_response(),
    }
}

/// GET /api/library/folders
async fn folders_get(State(_store): State<Store>) -> impl IntoResponse {
    Json(json!({ "folders": load_lib_cfg().folders }))
}

// ── saved named logics (assigned per folder from the library tab) ──

/// GET /api/logic — the saved logic list.
async fn logics_get(State(_store): State<Store>) -> impl IntoResponse {
    Json(json!({ "logics": load_lib_cfg().logics }))
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct LogicBody {
    /// Existing id when updating (absent = create new).
    pub id: Option<String>,
    pub name: String,
    #[serde(default)]
    pub graph: WorkflowGraph,
}

/// POST /api/logic — create (no id) or update (with id) a named logic.
async fn logics_post(State(_store): State<Store>, Json(b): Json<LogicBody>) -> Response {
    let _g = LIB_CFG_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let mut c = load_lib_cfg();
    let name = b.name.trim();
    if name.is_empty() {
        return (StatusCode::BAD_REQUEST, Json(json!({ "error": "name required" }))).into_response();
    }
    match b.id.as_deref().and_then(|id| c.logics.iter_mut().find(|l| l.id == id)) {
        Some(l) => {
            l.name = name.to_string();
            l.graph = b.graph;
        }
        None => {
            c.logics.push(NamedLogic {
                id: uuid::Uuid::new_v4().to_string(),
                name: name.to_string(),
                graph: b.graph,
            });
        }
    }
    let logic = c.logics.last().unwrap().clone();
    match save_lib_cfg(&c) {
        Ok(_) => Json(json!({ "ok": true, "logic": logic, "logics": c.logics })).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e.to_string() }))).into_response(),
    }
}

/// DELETE /api/logic/:id — remove a named logic. Folders still referencing it
/// fall back to their bulk target (a dangling id is harmless at scan time).
async fn logic_delete(State(_store): State<Store>, UrlPath(id): UrlPath<String>) -> Response {
    let _g = LIB_CFG_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let mut c = load_lib_cfg();
    let before = c.logics.len();
    c.logics.retain(|l| l.id != id);
    if c.logics.len() == before {
        return (StatusCode::NOT_FOUND, Json(json!({ "error": "logic not found" }))).into_response();
    }
    match save_lib_cfg(&c) {
        Ok(_) => Json(json!({ "ok": true, "logics": c.logics })).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e.to_string() }))).into_response(),
    }
}

/// POST /api/library/folders — save the folder list. Catalog entries of
/// removed folders are DELETED with the folder (the library list must not
/// keep showing files of a removed folder); ad-hoc entries (folder == None)
/// are kept.
async fn folders_post(State(store): State<Store>, Json(mut b): Json<FoldersBody>) -> Response {
    let _g = LIB_CFG_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let mut c = load_lib_cfg();
    // Preserve per-folder graphs: the frontend's folder list is loaded at tab
    // open and may predate a later graph edit, so an empty incoming graph
    // must not wipe a stored one (graphs are managed via the
    // /folders/:id/blocks endpoint).
    for f in b.folders.iter_mut() {
        if f.graph.nodes.is_empty() {
            if let Some(existing) = c.folders.iter().find(|e| e.id == f.id) {
                if !existing.graph.nodes.is_empty() {
                    f.graph = existing.graph.clone();
                }
            }
        }
    }
    // Enabled-state transitions (drives queue removal on disable and the
    // immediate scan on enable, below).
    let prev_enabled: std::collections::HashSet<String> = c
        .folders
        .iter()
        .filter(|f| f.enabled)
        .map(|f| f.id.clone())
        .collect();
    let newly_disabled: Vec<String> = b
        .folders
        .iter()
        .filter(|f| !f.enabled && prev_enabled.contains(&f.id))
        .map(|f| f.id.clone())
        .collect();
    let newly_enabled: Vec<String> = b
        .folders
        .iter()
        .filter(|f| f.enabled && !prev_enabled.contains(&f.id))
        .map(|f| f.id.clone())
        .collect();
    let old_folders = c.folders.clone();
    c.folders = b.folders.clone();
    // A folder-list save invalidates saved decisions ONLY when a folder's
    // encoding rules changed (target / logic / graph / path). A pure
    // enabled-toggle or plain re-save must NOT bump logic_version —
    // otherwise every folder flip forces a full re-probe of all pending
    // files on the next scan (2026-10-27: one enable-toggle bumped 91→92,
    // invalidating every stored decision).
    let norm = |f: &FolderRule| -> serde_json::Value {
        let mut v = serde_json::to_value(f).unwrap_or_default();
        if let Some(o) = v.as_object_mut() {
            o.remove("enabled");
        }
        v
    };
    let rules_changed = b
        .folders
        .iter()
        .any(|f| !old_folders.iter().any(|e| e.id == f.id && norm(e) == norm(f)));
    let save_res = if rules_changed {
        save_lib_cfg(&c)
    } else {
        save_lib_cfg_quiet(&c)
    };
    if let Err(e) = save_res {
        return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e.to_string() }))).into_response();
    }
    // Drop catalog entries that belonged to removed folders.
    {
        let mut s = store.lock().unwrap_or_else(|p| p.into_inner());
        let kept: Vec<String> = b
            .folders
            .iter()
            .map(|f| f.id.clone())
            .collect();
        let before = s.library.len();
        s.library.retain(|_, e| {
            e.folder
                .as_deref()
                .map(|fid| kept.contains(&fid.to_string()))
                .unwrap_or(true)
        });
        let removed = before - s.library.len();
        if removed > 0 {
            eprintln!("[CodecTrans] folders_post: removed {removed} orphaned catalog entries");
        }
    }
    persist_catalog(&store);
    // Disable transition: pull the library OUT of the queue now. Cancel its
    // queued jobs (dispatched ones are picked up by the node's in-flight
    // cancel poll and ffmpeg is killed) and reset its in-flight entries to
    // pending with saved decisions cleared — a re-enable then re-evaluates
    // fresh instead of re-dispatching a stale decision.
    for fid in &newly_disabled {
        let mut s = store.lock().unwrap_or_else(|p| p.into_inner());
        let prefix = format!("{fid}/");
        let mut cancelled = 0usize;
        for j in s.jobs.values_mut() {
            if (j.status == "queued" || j.status == "dispatched")
                && j.input_file.starts_with(&prefix)
            {
                j.status = "cancelled".into();
                j.error = Some("라이브러리 비활성화 — 큐에서 제거".into());
                j.finished_at = Some(now_ms());
                cancelled += 1;
            }
        }
        let mut reset = 0usize;
        for e in s.library.values_mut() {
            if e.folder.as_deref() == Some(fid.as_str())
                && (e.status == "queued" || e.status == "dispatched")
            {
                e.status = "pending".into();
                e.error = None;
                e.decision = None;
                e.decision_version = None;
                e.requeue_count = 0;
                reset += 1;
            }
        }
        if cancelled > 0 || reset > 0 {
            eprintln!(
                "[CodecTrans] folder {fid} disabled — cancelled {cancelled} jobs, reset {reset} entries to pending"
            );
        }
    }
    if !newly_disabled.is_empty() {
        persist_catalog(&store);
    }
    // Enable transition: scan the folder NOW (normal flow: gate → health →
    // decision → queue with the usual cap) so its files don't sit unhandled
    // until the next 30-min auto-scan tick.
    for fid in newly_enabled {
        let store = store.clone();
        tokio::spawn(async move {
            let _ = library_scan_inner(
                store,
                ScanReq { root: None, folder_id: Some(fid), limit: Some(5000) },
            )
            .await;
        });
    }
    Json(json!({ "ok": true, "folders": b.folders })).into_response()
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RequeueReq {
    key: String,
}

/// POST /api/library/skip — manually skip a file (it will not be encoded).
/// ⟳ re-queue undoes it (fresh evaluation). Queued jobs for the file are
/// cancelled first (cap-exempt, like a worker queue cancel).
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LibrarySkipReq {
    key: String,
}
async fn library_skip(State(store): State<Store>, Json(req): Json<LibrarySkipReq>) -> Response {
    // Cancel any queued job for this exact source (cap-exempt requeue path
    // semantics: the entry just goes to skipped — no requeue at all).
    {
        let mut s = store.lock().unwrap_or_else(|p| p.into_inner());
        for j in s.jobs.values_mut() {
            if j.status == "queued" && j.input_file == req.key {
                j.status = "cancelled".into();
                j.error = Some("user skipped the file".into());
                j.finished_at = Some(now_ms());
            }
        }
        let found = s.update_library_entry(&req.key, |e| {
            e.status = "skipped".into();
            e.error = Some("수동 스킵 — ⟳으로 재큐잉 가능".into());
            e.decision = None;
            e.requeue_count = 0;
        });
        if found.is_none() {
            return (StatusCode::NOT_FOUND, Json(json!({ "error": "entry not found" }))).into_response();
        }
    }
    persist_catalog(&store);
    Json(json!({ "ok": true })).into_response()
}

/// POST /api/library/requeue — reset a catalog entry to "pending" so the
/// next scan re-queues it (the per-file ⟳ re-encode button).
async fn library_requeue(State(store): State<Store>, Json(req): Json<RequeueReq>) -> Response {
    let found = {
        let mut s = store.lock().unwrap_or_else(|p| p.into_inner());
        s.update_library_entry(&req.key, |e| {
            e.status = "pending".into();
            e.error = None;
            e.reencoded = None;
            e.new_size = None;
            e.new_codec = None;
            // Manual ⟳ is an explicit new attempt — cap starts over.
            e.requeue_count = 0;
            // ⟳ means "decide this file AGAIN with the current logic" —
            // drop the saved decision so the next scan re-evaluates (probe
            // + graph) instead of the fast path re-dispatching the old one.
            e.decision = None;
            e.decision_version = None;
        })
        .is_some()
    };
    if !found {
        return (
            (
                StatusCode::NOT_FOUND,
                Json(json!({ "error": format!("entry not found: {}", req.key) })),
            )
                .into_response()
        );
    }
    persist_catalog(&store);
    Json(json!({ "ok": true })).into_response()
}

/// POST /api/library/batch — apply requeue/skip to MANY entries in one call
/// (row checkboxes). Single lock + single catalog persist: 50 selections
/// cost one serialization, not 50.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LibraryBatchReq {
    action: String, // "requeue" | "skip"
    keys: Vec<String>,
}
async fn library_batch(State(store): State<Store>, Json(req): Json<LibraryBatchReq>) -> Response {
    if req.keys.is_empty() {
        return Json(json!({ "ok": true, "applied": 0 })).into_response();
    }
    if !matches!(req.action.as_str(), "requeue" | "skip") {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "action must be requeue or skip" })),
        )
            .into_response();
    }
    let applied = {
        let mut s = store.lock().unwrap_or_else(|p| p.into_inner());
        let mut n = 0usize;
        for k in &req.keys {
            if req.action == "requeue" {
                // Same semantics as the single ⟳ (library_requeue).
                if s.update_library_entry(k, |e| {
                    e.status = "pending".into();
                    e.error = None;
                    e.reencoded = None;
                    e.new_size = None;
                    e.new_codec = None;
                    e.requeue_count = 0;
                    e.decision = None;
                    e.decision_version = None;
                })
                .is_some()
                {
                    n += 1;
                }
            } else {
                // skip: cancel any queued job for the file, park the entry.
                for j in s.jobs.values_mut() {
                    if j.status == "queued" && j.input_file == *k {
                        j.status = "cancelled".into();
                        j.error = Some("user skipped the file (batch)".into());
                        j.finished_at = Some(now_ms());
                    }
                }
                let hit = s.update_library_entry(k, |e| {
                    // never clobber a finished encode with a mass skip
                    if e.status == "done" {
                        return;
                    }
                    e.status = "skipped".into();
                    e.error = Some("수동 스킵 — ⟳으로 재큐잉 가능".into());
                    e.decision = None;
                    e.requeue_count = 0;
                });
                if hit.is_some() {
                    // count it unless it was "done" (left untouched)
                    let still_done = s.library.get(k).is_some_and(|e| e.status == "done");
                    if !still_done {
                        n += 1;
                    }
                }
            }
        }
        n
    };
    persist_catalog(&store);
    Json(json!({ "ok": true, "applied": applied, "requested": req.keys.len() })).into_response()
}

async fn auto_get(State(_store): State<Store>) -> impl IntoResponse {
    Json(load_auto())
}

async fn auto_post(State(_store): State<Store>, Json(c): Json<AutoConfig>) -> Response {
    match save_auto(&c) {
        Ok(_) => Json(json!({"ok": true, "auto": c})).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": e.to_string()})),
        )
            .into_response(),
    }
}

/// Resolve the on-disk source for a catalog key ("{folder_id}/{rel}", or a
/// legacy storage-root-relative path).
/// Traced resolution: distinguishes "the file is genuinely gone" (the
/// folder IS known and the path is missing) from "the folder itself is
/// unknown" (config race — a concurrent folder/settings save mid-scan can
/// briefly drop a folder from the cache). Only the former may fail the
/// health gate; the latter must leave the entry pending. On 2026-10-27 a
/// mid-scan folder save made 693 healthy files resolve as Unknown and they
/// were quarantined as corrupt sources.
enum SourceResolve {
    Found(PathBuf),
    /// Folder known, file missing (moved/renamed/deleted).
    Vanished,
    /// Folder lookup failed (config race / stale entry) — unknown, NOT
    /// vanished.
    Unknown,
}

fn resolve_lib_source_traced_cfg(
    lp: &str,
    store: &Store,
    cfg: &LibraryConfig,
) -> SourceResolve {
    if let Some((fid, rel)) = lp.split_once('/') {
        if let Some(f) = cfg.folders.iter().find(|f| f.id == fid) {
            let p = PathBuf::from(f.path.clone()).join(rel);
            return if p.is_file() {
                SourceResolve::Found(p)
            } else {
                SourceResolve::Vanished
            };
        }
        return SourceResolve::Unknown;
    }
    let root = store.lock().unwrap_or_else(|p| p.into_inner()).storage_root().to_string();
    let p = PathBuf::from(root).join(lp);
    if p.is_file() {
        SourceResolve::Found(p)
    } else {
        SourceResolve::Unknown
    }
}

/// Fresh-config variant (standalone paths: quarantine, encode dispatch).
fn resolve_lib_source_traced(lp: &str, store: &Store) -> SourceResolve {
    let cfg = load_lib_cfg();
    resolve_lib_source_traced_cfg(lp, store, &cfg)
}

fn resolve_lib_source(lp: &str, store: &Store) -> Option<PathBuf> {
    match resolve_lib_source_traced(lp, store) {
        SourceResolve::Found(p) => Some(p),
        _ => None,
    }
}

/// Move a library source into the fail (quarantine) folder:
/// `<failDir>/<library folder name>/<original relative path>`, plus a
/// `<name>.ctfail.json` sidecar (original path + reason + timestamp) so the
/// dashboard 보관함 tab can list / restore / delete it. `fail_dir` unset →
/// Err (the caller errors the entry with the message).
fn move_to_fail_folder(store: &Store, e: &LibraryEntry, reason: &str) -> Result<PathBuf, String> {
    let cfg = load_lib_cfg();
    let base = cfg
        .fail_dir
        .clone()
        .filter(|p| !p.trim().is_empty())
        .ok_or_else(|| "실패 보관 폴더가 세팅되어 있지 않습니다 (세팅 탭에서 지정하세요)".to_string())?;
    let base = PathBuf::from(base);
    // Library name = the registered folder's own name — the first level
    // under the fail dir (failDir/라이브러리폴더명/…).
    let lib_name = match e.folder.as_deref() {
        Some(fid) => cfg
            .folders
            .iter()
            .find(|f| f.id == fid)
            .and_then(|f| f.path.rsplit('/').next())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "unregistered".into()),
        None => "unregistered".into(),
    };
    // Quarantine is destructive: require the file to be RESOLVED to an
    // existing path. "Folder unknown" (config race) must abort, not move
    // the user's data.
    let src = match resolve_lib_source_traced(&e.key(), store) {
        SourceResolve::Found(p) => p,
        SourceResolve::Vanished => return Err("원본 파일이 이미 없습니다".to_string()),
        SourceResolve::Unknown => {
            eprintln!(
                "[fail] quarantine ABORTED — source path unresolvable (folder config race?): {}",
                e.key()
            );
            return Err("원본 경로 확인 실패 — 격리 취소 (다음 스캔에서 재확인)".to_string());
        }
    };
    let dest = base.join(&lib_name).join(&e.path);
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("fail folder mkdir: {e}"))?;
    }
    // rename (fast, same filesystem) with a copy+delete fallback (cross-device)
    let moved = std::fs::rename(&src, &dest).is_ok()
        || {
            let ok = std::fs::copy(&src, &dest).is_ok() && std::fs::remove_file(&src).is_ok();
            ok
        };
    if !moved {
        let _ = std::fs::remove_file(&dest);
        return Err("실패 폴더로 파일을 이동할 수 없습니다".into());
    }
    let fname = dest
        .file_name()
        .and_then(|x| x.to_str())
        .unwrap_or("file")
        .to_string();
    let sidecar = dest.with_file_name(format!("{fname}.ctfail.json"));
    let payload = json!({
        "originalPath": src.to_string_lossy().to_string(),
        "library": lib_name,
        "rel": e.path.clone(),
        "reason": reason,
        "movedAt": now_ms(),
    });
    let _ = std::fs::write(
        &sidecar,
        serde_json::to_string_pretty(&payload).unwrap_or_default(),
    );
    Ok(dest)
}

// ── settings (server-level, persisted in library.json) ──────────
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SettingsBody {
    /// Three-state: missing = leave as-is, null = clear, string = set.
    fail_dir: Option<Option<String>>,
    /// Auto-rescan interval in minutes (0 = off).
    auto_scan_minutes: Option<u32>,
    /// UI language: "ko" | "en" (missing = leave as-is, null = default ko).
    language: Option<Option<String>>,
    /// Post-encode requeue cap (missing = leave as-is, 0 = default 3,
    /// N = clamp 1..=100).
    requeue_limit: Option<u32>,
    /// Pre-encode source health check (missing = leave as-is).
    pre_health_check: Option<bool>,
    /// Pre-encode check depth (missing = leave as-is, 0 = per-logic gate
    /// values, N = clamp 1..=100 percent). JSON null also reads as absent,
    /// so 0 is the explicit "back to per-logic" sentinel.
    pre_health_depth: Option<u32>,
}

/// GET /api/settings — server-level settings (fail folder, auto-rescan).
async fn settings_get(State(_store): State<Store>) -> impl IntoResponse {
    let c = load_lib_cfg();
    let lang = c
        .language
        .clone()
        .filter(|l| l == "ko" || l == "en")
        .unwrap_or_else(|| "ko".to_string());
    Json(json!({
        "failDir": c.fail_dir,
        "autoScanMinutes": c.auto_scan_minutes,
        "language": lang,
        "requeueLimit": c.requeue_limit.filter(|v| *v > 0).unwrap_or(DEFAULT_REQUEUE_LIMIT),
        "preHealthCheck": c.pre_health_check,
        "preHealthDepth": c.pre_health_depth,
    }))
}

/// POST /api/settings — currently: the fail (quarantine) folder.
async fn settings_post(State(_store): State<Store>, Json(b): Json<SettingsBody>) -> Response {
    let _g = LIB_CFG_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let mut c = load_lib_cfg();
    match b.fail_dir {
        Some(None) => c.fail_dir = None,
        Some(Some(p)) => c.fail_dir = Some(p.trim().to_string()).filter(|p| !p.is_empty()),
        None => {} // field absent — leave the fail dir untouched
    }
    if let Some(m) = b.auto_scan_minutes {
        c.auto_scan_minutes = m.min(1440);
    }
    // Bug D fix: the field was received but never applied — the setting
    // always fell back to DEFAULT_REQUEUE_LIMIT (3). 0 = reset to default.
    if let Some(r) = b.requeue_limit {
        c.requeue_limit = if r == 0 { None } else { Some(r.min(100)) };
    }
    // Toggling the pre-encode health check CHANGES per-file outcomes (a
    // corrupt source quarantines vs queues), so an actual flip must bump
    // logic_version — saved decisions were made under the old gate. A
    // no-op re-save stays quiet.
    let health_flip = b
        .pre_health_check
        .is_some_and(|on| on != c.pre_health_check);
    if let Some(on) = b.pre_health_check {
        c.pre_health_check = on;
    }
    // 0 = back to per-logic gate values (None); N clamped 1..=100.
    // (JSON null deserializes to absent for a single Option, so the
    // "clear" path must be an explicit 0 — same convention as requeueLimit.)
    let mut depth_flip = false;
    if let Some(v) = b.pre_health_depth {
        let parsed: Option<u8> = if v == 0 { None } else { Some(v.clamp(1, 100) as u8) };
        if parsed != c.pre_health_depth {
            depth_flip = true;
            c.pre_health_depth = parsed;
        }
    }
    match b.language {
        Some(None) => c.language = None,
        Some(Some(l)) => c.language = Some(if l == "en" { "en" } else { "ko" }.to_string()),
        None => {} // field absent — leave language untouched
    }
    let lang = c
        .language
        .clone()
        .filter(|l| l == "ko" || l == "en")
        .unwrap_or_else(|| "ko".to_string());
    // Operational settings only (fail dir, scan interval, requeue cap,
    // language, health workers) — none of them change per-file encoding
    // decisions, so a logic_version bump would needlessly invalidate every
    // stored decision. EXCEPTION: flipping the pre-encode health check
    // (or its depth) changes the srcHealth gate outcome, which is a
    // decision input — that one must invalidate (full save bumps
    // logic_version).
    let saved = if health_flip || depth_flip {
        save_lib_cfg(&c)
    } else {
        save_lib_cfg_quiet(&c)
    };
    match saved {
        Ok(_) => Json(json!({ "ok": true, "failDir": c.fail_dir, "autoScanMinutes": c.auto_scan_minutes, "language": lang, "preHealthCheck": c.pre_health_check, "preHealthDepth": c.pre_health_depth })).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

// ── queue control (pause all / pause worker / cancel worker queue) ──
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct QueuePauseBody {
    pause: bool,
}

/// GET /api/queue/pause — current pause state (UI: nodes tab + jobs header).
async fn queue_pause_get(State(store): State<Store>) -> impl IntoResponse {
    let p = store.lock().unwrap_or_else(|p2| p2.into_inner()).pause.clone();
    Json(json!({ "all": p.all, "nodeIds": p.nodes }))
}

/// POST /api/queue/pause — pause/resume ALL workers. Unpausing-all also
/// clears per-worker pauses (one visible switch, one meaning).
async fn queue_pause_all(State(store): State<Store>, Json(b): Json<QueuePauseBody>) -> Response {
    let mut s = store.lock().unwrap_or_else(|p| p.into_inner());
    s.pause.all = b.pause;
    if !b.pause {
        s.pause.nodes.clear();
    }
    let p = s.pause.clone();
    save_pause_state(&p);
    eprintln!("[queue] pause-all → {}", p.all);
    Json(json!({ "ok": true, "all": p.all, "nodeIds": p.nodes })).into_response()
}

/// POST /api/nodes/:id/pause — pause/resume ONE worker (its running jobs
/// continue; no new dispatch, no new claims).
async fn node_pause(State(store): State<Store>, UrlPath(id): UrlPath<String>, Json(b): Json<QueuePauseBody>) -> Response {
    let mut s = store.lock().unwrap_or_else(|p| p.into_inner());
    if b.pause {
        if !s.pause.nodes.contains(&id) {
            s.pause.nodes.push(id.clone());
        }
    } else {
        s.pause.nodes.retain(|n| n != &id);
    }
    let p = s.pause.clone();
    save_pause_state(&p);
    eprintln!("[queue] node {} paused → {}", id, b.pause);
    Json(json!({ "ok": true, "all": p.all, "nodeIds": p.nodes })).into_response()
}

/// DELETE /api/nodes/:id/queued — cancel that node's QUEUED (not running)
/// jobs. CAP-EXEMPT requeue by design: the entries go back to pending with
/// their saved decision INTACT (fast-path re-dispatch to another node) and
/// requeue_count untouched — this is a user reroute, not a failed encode.
async fn node_cancel_queued(State(store): State<Store>, UrlPath(id): UrlPath<String>) -> Response {
    let queued: Vec<(String, Option<String>)> = {
        let s = store.lock().unwrap_or_else(|p| p.into_inner());
        s.jobs
            .values()
            .filter(|j| j.status == "queued" && j.node_id.as_deref() == Some(&id))
            .map(|j| (j.id.clone(), j.lib_path.clone()))
            .collect()
    };
    if queued.is_empty() {
        return Json(json!({ "ok": true, "cancelled": 0 })).into_response();
    }
    {
        let mut s = store.lock().unwrap_or_else(|p| p.into_inner());
        for (jid, lib_path) in &queued {
            if let Some(j) = s.jobs.get_mut(jid) {
                j.status = "cancelled".into();
                j.error = Some("user cancel — worker queue cleared".into());
                j.finished_at = Some(now_ms());
            }
            if let Some(lp) = lib_path {
                s.update_library_entry(lp, |e| {
                    if e.status == "queued" {
                        e.status = "pending".into();
                        // decision + requeue_count untouched on purpose.
                    }
                });
            }
        }
    }
    persist_catalog(&store);
    // Re-dispatch the freed entries to other (non-paused) workers NOW —
    // don't make the user wait for the next auto-scan.
    sweep_redispatch(&store, queued.len().max(1)).await;
    eprintln!("[queue] cancelled {} queued jobs of node {}", queued.len(), id);
    Json(json!({ "ok": true, "cancelled": queued.len() })).into_response()
}

// ── fail quarantine (보관함 tab) ────────────────────────────────
/// Resolve + confine a user-supplied fail-dir-relative path to inside the
/// fail folder (canonicalized, no `..` escapes, must be a file).
fn confined_fail_file(rel: &str) -> Option<(PathBuf, PathBuf)> {
    let cfg = load_lib_cfg();
    let root = PathBuf::from(
        cfg.fail_dir
            .clone()
            .filter(|p| !p.trim().is_empty())?,
    );
    let canon_root = root.canonicalize().ok()?;
    let canon = canon_root.join(rel).canonicalize().ok()?;
    if !canon.starts_with(&canon_root) || canon.is_dir() {
        return None;
    }
    Some((canon_root, canon))
}

/// GET /api/failures — list everything quarantined under the fail folder
/// (files that carry a `.ctfail.json` sidecar).
async fn failures_get(State(_store): State<Store>) -> impl IntoResponse {
    let cfg = load_lib_cfg();
    let base = cfg.fail_dir.clone().filter(|p| !p.trim().is_empty());
    // The walk runs on a blocking thread: the fail dir lives on a NAS share
    // and under a disk stall the sync read_dir pinned tokio worker threads —
    // with a 4-CPU cgroup, a few such requests wedged the whole HTTP server
    // (observed 2026-10-26: all 4 workers parked, listener silent).
    let mut items: Vec<FailItem> = match &base {
        Some(b) => {
            let root = PathBuf::from(b.clone());
            let items = tokio::task::spawn_blocking(move || {
                let mut items: Vec<FailItem> = Vec::new();
                fn walk(dir: &std::path::Path, rel: &std::path::Path, items: &mut Vec<FailItem>) {
        let rd = match std::fs::read_dir(dir) {
            Ok(r) => r,
            Err(_) => return,
        };
        for ent in rd.flatten() {
            let name = ent.file_name().to_string_lossy().to_string();
            let p = ent.path();
            if name.ends_with(".ctfail.json") {
                continue;
            }
            let r = rel.join(&name);
            if p.is_dir() {
                walk(&p, &r, items);
            } else if p.with_file_name(format!("{name}.ctfail.json")).is_file() {
                let meta = p.metadata();
                let s = std::fs::read_to_string(
                    p.with_file_name(format!("{name}.ctfail.json")),
                )
                .ok()
                .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok());
                items.push(FailItem {
                    path: r.to_string_lossy().to_string(),
                    library: r
                        .components()
                        .next()
                        .map(|c| c.as_os_str().to_string_lossy().to_string())
                        .unwrap_or_default(),
                    name: name.clone(),
                    size: meta.as_ref().map(|m| m.len()).unwrap_or(0),
                    mtime: meta
                        .ok()
                        .and_then(|m| m.modified().ok())
                        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                        .map(|d| d.as_millis() as i64)
                        .unwrap_or(0),
                    original_path: s
                        .as_ref()
                        .and_then(|v| v.get("originalPath").and_then(|x| x.as_str()))
                        .map(|x| x.to_string()),
                    reason: s
                        .as_ref()
                        .and_then(|v| v.get("reason").and_then(|x| x.as_str()))
                        .map(|x| x.to_string()),
                    moved_at: s
                        .as_ref()
                        .and_then(|v| v.get("movedAt").and_then(|x| x.as_i64())),
                });
            }
        }
    }
                if root.is_dir() {
                    walk(&root, std::path::Path::new(""), &mut items);
                }
                items
            })
            .await
            .unwrap_or_default();
            items
        }
        None => Vec::new(),
    };
    items.sort_by(|a, b| a.path.cmp(&b.path));
    Json(json!({ "failDir": base, "items": items }))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct FailReq {
    path: String,
}

/// POST /api/failures/restore — move the quarantined file back to its
/// original path (sidecar) and re-arm the matching catalog entry (pending)
/// so the next scan re-queues it.
async fn failure_restore(State(store): State<Store>, Json(req): Json<FailReq>) -> Response {
    let (_root, file) = match confined_fail_file(&req.path) {
        Some(x) => x,
        None => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": "fail folder 안의 파일 경로를 지정하세요" })),
            )
                .into_response();
        }
    };
    let sidecar = file.with_file_name(format!(
        "{}.ctfail.json",
        file.file_name().and_then(|x| x.to_str()).unwrap_or("file")
    ));
    let s: Option<serde_json::Value> = std::fs::read_to_string(&sidecar)
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok());
    let orig = s
        .as_ref()
        .and_then(|v| v.get("originalPath").and_then(|x| x.as_str()))
        .map(PathBuf::from);
    let orig = match orig {
        Some(p) if p.is_file() => {
            return (
                StatusCode::CONFLICT,
                Json(json!({ "error": format!("원본 경로에 이미 파일이 있습니다: {}", p.display()) })),
            )
                .into_response();
        }
        Some(p) => p,
        None => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": "원본 경로가 기록된 sidecar가 없습니다" })),
            )
                .into_response();
        }
    };
    if let Some(parent) = orig.parent() {
        if let Err(e) = std::fs::create_dir_all(parent) {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": format!("원본 폴더 생성 실패: {e}") })),
            )
                .into_response();
        }
    }
    let moved = std::fs::rename(&file, &orig).is_ok()
        || {
            let ok = std::fs::copy(&file, &orig).is_ok() && std::fs::remove_file(&file).is_ok();
            ok
        };
    if !moved {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": "원본 경로로 복원 이동 실패" })),
        )
            .into_response();
    }
    let _ = std::fs::remove_file(&sidecar);
    // Re-arm the catalog entry whose source is this path → pending.
    // (inline the path resolution — resolve_lib_source would re-lock the
    // store we already hold.)
    {
        let mut s = store.lock().unwrap_or_else(|p| p.into_inner());
        let cfg = load_lib_cfg();
        let root = s.storage_root().to_string();
        let resolve = |key: &str| -> Option<PathBuf> {
            if let Some((fid, rel)) = key.split_once('/') {
                if let Some(f) = cfg.folders.iter().find(|f| f.id == fid) {
                    let p = PathBuf::from(f.path.clone()).join(rel);
                    if p.is_file() {
                        return Some(p);
                    }
                }
            }
            let p = PathBuf::from(&root).join(key);
            if p.is_file() {
                Some(p)
            } else {
                None
            }
        };
        for e in s.library.values_mut() {
            if resolve(&e.key()) == Some(orig.clone()) {
                e.status = "pending".into();
                e.error = None;
            }
        }
    }
    persist_catalog(&store);
    Json(json!({ "ok": true, "originalPath": orig.to_string_lossy().to_string() }))
        .into_response()
}

/// POST /api/failures/delete — delete the quarantined file + sidecar.
/// Catalog entries stay (status "failed") — the 보관함 list is disk-driven.
async fn failure_delete(State(store): State<Store>, Json(req): Json<FailReq>) -> Response {
    let (root, file) = match confined_fail_file(&req.path) {
        Some(x) => x,
        None => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": "fail folder 안의 파일 경로를 지정하세요" })),
            )
                .into_response();
        }
    };
    let sidecar = file.with_file_name(format!(
        "{}.ctfail.json",
        file.file_name().and_then(|x| x.to_str()).unwrap_or("file")
    ));
    if std::fs::remove_file(&file).is_err() && std::fs::remove_file(&sidecar).is_err() {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "파일을 찾을 수 없습니다" })),
        )
            .into_response();
    }
    let _ = std::fs::remove_file(&sidecar);
    // Best-effort: prune the now-empty library dir (never the fail root).
    let mut up = file.parent().map(|p| p.to_path_buf());
    while let Some(d) = up {
        if d == root {
            break;
        }
        if std::fs::read_dir(&d).map(|mut r| r.next().is_none()).unwrap_or(false) {
            let _ = std::fs::remove_dir(&d);
            up = d.parent().map(|p| p.to_path_buf());
        } else {
            break;
        }
    }
    let _ = store; // (catalog untouched — entries remain as "failed")
    Json(json!({ "ok": true })).into_response()
}

/// Concrete HW encoder for `family` on `node` satisfying the `accel`
/// constraint — a specific backend ("nvenc", "videotoolbox", "vaapi", …) or
/// a device class ("gpu"/"cpu"). `None` constraint = best HW encoder for the
/// family overall. Returns `None` when no HW encoder fits.
/// Accel devices the node is ALLOWED to use as a worker (dashboard gear
/// setting `enabledBackends`; `None` = never configured = everything enabled,
/// `Some([])` = no HW workers at all).
fn usable_accels(node: &Node) -> Vec<Accel> {
    match &node.enabled_backends {
        None => node.accels.clone(),
        Some(list) => node
            .accels
            .iter()
            .filter(|a| list.iter().any(|b| *b == a.backend))
            .cloned()
            .collect(),
    }
}

/// Flat HW-encoder list restricted to the node's enabled backends.
fn usable_hw_encoders(node: &Node) -> Vec<String> {
    let mut v = Vec::new();
    for a in usable_accels(node) {
        for e in a.encoders {
            if !v.contains(&e) {
                v.push(e);
            }
        }
    }
    v
}

fn node_accel_encoder(node: &Node, family: &str, accel: Option<&str>) -> Option<String> {
    let accel = accel.map(|a| a.to_lowercase());
    if let Some(a) = accel {
        let is_class = a == "gpu" || a == "cpu";
        for acc in &usable_accels(node) {
            let ok = if is_class {
                acc.kind == a
            } else if a == "vt" {
                acc.backend.contains("video") || acc.backend == "vt"
            } else {
                acc.backend == a
            };
            if ok {
                if let Some(enc) = best_hw_encoder(&acc.encoders, family) {
                    return Some(enc);
                }
            }
        }
        return None;
    }
    best_hw_encoder(&usable_hw_encoders(node), family)
}

/// Match one choice against a node's accels and return the concrete encoder
/// AND the physical device it lives on. When the same backend exists on
/// several devices (a two-GPU box: nvenc on GPU #0 AND GPU #1), the device
/// with the FEWEST active jobs wins — `dev_load` maps device index -> count
/// of this node's queued/dispatched/running jobs already pinned there.
fn node_accel_encoder_dev(
    node: &Node,
    family: &str,
    accel: Option<&str>,
    dev_load: &std::collections::HashMap<u32, u32>,
) -> Option<(String, u32)> {
    let accel = accel.map(|a| a.to_lowercase());
    if let Some(a) = accel {
        let is_class = a == "gpu" || a == "cpu";
        let mut best: Option<(u32, (u32, String))> = None; // (load, (device, enc))
        for acc in &usable_accels(node) {
            let ok = if is_class {
                acc.kind == a
            } else if a == "vt" {
                acc.backend.contains("video") || acc.backend == "vt"
            } else {
                acc.backend == a
            };
            if !ok {
                continue;
            }
            if let Some(enc) = best_hw_encoder(&acc.encoders, family) {
                let load = dev_load.get(&acc.device).copied().unwrap_or(0);
                match &best {
                    None => best = Some((load, (acc.device, enc))),
                    Some((bl, b)) => {
                        if load < *bl || (load == *bl && acc.device < b.0) {
                            best = Some((load, (acc.device, enc)));
                        }
                    }
                }
            }
        }
        return best.map(|(_, (d, e))| (e, d));
    }
    // No accel constraint: any device with a working encoder for the family.
    let mut best: Option<(u32, (u32, String))> = None;
    for acc in &usable_accels(node) {
        if let Some(enc) = best_hw_encoder(&acc.encoders, family) {
            let load = dev_load.get(&acc.device).copied().unwrap_or(0);
            match &best {
                None => best = Some((load, (acc.device, enc))),
                Some((bl, b)) => {
                    if load < *bl || (load == *bl && acc.device < b.0) {
                        best = Some((load, (acc.device, enc)));
                    }
                }
            }
        }
    }
    best.map(|(_, (d, e))| (e, d))
}

/// For a known concrete encoder (legacy single-codec dispatch), pick the
/// least-loaded device that can run it. None when the encoder is software.
fn pick_device_for_encoder(
    node: &Node,
    encoder: &str,
    dev_load: &std::collections::HashMap<u32, u32>,
) -> Option<u32> {
    if !is_hw_encoder(encoder) {
        return None;
    }
    let mut best: Option<(u32, u32)> = None; // (load, device)
    for acc in &usable_accels(node) {
        if acc.encoders.iter().any(|e| e == encoder) {
            let load = dev_load.get(&acc.device).copied().unwrap_or(0);
            match &best {
                None => best = Some((load, acc.device)),
                Some((bl, bd)) => {
                    if load < *bl || (load == *bl && acc.device < *bd) {
                        best = Some((load, acc.device));
                    }
                }
            }
        }
    }
    best.map(|(_, d)| d)
}

/// Active jobs on ONE node, grouped by the pinned GPU device — the load map
/// for multi-GPU spreading on that box.
fn active_jobs_by_node_dev(
    store: &Store,
    prefix: Option<&str>,
    node_id: &str,
) -> std::collections::HashMap<u32, u32> {
    let s = store.lock().unwrap_or_else(|p| p.into_inner());
    let mut m: std::collections::HashMap<u32, u32> = std::collections::HashMap::new();
    for j in s.jobs.values() {
        // Encode jobs only (health checks pin no GPU and use their own slots).
        if j.kind == "encode"
            && matches!(j.status.as_str(), "queued" | "dispatched" | "running")
            && j.node_id.as_deref() == Some(node_id)
        {
            if let Some(p) = prefix {
                match &j.lib_path {
                    Some(lp) if lp.starts_with(p) => {}
                    _ => continue,
                }
            }
            if let Some(d) = j.gpu_device {
                *m.entry(d).or_insert(0) += 1;
            }
        }
    }
    m
}

/// Walk an encoder-preference list on ONE node: the first choice the node can
/// run (HW) wins. Returns (choice index, concrete encoder, accelerated,
/// pinned GPU device — None for software). When no choice is HW-satisfiable
/// the first choice runs on a software encoder — unless this node has
/// software fallback disabled, in which case None (the node is not eligible
/// for this job at all).
fn resolve_choices_on_node(
    node: &Node,
    choices: &[TargetChoice],
    dev_load: &std::collections::HashMap<u32, u32>,
) -> Option<(usize, String, bool, Option<u32>)> {
    if choices.is_empty() {
        return (if node.allow_software {
            Some((0, "libx264".into(), false, None))
        } else {
            None
        });
    }
    for (i, ch) in choices.iter().enumerate() {
        let fam = codec_family(ch.video_codec.as_deref().unwrap_or("h264"));
        if let Some((enc, dev)) = node_accel_encoder_dev(node, &fam, ch.accel.as_deref(), dev_load) {
            return Some((i, enc, true, Some(dev)));
        }
    }
    if !node.allow_software {
        return None;
    }
    let fam = codec_family(choices[0].video_codec.as_deref().unwrap_or("h264"));
    let sw = family_default_encoder(&fam)
        .map(|s| s.to_string())
        .unwrap_or_else(|| choices[0].video_codec.clone().unwrap_or_else(|| "libx264".into()));
    Some((0, sw, false, None))
}

/// Active (queued/dispatched/running) jobs per node id — used to spread a
/// batch of files over the capable nodes. When `prefix` is given (a folder
/// key), only that folder's jobs count — one folder's batch must not crowd
/// the others off a node.
fn active_jobs_by_node(store: &Store, prefix: Option<&str>) -> std::collections::HashMap<String, u32> {
    let s = store.lock().unwrap_or_else(|p| p.into_inner());
    let mut m: std::collections::HashMap<String, u32> = std::collections::HashMap::new();
    for j in s.jobs.values() {
        // Encode jobs only — health checks run on the node's own
        // healthWorkers slots and must not count against the encode load.
        if j.kind == "encode" && matches!(j.status.as_str(), "queued" | "dispatched" | "running") {
            if let Some(nid) = &j.node_id {
                if let Some(p) = prefix {
                    match &j.lib_path {
                        Some(lp) if lp.starts_with(p) => {}
                        _ => continue,
                    }
                }
                *m.entry(nid.clone()).or_insert(0) += 1;
            }
        }
    }
    m
}

/// Resolve node + concrete encoder + effective target params for a target
/// carrying an encoder-preference list. Among ONLINE nodes able to run at
/// least one choice (HW), the LEAST BUSY one wins (load counts only THIS
/// folder's jobs), ties going to the node that fits the EARLIEST choice —
/// so a batch spreads over every capable node while the primary codec stays
/// primary. When no node can run any choice in HW, the least-busy online
/// node takes the first choice on software.
async fn resolve_choice_dispatch(
    store: &Store,
    t: &TargetCfg,
    folder_key: Option<&str>,
    hw_only: bool,
) -> Option<(String, String, String, bool, Option<u32>, TargetCfg)> {
    let c = store.lock().unwrap_or_else(|p| p.into_inner()).redis();
    let online = pause_filter(list_nodes_redis(c, "online", None, None).await, store);
    if online.is_empty() {
        return None;
    }
    // cap[i] = index of the earliest choice node i can run (HW).
    let caps: Vec<Option<usize>> = online
        .iter()
        .map(|n| {
            t.choices.iter().position(|ch| {
                let fam = codec_family(ch.video_codec.as_deref().unwrap_or("h264"));
                node_accel_encoder(n, &fam, ch.accel.as_deref()).is_some()
            })
        })
        .collect();
    let prefix = folder_key.map(|k| format!("{k}/"));
    let counts = active_jobs_by_node(store, prefix.as_deref());
    // Node CAPACITY counts ALL folders (a node running at its max is full,
    // whatever the folder is); the balance load (counts) is folder-scoped.
    let overall = active_jobs_by_node(store, None);
    let free = |n: &Node| overall.get(&n.id).copied().unwrap_or(0) < n.max_jobs;
    let hw_idx: Box<[usize]> = (0..online.len())
        .filter(|i| caps[*i].is_some() && free(&online[*i]))
        .collect::<Vec<_>>()
        .into_boxed_slice();
    let sw_idx: Box<[usize]> = (0..online.len())
        .filter(|i| online[*i].allow_software && free(&online[*i]))
        .collect::<Vec<_>>()
        .into_boxed_slice();
    // No HW fit on a free node: software fallback on a free node that
    // allows it — unless this encode is HW-only, in which case the file
    // is never sent to a node that can't do it in hardware (it waits for
    // a capable node; the dispatch layer turns that into a visible error
    // rather than a silent SW encode).
    let pool: &[usize] = if !hw_idx.is_empty() {
        &hw_idx
    } else if hw_only {
        return None;
    } else if !sw_idx.is_empty() {
        &sw_idx
    } else {
        return None;
    };
    // (load, earliest-choice-index) — lowest wins; list order breaks the rest.
    let mut best = pool[0];
    for &i in &pool[1..] {
        let cur = (
            counts.get(&online[i].id).copied().unwrap_or(0),
            caps[i].unwrap_or(usize::MAX),
        );
        let bst = (
            counts.get(&online[best].id).copied().unwrap_or(0),
            caps[best].unwrap_or(usize::MAX),
        );
        if cur < bst {
            best = i;
        }
    }
    let node = online[best].clone();
    // Multi-GPU: pin the encode to the LEAST LOADED physical device on this
    // node (two nvenc GPUs -> job 1 on #0, job 2 on #1, job 3 back on #0…).
    let prefix_dev = folder_key.map(|k| format!("{k}/"));
    let dev_load = active_jobs_by_node_dev(store, prefix_dev.as_deref(), &node.id);
    let (ci, effective, accelerated, gpu_device) =
        match resolve_choices_on_node(&node, &t.choices, &dev_load) {
            Some(r) => r,
            None => return None,
        };
    let ch = &t.choices[ci];
    // Choice fields override target-level defaults (container/mode/crf are
    // usually set once at the target; per-choice codec+accel differ).
    let eff = TargetCfg {
        video_codec: ch.video_codec.clone().or_else(|| t.video_codec.clone()),
        audio_codec: ch.audio_codec.clone().or_else(|| t.audio_codec.clone()),
        container: ch.container.clone().or_else(|| t.container.clone()),
        mode: ch.mode.clone().or_else(|| t.mode.clone()),
        crf: ch.crf.or(t.crf),
        bitrate_pct: ch.bitrate_pct.or(t.bitrate_pct),
        choices: Vec::new(),
        verify_output: t.verify_output,
        replace_original: t.replace_original,
    };
    let node_name = node.display().to_string();
    Some((node.id, node_name, effective, accelerated, gpu_device, eff))
}

/// Cap on how many jobs may sit in the queue (queued + dispatched +
/// running) at once. The scan and the re-dispatch sweep only top the queue
/// up to this many — with a big library one scan would otherwise dump
/// hundreds of files onto the nodes at once; the cap keeps the queue a
/// steady ~10 deep, draining and refilling as nodes finish work.
/// (Env override: CT_MAX_QUEUED.)
fn max_queued() -> usize {
    std::env::var("CT_MAX_QUEUED")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(10)
        .max(1)
}

/// Jobs currently occupying the queue (not finished, not cancelled).
fn active_job_count(store: &Store) -> usize {
    // No-clone count (list() clones+sorts the whole map — this runs on every
    // job completion, a few times per sweep on a busy node). Health-check
    // jobs are EXCLUDED: they run on the node's own health slots (never an
    // encode slot) and must not eat the encode queue cap.
    store
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .jobs
        .values()
        .filter(|j| j.kind == "encode" && matches!(j.status.as_str(), "queued" | "dispatched" | "running"))
        .count()
}

/// Queue one library entry for re-encoding on a node with the given target
/// (folder default or a logic block's). The node pulls the source via
/// node_fetch_file; the finished file is moved back next to the source
/// (node_result), then the post-encode plan runs (verify/replace/…).
///
/// Ok(true)  = job queued
/// Ok(false) = nothing can take it right now (no free node / all busy) —
///             the entry stays pending, a rescan retries it
/// Err(msg)  = a semantic problem the user should see (e.g. hwOnly encode
///             but no online node has a hardware encoder for it)
async fn dispatch_lib_job(
    store: &Store,
    e: &LibraryEntry,
    t: &TargetCfg,
    post: &[PostOp],
    hw_only: bool,
) -> Result<bool, String> {
    let key = e.key();
    if resolve_lib_source(&key, store).is_none() {
        return Ok(false);
    }
    // Duplicate guard: a queued/running ENCODE job for this exact source
    // means the encode is already in flight (requeue fired while the first
    // run is active, two scans raced, ...). Queueing a second job would
    // write the same deterministic output path twice and muddle results —
    // treat it as "busy" so the entry stays pending and a later rescan
    // retries it. (kind="health" jobs share input_file — that is the
    // in-flight pre-check, not a duplicate encode.)
    if store
        .lock().unwrap_or_else(|p| p.into_inner())
        .jobs
        .values()
        .any(|j| j.kind == "encode" && j.input_file == key && (j.status == "queued" || j.status == "running"))
    {
        return Ok(false);
    }
    // Resolve (node, concrete encoder, effective target params).
    // Encoder-preference list -> capability-based least-busy node; single
    // codec -> legacy first-node-with-that-family.
    let eff_owned: Option<TargetCfg>;
    let (node_id, node_name, effective, accelerated, gpu_device, eff): (String, String, String, bool, Option<u32>, &TargetCfg) =
        if t.choices.is_empty() {
            let vcodec = t
                .video_codec
                .clone()
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "h264".into());
            let family = codec_family(&vcodec);
            let node = {
                let c = store.lock().unwrap_or_else(|p| p.into_inner()).redis();
                let online = pause_filter(list_nodes_redis(c, "online", None, None).await, store);
                let counts = active_jobs_by_node(store, None);
                let idx = if hw_only {
                    // HW-only: prefer a FREE node with the family in
                    // hardware. Nothing capable online at all -> error;
                    // capable but busy -> still queue on the LEAST-LOADED
                    // capable node: the node enforces its own max_jobs, so
                    // the job waits its turn instead of the entry bouncing
                    // back to pending for the next scan (which would
                    // trickle a big AV1 queue at "2 files per scan").
                    let any_capable = online
                        .iter()
                        .any(|n| usable_hw_encoders(n).iter().any(|h| codec_family(h) == family));
                    if !any_capable {
                        let names: Vec<String> =
                            online.iter().map(|n| n.display().to_string()).collect();
                        return Err(format!(
                            "HW only: no online node has a hardware {family} encoder (online: {}). Turn HW-only off for a software fallback, or use a codec the nodes can accelerate in hardware",
                            if names.is_empty() { "none".to_string() } else { names.join(", ") }
                        ));
                    }
                    let load = |n: &Node| counts.get(&n.id).copied().unwrap_or(0);
                    online
                        .iter()
                        .position(|n| {
                            load(n) < n.max_jobs
                                && usable_hw_encoders(n).iter().any(|h| codec_family(h) == family)
                        })
                        .or_else(|| {
                            online
                                .iter()
                                .enumerate()
                                .filter(|(_, n)| {
                                    usable_hw_encoders(n)
                                        .iter()
                                        .any(|h| codec_family(h) == family)
                                })
                                .min_by_key(|(_, n)| load(n))
                                .map(|(i, _)| i)
                        })
                } else {
                    pick_node_idx(&online, &counts, &family)
                };
                match idx {
                    Some(i) => online[i].clone(),
                    None => return Ok(false),
                }
            };
            let (effective, accelerated) = resolve_video_codec(&vcodec, &usable_hw_encoders(&node));
            if hw_only && !accelerated {
                return Err(format!(
                    "HW only: node {} has no hardware {family} encoder",
                    node.display()
                ));
            }
            let fk = e.folder.as_deref().map(|k| format!("{k}/"));
            let dev_load = active_jobs_by_node_dev(store, fk.as_deref(), &node.id);
            let gpu_device = pick_device_for_encoder(&node, &effective, &dev_load);
            eff_owned = None;
            let node_name = node.display().to_string();
            (node.id, node_name, effective, accelerated, gpu_device, t)
        } else {
            // hwOnly + no online node with HW for ANY choice -> a visible
            // error (a capable-but-busy pool still waits: Ok(false)).
            if hw_only {
                let c = store.lock().unwrap_or_else(|p| p.into_inner()).redis();
                let online = pause_filter(list_nodes_redis(c, "online", None, None).await, store);
                let any_hw = online.iter().any(|n| {
                    t.choices.iter().any(|ch| {
                        let fam = codec_family(ch.video_codec.as_deref().unwrap_or("h264"));
                        node_accel_encoder(n, &fam, ch.accel.as_deref()).is_some()
                    })
                });
                if !any_hw {
                    let cnames: Vec<String> = online
                        .iter()
                        .map(|n| n.display().to_string())
                        .collect();
                    let codecs: Vec<String> = t
                        .choices
                        .iter()
                        .map(|ch| codec_family(ch.video_codec.as_deref().unwrap_or("h264")))
                        .collect();
                    return Err(format!(
                        "HW only: no online node can hardware-encode {} (online: {}). Turn HW-only off for a software fallback, or pick a codec the nodes support in hardware",
                        codecs.join("/"),
                        if cnames.is_empty() { "none".to_string() } else { cnames.join(", ") }
                    ));
                }
            }
            let (node_id, node_name, effective, accelerated, gpu_device, eff) =
                match resolve_choice_dispatch(store, t, e.folder.as_deref(), hw_only).await {
                    Some(r) => r,
                    None => return Ok(false),
                };
            eff_owned = Some(eff);
            (
                node_id,
                node_name,
                effective,
                accelerated,
                gpu_device,
                eff_owned.as_ref().unwrap(),
            )
        };
    let vcodec = eff
        .video_codec
        .clone()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "h264".into());
    let acodec = eff
        .audio_codec
        .clone()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "aac".into());
    let container = safe_container(
        eff
            .container
            .clone()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "mp4".into())
            .as_str(),
    );
    let out_name = format!(
        "{}_{}_{}.{}",
        safe_base(&e.path),
        effective.replace("lib", "").replace('-', "_"),
        container,
        container
    );
    let pct_mode = eff.mode.as_deref().unwrap_or("pct") == "pct";
    let (crf, video_bitrate, bitrate_pct) = if pct_mode {
        let pct = eff.bitrate_pct.unwrap_or(70).clamp(10, 100);
        (None, target_kbps(e.video_bit_rate, Some(pct)), Some(pct))
    } else {
        (eff.crf, None, None)
    };
    // Local fast path: a node on the SAME filesystem (e.g. a node container
    // on this NAS) can read the source and stage its output without any
    // network transfer — the Job carries the host-absolute paths and the
    // node checks whether they exist on its side.
    let local_input = resolve_lib_source(&key, store)
        .map(|p| p.to_string_lossy().to_string());
    let job = Job {
        id: uuid::Uuid::new_v4().to_string(),
        input_file: key.clone(),
        output_file: out_name,
        video_codec: vcodec,
        effective_video_codec: effective,
        audio_codec: acodec,
        container,
        crf,
        video_bitrate,
        bitrate_pct,
        source_bit_rate: e.video_bit_rate,
        status: "queued".into(),
        progress: 0.0,
        created_at: now_ms(),
        started_at: None,
        dispatched_at: None,
        finished_at: None,
        error: None,
        input_size: Some(e.size),
        output_size: None,
        node_id: Some(node_id),
        executed_by: node_name,
        accelerated,
        lib_path: Some(key),
        gpu_device,
        post: post.to_vec(),
        local_input,
        local_output: Some(outputs_dir().to_string_lossy().to_string()),
        kind: "encode".into(),
        health_windows: None,
        healthy: None,
    };
    store.lock().unwrap_or_else(|p| p.into_inner()).insert(job);
    Ok(true)
}

/// Resolve a plugin `field` name to (numeric, text) for the entry.
fn field_value(
    f: &str,
    e: &LibraryEntry,
) -> (Option<f64>, Option<String>) {
    // Frontend aliases → canonical names (keeps old saved logics and the
    // richer UI both working).
    let f = match f {
        "size_mb" | "sizeMB" => "size",
        "duration_s" | "durationS" => "duration",
        "video_bit_rate" | "video_bitrate" => "bitrate",
        "pixel_fmt" | "pixelFmt" => "pixFmt",
        "audio_bitrate" | "audio_bit_rate" => "audio_bitrate",
        _ => f,
    };
    match f {
        "duration" => (e.duration, None),
        "size" => (Some(e.size as f64 / 1_048_576.0), None),
        "bitrate" => (e.video_bit_rate.map(|b| b as f64 / 1_000_000.0), None),
        "audio_bitrate" => (e.audio_bit_rate.map(|b| b as f64 / 1_000_000.0), None),
        "height" => (e.height.map(|h| h as f64), None),
        "width" => (e.width.map(|w| w as f64), None),
        "fps" => (e.fps, None),
        "name" => (None, Some(e.name.clone())),
        "codec" => (
            None,
            Some(
                e.video_codec
                    .as_deref()
                    .map(codec_family)
                    .unwrap_or_else(|| "other".into()),
            ),
        ),
        "container" => (None, e.container.clone()),
        "pixFmt" => (None, e.pix_fmt.clone()),
        _ => (None, None),
    }
}

/// Compare a plugin `field` value against the condition's op/threshold.
fn field_cmp(c: &Condition, e: &LibraryEntry) -> bool {
    let f = c.field.as_deref().unwrap_or("");
    let op = c.op.as_deref().unwrap_or("gt");
    let (num, txt) = field_value(f, e);
    match op {
        "gt" | "gte" | "lt" | "lte" => {
            let v = c.value.unwrap_or(f64::INFINITY);
            match num {
                Some(x) if !x.is_nan() => match op {
                    "gt" => x > v,
                    "gte" => x >= v,
                    "lt" => x < v,
                    "lte" => x <= v,
                    _ => false,
                },
                _ => false,
            }
        }
        _ => {
            // Text operators (eq/neq/contains/startsWith/endsWith) —
            // case-insensitive. Numeric fields fall back to their decimal
            // form so "eq 1080" also works on height.
            let hay = txt
                .or_else(|| num.map(|x| x.to_string()))
                .map(|s| s.to_lowercase())
                .unwrap_or_default();
            let pat = c
                .pattern
                .clone()
                .unwrap_or_default()
                .to_lowercase();
            match op {
                "eq" => !hay.is_empty() && hay == pat,
                "neq" => hay != pat,
                "contains" => !pat.is_empty() && hay.contains(&pat),
                "startsWith" => !pat.is_empty() && hay.starts_with(&pat),
                "endsWith" => !pat.is_empty() && hay.ends_with(&pat),
                _ => false,
            }
        }
    }
}

/// Build the env for a plugin command (clean env + explicit vars — the
/// command only ever sees what it is documented to get, plus PATH so
/// normal tools resolve).
fn cmd_env(e: &LibraryEntry, file: Option<&str>) -> Vec<(String, String)> {
    let mut v: Vec<(String, String)> = Vec::new();
    let put = |v: &mut Vec<(String, String)>, k: &str, s: String| {
        if !s.is_empty() {
            v.push((k.into(), s));
        }
    };
    if let Some(f) = file {
        let p = std::path::Path::new(f);
        put(&mut v, "CT_FILE", f.to_string());
        put(&mut v, "CT_NAME", e.name.clone());
        put(
            &mut v,
            "CT_DIR",
            p.parent().map(|d| d.to_string_lossy().into_owned()).unwrap_or_default(),
        );
    }
    put(&mut v, "CT_SIZE_MB", (e.size as f64 / 1_048_576.0).to_string());
    put(&mut v, "CT_DURATION_S", e.duration.map(|d| d.to_string()).unwrap_or_default());
    put(&mut v, "CT_CODEC", e.video_codec.clone().unwrap_or_default());
    put(&mut v, "CT_WIDTH", e.width.map(|w| w.to_string()).unwrap_or_default());
    put(&mut v, "CT_HEIGHT", e.height.map(|h| h.to_string()).unwrap_or_default());
    put(&mut v, "CT_FPS", e.fps.map(|x| x.to_string()).unwrap_or_default());
    if let Some(b) = e.video_bit_rate {
        put(&mut v, "CT_BITRATE_MBPS", (b as f64 / 1_000_000.0).to_string());
    }
    put(&mut v, "CT_CONTAINER", e.container.clone().unwrap_or_default());
    put(&mut v, "CT_PIXFMT", e.pix_fmt.clone().unwrap_or_default());
    if let Ok(path) = std::env::var("PATH") {
        v.push(("PATH".into(), path));
    }
    v
}

/// Run a plugin command with a timeout. Returns Ok(success) or
/// Err(reason) — callers decide whether a failure is fatal.
/// Global cap on concurrent external shell spawns from the server (per-file
/// plugin `cmd` conditions and actions). Probe (3) and health decode
/// (CT_HEALTH_WORKERS) already have their own bounds; without this, a
/// 4000-file scan with a cmd condition could fork a matching storm of
/// shell children.
fn cmd_sem() -> &'static tokio::sync::Semaphore {
    static SEM: std::sync::OnceLock<tokio::sync::Semaphore> = std::sync::OnceLock::new();
    SEM.get_or_init(|| tokio::sync::Semaphore::new(4))
}

async fn run_cmd(cmd: &str, timeout_s: u32, env: Vec<(String, String)>) -> Result<bool, String> {
    let _g = cmd_sem().acquire().await.expect("cmd sem");
    let secs = timeout_s.clamp(1, 300).max(1) as u64;
    let mut c = tokio::process::Command::new("sh");
    c.arg("-c").arg(cmd).env_clear();
    for (k, val) in env {
        c.env(k, val);
    }
    c.kill_on_drop(true);
    match tokio::time::timeout(std::time::Duration::from_secs(secs), c.output()).await {
        Ok(Ok(o)) => Ok(o.status.success()),
        Ok(Err(err)) => Err(format!("spawn: {err}")),
        Err(_) => Err(format!("timeout after {secs}s")),
    }
}

/// Does a block condition match a newly found library entry?
/// `health` maps catalog key → source-file health (ffprobe: video stream +
/// positive duration). Only consulted by the `srcHealth` condition; the map
/// is built (awaited, non-blocking) by the caller when a graph uses it.
/// Async because the `cmd` plugin condition runs a (timeout-bounded)
/// shell command.
async fn cond_matches(
    c: &Condition,
    e: &LibraryEntry,
    online: &[Node],
    health: &std::collections::HashMap<String, bool>,
) -> bool {
    let size_mb = e.size as f64 / 1_048_576.0;
    let br_mbps = e.video_bit_rate.map(|b| b as f64 / 1_000_000.0);
    match c.kind.as_str() {
        "always" => true,
        // Source file must probe as playable video. Unchecked/missing →
        // treated as UNHEALTHY (✗ branch) so a probe hiccup never sends a
        // possibly corrupt source to the encoder.
        "srcHealth" => health.get(&e.key()).copied().unwrap_or(false),
        // Multi-select source-codec filter: normalize BOTH sides to a
        // family (codec_family) so encoder ids (libx264, libsvtav1) and
        // probed names (h264, av1) compare equal. Legacy single `codec`
        // is merged in; an empty selection means ANY codec.
        "srcCodec" => {
            let mut sel: Vec<String> = c.codecs.clone();
            if let Some(one) = c.codec.clone() {
                sel.push(one);
            }
            if sel.is_empty() {
                return true;
            }
            let efam = e
                .video_codec
                .as_deref()
                .map(codec_family)
                .unwrap_or_else(|| "other".into());
            sel.iter().any(|s| codec_family(s) == efam)
        }
        "sizeGt" => size_mb > c.value.unwrap_or(f64::INFINITY),
        "sizeLt" => size_mb < c.value.unwrap_or(f64::INFINITY),
        // Height (세로) >= value: 720 (HD), 1080 (FHD), 1440 (QHD), 2160 (4K).
        "heightGte" => {
            e.height.map_or(false, |h| (h as f64) >= c.value.unwrap_or(f64::INFINITY))
        }
        "bitrateGt" => br_mbps.unwrap_or(f64::NEG_INFINITY) > c.value.unwrap_or(f64::INFINITY),
        "bitrateLt" => br_mbps.unwrap_or(f64::INFINITY) < c.value.unwrap_or(f64::INFINITY),
        "nodeHasHw" => online.iter().any(|n| {
            let fam = c.hw_family.as_deref().unwrap_or("");
            let cls = c.accel_class.as_deref();
            usable_accels(n).iter().any(|a| {
                (cls.is_none() || a.kind == cls.unwrap_or(""))
                    && a.encoders.iter().any(|e| codec_family(e) == fam)
            })
        }),
        "nameContains" => {
            let pat = c.pattern.as_deref().unwrap_or("").to_lowercase();
            !pat.is_empty() && e.name.to_lowercase().contains(&pat)
        }
        // ── plugin conditions ──────────────────────────────────────
        // Generic field comparison — the "bring your own threshold"
        // condition: duration/size/bitrate/height/width/fps or
        // name/codec/container/pixFmt with gt/gte/lt/lte/eq/neq/
        // contains/startsWith/endsWith.
        "field" => {
            if c.field.is_none() {
                return false;
            }
            field_cmp(c, e)
        }
        // Shell command condition — the full extension hook: any check
        // the user can express with a command (exit 0 = ✓).
        "cmd" => {
            let cmd = match c.cmd.as_deref() {
                Some(x) if !x.trim().is_empty() => x.to_string(),
                _ => return false,
            };
            match run_cmd(&cmd, c.cmd_timeout.unwrap_or(30), cmd_env(e, None)).await {
                Ok(ok) => ok,
                Err(why) => {
                    eprintln!("[logic] cmd condition failed for {}: {why}", e.name);
                    false
                }
            }
        }
        _ => false,
    }
}

/// The verdict for one file after walking its logic graph.
#[derive(Clone, Debug, PartialEq)]
enum GraphDecision {
    /// Encode with this target; `post` is the post-encode chain
    /// (verify → replace → …).
    Encode { target: TargetCfg, post: Vec<PostOp>, hw_only: bool },
    /// No action matched (explicit skip, no node online, …) — the caller
    /// marks the entry skipped or applies the folder bulk default.
    Skip,
    /// Pre-encode failure path (e.g. ✗ source-health branch): nothing is
    /// encoded; the SOURCE is moved to the fail folder (settings).
    FailToFolder,
}

/// Per-file graph decision with the graph-precedence rules: 1) the
/// folder's chosen NAMED logic (library-tab assignment), 2) legacy
/// per-folder inline graph, 3) global library graph, 4) the folder's bulk
/// default. Free (not closure) async fn because the `cmd` plugin
/// condition awaits — a local fn item can't capture the scan task's
/// dynamic environment.
/// The effective workflow graph for a file: 1) the folder's chosen NAMED
/// logic (library-tab assignment), 2) legacy per-folder inline graph,
/// 3) global library graph. None -> the caller falls back to the folder's
/// bulk default. Shared by the graph evaluation AND the per-file srcHealth
/// depth (only THIS file's graph may decide its decode depth).
fn effective_graph_for<'a>(
    folder: Option<&'a FolderRule>,
    libcfg: &'a LibraryConfig,
    eff_graph: &'a Option<WorkflowGraph>,
) -> Option<&'a WorkflowGraph> {
    let logic_graph: Option<&'a WorkflowGraph> = folder
        .and_then(|f| f.logic_id.as_deref())
        .and_then(|lid| libcfg.logics.iter().find(|l| l.id == lid))
        .map(|l| &l.graph);
    let folder_graph: Option<&'a WorkflowGraph> = folder
        .filter(|f| {
            f.graph
                .nodes
                .iter()
                .any(|n| n.kind == "condition" || n.kind == "action")
        })
        .map(|f| &f.graph);
    logic_graph.or(folder_graph).or_else(|| eff_graph.as_ref())
}

async fn evaluate_graph(
    h: &std::collections::HashMap<String, bool>,
    e: &LibraryEntry,
    folder: Option<&FolderRule>,
    libcfg: &LibraryConfig,
    eff_graph: &Option<WorkflowGraph>,
    online: &[Node],
) -> Option<GraphDecision> {
    let folder_target: TargetCfg = folder
        .map(|f| f.target.clone())
        .unwrap_or_default();
    // Graph precedence: 1) the folder's chosen NAMED logic
    // (library-tab assignment), 2) legacy per-folder inline
    // graph, 3) global library graph. None of them -> the
    // folder's bulk default below.
    let g = effective_graph_for(folder, libcfg, eff_graph);
    if let Some(g) = g {
        // Walk the node graph; first action reached wins, its
        // output port carries the post-encode plan. No action
        // reached -> the folder's bulk default below.
        Some(
            eval_graph(g, e, online, &folder_target, h)
                .await
                .unwrap_or_else(|| {
                    if folder_target.video_codec.is_some() {
                        GraphDecision::Encode {
                            target: folder_target.clone(),
                            post: Vec::new(),
                            hw_only: false,
                        }
                    } else {
                        GraphDecision::Skip
                    }
                }),
        )
    } else if e.folder.is_some() {
        if folder_target.video_codec.is_some() {
            Some(GraphDecision::Encode {
                target: folder_target.clone(),
                post: Vec::new(),
                hw_only: false,
            })
        } else {
            Some(GraphDecision::Skip)
        }
    } else {
        let ac = load_auto();
        if ac.enabled {
            Some(GraphDecision::Encode {
                target: ac.into(),
                post: Vec::new(),
                hw_only: false,
            })
        } else {
            None
        }
    }
}

/// Evaluate the node graph for one file: from every `start` node follow the
/// edges — a condition's ✓ port is taken when the condition matches (a
/// disabled condition acts as an open gate), ✗ when it doesn't — and the
/// FIRST `action` node reached wins. The encode action's OUTPUT port is
/// then walked for the post-encode chain (verify → replace → … → requeue).
/// `health` feeds the `srcHealth` condition (source ffprobe result map).
/// None = the file reached no action (caller falls back to the folder
/// default).
async fn eval_graph(
    g: &WorkflowGraph,
    e: &LibraryEntry,
    online: &[Node],
    folder_target: &TargetCfg,
    health: &std::collections::HashMap<String, bool>,
) -> Option<GraphDecision> {
    use std::collections::HashSet;
    if g.nodes.is_empty() {
        return None;
    }
    let idx: std::collections::HashMap<&str, usize> = g
        .nodes
        .iter()
        .enumerate()
        .map(|(i, n)| (n.id.as_str(), i))
        .collect();
    // out[i] = (child, port) — deduped; children sorted by node order so
    // the DFS (and therefore "first action wins") is deterministic.
    let mut out: Vec<Vec<(usize, Option<String>)>> = vec![Vec::new(); g.nodes.len()];
    for ed in &g.edges {
        if let (Some(&a), Some(&b)) = (idx.get(ed.from.as_str()), idx.get(ed.to.as_str())) {
            if a == b {
                continue;
            }
            let p = ed.from_port.clone();
            if !out[a].iter().any(|(c, q)| *c == b && q == &p) {
                out[a].push((b, p));
            }
        }
    }
    for v in out.iter_mut() {
        v.sort_by_key(|&(c, _)| c);
    }
    let mut visited: HashSet<usize> = HashSet::new();

    // Post-encode chain: walk the encode's output port. Enabled action
    // nodes of the post kinds join the plan (in chain order). Condition
    // nodes chained after the encode (e.g. a post-encode srcHealth gate
    // before replace) are EVALUATED with the same health map used during
    // the scan; the recursion then follows ONLY the matching branch port.
    // Anything else (another primary action, the start) ends that branch.
    // (Boxed future: the recursion needs indirection — a recursive async
    // fn would be infinitely sized.)
    fn post_chain<'a>(
        i: usize,
        g: &'a WorkflowGraph,
        out: &'a [Vec<(usize, Option<String>)>],
        visited: &'a mut HashSet<usize>,
        plan: &'a mut Vec<PostOp>,
        e: &'a LibraryEntry,
        online: &'a [Node],
        health: &'a std::collections::HashMap<String, bool>,
        // Some(b): node i is a condition — only the branch matching `b`
        // continues. None: i is the encode (or a post action) — plain chain.
        branch: Option<bool>,
    ) -> futures_util::future::BoxFuture<'a, ()> {
        Box::pin(async move {
        for (j, port) in out[i].iter().cloned() {
            let n = &g.nodes[j];
            if !n.enabled {
                continue;
            }
            if let Some(b) = branch {
                // Node i is a condition: its outgoing edges carry the branch
                // label — proceed only on the edge matching the evaluation.
                let want = match port.as_deref() {
                    Some("true") => b,
                    Some("false") => !b,
                    _ => false,
                };
                if !want {
                    continue;
                }
            }
            if n.kind == "condition" {
                // Gate after the encode: evaluate it, then follow the
                // matching branch (condition-of-condition unsupported —
                // the post chain stays linear in depth).
                if branch.is_some() {
                    continue;
                }
                let r = cond_matches(&n.condition, e, online, health).await;
                if visited.insert(j) {
                    post_chain(j, g, out, visited, plan, e, online, health, Some(r)).await;
                }
                continue;
            }
            if n.kind != "action" {
                continue; // start / unknown — chain ends here
            }
            // From a non-condition root, an edge labeled with a branch port
            // is not a plain continuation (actions don't expose true/false
            // ports) — ignore it.
            if branch.is_none()
                && matches!(port.as_deref(), Some("true") | Some("false"))
            {
                continue;
            }
            if !visited.insert(j) {
                continue;
            }
            let op = match n.action.kind.as_str() {
                "verify" => Some(PostOp::Verify {
                    mode: n.action.verify_mode.clone(),
                    value: n.action.verify_value,
                    on_failure: n.action.verify_on_failure.clone(),
                }),
                "replace" => Some(PostOp::Replace),
                "saveHere" => Some(PostOp::SaveHere),
                "requeue" => Some(PostOp::Requeue),
                "postCmd" => {
                    let cmd = n.action.cmd.clone().unwrap_or_default();
                    if cmd.trim().is_empty() {
                        None
                    } else {
                        Some(PostOp::Cmd {
                            cmd,
                            timeout: n.action.cmd_timeout.unwrap_or(30),
                        })
                    }
                }
                _ => None, // another primary action — chain ends here
            };
            if let Some(o) = op {
                plan.push(o);
                post_chain(j, g, out, visited, plan, e, online, health, None).await;
            }
        }
        })
    }

    // (Boxed future — recursion, same reason as post_chain.)
    fn rec<'a>(
        i: usize,
        g: &'a WorkflowGraph,
        out: &'a [Vec<(usize, Option<String>)>],
        visited: &'a mut HashSet<usize>,
        e: &'a LibraryEntry,
        online: &'a [Node],
        folder_target: &'a TargetCfg,
        health: &'a std::collections::HashMap<String, bool>,
    ) -> futures_util::future::BoxFuture<'a, Option<GraphDecision>> {
        Box::pin(async move {
        if !visited.insert(i) {
            return None;
        }
        let n = &g.nodes[i];
        let result: bool = match n.kind.as_str() {
            "start" => true,
            "condition" => !n.enabled || cond_matches(&n.condition, e, online, health).await,
            "action" => {
                if !n.enabled {
                    return None;
                }
                return match n.action.kind.as_str() {
                    "encode" => {
                        let t = n.action
                            .target
                            .clone()
                            .unwrap_or_else(|| folder_target.clone());
                        let hw_only = n.action.hw_only;
                        let mut plan = Vec::new();
                        post_chain(i, g, out, visited, &mut plan, e, online, health, None).await;
                        Some(GraphDecision::Encode {
                            target: t,
                            post: plan,
                            hw_only,
                        })
                    }
                    // "failToFolder" action: pre-encode failure path —
                    // quarantine the source, encode nothing.
                    "failToFolder" => Some(GraphDecision::FailToFolder),
                    "healthcheck" => {
                        if online.iter().any(|n| n.status == "online")
                            && folder_target.video_codec.is_some()
                        {
                            Some(GraphDecision::Encode {
                                target: folder_target.clone(),
                                post: Vec::new(),
                                hw_only: false,
                            })
                        } else {
                            Some(GraphDecision::Skip)
                        }
                    }
                    _ => Some(GraphDecision::Skip), // skip
                };
            }
            _ => false,
        };
        for (j, port) in out[i].iter().cloned() {
            let taken = match port.as_deref() {
                None => true,
                Some("true") => result,
                Some("false") => !result,
                _ => false,
            };
            if taken {
                if let Some(d) =
                    rec(j, g, out, visited, e, online, folder_target, health).await
                {
                    return Some(d);
                }
            }
        }
        None
        })
    }

    for (i, n) in g.nodes.iter().enumerate() {
        if n.kind == "start" {
            if let Some(d) = rec(i, g, &out, &mut visited, e, online, folder_target, health).await {
                return Some(d);
            }
        }
    }
    None
}

// ============================================================
//  Handlers
// ============================================================

/// First line of `ffmpeg -version`, cached for the server's lifetime — the
/// /api/health poll used to spawn a process on EVERY call.
static FFMPEG_VERSION: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();

fn ffmpeg_version_line() -> String {
    FFMPEG_VERSION
        .get_or_init(|| {
            std::process::Command::new("ffmpeg")
                .arg("-version")
                .output()
                .ok()
                .and_then(|o| String::from_utf8(o.stdout).ok())
                .and_then(|s| s.lines().next().map(|l| l.to_string()))
        })
        .clone()
        .unwrap_or_else(|| "ffmpeg not found".into())
}

/// The set of encoder names this ffmpeg build actually provides — parsed from
/// ONE `ffmpeg -encoders` run at first use (the /api/codecs handler used to
/// spawn one process PER codec in the catalog).
static FFMPEG_ENCODERS: std::sync::OnceLock<std::collections::HashSet<String>> =
    std::sync::OnceLock::new();

fn ffmpeg_encoders() -> &'static std::collections::HashSet<String> {
    FFMPEG_ENCODERS.get_or_init(|| {
        std::process::Command::new("ffmpeg")
            .args(["-hide_banner", "-encoders"])
            .output()
            .map(|o| {
                String::from_utf8_lossy(&o.stdout)
                    .lines()
                    .filter_map(|l| l.split_whitespace().nth(1).map(|s| s.to_string()))
                    .collect()
            })
            .unwrap_or_default()
    })
}

async fn health() -> impl IntoResponse {
    Json(json!({
        "status": "ok",
        "service": "codectrans",
        "ffmpeg": ffmpeg_version_line(),
        "time": now_ms()
    }))
}

async fn codecs() -> impl IntoResponse {
    // filter video codecs to those actually present in this ffmpeg build
    let encoders = ffmpeg_encoders();
    let catalog = codec_catalog();
    let mut vc = vec![];
    if let Some(arr) = catalog.get("videoCodecs").and_then(|v| v.as_array()) {
        for c in arr {
            let id = c.get("id").and_then(|x| x.as_str()).unwrap_or("");
            if encoders.contains(id) {
                vc.push(c.clone());
            }
        }
    }
    let mut out = catalog.clone();
    if let Some(obj) = out.as_object_mut() {
        obj.insert("videoCodecs".into(), Value::Array(vc));
    }
    Json(out)
}

/// POST /api/upload  (multipart field "file") -> {file, size}
/// Streams the field to disk in chunks — never buffers the whole file in RAM,
/// so multi-GB uploads don't OOM the server.
async fn upload(mut mp: Multipart) -> Response {
    let mut saved: Option<(String, u64)> = None;
    while let Ok(Some(field)) = mp.next_field().await {
        let name = field.file_name().unwrap_or("upload.bin").to_string();
        // sanitise: strip any path, keep base name
        let safe = name.rsplit(['/', '\\']).next().unwrap_or(&name).to_string();
        let path = uploads_dir().join(&safe);
        let mut file = match tokio::fs::File::create(&path).await {
            Ok(f) => f,
            Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": format!("create: {e}")}))).into_response(),
        };
        let mut size: u64 = 0;
        let mut ok = true;
        // `Field` is a Stream<Result<Bytes>> — pump it to disk chunk by chunk.
        let mut stream = field;
        while let Some(chunk) = stream.next().await {
            match chunk {
                Ok(bytes) => {
                    size += bytes.len() as u64;
                    if let Err(e) = file.write_all(&bytes).await {
                        eprintln!("[upload] write {safe}: {e}");
                        ok = false;
                        break;
                    }
                }
                Err(e) => {
                    eprintln!("[upload] read field {safe}: {e}");
                    ok = false;
                    break;
                }
            }
        }
        if !ok {
            let _ = std::fs::remove_file(&path);
            return (StatusCode::BAD_REQUEST, Json(json!({"error": "failed to store upload"}))).into_response();
        }
        saved = Some((safe, size));
    }
    match saved {
        Some((f, size)) => {
            // Analyze the saved file so the UI can show codec/bitrate/etc.
            // immediately — no separate round-trip needed.
            let analysis = probe_full(&uploads_dir().join(&f).to_string_lossy()).await;
            Json(json!({"file": f, "size": size, "analysis": analysis})).into_response()
        }
        None => (StatusCode::BAD_REQUEST, Json(json!({"error": "no file field"}))).into_response(),
    }
}

/// GET /api/media/analyze?file=<name> — full ffprobe analysis of an uploaded
/// file (bitrate, codecs, resolution, fps, audio layout). Filename is
/// base-name only; anything with a path is rejected.
async fn media_analyze(Query(query): Query<HashMap<String, String>>) -> Response {
    let Some(name) = query.get("file").cloned() else {
        return (StatusCode::BAD_REQUEST, Json(json!({"error": "missing ?file="}))).into_response();
    };
    let safe = name.rsplit(['/', '\\']).next().unwrap_or(&name).to_string();
    if safe.contains("..") || safe.is_empty() {
        return (StatusCode::BAD_REQUEST, Json(json!({"error": "bad file name"}))).into_response();
    }
    let path = uploads_dir().join(&safe);
    if !path.exists() {
        return (StatusCode::NOT_FOUND, Json(json!({"error": "file not found"}))).into_response();
    }
    let info = probe_full(&path.to_string_lossy()).await;
    Json(json!({"file": safe, "analysis": info})).into_response()
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct ScanReq {
    /// Storage root to scan. Optional — falls back to the previously set root,
    /// then the CT_STORAGE env var.
    root: Option<String>,
    /// Scan a single registered folder by id (per-folder scan button).
    /// Wins over "all enabled folders"; an explicit `root` wins over both.
    folder_id: Option<String>,
    /// Max files to scan (default 5000, hard cap 20000).
    limit: Option<usize>,
}

/// GET /api/library -> {root, count, entries}
async fn library_get(State(store): State<Store>, headers: axum::http::HeaderMap) -> Response {
    // Conditional request: the UI polls every few seconds — when the catalog
    // is unchanged, answer 304 with an empty body instead of ~1MB of JSON.
    let etag = format!("\"{}\"", CATALOG_VERSION.load(std::sync::atomic::Ordering::Relaxed));
    if let Some(inm) = headers.get(axum::http::header::IF_NONE_MATCH) {
        if inm.to_str().ok() == Some(etag.as_str()) {
            return (
                StatusCode::NOT_MODIFIED,
                [(axum::http::header::ETAG.to_string(), etag)],
                axum::body::Body::empty(),
            )
                .into_response();
        }
    }
    let s = store.lock().unwrap_or_else(|p| p.into_inner());
    let root = s.storage_root().to_string();
    let mut entries = s.list_library();
    // Display stage: the raw status says *what happened*; the stage says
    // *where in the pipeline the file is right now*. A "pending" entry
    // with a live health job is PRE-CHECKING (first health decode);
    // "queued" → queuing, "running"/"dispatched" → transcoding.
    let health_live: std::collections::HashSet<String> = s
        .jobs
        .values()
        .filter(|j| {
            j.kind == "health"
                && matches!(j.status.as_str(), "queued" | "dispatched" | "running")
        })
        .filter_map(|j| j.lib_path.clone())
        .filter(|k| !k.is_empty())
        .collect();
    for e in entries.iter_mut() {
        e.stage = match e.status.as_str() {
            "pending" if health_live.contains(&e.key()) => "pre-checking".to_string(),
            "queued" => "queuing".to_string(),
            "running" | "dispatched" => "transcoding".to_string(),
            _ => String::new(),
        };
    }
    (
        StatusCode::OK,
        [(axum::http::header::ETAG.to_string(), etag)],
        Json(json!({"root": root, "count": entries.len(), "entries": entries})),
    )
        .into_response()
}

#[derive(Deserialize)]
struct FsQuery {
    path: Option<String>,
}

/// GET /api/fs/children?path=/media — one directory level for the library
/// tree browser. Absolute paths only; `..` segments are rejected; the path
/// must exist and be a directory. Returns parent (for the breadcrumb/up
/// button) + entries sorted dirs-first (files: video flag + size for the
/// tree's "this looks like a video" hint).
async fn fs_children(Query(q): Query<FsQuery>) -> Response {
    let raw = q.path.as_deref().unwrap_or("/");
    let p = PathBuf::from(raw);
    if !p.is_absolute() {
        return (StatusCode::BAD_REQUEST, Json(json!({"error": "path must be absolute"}))).into_response();
    }
    if p.components().any(|c| matches!(c, std::path::Component::ParentDir)) {
        return (StatusCode::BAD_REQUEST, Json(json!({"error": "path contains .."}))).into_response();
    }
    if !p.is_dir() {
        return (StatusCode::NOT_FOUND, Json(json!({"error": "not a directory"}))).into_response();
    }
    let read = match std::fs::read_dir(&p) {
        Ok(r) => r,
        Err(e) => {
            return (
                StatusCode::FORBIDDEN,
                Json(json!({"error": format!("unreadable: {e}")}))
            )
                .into_response()
        }
    };
    let mut dirs: Vec<serde_json::Value> = Vec::new();
    let mut files: Vec<serde_json::Value> = Vec::new();
    let mut n = 0usize;
    for entry in read.flatten() {
        n += 1;
        if n > 5000 {
            break;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        if name.starts_with('.') {
            continue; // keep hidden/system clutter out of the tree
        }
        let sub = entry.path();
        let sub_str = sub.to_string_lossy().to_string();
        if sub.is_dir() {
            dirs.push(json!({"name": name, "path": sub_str, "kind": "dir"}));
        } else if sub.is_file() {
            let size = std::fs::metadata(&sub).map(|m| m.len()).unwrap_or(0);
            files.push(json!({
                "name": name,
                "path": sub_str,
                "kind": "file",
                "size": size,
                "video": is_video_ext(sub.extension().and_then(|x| x.to_str())),
            }));
        }
    }
    let by_name = |a: &serde_json::Value, b: &serde_json::Value| {
        a["name"]
            .as_str()
            .unwrap_or("")
            .to_lowercase()
            .cmp(&b["name"].as_str().unwrap_or("").to_lowercase())
    };
    dirs.sort_by(by_name);
    files.sort_by(by_name);
    let parent = p
        .parent()
        .map(|d| d.to_string_lossy().to_string())
        .filter(|s| s != "/")
        .or_else(|| Some("/".into()));
    Json(json!({
        "path": sub_str_of(&p),
        "parent": parent,
        "dirs": dirs,
        "files": files,
    }))
    .into_response()
}

fn sub_str_of(p: &std::path::Path) -> String {
    p.to_string_lossy().to_string()
}

/// POST /api/library/scan — {root} for an ad-hoc one-shot folder, or (no
/// root) all registered folders (disabled ones are indexed but never
/// auto-queued). Builds the in-memory catalog by
/// ffprobing each video (non-destructive: entries of folders not scanned
/// this time are kept) and auto-queues newly found files per the saved
/// automation (logic blocks first, then the folder's default target).
async fn library_scan(
    State(store): State<Store>,
    ConnectInfo(remote): ConnectInfo<std::net::SocketAddr>,
    Json(req): Json<ScanReq>,
) -> Response {
    eprintln!(
        "[scan] POST /api/library/scan from {} — root={:?} folderId={:?}",
        remote, req.root, req.folder_id
    );
    // Detach the scan into its own task: hyper drops this handler future
    // when the client disconnects, and an inline `.await` would kill the
    // scan mid-collect, freezing SCAN_STATE at active=true/phase=index and
    // blocking every later auto-scan (2026-12-17: a curl-triggered scan
    // with --max-time 8 wedged exactly this way). The spawned task runs to
    // completion regardless — a still-connected client gets the full result,
    // a disconnected one can poll GET /api/library/scan/progress.
    let scan = tokio::spawn(library_scan_inner(store, req));
    match scan.await {
        Ok(resp) => resp,
        Err(join_err) => {
            eprintln!("[scan] scan task failed: {join_err}");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": format!("scan task failed: {join_err}") })),
            )
                .into_response()
        }
    }
}

/// Phase-1 commit — runs INSIDE each probe task the moment that file's
/// probe finishes: carry-forward merge (a rescan must not reset done /
/// skipped / in-flight entries), the cheap notvideo gate, then a LIVE
/// insert into the catalog so the dashboard list fills up while the probe
/// phase is still running (the old all-at-once commit left the UI empty
/// for the whole scan, and 2026-10-27's 2066-file scan stranded the
/// sequential collector on one lost task — with per-task commits a
/// stranded task only loses itself, the rest of the scan flows on).
/// Persist is batched: every 25th commit snapshots the catalog (the
/// fire-and-forget blocking-pool writer coalesces bursts).
async fn commit_indexed_entry(
    store: &Store,
    e: &mut LibraryEntry,
    old: Option<&LibraryEntry>,
    live: &std::collections::HashSet<String>,
) {
    let key = e.key();
    if let Some(o) = old {
        let keep = match o.status.as_str() {
            "done" => true,
            "skipped" => true,
            "queued" | "running" | "dispatched" => live.contains(&key),
            _ => false,
        };
        // A saved decision is worth keeping even when the entry status is
        // reset — the fast path re-uses it on the next pass.
        e.decision = o.decision.clone();
        e.decision_version = o.decision_version;
        if keep {
            e.status = o.status.clone();
            e.reencoded = o.reencoded.clone();
            e.new_size = o.new_size;
            e.new_codec = o.new_codec.clone();
            e.error = o.error.clone();
            if o.status == "done" {
                // The done entry is the ENCODED output — its probe fields
                // describe the replacement file on disk, not the source.
                e.size = o.size;
                e.duration = o.duration;
                e.video_codec = o.video_codec.clone();
                e.audio_codec = o.audio_codec.clone();
                e.width = o.width;
                e.height = o.height;
                e.fps = o.fps;
                e.video_bit_rate = o.video_bit_rate;
                e.pix_fmt = o.pix_fmt.clone();
            }
        }
    }
    // NOTE: the notvideo gate stays in the scan's pass 1 (it needs the
    // container/extension nuances and must NOT fire for disabled-folder or
    // size-0 sentinel entries) — this commit only carries forward +
    // inserts.
    {
        let mut s = store.lock().unwrap_or_else(|p| p.into_inner());
        s.library.insert(key, e.clone());
    }
    let n = {
        let mut st = SCAN_STATE.lock().unwrap_or_else(|p| p.into_inner());
        st.scanned += 1;
        st.scanned
    };
    if n % 25 == 0 {
        persist_catalog(store);
    }
}

/// The actual scan (also called internally by the auto-rescan loop).
async fn library_scan_inner(store: Store, req: ScanReq) -> Response {
    // Boot gate (2026-10-27 wedge): a client that re-detects the server
    // via mDNS re-POSTs its last scan seconds after a container start.
    // That first heavy scan racing the runtime's first connections wedged
    // the whole process (all workers idle-parked, listener dead). Refuse
    // scans during the boot grace period — the client's retry (or the
    // user's next click) lands on a settled runtime.
    let since_boot = BOOT_TS.elapsed();
    if since_boot.as_secs() < BOOT_SCAN_GRACE_S {
        eprintln!(
            "[scan] REFUSED — only {}s since boot (grace {}s), from req root={:?} folderId={:?}",
            since_boot.as_secs(),
            BOOT_SCAN_GRACE_S,
            req.root,
            req.folder_id
        );
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "error": format!("server is still starting ({}s in) — retry in {}s", since_boot.as_secs(), BOOT_SCAN_GRACE_S.saturating_sub(since_boot.as_secs())) })),
        )
            .into_response();
    }
    // Resolve roots: an explicit {root} wins (ad-hoc, no folder id);
    // then {folderId} (per-folder scan); otherwise ALL registered folders
    // — a manual scan is an explicit action; `enabled` only gates
    // auto-queueing, never whether a folder can be scanned.
    let libcfg = load_lib_cfg();
    // The version of the logic that THIS scan evaluates against. Saved
    // decisions older than this are re-evaluated (the logic changed since
    // they were made); newer/equal ones take the cheap re-dispatch path.
    let logic_version = libcfg.logic_version;
    let roots: Vec<(Option<String>, PathBuf)> =
        if let Some(r) = req.root.filter(|r| !r.trim().is_empty()) {
            let r = r.trim().to_string();
            let p = PathBuf::from(r.clone());
            if !p.is_dir() {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({ "error": format!("not a directory: {r}") })),
                )
                    .into_response();
            }
            vec![(None, p)]
        } else if let Some(fid) = req.folder_id.filter(|s| !s.trim().is_empty()) {
            let fid = fid.trim().to_string();
            match libcfg
                .folders
                .iter()
                .find(|f| f.id == fid)
            {
                Some(f) => vec![(Some(f.id.clone()), PathBuf::from(f.path.clone()))]
                    .into_iter()
                    .filter(|(_, p)| p.is_dir())
                    .collect(),
                None => {
                    return (
                        StatusCode::BAD_REQUEST,
                        Json(json!({ "error": format!("registered folder not found: {fid}") })),
                    )
                        .into_response();
                }
            }
        } else {
            libcfg
                .folders
                .iter()
                // Disabled libraries are frozen: not walked, not evaluated,
                // nothing queued. (2026-10-27: a disabled folder's files
                // were re-scanned and re-queued every 30-min auto-scan.)
                .filter(|f| f.enabled)
                .map(|f| (Some(f.id.clone()), PathBuf::from(f.path.clone())))
                .filter(|(_, p)| p.is_dir())
                .collect()
        };
    if roots.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "error": "no folders to scan — add a folder first (or pass {\"root\":\"/path/to/videos\"} / {\"folderId\":\"…\"})"
            })),
        )
            .into_response();
    }
    let limit = req.limit.unwrap_or(5000).max(1).min(20000);
    // Serialize scans: a second request (manual click or the auto-scan
    // tick) gets a visible "already running" reply with the live progress
    // of the running scan — instead of silently overwriting SCAN_STATE
    // and making the first scan's progress vanish from the UI.
    let _scan_guard = match SCAN_LOCK.try_lock() {
        Ok(g) => g,
        Err(_) => {
            let st = SCAN_STATE.lock().unwrap_or_else(|p| p.into_inner()).clone();
            return Json(json!({
                "ok": true,
                "alreadyRunning": true,
                "progress": st,
            }))
            .into_response();
        }
    };

    // Re-encode outputs land NEXT TO their source inside the folder — a
    // naive rescan would discover them as new videos and re-encode them in
    // an endless cascade. Skip files whose name is a known re-encoded
    // output of the current catalog.
    let out_names: std::collections::HashSet<String> = {
        let mut n: std::collections::HashSet<String> = store
            .lock().unwrap_or_else(|p| p.into_inner())
            .list_library()
            .into_iter()
            .filter_map(|e| e.reencoded)
            .collect();
        n.extend(libcfg.tombstone.clone());
        n
    };

    // Walk ALL roots first (blocking, but cheap) so the total is known up
    // front, then probe each video reporting progress to SCAN_STATE
    // (polled by the UI via GET /api/library/scan/progress).
    // walk_incomplete: a read_dir failure (or dead walk task) means some
    // files were NOT seen — the final catalog write must preserve the
    // existing entries for them instead of erasing them.
    let mut walk_incomplete = false;
    let plan: Vec<(Option<String>, PathBuf, PathBuf)> = {
        let mut v: Vec<(Option<String>, PathBuf, PathBuf)> = Vec::new();
        for (fid, rootp) in &roots {
            // The walk is a stream of read_dir I/O calls on ZFS — run it on
            // the blocking pool so a stall can't even OCCUPY a tokio worker
            // (the old thread::scope+join blocked its worker for the whole
            // walk; a worker stuck on join() + the other workers idle-parked
            // is exactly the tokio #8342 driver-loss precondition).
            let rp = rootp.clone();
            let (rels, wf) = match tokio::task::spawn_blocking(move || {
                let mut w: Vec<PathBuf> = Vec::new();
                let mut f = false;
                walk_videos(&rp, &rp, &mut w, &mut f, limit);
                (w, f)
            })
            .await
            {
                Ok(r) => r,
                Err(e) => {
                    eprintln!(
                        "[scan] walk task for {} died: {e} — preserving existing entries for this root",
                        rootp.display()
                    );
                    (Vec::new(), true)
                }
            };
            walk_incomplete |= wf;
            for rel in rels {
                let fname = rel.file_name().and_then(|x| x.to_str()).unwrap_or("");
                if out_names.contains(fname) {
                    // A replace-original source KEEPS its own name (the
                    // finished file moved onto the source path) — it is a
                    // tracked entry, not a stray artifact. Never drop it.
                    let key = match fid {
                        Some(f) => format!("{f}/{}", rel.to_string_lossy()),
                        None => rel.to_string_lossy().to_string(),
                    };
                    if !store.lock().unwrap_or_else(|p| p.into_inner()).library.contains_key(&key) {
                        continue;
                    }
                }
                v.push((fid.clone(), rootp.clone(), rel));
            }
        }
        v
    };
    *SCAN_STATE.lock().unwrap_or_else(|p| p.into_inner()) = ScanState {
        active: true,
        phase: "index".into(),
        scanned: 0,
        total: plan.len(),
        started_at: now_ms(),
        scope: scan_scope_label(&roots, &libcfg),
        health_total: 0,
        health_done: 0,
        health_skipped: 0,
        health_node: None,
        finished_queued: 0,
        finished_skipped: 0,
    };
    // Carry-forward + probe-reuse both need the previous catalog — fetch
    // it once (the queue phase below reuses the live-job set too).
    let (old_entries, live) = {
        let s = store.lock().unwrap_or_else(|p| p.into_inner());
        let live: std::collections::HashSet<String> = s
            .list()
            .into_iter()
            .filter(|j| j.kind == "encode" && j.lib_path.is_some() && !["done", "error"].contains(&j.status.as_str()))
            .map(|j| j.input_file)
            .collect();
        (s.list_library(), live)
    };
    let old_map: std::collections::HashMap<String, LibraryEntry> =
        old_entries.iter().map(|o| (o.key(), o.clone())).collect();
    // The live set is read INSIDE each probe task (the live commit merges
    // carry-forward statuses per file as probes finish) — Arc so the clone
    // is a pointer bump, not a set copy, 2066 times over.
    let live: std::sync::Arc<std::collections::HashSet<String>> = std::sync::Arc::new(live);

    // Probe in parallel (bounded). A file already in the catalog with the
    // SAME size and a non-error status is unchanged — reuse its probe
    // instead of re-running ffprobe. This is what keeps the 5-minute
    // auto-scan cheap on a big library (only new/changed files pay the
    // probe cost) while a first scan still probes everything.
    let sem = std::sync::Arc::new(tokio::sync::Semaphore::new(3));
    // Diagnostic watchdog: while a scan is active, log the probe-phase
    // state every 20s (started / in-flight / available permits). The
    // 2026-10-26 stall was invisible from the outside — this makes the
    // in-flight set and permit counts directly observable.
    {
        let sem_w = sem.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(std::time::Duration::from_secs(20)).await;
                let active = SCAN_STATE.lock().unwrap_or_else(|x| x.into_inner()).active;
                if !active {
                    break;
                }
                let started = PROBE_TASKS_STARTED.load(std::sync::atomic::Ordering::Relaxed);
                let avail = sem_w.available_permits();
                let ph = TASK_PHASES.lock().unwrap_or_else(|x| x.into_inner()).clone();
                let mut counts: std::collections::HashMap<&'static str, usize> =
                    std::collections::HashMap::new();
                for (_, v) in ph.iter() {
                    *counts.entry(v).or_insert(0) += 1;
                }
                if !ph.is_empty() || avail < 3 {
                    let holders: Vec<String> = ph
                        .iter()
                        .filter(|(_, v)| *v == "probe")
                        .map(|(k, _)| k.clone())
                        .collect();
                    let hhead = holders.iter().take(4).cloned().collect::<Vec<_>>().join(" | ");
                    eprintln!(
                        "[scan] probe state: started={started} avail={avail} pending({}) phases={:?} holders({}): {hhead}",
                        ph.len(),
                        counts,
                        holders.len()
                    );
                }
            }
        });
    }
    PROBE_TASKS_STARTED.store(0, std::sync::atomic::Ordering::Relaxed);
    TASK_PHASES.lock().unwrap_or_else(|x| x.into_inner()).clear();
    let mut handles: Vec<tokio::task::JoinHandle<Option<LibraryEntry>>> =
        Vec::with_capacity(plan.len());
    for (fid, rootp, rel) in &plan {
        let full = rootp.join(rel);
        let pstr = full.to_string_lossy().to_string();
        let ext = full
            .extension()
            .and_then(|x| x.to_str())
            .unwrap_or("")
            .to_string();
        let rel = rel.clone();
        let fid = fid.clone();
        let key = match &fid {
            Some(f) => format!("{f}/{}", rel.to_string_lossy()),
            None => rel.to_string_lossy().to_string(),
        };
        // In-memory only here: the old catalog entry for the reuse check.
        // The size comparison needs a FRESH metadata — that disk I/O runs
        // inside the task, under the probe permit. A synchronous
        // metadata() in this loop blocks a worker thread for the full
        // duration of a NAS stall and freezes the whole spawn phase
        // (2026-10-26: scan wedged mid-loop, 0 child procs, 0 CPU).
        let old_entry = old_map.get(&key).cloned();
        let old_for_commit = old_entry.clone();
        let live_c = live.clone();
        let store_c = store.clone();
        let sem = sem.clone();
        handles.push(tokio::spawn(async move {
            PROBE_TASKS_STARTED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            phase_set(&pstr, "stat");
            // Guard the TASK_PHASES entry for the WHOLE task: the reuse and
            // starved paths return without building their own guard, so the
            // "stat" entry used to linger forever (watchdog showed pending(5561)
            // stat long after the scan finished).
            let _pf = ProbeInflightGuard(pstr.clone());
            // Size check FIRST, outside the probe permit. The permit guards
            // the scarce resource (ffprobe + GPU decode); holding it while
            // stat-ing is what starved the semaphore on big rescans
            // (2026-10-27: 124 tasks waiting while 3 holders sat in stat,
            // and every 30-min auto-scan re-triggered the ZFS stall that
            // wedges the tokio runtime). Unchanged files no longer touch
            // the permit at all — a 4862-file rescan degrades to 4862
            // cheap stats plus probes for new/changed files only.
            let size = tokio::task::spawn_blocking({
                let f = full.clone();
                move || std::fs::metadata(&f).map(|m| m.len()).unwrap_or(0)
            })
            .await
            .unwrap_or(0);
            // A done+replaced file sits on disk as the ENCODED OUTPUT — its
            // catalog size is the historical SOURCE size, so the size check
            // against the current (output) file never matches and the file
            // would be re-probed on every rescan (105+ GPU decodes per full
            // scan, all discarded by the carry-forward). Trust new_size as
            // the expected on-disk size for replaced files.
            let reuse = old_entry.filter(|o| {
                o.status != "error"
                    && (o.size == size
                        || (o.status == "done"
                            && o.reencoded.is_some()
                            && o.new_size == Some(size)))
            });
            let info = match reuse {
                Some(o) => MediaInfo {
                    duration: o.duration,
                    size: None,
                    container: o.container,
                    bit_rate: None,
                    video_codec: o.video_codec,
                    video_profile: None,
                    width: o.width,
                    height: o.height,
                    pix_fmt: o.pix_fmt,
                    fps: o.fps,
                    video_bit_rate: o.video_bit_rate,
                    audio_codec: o.audio_codec,
                    audio_sample_rate: None,
                    audio_channels: None,
                    audio_bit_rate: None,
                },
                None => {
                    phase_set(&pstr, "wait");
                    let _g = match tokio::time::timeout(
                        std::time::Duration::from_secs(1500),
                        sem.clone().acquire_owned(),
                    )
                    .await
                    {
                        Ok(g) => g.expect("probe semaphore"),
                        Err(_) => {
                            // Starved: the OLD fallback waited on the permit
                            // UNBOUNDED — one stuck permit hung the entire
                            // scan forever (scan stayed "active" with 0
                            // in-flight tasks). Defer the file to the next
                            // scan instead: save it with a size-0 sentinel.
                            // Reuse compares sizes, so 0 never matches and
                            // the next scan re-probes it; the size-0 gate
                            // in pass 1 keeps it out of the queue meanwhile.
                            eprintln!(
                                "[scan] probe semaphore starved >1500s — deferring to next scan: {pstr}"
                            );
                            let mut e = LibraryEntry {
                                path: rel.to_string_lossy().to_string(),
                                name: full
                                    .file_name()
                                    .and_then(|x| x.to_str())
                                    .unwrap_or("")
                                    .to_string(),
                                size: 0,
                                status: "pending".into(),
                                container: if ext.is_empty() { None } else { Some(ext) },
                                folder: fid,
                                ..Default::default()
                            };
                            commit_indexed_entry(&store_c, &mut e, old_for_commit.as_ref(), &live_c).await;
                            return Some(e);
                        }
                    };
                    phase_set(&pstr, "probe");
                    let _pf = ProbeInflightGuard(pstr.clone());
                    probe_full(&pstr).await
                }
            };
            // A probe that produced NO streams at all is a probe FAILURE
            // (unreadable file / ffprobe error), not a non-video file:
            // a genuine non-video (e.g. an mp3) still yields audio stream
            // metadata — only a total read failure yields nothing. Marking
            // it keeps the entry pending (re-probed next scan) instead of
            // permanently labelling it notvideo.
            // NB: do NOT also require info.container.is_none() -- the reuse
            // path re-feeds the extension-fallback container (Some(mp4)),
            // so a damaged file with a cached container would otherwise
            // stay probe_failed=false and be relabelled notvideo forever.
            let probe_failed = info.video_codec.is_none()
                && info.audio_codec.is_none()
                && info.duration.is_none();
            let mut e = LibraryEntry {
                path: rel.to_string_lossy().to_string(),
                name: full
                    .file_name()
                    .and_then(|x| x.to_str())
                    .unwrap_or("")
                    .to_string(),
                size,
                duration: info.duration,
                video_codec: info.video_codec,
                audio_codec: info.audio_codec,
                container: info
                    .container
                    .or_else(|| if ext.is_empty() { None } else { Some(ext) }),
                width: info.width,
                height: info.height,
                fps: info.fps,
                video_bit_rate: info.video_bit_rate,
                audio_bit_rate: info.audio_bit_rate,
                pix_fmt: info.pix_fmt,
                folder: fid,
                status: "pending".into(),
                reencoded: None,
                new_size: None,
                new_codec: None,
                error: if probe_failed {
                    Some("ffprobe failed — retrying on next scan".into())
                } else {
                    None
                },
                decision: None,
                decision_version: None,
                requeue_count: 0,
                probe_failed,
                src_health: None,
                stage: String::new(),
            };
            commit_indexed_entry(&store_c, &mut e, old_for_commit.as_ref(), &live_c).await;
            Some(e)
        }));
    }
    eprintln!("[scan] spawned {} probe tasks — collecting", handles.len());
    let mut entries: Vec<LibraryEntry> = Vec::with_capacity(plan.len());
    // A wedged probe task (uninterruptible stat/ffprobe I/O, or a permit held
    // by a stuck task) must not block the whole scan forever: the scan holds
    // SCAN_LOCK, so a wedged collect blocks every later scan including the
    // auto-rescan tick. Bound each task like the health collect does; on
    // timeout abandon it (it keeps running detached) and preserve the previous
    // entry so the file survives for the next scan.
    const PROBE_TASK_TIMEOUT_SECS: u64 = 1800;
    let mut probe_abandoned = 0usize;
    for (idx, h) in handles.into_iter().enumerate() {
        let task_res = tokio::time::timeout(
            std::time::Duration::from_secs(PROBE_TASK_TIMEOUT_SECS),
            h,
        )
        .await;
        match task_res {
            Ok(Ok(Some(e))) => {
                // (scanned is incremented in commit_indexed_entry — counting
                // it here too made the progress bar overshoot the total.)
                entries.push(e);
            }
            Ok(Ok(None)) => {}
            Ok(Err(je)) => {
                // A dead probe task would otherwise drop its file from the
                // final catalog vector — and the final set_library()
                // erases whatever is not in the vector. Preserve the
                // previous entry so the file survives (re-probed next scan).
                let (fid, _rp, rel) = &plan[idx];
                let key = match fid {
                    Some(f) => format!("{f}/{}", rel.to_string_lossy()),
                    None => rel.to_string_lossy().to_string(),
                };
                eprintln!("[scan] probe task for {key} died: {je} — keeping previous entry");
                if let Some(old) = store
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .library
                    .get(&key)
                    .cloned()
                {
                    entries.push(old);
                }
            }
            Err(_) => {
                // Timed out: abandon the wait (the task keeps running detached)
                // and preserve the previous entry so the file is not erased
                // from the catalog — it is re-probed on the next scan.
                probe_abandoned += 1;
                eprintln!(
                    "[scan] probe task exceeded {}s — abandoned so the scan can finish",
                    PROBE_TASK_TIMEOUT_SECS
                );
                let (fid, _rp, rel) = &plan[idx];
                let key = match fid {
                    Some(f) => format!("{f}/{}", rel.to_string_lossy()),
                    None => rel.to_string_lossy().to_string(),
                };
                if let Some(old) = store
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .library
                    .get(&key)
                    .cloned()
                {
                    entries.push(old);
                }
            }
        }
    }
    if probe_abandoned > 0 {
        eprintln!(
            "[scan] probe collect finished with {probe_abandoned} abandoned (wedged) task(s)"
        );
    }

    // Carry-forward (read-only): a rescan must not reset files already
    // processed. In-flight statuses are only kept when a live non-terminal
    // library job still exists for the file — otherwise the entry goes back
    // to "pending" so it can be re-queued.
    let (carried, old, live) = {
        let scanned_fids: std::collections::HashSet<String> =
            roots.iter().filter_map(|(f, _)| f.clone()).collect();
        let adhoc = roots.iter().any(|(f, _)| f.is_none());
        // Non-destructive catalog: entries of folders that weren't part of
        // this scan stay untouched (as do ad-hoc entries when registered
        // folders are being scanned).
        let carried = old_entries
            .iter()
            .filter(|e| match &e.folder {
                Some(fid) => !scanned_fids.contains(fid),
                None => !adhoc,
            })
            .cloned()
            .collect::<Vec<_>>();
        (carried, old_entries, live)
    };
    for e in entries.iter_mut() {
        let key = e.key();
        if let Some(o) = old_map.get(&key) {
            let keep = match o.status.as_str() {
                "done" => true,
                // Skipped files stay skipped across rescans (the skip list) —
                // no re-evaluation, no re-queueing. The per-file ⟳ button or a
                // manual requeue re-arms them when the user wants them back.
                "skipped" => true,
                "queued" | "running" | "dispatched" => live.contains(&key),
                // "error" (and unknown) fall back to pending so a rescan
                // retries the file.
                _ => false,
            };
            // Keep the saved encode decision across rescans — a still-pending
            // entry (dispatch failed: nodes busy) is re-DISPATCHED on the
            // next scan instead of re-running probe + srcHealth decode.
            e.decision = o.decision.clone();
            e.decision_version = o.decision_version;
            if keep {
                e.status = o.status.clone();
                e.reencoded = o.reencoded.clone();
                e.new_size = o.new_size;
                e.new_codec = o.new_codec.clone();
                e.error = o.error.clone();
                if o.status == "done" {
                    // A replaced finished file sits AT the source path — the
                    // fresh probe would see the ENCODED file. Keep the
                    // historical SOURCE probe so the "before → after"
                    // delta (size/codec) survives rescans.
                    e.size = o.size;
                    e.duration = o.duration;
                    e.video_codec = o.video_codec.clone();
                    e.audio_codec = o.audio_codec.clone();
                    e.width = o.width;
                    e.height = o.height;
                    e.fps = o.fps;
                    e.video_bit_rate = o.video_bit_rate;
                    e.pix_fmt = o.pix_fmt.clone();
                }
            }
        }
    }

    // Automation: for each newly found (pending) file, evaluate the logic
    // blocks top-down (first match wins); fall back to the folder's default
    // target (or the legacy auto.json for ad-hoc roots).
    let online: Vec<Node> = {
        let c = store.lock().unwrap_or_else(|p| p.into_inner()).redis();
        list_nodes_redis(c, "online", None, None).await
    };
    let has_blocks = libcfg.blocks.iter().any(|b| b.enabled);
    // Effective automation graph: the saved graph if it has real nodes,
    // else the legacy block list migrated to a linear graph (same meaning).
    let eff_graph: Option<WorkflowGraph> = if libcfg
        .graph
        .nodes
        .iter()
        .any(|n| n.kind == "condition" || n.kind == "action")
    {
        Some(libcfg.graph.clone())
    } else if has_blocks {
        Some(migrate_blocks_to_graph(&libcfg.blocks))
    } else {
        None
    };
    // srcHealth condition support is resolved PER FILE below: each file's
    // effective graph decides whether (and at what depth) its source gets
    // the decode-based integrity check. (A union over every folder and
    // logic forced a full-file decode on files whose own graph only used a
    // shallow spot-check — and vice versa.)

    // ---- Streaming gate + health + dispatch -------------------------
    // Each pending file flows through as its own task:
    //   (notvideo gate, below) → health decode (bounded, 4 at a time)
    //   → graph decision → job dispatch
    // and the job is queued THE MOMENT that file's own check finishes.
    // The queue therefore fills incrementally while the scan is still
    // working through later files — instead of every file waiting for the
    // LAST one to be health-checked before a single bulk dispatch.
    //
    // Pass 1 — cheap per-entry gates (no concurrency needed).
    let disabled_fids: std::collections::HashSet<&str> = libcfg
        .folders
        .iter()
        .filter(|f| !f.enabled)
        .map(|f| f.id.as_str())
        .collect();
    let mut todo: Vec<usize> = Vec::new();
    let mut redispatch: Vec<usize> = Vec::new();
    for i in 0..entries.len() {
        if entries[i].status != "pending" {
            continue;
        }
        // Disabled library: frozen — no gate, no health decode, no
        // decision, no re-dispatch (even when the folder is scanned
        // explicitly). Entries keep their status until re-enabled.
        if entries[i].folder.as_deref().is_some_and(|f| disabled_fids.contains(f)) {
            continue;
        }
        // Starved sentinel: the probe was deferred to the next scan
        // (permit timeout). size 0 marks it — never gate/health-check/
        // queue a file whose metadata we don't have yet; the next scan
        // re-probes it (reuse compares sizes, so 0 never matches).
        if entries[i].size == 0 {
            continue;
        }
        // Fast path: already evaluated in a previous scan (the saved
        // decision was carried forward), the file is unchanged (same size)
        // AND the decision was made under the CURRENT logic version —
        // re-DISPATCH it directly, skipping the notvideo gate, the probe
        // and the srcHealth decode. This is what keeps the 5-minute
        // auto-scan cheap: a long queue merely waiting for a free node gets
        // re-queued, not re-decoded (that re-decode storm pegged the CPU).
        // A decision older than logic_version means the logic changed after
        // it was made — it must fall through and re-evaluate, or a newly
        // added filter (e.g. "skip av1/hevc") would never apply to it.
        if entries[i].decision.as_ref().is_some_and(|d| !d.is_empty())
            && entries[i].decision_version.unwrap_or(0) >= logic_version
        {
            let size_changed = old_map
                .get(&entries[i].key())
                .is_some_and(|o| o.size != entries[i].size);
            if !size_changed {
                redispatch.push(i);
                continue;
            }
        }
        // Non-video gate — camera thumbnails (single-frame mjpeg in a .mp4
        // shell, jpeg_pipe container, no duration) and other non-video
        // files are catalogued but NEVER queued for processing. Containers
        // that frequently carry no duration metadata are exempt: the MPEG-PS
        // family (mpeg-PS .mpg/.mpeg, .vob, .psv/.evo, raw .m2v) AND
        // webm/matroska captures (stream recordings) — a real video stream
        // there is still encodable; genuinely broken files get caught by
        // the srcHealth decode (or simply encode as a tiny clip).
        let no_duration_meta = entries[i]
            .container
            .as_deref()
            .is_some_and(|c| {
                let c = c.to_ascii_lowercase();
                c.contains("webm") || c.contains("matroska")
            });
        let mpeg_family = entries[i]
            .container
            .as_deref()
            .is_some_and(|c| matches!(c.to_ascii_lowercase().as_str(), "mpeg" | "mpegvideo" | "vcd" | "svcd" | "dvd video"))
            || entries[i]
                .name
                .rsplit_once('.')
                .map(|(_, x)| x.to_ascii_lowercase())
                .is_some_and(|x| matches!(x.as_str(), "mpg" | "mpeg" | "vob" | "psv" | "evo" | "m2v"));
        let not_video = if entries[i].probe_failed {
            // ffprobe could not read the file at all (transient I/O or a
            // damaged header) — NOT "non-video". Leave it pending so the
            // next scan re-probes it; a failed read must not permanently
            // mislabel the file.
            None
        } else if entries[i].video_codec.is_none() {
            Some("no video stream".to_string())
        } else if entries[i].video_codec.as_deref() == Some("mjpeg") {
            Some("still image (mjpeg)".to_string())
        } else if !mpeg_family && !no_duration_meta && entries[i].duration.map_or(true, |d| d < 1.0) {
            Some("no real duration (<1s)".to_string())
        } else {
            None
        };
        if let Some(reason) = not_video {
            entries[i].status = "notvideo".into();
            entries[i].error = Some(format!("비영상 — {reason}"));
            // Live: make it visible in the dashboard right away too.
            {
                let key = entries[i].key();
                let e3 = entries[i].clone();
                let mut s = store.lock().unwrap_or_else(|p| p.into_inner());
                if s.library.contains_key(&key) {
                    if let Some(e2) = s.library.get_mut(&key) {
                        *e2 = e3;
                    }
                } else {
                    s.library.insert(key, e3);
                }
            }
            continue;
        }
        // Disabled folder = index only: the file shows up in the catalog
        // but is never auto-queued (no graph evaluation, no target). Flip
        // the folder back on and the next scan picks these files up.
        // (Unknown folder ids fall through to queued: ad-hoc roots.)
        let disabled = entries[i]
            .folder
            .as_deref()
            .and_then(|fid| libcfg.folders.iter().find(|f| f.id == fid))
            .is_some_and(|f| !f.enabled);
        if disabled {
            continue;
        }
        todo.push(i);
    }
    // Re-dispatch (fast path): no re-evaluation — parse the saved decision
    // and queue it. Ok(false) (nodes busy) / Err (hw-only but no capable
    // node online) just leaves the entry pending: the next scan or a
    // job-completion sweep retries it.
    for i in &redispatch {
        // Queue cap — the job-completion sweep refills as slots free up.
        if active_job_count(&store) >= max_queued() {
            break;
        }
        let e = entries[*i].clone();
        let Some(d) = e
            .decision
            .as_ref()
            .and_then(|s| serde_json::from_str::<SavedDecision>(s).ok())
        else {
            continue;
        };
        if let Ok(true) = dispatch_lib_job(&store, &e, &d.target, &d.post, d.hw_only).await {
            let key = e.key();
            let mut s = store.lock().unwrap_or_else(|p| p.into_inner());
            s.update_library_entry(&key, |en| {
                en.status = "queued".into();
            });
            drop(s);
            SCAN_STATE.lock().unwrap_or_else(|p| p.into_inner()).finished_queued += 1;
        }
    }
    // Pass 2 (phases "health" + "logic") — one streaming task per
    // surviving file: pre-encode source health check (node-routed first,
    // server fallback) → graph decision → job dispatch, so the queue fills
    // while the later files are still being checked.
    let online = std::sync::Arc::new(online);
    let eff_graph = std::sync::Arc::new(eff_graph);
    let live = std::sync::Arc::new(live);
    // Server-side health-decode budget. The CT_HEALTH_WORKERS env is the
    // deployment-level override (0 = off — the gate then evaluates as
    // healthy for sources no node-mounted decode covers); otherwise auto:
    // 4 with a GPU decode path, 2 without.
    let server_health: u32 = if let Ok(s) = std::env::var("CT_HEALTH_WORKERS") {
        s.parse().unwrap_or(2)
    } else {
        let d = if cuda_libdir().is_some() { 4 } else { 2 };
        eprintln!("[CodecTrans] server health workers: {d} (auto — set CT_HEALTH_WORKERS to override)");
        d
    };
    if server_health == 0 {
        eprintln!("[CodecTrans] server health workers: 0 — only node-mounted sources get decoded; the rest evaluate as healthy");
    }
    let pre_health = libcfg.pre_health_check;
    SCAN_STATE.lock().unwrap_or_else(|p| p.into_inner()).phase = "health".into();
    let health_sem = std::sync::Arc::new(tokio::sync::Semaphore::new(server_health.max(1) as usize));
    let libcfg = std::sync::Arc::new(libcfg);
    let store_t = store.clone();
    let mut handles: Vec<tokio::task::JoinHandle<(String, Option<String>, Option<LibraryEntry>)>> = Vec::new();
    for i in todo {
        let e = entries[i].clone();
        let online = online.clone();
        let eff_graph = eff_graph.clone();
        let live = live.clone();
        let health_sem = health_sem.clone();
        let libcfg = libcfg.clone();
        let store_t = store_t.clone();
        handles.push(tokio::spawn(async move {
            let key = e.key();
            let folder = libcfg
                .folders
                .iter()
                .find(|f| e.folder.as_deref() == Some(f.id.as_str()));
            let folder_target: TargetCfg =
                folder.map(|f| f.target.clone()).unwrap_or_default();
            // Pre-encode source health check — LAZY: if the graph reaches
            // the SAME decision with srcHealth true AND false, the decode
            // is pure waste for this file (it is skipped by cheaper
            // conditions first) — only files whose outcome actually depends
            // on the health gate pay for the decode. (evaluate_graph is a
            // free async fn — a local fn item can't capture this block's
            // dynamic environment.)
            //
            // PHASE 2 ROUTING (settings: preHealthCheck / healthWorkers):
            //   * the file's own graph decides — its EFFECTIVE graph's
            //     srcHealth depths; empty = the file's graph never asks
            //     for a decode, so nothing is evaluated for it
            //   * preHealthCheck OFF -> the gate evaluates as healthy
            //     (no quarantine; corrupt sources surface at encode)
            //   * ON -> the decode runs on a NODE that (a) is online,
            //     (b) is configured with healthWorkers, and (c) MOUNTS
            //     the source path — same filesystem, so the file is
            //     visible locally (no download). The decode cost lands on
            //     the node (NVDEC ≈ 0 CPU) instead of the server.
            //     Otherwise the server decodes it itself, bounded by the
            //     server healthWorkers budget.
            let mut file_depths: Vec<(String, u32)> =
                effective_graph_for(folder, &libcfg, &eff_graph)
                    .map(|g| src_health_depths(&[g]))
                    .unwrap_or_default();
            // Global "check amount" (settings): replace every gate's
            // value, keep each gate's mode (front/random/all).
            if let Some(p) = libcfg.pre_health_depth {
                for d in file_depths.iter_mut() {
                    d.1 = p as u32;
                }
            }
            if pre_health && file_depths.is_empty() && std::env::var("CT_DEBUG_HEALTH").is_ok() {
                // Should be rare (a file whose graph has no srcHealth
                // gate) — but if it fires for files whose graph DOES have
                // gates, the effective-graph lookup is broken.
                eprintln!(
                    "[scan][debug-health] {} — preHealthCheck ON but no srcHealth depths (graph found: {}, folder logic_id: {:?})",
                    key,
                    effective_graph_for(folder, &libcfg, &eff_graph).is_some(),
                    folder.and_then(|f| f.logic_id.clone())
                );
            }
            // None = the gate is never consulted for this file.
            let verdict: Option<bool> = if file_depths.is_empty() || !pre_health {
                // (preHealthCheck OFF: the gate always passes — below the
                // graph is evaluated with srcHealth=true.)
                if !pre_health && !file_depths.is_empty() {
                    Some(true)
                } else {
                    None
                }
            } else {
                let h_true = std::collections::HashMap::from([(key.clone(), true)]);
                let h_false = std::collections::HashMap::from([(key.clone(), false)]);
                let d_true = evaluate_graph(&h_true, &e, folder, &libcfg, &eff_graph, &online).await;
                let d_false =
                    evaluate_graph(&h_false, &e, folder, &libcfg, &eff_graph, &online).await;
                if d_true == d_false {
                    // The health gate changes nothing for this file — skip
                    // the decode entirely.
                    if std::env::var("CT_DEBUG_HEALTH").is_ok() {
                        eprintln!(
                            "[scan][debug-health] {} — lazy-skip: d_true==d_false ({:?}) depths={:?}",
                            key, d_true, file_depths
                        );
                    }
                    None
                } else {
                    // The verdict will depend on the decode — this file is
                    // part of the health workload.
                    SCAN_STATE
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .health_total += 1;
                    // Traced: "folder unknown" (config race) must NOT fail
                    // the gate — it leaves the entry pending. "Folder known
                    // but file missing" is re-checked after a short delay:
                    // a stat blip under ZFS load is not proof of corruption.
                    let resolved = match resolve_lib_source_traced_cfg(&key, &store_t, &libcfg) {
                        SourceResolve::Vanished => {
                            tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
                            resolve_lib_source_traced_cfg(&key, &store_t, &libcfg)
                        }
                        r => r,
                    };
                    match resolved {
                        SourceResolve::Unknown => {
                            eprintln!(
                                "[scan] {} — source unresolved (folder config race?) — no verdict, stays pending",
                                key
                            );
                            None
                        }
                        SourceResolve::Vanished => {
                            // Source vanished (moved/renamed after the
                            // probe) — fail the gate; the next scan
                            // re-probes it.
                            SCAN_STATE.lock().unwrap_or_else(|p| p.into_inner()).health_done += 1;
                            Some(false)
                        }
                        SourceResolve::Found(p) => {
                            let srcs = p.to_string_lossy().to_string();
                            let windows = health_windows_for(e.duration, &file_depths, &srcs);
                            if windows.is_empty() {
                                Some(true)
                            } else {
                                // Route: least-loaded ONLINE node that covers
                                // the path with its mounts. (Encode load as
                                // the tiebreaker — health has its own slots,
                                // but a pegged node is pegged.)
                                let counts = active_jobs_by_node(&store_t, None);
                                let node = online
                                    .iter()
                                    .filter(|n| {
                                        n.health_workers > 0
                                            && n.mounts.iter().any(|m| {
                                                let m = m.trim_end_matches('/');
                                                !m.is_empty() && srcs.starts_with(m)
                                            })
                                    })
                                    .min_by_key(|n| counts.get(&n.id).copied().unwrap_or(0));
                                match node {
                                    Some(n) => {
                                        // NODE health job: queue a
                                        // kind="health" job and wait for the
                                        // verdict — the node advertises its
                                        // free health slots on every poll
                                        // (?health=N) and claims from the
                                        // health queue. Deadline = 1.5x the
                                        // window budget + 5 min; a silent
                                        // node falls back to the server
                                        // budget (or "healthy" when the
                                        // server runs no health workers —
                                        // the legacy no-worker semantics).
                                        let sum_timeout: u64 =
                                            windows.iter().map(|w| w.timeout_s).sum();
                                        // Deadline in MILLISECONDS: 1.5x the
                                        // window timeout budget (seconds)
                                        // plus a 5-minute grace for a slow
                                        // node. (Earlier build mixed units —
                                        // "+300" was read as 300 ms, so the
                                        // node job was cancelled 330 ms
                                        // after creation and every check fell
                                        // back to the server.)
                                        let deadline = now_ms()
                                            + (sum_timeout.saturating_mul(1500) / 2
                                                + 300_000) as i64;
                                        let job = Job {
                                            id: uuid::Uuid::new_v4().to_string(),
                                            input_file: key.clone(),
                                            output_file: String::new(),
                                            video_codec: String::new(),
                                            effective_video_codec: String::new(),
                                            audio_codec: String::new(),
                                            container: String::new(),
                                            crf: None,
                                            video_bitrate: None,
                                            bitrate_pct: None,
                                            source_bit_rate: e.video_bit_rate,
                                            status: "queued".into(),
                                            progress: 0.0,
                                            created_at: now_ms(),
                                            started_at: None,
                                            dispatched_at: None,
                                            finished_at: None,
                                            error: None,
                                            input_size: Some(e.size),
                                            output_size: None,
                                            node_id: Some(n.id.clone()),
                                            executed_by: n.display().to_string(),
                                            accelerated: false,
                                            lib_path: Some(key.clone()),
                                            gpu_device: None,
                                            post: vec![],
                                            local_input: Some(srcs.clone()),
                                            local_output: None,
                                            kind: "health".into(),
                                            health_windows: Some(windows.clone()),
                                            healthy: None,
                                        };
                                        let jid = job.id.clone();
                                        {
                                            let mut s =
                                                store_t.lock().unwrap_or_else(|p2| p2.into_inner());
                                            s.insert(job);
                                            // Stamp the in-progress decision with THIS
                                            // scan's logic version BEFORE the job waits:
                                            // the reconcile's stale-queued sweep cancels
                                            // any queued job whose
                                            // entry.decision_version < current version,
                                            // but the entry's decision (and its version
                                            // stamp) is only written after the verdict
                                            // lands. Without this stamp the sweep
                                            // cancelled the scan's own freshly queued
                                            // health jobs — self-cancel -> "cancelled"
                                            // -> (pre-fix) srcHealth=false -> mass
                                            // quarantine (2026-10-27, 693 then 691
                                            // files).
                                            if let Some(e) = s.library.get_mut(&key) {
                                                e.decision_version = Some(logic_version);
                                            }
                                        }
                                        let mut verdict = None;
                                        loop {
                                            let (st, hd) = {
                                                let s =
                                                    store_t.lock().unwrap_or_else(|p2| p2.into_inner());
                                                s.jobs
                                                    .get(&jid)
                                                    .map(|j| (j.status.clone(), j.healthy))
                                                    .unwrap_or_else(|| ("error".to_string(), None))
                                            };
                                            match st.as_str() {
                                                "done" => {
                                                    verdict = Some(hd.unwrap_or(true));
                                                    break;
                                                }
                                                "error" => {
                                                    // The node reports "error" when it COULD NOT verify the file
                                                    // (source not visible on this node - a lost/stale mount - or a
                                                    // node-level failure). Per the node's documented semantics this is
                                                    // NOT evidence of corruption: fall back to the server's own decode
                                                    // for a definitive verdict. Genuinely corrupt files arrive as "done"
                                                    // with healthy=false, handled by the "done" arm above. (2026-12-15:
                                                    // mapping "error" -> false quarantined 583 healthy files whose node
                                                    // had lost its NFS mounts after a reboot.)
                                                    if server_health > 0 {
                                                        let _g = health_sem.acquire_owned().await.expect("health sem");
                                                        let mut ok = true;
                                                        for w in &windows {
                                                            if !decode_window_ok(&srcs, w.seek, w.len, w.timeout_s, w.full_check).await {
                                                                ok = false;
                                                                break;
                                                            }
                                                        }
                                                        verdict = Some(ok);
                                                    } else {
                                                        // Unverifiable and no server workers: not corruption - leave the
                                                        // entry pending for a future scan rather than quarantine it.
                                                        verdict = None;
                                                    }
                                                    break;
                                                }
                                                "cancelled" => {
                                                    // A CANCELLED health job is not evidence of
                                                    // corruption: the reconcile's
                                                    // stale-logic sweep and user cancels
                                                    // land here. Leave the entry as-is
                                                    // (pending) — the next scan re-checks
                                                    // it. (2026-10-27: "cancelled" mapped
                                                    // to false and quarantined 691 healthy
                                                    // files mid-scan.)
                                                    verdict = None;
                                                    break;
                                                }
                                                _ => {
                                                    if now_ms() >= deadline {
                                                        // Timed out — cancel
                                                        // the node job and
                                                        // fall back.
                                                        {
                                                            let mut s =
                                                                store_t
                                                                    .lock()
                                                                    .unwrap_or_else(|p2| p2.into_inner());
                                                            if let Some(j) = s.jobs.get_mut(&jid) {
                                                                if j.status != "done" {
                                                                    j.status = "cancelled".into();
                                                                }
                                                            }
                                                        }
                                                        if server_health > 0 {
                                                            eprintln!(
                                                                "[scan] health job {jid} timed out on {} — server fallback",
                                                                n.display()
                                                            );
                                                            let _g =
                                                                health_sem.acquire_owned().await.expect("health sem");
                                                            let mut ok = true;
                                                            for w in &windows {
                                                                if !decode_window_ok(
                                                                    &srcs,
                                                                    w.seek,
                                                                    w.len,
                                                                    w.timeout_s,
                                                                    w.full_check,
                                                                )
                                                                .await
                                                                {
                                                                    ok = false;
                                                                    break;
                                                                }
                                                            }
                                                            verdict = Some(ok);
                                                        } else {
                                                            eprintln!(
                                                                "[scan] health job {jid} timed out on {} — no server workers, evaluating as healthy",
                                                                n.display()
                                                            );
                                                            verdict = Some(true);
                                                        }
                                                        break;
                                                    }
                                                    tokio::time::sleep(std::time::Duration::from_millis(2000))
                                                        .await;
                                                }
                                            }
                                        }
                                        SCAN_STATE
                                            .lock()
                                            .unwrap_or_else(|p| p.into_inner())
                                            .health_done += 1;
                                        verdict
                                    }
                                    None if server_health > 0 => {
                                        // SERVER decode — bounded to the
                                        // settings budget. An unknown
                                        // duration is not corruption: the
                                        // windows fall back to a short front
                                        // window (health_windows_for).
                                        let _g = health_sem.acquire_owned().await.expect("health sem");
                                        let mut ok = true;
                                        for w in &windows {
                                            if !decode_window_ok(
                                                &srcs,
                                                w.seek,
                                                w.len,
                                                w.timeout_s,
                                                w.full_check,
                                            )
                                            .await
                                            {
                                                ok = false;
                                                break;
                                            }
                                        }
                                        SCAN_STATE
                                            .lock()
                                            .unwrap_or_else(|p| p.into_inner())
                                            .health_done += 1;
                                        Some(ok)
                                    }
                                    None => {
                                        // No health workers anywhere — the
                                        // legacy no-worker semantics: the
                                        // gate can only pass.
                                        eprintln!(
                                            "[scan] no health workers for {} — evaluating as healthy",
                                            srcs
                                        );
                                        SCAN_STATE
                                            .lock()
                                            .unwrap_or_else(|p| p.into_inner())
                                            .health_skipped += 1;
                                        Some(true)
                                    }
                                }
                            }
                        }
                    }
                }
            };
            // The verdict the graph actually sees (None / healthy = true).
            let h_true = std::collections::HashMap::from([(key.clone(), true)]);
            let h_false = std::collections::HashMap::from([(key.clone(), false)]);
            let h_map = match verdict {
                Some(false) => &h_false,
                _ => &h_true,
            };
            let decision = evaluate_graph(h_map, &e, folder, &libcfg, &eff_graph, &online).await;
            let mut saved_decision: Option<String> = None;
            let outcome: Option<String> = match decision {
                None => None,
                Some(GraphDecision::Skip) => Some("skip".into()),
                Some(GraphDecision::FailToFolder) => {
                    // Pre-encode failure path (✗ branch of a condition,
                    // e.g. srcHealth): quarantine the source.
                    match move_to_fail_folder(&store_t, &e, "source health check failed") {
                        Ok(fp) => Some(format!("failed:{}", fp.display())),
                        Err(m) => Some(format!("error:{}", m)),
                    }
                }
                Some(GraphDecision::Encode {
                    target: t,
                    mut post,
                    hw_only,
                }) => {
                    // Legacy target flags (folder-row checkboxes / old
                    // graphs) still mean the same thing when no post nodes
                    // are chained.
                    if post.is_empty() {
                        if t.verify_output {
                            post.push(PostOp::Verify {
                                mode: None,
                                value: None,
                                on_failure: None,
                            });
                        }
                        if t.replace_original {
                            post.push(PostOp::Replace);
                        }
                    }
                    // Persist the decision so a later rescan can RE-DISPATCH
                    // this entry (node was busy, or the server restarted
                    // mid-scan) without re-running probe + srcHealth.
                    saved_decision = serde_json::to_string(&SavedDecision {
                        target: t.clone(),
                        post: post.clone(),
                        hw_only,
                    })
                    .ok();
                    // Never create a second job for a file that already has
                    // a live (queued/dispatched/running) one.
                    if live.contains(&key) {
                        Some("queued".into())
                    } else if active_job_count(&store_t) >= max_queued() {
                        // Queue is full — leave it pending (the saved
                        // decision is persisted below); the job-completion
                        // sweep re-dispatches it as slots free up.
                        None
                    } else {
                        match dispatch_lib_job(&store_t, &e, &t, &post, hw_only).await {
                            Ok(true) => Some("queued".into()),
                            Ok(false) => None, // stays pending — a later scan retries it
                            Err(msg) => Some(format!("error:{}", msg)),
                        }
                    }
                }
            };
            // Persist the saved decision AND apply the outcome to the store
            // IMMEDIATELY — the dashboard must reflect this file the moment
            // it is processed, not when the scan's collector loop later
            // reaches this task's handle in spawn order (that lag made
            // queued work invisible during long scans). The decision is
            // written even when dispatch failed (outcome None): the entry
            // stays pending and a later scan must be able to re-dispatch it
            // without re-running the health decode. The SAME entry is also
            // returned to the collector: the scan's final set_library() is
            // built from the local vector, so a store-only write would be
            // clobbered by the decision-less local copy.
            let mut updated: Option<LibraryEntry> = None;
            if saved_decision != e.decision || outcome.is_some() {
                let mut e3 = e.clone();
                e3.decision = saved_decision;
                e3.decision_version = Some(logic_version);
                // The phase-2 verdict, so the next scan's fast path (and the
                // UI) can see whether the source was verified.
                e3.src_health = verdict;
                // Fresh evaluation — the requeue cap starts over.
                e3.requeue_count = 0;
                if let Some(mark) = &outcome {
                    match mark.as_str() {
                        "skip" => {
                            e3.status = "skipped".into();
                            e3.error = Some("자동 스킵 — 로직/폴더 설정에 따라 처리하지 않음 (⟳으로 재큐잉)".into());
                        }
                        "queued" => e3.status = "queued".into(),
                        s if s.starts_with("failed:") => {
                            e3.status = "failed".into();
                            e3.error = Some(format!("quarantined → {}", s["failed:".len()..].trim()));
                        }
                        s if s.starts_with("error:") => {
                            e3.status = "error".into();
                            e3.error = Some(s["error:".len()..].to_string());
                        }
                        _ => {}
                    }
                }
                updated = Some(e3.clone());
                {
                    let mut s = store_t.lock().unwrap_or_else(|p| p.into_inner());
                    if s.library.contains_key(&key) {
                        if let Some(e2) = s.library.get_mut(&key) {
                            *e2 = e3;
                        }
                    } else {
                        s.library.insert(key.clone(), e3);
                    }
                }
                if let Some(mark) = &outcome {
                    match mark.as_str() {
                        "queued" => {
                            SCAN_STATE.lock().unwrap_or_else(|p| p.into_inner()).finished_queued += 1;
                        }
                        "skip" => {
                            SCAN_STATE.lock().unwrap_or_else(|p| p.into_inner()).finished_skipped += 1;
                        }
                        _ => {}
                    }
                }
            }
            (key, outcome, updated)
        }));
    }
    // Collect outcomes as each file's task finishes (streaming: the queue
    // is already filling while this loop is still waiting on the tail).
    // Key -> index map so the per-file status update is O(1) (a linear
    // find per file made a 4k scan O(N^2) = ~16M key comparisons).
    let entry_idx: std::collections::HashMap<String, usize> =
        entries.iter().enumerate().map(|(i, e)| (e.key(), i)).collect();
    let mut queued: Vec<String> = Vec::new();
    let mut skipped: Vec<String> = Vec::new();
    // A single wedged task (e.g. a server-fallback decode parked on
    // uninterruptible I/O, or a health-semaphore permit held by a stuck
    // task) must not block the whole scan forever: the scan holds SCAN_LOCK,
    // so a wedged collect blocks every later scan — the auto-rescan tick
    // included. Bound each task; on timeout or panic abandon it (the task
    // keeps running detached) and let the scan finish. 2026-12-17: a wedged
    // task held a 7428-file scan in phase=health for hours.
    const SCAN_TASK_TIMEOUT_SECS: u64 = 1800;
    let mut abandoned = 0usize;
    for h in handles {
        let task_res = tokio::time::timeout(
            std::time::Duration::from_secs(SCAN_TASK_TIMEOUT_SECS),
            h,
        )
        .await;
        match task_res {
            Ok(Ok((key, outcome, updated))) => {
            let mark = outcome.unwrap_or_default();
            if let Some(&idx) = entry_idx.get(&key) {
                if let Some(e3) = updated {
                    // The task's updated entry is authoritative (status AND the
                    // saved decision / decision_version). Adopting it whole —
                    // a mark-only status patch would drop the decision that the
                    // final set_library() persists from this local vector.
                    entries[idx] = e3;
                } else {
                    let e2 = &mut entries[idx];
                    match mark.as_str() {
                        "skip" => {
                            e2.status = "skipped".into();
                            e2.error = Some("자동 스킵 — 로직/폴더 설정에 따라 처리하지 않음 (⟳으로 재큐잉)".into());
                        }
                        "queued" => e2.status = "queued".into(),
                        s if s.starts_with("failed:") => {
                            e2.status = "failed".into();
                            e2.error = Some(format!("quarantined → {}", s["failed:".len()..].trim()));
                        }
                        s if s.starts_with("error:") => {
                            e2.status = "error".into();
                            e2.error = Some(s["error:".len()..].to_string());
                        }
                        _ => {}
                    }
                }
            }
            match mark.as_str() {
                "queued" => queued.push(key),
                "skip" => skipped.push(key),
                _ => {}
            }
            }
            Ok(Err(join_err)) => {
                eprintln!("[scan] file task panicked: {join_err:?} — scan continues");
            }
            Err(_) => {
                abandoned += 1;
                eprintln!("[scan] file task exceeded {}s — abandoned so the scan can finish", SCAN_TASK_TIMEOUT_SECS);
            }
        }
    }
    if abandoned > 0 {
        eprintln!("[scan] collect finished with {abandoned} abandoned (wedged) task(s)");
    }
    let all = {
        let mut v = entries.clone();
        v.extend(carried);
        if walk_incomplete {
            // An incomplete walk (read_dir failure, dead walk task) silently
            // drops whole subtrees from `entries` — a blind set_library()
            // would ERASE the catalog records of those files (decisions,
            // statuses, requeue counts). Preserve the previous entries of
            // every file this walk could not see. Files the user actually
            // deleted are already gone from the store (folder delete
            // cascades its entries), so nothing stale can be resurrected.
            let seen: std::collections::HashSet<String> =
                v.iter().map(|e| e.key()).collect();
            let keep: Vec<LibraryEntry> = store
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .library
                .values()
                .filter(|e| !seen.contains(&e.key()))
                .cloned()
                .collect();
            if !keep.is_empty() {
                eprintln!(
                    "[scan] walk incomplete — preserving {} catalog entries the walk could not see",
                    keep.len()
                );
                v.extend(keep);
            }
        }
        let mut s = store.lock().unwrap_or_else(|p| p.into_inner());
        s.set_library(v.clone());
        v
    };
    let scanned = entries.len();
    // Mark the scan finished (the UI keeps showing the last-run summary).
    {
        let mut st = SCAN_STATE.lock().unwrap_or_else(|p| p.into_inner());
        st.active = false;
        st.phase = "logic".into();
        st.scanned = scanned;
        st.total = scanned;
        st.finished_queued = queued.len();
        st.finished_skipped = skipped.len();
    }
    persist_catalog(&store);
    Json(json!({
        "count": all.len(),
        "scanned": scanned,
        "queued": queued,
        "skipped": skipped,
        "entries": all,
    }))
    .into_response()
}

/// GET /api/library/scan/progress — live (or last-run) scan progress.
async fn scan_progress(State(_store): State<Store>) -> impl IntoResponse {
    let st = SCAN_STATE.lock().unwrap_or_else(|p| p.into_inner()).clone();
    Json(serde_json::to_value(st).unwrap())
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct TranscodeReq {
    file: String,
    #[serde(default)]
    video_codec: Option<String>,
    #[serde(default)]
    audio_codec: Option<String>,
    #[serde(default)]
    container: Option<String>,
    #[serde(default)]
    crf: Option<u32>,
    /// Percentage of the source video bitrate (1..=500). When set, overrides
    /// `crf` — the job runs capped VBR instead of CRF.
    #[serde(default)]
    bitrate_pct: Option<u32>,
}

fn safe_base(name: &str) -> String {
    let base = name.rsplit(['/', '\\']).next().unwrap_or(name);
    match base.rfind('.') {
        Some(i) if i > 0 => base[..i].to_string(),
        _ => base.to_string(),
    }
}

/// Containers allowed in output filenames and ffmpeg `-f` values. Anything
/// else (a typo, a path-like value, an empty string) falls back to mp4 so a
/// user-supplied `container` can never smuggle separators into a path.
fn safe_container(c: &str) -> String {
    let c = c.trim().to_ascii_lowercase();
    match c.as_str() {
        "mp4" | "mkv" | "webm" | "mov" | "m4v" | "avi" | "ts" | "m4a" | "mp3" | "flac" | "ogg" | "wav" => c,
        _ => "mp4".to_string(),
    }
}

/// A node-supplied file name is only accepted if it can't escape the roots
/// it is joined against: no traversal segments, no absolute paths.
fn bad_filename(name: &str) -> bool {
    name.is_empty() || name.contains("..") || name.starts_with('/')
}

/// Constant-time byte comparison (token check — no timing oracle).
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut x = 0u8;
    for (p, q) in a.iter().zip(b.iter()) {
        x |= p ^ q;
    }
    x == 0
}

/// Optional API auth. When `CT_API_TOKEN` is set, every /api request except
/// /api/health must send `Authorization: Bearer <token>`. Unset = open
/// (local/trusted use); the startup banner warns about that. The layer is
/// applied to all routes (axum 0.7 has no per-path route_layer), so
/// non-/api paths (static frontend) pass straight through.
async fn api_auth(req: Request, next: Next) -> Response {
    let path = req.uri().path().to_string();
    if !path.starts_with("/api") || path == "/api/health" {
        return next.run(req).await;
    }
    let token = std::env::var("CT_API_TOKEN").ok().filter(|s| !s.is_empty());
    if let Some(tok) = &token {
        let ok = req
            .headers()
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|h| h.strip_prefix("Bearer "))
            .map(|h| constant_time_eq(h.as_bytes(), tok.as_bytes()))
            .unwrap_or(false);
        if !ok {
            return (
                StatusCode::UNAUTHORIZED,
                Json(json!({ "error": "unauthorized" })),
            )
                .into_response();
        }
    }
    next.run(req).await
}

/// CORS config: same-origin only by default (the UI ships from this server,
/// so no browser ever needs cross-origin access). CT_CORS_ORIGINS is a
/// comma-separated allow-list for third-party browser frontends.
fn cors_layer() -> CorsLayer {
    match std::env::var("CT_CORS_ORIGINS").ok().filter(|s| !s.is_empty()) {
        Some(list) => {
            let origins: Vec<axum::http::HeaderValue> = list
                .split(',')
                .map(|o| o.trim().to_string())
                .filter(|o| !o.is_empty())
                .filter_map(|o| o.parse().ok())
                .collect();
            CorsLayer::new()
                .allow_origin(origins)
                .allow_methods(vec![
                    axum::http::Method::GET,
                    axum::http::Method::POST,
                    axum::http::Method::PATCH,
                    axum::http::Method::DELETE,
                    axum::http::Method::PUT,
                    axum::http::Method::OPTIONS,
                ])
                .allow_headers(vec![
                    axum::http::header::CONTENT_TYPE,
                    axum::http::header::AUTHORIZATION,
                ])
        }
        None => CorsLayer::new(),
    }
}

/// POST /api/transcode -> {id}
async fn transcode(State(store): State<Store>, Json(req): Json<TranscodeReq>) -> Response {
    // input must exist (and must be a plain name inside uploads/ — no traversal)
    if bad_filename(&req.file) {
        return (StatusCode::BAD_REQUEST, Json(json!({"error": "bad filename"}))).into_response();
    }
    if !uploads_dir().join(&req.file).exists() {
        return (StatusCode::NOT_FOUND, Json(json!({"error": format!("input file not found: {} (must be uploaded via /api/upload first)", req.file)}))).into_response();
    }
    // Resolve a logical name (h264/h265/vp9/...) to a concrete encoder. On the
    // server path there's no HW list, so this maps logical -> canonical software
    // encoder (h265 -> libx265); concrete names (libx264, copy) pass through.
    let requested_vcodec = req.video_codec.unwrap_or_else(|| "libx264".into());
    let (vcodec, _hw) = resolve_video_codec(&requested_vcodec, &[]);
    let acodec = req.audio_codec.unwrap_or_else(|| "aac".into());
    let container = safe_container(&req.container.unwrap_or_else(|| "mp4".into()));

    let out_name = format!("{}_{}_{}.{}", safe_base(&req.file), vcodec.replace("lib", "").replace('-', "_"), container, container);
    let id = uuid::Uuid::new_v4().to_string();
    let input_size = std::fs::metadata(uploads_dir().join(&req.file)).map(|m| m.len()).ok();
    // "% of source" bitrate mode: analyze the source once, compute the target.
    let analysis = probe_full(&uploads_dir().join(&req.file).to_string_lossy()).await;
    let video_bitrate = target_kbps(analysis.video_bit_rate, req.bitrate_pct);
    let job = Job {
        id: id.clone(),
        input_file: req.file.clone(),
        output_file: out_name.clone(),
        video_codec: vcodec.clone(),
        effective_video_codec: vcodec.clone(),
        audio_codec: acodec.clone(),
        container: container.clone(),
        crf: req.crf,
        video_bitrate,
        bitrate_pct: req.bitrate_pct,
        source_bit_rate: analysis.video_bit_rate,
        status: "queued".into(),
        progress: 0.0,
        created_at: now_ms(),
        started_at: None,
        dispatched_at: None,
        finished_at: None,
        error: None,
        input_size,
        output_size: None,
        node_id: None,
        executed_by: "server".into(),
        accelerated: false,
        lib_path: None,
        gpu_device: None,
        post: Vec::new(),
        local_input: None,
        local_output: None,
        kind: "encode".into(),
        health_windows: None,
        healthy: None,
    };
    let job_for_worker = job.clone();
    {
        let mut s = store.lock().unwrap_or_else(|p| p.into_inner());
        s.insert(job);
    }
    let store2 = store.clone();
    tokio::spawn(async move { run_transcode(store2, job_for_worker).await; });
    Json(json!({"id": id})).into_response()
}

async fn list_jobs(State(store): State<Store>) -> impl IntoResponse {
    // The UI's job list shows ENCODE jobs only — health-check jobs are
    // internal pipeline work (they flash through the list and mean nothing
    // to the user).
    let v: Vec<Value> = store
        .lock().unwrap_or_else(|p| p.into_inner())
        .list()
        .into_iter()
        .filter(|j| j.kind == "encode")
        .map(serde_json::to_value)
        .collect::<Result<Vec<_>, _>>()
        .unwrap_or_default();
    Json(Value::Array(v))
}

async fn get_job(State(store): State<Store>, UrlPath(id): UrlPath<String>) -> Response {
    match store.lock().unwrap_or_else(|p| p.into_inner()).get(&id) {
        Some(j) => match serde_json::to_value(j) {
            Ok(v) => Json(v).into_response(),
            Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": e.to_string()}))).into_response(),
        },
        None => (StatusCode::NOT_FOUND, Json(json!({"error": "job not found"}))).into_response(),
    }
}

/// DELETE /api/jobs/:id — cancel a QUEUED job (remove it from the in-memory
/// queue before a node claims it). Running/dispatched jobs are marked
/// cancelled immediately; the executing node picks the flag on its next
/// progress report (≤10s heartbeat) and kills ffmpeg.
async fn cancel_job(State(store): State<Store>, UrlPath(id): UrlPath<String>) -> Response {
    let (st, node_id, lib_path) = {
        let s = store.lock().unwrap_or_else(|p| p.into_inner());
        let j = s.jobs.get(&id);
        (
            j.map(|j| j.status.clone()),
            j.map(|j| j.executed_by.clone()),
            j.and_then(|j| j.lib_path.clone()),
        )
    };
    match st {
        None => (StatusCode::NOT_FOUND, Json(json!({"error": "job not found"}))).into_response(),
        Some(s) if s == "queued" => {
            // Re-arm the entry NOW: a removed queued job used to leave the
            // library row stuck on "queued" until the next scan (the user's
            // "큐 취소했는데 라이브러리에 반영 안됨").
            {
                let mut s = store.lock().unwrap_or_else(|p| p.into_inner());
                if let Some(lp) = &lib_path {
                    s.update_library_entry(lp, |e| {
                        if e.status == "queued" || e.status == "dispatched" {
                            e.status = "pending".into();
                        }
                    });
                }
                s.remove(&id);
            }
            if lib_path.is_some() {
                persist_catalog(&store);
            }
            Json(json!({"ok": true, "cancelled": id})).into_response()
        }
        Some(s) if s == "dispatched" || s == "running" => {
            // Mark cancelled NOW; the node picks the flag on its next
            // progress report (≤10s heartbeat) and kills ffmpeg. Re-arm the
            // entry to pending immediately — the node's final error report
            // keeps the job "cancelled" (kill confirmation) and
            // sweep_redispatch refills the freed slot from pending.
            {
                let mut s = store.lock().unwrap_or_else(|p| p.into_inner());
                if let Some(j) = s.jobs.get_mut(&id) {
                    j.status = "cancelled".into();
                    j.error = Some("사용자 취소 — 중지됨".into());
                    j.finished_at = Some(now_ms());
                }
                if let Some(lp) = &lib_path {
                    s.update_library_entry(lp, |e| {
                        if matches!(e.status.as_str(), "queued" | "running" | "dispatched") {
                            e.status = "pending".into();
                            e.error = None;
                        }
                    });
                }
            }
            if lib_path.is_some() {
                persist_catalog(&store);
            }
            if let Some(nid) = node_id {
                let c = store.lock().unwrap_or_else(|p| p.into_inner()).redis();
                let _ = set_current_job(c, &nid, None).await;
            }
            Json(json!({"ok": true, "cancelled": id})).into_response()
        }
        Some(s) => (
            StatusCode::CONFLICT,
            Json(json!({"error": format!("job is {s}, only queued/running jobs can be cancelled")})),
        )
            .into_response(),
    }
}

/// DELETE /api/jobs/clear — wipe every queued (not-yet-claimed) job in one
/// shot. That's the "undo a mass-queue" button: a scan that auto-queued
/// hundreds of files before the user finished setting up targets. Only
/// `queued` jobs are removed — running/dispatched/done/error entries are
/// kept (a worker may be mid-encode; history stays intact).
async fn clear_jobs(State(store): State<Store>) -> Response {
    let gone = {
        let mut s = store.lock().unwrap_or_else(|p| p.into_inner());
        let queued: Vec<String> = s
            .jobs
            .iter()
            .filter(|(_, j)| j.status == "queued")
            .map(|(id, _)| id.clone())
            .collect();
        for id in &queued {
            s.jobs.remove(id);
        }
        queued.len()
    };
    Json(json!({"ok": true, "cancelled": gone})).into_response()
}

async fn download(UrlPath(name): UrlPath<String>) -> Response {
    // only serve from outputs/, block path traversal
    if name.contains("..") || name.contains('/') || name.contains('\\') {
        return (StatusCode::BAD_REQUEST, Json(json!({"error": "bad filename"}))).into_response();
    }
    let path = outputs_dir().join(&name);
    if !path.exists() {
        return (StatusCode::NOT_FOUND, Json(json!({"error": "file not found"}))).into_response();
    }
    // Stream to the client (chunked) — never buffer a multi-GB output in RAM.
    let mut resp = file_response(&path).await;
    {
        let h = resp.headers_mut();
        h.insert(
            axum::http::header::CONTENT_DISPOSITION,
            format!("attachment; filename={name}").parse().unwrap(),
        );
    }
    resp
}

// ============================================================
//  Node management (distributed transcoding)
// ============================================================

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct RegisterReq {
    name: String,
    #[serde(default)]
    ffmpeg_version: Option<String>,
    #[serde(default)]
    haccels: Option<Vec<String>>,
    #[serde(default)]
    hw_encoders: Option<Vec<String>>,
    #[serde(default)]
    accels: Option<Vec<Accel>>,
    /// Startup diagnostics (probe failures, driver state) — headless nodes.
    #[serde(default)]
    pub diag: Option<Vec<String>>,
    /// Absolute mount roots the node shares with the server's filesystem
    /// (CT_MOUNTS env, comma-separated) — health checks are only routed to
    /// nodes whose mounts cover the source path.
    #[serde(default)]
    mounts: Vec<String>,
    /// Decode worker budget the node was started with (CT_HEALTH_WORKERS).
    /// Used as the initial healthWorkers value on FIRST registration only.
    #[serde(default)]
    health_workers: Option<u32>,
}

/// POST /api/nodes/register — a node announces itself with its ffmpeg capabilities.
/// Idempotent by name: if a node with this name already exists, its capabilities
/// and heartbeat are refreshed and the SAME id is returned (safe to re-register,
/// e.g. after a server restart).
async fn node_register(State(store): State<Store>, Json(req): Json<RegisterReq>) -> Response {
    let (ffmpeg_version, haccels, hw_encoders, accels, diag, mounts) = (
        req.ffmpeg_version.unwrap_or_default(),
        req.haccels.unwrap_or_default(),
        req.hw_encoders.unwrap_or_default(),
        req.accels.unwrap_or_default(),
        req.diag.unwrap_or_default(),
        req.mounts.iter().map(|m| m.trim().to_string()).filter(|m| !m.is_empty() && m.starts_with('/')).collect::<Vec<_>>(),
    );
    // idempotent re-register by name — the id is looked up in Redis, so a
    // node keeps its identity across server (and its own) restarts.
    let mut c = store.lock().unwrap_or_else(|p| p.into_inner()).redis();
    let already: Option<String> = redis::cmd("GET")
        .arg(rk_name(&req.name))
        .query_async(&mut c)
        .await
        .ok()
        .flatten();
    let node = match reg_node(c, &req.name, &ffmpeg_version, &haccels, &hw_encoders, &accels, &diag, &mounts, req.health_workers).await {
        Ok(n) => n,
        Err(e) => return (StatusCode::BAD_GATEWAY, Json(json!({ "error": e }))).into_response(),
    };
    // Registration = (re)start: the node's in-memory job state is empty. Any
    // job the server still believes this node is "running" is now orphaned
    // (without this, a node restart strands the encode forever — the
    // dead-node self-heal only fires for OFFLINE nodes, and this one is back).
    // Requeue them: the restarted node re-claims via its poll, or the 10m
    // dispatched-reset hands them to another node if it never does.
    {
        let mut s = store.lock().unwrap_or_else(|p| p.into_inner());
        let orphaned: Vec<String> = s
            .jobs
            .values()
            .filter(|j| j.node_id.as_deref() == Some(&node.id) && j.status == "running")
            .map(|j| j.id.clone())
            .collect();
        for jid in &orphaned {
            if let Some(j) = s.jobs.get_mut(jid) {
                j.status = "queued".to_string();
                j.progress = 0.0;
                j.started_at = None;
            }
        }
        if !orphaned.is_empty() {
            eprintln!(
                "[CodecTrans] node {} re-registered — requeued {} orphaned running job(s)",
                node.name,
                orphaned.len()
            );
        }
    }
    Json(json!({"nodeId": node.id, "new": already.is_none()})).into_response()
}

/// POST /api/nodes/:id/heartbeat — liveness (+ optional live stats). The
/// body is optional: older node binaries POST without one.
async fn node_heartbeat(
    State(store): State<Store>,
    UrlPath(id): UrlPath<String>,
    body: Option<Json<HeartbeatStats>>,
) -> Response {
    let stats = body.map(|b| b.0).unwrap_or_default();
    let c = store.lock().unwrap_or_else(|p| p.into_inner()).redis();
    match beat_node(c, &id, &stats).await {
        Some(n) => match serde_json::to_value(n) {
            Ok(v) => Json(json!({"ok": true, "node": v})).into_response(),
            Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": e.to_string()}))).into_response(),
        },
        None => (StatusCode::NOT_FOUND, Json(json!({"error": "unknown node"}))).into_response(),
    }
}

/// PATCH /api/nodes/:id — worker settings from the dashboard gear:
/// display name, which accel backends the node may be used for, software
/// fallback toggle, and max concurrent jobs.
#[derive(serde::Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct NodeConfigBody {
    /// New display name (JSON key `name`). `""` clears the override (back to
    /// the registration name); absent leaves it unchanged.
    #[serde(alias = "displayName")]
    pub name: Option<String>,
    /// Backends allowed as workers (empty = all). Absent = unchanged.
    pub enabled_backends: Option<Vec<String>>,
    /// Absent = unchanged.
    pub allow_software: Option<bool>,
    /// Absent = unchanged. Clamped 1..=16.
    pub max_jobs: Option<u32>,
    /// Concurrent pre-encode health checks this node runs (0 = none).
    /// Absent = unchanged. Clamped 0..=16.
    pub health_workers: Option<u32>,
}

async fn node_config_patch(
    State(store): State<Store>,
    UrlPath(id): UrlPath<String>,
    Json(body): Json<NodeConfigBody>,
) -> Response {
    let mut c = store.lock().unwrap_or_else(|p| p.into_inner()).redis();
    // Read current so we can validate + return the merged node.
    let before: NodeHash = match redis::cmd("HGETALL")
        .arg(rk_node(&id))
        .query_async(&mut c)
        .await
    {
        Ok(h) => h,
        Err(e) => {
            return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": e.to_string()})))
                .into_response();
        }
    };
    if before.get("name").is_none() {
        return (StatusCode::NOT_FOUND, Json(json!({"error": "unknown node"}))).into_response();
    }
    let mut pipe = redis::pipe();
    if let Some(name) = &body.name {
        if name.is_empty() {
            pipe.cmd("HDEL").arg(rk_node(&id)).arg("displayName");
        } else {
            pipe.cmd("HSET").arg(rk_node(&id)).arg("displayName").arg(name.as_str());
        }
    }
    if let Some(bk) = &body.enabled_backends {
        // Ignore the backend names the node doesn't actually have.
        let valid: Vec<String> = {
            let accels: Vec<Accel> = serde_json::from_str(before.get("accels").map(|s| s.as_str()).unwrap_or("[]")).unwrap_or_default();
            let have: std::collections::HashSet<&str> = accels.iter().map(|a| a.backend.as_str()).collect();
            bk.iter().filter(|b| have.contains(b.as_str())).cloned().collect()
        };
        pipe.cmd("HSET")
            .arg(rk_node(&id))
            .arg("enabledBackends")
            .arg(serde_json::to_string(&valid).unwrap_or_else(|_| "[]".into()));
    }
    if let Some(sw) = body.allow_software {
        pipe.cmd("HSET").arg(rk_node(&id)).arg("allowSoftware").arg(if sw { "true" } else { "false" });
    }
    if let Some(m) = body.max_jobs {
        pipe.cmd("HSET")
            .arg(rk_node(&id))
            .arg("maxJobs")
            .arg(m.clamp(1, 16).to_string());
    }
    if let Some(h) = body.health_workers {
        pipe.cmd("HSET")
            .arg(rk_node(&id))
            .arg("healthWorkers")
            .arg(h.clamp(0, 16).to_string());
    }
    let _: () = match pipe.query_async(&mut c).await {
        Ok(v) => v,
        Err(e) => {
            return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": e.to_string()})))
                .into_response();
        }
    };
    match hgetall_node(c, &id).await {
        Some(n) => Json(json!({"ok": true, "node": serde_json::to_value(n).unwrap_or_default()}))
            .into_response(),
        None => (StatusCode::NOT_FOUND, Json(json!({"error": "unknown node"}))).into_response(),
    }
}

/// GET /api/nodes — registry (Redis) with live status + acceleration
/// capabilities. Filters: status=online|offline|all (default online),
/// backend=nvenc|qsv|... (has that HW accel), family=h264|av1|... (has an HW
/// encoder for that codec family).
#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct NodeFilter {
    status: Option<String>,
    backend: Option<String>,
    family: Option<String>,
}

async fn list_nodes(State(store): State<Store>, Query(f): Query<NodeFilter>) -> impl IntoResponse {
    let c = store.lock().unwrap_or_else(|p| p.into_inner()).redis();
    let status = f.status.as_deref().unwrap_or("online");
    let mut v: Vec<Value> = list_nodes_redis(c, status, f.backend.as_deref(), f.family.as_deref())
        .await
        .into_iter()
        .map(serde_json::to_value)
        .collect::<Result<Vec<_>, _>>()
        .unwrap_or_default();
    // Per-worker pre-check progress (green bar): merge the current
    // scan's per-node health counters onto each node object.
    let hn = SCAN_STATE
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .health_node
        .clone()
        .unwrap_or_default();
    for val in v.iter_mut() {
        let id = val.get("id").and_then(Value::as_str).map(str::to_string);
        if let (Some(obj), Some(id)) = (val.as_object_mut(), id) {
            if let Some([done, total]) = hn.get(&id) {
                if *total > 0 {
                    obj.insert("healthDone".to_string(), json!(done));
                    obj.insert("healthTotal".to_string(), json!(total));
                }
            }
        }
    }
    Json(Value::Array(v))
}

/// DELETE /api/nodes/:id — remove an OFFLINE node from the registry
/// (retired/ghost machines would otherwise linger forever; there was no
/// other way to purge them — previously it meant hand-editing Redis).
/// Refuses while the node is online; "running" jobs pinned to it are
/// re-queued (same orphan semantics as re-registration) so work isn't lost.
async fn delete_node(State(store): State<Store>, UrlPath(id): UrlPath<String>) -> Response {
    let c = store.lock().unwrap_or_else(|p| p.into_inner()).redis();
    let mut c = c;
    // Existence + liveness in one round-trip.
    let (h, ttl) = match {
        let mut pipe = redis::pipe();
        pipe.cmd("HGETALL").arg(rk_node(&id));
        pipe.cmd("TTL").arg(rk_online(&id));
        pipe.query_async::<Vec<redis::Value>>(&mut c).await
    } {
        Ok(v) => match (
            v.get(0).and_then(|hv| <NodeHash as redis::FromRedisValue>::from_redis_value(hv).ok()),
            v.get(1).and_then(|tv| <i64 as redis::FromRedisValue>::from_redis_value(tv).ok()),
        ) {
            (Some(h), Some(t)) => (h, t),
            (Some(h), None) => (h, -2i64),
            _ => {
                return (StatusCode::NOT_FOUND, Json(json!({"error": "node not found"})))
                    .into_response()
            }
        },
        Err(e) => {
            return (StatusCode::BAD_GATEWAY, Json(json!({"error": e.to_string()})))
                .into_response()
        }
    };
    if ttl > 0 {
        return (
            StatusCode::CONFLICT,
            Json(json!({"error": "node is online — stop it first"})),
        )
            .into_response();
    }
    let name = h.get("name").cloned().unwrap_or_default();
    // Re-queue orphaned running jobs — the deleted node will never claim them.
    let requeued: Vec<String> = {
        let mut s = store.lock().unwrap_or_else(|p| p.into_inner());
        let orphaned: Vec<String> = s
            .jobs
            .values()
            .filter(|j| j.node_id.as_deref() == Some(id.as_str()) && j.status == "running")
            .map(|j| j.id.clone())
            .collect();
        for jid in &orphaned {
            if let Some(j) = s.jobs.get_mut(jid) {
                j.status = "queued".to_string();
                j.progress = 0.0;
                j.started_at = None;
            }
        }
        orphaned
    };
    if !requeued.is_empty() {
        eprintln!(
            "[CodecTrans] node {} deleted — requeued {} orphaned running job(s)",
            name,
            requeued.len()
        );
    }
    let mut pipe = redis::pipe();
    pipe.cmd("SREM").arg(RK_IDS).arg(&id);
    pipe.cmd("DEL").arg(rk_node(&id));
    pipe.cmd("DEL").arg(rk_online(&id));
    if !name.is_empty() {
        pipe.cmd("DEL").arg(rk_name(&name));
    }
    let _: redis::RedisResult<()> = pipe.query_async(&mut c).await;
    Json(json!({"ok": true, "name": name, "requeued": requeued.len()})).into_response()
}

/// GET /api/nodes/discovered — nodes seen on the LAN via mDNS (may not be
/// registered yet). Each carries its name, ip, port and HW encoders.
async fn list_discovered_nodes(State(store): State<Store>) -> impl IntoResponse {
    let v: Vec<Value> = store
        .lock().unwrap_or_else(|p| p.into_inner())
        .list_discovered()
        .into_iter()
        .map(serde_json::to_value)
        .collect::<Result<Vec<_>, _>>()
        .unwrap_or_default();
    Json(Value::Array(v))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SearchReq {
    ip: String,
    #[serde(default)]
    port: Option<u16>,
}

/// POST /api/nodes/search — "server finds a node": probe a node's local API
/// (ip:port) and, if it answers, verify its capabilities and register/refresh
/// it in the registry. The user copies the IP:port the node printed in its
/// terminal and hands it to the server. Idempotent by name, so it merges with
/// the node's own registration once the node connects back to us.
async fn search_node(State(store): State<Store>, Json(req): Json<SearchReq>) -> Response {
    let port = req.port.unwrap_or(8401);
    let base = format!("http://{}:{}", req.ip, port);
    let client = match reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(3))
        .build()
    {
        Ok(c) => c,
        Err(e) => {
            return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e.to_string() }))).into_response();
        }
    };

    // 1. Probe /api/health for the node's name.
    let health = match client.get(format!("{base}/api/health")).send().await {
        Ok(r) if r.status().is_success() => match r.json::<Value>().await {
            Ok(v) => v,
            Err(_) => {
                return (StatusCode::NOT_FOUND, Json(json!({ "error": "node responded but /api/health was unreadable" }))).into_response();
            }
        },
        Ok(r) => {
            return (StatusCode::NOT_FOUND, Json(json!({ "error": format!("no node at {base} (HTTP {})", r.status()) }))).into_response();
        }
        Err(e) => {
            return (StatusCode::NOT_FOUND, Json(json!({ "error": format!("no node at {base} ({e})") }))).into_response();
        }
    };
    let name = health.get("name").and_then(|x| x.as_str()).unwrap_or("node").to_string();

    // 2. Probe /api/capabilities for acceleration capabilities.
    let (ffmpeg_version, haccels, hw_encoders, accels) = match client
        .get(format!("{base}/api/capabilities"))
        .send()
        .await
    {
        Ok(r) if r.status().is_success() => {
            let c: Value = r.json().await.unwrap_or(Value::Null);
            let strs = |k: &str| -> Vec<String> {
                c.get(k)
                    .and_then(|x| x.as_array())
                    .cloned()
                    .unwrap_or_default()
                    .into_iter()
                    .filter_map(|v| v.as_str().map(|s| s.to_string()))
                    .collect()
            };
            (
                c.get("ffmpegVersion").and_then(|x| x.as_str()).map(|s| s.to_string()).unwrap_or_default(),
                strs("haccels"),
                strs("hwEncoders"),
                serde_json::from_value::<Vec<Accel>>(c.get("accels").cloned().unwrap_or(Value::Null))
                    .unwrap_or_default(),
            )
        }
        _ => (String::new(), vec![], vec![], vec![]),
    };

    // 3. Upsert into the Redis registry (idempotent by name).
    let c = store.lock().unwrap_or_else(|p| p.into_inner()).redis();
    let node = match reg_node(c, &name, &ffmpeg_version, &haccels, &hw_encoders, &accels, &[], &[], None).await {
        Ok(n) => n,
        Err(e) => return (StatusCode::BAD_GATEWAY, Json(json!({ "error": e }))).into_response(),
    };

    Json(serde_json::to_value(node).unwrap_or(Value::Null)).into_response()
}

/// GET /api/nodes/:id — one node.
async fn get_node(State(store): State<Store>, UrlPath(id): UrlPath<String>) -> Response {
    let c = store.lock().unwrap_or_else(|p| p.into_inner()).redis();
    match hgetall_node(c, &id).await {
        Some(n) => match serde_json::to_value(n) {
            Ok(v) => Json(v).into_response(),
            Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": e.to_string()}))).into_response(),
        },
        None => (StatusCode::NOT_FOUND, Json(json!({"error": "node not found"}))).into_response(),
    }
}

/// Is this node currently paused (pause-all or per-worker)?
fn is_node_paused(store: &Store, id: &str) -> bool {
    store.lock().unwrap_or_else(|p| p.into_inner()).pause.node_paused(id)
}

/// GET /api/nodes/:id/poll — long-poll (up to 20s) for the next dispatched
/// job. The response also carries the node's worker settings so the node can
/// adapt (e.g. raise/lower its concurrent-job pool).
/// Long-poll claim. The node advertises its FREE HEALTH slots in the query
/// (`?health=N`): when N > 0 (and the node is configured with healthWorkers)
/// a queued health job is offered FIRST — health checks run on their own
/// slots, independent of the encode slots. Otherwise the regular encode
/// claim applies.
#[derive(Deserialize, Default)]
struct PollQuery {
    /// Free pre-encode health slots on the node right now (0 = full or off).
    #[serde(default)]
    health: u32,
}


async fn node_poll(
    State(store): State<Store>,
    UrlPath(id): UrlPath<String>,
    Query(q): Query<PollQuery>,
) -> Response {
    let node = {
        let c = store.lock().unwrap_or_else(|p| p.into_inner()).redis();
        match hgetall_node(c, &id).await {
            Some(n) => n,
            None => return (StatusCode::NOT_FOUND, Json(json!({"error": "unknown node"}))).into_response(),
        }
    };
    let cfg = json!({
        "maxJobs": node.max_jobs,
        "healthWorkers": node.health_workers,
        "enabledBackends": node.enabled_backends.clone(),
        "allowSoftware": node.allow_software,
    });
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    loop {
        // Paused worker: keep the long-poll alive but hand out nothing —
        // it resumes instantly when unpaused (300ms check cadence).
        if is_node_paused(&store, &id) {
            if std::time::Instant::now() >= deadline {
                return Json(json!({"job": null, "healthJob": null, "config": cfg})).into_response();
            }
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            continue;
        }
        // Health first: the node said it has a free slot.
        if q.health > 0 && node.health_workers > 0 {
            // Claim into a LOCAL first: `if let Some(job) = store.lock()…claim()`
            // would keep the std MutexGuard ALIVE across the .await in the
            // body (temporaries in an if-let scrutinee live to the block
            // end) — a std guard across an await makes the future non-Send
            // and breaks axum's Handler bound.
            let health_claimed =
                store.lock().unwrap_or_else(|p| p.into_inner()).claim_health_for_node(&id);
            if let Some(job) = health_claimed {
                // Per-worker pre-check progress (green bar on the dashboard).
                {
                    let mut st = SCAN_STATE.lock().unwrap_or_else(|p| p.into_inner());
                    let e = st
                        .health_node
                        .get_or_insert_with(std::collections::HashMap::new)
                        .entry(id.clone())
                        .or_insert([0, 0]);
                    e[1] += 1;
                }
                let c = store.lock().unwrap_or_else(|p| p.into_inner()).redis();
                // No set_current_job: health runs alongside encodes — the
                // node's "current job" badge stays the encode's.
                let _ = set_job_mapping(c, &job.id, job.lib_path.as_deref(), &id).await;
                return match serde_json::to_value(job) {
                    Ok(v) => Json(json!({"job": null, "healthJob": v, "config": cfg})).into_response(),
                    Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": e.to_string()}))).into_response(),
                };
            }
        }
        let claimed = (|| {
            // Only offer an encode when the node has a free ENCODE slot,
            // counted server-side (dispatched/running — queued jobs are
            // waiting their turn, not running). The node now polls even
            // when its encode slots are full (to reach health jobs), so a
            // blind claim would hand it more work than it can run.
            let inflight = store
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .jobs
                .values()
                .filter(|j| {
                    j.kind == "encode"
                        && j.node_id.as_deref() == Some(id.as_str())
                        && matches!(j.status.as_str(), "dispatched" | "running")
                })
                .count() as u32;
            if inflight >= node.max_jobs {
                return None;
            }
            store.lock().unwrap_or_else(|p| p.into_inner()).claim_for_node(&id)
        })();
        if let Some(job) = claimed {
            let c = store.lock().unwrap_or_else(|p| p.into_inner()).redis();
            let _ = set_job_mapping(c.clone(), &job.id, job.lib_path.as_deref(), &id).await;
            let _ = set_current_job(c, &id, Some(&job.id)).await;
            return match serde_json::to_value(job) {
                Ok(v) => Json(json!({"job": v, "healthJob": null, "config": cfg})).into_response(),
                Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": e.to_string()}))).into_response(),
            };
        }
        if std::time::Instant::now() >= deadline {
            return Json(json!({"job": null, "healthJob": null, "config": cfg})).into_response();
        }
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    }
}

/// Keep the nodes fed: re-dispatch (via their SAVED decisions — no probe,
/// no decode) up to `limit` entries that are still "pending" with an encode
/// decision. Called when a job finishes (a worker slot freed up) so the
/// queue drains continuously instead of in bursts per auto-scan.
async fn sweep_redispatch(store: &Store, limit: usize) {
    // Only re-dispatch decisions made under the CURRENT logic version —
    // a settings save bumps the version, and stale decisions must wait for
    // the scan to re-evaluate them (a newly added filter would otherwise
    // be bypassed by this fast path between scans).
    let logic_version = load_lib_cfg().logic_version;
    let candidates: Vec<LibraryEntry> = {
        let s = store.lock().unwrap_or_else(|p| p.into_inner());
        s.library
            .values()
            .filter(|e| {
                e.status == "pending"
                    && e.decision.as_ref().is_some_and(|d| !d.is_empty())
                    && e.decision_version.unwrap_or(0) >= logic_version
            })
            .cloned()
            .take(limit)
            .collect()
    };
    for e in candidates {
        // Queue cap — stop topping up once the queue is full.
        if active_job_count(store) >= max_queued() {
            break;
        }
        let Some(d) = e
            .decision
            .as_ref()
            .and_then(|s| serde_json::from_str::<SavedDecision>(s).ok())
        else {
            continue;
        };
        if let Ok(true) = dispatch_lib_job(store, &e, &d.target, &d.post, d.hw_only).await {
            let key = e.key();
            let mut s = store.lock().unwrap_or_else(|p| p.into_inner());
            s.update_library_entry(&key, |en| {
                en.status = "queued".into();
            });
        }
        // Ok(false)/Err (all busy / hw-only without a capable node online):
        // stays pending — the next completion or scan retries it.
    }
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct ReportReq {
    job_id: String,
    status: String,
    #[serde(default)]
    progress: Option<f64>,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    output_file: Option<String>,
    #[serde(default)]
    output_size: Option<u64>,
    /// Local fast path: the node (same filesystem as the server) already
    /// moved the finished file into the server's outputs/ dir — no upload
    /// happened; the server verifies it and runs the post-plan.
    #[serde(default)]
    local_stage: Option<bool>,
    /// Health-job verdict: true = the source decoded clean in every window.
    #[serde(default)]
    healthy: Option<bool>,
}

/// POST /api/nodes/:id/report — a node reports job progress / completion.
async fn node_report(State(store): State<Store>, UrlPath(id): UrlPath<String>, Json(req): Json<ReportReq>) -> Response {
    let req_error = req.error.clone();
    let was_cancelled = store
        .lock().unwrap_or_else(|p| p.into_inner())
        .jobs
        .get(&req.job_id)
        .map(|j| j.status == "cancelled")
        .unwrap_or(false);
    {
        let mut s = store.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(j) = s.jobs.get_mut(&req.job_id) {
            if !was_cancelled {
                // A cancelled job keeps its status — the node's final
                // "error" report is just the kill confirmation.
                j.status = req.status.clone();
                if let Some(e) = req.error {
                    j.error = Some(e);
                }
            }
            // Per-worker pre-check progress: a health job reached a
            // terminal state (done or error) — count it for the node.
            if !was_cancelled
                && j.kind == "health"
                && (req.status == "done" || req.status == "error")
            {
                let mut st = SCAN_STATE.lock().unwrap_or_else(|p| p.into_inner());
                if let Some(hn) = st.health_node.as_mut() {
                    if let Some(e) = hn.get_mut(&id) {
                        e[0] += 1;
                    }
                }
            }
            if let Some(p) = req.progress {
                j.progress = p.clamp(0.0, 1.0);
            }
            if let Some(ref o) = req.output_file {
                j.output_file = o.clone();
            }
            if let Some(sz) = req.output_size {
                j.output_size = Some(sz);
            }
            if req.status == "done" || req.status == "error" {
                j.finished_at = Some(now_ms());
            }
            if let Some(h) = req.healthy {
                j.healthy = Some(h);
            }
            if req.status == "running" && j.started_at.is_none() {
                j.started_at = Some(now_ms());
            }
        }
    }
    if req.status == "done" || req.status == "error" {
        let c = store.lock().unwrap_or_else(|p| p.into_inner()).redis();
        let _ = set_current_job(c, &id, None).await;
    }
    // Keep the nodes fed: a worker slot just freed up — re-dispatch
    // (saved-decision, no re-decode) pending entries that are waiting, so
    // the slot is filled within seconds instead of the next 5-minute
    // auto-scan.
    if req.status == "done" || req.status == "error" {
        sweep_redispatch(&store, 4).await;
    }
    // Local fast path: a same-filesystem node moved the finished file
    // straight into outputs/ (no upload) — verify it and run the shared
    // lib-job post-plan.
    if req.status == "done" && req.local_stage.unwrap_or(false) && !was_cancelled {
        if let Some(oon) = &req.output_file {
            let p = outputs_dir().join(oon);
            let expected = req.output_size.unwrap_or(0);
            let sz = wait_file_size(&p, expected).await;
            if expected == 0 || sz != expected {
                let _ = std::fs::remove_file(&p);
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({"error": format!("local stage verify failed: expected {expected}, got {sz}")})),
                )
                    .into_response();
            }
            // lib_path: in-memory job, else the Redis claim mapping (the
            // job may have been wiped by a server restart mid-encode).
            let recovered = {
                let s = store.lock().unwrap_or_else(|p| p.into_inner());
                s.jobs.get(&req.job_id).and_then(|j| j.lib_path.clone())
            };
            let lp_eff = if recovered.as_deref().map(str::is_empty).unwrap_or(true) {
                let c = store.lock().unwrap_or_else(|p| p.into_inner()).redis();
                get_job_mapping(c, &req.job_id)
                    .await
                    .and_then(|m| m.into_iter().find(|(k, _)| k == "lib_path").map(|(_, v)| v))
                    .filter(|l| !l.is_empty())
            } else {
                recovered
            };
            return finish_lib_job(&store, req.job_id.clone(), oon.clone(), sz, lp_eff).await;
        }
    }
    // Library-automation job failed → mark the entry so a rescan re-queues it.
    // A user-cancelling stop re-arms the entry as plain pending instead.
    if req.status == "error" {
        let (lp, cancelled, kind) = {
            let s = store.lock().unwrap_or_else(|p| p.into_inner());
            let j = s.jobs.get(&req.job_id);
            (
                j.and_then(|j| j.lib_path.clone()),
                j.map(|j| j.status == "cancelled").unwrap_or(false),
                j.map(|j| j.kind.clone()).unwrap_or_else(|| "encode".into()),
            )
        };
        // HEALTH jobs never park the entry — the scan's health phase owns
        // the failure handling (it re-runs the check on the server).
        if kind == "encode" {
            if let Some(lp) = lp {
                {
                    let mut s = store.lock().unwrap_or_else(|p| p.into_inner());
                    s.update_library_entry(&lp, |e| {
                        if cancelled {
                            e.status = "pending".into();
                            e.error = None;
                        } else {
                            e.status = "error".into();
                            e.error = req_error;
                        }
                    });
                }
                // (lock dropped — persist_catalog re-acquires it)
                persist_catalog(&store);
            }
        }
    }
    let cancel = was_cancelled
        || store
            .lock().unwrap_or_else(|p| p.into_inner())
            .jobs
            .get(&req.job_id)
            .map(|j| j.status == "cancelled")
            .unwrap_or(false);
    Json(json!({"ok": true, "cancel": cancel})).into_response()
}

/// GET /api/nodes/:id/file/:name (or /*name for library subpaths) — a node
/// fetches an input file from the server. Uploads first; library jobs pull
/// straight from the storage root (name is then a relative path with slashes).
async fn node_fetch_file(State(store): State<Store>, UrlPath((_id, name)): UrlPath<(String, String)>) -> Response {
    let _ = _id;
    if bad_filename(&name) {
        return (StatusCode::BAD_REQUEST, Json(json!({"error": "bad filename"}))).into_response();
    }
    let path = {
        // 1) uploads (manual test flow)
        let up = uploads_dir().join(&name);
        if up.is_file() {
            Some(up)
        } else {
            // 2) catalog key "{folder_id}/{rel}" -> registered folder
            name.split_once('/')
                .and_then(|(fid, rel)| {
                    load_lib_cfg()
                        .folders
                        .iter()
                        .find(|f| f.id == fid)
                        .map(|f| PathBuf::from(f.path.clone()).join(rel))
                })
                .filter(|p| p.is_file())
                .or_else(|| {
                    // 3) legacy: relative to the storage root
                    let root = store.lock().unwrap_or_else(|p| p.into_inner()).storage_root().to_string();
                    let rp = PathBuf::from(root).join(&name);
                    rp.is_file().then_some(rp)
                })
        }
    };
    match path {
        // Stream straight from disk (content-length + chunked reads) — a
        // multi-GB library source must never be buffered in RAM.
        Some(p) => file_response(&p).await,
        None => (StatusCode::NOT_FOUND, Json(json!({"error": "not found"}))).into_response(),
    }
}

/// Stream a file as an octet-stream response with Content-Length, reading in
/// 1 MiB chunks from disk (never buffered whole).
///
/// IMPORTANT: the body must be built with async/await (`AsyncReadExt::read`
/// inside `stream::unfold`), NOT a hand-rolled `Stream::poll_next` that calls
/// `tokio::fs::File::poll_read` via `Pin::new`. The hand-rolled variant
/// loses the waker after the first `Pending` (tokio::fs dispatches to the
/// blocking pool) and the connection is dropped with ZERO response bytes —
/// clients see "empty reply from server" / connection reset while every
/// 404/200-without-file path looks fine. Regression-tested with
/// /tmp/axum-repro (variants c=broken, e=working).
async fn file_response(path: &std::path::Path) -> Response {
    match tokio::fs::File::open(path).await {
        Ok(f) => {
            let len = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
            let mut headers = axum::http::HeaderMap::new();
            headers.insert(
                axum::http::header::CONTENT_TYPE,
                "application/octet-stream".parse().unwrap(),
            );
            headers.insert(
                axum::http::header::CONTENT_LENGTH,
                len.to_string().parse().unwrap(),
            );
            let stream = futures_util::stream::unfold(f, |mut f| async move {
                let mut buf = vec![0u8; 1 << 20]; // 1 MiB chunk
                match tokio::io::AsyncReadExt::read(&mut f, &mut buf).await {
                    Ok(0) => None,
                    Ok(n) => { buf.truncate(n); Some((Ok(bytes::Bytes::from(buf)), f)) }
                    Err(e) => Some((Err(e), f)),
                }
            });
            (
                StatusCode::OK,
                headers,
                axum::body::Body::from_stream(stream),
            )
                .into_response()
        }
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": e.to_string()}))).into_response(),
    }
}

/// Wait until a file's on-disk size equals `expected`. This host shows
/// write-size metadata lag after buffered writes (write() returns Ok before
/// the size catches up — reproducible with `examples/fstest`), so stat once
/// more for up to ~2s after rename/copy before trusting the size.
/// Wait (non-blocking) until the file reports `expected` bytes — on some NAS
/// filesystems the size metadata lags the final write. Async: a job-completion
/// burst must not park tokio worker threads on std::thread::sleep.
async fn wait_file_size(path: &std::path::Path, expected: u64) -> u64 {
    for _ in 0..40 {
        if let Ok(len) = tokio::fs::metadata(path).await.map(|m| m.len()) {
            if len == expected {
                return len;
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    tokio::fs::metadata(path).await.map(|m| m.len()).unwrap_or(0)
}

/// POST /api/nodes/:id/result — a node uploads a finished output (multipart:
/// fields `file`, `jobId`, `outputFile`). Stored in the server's outputs/.
/// The `file` field is streamed to a temp file on disk (not held in RAM), then
/// renamed to the declared `outputFile` — safe for multi-GB outputs.
async fn node_result(State(store): State<Store>, UrlPath(id): UrlPath<String>, mut mp: Multipart) -> Response {
    let mut job_id: Option<String> = None;
    let mut out_name: Option<String> = None;
    // Temp destination for the large `file` field (renamed once we know outputFile).
    let tmp_path = outputs_dir().join(format!(".inprogress_{}_{}", id, uuid::Uuid::new_v4()));
    let mut tmp_size: u64 = 0;
    let mut got_file = false;
    while let Ok(Some(field)) = mp.next_field().await {
        // dispatch on the FORM FIELD name ("file"/"jobId"/"outputFile"),
        // not the uploaded file's base name.
        let field_name = field.name().unwrap_or("").to_string();
        match field_name.as_str() {
            "file" => {
                let mut file = match tokio::fs::File::create(&tmp_path).await {
                    Ok(f) => f,
                    Err(e) => {
                        eprintln!("[node_result] create temp failed (node {id}, tmp {}): {e}", tmp_path.display());
                        return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": format!("create temp: {e}")}))).into_response();
                    },
                };
                let mut ok = true;
                let mut stream = field;
                while let Some(chunk) = stream.next().await {
                    match chunk {
                        Ok(bytes) => {
                            tmp_size += bytes.len() as u64;
                            if let Err(e) = file.write_all(&bytes).await {
                                eprintln!("[node_result] write {id}: {e}");
                                ok = false;
                                break;
                            }
                        }
                        Err(e) => {
                            eprintln!("[node_result] read {id}: {e}");
                            ok = false;
                            break;
                        }
                    }
                }
                if !ok {
                    let _ = std::fs::remove_file(&tmp_path);
                    return (StatusCode::BAD_REQUEST, Json(json!({ "error": "failed to store file" }))).into_response();
                }
                // A torn connection can deliver a file part with an empty
                // body (clean EOF at the part boundary) — never accept a
                // 0-byte output: it would be "moved next to the source" and
                // marked done with a corrupt artifact.
                if tmp_size == 0 {
                    eprintln!("[node_result] torn upload: node {id} delivered a 0-byte file (tmp {})", tmp_path.display());
                    let _ = std::fs::remove_file(&tmp_path);
                    return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": "uploaded file is empty (torn upload)" }))).into_response();
                }
                // This host shows write-size metadata lag after buffered
                // writes (write() returns Ok before the on-disk size
                // catches up — reproducible with examples/fstest). Force the
                // size to be committed before we rename + stat the file.
                if let Err(e) = file.sync_all().await {
                    eprintln!("[node_result] sync {id}: {e}");
                }
                got_file = true;
            }
            "jobId" => {
                if let Ok(b) = field.bytes().await {
                    job_id = Some(String::from_utf8_lossy(&b).to_string());
                }
            }
            "outputFile" => {
                if let Ok(b) = field.bytes().await {
                    out_name = Some(String::from_utf8_lossy(&b).to_string());
                }
            }
            _ => {}
        }
    }
    let job_id = match job_id {
        Some(x) => x,
        None => { let _ = std::fs::remove_file(&tmp_path); return (StatusCode::BAD_REQUEST, Json(json!({"error": "missing jobId"}))).into_response(); }
    };
    let out_name = match out_name {
        Some(x) => x,
        None => { let _ = std::fs::remove_file(&tmp_path); return (StatusCode::BAD_REQUEST, Json(json!({"error": "missing outputFile"}))).into_response(); }
    };
    if out_name.contains("..") || out_name.contains('/') || out_name.contains('\\') {
        let _ = std::fs::remove_file(&tmp_path);
        return (StatusCode::BAD_REQUEST, Json(json!({"error": "bad filename"}))).into_response();
    }
    if !got_file {
        let _ = std::fs::remove_file(&tmp_path);
        return (StatusCode::BAD_REQUEST, Json(json!({ "error": "missing file" }))).into_response();
    }
    // A cancelled job's upload must not materialize: the user stopped this
    // attempt — discard the staged artifact and leave the catalog untouched.
    {
        let st = store.lock().unwrap_or_else(|p| p.into_inner()).jobs.get(&job_id).map(|j| j.status.clone());
        if st.as_deref() == Some("cancelled") {
            let _ = std::fs::remove_file(&tmp_path);
            return Json(json!({ "ok": true, "ignored": "cancelled" })).into_response();
        }
    }
    let path = outputs_dir().join(&out_name);
    if let Err(e) = std::fs::rename(&tmp_path, &path) {
        eprintln!("[node_result] staging rename FAILED {out_name}: {e} (tmp {} -> {})", tmp_path.display(), path.display());
        let _ = std::fs::remove_file(&tmp_path);
        return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": format!("write {e}") }))).into_response();
    }
    // Verify the on-disk size actually reached tmp_size before trusting the
    // artifact (write-size metadata lag on this host — see wait_file_size).
    let sz_on_disk = wait_file_size(&path, tmp_size).await;
    if sz_on_disk != tmp_size {
        eprintln!("[node_result] VERIFY FAIL {out_name}: expected {tmp_size} on-disk={sz_on_disk} job={job_id}");
        let _ = std::fs::remove_file(&path);
        return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": "uploaded file size mismatch (corrupt upload)" }))).into_response();
    }
    let size = tmp_size;
    // Library-automation jobs land next to the source file, not in outputs/.
    // A job missing from memory (server restarted mid-encode) is recovered
    // from the Redis claim mapping — otherwise the finished artifact would
    // orphan in outputs/ and the entry would sit "running" forever.
    let mut lp: Option<String> = None;
    {
        let mut s = store.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(j) = s.jobs.get_mut(&job_id) {
            j.output_file = out_name.clone();
            j.output_size = Some(size);
            lp = j.lib_path.clone();
        }
    }
    if lp.as_deref().map(str::is_empty).unwrap_or(true) {
        let c = store.lock().unwrap_or_else(|p| p.into_inner()).redis();
        if let Some(map) = get_job_mapping(c, &job_id).await {
            if let Some(l) = map
                .into_iter()
                .find(|(k, _)| k == "lib_path")
                .map(|(_, v)| v)
            {
                if !l.is_empty() {
                    eprintln!("[node_result] job {job_id} lost (server restart) — lib_path recovered from Redis");
                    lp = Some(l);
                }
            }
        }
    }
    if let Some(lp) = &lp {
        if !lp.is_empty() {
            return finish_lib_job(&store, job_id.clone(), out_name.clone(), size, Some(lp.clone())).await;
        }
    }
    Json(json!({"ok": true, "file": out_name, "size": size})).into_response()
}


/// Post-arrival handling for LIBRARY jobs: the finished artifact is staged
/// in outputs/ under `out_name` (`size` bytes, verified by the caller).
/// Stage it next to the source, execute the post-encode plan IN CHAIN
/// ORDER (verify/replace/saveHere/requeue), update the catalog. Shared by
/// the upload path (node_result) and the local fast path (a same-filesystem
/// node that moved the file itself and reported `localStage` — node_report).
async fn finish_lib_job(store: &Store, job_id: String, out_name: String, size: u64, lp_override: Option<String>) -> Response {
    let lp = lp_override
        .filter(|l| !l.is_empty())
        .or_else(|| {
            store
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .jobs
                .get(&job_id)
                .and_then(|j| j.lib_path.clone())
                .filter(|lp| !lp.is_empty())
        });
    let Some(lp) = lp else {
        return Json(json!({"ok": true, "file": out_name, "size": size})).into_response();
    };
    let Some(src) = resolve_lib_source(&lp, store) else {
        return Json(json!({"ok": true, "file": out_name, "size": size})).into_response();
    };
    let path = outputs_dir().join(out_name.clone());
    let (post_plan, src_dur) = {
        let s = store.lock().unwrap_or_else(|p| p.into_inner());
        let jp = s.jobs.get(&job_id).map(|j| j.post.clone()).unwrap_or_default();
        let sd = s.library.get(&lp).and_then(|e| e.duration);
        (jp, sd)
    };
    let src_name = src.file_name().and_then(|x| x.to_str()).unwrap_or("").to_string();
    let fail = |msg: String, lp: &str, job_id: &str, store: &Store| -> Response {
        {
            let mut s = store.lock().unwrap_or_else(|p| p.into_inner());
            s.update_library_entry(&lp, |e| {
                e.status = "error".into();
                e.error = Some(msg.clone());
                e.reencoded = None;
                e.new_size = None;
                e.new_codec = None;
            });
            if let Some(j) = s.jobs.get_mut(job_id) {
                j.status = "error".into();
                j.error = Some(msg.clone());
                j.output_size = None;
            }
        }
        persist_catalog(store);
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": msg })),
        )
            .into_response()
    };
    // Stage next to the source (never on top of it) so a failed
    // health check can't corrupt the original.
    let dest = src
        .parent()
        .map(|d| d.join(out_name.clone()))
        .unwrap_or_else(|| PathBuf::from(out_name.clone()));
    if let Some(dir) = dest.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    // rename fails across devices (e.g. outputs on /, storage on
    // /tmp or a NAS mount) — fall back to copy + delete.
    let renamed = std::fs::rename(&path, &dest).is_ok();
    let moved = renamed || {
        let ok = std::fs::copy(&path, &dest).is_ok();
        if ok {
            let _ = std::fs::remove_file(&path);
        }
        ok
    };
    // The artifact is only "done" when the DEST file's size is
    // verified equal to the uploaded size — never before.
    let dsize = wait_file_size(&dest, size).await;
    if !moved || dsize != size {
        eprintln!("[node_result] VERIFY FAIL dest {out_name}: moved={moved} dest_size={dsize} expected={size} job={job_id}");
        let _ = std::fs::remove_file(&dest);
        let _ = std::fs::remove_file(&path);
        return fail(format!("output file failed size verification (got {dsize}, expected {size})"), &lp, &job_id, store);
    }
    let mut replaced = false;
    let mut requeue = false;
    // Execute the post-encode plan IN CHAIN ORDER. A failed
    // health check stops the chain (don't replace a corrupt
    // file with the original) and either errors the entry or
    // sends it back to the queue, per the verify node's
    // on-failure choice.
    for op in &post_plan {
        match op {
            PostOp::Verify { mode, value, on_failure } => {
                // Sampling: "all" checks every file; "pct" a
                // random subset; "every" every Nth (stable key
                // hash) — so a 10k-file folder isn't probed
                // file by file.
                if !verify_selected(&lp, mode.as_deref(), *value) {
                    continue;
                }
                // The file must probe as a real video — a video
                // stream present, positive duration, and at
                // least half the source's length (a truncated/
                // corrupt encode shows up here, not after the
                // user hits play).
                let info = probe_full(&dest.to_string_lossy()).await;
                let odur = info.duration.unwrap_or(0.0);
                let ok_video = info.video_codec.is_some() && odur > 0.0;
                let ok_dur = match src_dur {
                    Some(sd) if sd > 0.0 => odur >= sd * 0.5,
                    _ => true,
                };
                if !ok_video || !ok_dur {
                    let vdbg = info
                        .video_codec
                        .clone()
                        .unwrap_or_else(|| "<none>".into());
                    eprintln!("[node_result] HEALTHCHECK FAIL {out_name}: video={vdbg} out_dur={odur} src_dur={src_dur:?} job={job_id}");
                    let _ = std::fs::remove_file(&dest);
                    if on_failure.as_deref() == Some("failFolder") {
                        // Quarantine the SOURCE in the fail
                        // folder (settings) instead of
                        // erroring/requeueing.
                        let entry = store.lock().unwrap_or_else(|p| p.into_inner()).library.get(&lp).cloned();
                        if let Some(en) = entry {
                            match move_to_fail_folder(
                                &store,
                                &en,
                                &format!(
                                    "output verify failed: video={vdbg} duration={odur}s (source {src_dur:?}s)"
                                ),
                            ) {
                                Ok(fp) => {
                                    {
                                        let mut s = store.lock().unwrap_or_else(|p| p.into_inner());
                                        let msg = format!(
                                            "출력 검증 실패 — 실패 보관함으로 이동: {}",
                                            fp.display()
                                        );
                                        s.update_library_entry(&lp, |e| {
                                            e.status = "failed".into();
                                            e.error = Some(msg.clone());
                                            e.reencoded = None;
                                            e.new_size = None;
                                            e.new_codec = None;
                                        });
                                        if let Some(j) = s.jobs.get_mut(&job_id) {
                                            j.status = "error".into();
                                            j.error = Some(msg.clone());
                                            j.output_size = None;
                                        }
                                    }
                                    persist_catalog(&store);
                                    return (
                                        StatusCode::INTERNAL_SERVER_ERROR,
                                        Json(json!({ "error": "health check failed — quarantined to fail folder" })),
                                    )
                                        .into_response();
                                }
                                Err(m) => eprintln!("[node_result] failFolder move failed: {m} — plain error"),
                            }
                        }
                    }
                    if on_failure.as_deref() == Some("requeue") {
                        // Back to the queue — the next scan
                        // dispatches a fresh attempt.
                        let msg = format!(
                            "health check failed: output video={vdbg} duration={odur}s (source {src_dur:?}s) — requeued"
                        );
                        {
                            let mut s = store.lock().unwrap_or_else(|p| p.into_inner());
                            s.update_library_entry(&lp, |e| {
                                e.status = "pending".into();
                                e.error = Some(msg.clone());
                                e.reencoded = None;
                                e.new_size = None;
                                e.new_codec = None;
                            });
                            if let Some(j) = s.jobs.get_mut(&job_id) {
                                j.status = "error".into();
                                j.error = Some(msg.clone());
                                j.output_size = None;
                            }
                        }
                        persist_catalog(&store);
                        return (
                            StatusCode::INTERNAL_SERVER_ERROR,
                            Json(json!({ "error": "health check failed — requeued" })),
                        )
                            .into_response();
                    }
                    return fail(format!("health check failed: output video={vdbg} duration={odur}s (source {src_dur:?}s)"), &lp, &job_id, store);
                }
            }
            PostOp::Replace => {
                // Full replace: the finished file takes the
                // SOURCE path and the original is deleted —
                // no backup (a kept backup defeats the point:
                // the disk space has to actually shrink).
                // rename overwrites the destination atomically
                // on POSIX; on targets where it refuses an
                // existing destination, remove and move again.
                let r0 = std::fs::rename(&dest, &src).is_ok();
                let r1 = if !r0 {
                    if !src.exists() {
                        false
                    } else if std::fs::remove_file(&src).is_ok() {
                        std::fs::rename(&dest, &src).is_ok()
                    } else {
                        false
                    }
                } else {
                    true
                };
                if !r1 || wait_file_size(&src, size).await != size {
                    eprintln!("[node_result] REPLACE FAILED {src_name}: r0={r0} r1={r1} dest={} src={} size={size} job={job_id}", dest.display(), src.display());
                    // The original may already be gone — best
                    // effort: restore it from the finished file
                    // (same content, at least the path exists).
                    if !src.exists() {
                        let _ = std::fs::rename(&dest, &src);
                    }
                    return fail(format!("replace failed while moving output onto {src_name}"), &lp, &job_id, store);
                }
                replaced = true;
                {
                    let mut s = store.lock().unwrap_or_else(|p| p.into_inner());
                    let eff = s
                        .jobs
                        .get(&job_id)
                        .map(|j| j.effective_video_codec.clone());
                    s.update_library_entry(&lp, |e| {
                        e.status = "done".into();
                        // The finished file now lives at the SOURCE path.
                        e.reencoded = Some(src_name.clone());
                        e.new_size = Some(size);
                        e.new_codec = eff;
                        e.error = None;
                    });
                }
            }
            PostOp::SaveHere => {
                // Library jobs already stage the output next
                // to the source — the explicit node just
                // documents the intent on the graph.
            }
            PostOp::Requeue => {
                // After the rest of the plan: back to the
                // queue (a rescan re-dispatches the entry).
                requeue = true;
            }
            PostOp::Cmd { cmd, timeout } => {
                // User extension hook (post-processing command). Runs
                // in chain order with CT_OUTPUT/CT_INPUT/CT_STATUS env
                // vars. NON-FATAL: a failure or timeout logs a warning
                // and the chain continues — the file's fate must never
                // depend on a user script.
                if cmd.trim().is_empty() {
                    continue;
                }
                // Clone the entry out of the lock BEFORE the await (never
                // hold the store lock across an async command).
                let entry = store
                    .lock().unwrap_or_else(|p| p.into_inner())
                    .library
                    .get(&lp)
                    .cloned();
                if let Some(en) = entry {
                    let src_str = src.to_string_lossy().into_owned();
                    let mut env = cmd_env(&en, Some(&src_str));
                    env.push(("CT_OUTPUT".into(), dest.to_string_lossy().into_owned()));
                    env.push(("CT_OUTPUT_NAME".into(), out_name.clone()));
                    env.push((
                        "CT_OUTPUT_SIZE_MB".into(),
                        (size as f64 / 1_048_576.0).to_string(),
                    ));
                    env.push(("CT_INPUT".into(), src_str.clone()));
                    env.push(("CT_INPUT_NAME".into(), src_name.clone()));
                    env.push(("CT_STATUS".into(), "done".into()));
                    match run_cmd(cmd, *timeout, env).await {
                        Ok(true) => {}
                        Ok(false) => eprintln!(
                            "[logic] postCmd exited non-zero (non-fatal) for {out_name} job={job_id}"
                        ),
                        Err(why) => eprintln!(
                            "[logic] postCmd failed (non-fatal) for {out_name} job={job_id}: {why}"
                        ),
                    }
                }
            }
        }
    }
    if !replaced {
        // A LATE result must not resurrect an entry the user (or the
        // requeue cap) parked as error/failed — the finished artifact
        // stays staged next to the source, but the entry's fate holds.
        let parked = {
            let s = store.lock().unwrap_or_else(|p| p.into_inner());
            s.library
                .get(&lp)
                .map(|e| matches!(e.status.as_str(), "error" | "failed"))
                .unwrap_or(false)
        };
        if !parked {
            let mut s = store.lock().unwrap_or_else(|p| p.into_inner());
            let eff = s
                .jobs
                .get(&job_id)
                .map(|j| j.effective_video_codec.clone());
            s.update_library_entry(&lp, |e| {
                e.status = "done".into();
                e.reencoded = Some(out_name.clone());
                e.new_size = Some(size);
                e.new_codec = eff;
                e.error = None;
            });
        } else {
            eprintln!("[finish] late result for parked entry {lp} — entry left untouched");
        }
    }
    if requeue {
        // Configurable cap (settings tab): a DETERMINISTIC post-encode
        // failure (e.g. the srcHealth gate on a corrupted source) would
        // otherwise re-encode the same file forever — the saved decision
        // replays encode+requeue on every scan.
        let limit = effective_requeue_limit();
        let mut s = store.lock().unwrap_or_else(|p| p.into_inner());
        // A LATE result can land on an entry the user (or the cap below)
        // already parked — never drag it back into the queue.
        let parkable = s
            .library
            .get(&lp)
            .map(|e| e.status == "done")
            .unwrap_or(false);
        let parked = s
            .library
            .get(&lp)
            .map(|e| e.requeue_count + 1 >= limit)
            .unwrap_or(false);
        s.update_library_entry(&lp, |e| {
            if e.status != "done" {
                eprintln!("[finish] requeue ignored — {lp} is now \"{}\"", e.status);
                return;
            }
            e.requeue_count += 1;
            if e.requeue_count >= limit {
                // Park it as error for review; keep the latest staged
                // artifact next to the source.
                e.status = "error".into();
                e.error = Some(format!(
                    "재큐잉 제한({limit}회) — 인코딩 후 헬스 재검사가 계속 실패해 재인코딩이 반복됩니다. 원본 손상 가능성, 파일을 확인하세요. (마지막 산출물: {out_name})"
                ));
                e.decision = None;
                e.requeue_count = 0;
                e.reencoded = Some(out_name.clone());
                e.new_size = Some(size);
            } else {
                e.status = "pending".into();
            }
        });
        if parked && parkable {
            eprintln!("[finish] requeue limit ({limit}) reached for {lp} — parked as error (artifact kept: {out_name})");
        }
    }
    // (lock dropped — persist_catalog re-acquires it)
    persist_catalog(&store);
    Json(json!({"ok": true, "file": out_name, "size": size})).into_response()
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct DispatchReq {
    file: String,
    #[serde(default)]
    video_codec: Option<String>,
    #[serde(default)]
    audio_codec: Option<String>,
    #[serde(default)]
    container: Option<String>,
    #[serde(default)]
    crf: Option<u32>,
    /// Percentage of the source video bitrate (1..=500). Overrides `crf`.
    #[serde(default)]
    bitrate_pct: Option<u32>,
    #[serde(default)]
    node_id: Option<String>,
    /// If true, use the requested video_codec verbatim (no HW auto-rewrite).
    #[serde(default)]
    force_codec: Option<bool>,
}

/// POST /api/dispatch — create a transcode job targeted at a node. The target
/// node's best HW encoder for the requested codec family is auto-selected.
async fn dispatch(State(store): State<Store>, Json(req): Json<DispatchReq>) -> Response {
    if !uploads_dir().join(&req.file).exists() {
        return (StatusCode::NOT_FOUND, Json(json!({"error": format!("input not found: {}", req.file)}))).into_response();
    }
    let vcodec = req.video_codec.unwrap_or_else(|| "h264".into());
    let acodec = req.audio_codec.unwrap_or_else(|| "aac".into());
    let container = req.container.unwrap_or_else(|| "mp4".into());

    let (node_id, node_name, effective, accelerated, gpu_device) = {
        let c = store.lock().unwrap_or_else(|p| p.into_inner()).redis();
        let online = list_nodes_redis(c, "online", None, None).await;
        let counts = active_jobs_by_node(&store, None);
        let idx = if let Some(nid) = &req.node_id {
            online.iter().position(|n| n.id == *nid)
        } else if req.force_codec.unwrap_or(false) {
            // Forced encoder: must land on a node that actually has it.
            pick_node_encoder_idx(&online, &counts, &vcodec)
        } else {
            pick_node_idx(&online, &counts, &codec_family(&vcodec))
        };
        let node = match idx {
            Some(i) => online[i].clone(),
            None => return (StatusCode::BAD_REQUEST, Json(json!({"error": "no available node"}))).into_response(),
        };
        let (effective, accelerated) = if req.force_codec.unwrap_or(false) {
            (vcodec.clone(), false)
        } else {
            resolve_video_codec(&vcodec, &usable_hw_encoders(&node))
        };
        // Multi-GPU: pin the least-loaded device for the chosen HW encoder.
        let dev_load = active_jobs_by_node_dev(&store, None, &node.id);
        let gpu_device = if accelerated {
            pick_device_for_encoder(&node, &effective, &dev_load)
        } else {
            None
        };
        (node.id.clone(), node.display().to_string(), effective, accelerated, gpu_device)
    };
    // lock dropped here

    let out_name = format!(
        "{}_{}_{}.{}",
        safe_base(&req.file),
        effective.replace("lib", "").replace('-', "_"),
        container,
        container
    );
    let id = uuid::Uuid::new_v4().to_string();
    let input_size = std::fs::metadata(uploads_dir().join(&req.file)).map(|m| m.len()).ok();
    // "% of source" bitrate mode: analyze the source once, compute the target.
    let analysis = probe_full(&uploads_dir().join(&req.file).to_string_lossy()).await;
    let video_bitrate = target_kbps(analysis.video_bit_rate, req.bitrate_pct);
    let job = Job {
        id: id.clone(),
        input_file: req.file.clone(),
        output_file: out_name,
        video_codec: vcodec.clone(),
        effective_video_codec: effective.clone(),
        audio_codec: acodec,
        container,
        crf: req.crf,
        video_bitrate,
        bitrate_pct: req.bitrate_pct,
        source_bit_rate: analysis.video_bit_rate,
        status: "queued".into(),
        progress: 0.0,
        created_at: now_ms(),
        started_at: None,
        dispatched_at: None,
        finished_at: None,
        error: None,
        input_size,
        output_size: None,
        node_id: Some(node_id.clone()),
        executed_by: node_name.clone(),
        accelerated,
        lib_path: None,
        gpu_device,
        post: Vec::new(),
        local_input: None,
        local_output: Some(outputs_dir().to_string_lossy().to_string()),
        kind: "encode".into(),
        health_windows: None,
        healthy: None,
    };
    store.lock().unwrap_or_else(|p| p.into_inner()).insert(job);
    Json(json!({
        "id": id,
        "nodeId": node_id,
        "node": node_name,
        "effectiveVideoCodec": effective,
        "accelerated": accelerated
    }))
    .into_response()
}

// ============================================================
//  main
// ============================================================

#[tokio::main]
async fn main() {
    let port: u16 = std::env::var("CT_PORT").ok().and_then(|s| s.parse().ok()).unwrap_or(8400);
    // Arm the boot clock NOW (LazyLock would otherwise initialize on the
    // first scan, making the gate see "0s since boot" forever).
    let _ = BOOT_TS.elapsed();

    // Wedge forensics (2026-10-27): the server wedges with every thread
    // parked and NOTHING logged — capture panics loudly, keep a plain
    // std thread that probes the listener (real HTTP, not a bare connect)
    // and, on silence, first tries to REVIVE the runtime via task
    // injection (tokio #8342), then dumps full state.
    {
        let h = tokio::runtime::Handle::current();
        RUNTIME_HANDLE
            .lock()
            .unwrap_or_else(|x| x.into_inner())
            .replace(h);
    }
    std::panic::set_hook(Box::new(|info| {
        let msg = if let Some(s) = info.payload().downcast_ref::<&str>() {
            (*s).to_string()
        } else if let Some(s) = info.payload().downcast_ref::<String>() {
            s.clone()
        } else {
            "<non-string panic payload>".into()
        };
        eprintln!("[PANIC] thread {:?}: {msg}", std::thread::current().name());
        eprintln!("[PANIC] backtrace:\n{:?}", std::backtrace::Backtrace::force_capture());
    }));
    {
        let port = port;
        std::thread::Builder::new()
            .name("wedge-watch".into())
            .spawn(move || {
                let mut fails = 0usize;
                let started = std::time::Instant::now();
                let target: std::net::SocketAddr =
                    format!("127.0.0.1:{port}").parse().unwrap();
                loop {
                    std::thread::sleep(std::time::Duration::from_secs(10));
                    if started.elapsed() < std::time::Duration::from_secs(60) {
                        continue; // let the server settle (bind, first scan)
                    }
                    // A plain TCP connect is NOT a valid wedge probe: the
                    // kernel completes the 3-way handshake on the listen
                    // backlog even when the server never accepts(), so a
                    // wedged server still "accepts" connects. Probe with a
                    // real HTTP request and require the response bytes.
                    let ok = http_probe(&target, std::time::Duration::from_secs(5));
                    if ok {
                        fails = 0;
                        continue;
                    }
                    fails += 1;
                    if fails >= 3 {
                        // Nudge up to 3 rounds: a deep ZFS stall can take
                        // longer than one 20s re-probe window to clear, and
                        // the issue's field reports show recovery only
                        // happens once the kernel stops freezing the
                        // threads. Each round injects a task (wakes a
                        // worker, re-runs the park/driver-handoff).
                        let mut revived = false;
                        for round in 1..=3u32 {
                            eprintln!("[wedge-watch] listener :{port} failed 3 HTTP probes in a row — nudging the runtime (round {round}/3, tokio #8342 driver-handoff loss)");
                            if let Err(e) = nudge_runtime() {
                                eprintln!("[wedge-watch] nudge failed: {e}");
                            }
                            // Give the runtime a moment: the injected task
                            // wakes a worker, which re-parks and re-runs
                            // the driver handoff. Re-probe for ~20s.
                            for _ in 0..4 {
                                std::thread::sleep(std::time::Duration::from_secs(5));
                                if http_probe(&target, std::time::Duration::from_secs(5)) {
                                    revived = true;
                                    break;
                                }
                            }
                            if revived {
                                break;
                            }
                        }
                        if revived {
                            eprintln!("[wedge-watch] RECOVERED — runtime revived by external task injection, no restart needed");
                            fails = 0;
                            continue;
                        }
                        eprintln!("[wedge-watch] nudge did not revive the runtime after 3 rounds — dumping state (external watchdog will restart the container)");
                        wedge_dump(port);
                        fails = 0;
                    }
                }
            })
            .ok();
    }

    // Node registry backend: Redis (persistent node identity + liveness).
    let redis_url = std::env::var("CT_REDIS").unwrap_or_else(|_| "redis://127.0.0.1:6379".into());
    let rclient = redis::Client::open(redis_url.clone()).expect("redis client");
    let rconn = loop {
        match rclient.get_multiplexed_tokio_connection().await {
            Ok(c) => break c,
            Err(e) => {
                eprintln!("[CodecTrans] redis {redis_url} unreachable ({e}) — retrying in 2s");
                tokio::time::sleep(std::time::Duration::from_secs(2)).await;
            }
        }
    };
    println!("[CodecTrans] node registry -> redis {redis_url}");
    let store: Store = Arc::new(Mutex::new(JobStore::new(rconn)));
    // Hand a clone to the wedge-watch std thread for its state dumps.
    WEDGE_STORE
        .lock()
        .unwrap_or_else(|x| x.into_inner())
        .replace(store.clone());

    // Restore the persisted library catalog (survives restarts — a rescan
    // must not re-queue finished files).
    {
        let mut s = store.lock().unwrap_or_else(|p| p.into_inner());
        s.set_library(load_catalog());
    }
    println!(
        "[CodecTrans] library catalog: {} entries",
        store.lock().unwrap_or_else(|p| p.into_inner()).list_library().len()
    );

    // Startup hygiene: a crashed upload leaves `.inprogress_*` staging
    // files in outputs/ forever. Anything older than an hour is a leak —
    // drop it (a live upload rewrites its own temp within minutes).
    {
        let dir = outputs_dir();
        if let Ok(rd) = std::fs::read_dir(&dir) {
            let now = std::time::SystemTime::now();
            for ent in rd.flatten() {
                let name = ent.file_name().to_string_lossy().to_string();
                if name.starts_with(".inprogress_") {
                    let old = ent
                        .metadata()
                        .ok()
                        .and_then(|m| m.modified().ok())
                        .and_then(|t| now.duration_since(t).ok())
                        .map(|d| d > std::time::Duration::from_secs(3600))
                        .unwrap_or(false);
                    if old {
                        eprintln!("[CodecTrans] startup: removed orphan staging file {name}");
                        let _ = std::fs::remove_file(ent.path());
                    }
                }
            }
        }
    }

    // GPU availability for the scan's health decode: probe the bundled
    // NVIDIA userland (container images carry it; a bare host without a
    // matching driver falls back to the CPU decode path silently).
    init_cuda();

    // mDNS: advertise this server on the LAN + browse for nodes.
    spawn_mdns(&store, port).await;

    let app = Router::new()
        .route("/api/health", get(health))
        .route("/api/server-stats", get(server_stats))
        .route("/api/codecs", get(codecs))
        .route("/api/library", get(library_get))
        .route("/api/library/scan", post(library_scan))
        .route("/api/library/scan/progress", get(scan_progress))
        .route("/api/fs/children", get(fs_children))
        .route("/api/library/auto", get(auto_get).post(auto_post))
        .route("/api/library/folders", get(folders_get).post(folders_post))
        .route("/api/library/blocks", get(blocks_get).post(blocks_post))
        .route("/api/logic", get(logics_get).post(logics_post))
        .route("/api/logic/:id", axum::routing::delete(logic_delete))
        .route(
            "/api/library/folders/:id/blocks",
            get(folder_blocks_get).post(folder_blocks_post),
        )
        .route("/api/library/requeue", post(library_requeue))
        .route("/api/library/skip", post(library_skip))
        .route("/api/library/batch", post(library_batch))
        .route("/api/queue/pause", get(queue_pause_get).post(queue_pause_all))
        // server-level settings + the fail (quarantine) folder 보관함
        .route("/api/settings", get(settings_get).post(settings_post))
        .route("/api/failures", get(failures_get))
        .route("/api/failures/restore", post(failure_restore))
        .route("/api/failures/delete", post(failure_delete))
        .route("/api/upload", post(upload))
        .route("/api/media/analyze", get(media_analyze))
        .route("/api/transcode", post(transcode))
        .route("/api/dispatch", post(dispatch))
        .route("/api/jobs", get(list_jobs))
        .route("/api/jobs/clear", delete(clear_jobs))
        .route("/api/jobs/:id", get(get_job).delete(cancel_job))
        .route("/api/download/:name", get(download))
        // node management (distributed transcoding)
        .route("/api/nodes", get(list_nodes))
        .route("/api/nodes/discovered", get(list_discovered_nodes))
        .route("/api/nodes/search", post(search_node))
        .route("/api/nodes/register", post(node_register))
        .route("/api/nodes/:id", get(get_node).patch(node_config_patch).delete(delete_node))
        .route("/api/nodes/:id/pause", post(node_pause))
        .route("/api/nodes/:id/queued", delete(node_cancel_queued))
        .route("/api/nodes/:id/heartbeat", post(node_heartbeat))
        .route("/api/nodes/:id/poll", get(node_poll))
        .route("/api/nodes/:id/report", post(node_report))
        .route("/api/nodes/:id/file/*name", get(node_fetch_file))
        .route("/api/nodes/:id/result", post(node_result))
        .with_state(store)
        // Lift Multipart's 2MB default body limit (it silently breaks real
        // video uploads). Configurable via CT_MAX_UPLOAD_MB.
        .layer(DefaultBodyLimit::max(max_upload_bytes()))
        // CORS: the UI is served same-origin by this server, so the default
        // denies ALL cross-origin requests. Set CT_CORS_ORIGINS
        // (comma-separated origins) to allow specific browser frontends.
        .layer(cors_layer())
        // Optional bearer-token auth on every /api route except /api/health
        // (enabled when CT_API_TOKEN is set — see api_auth). The layer wraps
        // all routes; non-/api paths pass through untouched.
        .layer(axum::middleware::from_fn(api_auth))
        // Static frontend: ServeDir serves / (index.html) and /assets/*.
        // No client-side routing, so unknown paths fall through to ServeDir's
        // default clean 404.
        .fallback_service(ServeDir::new(frontend_dir()));

    let addr = format!("0.0.0.0:{port}");
    println!("[CodecTrans] backend on {addr} | base={}", base_dir().display());
    println!("[CodecTrans] uploads={} outputs={}", uploads_dir().display(), outputs_dir().display());
    match std::env::var("CT_API_TOKEN").ok().filter(|s| !s.is_empty()) {
        Some(_) => println!("[CodecTrans] API auth ENABLED (CT_API_TOKEN) — /api calls need Authorization: Bearer <token> (/api/health stays open)"),
        None => println!("[CodecTrans] WARNING: CT_API_TOKEN not set — the API is open to every device on this network. For LAN-wide exposure set CT_API_TOKEN here AND on each node."),
    }
    let listener = tokio::net::TcpListener::bind(&addr).await.expect("bind");
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .await
    .unwrap();
}

/// Read a TXT property value as a UTF-8 string (best-effort).
fn txt_str(svc: &ResolvedService, key: &str) -> Option<String> {
    svc.get_property_val(key)
        .flatten()
        .map(|b| String::from_utf8_lossy(b).into_owned())
}

/// Advertise this server on the LAN (mDNS) so nodes with CT_SERVER=auto can
/// find it, and continuously browse for nodes so `GET /api/nodes/discovered`
/// reflects what's on the LAN. Discovered nodes are recorded in the store.
async fn spawn_mdns(store: &Store, port: u16) {
    let daemon = match ServiceDaemon::new() {
        Ok(d) => d,
        Err(e) => {
            println!("[CodecTrans] mDNS unavailable ({e}) — LAN discovery disabled");
            return;
        }
    };

    // 1. Advertise this server.
    let ip = lan_ip();
    let mut props: HashMap<String, String> = HashMap::new();
    props.insert("ip".into(), ip.clone());
    props.insert("service".into(), "codectrans-server".into());
    if let Ok(mut info) = ServiceInfo::new(
        "_codectrans-server._tcp.local.",
        "codectrans-server",
        &mdns_hostname(),
        ip.as_str(),
        port,
        props,
    ) {
        // Advertise only on the LAN interface (skip docker/bridge/veth).
        if let Ok(ip_addr) = ip.parse::<IpAddr>() {
            info.set_interfaces(vec![IfKind::Addr(ip_addr)]);
        }
        let info = info.enable_addr_auto();
        match daemon.register(info) {
            Ok(()) => println!("[CodecTrans] advertised server on LAN (mDNS) @ {ip}:{port}"),
            Err(e) => println!("[CodecTrans] mDNS server register failed: {e}"),
        }
    }

    // 2. Browse for nodes and record what we find (the task keeps the daemon
    //    handle alive, so the advertisement persists for the process lifetime).
    match daemon.browse("_codectrans._tcp.local.") {
        Ok(mut rx) => {
            let store = store.clone();
            let keepalive = daemon;
            tokio::spawn(async move {
                let _keepalive = keepalive;
                loop {
                    match rx.recv_async().await {
                        Ok(ServiceEvent::ServiceResolved(svc)) => {
                            let svc: &ResolvedService = &svc;
                            if !svc.is_valid() {
                                continue;
                            }
                            let name = txt_str(&svc, "name")
                                .or_else(|| svc
                                    .fullname
                                    .strip_suffix(svc.ty_domain.as_str())
                                    .map(|s| s.to_string()))
                                .unwrap_or_else(|| "node".into());
                            let ip = svc
                                .get_addresses_v4()
                                .iter()
                                .next()
                                .map(|a| a.to_string())
                                .or_else(|| txt_str(&svc, "ip"))
                                .unwrap_or_default();
                            let hw = txt_str(&svc, "hw")
                                .map(|s| s.split(',').map(|x| x.trim().to_string()).filter(|x| !x.is_empty()).collect())
                                .unwrap_or_default();
                            let ff = txt_str(&svc, "ffmpeg").unwrap_or_default();
                            let d = Discovered {
                                name,
                                ip,
                                port: svc.get_port(),
                                hw_encoders: hw,
                                ffmpeg_version: ff,
                                last_seen: now_ms(),
                            };
                            let mut st = store.lock().unwrap_or_else(|p| p.into_inner());
                            st.upsert_discovered(d);
                        }
                        Ok(_) => {}
                        Err(_) => break, // receiver closed
                    }
                }
            });
        }
        Err(e) => println!("[CodecTrans] mDNS browse failed: {e}"),
    }

    // 3. Periodically prune stale discovered entries.
    {
        let store = store.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                store.lock().unwrap_or_else(|p| p.into_inner()).prune_discovered(15_000);
            }
        });
    }

    // 4. Self-heal stuck jobs: a job stuck in "dispatched" for 10+ minutes
    //    (node died during claim/download before ever reporting "running")
    //    goes back to the queue so another node (or the same one, later)
    //    can pick it up instead of the file being stranded forever.
    //    A "running" job whose NODE has been offline for 5+ minutes is
    //    marked error (node lost) and its entry reset to pending — without
    //    this, an encode interrupted by a node power loss is stuck "running"
    //    until someone cancels it by hand.
    //    Orphaned ENTRIES (a server restart wiped the in-memory job queue,
    //    but the persistent catalog still says "queued"/"running") are
    //    reset to "pending" so the next scan re-arms them.
    {
        let store = store.clone();
        let rc = store.lock().unwrap_or_else(|p| p.into_inner()).redis();
        // job_id -> unix ms when its node was first seen offline (survives
        // across ticks so a node RESTART doesn't kill a healthy encode).
        let mut node_down_since: std::collections::HashMap<String, i64> = std::collections::HashMap::new();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(std::time::Duration::from_secs(30)).await;
                let now = now_ms();
                // --- running jobs on nodes that are gone ---
                let running: Vec<(String, String)> = store
                    .lock().unwrap_or_else(|p| p.into_inner())
                    .jobs
                    .values()
                    .filter(|j| j.status == "running" && j.node_id.is_some())
                    .map(|j| (j.id.clone(), j.node_id.clone().unwrap()))
                    .collect();
                let mut changed = false;
                if !running.is_empty() {
                    // node_id -> online? (one Redis round-trip per UNIQUE node)
                    let mut liveness: std::collections::HashMap<String, bool> = std::collections::HashMap::new();
                    for (_, nid) in &running {
                        if !liveness.contains_key(nid) {
                            let on = hgetall_node(rc.clone(), nid)
                                .await
                                .map(|n| n.status == "online")
                                .unwrap_or(false);
                            liveness.insert(nid.clone(), on);
                        }
                    }
                    for (jid, nid) in &running {
                        match liveness.get(nid) {
                            Some(true) => {
                                node_down_since.remove(jid);
                            }
                            Some(false) => {
                                let since = node_down_since.entry(jid.clone()).or_insert(now);
                                if now - *since > 300_000 {
                                    let entry_key = {
                                        let s = store.lock().unwrap_or_else(|p| p.into_inner());
                                        s.jobs.get(jid).map(|j| j.input_file.clone())
                                    };
                                    let mut s = store.lock().unwrap_or_else(|p| p.into_inner());
                                    if let Some(j) = s.jobs.get_mut(jid) {
                                        j.status = "error".to_string();
                                        j.error = Some(format!("node {nid} lost (offline 5m+) during encode"));
                                        j.finished_at = Some(now);
                                    }
                                    if let Some(k) = entry_key {
                                        let key = k.clone();
                                        if let Some(e) = s.library.get_mut(&key) {
                                            e.status = "pending".to_string();
                                        } else {
                                            // entry keyed by folder/path
                                            let fk = format!("{k}");
                                            if let Some(pos) = fk.rfind('/') {
                                                let folder = fk[..pos].to_string();
                                                let rel = fk[pos + 1..].to_string();
                                                let fkey = format!("{folder}/{rel}");
                                                if let Some(e) = s.library.get_mut(&fkey) {
                                                    e.status = "pending".to_string();
                                                }
                                            }
                                        }
                                    }
                                    node_down_since.remove(jid);
                                    eprintln!("[CodecTrans] job {jid} — node {nid} offline 5m+ during encode: job error, entry pending");
                                    changed = true;
                                }
                            }
                            None => {}
                        }
                    }
                }
                {
                    let mut s = store.lock().unwrap_or_else(|p| p.into_inner());
                    // Stuck-dispatched recovery: a job a node claimed but never
                    // started for 10+ min means that node is stuck/dead. The old
                    // code requeued it with node_id=None, which orphaned it —
                    // claim_for_node only matches jobs whose node_id equals the
                    // polling node, so a None job could never be claimed again
                    // (zombie queued job; two were stuck this way since 11-11).
                    // Instead drop the job and reset its library entry to pending
                    // so the normal re-dispatch flow (sweep_redispatch / next
                    // scan) re-queues it on a healthy node — same recovery
                    // shape as cancel_job.
                    let stuck: Vec<(String, Option<String>)> = s
                        .jobs
                        .values()
                        .filter(|j| j.status == "dispatched" && now - j.dispatched_at.unwrap_or(j.created_at) > 600_000)
                        .map(|j| (j.id.clone(), j.lib_path.clone()))
                        .collect();
                    for (jid, lib_path) in &stuck {
                        if s.jobs.remove(jid).is_some() {
                            eprintln!("[CodecTrans] job {jid} stuck dispatched 10m — dropped, entry reset to pending for re-dispatch");
                            if let Some(lp) = lib_path {
                                if let Some(e) = s.library.get_mut(lp) {
                                    e.status = "pending".to_string();
                                }
                            }
                        }
                    }
                    let pruned = s.prune_terminal(500);
                    if pruned > 0 {
                        eprintln!("[CodecTrans] pruned {pruned} terminal jobs (history cap 500)");
                    }
                    let live: std::collections::HashSet<String> = s
                        .jobs
                        .values()
                        .filter(|j| matches!(j.status.as_str(), "queued" | "dispatched" | "running"))
                        .map(|j| j.input_file.clone())
                        .collect();
                    let orphans: Vec<String> = s
                        .library
                        .values()
                        .filter(|e| {
                            (e.status == "queued" || e.status == "running")
                                && !live.contains(&e.key())
                        })
                        .map(|e| e.key())
                        .collect();
                    for k in &orphans {
                        if let Some(e) = s.library.get_mut(k) {
                            e.status = "pending".to_string();
                        }
                    }
                    if !orphans.is_empty() {
                        eprintln!(
                            "[CodecTrans] reset {} orphaned queued/running entries to pending",
                            orphans.len()
                        );
                    }
                    // --- queued jobs decided under a STALE logic version ---
                    // Any settings save bumps logic_version, invalidating
                    // decisions made before it. Cancel jobs that have not
                    // started yet so a node never encodes a file the NEW
                    // logic now skips (e.g. a just-added "skip av1/hevc"
                    // filter). Re-arm the entry (pending, decision cleared)
                    // so the next scan re-decides it.
                    let ver = load_lib_cfg().logic_version;
                    let stale: Vec<String> = s
                        .jobs
                        .values()
                        .filter(|j| j.status == "queued")
                        .filter_map(|j| j.lib_path.clone())
                        .filter(|lp| !lp.is_empty())
                        .filter(|lp| {
                            s.library
                                .get(lp)
                                .is_some_and(|e| e.decision_version.unwrap_or(0) < ver)
                        })
                        .collect();
                    for lp in &stale {
                        let mut hit = false;
                        for j in s.jobs.values_mut() {
                            if j.status == "queued" && j.lib_path.as_deref() == Some(lp.as_str()) {
                                j.status = "cancelled".to_string();
                                j.finished_at = Some(now);
                                hit = true;
                            }
                        }
                        if let Some(e) = s.library.get_mut(lp) {
                            e.status = "pending".to_string();
                            e.decision = None;
                            e.decision_version = None;
                        }
                        if hit {
                            eprintln!("[CodecTrans] stale queued job(s) for {lp} cancelled — logic changed");
                        }
                    }
                    drop(s);
                    if !orphans.is_empty() || !stale.is_empty() || changed {
                        persist_catalog(&store);
                    }
                }
            }
        });
    }

    // 5. Auto-rescan: every auto_scan_minutes (library config, 0 = off) the
    //    registered folders are rescanned so NEW files are found and
    //    auto-queued without a manual scan. Re-reads the setting each tick
    //    (a settings change applies on the next tick). Skipped while a scan
    //    is active or a library job is queued/running/dispatched.
    {
        let store = store.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_secs(90)).await; // let the server settle
            loop {
                let minutes = load_lib_cfg().auto_scan_minutes;
                let wait = if minutes == 0 { 300 } else { minutes.clamp(1, 1440) };
                tokio::time::sleep(std::time::Duration::from_secs((wait * 60) as u64)).await;
                if minutes == 0 {
                    continue;
                }
                let scanning = SCAN_STATE.lock().unwrap_or_else(|p| p.into_inner()).active;
                // No "busy" gate: with probe-reuse (unchanged files cost
                // nothing) and scan serialization (SCAN_LOCK), rescanning
                // while jobs run is cheap and safe — and without this, a
                // long queue would freeze auto-detection of NEW files until
                // every job finished.
                if scanning {
                    continue;
                }
                let resp = library_scan_inner(
                    store.clone(),
                    ScanReq { root: None, folder_id: None, limit: Some(5000) },
                )
                .await;
                let queued = {
                    let st = SCAN_STATE.lock().unwrap_or_else(|p| p.into_inner());
                    (st.finished_queued, st.scanned)
                };
                let _ = resp;
                eprintln!(
                    "[CodecTrans] auto-scan finished — {} scanned, {} queued",
                    queued.1, queued.0
                );
            }
        });
    }
}

// ============================================================
//  unit tests — path boundary + auth helpers (regression guard for the
//  2026-10 security review: traversal, container smuggling, token check)
// ============================================================

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn container_allowlist() {
        for ok in ["mp4", "mkv", "webm", "mov", "m4v", "avi", "ts", "m4a", "mp3", "flac", "ogg", "wav"] {
            assert_eq!(safe_container(ok), ok, "should accept {ok}");
        }
        assert_eq!(safe_container("MKV"), "mkv", "case-insensitive");
        assert_eq!(safe_container(" mp4 "), "mp4", "trims whitespace");
        for bad in ["", "mp4/", "../../etc", "a/b", "mkv\\x", "movx", ".mp4", "mp4x", "MOV;rm"] {
            assert_eq!(safe_container(bad), "mp4", "should reject {bad:?}");
        }
    }

    #[test]
    fn base_name_strips_paths_and_extension() {
        assert_eq!(safe_base("/a/b/movie.mkv"), "movie");
        assert_eq!(safe_base("movie"), "movie");
        assert_eq!(safe_base("a\\b\\c.mp4"), "c");
        assert_eq!(safe_base("noext"), "noext");
        assert_eq!(safe_base(".hidden"), ".hidden");
    }

    #[test]
    fn fetch_file_names() {
        for bad in ["", "..", "../x", "a/..", "/abs", "/x/y"] {
            assert!(bad_filename(bad), "should reject {bad:?}");
        }
        for ok in ["m.mp4", "sub/d/m.mp4", "123.mkv", "a..b.mp4"] {
            // "a..b.mp4" contains ".." as a substring — deliberately rejected
            // (over-rejection is safe; no real video file needs that name).
            if ok == "a..b.mp4" {
                assert!(bad_filename(ok));
            } else {
                assert!(!bad_filename(ok), "should accept {ok:?}");
            }
        }
    }

    #[test]
    fn token_comparison() {
        assert!(constant_time_eq(b"secret", b"secret"));
        assert!(!constant_time_eq(b"secret", b"secreT"));
        assert!(!constant_time_eq(b"secret", b"short"));
        assert!(!constant_time_eq(b"", b"x"));
    }
}
