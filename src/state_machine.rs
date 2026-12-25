//! Deterministic per-paper lifecycle FSM, persistent batch job manager,
//! publisher-grouped batch scheduling, and one-shot grouped unlock coordinator.
//!
//! Design goals:
//! - Strict, validated state transitions (`PaperLifecycleState`) with stage
//!   timestamps, durations, active lane masks, and structured error reasons.
//! - Atomic checkpointing to `<data_dir>/jobs/<job_id>.json` so interrupted
//!   batches survive daemon restarts and resume without re-fetching completed papers.
//! - Publisher-grouped scheduling (`schedule_by_publisher`) and per-host circuit
//!   breaking so one throttled publisher never stalls unrelated publishers.
//! - Publisher-grouped one-shot unlock coalescing (`PublisherUnlockGroup`): N
//!   papers hitting `ManualRequired` for the same `scope` collapse into 1 card,
//!   and `drain_waiting_for_scope` cascades all N in parallel once unlocked.

use crate::domain::PaperRef;
use crate::error::{FetchError, Result};
use crate::events::{now_ms, EventBus};
use crate::ledger::{JobCheckpointMeta, JobCheckpointPaper, JobCheckpointStore};
use crate::providers::publishers::{classify_publisher, PublisherId};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use tokio::sync::{broadcast, watch};
use tokio_util::sync::CancellationToken;

/// Strict lifecycle states for a single paper inside a batch or interactive job.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PaperLifecycleState {
    Queued,
    ResolvingMetadata,
    RacingLanes,
    Downloading,
    Verifying,
    AdaptingFormat,
    Ready,
    ManualRequired,
    Unlocking,
    NotEntitled,
    Failed,
    Cancelled,
}

impl PaperLifecycleState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::ResolvingMetadata => "resolving_metadata",
            Self::RacingLanes => "racing_lanes",
            Self::Downloading => "downloading",
            Self::Verifying => "verifying",
            Self::AdaptingFormat => "adapting_format",
            Self::Ready => "ready",
            Self::ManualRequired => "manual_required",
            Self::Unlocking => "unlocking",
            Self::NotEntitled => "not_entitled",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }

    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Ready | Self::NotEntitled | Self::Failed | Self::Cancelled
        )
    }

    /// Active in-flight execution states that must be reset to `Queued` if a
    /// daemon restarts mid-batch.
    pub fn is_in_flight(self) -> bool {
        matches!(
            self,
            Self::ResolvingMetadata
                | Self::RacingLanes
                | Self::Downloading
                | Self::Verifying
                | Self::AdaptingFormat
                | Self::Unlocking
        )
    }

    /// Strict FSM transition table. Illegal jumps (e.g. `Queued -> Downloading`,
    /// `Ready -> *`, `NotEntitled -> Unlocking`) return `false`.
    pub fn can_transition_to(self, next: Self) -> bool {
        if self == next {
            return true;
        }
        use PaperLifecycleState::*;
        match (self, next) {
            // Entry from queue: metadata resolution, direct lane racing, or local cache hit.
            (Queued, ResolvingMetadata | RacingLanes | Ready | Failed | Cancelled) => true,

            // Metadata resolution -> lane racing, direct download, local/meta hit, or early terminal.
            (
                ResolvingMetadata,
                RacingLanes | Downloading | Ready | ManualRequired | NotEntitled | Failed
                | Cancelled,
            ) => true,

            // Lane racing -> candidate download, verify, format adapt, or terminal/manual.
            (
                RacingLanes,
                Downloading | Verifying | AdaptingFormat | Ready | ManualRequired | NotEntitled
                | Failed | Cancelled,
            ) => true,

            // Download -> verify, format adapt, retry next candidate in RacingLanes, or terminal/manual.
            (
                Downloading,
                Verifying | AdaptingFormat | Ready | RacingLanes | ManualRequired | NotEntitled
                | Failed | Cancelled,
            ) => true,

            // Verification -> adapt format, ready, fallback to RacingLanes, or terminal/manual.
            (
                Verifying,
                AdaptingFormat | Ready | RacingLanes | ManualRequired | NotEntitled | Failed
                | Cancelled,
            ) => true,

            // Format adaptation -> ready, failed, or cancelled.
            (AdaptingFormat, Ready | Failed | Cancelled) => true,

            // ManualRequired -> Unlocking, parallel cascade back to RacingLanes, Ready, or terminal.
            (
                ManualRequired,
                Unlocking | RacingLanes | Ready | NotEntitled | Failed | Cancelled,
            ) => true,

            // Unlocking -> Downloading/Verifying/Adapting/Ready, RacingLanes cascade, or terminal.
            // Can also return to ManualRequired if user explicitly retries/re-prompts before timeout.
            (
                Unlocking,
                Downloading | Verifying | AdaptingFormat | Ready | RacingLanes | ManualRequired
                | NotEntitled | Failed | Cancelled,
            ) => true,

            // All terminal states (`Ready`, `NotEntitled`, `Failed`, `Cancelled`) disallow
            // arbitrary transitions; `Failed -> Queued` is only allowed via explicit `RetryFailed`.
            _ => false,
        }
    }
}

/// Bitmask of active acquisition lanes for a paper.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub struct LaneMask(pub u32);

impl LaneMask {
    pub const NONE: Self = Self(0);
    pub const LOCAL: Self = Self(1 << 0);
    pub const OPENALEX: Self = Self(1 << 1);
    pub const UNPAYWALL: Self = Self(1 << 2);
    pub const EUROPE_PMC: Self = Self(1 << 3);
    pub const NCBI_PMC: Self = Self(1 << 4);
    pub const ARXIV: Self = Self(1 << 5);
    pub const BIORXIV: Self = Self(1 << 6);
    pub const TDM: Self = Self(1 << 7);
    pub const INSTITUTION: Self = Self(1 << 8);
    pub const WEBVPN: Self = Self(1 << 9);
    pub const CARSI: Self = Self(1 << 10);
    pub const BROWSER: Self = Self(1 << 11);
    pub const MANUAL_UNLOCK: Self = Self(1 << 12);

    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    pub const fn contains(self, flag: Self) -> bool {
        (self.0 & flag.0) == flag.0 && flag.0 != 0
    }

    pub fn add(&mut self, flag: Self) {
        self.0 |= flag.0;
    }

    pub fn remove(&mut self, flag: Self) {
        self.0 &= !flag.0;
    }

    pub fn bits(self) -> u32 {
        self.0
    }

    pub fn active_names(self) -> Vec<&'static str> {
        const TABLE: &[(LaneMask, &str)] = &[
            (LaneMask::LOCAL, "local"),
            (LaneMask::OPENALEX, "openalex"),
            (LaneMask::UNPAYWALL, "unpaywall"),
            (LaneMask::EUROPE_PMC, "europe_pmc"),
            (LaneMask::NCBI_PMC, "ncbi_pmc"),
            (LaneMask::ARXIV, "arxiv"),
            (LaneMask::BIORXIV, "biorxiv"),
            (LaneMask::TDM, "tdm"),
            (LaneMask::INSTITUTION, "institution"),
            (LaneMask::WEBVPN, "webvpn"),
            (LaneMask::CARSI, "carsi"),
            (LaneMask::BROWSER, "browser"),
            (LaneMask::MANUAL_UNLOCK, "manual_unlock"),
        ];
        TABLE
            .iter()
            .filter_map(|(flag, name)| self.contains(*flag).then_some(*name))
            .collect()
    }
}

/// Recorded entry/exit timing for one FSM stage visit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StageTimestamp {
    pub state: PaperLifecycleState,
    pub entered_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exited_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
}

/// Per-paper persisted FSM state and timing record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaperStateRecord {
    pub paper_key: String,
    pub paper: PaperRef,
    pub publisher: String,
    pub state: PaperLifecycleState,
    #[serde(default)]
    pub active_lanes: LaneMask,
    #[serde(default)]
    pub stage_history: Vec<StageTimestamp>,
    #[serde(default)]
    pub stage_durations_ms: HashMap<String, u64>,
    pub entered_state_at_ms: u64,
    pub updated_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_action: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unlock_scope: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unlock_action_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artifact_path: Option<String>,
    #[serde(default)]
    pub retry_count: u32,
}

impl PaperStateRecord {
    pub fn new(paper: PaperRef, now: u64) -> Self {
        let paper_key = paper.key();
        let publisher = classify_publisher(paper.doi.as_deref(), paper.input.as_deref())
            .as_str()
            .to_string();
        Self {
            paper_key,
            paper,
            publisher,
            state: PaperLifecycleState::Queued,
            active_lanes: LaneMask::NONE,
            stage_history: vec![StageTimestamp {
                state: PaperLifecycleState::Queued,
                entered_at_ms: now,
                exited_at_ms: None,
                duration_ms: None,
            }],
            stage_durations_ms: HashMap::new(),
            entered_state_at_ms: now,
            updated_at_ms: now,
            reason: None,
            error_type: None,
            next_action: None,
            unlock_scope: None,
            unlock_action_id: None,
            artifact_path: None,
            retry_count: 0,
        }
    }

    /// Validate and apply a transition to `next`.
    pub fn transition(
        &mut self,
        next: PaperLifecycleState,
        lanes: Option<LaneMask>,
        reason: Option<String>,
        error_type: Option<String>,
        next_action: Option<String>,
        now: u64,
    ) -> Result<StateTransitionEvent> {
        if !self.state.can_transition_to(next) {
            return Err(FetchError::InvalidInput(format!(
                "illegal paper FSM transition for {}: {} -> {}",
                self.paper_key,
                self.state.as_str(),
                next.as_str()
            )));
        }
        let prev = self.state;
        let prev_duration = now.saturating_sub(self.entered_state_at_ms);

        if prev != next {
            if let Some(last) = self.stage_history.last_mut() {
                if last.exited_at_ms.is_none() {
                    last.exited_at_ms = Some(now);
                    last.duration_ms = Some(prev_duration);
                }
            }
            *self
                .stage_durations_ms
                .entry(prev.as_str().to_string())
                .or_insert(0) += prev_duration;

            self.state = next;
            self.entered_state_at_ms = now;
            self.stage_history.push(StageTimestamp {
                state: next,
                entered_at_ms: now,
                exited_at_ms: next.is_terminal().then_some(now),
                duration_ms: next.is_terminal().then_some(0),
            });
        }

        if let Some(mask) = lanes {
            self.active_lanes = mask;
        } else if next.is_terminal() {
            self.active_lanes = LaneMask::NONE;
        }
        if reason.is_some() {
            self.reason = reason.clone();
        } else if next == PaperLifecycleState::Ready {
            self.reason = None;
        }
        if error_type.is_some() {
            self.error_type = error_type.clone();
        } else if next == PaperLifecycleState::Ready || next == PaperLifecycleState::Queued {
            self.error_type = None;
        }
        if next_action.is_some() {
            self.next_action = next_action.clone();
        } else if next == PaperLifecycleState::Ready {
            self.next_action = None;
        }
        self.updated_at_ms = now;

        Ok(StateTransitionEvent {
            paper_key: self.paper_key.clone(),
            doi: self.paper.doi.clone(),
            publisher: self.publisher.clone(),
            from: prev,
            to: next,
            active_lanes: self.active_lanes,
            prev_stage_duration_ms: prev_duration,
            reason: self.reason.clone(),
            error_type: self.error_type.clone(),
            next_action: self.next_action.clone(),
            timestamp_ms: now,
        })
    }

    /// Explicit reset permitted ONLY for `Failed -> Queued` during `RetryFailed`
    /// or `in_flight -> Queued` during crash recovery on daemon restart.
    pub fn reset_to_queued(&mut self, now: u64, reason: &str) -> Result<StateTransitionEvent> {
        if self.state != PaperLifecycleState::Failed && !self.state.is_in_flight() {
            return Err(FetchError::InvalidInput(format!(
                "cannot reset paper {} from state {} to queued",
                self.paper_key,
                self.state.as_str()
            )));
        }
        let prev = self.state;
        let prev_duration = now.saturating_sub(self.entered_state_at_ms);
        if let Some(last) = self.stage_history.last_mut() {
            if last.exited_at_ms.is_none() {
                last.exited_at_ms = Some(now);
                last.duration_ms = Some(prev_duration);
            }
        }
        *self
            .stage_durations_ms
            .entry(prev.as_str().to_string())
            .or_insert(0) += prev_duration;

        self.state = PaperLifecycleState::Queued;
        self.active_lanes = LaneMask::NONE;
        self.entered_state_at_ms = now;
        self.updated_at_ms = now;
        self.error_type = None;
        self.next_action = None;
        self.reason = Some(reason.to_string());
        self.retry_count = self.retry_count.saturating_add(1);
        self.stage_history.push(StageTimestamp {
            state: PaperLifecycleState::Queued,
            entered_at_ms: now,
            exited_at_ms: None,
            duration_ms: None,
        });

        Ok(StateTransitionEvent {
            paper_key: self.paper_key.clone(),
            doi: self.paper.doi.clone(),
            publisher: self.publisher.clone(),
            from: prev,
            to: PaperLifecycleState::Queued,
            active_lanes: LaneMask::NONE,
            prev_stage_duration_ms: prev_duration,
            reason: self.reason.clone(),
            error_type: None,
            next_action: None,
            timestamp_ms: now,
        })
    }
}

/// Result of a validated FSM state change.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StateTransitionEvent {
    pub paper_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub doi: Option<String>,
    pub publisher: String,
    pub from: PaperLifecycleState,
    pub to: PaperLifecycleState,
    pub active_lanes: LaneMask,
    pub prev_stage_duration_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_action: Option<String>,
    pub timestamp_ms: u64,
}

/// Overall state of a batch job.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobState {
    Running,
    Paused,
    Cancelled,
    Completed,
}

impl JobState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Paused => "paused",
            Self::Cancelled => "cancelled",
            Self::Completed => "completed",
        }
    }
}

/// Control commands issued from CLI, MCP, Daemon JSONL, or UI HUD.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobControlCommand {
    Pause,
    Resume,
    Cancel,
    RetryFailed,
}

/// Live progress, throughput, and ETA summary for a batch job.
/// Field names match the HUD v2 SSE contract (`job_updated`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JobSummary {
    pub job_id: String,
    pub name: String,
    pub state: JobState,
    pub strategy: String,
    pub total: usize,
    pub counts: HashMap<String, usize>,
    pub completed_count: usize,
    pub ready_count: usize,
    pub failed_count: usize,
    pub manual_required_count: usize,
    #[serde(default)]
    pub skipped_count: usize,
    pub papers_per_sec: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub eta_ms: Option<u64>,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
    pub elapsed_ms: u64,
}

/// State of a grouped manual unlock card.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UnlockGroupState {
    Pending,
    Unlocking,
    Resolved,
    TimedOut,
    Dismissed,
}

impl UnlockGroupState {
    pub fn is_active(self) -> bool {
        matches!(self, Self::Pending | Self::Unlocking)
    }
}

/// One waiting paper attached to a `PublisherUnlockGroup`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WaitingPaperEntry {
    pub paper_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub doi: Option<String>,
    pub url: String,
}

/// Collapses N papers hitting `ManualRequired` for the same publisher/school
/// scope into ONE single user unlock card.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PublisherUnlockGroup {
    pub action_id: String,
    pub scope: String,
    pub publisher: String,
    pub channel: String,
    pub reason: String,
    pub representative_url: String,
    pub representative_paper_key: String,
    pub waiting_dois: Vec<String>,
    pub waiting_paper_keys: Vec<String>,
    pub state: UnlockGroupState,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
}

/// Result returned when registering a `ManualRequired` paper into a scope group.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnqueueUnlockResult {
    pub group: PublisherUnlockGroup,
    /// `true` if this created a new grouped card (caller should emit 1 popup/prompt);
    /// `false` if coalesced into an already-pending group for the same scope.
    pub is_new_group: bool,
}

/// Coordinator that deduplicates and collapses same-scope `ManualRequired` events
/// into one unlock card and drains all waiting papers in parallel on completion.
#[derive(Debug, Default)]
pub struct PublisherUnlockCoordinator {
    groups: RwLock<HashMap<String, PublisherUnlockGroup>>,
    waiting_entries: RwLock<HashMap<String, Vec<WaitingPaperEntry>>>,
    seq: AtomicU64,
}

impl PublisherUnlockCoordinator {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn from_groups(groups: HashMap<String, PublisherUnlockGroup>) -> Self {
        let mut entries = HashMap::new();
        for (scope, g) in &groups {
            let list = g
                .waiting_paper_keys
                .iter()
                .enumerate()
                .map(|(i, key)| WaitingPaperEntry {
                    paper_key: key.clone(),
                    doi: g.waiting_dois.get(i).cloned(),
                    url: g.representative_url.clone(),
                })
                .collect();
            entries.insert(scope.clone(), list);
        }
        Self {
            groups: RwLock::new(groups),
            waiting_entries: RwLock::new(entries),
            seq: AtomicU64::new(1),
        }
    }

    /// Normalize a scope key (e.g. `"publisher:elsevier"` or `"webvpn:zju"`).
    pub fn normalize_scope(scope: Option<&str>, publisher: &str, channel: &str) -> String {
        match scope.map(str::trim).filter(|s| !s.is_empty()) {
            Some(s) => s.to_ascii_lowercase(),
            None => format!(
                "{}:{}",
                channel.trim().to_ascii_lowercase(),
                publisher.trim().to_ascii_lowercase()
            ),
        }
    }

    /// Enqueue a paper that hit `ManualRequired` under `scope`.
    /// First paper creates the `PublisherUnlockGroup`; subsequent papers in the
    /// same scope coalesce into `waiting_dois` with `is_new_group = false`.
    #[allow(clippy::too_many_arguments)]
    pub fn enqueue_manual_required(
        &self,
        scope: &str,
        publisher: &str,
        channel: &str,
        reason: &str,
        paper_key: &str,
        doi: Option<&str>,
        url: &str,
    ) -> EnqueueUnlockResult {
        let scope_key = scope.trim().to_ascii_lowercase();
        let now = now_ms();
        let doi_or_key = doi
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(paper_key)
            .to_string();

        let mut groups = self.groups.write().unwrap_or_else(|e| e.into_inner());
        let mut waiting = self
            .waiting_entries
            .write()
            .unwrap_or_else(|e| e.into_inner());

        if let Some(existing) = groups.get_mut(&scope_key) {
            if existing.state.is_active() {
                if !existing.waiting_paper_keys.iter().any(|k| k == paper_key) {
                    existing.waiting_paper_keys.push(paper_key.to_string());
                }
                if !existing.waiting_dois.iter().any(|d| d == &doi_or_key) {
                    existing.waiting_dois.push(doi_or_key);
                }
                existing.updated_at_ms = now;
                let entry_list = waiting.entry(scope_key).or_default();
                if !entry_list.iter().any(|e| e.paper_key == paper_key) {
                    entry_list.push(WaitingPaperEntry {
                        paper_key: paper_key.to_string(),
                        doi: doi.map(ToString::to_string),
                        url: url.to_string(),
                    });
                }
                return EnqueueUnlockResult {
                    group: existing.clone(),
                    is_new_group: false,
                };
            }
        }

        let seq = self.seq.fetch_add(1, Ordering::Relaxed);
        let action_id = format!("unlock_{}_{}_{}", publisher.to_ascii_lowercase(), now, seq);
        let group = PublisherUnlockGroup {
            action_id,
            scope: scope_key.clone(),
            publisher: publisher.to_string(),
            channel: channel.to_string(),
            reason: reason.to_string(),
            representative_url: url.to_string(),
            representative_paper_key: paper_key.to_string(),
            waiting_dois: vec![doi_or_key],
            waiting_paper_keys: vec![paper_key.to_string()],
            state: UnlockGroupState::Pending,
            created_at_ms: now,
            updated_at_ms: now,
        };
        groups.insert(scope_key.clone(), group.clone());
        waiting.insert(
            scope_key,
            vec![WaitingPaperEntry {
                paper_key: paper_key.to_string(),
                doi: doi.map(ToString::to_string),
                url: url.to_string(),
            }],
        );

        EnqueueUnlockResult {
            group,
            is_new_group: true,
        }
    }

    /// Mark an unlock group as actively unlocking (browser opened / user signing in).
    pub fn begin_unlock(&self, scope_or_action_id: &str) -> Option<PublisherUnlockGroup> {
        let needle = scope_or_action_id.trim();
        let now = now_ms();
        let mut groups = self.groups.write().unwrap_or_else(|e| e.into_inner());
        let key = groups
            .iter()
            .find(|(k, g)| k.eq_ignore_ascii_case(needle) || g.action_id == needle)
            .map(|(k, _)| k.clone())?;
        let group = groups.get_mut(&key)?;
        if group.state.is_active() {
            group.state = UnlockGroupState::Unlocking;
            group.updated_at_ms = now;
        }
        Some(group.clone())
    }

    /// Complete a scope unlock and drain ALL waiting papers in that scope so the
    /// router immediately cascades all N DOIs in parallel using saved cookies.
    pub fn drain_waiting_for_scope(&self, scope: &str) -> Vec<WaitingPaperEntry> {
        let scope_key = scope.trim().to_ascii_lowercase();
        let now = now_ms();
        let mut groups = self.groups.write().unwrap_or_else(|e| e.into_inner());
        if let Some(group) = groups.get_mut(&scope_key) {
            group.state = UnlockGroupState::Resolved;
            group.updated_at_ms = now;
            group.waiting_dois.clear();
            group.waiting_paper_keys.clear();
        }
        let mut waiting = self
            .waiting_entries
            .write()
            .unwrap_or_else(|e| e.into_inner());
        waiting.remove(&scope_key).unwrap_or_default()
    }

    /// Drain all waiting papers matching `action_id`.
    pub fn drain_waiting_for_action(
        &self,
        action_id: &str,
    ) -> Option<(PublisherUnlockGroup, Vec<WaitingPaperEntry>)> {
        let now = now_ms();
        let mut groups = self.groups.write().unwrap_or_else(|e| e.into_inner());
        let scope_key = groups
            .iter()
            .find(|(_, g)| g.action_id == action_id)
            .map(|(k, _)| k.clone())?;
        let group_snapshot = {
            let group = groups.get_mut(&scope_key)?;
            group.state = UnlockGroupState::Resolved;
            group.updated_at_ms = now;
            let snap = group.clone();
            group.waiting_dois.clear();
            group.waiting_paper_keys.clear();
            snap
        };
        let mut waiting = self
            .waiting_entries
            .write()
            .unwrap_or_else(|e| e.into_inner());
        let drained = waiting.remove(&scope_key).unwrap_or_default();
        Some((group_snapshot, drained))
    }

    /// Mark an unlock group as timed out or dismissed and drain waiting papers so
    /// callers can transition them to `Failed` or `Cancelled`.
    pub fn close_scope(
        &self,
        scope_or_action_id: &str,
        timed_out: bool,
    ) -> Option<(PublisherUnlockGroup, Vec<WaitingPaperEntry>)> {
        let needle = scope_or_action_id.trim();
        let now = now_ms();
        let mut groups = self.groups.write().unwrap_or_else(|e| e.into_inner());
        let scope_key = groups
            .iter()
            .find(|(k, g)| k.eq_ignore_ascii_case(needle) || g.action_id == needle)
            .map(|(k, _)| k.clone())?;
        let group_snapshot = {
            let group = groups.get_mut(&scope_key)?;
            group.state = if timed_out {
                UnlockGroupState::TimedOut
            } else {
                UnlockGroupState::Dismissed
            };
            group.updated_at_ms = now;
            let snap = group.clone();
            group.waiting_dois.clear();
            group.waiting_paper_keys.clear();
            snap
        };
        let mut waiting = self
            .waiting_entries
            .write()
            .unwrap_or_else(|e| e.into_inner());
        let drained = waiting.remove(&scope_key).unwrap_or_default();
        Some((group_snapshot, drained))
    }

    pub fn active_groups(&self) -> Vec<PublisherUnlockGroup> {
        let groups = self.groups.read().unwrap_or_else(|e| e.into_inner());
        let mut out: Vec<_> = groups
            .values()
            .filter(|g| g.state.is_active())
            .cloned()
            .collect();
        out.sort_by_key(|g| g.created_at_ms);
        out
    }

    pub fn all_groups_map(&self) -> HashMap<String, PublisherUnlockGroup> {
        self.groups
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn get_group(&self, scope_or_action_id: &str) -> Option<PublisherUnlockGroup> {
        let needle = scope_or_action_id.trim();
        let groups = self.groups.read().unwrap_or_else(|e| e.into_inner());
        groups
            .iter()
            .find(|(k, g)| k.eq_ignore_ascii_case(needle) || g.action_id == needle)
            .map(|(_, g)| g.clone())
    }
}

/// Persisted batch job state written atomically to `<data_dir>/jobs/<job_id>.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobRecord {
    pub job_id: String,
    pub name: String,
    pub state: JobState,
    #[serde(default = "default_strategy")]
    pub strategy: String,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
    #[serde(default)]
    pub paused_accum_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paused_at_ms: Option<u64>,
    pub papers: HashMap<String, PaperStateRecord>,
    pub order: Vec<String>,
    #[serde(default)]
    pub unlock_groups: HashMap<String, PublisherUnlockGroup>,
}

fn default_strategy() -> String {
    "legal_default".to_string()
}

#[allow(clippy::map_entry)]
impl JobRecord {
    pub fn new(
        job_id: String,
        name: String,
        papers: Vec<PaperRef>,
        strategy: Option<String>,
        now: u64,
    ) -> Self {
        let mut map = HashMap::with_capacity(papers.len());
        let mut order = Vec::with_capacity(papers.len());
        for paper in papers {
            let key = paper.key();
            if !map.contains_key(&key) {
                order.push(key.clone());
                map.insert(key, PaperStateRecord::new(paper, now));
            }
        }
        let initial_state = if order.is_empty() {
            JobState::Completed
        } else {
            JobState::Running
        };
        Self {
            job_id,
            name,
            state: initial_state,
            strategy: strategy
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(default_strategy),
            created_at_ms: now,
            updated_at_ms: now,
            paused_accum_ms: 0,
            paused_at_ms: None,
            papers: map,
            order,
            unlock_groups: HashMap::new(),
        }
    }

    /// Active wall-clock milliseconds excluding paused intervals.
    pub fn active_elapsed_ms(&self, now: u64) -> u64 {
        let current_pause = self
            .paused_at_ms
            .map(|p| now.saturating_sub(p))
            .unwrap_or(0);
        now.saturating_sub(self.created_at_ms)
            .saturating_sub(self.paused_accum_ms)
            .saturating_sub(current_pause)
    }

    pub fn summary(&self, now: u64) -> JobSummary {
        let mut counts: HashMap<String, usize> = HashMap::new();
        let mut completed_count = 0usize;
        let mut ready_count = 0usize;
        let mut failed_count = 0usize;
        let mut manual_required_count = 0usize;
        let mut skipped_count = 0usize;

        for rec in self.papers.values() {
            *counts.entry(rec.state.as_str().to_string()).or_insert(0) += 1;
            if rec.state.is_terminal() {
                completed_count += 1;
            }
            match rec.state {
                PaperLifecycleState::Ready => ready_count += 1,
                PaperLifecycleState::Failed => failed_count += 1,
                PaperLifecycleState::ManualRequired | PaperLifecycleState::Unlocking => {
                    manual_required_count += 1;
                }
                PaperLifecycleState::NotEntitled | PaperLifecycleState::Cancelled => {
                    skipped_count += 1;
                }
                _ => {}
            }
        }

        let total = self.order.len();
        let elapsed_ms = self.active_elapsed_ms(now);
        let papers_per_sec = if completed_count > 0 && elapsed_ms > 0 {
            (completed_count as f64) / ((elapsed_ms as f64) / 1000.0)
        } else {
            0.0
        };
        let remaining = total.saturating_sub(completed_count);
        let eta_ms = if remaining == 0 {
            Some(0)
        } else if papers_per_sec > 0.0 && self.state == JobState::Running {
            Some(((remaining as f64 / papers_per_sec) * 1000.0).round() as u64)
        } else {
            None
        };

        JobSummary {
            job_id: self.job_id.clone(),
            name: self.name.clone(),
            state: self.state,
            strategy: self.strategy.clone(),
            total,
            counts,
            completed_count,
            ready_count,
            failed_count,
            manual_required_count,
            skipped_count,
            papers_per_sec,
            eta_ms,
            created_at_ms: self.created_at_ms,
            updated_at_ms: self.updated_at_ms,
            elapsed_ms,
        }
    }
}

/// Structured state-machine events streamed over `JobManager::subscribe()`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum StateMachineEvent {
    PaperLifecycle {
        job_id: String,
        paper: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        doi: Option<String>,
        publisher: String,
        state: PaperLifecycleState,
        previous_state: PaperLifecycleState,
        active_lanes: Vec<String>,
        prev_stage_duration_ms: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error_type: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        next_action: Option<String>,
        timestamp_ms: u64,
    },
    JobUpdated {
        job: JobSummary,
    },
    UnlockGroupUpdated {
        job_id: String,
        group: PublisherUnlockGroup,
        is_new_group: bool,
    },
    CircuitBreakerTripped {
        job_id: String,
        host: String,
        publisher: String,
        parked_papers: usize,
        reason: String,
    },
}

struct ManagedJob {
    record: JobRecord,
    unlock_coordinator: Arc<PublisherUnlockCoordinator>,
    pause_tx: watch::Sender<bool>, // true = paused
    _pause_rx: watch::Receiver<bool>,
    cancel_token: CancellationToken,
}

/// Persistent Batch Job Manager + FSM Engine + Publisher-Grouped Unlock Queue.
pub struct JobManager {
    jobs_dir: Option<PathBuf>,
    /// Incremental SQLite checkpoint store (`<data_dir>/ledger.sqlite`).
    checkpoint_store: Option<Arc<JobCheckpointStore>>,
    jobs: RwLock<HashMap<String, ManagedJob>>,
    events_bus: Option<Arc<EventBus>>,
    tx: broadcast::Sender<StateMachineEvent>,
    checkpoint_seq: AtomicU64,
}

/// Small scalar snapshot of a job row, captured under the jobs lock so the
/// hot per-paper path never clones the whole `JobRecord`.
struct JobMetaSnapshot {
    job_id: String,
    name: String,
    state: JobState,
    strategy: String,
    created_at_ms: u64,
    updated_at_ms: u64,
    paused_accum_ms: u64,
    paused_at_ms: Option<u64>,
}

impl JobMetaSnapshot {
    fn from_record(record: &JobRecord) -> Self {
        Self {
            job_id: record.job_id.clone(),
            name: record.name.clone(),
            state: record.state,
            strategy: record.strategy.clone(),
            created_at_ms: record.created_at_ms,
            updated_at_ms: record.updated_at_ms,
            paused_accum_ms: record.paused_accum_ms,
            paused_at_ms: record.paused_at_ms,
        }
    }

    fn to_checkpoint_meta(
        &self,
        order_json: Option<String>,
        unlock_groups_json: Option<String>,
    ) -> JobCheckpointMeta {
        JobCheckpointMeta {
            job_id: self.job_id.clone(),
            name: self.name.clone(),
            state: self.state.as_str().to_string(),
            strategy: self.strategy.clone(),
            created_at_ms: self.created_at_ms as i64,
            updated_at_ms: self.updated_at_ms as i64,
            paused_accum_ms: self.paused_accum_ms as i64,
            paused_at_ms: self.paused_at_ms.map(|v| v as i64),
            order_json,
            unlock_groups_json,
        }
    }
}

impl JobManager {
    /// Open a persistent `JobManager` storing atomic checkpoints under `<data_dir>/jobs`.
    /// Existing `.json` checkpoints are reloaded automatically; any interrupted
    /// in-flight paper states are reset cleanly to `Queued` so resumed batches
    /// pick up without repeating completed papers.
    pub fn open(data_dir: &Path, events_bus: Option<Arc<EventBus>>) -> Result<Self> {
        let jobs_dir = data_dir.join("jobs");
        std::fs::create_dir_all(&jobs_dir)?;
        // Incremental checkpoints share the ledger DB file (`ledger.sqlite`,
        // cf. `Config::ledger_path`); WAL makes the extra connection safe.
        let checkpoint_store = Arc::new(JobCheckpointStore::open(&data_dir.join("ledger.sqlite"))?);
        let (tx, _) = broadcast::channel(512);
        let mgr = Self {
            jobs_dir: Some(jobs_dir),
            checkpoint_store: Some(checkpoint_store),
            jobs: RwLock::new(HashMap::new()),
            events_bus,
            tx,
            checkpoint_seq: AtomicU64::new(1),
        };
        mgr.reload_all_checkpoints()?;
        Ok(mgr)
    }

    /// Open a non-persisted in-memory `JobManager` (useful for unit tests).
    pub fn in_memory(events_bus: Option<Arc<EventBus>>) -> Self {
        let (tx, _) = broadcast::channel(512);
        Self {
            jobs_dir: None,
            checkpoint_store: None,
            jobs: RwLock::new(HashMap::new()),
            events_bus,
            tx,
            checkpoint_seq: AtomicU64::new(1),
        }
    }

    pub fn subscribe(&self) -> broadcast::Receiver<StateMachineEvent> {
        self.tx.subscribe()
    }

    /// Create a named/timestamped batch job and write its initial checkpoint.
    pub fn create_job(
        &self,
        job_id: Option<String>,
        name: Option<String>,
        papers: Vec<PaperRef>,
        strategy: Option<String>,
    ) -> Result<JobRecord> {
        let now = now_ms();
        let seq = self.checkpoint_seq.fetch_add(1, Ordering::Relaxed);
        let id = job_id
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| format!("job_{now}_{seq}"));
        let display_name = name
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| format!("Batch {id}"));

        let record = JobRecord::new(id.clone(), display_name, papers, strategy, now);
        let summary = record.summary(now);
        let (pause_tx, _pause_rx) = watch::channel(false);
        let managed = ManagedJob {
            record: record.clone(),
            unlock_coordinator: Arc::new(PublisherUnlockCoordinator::new()),
            pause_tx,
            _pause_rx,
            cancel_token: CancellationToken::new(),
        };

        {
            let mut jobs = self.jobs.write().unwrap_or_else(|e| e.into_inner());
            jobs.insert(id, managed);
        }
        self.save_checkpoint(&record)?;
        self.emit_job_updated(summary);
        Ok(record)
    }

    pub fn get_job(&self, job_id: &str) -> Option<JobRecord> {
        let jobs = self.jobs.read().unwrap_or_else(|e| e.into_inner());
        jobs.get(job_id).map(|m| m.record.clone())
    }

    pub fn get_summary(&self, job_id: &str) -> Option<JobSummary> {
        let now = now_ms();
        let jobs = self.jobs.read().unwrap_or_else(|e| e.into_inner());
        jobs.get(job_id).map(|m| m.record.summary(now))
    }

    pub fn list_summaries(&self) -> Vec<JobSummary> {
        let now = now_ms();
        let jobs = self.jobs.read().unwrap_or_else(|e| e.into_inner());
        let mut out: Vec<_> = jobs.values().map(|m| m.record.summary(now)).collect();
        out.sort_by_key(|a| std::cmp::Reverse(a.created_at_ms));
        out
    }

    pub fn cancellation_token(&self, job_id: &str) -> Option<CancellationToken> {
        let jobs = self.jobs.read().unwrap_or_else(|e| e.into_inner());
        jobs.get(job_id).map(|m| m.cancel_token.clone())
    }

    /// Wait cleanly while the job is `Paused` without busy polling.
    /// Returns `false` if the job was cancelled or missing; `true` when active.
    pub async fn wait_if_paused(&self, job_id: &str) -> bool {
        let (mut rx, cancel) = {
            let jobs = self.jobs.read().unwrap_or_else(|e| e.into_inner());
            let Some(m) = jobs.get(job_id) else {
                // Unmanaged job ids (e.g. daemon cache-only single fetches) have
                // no pause/cancel state and should run normally.
                return true;
            };
            if m.record.state == JobState::Cancelled {
                return false;
            }
            if !*m.pause_tx.borrow() {
                return true;
            }
            (m.pause_tx.subscribe(), m.cancel_token.clone())
        };

        loop {
            if cancel.is_cancelled() {
                return false;
            }
            if !*rx.borrow_and_update() {
                return true;
            }
            tokio::select! {
                _ = cancel.cancelled() => return false,
                changed = rx.changed() => {
                    if changed.is_err() {
                        return !cancel.is_cancelled();
                    }
                }
            }
        }
    }

    /// Transition one paper in a job using the strict FSM rules.
    #[allow(clippy::too_many_arguments)]
    pub fn transition_paper(
        &self,
        job_id: &str,
        paper_key: &str,
        next: PaperLifecycleState,
        lanes: Option<LaneMask>,
        reason: Option<String>,
        error_type: Option<String>,
        next_action: Option<String>,
    ) -> Result<StateTransitionEvent> {
        self.transition_paper_with_artifact(
            job_id,
            paper_key,
            next,
            lanes,
            reason,
            error_type,
            next_action,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn transition_paper_with_artifact(
        &self,
        job_id: &str,
        paper_key: &str,
        next: PaperLifecycleState,
        lanes: Option<LaneMask>,
        reason: Option<String>,
        error_type: Option<String>,
        next_action: Option<String>,
        artifact_path: Option<String>,
    ) -> Result<StateTransitionEvent> {
        let now = now_ms();
        let (ev, summary, paper_snap, meta_snap, completed_snapshot) = {
            let mut jobs = self.jobs.write().unwrap_or_else(|e| e.into_inner());
            let managed = jobs
                .get_mut(job_id)
                .ok_or_else(|| FetchError::InvalidInput(format!("unknown job_id: {job_id}")))?;
            let rec = managed.record.papers.get_mut(paper_key).ok_or_else(|| {
                FetchError::InvalidInput(format!("unknown paper {paper_key} in job {job_id}"))
            })?;

            let ev = rec.transition(next, lanes, reason, error_type, next_action, now)?;
            if let Some(path) = artifact_path {
                rec.artifact_path = Some(path);
            }
            managed.record.updated_at_ms = now;

            // Auto-complete job when all papers have reached a terminal state.
            if managed.record.state == JobState::Running
                && !managed.record.papers.is_empty()
                && managed
                    .record
                    .papers
                    .values()
                    .all(|p| p.state.is_terminal())
            {
                managed.record.state = JobState::Completed;
            }

            let summary = managed.record.summary(now);
            // Only the changed paper + scalar job row are captured for the
            // incremental checkpoint; the full record is cloned solely on
            // final job completion (for the JSON baseline snapshot).
            let paper_snap = managed
                .record
                .papers
                .get(paper_key)
                .expect("checked above")
                .clone();
            let meta_snap = JobMetaSnapshot::from_record(&managed.record);
            let completed_snapshot = (managed.record.state == JobState::Completed
                && next.is_terminal())
            .then(|| managed.record.clone());
            (ev, summary, paper_snap, meta_snap, completed_snapshot)
        };

        // Incremental checkpoint: one paper row + job row, one transaction.
        let meta = meta_snap.to_checkpoint_meta(None, None);
        self.persist_paper_checkpoints(&meta, std::slice::from_ref(&paper_snap))?;
        if let Some(record) = completed_snapshot {
            self.write_json_checkpoint(&record)?;
        }
        self.emit_transition(job_id, &ev);
        self.emit_job_updated(summary);
        Ok(ev)
    }

    /// Register a `ManualRequired` outcome into a publisher/school-scoped unlock group.
    /// Automatically transitions the paper to `ManualRequired`, attaches `action_id`
    /// and `scope`, and persists the updated group in the job checkpoint.
    #[allow(clippy::too_many_arguments)]
    pub fn register_manual_required(
        &self,
        job_id: &str,
        paper_key: &str,
        scope: Option<&str>,
        channel: &str,
        reason: &str,
        url: &str,
    ) -> Result<EnqueueUnlockResult> {
        let now = now_ms();
        let (enqueue_res, ev, summary, paper_snap, meta_snap, unlock_groups) = {
            let mut jobs = self.jobs.write().unwrap_or_else(|e| e.into_inner());
            let managed = jobs
                .get_mut(job_id)
                .ok_or_else(|| FetchError::InvalidInput(format!("unknown job_id: {job_id}")))?;

            let (publisher, doi) = {
                let rec = managed.record.papers.get(paper_key).ok_or_else(|| {
                    FetchError::InvalidInput(format!("unknown paper {paper_key} in job {job_id}"))
                })?;
                (rec.publisher.clone(), rec.paper.doi.clone())
            };

            let scope_key = PublisherUnlockCoordinator::normalize_scope(scope, &publisher, channel);
            let enqueue_res = managed.unlock_coordinator.enqueue_manual_required(
                &scope_key,
                &publisher,
                channel,
                reason,
                paper_key,
                doi.as_deref(),
                url,
            );

            let rec = managed
                .record
                .papers
                .get_mut(paper_key)
                .expect("checked above");
            rec.unlock_scope = Some(enqueue_res.group.scope.clone());
            rec.unlock_action_id = Some(enqueue_res.group.action_id.clone());
            let ev = rec.transition(
                PaperLifecycleState::ManualRequired,
                Some(LaneMask::MANUAL_UNLOCK),
                Some(reason.to_string()),
                Some("manual_required".to_string()),
                Some("manual_unlock".to_string()),
                now,
            )?;

            managed.record.unlock_groups = managed.unlock_coordinator.all_groups_map();
            managed.record.updated_at_ms = now;
            let summary = managed.record.summary(now);
            let paper_snap = managed
                .record
                .papers
                .get(paper_key)
                .expect("checked above")
                .clone();
            let meta_snap = JobMetaSnapshot::from_record(&managed.record);
            let unlock_groups = managed.record.unlock_groups.clone();
            (
                enqueue_res,
                ev,
                summary,
                paper_snap,
                meta_snap,
                unlock_groups,
            )
        };

        let meta = meta_snap.to_checkpoint_meta(None, Some(serde_json::to_string(&unlock_groups)?));
        self.persist_paper_checkpoints(&meta, std::slice::from_ref(&paper_snap))?;
        self.emit_transition(job_id, &ev);
        self.emit_unlock_group(job_id, &enqueue_res.group, enqueue_res.is_new_group);
        self.emit_job_updated(summary);
        Ok(enqueue_res)
    }

    /// Transition all papers waiting in `scope_or_action_id` to `Unlocking`
    /// when the user initiates the single browser unlock.
    pub fn begin_scope_unlock(
        &self,
        job_id: &str,
        scope_or_action_id: &str,
    ) -> Result<Option<PublisherUnlockGroup>> {
        let now = now_ms();
        let (group, events, summary, changed, meta_snap, unlock_groups) = {
            let mut jobs = self.jobs.write().unwrap_or_else(|e| e.into_inner());
            let managed = jobs
                .get_mut(job_id)
                .ok_or_else(|| FetchError::InvalidInput(format!("unknown job_id: {job_id}")))?;
            let Some(group) = managed.unlock_coordinator.begin_unlock(scope_or_action_id) else {
                return Ok(None);
            };
            let mut events = Vec::new();
            let mut changed = Vec::new();
            for key in &group.waiting_paper_keys {
                if let Some(rec) = managed.record.papers.get_mut(key) {
                    if rec.state == PaperLifecycleState::ManualRequired {
                        if let Ok(ev) = rec.transition(
                            PaperLifecycleState::Unlocking,
                            Some(LaneMask::BROWSER.union(LaneMask::MANUAL_UNLOCK)),
                            Some("user unlocking session".to_string()),
                            None,
                            None,
                            now,
                        ) {
                            events.push(ev);
                            changed.push(rec.clone());
                        }
                    }
                }
            }
            managed.record.unlock_groups = managed.unlock_coordinator.all_groups_map();
            managed.record.updated_at_ms = now;
            let summary = managed.record.summary(now);
            let meta_snap = JobMetaSnapshot::from_record(&managed.record);
            let unlock_groups = managed.record.unlock_groups.clone();
            (group, events, summary, changed, meta_snap, unlock_groups)
        };

        let meta = meta_snap.to_checkpoint_meta(None, Some(serde_json::to_string(&unlock_groups)?));
        self.persist_paper_checkpoints(&meta, &changed)?;
        for ev in &events {
            self.emit_transition(job_id, ev);
        }
        self.emit_unlock_group(job_id, &group, false);
        self.emit_job_updated(summary);
        Ok(Some(group))
    }

    /// Complete the single grouped unlock for `scope` and drain ALL waiting papers,
    /// transitioning each back into `RacingLanes` so `@router-publishers` immediately
    /// cascades them in parallel using the newly persisted session cookies.
    pub fn drain_waiting_for_scope(&self, job_id: &str, scope: &str) -> Result<Vec<PaperRef>> {
        let now = now_ms();
        let (cascaded, events, summary, changed, meta_snap, unlock_groups, group_opt) = {
            let mut jobs = self.jobs.write().unwrap_or_else(|e| e.into_inner());
            let managed = jobs
                .get_mut(job_id)
                .ok_or_else(|| FetchError::InvalidInput(format!("unknown job_id: {job_id}")))?;
            let entries = managed.unlock_coordinator.drain_waiting_for_scope(scope);
            let group_opt = managed.unlock_coordinator.get_group(scope);
            let mut cascaded = Vec::with_capacity(entries.len());
            let mut events = Vec::new();
            let mut changed = Vec::new();
            for entry in entries {
                if let Some(rec) = managed.record.papers.get_mut(&entry.paper_key) {
                    if matches!(
                        rec.state,
                        PaperLifecycleState::ManualRequired | PaperLifecycleState::Unlocking
                    ) {
                        if let Ok(ev) = rec.transition(
                            PaperLifecycleState::RacingLanes,
                            Some(LaneMask::INSTITUTION.union(LaneMask::BROWSER)),
                            Some(format!("scope {scope} unlocked; cascading download")),
                            None,
                            None,
                            now,
                        ) {
                            events.push(ev);
                            changed.push(rec.clone());
                        }
                    }
                    cascaded.push(rec.paper.clone());
                }
            }
            if !cascaded.is_empty() && managed.record.state == JobState::Completed {
                managed.record.state = JobState::Running;
            }
            managed.record.unlock_groups = managed.unlock_coordinator.all_groups_map();
            managed.record.updated_at_ms = now;
            let summary = managed.record.summary(now);
            let meta_snap = JobMetaSnapshot::from_record(&managed.record);
            let unlock_groups = managed.record.unlock_groups.clone();
            (
                cascaded,
                events,
                summary,
                changed,
                meta_snap,
                unlock_groups,
                group_opt,
            )
        };

        let meta = meta_snap.to_checkpoint_meta(None, Some(serde_json::to_string(&unlock_groups)?));
        self.persist_paper_checkpoints(&meta, &changed)?;
        for ev in &events {
            self.emit_transition(job_id, ev);
        }
        if let Some(group) = group_opt {
            self.emit_unlock_group(job_id, &group, false);
        }
        self.emit_job_updated(summary);
        Ok(cascaded)
    }

    pub fn active_unlock_groups(&self, job_id: &str) -> Vec<PublisherUnlockGroup> {
        let jobs = self.jobs.read().unwrap_or_else(|e| e.into_inner());
        jobs.get(job_id)
            .map(|m| m.unlock_coordinator.active_groups())
            .unwrap_or_default()
    }

    /// Transition a finished batch job from `Running` -> `Completed` on clean
    /// exit (even when some items ended in `ManualRequired`, `NotEntitled`, or
    /// `Failed`), flushing both the SQLite checkpoint and JSON snapshot so
    /// `jobs list` never leaves finished batches stuck in `Running`.
    pub fn finalize_job(&self, job_id: &str) -> Result<JobSummary> {
        let now = now_ms();
        let (summary, record_opt, meta_snap_opt) = {
            let mut jobs = self.jobs.write().unwrap_or_else(|e| e.into_inner());
            let managed = jobs
                .get_mut(job_id)
                .ok_or_else(|| FetchError::InvalidInput(format!("unknown job_id: {job_id}")))?;
            if managed.record.state == JobState::Running {
                managed.record.state = JobState::Completed;
                managed.record.updated_at_ms = now;
                let summary = managed.record.summary(now);
                let meta_snap = JobMetaSnapshot::from_record(&managed.record);
                (summary, Some(managed.record.clone()), Some(meta_snap))
            } else {
                (managed.record.summary(now), None, None)
            }
        };
        if let Some(meta_snap) = meta_snap_opt {
            let meta = meta_snap.to_checkpoint_meta(None, None);
            self.persist_paper_checkpoints(&meta, &[])?;
        }
        if let Some(record) = record_opt {
            self.write_json_checkpoint(&record)?;
        }
        self.emit_job_updated(summary.clone());
        Ok(summary)
    }

    /// Execute `Pause`, `Resume`, `Cancel`, or `RetryFailed` on a job and persist checkpoint.
    pub fn control_job(&self, job_id: &str, cmd: JobControlCommand) -> Result<JobSummary> {
        let now = now_ms();
        let (summary, events, record, changed, meta_snap) = {
            let mut jobs = self.jobs.write().unwrap_or_else(|e| e.into_inner());
            let managed = jobs
                .get_mut(job_id)
                .ok_or_else(|| FetchError::InvalidInput(format!("unknown job_id: {job_id}")))?;
            let mut events = Vec::new();
            let mut changed: Vec<PaperStateRecord> = Vec::new();

            match cmd {
                JobControlCommand::Pause => {
                    if managed.record.state == JobState::Running {
                        managed.record.state = JobState::Paused;
                        managed.record.paused_at_ms = Some(now);
                        managed.pause_tx.send_replace(true);
                    }
                }
                JobControlCommand::Resume => {
                    if managed.record.state == JobState::Paused {
                        if let Some(paused_at) = managed.record.paused_at_ms.take() {
                            managed.record.paused_accum_ms = managed
                                .record
                                .paused_accum_ms
                                .saturating_add(now.saturating_sub(paused_at));
                        }
                        managed.record.state = if managed
                            .record
                            .papers
                            .values()
                            .all(|p| p.state.is_terminal())
                        {
                            JobState::Completed
                        } else {
                            JobState::Running
                        };
                        managed.pause_tx.send_replace(false);
                    }
                }
                JobControlCommand::Cancel => {
                    managed.record.state = JobState::Cancelled;
                    if let Some(paused_at) = managed.record.paused_at_ms.take() {
                        managed.record.paused_accum_ms = managed
                            .record
                            .paused_accum_ms
                            .saturating_add(now.saturating_sub(paused_at));
                    }
                    managed.pause_tx.send_replace(false);
                    managed.cancel_token.cancel();

                    for key in &managed.record.order {
                        if let Some(rec) = managed.record.papers.get_mut(key) {
                            if !rec.state.is_terminal() {
                                if let Ok(ev) = rec.transition(
                                    PaperLifecycleState::Cancelled,
                                    Some(LaneMask::NONE),
                                    Some("job cancelled by user".to_string()),
                                    Some("cancelled".to_string()),
                                    None,
                                    now,
                                ) {
                                    events.push(ev);
                                    changed.push(rec.clone());
                                }
                            }
                        }
                    }
                }
                JobControlCommand::RetryFailed => {
                    let mut reset_any = false;
                    for key in &managed.record.order {
                        if let Some(rec) = managed.record.papers.get_mut(key) {
                            if rec.state == PaperLifecycleState::Failed {
                                if let Ok(ev) = rec.reset_to_queued(now, "retry_failed requested") {
                                    events.push(ev);
                                    changed.push(rec.clone());
                                    reset_any = true;
                                }
                            }
                        }
                    }
                    if reset_any && managed.record.state != JobState::Cancelled {
                        managed.record.state = JobState::Running;
                        managed.record.paused_at_ms = None;
                        managed.pause_tx.send_replace(false);
                    }
                }
            }

            managed.record.updated_at_ms = now;
            let summary = managed.record.summary(now);
            let meta_snap = JobMetaSnapshot::from_record(&managed.record);
            (summary, events, managed.record.clone(), changed, meta_snap)
        };

        // Incremental row for changed papers + job state, plus the full JSON
        // baseline (control operations are rare, so a full snapshot is fine).
        let meta = meta_snap.to_checkpoint_meta(None, None);
        self.persist_paper_checkpoints(&meta, &changed)?;
        self.write_json_checkpoint(&record)?;
        for ev in &events {
            self.emit_transition(job_id, ev);
        }
        self.emit_job_updated(summary.clone());
        Ok(summary)
    }

    /// Return papers that still need execution (i.e. `Queued`), skipping completed
    /// `Ready` / `NotEntitled` / `Cancelled` papers after checkpoint reload.
    pub fn pending_papers_for_resume(&self, job_id: &str) -> Vec<PaperRef> {
        let jobs = self.jobs.read().unwrap_or_else(|e| e.into_inner());
        let Some(managed) = jobs.get(job_id) else {
            return Vec::new();
        };
        managed
            .record
            .order
            .iter()
            .filter_map(|k| managed.record.papers.get(k))
            .filter(|rec| rec.state == PaperLifecycleState::Queued)
            .map(|rec| rec.paper.clone())
            .collect()
    }

    /// Persist only `papers` (usually the single changed paper) plus the job
    /// scalar row, in one SQLite transaction. No-op for in-memory managers.
    fn persist_paper_checkpoints(
        &self,
        meta: &JobCheckpointMeta,
        papers: &[PaperStateRecord],
    ) -> Result<()> {
        let Some(store) = &self.checkpoint_store else {
            return Ok(());
        };
        let rows: Vec<JobCheckpointPaper> = papers
            .iter()
            .map(|p| {
                Ok(JobCheckpointPaper {
                    paper_key: p.paper_key.clone(),
                    record_json: serde_json::to_string(p)?,
                    updated_at_ms: p.updated_at_ms as i64,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        store.upsert_checkpoint(meta, &rows)?;
        Ok(())
    }

    /// Full checkpoint: JSON baseline file plus a full SQLite upsert. Used on
    /// job creation and explicit flushes only — never on the per-paper hot path.
    pub fn save_checkpoint(&self, record: &JobRecord) -> Result<()> {
        self.write_json_checkpoint(record)?;
        if self.checkpoint_store.is_some() {
            let meta = JobMetaSnapshot::from_record(record).to_checkpoint_meta(
                Some(serde_json::to_string(&record.order)?),
                Some(serde_json::to_string(&record.unlock_groups)?),
            );
            let papers: Vec<PaperStateRecord> = record.papers.values().cloned().collect();
            self.persist_paper_checkpoints(&meta, &papers)?;
        }
        Ok(())
    }

    /// Persist a job checkpoint atomically (`temp -> sync -> rename`).
    fn write_json_checkpoint(&self, record: &JobRecord) -> Result<()> {
        let Some(dir) = &self.jobs_dir else {
            return Ok(());
        };
        std::fs::create_dir_all(dir)?;
        let target = dir.join(format!("{}.json", sanitize_job_filename(&record.job_id)));
        let nonce = self.checkpoint_seq.fetch_add(1, Ordering::Relaxed);
        let tmp = dir.join(format!(
            ".{}.tmp.{}.{}",
            sanitize_job_filename(&record.job_id),
            std::process::id(),
            nonce
        ));
        let json = serde_json::to_vec_pretty(record)?;
        {
            use std::io::Write;
            let mut file = std::fs::File::create(&tmp)?;
            file.write_all(&json)?;
            file.sync_all()?;
        }
        // Windows `rename` fails if destination exists when using some lower-level
        // primitives, whereas `std::fs::rename` replaces on NTFS on modern Rust;
        // fallback remove+rename if needed.
        if let Err(err) = std::fs::rename(&tmp, &target) {
            if target.exists() {
                let _ = std::fs::remove_file(&target);
                std::fs::rename(&tmp, &target)?;
            } else {
                let _ = std::fs::remove_file(&tmp);
                return Err(FetchError::Io(err));
            }
        }
        Ok(())
    }

    /// Reload all persisted job checkpoints from disk (e.g. on daemon startup).
    /// Any paper stuck in an in-flight state from an abrupt shutdown is reset to
    /// `Queued`, preserving all `Ready`, `NotEntitled`, `Failed`, and `Cancelled` papers.
    pub fn reload_all_checkpoints(&self) -> Result<usize> {
        let Some(dir) = &self.jobs_dir else {
            return Ok(0);
        };
        let now = now_ms();

        // 1) JSON baselines (written on creation / control / completion).
        let mut records: Vec<JobRecord> = Vec::new();
        if dir.exists() {
            for entry in std::fs::read_dir(dir)? {
                let entry = entry?;
                let path = entry.path();
                if path.extension().and_then(|e| e.to_str()) != Some("json") {
                    continue;
                }
                let raw = match std::fs::read(&path) {
                    Ok(bytes) => bytes,
                    Err(_) => continue,
                };
                if let Ok(rec) = serde_json::from_slice::<JobRecord>(&raw) {
                    records.push(rec);
                }
            }
        }

        // 2) Incremental SQLite rows win over the JSON baseline wherever they
        // are at least as new; jobs present only in SQLite are rebuilt.
        if let Some(store) = &self.checkpoint_store {
            for (meta, papers) in store.load_all_checkpoints()? {
                let parse_state = |s: &str| {
                    serde_json::from_str::<JobState>(&format!("\"{s}\""))
                        .unwrap_or(JobState::Running)
                };
                if let Some(record) = records.iter_mut().find(|r| r.job_id == meta.job_id) {
                    if meta.updated_at_ms >= record.updated_at_ms as i64 {
                        record.name = meta.name.clone();
                        record.state = parse_state(&meta.state);
                        record.strategy = meta.strategy.clone();
                        record.created_at_ms = meta.created_at_ms.max(0) as u64;
                        record.updated_at_ms = meta.updated_at_ms.max(0) as u64;
                        record.paused_accum_ms = meta.paused_accum_ms.max(0) as u64;
                        record.paused_at_ms = meta.paused_at_ms.map(|v| v.max(0) as u64);
                        if let Some(order_json) = &meta.order_json {
                            if let Ok(order) = serde_json::from_str::<Vec<String>>(order_json) {
                                if !order.is_empty() {
                                    record.order = order;
                                }
                            }
                        }
                        if let Some(groups_json) = &meta.unlock_groups_json {
                            if let Ok(groups) = serde_json::from_str(groups_json) {
                                record.unlock_groups = groups;
                            }
                        }
                    }
                    for row in &papers {
                        if let Ok(paper) =
                            serde_json::from_str::<PaperStateRecord>(&row.record_json)
                        {
                            let key = paper.paper_key.clone();
                            let wins = match record.papers.get(&key) {
                                None => true,
                                Some(cur) => row.updated_at_ms >= cur.updated_at_ms as i64,
                            };
                            if wins {
                                if !record.papers.contains_key(&key) && !record.order.contains(&key)
                                {
                                    record.order.push(key.clone());
                                }
                                record.papers.insert(key, paper);
                            }
                        }
                    }
                } else {
                    let mut paper_map: HashMap<String, PaperStateRecord> = HashMap::new();
                    for row in &papers {
                        if let Ok(paper) =
                            serde_json::from_str::<PaperStateRecord>(&row.record_json)
                        {
                            paper_map.insert(paper.paper_key.clone(), paper);
                        }
                    }
                    let mut order: Vec<String> = meta
                        .order_json
                        .as_deref()
                        .and_then(|j| serde_json::from_str::<Vec<String>>(j).ok())
                        .unwrap_or_default()
                        .into_iter()
                        .filter(|k| paper_map.contains_key(k))
                        .collect();
                    for key in paper_map.keys() {
                        if !order.contains(key) {
                            order.push(key.clone());
                        }
                    }
                    records.push(JobRecord {
                        job_id: meta.job_id.clone(),
                        name: meta.name.clone(),
                        state: parse_state(&meta.state),
                        strategy: meta.strategy.clone(),
                        created_at_ms: meta.created_at_ms.max(0) as u64,
                        updated_at_ms: meta.updated_at_ms.max(0) as u64,
                        paused_accum_ms: meta.paused_accum_ms.max(0) as u64,
                        paused_at_ms: meta.paused_at_ms.map(|v| v.max(0) as u64),
                        papers: paper_map,
                        order,
                        unlock_groups: meta
                            .unlock_groups_json
                            .as_deref()
                            .and_then(|j| serde_json::from_str(j).ok())
                            .unwrap_or_default(),
                    });
                }
            }
        }

        let mut loaded = 0usize;
        let mut updated_records = Vec::new();
        let mut jobs = self.jobs.write().unwrap_or_else(|e| e.into_inner());

        for mut record in records {
            let mut touched = false;
            for rec in record.papers.values_mut() {
                if rec.state.is_in_flight() {
                    let _ = rec.reset_to_queued(now, "recovered from interrupted job checkpoint");
                    touched = true;
                }
            }
            if record.state == JobState::Paused {
                record.paused_at_ms.get_or_insert(now);
            }
            if touched {
                record.updated_at_ms = now;
                updated_records.push(record.clone());
            }

            let is_paused = record.state == JobState::Paused;
            let is_cancelled = record.state == JobState::Cancelled;
            let (pause_tx, _pause_rx) = watch::channel(is_paused);
            let cancel_token = CancellationToken::new();
            if is_cancelled {
                cancel_token.cancel();
            }
            let unlock_coordinator = Arc::new(PublisherUnlockCoordinator::from_groups(
                record.unlock_groups.clone(),
            ));
            let job_id = record.job_id.clone();
            jobs.insert(
                job_id,
                ManagedJob {
                    record,
                    unlock_coordinator,
                    pause_tx,
                    _pause_rx,
                    cancel_token,
                },
            );
            loaded += 1;
        }
        drop(jobs);

        for rec in updated_records {
            let _ = self.save_checkpoint(&rec);
        }
        Ok(loaded)
    }

    fn emit_transition(&self, job_id: &str, ev: &StateTransitionEvent) {
        let _ = self.tx.send(StateMachineEvent::PaperLifecycle {
            job_id: job_id.to_string(),
            paper: ev.paper_key.clone(),
            doi: ev.doi.clone(),
            publisher: ev.publisher.clone(),
            state: ev.to,
            previous_state: ev.from,
            active_lanes: ev
                .active_lanes
                .active_names()
                .into_iter()
                .map(str::to_string)
                .collect(),
            prev_stage_duration_ms: ev.prev_stage_duration_ms,
            reason: ev.reason.clone(),
            error_type: ev.error_type.clone(),
            next_action: ev.next_action.clone(),
            timestamp_ms: ev.timestamp_ms,
        });

        if let Some(bus) = &self.events_bus {
            bus.paper_lifecycle(
                &ev.paper_key,
                ev.doi.as_deref(),
                ev.to.as_str(),
                Some(job_id),
                ev.reason.as_deref(),
            );
            bus.paper_status(
                ev.paper_key.clone(),
                ev.doi.clone(),
                ev.to.as_str(),
                None,
                None,
                None,
                ev.reason.clone(),
                Some(ev.prev_stage_duration_ms),
            );
        }
    }

    fn emit_unlock_group(&self, job_id: &str, group: &PublisherUnlockGroup, is_new_group: bool) {
        let _ = self.tx.send(StateMachineEvent::UnlockGroupUpdated {
            job_id: job_id.to_string(),
            group: group.clone(),
            is_new_group,
        });
        if let Some(bus) = &self.events_bus {
            bus.manual_group_updated(
                &group.action_id,
                &group.scope,
                Some(&group.publisher),
                &group.representative_url,
                group.waiting_dois.clone(),
            );
        }
    }

    fn emit_job_updated(&self, summary: JobSummary) {
        if let Some(bus) = &self.events_bus {
            bus.job_updated(crate::domain::JobSummary {
                job_id: summary.job_id.clone(),
                name: Some(summary.name.clone()),
                state: summary.state.as_str().to_string(),
                total: summary.total,
                counts: summary.counts.clone(),
                completed: summary.completed_count,
                failed: summary.failed_count,
                papers_per_sec: summary.papers_per_sec,
                eta_ms: summary.eta_ms,
                updated_at_ms: summary.updated_at_ms,
            });
        }
        let _ = self.tx.send(StateMachineEvent::JobUpdated { job: summary });
    }
}

fn sanitize_job_filename(id: &str) -> String {
    id.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// Order a batch round-robin across publisher groups so concurrent workers
/// saturate different publishers in parallel instead of piling onto one host's
/// per-host semaphore.
pub fn schedule_by_publisher(papers: Vec<PaperRef>) -> Vec<PaperRef> {
    let mut buckets: HashMap<PublisherId, VecDeque<PaperRef>> = HashMap::new();
    let mut bucket_order: Vec<PublisherId> = Vec::new();

    for paper in papers {
        let pub_id = classify_publisher(paper.doi.as_deref(), paper.input.as_deref());
        if !buckets.contains_key(&pub_id) {
            bucket_order.push(pub_id);
        }
        buckets.entry(pub_id).or_default().push_back(paper);
    }

    let mut out = Vec::new();
    let mut active = true;
    while active {
        active = false;
        for pub_id in &bucket_order {
            if let Some(q) = buckets.get_mut(pub_id) {
                if let Some(p) = q.pop_front() {
                    out.push(p);
                    if !q.is_empty() {
                        active = true;
                    }
                }
            }
        }
    }
    out
}

/// Per-host / per-publisher batch circuit breaker: after `threshold` consecutive
/// `429` or `ip_blocked` events on a host, trips ONLY that host/publisher lane
/// without halting unrelated publishers.
#[derive(Debug)]
pub struct HostCircuitBreaker {
    threshold: u32,
    consecutive_failures: RwLock<HashMap<String, u32>>,
    tripped_hosts: RwLock<HashSet<String>>,
}

impl Default for HostCircuitBreaker {
    fn default() -> Self {
        Self::new(3)
    }
}

impl HostCircuitBreaker {
    pub fn new(threshold: u32) -> Self {
        Self {
            threshold: threshold.max(1),
            consecutive_failures: RwLock::new(HashMap::new()),
            tripped_hosts: RwLock::new(HashSet::new()),
        }
    }

    pub fn record_success(&self, host: &str) {
        let key = host.to_ascii_lowercase();
        let mut counts = self
            .consecutive_failures
            .write()
            .unwrap_or_else(|e| e.into_inner());
        counts.remove(&key);
    }

    /// Record a rate-limit/block error for `host`. Returns `true` if this failure
    /// tripped the circuit breaker for `host`.
    pub fn record_throttle_or_block(&self, host: &str) -> bool {
        let key = host.to_ascii_lowercase();
        let mut counts = self
            .consecutive_failures
            .write()
            .unwrap_or_else(|e| e.into_inner());
        let count = counts.entry(key.clone()).or_insert(0);
        *count = count.saturating_add(1);
        if *count >= self.threshold {
            drop(counts);
            let mut tripped = self
                .tripped_hosts
                .write()
                .unwrap_or_else(|e| e.into_inner());
            tripped.insert(key)
        } else {
            false
        }
    }

    pub fn is_tripped(&self, host: &str) -> bool {
        let key = host.to_ascii_lowercase();
        self.tripped_hosts
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .contains(&key)
    }

    pub fn reset_host(&self, host: &str) {
        let key = host.to_ascii_lowercase();
        self.consecutive_failures
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&key);
        self.tripped_hosts
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&key);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn doi_ref(doi: &str) -> PaperRef {
        PaperRef::parse_input(doi).expect("valid doi")
    }

    #[test]
    fn fsm_valid_and_illegal_transitions() {
        let mut rec = PaperStateRecord::new(doi_ref("10.1016/j.joca.2024.01.001"), 1000);
        assert_eq!(rec.state, PaperLifecycleState::Queued);

        // Illegal: Queued -> Downloading (skips metadata/racing)
        assert!(rec
            .transition(
                PaperLifecycleState::Downloading,
                None,
                None,
                None,
                None,
                1010
            )
            .is_err());

        // Valid happy path
        rec.transition(
            PaperLifecycleState::ResolvingMetadata,
            Some(LaneMask::OPENALEX),
            None,
            None,
            None,
            1020,
        )
        .unwrap();
        rec.transition(
            PaperLifecycleState::RacingLanes,
            Some(LaneMask::OPENALEX.union(LaneMask::TDM)),
            None,
            None,
            None,
            1040,
        )
        .unwrap();
        rec.transition(
            PaperLifecycleState::Downloading,
            Some(LaneMask::TDM),
            None,
            None,
            None,
            1100,
        )
        .unwrap();
        rec.transition(
            PaperLifecycleState::Verifying,
            Some(LaneMask::TDM),
            None,
            None,
            None,
            1200,
        )
        .unwrap();
        rec.transition(
            PaperLifecycleState::AdaptingFormat,
            Some(LaneMask::TDM),
            None,
            None,
            None,
            1250,
        )
        .unwrap();
        let ev = rec
            .transition(PaperLifecycleState::Ready, None, None, None, None, 1300)
            .unwrap();
        assert_eq!(ev.from, PaperLifecycleState::AdaptingFormat);
        assert_eq!(ev.to, PaperLifecycleState::Ready);
        assert_eq!(ev.prev_stage_duration_ms, 50);
        assert_eq!(rec.stage_durations_ms.get("downloading"), Some(&100));

        // Illegal: Ready -> Downloading
        assert!(rec
            .transition(
                PaperLifecycleState::Downloading,
                None,
                None,
                None,
                None,
                1400
            )
            .is_err());

        // Illegal: NotEntitled -> Unlocking (compliance guard)
        let mut ne = PaperStateRecord::new(doi_ref("10.1002/art.99999"), 1000);
        ne.transition(
            PaperLifecycleState::RacingLanes,
            None,
            None,
            None,
            None,
            1010,
        )
        .unwrap();
        ne.transition(
            PaperLifecycleState::NotEntitled,
            None,
            Some("no subscription".into()),
            Some("not_entitled".into()),
            None,
            1050,
        )
        .unwrap();
        assert!(ne
            .transition(PaperLifecycleState::Unlocking, None, None, None, None, 1060)
            .is_err());
    }

    #[test]
    fn checkpoint_save_and_reload_resumes_only_unfinished_papers() {
        let dir = tempdir().unwrap();
        let p_ready = doi_ref("10.1016/j.joca.2024.01.001");
        let p_inflight = doi_ref("10.1002/art.2024.002");
        let p_queued = doi_ref("10.1007/s00167-024-0003");
        let p_not_entitled = doi_ref("10.1097/corr.0004");

        {
            let mgr = JobManager::open(dir.path(), None).unwrap();
            let job = mgr
                .create_job(
                    Some("batch-restart-test".into()),
                    Some("Knee OA Batch".into()),
                    vec![
                        p_ready.clone(),
                        p_inflight.clone(),
                        p_queued.clone(),
                        p_not_entitled.clone(),
                    ],
                    None,
                )
                .unwrap();

            mgr.transition_paper_with_artifact(
                &job.job_id,
                &p_ready.key(),
                PaperLifecycleState::Ready,
                Some(LaneMask::LOCAL),
                None,
                None,
                None,
                Some("/tmp/ready.pdf".into()),
            )
            .unwrap();

            mgr.transition_paper(
                &job.job_id,
                &p_inflight.key(),
                PaperLifecycleState::RacingLanes,
                Some(LaneMask::INSTITUTION),
                None,
                None,
                None,
            )
            .unwrap();
            mgr.transition_paper(
                &job.job_id,
                &p_inflight.key(),
                PaperLifecycleState::Downloading,
                Some(LaneMask::INSTITUTION),
                None,
                None,
                None,
            )
            .unwrap();

            mgr.transition_paper(
                &job.job_id,
                &p_not_entitled.key(),
                PaperLifecycleState::RacingLanes,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            mgr.transition_paper(
                &job.job_id,
                &p_not_entitled.key(),
                PaperLifecycleState::NotEntitled,
                None,
                Some("confirmed not entitled".into()),
                Some("not_entitled".into()),
                None,
            )
            .unwrap();

            // Force checkpoint flush for the mid-flight paper
            let latest = mgr.get_job("batch-restart-test").unwrap();
            mgr.save_checkpoint(&latest).unwrap();
        }

        // Simulate daemon restart with a brand new JobManager pointing at same dir
        let restarted = JobManager::open(dir.path(), None).unwrap();
        let reloaded = restarted.get_job("batch-restart-test").unwrap();
        assert_eq!(
            reloaded.papers.get(&p_ready.key()).unwrap().state,
            PaperLifecycleState::Ready
        );
        assert_eq!(
            reloaded.papers.get(&p_not_entitled.key()).unwrap().state,
            PaperLifecycleState::NotEntitled
        );
        // Interrupted in-flight paper must be reset to Queued
        assert_eq!(
            reloaded.papers.get(&p_inflight.key()).unwrap().state,
            PaperLifecycleState::Queued
        );

        let to_run = restarted.pending_papers_for_resume("batch-restart-test");
        let keys: Vec<_> = to_run.iter().map(|p| p.key()).collect();
        assert_eq!(keys, vec![p_inflight.key(), p_queued.key()]);
    }

    #[tokio::test]
    async fn pause_resume_cancel_and_retry_failed_controls() {
        let dir = tempdir().unwrap();
        let mgr = Arc::new(JobManager::open(dir.path(), None).unwrap());
        let p1 = doi_ref("10.1016/j.1");
        let p2 = doi_ref("10.1002/j.2");
        let p3 = doi_ref("10.1007/j.3");

        mgr.create_job(
            Some("ctrl-job".into()),
            None,
            vec![p1.clone(), p2.clone(), p3.clone()],
            None,
        )
        .unwrap();

        mgr.transition_paper(
            "ctrl-job",
            &p1.key(),
            PaperLifecycleState::Ready,
            None,
            None,
            None,
            None,
        )
        .unwrap();
        mgr.transition_paper(
            "ctrl-job",
            &p2.key(),
            PaperLifecycleState::RacingLanes,
            None,
            None,
            None,
            None,
        )
        .unwrap();
        mgr.transition_paper(
            "ctrl-job",
            &p2.key(),
            PaperLifecycleState::Failed,
            None,
            Some("timeout".into()),
            Some("timeout".into()),
            None,
        )
        .unwrap();

        // Pause and verify wait_if_paused blocks until Resume
        let paused = mgr
            .control_job("ctrl-job", JobControlCommand::Pause)
            .unwrap();
        assert_eq!(paused.state, JobState::Paused);

        let mgr_clone = mgr.clone();
        let waiter = tokio::spawn(async move { mgr_clone.wait_if_paused("ctrl-job").await });
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        assert!(!waiter.is_finished());

        let resumed = mgr
            .control_job("ctrl-job", JobControlCommand::Resume)
            .unwrap();
        assert_eq!(resumed.state, JobState::Running);
        assert!(waiter.await.unwrap());

        // RetryFailed resets only Failed (p2), preserving Ready (p1) and Queued (p3)
        let retried = mgr
            .control_job("ctrl-job", JobControlCommand::RetryFailed)
            .unwrap();
        assert_eq!(retried.ready_count, 1);
        assert_eq!(retried.failed_count, 0);
        assert_eq!(
            mgr.get_job("ctrl-job")
                .unwrap()
                .papers
                .get(&p2.key())
                .unwrap()
                .state,
            PaperLifecycleState::Queued
        );

        // Cancel stops token and marks remaining non-terminal papers Cancelled
        let token = mgr.cancellation_token("ctrl-job").unwrap();
        let cancelled = mgr
            .control_job("ctrl-job", JobControlCommand::Cancel)
            .unwrap();
        assert_eq!(cancelled.state, JobState::Cancelled);
        assert!(token.is_cancelled());
        let job = mgr.get_job("ctrl-job").unwrap();
        assert_eq!(
            job.papers.get(&p1.key()).unwrap().state,
            PaperLifecycleState::Ready
        );
        assert_eq!(
            job.papers.get(&p2.key()).unwrap().state,
            PaperLifecycleState::Cancelled
        );
        assert_eq!(
            job.papers.get(&p3.key()).unwrap().state,
            PaperLifecycleState::Cancelled
        );
    }

    #[test]
    fn publisher_grouped_unlock_coalesces_and_cascades() {
        let mgr = JobManager::in_memory(None);
        let elsevier: Vec<PaperRef> = (1..=12)
            .map(|i| doi_ref(&format!("10.1016/j.joca.2024.{i}")))
            .collect();
        let wiley: Vec<PaperRef> = (1..=8)
            .map(|i| doi_ref(&format!("10.1002/art.2024.{i}")))
            .collect();
        let mut all = Vec::new();
        all.extend(elsevier.clone());
        all.extend(wiley.clone());

        mgr.create_job(Some("unlock-batch".into()), None, all, None)
            .unwrap();

        let mut new_elsevier_popups = 0usize;
        let mut elsevier_action_id = None;
        for (idx, p) in elsevier.iter().enumerate() {
            mgr.transition_paper(
                "unlock-batch",
                &p.key(),
                PaperLifecycleState::RacingLanes,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            let res = mgr
                .register_manual_required(
                    "unlock-batch",
                    &p.key(),
                    Some("publisher:elsevier"),
                    "publisher_sso",
                    "institutional_sso",
                    &format!("https://www.sciencedirect.com/science/article/pii/S00{idx}"),
                )
                .unwrap();
            if res.is_new_group {
                new_elsevier_popups += 1;
                elsevier_action_id = Some(res.group.action_id);
            }
        }

        let mut new_wiley_popups = 0usize;
        for (idx, p) in wiley.iter().enumerate() {
            mgr.transition_paper(
                "unlock-batch",
                &p.key(),
                PaperLifecycleState::RacingLanes,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            let res = mgr
                .register_manual_required(
                    "unlock-batch",
                    &p.key(),
                    Some("publisher:wiley"),
                    "publisher_sso",
                    "institutional_sso",
                    &format!("https://onlinelibrary.wiley.com/doi/10.1002/art.2024.{idx}"),
                )
                .unwrap();
            if res.is_new_group {
                new_wiley_popups += 1;
            }
        }

        // 12 Elsevier DOIs collapsed into 1 group; 8 Wiley DOIs collapsed into 1 group.
        assert_eq!(new_elsevier_popups, 1);
        assert_eq!(new_wiley_popups, 1);

        let groups = mgr.active_unlock_groups("unlock-batch");
        assert_eq!(groups.len(), 2);
        let els_group = groups
            .iter()
            .find(|g| g.scope == "publisher:elsevier")
            .unwrap();
        assert_eq!(els_group.waiting_dois.len(), 12);

        // User initiates 1 unlock for Elsevier -> all 12 transition to Unlocking
        let started = mgr
            .begin_scope_unlock("unlock-batch", elsevier_action_id.as_deref().unwrap())
            .unwrap()
            .unwrap();
        assert_eq!(started.state, UnlockGroupState::Unlocking);
        for p in &elsevier {
            assert_eq!(
                mgr.get_job("unlock-batch")
                    .unwrap()
                    .papers
                    .get(&p.key())
                    .unwrap()
                    .state,
                PaperLifecycleState::Unlocking
            );
        }

        // Unlock completes -> drain_waiting_for_scope returns all 12 and transitions to RacingLanes
        let cascaded = mgr
            .drain_waiting_for_scope("unlock-batch", "publisher:elsevier")
            .unwrap();
        assert_eq!(cascaded.len(), 12);
        for p in &elsevier {
            assert_eq!(
                mgr.get_job("unlock-batch")
                    .unwrap()
                    .papers
                    .get(&p.key())
                    .unwrap()
                    .state,
                PaperLifecycleState::RacingLanes
            );
        }
        // Wiley group remains untouched and waiting
        assert_eq!(mgr.active_unlock_groups("unlock-batch").len(), 1);
        assert_eq!(
            mgr.active_unlock_groups("unlock-batch")[0]
                .waiting_dois
                .len(),
            8
        );
    }

    #[test]
    fn round_robin_scheduler_and_per_host_circuit_breaker() {
        let papers = vec![
            doi_ref("10.1016/a1"),
            doi_ref("10.1016/a2"),
            doi_ref("10.1016/a3"),
            doi_ref("10.1002/b1"),
            doi_ref("10.1002/b2"),
            doi_ref("10.1007/c1"),
        ];
        let scheduled = schedule_by_publisher(papers);
        // First 3 items come from 3 distinct publishers (elsevier, wiley, springer)
        let first_three: Vec<_> = scheduled[..3]
            .iter()
            .map(|p| classify_publisher(p.doi.as_deref(), None))
            .collect();
        assert_eq!(
            first_three,
            vec![
                PublisherId::Elsevier,
                PublisherId::Wiley,
                PublisherId::Springer
            ]
        );

        let cb = HostCircuitBreaker::new(3);
        assert!(!cb.record_throttle_or_block("api.elsevier.com"));
        assert!(!cb.record_throttle_or_block("api.elsevier.com"));
        assert!(cb.record_throttle_or_block("api.elsevier.com"));
        assert!(cb.is_tripped("api.elsevier.com"));
        // Unrelated host is completely unaffected
        assert!(!cb.is_tripped("onlinelibrary.wiley.com"));
        cb.reset_host("api.elsevier.com");
        assert!(!cb.is_tripped("api.elsevier.com"));
    }

    #[test]
    fn incremental_sqlite_checkpoint_survives_restart_and_beats_stale_json() {
        let dir = tempdir().unwrap();
        let papers: Vec<PaperRef> = (0..25)
            .map(|i| doi_ref(&format!("10.1016/j.joca.2024.{i}")))
            .collect();
        let (p_ready, p_failed, p_manual, p_inflight) = (
            papers[0].clone(),
            papers[1].clone(),
            papers[2].clone(),
            papers[3].clone(),
        );

        {
            let mgr = JobManager::open(dir.path(), None).unwrap();
            mgr.create_job(Some("many-job".into()), None, papers.clone(), None)
                .unwrap();

            mgr.transition_paper_with_artifact(
                "many-job",
                &p_ready.key(),
                PaperLifecycleState::Ready,
                Some(LaneMask::LOCAL),
                None,
                None,
                None,
                Some("/tmp/many-ready.pdf".into()),
            )
            .unwrap();

            mgr.transition_paper(
                "many-job",
                &p_failed.key(),
                PaperLifecycleState::RacingLanes,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            mgr.transition_paper(
                "many-job",
                &p_failed.key(),
                PaperLifecycleState::Failed,
                None,
                Some("timeout".into()),
                Some("timeout".into()),
                None,
            )
            .unwrap();

            mgr.transition_paper(
                "many-job",
                &p_manual.key(),
                PaperLifecycleState::RacingLanes,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            mgr.register_manual_required(
                "many-job",
                &p_manual.key(),
                Some("publisher:elsevier"),
                "publisher_sso",
                "institutional_sso",
                "https://www.sciencedirect.com/article/x",
            )
            .unwrap();

            // Non-terminal in-flight transition: persisted incrementally too.
            mgr.transition_paper(
                "many-job",
                &p_inflight.key(),
                PaperLifecycleState::RacingLanes,
                Some(LaneMask::INSTITUTION),
                None,
                None,
                None,
            )
            .unwrap();
        }

        // No full-record JSON rewrite happened on terminal paper transitions:
        // the on-disk baseline still shows the ready paper as Queued.
        let raw = std::fs::read(dir.path().join("jobs/many-job.json")).unwrap();
        let baseline: JobRecord = serde_json::from_slice(&raw).unwrap();
        assert_eq!(
            baseline.papers.get(&p_ready.key()).unwrap().state,
            PaperLifecycleState::Queued,
            "JSON baseline must stay at creation snapshot on per-paper transitions"
        );

        // Fresh manager: SQLite incremental rows win over the stale baseline.
        let restarted = JobManager::open(dir.path(), None).unwrap();
        let reloaded = restarted.get_job("many-job").unwrap();
        let ready = reloaded.papers.get(&p_ready.key()).unwrap();
        assert_eq!(ready.state, PaperLifecycleState::Ready);
        assert_eq!(ready.artifact_path.as_deref(), Some("/tmp/many-ready.pdf"));
        assert_eq!(
            reloaded.papers.get(&p_failed.key()).unwrap().state,
            PaperLifecycleState::Failed
        );
        let manual = reloaded.papers.get(&p_manual.key()).unwrap();
        assert_eq!(manual.state, PaperLifecycleState::ManualRequired);
        assert_eq!(manual.unlock_scope.as_deref(), Some("publisher:elsevier"));
        assert!(
            !reloaded.unlock_groups.is_empty(),
            "unlock groups must survive restart via the job checkpoint row"
        );
        assert_eq!(restarted.active_unlock_groups("many-job").len(), 1);
        // In-flight paper reset to Queued on reload, as before.
        assert_eq!(
            reloaded.papers.get(&p_inflight.key()).unwrap().state,
            PaperLifecycleState::Queued
        );
        let pending: Vec<_> = restarted
            .pending_papers_for_resume("many-job")
            .iter()
            .map(|p| p.key())
            .collect();
        assert!(pending.contains(&p_inflight.key()));
        assert!(pending.contains(&papers[24].key()));
        assert!(!pending.contains(&p_ready.key()));
    }

    #[test]
    fn pause_and_cancel_persist_via_checkpoint_reload() {
        let dir = tempdir().unwrap();
        let p1 = doi_ref("10.1016/j.1");
        let p2 = doi_ref("10.1002/j.2");
        let p3 = doi_ref("10.1007/j.3");

        {
            let mgr = JobManager::open(dir.path(), None).unwrap();
            mgr.create_job(
                Some("ctrl-sqlite".into()),
                None,
                vec![p1.clone(), p2.clone(), p3.clone()],
                None,
            )
            .unwrap();
            mgr.transition_paper(
                "ctrl-sqlite",
                &p1.key(),
                PaperLifecycleState::Ready,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            let paused = mgr
                .control_job("ctrl-sqlite", JobControlCommand::Pause)
                .unwrap();
            assert_eq!(paused.state, JobState::Paused);
        }

        {
            let restarted = JobManager::open(dir.path(), None).unwrap();
            let job = restarted.get_job("ctrl-sqlite").unwrap();
            assert_eq!(job.state, JobState::Paused);
            assert_eq!(
                job.papers.get(&p1.key()).unwrap().state,
                PaperLifecycleState::Ready
            );
            let cancelled = restarted
                .control_job("ctrl-sqlite", JobControlCommand::Cancel)
                .unwrap();
            assert_eq!(cancelled.state, JobState::Cancelled);
        }

        let restarted = JobManager::open(dir.path(), None).unwrap();
        let job = restarted.get_job("ctrl-sqlite").unwrap();
        assert_eq!(job.state, JobState::Cancelled);
        assert_eq!(
            job.papers.get(&p1.key()).unwrap().state,
            PaperLifecycleState::Ready
        );
        assert_eq!(
            job.papers.get(&p2.key()).unwrap().state,
            PaperLifecycleState::Cancelled
        );
        assert_eq!(
            job.papers.get(&p3.key()).unwrap().state,
            PaperLifecycleState::Cancelled
        );
    }

    #[test]
    fn summary_throughput_and_eta_calculation() {
        let mut job = JobRecord::new(
            "eta-job".into(),
            "ETA Test".into(),
            vec![
                doi_ref("10.1016/1"),
                doi_ref("10.1016/2"),
                doi_ref("10.1016/3"),
                doi_ref("10.1016/4"),
            ],
            None,
            10_000,
        );
        job.papers
            .get_mut(&doi_ref("10.1016/1").key())
            .unwrap()
            .transition(PaperLifecycleState::Ready, None, None, None, None, 11_000)
            .unwrap();
        job.papers
            .get_mut(&doi_ref("10.1016/2").key())
            .unwrap()
            .transition(PaperLifecycleState::Ready, None, None, None, None, 12_000)
            .unwrap();
        // 2 completed in 2000ms => 1.0 paper/sec => 2 remaining => eta_ms == 2000
        let summary = job.summary(12_000);
        assert_eq!(summary.completed_count, 2);
        assert_eq!(summary.ready_count, 2);
        assert!((summary.papers_per_sec - 1.0).abs() < 1e-6);
        assert_eq!(summary.eta_ms, Some(2000));
    }
}
