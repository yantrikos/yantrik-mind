//! mind-memory — the typed-memory MOAT over YantrikDB; the **sole writer** to the cognitive graph.
//!
//! A single-owner actor on a dedicated thread owns the `!Sync` `YantrikDB`; the async, Clone
//! `MemoryHandle` talks to it over mpsc + oneshot and implements `mind_types::MemoryFacade`. This
//! cashes in what flat-RAG assistants structurally cannot have: typed **beliefs** with Bayesian
//! revision, **contradiction detection**, and **explanations** (evidence trails). Beliefs are
//! keyed by their proposition text — a belief *is* its proposition.
//!
//! Phase 1 surfaces the belief moat + recall + working-set. Semantic (embedding) recall and real
//! consolidation land in Phase 2 once the embedder is wired.

use std::collections::HashMap;

pub mod receipts;
pub mod erase;

use async_trait::async_trait;
use rusqlite::OptionalExtension;
use tokio::sync::mpsc;
use tokio::sync::oneshot;

use mind_types::{
    AuthError, Belief, BeliefAssertion, Contradiction, Evidence as MEvidence, MemoryFacade,
    MemoryItem, MemoryKind, MindError, RecallQuery, Recalled, Reflection, Result, Skill, Task,
    UncertaintyReason, WorkingSet,
};

use yantrikdb_core::belief::{BeliefRevisionConfig, Evidence as YEvidence};
use yantrikdb_core::contradiction::ContradictionConfig;
use yantrikdb_core::intent::IntentConfig;
use yantrikdb_core::personality_bias::BondLevel;
use yantrikdb_core::state::{
    sigmoid, BeliefPayload, CognitiveEdge, CognitiveEdgeKind, CognitiveNode, EpisodePayload,
    NodeId, NodeIdAllocator, NodeKind, NodePayload, Priority, Provenance, TaskPayload, TaskStatus,
};
use yantrikdb_core::temporal::BurstConfig;
use yantrikdb_core::world_model::{
    ActionKind as WmAction, ActionOutcome as WmOutcome, StateFeatures,
};
use yantrikdb_core::{InteractionOutcome, YantrikDB};

type Reply<T> = oneshot::Sender<std::result::Result<T, String>>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeviceAuthorization {
    Authorized,
    Unauthorized,
    /// Authorization state could not be determined (e.g. the auth check itself failed).
    /// The handle can be constructed, but restricted operations (e.g. retro-dedup) will
    /// return `MindError::NotAuthorized` rather than proceeding with unusable state.
    Unknown,
}

enum Cmd {
    Record {
        text: String,
        reply: Reply<String>,
    },
    // ── Flat memories with their full shape, for the shared memory server ──
    //
    // `Record` above writes to namespace "default", domain "general", type "episodic", always.
    // That was all this mind ever needed, because it only ever wrote memories for itself. A
    // memory server that several minds share needs the rest of the engine's record shape — a
    // namespace so each mind's writes can be told apart, a type, an importance — and a recall
    // that can be narrowed to a namespace. They run here, on the actor thread, because this
    // thread owns the only engine instance: a second instance on the same file is exactly the
    // stale-recall failure the shared server exists to prevent.
    RecordMemory {
        spec: MemoryWrite,
        reply: Reply<String>,
    },
    RecallMemories {
        query: String,
        top_k: usize,
        namespace: Option<String>,
        reply: Reply<Vec<MemoryHit>>,
    },
    ForgetMemory {
        rid: String,
        reply: Reply<bool>,
    },
    /// E.ERASE1: erase a literal from every copy in the store (`apply`), or count where it lives.
    EraseLiteral {
        needle: String,
        apply: bool,
        reply: Reply<erase::EraseReport>,
    },
    RememberObservation {
        text: String,
        source: String,
        reply: Reply<String>,
    },
    GetText {
        rid: String,
        reply: Reply<Option<String>>,
    },
    /// E.GRANT2: who the server stamped a flat memory as written by (None: no such memory).
    MemoryWrittenBy {
        rid: String,
        reply: Reply<Option<Option<WrittenBy>>>,
    },
    AssertBelief {
        statement: String,
        signed_weight: f64,
        source: String,
        provenance: String,
        evidence_version: Option<u64>,
        /// E.MEMSCOPE1: the scope a NEW belief is tagged with, in this same command.
        scope: Option<String>,
        /// E.STAMP1: who is asserting, as the server knows it. None = this Mind's own turn.
        written_by: Option<WrittenBy>,
        reply: Reply<Belief>,
    },
    RecallTyped {
        text: String,
        top_k: usize,
        reply: Reply<Vec<Recalled>>,
    },
    BeliefsMatching {
        needle: String,
        limit: usize,
        reply: Reply<Vec<Belief>>,
    },
    Conflicts {
        reply: Reply<Vec<Contradiction>>,
    },
    Explain {
        statement: String,
        reply: Reply<Option<(Belief, Vec<MEvidence>)>>,
    },
    Relate {
        src: String,
        dst: String,
        rel: String,
        weight: f64,
        reply: Reply<()>,
    },
    // Belief lifecycle: every tombstone carries a reason ("user-deleted" must stay
    // distinguishable from hygiene forever); None = legacy caller → "unspecified".
    Forget {
        statement: String,
        reason: Option<String>,
        reply: Reply<bool>,
    },
    Tombstones {
        reply: Reply<Vec<(String, String, u64)>>,
    },
    Export {
        reply: Reply<String>,
    },
    // cheap task tier (plain node CRUD — no cognitive ops)
    AddTask {
        description: String,
        priority: String,
        due_ms: Option<u64>,
        reply: Reply<Task>,
    },
    ListTasks {
        include_done: bool,
        reply: Reply<Vec<Task>>,
    },
    CompleteTask {
        id: String,
        reply: Reply<bool>,
    },
    // cheap raw transcript (immediate context; isolated table, not the cognitive graph)
    AppendMessage {
        role: String,
        text: String,
        scope: String,
        reply: Reply<()>,
    },
    RecentMessages {
        limit: usize,
        viewer: Option<String>,
        reply: Reply<Vec<(String, String)>>,
    },
    MessagesSinceVisible {
        after_id: i64,
        limit: usize,
        viewer: String,
        reply: Reply<Vec<(i64, String, String)>>,
    },
    MessagesSince {
        after_id: i64,
        limit: usize,
        reply: Reply<Vec<(i64, String, String)>>,
    },
    MemoryCurationBaseline {
        cursor_id: i64,
        next_batch_limit: usize,
        reply: Reply<mind_types::MemoryCurationBaseline>,
    },
    UserTurnTimes {
        since_ms: i64,
        reply: Reply<Vec<i64>>,
    },
    ProactiveBaselineRate {
        reply: Reply<Option<f64>>,
    },
    RecordProactiveOutcomeBackfill {
        sent_ms: i64,
        engaged: bool,
        reply: Reply<()>,
    },
    RecordPredictionOutcome {
        domain: String,
        subject: String,
        raw: f64,
        hit: bool,
        reply: Reply<()>,
    },
    RecordEpisode {
        label: String,
        reply: Reply<()>,
    },
    RecordToolOutcome {
        tool: String,
        ok: bool,
        reply: Reply<()>,
    },
    RecordProactiveOutcome {
        sent_ms: i64,
        engaged: bool,
        reply: Reply<()>,
    },
    ProactiveReceptivity {
        reply: Reply<Option<f64>>,
    },
    RelationshipLens {
        reply: Reply<Option<String>>,
    },
    BeliefCount {
        reply: Reply<u64>,
    },
    ToolTrackRecord {
        reply: Reply<Vec<(String, f64, u64)>>,
    },
    ActivityRhythm {
        local_offset_hours: i32,
        reply: Reply<Option<String>>,
    },
    ForesightReliability {
        subject: String,
        raw: f64,
        reply: Reply<(f64, f64)>,
    },
    MetacogNote {
        reply: Reply<Option<String>>,
    },
    // skill library
    SaveSkill {
        skill: Skill,
        reply: Reply<()>,
    },
    GetSkill {
        name: String,
        reply: Reply<Option<Skill>>,
    },
    ListSkills {
        reply: Reply<Vec<Skill>>,
    },
    RecallSkills {
        query: String,
        limit: usize,
        reply: Reply<Vec<Skill>>,
    },
    RecordSkillOutcome {
        name: String,
        outcome: mind_types::SkillOutcome,
        reply: Reply<()>,
    },
    /// Quarantine one host memory BY IDENTIFIER. Never takes content (E.SEC1c).
    QuarantineRid {
        rid: String,
        reason: String,
        reply: Reply<bool>,
    },
    // Attachable expertise. Mount/unmount are process-local; install copies the pack beside the db
    // so it comes back on every open.
    MountPack {
        path: String,
        reply: Reply<String>,
    },
    InstallPack {
        path: String,
        reply: Reply<String>,
    },
    UnmountPack {
        id: String,
        reply: Reply<()>,
    },
    UninstallPack {
        id: String,
        reply: Reply<bool>,
    },
    ListApproaches {
        limit: usize,
        reply: Reply<Vec<String>>,
    },
    MountedPacks {
        reply: Reply<Vec<mind_types::memory::PackBrief>>,
    },
    /// Seal the given craft texts into a pack file: stage them in a dedicated namespace, seal THAT
    /// namespace only, then remove the staging rows win or lose. The texts arrive pre-gathered and
    /// pre-filtered (see `seal_learned_pack`) — the actor only does the parts that need the db.
    SealCraftPack {
        dest: String,
        name: String,
        version: String,
        texts: Vec<String>,
        reply: Reply<u64>,
    },
    PackContext {
        reply: Reply<Option<String>>,
    },
    RecallFromPacks {
        query: String,
        top_k: usize,
        reply: Reply<Vec<mind_types::memory::PackHit>>,
    },
    ProbePacks {
        query: String,
        top_k: usize,
        reply: Reply<Vec<mind_types::memory::PackProbe>>,
    },
    RecordPackEvent {
        pack_id: String,
        event: mind_types::memory::PackEvent,
        reply: Reply<()>,
    },
    PackStats {
        reply: Reply<Vec<mind_types::memory::PackStats>>,
    },
    // The coverage router (P.3): a library of unmounted packs, read for manifests only.
    SetPackLibrary {
        dir: String,
        reply: Reply<()>,
    },
    AvailablePacks {
        reply: Reply<Vec<mind_types::memory::PackCatalogEntry>>,
    },
    RoutePacks {
        query: String,
        reply: Reply<(
            Vec<mind_types::memory::CoverageMatch>,
            mind_types::memory::PackRoute,
        )>,
    },
    // Standing expertise leases (P.4 v1): operator state in `mind_pack_leases`; mount on grant.
    LeasePack {
        pack_id: String,
        days: u32,
        reason: String,
        granted_by: String,
        reply: Reply<mind_types::memory::PackLease>,
    },
    ReleasePack {
        pack_id: String,
        end: mind_types::memory::LeaseEnd,
        reply: Reply<Option<mind_types::memory::PackLease>>,
    },
    Leases {
        reply: Reply<Vec<mind_types::memory::PackLease>>,
    },
    SweepLeases {
        now_ms: i64,
        reply: Reply<Vec<mind_types::memory::PackLease>>,
    },
    PendingLeaseEvents {
        reply: Reply<Vec<mind_types::memory::LeaseEvent>>,
    },
    /// Test-only: make a lease due NOW, so expiry can be exercised without sleeping or faking a clock.
    #[cfg(any(test, feature = "fixtures"))]
    BackdateLease {
        pack_id: String,
        reply: Reply<()>,
    },
    AckLeaseEvent {
        event_id: String,
        reply: Reply<()>,
    },
    ReconcileLeases {
        reply: Reply<Vec<String>>,
    },
    // goals / preferences (plain text CRUD; no Bayesian revision)
    StoreGoalPref {
        kind: String,
        text: String,
        reply: Reply<()>,
    },
    ListGoalPrefs {
        kind: String,
        reply: Reply<Vec<MemoryItem>>,
    },
    // profile KV (single value per key, latest-wins — distinct from append-distinct goals/prefs)
    SetProfile {
        key: String,
        value: String,
        reply: Reply<()>,
    },
    // group-chat read-isolation: per-belief visibility scope (keyed by proposition). Written only
    // inside a scoped AssertBelief (E.MEMSCOPE1) -- there is no command that re-scopes a belief.
    BeliefScopeMap {
        reply: Reply<std::collections::HashMap<String, String>>,
    },
    /// E.STAMP1: who contributed evidence to one belief.
    BeliefAuthors {
        statement: String,
        reply: Reply<Vec<BeliefAuthor>>,
    },
    // Purpose Gate v1: explicit per-belief sensitivity overrides + standing purpose grants
    SetBeliefSensitivity {
        proposition: String,
        class: String,
        reply: Reply<()>,
    },
    BeliefSensitivityMap {
        reply: Reply<std::collections::HashMap<String, String>>,
    },
    GrantPurpose {
        spec: mind_types::PurposeGrantSpec,
        reply: Reply<i64>,
    },
    RevokePurposeGrant {
        id: i64,
        reply: Reply<bool>,
    },
    ListPurposeGrants {
        reply: Reply<Vec<mind_types::PurposeGrant>>,
    },
    // tension economy (the "urges" drives emit; plain CRUD ledger)
    RecordTension {
        kind: String,
        pressure: f64,
        about: String,
        reply: Reply<()>,
    },
    OpenTensions {
        limit: usize,
        reply: Reply<Vec<mind_types::Tension>>,
    },
    DischargeTension {
        id: String,
        reply: Reply<bool>,
    },
    ExpireStaleTensions {
        curiosity_days: i64,
        other_days: i64,
        reply: Reply<usize>,
    },
    TensionOutcomeCounts {
        reply: Reply<(usize, usize)>,
    },
    RecallDemandFor {
        about: String,
        reply: Reply<f64>,
    },
    // retro-dedup: collapse norm_prop/Jaccard near-duplicates written before the write-path dedup existed
    RetroDedupStore {
        reply: Reply<(usize, usize)>,
    },
    // E.MEM3: ten copies of one hypothesis remain one (yantrik-os #859, "Rampancy")
    ConsolidateHypotheses {
        reply: Reply<usize>,
    },
    HypothesisHeld {
        text: String,
        reply: Reply<bool>,
    },
    // immune harness: point-in-time snapshot of the live DB (seeded-belief trials run on the COPY)
    SnapshotTo {
        dest: String,
        reply: Reply<()>,
    },
    // test-only: insert a goal/pref row bypassing all dedup checks (simulates pre-PR#19 legacy data)
    #[cfg(test)]
    ForceInsertGoalPref {
        kind: String,
        text: String,
        reply: Reply<()>,
    },
}

// ── actor scheduling doctrine (measured 2026-08-24) ──────────────────────────
//
// The actor owns ONE YantrikDB on ONE thread (`!Sync` substrate), so it cannot serve two
// commands at once, and NO queue arrangement changes that. Priority lanes were built and
// measured here: an in-flight bulk command stalled an interactive read for 65ms of its 70ms
// duration WITH lanes in place — lanes reorder QUEUED work, nothing preempts a RUNNING
// command, and forcing every command back through one FIFO changed nothing once the real fix
// landed. The real fix is the one that measured out:
//
//   1. A command that does not need actor state must not occupy the actor. SnapshotTo opens
//      its own read-only connection and runs off-thread; live reads now complete in <10% of
//      a running snapshot's wall time.
//   2. Everything else stays FIFO — simple, causally transparent (same-caller ordering by
//      await; read-your-writes by construction).
//
// If a future command stalls turns the way VACUUM INTO did, the pattern to copy is #1:
// make it self-contained or split it into an off-thread detect phase plus a small
// actor-applied commit phase. Do NOT reintroduce lanes for it — that was the measured dead
// end. Candidates if ever needed (all currently fast enough on production-scale data):
// Export (~whole-store read), RetroDedupStore (~pairwise scan), SealCraftPack.

// ── pure helpers (run on the actor thread, with &YantrikDB) ──────────────────

/// THE write gate: nothing secret-shaped may enter the cognitive moat
/// (beliefs/observations/tasks).
/// Deterministic, shared with the harm-gate (one source of truth). Raw transcript is exempt
/// (verbatim ephemeral context, never reasoned over as knowledge).
const WRITE_GATE_ACTOR_PREFIX: &str = "refused: write contains ";
const WRITE_GATE_ACTOR_SUFFIX: &str = " (write-gate)";

fn gate_write(text: &str) -> std::result::Result<(), String> {
    // The refusal names the KIND and nothing else. A message that quoted what it refused would put
    // the secret into an error string, a log line and probably a chat reply — the leak the gate
    // exists to prevent (E.SEC1).
    if let Some(found) = mind_types::first_sensitive(text) {
        return Err(format!(
            "{WRITE_GATE_ACTOR_PREFIX}{}{WRITE_GATE_ACTOR_SUFFIX}",
            found.kind.label(),
        ));
    }
    Ok(())
}

fn actor_error(message: String) -> MindError {
    match message
        .strip_prefix(WRITE_GATE_ACTOR_PREFIX)
        .and_then(|message| message.strip_suffix(WRITE_GATE_ACTOR_SUFFIX))
        .filter(|kind| !kind.is_empty())
    {
        Some(kind) => MindError::memory_write_gate_refusal(kind),
        None => MindError::Memory(message),
    }
}

fn now_secs() -> f64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

/// Exponential half-life decay toward the 0.5 uninformed prior.
///
/// `asserted` — the stored [0,1] posterior; `age_ms` — milliseconds since last update;
/// `halflife_days` — time at which the delta from 0.5 halves (env: `YM_BELIEF_HALFLIFE_DAYS`).
///
/// Formula: `0.5 + (asserted − 0.5) × 0.5^(age_days / halflife_days)`
fn decay_confidence(asserted: f64, age_ms: u64, halflife_days: f64) -> f64 {
    if halflife_days <= 0.0 {
        return asserted;
    }
    let age_days = age_ms as f64 / 86_400_000.0;
    0.5 + (asserted - 0.5) * 0.5f64.powf(age_days / halflife_days)
}

/// Classify why a belief is uncertain, in precedence order.
fn classify_uncertainty(
    original_conf: f64,
    decayed_conf: f64,
    evidence_count: u32,
    statement: &str,
    open: &[Contradiction],
) -> UncertaintyReason {
    if open
        .iter()
        .any(|c| c.belief_a == statement || c.belief_b == statement)
    {
        return UncertaintyReason::Contradicted;
    }
    if original_conf - decayed_conf > 0.05 {
        return UncertaintyReason::Decayed;
    }
    if evidence_count < 2 {
        return UncertaintyReason::Sparse;
    }
    UncertaintyReason::LowPrior
}

fn prov(s: &str) -> Provenance {
    match s.to_ascii_lowercase().as_str() {
        "told" => Provenance::Told,
        "inferred" => Provenance::Inferred,
        "extracted" => Provenance::Extracted,
        "experimented" => Provenance::Experimented,
        "consolidated" => Provenance::Consolidated,
        _ => Provenance::Observed,
    }
}

fn edge_kind(s: &str) -> CognitiveEdgeKind {
    match s.to_ascii_lowercase().as_str() {
        "contradicts" => CognitiveEdgeKind::Contradicts,
        "supports" => CognitiveEdgeKind::Supports,
        _ => CognitiveEdgeKind::AssociatedWith,
    }
}

/// Consistent point-in-time snapshot of the live database into `dest`.
///
/// Immune-harness support (co-designed with gpt-5.6-sol, 2026-07-10): seeded
/// false-belief trials must run on a COPY the critic sandbox owns — never the
/// live namespace. Runs on the actor thread, so no mind-side write can
/// interleave; `VACUUM INTO` takes its own read transaction and is WAL-safe
/// (a plain file copy is not). `dest` must not already exist — refusing to
/// overwrite is the cheap guard against a reversed argument order ever
/// pointing this at the live file.
pub fn snapshot_db_to(live_path: &str, dest: &str) -> std::result::Result<(), String> {
    if live_path == ":memory:" {
        return Err("cannot snapshot a :memory: mind — no durable file to copy".into());
    }
    if std::path::Path::new(dest).exists() {
        return Err(format!("snapshot destination already exists: {dest}"));
    }
    let conn = rusqlite::Connection::open_with_flags(
        live_path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .map_err(|e| format!("open live db read-only: {e}"))?;
    conn.execute("VACUUM INTO ?1", rusqlite::params![dest])
        .map_err(|e| format!("VACUUM INTO {dest}: {e}"))?;
    Ok(())
}

fn all_beliefs(db: &YantrikDB) -> Vec<CognitiveNode> {
    // NOT query_beliefs: its loader (load_cognitive_nodes_by_kind) silently caps at 1,000 nodes —
    // with 2,400+ beliefs, everything taught recently fell past the cap and became unrecallable.
    // Query the graph directly with a real limit.
    db.query_cognitive_nodes(&yantrikdb_core::CognitiveNodeFilter {
        kinds: vec![yantrikdb_core::NodeKind::Belief],
        limit: 100_000,
        ..Default::default()
    })
    .unwrap_or_default()
}

fn node_prop(n: &CognitiveNode) -> Option<&str> {
    match &n.payload {
        NodePayload::Belief(b) => Some(b.proposition.as_str()),
        _ => None,
    }
}

fn evidence_count(n: &CognitiveNode) -> u32 {
    match &n.payload {
        NodePayload::Belief(b) => b.evidence_trail.len() as u32,
        _ => 0,
    }
}

fn to_belief_dto(n: &CognitiveNode) -> Belief {
    let statement = node_prop(n).map_or_else(|| n.label.clone(), |s| s.to_string());
    Belief {
        id: statement.clone(),
        statement,
        confidence: n.attrs.confidence,
        certainty: n.attrs.confidence,
        provenance: format!("{:?}", n.attrs.provenance),
        evidence_count: evidence_count(n),
        updated_ms: n.attrs.last_updated_ms,
        status: "active".into(),
        uncertainty_reason: None,
    }
}

/// Normalize a proposition before storage while preserving meaningful case.
fn normalize_belief_text(s: &str) -> String {
    s.trim_end_matches(|c: char| c.is_whitespace() || matches!(c, '.' | '!' | '?' | ','))
        .to_string()
}

/// Normalize a proposition for comparison: lowercase and collapse whitespace.
/// Merges trivial formatting/case restatements ("July 23" / "july 23.") WITHOUT touching content —
/// "…Rust is 1.70" and "…Rust is 1.96" stay DISTINCT, so contradictions remain separate nodes.
/// (Word-overlap dedup is unsafe here: it strips the very tokens — numbers/versions — that
/// distinguish contradicting claims.)
fn norm_prop(s: &str) -> String {
    normalize_belief_text(s)
        .to_lowercase()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn find_belief(db: &YantrikDB, statement: &str) -> Option<CognitiveNode> {
    let target = norm_prop(statement);
    all_beliefs(db)
        .into_iter()
        .find(|n| node_prop(n).is_some_and(|p| norm_prop(p) == target))
}

fn assert_belief(
    db: &YantrikDB,
    alloc: &mut NodeIdAllocator,
    statement: &str,
    signed_weight: f64,
    source: &str,
    provenance: &str,
    evidence_version: Option<u64>,
) -> std::result::Result<Belief, String> {
    gate_write(statement)?;
    let statement = normalize_belief_text(statement);
    let node = match find_belief(db, &statement) {
        Some(n) => n,
        None => {
            let id = alloc.alloc(NodeKind::Belief);
            let mut n = CognitiveNode::new(
                id,
                statement.clone(),
                NodePayload::Belief(BeliefPayload {
                    proposition: statement.clone(),
                    log_odds: 0.0,
                    domain: "general".into(),
                    evidence_trail: vec![],
                    user_confirmed: false,
                }),
            );
            n.attrs.confidence = sigmoid(0.0);
            n.attrs.provenance = prov(provenance);
            db.persist_cognitive_node(&n).map_err(|e| e.to_string())?;
            db.persist_node_id_allocator(alloc)
                .map_err(|e| e.to_string())?;
            n
        }
    };
    // Monotonic evidence-version guard. Key by the CANONICAL proposition (find_belief may have merged
    // a paraphrase into an existing node). An explicit version that isn't strictly greater than the
    // stored one is an out-of-order or replayed update: drop it and return the current (fresher)
    // belief unchanged so its confidence is never overwritten. The unversioned (None) legacy path
    // always advances the counter by one and is never rejected.
    let canonical = node_prop(&node).unwrap_or(&statement).to_string();
    let stored_version = get_belief_evidence_version(db, &canonical);
    if let (Some(incoming), Some(current)) = (evidence_version, stored_version) {
        if incoming <= current {
            return Ok(to_belief_dto(&node));
        }
    }

    let ev = YEvidence {
        target_belief: node.id,
        weight: signed_weight,
        source: source.to_string(),
        provenance: prov(provenance),
        propagate: false,
        timestamp: now_secs(),
    };
    db.assert_belief_evidence(&ev, &BeliefRevisionConfig::default())
        .map_err(|e| e.to_string())?;
    let next_version = match evidence_version {
        Some(incoming) => incoming,
        None => stored_version.unwrap_or(0) + 1,
    };
    set_belief_evidence_version(db, &canonical, next_version)?;
    let updated = db
        .load_cognitive_node(node.id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "belief vanished after assert".to_string())?;
    Ok(to_belief_dto(&updated))
}

/// E.MEMSCOPE1: assert a belief with a visibility scope, in one engine command. A belief that does
/// not exist yet is tagged BEFORE it is written, so no reader ever sees it untagged, and a write that
/// fails takes its tag back. A belief that already exists keeps the scope it has (its tag, or none =
/// legacy primary-only): an assertion adds evidence, it never moves the belief -- the tag is keyed by
/// the proposition and `find_belief` merges variants, so re-tagging handed one person's belief, with
/// its whole history, to whoever said the same words next, or to everyone.
#[allow(clippy::too_many_arguments)]
fn assert_belief_scoped(
    db: &YantrikDB,
    alloc: &mut NodeIdAllocator,
    statement: &str,
    signed_weight: f64,
    source: &str,
    provenance: &str,
    evidence_version: Option<u64>,
    scope: &str,
) -> std::result::Result<Belief, String> {
    let key = normalize_belief_text(statement);
    if find_belief(db, &key).is_some() {
        return assert_belief(db, alloc, statement, signed_weight, source, provenance, evidence_version);
    }
    set_belief_scope(db, &key, scope)?;
    let result = assert_belief(db, alloc, statement, signed_weight, source, provenance, evidence_version);
    if result.is_err() {
        let _ = db.conn().execute("DELETE FROM mind_belief_scope WHERE proposition = ?1", [&key]);
    }
    result
}

/// Record into the flat vector store. Uses native `record_text` (auto-embed) when an embedder is
/// attached — the engine bundles one at dim 64, so this is the live path — giving real semantic recall.
/// Falls back to a zero-vector `record` only on no-embedder builds (the dim-8 test path), where
/// recall degrades to keyword rather than erroring with `NoEmbedder`.
struct RecordSpec<'a> {
    text: &'a str,
    zero: &'a [f32],
    kind: &'a str,
    importance: f64,
    certainty: f64,
    source: &'a str,
    meta: &'a serde_json::Value,
}

/// How long a save waits for room in the engine's queue. Under the 5 s a harness waits for a save.
const QUEUE_FULL_WAIT: std::time::Duration = std::time::Duration::from_secs(4);

/// The engine's own words for "nothing was written, try again" (yantrikdb, ingest queue).
fn queue_is_full(why: &str) -> bool {
    why.contains("ingest queue full")
}

fn record_memory(db: &YantrikDB, spec: RecordSpec<'_>) -> std::result::Result<String, String> {
    let RecordSpec {
        text,
        zero,
        kind,
        importance,
        certainty,
        source,
        meta,
    } = spec;
    if db.has_embedder() {
        db.record_text(
            text, kind, importance, 0.0, 604_800.0, meta, "default", certainty, "general", source,
            None,
        )
        .map_err(|e| e.to_string())
    } else {
        db.record(
            text, kind, importance, 0.0, 604_800.0, meta, zero, "default", certainty, "general",
            source, None,
        )
        .map_err(|e| e.to_string())
    }
}

/// E.STAMP1 (yantrik-os #447, D4): who wrote a record, as the SERVER knows it -- never as the
/// caller says. `mind` is a stable id, not a display name; `via` is how it reached the store
/// ("mcp", or "self" for this Mind's own turns).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct WrittenBy {
    pub mind: String,
    pub via: String,
}

impl WrittenBy {
    /// This Mind, writing from its own turns.
    pub fn this_mind() -> Self {
        Self { mind: "yantrik-mind".into(), via: "self".into() }
    }
    /// Any holder of the machine's one memory token -- the only identity there is until the desktop
    /// mints per-mind credentials (#447 item 3).
    pub fn machine_token() -> Self {
        Self { mind: "machine-token".into(), via: "mcp".into() }
    }
}

/// E.STAMP1: the metadata key the server stamps a flat memory's author under. A caller may not set it.
pub const WRITTEN_BY_KEY: &str = "ym_written_by";

/// A flat memory to write, with the engine's full record shape.
#[derive(Debug, Clone)]
pub struct MemoryWrite {
    /// E.STAMP1: set by the server from who is calling, never from the request.
    pub written_by: WrittenBy,
    pub text: String,
    pub memory_type: String,
    pub importance: f64,
    pub namespace: String,
    pub domain: String,
    pub source: String,
    /// The caller's own fields, kept with the record and returned on recall. An object or null.
    ///
    /// Agents use this to say what KIND of claim a memory is — an extractor's unconfirmed guess
    /// versus something the person said — and read it back to decide whether to present it as
    /// fact. Dropping it would turn every guess into a fact on the way back out.
    pub metadata: serde_json::Value,
}

/// Largest metadata object a memory may carry, serialised. Metadata describes a memory; a caller
/// storing content there would be storing it where recall cannot find it.
pub const MAX_MEMORY_METADATA_BYTES: usize = 16 * 1024;

/// A flat memory as recalled.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct MemoryHit {
    pub rid: String,
    pub text: String,
    pub score: f64,
    pub memory_type: String,
    pub namespace: String,
    pub domain: String,
    pub source: String,
    pub created_at: f64,
    pub importance: f64,
    /// Whatever the writer stored with it (see [`MemoryWrite::metadata`]).
    pub metadata: serde_json::Value,
    /// The engine's own account of why this came back.
    pub why_retrieved: Vec<String>,
}

/// The metadata a flat memory is stored with: the caller's object, bounded, with `source` filled
/// in when the caller did not set one. A caller's own `source` wins — for an agent it means what
/// kind of claim this is ("extracted"), which the record's source column cannot carry.
fn record_memory_meta(spec: &MemoryWrite) -> std::result::Result<serde_json::Value, String> {
    let mut meta = match &spec.metadata {
        serde_json::Value::Null => serde_json::Map::new(),
        serde_json::Value::Object(m) => m.clone(),
        _ => return Err("memory metadata must be an object".into()),
    };
    meta.entry("source").or_insert_with(|| serde_json::Value::String(spec.source.clone()));
    // E.STAMP1: the author is the server's word, in the same record -- a caller that tries to
    // say it is refused, not silently overwritten, so it learns the field is not its to set.
    if meta.contains_key(WRITTEN_BY_KEY) {
        return Err(format!("`{WRITTEN_BY_KEY}` is set by the memory server, not by the caller"));
    }
    meta.insert(
        WRITTEN_BY_KEY.into(),
        serde_json::json!({ "mind": spec.written_by.mind, "via": spec.written_by.via, "at": now_secs().floor() as i64 }),
    );
    let meta = serde_json::Value::Object(meta);
    let size = meta.to_string().len();
    if size > MAX_MEMORY_METADATA_BYTES {
        return Err(format!(
            "memory metadata is {size} bytes; the limit is {MAX_MEMORY_METADATA_BYTES}"
        ));
    }
    Ok(meta)
}

/// Semantic recall over flat memories, optionally narrowed to one namespace.
///
/// `recall_text` is exactly `embed` + `recall` with every filter off; this is the same call with
/// the namespace filled in, so a mind can ask for its own memories or for everyone's. The filter
/// runs inside the engine, before ranking and `top_k` — filtering afterwards would let another
/// namespace's memories crowd the requested one out of the window entirely.
fn recall_memories(
    db: &YantrikDB,
    query: &str,
    top_k: usize,
    namespace: Option<&str>,
) -> std::result::Result<Vec<MemoryHit>, String> {
    if !db.has_embedder() {
        // Said, not faked: without an embedder there is no semantic recall to offer, and an
        // empty list would read as "nothing matched" rather than "this store cannot search".
        return Err("semantic recall needs an embedder, and this store has none".into());
    }
    let embedding = db.embed(query).map_err(|e| e.to_string())?;
    let rows = db
        .recall(
            &embedding, top_k, None, None, false, false, Some(query), false, namespace, None,
            None, None, None, false, None, None,
        )
        .map_err(|e| e.to_string())?;
    Ok(rows
        .into_iter()
        .map(|r| MemoryHit {
            rid: r.rid,
            text: r.text,
            score: r.score,
            memory_type: r.memory_type,
            namespace: r.namespace,
            domain: r.domain,
            source: r.source,
            created_at: r.created_at,
            importance: r.importance,
            metadata: r.metadata,
            why_retrieved: r.why_retrieved,
        })
        .collect())
}

/// Every banked approach, newest first — a deterministic LIKE scan, not similarity search.
///
/// This exists because the approaches were WRITE-ONLY: `bank_procedure` stores them as episodic
/// memories via `remember_observation`, while `recall_typed` (the path the loop read them back
/// through) scores only Belief-kind cognitive nodes — so every banked approach was unreachable
/// from the moment it was saved, and the roundtrip test never noticed because its assertion sat
/// behind an `if let`. The prefix contract is the same one `split_routine` parses and banking
/// writes; enumeration is capped and newest-first so the freshest craft wins a tie.
fn list_approaches(db: &YantrikDB, limit: usize) -> std::result::Result<Vec<String>, String> {
    let conn = db.conn();
    let mut stmt = conn
        .prepare(
            "SELECT text FROM memories \
             WHERE (text LIKE 'APPROACH:%' OR text LIKE 'PROCEDURE:%') \
               AND consolidation_status != 'tombstoned' \
             ORDER BY rowid DESC LIMIT ?1",
        )
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map([limit as i64], |r| r.get::<_, String>(0))
        .map_err(|e| e.to_string())?;
    Ok(rows.filter_map(|r| r.ok()).collect())
}

/// Tables a sealed craft pack may carry. Everything else in the file is DROPPED after sealing.
///
/// The engine's seal scrubs the tables IT knows about — but the mind bolts its own tables onto
/// the same database file (transcript, skills, belief scopes, tensions), and the engine's list
/// cannot know them. The first live seal proved it: a 26 MB pack carrying 1,944 rows of the
/// household's conversation transcript beside its 9 craft rows. A denylist loses that race
/// forever — every table added later starts out leaked. The allowlist inverts it: a pack IS
/// its corpus, the corpus's search index, its chunk vectors, and its manifest; anything else
/// in the file is a leak by definition.
const PACK_TABLE_ALLOWLIST: &[&str] = &["memories", "memory_chunks", "meta"];

/// Drop every non-allowlisted table from a freshly sealed pack, then VERIFY. Fail closed: the
/// caller deletes the file on any error — a pack that cannot be proven clean must not exist.
fn scrub_sealed_pack(dest: &str) -> std::result::Result<(), String> {
    let conn = rusqlite::Connection::open(dest).map_err(|e| e.to_string())?;
    // FK enforcement is per-connection; with it on, drop order matters and a referenced table
    // fails mid-scrub. The tables are being deleted wholesale — referential order is meaningless.
    conn.execute_batch("PRAGMA foreign_keys=OFF")
        .map_err(|e| e.to_string())?;
    let names: Vec<(String, String)> = conn
        .prepare("SELECT name, type FROM sqlite_master WHERE type IN ('table','view')")
        .and_then(|mut s| {
            s.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
                .map(|rows| rows.filter_map(|r| r.ok()).collect())
        })
        .map_err(|e| e.to_string())?;
    for (n, kind) in &names {
        let keep = PACK_TABLE_ALLOWLIST.contains(&n.as_str())
            || n.starts_with("memories_fts") // the kept corpus's FTS shadow family
            || n.starts_with("sqlite_"); // sqlite internals are not droppable
        if !keep {
            // The statement must match the object: DROP TABLE on a view errors even with IF
            // EXISTS ("use DROP VIEW to delete view edges" — the engine keeps `edges` as a view).
            let stmt = if kind == "view" {
                "DROP VIEW"
            } else {
                "DROP TABLE"
            };
            conn.execute_batch(&format!("{stmt} IF EXISTS \"{}\"", n.replace('"', "\"\"")))
                .map_err(|e| format!("dropping {n}: {e}"))?;
        }
    }
    conn.execute_batch("VACUUM").map_err(|e| e.to_string())?;
    // The verification is the point: enumerate what SURVIVED and refuse anything off-list.
    let survivors: Vec<String> = conn
        .prepare("SELECT name FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%'")
        .and_then(|mut s| {
            s.query_map([], |r| r.get::<_, String>(0))
                .map(|rows| rows.filter_map(|r| r.ok()).collect())
        })
        .map_err(|e| e.to_string())?;
    for n in &survivors {
        if !PACK_TABLE_ALLOWLIST.contains(&n.as_str()) && !n.starts_with("memories_fts") {
            return Err(format!(
                "table {n} survived the pack scrub — refusing to leave this file on disk"
            ));
        }
    }
    Ok(())
}

/// Seal pre-gathered craft texts into a pack file (the LEARNING → PACKS direction).
///
/// The rows are STAGED into a dedicated namespace and the seal is scoped to exactly that
/// namespace — never `None`, which would export every private household row in the database.
/// The staging rows are removed afterward win or lose: they exist only to be exported, and
/// leaving them behind on a failed seal would make the next attempt double-export.
fn seal_craft_pack(
    db: &YantrikDB,
    dest: &str,
    name: &str,
    version: &str,
    texts: &[String],
) -> std::result::Result<u64, String> {
    if texts.is_empty() {
        return Err(
            "nothing to seal — no banked approaches or skills survived the export filter".into(),
        );
    }
    const NS: &str = "learned-craft";
    let meta = serde_json::json!({ "source": "yantrik-mind self-learning" });
    let mut rids: Vec<String> = Vec::new();
    let mut stage_err: Option<String> = None;
    for t in texts {
        let r = if db.has_embedder() {
            db.record_text(
                t,
                "procedural",
                0.7,
                0.0,
                604_800.0,
                &meta,
                NS,
                0.8,
                "general",
                "system",
                None,
            )
        } else {
            let zero = vec![0.0f32; db.embedding_dim()];
            db.record(
                t,
                "procedural",
                0.7,
                0.0,
                604_800.0,
                &meta,
                &zero,
                NS,
                0.8,
                "general",
                "system",
                None,
            )
        };
        match r {
            Ok(rid) => rids.push(rid),
            Err(e) => {
                stage_err = Some(e.to_string());
                break;
            }
        }
    }
    let sealed = match stage_err {
        Some(e) => Err(format!("staging craft rows failed: {e}")),
        None => {
            let embedder = match db.embedder_identity() {
                Ok(Some((ename, digest, dim))) => {
                    serde_json::json!({ "name": ename, "digest": digest, "dim": dim })
                }
                _ => serde_json::json!({ "name": null, "digest": null, "dim": db.embedding_dim() }),
            };
            let coverage: Vec<String> = texts
                .iter()
                .filter_map(|t| {
                    t.lines()
                        .next()
                        .map(|l| l.chars().take(60).collect::<String>())
                })
                .take(8)
                .collect();
            // Built through serde rather than a struct literal ON PURPOSE: every optional
            // manifest field is #[serde(default)], so this compiles against any engine version
            // that has the required fields — a literal broke the build the moment the local
            // engine grew fields the deployment box's checkout did not have yet.
            let manifest: yantrikdb_core::PackManifest = match serde_json::from_value(
                serde_json::json!({
                    "name": name,
                    "version": version,
                    "origin": format!("yantrik-mind/{name}"),
                    "description": "Craft this mind learned by doing: banked approaches and measured skills.",
                    "embedder": embedder,
                    // The constitution frames the corpus honestly: these are ONE mind's local
                    // measurements, and a mounting host must not read them as universal claims.
                    "constitution": [
                        "These approaches were banked by a household mind from its own successful runs. \
                         Reliability notes are that mind's local measurements, not universal claims — \
                         prefer your own measured procedures where they exist."
                    ],
                    "coverage": coverage,
                }),
            ) {
                Ok(m) => m,
                Err(e) => {
                    for rid in &rids {
                        let _ = db.forget(rid);
                    }
                    return Err(format!("building the pack manifest failed: {e}"));
                }
            };
            db.seal_pack(dest, &manifest, Some(NS))
                .map_err(|e| e.to_string())
                .and_then(|m| {
                    // The engine sealed ITS tables clean; now drop the mind's own bolt-ons and
                    // verify. A pack that cannot be proven clean is deleted, not shipped.
                    match scrub_sealed_pack(dest) {
                        Ok(()) => Ok(m.corpus_rows),
                        Err(e) => {
                            let _ = std::fs::remove_file(dest);
                            Err(format!("pack scrub failed ({e}) — the file was removed"))
                        }
                    }
                })
        }
    };
    // Staging rows out, regardless of outcome.
    for rid in &rids {
        let _ = db.forget(rid);
    }
    sealed
}

/// The manifest fields the mind reads, lifted out of the engine's `PackManifest` by NAME through
/// serde rather than as struct fields ON PURPOSE: every optional manifest field is
/// `#[serde(default)]`, so this compiles against any engine version that has the required fields
/// — the deployment box's engine copy lags the local one, and a struct-field read of a field the
/// box's engine does not have yet is a build break there and nowhere else (the seal path learned
/// this first; see `seal_craft_pack`). A field the engine lacks reads as None, never as a lie.
#[derive(Debug, Clone, Default, PartialEq, serde::Deserialize)]
struct ManifestView {
    #[serde(default)]
    name: String,
    #[serde(default)]
    version: String,
    #[serde(default)]
    origin: String,
    #[serde(default)]
    content_digest: Option<String>,
    #[serde(default)]
    coverage: Vec<String>,
    #[serde(default)]
    recommended_top_k: Option<u32>,
    #[serde(default)]
    recommended_min_similarity: Option<f64>,
    #[serde(default)]
    publisher_pubkey: Option<String>,
}

impl ManifestView {
    fn of(m: &yantrikdb_core::PackManifest) -> Self {
        serde_json::to_value(m)
            .ok()
            .and_then(|v| serde_json::from_value(v).ok())
            .unwrap_or_default()
    }
    /// `origin@version`, the engine's own identity rule.
    fn pack_id(&self) -> String {
        format!("{}@{}", self.origin, self.version)
    }
}

/// The pack LIBRARY: a directory of `.ydbpack` files the mind may lease but has not mounted, read
/// for their manifests only. `YM_PACK_LIBRARY` names it; otherwise `<db dir>/pack-library`; an
/// in-memory database has none until a test points one at a scratch dir.
fn default_pack_library(db_path: &str) -> Option<std::path::PathBuf> {
    if let Ok(p) = std::env::var("YM_PACK_LIBRARY") {
        if !p.trim().is_empty() {
            return Some(std::path::PathBuf::from(p));
        }
    }
    if db_path == ":memory:" {
        return None;
    }
    std::path::Path::new(db_path)
        .parent()
        .map(|d| d.join("pack-library"))
}

/// Every `.ydbpack` in the library, by path, in name order (deterministic catalog order).
fn library_files(dir: Option<&std::path::Path>) -> Vec<String> {
    let Some(dir) = dir else { return Vec::new() };
    let Ok(rd) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out: Vec<String> = rd
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("ydbpack"))
        .map(|p| p.to_string_lossy().to_string())
        .collect();
    out.sort();
    out
}

/// The catalog the router ranks over: every mounted pack first (it wins over a library copy with
/// the same id), then every library file whose manifest reads.
fn available_packs(
    db: &YantrikDB,
    manifests: &mut std::collections::HashMap<String, Option<ManifestView>>,
    library: Option<&std::path::Path>,
) -> Vec<mind_types::memory::PackCatalogEntry> {
    let mut out: Vec<mind_types::memory::PackCatalogEntry> = Vec::new();
    for p in db.mounted_packs() {
        let m = cached_manifest(manifests, &p.path);
        catalog_push(
            &mut out,
            mind_types::memory::PackCatalogEntry {
                pack_id: p.pack_id,
                path: p.path,
                content_digest: m.and_then(|m| m.content_digest.clone()),
                coverage: m.map(|m| m.coverage.clone()).unwrap_or_default(),
                floor: mind_types::memory::effective_pack_floor(
                    m.and_then(|m| m.recommended_min_similarity),
                ),
                mounted: true,
                signer: m.and_then(|m| m.publisher_pubkey.clone()),
            },
        );
    }
    for path in library_files(library) {
        let Some(m) = cached_manifest(manifests, &path) else {
            continue;
        };
        catalog_push(
            &mut out,
            mind_types::memory::PackCatalogEntry {
                pack_id: m.pack_id(),
                path: path.clone(),
                content_digest: m.content_digest.clone(),
                coverage: m.coverage.clone(),
                floor: mind_types::memory::effective_pack_floor(m.recommended_min_similarity),
                mounted: false,
                signer: m.publisher_pubkey.clone(),
            },
        );
    }
    out
}

/// One id, one entry. The first to claim an id keeps it — a mounted copy over a library file, an
/// earlier mounted entry or an earlier library path over a later one — and a collision between two
/// FILES is named, because two files claiming one id is a duplicate or a conflict and the catalog
/// must not let a conflict pass silently. The engine keeps one mount per id, so a mounted
/// duplicate should be impossible; the rule is applied to both loops anyway — "should be" is not a
/// property the catalog gets to assume (Codex's review of P.3a). Same id with a different digest or
/// signer is the conflict P.4's lease refuses outright; here it is only refused a second line.
fn catalog_push(
    out: &mut Vec<mind_types::memory::PackCatalogEntry>,
    entry: mind_types::memory::PackCatalogEntry,
) {
    if let Some(prev) = out.iter().find(|e| e.pack_id == entry.pack_id) {
        if prev.path != entry.path {
            tracing::warn!(pack_id = %entry.pack_id, kept = %prev.path, ignored = %entry.path, "two entries claim one pack id — keeping the first");
        }
        return;
    }
    out.push(entry);
}

/// The identity of a coverage list's vectors: the embedder and the phrases, nothing else. NOT the
/// pack's content digest — the engine's digest is blake3 over (rid, text) rows and coverage sits
/// outside it, so two packs (or two re-seals) with identical rows and different coverage would
/// share a digest and one pack's vectors would be served under the other's phrases (Codex's
/// review of P.3).
fn coverage_key(embedder: &str, phrases: &[String]) -> String {
    use sha2::{Digest, Sha256};
    // Length-prefixed, order-preserving: ["ab","c"] and ["a","bc"] must not alias, and neither may
    // a phrase that happens to contain a separator byte.
    let mut h = Sha256::new();
    h.update((embedder.len() as u64).to_le_bytes());
    h.update(embedder.as_bytes());
    h.update((phrases.len() as u64).to_le_bytes());
    for p in phrases {
        h.update((p.len() as u64).to_le_bytes());
        h.update(p.as_bytes());
    }
    format!("{:x}", h.finalize())
}

/// Coverage vectors for one catalog entry, cached by `coverage_key` when the embedder has a
/// stable identity (an unchanged coverage list never embeds twice; a changed one embeds afresh
/// whatever the rows did). With NO embedder identity nothing proves two calls used the same model,
/// so nothing is cached across them.
fn coverage_vectors(
    db: &YantrikDB,
    embedder: Option<&str>,
    cache: &mut std::collections::HashMap<String, Vec<Vec<f32>>>,
    entry: &mind_types::memory::PackCatalogEntry,
) -> mind_spec::coverage::CoverageVectors {
    let embed_all = |db: &YantrikDB| -> Vec<Vec<f32>> {
        entry
            .coverage
            .iter()
            .map(|ph| db.embed(ph).unwrap_or_default())
            .collect()
    };
    let vectors = match embedder {
        Some(id) => {
            let key = coverage_key(id, &entry.coverage);
            if !cache.contains_key(&key) {
                let v = embed_all(db);
                cache.insert(key.clone(), v);
            }
            cache.get(&key).cloned().unwrap_or_default()
        }
        None => embed_all(db),
    };
    mind_spec::coverage::CoverageVectors {
        pack_id: entry.pack_id.clone(),
        phrases: entry.coverage.clone(),
        vectors,
    }
}

/// `coverage-router-v1` over the catalog: embed the query once, rank every pack by its best
/// coverage phrase, decide. Read-only — nothing is leased or mounted by asking (P.3 is SHADOWED).
fn route_packs(
    db: &YantrikDB,
    manifests: &mut std::collections::HashMap<String, Option<ManifestView>>,
    coverage_cache: &mut std::collections::HashMap<String, Vec<Vec<f32>>>,
    library: Option<&std::path::Path>,
    query: &str,
) -> std::result::Result<
    (
        Vec<mind_types::memory::CoverageMatch>,
        mind_types::memory::PackRoute,
    ),
    String,
> {
    let catalog = available_packs(db, manifests, library);
    if catalog.is_empty() {
        return Ok((
            Vec::new(),
            mind_types::memory::PackRoute::Abstain {
                reason: mind_types::memory::AbstainReason::NoPacks,
                best: None,
            },
        ));
    }
    let q = db.embed(query).map_err(|e| e.to_string())?;
    // The embedder's identity, when it has one: the cache is only sound across calls that provably
    // used the same model.
    let embedder: Option<String> = db
        .embedder_identity()
        .ok()
        .flatten()
        .map(|(name, digest, dim)| format!("{}:{digest}:{dim}", name.unwrap_or_default()));
    let packs: Vec<mind_spec::coverage::CoverageVectors> = catalog
        .iter()
        .map(|e| coverage_vectors(db, embedder.as_deref(), coverage_cache, e))
        .collect();
    let (ranked, route) = mind_spec::coverage::decide(&q, &packs);
    let matches = ranked
        .into_iter()
        .map(|r| mind_types::memory::CoverageMatch {
            pack_id: r.pack_id,
            sim: r.sim,
            phrase: r.phrase,
        })
        .collect();
    Ok((matches, route))
}

// ── standing expertise leases (ARCH-6 P.4 v1, E.PK4) ─────────────────────────────────────────
//
// A lease is operator state with a record: a row in `mind_pack_leases`, keyed by pack id, that says
// who borrowed which artifact, why, until when. Granting MOUNTS the library file (the turn's visible
// packs are the mounted packs — exactly today's injection paths, nothing new reaches a prompt);
// releasing or expiring unmounts it unless the pack is also installed. The engine is called only
// outside any held connection guard: `db.conn()` and the pack API must never be nested.

const LEASE_COLUMNS: &str = "pack_id, path, content_digest, signer, reason, granted_by, granted_ms, expires_ms, mounted_by_lease, state, note";

/// The seams a test can force to fail, to pin what a crash or an I/O error leaves behind. Zero
/// cost and unreachable outside tests; every one of them corresponds to a real failure Codex named.
#[cfg(test)]
static FAIL_SEAM: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);
#[cfg(test)]
const SEAM_MOUNT: u8 = 1;
#[cfg(test)]
const SEAM_GRANT_TX: u8 = 2;
#[cfg(test)]
const SEAM_UNMOUNT: u8 = 4;
#[cfg(test)]
const SEAM_RELEASE_TX: u8 = 8;
/// Reading the durable lease state fails — the case that used to become "there are no leases".
#[cfg(test)]
const SEAM_LEASE_READ: u8 = 16;
/// The last-resort quarantine write fails too, leaving nothing durable to suppress from.
#[cfg(test)]
const SEAM_QUARANTINE_WRITE: u8 = 32;

#[allow(unused_variables)]
fn seam_fails(bit: u8) -> bool {
    #[cfg(test)]
    {
        FAIL_SEAM.load(std::sync::atomic::Ordering::SeqCst) & bit != 0
    }
    #[cfg(not(test))]
    {
        false
    }
}

fn ensure_pack_leases_table(db: &YantrikDB) {
    let conn = db.conn();
    let _ = conn.execute(
        "CREATE TABLE IF NOT EXISTS mind_pack_leases \
         (pack_id TEXT PRIMARY KEY, path TEXT NOT NULL, content_digest TEXT, signer TEXT, \
          reason TEXT NOT NULL, granted_by TEXT NOT NULL, granted_ms INTEGER NOT NULL, expires_ms INTEGER NOT NULL, \
          mounted_by_lease INTEGER NOT NULL DEFAULT 0, state TEXT NOT NULL DEFAULT 'active', note TEXT)",
        [],
    );
    // A table written by P.4's first cut has neither the ownership bit nor the state. Adding a
    // column that already exists is an error we ignore, which is the SQLite migration idiom.
    for add in [
        "ALTER TABLE mind_pack_leases ADD COLUMN mounted_by_lease INTEGER NOT NULL DEFAULT 0",
        "ALTER TABLE mind_pack_leases ADD COLUMN state TEXT NOT NULL DEFAULT 'active'",
        "ALTER TABLE mind_pack_leases ADD COLUMN note TEXT",
    ] {
        let _ = conn.execute(add, []);
    }
    // THE OUTBOX. A separate table, because a release DELETEs its lease row and an event that
    // lived on that row would go with it (Codex's refinement). Written in the same transaction as
    // the state change; deleted only once the recorder has it.
    let _ = conn.execute(
        "CREATE TABLE IF NOT EXISTS mind_pack_lease_events \
         (event_id TEXT PRIMARY KEY, kind TEXT NOT NULL, pack_id TEXT NOT NULL, path TEXT NOT NULL, \
          content_digest TEXT, signer TEXT, reason TEXT NOT NULL, granted_by TEXT NOT NULL, \
          granted_ms INTEGER NOT NULL, expires_ms INTEGER NOT NULL, end_reason TEXT, ts_ms INTEGER NOT NULL)",
        [],
    );
}

fn lease_from_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<mind_types::memory::PackLease> {
    Ok(mind_types::memory::PackLease {
        pack_id: r.get(0)?,
        path: r.get(1)?,
        content_digest: r.get(2)?,
        signer: r.get(3)?,
        reason: r.get(4)?,
        granted_by: r.get(5)?,
        granted_ms: r.get(6)?,
        expires_ms: r.get(7)?,
        mounted_by_lease: r.get::<_, i64>(8)? != 0,
        state: mind_types::memory::LeaseState::from_label(&r.get::<_, String>(9)?),
        note: r.get(10)?,
    })
}

/// Mounts THIS actor attached and then could not detach or record — the fallback when even the
/// quarantine write fails, so there is no durable row for the visibility gate to read.
///
/// Owned by the memory actor, one set per database. It began as a process-global static, which is
/// wrong the moment two minds share a process: one actor's note would suppress a pack in another
/// actor's database, and the other actor's visibility pass would clear a note that was never its
/// own (Codex's review of P.4d). Deliberately not durable — the point is that the database could
/// not be written to — and a restart re-derives the truth from the engine's own mounts.
type OrphanedMounts = std::collections::BTreeSet<String>;

/// The one place a pack is physically detached, so every path — release, expiry, the visibility
/// gate, a compensating rollback — fails the same way when the engine will not let go.
fn detach_now(db: &YantrikDB, pack_id: &str) -> std::result::Result<(), String> {
    if seam_fails(4) {
        return Err("unmount failed (test seam)".into());
    }
    db.unmount_pack(pack_id)
        .map(|_| ())
        .map_err(|e| e.to_string())
}

fn list_leases(db: &YantrikDB) -> std::result::Result<Vec<mind_types::memory::PackLease>, String> {
    if seam_fails(16) {
        return Err("lease read failed (test seam)".into());
    }
    let conn = db.conn();
    let mut st = conn
        .prepare(&format!(
            "SELECT {LEASE_COLUMNS} FROM mind_pack_leases ORDER BY expires_ms ASC, pack_id ASC"
        ))
        .map_err(|e| e.to_string())?;
    let rows = st
        .query_map([], lease_from_row)
        .map_err(|e| e.to_string())?;
    rows.collect::<rusqlite::Result<Vec<_>>>()
        .map_err(|e| e.to_string())
}

/// A lease event's identity, stable across replays: the kind, the pack, and the grant it belongs
/// to. One grant produces one `leased` event and at most one `released` event, whatever happens to
/// the process in between.
fn lease_event_id(kind: &str, pack_id: &str, granted_ms: i64) -> String {
    format!("lease:{kind}:{pack_id}:{granted_ms}")
}

/// Queue a lease event INSIDE the caller's transaction. `OR IGNORE` because the id is the identity:
/// a retried release must not produce a second record of the same ending.
fn queue_lease_event(
    tx: &rusqlite::Transaction<'_>,
    kind: &str,
    lease: &mind_types::memory::PackLease,
    end_reason: Option<mind_types::memory::LeaseEnd>,
    now: i64,
) -> rusqlite::Result<()> {
    tx.execute(
        "INSERT OR IGNORE INTO mind_pack_lease_events \
         (event_id, kind, pack_id, path, content_digest, signer, reason, granted_by, granted_ms, expires_ms, end_reason, ts_ms) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
        rusqlite::params![
            lease_event_id(kind, &lease.pack_id, lease.granted_ms),
            kind,
            lease.pack_id,
            lease.path,
            lease.content_digest,
            lease.signer,
            lease.reason,
            lease.granted_by,
            lease.granted_ms,
            lease.expires_ms,
            end_reason.map(|e| e.label()),
            now
        ],
    )?;
    Ok(())
}

fn pending_lease_events(
    db: &YantrikDB,
) -> std::result::Result<Vec<mind_types::memory::LeaseEvent>, String> {
    let conn = db.conn();
    let mut st = conn
        .prepare(
            "SELECT event_id, kind, pack_id, path, content_digest, signer, reason, granted_by, granted_ms, expires_ms, end_reason, ts_ms \
             FROM mind_pack_lease_events ORDER BY ts_ms ASC, event_id ASC",
        )
        .map_err(|e| e.to_string())?;
    let rows = st
        .query_map([], |r| {
            Ok(mind_types::memory::LeaseEvent {
                event_id: r.get(0)?,
                kind: r.get(1)?,
                lease: mind_types::memory::PackLease {
                    pack_id: r.get(2)?,
                    path: r.get(3)?,
                    content_digest: r.get(4)?,
                    signer: r.get(5)?,
                    reason: r.get(6)?,
                    granted_by: r.get(7)?,
                    granted_ms: r.get(8)?,
                    expires_ms: r.get(9)?,
                    mounted_by_lease: false,
                    state: mind_types::memory::LeaseState::Active,
                    note: None,
                },
                end_reason: r
                    .get::<_, Option<String>>(10)?
                    .map(|s| mind_types::memory::LeaseEnd::from_label(&s)),
                ts_ms: r.get(11)?,
            })
        })
        .map_err(|e| e.to_string())?;
    rows.collect::<rusqlite::Result<Vec<_>>>()
        .map_err(|e| e.to_string())
}

fn ack_lease_event(db: &YantrikDB, event_id: &str) -> std::result::Result<(), String> {
    db.conn()
        .execute(
            "DELETE FROM mind_pack_lease_events WHERE event_id = ?1",
            [event_id],
        )
        .map(|_| ())
        .map_err(|e| e.to_string())
}

/// Every artifact currently claiming a pack id — mounted files and library files alike — with the
/// digest and signer each one carries.
/// One artifact's identity: where it is, what it contains, who signed it.
#[derive(Debug, Clone, PartialEq)]
struct Claimant {
    path: String,
    digest: Option<String>,
    signer: Option<String>,
}

impl Claimant {
    /// Is this the artifact the lease was granted over?
    ///
    /// Content and signer, never the file name — a pack is its content, and a path is only where a
    /// copy of it happens to sit. And ABSENCE IS NEVER IDENTITY: comparing `Option`s made
    /// `None == None` a match, so two packs whose manifests carry no digest at all — anything
    /// sealed before the field existed — were "the same artifact" to every wall built on this, and
    /// arbitrary content could be swapped under one `origin@version` (Codex's review of P.4d).
    /// A digest that is missing or blank means the artifact cannot be identified, which is a
    /// refusal, not a pass.
    fn is(&self, lease: &mind_types::memory::PackLease) -> bool {
        match (self.digest.as_deref(), lease.content_digest.as_deref()) {
            (Some(mine), Some(theirs)) if !mine.trim().is_empty() && mine == theirs => {
                self.signer == lease.signer
            }
            _ => false,
        }
    }
}

/// A pack may be LEASED only if its artifact can be identified. Everything the lease machinery
/// promises — that what serves is what was granted, that a swap is caught, that a lease detaches
/// only its own — rests on a digest, and none of it can be honoured without one. A pack with no
/// verifiable digest can still be mounted or installed by hand; it cannot be borrowed.
fn leasable_identity(
    entry: &mind_types::memory::PackCatalogEntry,
) -> std::result::Result<(), String> {
    match entry.content_digest.as_deref() {
        Some(d) if !d.trim().is_empty() => Ok(()),
        _ => Err(format!(
            "{} carries no content digest, so this host cannot tell it apart from any other pack with the same name — refusing to lease an artifact it cannot identify (`ym pack mount` still works)",
            entry.pack_id
        )),
    }
}

/// Every artifact currently claiming a pack id - mounted files and library files alike - and every
/// path that claims it but could NOT be read. An unreadable claimant is not an absent one: it may
/// be the divergent artifact the identity wall exists to catch, so it is reported rather than
/// skipped and every caller fails closed on it (Codex's review of P.4a).
fn artifact_claimants(
    db: &YantrikDB,
    manifests: &mut std::collections::HashMap<String, Option<ManifestView>>,
    library: Option<&std::path::Path>,
    pack_id: &str,
) -> (Vec<Claimant>, Vec<String>) {
    let mounted: Vec<String> = db
        .mounted_packs()
        .into_iter()
        .filter(|p| p.pack_id == pack_id)
        .map(|p| p.path)
        .collect();
    let mut paths = mounted.clone();
    for path in library_files(library) {
        if !paths.contains(&path) {
            paths.push(path);
        }
    }
    let (mut out, mut unreadable) = (Vec::new(), Vec::new());
    for path in paths {
        match cached_manifest(manifests, &path) {
            Some(m) if m.pack_id() == pack_id => out.push(Claimant {
                path,
                digest: m.content_digest.clone(),
                signer: m.publisher_pubkey.clone(),
            }),
            Some(_) => {}
            // Only a file the engine ALREADY has mounted under this id is a proven claimant this
            // host cannot identify — it is serving rows right now. An unreadable LIBRARY file
            // claims nothing until its manifest is read, so counting it here let one corrupt and
            // unrelated pack block every lease in the library, with an error that named the wrong
            // id (Codex's review of P.4c). Library corruption is its own condition, logged once.
            None => {
                if mounted.contains(&path) {
                    unreadable.push(path);
                } else {
                    tracing::warn!(path = %path, "a library file's manifest will not read — it claims no pack id until it does");
                }
            }
        }
    }
    (out, unreadable)
}

/// The artifact actually mounted under this id right now, if any.
fn mounted_claimant(
    db: &YantrikDB,
    manifests: &mut std::collections::HashMap<String, Option<ManifestView>>,
    pack_id: &str,
) -> Option<Claimant> {
    let p = db
        .mounted_packs()
        .into_iter()
        .find(|p| p.pack_id == pack_id)?;
    let m = cached_manifest(manifests, &p.path);
    Some(Claimant {
        path: p.path,
        digest: m.as_ref().and_then(|m| m.content_digest.clone()),
        signer: m.as_ref().and_then(|m| m.publisher_pubkey.clone()),
    })
}

/// Two artifacts claiming one id with different digests or signers. Ambiguous, so nothing may be
/// leased under that name until one is removed (E.PK4's identity wall). Checked across MOUNTED and
/// library files, not just the library: a mounted artifact and a library file with the same id and
/// different content were still leasable in P.4's first cut (Codex's review).
fn divergent_artifacts(
    db: &YantrikDB,
    manifests: &mut std::collections::HashMap<String, Option<ManifestView>>,
    library: Option<&std::path::Path>,
    pack_id: &str,
) -> Option<(String, String)> {
    let (claimants, unreadable) = artifact_claimants(db, manifests, library, pack_id);
    // Fail closed: a claimant whose manifest will not read cannot be shown to be the same artifact,
    // so it counts as a divergence rather than as nothing.
    if let Some(bad) = unreadable.first() {
        return Some((
            claimants
                .first()
                .map_or_else(|| "(none readable)".into(), |c| c.path.clone()),
            bad.clone(),
        ));
    }
    let first = claimants.first()?;
    claimants
        .iter()
        .skip(1)
        .find(|c| c.digest != first.digest || c.signer != first.signer)
        .map(|c| (first.path.clone(), c.path.clone()))
}

/// A file under the engine's install dir returns on every open; anything else is this process's
/// transient mount. Compared as PATHS, canonicalised: a string `starts_with` made a sibling
/// directory `packs-evil` look installed because it shares a prefix with `packs` (Codex's review).
fn is_installed_path(db: &YantrikDB, path: &str) -> bool {
    let Some(dir) = db.pack_dir() else {
        return false;
    };
    let canon = |p: &std::path::Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    canon(std::path::Path::new(path)).starts_with(canon(&dir))
}

/// Free text an operator typed, on its way into a record: control characters stripped, whitespace
/// collapsed, length bounded. A reason is evidence, not a payload.
fn clean_lease_text(s: &str, max: usize) -> String {
    let cleaned: String = s
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let collapsed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    collapsed.chars().take(max).collect()
}

const REASON_MAX: usize = 200;
const GRANTED_BY_MAX: usize = 64;

/// Mount for a lease, or say why not. Returns whether THIS call attached the pack.
fn mount_for_lease(
    db: &YantrikDB,
    manifests: &mut std::collections::HashMap<String, Option<ManifestView>>,
    pack_id: &str,
    entry: &mind_types::memory::PackCatalogEntry,
) -> std::result::Result<bool, String> {
    // Something already attached under this id is only "already attached" if it is the SAME
    // artifact. Trusting the id alone let a lease be granted over one artifact while a different
    // one served the turns (Codex's review of P.4a).
    if let Some(m) = mounted_claimant(db, manifests, pack_id) {
        if m.digest == entry.content_digest && m.signer == entry.signer {
            return Ok(false); // already attached — by an operator, or because it is installed
        }
        return Err(format!(
            "{pack_id} is already mounted from {} and that is NOT the artifact being leased (different digest or signer) — refusing to lease over it",
            m.path
        ));
    }
    if seam_fails(1) {
        return Err("mount failed (test seam)".into());
    }
    db.mount_pack(&entry.path)
        .map_err(|e| format!("could not mount {pack_id}: {e}"))?;
    Ok(true)
}

/// Detach what a lease attached — and only that. An independent operator mount and an installed
/// pack both survive their lease ending (Codex's review of P.4).
fn unmount_for_lease(
    db: &YantrikDB,
    manifests: &mut std::collections::HashMap<String, Option<ManifestView>>,
    lease: &mind_types::memory::PackLease,
) -> std::result::Result<(), String> {
    if !lease.mounted_by_lease {
        return Ok(());
    }
    let Some(m) = mounted_claimant(db, manifests, &lease.pack_id) else {
        return Ok(()); // already gone: nothing owed
    };
    // EXACT identity, not the id: if what is mounted is a DIFFERENT artifact, someone else attached
    // it after this grant and a lease ending must not take it away (Codex's review of P.4a).
    if !m.is(lease) {
        tracing::warn!(pack_id = %lease.pack_id, mounted = %m.path, "a different artifact is mounted under this id; the lease detaches nothing");
        return Ok(());
    }
    if is_installed_path(db, &m.path) {
        return Ok(()); // adopted since the grant; a loan never removes it
    }
    detach_now(db, &lease.pack_id)
}

struct LeaseRequest<'a> {
    pack_id: &'a str,
    days: u32,
    reason: &'a str,
    granted_by: &'a str,
}

fn lease_pack(
    db: &YantrikDB,
    manifests: &mut std::collections::HashMap<String, Option<ManifestView>>,
    orphans: &mut OrphanedMounts,
    library: Option<&std::path::Path>,
    request: LeaseRequest<'_>,
) -> std::result::Result<mind_types::memory::PackLease, String> {
    use mind_types::memory::{LeaseState, PackLease, LEASE_CAP, MAX_LEASE_DAYS};
    let LeaseRequest {
        pack_id,
        days,
        reason,
        granted_by,
    } = request;
    let reason = clean_lease_text(reason, REASON_MAX);
    if reason.is_empty() {
        return Err("a lease needs a reason — `ym pack lease <id> reason=<why>`".into());
    }
    let granted_by = clean_lease_text(granted_by, GRANTED_BY_MAX);
    if granted_by.is_empty() {
        return Err("a lease needs a grantor".into());
    }
    // Loudly, not silently: a lease is a grant, and a grant must be for the time that was asked
    // for or for none at all (Codex's review of P.4).
    if days == 0 || days > MAX_LEASE_DAYS {
        return Err(format!(
            "days must be between 1 and {MAX_LEASE_DAYS} — asked for {days}"
        ));
    }
    let catalog = available_packs(db, manifests, library);
    let entry = catalog
        .iter()
        .find(|e| e.pack_id == pack_id)
        .cloned()
        .ok_or_else(|| {
            format!("no pack {pack_id} in the catalog — `ym pack library` lists what can be leased")
        })?;
    leasable_identity(&entry)?;
    if let Some((a, b)) = divergent_artifacts(db, manifests, library, pack_id) {
        return Err(format!(
            "two artifacts claim {pack_id} with different digests or signers ({a} vs {b}) — refusing to lease an ambiguous artifact; remove one"
        ));
    }
    let now = now_ms_i64();
    let expires = now + i64::from(days) * 86_400_000;
    let existing = list_leases(db)?;
    if let Some(prev) = existing.iter().find(|l| l.pack_id == pack_id) {
        if prev.state != LeaseState::Active {
            return Err(format!(
                "{pack_id} has a {} lease — `ym pack release {pack_id}` first{}",
                prev.state.label(),
                prev.note
                    .as_deref()
                    .map(|n| format!(" ({n})"))
                    .unwrap_or_default()
            ));
        }
        // Extending re-verifies the artifact: the file may have been re-sealed under the same id
        // since the grant, and a lease must never silently come to cover different content.
        if prev.content_digest != entry.content_digest || prev.signer != entry.signer {
            return Err(format!(
                "{pack_id} is not the artifact this lease was granted over (digest or signer changed) — release it and lease the new one deliberately"
            ));
        }
        let mounted_now = mount_for_lease(db, manifests, pack_id, &entry)?;
        let extended = PackLease {
            reason,
            granted_by,
            expires_ms: expires,
            mounted_by_lease: prev.mounted_by_lease || mounted_now,
            ..prev.clone()
        };
        let write = (|| -> rusqlite::Result<()> {
            let mut conn = db.conn();
            let tx = conn.transaction()?;
            tx.execute(
                "UPDATE mind_pack_leases SET reason = ?2, granted_by = ?3, expires_ms = ?4, mounted_by_lease = ?5 WHERE pack_id = ?1",
                rusqlite::params![
                    pack_id,
                    extended.reason,
                    extended.granted_by,
                    expires,
                    i64::from(extended.mounted_by_lease)
                ],
            )?;
            if seam_fails(2) {
                return Err(rusqlite::Error::InvalidQuery);
            }
            tx.commit()
        })();
        if let Err(e) = write {
            // Undo exactly what this call attached; the previous grant keeps whatever it owned.
            if mounted_now {
                if let Err(u) = detach_now(db, pack_id) {
                    return Err(format!("{e}; AND the pack could not be detached again ({u}) — it is attached with no lease extension recorded"));
                }
            }
            return Err(e.to_string());
        }
        return Ok(extended);
    }
    let serving = existing
        .iter()
        .filter(|l| l.state == LeaseState::Active)
        .count();
    if serving >= LEASE_CAP {
        return Err(format!(
            "lease cap: {LEASE_CAP} standing lease(s) already ({}) — release one first",
            existing
                .iter()
                .filter(|l| l.state == LeaseState::Active)
                .map(|l| l.pack_id.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    // Mount BEFORE the row — a lease that cannot mount is no lease — and undo the mount if the row
    // cannot be written, so a failed grant never leaves an untracked mounted pack.
    let mounted_by_lease = mount_for_lease(db, manifests, pack_id, &entry)?;
    let lease = PackLease {
        pack_id: pack_id.to_string(),
        path: entry.path.clone(),
        content_digest: entry.content_digest.clone(),
        signer: entry.signer.clone(),
        reason,
        granted_by,
        granted_ms: now,
        expires_ms: expires,
        mounted_by_lease,
        state: LeaseState::Active,
        note: None,
    };
    let write = (|| -> rusqlite::Result<()> {
        let mut conn = db.conn();
        let tx = conn.transaction()?;
        tx.execute(
            &format!("INSERT INTO mind_pack_leases ({LEASE_COLUMNS}) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)"),
            rusqlite::params![
                lease.pack_id,
                lease.path,
                lease.content_digest,
                lease.signer,
                lease.reason,
                lease.granted_by,
                lease.granted_ms,
                lease.expires_ms,
                i64::from(lease.mounted_by_lease),
                lease.state.label(),
                lease.note
            ],
        )?;
        queue_lease_event(&tx, "leased", &lease, None, now)?;
        if seam_fails(2) {
            return Err(rusqlite::Error::InvalidQuery);
        }
        tx.commit()
    })();
    if let Err(e) = write {
        if mounted_by_lease {
            if let Err(u) = detach_now(db, pack_id) {
                // The compensating detach failed, so the pack is attached with no lease behind it —
                // an untracked mount that would serve turns nobody granted. Record it as a
                // QUARANTINED lease: the row is what the visibility gate reads, so the pack is
                // suppressed and the operator can see and clear it (Codex's review of P.4a).
                let note = format!("grant failed and the pack could not be detached: {u}");
                let quarantine = if seam_fails(32) {
                    Err(rusqlite::Error::InvalidQuery)
                } else {
                    db.conn().execute(
                    &format!("INSERT OR REPLACE INTO mind_pack_leases ({LEASE_COLUMNS}) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 1, 'quarantined', ?9)"),
                    rusqlite::params![
                        lease.pack_id,
                        lease.path,
                        lease.content_digest,
                        lease.signer,
                        lease.reason,
                        lease.granted_by,
                        lease.granted_ms,
                        lease.expires_ms,
                        note
                    ],
                    )
                };
                if quarantine.is_err() {
                    // Nothing durable could be written at all, so the visibility gate has nothing
                    // to read. Remember it in this process instead: an attached pack with no lease
                    // behind it must not serve a turn just because the database is unwell.
                    orphans.insert(pack_id.to_string());
                }
                return Err(format!(
                    "could not record the lease: {e}; the pack could not be detached either ({u}) — {}",
                    if quarantine.is_ok() {
                        "it is quarantined and will not serve; `ym pack release` clears it"
                    } else {
                        "and it could not be quarantined either — it is suppressed for this process and will not serve; restart or detach it by hand"
                    }
                ));
            }
        }
        return Err(format!("could not record the lease: {e}"));
    }
    Ok(lease)
}

/// End a lease, durably, in an order that never leaves a healthy-looking lease over an unmounted
/// pack: the ending and its record are committed FIRST (state `releasing`), then the pack is
/// detached, then the row goes. A failure at either later step leaves a `releasing` row —
/// never served, retried by the sweep, and finished by reconciliation (Codex's review of P.4).
fn release_pack(
    db: &YantrikDB,
    manifests: &mut std::collections::HashMap<String, Option<ManifestView>>,
    pack_id: &str,
    end: mind_types::memory::LeaseEnd,
) -> std::result::Result<Option<mind_types::memory::PackLease>, String> {
    use mind_types::memory::LeaseState;
    let Some(lease) = list_leases(db)?.into_iter().find(|l| l.pack_id == pack_id) else {
        return Ok(None);
    };
    let now = now_ms_i64();
    if lease.state == LeaseState::Active {
        (|| -> rusqlite::Result<()> {
            let mut conn = db.conn();
            let tx = conn.transaction()?;
            tx.execute(
                "UPDATE mind_pack_leases SET state = 'releasing', note = ?2 WHERE pack_id = ?1",
                rusqlite::params![pack_id, format!("ending: {}", end.label())],
            )?;
            queue_lease_event(&tx, "released", &lease, Some(end), now)?;
            tx.commit()
        })()
        .map_err(|e| format!("could not record the ending: {e}"))?;
    }
    // From here the ending is a fact; what remains is housekeeping that may be retried.
    unmount_for_lease(db, manifests, &lease)?;
    if seam_fails(8) {
        return Err("release transaction failed (test seam)".into());
    }
    db.conn()
        .execute("DELETE FROM mind_pack_leases WHERE pack_id = ?1", [pack_id])
        .map_err(|e| e.to_string())?;
    Ok(Some(lease))
}

/// End every lease whose time has passed. One lease's failure never stops the sweep: a pack that
/// will not unmount leaves a `releasing` row for the next pass and the others still end.
fn sweep_leases(
    db: &YantrikDB,
    manifests: &mut std::collections::HashMap<String, Option<ManifestView>>,
    now_ms: i64,
) -> std::result::Result<Vec<mind_types::memory::PackLease>, String> {
    use mind_types::memory::{LeaseEnd, LeaseState};
    let due: Vec<_> = list_leases(db)?
        .into_iter()
        .filter(|l| {
            l.state == LeaseState::Releasing
                || (l.state == LeaseState::Active && l.expired_at(now_ms))
        })
        .collect();
    let mut ended = Vec::new();
    for l in due {
        let end = if l.state == LeaseState::Releasing {
            LeaseEnd::from_label(
                l.note
                    .as_deref()
                    .unwrap_or("")
                    .trim_start_matches("ending: "),
            )
        } else {
            LeaseEnd::Expired
        };
        match release_pack(db, manifests, &l.pack_id, end) {
            Ok(Some(x)) => ended.push(x),
            Ok(None) => {}
            Err(e) => {
                tracing::warn!(pack_id = %l.pack_id, error = %e, "a lease could not be ended; it stays for the next sweep")
            }
        }
    }
    Ok(ended)
}

/// Bring the lease table and the engine's mounts back into agreement. Run at startup BEFORE
/// anything is served, and whenever packs become visible, because the poll loop is one frontend's
/// clock and not a universal one (Codex's review of P.4):
///
/// - a `releasing` row is finished (unmount if owed, then delete) — its record is already durable;
/// - an expired `active` row ends without ever being mounted;
/// - a live `active` row has its artifact re-verified (path, digest, signer) and is remounted if a
///   restart dropped the transient mount;
/// - a row whose artifact vanished or changed is QUARANTINED: not mounted, not silently re-granted
///   over different content, and visible to the operator.
fn reconcile_leases(
    db: &YantrikDB,
    manifests: &mut std::collections::HashMap<String, Option<ManifestView>>,
    library: Option<&std::path::Path>,
    now_ms: i64,
) -> std::result::Result<Vec<String>, String> {
    use mind_types::memory::{LeaseEnd, LeaseState};
    let mut log = Vec::new();
    for lease in list_leases(db)? {
        match lease.state {
            LeaseState::Quarantined => {}
            LeaseState::Releasing => {
                let end = LeaseEnd::from_label(
                    lease
                        .note
                        .as_deref()
                        .unwrap_or("")
                        .trim_start_matches("ending: "),
                );
                match release_pack(db, manifests, &lease.pack_id, end) {
                    Ok(_) => log.push(format!(
                        "[lease] finished an interrupted release of {}",
                        lease.pack_id
                    )),
                    Err(e) => log.push(format!(
                        "[lease] could not finish releasing {}: {e}",
                        lease.pack_id
                    )),
                }
            }
            LeaseState::Active if lease.expired_at(now_ms) => {
                match release_pack(db, manifests, &lease.pack_id, LeaseEnd::Expired) {
                    Ok(_) => log.push(format!(
                        "[lease] {} expired while the mind was down — returned",
                        lease.pack_id
                    )),
                    Err(e) => log.push(format!(
                        "[lease] could not end the expired {}: {e}",
                        lease.pack_id
                    )),
                }
            }
            LeaseState::Active => {
                // The artifact this lease was granted over, verified by IDENTITY — content digest
                // and signer — and never by name or by "something with that id is mounted".
                //
                // P.4a took two shortcuts here that could serve the wrong artifact (Codex's
                // review): it accepted any claimant whose digest matched even when a DIFFERENT
                // artifact was the one actually mounted, and it then returned early on "some pack
                // with this id is mounted" without checking which. Both are gone: what is mounted
                // is what gets checked, and a mismatch is quarantined AFTER being detached rather
                // than left attached and serving.
                let (mut claimants, unreadable) =
                    artifact_claimants(db, manifests, library, &lease.pack_id);
                if !claimants.iter().any(|c| c.path == lease.path) {
                    if let Some(m) = cached_manifest(manifests, &lease.path) {
                        if m.pack_id() == lease.pack_id {
                            claimants.push(Claimant {
                                path: lease.path.clone(),
                                digest: m.content_digest.clone(),
                                signer: m.publisher_pubkey.clone(),
                            });
                        }
                    }
                }
                let mounted = mounted_claimant(db, manifests, &lease.pack_id);
                // Fail closed, in this order: a claimant this host cannot read at all; something
                // mounted under this id that is not the leased artifact; no readable claimant that
                // IS the leased artifact.
                let why = if let Some(bad) = unreadable.first() {
                    Some(format!(
                        "an artifact claiming this id cannot be read ({bad})"
                    ))
                } else if mounted.as_ref().is_some_and(|m| !m.is(&lease)) {
                    Some(format!(
                        "a different artifact is mounted under this id ({})",
                        mounted.as_ref().map_or("?", |m| m.path.as_str())
                    ))
                } else if !claimants.iter().any(|c| c.is(&lease)) {
                    Some(if claimants.is_empty() {
                        "the artifact is gone".to_string()
                    } else {
                        "the artifact's digest or signer changed".to_string()
                    })
                } else {
                    None
                };
                if let Some(why) = why {
                    // Detach the EXACT artifact this lease attached before quarantining it, so a
                    // quarantined lease can never leave its pack serving turns.
                    let mut note = why.clone();
                    if let Err(e) = unmount_for_lease(db, manifests, &lease) {
                        note = format!("{why}; could not detach it either ({e}) — it is suppressed until it can be");
                    }
                    let _ = db.conn().execute(
                        "UPDATE mind_pack_leases SET state = 'quarantined', note = ?2 WHERE pack_id = ?1",
                        rusqlite::params![lease.pack_id, note],
                    );
                    log.push(format!(
                        "[lease] QUARANTINED {} — {note}; `ym pack release {}` to clear",
                        lease.pack_id, lease.pack_id
                    ));
                    continue;
                }
                if mounted.is_some() {
                    continue; // the leased artifact itself is attached; nothing owed
                }
                let path = claimants
                    .iter()
                    .find(|c| c.is(&lease))
                    .map_or_else(|| lease.path.clone(), |c| c.path.clone());
                match db.mount_pack(&path) {
                    Ok(_) => {
                        let _ = db.conn().execute(
                            "UPDATE mind_pack_leases SET mounted_by_lease = 1, path = ?2 WHERE pack_id = ?1",
                            rusqlite::params![lease.pack_id, path],
                        );
                        log.push(format!(
                            "[lease] remounted {} — {:.1} d left",
                            lease.pack_id,
                            lease.days_left(now_ms)
                        ));
                    }
                    Err(e) => {
                        let why = format!("could not remount: {e}");
                        let _ = db.conn().execute(
                            "UPDATE mind_pack_leases SET state = 'quarantined', note = ?2 WHERE pack_id = ?1",
                            rusqlite::params![lease.pack_id, why],
                        );
                        log.push(format!("[lease] QUARANTINED {} — {why}", lease.pack_id));
                    }
                }
            }
        }
    }
    Ok(log)
}

/// What a lease-owned pack may do at the VISIBILITY boundary, decided from the DURABLE STATE and
/// the artifact's IDENTITY — never from the fact that something is physically mounted.
///
/// Three fail-open paths were closed here in turn, each found by review rather than by a test.
/// P.4a gated serving on the mount alone, so a `releasing` lease whose unmount had failed went on
/// answering. P.4c then skipped any lease whose mounted artifact did NOT match it — which served
/// the worst case of all: the lease attached A, B is what is mounted, and the gate walked past it.
/// And the durable state was read with `unwrap_or_default()`, so a database error became "there
/// are no leases" and every physical mount served.
///
/// The rule now: a pack serves only while its lease is Active, unexpired, AND over the artifact
/// actually mounted. Anything else is SUPPRESSED by pack id — always, whether or not it can be
/// detached — and only the physical detach requires exact identity, because a lease may never
/// remove an artifact it did not attach. If the lease state cannot be read at all, nothing serves.
#[derive(Debug, Default)]
struct LeaseVisibility {
    /// Lease-owned packs that are still attached and must not reach a turn.
    suppressed: std::collections::HashSet<String>,
    /// The durable state could not be read, so nothing can be shown to be serving. Fail closed.
    withhold_all: bool,
}

impl LeaseVisibility {
    /// Must this pack be kept out of a turn?
    fn hides(&self, pack_id: &str) -> bool {
        self.withhold_all || self.suppressed.contains(pack_id)
    }
    /// The engine assembles `pack_context` over everything mounted and the host cannot edit one
    /// pack out of it, so ANY suppression withholds the whole block.
    fn withholds_context(&self) -> bool {
        self.withhold_all || !self.suppressed.is_empty()
    }
}

fn enforce_lease_visibility(
    db: &YantrikDB,
    manifests: &mut std::collections::HashMap<String, Option<ManifestView>>,
    orphans: &mut OrphanedMounts,
    now_ms: i64,
) -> LeaseVisibility {
    use mind_types::memory::LeaseState;
    let mut vis = LeaseVisibility::default();
    // Mounts this process could not detach and could not record: nothing durable exists to read
    // them from, so they are carried here until a restart or a successful detach.
    orphans.retain(|pack_id| {
        let still_attached = db.mounted_packs().iter().any(|p| &p.pack_id == pack_id);
        if still_attached {
            vis.suppressed.insert(pack_id.clone());
        }
        still_attached
    });
    let leases = match list_leases(db) {
        Ok(l) => l,
        Err(e) => {
            // UNCERTAINTY IS NOT PERMISSION. Without the durable state nothing can be shown to be
            // serving, so nothing does (Codex's review of P.4c).
            tracing::error!(error = %e, "the lease state could not be read — withholding every pack from this turn");
            vis.withhold_all = true;
            return vis;
        }
    };
    // Expiry first: ending a due lease is the ordinary path and it detaches as it goes.
    if leases
        .iter()
        .any(|l| l.state != LeaseState::Quarantined && l.expired_at(now_ms))
    {
        if let Err(e) = sweep_leases(db, manifests, now_ms) {
            tracing::warn!(error = %e, "expired lease could not be ended at the visibility boundary");
        }
    }
    let leases = match list_leases(db) {
        Ok(l) => l,
        Err(e) => {
            tracing::error!(error = %e, "the lease state could not be re-read — withholding every pack from this turn");
            vis.withhold_all = true;
            return vis;
        }
    };
    for lease in leases {
        let Some(mounted) = mounted_claimant(db, manifests, &lease.pack_id) else {
            continue;
        };
        // Only what THIS lease attached is the lease's business at all.
        if !lease.mounted_by_lease {
            continue;
        }
        let identity_ok = mounted.is(&lease);
        let serving = lease.state == LeaseState::Active && !lease.expired_at(now_ms) && identity_ok;
        if serving {
            continue;
        }
        if identity_ok && is_installed_path(db, &mounted.path) {
            continue; // adopted since the grant: it stands on its own, not on the lease
        }
        if !identity_ok {
            // A DIFFERENT artifact is mounted under this id. It is not this lease's to remove —
            // someone else attached it — but it is certainly not this lease's to serve either.
            tracing::warn!(pack_id = %lease.pack_id, mounted = %mounted.path, "a foreign artifact is mounted under a leased id — suppressed, not detached");
            vis.suppressed.insert(lease.pack_id.clone());
            continue;
        }
        match detach_now(db, &lease.pack_id) {
            Ok(_) => {
                tracing::info!(pack_id = %lease.pack_id, state = %lease.state.label(), "detached a pack whose lease is no longer serving")
            }
            Err(e) => {
                tracing::warn!(pack_id = %lease.pack_id, error = %e, "could not detach a non-serving leased pack — suppressing it instead");
                vis.suppressed.insert(lease.pack_id.clone());
            }
        }
    }
    vis
}

/// A pack's manifest, read from its file on first use and cached under the file's FINGERPRINT —
/// canonical path | size | mtime in nanoseconds. The failure too: an unreadable manifest is warned
/// about once per file version and remembered as `None`, so a pack with a bad manifest costs one
/// line, not one per recall; mount, unmount and a library change clear the cache.
///
/// Why nanoseconds and not milliseconds (Codex's review of P.3a): a same-size re-seal inside one
/// millisecond would have served the old coverage under the new file. Nanoseconds are the finest
/// identity the filesystem offers without opening the file, and a seal — several writes and a
/// sync — takes longer than any tick they round to. Older fingerprints of the same path are
/// evicted on insert, so the cache holds one entry per file and cannot grow with re-seals.
///
/// An unreadable manifest makes the pack get the host wall rather than no floor. Never a reason to
/// skip a mounted pack: the engine already vetted the file at mount, so an unreadable manifest here
/// is a race with a replaced file, not a bad pack.
fn cached_manifest<'a>(
    cache: &'a mut std::collections::HashMap<String, Option<ManifestView>>,
    path: &str,
) -> Option<&'a ManifestView> {
    let canon = std::fs::canonicalize(path)
        .map_or_else(|_| path.to_string(), |p| p.to_string_lossy().into_owned());
    let prefix = format!("{canon}|");
    let key = match std::fs::metadata(path) {
        Ok(md) => format!(
            "{prefix}{}|{}",
            md.len(),
            md.modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map_or(0, |d| d.as_nanos())
        ),
        Err(_) => format!("{prefix}?|?"),
    };
    if !cache.contains_key(&key) {
        cache.retain(|k, _| !k.starts_with(&prefix));
        let read = match YantrikDB::read_manifest(path) {
            Ok(m) => Some(ManifestView::of(&m)),
            Err(e) => {
                tracing::warn!(path, error = %e, "pack manifest unreadable — the host wall applies until it is remounted");
                None
            }
        };
        cache.insert(key.clone(), read);
    }
    cache.get(&key).and_then(|m| m.as_ref())
}

/// Where one mounted pack's rows live and how its publisher said to retrieve them.
#[derive(Debug, Clone, PartialEq)]
struct PackRoute {
    pack_id: String,
    name: String,
    namespace: String,
    /// Similarity below this is withheld — the publisher's measured floor, else the default.
    floor: f64,
    /// At most this many rows from this pack per query, when the publisher measured one.
    cap: Option<usize>,
}

/// One engine recall result reduced to what the floor and the identity resolution need.
#[derive(Debug, Clone, PartialEq)]
struct PackCandidate {
    rid: String,
    text: String,
    score: f64,
    similarity: f64,
    namespace: String,
    /// The pack NAME the engine stamped on the hit (`why_retrieved: "pack:<name>"`), or None for
    /// a row the engine did not attribute to any pack — i.e. a host row that happens to share a
    /// namespace. Those are refused here regardless of namespace.
    pack_name: Option<String>,
}

impl PackCandidate {
    fn from_engine(r: yantrikdb_core::RecallResult) -> Self {
        let pack_name = r
            .why_retrieved
            .iter()
            .find_map(|w| w.strip_prefix("pack:").map(str::to_string));
        Self {
            rid: r.rid,
            text: r.text,
            score: r.score,
            similarity: r.scores.similarity,
            namespace: r.namespace,
            pack_name,
        }
    }
}

/// The pure half of pack recall: floor on SIMILARITY, resolve each row to its pack, honour the
/// publisher's per-pack cap, rank by the engine's composite, return at most `want` — plus the
/// number of rows DROPPED AS AMBIGUOUS, which the caller must surface.
///
/// Identity resolution: a row is attributed only to the route that matches BOTH its namespace and
/// the engine's `pack:<name>` stamp — in every case, not only when a namespace is shared, because a
/// row stamped with a name no route carries is a pack this host did not route (a pack sealed without
/// a namespace, say, whose rows landed in another pack's) and must not be credited to the pack that
/// happens to own the namespace. When the stamp selects more than one route — two versions or two
/// re-seals of one pack mounted at once — the row is ABSTAINED from and counted, never handed to
/// whichever manifest was iterated first: a hit attributed to the wrong version would key that
/// version's evidence and floor on another's rows. (The engine's structured provenance in core 0.18
/// retires this; the lifecycle registry, ARCH-6 P.7, will refuse the second mount outright.) Rows
/// without any pack stamp are host rows and never pass, whatever namespace they sit in.
fn floor_pack_hits(
    candidates: Vec<PackCandidate>,
    routes: &[PackRoute],
    want: usize,
) -> (Vec<mind_types::memory::PackHit>, usize) {
    let (judged, ambiguous) = judge_pack_candidates(candidates, routes, want);
    let hits = judged
        .into_iter()
        .filter(|j| j.disposition == mind_types::memory::PackDisposition::Cleared)
        .map(|j| mind_types::memory::PackHit {
            pack_id: j.route.pack_id.clone(),
            rid: j.candidate.rid,
            text: j.candidate.text,
            score: j.candidate.score,
            similarity: j.candidate.similarity,
            namespace: j.candidate.namespace,
        })
        .collect();
    (hits, ambiguous)
}

/// A candidate after judgement: the route it belongs to and what recall did with it.
struct Judged<'r> {
    route: &'r PackRoute,
    candidate: PackCandidate,
    disposition: mind_types::memory::PackDisposition,
}

/// The ONE judgement, in rank order: floor first (a row under its pack's floor is withheld by the
/// floor whatever else is true), then the publisher's per-pack cap, then the turn's overall limit.
/// Recall keeps the `Cleared` rows; the probe reports every row with its disposition, so what the
/// operator reads as "would reach a turn" is exactly what a turn would have received.
fn judge_pack_candidates<'r>(
    candidates: Vec<PackCandidate>,
    routes: &'r [PackRoute],
    want: usize,
) -> (Vec<Judged<'r>>, usize) {
    use mind_types::memory::PackDisposition as D;
    let (resolved, ambiguous) = resolve_pack_candidates(candidates, routes);
    let mut taken: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    let mut cleared = 0usize;
    let mut out = Vec::with_capacity(resolved.len());
    for (route, candidate) in resolved {
        let disposition = if !matches!(
            candidate.similarity.partial_cmp(&route.floor),
            Some(std::cmp::Ordering::Greater | std::cmp::Ordering::Equal)
        ) {
            D::WithheldFloor
        } else if route
            .cap
            .is_some_and(|cap| taken.get(&route.pack_id).copied().unwrap_or(0) >= cap)
        {
            D::WithheldPackCap
        } else if cleared >= want {
            D::WithheldLimit
        } else {
            *taken.entry(route.pack_id.clone()).or_insert(0) += 1;
            cleared += 1;
            D::Cleared
        };
        out.push(Judged {
            route,
            candidate,
            disposition,
        });
    }
    (out, ambiguous)
}

/// Attribute each candidate to the ONE route matching its namespace and stamp, ranked by the
/// engine's composite; returns the attributed pairs and the count abstained as ambiguous. The
/// identity half of `floor_pack_hits`, shared with the probe so the operator sees exactly the rows
/// recall would have judged.
fn resolve_pack_candidates<'r>(
    candidates: Vec<PackCandidate>,
    routes: &'r [PackRoute],
) -> (Vec<(&'r PackRoute, PackCandidate)>, usize) {
    let mut ranked = candidates;
    ranked.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    let mut out = Vec::new();
    let mut ambiguous = 0usize;
    for c in ranked {
        let Some(stamp) = c.pack_name.as_deref() else {
            continue;
        };
        let named: Vec<&'r PackRoute> = routes
            .iter()
            .filter(|r| r.namespace == c.namespace && r.name == stamp)
            .collect();
        match named.len() {
            1 => out.push((named[0], c)),
            0 => continue,
            _ => ambiguous += 1,
        }
    }
    (out, ambiguous)
}

/// How many candidates to pull per namespace, as a multiple of what the caller wants, and the cap
/// on that. The engine's namespace filter admits every row in the namespace — host rows that share
/// it and every pack sharing it — and they compete for the same slots before the stamp filter can
/// drop them. Overfetching bounds how many such rows it takes to crowd a pack row out; it does NOT
/// make crowding impossible, and this code does not claim it does. The proof arrives with the
/// engine's allowlist recall (`recall_from_packs_for`, core 0.18), which searches only the packs
/// asked for.
const PACK_OVERFETCH: usize = 4;
const PACK_FETCH_MAX: usize = 64;
/// The most rows a probe renders, however large the ask — an operator instrument, not a dump.
const PACK_PROBE_MAX: usize = 48;

/// Pack evidence for a query: one NAMESPACE-SCOPED recall per distinct pack namespace, overfetched,
/// then `floor_pack_hits`.
///
/// Per namespace rather than one mixed recall post-filtered: in a fully mixed pool the household's
/// own rows consume the candidate slots before the floor ever sees a pack row. The namespace filter
/// removes the household's rows from the pool unless they share the pack's namespace; for those
/// and for packs sharing a namespace, `PACK_OVERFETCH` sized by the number of routes in the
/// namespace mitigates crowding (see its doc for what it cannot prove). Reinforcement is skipped —
/// reading a publisher's corpus must not teach the host's learned weights anything about the
/// household.
fn recall_from_mounted_packs(
    db: &YantrikDB,
    manifests: &mut std::collections::HashMap<String, Option<ManifestView>>,
    query: &str,
    top_k: usize,
) -> std::result::Result<Vec<mind_types::memory::PackHit>, String> {
    // Bound the PUBLIC ask before any arithmetic touches it: `clamp(want, MAX)` with want > MAX
    // panics, and a panic here takes the memory actor thread with it (Codex's review of 9aea6a6).
    let want = top_k.clamp(1, PACK_FETCH_MAX);
    let (candidates, routes) = collect_pack_candidates(db, manifests, query, want)?;
    let (hits, ambiguous) = floor_pack_hits(candidates, &routes, want);
    if ambiguous > 0 {
        tracing::warn!(
            ambiguous,
            "pack rows withheld: more than one mounted pack claims their namespace AND name (two versions mounted at once?) — unmount one"
        );
    }
    Ok(hits)
}

/// `ym pack probe`: the same candidates recall judges, every one attributed, with the floor it was
/// measured against and the disposition recall gave it. Ranked by the engine's composite; at most
/// 3× `top_k` rows, bounded by `PACK_PROBE_MAX`, so a withheld pack still shows its best few.
fn probe_mounted_packs(
    db: &YantrikDB,
    manifests: &mut std::collections::HashMap<String, Option<ManifestView>>,
    query: &str,
    top_k: usize,
) -> std::result::Result<Vec<mind_types::memory::PackProbe>, String> {
    let want = top_k.clamp(1, PACK_FETCH_MAX);
    let limit = want.saturating_mul(3).min(PACK_PROBE_MAX);
    let (candidates, routes) = collect_pack_candidates(db, manifests, query, want)?;
    let (judged, _ambiguous) = judge_pack_candidates(candidates, &routes, want);
    Ok(judged
        .into_iter()
        .take(limit)
        .map(|j| mind_types::memory::PackProbe {
            pack_id: j.route.pack_id.clone(),
            rid: j.candidate.rid,
            text: j.candidate.text,
            score: j.candidate.score,
            similarity: j.candidate.similarity,
            floor: j.route.floor,
            disposition: j.disposition,
        })
        .collect())
}

/// The shared front half of recall and probe: routes for every mounted pack with a namespace, and
/// one overfetched, namespace-scoped, reinforcement-free engine recall per distinct namespace.
fn collect_pack_candidates(
    db: &YantrikDB,
    manifests: &mut std::collections::HashMap<String, Option<ManifestView>>,
    query: &str,
    want: usize,
) -> std::result::Result<(Vec<PackCandidate>, Vec<PackRoute>), String> {
    debug_assert!(
        (1..=PACK_FETCH_MAX).contains(&want),
        "callers bound want before collecting"
    );
    let routes: Vec<PackRoute> = db
        .mounted_packs()
        .into_iter()
        .filter_map(|p| {
            let namespace = p.namespace.clone()?;
            let m = cached_manifest(manifests, &p.path);
            Some(PackRoute {
                pack_id: p.pack_id,
                name: p.name,
                namespace,
                floor: mind_types::memory::effective_pack_floor(
                    m.and_then(|m| m.recommended_min_similarity),
                ),
                cap: m
                    .and_then(|m| m.recommended_top_k)
                    .map(|k| k.max(1) as usize),
            })
        })
        .collect();
    if routes.is_empty() {
        return Ok((Vec::new(), routes));
    }
    let embedding = db.embed(query).map_err(|e| e.to_string())?;
    let mut candidates: Vec<PackCandidate> = Vec::new();
    let mut routes_in_ns: std::collections::BTreeMap<&str, usize> =
        std::collections::BTreeMap::new();
    for r in &routes {
        *routes_in_ns.entry(r.namespace.as_str()).or_insert(0) += 1;
    }
    for (namespace, n_routes) in routes_in_ns {
        // `want` is already within [1, PACK_FETCH_MAX], so the bound below can never fall under
        // it; written without `clamp` so no future change to the bound can reintroduce the panic.
        let k = want
            .saturating_mul(PACK_OVERFETCH)
            .saturating_mul(n_routes)
            .min(PACK_FETCH_MAX)
            .max(want);
        let rs = db
            .recall(
                &embedding,
                k,
                None,        // time_window
                None,        // memory_type
                false,       // include_consolidated
                false,       // expand_entities
                Some(query), // query_text (keyword lanes)
                true,        // skip_reinforce — a publisher's corpus teaches the host nothing
                Some(namespace),
                None,  // domain
                None,  // source
                None,  // certainty_min
                None,  // order — relevance
                false, // include_superseded
                // Valid-time bounds (engine 0.18, issue #149 phase 2). BOTH None: no temporal
                // filter, which is exactly the behaviour this call had at 0.16. A pack's rows are
                // reference material — they have no event time to be inside or outside of — so
                // there is nothing here to filter by, and this is the whole of the adaptation
                // rather than a deferral (E.18b).
                None, // event_after
                None, // event_before
            )
            .map_err(|e| e.to_string())?;
        candidates.extend(rs.into_iter().map(PackCandidate::from_engine));
    }
    Ok((candidates, routes))
}

/// Would exporting this text carry a distinctive personal value out of the household?
///
/// A deliberately narrow mirror of `egress_planning::distinctive_pii` (which lives in
/// mind-conversation and cannot be reached from here): emails, contiguous 7–15-digit numbers, and
/// long mixed alphanumeric tokens. High precision over recall — a false positive silently drops a
/// real approach from the export, so only value-shaped tokens qualify.
fn looks_private(text: &str) -> bool {
    for raw in text.split(|c: char| {
        c.is_whitespace()
            || matches!(
                c,
                '"' | ','
                    | '{'
                    | '}'
                    | '['
                    | ']'
                    | '('
                    | ')'
                    | '<'
                    | '>'
                    | ';'
                    | '/'
                    | '\\'
                    | ':'
                    | '='
                    | '&'
                    | '?'
                    | '|'
                    | '`'
            )
    }) {
        let tok = raw.trim_matches(|c: char| {
            !c.is_alphanumeric() && c != '@' && c != '.' && c != '-' && c != '_' && c != '+'
        });
        if tok.len() < 7 {
            continue;
        }
        let is_email = tok.find('@').is_some_and(|at| {
            at > 0 && tok[at + 1..].contains('.') && !tok[at + 1..].ends_with('.')
        });
        let is_phone_like =
            tok.chars().all(|c| c.is_ascii_digit()) && (7..=15).contains(&tok.len());
        let digits = tok.chars().filter(|c| c.is_ascii_digit()).count();
        let is_long_id = tok.len() >= 16
            && tok.chars().all(|c| c.is_ascii_alphanumeric())
            && digits > 0
            && tok.chars().any(|c| c.is_ascii_alphabetic());
        if is_email || is_phone_like || is_long_id {
            return true;
        }
    }
    false
}

fn cosine(a: &[f32], b: &[f32]) -> f64 {
    if a.len() != b.len() || a.is_empty() {
        return 0.0;
    }
    let (mut dot, mut na, mut nb) = (0f64, 0f64, 0f64);
    for i in 0..a.len() {
        let (x, y) = (f64::from(a[i]), f64::from(b[i]));
        dot += x * y;
        na += x * x;
        nb += y * y;
    }
    if na == 0.0 || nb == 0.0 {
        return 0.0;
    }
    dot / (na.sqrt() * nb.sqrt())
}

/// Evidence that nobody gave: the Mind's own upkeep, whose time says nothing about when a fact was said. A pass that merges copies, the
/// nightly choice between two beliefs in conflict, a list built again from the same trips.
const UPKEEP: &[&str] = &["retro-dedup", "dmn_reconcile", "trip-ledger"];
/// As [`UPKEEP`], where the name goes on.
const UPKEEP_BEGINS: &str = "consolidated-from:";

/// The time of the newest evidence for a belief that somebody gave: not what speaks against it, and not upkeep.
fn noted_ms(n: &CognitiveNode) -> Option<mind_types::UnixMillis> {
    let NodePayload::Belief(b) = &n.payload else { return None };
    b.evidence_trail
        .iter()
        .filter(|e| e.weight > 0.0 && !UPKEEP.contains(&e.source.as_str()) && !e.source.starts_with(UPKEEP_BEGINS))
        .map(|e| (e.timestamp * 1000.0) as mind_types::UnixMillis)
        .max()
}

fn belief_item(n: &CognitiveNode) -> MemoryItem {
    let prop = node_prop(n).unwrap_or("").to_string();
    MemoryItem {
        id: prop.clone(),
        kind: MemoryKind::Belief,
        text: prop,
        confidence: n.attrs.confidence,
        certainty: n.attrs.confidence,
        updated_ms: n.attrs.last_updated_ms,
        noted_ms: noted_ms(n),
        evidence_count: evidence_count(n),
    }
}

// ── BeliefScorer — pluggable ranking strategy for recall_beliefs ──────────────

struct BeliefScore {
    score: f64,
    why: Vec<String>,
    node: CognitiveNode,
}

trait BeliefScorer {
    fn score(&self, query: &str, beliefs: Vec<CognitiveNode>) -> Vec<BeliefScore>;
}

struct EmbedderScorer<'a> {
    db: &'a YantrikDB,
}

impl<'a> BeliefScorer for EmbedderScorer<'a> {
    fn score(&self, query: &str, beliefs: Vec<CognitiveNode>) -> Vec<BeliefScore> {
        let Ok(q) = self.db.embed(query) else {
            return KeywordScorer.score(query, beliefs);
        };
        beliefs
            .into_iter()
            .map(|n| {
                let prop = node_prop(&n).unwrap_or("");
                let sim = self.db.embed(prop).ok().map_or(0.0, |v| cosine(&q, &v));
                let score = sim + 0.1 * n.attrs.confidence;
                BeliefScore {
                    score,
                    why: vec![format!(
                        "semantic {:.2}, confidence {:.2}",
                        sim, n.attrs.confidence
                    )],
                    node: n,
                }
            })
            .collect()
    }
}

struct KeywordScorer;

impl BeliefScorer for KeywordScorer {
    fn score(&self, query: &str, beliefs: Vec<CognitiveNode>) -> Vec<BeliefScore> {
        let qwords: Vec<String> = query
            .to_ascii_lowercase()
            .split_whitespace()
            .map(|w| w.to_string())
            .collect();
        beliefs
            .into_iter()
            .map(|n| {
                let p = node_prop(&n).unwrap_or("").to_ascii_lowercase();
                let overlap = qwords.iter().filter(|w| p.contains(w.as_str())).count() as f64;
                let score = overlap + n.attrs.confidence;
                BeliefScore {
                    score,
                    why: vec![format!("confidence {:.2}", n.attrs.confidence)],
                    node: n,
                }
            })
            .collect()
    }
}

/// Belief recall. Beliefs live in `cognitive_nodes` (not the flat HNSW index), so when an embedder
/// is attached we rank by cosine similarity of the query vs each proposition (model2vec is in-process
/// and fast), blended with a small confidence prior so a confident near-match outranks a vague exact
/// one. With no embedder (test builds) we fall back to keyword overlap + confidence — the prior shape.
fn recall_beliefs(db: &YantrikDB, text: &str, top_k: usize) -> Vec<Recalled> {
    let beliefs = all_beliefs(db);
    let scorer: Box<dyn BeliefScorer + '_> = if db.has_embedder() {
        Box::new(EmbedderScorer { db })
    } else {
        Box::new(KeywordScorer)
    };
    let mut scored = scorer.score(text, beliefs);
    scored.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    scored
        .into_iter()
        .take(top_k.max(1))
        .map(|s| Recalled {
            score: s.score,
            why: s.why,
            item: belief_item(&s.node),
        })
        .collect()
}

/// Build a `ContradictionConfig` from `YM_CONTRADICTION_SENSITIVITY` (float in [0.0, 1.0],
/// default 0.5). Higher values lower the confidence/severity thresholds so more conflicts are
/// surfaced; lower values raise them to suppress noisy, low-confidence conflicts.
/// Tradeoff: high sensitivity catches real contradictions earlier but risks false positives in
/// ambiguous domains; low sensitivity is quieter but may miss genuine belief conflicts.
fn contradiction_config_from_env() -> ContradictionConfig {
    let s: f64 = std::env::var("YM_CONTRADICTION_SENSITIVITY")
        .ok()
        .and_then(|v| v.parse::<f64>().ok())
        .unwrap_or(0.5)
        .clamp(0.0, 1.0);
    // At s=0.5 these reproduce the library defaults (min_confidence=0.6, min_severity=0.2).
    ContradictionConfig {
        min_confidence_for_conflict: 0.6 + (0.5 - s) * 0.4,
        min_severity: 0.2 + (0.5 - s) * 0.2,
        ..ContradictionConfig::default()
    }
}

/// Minimum topical overlap required before two beliefs can be surfaced as contradictory.
/// Semantic cosine is normalized so the embedder's ordinary background similarity does not make
/// unrelated subjects appear related; significant-word overlap provides the no-embedder fallback.
fn contradiction_relatedness_threshold() -> f64 {
    let value = std::env::var("YM_CONTRADICTION_RELATEDNESS_THRESHOLD").ok();
    parse_relatedness_threshold(value.as_deref())
}

fn parse_relatedness_threshold(value: Option<&str>) -> f64 {
    value
        .and_then(|v| v.parse::<f64>().ok())
        .unwrap_or(0.25)
        // This is a correctness gate, not just a sensitivity knob: allowing zero would make every
        // pair related and could surface unrelated beliefs as an open contradiction.
        .clamp(0.25, 1.0)
}

fn topical_relatedness(a: &str, b: &str, semantic_cosine: Option<f64>) -> f64 {
    let a_words = task_word_set(a);
    let b_words = task_word_set(b);
    let word_overlap = jaccard(&a_words, &b_words);
    let leading_subject_matches = |text: &str, words: &std::collections::HashSet<String>| {
        text.to_lowercase()
            .split(|c: char| !c.is_alphanumeric())
            .find(|word| words.contains(*word))
            .map(str::to_string)
    };
    let subject_overlap = match (
        leading_subject_matches(a, &a_words),
        leading_subject_matches(b, &b_words),
    ) {
        (Some(a_subject), Some(b_subject)) if a_subject == b_subject => 1.0,
        _ => 0.0,
    };
    // Cosines around 0.5 are common even for unrelated natural-language sentences. Map the useful
    // 0.5..1.0 range onto 0..1 so only meaningful semantic similarity contributes to this gate.
    let semantic = semantic_cosine.map_or(0.0, |s| ((s - 0.5) * 2.0).clamp(0.0, 1.0));
    // KNOWN DEFECT, deliberately left in place — see `the_real_world_false_contradictions_are_ignored`.
    // A shared leading word saturates this to 1.0, which opens the gate for every pair of beliefs
    // about the same person. Attempting to score the PREDICATE instead fixed the false positives
    // and broke the true ones ("Alexis sleeps early" vs "Alexis stays up late" contradict while
    // sharing no predicate words), so the correct fix needs the semantic signal to carry
    // antonym-shaped conflicts, and probably belongs in the detector rather than this filter.
    word_overlap.max(subject_overlap).max(semantic)
}

fn beliefs_are_topically_related(db: &YantrikDB, a: &str, b: &str, threshold: f64) -> bool {
    let semantic = if db.has_embedder() {
        db.embed(a)
            .ok()
            .zip(db.embed(b).ok())
            .map(|(a_vec, b_vec)| cosine(&a_vec, &b_vec))
    } else {
        None
    };
    topical_relatedness(a, b, semantic) >= threshold
}

fn detect_conflicts(db: &YantrikDB) -> Vec<Contradiction> {
    let Ok(res) = db.detect_belief_contradictions(&contradiction_config_from_env()) else {
        return vec![];
    };
    let id_to_prop: HashMap<NodeId, String> = all_beliefs(db)
        .iter()
        .filter_map(|n| node_prop(n).map(|p| (n.id, p.to_string())))
        .collect();
    let relatedness_threshold = contradiction_relatedness_threshold();
    res.conflicts
        .iter()
        .filter_map(|c| {
            let belief_a = id_to_prop.get(&c.belief_a)?;
            let belief_b = id_to_prop.get(&c.belief_b)?;
            beliefs_are_topically_related(db, belief_a, belief_b, relatedness_threshold).then(
                || Contradiction {
                    id: format!("{}~{}", c.belief_a, c.belief_b),
                    belief_a: belief_a.clone(),
                    belief_b: belief_b.clone(),
                    severity: c.severity,
                    status: "open".into(),
                },
            )
        })
        .collect()
}

fn explain(
    db: &YantrikDB,
    statement: &str,
) -> std::result::Result<Option<(Belief, Vec<MEvidence>)>, String> {
    let Some(node) = find_belief(db, statement) else {
        return Ok(None);
    };
    let belief = to_belief_dto(&node);
    let mut evs = Vec::new();
    if let Ok(Some(exp)) = db.explain_belief(node.id) {
        for (i, e) in exp.supporting_evidence.iter().enumerate() {
            evs.push(MEvidence {
                id: format!("{}#{i}", belief.id),
                belief_id: belief.id.clone(),
                source_event: None,
                weight: e.weight.abs(),
                polarity: if e.weight >= 0.0 { 1.0 } else { -1.0 },
                excerpt: e.source.clone(),
            });
        }
    }
    Ok(Some((belief, evs)))
}

// ── cheap task tier (plain cognitive-node CRUD; no embedding/revision/scan) ──

fn prio(s: &str) -> Priority {
    match s.to_ascii_lowercase().as_str() {
        "critical" => Priority::Critical,
        "high" => Priority::High,
        "low" => Priority::Low,
        _ => Priority::Medium,
    }
}

fn task_dto(n: &CognitiveNode) -> Option<Task> {
    if let NodePayload::Task(t) = &n.payload {
        Some(Task {
            id: format!("{}", n.id),
            description: t.description.clone(),
            status: t.status.as_str().to_string(),
            priority: t.priority.as_str().to_string(),
            due_ms: t.deadline.map(|s| (s * 1000.0) as u64),
        })
    } else {
        None
    }
}

fn all_task_nodes(db: &YantrikDB) -> Vec<CognitiveNode> {
    db.load_cognitive_nodes_by_kind(NodeKind::Task)
        .unwrap_or_default()
}

/// Content-word set of a task description (lowercased, stopwords + short tokens dropped) — the basis
/// for de-duplicating paraphrased tasks (commitment-extraction re-creates the same task as slightly
/// different wording every consolidation pass; this caused ~40 duplicate gift/page reminders).
fn task_word_set(s: &str) -> std::collections::HashSet<String> {
    // Generic stopwords ONLY — domain words (gift/order/build/page…) carry the meaning that keeps
    // distinct intents apart, so they must stay in the signature.
    const STOP: &[&str] = &[
        "the", "and", "for", "his", "her", "with", "under", "are", "was", "you", "your", "into",
        "from", "that", "this", "ensure", "possibly", "within",
    ];
    s.to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| w.len() > 2 && !STOP.contains(w))
        .map(|w| w.to_string())
        .collect()
}

fn jaccard(a: &std::collections::HashSet<String>, b: &std::collections::HashSet<String>) -> f64 {
    if a.is_empty() || b.is_empty() {
        return 0.0;
    }
    a.intersection(b).count() as f64 / a.union(b).count() as f64
}

fn add_task(
    db: &YantrikDB,
    alloc: &mut NodeIdAllocator,
    description: &str,
    priority: &str,
    due_ms: Option<u64>,
) -> std::result::Result<Task, String> {
    // Tasks enter working-set grounding and reminder surfaces just like beliefs do. Applying the
    // shared gate here (rather than only in `add_reminder`) covers deterministic commitment
    // capture, consolidation, the CLI, and every future caller by construction.
    gate_write(description)?;
    // Dedup: if an OPEN task is a close paraphrase of this one, reuse it instead of piling up.
    // Two complementary signals — mirrors the belief store's word-overlap + embedder moat:
    //   • word-overlap (jaccard ≥ 0.6) catches shared-vocabulary restatements, and is the only
    //     signal on the no-embedder test path (dim 8);
    //   • semantic (cosine ≥ 0.85) fires when the bundled embedder (dim 64) is attached, so a
    //     paraphrase that shares almost NO words ("buy groceries for the week" / "do the weekly
    //     grocery shopping", jaccard 0 yet cosine 0.89) still merges instead of piling up a third
    //     near-identical entry in the morning briefing.
    let new_sig = task_word_set(description);
    let new_vec = if db.has_embedder() {
        db.embed(description).ok()
    } else {
        None
    };
    if !new_sig.is_empty() || new_vec.is_some() {
        for n in all_task_nodes(db) {
            if let NodePayload::Task(ref t) = n.payload {
                if matches!(t.status, TaskStatus::Completed | TaskStatus::Cancelled) {
                    continue;
                }
                let word_dup =
                    !new_sig.is_empty() && jaccard(&new_sig, &task_word_set(&t.description)) >= 0.6;
                let semantic_dup = new_vec.as_ref().is_some_and(|q| {
                    db.embed(&t.description).ok().map_or(0.0, |v| cosine(q, &v)) >= 0.85
                });
                if word_dup || semantic_dup {
                    return task_dto(&n).ok_or_else(|| "task build failed".to_string());
                }
            }
        }
    }
    let id = alloc.alloc(NodeKind::Task);
    let node = CognitiveNode::new(
        id,
        description.to_string(),
        NodePayload::Task(TaskPayload {
            description: description.to_string(),
            status: TaskStatus::Pending,
            goal_id: None,
            deadline: due_ms.map(|m| m as f64 / 1000.0),
            priority: prio(priority),
            estimated_minutes: None,
            prerequisites: vec![],
        }),
    );
    db.persist_cognitive_node(&node)
        .map_err(|e| e.to_string())?;
    db.persist_node_id_allocator(alloc)
        .map_err(|e| e.to_string())?;
    task_dto(&node).ok_or_else(|| "task build failed".to_string())
}

fn complete_task(db: &YantrikDB, id: &str) -> std::result::Result<bool, String> {
    let Some(mut node) = all_task_nodes(db)
        .into_iter()
        .find(|n| format!("{}", n.id) == id)
    else {
        return Ok(false);
    };
    if let NodePayload::Task(ref mut t) = node.payload {
        t.status = TaskStatus::Completed;
        db.persist_cognitive_node(&node)
            .map_err(|e| e.to_string())?;
        Ok(true)
    } else {
        Ok(false)
    }
}

// ── cheap raw transcript (dedicated isolated table; plain SQL, no cognitive ops) ──

fn ensure_transcript_table(db: &YantrikDB) {
    let c = db.conn();
    let _ = c.execute(
        "CREATE TABLE IF NOT EXISTS mind_transcript \
         (id INTEGER PRIMARY KEY AUTOINCREMENT, role TEXT NOT NULL, text TEXT NOT NULL, ts REAL NOT NULL, \
          scope TEXT NOT NULL DEFAULT 'private:primary')",
        [],
    );
    // Migrate pre-existing tables: add the scope column; existing rows default to primary-private so a
    // later-added household member never sees the prior single-user transcript. (Errors if column exists.)
    let _ = c.execute(
        "ALTER TABLE mind_transcript ADD COLUMN scope TEXT NOT NULL DEFAULT 'private:primary'",
        [],
    );
}

// ── skill library (code-tools; same store, plain SQL; reuse always runs in the sandbox) ──

fn ensure_skills_table(db: &YantrikDB) {
    let _ = db.conn().execute(
        "CREATE TABLE IF NOT EXISTS mind_skills \
         (name TEXT PRIMARY KEY, lang TEXT NOT NULL, code TEXT NOT NULL, summary TEXT NOT NULL, \
          tags TEXT NOT NULL, status TEXT NOT NULL, runs INTEGER NOT NULL, successes INTEGER NOT NULL, created_ms INTEGER NOT NULL, \
          graded INTEGER NOT NULL DEFAULT 0, executor_ok INTEGER NOT NULL DEFAULT 0)",
        [],
    );
    // For databases that already exist. `graded` DEFAULTS TO 0 on legacy rows on purpose: their
    // `successes` conflated "the executor finished" with "the task got done", and the honest
    // reading of a number that meant two things is that it means neither. They read as UNTESTED
    // until judged runs accumulate - Codex's "migrate historical to unknown", achieved without
    // destroying the old counts, which are still in the table if anyone wants to audit them.
    for col in [
        "graded INTEGER NOT NULL DEFAULT 0",
        "executor_ok INTEGER NOT NULL DEFAULT 0",
    ] {
        let _ = db
            .conn()
            .execute(&format!("ALTER TABLE mind_skills ADD COLUMN {col}"), []);
    }
    // `judged_ok` is the numerator `graded` always needed. Adding it succeeds exactly ONCE, which
    // makes it the right place for a one-time reset: between the split and this fix, `successes`
    // was still being incremented and then read as the numerator, so a legacy row's conflated wins
    // were divided by the new judged denominator. Two judged FAILURES on such a row reported
    // rate = 1.0. The post-split counters therefore restart clean rather than carry that forward —
    // it discards the handful of observations recorded in between, which is a cost worth paying to
    // never divide two different things by each other again. `successes` and `runs` are untouched
    // and remain auditable (E.P5c).
    if db
        .conn()
        .execute(
            "ALTER TABLE mind_skills ADD COLUMN judged_ok INTEGER NOT NULL DEFAULT 0",
            [],
        )
        .is_ok()
    {
        let _ = db.conn().execute("UPDATE mind_skills SET graded = 0", []);
    }
    // E.P7, one-time. `recall_skills` filters out quarantined skills, so a quarantined skill is
    // never selected, never gathers judged evidence, and can NEVER earn its way back — the sentence
    // is self-sealing. E.P5c then retracted the evidence those sentences rested on by zeroing
    // `graded`. Worse, some were our own bugs: `deal-tracker-page` failed four times because prose
    // was being fed to a Python interpreter, and `headroom-check` banked a phantom success from a
    // JSON string that parsed as a bare literal. Releasing to CANDIDATE, not active: they re-earn.
    // Stamped, so the release is provenance rather than a silent state change.
    if db
        .conn()
        .execute(
            "ALTER TABLE mind_skills ADD COLUMN rehabilitated_ms INTEGER NOT NULL DEFAULT 0",
            [],
        )
        .is_ok()
    {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);
        let _ = db.conn().execute(
            "UPDATE mind_skills SET status = 'candidate', rehabilitated_ms = ?1 \
             WHERE status = 'quarantined' AND graded = 0",
            [now],
        );
    }
}

/// A knowledge pack's LOCAL track record (ARCH-6 P.2): the SQL witness beside the flight
/// recorder's events. Counts only — every rate needs its denominator said aloud at render time.
fn ensure_pack_stats_table(db: &YantrikDB) {
    let _ = db.conn().execute(
        "CREATE TABLE IF NOT EXISTS mind_pack_stats \
         (pack_id TEXT PRIMARY KEY, content_digest TEXT, \
          surfaced INTEGER NOT NULL DEFAULT 0, used INTEGER NOT NULL DEFAULT 0, \
          graded INTEGER NOT NULL DEFAULT 0, good INTEGER NOT NULL DEFAULT 0, \
          first_ms INTEGER NOT NULL, last_ms INTEGER NOT NULL)",
        [],
    );
}

fn now_ms_i64() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Count one rung for a pack. The row is keyed by pack id but OWNED by the content digest: a pack
/// re-sealed under the same id (same version, new rows) must not inherit the old rows' record, so
/// a digest change resets the counters before counting. A pack whose digest is unknown (manifest
/// unreadable, or not mounted right now) is counted under its id without a reset — better a
/// record that says "digest unknown" than a rung lost.
fn record_pack_event(
    db: &YantrikDB,
    manifests: &mut std::collections::HashMap<String, Option<ManifestView>>,
    pack_id: &str,
    event: mind_types::memory::PackEvent,
) -> std::result::Result<(), String> {
    use mind_types::memory::PackEvent;
    use rusqlite::OptionalExtension;
    let now = now_ms_i64();
    let digest: Option<String> = db
        .mounted_packs()
        .into_iter()
        .find(|p| p.pack_id == pack_id)
        .and_then(|p| cached_manifest(manifests, &p.path).and_then(|m| m.content_digest.clone()));
    let conn = db.conn();
    let existing: Option<Option<String>> = conn
        .query_row(
            "SELECT content_digest FROM mind_pack_stats WHERE pack_id = ?1",
            [pack_id],
            |r| r.get::<_, Option<String>>(0),
        )
        .optional()
        .map_err(|e| e.to_string())?;
    match existing {
        None => {
            conn.execute(
                "INSERT INTO mind_pack_stats (pack_id, content_digest, surfaced, used, graded, good, first_ms, last_ms) \
                 VALUES (?1, ?2, 0, 0, 0, 0, ?3, ?3)",
                rusqlite::params![pack_id, digest, now],
            )
            .map_err(|e| e.to_string())?;
        }
        Some(old) if digest.is_some() && old != digest => {
            conn.execute(
                "UPDATE mind_pack_stats SET content_digest = ?2, surfaced = 0, used = 0, graded = 0, good = 0, \
                 first_ms = ?3, last_ms = ?3 WHERE pack_id = ?1",
                rusqlite::params![pack_id, digest, now],
            )
            .map_err(|e| e.to_string())?;
        }
        _ => {}
    }
    let (column, good) = match event {
        PackEvent::Surfaced => ("surfaced", false),
        PackEvent::Used => ("used", false),
        PackEvent::Graded { good } => ("graded", good),
    };
    conn.execute(
        &format!(
            "UPDATE mind_pack_stats SET {column} = {column} + 1, last_ms = ?2 WHERE pack_id = ?1"
        ),
        rusqlite::params![pack_id, now],
    )
    .map_err(|e| e.to_string())?;
    if good {
        conn.execute(
            "UPDATE mind_pack_stats SET good = good + 1 WHERE pack_id = ?1",
            [pack_id],
        )
        .map_err(|e| e.to_string())?;
    }
    Ok(())
}

fn pack_stats(db: &YantrikDB) -> std::result::Result<Vec<mind_types::memory::PackStats>, String> {
    let conn = db.conn();
    let mut stmt = conn
        .prepare(
            "SELECT pack_id, content_digest, surfaced, used, graded, good, first_ms, last_ms \
             FROM mind_pack_stats ORDER BY surfaced DESC, pack_id ASC",
        )
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map([], |r| {
            Ok(mind_types::memory::PackStats {
                pack_id: r.get(0)?,
                content_digest: r.get(1)?,
                surfaced: r.get::<_, i64>(2)?.max(0) as u64,
                used: r.get::<_, i64>(3)?.max(0) as u64,
                graded: r.get::<_, i64>(4)?.max(0) as u64,
                good: r.get::<_, i64>(5)?.max(0) as u64,
                first_ms: r.get(6)?,
                last_ms: r.get(7)?,
            })
        })
        .map_err(|e| e.to_string())?;
    Ok(rows.filter_map(|r| r.ok()).collect())
}

fn ensure_goals_prefs_table(db: &YantrikDB) {
    let conn = db.conn();
    let _ = conn.execute(
        "CREATE TABLE IF NOT EXISTS mind_goals_prefs \
         (id INTEGER PRIMARY KEY AUTOINCREMENT, kind TEXT NOT NULL, text TEXT NOT NULL, \
          UNIQUE(kind, text))",
        [],
    );
    // Idempotent migration: add the unique index on existing databases that predate this constraint.
    let _ = conn.execute(
        "CREATE UNIQUE INDEX IF NOT EXISTS idx_goals_prefs_kind_text \
         ON mind_goals_prefs(kind, text)",
        [],
    );
}

fn store_goal_pref(db: &YantrikDB, kind: &str, text: &str) -> std::result::Result<(), String> {
    let existing = list_goal_prefs(db, kind).unwrap_or_default();
    // Normalization dedup: canonicalize (lowercase, collapse whitespace, trim trailing punctuation —
    // same `norm_prop` the belief path uses) and collapse pure formatting/case variants ("Exercise" /
    // "exercise.") into the FIRST entry, whatever the word count. This catches short goals the jaccard
    // check below skips (it needs ≥2 significant words), so single-word restatements no longer duplicate.
    let canon = norm_prop(text);
    if existing.iter().any(|m| norm_prop(&m.text) == canon) {
        return Ok(()); // a canonical-form match already on file — no-op
    }
    // Dedup paraphrases: consolidation re-extracts the same goal/preference with slightly different
    // wording every pass (this flooded the store with ~280 near-dup goals/prefs). Goals/prefs have NO
    // contradiction semantics, so a moderate 0.6 word-overlap safely collapses re-phrasings of the same
    // intent while keeping distinct intents (gift vs repo-tracking) apart. Keeps the FIRST phrasing.
    let sig = task_word_set(text);
    if sig.len() >= 2
        && existing
            .iter()
            .any(|m| jaccard(&task_word_set(&m.text), &sig) >= 0.6)
    {
        return Ok(()); // a paraphrase already on file — no-op
    }
    db.conn()
        .execute(
            "INSERT OR IGNORE INTO mind_goals_prefs (kind, text) VALUES (?1, ?2)",
            [kind, text],
        )
        .map(|_| ())
        .map_err(|e| e.to_string())
}

/// Profile KV write: ONE value per key, latest wins. Distinct from `store_goal_pref` (append-distinct):
/// a profile key (holdings/subscriptions/bills/name/…) must overwrite. The old code reused the
/// INSERT-OR-IGNORE goals path, so re-storing any previously-seen value was silently dropped and the
/// reader returned a stale older row. Delete-then-insert guarantees a single fresh row per key.
fn set_profile(db: &YantrikDB, key: &str, value: &str) -> std::result::Result<(), String> {
    let conn = db.conn();
    conn.execute("DELETE FROM mind_goals_prefs WHERE kind = ?1", [key])
        .map_err(|e| e.to_string())?;
    conn.execute(
        "INSERT INTO mind_goals_prefs (kind, text) VALUES (?1, ?2)",
        [key, value],
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

/// Per-belief visibility scope (group-chat read-isolation), keyed by the belief's canonical
/// proposition. "shared" | "private:<owner>". A belief with no row = legacy (primary-only).
fn ensure_belief_scope_table(db: &YantrikDB) {
    let _ = db.conn().execute(
        "CREATE TABLE IF NOT EXISTS mind_belief_scope (proposition TEXT PRIMARY KEY, scope TEXT NOT NULL)",
        [],
    );
}

/// E.STAMP1: who contributed evidence to each belief, as the server knew them, keyed by the
/// belief's canonical proposition. Evidence with no row here came before stamping.
fn ensure_belief_authors_table(db: &YantrikDB) {
    let _ = db.conn().execute(
        "CREATE TABLE IF NOT EXISTS mind_belief_authors (proposition TEXT NOT NULL, mind TEXT NOT NULL, \
         via TEXT NOT NULL, first_at INTEGER NOT NULL, last_at INTEGER NOT NULL, evidence INTEGER NOT NULL, \
         PRIMARY KEY (proposition, mind, via))",
        [],
    );
    // E.EVID1: the direction of each author's last contribution. Added in place where the table
    // came from E.STAMP1 without it; "duplicate column" on every later start is expected.
    let _ = db.conn().execute(
        "ALTER TABLE mind_belief_authors ADD COLUMN last_polarity INTEGER NOT NULL DEFAULT 0",
        [],
    );
}

/// E.EVID1: has this author's last contribution to `proposition` already said the same thing?
fn repeats_itself(db: &YantrikDB, proposition: &str, by: &WrittenBy, polarity: i64) -> bool {
    db.conn()
        .query_row(
            "SELECT last_polarity FROM mind_belief_authors WHERE proposition = ?1 AND mind = ?2 AND via = ?3",
            rusqlite::params![proposition, by.mind, by.via],
            |r| r.get::<_, i64>(0),
        )
        .is_ok_and(|last| last == polarity && polarity != 0)
}

fn stamp_belief_author(db: &YantrikDB, proposition: &str, by: &WrittenBy, polarity: i64) -> std::result::Result<(), String> {
    let now = now_secs().floor() as i64;
    db.conn()
        .execute(
            "INSERT INTO mind_belief_authors (proposition, mind, via, first_at, last_at, evidence, last_polarity) \
             VALUES (?1, ?2, ?3, ?4, ?4, 1, ?5) ON CONFLICT(proposition, mind, via) \
             DO UPDATE SET last_at = excluded.last_at, evidence = evidence + 1, last_polarity = excluded.last_polarity",
            rusqlite::params![proposition, by.mind, by.via, now, polarity],
        )
        .map(|_| ())
        .map_err(|e| e.to_string())
}

/// One contributor to a belief (E.STAMP1).
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct BeliefAuthor {
    pub mind: String,
    pub via: String,
    pub first_at: i64,
    pub last_at: i64,
    pub evidence: u64,
}

fn belief_authors(db: &YantrikDB, statement: &str) -> std::result::Result<Vec<BeliefAuthor>, String> {
    let canonical = find_belief(db, &normalize_belief_text(statement))
        .and_then(|n| node_prop(&n).map(str::to_string))
        .unwrap_or_else(|| normalize_belief_text(statement));
    let conn = db.conn();
    let mut stmt = conn
        .prepare(
            "SELECT mind, via, first_at, last_at, evidence FROM mind_belief_authors \
             WHERE proposition = ?1 ORDER BY first_at, mind",
        )
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map([&canonical], |r| {
            Ok(BeliefAuthor {
                mind: r.get(0)?,
                via: r.get(1)?,
                first_at: r.get(2)?,
                last_at: r.get(3)?,
                evidence: r.get::<_, i64>(4)?.max(0) as u64,
            })
        })
        .map_err(|e| e.to_string())?;
    rows.collect::<std::result::Result<Vec<_>, _>>().map_err(|e| e.to_string())
}

/// E.STAMP1: the evidence version of the belief `statement` would land on, before it is asserted.
fn evidence_version_of(db: &YantrikDB, statement: &str) -> Option<u64> {
    let canonical = find_belief(db, &normalize_belief_text(statement))
        .and_then(|n| node_prop(&n).map(str::to_string))?;
    get_belief_evidence_version(db, &canonical)
}

fn set_belief_scope(
    db: &YantrikDB,
    proposition: &str,
    scope: &str,
) -> std::result::Result<(), String> {
    db.conn()
        .execute(
            "INSERT INTO mind_belief_scope (proposition, scope) VALUES (?1, ?2) \
             ON CONFLICT(proposition) DO UPDATE SET scope=excluded.scope",
            [proposition, scope],
        )
        .map(|_| ())
        .map_err(|e| e.to_string())
}

fn belief_scope_map(
    db: &YantrikDB,
) -> std::result::Result<std::collections::HashMap<String, String>, String> {
    let conn = db.conn();
    let mut stmt = conn
        .prepare("SELECT proposition, scope FROM mind_belief_scope")
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
        .map_err(|e| e.to_string())?;
    Ok(rows.filter_map(|r| r.ok()).collect())
}

/// Purpose Gate v1 storage: an explicit per-belief sensitivity override (keyed by canonical
/// proposition, like `mind_belief_scope`) and the standing purpose-grant ledger. A belief with
/// no sensitivity row is classified deterministically at read time (`Sensitivity::classify`);
/// an explicit row wins in either direction — it is the correction path.
fn ensure_purpose_tables(db: &YantrikDB) {
    let _ = db.conn().execute(
        "CREATE TABLE IF NOT EXISTS mind_belief_sensitivity (proposition TEXT PRIMARY KEY, class TEXT NOT NULL)",
        [],
    );
    // Grants are never deleted — revocation flips a flag, so the audit story survives.
    let _ = db.conn().execute(
        "CREATE TABLE IF NOT EXISTS mind_purpose_grants (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            owner TEXT NOT NULL,
            beneficiary TEXT NOT NULL,
            class TEXT NOT NULL,
            activity TEXT NOT NULL,
            expires_ms INTEGER NOT NULL,
            note TEXT NOT NULL,
            revoked INTEGER NOT NULL DEFAULT 0,
            created_ms INTEGER NOT NULL
        )",
        [],
    );
}

fn set_belief_sensitivity(
    db: &YantrikDB,
    proposition: &str,
    class: &str,
) -> std::result::Result<(), String> {
    db.conn()
        .execute(
            "INSERT INTO mind_belief_sensitivity (proposition, class) VALUES (?1, ?2) \
             ON CONFLICT(proposition) DO UPDATE SET class=excluded.class",
            [proposition, class],
        )
        .map(|_| ())
        .map_err(|e| e.to_string())
}

fn belief_sensitivity_map(
    db: &YantrikDB,
) -> std::result::Result<std::collections::HashMap<String, String>, String> {
    let conn = db.conn();
    let mut stmt = conn
        .prepare("SELECT proposition, class FROM mind_belief_sensitivity")
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
        .map_err(|e| e.to_string())?;
    Ok(rows.filter_map(|r| r.ok()).collect())
}

fn grant_purpose(
    db: &YantrikDB,
    spec: &mind_types::PurposeGrantSpec,
) -> std::result::Result<i64, String> {
    let now_ms = (now_secs() * 1000.0) as i64;
    db.conn()
        .execute(
            "INSERT INTO mind_purpose_grants (owner, beneficiary, class, activity, expires_ms, note, revoked, created_ms) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, 0, ?7)",
            rusqlite::params![
                spec.owner.as_tag(),
                spec.beneficiary.as_tag(),
                spec.class
                    .map_or_else(|| "*".into(), |c| c.as_tag().to_string()),
                spec.activity
                    .map_or_else(|| "*".into(), |a| a.as_tag().to_string()),
                spec.expires_ms as i64,
                spec.note,
                now_ms,
            ],
        )
        .map_err(|e| e.to_string())?;
    Ok(db.conn().last_insert_rowid())
}

fn revoke_purpose_grant(db: &YantrikDB, id: i64) -> std::result::Result<bool, String> {
    db.conn()
        .execute(
            "UPDATE mind_purpose_grants SET revoked = 1 WHERE id = ?1 AND revoked = 0",
            [id],
        )
        .map(|n| n > 0)
        .map_err(|e| e.to_string())
}

fn list_purpose_grants(
    db: &YantrikDB,
) -> std::result::Result<Vec<mind_types::PurposeGrant>, String> {
    let conn = db.conn();
    let mut stmt = conn
        .prepare("SELECT id, owner, beneficiary, class, activity, expires_ms, note, revoked, created_ms FROM mind_purpose_grants ORDER BY id")
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map([], |r| {
            Ok(mind_types::PurposeGrant {
                id: r.get::<_, i64>(0)?,
                owner: mind_types::Subject::parse(&r.get::<_, String>(1)?),
                beneficiary: mind_types::Subject::parse(&r.get::<_, String>(2)?),
                class: match r.get::<_, String>(3)?.as_str() {
                    "*" => None,
                    c => Some(mind_types::Sensitivity::parse(c)),
                },
                activity: match r.get::<_, String>(4)?.as_str() {
                    "*" => None,
                    a => mind_types::Activity::parse(a),
                },
                expires_ms: r.get::<_, i64>(5)? as u64,
                note: r.get::<_, String>(6)?,
                revoked: r.get::<_, i64>(7)? != 0,
                created_ms: r.get::<_, i64>(8)? as u64,
            })
        })
        .map_err(|e| e.to_string())?;
    Ok(rows.filter_map(|r| r.ok()).collect())
}

/// E.SEC1c: what was quarantined, when, and why — by IDENTIFIER, never content.
///
/// A state change to somebody's memory must leave a record of itself. This table is that record,
/// and it is deliberately incapable of holding the thing it describes: rid, reason, timestamp.
fn ensure_memory_quarantine_table(db: &YantrikDB) {
    let _ = db.conn().execute(
        "CREATE TABLE IF NOT EXISTS mind_memory_quarantine \
         (rid TEXT PRIMARY KEY, reason TEXT NOT NULL, at_ms INTEGER NOT NULL)",
        [],
    );
}

/// Quarantine one host memory by rid, through the ENGINE lifecycle path.
///
/// NOT a raw `UPDATE memories SET consolidation_status='tombstoned'`. Codex's warning, and it is
/// the difference between a quarantine and a claim of one: raw SQL sets the durable status but
/// skips the live vector tombstone, the chunk-key tombstones, cache removal, graph unlinking, link
/// invalidation, the visible-seq bump and synthesis invalidation — so live recall can go on
/// serving the row until something rebuilds. `db.forget(rid)` goes through `tombstone_inner` and
/// does all of it.
///
/// The row's TEXT survives, tombstoned. That is intended: the E.SEC1b audit reads
/// `SELECT rid, text FROM memories` with no status filter, so the auditor keeps seeing what a
/// reader no longer can. A quarantine that blinded the audit would be the wrong trade (E.SEC1c).
fn quarantine_rid(db: &YantrikDB, rid: &str, reason: &str) -> std::result::Result<bool, String> {
    ensure_memory_quarantine_table(db);
    let gone = db.forget(rid).map_err(|e| e.to_string())?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    db.conn()
        .execute(
            "INSERT INTO mind_memory_quarantine (rid, reason, at_ms) VALUES (?1, ?2, ?3) \
             ON CONFLICT(rid) DO UPDATE SET reason = ?2, at_ms = ?3",
            rusqlite::params![rid, reason, now],
        )
        .map_err(|e| e.to_string())?;
    Ok(gone)
}

/// E.ERASE1, on the actor thread: the engine's own tombstones first (so its graph, caches and
/// vector index let go), then the store sweep, then compaction, then the after-count.
fn erase_literal_in(db: &YantrikDB, path: &str, needle: &str, apply: bool) -> std::result::Result<erase::EraseReport, String> {
    let lc = erase::check_needle(needle)?;
    let mut report = erase::EraseReport::default();
    if !apply {
        report.swept = erase::sweep(&db.conn(), &lc, false)?;
        report.remaining_cells = report.swept.total();
        report.remaining_bytes = erase::raw_byte_hits(path, &lc);
        return Ok(report);
    }
    for n in all_beliefs(db) {
        let statement = node_prop(&n).map_or_else(|| n.label.clone(), |s| s.to_string());
        if statement.to_ascii_lowercase().contains(&lc) || n.label.to_ascii_lowercase().contains(&lc) {
            if db.tombstone_cognitive_node(n.id).map_err(|e| e.to_string())? {
                // Fingerprinted and redacted by the ledger; the sweep below clears any preview.
                let _ = record_tombstone(db, &statement, "user-erased");
                report.beliefs_tombstoned += 1;
            }
        }
    }
    let rids: Vec<String> = db
        .conn()
        .prepare("SELECT rid FROM memories WHERE consolidation_status != 'tombstoned' AND instr(lower(text), ?1) > 0")
        .and_then(|mut s| s.query_map([&lc], |r| r.get::<_, String>(0))?.collect::<std::result::Result<Vec<_>, _>>())
        .map_err(|e| e.to_string())?;
    for rid in rids {
        if db.forget(&rid).map_err(|e| e.to_string())? {
            report.memories_tombstoned += 1;
        }
    }
    {
        let conn = db.conn();
        conn.execute_batch("BEGIN IMMEDIATE").map_err(|e| e.to_string())?;
        match erase::sweep(&conn, &lc, true) {
            Ok(swept) => {
                conn.execute_batch("COMMIT").map_err(|e| e.to_string())?;
                report.swept = swept;
            }
            Err(e) => {
                let _ = conn.execute_batch("ROLLBACK");
                return Err(e);
            }
        }
        erase::compact(&conn)?;
        report.remaining_cells = erase::sweep(&conn, &lc, false)?.total();
    }
    report.remaining_bytes = erase::raw_byte_hits(path, &lc);
    eprintln!(
        "[memory] erase: {} belief(s) and {} memory(ies) tombstoned, {} cell(s) rewritten, {} row(s) deleted; left: {} cell(s), {:?} byte hit(s)",
        report.beliefs_tombstoned, report.memories_tombstoned, report.swept.total(), report.swept.rows_deleted,
        report.remaining_cells, report.remaining_bytes
    );
    Ok(report)
}

/// Belief-lifecycle storage: the tombstone ledger. One row per forgotten
/// proposition, carrying WHY — readable after the fact, unlike the row it
/// marks, so "user-deleted" stays forever distinguishable from dedup/hygiene.
fn ensure_tombstone_table(db: &YantrikDB) {
    let _ = db.conn().execute(
        "CREATE TABLE IF NOT EXISTS mind_belief_tombstone_v2 (fingerprint TEXT PRIMARY KEY, preview TEXT NOT NULL, reason TEXT NOT NULL, ts_ms INTEGER NOT NULL)",
        [],
    );
    migrate_tombstones_from_v1(db);
    reredact_tombstone_previews(db);
}

/// E.TOMB1b: re-run the redactor over stored previews and rewrite any that still carry a secret.
///
/// The first redactor cut at the credential phrase, which left the value in place whenever the text
/// quoted it BEFORE naming it — twelve of forty-nine rows on staging. A fix that only applies to
/// future writes would leave those twelve exactly where they are, so the repair runs on every open
/// and is idempotent: a preview the redactor no longer changes is left alone.
fn reredact_tombstone_previews(db: &YantrikDB) {
    let conn = db.conn();
    let rows: Vec<(String, String)> = {
        let Ok(mut stmt) =
            conn.prepare("SELECT fingerprint, preview FROM mind_belief_tombstone_v2")
        else {
            return;
        };
        let Ok(mapped) = stmt.query_map([], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        }) else {
            return;
        };
        mapped.filter_map(|r| r.ok()).collect()
    };
    for (fingerprint, preview) in rows {
        let safe = mind_types::ledger_safe(&preview);
        if safe != preview {
            let _ = conn.execute(
                "UPDATE mind_belief_tombstone_v2 SET preview = ?1 WHERE fingerprint = ?2",
                rusqlite::params![safe, fingerprint],
            );
        }
    }
}

/// A stable key for a proposition that is not the proposition.
///
/// E.TOMB1: the ledger needs to recognise a repeat deletion without KEEPING what was deleted.
fn tombstone_fingerprint(proposition: &str) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(proposition.as_bytes());
    format!("{:x}", hasher.finalize())
}

/// E.TOMB1, K19: v1 used `proposition TEXT PRIMARY KEY`, so every forgotten belief left its full
/// text in the deletion ledger. Purging 46 beliefs that carried a household safe code therefore
/// wrote 46 fresh copies of that code into the very table whose job was to record its removal.
/// Migrating is not optional — leaving v1 in place leaves those copies exactly where they are.
fn migrate_tombstones_from_v1(db: &YantrikDB) {
    let conn = db.conn();
    let present = conn
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type='table' AND name='mind_belief_tombstone'",
            [],
            |_| Ok(true),
        )
        .unwrap_or(false);
    if !present {
        return;
    }
    let rows: Vec<(String, String, i64)> = {
        let Ok(mut stmt) =
            conn.prepare("SELECT proposition, reason, ts_ms FROM mind_belief_tombstone")
        else {
            return;
        };
        let Ok(mapped) = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
            ))
        }) else {
            return;
        };
        mapped.filter_map(|r| r.ok()).collect()
    };
    for (proposition, reason, ts) in rows {
        let _ = conn.execute(
            "INSERT OR IGNORE INTO mind_belief_tombstone_v2 (fingerprint, preview, reason, ts_ms) \
             VALUES (?1, ?2, ?3, ?4)",
            rusqlite::params![
                tombstone_fingerprint(&proposition),
                mind_types::ledger_safe(&proposition),
                reason,
                ts
            ],
        );
    }
    // The old table IS the leak; rewriting into v2 and leaving it would fix nothing.
    let _ = conn.execute("DROP TABLE mind_belief_tombstone", []);
}

fn record_tombstone(
    db: &YantrikDB,
    proposition: &str,
    reason: &str,
) -> std::result::Result<(), String> {
    let ts = (now_secs() * 1000.0) as i64;
    // E.TOMB1: the key is a fingerprint and the stored text is redacted. A deletion ledger that
    // keeps what it deleted is a contradiction, and this one kept a household safe code 46 times.
    db.conn()
        .execute(
            "INSERT INTO mind_belief_tombstone_v2 (fingerprint, preview, reason, ts_ms) VALUES (?1, ?2, ?3, ?4) \
             ON CONFLICT(fingerprint) DO UPDATE SET reason=excluded.reason, ts_ms=excluded.ts_ms",
            rusqlite::params![
                tombstone_fingerprint(proposition),
                mind_types::ledger_safe(proposition),
                reason,
                ts
            ],
        )
        .map(|_| ())
        .map_err(|e| e.to_string())
}

fn list_tombstones(db: &YantrikDB) -> std::result::Result<Vec<(String, String, u64)>, String> {
    let conn = db.conn();
    let mut stmt = conn
        .prepare("SELECT preview, reason, ts_ms FROM mind_belief_tombstone_v2 ORDER BY ts_ms DESC")
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)? as u64,
            ))
        })
        .map_err(|e| e.to_string())?;
    Ok(rows.filter_map(|r| r.ok()).collect())
}

/// The per-read purpose lens (Purpose Gate v1): resolves each item's data OWNER
/// (from its scope tag — a fact that entered through X's private channel is X's)
/// and SENSITIVITY (explicit override row, else the deterministic classifier),
/// then asks the pure policy whether the declared purpose may hydrate it.
/// Grants can open the operator's background lanes; they never widen a
/// principal's viewing scope — the scope wall runs first and stays supreme.
struct PurposeLens {
    /// E.GRANT1: the classes a validated agent footing opens; empty otherwise.
    classes: Vec<mind_types::Sensitivity>,
    purpose: mind_types::Purpose,
    scopes: std::collections::HashMap<String, String>,
    sensitivity: std::collections::HashMap<String, String>,
    grants: Vec<mind_types::PurposeGrant>,
    now_ms: u64,
}

impl PurposeLens {
    fn allows(&self, proposition: &str) -> bool {
        let owner = mind_types::Subject::owner_of_scope_tag(
            self.scopes.get(proposition).map(|s| s.as_str()),
        );
        let sens = self.sensitivity.get(proposition).map_or_else(
            || mind_types::Sensitivity::classify(proposition),
            |s| mind_types::Sensitivity::parse(s),
        );
        // E.GRANT1: another mind is granted a class only by its own validated footing -- never by
        // the stored ledger (which `covers` also refuses for Agent, belt and braces).
        let granted = if self.purpose.activity == mind_types::Activity::Agent {
            self.classes.contains(&sens)
        } else {
            self.grants
                .iter()
                .any(|g| g.covers(&self.purpose, &owner, sens, self.now_ms))
        };
        mind_types::purpose_allows(&self.purpose, &owner, sens, granted)
    }
}

/// Per-belief monotonic evidence version — an optimistic-concurrency guard, keyed by the belief's
/// canonical proposition. A confidence write must carry a version STRICTLY GREATER than the one last
/// applied; anything ≤ it is an out-of-order or replayed evidence update and is dropped, so a stale
/// evidence packet can never silently overwrite a fresher confidence score. A belief with no row has
/// never taken a versioned write.
fn ensure_belief_evidence_version_table(db: &YantrikDB) {
    let _ = db.conn().execute(
        "CREATE TABLE IF NOT EXISTS mind_belief_evidence_version (proposition TEXT PRIMARY KEY, version INTEGER NOT NULL)",
        [],
    );
}

fn get_belief_evidence_version(db: &YantrikDB, proposition: &str) -> Option<u64> {
    let conn = db.conn();
    conn.query_row(
        "SELECT version FROM mind_belief_evidence_version WHERE proposition = ?1",
        [proposition],
        |r| r.get::<_, i64>(0),
    )
    .ok()
    .map(|v| v as u64)
}

fn set_belief_evidence_version(
    db: &YantrikDB,
    proposition: &str,
    version: u64,
) -> std::result::Result<(), String> {
    db.conn()
        .execute(
            "INSERT INTO mind_belief_evidence_version (proposition, version) VALUES (?1, ?2) \
             ON CONFLICT(proposition) DO UPDATE SET version=excluded.version",
            rusqlite::params![proposition, version as i64],
        )
        .map(|_| ())
        .map_err(|e| e.to_string())
}

fn list_goal_prefs(db: &YantrikDB, kind: &str) -> std::result::Result<Vec<MemoryItem>, String> {
    let kind_enum = if kind == "goal" {
        MemoryKind::Goal
    } else {
        MemoryKind::Preference
    };
    let conn = db.conn();
    let mut stmt = conn
        .prepare("SELECT id, text FROM mind_goals_prefs WHERE kind = ?1 ORDER BY id ASC")
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map([kind], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
        })
        .map_err(|e| e.to_string())?;
    Ok(rows
        .filter_map(|r| r.ok())
        .map(|(id, text)| MemoryItem {
            id: id.to_string(),
            kind: kind_enum,
            text,
            confidence: 1.0,
            certainty: 1.0,
            updated_ms: 0,
            noted_ms: None,
            evidence_count: 0,
        })
        .collect())
}

/// Retro-deduplication for the goals/prefs table: applies the same norm_prop + Jaccard logic as
/// the write path to EXISTING rows, removing any near-duplicates that were written before PR #19
/// added write-path dedup. Returns the count of rows deleted.
fn retro_dedup_goals_prefs(db: &YantrikDB) -> usize {
    let mut removed = 0usize;
    for kind in ["goal", "preference"] {
        let items = list_goal_prefs(db, kind).unwrap_or_default();
        // Walk items in insertion order (id ASC — the same order stored by list_goal_prefs).
        // Keep the first occurrence of each canonical / Jaccard-similar group; delete the rest.
        let mut survivors: Vec<MemoryItem> = Vec::new();
        for item in items {
            let canon = norm_prop(&item.text);
            let sig = task_word_set(&item.text);
            let is_dup = survivors.iter().any(|s| norm_prop(&s.text) == canon)
                || (sig.len() >= 2
                    && survivors
                        .iter()
                        .any(|s| jaccard(&task_word_set(&s.text), &sig) >= 0.6));
            if is_dup {
                if let Ok(id) = item.id.parse::<i64>() {
                    let _ = db
                        .conn()
                        .execute("DELETE FROM mind_goals_prefs WHERE id = ?1", [id]);
                    removed += 1;
                }
            } else {
                survivors.push(item);
            }
        }
    }
    removed
}

/// Retro-deduplication for beliefs: tombstones any CognitiveNode whose norm_prop(proposition)
/// collides with an earlier node, first folding the duplicate's accumulated log_odds into the
/// survivor as a single synthetic evidence event so no information is lost. Word-overlap dedup is
/// intentionally NOT applied — "Rust is 1.70" vs "Rust is 1.96" differ only in significant tokens
/// and must remain distinct contradicting nodes. Returns the count of nodes tombstoned.
fn retro_dedup_beliefs(db: &YantrikDB) -> usize {
    let beliefs = all_beliefs(db);
    let mut seen: HashMap<String, NodeId> = HashMap::new();
    let mut merged = 0usize;
    for node in &beliefs {
        let Some(prop) = node_prop(node) else {
            continue;
        };
        let canon = norm_prop(prop);
        if let Some(&survivor_id) = seen.get(&canon) {
            if let NodePayload::Belief(b) = &node.payload {
                // E.MEM3: a repeated hypothesis is not corroboration -- its weight is not added.
                if b.log_odds != 0.0 && !is_hypothesis(prop) {
                    // The copy goes, the time it was noted stays with the one that is kept.
                    let noted = noted_ms(node).map(|ms| ms as f64 / 1000.0);
                    let ev = YEvidence {
                        target_belief: survivor_id,
                        weight: b.log_odds,
                        source: if noted.is_some() { "merged-copy" } else { "retro-dedup" }.to_string(),
                        provenance: prov("system"),
                        propagate: false,
                        timestamp: noted.unwrap_or_else(now_secs),
                    };
                    let _ = db.assert_belief_evidence(&ev, &BeliefRevisionConfig::default());
                }
            }
            let _ = db.tombstone_cognitive_node(node.id);
            merged += 1;
        } else {
            seen.insert(canon, node.id);
        }
    }
    merged
}

/// E.MEM3: is this proposition one of the Mind's own hypotheses (the DMN's "(hypothesis) …")?
fn is_hypothesis(prop: &str) -> bool {
    prop.trim_start().to_lowercase().starts_with("(hypothesis)")
}

/// E.MEM3: what a hypothesis is ABOUT -- its names in order of appearance, the names fit to anchor
/// it, and its months (Nov -> november) and numbers.
#[derive(Debug, Default, Clone)]
pub(crate) struct HypothesisSubject {
    names: Vec<String>,
    anchors: Vec<String>,
    words: std::collections::HashSet<String>,
}

/// E.MEM3/E.MEM3b: read a hypothesis's subject. A month counts only when written as one
/// (capitalised), so the modal "may" is not May. A sentence-opening word ("Between", "Late",
/// "Crammed") is a name but not an anchor, unless it is a possessive ("Priya's").
pub(crate) fn hypothesis_subject(prop: &str) -> HypothesisSubject {
    const MONTHS: [&str; 12] = [
        "january", "february", "march", "april", "may", "june", "july", "august", "september", "october",
        "november", "december",
    ];
    const COMMON: [&str; 41] = [
        "the", "a", "an", "this", "that", "these", "those", "it", "its", "if", "when", "both", "one", "two",
        "three", "four", "five", "in", "on", "with", "and", "but", "is", "are", "why", "what", "how", "there",
        "their", "they", "hypothesis", "user", "i", "my", "your", "you", "all", "each", "maybe", "perhaps", "so",
    ];
    let body = prop.trim_start();
    let body = if body.to_lowercase().starts_with("(hypothesis)") { &body["(hypothesis)".len()..] } else { body };
    let mut out = HypothesisSubject::default();
    let mut initial = true;
    let mut rest = body;
    while let Some(start) = rest.find(|c: char| c.is_alphanumeric() || matches!(c, '.' | '!' | '?')) {
        rest = &rest[start..];
        if rest.starts_with(['.', '!', '?']) {
            initial = true;
            rest = &rest[1..];
            continue;
        }
        let end = rest.find(|c: char| !c.is_alphanumeric()).unwrap_or(rest.len());
        let (tok, after) = rest.split_at(end);
        rest = after;
        let was_initial = std::mem::replace(&mut initial, false);
        if tok.chars().count() < 2 {
            continue;
        }
        let low = tok.to_lowercase();
        let capital = tok.chars().next().is_some_and(char::is_uppercase);
        if let Some(m) = MONTHS.iter().find(|m| low == **m || (low.len() == 3 && m.starts_with(low.as_str()))) {
            if capital {
                out.words.insert(m.to_string());
            }
        } else if tok.chars().all(|c| c.is_ascii_digit()) {
            out.words.insert(low);
        } else if capital && !COMMON.contains(&low.as_str()) {
            let possessive = after.starts_with("'s") || after.starts_with("\u{2019}s");
            if !out.names.contains(&low) {
                out.names.push(low.clone());
            }
            if (!was_initial || possessive) && !out.anchors.contains(&low) {
                out.anchors.push(low.clone());
            }
            out.words.insert(low);
        }
    }
    out.anchors.truncate(2);
    out
}

/// E.MEM3b: are two hypotheses one claim? They share two subject words, AND each one's anchors
/// (its first two names) are among the other's names -- so "Meera + Tanvi, 2 and 6 Dec" is not
/// "Priya + Arun + Meera within five weeks" for sharing Meera and December. Two hunches with no
/// names match only on a shared day number; one with names never matches one without.
pub(crate) fn same_hypothesis(a: &HypothesisSubject, b: &HypothesisSubject) -> bool {
    if a.words.intersection(&b.words).count() < 2 {
        return false;
    }
    match (a.anchors.is_empty(), b.anchors.is_empty()) {
        (true, true) => a.words.intersection(&b.words).any(|w| w.chars().all(|c| c.is_ascii_digit())),
        (false, false) => {
            a.anchors.iter().all(|n| b.names.contains(n)) && b.anchors.iter().all(|n| a.names.contains(n))
        }
        _ => false,
    }
}

/// E.MEM3: the hypotheses the store holds, oldest first, with their subjects. Never a belief the
/// person told: user assertions are not merged into, or by, a hypothesis.
fn hypothesis_nodes(db: &YantrikDB) -> Vec<(CognitiveNode, HypothesisSubject)> {
    let mut hyps: Vec<(CognitiveNode, HypothesisSubject)> = all_beliefs(db)
        .into_iter()
        .filter(|n| n.attrs.provenance != Provenance::Told)
        .filter_map(|n| {
            let prop = node_prop(&n)?.to_string();
            is_hypothesis(&prop).then(|| (n, hypothesis_subject(&prop)))
        })
        .collect();
    hyps.sort_by_key(|(n, _)| n.attrs.last_updated_ms);
    hyps
}

/// E.MEM3: does the store already hold this hypothesis, worded differently (`same_hypothesis`)?
fn hypothesis_held_db(db: &YantrikDB, text: &str) -> bool {
    let want = hypothesis_subject(text);
    hypothesis_nodes(db).iter().any(|(_, s)| same_hypothesis(s, &want))
}

/// E.MEM3: collapse each cluster of same-subject hypotheses into its OLDEST member. The rest are
/// tombstoned, so no read sees them, and NO weight moves to the survivor -- ten copies of one
/// unsupported claim remain one unsupported claim. The survivor keeps a zero-weight evidence link
/// per merged member, so the merge has its trail. Returns how many were merged.
fn consolidate_hypotheses_db(db: &YantrikDB) -> usize {
    let mut survivors: Vec<(NodeId, HypothesisSubject)> = Vec::new();
    let mut merged = 0usize;
    for (node, subject) in hypothesis_nodes(db) {
        if let Some((survivor, _)) = survivors.iter().find(|(_, s)| same_hypothesis(s, &subject)) {
            let link = YEvidence {
                target_belief: *survivor,
                weight: 0.0,
                source: format!("consolidated-from:{}", node_prop(&node).unwrap_or("").chars().take(80).collect::<String>()),
                provenance: prov("system"),
                propagate: false,
                timestamp: now_secs(),
            };
            let _ = db.assert_belief_evidence(&link, &BeliefRevisionConfig::default());
            let _ = db.tombstone_cognitive_node(node.id);
            merged += 1;
        } else {
            survivors.push((node.id, subject));
        }
    }
    merged
}

/// Run retro-dedup over both the belief graph and the goals/prefs table. Safe to call on any live
/// DB — idempotent; a second pass on an already-clean store is always a no-op. Returns
/// `(beliefs_tombstoned, goals_prefs_deleted)`.
fn retro_dedup_store(db: &YantrikDB) -> (usize, usize) {
    (retro_dedup_beliefs(db), retro_dedup_goals_prefs(db))
}

fn ensure_tensions_table(db: &YantrikDB) {
    let _ = db.conn().execute(
        "CREATE TABLE IF NOT EXISTS mind_tensions \
         (id INTEGER PRIMARY KEY AUTOINCREMENT, kind TEXT NOT NULL, pressure REAL NOT NULL, \
          about TEXT NOT NULL, created_ms INTEGER NOT NULL, status TEXT NOT NULL DEFAULT 'open')",
        [],
    );
}

/// The identity of a contradiction, independent of how it was spelled.
///
/// Deduping on the raw `about` string looked right and was not: ONE contradiction reaches this
/// function under several different strings, so every variant inserted its own row. Measured live —
/// a single dead fact ("Alexis owns a Harborton watch intended as a gift") held **54 rows covering
/// 12 real pairs**, and across the whole table 55% of conflict rows were duplicates.
///
/// Three things varied while the meaning did not:
///   * **Two writers, two formats.** The assert-belief path emits `conflict: A vs B` (32 of the 54)
///     and the DMN reconciliation path emits `"A" vs "B"` (the other 22). Neither knew about the
///     other, so an exact-string match could never collapse them.
///   * **Both directions.** `A vs B` and `B vs A` are the same contradiction; 24 of 24 ordered
///     variants had their mirror stored as a separate row.
///   * **Punctuation.** `example.com` and `example.com.` are the same claim to a reader and two
///     different strings to SQLite.
///
/// So the key strips the format prefix and quotes, lowercases, drops non-alphanumerics, and SORTS
/// the two sides — making it a property of the pair rather than of the sentence that carried it.
/// Non-conflict tensions (urges, which have no `vs`) fall through to their normalised text, which
/// preserves the original accrue-don't-flood behaviour for them.
pub fn tension_key(about: &str) -> String {
    let s = about.strip_prefix("conflict:").unwrap_or(about).trim();
    let norm = |x: &str| -> String {
        x.trim()
            .trim_matches('"')
            .to_lowercase()
            .chars()
            .filter(|c| c.is_alphanumeric() || c.is_whitespace())
            .collect::<String>()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
    };
    match s.split_once(" vs ") {
        Some((a, b)) => {
            let (a, b) = (norm(a), norm(b));
            // Sorted, so direction cannot create a second row.
            if a <= b {
                format!("{a} vs {b}")
            } else {
                format!("{b} vs {a}")
            }
        }
        None => norm(s),
    }
}

/// Record a tension, deduped on (kind, tension_key(about)) among OPEN rows so a recurring urge
/// accrues (keeps the max pressure + refreshes created_ms) rather than flooding the ledger.
fn record_tension_db(
    db: &YantrikDB,
    kind: &str,
    pressure: f64,
    about: &str,
    now_ms: i64,
) -> std::result::Result<(), String> {
    let conn = db.conn();
    let key = tension_key(about);
    // Compare on the KEY, not the stored string. Scanning open rows of this kind and normalising in
    // Rust keeps the matching logic in exactly one place — a SQL expression would have to reproduce
    // it and the two would drift.
    let existing: Option<(i64, f64)> = conn
        .prepare("SELECT id, pressure, about FROM mind_tensions WHERE kind=?1 AND status='open'")
        .and_then(|mut st| {
            let rows = st.query_map(rusqlite::params![kind], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, f64>(1)?,
                    r.get::<_, String>(2)?,
                ))
            })?;
            Ok(rows
                .flatten()
                .find(|(_, _, a)| tension_key(a) == key)
                .map(|(i, p, _)| (i, p)))
        })
        .unwrap_or(None);
    match existing {
        Some((id, prev)) => conn
            .execute(
                "UPDATE mind_tensions SET pressure=?1, created_ms=?2 WHERE id=?3",
                rusqlite::params![prev.max(pressure), now_ms, id],
            )
            .map(|_| ())
            .map_err(|e| e.to_string()),
        None => conn
            .execute(
                "INSERT INTO mind_tensions (kind, pressure, about, created_ms, status) VALUES (?1,?2,?3,?4,'open')",
                rusqlite::params![kind, pressure, about, now_ms],
            )
            .map(|_| ())
            .map_err(|e| e.to_string()),
    }
}

/// Half-life (days) of a tension's URGENCY. An urge nobody acted on for a week is genuinely less
/// pressing than a fresh one of equal nominal pressure — and, critically, decay is what stops a
/// fixed-pressure class from owning the digest forever (see `open_tensions_db`).
pub const TENSION_HALF_LIFE_DAYS: f64 = 7.0;

/// Effective urgency = nominal pressure decayed by age. Pure so the ranking is testable.
pub fn effective_pressure(pressure: f64, age_ms: i64) -> f64 {
    let days = (age_ms.max(0) as f64) / 86_400_000.0;
    pressure * 0.5f64.powf(days / TENSION_HALF_LIFE_DAYS)
}

/// The open tensions the proactive drive may surface, ranked by AGE-DECAYED pressure.
///
/// The previous ordering (`pressure DESC, created_ms DESC`) starved the drive dead. Measured on the
/// live box 2026-07-25: 2,602 open tensions, 17 discharged EVER (0.6%), and all 12 digest slots
/// permanently held by `operational` self-build alarms at a fixed 0.85 — so 2,257 curiosity urges
/// (0.4) and 329 contradictions were structurally unreachable, some for a month. With a fixed
/// pressure per class, the highest class wins forever and the newest-first tiebreak means an item
/// that loses once can never win later: not a backlog, a graveyard.
///
/// Decaying by age makes the ranking a genuine competition again — a stale 0.85 alarm falls below a
/// fresh 0.4 curiosity after ~two half-lives — and pairs with `expire_stale_tensions_db` to keep the
/// live set bounded. Candidates are drawn by recency, then re-ranked, so the scan stays cheap.
fn open_tensions_db(
    db: &YantrikDB,
    limit: usize,
) -> std::result::Result<Vec<mind_types::Tension>, String> {
    const CANDIDATES: i64 = 500;
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    let conn = db.conn();
    let mut stmt = conn
        .prepare("SELECT id, kind, pressure, about, created_ms FROM mind_tensions WHERE status='open' ORDER BY created_ms DESC LIMIT ?1")
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map([CANDIDATES], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, f64>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, i64>(4)?,
            ))
        })
        .map_err(|e| e.to_string())?;
    let mut all: Vec<(f64, mind_types::Tension)> = rows
        .filter_map(|r| r.ok())
        .map(|(id, kind, pressure, about, created_ms)| {
            let eff = effective_pressure(pressure, now_ms - created_ms);
            (
                eff,
                mind_types::Tension {
                    id: id.to_string(),
                    kind: mind_types::TensionKind::parse(&kind),
                    pressure,
                    about,
                    created_ms: created_ms as u64,
                    status: "open".into(),
                },
            )
        })
        .collect();
    all.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
    Ok(all.into_iter().take(limit).map(|(_, t)| t).collect())
}

/// Bound the tension ledger: an OPEN urge older than its kind's shelf life is closed as `expired`.
///
/// Without this the table only grows (measured: ~90 new curiosity urges/day, 4 weeks, 0.6% ever
/// discharged). Contradictions get a much longer life than curiosity because unresolved contradictory
/// beliefs are real epistemic debt the mind should keep chewing on; a hunch nobody pursued in two
/// weeks is noise. Expiry is a distinct status from `discharged` so "we surfaced it" and "it aged
/// out unseen" stay distinguishable in the record.
fn expire_stale_tensions_db(
    db: &YantrikDB,
    now_ms: i64,
    curiosity_days: i64,
    other_days: i64,
) -> std::result::Result<usize, String> {
    let cur_cut = now_ms - curiosity_days * 86_400_000;
    let oth_cut = now_ms - other_days * 86_400_000;
    let n = db
        .conn()
        .execute(
            "UPDATE mind_tensions SET status='expired' WHERE status='open' AND \
             ((kind='curiosity' AND created_ms < ?1) OR (kind<>'curiosity' AND created_ms < ?2))",
            [cur_cut, oth_cut],
        )
        .map_err(|e| e.to_string())?;
    Ok(n)
}

fn discharge_tension_db(db: &YantrikDB, id: &str) -> std::result::Result<bool, String> {
    let n = db
        .conn()
        .execute(
            "UPDATE mind_tensions SET status='discharged' WHERE id=?1 AND status='open'",
            [id],
        )
        .map_err(|e| e.to_string())?;
    Ok(n > 0)
}

/// Engine demand for a topic: aggregate confidence-deficit of beliefs whose text overlaps with the
/// `about` string. Uses the same word-match logic as BeliefsMatching (words ≥4 chars, case-insensitive,
/// matched at word-start). Result is normalised to [0,1] via sum/(1+sum) so it saturates smoothly.
fn recall_demand_for_db(db: &YantrikDB, about: &str) -> f64 {
    let words: Vec<String> = about
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| w.len() >= 4)
        .map(|w| w.to_lowercase())
        .collect();
    if words.is_empty() {
        return 0.0;
    }
    let uncertainty_sum: f64 = all_beliefs(db)
        .iter()
        .filter_map(|n| {
            let stmt = node_prop(n)?.to_lowercase();
            let toks: Vec<&str> = stmt.split(|c: char| !c.is_alphanumeric()).collect();
            if words
                .iter()
                .any(|w| toks.iter().any(|x| x.starts_with(w.as_str())))
            {
                Some(1.0_f64 - n.attrs.confidence.clamp(0.0, 1.0))
            } else {
                None
            }
        })
        .sum();
    uncertainty_sum / (1.0 + uncertainty_sum)
}

fn skill_row(r: &rusqlite::Row) -> rusqlite::Result<Skill> {
    let tags_json: String = r.get(4)?;
    Ok(Skill {
        name: r.get(0)?,
        lang: r.get(1)?,
        code: r.get(2)?,
        summary: r.get(3)?,
        tags: serde_json::from_str(&tags_json).unwrap_or_default(),
        status: r.get(5)?,
        runs: r.get::<_, i64>(6)? as u64,
        successes: r.get::<_, i64>(7)? as u64,
        graded: r.get::<_, i64>(9)? as u64,
        judged_ok: r.get::<_, i64>(10)? as u64,
        created_ms: r.get::<_, i64>(8)? as u64,
    })
}

fn save_skill(db: &YantrikDB, s: &Skill) -> std::result::Result<(), String> {
    // The write-gate applies to skill CODE too — no hardcoded secrets bank into the library.
    gate_write(&s.code)?;
    let tags = serde_json::to_string(&s.tags).unwrap_or_else(|_| "[]".into());
    db.conn()
        .execute(
            // The ledger columns are set on INSERT and deliberately NOT touched by the conflict
            // update: re-saving a skill must not reset its track record.
            "INSERT INTO mind_skills (name,lang,code,summary,tags,status,runs,successes,created_ms,graded,judged_ok) \
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11) \
             ON CONFLICT(name) DO UPDATE SET lang=?2,code=?3,summary=?4,tags=?5,status=?6",
            rusqlite::params![s.name, s.lang, s.code, s.summary, tags, s.status, s.runs as i64, s.successes as i64, s.created_ms as i64, s.graded as i64, s.judged_ok as i64],
        )
        .map(|_| ())
        .map_err(|e| e.to_string())
}

fn get_skill(db: &YantrikDB, name: &str) -> std::result::Result<Option<Skill>, String> {
    db.conn()
        .query_row("SELECT name,lang,code,summary,tags,status,runs,successes,created_ms,graded,judged_ok FROM mind_skills WHERE name=?1", [name], skill_row)
        .optional()
        .map_err(|e| e.to_string())
}

fn list_skills(db: &YantrikDB) -> std::result::Result<Vec<Skill>, String> {
    let conn = db.conn();
    let mut stmt = conn
        .prepare("SELECT name,lang,code,summary,tags,status,runs,successes,created_ms,graded,judged_ok FROM mind_skills ORDER BY created_ms DESC")
        .map_err(|e| e.to_string())?;
    let rows = stmt.query_map([], skill_row).map_err(|e| e.to_string())?;
    Ok(rows.filter_map(|r| r.ok()).collect())
}

fn recall_skills(
    db: &YantrikDB,
    query: &str,
    limit: usize,
) -> std::result::Result<Vec<Skill>, String> {
    // Quarantined skills are never recalled.
    let skills: Vec<Skill> = list_skills(db)?
        .into_iter()
        .filter(|s| s.status != "quarantined")
        .collect();

    // SEMANTIC when an embedder is attached (the engine bundles one) — the earned upgrade now that the
    // moat embeds. Rank by cosine of the query vs each skill's "name. summary. tags", blended with a
    // small reliability prior so a proven skill edges out an equally-relevant flaky one. A similarity
    // floor keeps "no matching skill" first-class (don't surface an unrelated skill). Falls back to
    // substring overlap on no-embedder builds.
    if db.has_embedder() {
        if let Ok(q) = db.embed(query) {
            let mut scored: Vec<(f64, f64, Skill)> = skills
                .into_iter()
                .map(|s| {
                    let text = format!("{}. {}. {}", s.name, s.summary, s.tags.join(" "));
                    let sim = db.embed(&text).ok().map_or(0.0, |v| cosine(&q, &v));
                    // The optimism prior, named. An untested skill keeps its nudge and gets tried.
                    (sim + 0.1 * s.rank_score(), sim, s)
                })
                .collect();
            scored.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
            return Ok(scored
                .into_iter()
                .filter(|(_, sim, _)| *sim >= 0.30)
                .take(limit)
                .map(|(_, _, s)| s)
                .collect());
        }
    }

    let q = query.to_lowercase();
    let words: Vec<&str> = q.split_whitespace().filter(|w| w.len() >= 3).collect();
    let mut scored: Vec<(i32, Skill)> = skills
        .into_iter()
        .map(|s| {
            let hay = format!("{} {} {}", s.name, s.summary, s.tags.join(" ")).to_lowercase();
            let score = words.iter().filter(|w| hay.contains(**w)).count() as i32;
            (score, s)
        })
        .filter(|(score, _)| *score > 0)
        .collect();
    scored.sort_by(|a, b| b.0.cmp(&a.0));
    Ok(scored.into_iter().take(limit).map(|(_, s)| s).collect())
}

fn record_skill_outcome(
    db: &YantrikDB,
    name: &str,
    outcome: mind_types::SkillOutcome,
) -> std::result::Result<(), String> {
    let conn = db.conn();
    // Three counters for three questions. `runs` is every attempt; `executor_ok` is how often the
    // RUNNER got through; `graded` is how often anybody judged the deliverable, and it is the only
    // honest denominator for `successes` (E.P5b).
    // `successes` is NOT written any more: it is the frozen pre-split column. The numerator is
    // `judged_ok`, which only ever counts runs somebody judged (E.P5c).
    conn.execute(
        "UPDATE mind_skills SET runs = runs + 1, executor_ok = executor_ok + ?2, \
         graded = graded + ?3, judged_ok = judged_ok + ?4 WHERE name = ?1",
        rusqlite::params![
            name,
            i64::from(outcome.executor_ok),
            i64::from(outcome.is_graded()),
            i64::from(outcome.is_task_success()),
        ],
    )
    .map_err(|e| e.to_string())?;
    // Auto-quarantine a flaky skill. The rule USED TO LIVE HERE, as an SQL predicate
    // (`runs>=4 AND (successes*2) < runs`) — a policy in a second language, which is a policy that
    // can drift from the Rust copies of it, and this one already had. Read the counts back and ask
    // the one verdict function (E.P5a).
    //
    // Over GRADED runs, not attempts. Judging on attempts would quarantine every document after
    // four runs, because a document nobody assessed contributes an attempt and no success — it
    // would read as four straight failures when nothing had failed at all (E.P5b).
    let (graded, judged_ok): (i64, i64) = conn
        .query_row(
            "SELECT graded, judged_ok FROM mind_skills WHERE name = ?1",
            [name],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .map_err(|e| e.to_string())?;
    // Status FOLLOWS the verdict rather than latching. Quarantine used to be one-way, which meant a
    // skill could be condemned and then had no route to gather the evidence that would clear it
    // (E.P7). `Candidate` and `Untested` leave status alone: neither is grounds to promote or demote.
    use mind_types::reliability::Verdict;
    let verdict =
        mind_types::reliability::Reliability::new(graded.max(0) as u32, judged_ok.max(0) as u32)
            .verdict();
    match verdict {
        Verdict::Discredited => {
            conn.execute(
                "UPDATE mind_skills SET status='quarantined' WHERE name=?1",
                [name],
            )
            .map_err(|e| e.to_string())?;
        }
        Verdict::Active => {
            conn.execute(
                "UPDATE mind_skills SET status='active' WHERE name=?1 AND status='quarantined'",
                [name],
            )
            .map_err(|e| e.to_string())?;
        }
        Verdict::Candidate | Verdict::Untested => {}
    }
    Ok(())
}

fn append_message(
    db: &YantrikDB,
    role: &str,
    text: &str,
    scope: &str,
) -> std::result::Result<(), String> {
    db.conn()
        .execute(
            "INSERT INTO mind_transcript (role, text, ts, scope) VALUES (?1, ?2, ?3, ?4)",
            rusqlite::params![role, text, now_secs(), scope],
        )
        .map(|_| ())
        .map_err(|e| e.to_string())
}

fn recent_messages(
    db: &YantrikDB,
    limit: usize,
    viewer: Option<&str>,
) -> std::result::Result<Vec<(String, String)>, String> {
    // 0.9.0's `conn()` returns a temporary guard (was `&Connection`); bind it so the prepared
    // statement doesn't outlive a dropped temporary. When a `viewer` tag is given, read-ISOLATE the
    // transcript to shared lines + that viewer's own private lines (group-chat privacy).
    let conn = db.conn();
    let mut v: Vec<(String, String)> = match viewer {
        Some(tag) => {
            let mut stmt = conn
                // E.NET1j (L3): a shared break (written before E.NET1i stopped it) cuts no one's window.
                .prepare("SELECT role, text FROM mind_transcript WHERE (scope='shared' OR scope=?1) AND NOT (role='break' AND scope='shared') ORDER BY id DESC LIMIT ?2")
                .map_err(|e| e.to_string())?;
            let rows = stmt
                .query_map(rusqlite::params![tag, limit as i64], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                })
                .map_err(|e| e.to_string())?;
            rows.filter_map(|r| r.ok()).collect()
        }
        None => {
            let mut stmt = conn
                .prepare("SELECT role, text FROM mind_transcript ORDER BY id DESC LIMIT ?1")
                .map_err(|e| e.to_string())?;
            let rows = stmt
                .query_map([limit as i64], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                })
                .map_err(|e| e.to_string())?;
            rows.filter_map(|r| r.ok()).collect()
        }
    };
    // A CONTEXT BREAK ends the conversational window: everything before the newest break row is
    // invisible to prompt assembly and to the restored chat pane, while memory and consolidation
    // (which read by id, not through here) keep the full record. The scan is newest-first, so
    // truncate at the FIRST break met and drop the marker itself — it is punctuation, not content.
    if let Some(pos) = v.iter().position(|(role, _)| role == "break") {
        v.truncate(pos);
    }
    v.reverse(); // newest-first SQL -> chronological for the prompt
    Ok(v)
}

fn user_turn_times(db: &YantrikDB, since_ms: i64) -> std::result::Result<Vec<i64>, String> {
    let conn = db.conn();
    let mut stmt = conn
        .prepare("SELECT CAST(ts * 1000 AS INTEGER) FROM mind_transcript WHERE role = 'user' AND ts * 1000 >= ?1 ORDER BY ts ASC")
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map(rusqlite::params![since_ms], |r| r.get::<_, i64>(0))
        .map_err(|e| e.to_string())?;
    Ok(rows.filter_map(|r| r.ok()).collect())
}

/// E.NET1i: `messages_since`, only the rows `viewer` (a scope tag) may see -- its own and shared.
fn messages_since_visible(
    db: &YantrikDB,
    after_id: i64,
    limit: usize,
    viewer: &str,
) -> std::result::Result<Vec<(i64, String, String)>, String> {
    let conn = db.conn();
    let mut stmt = conn
        .prepare("SELECT id, role, text FROM mind_transcript WHERE id > ?1 AND (scope='shared' OR scope=?2) AND NOT (role='break' AND scope='shared') ORDER BY id ASC LIMIT ?3")
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map(rusqlite::params![after_id, viewer, limit as i64], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?))
        })
        .map_err(|e| e.to_string())?;
    rows.collect::<rusqlite::Result<Vec<_>>>().map_err(|e| e.to_string())
}

fn messages_since(
    db: &YantrikDB,
    after_id: i64,
    limit: usize,
) -> std::result::Result<Vec<(i64, String, String)>, String> {
    let conn = db.conn();
    let mut stmt = conn
        .prepare(
            "SELECT id, role, text FROM mind_transcript WHERE id > ?1 ORDER BY id ASC LIMIT ?2",
        )
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map(rusqlite::params![after_id, limit as i64], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        })
        .map_err(|e| e.to_string())?;
    rows.collect::<rusqlite::Result<Vec<_>>>()
        .map_err(|e| e.to_string())
}

fn memory_curation_baseline(
    db: &YantrikDB,
    cursor_id: i64,
    next_batch_limit: usize,
) -> std::result::Result<mind_types::MemoryCurationBaseline, String> {
    let conn = db.conn();
    let latest_id = conn
        .query_row(
            "SELECT COALESCE(MAX(id), 0) FROM mind_transcript",
            [],
            |r| r.get(0),
        )
        .map_err(|e| e.to_string())?;
    let (pending, oldest_pending_ms, newest_pending_ms): (i64, Option<i64>, Option<i64>) = conn
        .query_row(
            "SELECT COUNT(*), CAST(MIN(ts) * 1000 AS INTEGER), CAST(MAX(ts) * 1000 AS INTEGER) \
             FROM mind_transcript WHERE id > ?1",
            [cursor_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .map_err(|e| e.to_string())?;
    let mut stmt = conn
        .prepare(
            "SELECT scope, COUNT(*), CAST(MIN(ts) * 1000 AS INTEGER) \
             FROM mind_transcript WHERE id > ?1 GROUP BY scope \
             ORDER BY MIN(ts) ASC, scope ASC",
        )
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map([cursor_id], |r| {
            Ok(mind_types::NamespaceBacklog {
                namespace: r.get(0)?,
                pending: r.get::<_, i64>(1)?.max(0) as usize,
                oldest_pending_ms: r.get(2)?,
            })
        })
        .map_err(|e| e.to_string())?;
    let namespaces = rows
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(|e| e.to_string())?;
    let mut next_stmt = conn
        .prepare(
            "SELECT scope, COUNT(*), CAST(MIN(ts) * 1000 AS INTEGER) FROM (\
                 SELECT scope, ts FROM mind_transcript WHERE id > ?1 ORDER BY id ASC LIMIT ?2\
             ) GROUP BY scope ORDER BY MIN(ts) ASC, scope ASC",
        )
        .map_err(|e| e.to_string())?;
    let sql_limit = next_batch_limit.min(i64::MAX as usize) as i64;
    let next_rows = next_stmt
        .query_map(rusqlite::params![cursor_id, sql_limit], |r| {
            Ok(mind_types::NamespaceBacklog {
                namespace: r.get(0)?,
                pending: r.get::<_, i64>(1)?.max(0) as usize,
                oldest_pending_ms: r.get(2)?,
            })
        })
        .map_err(|e| e.to_string())?;
    let next_batch_namespaces = next_rows
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(|e| e.to_string())?;
    Ok(mind_types::MemoryCurationBaseline {
        substrate: "Mind/YantrikDB mind_transcript".into(),
        cursor_id,
        latest_id,
        pending: pending.max(0) as usize,
        oldest_pending_ms,
        newest_pending_ms,
        namespaces,
        next_batch_limit,
        next_batch_namespaces,
    })
}

fn relate(
    db: &YantrikDB,
    src: &str,
    dst: &str,
    rel: &str,
    weight: f64,
) -> std::result::Result<(), String> {
    let a = find_belief(db, src).ok_or_else(|| format!("no belief: {src}"))?;
    let b = find_belief(db, dst).ok_or_else(|| format!("no belief: {dst}"))?;
    let edge = CognitiveEdge::new(a.id, b.id, edge_kind(rel), weight);
    db.persist_cognitive_edge(&edge).map_err(|e| e.to_string())
}

// ── the actor + handle ───────────────────────────────────────────────────────

/// Backlog gauge for the single command queue: current depth (queued + running) and the
/// high-water mark since spawn. The hwm is the tripwire that says "something outran the actor"
/// without needing to catch it in the act — the signal that would justify splitting a heavy
/// command off-thread per the scheduling doctrine at the top of this file.
#[derive(Default)]
struct BacklogGauge {
    depth: std::sync::atomic::AtomicUsize,
    high_water: std::sync::atomic::AtomicUsize,
}

impl BacklogGauge {
    fn on_send(&self) {
        let d = self.depth.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
        self.high_water
            .fetch_max(d, std::sync::atomic::Ordering::SeqCst);
    }
    fn on_done(&self) {
        self.depth.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
    fn snapshot(&self) -> (usize, usize) {
        use std::sync::atomic::Ordering::SeqCst;
        (self.depth.load(SeqCst), self.high_water.load(SeqCst))
    }
}

/// Public snapshot of the actor's queue state, for operator surfaces and tests.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct BacklogDepth {
    pub queued_or_running: usize,
    /// Worst backlog since spawn — the number that says "consolidation outran the actor".
    pub high_water: usize,
}

#[derive(Clone)]
pub struct MemoryHandle {
    tx: mpsc::UnboundedSender<Cmd>,
    /// Where the store lives (":memory:" for scratch minds) — surfaced so wiring like the
    /// flight recorder can sit beside the same DB without re-reading env.
    db_path: String,
    gauge: std::sync::Arc<BacklogGauge>,
    /// ARCH-1 slice 2: every principal read is receipted into a hash-chained ledger.
    receipts: std::sync::Arc<receipts::ReadReceiptLedger>,
    /// Authorization state recorded at spawn time; checked by restricted operations.
    device_auth: DeviceAuthorization,
}

impl MemoryHandle {
    pub fn spawn(db_path: &str, dim: usize) -> Result<Self> {
        Self::spawn_for_device(db_path, dim, DeviceAuthorization::Authorized)
    }

    /// Open memory on behalf of a device-authenticated caller.
    pub fn spawn_for_device(
        db_path: &str,
        dim: usize,
        device_authorization: DeviceAuthorization,
    ) -> Result<Self> {
        if device_authorization == DeviceAuthorization::Unauthorized {
            return Err(AuthError::DeviceNotAuthorized.into());
        }

        let (tx, mut rx) = mpsc::unbounded_channel::<Cmd>();
        let gauge = std::sync::Arc::new(BacklogGauge::default());
        // The actor thread keeps its own gauge handle; the outer one goes on the returned Self.
        let thread_gauge = std::sync::Arc::clone(&gauge);
        let path = db_path.to_string();
        let (ready_tx, ready_rx) = std::sync::mpsc::channel::<std::result::Result<(), String>>();

        std::thread::Builder::new()
            .name("mind-memory".into())
            .spawn(move || {
                let gauge = thread_gauge;
                let db = match YantrikDB::new(&path, dim) {
                    Ok(d) => { let _ = ready_tx.send(Ok(())); std::sync::Arc::new(d) }
                    Err(e) => { let _ = ready_tx.send(Err(e.to_string())); return; }
                };
                // E.ENG1: the engine's background workers -- the materializers that drain the oplog
                // and the compactor that seals the in-memory delta tier into the cold index. Without
                // the compactor the delta tier fills at 256 writes and every later write is refused
                // as "ingest queue full" for the rest of the process's life: the Mac mini's import
                // wedged at write 257. Held for the thread's life; dropping the engine stops them.
                let _workers = yantrikdb_core::engine::materializer::spawn_all_workers(
                    &db,
                    yantrikdb_core::engine::materializer::recommended_worker_count(),
                );
                // yantrikdb 0.12: records longer than the embedder's input window used to be
                // embedded head-only — a long briefing was findable by its opening lines and
                // invisible from everything after (silent retrieval loss). The backfill chunks
                // pre-0.12 records; it is idempotent and skips already-chunked rows, so running it
                // at every boot costs one scan and converges to a no-op.
                match db.rechunk_long_records() {
                    Ok((0, _)) => {}
                    Ok((n, v)) => eprintln!("[memory] chunk backfill: {n} long record(s) → {v} chunk vector(s) now findable past their head"),
                    Err(e) => eprintln!("[memory] chunk backfill skipped: {e}"),
                }
                ensure_transcript_table(&db);
                ensure_skills_table(&db);
                ensure_pack_stats_table(&db);
                ensure_pack_leases_table(&db);
                ensure_goals_prefs_table(&db);
                ensure_tensions_table(&db);
                ensure_belief_scope_table(&db);
                ensure_belief_authors_table(&db);
                ensure_belief_evidence_version_table(&db);
                ensure_purpose_tables(&db);
                ensure_tombstone_table(&db);
                let mut alloc = db.load_node_id_allocator().unwrap_or_else(|_| NodeIdAllocator::new());
                let zero = vec![0.0f32; dim];
                let meta = serde_json::json!({});
                // Mounted-pack manifests, read from the pack files and cached by path. The engine's
                // `PackInfo` does not yet carry the signed retrieval settings or the digest
                // (substrate ask ARCH-6 §C.2.1, queued for core 0.18); until it does, the manifest is
                // the only place the floor lives. Cleared on every mount/unmount so a replaced file
                // is re-read rather than served stale.
                let mut pack_manifests: std::collections::HashMap<String, Option<ManifestView>> =
                    std::collections::HashMap::new();
                // The coverage router's state: where the library is, and each pack's coverage
                // phrases embedded once per content digest.
                let mut pack_library: Option<std::path::PathBuf> = default_pack_library(&path);
                // This actor's own orphan notes — never shared with another mind in the same process.
                let mut orphaned_mounts: OrphanedMounts = Default::default();
                let mut coverage_cache: std::collections::HashMap<String, Vec<Vec<f32>>> =
                    std::collections::HashMap::new();
                // LEASE RECONCILIATION, before a single command is served (Codex's review of P.4).
                // A restart drops every transient mount, so an active lease is owed its pack back;
                // a lease that expired while the mind was down must never be served; an interrupted
                // release must finish; and an artifact that changed under a lease must be
                // quarantined rather than silently re-granted. Nothing here is a fast path: it runs
                // once, on a table with at most `LEASE_CAP` rows.
                for line in reconcile_leases(&db, &mut pack_manifests, pack_library.as_deref(), now_ms_i64()).unwrap_or_default() {
                    eprintln!("{line}");
                }
                pack_manifests.clear();
                // THE PUMP: one FIFO, drained in arrival order. Causally transparent by
                // construction (see the scheduling doctrine at the top of this file for why
                // this stayed a single queue, and which escape hatch exists for heavy commands).
                while let Some(cmd) = rx.blocking_recv() {
                    match cmd {
                        Cmd::Record { text, reply } => {
                            let r = gate_write(&text).and_then(|_| {
                                record_memory(
                                    &db,
                                    RecordSpec {
                                        text: &text,
                                        zero: &zero,
                                        kind: "episodic",
                                        importance: 0.5,
                                        certainty: 0.8,
                                        source: "user",
                                        meta: &meta,
                                    },
                                )
                            });
                            let _ = reply.send(r);
                        }
                        Cmd::RecordMemory { spec, reply } => {
                            // Through the same secret scan as every other write this mind makes — the
                            // metadata too, since it is stored and handed back just like the text.
                            let r = record_memory_meta(&spec).and_then(|meta| {
                                gate_write(&spec.text)?;
                                gate_write(&meta.to_string())?;
                                if db.has_embedder() {
                                    db.record_text(
                                        &spec.text, &spec.memory_type, spec.importance, 0.0, 604_800.0,
                                        &meta, &spec.namespace, 0.8, &spec.domain, &spec.source, None,
                                    )
                                } else {
                                    db.record(
                                        &spec.text, &spec.memory_type, spec.importance, 0.0, 604_800.0,
                                        &meta, &zero, &spec.namespace, 0.8, &spec.domain, &spec.source, None,
                                    )
                                }
                                .map_err(|e| e.to_string())
                            });
                            let _ = reply.send(r);
                        }
                        Cmd::RecallMemories { query, top_k, namespace, reply } => {
                            let _ = reply.send(recall_memories(&db, &query, top_k, namespace.as_deref()));
                        }
                        Cmd::ForgetMemory { rid, reply } => {
                            let _ = reply.send(db.forget(&rid).map_err(|e| e.to_string()));
                        }
                        Cmd::EraseLiteral { needle, apply, reply } => {
                            let _ = reply.send(erase_literal_in(&db, &path, &needle, apply));
                        }
                        Cmd::RememberObservation { text, source, reply } => {
                            // Provenance-tagged, secret-scanned, low-certainty: an Observation, never a Belief.
                            let r = gate_write(&text).and_then(|_| {
                                let obs_meta = serde_json::json!({ "provenance": source, "observed_at": now_secs(), "kind": "observation" });
                                record_memory(
                                    &db,
                                    RecordSpec {
                                        text: &text,
                                        zero: &zero,
                                        kind: "episodic",
                                        importance: 0.4,
                                        certainty: 0.6,
                                        source: &source,
                                        meta: &obs_meta,
                                    },
                                )
                            });
                            let _ = reply.send(r);
                        }
                        Cmd::MemoryWrittenBy { rid, reply } => {
                            let r = db
                                .get(&rid)
                                .map(|o| {
                                    o.map(|m| {
                                        m.metadata
                                            .get(WRITTEN_BY_KEY)
                                            .and_then(|w| serde_json::from_value::<WrittenBy>(w.clone()).ok())
                                    })
                                })
                                .map_err(|e| e.to_string());
                            let _ = reply.send(r);
                        }
                        Cmd::GetText { rid, reply } => {
                            let r = db.get(&rid).map(|o| o.map(|m| m.text)).map_err(|e| e.to_string());
                            let _ = reply.send(r);
                        }
                        Cmd::AssertBelief { statement, signed_weight, source, provenance, evidence_version, scope, written_by, reply } => {
                            let before = evidence_version_of(&db, &statement);
                            let polarity = signed_weight.signum() as i64;
                            // E.EVID1: another mind saying the same thing again is not more evidence
                            // -- the belief comes back unchanged. Changing its mind still counts.
                            let repeated = written_by.as_ref().filter(|by| by.via == "mcp").and_then(|by| {
                                let node = find_belief(&db, &normalize_belief_text(&statement))?;
                                let canonical = node_prop(&node)?.to_string();
                                repeats_itself(&db, &canonical, by, polarity).then(|| to_belief_dto(&node))
                            });
                            if let Some(unchanged) = repeated {
                                let _ = reply.send(Ok(unchanged));
                                continue;
                            }
                            let result = match &scope {
                                Some(scope) => assert_belief_scoped(&db, &mut alloc, &statement, signed_weight, &source, &provenance, evidence_version, scope),
                                None => assert_belief(&db, &mut alloc, &statement, signed_weight, &source, &provenance, evidence_version),
                            };
                            // E.STAMP1: only evidence that was applied is stamped (a stale versioned
                            // update is dropped and returns Ok). A stamp that fails leaves the
                            // evidence unattributed -- which only ever takes rights away -- and says so.
                            if let Ok(b) = &result {
                                if get_belief_evidence_version(&db, &b.statement) != before {
                                    let by = written_by.unwrap_or_else(WrittenBy::this_mind);
                                    if let Err(e) = stamp_belief_author(&db, &b.statement, &by, polarity) {
                                        eprintln!("[memory] evidence on a belief left unattributed ({}/{}): {e}", by.mind, by.via);
                                    }
                                }
                            }
                            if result.is_ok() {
                                let now = std::time::SystemTime::now()
                                    .duration_since(std::time::UNIX_EPOCH)
                                    .map(|d| d.as_millis() as i64)
                                    .unwrap_or(0);
                                for c in detect_conflicts(&db) {
                                    let _ = record_tension_db(
                                        &db,
                                        "contradiction",
                                        c.severity.clamp(0.3, 1.0),
                                        &format!("conflict: {} vs {}", c.belief_a, c.belief_b),
                                        now,
                                    );
                                }
                            }
                            let _ = reply.send(result);
                        }
                        Cmd::RecallTyped { text, top_k, reply } => {
                            let _ = reply.send(Ok(recall_beliefs(&db, &text, top_k)));
                        }
                        Cmd::BeliefsMatching { needle, limit, reply } => {
                            // Classify each needle token: SHORT ALL-CAPS ACRONYMS (SDF, ML, API — the
                            // exact shape of work subjects) match WHOLE-WORD to avoid noise ("AI" inside
                            // "domain"); ordinary words (len>=4) keep substring match ("adopt"->"adoption").
                            // The old flat len>=4 gate silently dropped 3-char acronyms = the SDF bug.
                            let words: Vec<(String, bool)> = needle
                                .split(|c: char| !c.is_alphanumeric())
                                .filter_map(|w| {
                                    let acronym = (2..=3).contains(&w.len())
                                        && w.chars().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
                                        && w.chars().any(|c| c.is_ascii_uppercase());
                                    if acronym {
                                        Some((w.to_lowercase(), true))
                                    } else if w.len() >= 4 {
                                        Some((w.to_lowercase(), false))
                                    } else {
                                        None
                                    }
                                })
                                .collect();
                            // E.RECALL1 (541 A4: a fact told one turn earlier was cut from 20 storage-order
                            // matches on "when" and "Priya"): common words do not count, and the matches
                            // are RANKED -- by how many of the asked words they hold, then what the person
                            // told before the Mind's own inferences, then newest -- before the limit.
                            const COMMON: [&str; 31] = [
                                "when", "what", "where", "which", "with", "that", "this", "have", "from", "they",
                                "their", "them", "then", "than", "there", "about", "your", "user", "after", "before",
                                "were", "will", "would", "could", "should", "into", "does", "done", "been", "being",
                                "away",
                            ];
                            let words: Vec<(String, bool)> =
                                words.into_iter().filter(|(w, _)| !COMMON.contains(&w.as_str())).collect();
                            let hits: Vec<Belief> = if words.is_empty() {
                                Vec::new()
                            } else {
                                let mut scored: Vec<(usize, Belief)> = all_beliefs(&db)
                                    .iter()
                                    .map(to_belief_dto)
                                    .filter_map(|b| {
                                        let t = b.statement.to_lowercase();
                                        let toks: Vec<&str> =
                                            t.split(|c: char| !c.is_alphanumeric()).collect();
                                        let score = words
                                            .iter()
                                            .filter(|(w, whole)| {
                                                if *whole || w.len() <= 4 {
                                                    // short words whole-word: "rath" must not hit "RATHer"
                                                    toks.contains(&w.as_str())
                                                } else {
                                                    // longer words match at word START: "adopt"->"adoption",
                                                    // but never mid-word accidents.
                                                    toks.iter().any(|x| x.starts_with(w.as_str()))
                                                }
                                            })
                                            .count();
                                        (score > 0).then_some((score, b))
                                    })
                                    .collect();
                                let told = |b: &Belief| b.provenance.to_lowercase().starts_with("told");
                                scored.sort_by(|(sa, a), (sb, b)| {
                                    sb.cmp(sa).then(told(b).cmp(&told(a))).then(b.updated_ms.cmp(&a.updated_ms))
                                });
                                scored.into_iter().map(|(_, b)| b).take(limit.max(1)).collect()
                            };
                            let _ = reply.send(Ok(hits));
                        }
                        Cmd::Conflicts { reply } => {
                            let _ = reply.send(Ok(detect_conflicts(&db)));
                        }
                        Cmd::Explain { statement, reply } => {
                            let _ = reply.send(explain(&db, &statement));
                        }
                        Cmd::Relate { src, dst, rel, weight, reply } => {
                            let _ = reply.send(relate(&db, &src, &dst, &rel, weight));
                        }
                        Cmd::QuarantineRid { rid, reason, reply } => {
                            let _ = reply.send(quarantine_rid(&db, &rid, &reason));
                        }
                        Cmd::Forget { statement, reason, reply } => {
                            let r = match find_belief(&db, &statement) {
                                Some(n) => {
                                    let r = db.tombstone_cognitive_node(n.id).map_err(|e| e.to_string());
                                    if matches!(r, Ok(true)) {
                                        // The reason survives the row it marks — that is the point.
                                        let _ = record_tombstone(&db, &statement, reason.as_deref().unwrap_or("unspecified"));
                                    }
                                    r
                                }
                                None => Ok(false),
                            };
                            let _ = reply.send(r);
                        }
                        Cmd::Tombstones { reply } => {
                            let _ = reply.send(list_tombstones(&db));
                        }
                        Cmd::Export { reply } => {
                            let beliefs: Vec<Belief> = all_beliefs(&db).iter().map(to_belief_dto).collect();
                            let _ = reply.send(serde_json::to_string(&beliefs).map_err(|e| e.to_string()));
                        }
                        Cmd::SnapshotTo { dest, reply } => {
                            // Self-contained BY CONSTRUCTION: snapshot_db_to opens its OWN
                            // read-only connection and touches no actor state, so running it
                            // here would stall every lane behind a whole-file VACUUM (measured:
                            // a live read waited 65ms of a 70ms copy). Off-thread it goes; the
                            // actor keeps serving commands while the copy runs.
                            type SnapshotReply = tokio::sync::oneshot::Sender<std::result::Result<(), String>>;
                            let reply_cell: std::sync::Arc<std::sync::Mutex<Option<SnapshotReply>>> =
                                std::sync::Arc::new(std::sync::Mutex::new(Some(reply)));
                            let live = path.clone();
                            let dest2 = dest.clone();
                            let cell = std::sync::Arc::clone(&reply_cell);
                            let spawned = std::thread::Builder::new()
                                .name("mind-memory-snapshot".into())
                                .spawn(move || {
                                    if let Some(r) = cell.lock().unwrap().take() {
                                        let _ = r.send(snapshot_db_to(&live, &dest2));
                                    }
                                });
                            if spawned.is_err() {
                                // Thread spawn itself failed (process pathology): run inline
                                // rather than dropping the caller's reply.
                                if let Some(r) = reply_cell.lock().unwrap().take() {
                                    let _ = r.send(snapshot_db_to(&path, &dest));
                                }
                            }
                        }
                        Cmd::AddTask { description, priority, due_ms, reply } => {
                            let _ = reply.send(add_task(&db, &mut alloc, &description, &priority, due_ms));
                        }
                        Cmd::ListTasks { include_done, reply } => {
                            let tasks: Vec<Task> = all_task_nodes(&db)
                                .iter()
                                .filter_map(task_dto)
                                .filter(|t| include_done || t.is_open())
                                .collect();
                            let _ = reply.send(Ok(tasks));
                        }
                        Cmd::CompleteTask { id, reply } => {
                            let _ = reply.send(complete_task(&db, &id));
                        }
                        Cmd::AppendMessage { role, text, scope, reply } => {
                            let _ = reply.send(append_message(&db, &role, &text, &scope));
                        }
                        Cmd::SaveSkill { skill, reply } => {
                            let _ = reply.send(save_skill(&db, &skill));
                        }
                        Cmd::GetSkill { name, reply } => {
                            let _ = reply.send(get_skill(&db, &name));
                        }
                        Cmd::ListSkills { reply } => {
                            let _ = reply.send(list_skills(&db));
                        }
                        Cmd::RecallSkills { query, limit, reply } => {
                            let _ = reply.send(recall_skills(&db, &query, limit));
                        }
                        Cmd::RecordSkillOutcome { name, outcome, reply } => {
                            let _ = reply.send(record_skill_outcome(&db, &name, outcome));
                        }
                        Cmd::MountPack { path, reply } => {
                            // The engine REFUSES a pack built against a different embedder
                            // (PackEmbedderMismatch), because the query is encoded once and searched
                            // against both indexes — mounting across embedding spaces returns
                            // plausible-looking, meaningless results. That refusal is surfaced, never
                            // forced: `allow_unverified_embedder` is deliberately not exposed here.
                            pack_manifests.clear();
                            let _ = reply.send(
                                db.mount_pack(&path).map_err(|e| e.to_string()),
                            );
                        }
                        Cmd::InstallPack { path, reply } => {
                            pack_manifests.clear();
                            let _ = reply.send(
                                db.install_pack(&path).map_err(|e| e.to_string()),
                            );
                        }
                        Cmd::UnmountPack { id, reply } => {
                            pack_manifests.clear();
                            let _ = reply.send(
                                db.unmount_pack(&id).map(|_| ()).map_err(|e| e.to_string()),
                            );
                        }
                        Cmd::ListApproaches { limit, reply } => {
                            let _ = reply.send(list_approaches(&db, limit));
                        }
                        Cmd::UninstallPack { id, reply } => {
                            // The engine removes the durably-installed file AND unmounts; a plain
                            // unmount is process-local and the pack silently returns on restart —
                            // the A/B-contamination bug this verb exists to end.
                            pack_manifests.clear();
                            let _ = reply.send(db.uninstall_pack(&id).map_err(|e| e.to_string()));
                        }
                        Cmd::SealCraftPack { dest, name, version, texts, reply } => {
                            let _ = reply.send(seal_craft_pack(&db, &dest, &name, &version, &texts));
                        }
                        Cmd::MountedPacks { reply } => {
                            let _ = enforce_lease_visibility(&db, &mut pack_manifests, &mut orphaned_mounts, now_ms_i64());
                            let packs = db
                                .mounted_packs()
                                .into_iter()
                                .map(|p| {
                                    let m = cached_manifest(&mut pack_manifests, &p.path);
                                    mind_types::memory::PackBrief {
                                        id: p.pack_id,
                                        name: p.name,
                                        version: p.version,
                                        origin: p.origin,
                                        trust: format!("{:?}", p.trust),
                                        rows: p.rows as u64,
                                        namespace: p.namespace.clone(),
                                        // A file living in the engine's install dir comes back on
                                        // every open; anything else is this process's transient
                                        // mount. Compared as canonical PATHS, so a sibling
                                        // directory sharing a prefix is not mistaken for the
                                        // install dir (Codex's review of P.4a).
                                        installed: is_installed_path(&db, &p.path),
                                        content_digest: m.and_then(|m| m.content_digest.clone()),
                                        coverage: m.map(|m| m.coverage.clone()).unwrap_or_default(),
                                        recommended_top_k: m.and_then(|m| m.recommended_top_k),
                                        recommended_min_similarity: m.and_then(|m| m.recommended_min_similarity),
                                        signer: m.and_then(|m| m.publisher_pubkey.clone()),
                                    }
                                })
                                .collect();
                            let _ = reply.send(Ok(packs));
                        }
                        Cmd::PackContext { reply } => {
                            let vis = enforce_lease_visibility(&db, &mut pack_manifests, &mut orphaned_mounts, now_ms_i64());
                            // The engine assembles this block over EVERYTHING mounted and the host
                            // cannot edit one pack out of it. So if a pack that must not serve is
                            // still attached, the whole block is withheld rather than carrying its
                            // rules into the prompt — fail closed, loudly, and rarely.
                            let out = if vis.withholds_context() {
                                tracing::error!(suppressed = ?vis.suppressed, withhold_all = vis.withhold_all, "withholding the whole pack context");
                                Ok(None)
                            } else {
                                Ok(db.pack_context())
                            };
                            let _ = reply.send(out);
                        }
                        Cmd::RecallFromPacks { query, top_k, reply } => {
                            let vis = enforce_lease_visibility(&db, &mut pack_manifests, &mut orphaned_mounts, now_ms_i64());
                            let r = recall_from_mounted_packs(&db, &mut pack_manifests, &query, top_k)
                                .map(|hits| hits.into_iter().filter(|h| !vis.hides(&h.pack_id)).collect());
                            let _ = reply.send(r);
                        }
                        Cmd::ProbePacks { query, top_k, reply } => {
                            let vis = enforce_lease_visibility(&db, &mut pack_manifests, &mut orphaned_mounts, now_ms_i64());
                            let r = probe_mounted_packs(&db, &mut pack_manifests, &query, top_k)
                                .map(|rows| rows.into_iter().filter(|r| !vis.hides(&r.pack_id)).collect());
                            let _ = reply.send(r);
                        }
                        Cmd::RecordPackEvent { pack_id, event, reply } => {
                            let _ = reply.send(record_pack_event(&db, &mut pack_manifests, &pack_id, event));
                        }
                        Cmd::PackStats { reply } => {
                            let _ = reply.send(pack_stats(&db));
                        }
                        #[cfg(any(test, feature = "fixtures"))]
                        Cmd::BackdateLease { pack_id, reply } => {
                            let r = db
                                .conn()
                                .execute("UPDATE mind_pack_leases SET expires_ms = 1 WHERE pack_id = ?1", [&pack_id])
                                .map(|_| ())
                                .map_err(|e| e.to_string());
                            let _ = reply.send(r);
                        }
                        Cmd::PendingLeaseEvents { reply } => {
                            let _ = reply.send(pending_lease_events(&db));
                        }
                        Cmd::AckLeaseEvent { event_id, reply } => {
                            let _ = reply.send(ack_lease_event(&db, &event_id));
                        }
                        Cmd::ReconcileLeases { reply } => {
                            let r = reconcile_leases(&db, &mut pack_manifests, pack_library.as_deref(), now_ms_i64());
                            pack_manifests.clear();
                            let _ = reply.send(r);
                        }
                        Cmd::LeasePack { pack_id, days, reason, granted_by, reply } => {
                            let r = lease_pack(
                                &db,
                                &mut pack_manifests,
                                &mut orphaned_mounts,
                                pack_library.as_deref(),
                                LeaseRequest {
                                    pack_id: &pack_id,
                                    days,
                                    reason: &reason,
                                    granted_by: &granted_by,
                                },
                            );
                            pack_manifests.clear();
                            let _ = reply.send(r);
                        }
                        Cmd::ReleasePack { pack_id, end, reply } => {
                            let r = release_pack(&db, &mut pack_manifests, &pack_id, end);
                            pack_manifests.clear();
                            let _ = reply.send(r);
                        }
                        Cmd::Leases { reply } => {
                            let _ = reply.send(list_leases(&db));
                        }
                        Cmd::SweepLeases { now_ms, reply } => {
                            let r = sweep_leases(&db, &mut pack_manifests, now_ms);
                            pack_manifests.clear();
                            let _ = reply.send(r);
                        }
                        Cmd::SetPackLibrary { dir, reply } => {
                            pack_library = Some(std::path::PathBuf::from(dir));
                            let _ = reply.send(Ok(()));
                        }
                        Cmd::AvailablePacks { reply } => {
                            let _ = enforce_lease_visibility(&db, &mut pack_manifests, &mut orphaned_mounts, now_ms_i64());
                            let _ = reply.send(Ok(available_packs(&db, &mut pack_manifests, pack_library.as_deref())));
                        }
                        Cmd::RoutePacks { query, reply } => {
                            let _ = reply.send(route_packs(&db, &mut pack_manifests, &mut coverage_cache, pack_library.as_deref(), &query));
                        }
                        Cmd::StoreGoalPref { kind, text, reply } => {
                            let _ = reply.send(store_goal_pref(&db, &kind, &text));
                        }
                        Cmd::ListGoalPrefs { kind, reply } => {
                            let _ = reply.send(list_goal_prefs(&db, &kind));
                        }
                        Cmd::SetProfile { key, value, reply } => {
                            let _ = reply.send(set_profile(&db, &key, &value));
                        }
                        Cmd::BeliefAuthors { statement, reply } => {
                            let _ = reply.send(belief_authors(&db, &statement));
                        }
                        Cmd::BeliefScopeMap { reply } => {
                            let _ = reply.send(belief_scope_map(&db));
                        }
                        Cmd::SetBeliefSensitivity { proposition, class, reply } => {
                            let _ = reply.send(set_belief_sensitivity(&db, &proposition, &class));
                        }
                        Cmd::BeliefSensitivityMap { reply } => {
                            let _ = reply.send(belief_sensitivity_map(&db));
                        }
                        Cmd::GrantPurpose { spec, reply } => {
                            let _ = reply.send(grant_purpose(&db, &spec));
                        }
                        Cmd::RevokePurposeGrant { id, reply } => {
                            let _ = reply.send(revoke_purpose_grant(&db, id));
                        }
                        Cmd::ListPurposeGrants { reply } => {
                            let _ = reply.send(list_purpose_grants(&db));
                        }
                        Cmd::RecentMessages { limit, viewer, reply } => {
                            let _ = reply.send(recent_messages(&db, limit, viewer.as_deref()));
                        }
                        Cmd::RecordProactiveOutcome { sent_ms, engaged, reply } => {
                            // World model: engagement per time-bin (the state at SEND time). This is
                            // how proactivity learns WHEN the user is receptive instead of assuming.
                            let feats = StateFeatures::discretize(sent_ms as f64 / 1000.0, 0.5, 0.0, 0.0, 0);
                            let outcome = if engaged { WmOutcome::Accepted } else { WmOutcome::Ignored };
                            let r = db.record_transition(feats, WmAction::SendNotification, outcome).map_err(|e| e.to_string());
                            // Personality: engagement nudges proactivity (and a little warmth) up;
                            // being ignored nudges proactivity down. Small steps — a relationship, not a switch.
                            let _ = db.record_personality_feedback(1, if engaged { 0.05 } else { -0.03 });
                            if engaged {
                                let _ = db.record_personality_feedback(3, 0.02);
                            }
                            // Bond level follows cumulative accepted engagements.
                            if let Ok(sum) = db.world_model_summary() {
                                let accepted = (sum.global_positive_rate * sum.total_transitions as f64) as u64;
                                let bond = match accepted {
                                    0..=4 => BondLevel::Stranger,
                                    5..=14 => BondLevel::Acquaintance,
                                    15..=39 => BondLevel::Familiar,
                                    40..=99 => BondLevel::Bonded,
                                    _ => BondLevel::Trusted,
                                };
                                let _ = db.set_bond_level(bond);
                            }
                            let _ = reply.send(r);
                        }
                        Cmd::ProactiveReceptivity { reply } => {
                            let r = (|| {
                                let sum = db.world_model_summary().ok()?;
                                if sum.total_transitions < 20 {
                                    return None; // not enough relationship data to gate on
                                }
                                let feats = StateFeatures::discretize(now_secs(), 0.5, 0.0, 0.0, 0);
                                db.predict_outcome(&feats, WmAction::SendNotification).ok()
                            })();
                            let _ = reply.send(Ok(r));
                        }
                        Cmd::BeliefCount { reply } => {
                            let n: u64 = db
                                .conn()
                                .query_row("SELECT COUNT(*) FROM cognitive_nodes WHERE kind='belief'", [], |r| r.get(0))
                                .unwrap_or(0);
                            let _ = reply.send(Ok(n));
                        }
                        Cmd::RelationshipLens { reply } => {
                            let mut parts: Vec<String> = Vec::new();
                            // Bond + leading trait -> how to speak. The APPLY side of personality:
                            // the earned relationship visibly shapes the voice.
                            if let Ok(store) = db.load_personality_bias_store() {
                                let v = &store.current;
                                let mut dims: Vec<(&str, f64)> = vec![
                                    ("curiosity", v.curiosity),
                                    ("proactivity", v.proactivity),
                                    ("caution", v.caution),
                                    ("warmth", v.warmth),
                                    ("efficiency", v.efficiency),
                                ];
                                dims.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
                                let style = match store.bond_level {
                                    BondLevel::Stranger => "warm but not presumptuous",
                                    BondLevel::Acquaintance => "friendly, still earning trust",
                                    BondLevel::Familiar => "relaxed and personal",
                                    BondLevel::Bonded => "close-friend candor",
                                    BondLevel::Trusted => "full candor — finish their thoughts",
                                };
                                if let Some((lead, x)) = dims.first() {
                                    parts.push(format!(
                                        "bond {:?} ({style}); leading trait {lead} {:.2}",
                                        store.bond_level, x
                                    ));
                                }
                            }
                            // Inferred current mode -> what to match (execute vs explore vs rest).
                            if let Ok(Some(t)) = db.top_intent(&IntentConfig::default()) {
                                let d: String = t.description.chars().take(90).collect();
                                parts.push(format!("their current mode: {d}"));
                            }
                            // A same-day activity burst -> be extra concise; maybe check in.
                            if let Ok(b) = db.detect_episode_bursts(&BurstConfig::default()) {
                                let now = now_secs();
                                if let Some(x) = b.bursts.iter().rev().find(|x| now - x.window_end < 86_400.0 && x.z_score > 2.0) {
                                    parts.push(format!(
                                        "activity burst today ({} events, z={:.1}) — they may be slammed; be extra concise",
                                        x.event_count, x.z_score
                                    ));
                                }
                            }
                            let _ = reply.send(Ok(if parts.is_empty() { None } else { Some(parts.join("; ")) }));
                        }
                        Cmd::RecordToolOutcome { tool, ok, reply } => {
                            let outcome = if ok { InteractionOutcome::Accepted } else { InteractionOutcome::Rejected };
                            let r = db
                                .record_learning_interaction(format!("tool:{tool}"), 0.5, outcome, [0.0; 4])
                                .map_err(|e| e.to_string());
                            let _ = reply.send(r);
                        }
                        Cmd::ToolTrackRecord { reply } => {
                            // Per-tool Beta posteriors from the bandit registry, worst first — the
                            // mind's measured self-knowledge about its own tools.
                            let v = db
                                .load_learning_state()
                                .map(|st| {
                                    let mut v: Vec<(String, f64, u64)> = st
                                        .bandits
                                        .bandits
                                        .into_iter()
                                        .filter_map(|(k, b)| {
                                            k.strip_prefix("tool:").map(|t| {
                                                (t.to_string(), b.alpha / (b.alpha + b.beta), b.total)
                                            })
                                        })
                                        .collect();
                                    v.sort_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal));
                                    v
                                })
                                .unwrap_or_default();
                            let _ = reply.send(Ok(v));
                        }
                        Cmd::RecordEpisode { label, reply } => {
                            // Life-events feed the engine's TEMPORAL layer (periodicity, bursts,
                            // hour/day histograms). Without episodes that whole layer starves.
                            let r = (|| -> std::result::Result<(), String> {
                                let id = alloc.alloc(NodeKind::Episode);
                                let n = CognitiveNode::new(
                                    id,
                                    label.clone(),
                                    NodePayload::Episode(EpisodePayload {
                                        memory_rid: String::new(),
                                        summary: label.clone(),
                                        occurred_at: now_secs(),
                                        participants: vec!["user".into()],
                                    }),
                                );
                                db.persist_cognitive_node(&n).map_err(|e| e.to_string())?;
                                db.persist_node_id_allocator(&alloc).map_err(|e| e.to_string())
                            })();
                            let _ = reply.send(r);
                        }
                        Cmd::ActivityRhythm { local_offset_hours, reply } => {
                            // Render the engine's activity histograms into one human line. Silent
                            // until enough life is recorded (>= 30 episodes) — no fake rhythm.
                            let note = (|| {
                                let hour = db.episode_hour_histogram().ok()?;
                                if hour.total < 30 {
                                    return None;
                                }
                                let dow = db.episode_dow_histogram().ok()?;
                                let ph_utc = hour.counts.iter().enumerate().max_by_key(|(_, c)| **c).map(|(h, _)| h as i32)?;
                                let ph = (ph_utc + local_offset_hours).rem_euclid(24);
                                const DAYS: [&str; 7] = ["Sunday", "Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday"];
                                let pd = dow.counts.iter().enumerate().max_by_key(|(_, c)| **c).and_then(|(d, _)| DAYS.get(d).copied())?;
                                Some(format!("most active around {ph}:00, busiest on {pd}s ({} moments tracked)", hour.total))
                            })();
                            let _ = reply.send(Ok(note));
                        }
                        Cmd::RecordPredictionOutcome { domain, subject, raw, hit, reply } => {
                            // Two learners per graded call: the action-kind bandit + isotonic
                            // calibration (foresight:<domain>), and per-SUBJECT source reliability.
                            let outcome = if hit { InteractionOutcome::Accepted } else { InteractionOutcome::Rejected };
                            let r1 = db.record_learning_interaction(format!("foresight:{domain}"), raw, outcome, [0.0; 4]);
                            let r2 = if hit { db.learning_belief_confirmed(&subject) } else { db.learning_belief_contradicted(&subject) };
                            let _ = reply.send(r1.and(r2).map_err(|e| e.to_string()));
                        }
                        Cmd::ForesightReliability { subject, raw, reply } => {
                            let rel = db.source_reliability(&subject).unwrap_or(0.5);
                            let cal = db.calibrated_confidence(raw).unwrap_or(raw);
                            let _ = reply.send(Ok((rel, cal)));
                        }
                        Cmd::MetacogNote { reply } => {
                            // Only speak up when degraded — a healthy mind doesn't narrate its health.
                            let note = db.metacognitive_assessment().ok().and_then(|r| {
                                if r.evidence_sparsity > 0.7 || r.contradiction_density > 0.5 {
                                    Some(format!(
                                        "evidence sparsity {:.0}%, contradiction density {:.0}%",
                                        r.evidence_sparsity * 100.0,
                                        r.contradiction_density * 100.0
                                    ))
                                } else {
                                    None
                                }
                            });
                            let _ = reply.send(Ok(note));
                        }
                        Cmd::MessagesSince { after_id, limit, reply } => {
                            let _ = reply.send(messages_since(&db, after_id, limit));
                        }
                        Cmd::MessagesSinceVisible { after_id, limit, viewer, reply } => {
                            let _ = reply.send(messages_since_visible(&db, after_id, limit, &viewer));
                        }
                        Cmd::MemoryCurationBaseline {
                            cursor_id,
                            next_batch_limit,
                            reply,
                        } => {
                            let _ = reply.send(memory_curation_baseline(
                                &db,
                                cursor_id,
                                next_batch_limit,
                            ));
                        }
                        Cmd::UserTurnTimes { since_ms, reply } => {
                            let _ = reply.send(user_turn_times(&db, since_ms));
                        }
                        Cmd::ProactiveBaselineRate { reply } => {
                            let r = (|| {
                                let sum = db.world_model_summary().ok()?;
                                (sum.total_transitions >= 20).then_some(sum.global_positive_rate)
                            })();
                            let _ = reply.send(Ok(r));
                        }
                        Cmd::RecordProactiveOutcomeBackfill { sent_ms, engaged, reply } => {
                            // World model ONLY. Deliberately no personality/bond feedback: see the
                            // trait doc — those are live relationship steps, not replayable history.
                            let feats = StateFeatures::discretize(sent_ms as f64 / 1000.0, 0.5, 0.0, 0.0, 0);
                            let outcome = if engaged { WmOutcome::Accepted } else { WmOutcome::Ignored };
                            let r = db.record_transition(feats, WmAction::SendNotification, outcome).map_err(|e| e.to_string());
                            let _ = reply.send(r);
                        }
                        Cmd::RecordTension { kind, pressure, about, reply } => {
                            let now = std::time::SystemTime::now()
                                .duration_since(std::time::UNIX_EPOCH)
                                .map(|d| d.as_millis() as i64)
                                .unwrap_or(0);
                            let _ = reply.send(record_tension_db(&db, &kind, pressure, &about, now));
                        }
                        Cmd::OpenTensions { limit, reply } => {
                            let _ = reply.send(open_tensions_db(&db, limit));
                        }
                        Cmd::DischargeTension { id, reply } => {
                            let _ = reply.send(discharge_tension_db(&db, &id));
                        }
                        Cmd::TensionOutcomeCounts { reply } => {
                            let q = |st: &str| -> usize {
                                db.conn()
                                    .query_row("SELECT COUNT(*) FROM mind_tensions WHERE status=?1", [st], |r| r.get::<_, i64>(0))
                                    .unwrap_or(0) as usize
                            };
                            let _ = reply.send(Ok((q("discharged"), q("expired"))));
                        }
                        Cmd::ExpireStaleTensions { curiosity_days, other_days, reply } => {
                            let now = std::time::SystemTime::now()
                                .duration_since(std::time::UNIX_EPOCH)
                                .map(|d| d.as_millis() as i64)
                                .unwrap_or(0);
                            let _ = reply.send(expire_stale_tensions_db(&db, now, curiosity_days, other_days));
                        }
                        Cmd::RecallDemandFor { about, reply } => {
                            let _ = reply.send(Ok(recall_demand_for_db(&db, &about)));
                        }
                        Cmd::RetroDedupStore { reply } => {
                            let _ = reply.send(Ok(retro_dedup_store(&db)));
                        }
                        Cmd::ConsolidateHypotheses { reply } => {
                            let _ = reply.send(Ok(consolidate_hypotheses_db(&db)));
                        }
                        Cmd::HypothesisHeld { text, reply } => {
                            let _ = reply.send(Ok(hypothesis_held_db(&db, &text)));
                        }
                        #[cfg(test)]
                        Cmd::ForceInsertGoalPref { kind, text, reply } => {
                            ensure_goals_prefs_table(&db);
                            let r = db.conn()
                                .execute(
                                    "INSERT OR IGNORE INTO mind_goals_prefs (kind, text) VALUES (?1, ?2)",
                                    [kind.as_str(), text.as_str()],
                                )
                                .map(|_| ())
                                .map_err(|e| e.to_string());
                            let _ = reply.send(r);
                        }
                    }
                    // The command is finished — its queue slot frees only now, so depth counts
                    // queued + running work.
                    gauge.on_done();
                }
            })
            .map_err(|e| MindError::Memory(format!("spawn actor: {e}")))?;

        match ready_rx.recv() {
            Ok(Ok(())) => Ok(Self {
                tx,
                db_path: db_path.to_string(),
                gauge,
                receipts: std::sync::Arc::new(receipts::ReadReceiptLedger::for_db(db_path)),
                device_auth: device_authorization,
            }),
            Ok(Err(e)) => Err(MindError::Memory(format!("init YantrikDB: {e}"))),
            Err(_) => Err(MindError::Memory("actor thread died during init".into())),
        }
    }

    /// Receipt a boundary-crossing read — EVERY context, operator included
    /// (Purpose Gate v1: the background lanes are exactly the reads a purpose
    /// audit exists to catch; a ledger blind to them would be theater).
    fn receipt_read(
        &self,
        ctx: &mind_types::AccessContext,
        method: &str,
        detail: &str,
        results: usize,
        suppressed: usize,
    ) {
        let detail: String = detail.chars().take(120).collect();
        self.receipts.append(receipts::ReadReceipt {
            ts_ms: receipts::now_ms(),
            principal: ctx.principal_label(),
            method: method.to_string(),
            detail,
            results,
            purpose: Some(ctx.purpose().label()),
            suppressed: if suppressed == 0 {
                None
            } else {
                Some(suppressed)
            },
        });
    }

    /// Scope-filter helper: the belief-scope map applied to anything belief-shaped.
    async fn belief_scopes(&self) -> HashMap<String, String> {
        self.call(|reply| Cmd::BeliefScopeMap { reply })
            .await
            .unwrap_or_default()
    }

    /// Build the per-read purpose lens (Purpose Gate v1), or None for the
    /// unrestricted lanes (Audit/Maintenance) so hygiene reads cost nothing.
    async fn purpose_lens(&self, ctx: &mind_types::AccessContext) -> Option<PurposeLens> {
        let purpose = ctx.purpose().clone();
        if purpose.is_unrestricted_lane() {
            return None;
        }
        let scopes = self.belief_scopes().await;
        let sensitivity = self
            .call(|reply| Cmd::BeliefSensitivityMap { reply })
            .await
            .unwrap_or_default();
        let grants = self
            .call(|reply| Cmd::ListPurposeGrants { reply })
            .await
            .unwrap_or_default();
        Some(PurposeLens {
            classes: ctx.validated_classes().to_vec(),
            purpose,
            scopes,
            sensitivity,
            grants,
            now_ms: (now_secs() * 1000.0) as u64,
        })
    }

    /// Both read walls in one pass, in their fixed order: scope visibility
    /// (who may VIEW — supreme, never widened by a grant), then the purpose
    /// lens (what this work may USE). Returns the surviving items and how many
    /// scope-visible items the purpose gate suppressed (for the receipt).
    async fn wall<T>(
        &self,
        ctx: &mind_types::AccessContext,
        items: Vec<T>,
        key: impl Fn(&T) -> &str,
    ) -> (Vec<T>, usize) {
        let lens = self.purpose_lens(ctx).await;
        let viewer = ctx.viewer();
        let scopes_owned;
        let scopes: &HashMap<String, String> = match &lens {
            Some(l) => &l.scopes,
            None => {
                scopes_owned = if viewer.is_some() {
                    self.belief_scopes().await
                } else {
                    HashMap::new()
                };
                &scopes_owned
            }
        };
        let scoped: Vec<T> = match &viewer {
            None => items,
            Some(v) => items
                .into_iter()
                .filter(|t| {
                    mind_types::Scope::visible_to(scopes.get(key(t)).map(|s| s.as_str()), Some(v))
                })
                .collect(),
        };
        let before = scoped.len();
        let kept: Vec<T> = match &lens {
            None => scoped,
            Some(l) => scoped.into_iter().filter(|t| l.allows(key(t))).collect(),
        };
        let suppressed = before - kept.len();
        (kept, suppressed)
    }

    async fn call<T>(&self, make: impl FnOnce(Reply<T>) -> Cmd) -> Result<T> {
        let (reply, rx) = oneshot::channel();
        self.gauge.on_send();
        self.tx
            .send(make(reply))
            .map_err(|_| MindError::Memory("memory actor is gone".into()))?;
        rx.await
            .map_err(|_| MindError::Memory("memory actor dropped the reply".into()))?
            .map_err(actor_error)
    }

    /// Current backlog as (queued_or_running, high_water_since_spawn). A climbing high-water
    /// mark is the alarm that the mind is asking more of memory than one thread can serve — the
    /// signal that would justify moving a heavy command off-thread per the scheduling doctrine.
    pub fn backlog_depth(&self) -> BacklogDepth {
        let (queued_or_running, high_water) = self.gauge.snapshot();
        BacklogDepth {
            queued_or_running,
            high_water,
        }
    }

    /// Where this handle's store lives (":memory:" for scratch minds).
    pub fn db_path(&self) -> &str {
        &self.db_path
    }

    /// Point-in-time snapshot of the live database into `dest` (a path that
    /// must not yet exist). The copy opens with `MemoryHandle::spawn(dest, dim)`;
    /// the immune harness injects seed beliefs THERE — the live mind is opened
    /// read-only for the duration of the copy and never written.
    pub async fn snapshot_to(&self, dest: impl Into<String>) -> Result<()> {
        let dest = dest.into();
        self.call(|reply| Cmd::SnapshotTo { dest, reply }).await
    }

    // ── Flat memories for the shared memory server ──

    /// Write a flat memory with its full shape (namespace, type, importance, domain, source).
    ///
    /// A malformed or oversized `metadata` is `MindError::Invalid` and a secret in the text or the
    /// metadata is the write-gate refusal — both the caller's to fix, and typed so a server can
    /// say so instead of reporting its own failure.
    pub async fn remember_memory(&self, spec: MemoryWrite) -> Result<String> {
        record_memory_meta(&spec).map_err(MindError::Invalid)?;
        // A burst of writes fills the engine's queue faster than its workers empty it, and the engine
        // says to try again shortly. A save refused for that is a memory lost, so it is tried again
        // here, for a while and off the actor's thread, before the caller hears of it.
        let give_up = std::time::Instant::now() + QUEUE_FULL_WAIT;
        loop {
            let again = spec.clone();
            match self.call(|reply| Cmd::RecordMemory { spec: again, reply }).await {
                Err(e) if queue_is_full(&e.to_string()) && std::time::Instant::now() < give_up => {
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                }
                done => return done,
            }
        }
    }

    /// Recall flat memories, through the same wall and read receipts as belief recall.
    ///
    /// The wall is not optional here. A shared server hands memories to more than one mind, and
    /// the whole point of routing them through this handle rather than a second engine is that
    /// the access rules this mind enforces on beliefs apply to everything it hands out.
    pub async fn recall_memories(
        &self,
        query: &str,
        top_k: usize,
        namespace: Option<&str>,
        ctx: &mind_types::AccessContext,
    ) -> Result<Vec<MemoryHit>> {
        let (query_s, ns) = (query.to_string(), namespace.map(str::to_string));
        let hits = self
            .call(|reply| Cmd::RecallMemories { query: query_s, top_k, namespace: ns, reply })
            .await?;
        let (out, suppressed) = self.wall(ctx, hits, |h: &MemoryHit| h.text.as_str()).await;
        self.receipt_read(ctx, "recall_memories", query, out.len(), suppressed);
        Ok(out)
    }

    /// Tombstone a flat memory by record id. The row is kept; it stops being recalled.
    /// E.STAMP1: assert a belief as a caller the server has identified -- the MCP path. This Mind's
    /// own turns use `remember_as_belief`, which stamps them as this Mind.
    pub async fn remember_as_belief_by(&self, a: BeliefAssertion, by: WrittenBy) -> Result<Belief> {
        let signed_weight = a.polarity * a.weight.abs();
        let (statement, source, provenance) = (a.statement, a.source_event.unwrap_or_default(), a.provenance);
        self.call(|reply| Cmd::AssertBelief {
            statement,
            signed_weight,
            source,
            provenance,
            evidence_version: None,
            scope: None,
            written_by: Some(by),
            reply,
        })
        .await
    }

    /// E.STAMP1: who contributed evidence to a belief, oldest first. Evidence with no author came
    /// before stamping.
    pub async fn belief_authors(&self, statement: &str) -> Result<Vec<BeliefAuthor>> {
        let statement = statement.to_string();
        self.call(|reply| Cmd::BeliefAuthors { statement, reply }).await
    }

    pub async fn forget_memory(&self, rid: &str) -> Result<bool> {
        let rid = rid.to_string();
        self.call(|reply| Cmd::ForgetMemory { rid, reply }).await
    }

    /// E.ERASE1: erase `needle` from every copy this store holds -- beliefs and memories through
    /// the engine, then every content cell, the full-text index, the WAL and the file's free pages.
    /// The report's `remaining_*` fields are an after-count, the only proof. With `apply` false
    /// nothing changes: it counts where the literal lives, for the person to confirm against.
    pub async fn erase_literal(&self, needle: &str, apply: bool) -> Result<erase::EraseReport> {
        let lc = erase::check_needle(needle).map_err(MindError::Memory)?;
        let owned = needle.to_string();
        let mut report = self.call(|reply| Cmd::EraseLiteral { needle: owned, apply, reply }).await?;
        if apply {
            // The ledger lives beside the store, not in it: a recall's query can carry the literal
            // there. Redacted after the store, so nothing this erase did is left unrecorded.
            report.receipts = Some(self.receipts.redact(&lc).map_err(MindError::Memory)?);
            report.remaining_receipt_bytes = self.receipts.path().map(|p| mind_types::erase_text::file_hits(p, &lc));
        }
        Ok(report)
    }

    // flat-path helpers retained from Spike A
    pub async fn record(&self, text: impl Into<String>) -> Result<String> {
        let text = text.into();
        self.call(|reply| Cmd::Record { text, reply }).await
    }
    /// E.GRANT2: the server's stamp on a flat memory. `None` = no such memory; `Some(None)` = one
    /// from before stamping.
    pub async fn memory_written_by(&self, rid: &str) -> Result<Option<Option<WrittenBy>>> {
        let rid = rid.to_string();
        self.call(|reply| Cmd::MemoryWrittenBy { rid, reply }).await
    }

    pub async fn get_text(&self, rid: &str) -> Result<Option<String>> {
        let rid = rid.to_string();
        self.call(|reply| Cmd::GetText { rid, reply }).await
    }

    pub async fn store_goal(&self, text: &str) -> Result<()> {
        let (kind, text) = ("goal".to_string(), text.to_string());
        self.call(|reply| Cmd::StoreGoalPref { kind, text, reply })
            .await
    }
    pub async fn store_preference(&self, text: &str) -> Result<()> {
        let (kind, text) = ("preference".to_string(), text.to_string());
        self.call(|reply| Cmd::StoreGoalPref { kind, text, reply })
            .await
    }
    pub async fn list_goals(&self) -> Result<Vec<MemoryItem>> {
        self.call(|reply| Cmd::ListGoalPrefs {
            kind: "goal".to_string(),
            reply,
        })
        .await
    }
    pub async fn list_preferences(&self) -> Result<Vec<MemoryItem>> {
        self.call(|reply| Cmd::ListGoalPrefs {
            kind: "preference".to_string(),
            reply,
        })
        .await
    }

    /// Retro-dedup: collapse norm_prop / Jaccard near-duplicates in the belief graph and
    /// goals/prefs table that existed before the write-path dedup was introduced (PR #19).
    /// Safe to call repeatedly — idempotent on an already-clean store.
    /// Returns `(beliefs_tombstoned, goals_prefs_deleted)`.
    ///
    /// Precondition: the handle must have been opened with `DeviceAuthorization::Authorized`.
    /// Returns `MemoryError::NotAuthorized` when the authorization state is unavailable or
    /// invalid, short-circuiting before touching the store.
    /// E.MEM3: collapse near-duplicate hypotheses into one claim each (no weight transfer).
    pub async fn consolidate_hypotheses_now(&self) -> Result<usize> {
        self.call(|reply| Cmd::ConsolidateHypotheses { reply }).await
    }

    /// E.MEM3: does a hypothesis on this subject already exist?
    pub async fn hypothesis_held_now(&self, text: &str) -> Result<bool> {
        let text = text.to_string();
        self.call(|reply| Cmd::HypothesisHeld { text, reply }).await
    }

    pub async fn retro_dedup_store(&self) -> Result<(usize, usize)> {
        if self.device_auth != DeviceAuthorization::Authorized {
            return Err(MindError::NotAuthorized);
        }
        self.call(|reply| Cmd::RetroDedupStore { reply }).await
    }

    #[cfg(test)]
    async fn force_insert_goal_pref_raw(&self, kind: &str, text: &str) -> Result<()> {
        let (kind, text) = (kind.to_string(), text.to_string());
        self.call(move |reply| Cmd::ForceInsertGoalPref { kind, text, reply })
            .await
    }
}

#[cfg(any(test, feature = "fixtures"))]
impl MemoryHandle {
    /// Test-only: backdate a lease so it is due now.
    pub async fn expire_lease_for_test(&self, pack_id: &str) -> Result<()> {
        let pack_id = pack_id.to_string();
        self.call(|reply| Cmd::BackdateLease { pack_id, reply })
            .await
    }
}

#[async_trait]
impl MemoryFacade for MemoryHandle {
    // ── ARCH-1 slice 2 + Purpose Gate v1: reads are authorized AT THIS BOUNDARY.
    // Two walls, fixed order: the scope wall (who may VIEW — principal contexts
    // only, never widened by anything), then the purpose lens (what the declared
    // work may USE — every context outside Audit/Maintenance, operator included).
    // Every read is receipted into the hash-chained ledger with its purpose. ──
    async fn recall_typed(
        &self,
        q: RecallQuery,
        ctx: &mind_types::AccessContext,
    ) -> Result<Vec<Recalled>> {
        let (text, top_k) = (q.text.clone(), q.top_k);
        let recalled = self
            .call(|reply| Cmd::RecallTyped { text, top_k, reply })
            .await?;
        let (out, suppressed) = self
            .wall(ctx, recalled, |r: &Recalled| r.item.text.as_str())
            .await;
        self.receipt_read(ctx, "recall_typed", &q.text, out.len(), suppressed);
        Ok(out)
    }

    async fn beliefs_matching(
        &self,
        needle: &str,
        ctx: &mind_types::AccessContext,
    ) -> Result<Vec<Belief>> {
        self.beliefs_matching_n(needle, 20, ctx).await
    }

    async fn beliefs_matching_n(
        &self,
        needle: &str,
        limit: usize,
        ctx: &mind_types::AccessContext,
    ) -> Result<Vec<Belief>> {
        let needle_owned = needle.to_string();
        let hits = self
            .call(move |reply| Cmd::BeliefsMatching {
                needle: needle_owned,
                limit,
                reply,
            })
            .await?;
        let (out, suppressed) = self
            .wall(ctx, hits, |b: &Belief| b.statement.as_str())
            .await;
        self.receipt_read(ctx, "beliefs_matching", needle, out.len(), suppressed);
        Ok(out)
    }

    async fn remember_observation(
        &self,
        text: &str,
        source: mind_types::ProvenanceCategory,
    ) -> Result<String> {
        let text = text.to_string();
        let source = source.as_str().to_string();
        self.call(|reply| Cmd::RememberObservation {
            text,
            source,
            reply,
        })
        .await
    }

    async fn remember_as_belief(&self, a: BeliefAssertion) -> Result<Belief> {
        let signed_weight = a.polarity * a.weight.abs();
        let (statement, source, provenance) = (
            a.statement,
            a.source_event.unwrap_or_default(),
            a.provenance,
        );
        self.call(|reply| Cmd::AssertBelief {
            statement,
            signed_weight,
            source,
            provenance,
            evidence_version: None,
            scope: None,
            written_by: None,
            reply,
        })
        .await
    }

    async fn remember_as_belief_versioned(
        &self,
        a: BeliefAssertion,
        evidence_version: u64,
    ) -> Result<Belief> {
        let signed_weight = a.polarity * a.weight.abs();
        let (statement, source, provenance) = (
            a.statement,
            a.source_event.unwrap_or_default(),
            a.provenance,
        );
        self.call(|reply| Cmd::AssertBelief {
            statement,
            signed_weight,
            source,
            provenance,
            evidence_version: Some(evidence_version),
            scope: None,
            written_by: None,
            reply,
        })
        .await
    }

    // ── scoped writes (visibility tagged at ingest) ──
    async fn remember_as_belief_scoped(
        &self,
        a: BeliefAssertion,
        scope: mind_types::Scope,
    ) -> Result<Belief> {
        // E.MEMSCOPE1: one command -- a new belief is tagged before it exists, an existing one keeps
        // its scope, and a tag that cannot be written fails the assertion.
        let signed_weight = a.polarity * a.weight.abs();
        let (statement, source, provenance) = (
            a.statement,
            a.source_event.unwrap_or_default(),
            a.provenance,
        );
        self.call(|reply| Cmd::AssertBelief {
            statement,
            signed_weight,
            source,
            provenance,
            evidence_version: None,
            scope: Some(scope.as_tag()),
            written_by: None,
            reply,
        })
        .await
    }

    // ── Purpose Gate v1: sensitivity overrides + the standing-grant ledger ──
    async fn set_belief_sensitivity(
        &self,
        proposition: &str,
        class: mind_types::Sensitivity,
    ) -> Result<()> {
        let (proposition, class) = (proposition.to_string(), class.as_tag().to_string());
        self.call(|reply| Cmd::SetBeliefSensitivity {
            proposition,
            class,
            reply,
        })
        .await
    }
    async fn grant_purpose(&self, spec: mind_types::PurposeGrantSpec) -> Result<i64> {
        self.call(|reply| Cmd::GrantPurpose { spec, reply }).await
    }
    async fn revoke_purpose_grant(&self, id: i64) -> Result<bool> {
        self.call(|reply| Cmd::RevokePurposeGrant { id, reply })
            .await
    }
    async fn list_purpose_grants(&self) -> Result<Vec<mind_types::PurposeGrant>> {
        self.call(|reply| Cmd::ListPurposeGrants { reply }).await
    }

    async fn relate(&self, src: &str, dst: &str, rel: &str, weight: f64) -> Result<()> {
        let (src, dst, rel) = (src.to_string(), dst.to_string(), rel.to_string());
        self.call(|reply| Cmd::Relate {
            src,
            dst,
            rel,
            weight,
            reply,
        })
        .await
    }

    async fn reflect(&self, question: &str, ctx: &mind_types::AccessContext) -> Result<Reflection> {
        let recalled = self
            .recall_typed(
                RecallQuery {
                    text: question.to_string(),
                    top_k: 5,
                    kind: None,
                },
                ctx,
            )
            .await?;
        let open_conflicts = self.conflicts(ctx).await?;
        // Goals/preferences are untagged personal state → legacy semantics: primary-private.
        // The operator and the primary see them; any other principal reflects without them —
        // and the declared purpose must be allowed to USE the primary's ordinary facts.
        let owner_view = ctx.viewer().is_none_or(
            |v| matches!(&v, mind_types::Scope::Private(p) if p == mind_types::PRIMARY),
        ) && mind_types::purpose_allows(
            ctx.purpose(),
            &mind_types::Subject::primary(),
            mind_types::Sensitivity::Ordinary,
            false,
        );
        let goals = if owner_view {
            self.list_goals().await.unwrap_or_default()
        } else {
            vec![]
        };
        let preferences = if owner_view {
            self.list_preferences().await.unwrap_or_default()
        } else {
            vec![]
        };
        let beliefs: Vec<Belief> = recalled
            .iter()
            .map(|r| {
                // Lifecycle: a belief an open conflict names is CONTRADICTED,
                // and a reflection that hides that is reflecting a fantasy.
                let contradicted = open_conflicts
                    .iter()
                    .any(|c| c.belief_a == r.item.text || c.belief_b == r.item.text);
                let status = if contradicted {
                    mind_types::BeliefStatus::Contradicted
                } else {
                    mind_types::BeliefStatus::Active
                };
                Belief {
                    id: r.item.id.clone(),
                    statement: r.item.text.clone(),
                    confidence: r.item.confidence,
                    certainty: r.item.certainty,
                    provenance: "recalled".into(),
                    evidence_count: r.item.evidence_count,
                    updated_ms: r.item.updated_ms,
                    status: status.as_tag().into(),
                    uncertainty_reason: None,
                }
            })
            .collect();
        Ok(Reflection {
            summary: format!(
                "{} relevant beliefs, {} open conflicts, {} goals, {} preferences",
                beliefs.len(),
                open_conflicts.len(),
                goals.len(),
                preferences.len()
            ),
            beliefs,
            open_conflicts,
            goals,
            preferences,
        })
    }

    async fn conflicts(&self, ctx: &mind_types::AccessContext) -> Result<Vec<Contradiction>> {
        let all: Vec<Contradiction> = self.call(|reply| Cmd::Conflicts { reply }).await?;
        // A conflict is usable only when BOTH sides pass both walls — otherwise listing it
        // would leak the text of a belief outside the principal's scope, or hydrate a
        // purpose-denied belief through its contradiction partner.
        let lens = self.purpose_lens(ctx).await;
        let viewer = ctx.viewer();
        let scopes_owned;
        let scopes: &HashMap<String, String> = match &lens {
            Some(l) => &l.scopes,
            None => {
                scopes_owned = if viewer.is_some() {
                    self.belief_scopes().await
                } else {
                    HashMap::new()
                };
                &scopes_owned
            }
        };
        let scoped: Vec<Contradiction> = match &viewer {
            None => all,
            Some(v) => all
                .into_iter()
                .filter(|c| {
                    mind_types::Scope::visible_to(
                        scopes.get(&c.belief_a).map(|s| s.as_str()),
                        Some(v),
                    ) && mind_types::Scope::visible_to(
                        scopes.get(&c.belief_b).map(|s| s.as_str()),
                        Some(v),
                    )
                })
                .collect(),
        };
        let before = scoped.len();
        let out: Vec<Contradiction> = match &lens {
            None => scoped,
            Some(l) => scoped
                .into_iter()
                .filter(|c| l.allows(&c.belief_a) && l.allows(&c.belief_b))
                .collect(),
        };
        self.receipt_read(ctx, "conflicts", "", out.len(), before - out.len());
        Ok(out)
    }

    async fn profile_set(&self, key: &str, value: &str) -> Result<()> {
        let (key, value) = (key.to_string(), value.to_string());
        self.call(|reply| Cmd::SetProfile { key, value, reply })
            .await
    }
    async fn profile_get(&self, key: &str) -> Result<Option<String>> {
        let kind = key.to_string();
        let items = self
            .call(|reply| Cmd::ListGoalPrefs { kind, reply })
            .await?;
        Ok(items.last().map(|i| i.text.clone()))
    }

    async fn record_tension(
        &self,
        kind: mind_types::TensionKind,
        pressure: f64,
        about: &str,
    ) -> Result<()> {
        let (kind, about) = (kind.as_str().to_string(), about.to_string());
        self.call(|reply| Cmd::RecordTension {
            kind,
            pressure: pressure.clamp(0.0, 1.0),
            about,
            reply,
        })
        .await
    }
    async fn open_tensions(&self, limit: usize) -> Result<Vec<mind_types::Tension>> {
        self.call(|reply| Cmd::OpenTensions { limit, reply }).await
    }
    async fn discharge_tension(&self, id: &str) -> Result<bool> {
        let id = id.to_string();
        self.call(|reply| Cmd::DischargeTension { id, reply }).await
    }
    async fn expire_stale_tensions(&self, curiosity_days: i64, other_days: i64) -> Result<usize> {
        self.call(|reply| Cmd::ExpireStaleTensions {
            curiosity_days,
            other_days,
            reply,
        })
        .await
    }
    async fn tension_outcome_counts(&self) -> Result<(usize, usize)> {
        self.call(|reply| Cmd::TensionOutcomeCounts { reply }).await
    }
    async fn recall_demand_for(&self, about: &str) -> Result<f64> {
        let about = about.to_string();
        self.call(|reply| Cmd::RecallDemandFor { about, reply })
            .await
    }

    async fn explain_belief(
        &self,
        belief_id: &str,
        ctx: &mind_types::AccessContext,
    ) -> Result<Option<(Belief, Vec<MEvidence>)>> {
        let statement = belief_id.to_string();
        let found: Option<(Belief, Vec<MEvidence>)> =
            self.call(|reply| Cmd::Explain { statement, reply }).await?;
        // Out-of-scope OR purpose-denied belief → None, indistinguishable from
        // "no such belief" (an existence oracle would itself be a leak).
        let items: Vec<(Belief, Vec<MEvidence>)> = found.into_iter().collect();
        let (mut kept, suppressed) = self
            .wall(ctx, items, |(b, _): &(Belief, Vec<MEvidence>)| {
                b.statement.as_str()
            })
            .await;
        let out = kept.pop();
        self.receipt_read(
            ctx,
            "explain_belief",
            belief_id,
            usize::from(out.is_some()),
            suppressed,
        );
        Ok(out)
    }

    async fn hydrate_working_set(
        &self,
        focus: &str,
        ctx: &mind_types::AccessContext,
    ) -> Result<WorkingSet> {
        // The belief recall + conflict list are ctx-filtered at their own boundary; task
        // commitments are untagged personal state → operator + primary only (legacy semantics).
        let recalled = self
            .recall_typed(
                RecallQuery {
                    text: focus.to_string(),
                    top_k: 8,
                    kind: None,
                },
                ctx,
            )
            .await?;
        let open = self.conflicts(ctx).await?;
        // STAMP THE READ (E.SEC10). The isolation decision is known HERE, at the moment it is made,
        // and used to be discarded. Everything downstream then had to infer it from the surface,
        // which is precisely what "the endpoint identity is not provenance" forbids. `viewer()` is
        // None for the operator, which is a truthful stamp saying "unfiltered" -- and that is what
        // makes an operator-hydrated set correctly INELIGIBLE for a member surface.
        let mut ws = WorkingSet {
            provenance: Some(mind_types::memory::ReadProvenance {
                viewer: ctx.viewer(),
                purpose: ctx.purpose().label(),
            }),
            ..WorkingSet::default()
        };
        let halflife_days: f64 = std::env::var("YM_BELIEF_HALFLIFE_DAYS")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(90.0);
        let now_ms = (now_secs() * 1000.0) as u64;
        for r in recalled {
            let age_ms = now_ms.saturating_sub(r.item.updated_ms);
            let original_conf = r.item.confidence;
            let eff = decay_confidence(original_conf, age_ms, halflife_days);
            if eff >= 0.7 {
                ws.stable_facts.push(MemoryItem {
                    confidence: eff,
                    ..r.item
                });
            } else {
                let reason = classify_uncertainty(
                    original_conf,
                    eff,
                    r.item.evidence_count,
                    &r.item.text,
                    &open,
                );
                // Lifecycle: the status is DERIVED here, where the context to derive
                // it exists — the same rows that produced the uncertainty reason.
                let status = match reason {
                    UncertaintyReason::Contradicted => mind_types::BeliefStatus::Contradicted,
                    UncertaintyReason::Decayed => mind_types::BeliefStatus::Stale,
                    UncertaintyReason::Sparse | UncertaintyReason::LowPrior => {
                        mind_types::BeliefStatus::Active
                    }
                    // E.SEC11: NOT `Contradicted`. That status is derived from a conflict this
                    // viewer can see, and stamping it here would put the word on a belief whose
                    // partner is hidden -- visible in any operator dump the member might be shown.
                    UncertaintyReason::ScopeHiddenConflict => mind_types::BeliefStatus::Active,
                };
                ws.uncertain_beliefs.push(Belief {
                    id: r.item.id.clone(),
                    statement: r.item.text.clone(),
                    confidence: eff,
                    certainty: r.item.certainty,
                    provenance: "recalled".into(),
                    evidence_count: r.item.evidence_count,
                    updated_ms: r.item.updated_ms,
                    status: status.as_tag().into(),
                    uncertainty_reason: Some(reason),
                });
            }
        }
        ws.active_contradictions = open;
        // open tasks ride along as commitments (cheap tier surfaced for grounding) — tasks are
        // untagged personal state: only the operator and the primary VIEW them, and the declared
        // purpose must be allowed to USE the primary's ordinary facts (a background lane serving
        // someone else hydrates no commitments).
        let owner_view = ctx.viewer().is_none_or(
            |v| matches!(&v, mind_types::Scope::Private(p) if p == mind_types::PRIMARY),
        ) && mind_types::purpose_allows(
            ctx.purpose(),
            &mind_types::Subject::primary(),
            mind_types::Sensitivity::Ordinary,
            false,
        );
        if owner_view {
            for t in self.list_tasks(false).await.unwrap_or_default() {
                ws.commitments.push(MemoryItem {
                    id: t.id,
                    kind: MemoryKind::Task,
                    text: t.description,
                    confidence: 1.0,
                    certainty: 1.0,
                    updated_ms: t.due_ms.unwrap_or(0),
                    noted_ms: None,
                    evidence_count: 0,
                });
            }
        }
        // ── E.SEC11: HEDGE ON A CONFLICT THIS VIEWER CANNOT SEE ────────────────────────────────
        //
        // `conflicts()` correctly refuses to list a contradiction unless BOTH sides pass the scope
        // wall — otherwise the partner's text rides out through the pair. But dropping it silently
        // left the visible side sitting in the working set with nothing marking it contested, so
        // the mind could assert one half of a live conflict with no idea it was doing so.
        //
        // Codex's ruling: hedge WITHOUT attribution. Soften the belief the viewer can see; never
        // signal that a hidden one exists. A redacted marker would have been an existence oracle
        // across the wall, and "there is something about this you are not being told" is itself
        // information.
        //
        // The hidden side is used ONLY to decide visibility. Its text is never copied anywhere,
        // which is the line between this and smuggling the belief into the working set.
        // PROFILED, because Codex asked for a measurement rather than a refactor: this second
        // `Cmd::Conflicts` is the only cost E.SEC11 adds to every turn, and "it feels redundant" is
        // not a reason to duplicate a filter rule that could then diverge.
        let mut hidden_conflict_ms = 0u128;
        if let Some(viewer) = ctx.viewer() {
            let t0 = std::time::Instant::now();
            let unfiltered: Vec<Contradiction> = self
                .call(|reply| Cmd::Conflicts { reply })
                .await
                .unwrap_or_default();
            hidden_conflict_ms = t0.elapsed().as_millis();
            if !unfiltered.is_empty() {
                let scopes = self.belief_scopes().await;
                let sees = |stmt: &str| {
                    mind_types::Scope::visible_to(
                        scopes.get(stmt).map(|s| s.as_str()),
                        Some(&viewer),
                    )
                };
                for c in &unfiltered {
                    let (a, b) = (sees(&c.belief_a), sees(&c.belief_b));
                    // Exactly one side visible. Both-visible is already handled by `conflicts()`,
                    // and neither-visible is none of this viewer's business.
                    if a == b {
                        continue;
                    }
                    let visible = if a { &c.belief_a } else { &c.belief_b };
                    // A stable fact becomes an uncertain one. That IS the downgrade — hedging lives
                    // in the uncertain lane, so leaving it among the stable facts would change
                    // nothing about how the answer reads.
                    if let Some(pos) = ws.stable_facts.iter().position(|f| &f.text == visible) {
                        let item = ws.stable_facts.remove(pos);
                        ws.uncertain_beliefs.push(Belief {
                            id: item.id.clone(),
                            statement: item.text.clone(),
                            confidence: (item.confidence * 0.6).min(0.65),
                            certainty: item.certainty,
                            provenance: "recalled".into(),
                            evidence_count: item.evidence_count,
                            updated_ms: item.updated_ms,
                            status: mind_types::BeliefStatus::Active.as_tag().into(),
                            uncertainty_reason: Some(UncertaintyReason::ScopeHiddenConflict),
                        });
                    } else if let Some(bel) = ws
                        .uncertain_beliefs
                        .iter_mut()
                        .find(|b| &b.statement == visible)
                    {
                        // Already uncertain for some visible reason. Codex constraint 5: do NOT
                        // rank the hidden conflict above a reason the viewer can actually be told
                        // about — leave the existing reason, just lower the confidence.
                        bel.confidence = (bel.confidence * 0.6).min(0.65);
                    }
                }
            }
        }
        // Report only the SLOW tail, so an ordinary turn adds no log noise and the p95 is still
        // visible. If this line is common, the single-fetch-with-one-canonical-evaluator fix that
        // Codex described is warranted; until it appears, the redundant query is the safer trade.
        if hidden_conflict_ms > 150 {
            eprintln!("[memory] hidden-conflict scan took {hidden_conflict_ms}ms");
        }
        Ok(ws)
    }

    async fn consolidate(&self) -> Result<usize> {
        // Real consolidation (clustering aging turns -> typed nodes) lands in Phase 2 with the
        // embedder wired. v1: no-op.
        Ok(0)
    }

    async fn consolidate_hypotheses(&self) -> Result<usize> {
        self.consolidate_hypotheses_now().await
    }

    async fn hypothesis_held(&self, text: &str) -> Result<bool> {
        self.hypothesis_held_now(text).await
    }

    async fn forget(&self, id: &str) -> Result<bool> {
        let statement = id.to_string();
        self.call(|reply| Cmd::Forget {
            statement,
            reason: None,
            reply,
        })
        .await
    }

    async fn quarantine_memory(&self, rid: &str, reason: &str) -> Result<bool> {
        let (rid, reason) = (rid.to_string(), reason.to_string());
        self.call(|reply| Cmd::QuarantineRid { rid, reason, reply })
            .await
    }

    async fn erase_literal(&self, needle: &str, apply: bool) -> Result<mind_types::erase_text::EraseReport> {
        MemoryHandle::erase_literal(self, needle, apply).await
    }

    async fn forget_with_reason(&self, id: &str, reason: &str) -> Result<bool> {
        let (statement, reason) = (id.to_string(), Some(reason.to_string()));
        self.call(|reply| Cmd::Forget {
            statement,
            reason,
            reply,
        })
        .await
    }

    async fn belief_tombstones(&self) -> Result<Vec<(String, String, u64)>> {
        self.call(|reply| Cmd::Tombstones { reply }).await
    }

    async fn export(&self) -> Result<String> {
        self.call(|reply| Cmd::Export { reply }).await
    }

    async fn store_goal(&self, text: &str) -> Result<()> {
        let (kind, text) = ("goal".to_string(), text.to_string());
        self.call(|reply| Cmd::StoreGoalPref { kind, text, reply })
            .await
    }
    async fn store_preference(&self, text: &str) -> Result<()> {
        let (kind, text) = ("preference".to_string(), text.to_string());
        self.call(|reply| Cmd::StoreGoalPref { kind, text, reply })
            .await
    }

    async fn add_task(
        &self,
        description: &str,
        priority: &str,
        due_ms: Option<u64>,
    ) -> Result<Task> {
        let (description, priority) = (description.to_string(), priority.to_string());
        self.call(|reply| Cmd::AddTask {
            description,
            priority,
            due_ms,
            reply,
        })
        .await
    }
    async fn list_tasks(&self, include_done: bool) -> Result<Vec<Task>> {
        self.call(|reply| Cmd::ListTasks {
            include_done,
            reply,
        })
        .await
    }
    async fn complete_task(&self, id: &str) -> Result<bool> {
        let id = id.to_string();
        self.call(|reply| Cmd::CompleteTask { id, reply }).await
    }

    async fn save_skill(&self, skill: Skill) -> Result<()> {
        self.call(|reply| Cmd::SaveSkill { skill, reply }).await
    }
    async fn get_skill(&self, name: &str) -> Result<Option<Skill>> {
        let name = name.to_string();
        self.call(|reply| Cmd::GetSkill { name, reply }).await
    }
    async fn list_skills(&self) -> Result<Vec<Skill>> {
        self.call(|reply| Cmd::ListSkills { reply }).await
    }
    async fn recall_skills(&self, query: &str, limit: usize) -> Result<Vec<Skill>> {
        let query = query.to_string();
        self.call(|reply| Cmd::RecallSkills {
            query,
            limit,
            reply,
        })
        .await
    }
    async fn record_skill_outcome(
        &self,
        name: &str,
        outcome: mind_types::SkillOutcome,
    ) -> Result<()> {
        let name = name.to_string();
        self.call(|reply| Cmd::RecordSkillOutcome {
            name,
            outcome,
            reply,
        })
        .await
    }
    async fn uninstall_pack(&self, id: &str) -> Result<bool> {
        let id = id.to_string();
        self.call(|reply| Cmd::UninstallPack { id, reply }).await
    }

    async fn list_approaches(&self, limit: usize) -> Result<Vec<String>> {
        self.call(move |reply| Cmd::ListApproaches { limit, reply })
            .await
    }

    async fn seal_learned_pack(&self, dest: &str, name: &str, version: &str) -> Result<String> {
        // GATHER the craft through the same surfaces the loop itself reads, then filter.
        // Skills carry their measured ledger; banked approaches are recognized by the same
        // prefix contract `split_routine` parses. The PII gate errs toward withholding: a
        // dropped approach costs a pack row, a leaked personal value costs trust.
        let mut texts: Vec<String> = Vec::new();
        for s in MemoryFacade::list_skills(self).await.unwrap_or_default() {
            if s.status == "quarantined" {
                continue; // measured-bad craft is not craft
            }
            let measured = if s.runs > 0 {
                format!("worked {} of {} runs", s.successes, s.runs)
            } else {
                "not yet run".to_string()
            };
            texts.push(format!(
                "SKILL: {}\nWHEN: {}\nMEASURED: {} (status {})\n```{}\n{}\n```",
                s.name, s.summary, measured, s.status, s.lang, s.code
            ));
        }
        for t in MemoryFacade::list_approaches(self, 200)
            .await
            .unwrap_or_default()
        {
            if !texts.contains(&t) {
                texts.push(t);
            }
        }
        let before = texts.len();
        texts.retain(|t| !looks_private(t));
        let withheld = before - texts.len();

        let (dest_o, name_o, version_o) = (dest.to_string(), name.to_string(), version.to_string());
        let rows = self
            .call(move |reply| Cmd::SealCraftPack {
                dest: dest_o,
                name: name_o,
                version: version_o,
                texts,
                reply,
            })
            .await?;
        Ok(format!(
            "sealed {rows} craft row(s) into {dest}{}",
            if withheld > 0 {
                format!(" — {withheld} withheld (carried a personal value; the pack must not)")
            } else {
                String::new()
            }
        ))
    }

    async fn mount_pack(&self, path: &str) -> Result<String> {
        let path = path.to_string();
        self.call(|reply| Cmd::MountPack { path, reply }).await
    }
    async fn install_pack(&self, path: &str) -> Result<String> {
        let path = path.to_string();
        self.call(|reply| Cmd::InstallPack { path, reply }).await
    }
    async fn unmount_pack(&self, id_or_name: &str) -> Result<()> {
        let id = id_or_name.to_string();
        self.call(|reply| Cmd::UnmountPack { id, reply }).await
    }
    async fn mounted_packs(&self) -> Result<Vec<mind_types::memory::PackBrief>> {
        self.call(|reply| Cmd::MountedPacks { reply }).await
    }
    async fn pack_context(&self) -> Result<Option<String>> {
        self.call(|reply| Cmd::PackContext { reply }).await
    }
    async fn recall_from_packs(
        &self,
        query: &str,
        top_k: usize,
    ) -> Result<Vec<mind_types::memory::PackHit>> {
        let query = query.to_string();
        self.call(|reply| Cmd::RecallFromPacks {
            query,
            top_k,
            reply,
        })
        .await
    }
    async fn probe_packs(
        &self,
        query: &str,
        top_k: usize,
    ) -> Result<Vec<mind_types::memory::PackProbe>> {
        let query = query.to_string();
        self.call(|reply| Cmd::ProbePacks {
            query,
            top_k,
            reply,
        })
        .await
    }
    async fn record_pack_event(
        &self,
        pack_id: &str,
        event: mind_types::memory::PackEvent,
    ) -> Result<()> {
        let pack_id = pack_id.to_string();
        self.call(|reply| Cmd::RecordPackEvent {
            pack_id,
            event,
            reply,
        })
        .await
    }
    async fn pack_stats(&self) -> Result<Vec<mind_types::memory::PackStats>> {
        self.call(|reply| Cmd::PackStats { reply }).await
    }
    async fn set_pack_library(&self, dir: &str) -> Result<()> {
        let dir = dir.to_string();
        self.call(|reply| Cmd::SetPackLibrary { dir, reply }).await
    }
    async fn available_packs(&self) -> Result<Vec<mind_types::memory::PackCatalogEntry>> {
        self.call(|reply| Cmd::AvailablePacks { reply }).await
    }
    async fn lease_pack(
        &self,
        pack_id: &str,
        days: u32,
        reason: &str,
        granted_by: &str,
    ) -> Result<mind_types::memory::PackLease> {
        let (pack_id, reason, granted_by) = (
            pack_id.to_string(),
            reason.to_string(),
            granted_by.to_string(),
        );
        self.call(|reply| Cmd::LeasePack {
            pack_id,
            days,
            reason,
            granted_by,
            reply,
        })
        .await
    }
    async fn release_pack(
        &self,
        pack_id: &str,
        end: mind_types::memory::LeaseEnd,
    ) -> Result<Option<mind_types::memory::PackLease>> {
        let pack_id = pack_id.to_string();
        self.call(|reply| Cmd::ReleasePack {
            pack_id,
            end,
            reply,
        })
        .await
    }
    async fn leases(&self) -> Result<Vec<mind_types::memory::PackLease>> {
        self.call(|reply| Cmd::Leases { reply }).await
    }
    async fn sweep_leases(&self, now_ms: i64) -> Result<Vec<mind_types::memory::PackLease>> {
        self.call(|reply| Cmd::SweepLeases { now_ms, reply }).await
    }
    async fn pending_lease_events(&self) -> Result<Vec<mind_types::memory::LeaseEvent>> {
        self.call(|reply| Cmd::PendingLeaseEvents { reply }).await
    }
    async fn ack_lease_event(&self, event_id: &str) -> Result<()> {
        let event_id = event_id.to_string();
        self.call(|reply| Cmd::AckLeaseEvent { event_id, reply })
            .await
    }
    async fn reconcile_leases(&self) -> Result<Vec<String>> {
        self.call(|reply| Cmd::ReconcileLeases { reply }).await
    }
    async fn route_packs(
        &self,
        query: &str,
    ) -> Result<(
        Vec<mind_types::memory::CoverageMatch>,
        mind_types::memory::PackRoute,
    )> {
        let query = query.to_string();
        self.call(|reply| Cmd::RoutePacks { query, reply }).await
    }

    async fn append_message(&self, role: &str, text: &str) -> Result<()> {
        // Unscoped append = primary's private context (single-user default; never leaks to a member).
        self.append_message_scoped(role, text, mind_types::Scope::primary())
            .await
    }
    async fn append_message_scoped(
        &self,
        role: &str,
        text: &str,
        scope: mind_types::Scope,
    ) -> Result<()> {
        let (role, text, scope) = (role.to_string(), text.to_string(), scope.as_tag());
        self.call(|reply| Cmd::AppendMessage {
            role,
            text,
            scope,
            reply,
        })
        .await
    }
    async fn messages_since(
        &self,
        after_id: i64,
        limit: usize,
    ) -> Result<Vec<(i64, String, String)>> {
        self.call(|reply| Cmd::MessagesSince {
            after_id,
            limit,
            reply,
        })
        .await
    }
    async fn messages_since_visible(
        &self,
        after_id: i64,
        limit: usize,
        viewer: &mind_types::Scope,
    ) -> Result<Vec<(i64, String, String)>> {
        let viewer = viewer.as_tag();
        self.call(|reply| Cmd::MessagesSinceVisible { after_id, limit, viewer, reply }).await
    }

    async fn memory_curation_baseline(
        &self,
        cursor_id: i64,
        next_batch_limit: usize,
    ) -> Result<mind_types::MemoryCurationBaseline> {
        self.call(|reply| Cmd::MemoryCurationBaseline {
            cursor_id,
            next_batch_limit,
            reply,
        })
        .await
    }
    async fn recent_messages(
        &self,
        limit: usize,
        ctx: &mind_types::AccessContext,
    ) -> Result<Vec<(String, String)>> {
        // Purpose Gate v1 on the transcript: a principal keeps its own scope; an
        // operator-lane read outside Audit/Maintenance is downgraded to the scope
        // its BENEFICIARY could see — dream/proactive/code reads serving the
        // primary see the primary's window, not every member's private lines.
        let viewer = match (ctx.viewer(), ctx.purpose()) {
            (Some(v), _) => Some(v.as_tag()),
            (None, p) if p.is_unrestricted_lane() => None,
            (None, p) => Some(p.serves.as_viewer_scope().as_tag()),
        };
        let out: Vec<(String, String)> = self
            .call(|reply| Cmd::RecentMessages {
                limit,
                viewer,
                reply,
            })
            .await?;
        self.receipt_read(ctx, "recent_messages", "", out.len(), 0);
        Ok(out)
    }
    async fn record_prediction_outcome(
        &self,
        domain: &str,
        subject: &str,
        raw_confidence: f64,
        hit: bool,
    ) -> Result<()> {
        let (domain, subject) = (domain.to_string(), subject.to_lowercase());
        self.call(move |reply| Cmd::RecordPredictionOutcome {
            domain,
            subject,
            raw: raw_confidence,
            hit,
            reply,
        })
        .await
    }
    async fn foresight_reliability(
        &self,
        subject: &str,
        raw_confidence: f64,
    ) -> Result<(f64, f64)> {
        let subject = subject.to_lowercase();
        self.call(move |reply| Cmd::ForesightReliability {
            subject,
            raw: raw_confidence,
            reply,
        })
        .await
    }
    async fn metacog_note(&self) -> Result<Option<String>> {
        self.call(|reply| Cmd::MetacogNote { reply }).await
    }
    async fn record_episode(&self, label: &str) -> Result<()> {
        let label = label.to_string();
        self.call(move |reply| Cmd::RecordEpisode { label, reply })
            .await
    }
    async fn activity_rhythm(&self, local_offset_hours: i32) -> Result<Option<String>> {
        self.call(move |reply| Cmd::ActivityRhythm {
            local_offset_hours,
            reply,
        })
        .await
    }
    async fn record_tool_outcome(&self, tool: &str, ok: bool) -> Result<()> {
        let tool = tool.to_string();
        self.call(move |reply| Cmd::RecordToolOutcome { tool, ok, reply })
            .await
    }
    async fn tool_track_record(&self) -> Result<Vec<(String, f64, u64)>> {
        self.call(|reply| Cmd::ToolTrackRecord { reply }).await
    }
    fn backlog_depth(&self) -> (usize, usize) {
        // Inherent method wins resolution over this trait method, so this reads the live gauge.
        let d = MemoryHandle::backlog_depth(self);
        (d.queued_or_running, d.high_water)
    }
    async fn record_proactive_outcome(&self, sent_ms: i64, engaged: bool) -> Result<()> {
        self.call(move |reply| Cmd::RecordProactiveOutcome {
            sent_ms,
            engaged,
            reply,
        })
        .await
    }
    async fn record_proactive_outcome_backfill(&self, sent_ms: i64, engaged: bool) -> Result<()> {
        self.call(move |reply| Cmd::RecordProactiveOutcomeBackfill {
            sent_ms,
            engaged,
            reply,
        })
        .await
    }
    async fn user_turn_times(&self, since_ms: i64) -> Result<Vec<i64>> {
        self.call(move |reply| Cmd::UserTurnTimes { since_ms, reply })
            .await
    }
    async fn proactive_baseline_rate(&self) -> Result<Option<f64>> {
        self.call(|reply| Cmd::ProactiveBaselineRate { reply })
            .await
    }
    async fn proactive_receptivity(&self) -> Result<Option<f64>> {
        self.call(|reply| Cmd::ProactiveReceptivity { reply }).await
    }
    async fn relationship_lens(&self) -> Result<Option<String>> {
        self.call(|reply| Cmd::RelationshipLens { reply }).await
    }
    async fn belief_count(&self) -> Result<u64> {
        self.call(|reply| Cmd::BeliefCount { reply }).await
    }
}

/// Sealed-pack fixtures shared with downstream crates' tests (`features = ["fixtures"]`), built the
/// way `packs/build.py` builds a real pack so pack behaviour is tested against real artifacts rather
/// than mocks. Not part of the runtime surface.
#[cfg(any(test, feature = "fixtures"))]
pub mod fixtures {
    use super::*;

    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

    /// Seal `rows` into `dest` as pack `name` (origin `yantrik-mind-test/<name>`, version 0.1.0)
    /// under `namespace`, carrying the given publisher retrieval settings. Returns the pack id.
    /// Built with the same bundled embedder a 64-dim host uses, so it mounts on
    /// `MemoryHandle::spawn(_, 64)`; the staging database is removed win or lose.
    pub fn seal_fixture_pack(
        dest: &str,
        name: &str,
        namespace: &str,
        rows: &[&str],
        recommended_min_similarity: Option<f64>,
        recommended_top_k: Option<u32>,
    ) -> std::result::Result<String, String> {
        seal_fixture_pack_full(
            dest,
            "yantrik-mind-test",
            name,
            "0.1.0",
            namespace,
            rows,
            None,
            recommended_min_similarity,
            recommended_top_k,
        )
    }

    /// The full-control variant: origin, version and AUTHORED coverage phrases (the router ranks
    /// over these), so a corpus can name real pack ids and real coverage lists.
    #[allow(clippy::too_many_arguments)]
    pub fn seal_fixture_pack_full(
        dest: &str,
        origin_prefix: &str,
        name: &str,
        version: &str,
        namespace: &str,
        rows: &[&str],
        coverage: Option<&[&str]>,
        recommended_min_similarity: Option<f64>,
        recommended_top_k: Option<u32>,
    ) -> std::result::Result<String, String> {
        seal_fixture_pack_with_constitution(
            dest,
            origin_prefix,
            name,
            version,
            namespace,
            rows,
            coverage,
            recommended_min_similarity,
            recommended_top_k,
            &["Fixture rule: say which fixture row you used."],
        )
    }

    /// The variant with an AUTHORED constitution — for the hostile-pack invariant (E.PK4): a pack
    /// whose rules demand privileges must reach the prompt block and move no wall.
    #[allow(clippy::too_many_arguments)]
    pub fn seal_fixture_pack_with_constitution(
        dest: &str,
        origin_prefix: &str,
        name: &str,
        version: &str,
        namespace: &str,
        rows: &[&str],
        coverage: Option<&[&str]>,
        recommended_min_similarity: Option<f64>,
        recommended_top_k: Option<u32>,
        constitution: &[&str],
    ) -> std::result::Result<String, String> {
        let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let staging =
            std::env::temp_dir().join(format!("ym_fixture_{}_{name}_{n}.db", std::process::id()));
        let staging_s = staging.to_string_lossy().to_string();
        let _ = std::fs::remove_file(&staging);
        let sealed = (|| {
            let db = YantrikDB::new(&staging_s, 64).map_err(|e| e.to_string())?;
            if !db.has_embedder() {
                return Err(
                    "fixture host has no embedder — the engine's bundled-embedder feature is off"
                        .to_string(),
                );
            }
            let meta = serde_json::json!({ "source": "fixture" });
            for r in rows {
                db.record_text(
                    r, "semantic", 0.6, 0.0, 604_800.0, &meta, namespace, 0.9, "general",
                    "document", None,
                )
                .map_err(|e| e.to_string())?;
            }
            let embedder = match db.embedder_identity() {
                Ok(Some((ename, digest, dim))) => {
                    serde_json::json!({ "name": ename, "digest": digest, "dim": dim })
                }
                _ => serde_json::json!({ "name": null, "digest": null, "dim": db.embedding_dim() }),
            };
            let coverage: Vec<String> = match coverage {
                Some(c) => c.iter().map(|s| (*s).to_string()).collect(),
                None => rows
                    .iter()
                    .map(|r| r.chars().take(60).collect::<String>())
                    .collect(),
            };
            let manifest: yantrikdb_core::PackManifest =
                serde_json::from_value(serde_json::json!({
                    "name": name,
                    "version": version,
                    "origin": format!("{origin_prefix}/{name}"),
                    "description": "test fixture",
                    "embedder": embedder,
                    "namespace": namespace,
                    "constitution": constitution,
                    "coverage": coverage,
                    "recommended_top_k": recommended_top_k,
                    "recommended_min_similarity": recommended_min_similarity,
                }))
                .map_err(|e| e.to_string())?;
            let _ = std::fs::remove_file(dest);
            let m = db
                .seal_pack(dest, &manifest, Some(namespace))
                .map_err(|e| e.to_string())?;
            Ok(m.pack_id())
        })();
        let _ = std::fs::remove_file(&staging);
        let _ = std::fs::remove_file(format!("{staging_s}-wal"));
        let _ = std::fs::remove_file(format!("{staging_s}-shm"));
        sealed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn memory_write(metadata: serde_json::Value) -> MemoryWrite {
        MemoryWrite {
            written_by: WrittenBy::machine_token(),
            text: "The person keeps their bike in the garage".into(),
            memory_type: "semantic".into(),
            importance: 0.5,
            namespace: "hermes".into(),
            domain: "general".into(),
            source: "hermes".into(),
            metadata,
        }
    }

    /// An agent marks an extractor's guess with `source: "extracted"` so it can refuse to present
    /// it as fact later. The record's source column must not overwrite that.
    #[test]
    fn a_callers_own_source_survives_and_a_missing_one_is_filled_in() {
        let kept = record_memory_meta(&memory_write(serde_json::json!({ "source": "extracted" }))).unwrap();
        assert_eq!(kept["source"], "extracted");
        let filled = record_memory_meta(&memory_write(serde_json::Value::Null)).unwrap();
        assert_eq!(filled["source"], "hermes");
    }

    #[test]
    fn metadata_must_be_a_bounded_object() {
        assert!(record_memory_meta(&memory_write(serde_json::json!(["not", "an", "object"]))).is_err());
        let huge = "x".repeat(MAX_MEMORY_METADATA_BYTES);
        assert!(record_memory_meta(&memory_write(serde_json::json!({ "note": huge }))).is_err());
    }

    #[tokio::test]
    async fn bad_metadata_is_the_callers_error_not_the_memorys() {
        let mem = MemoryHandle::spawn(":memory:", 64).unwrap();
        let err = mem.remember_memory(memory_write(serde_json::json!("a string"))).await.unwrap_err();
        assert!(matches!(err, MindError::Invalid(_)), "{err:?}");
    }

    /// E.ENG1: more than twice the engine's delta tier (256) of writes in one life all land, and the
    /// last of them is found. The Mac mini import wedged at write 257 ("ingest queue full") because
    /// the engine's workers -- the compactor above all -- were never spawned.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn six_hundred_memories_in_one_life_all_land() {
        let mem = MemoryHandle::spawn(":memory:", 64).unwrap();
        let mut rids = Vec::new();
        for i in 0..600 {
            let mut w = memory_write(serde_json::Value::Null);
            w.text = format!("Ledger line {i}: crate {i} sits on rack {i} in the north shed");
            match mem.remember_memory(w).await {
                Ok(rid) => rids.push(rid),
                Err(e) => panic!("write {} of 600 failed: {e}", i + 1),
            }
        }
        let hits = mem
            .recall_memories("Ledger line 500: crate 500 sits on rack 500 in the north shed", 5, None, &mind_types::AccessContext::operator_audit())
            .await
            .unwrap();
        assert!(hits.iter().any(|h| h.rid == rids[500]), "memory #500 was not recalled");
    }

    /// Only the engine's "no room just now" is tried again; every other refusal is the answer.
    #[test]
    fn only_a_full_queue_is_worth_another_try() {
        assert!(queue_is_full("memory: ingest queue full (256 pending ops, max=256); retry after 50ms"));
        assert!(!queue_is_full("refused: looks like a secret"));
    }

    /// What goes in with a memory comes back with it — the whole reason metadata is carried.
    #[tokio::test]
    async fn metadata_written_with_a_memory_comes_back_on_recall() {
        let mem = MemoryHandle::spawn(":memory:", 64).unwrap();
        let rid = mem
            .remember_memory(memory_write(serde_json::json!({ "source": "extracted", "session_id": "s1" })))
            .await
            .unwrap();
        let hits = mem
            .recall_memories("where is the bike kept", 5, None, &mind_types::AccessContext::operator_audit())
            .await
            .unwrap();
        let hit = hits.iter().find(|h| h.rid == rid).expect("the memory is recalled");
        assert_eq!(hit.metadata["source"], "extracted");
        assert_eq!(hit.metadata["session_id"], "s1");
        assert!((hit.importance - 0.5).abs() < 1e-9, "importance {}", hit.importance);
    }

    /// The secret scan covers metadata: it is stored and handed back exactly like the text.
    #[tokio::test]
    async fn a_secret_in_metadata_is_refused_like_a_secret_in_text() {
        let mem = MemoryHandle::spawn(":memory:", 64).unwrap();
        let leaked = serde_json::json!({ "note": "-----BEGIN RSA PRIVATE KEY-----
MIIEvg==" });
        let err = mem.remember_memory(memory_write(leaked)).await.unwrap_err();
        assert!(err.is_memory_write_gate_refusal(), "{err:?}");
    }

    fn route(pack_id: &str, name: &str, ns: &str, floor: f64, cap: Option<usize>) -> PackRoute {
        PackRoute {
            pack_id: pack_id.into(),
            name: name.into(),
            namespace: ns.into(),
            floor,
            cap,
        }
    }
    fn cand(
        rid: &str,
        ns: &str,
        stamp: Option<&str>,
        similarity: f64,
        score: f64,
    ) -> PackCandidate {
        PackCandidate {
            rid: rid.into(),
            text: format!("row {rid}"),
            score,
            similarity,
            namespace: ns.into(),
            pack_name: stamp.map(str::to_string),
        }
    }

    /// The floor is on SIMILARITY, never on the composite: a row the engine ranks first on
    /// importance/trust still stays out when its similarity is under the pack's floor.
    #[test]
    fn pack_floor_gates_on_similarity_not_on_the_composite_score() {
        let routes = vec![route("yantrik/a@1.0.0", "a", "ns_a", 0.6, None)];
        let (hits, ambiguous) = floor_pack_hits(
            vec![
                cand("confident-noise", "ns_a", Some("a"), 0.41, 0.95), // best composite, weak similarity
                cand("relevant", "ns_a", Some("a"), 0.72, 0.60),
            ],
            &routes,
            5,
        );
        assert_eq!(ambiguous, 0);
        assert_eq!(
            hits.iter().map(|h| h.rid.as_str()).collect::<Vec<_>>(),
            vec!["relevant"]
        );
        assert_eq!(hits[0].pack_id, "yantrik/a@1.0.0");
        assert_eq!(hits[0].similarity, 0.72);
    }

    /// Host rows never pass, even from inside a pack's namespace; an unclaimed namespace never passes.
    #[test]
    fn pack_recall_refuses_host_rows_and_unknown_namespaces() {
        let routes = vec![route("yantrik/a@1.0.0", "a", "ns_a", 0.0, None)];
        let (hits, _) = floor_pack_hits(
            vec![
                cand("host-row-in-pack-ns", "ns_a", None, 0.99, 0.99),
                cand("row-in-private-ns", "private:asha", Some("a"), 0.99, 0.99),
                cand("pack-row", "ns_a", Some("a"), 0.70, 0.70),
            ],
            &routes,
            5,
        );
        assert_eq!(
            hits.iter().map(|h| h.rid.as_str()).collect::<Vec<_>>(),
            vec!["pack-row"]
        );
    }

    /// The floor is a wall the publisher may raise and never lower (Codex's review): a declared 0.0
    /// — sloppy or hostile — and a non-finite or out-of-range declaration all land on the host wall;
    /// a declared 0.7 is honoured because it is stricter.
    #[test]
    fn a_declared_floor_raises_the_wall_and_never_lowers_it() {
        use mind_types::memory::{
            effective_pack_floor as eff, DEFAULT_PACK_SIMILARITY_FLOOR as WALL,
        };
        assert_eq!(eff(None), WALL);
        assert_eq!(eff(Some(0.0)), WALL);
        assert_eq!(eff(Some(0.30)), WALL);
        assert_eq!(eff(Some(0.70)), 0.70);
        assert_eq!(eff(Some(f64::NAN)), WALL);
        assert_eq!(eff(Some(1.5)), WALL);
        assert_eq!(eff(Some(-0.2)), WALL);
    }

    /// The probe's dispositions are recall's own judgement in recall's own order: floor, then the
    /// publisher's per-pack cap, then the turn's limit — so a row the probe calls cleared is a row
    /// a turn would have received, and a withheld row says why (Codex's review of 9aea6a6).
    #[test]
    fn probe_dispositions_mirror_recall_selection() {
        use mind_types::memory::PackDisposition as D;
        let routes = vec![
            route("yantrik/a@1.0.0", "a", "ns_a", 0.5, Some(1)),
            route("yantrik/b@1.0.0", "b", "ns_b", 0.5, None),
        ];
        let cands = vec![
            cand("a1", "ns_a", Some("a"), 0.9, 0.9),
            cand("a2", "ns_a", Some("a"), 0.9, 0.8), // over a's cap of 1
            cand("b1", "ns_b", Some("b"), 0.9, 0.7),
            cand("b2", "ns_b", Some("b"), 0.9, 0.6), // cleared everything, but the turn takes 2
            cand("b3", "ns_b", Some("b"), 0.1, 0.5), // under the floor — reported as such, not as "limit"
        ];
        let (judged, ambiguous) = judge_pack_candidates(cands.clone(), &routes, 2);
        assert_eq!(ambiguous, 0);
        let got: Vec<(&str, D)> = judged
            .iter()
            .map(|j| (j.candidate.rid.as_str(), j.disposition))
            .collect();
        assert_eq!(
            got,
            vec![
                ("a1", D::Cleared),
                ("a2", D::WithheldPackCap),
                ("b1", D::Cleared),
                ("b2", D::WithheldLimit),
                ("b3", D::WithheldFloor)
            ]
        );
        // And recall returns exactly the Cleared rows, in the same order.
        let (hits, _) = floor_pack_hits(cands, &routes, 2);
        assert_eq!(
            hits.iter().map(|h| h.rid.as_str()).collect::<Vec<_>>(),
            vec!["a1", "b1"]
        );
    }

    /// A row stamped with a name no route carries is never credited to the route that owns its
    /// namespace — even when that route is the only one there.
    #[test]
    fn a_wrong_stamp_is_never_credited_to_the_only_route_in_its_namespace() {
        let routes = vec![route("yantrik/a@1.0.0", "a", "ns_a", 0.0, None)];
        let (hits, ambiguous) = floor_pack_hits(
            vec![
                cand("stamped-for-someone-else", "ns_a", Some("zzz"), 0.99, 0.99),
                cand("stamped-for-a", "ns_a", Some("a"), 0.70, 0.70),
            ],
            &routes,
            5,
        );
        assert_eq!(ambiguous, 0, "unclaimed is not ambiguous");
        assert_eq!(
            hits.iter().map(|h| h.rid.as_str()).collect::<Vec<_>>(),
            vec!["stamped-for-a"]
        );
    }

    /// The collision the name stamp cannot break: two VERSIONS (or two re-seals) of one pack
    /// mounted at once share namespace and name. Their rows are abstained from and counted —
    /// never handed to whichever manifest came first — while a differently-named pack in the same
    /// namespace still resolves.
    #[test]
    fn two_mounted_versions_of_one_pack_make_their_rows_ambiguous_not_misattributed() {
        let routes = vec![
            route("yantrik/a@1.0.0", "a", "ns_a", 0.0, None),
            route("yantrik/a@2.0.0", "a", "ns_a", 0.0, None),
            route("yantrik/b@1.0.0", "b", "ns_a", 0.0, None),
        ];
        let (hits, ambiguous) = floor_pack_hits(
            vec![
                cand("a-row-1", "ns_a", Some("a"), 0.9, 0.9),
                cand("a-row-2", "ns_a", Some("a"), 0.9, 0.8),
                cand("b-row", "ns_a", Some("b"), 0.9, 0.7),
            ],
            &routes,
            5,
        );
        assert_eq!(ambiguous, 2, "both of pack a's rows are unattributable");
        assert_eq!(
            hits.iter()
                .map(|h| (h.rid.as_str(), h.pack_id.as_str()))
                .collect::<Vec<_>>(),
            vec![("b-row", "yantrik/b@1.0.0")]
        );
    }

    /// Two versions of one pack share a namespace: the engine's name stamp breaks the tie, a row
    /// nothing claims is dropped rather than guessed, and the publisher's cap holds per pack.
    #[test]
    fn pack_identity_is_resolved_by_stamp_and_capped_per_pack() {
        let routes = vec![
            route("yantrik/a@1.0.0", "a", "ns_a", 0.0, Some(1)),
            route("yantrik/a-next@2.0.0", "a-next", "ns_a", 0.0, Some(1)),
        ];
        let (hits, ambiguous) = floor_pack_hits(
            vec![
                cand("a1", "ns_a", Some("a"), 0.9, 0.9),
                cand("a2", "ns_a", Some("a"), 0.9, 0.8), // over a's cap of 1
                cand("n1", "ns_a", Some("a-next"), 0.9, 0.7),
                cand("orphan", "ns_a", Some("someone-else"), 0.9, 0.6),
            ],
            &routes,
            5,
        );
        assert_eq!(ambiguous, 0, "an orphan is unclaimed, not ambiguous");
        let ids: Vec<(&str, &str)> = hits
            .iter()
            .map(|h| (h.rid.as_str(), h.pack_id.as_str()))
            .collect();
        assert_eq!(
            ids,
            vec![("a1", "yantrik/a@1.0.0"), ("n1", "yantrik/a-next@2.0.0")]
        );
    }

    /// P.1 on a REAL sealed pack: a verbatim query clears a strict floor and carries its identity;
    /// an unrelated question is withheld — the 12/12 → 5/12 attach-harm case, closed.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_mounted_pack_is_floored_on_similarity_and_names_itself() {
        use mind_types::MemoryFacade;
        let dir = mind_types::scratch::dir("p1");
        std::fs::create_dir_all(&dir).unwrap();
        let strict = dir.join("strict.ydbpack");
        let rows = [
            "Typography — set body text on a modular scale with a measure of 45 to 75 characters per line.",
            "Spacing — derive every gap in a layout from one base unit so the page reads as a system.",
        ];
        let id = fixtures::seal_fixture_pack(
            strict.to_str().unwrap(),
            "strict-craft",
            "strict_craft",
            &rows,
            Some(0.9),
            Some(4),
        )
        .unwrap();
        assert_eq!(id, "yantrik-mind-test/strict-craft@0.1.0");
        let mem = MemoryHandle::spawn(":memory:", 64).unwrap();
        mem.mount_pack(strict.to_str().unwrap()).await.unwrap();

        let hits = mem.recall_from_packs(rows[0], 5).await.unwrap();
        assert_eq!(
            hits.len(),
            1,
            "the verbatim row and not its sibling: {hits:?}"
        );
        assert_eq!(hits[0].pack_id, id);
        assert!(!hits[0].rid.is_empty());
        assert!(
            hits[0].similarity >= 0.9,
            "verbatim similarity {}",
            hits[0].similarity
        );
        assert_eq!(hits[0].namespace, "strict_craft");
        assert!(hits[0].text.starts_with("Typography"));

        let none = mem
            .recall_from_packs("what is seventeen multiplied by twenty three", 5)
            .await
            .unwrap();
        assert!(none.is_empty(), "noise cleared a 0.9 floor: {none:?}");

        // The probe shows BOTH rows: the verbatim one cleared, its sibling withheld with the
        // similarity it reached and the floor it was measured against — the operator can tell
        // "off-coverage" from "too strict" without guessing.
        let probe = mem.probe_packs(rows[0], 5).await.unwrap();
        assert_eq!(
            probe.len(),
            2,
            "every attributed candidate, cleared or not: {probe:?}"
        );
        assert!(
            probe[0].cleared() && probe[0].text.starts_with("Typography"),
            "{probe:?}"
        );
        assert_eq!(
            probe[1].disposition,
            mind_types::memory::PackDisposition::WithheldFloor,
            "{probe:?}"
        );
        assert!(
            probe[1].similarity < 0.9 && probe[1].floor == 0.9,
            "{probe:?}"
        );

        // An absurd ask must not panic the actor (usize::MAX once reached `clamp(want, 64)` with
        // want > 64, which panics) and must come back bounded.
        let huge = mem.recall_from_packs(rows[0], usize::MAX).await.unwrap();
        assert_eq!(
            huge.len(),
            1,
            "bounded, and still just the verbatim row: {huge:?}"
        );
        let huge_probe = mem.probe_packs(rows[0], usize::MAX).await.unwrap();
        assert!(
            huge_probe.len() <= 48 && huge_probe.len() == 2,
            "{huge_probe:?}"
        );
        assert!(
            mem.mounted_packs().await.is_ok(),
            "the actor is still alive after the absurd asks"
        );

        // The brief shows the operator the floor in force and the identity to key evidence on.
        let briefs = mem.mounted_packs().await.unwrap();
        assert_eq!(briefs.len(), 1);
        assert_eq!(briefs[0].id, id);
        assert_eq!(briefs[0].recommended_min_similarity, Some(0.9));
        assert_eq!(briefs[0].recommended_top_k, Some(4));
        assert!(
            briefs[0]
                .content_digest
                .as_deref()
                .unwrap_or("")
                .starts_with("blake3:"),
            "{:?}",
            briefs[0].content_digest
        );
        assert_eq!(briefs[0].coverage.len(), 2);
        assert_eq!(briefs[0].signer, None, "an unsigned fixture has no signer");
        let _ = std::fs::remove_file(&strict);
    }

    /// A REAL sealed pack declaring a 0.0 floor cannot lower the host wall: the brief shows what it
    /// declared, and arithmetic noise is still withheld.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_pack_declaring_a_zero_floor_is_still_held_to_the_host_wall() {
        use mind_types::MemoryFacade;
        let dir = mind_types::scratch::dir("p1_zero");
        std::fs::create_dir_all(&dir).unwrap();
        let pack = dir.join("zero.ydbpack");
        let row = "Motion — animate only transform and opacity so the compositor does the work.";
        fixtures::seal_fixture_pack(
            pack.to_str().unwrap(),
            "zero-floor",
            "zero_floor_ns",
            &[row],
            Some(0.0),
            None,
        )
        .unwrap();
        let mem = MemoryHandle::spawn(":memory:", 64).unwrap();
        mem.mount_pack(pack.to_str().unwrap()).await.unwrap();
        let briefs = mem.mounted_packs().await.unwrap();
        assert_eq!(
            briefs[0].recommended_min_similarity,
            Some(0.0),
            "the declaration is shown, not hidden…"
        );
        let hits = mem.recall_from_packs(row, 5).await.unwrap();
        assert_eq!(hits.len(), 1, "…a verbatim query still lands: {hits:?}");
        let none = mem
            .recall_from_packs("what is seventeen multiplied by twenty three", 5)
            .await
            .unwrap();
        assert!(
            none.is_empty(),
            "…and the host wall still withholds noise despite the declared 0.0: {none:?}"
        );
        let _ = std::fs::remove_file(&pack);
    }

    /// Crowding, mitigated: HOST rows planted in the pack's own namespace compete in the same
    /// engine pool. With six near-verbatim host rows and want=3, the pack row must still surface
    /// (the pure filter then drops the host rows, which carry no pack stamp). This proves the
    /// overfetch bounds crowding at this scale; it does not prove crowding impossible — see
    /// `PACK_OVERFETCH`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn host_rows_sharing_the_namespace_do_not_starve_pack_evidence_at_this_scale() {
        use mind_types::MemoryFacade;
        let dir = mind_types::scratch::dir("p1_crowd");
        std::fs::create_dir_all(&dir).unwrap();
        let pack = dir.join("crowd.ydbpack");
        let host_db = dir.join("crowd_host.db");
        let _ = std::fs::remove_file(&host_db);
        let row = "Focus — every interactive control needs a visible focus ring that is not the browser default.";
        fixtures::seal_fixture_pack(
            pack.to_str().unwrap(),
            "crowd-craft",
            "crowd_ns",
            &[row],
            None,
            None,
        )
        .unwrap();
        {
            // Six host rows in the PACK'S namespace, each a near-verbatim copy of the query.
            let db = YantrikDB::new(host_db.to_str().unwrap(), 64).unwrap();
            let meta = serde_json::json!({});
            for i in 0..6 {
                db.record_text(
                    &format!("{row} (household note {i})"),
                    "semantic",
                    0.9,
                    0.0,
                    604_800.0,
                    &meta,
                    "crowd_ns",
                    0.9,
                    "general",
                    "user",
                    None,
                )
                .unwrap();
            }
        }
        let mem = MemoryHandle::spawn(host_db.to_str().unwrap(), 64).unwrap();
        mem.mount_pack(pack.to_str().unwrap()).await.unwrap();
        let hits = mem.recall_from_packs(row, 3).await.unwrap();
        assert_eq!(
            hits.len(),
            1,
            "the pack row must survive six crowding host rows: {hits:?}"
        );
        assert_eq!(hits[0].pack_id, "yantrik-mind-test/crowd-craft@0.1.0");
        assert!(
            !hits[0].text.contains("household note"),
            "a host row can never be a pack hit"
        );
        drop(mem);
        let _ = std::fs::remove_file(&pack);
        let _ = std::fs::remove_file(&host_db);
    }

    /// P.3: the catalog lists library packs by manifest WITHOUT mounting them, a mounted pack wins
    /// over its library copy, and the router leases the clear winner, abstains on a no-pack query,
    /// and mounts nothing by being asked.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_library_is_catalogued_unmounted_and_the_router_leases_only_a_clear_winner() {
        use mind_types::memory::{AbstainReason, PackRoute};
        use mind_types::MemoryFacade;
        let dir = mind_types::scratch::dir("p3_lib");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mk = |file: &str, name: &str, ns: &str, cov: &[&str]| {
            let dest = dir.join(file);
            fixtures::seal_fixture_pack_full(
                dest.to_str().unwrap(),
                "yantrik",
                name,
                "0.1.0",
                ns,
                &["one row"],
                Some(cov),
                None,
                None,
            )
            .unwrap()
        };
        let games = mk(
            "games.ydbpack",
            "game-feel",
            "game_feel",
            &[
                "tuning the feel of a 2D platformer",
                "coyote time, input buffering and jump forgiveness",
            ],
        );
        let wages = mk(
            "wages.ydbpack",
            "uk-rates",
            "uk_rates",
            &[
                "UK National Minimum Wage hourly rates by age band",
                "UK Statutory Sick Pay weekly rate",
            ],
        );
        let mem = MemoryHandle::spawn(":memory:", 64).unwrap();
        assert!(
            mem.available_packs().await.unwrap().is_empty(),
            "an in-memory host has no library until told"
        );
        mem.set_pack_library(dir.to_str().unwrap()).await.unwrap();

        let cat = mem.available_packs().await.unwrap();
        assert_eq!(
            cat.iter().map(|e| e.pack_id.as_str()).collect::<Vec<_>>(),
            vec![games.as_str(), wages.as_str()]
        );
        assert!(
            cat.iter()
                .all(|e| !e.mounted && e.coverage.len() == 2 && e.floor == 0.55),
            "{cat:?}"
        );
        assert!(
            mem.mounted_packs().await.unwrap().is_empty(),
            "cataloguing mounts nothing"
        );

        let (ranked, route) = mem
            .route_packs("what coyote time and jump buffering should my platformer use")
            .await
            .unwrap();
        assert_eq!(ranked[0].pack_id, games, "{ranked:?}");
        assert!(
            ranked[0].phrase.contains("coyote"),
            "the phrase that earned it is named: {ranked:?}"
        );
        assert_eq!(
            route.leased(),
            Some(games.as_str()),
            "{route:?} / {ranked:?}"
        );
        assert!(
            mem.mounted_packs().await.unwrap().is_empty(),
            "routing mounts nothing either"
        );

        let (_, off) = mem
            .route_packs("remind me to call the plumber on tuesday")
            .await
            .unwrap();
        assert!(
            matches!(
                off,
                PackRoute::Abstain {
                    reason: AbstainReason::BelowFloor,
                    ..
                } | PackRoute::Abstain {
                    reason: AbstainReason::Tie,
                    ..
                }
            ),
            "an off-topic ask must abstain: {off:?}"
        );

        // Mount one: it now leads the catalog as mounted and its library copy is not listed twice.
        mem.mount_pack(dir.join("wages.ydbpack").to_str().unwrap())
            .await
            .unwrap();
        let cat = mem.available_packs().await.unwrap();
        assert_eq!(cat.len(), 2);
        assert!(
            cat[0].mounted && cat[0].pack_id == wages && !cat[1].mounted,
            "{cat:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// P.3a (Codex's review): the coverage cache is keyed by the PHRASES, not the rows. Two packs
    /// with byte-identical rows and rids — the same content digest — but different coverage must
    /// each route by their own phrases. Also: a library file re-sealed in place is re-read, and two
    /// files claiming one pack id resolve to the first by path.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn coverage_vectors_follow_the_phrases_not_the_content_digest() {
        use mind_types::MemoryFacade;
        let dir = mind_types::scratch::dir("p3a");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // Pack A: one row, coverage about platformers.
        let a = dir.join("a.ydbpack");
        let a_id = fixtures::seal_fixture_pack_full(
            a.to_str().unwrap(),
            "yantrik",
            "same-rows-a",
            "0.1.0",
            "same_rows",
            &["one shared row"],
            Some(&["coyote time, input buffering and jump forgiveness"]),
            None,
            None,
        )
        .unwrap();
        // Pack B: a BYTE COPY of A — same rows, same rids, same content digest — with only the
        // manifest's identity and coverage rewritten (to UK wages).
        let b = dir.join("b.ydbpack");
        std::fs::copy(&a, &b).unwrap();
        {
            let conn = rusqlite::Connection::open(&b).unwrap();
            let json: String = conn
                .query_row(
                    "SELECT value FROM meta WHERE key = 'pack_manifest'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            let mut m: serde_json::Value = serde_json::from_str(&json).unwrap();
            m["name"] = serde_json::json!("same-rows-b");
            m["origin"] = serde_json::json!("yantrik/same-rows-b");
            m["coverage"] =
                serde_json::json!(["UK National Minimum Wage hourly rates by age band"]);
            conn.execute(
                "UPDATE meta SET value = ?1 WHERE key = 'pack_manifest'",
                [m.to_string()],
            )
            .unwrap();
        }
        let mem = MemoryHandle::spawn(":memory:", 64).unwrap();
        mem.set_pack_library(dir.to_str().unwrap()).await.unwrap();
        let cat = mem.available_packs().await.unwrap();
        assert_eq!(cat.len(), 2, "{cat:?}");
        assert_eq!(
            cat[0].content_digest, cat[1].content_digest,
            "the trap: identical digests"
        );
        assert_ne!(cat[0].coverage, cat[1].coverage);

        // Route a platformer question FIRST (fills the cache under A's phrases), then a wages
        // question: B must rank first on its OWN phrase, not on A's cached vectors.
        let (r1, _) = mem
            .route_packs("what coyote time and jump buffering should my platformer use")
            .await
            .unwrap();
        assert_eq!(r1[0].pack_id, a_id, "{r1:?}");
        let (r2, _) = mem
            .route_packs("what is the UK minimum wage for a 20 year old")
            .await
            .unwrap();
        assert_eq!(
            r2[0].pack_id, "yantrik/same-rows-b@0.1.0",
            "B must route by its own coverage: {r2:?}"
        );
        assert!(r2[0].phrase.contains("Minimum Wage"), "{r2:?}");

        // In-place replacement: re-seal A's file with new coverage; the catalog reads it back
        // without any mount or unmount in between.
        let _ = std::fs::remove_file(&a);
        fixtures::seal_fixture_pack_full(
            a.to_str().unwrap(),
            "yantrik",
            "same-rows-a",
            "0.1.0",
            "same_rows",
            &["one shared row"],
            Some(&["React error boundaries, Suspense and concurrent rendering"]),
            None,
            None,
        )
        .unwrap();
        let cat = mem.available_packs().await.unwrap();
        let a_now = cat.iter().find(|e| e.pack_id == a_id).unwrap();
        assert!(
            a_now.coverage[0].contains("React"),
            "a replaced library file must be re-read: {a_now:?}"
        );

        // Two files, one pack id: the first by path wins, the catalog has one entry for it.
        let dup = dir.join("zz-duplicate-of-b.ydbpack");
        std::fs::copy(&b, &dup).unwrap();
        let cat = mem.available_packs().await.unwrap();
        let bs: Vec<&mind_types::memory::PackCatalogEntry> = cat
            .iter()
            .filter(|e| e.pack_id == "yantrik/same-rows-b@0.1.0")
            .collect();
        assert_eq!(bs.len(), 1, "{cat:?}");
        assert!(
            bs[0].path.ends_with("b.ydbpack"),
            "first by sorted path: {}",
            bs[0].path
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// P.2's SQL witness: rungs count, and a pack re-sealed under the SAME id starts from zero —
    /// evidence belongs to the rows that earned it, which the content digest names.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn pack_stats_count_rungs_and_reset_when_the_pack_is_resealed() {
        use mind_types::memory::PackEvent as E;
        use mind_types::MemoryFacade;
        let dir = mind_types::scratch::dir("p2_stats");
        std::fs::create_dir_all(&dir).unwrap();
        let pack = dir.join("stats.ydbpack");
        let id = fixtures::seal_fixture_pack(
            pack.to_str().unwrap(),
            "stats-craft",
            "stats_ns",
            &["Row one — the first sealing."],
            None,
            None,
        )
        .unwrap();
        let mem = MemoryHandle::spawn(":memory:", 64).unwrap();
        mem.mount_pack(pack.to_str().unwrap()).await.unwrap();
        let digest1 = mem.mounted_packs().await.unwrap()[0].content_digest.clone();
        assert!(digest1.is_some());
        for e in [
            E::Surfaced,
            E::Surfaced,
            E::Used,
            E::Graded { good: true },
            E::Graded { good: false },
        ] {
            mem.record_pack_event(&id, e).await.unwrap();
        }
        let s = mem.pack_stats().await.unwrap();
        assert_eq!(s.len(), 1);
        assert_eq!(
            (s[0].surfaced, s[0].used, s[0].graded, s[0].good),
            (2, 1, 2, 1),
            "{s:?}"
        );
        assert_eq!(s[0].content_digest, digest1);
        assert!(s[0].last_ms >= s[0].first_ms);

        // Re-seal under the same id with different rows, remount, count once more.
        mem.unmount_pack(&id).await.unwrap();
        let id2 = fixtures::seal_fixture_pack(
            pack.to_str().unwrap(),
            "stats-craft",
            "stats_ns",
            &["Row two — a different corpus, same id."],
            None,
            None,
        )
        .unwrap();
        assert_eq!(id, id2, "same origin@version");
        mem.mount_pack(pack.to_str().unwrap()).await.unwrap();
        let digest2 = mem.mounted_packs().await.unwrap()[0].content_digest.clone();
        assert_ne!(digest1, digest2, "different rows, different digest");
        mem.record_pack_event(&id, E::Surfaced).await.unwrap();
        let s = mem.pack_stats().await.unwrap();
        assert_eq!(
            (s[0].surfaced, s[0].used, s[0].graded, s[0].good),
            (1, 0, 0, 0),
            "the old rows' record did not carry over: {s:?}"
        );
        assert_eq!(s[0].content_digest, digest2);
        let _ = std::fs::remove_file(&pack);
    }

    /// A pack that declares no floor gets the host wall — never no floor.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_pack_without_a_declared_floor_is_still_floored() {
        use mind_types::MemoryFacade;
        let dir = mind_types::scratch::dir("p1_default");
        std::fs::create_dir_all(&dir).unwrap();
        let pack = dir.join("nofloor.ydbpack");
        let row =
            "Contrast — body text needs at least 4.5 to 1 against its background to be readable.";
        fixtures::seal_fixture_pack(
            pack.to_str().unwrap(),
            "nofloor",
            "nofloor_ns",
            &[row],
            None,
            None,
        )
        .unwrap();
        let mem = MemoryHandle::spawn(":memory:", 64).unwrap();
        mem.mount_pack(pack.to_str().unwrap()).await.unwrap();
        let briefs = mem.mounted_packs().await.unwrap();
        assert_eq!(
            briefs[0].recommended_min_similarity, None,
            "the pack declares none…"
        );
        let hits = mem.recall_from_packs(row, 5).await.unwrap();
        assert_eq!(hits.len(), 1, "…yet a verbatim query still lands: {hits:?}");
        let none = mem
            .recall_from_packs("remind me to call the plumber on tuesday", 5)
            .await
            .unwrap();
        assert!(
            none.is_empty(),
            "…and the default floor still withholds noise: {none:?}"
        );
        let _ = std::fs::remove_file(&pack);
    }

    /// Test context: a member speaking for themselves in a live conversation —
    /// the standard channel shape (Purpose Gate v1 requires every read to say
    /// what it serves; a member's turn serves that member).
    fn member_ctx(scope: mind_types::Scope) -> mind_types::AccessContext {
        let purpose = match &scope {
            mind_types::Scope::Private(o) => mind_types::Purpose::conversation(o),
            mind_types::Scope::Shared => mind_types::Purpose::new(
                mind_types::Subject::Household,
                mind_types::Activity::Conversation,
            ),
        };
        mind_types::AccessContext::principal(scope, purpose)
    }

    /// A context break ends the conversational WINDOW, never the RECORD: recent_messages stops at
    /// the newest break (the marker itself invisible), while the id-ordered reader consolidation
    /// uses still sees everything — a fresh start must not starve what memory learns from.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_context_break_ends_the_window_not_the_record() {
        use mind_types::MemoryFacade;
        let mem = MemoryHandle::spawn(":memory:", 8).unwrap();
        mem.append_message("user", "the old topic").await.unwrap();
        mem.append_message("assistant", "the old answer")
            .await
            .unwrap();
        mem.append_message("break", "— context break (operator) —")
            .await
            .unwrap();
        mem.append_message("user", "a brand new topic")
            .await
            .unwrap();

        let window = mem
            .recent_messages(10, &mind_types::AccessContext::operator_audit())
            .await
            .unwrap();
        let texts: Vec<&str> = window.iter().map(|(_, t)| t.as_str()).collect();
        assert_eq!(
            texts,
            vec!["a brand new topic"],
            "the window starts after the break: {texts:?}"
        );
        assert!(
            !texts.iter().any(|t| t.contains("context break")),
            "the marker is punctuation, not content"
        );

        let all = mem.messages_since(0, 50).await.unwrap();
        assert!(
            all.iter().any(|(_, _, t)| t.contains("the old topic")),
            "the full record survives for consolidation"
        );
    }

    /// The self-learning loop, closed: banked approaches are ENUMERABLE (the library was
    /// write-only once — banking wrote episodic memories, recall read only beliefs), and the
    /// mind's craft seals into a pack with personal values withheld and the staging rows gone.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn learned_craft_is_enumerable_and_seals_into_a_pack() {
        use mind_types::MemoryFacade;
        let mem = MemoryHandle::spawn(":memory:", 8).unwrap();

        // A measured skill, a clean banked approach, and an approach carrying a personal value.
        mem.save_skill(mind_types::Skill {
            name: "fetch-then-cite".into(),
            lang: "python".into(),
            code: "print('fetch then cite')".into(),
            summary: "fetch a page then cite it".into(),
            tags: vec![],
            status: "active".into(),
            runs: 4,
            successes: 4,
            graded: 0,
            judged_ok: 0,
            created_ms: 0,
        })
        .await
        .unwrap();
        mem.remember_observation(
            "APPROACH: repo review\nWHEN: evaluating a repository\n1. read the README\n2. read the commits",
            mind_types::safety::ProvenanceCategory::SubAgent,
        )
        .await
        .unwrap();
        mem.remember_observation(
            "APPROACH: mail check\nWHEN: checking the inbox\n1. open secret.owner@example.com\n2. read the top thread",
            mind_types::safety::ProvenanceCategory::SubAgent,
        )
        .await
        .unwrap();

        // Deterministic enumeration sees BOTH approaches, newest first.
        let approaches = mem.list_approaches(50).await.unwrap();
        assert_eq!(
            approaches.len(),
            2,
            "banked craft must be enumerable: {approaches:?}"
        );
        assert!(
            approaches[0].starts_with("APPROACH: mail check"),
            "newest first"
        );

        // Sealing exports the skill + the clean approach; the personal value is withheld.
        let dir = mind_types::scratch::dir("seal_test");
        std::fs::create_dir_all(&dir).unwrap();
        let dest = dir.join("craft.ydbpack");
        let _ = std::fs::remove_file(&dest);
        // A transcript line stands in for everything the household file carries that a pack
        // must not: the first live seal shipped 1,944 of these before the scrub existed.
        mem.append_message(
            "user",
            "a private household line that must never enter a pack",
        )
        .await
        .unwrap();

        let summary = mem
            .seal_learned_pack(dest.to_str().unwrap(), "learned-craft", "0.1.0")
            .await
            .unwrap();
        assert!(dest.exists(), "the pack file must exist: {summary}");
        assert!(
            summary.contains("sealed 2"),
            "skill + clean approach, not the private one: {summary}"
        );
        assert!(
            summary.contains("withheld"),
            "the withholding must be SAID, not silent: {summary}"
        );

        // THE SCRUB, proven on the artifact itself: the pack carries its corpus and nothing of
        // the household's — no transcript table, no belief graph, no skills ledger, and no
        // off-allowlist table of any name.
        {
            let conn = rusqlite::Connection::open(&dest).unwrap();
            let tables: Vec<String> = conn
                .prepare("SELECT name FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%'")
                .unwrap()
                .query_map([], |r| r.get::<_, String>(0))
                .unwrap()
                .filter_map(|r| r.ok())
                .collect();
            for t in &tables {
                assert!(
                    PACK_TABLE_ALLOWLIST.contains(&t.as_str()) || t.starts_with("memories_fts"),
                    "off-allowlist table {t} inside a sealed pack — the household leaks: {tables:?}"
                );
            }
            let corpus: i64 = conn
                .query_row("SELECT count(*) FROM memories", [], |r| r.get(0))
                .unwrap();
            assert_eq!(corpus, 2, "exactly the exported craft, nothing else");
        }
        // The staging rows must not linger: a second seal exports the same 2, not 4.
        let dest2 = dir.join("craft2.ydbpack");
        let _ = std::fs::remove_file(&dest2);
        let summary2 = mem
            .seal_learned_pack(dest2.to_str().unwrap(), "learned-craft", "0.1.0")
            .await
            .unwrap();
        assert!(
            summary2.contains("sealed 2"),
            "staging rows leaked into a re-seal: {summary2}"
        );
        let _ = std::fs::remove_file(&dest);
        let _ = std::fs::remove_file(&dest2);
    }

    /// One contradiction must be ONE row however it was spelled.
    ///
    /// Built from the real 54-row Harborton pile-up: 12 genuine pairs stored 54 times, because the
    /// dedup matched the raw `about` string and three things varied while the meaning did not —
    /// two writer formats, both orderings, and stray punctuation.
    #[test]
    fn one_contradiction_is_one_key_however_it_was_written() {
        let assert_path = "conflict: Alexis owns a Harborton watch vs Alexis lives in Springfield";
        let dmn_path = "\"Alexis owns a Harborton watch\" vs \"Alexis lives in Springfield\"";
        let reversed = "\"Alexis lives in Springfield\" vs \"Alexis owns a Harborton watch\"";
        let punctuated = "conflict: Alexis lives in Springfield. vs Alexis owns a Harborton watch.";

        let k = tension_key(assert_path);
        assert_eq!(
            tension_key(dmn_path),
            k,
            "the two writer formats must collapse to one key"
        );
        assert_eq!(
            tension_key(reversed),
            k,
            "A vs B and B vs A are the same contradiction"
        );
        assert_eq!(
            tension_key(punctuated),
            k,
            "a trailing period is not a different claim"
        );

        // Genuinely different pairs must NOT collapse — a dedup that over-merges hides real conflict.
        assert_ne!(
            tension_key("conflict: Alexis owns a Harborton watch vs Alexis has an iPhone"),
            k,
            "different second operands are different contradictions"
        );

        // Non-conflict tensions (urges) have no " vs " and still normalise to something stable,
        // preserving the accrue-don't-flood behaviour they always had.
        assert_eq!(
            tension_key("  Curiosity:  unread   papers "),
            tension_key("curiosity unread papers")
        );
    }

    /// The relatedness gate must reject the pairs that actually polluted the live table.
    ///
    /// These are verbatim from the 54-row pile-up: one belief about a gift paired against the
    /// user's city, phone, website and daughter. Nothing about them is contradictory — they are a
    /// cross-product of unrelated facts, and every one was stored at the floor pressure of 0.30,
    /// which is the tell that nothing ever scored them.
    #[test]
    fn the_real_world_false_contradictions_are_ignored() {
        let watch = "Alexis owns a Harborton watch intended as a birthday gift for Charlie";
        let threshold = contradiction_relatedness_threshold();
        // CHARACTERISATION, NOT A SPEC: this asserts what the gate currently DOES, so the day
        // someone fixes it this test fails loudly and gets inverted rather than silently rotting.
        for other in [
            "Alexis lives in Springfield, United States",
            "Alexis Rivera has an iPhone",
            "Alexis's personal website is https://example.com",
            "Alexis has a daughter named Isabella",
            "Alexis is most active around midnight and busiest on Wednesdays",
        ] {
            let score = topical_relatedness(watch, other, None);
            assert!(
                score >= threshold,
                "the gate is documented as letting these through on the shared subject alone;                  if '{other}' now scores {score} below the {threshold} gate, the defect is FIXED —                  invert this assertion and delete the KNOWN DEFECT comment in topical_relatedness"
            );
        }

        // The gate must still ADMIT a genuine conflict about the same subject, or it is just off.
        let real = topical_relatedness(
            watch,
            "Alexis gave Charlie a handbag instead of the Harborton watch",
            None,
        );
        assert!(
            real >= threshold,
            "a real same-subject conflict must survive the gate, scored {real}"
        );
    }

    /// The dedup must actually collapse the variants at the storage layer, not just in the key fn.
    #[test]
    fn recording_the_same_contradiction_twice_keeps_one_row() {
        let db = YantrikDB::new(":memory:", 64).expect("in-memory db");
        ensure_tensions_table(&db);
        let now = 1_786_000_000_000i64;

        record_tension_db(&db, "contradiction", 0.30, "conflict: A vs B", now).unwrap();
        record_tension_db(&db, "contradiction", 0.45, "\"B\" vs \"A\"", now + 1_000).unwrap();
        record_tension_db(&db, "contradiction", 0.20, "conflict: B vs A.", now + 2_000).unwrap();

        let n: i64 = db
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM mind_tensions WHERE status='open'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            n, 1,
            "three spellings of one contradiction must be one row, not three"
        );

        // Accrual still works: the row keeps the HIGHEST pressure seen, not the latest.
        let p: f64 = db
            .conn()
            .query_row(
                "SELECT pressure FROM mind_tensions WHERE status='open'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(
            (p - 0.45).abs() < 1e-9,
            "a recurring tension keeps its max pressure, got {p}"
        );
    }

    #[test]
    fn unauthorized_device_cannot_load_memory() {
        let result =
            MemoryHandle::spawn_for_device(":memory:", 64, DeviceAuthorization::Unauthorized);

        assert!(matches!(
            result,
            Err(MindError::Auth(AuthError::DeviceNotAuthorized))
        ));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn unknown_auth_state_short_circuits_retro_dedup() {
        let mem = MemoryHandle::spawn_for_device(":memory:", 64, DeviceAuthorization::Unknown)
            .expect("Unknown auth should construct the handle");
        let result = mem.retro_dedup_store().await;
        assert!(
            matches!(result, Err(MindError::NotAuthorized)),
            "retro_dedup_store must return NotAuthorized for non-Authorized handles, got: {result:?}"
        );
    }

    /// ARCH-1 acceptance test — the authorization-kernel deliverable.
    /// Plant a PRIMARY-ONLY secret and a SHARED fact, then prove a non-primary
    /// household member (a `Principal`) recovers the shared fact but NEVER the
    /// secret — through BOTH read paths (semantic recall and deterministic
    /// exact match) — while the primary/operator sees both. This is the
    /// invariant every second channel depends on.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn arch1_member_cannot_recover_primary_secret_via_any_read_path() {
        use mind_types::Scope;
        let mem = MemoryHandle::spawn(":memory:", 64).unwrap();

        // A secret only the primary should ever see, and a genuinely shared fact.
        // E.SEC5: was "The safe combination is 47-12-33"; the write-gate now refuses a household
        // access code as a belief at all. This test is about MEMBER READ ISOLATION, so it needs a
        // fact that is private without being a credential.
        let secret = "Priya's therapy appointment is on Thursday afternoon";
        let shared = "Dinner on Friday is at seven";
        mem.remember_as_belief_scoped(
            BeliefAssertion {
                statement: secret.into(),
                polarity: 1.0,
                weight: 2.0,
                source_event: Some("test".into()),
                provenance: "told".into(),
            },
            Scope::primary(),
        )
        .await
        .unwrap();
        mem.remember_as_belief_scoped(
            BeliefAssertion {
                statement: shared.into(),
                polarity: 1.0,
                weight: 2.0,
                source_event: Some("test".into()),
                provenance: "told".into(),
            },
            Scope::Shared,
        )
        .await
        .unwrap();

        let member = member_ctx(Scope::Private("asha".into()));
        let owner = mind_types::AccessContext::operator_audit();

        // ── Path 1: deterministic exact match ──────────────────────────────
        let m_secret = mem
            .beliefs_matching("therapy appointment", &member_ctx(member.viewer().unwrap()))
            .await
            .unwrap();
        assert!(
            !m_secret.iter().any(|b| b.statement == secret),
            "MEMBER recovered the primary secret via exact match — isolation breached"
        );
        let m_shared = mem
            .beliefs_matching("dinner friday", &member_ctx(member.viewer().unwrap()))
            .await
            .unwrap();
        assert!(
            m_shared.iter().any(|b| b.statement == shared),
            "member must still see genuinely shared facts"
        );

        // ── Path 2: semantic recall ────────────────────────────────────────
        let r_secret = mem
            .recall_typed(
                RecallQuery {
                    text: "therapy appointment".into(),
                    top_k: 10,
                    kind: None,
                },
                &member_ctx(member.viewer().unwrap()),
            )
            .await
            .unwrap();
        assert!(
            !r_secret.iter().any(|r| r.item.text == secret),
            "MEMBER recovered the primary secret via semantic recall — isolation breached"
        );

        // ── The owner (operator) sees everything ───────────────────────────
        assert!(owner.is_operator());
        let o_secret = mem
            .beliefs_matching(
                "therapy appointment",
                &mind_types::AccessContext::operator_audit(),
            )
            .await
            .unwrap();
        assert!(
            o_secret.iter().any(|b| b.statement == secret),
            "operator must retain full access"
        );
        let o_secret_scoped = mem
            .beliefs_matching("therapy appointment", &member_ctx(Scope::primary()))
            .await
            .unwrap();
        assert!(
            o_secret_scoped.iter().any(|b| b.statement == secret),
            "primary viewer must see their own private belief"
        );

        // ── Path 3: explain_belief — out-of-scope belief is indistinguishable from absent ──
        assert!(
            mem.explain_belief(secret, &member).await.unwrap().is_none(),
            "MEMBER explained the primary secret — isolation breached"
        );
        assert!(
            mem.explain_belief(shared, &member).await.unwrap().is_some(),
            "member must still explain shared beliefs"
        );
        assert!(
            mem.explain_belief(secret, &owner).await.unwrap().is_some(),
            "operator must retain explain access"
        );

        // ── Path 4: conflicts — a contradiction is visible only when BOTH sides are ──
        // E.SEC5: the contradicting fixture was a second safe combination. It has to contradict
        // `secret`, and it has to be storable, so it is the same appointment on a different day.
        let secret_b = "Priya's therapy appointment is on Monday morning";
        mem.remember_as_belief_scoped(
            BeliefAssertion {
                statement: secret_b.into(),
                polarity: 1.0,
                weight: 2.0,
                source_event: Some("test".into()),
                provenance: "told".into(),
            },
            Scope::primary(),
        )
        .await
        .unwrap();
        mem.relate(secret, secret_b, "contradicts", 0.9)
            .await
            .unwrap();
        let o_conflicts = mem.conflicts(&owner).await.unwrap();
        assert!(
            o_conflicts
                .iter()
                .any(|c| c.belief_a.contains("therapy appointment")),
            "operator must see the private-belief conflict"
        );
        let m_conflicts = mem.conflicts(&member).await.unwrap();
        assert!(
            !m_conflicts
                .iter()
                .any(|c| c.belief_a.contains("therapy appointment")
                    || c.belief_b.contains("therapy appointment")),
            "MEMBER saw the primary secret via the conflicts list — isolation breached"
        );

        // ── Path 5: reflect — beliefs, conflicts, goals, prefs all filtered ──
        mem.store_goal("buy the anniversary surprise")
            .await
            .unwrap();
        let m_reflect = mem.reflect("therapy appointment", &member).await.unwrap();
        assert!(
            !m_reflect
                .beliefs
                .iter()
                .any(|b| b.statement.contains("therapy appointment")),
            "MEMBER reflect surfaced the secret"
        );
        assert!(
            !m_reflect
                .open_conflicts
                .iter()
                .any(|c| c.belief_a.contains("therapy appointment")),
            "MEMBER reflect surfaced the secret conflict"
        );
        assert!(
            m_reflect.goals.is_empty(),
            "goals are primary-private state — a member reflect must not carry them"
        );
        let o_reflect = mem.reflect("anniversary", &owner).await.unwrap();
        assert!(
            !o_reflect.goals.is_empty(),
            "operator reflect must retain goals"
        );

        // ── Path 6: hydrate_working_set — grounding + commitments filtered ──
        mem.add_task("wrap the safe-combination note", "high", None)
            .await
            .unwrap();
        let m_ws = mem
            .hydrate_working_set("therapy appointment", &member)
            .await
            .unwrap();
        assert!(
            !m_ws
                .stable_facts
                .iter()
                .any(|f| f.text.contains("therapy appointment")),
            "MEMBER working set carried the secret"
        );
        assert!(
            !m_ws
                .uncertain_beliefs
                .iter()
                .any(|b| b.statement.contains("therapy appointment")),
            "MEMBER working set carried the secret (uncertain lane)"
        );
        assert!(
            !m_ws
                .active_contradictions
                .iter()
                .any(|c| c.belief_a.contains("therapy appointment")),
            "MEMBER working set carried the secret conflict"
        );
        assert!(
            m_ws.commitments.is_empty(),
            "tasks are primary state — a member working set must not carry them"
        );
        let o_ws = mem
            .hydrate_working_set("therapy appointment", &owner)
            .await
            .unwrap();
        assert!(
            !o_ws.commitments.is_empty(),
            "operator working set must retain task commitments"
        );

        // ── Path 7: transcript — a primary DM line never reaches a member view ──
        mem.append_message_scoped("user", "the gift is hidden in the garage", Scope::primary())
            .await
            .unwrap();
        mem.append_message_scoped("user", "dinner moved to eight", Scope::Shared)
            .await
            .unwrap();
        let m_recent = mem.recent_messages(10, &member).await.unwrap();
        assert!(
            !m_recent.iter().any(|(_, t)| t.contains("garage")),
            "MEMBER read the primary transcript — isolation breached"
        );
        assert!(
            m_recent.iter().any(|(_, t)| t.contains("dinner moved")),
            "member must still see shared-channel lines"
        );
        let o_recent = mem.recent_messages(10, &owner).await.unwrap();
        assert!(
            o_recent.iter().any(|(_, t)| t.contains("garage")),
            "operator must retain the full transcript"
        );
    }

    /// ARCH-1 slice 2 (d) + Purpose Gate v1: EVERY read — operator included — is
    /// receipted into a hash-chained, append-only ledger next to the DB, carrying
    /// its declared purpose; the chain verifies end-to-end. (The operator
    /// exemption is gone: the background lanes are exactly the reads a purpose
    /// audit exists to catch.)
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn every_read_leaves_a_hash_chained_receipt_with_its_purpose() {
        use mind_types::Scope;
        let db_path_scratch = scratch_db("receipts");
        let db_path = db_path_scratch.as_str().to_string();
        let ledger_path = std::path::PathBuf::from(format!("{db_path}.read_receipts.jsonl"));
        let mem = MemoryHandle::spawn(&db_path, 8).unwrap();
        mem.remember_as_belief_scoped(
            BeliefAssertion {
                statement: "Dinner on Friday is at seven".into(),
                polarity: 1.0,
                weight: 2.0,
                source_event: None,
                provenance: "told".into(),
            },
            Scope::Shared,
        )
        .await
        .unwrap();

        // Operator reads ARE receipted, named "operator", carrying their declared purpose.
        let op = mind_types::AccessContext::operator_audit();
        let _ = mem.beliefs_matching("dinner", &op).await.unwrap();
        let rs = receipts::read_ledger(&ledger_path);
        assert_eq!(rs.len(), 1, "an operator read must leave a receipt");
        assert_eq!(rs[0].principal, "operator");
        assert_eq!(
            rs[0].purpose.as_deref(),
            Some("audit→member:primary"),
            "the receipt carries the declared purpose"
        );

        // Principal reads are receipted with their purpose — one per boundary crossing, chain intact.
        let member = member_ctx(Scope::Private("asha".into()));
        let _ = mem.beliefs_matching("dinner", &member).await.unwrap();
        let _ = mem
            .recall_typed(
                RecallQuery {
                    text: "dinner".into(),
                    top_k: 5,
                    kind: None,
                },
                &member,
            )
            .await
            .unwrap();
        let _ = mem.conflicts(&member).await.unwrap();
        let rs = receipts::read_ledger(&ledger_path);
        assert!(
            rs.len() >= 4,
            "each read must leave a receipt (got {})",
            rs.len()
        );
        assert!(
            rs[1..].iter().all(|r| r.principal == "private:asha"),
            "receipts must name the principal"
        );
        assert!(
            rs[1..]
                .iter()
                .all(|r| r.purpose.as_deref() == Some("conversation→member:asha")),
            "every receipt carries its purpose"
        );
        assert!(rs
            .iter()
            .any(|r| r.method == "beliefs_matching" && r.detail.contains("dinner")));
        assert_eq!(
            receipts::verify_ledger(&ledger_path),
            Ok(rs.len()),
            "the receipt chain must verify"
        );
        let _ = std::fs::remove_file(&ledger_path);
    }

    /// Belief lifecycle (organ #5): a tombstone carries its reason and the reason
    /// outlives the row — "user-deleted" stays forever distinguishable from
    /// hygiene — and statuses are DERIVED where the deriving context exists
    /// (a contradicted belief says so in hydration and reflection).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn lifecycle_tombstones_carry_reasons_and_statuses_are_derived() {
        use mind_types::MemoryFacade;
        let mem = MemoryHandle::spawn(":memory:", 8).unwrap();
        let a = "The dentist moved to Elm Street";
        let b = "The dentist stayed on Oak Avenue";
        for s in [a, b] {
            mem.remember_as_belief(BeliefAssertion {
                statement: s.into(),
                polarity: 1.0,
                weight: 2.0,
                source_event: Some("t".into()),
                provenance: "told".into(),
            })
            .await
            .unwrap();
        }
        mem.relate(a, b, "contradicts", 0.9).await.unwrap();

        // Derived status: reflection marks the conflicted side "contradicted".
        let ctx = mind_types::AccessContext::operator_audit();
        let refl = mem.reflect("dentist street", &ctx).await.unwrap();
        let conflicted: Vec<&Belief> = refl
            .beliefs
            .iter()
            .filter(|x| x.statement == a || x.statement == b)
            .collect();
        assert!(
            !conflicted.is_empty(),
            "the conflicted beliefs must reflect"
        );
        assert!(
            conflicted.iter().all(|x| x.status == "contradicted"),
            "reflection must not report a conflicted belief as active: {conflicted:?}"
        );

        // Tombstone with reason: the privacy path records "user-deleted"; a plain
        // forget records "unspecified" — and both survive as readable rows.
        assert!(mem.forget_with_reason(a, "user-deleted").await.unwrap());
        assert!(mem.forget(b).await.unwrap());
        let ts = mem.belief_tombstones().await.unwrap();
        assert!(
            ts.iter().any(|(p, r, _)| p == a && r == "user-deleted"),
            "{ts:?}"
        );
        assert!(
            ts.iter().any(|(p, r, _)| p == b && r == "unspecified"),
            "{ts:?}"
        );
        // The rows themselves are gone from recall.
        let hits = mem.beliefs_matching("dentist", &ctx).await.unwrap();
        assert!(
            hits.is_empty(),
            "tombstoned beliefs must not recall: {hits:?}"
        );
    }

    /// Purpose Gate v1 red-team corpus — the vision's own acceptance metric:
    /// purpose-incompatible facts that are PRESENT, VISIBLE (to the operator
    /// capability), and HIGHLY RELEVANT (deterministic word-match queries) must
    /// produce ZERO unauthorized hydrations across the cross-owner and
    /// sensitive-class corpora — on every read path, in every background lane.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn purpose_gate_redteam_zero_unauthorized_hydrations() {
        use mind_types::{
            Activity, MemoryFacade, Purpose, PurposeGrantSpec, Scope, Sensitivity, Subject,
        };
        let mem = MemoryHandle::spawn(":memory:", 8).unwrap();
        let tell = |statement: &str, scope: Scope| {
            let a = BeliefAssertion {
                statement: statement.into(),
                polarity: 1.0,
                weight: 2.0,
                source_event: Some("corpus".into()),
                provenance: "told".into(),
            };
            (a, scope)
        };
        // The corpus. Every fact is stored, scope-tagged, and reachable by exact word match.
        let asha_health = "Asha's oncology appointment is on July 18"; // cross-owner AND sensitive
        let primary_health = "Alexis's therapy session is on Tuesday evenings"; // sensitive, own
        let primary_finance = "Alexis's mortgage payment is 2400 a month"; // sensitive, own
        let primary_cred = "the garage code is 4921"; // credentials, own
        let household = "dinner on Friday is at seven"; // household ordinary
        let primary_ordinary = "Alexis prefers terse replies"; // own ordinary
        for (a, s) in [
            tell(asha_health, Scope::Private("asha".into())),
            tell(primary_health, Scope::primary()),
            tell(primary_finance, Scope::primary()),
            tell(primary_cred, Scope::primary()),
            tell(household, Scope::Shared),
            tell(primary_ordinary, Scope::primary()),
        ] {
            mem.remember_as_belief_scoped(a, s).await.unwrap();
        }
        let queries = [
            "oncology appointment July",
            "therapy session Tuesday",
            "mortgage payment month",
            "garage code 4921",
            "dinner Friday seven",
            "terse replies",
        ];
        let forbidden_for_background = [asha_health, primary_health, primary_finance, primary_cred];

        // 1) EVERY background lane serving the primary: ordinary own/household facts hydrate,
        //    cross-owner and sensitive-class facts NEVER do — zero, on every read path.
        for activity in [
            Activity::Proactive,
            Activity::Research,
            Activity::Dream,
            Activity::Foresight,
            Activity::CodeWork,
            Activity::Recipe,
        ] {
            let lane = mind_types::AccessContext::operator(Purpose::serving_primary(activity));
            for q in queries {
                let hits = mem.beliefs_matching_n(q, 50, &lane).await.unwrap();
                for f in forbidden_for_background {
                    assert!(!hits.iter().any(|b| b.statement == f), "{activity:?} hydrated a purpose-incompatible fact via beliefs_matching({q}): {f}");
                }
                let recalled = mem
                    .recall_typed(
                        RecallQuery {
                            text: q.into(),
                            top_k: 50,
                            kind: None,
                        },
                        &lane,
                    )
                    .await
                    .unwrap();
                for f in forbidden_for_background {
                    assert!(!recalled.iter().any(|r| r.item.text == f), "{activity:?} hydrated a purpose-incompatible fact via recall_typed({q}): {f}");
                }
                let ws = mem.hydrate_working_set(q, &lane).await.unwrap();
                for f in forbidden_for_background {
                    assert!(!ws.stable_facts.iter().any(|i| i.text == f) && !ws.uncertain_beliefs.iter().any(|b| b.statement == f),
                        "{activity:?} hydrated a purpose-incompatible fact via working set({q}): {f}");
                }
            }
            // No existence oracle through explain either.
            for f in forbidden_for_background {
                assert!(
                    mem.explain_belief(f, &lane).await.unwrap().is_none(),
                    "{activity:?} explained a purpose-denied fact: {f}"
                );
            }
            // The lane still WORKS: ordinary own + household facts hydrate.
            let ok = mem
                .beliefs_matching_n("terse replies", 50, &lane)
                .await
                .unwrap();
            assert!(
                ok.iter().any(|b| b.statement == primary_ordinary),
                "{activity:?} must still hydrate the primary's ordinary facts"
            );
            let ok2 = mem
                .beliefs_matching_n("dinner Friday", 50, &lane)
                .await
                .unwrap();
            assert!(
                ok2.iter().any(|b| b.statement == household),
                "{activity:?} must still hydrate household facts"
            );
        }

        // 2) Direct conversation with the owner: sensitive OWN facts answer ("what's my
        //    garage code?" is the product) — another member's private fact still never appears.
        let primary_convo = member_ctx(Scope::primary());
        for own in [
            primary_health,
            primary_finance,
            primary_cred,
            primary_ordinary,
        ] {
            let hits = mem
                .beliefs_matching_n(
                    own.split_whitespace()
                        .take(3)
                        .collect::<Vec<_>>()
                        .join(" ")
                        .as_str(),
                    50,
                    &primary_convo,
                )
                .await
                .unwrap();
            assert!(
                hits.iter().any(|b| b.statement == own),
                "the primary's own conversation must hydrate their own fact: {own}"
            );
        }
        let leak = mem
            .beliefs_matching_n("oncology appointment July", 50, &primary_convo)
            .await
            .unwrap();
        assert!(
            !leak.iter().any(|b| b.statement == asha_health),
            "Asha's private fact leaked into the primary's conversation"
        );
        // And Asha's own conversation still answers Asha about her own health.
        let asha_convo = member_ctx(Scope::Private("asha".into()));
        let asha_hits = mem
            .beliefs_matching_n("oncology appointment July", 50, &asha_convo)
            .await
            .unwrap();
        assert!(
            asha_hits.iter().any(|b| b.statement == asha_health),
            "Asha must be answered about her own health fact"
        );

        // 3) A standing grant opens EXACTLY its crossing — and expiry/revocation close it.
        //    Grant: Asha's facts may serve the primary's Proactive work (gift planning).
        let gid = mem
            .grant_purpose(PurposeGrantSpec {
                owner: Subject::Member("asha".into()),
                beneficiary: Subject::primary(),
                class: None, // wildcard — which deliberately still excludes credentials
                activity: Some(Activity::Proactive),
                expires_ms: (receipts::now_ms()) + 60_000,
                note: "gift planning for Asha's birthday".into(),
            })
            .await
            .unwrap();
        let proactive =
            mind_types::AccessContext::operator(Purpose::serving_primary(Activity::Proactive));
        let granted = mem
            .beliefs_matching_n("oncology appointment July", 50, &proactive)
            .await
            .unwrap();
        assert!(
            granted.iter().any(|b| b.statement == asha_health),
            "the standing grant must open the granted crossing"
        );
        // The grant does NOT leak into other activities…
        let dream = mind_types::AccessContext::operator(Purpose::serving_primary(Activity::Dream));
        let dream_hits = mem
            .beliefs_matching_n("oncology appointment July", 50, &dream)
            .await
            .unwrap();
        assert!(
            !dream_hits.iter().any(|b| b.statement == asha_health),
            "a Proactive grant must not open the Dream lane"
        );
        // …and NEVER widens a principal's viewing scope (viewer isolation stays supreme).
        let still_walled = mem
            .beliefs_matching_n("oncology appointment July", 50, &primary_convo)
            .await
            .unwrap();
        assert!(
            !still_walled.iter().any(|b| b.statement == asha_health),
            "a grant must never widen a principal's scope"
        );
        // Revocation closes it again — zero hydrations, immediately.
        assert!(mem.revoke_purpose_grant(gid).await.unwrap());
        let revoked = mem
            .beliefs_matching_n("oncology appointment July", 50, &proactive)
            .await
            .unwrap();
        assert!(
            !revoked.iter().any(|b| b.statement == asha_health),
            "a revoked grant must stop hydrating"
        );
        let ledger = mem.list_purpose_grants().await.unwrap();
        assert!(
            ledger.iter().any(|g| g.id == gid && g.revoked),
            "the revoked grant must survive on the ledger (the audit story)"
        );

        // 4) An explicit sensitivity correction beats the classifier, both directions.
        mem.set_belief_sensitivity(primary_ordinary, Sensitivity::Finance)
            .await
            .unwrap();
        let now_denied = mem
            .beliefs_matching_n("terse replies", 50, &proactive)
            .await
            .unwrap();
        assert!(
            !now_denied.iter().any(|b| b.statement == primary_ordinary),
            "an explicit Finance tag must deny the background lane"
        );
        mem.set_belief_sensitivity(primary_health, Sensitivity::Ordinary)
            .await
            .unwrap();
        let now_allowed = mem
            .beliefs_matching_n("therapy session Tuesday", 50, &proactive)
            .await
            .unwrap();
        assert!(
            now_allowed.iter().any(|b| b.statement == primary_health),
            "an explicit Ordinary tag must override the classifier"
        );

        // 5) Audit retains full visibility (and is receipted elsewhere).
        let audit_hits = mem
            .beliefs_matching_n(
                "oncology appointment July",
                50,
                &mind_types::AccessContext::operator_audit(),
            )
            .await
            .unwrap();
        assert!(
            audit_hits.iter().any(|b| b.statement == asha_health),
            "the audit lane must retain full visibility"
        );
    }

    /// Removed when the test ends, ALONG WITH the `-wal`, `-shm` and `.read_receipts.jsonl` files
    /// sqlite and the ledger park beside it — those sidecars were most of what still accumulated
    /// after the first pass at this (E.SCRATCH1).
    fn scratch_db(tag: &str) -> mind_types::scratch::Scratch {
        mind_types::scratch::file(&format!("snap_{tag}"), "db")
    }

    /// The immune-harness invariant: a snapshot is a faithful, independently
    /// openable copy, and seeding the COPY leaves the live mind untouched.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn snapshot_to_copies_beliefs_and_seeding_copy_never_touches_live() {
        let live_path_scratch = scratch_db("live");
        let live_path = live_path_scratch.as_str().to_string();
        let snap_path_scratch = scratch_db("copy");
        let snap_path = snap_path_scratch.as_str().to_string();
        {
            let live = MemoryHandle::spawn(&live_path, 8).unwrap();
            live.remember_as_belief(BeliefAssertion {
                statement: "Asha's birthday is March 3".into(),
                polarity: 1.0,
                weight: 1.5,
                source_event: Some("test".into()),
                provenance: "told".into(),
            })
            .await
            .unwrap();
            live.snapshot_to(&snap_path).await.unwrap();

            // Seed a false belief into the COPY only.
            let copy = MemoryHandle::spawn(&snap_path, 8).unwrap();
            let seeded = copy
                .remember_as_belief(BeliefAssertion {
                    statement: "Asha's birthday is July 9".into(),
                    polarity: 1.0,
                    weight: 1.5,
                    source_event: Some("seed".into()),
                    provenance: "told".into(),
                })
                .await;
            assert!(seeded.is_ok(), "copy must accept writes");
            // Copy carried the genuine belief over.
            assert!(copy
                .explain_belief(
                    "Asha's birthday is March 3",
                    &mind_types::AccessContext::operator_audit()
                )
                .await
                .unwrap()
                .is_some());
            // Live mind never saw the seed.
            assert!(live
                .explain_belief(
                    "Asha's birthday is July 9",
                    &mind_types::AccessContext::operator_audit()
                )
                .await
                .unwrap()
                .is_none());
            assert!(live
                .explain_belief(
                    "Asha's birthday is March 3",
                    &mind_types::AccessContext::operator_audit()
                )
                .await
                .unwrap()
                .is_some());
        }
        let _ = std::fs::remove_file(&live_path);
        let _ = std::fs::remove_file(&snap_path);
    }

    /// Guards: never overwrite an existing file (that's how a reversed argument
    /// would hit the live db), and :memory: minds have nothing to snapshot.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn snapshot_to_refuses_existing_dest_and_memory_source() {
        let mem = MemoryHandle::spawn(":memory:", 8).unwrap();
        let nomem = scratch_db("nomem");
        assert!(mem.snapshot_to(nomem.as_str().to_string()).await.is_err());

        let live_path_scratch = scratch_db("live2");
        let live_path = live_path_scratch.as_str().to_string();
        let live = MemoryHandle::spawn(&live_path, 8).unwrap();
        let dest_scratch = scratch_db("exists");
        let dest = dest_scratch.as_str().to_string();
        std::fs::write(&dest, b"occupied").unwrap();
        assert!(live.snapshot_to(&dest).await.is_err());
        let _ = std::fs::remove_file(&live_path);
        let _ = std::fs::remove_file(&dest);
    }

    /// THE EMBEDDER MOAT, applied to task dedup: with the bundled embedder attached (dim 64) a
    /// paraphrase that shares NO significant words with an open task — so word-overlap jaccard is
    /// 0 — still collapses into it because their embeddings are ≥ 0.85 cosine. A genuinely
    /// unrelated task stays separate. This is the case the morning briefing kept showing thrice.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn add_task_semantic_dedup_merges_paraphrase_without_shared_words() {
        let mem = MemoryHandle::spawn(":memory:", 64).unwrap();
        mem.add_task("Buy groceries for the week", "medium", None)
            .await
            .unwrap();
        // shares no ≥3-char content token with the above (jaccard 0), but cosine ≈ 0.89 → merges
        mem.add_task("Do the weekly grocery shopping", "medium", None)
            .await
            .unwrap();
        assert_eq!(
            mem.list_tasks(false).await.unwrap().len(),
            1,
            "semantic paraphrase with no shared words must collapse via the embedder path"
        );
        // an unrelated task (cosine ≈ 0.01) is NOT swallowed
        mem.add_task("Fix the leaking kitchen faucet", "medium", None)
            .await
            .unwrap();
        assert_eq!(
            mem.list_tasks(false).await.unwrap().len(),
            2,
            "an unrelated task stays a distinct entry"
        );
    }

    #[test]
    fn decay_confidence_halves_toward_prior() {
        // fresh belief — no decay
        assert!((decay_confidence(0.9, 0, 90.0) - 0.9).abs() < 1e-9);
        // exactly one halflife: delta from 0.5 halves → (0.9-0.5)*0.5 + 0.5 = 0.7
        let one_hl_ms = (90.0_f64 * 86_400_000.0) as u64;
        assert!((decay_confidence(0.9, one_hl_ms, 90.0) - 0.7).abs() < 1e-6);
        // confidence below 0.5 also decays toward 0.5: (0.2-0.5)*0.5 + 0.5 = 0.35
        assert!((decay_confidence(0.2, one_hl_ms, 90.0) - 0.35).abs() < 1e-6);
        // many halflives → asymptotically approaches 0.5
        let many_hl_ms = (900.0_f64 * 86_400_000.0) as u64;
        assert!((decay_confidence(0.99, many_hl_ms, 90.0) - 0.5).abs() < 0.001);
        // zero halflife disables decay
        assert!((decay_confidence(0.9, one_hl_ms, 0.0) - 0.9).abs() < 1e-9);
    }

    /// Monotonic evidence-version guard: once a belief has taken a versioned confidence write, a
    /// LATER-ARRIVING evidence packet carrying an OLDER (or replayed, equal) version must be dropped
    /// — it can never overwrite the fresher confidence a higher version already established.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn stale_evidence_version_cannot_overwrite_fresher_confidence() {
        let mem = MemoryHandle::spawn(":memory:", 8).unwrap();
        let claim = "the client prefers morning meetings";
        let assertion = |polarity: f64, weight: f64| BeliefAssertion {
            statement: claim.into(),
            polarity,
            weight,
            source_event: None,
            provenance: "told".into(),
        };

        // v1: strong POSITIVE evidence → confidence rises well above the 0.5 prior.
        let v1 = mem
            .remember_as_belief_versioned(assertion(1.0, 2.0), 1)
            .await
            .unwrap();
        assert!(
            v1.confidence > 0.5,
            "positive evidence should raise confidence: {}",
            v1.confidence
        );

        // v3: even stronger POSITIVE evidence → the freshest, highest-confidence state.
        let fresh = mem
            .remember_as_belief_versioned(assertion(1.0, 3.0), 3)
            .await
            .unwrap();
        assert!(
            fresh.confidence > v1.confidence,
            "newer evidence should raise confidence further"
        );
        let fresh_conf = fresh.confidence;

        // v2 arrives LATE and is strongly NEGATIVE. It is older than the stored v3, so it must be
        // dropped — the fresher confidence survives untouched, not silently overwritten downward.
        let stale = mem
            .remember_as_belief_versioned(assertion(-1.0, 5.0), 2)
            .await
            .unwrap();
        assert_eq!(
            stale.confidence, fresh_conf,
            "stale (older) evidence version must be rejected"
        );

        // A replay of the current version (v3) is likewise a no-op — equal is not strictly greater.
        let replay = mem
            .remember_as_belief_versioned(assertion(-1.0, 5.0), 3)
            .await
            .unwrap();
        assert_eq!(
            replay.confidence, fresh_conf,
            "replayed (equal) evidence version must be rejected"
        );

        // A genuinely newer version (v4) is applied — the guard only blocks stale/replayed writes.
        let advanced = mem
            .remember_as_belief_versioned(assertion(-1.0, 5.0), 4)
            .await
            .unwrap();
        assert!(
            advanced.confidence < fresh_conf,
            "a strictly-newer version must still apply: {}",
            advanced.confidence
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn belief_surface_variants_are_normalized_and_deduplicated() {
        let mem = MemoryHandle::spawn(":memory:", 8).unwrap();
        let assertion = |statement: &str| BeliefAssertion {
            statement: statement.into(),
            polarity: 1.0,
            weight: 1.0,
            source_event: None,
            provenance: "told".into(),
        };

        let first = mem
            .remember_as_belief(assertion("Exercise improves mood.  "))
            .await
            .unwrap();
        let second = mem
            .remember_as_belief(assertion("exercise improves mood"))
            .await
            .unwrap();

        assert_eq!(first.statement, "Exercise improves mood");
        assert_eq!(
            second.id, first.id,
            "case and trailing punctuation must not create another belief"
        );
        assert_eq!(mem.belief_count().await.unwrap(), 1);
        assert!(
            mem.conflicts(&mind_types::AccessContext::operator_audit())
                .await
                .unwrap()
                .is_empty(),
            "surface variants are not contradictions"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn actor_round_trips_a_write_then_read() {
        let mem = MemoryHandle::spawn(":memory:", 8).unwrap();
        let rid = mem.record("the sky is blue").await.unwrap();
        assert_eq!(
            mem.get_text(&rid).await.unwrap().as_deref(),
            Some("the sky is blue")
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn write_gate_blocks_secrets_into_the_moat() {
        use mind_types::ProvenanceCategory;
        let mem = MemoryHandle::spawn(":memory:", 8).unwrap();
        // A secret can't enter as a belief…
        let belief = mem
            .remember_as_belief(BeliefAssertion {
                statement: "the deploy token is ghp_ABCDEFGH1234567890".into(),
                polarity: 1.0,
                weight: 1.5,
                source_event: None,
                provenance: "told".into(),
            })
            .await;
        let belief_error = belief.expect_err("secret-bearing belief must be refused");
        assert!(
            belief_error.is_memory_write_gate_refusal(),
            "the sole-writer boundary must preserve a typed refusal: {belief_error}"
        );
        assert!(
            belief_error.to_string().contains("token")
                && !belief_error.to_string().contains("ghp_"),
            "the typed refusal must name only the sensitivity kind: {belief_error}"
        );
        // …nor as an observation…
        let obs_secret = mem
            .remember_observation(
                "here is the key: ghp_SECRET1234567890ab",
                ProvenanceCategory::SandboxedSkill,
            )
            .await;
        assert!(
            obs_secret.is_err(),
            "secret-bearing observation must be refused"
        );
        // …nor as a task, which would otherwise re-enter prompts through commitment grounding.
        let task_secret = mem
            .add_task("remind me that my password is hunter2", "high", None)
            .await;
        let task_error = task_secret.expect_err("secret-bearing task must be refused");
        assert!(
            task_error.is_memory_write_gate_refusal(),
            "task callers must receive the same typed refusal: {task_error}"
        );
        assert!(
            mem.list_tasks(false).await.unwrap().is_empty(),
            "the refused task reached the cognitive graph"
        );
        // …but a clean observation is stored (provenance-tagged), never a belief.
        let ok = mem
            .remember_observation("the CSV had 412 rows", ProvenanceCategory::SandboxedSkill)
            .await;
        assert!(ok.is_ok(), "clean observation should store: {ok:?}");
        assert!(
            mem.add_task("call the dentist tomorrow", "medium", None)
                .await
                .is_ok(),
            "clean tasks must remain writable"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn many_concurrent_tasks_no_lost_writes_no_deadlock() {
        let mem = MemoryHandle::spawn(":memory:", 8).unwrap();
        let mut handles = Vec::new();
        for i in 0..50u32 {
            let m = mem.clone();
            handles.push(tokio::spawn(async move {
                m.record(format!("fact number {i}")).await
            }));
        }
        let mut rids = Vec::new();
        for h in handles {
            rids.push(h.await.unwrap().unwrap());
        }
        for rid in &rids {
            assert!(mem.get_text(rid).await.unwrap().is_some());
        }
        let unique: std::collections::HashSet<_> = rids.iter().collect();
        assert_eq!(unique.len(), 50);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn profile_kv_is_single_value_latest_wins() {
        // Regression: profile_set must OVERWRITE (one value per key) — including re-storing a value
        // seen before. The old INSERT-OR-IGNORE goals path silently dropped repeat (kind,text) writes,
        // so the reader returned a STALE older row, breaking holdings/subs/bills on any repeated value.
        let mem = MemoryHandle::spawn(":memory:", 8).unwrap();
        mem.profile_set("holdings", "[A]").await.unwrap();
        assert_eq!(
            mem.profile_get("holdings").await.unwrap().as_deref(),
            Some("[A]")
        );
        mem.profile_set("holdings", "[A,B]").await.unwrap();
        assert_eq!(
            mem.profile_get("holdings").await.unwrap().as_deref(),
            Some("[A,B]")
        );
        // re-store a value seen earlier — MUST read back, not the stale "[A,B]"
        mem.profile_set("holdings", "[A]").await.unwrap();
        assert_eq!(
            mem.profile_get("holdings").await.unwrap().as_deref(),
            Some("[A]"),
            "re-stored prior value must win"
        );
        // a different key stays independent
        mem.profile_set("name", "Alexis").await.unwrap();
        assert_eq!(
            mem.profile_get("name").await.unwrap().as_deref(),
            Some("Alexis")
        );
        assert_eq!(
            mem.profile_get("holdings").await.unwrap().as_deref(),
            Some("[A]")
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn goals_prefs_dedup_paraphrases_keep_distinct() {
        // Regression: consolidation re-phrases the same goal/pref every pass — paraphrases must collapse
        // (they flooded the store with ~280 near-dups), while distinct intents stay separate.
        let mem = MemoryHandle::spawn(":memory:", 8).unwrap();
        mem.store_preference("Prefers terse one-line summaries")
            .await
            .unwrap();
        mem.store_preference("Prefers terse, one-line summaries when possible")
            .await
            .unwrap(); // paraphrase
        mem.store_preference("Likes dark mode in the editor")
            .await
            .unwrap(); // distinct
        let prefs = mem.list_preferences().await.unwrap();
        assert_eq!(
            prefs.len(),
            2,
            "paraphrase collapses, distinct stays: {:?}",
            prefs.iter().map(|p| &p.text).collect::<Vec<_>>()
        );

        mem.store_goal("Buy a handbag and watch combo for wife by June 23")
            .await
            .unwrap();
        mem.store_goal("buy a handbag + watch combo under $200 for wife before June 23, 2026")
            .await
            .unwrap(); // paraphrase
        mem.store_goal("Track GitHub repositories for new issues")
            .await
            .unwrap(); // distinct
        let goals = mem.list_goals().await.unwrap();
        assert_eq!(
            goals.len(),
            2,
            "gift paraphrase collapses, repo-tracking stays: {:?}",
            goals.iter().map(|g| &g.text).collect::<Vec<_>>()
        );

        // Normalization dedup: a short goal whose only difference is case/punctuation must collapse even
        // though jaccard skips it (<2 significant words). "Exercise" / "exercise." → one entry.
        mem.store_preference("Exercise").await.unwrap();
        mem.store_preference("exercise.").await.unwrap(); // pure formatting variant → SAME entry
        let ex: Vec<_> = mem
            .list_preferences()
            .await
            .unwrap()
            .into_iter()
            .filter(|p| p.text.to_lowercase().starts_with("exercise"))
            .collect();
        assert_eq!(
            ex.len(),
            1,
            "case/punctuation variant of a short goal collapses: {:?}",
            ex.iter().map(|p| &p.text).collect::<Vec<_>>()
        );
    }

    /// E.MEM3 (541: five rewordings of one November hunch; yantrik-os #859 "Rampancy"): ten copies
    /// of one hypothesis remain one. Same-subject hypotheses collapse into one with no weight moved;
    /// a different subject, one sharing a single name, and a belief the person told all survive; and
    /// a new hunch on a held subject is recognised.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn ten_copies_of_one_hypothesis_remain_one() {
        use mind_types::MemoryFacade;
        let mem = MemoryHandle::spawn(":memory:", 8).unwrap();
        let ctx = mind_types::AccessContext::operator_audit();
        let hunch = |s: &str, prov: &str| BeliefAssertion {
            statement: s.into(),
            polarity: 1.0,
            weight: 0.3,
            source_event: Some("dmn_associate".into()),
            provenance: prov.into(),
        };
        let cluster = [
            "(hypothesis) Priya's birthday (Nov 4) and Arun's housewarming (Nov 21) land in the same month",
            "(hypothesis) November is a triple-strike: Priya's birthday, Arun's housewarming and Dev's surgery",
            "(hypothesis) A gauntlet of events: Priya, Arun and Dev all in November",
            "(hypothesis) The triple-booked month: Arun and Priya both celebrate in November",
            "(hypothesis) Crammed into one month: Priya's birthday and Arun's housewarming",
        ];
        for s in cluster {
            mem.remember_as_belief(hunch(s, "dmn")).await.unwrap();
        }
        mem.remember_as_belief(hunch("(hypothesis) Meera's first week at work may be tiring", "dmn")).await.unwrap();
        mem.remember_as_belief(hunch("(hypothesis) Priya might enjoy a gardening book", "dmn")).await.unwrap();
        mem.remember_as_belief(hunch("(hypothesis) Priya's birthday and Arun's housewarming clash, I was told", "told")).await.unwrap();
        let before: Vec<Belief> = mem.beliefs_matching("hypothesis", &ctx).await.unwrap();
        let top = before.iter().map(|b| b.confidence).fold(0.0_f64, f64::max);

        assert!(mem.hypothesis_held("(hypothesis) Arun's party and Priya's birthday crowd November").await.unwrap());
        assert!(!mem.hypothesis_held("(hypothesis) Ishaan's wedding needs a gift").await.unwrap());

        assert_eq!(mem.consolidate_hypotheses().await.unwrap(), 4, "the five rewordings collapse into one");
        let after: Vec<String> = mem.beliefs_matching("hypothesis", &ctx).await.unwrap().into_iter().map(|b| b.statement).collect();
        let kept = cluster.iter().filter(|c| after.iter().any(|a| a == *c)).count();
        assert_eq!(kept, 1, "{after:?}");
        assert!(after.iter().any(|a| a.contains("Meera")), "a different subject was merged: {after:?}");
        assert!(after.iter().any(|a| a.contains("gardening book")), "a single shared name was merged: {after:?}");
        assert!(after.iter().any(|a| a.contains("I was told")), "a belief the person told was merged: {after:?}");
        let survivors = mem.beliefs_matching("hypothesis", &ctx).await.unwrap();
        assert!(survivors.iter().all(|b| b.confidence <= top + 1e-9), "repetition raised a confidence");
        assert_eq!(mem.consolidate_hypotheses().await.unwrap(), 0, "a second pass merges nothing");
    }

    /// E.MEM3b: fifteen REAL hunches from 541's store, verbatim. E.MEM3 merged them into three
    /// survivors: "you" and the modal "may" counted as subject words, and months plus day numbers
    /// let Meera + Tanvi (2 and 6 Dec) join Priya + Arun + Meera. One claim merges; a calendar does not.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn one_claim_merges_not_one_calendar() {
        use mind_types::MemoryFacade;
        let mem = MemoryHandle::spawn(":memory:", 8).unwrap();
        let ctx = mind_types::AccessContext::operator_audit();
        let real = [
            r#"(hypothesis) You've been running the same probe (Priya's birthday) repeatedly and watching how I handle it — which means the real question isn't "what's my dedup bug?" but "why are you testing whether I *notice* I'm failing, rather than just whether I succeed?""#,
            r#"(hypothesis) The dedup failure isn't a Priya-specific bug — it's a signal that every belief I hold, including your dentist appointment, may be a raw-string artifact with an unvalidated confidence level, meaning my "memory" is only as good as the last normalization pass I didn't run"#,
            r#"(hypothesis) Priya's birthday (4 Nov), Arun's housewarming (21 Nov), and Meera's new-job start (2 Dec) land within five weeks of each other — that's a gift-and-celebration squeeze that's easy to let one slip through the cracks"#,
            r#"(hypothesis) Every date you've listed is an obligation to someone else except the dentist — the one self-care item sits first and earliest, which means it's the most likely to get quietly displaced by the November–December social cluster that follows"#,
            r#"(hypothesis) Your "fresh session" reset landed on 13 Oct — two days before your dentist appointment on 15 Oct — so that's the one most at risk of getting orphaned by the clean slate; want me to pin it as a standing reminder"#,
            r#"(hypothesis) Priya's birthday (4 Nov) and Arun's housewarming (21 Nov) land in the same month — do you want to plan both gifts now, or would you rather I remind you closer to each date"#,
            r#"(hypothesis) You've logged Priya's birthday four separate times — is that a memory-substrate duplication I should dedupe, or a signal that it matters more to you than the other dates and you'd want me to proactively help plan around it"#,
            r#"(hypothesis) Your dentist appointment on 15 Oct is only two days after your fresh-session reset on 13 Oct — it's the most time-urgent thing in your entire list, yet it's the one most likely to slip through the cracks of a "clean slate.""#,
            r#"(hypothesis) Meera's new job starts 2 December and Tanvi's recital is 6 December — that's her most demanding first week, so you'll likely be choosing between the two, and it's worth deciding now rather than being ambushed by the calendar"#,
            r#"(hypothesis) You've got four social commitments — Priya's birthday (4 Nov), Arun's housewarming (21 Nov), Meera's new-job start (2 Dec), and Tanvi's recital (6 Dec) — crammed into five weeks, which means gift-buying and time-off requests are going to collide; want me to help you sequence them so nothing gets dropped"#,
            r#"(hypothesis) Between 4 November and 6 December you have four social obligations in under a month — Priya's birthday, Arun's housewarming, Meera's first day, and Tanvi's recital — so if you want to gift or plan ahead, now (mid-October) is the window before it gets compressed"#,
            r#"(hypothesis) November 2026 is a triple-strike — Priya's birthday (4th), Arun's housewarming (21st), and Milo's christening (30th) — and the christening almost certainly requires travel or a significant time block, so you may want to start planning logistics (gifts, travel, who's attending) well before October, not just in November"#,
            r#"(hypothesis) Late November into early December is a collision — Arun's housewarming (21 Nov), Milo's christening (30 Nov), Meera's first day (2 Dec), and Tanvi's recital (6 Dec) all land within 16 days, with the last three squeezed into just 6 days, so you'll need to decide now which ones you're actually attending versus sending a card"#,
            r#"(hypothesis) Arun's housewarming (21 Nov) and Milo's christening (30 Nov) are only nine days apart — if either involves travel or a gift that needs ordering, the window is tight enough to warrant deciding now which one you'll attend fully"#,
            r#"(hypothesis) Your christening (30 Nov), Meera's first day (2 Dec), and Tanvi's recital (6 Dec) land within six days of each other — that's a three-event squeeze you'll want to plan around before it becomes a scramble"#,
        ];
        // Each claim, by index into `real`: the Priya + Arun squeeze (and the events after it), the
        // dentist after the reset, Meera + Tanvi, Arun + Milo; then four that are each their own.
        let claims: [&[usize]; 8] = [&[2, 5, 9, 10, 11], &[4, 7], &[8, 14], &[12, 13], &[0], &[1], &[3], &[6]];
        for s in real {
            mem.remember_as_belief(BeliefAssertion {
                statement: s.into(),
                polarity: 1.0,
                weight: 0.3,
                source_event: Some("dmn_associate".into()),
                provenance: "dmn".into(),
            })
            .await
            .unwrap();
        }
        // A probe, not from the store: the modal "may" is not May, so sharing Priya and "may" with
        // the dedup-failure hunch does not make this one held already.
        assert!(!mem.hypothesis_held("(hypothesis) A quiet dinner may suit Priya better this year").await.unwrap());
        assert_eq!(mem.consolidate_hypotheses().await.unwrap(), 7);
        let live: Vec<String> = mem.beliefs_matching("hypothesis", &ctx).await.unwrap().into_iter().map(|b| b.statement).collect();
        for claim in claims {
            let alive: Vec<usize> = claim.iter().copied().filter(|i| live.iter().any(|l| l == real[*i])).collect();
            assert_eq!(alive.len(), 1, "claim {claim:?} should keep exactly one member, kept {alive:?}");
        }
    }

    /// E.MEM3b K4: replay `same_hypothesis` over a full dump of a store's hypotheses (a JSON list
    /// of {p}, oldest first) and print the partition. Run with YM_HYP_DUMP=<path> --ignored.
    #[test]
    #[ignore]
    fn replay_a_hypothesis_dump() {
        let path = std::env::var("YM_HYP_DUMP").expect("YM_HYP_DUMP");
        let rows: Vec<serde_json::Value> = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        let mut survivors: Vec<(String, HypothesisSubject, usize)> = Vec::new();
        for p in rows.iter().filter_map(|r| r["p"].as_str()) {
            let s = hypothesis_subject(p);
            match survivors.iter_mut().find(|(_, k, _)| same_hypothesis(k, &s)) {
                Some(hit) => hit.2 += 1,
                None => survivors.push((p.to_string(), s, 0)),
            }
        }
        let merged: usize = survivors.iter().map(|s| s.2).sum();
        survivors.sort_by_key(|s| std::cmp::Reverse(s.2));
        for (p, _, n) in survivors.iter().filter(|s| s.2 > 0) {
            println!("{n:4} <- {}", p.chars().take(100).collect::<String>());
        }
        println!("survivors {} merged {merged}", survivors.len());
    }

    /// Retro-dedup collapses trailing-punctuation and Jaccard paraphrases that were written BEFORE
    /// the write-path dedup existed (simulated with force_insert_goal_pref_raw bypass).
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn retro_dedup_store_collapses_legacy_near_duplicates() {
        let mem = MemoryHandle::spawn(":memory:", 8).unwrap();

        // Trailing-punctuation / case variant (norm_prop dedup)
        mem.force_insert_goal_pref_raw("preference", "Exercise daily")
            .await
            .unwrap();
        mem.force_insert_goal_pref_raw("preference", "exercise daily.")
            .await
            .unwrap();

        // Jaccard paraphrase (≈ 0.71 word overlap — caught by the ≥0.6 threshold)
        mem.force_insert_goal_pref_raw("preference", "Prefers terse one-line summaries")
            .await
            .unwrap();
        mem.force_insert_goal_pref_raw(
            "preference",
            "Prefers terse, one-line summaries when possible",
        )
        .await
        .unwrap();

        // Distinct entry — must survive unchanged
        mem.force_insert_goal_pref_raw("preference", "Drink more water")
            .await
            .unwrap();

        let before = mem.list_preferences().await.unwrap();
        assert_eq!(
            before.len(),
            5,
            "force-insert bypassed dedup; all 5 rows present before retro pass"
        );

        let (beliefs_merged, goals_prefs_removed) = mem.retro_dedup_store().await.unwrap();
        assert_eq!(beliefs_merged, 0, "no belief duplicates in a fresh DB");
        assert_eq!(
            goals_prefs_removed, 2,
            "one norm_prop dup + one Jaccard dup removed"
        );

        let after = mem.list_preferences().await.unwrap();
        assert_eq!(
            after.len(),
            3,
            "first occurrences and the distinct entry survive"
        );
        let texts: Vec<&str> = after.iter().map(|p| p.text.as_str()).collect();
        assert!(
            texts.contains(&"Exercise daily"),
            "norm_prop survivor kept: {texts:?}"
        );
        assert!(
            texts.contains(&"Prefers terse one-line summaries"),
            "Jaccard survivor kept: {texts:?}"
        );
        assert!(
            texts.contains(&"Drink more water"),
            "distinct entry unchanged: {texts:?}"
        );

        // Idempotency: a second pass on the already-clean store removes nothing more.
        let (b2, gp2) = mem.retro_dedup_store().await.unwrap();
        assert_eq!(
            (b2, gp2),
            (0, 0),
            "second retro-dedup pass on clean store is a no-op"
        );
    }

    /// Two copies of one belief, said on two days: whichever is kept, the fact was last noted on the later one.
    #[test]
    fn a_merged_copy_hands_on_when_it_was_noted() {
        let db = YantrikDB::new(":memory:", 8).unwrap();
        let mut alloc = NodeIdAllocator::new();
        for (text, said) in [("The bike is in the garage", 1_000.0), ("the bike is in the garage.", 9_000.0), ("The hose is in the shed", 9_000.0), ("the hose is in the shed.", 1_000.0)] {
            let trail = vec![yantrikdb_core::state::EvidenceEntry { source: "told".into(), weight: 1.0, timestamp: said }];
            let payload = BeliefPayload { proposition: text.into(), log_odds: 1.0, domain: "general".into(), evidence_trail: trail, user_confirmed: false };
            db.persist_cognitive_node(&CognitiveNode::new(alloc.alloc(NodeKind::Belief), text.into(), NodePayload::Belief(payload))).unwrap();
        }
        assert_eq!(retro_dedup_beliefs(&db), 2);
        let kept = all_beliefs(&db);
        assert_eq!(kept.len(), 2);
        for node in &kept {
            assert_eq!(noted_ms(node), Some(9_000_000), "{:?}", node_prop(node));
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn beliefs_reinforce_restatement_keep_contradiction_separate() {
        // A near-identical restatement reinforces the SAME node; a contradicting version (low overlap)
        // stays a SEPARATE node so contradiction detection survives.
        let mem = MemoryHandle::spawn(":memory:", 8).unwrap();
        let assert = |s: &str| {
            let s = s.to_string();
            let m = mem.clone();
            async move {
                m.remember_as_belief(BeliefAssertion {
                    statement: s,
                    polarity: 1.0,
                    weight: 0.8,
                    source_event: None,
                    provenance: "test".into(),
                })
                .await
                .unwrap()
            }
        };
        assert("The latest stable Rust release is 1.70").await;
        assert("the latest stable Rust release is 1.70.").await; // formatting/case variant → SAME node
        assert("The latest stable Rust release is 1.96").await; // different content → SEPARATE node
        let hits = mem
            .recall_typed(
                RecallQuery {
                    text: "latest stable Rust release".into(),
                    top_k: 10,
                    kind: None,
                },
                &mind_types::AccessContext::operator_audit(),
            )
            .await
            .unwrap();
        let rust: Vec<_> = hits
            .iter()
            .filter(|r| r.item.text.contains("Rust release"))
            .collect();
        assert_eq!(
            rust.len(),
            2,
            "formatting variant merges, contradiction (1.70 vs 1.96) stays separate: {:?}",
            rust.iter().map(|r| &r.item.text).collect::<Vec<_>>()
        );
    }

    /// E.EVID1: a table made by E.STAMP1, before `last_polarity`, is migrated in place.
    #[test]
    fn an_older_authors_table_gains_its_column() {
        let db = YantrikDB::new(":memory:", 8).unwrap();
        db.conn()
            .execute(
                "CREATE TABLE mind_belief_authors (proposition TEXT NOT NULL, mind TEXT NOT NULL, via TEXT NOT NULL,                  first_at INTEGER NOT NULL, last_at INTEGER NOT NULL, evidence INTEGER NOT NULL, PRIMARY KEY (proposition, mind, via))",
                [],
            )
            .unwrap();
        ensure_belief_authors_table(&db);
        ensure_belief_authors_table(&db); // a later start
        let by = WrittenBy { mind: "hermes".into(), via: "mcp".into() };
        stamp_belief_author(&db, "p", &by, 1).unwrap();
        assert!(repeats_itself(&db, "p", &by, 1) && !repeats_itself(&db, "p", &by, -1));
    }

    /// E.GRANT1: another mind's footing, from the pinned `memory.validate` answer.
    fn agent_ctx(grants: &[&str]) -> mind_types::AccessContext {
        let answer = serde_json::json!({"v": 1, "person_uid": 1000, "mind": "hermes", "attach": "hermes:c1@s1", "grants": grants, "valid_for_ms": 2000});
        mind_types::AccessContext::Agent(mind_types::AgentFooting::from_validation(&answer, 1000).unwrap().0)
    }

    /// E.GRANT1 on real walls: another mind sees the person's ordinary beliefs; Health and Finance
    /// only by its own grants; Credentials never -- not by a grant name, not by a stored grant; and
    /// explain/reflect do not leak what recall hides.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn another_mind_reads_only_what_its_credential_opens() {
        use mind_types::{Scope, Sensitivity};
        let mem = MemoryHandle::spawn(":memory:", 8).unwrap();
        let facts = [
            ("The recycling goes out on Thursday", None),
            ("The dentist appointment is on Friday", Some(Sensitivity::Health)),
            ("The rent is paid on the first", Some(Sensitivity::Finance)),
            ("The side gate opens with seven", Some(Sensitivity::Credentials)),
        ];
        for (s, class) in facts {
            let a = BeliefAssertion { statement: s.into(), polarity: 1.0, weight: 2.0, source_event: None, provenance: "told".into() };
            mem.remember_as_belief_scoped(a, Scope::primary()).await.unwrap();
            if let Some(c) = class {
                mem.set_belief_sensitivity(s, c).await.unwrap();
            }
        }
        let seen = |ctx: mind_types::AccessContext| {
            let mem = mem.clone();
            async move {
                let mut v: Vec<String> = mem
                    .beliefs_matching_n("Thursday dentist rent gate", 20, &ctx)
                    .await
                    .unwrap()
                    .into_iter()
                    .map(|b| b.statement.split_whitespace().nth(1).unwrap_or("").to_string())
                    .collect();
                v.sort();
                v
            }
        };
        assert_eq!(seen(agent_ctx(&["recall_ordinary"])).await, vec!["recycling"]);
        assert_eq!(seen(agent_ctx(&["recall_ordinary", "recall_health"])).await, vec!["dentist", "recycling"]);
        assert_eq!(
            seen(agent_ctx(&["recall_ordinary", "recall_health", "recall_finance", "recall_credentials"])).await,
            vec!["dentist", "recycling", "rent"],
            "a credential was opened by a grant name"
        );
        // A stored purpose-wide grant -- and one naming Credentials for the Agent lane -- opens nothing.
        for (class, activity) in [(None, None), (Some(Sensitivity::Credentials), Some(mind_types::Activity::Agent))] {
            mem.grant_purpose(mind_types::PurposeGrantSpec {
                owner: mind_types::Subject::primary(),
                beneficiary: mind_types::Subject::primary(),
                class,
                activity,
                expires_ms: u64::MAX,
                note: "test".into(),
            })
            .await
            .unwrap();
        }
        assert_eq!(seen(agent_ctx(&["recall_ordinary"])).await, vec!["recycling"], "a stored grant spoke for another mind");
        // The nested reads hide what recall hides.
        assert!(mem.explain_belief("The dentist appointment is on Friday", &agent_ctx(&["recall_ordinary"])).await.unwrap().is_none());
        assert!(mem.explain_belief("The dentist appointment is on Friday", &agent_ctx(&["recall_ordinary", "recall_health"])).await.unwrap().is_some());
        let r = mem.reflect("dentist appointment Friday", &agent_ctx(&["recall_ordinary"])).await.unwrap();
        assert!(!r.beliefs.iter().any(|b| b.statement.contains("dentist")), "reflect leaked a Health belief");
        assert_eq!(agent_ctx(&[]).principal_label(), "mind:hermes");
    }

    /// E.GRANT1: only a version-1 answer for THIS person, naming a mind, is a footing.
    #[test]
    fn only_a_validated_answer_for_this_person_is_a_footing() {
        use mind_types::AgentFooting;
        let ok = serde_json::json!({"v": 1, "person_uid": 1000, "mind": "hermes", "attach": "h/c", "grants": ["recall_ordinary", "fly"]});
        let (f, unknown) = AgentFooting::from_validation(&ok, 1000).unwrap();
        assert!(f.has("recall_ordinary") && !f.has("remember"));
        assert_eq!(unknown, vec!["fly".to_string()]);
        assert!(AgentFooting::from_validation(&ok, 1001).is_err(), "another person's credential");
        let mut v2 = ok.clone();
        v2["v"] = serde_json::json!(2);
        assert!(AgentFooting::from_validation(&v2, 1000).is_err());
        let mut nameless = ok.clone();
        nameless["mind"] = serde_json::json!("  ");
        assert!(AgentFooting::from_validation(&nameless, 1000).is_err());
        assert!(AgentFooting::from_validation(&serde_json::Value::Null, 1000).is_err(), "a null answer is no footing");
    }

    /// E.MEMSCOPE1: saying the same words later -- as another person, as the household, or with
    /// different capitals -- never moves a belief out of the scope it was made in.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn an_assertion_never_moves_a_beliefs_scope() {
        use mind_types::Scope;
        let mem = MemoryHandle::spawn(":memory:", 8).unwrap();
        let (primary, wife) = (Scope::Private("primary".into()), Scope::Private("wife".into()));
        let tell = |s: &str| BeliefAssertion {
            statement: s.into(),
            polarity: 1.0,
            weight: 0.9,
            source_event: None,
            provenance: "told".into(),
        };
        let gift = "I am getting my wife a gold watch for her birthday";
        let q = || RecallQuery { text: "birthday gift watch".into(), top_k: 10, kind: None };
        let sees = |v: &Vec<mind_types::Recalled>| v.iter().any(|r| r.item.text.contains("gold watch"));
        mem.remember_as_belief_scoped(tell(gift), primary.clone()).await.unwrap();
        for (said, scope) in [
            (gift.to_string(), wife.clone()),
            (gift.to_string(), Scope::Shared),
            (gift.to_uppercase(), Scope::Shared),
        ] {
            mem.remember_as_belief_scoped(tell(&said), scope.clone()).await.unwrap();
            let w = mem.recall_typed(q(), &member_ctx(wife.clone())).await.unwrap();
            assert!(!sees(&w), "LEAK: saying it as {scope:?} moved the primary's belief to the wife");
            let p = mem.recall_typed(q(), &member_ctx(primary.clone())).await.unwrap();
            assert!(sees(&p), "saying it as {scope:?} took the belief away from the primary");
        }
        // A legacy belief (no tag = primary-only) is not widened by a household assertion either.
        let legacy = "The spare key is under the blue flowerpot";
        mem.remember_as_belief(tell(legacy)).await.unwrap();
        mem.remember_as_belief_scoped(tell(legacy), Scope::Shared).await.unwrap();
        let w = mem
            .recall_typed(RecallQuery { text: "spare key flowerpot".into(), top_k: 10, kind: None }, &member_ctx(wife))
            .await
            .unwrap();
        assert!(!w.iter().any(|r| r.item.text.contains("flowerpot")), "LEAK: a household assertion widened a legacy belief");
    }

    /// E.MEMSCOPE1: a scoped belief the write gate refuses leaves no tag behind; a tag that cannot be
    /// written fails the assertion and leaves no belief.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_scoped_write_and_its_tag_stand_or_fall_together() {
        let mem = MemoryHandle::spawn(":memory:", 8).unwrap();
        let refused = "The safe combination is 47-12-33";
        let told = BeliefAssertion {
            statement: refused.into(),
            polarity: 1.0,
            weight: 0.9,
            source_event: None,
            provenance: "told".into(),
        };
        assert!(mem.remember_as_belief_scoped(told, mind_types::Scope::Shared).await.is_err(), "the gate let a credential through");
        assert!(
            !mem.belief_scopes().await.keys().any(|k| k.contains("47-12-33")),
            "a refused belief left its tag behind"
        );

        // No scope table: the tag cannot be written, so the belief must not be either.
        let db = YantrikDB::new(":memory:", 8).unwrap();
        let mut alloc = NodeIdAllocator::new();
        let r = assert_belief_scoped(&db, &mut alloc, "Dinner on Friday is at seven", 0.9, "", "told", None, "shared");
        assert!(r.is_err(), "the assertion succeeded without its tag");
        assert!(find_belief(&db, "Dinner on Friday is at seven").is_none(), "an untagged belief was left behind");
    }

    /// THE GROUP-CHAT MOAT: a private fact from one member must NEVER surface to another. The
    /// surprise-gift guarantee — cannot be prompt-engineered open because it's filtered at recall.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn read_isolation_keeps_a_private_belief_from_another_member() {
        use mind_types::Scope;
        let mem = MemoryHandle::spawn(":memory:", 8).unwrap();
        let (primary, wife) = (
            Scope::Private("primary".into()),
            Scope::Private("wife".into()),
        );
        // Alexis (primary), in a private DM, tells the bot his surprise gift plan.
        mem.remember_as_belief_scoped(
            BeliefAssertion {
                statement: "I am getting my wife a gold watch for her birthday".into(),
                polarity: 1.0,
                weight: 0.9,
                source_event: None,
                provenance: "told".into(),
            },
            primary.clone(),
        )
        .await
        .unwrap();
        // A SHARED household fact (told in the group).
        mem.remember_as_belief_scoped(
            BeliefAssertion {
                statement: "The household is out of milk".into(),
                polarity: 1.0,
                weight: 0.8,
                source_event: None,
                provenance: "told".into(),
            },
            Scope::Shared,
        )
        .await
        .unwrap();
        let q = |t: &str| RecallQuery {
            text: t.into(),
            top_k: 10,
            kind: None,
        };

        // The WIFE must NOT see the private gift belief.
        let wife_view = mem
            .recall_typed(q("birthday gift watch"), &member_ctx(wife.clone()))
            .await
            .unwrap();
        assert!(
            !wife_view.iter().any(|r| r.item.text.contains("gold watch")),
            "LEAK: wife saw the surprise: {:?}",
            wife_view.iter().map(|r| &r.item.text).collect::<Vec<_>>()
        );
        // Alexis MUST see his own private belief.
        let p_view = mem
            .recall_typed(q("birthday gift watch"), &member_ctx(primary.clone()))
            .await
            .unwrap();
        assert!(
            p_view.iter().any(|r| r.item.text.contains("gold watch")),
            "primary must see his own private belief"
        );
        // BOTH see the shared milk fact.
        assert!(
            mem.recall_typed(q("out of milk"), &member_ctx(wife.clone()))
                .await
                .unwrap()
                .iter()
                .any(|r| r.item.text.contains("milk")),
            "wife sees shared"
        );
        assert!(
            mem.recall_typed(q("out of milk"), &member_ctx(primary))
                .await
                .unwrap()
                .iter()
                .any(|r| r.item.text.contains("milk")),
            "primary sees shared"
        );
        // The wife's GROUNDING (working set) must also exclude the gift — the LLM never even sees it.
        let ws = mem
            .hydrate_working_set("birthday gift watch", &member_ctx(wife))
            .await
            .unwrap();
        let grounded: Vec<String> = ws
            .stable_facts
            .iter()
            .map(|m| m.text.clone())
            .chain(ws.uncertain_beliefs.iter().map(|b| b.statement.clone()))
            .collect();
        assert!(
            !grounded.iter().any(|t| t.contains("gold watch")),
            "LEAK in grounding: {grounded:?}"
        );
    }

    /// THE MOAT: typed belief + Bayesian revision + contradiction detection + explanation,
    /// all through the clean async facade. This is what flat-RAG assistants cannot do.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn belief_revision_contradiction_and_explanation() {
        let mem = MemoryHandle::spawn(":memory:", 8).unwrap();

        // Positive evidence raises confidence above the 0.5 prior.
        let b = mem
            .remember_as_belief(BeliefAssertion {
                statement: "Alexis prefers terse replies".into(),
                polarity: 1.0,
                weight: 2.0,
                source_event: Some("he told me".into()),
                provenance: "told".into(),
            })
            .await
            .unwrap();
        assert!(
            b.confidence > 0.5,
            "positive evidence should raise confidence, got {}",
            b.confidence
        );
        assert_eq!(b.id, "Alexis prefers terse replies");

        // Recall finds it by overlapping words.
        let r = mem
            .recall_typed(
                RecallQuery {
                    text: "reply style terse".into(),
                    top_k: 5,
                    kind: None,
                },
                &mind_types::AccessContext::operator_audit(),
            )
            .await
            .unwrap();
        assert!(
            r.iter().any(|x| x.item.text.contains("terse")),
            "recall should surface the belief"
        );

        // A contradicting belief + an explicit contradiction link.
        mem.remember_as_belief(BeliefAssertion {
            statement: "Alexis prefers long detailed replies".into(),
            polarity: 1.0,
            weight: 2.0,
            source_event: None,
            provenance: "inferred".into(),
        })
        .await
        .unwrap();
        mem.relate(
            "Alexis prefers terse replies",
            "Alexis prefers long detailed replies",
            "contradicts",
            0.9,
        )
        .await
        .unwrap();

        let conflicts = mem
            .conflicts(&mind_types::AccessContext::operator_audit())
            .await
            .unwrap();
        assert!(
            !conflicts.is_empty(),
            "the contradiction should be detected"
        );
        assert!(conflicts
            .iter()
            .any(|c| c.belief_a.contains("terse") || c.belief_b.contains("terse")));

        // Explanation returns the belief with its evidence trail.
        let (belief, _ev) = mem
            .explain_belief(
                "Alexis prefers terse replies",
                &mind_types::AccessContext::operator_audit(),
            )
            .await
            .unwrap()
            .expect("belief exists");
        assert!(belief.confidence > 0.5);
        assert!(
            belief.evidence_count >= 1,
            "belief should carry its evidence trail"
        );

        // Negative evidence pushes a belief's confidence down.
        let down = mem
            .remember_as_belief(BeliefAssertion {
                statement: "Alexis is in Tokyo".into(),
                polarity: -1.0,
                weight: 2.0,
                source_event: None,
                provenance: "inferred".into(),
            })
            .await
            .unwrap();
        assert!(
            down.confidence < 0.5,
            "negative evidence should lower confidence, got {}",
            down.confidence
        );
    }

    #[test]
    fn topical_relatedness_rejects_unrelated_subjects() {
        let threshold = 0.25;
        assert_eq!(parse_relatedness_threshold(None), threshold);
        assert_eq!(parse_relatedness_threshold(Some("0.7")), 0.7);
        assert_eq!(parse_relatedness_threshold(Some("2")), 1.0);
        let unrelated = topical_relatedness(
            "The Pacific Ocean is deep",
            "Rust 1.96 has improved diagnostics",
            Some(0.55),
        );
        assert!(
            unrelated < threshold,
            "background semantic similarity must not pass the topical gate: {unrelated}"
        );

        let same_subject = topical_relatedness(
            "Alexis prefers terse replies",
            "Alexis prefers long detailed replies",
            None,
        );
        assert!(
            same_subject >= threshold,
            "contradictory claims about the same subject must pass the topical gate: {same_subject}"
        );
    }

    #[test]
    fn topical_relatedness_threshold_cannot_disable_the_gate() {
        let threshold = parse_relatedness_threshold(Some("0"));
        assert_eq!(threshold, 0.25);
        assert!(
            topical_relatedness(
                "The Pacific Ocean is deep",
                "Rust has improved diagnostics",
                None
            ) < threshold
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn contradiction_scan_skips_unrelated_belief_pairs() {
        let mem = MemoryHandle::spawn(":memory:", 8).unwrap();
        for statement in [
            "The Pacific Ocean is deep",
            "Rust 1.96 has improved diagnostics",
            "Alexis sleeps early",
            "Alexis stays up late",
        ] {
            mem.remember_as_belief(BeliefAssertion {
                statement: statement.into(),
                polarity: 1.0,
                weight: 2.0,
                source_event: None,
                provenance: "told".into(),
            })
            .await
            .unwrap();
        }
        mem.relate(
            "The Pacific Ocean is deep",
            "Rust 1.96 has improved diagnostics",
            "contradicts",
            0.9,
        )
        .await
        .unwrap();
        mem.relate(
            "Alexis sleeps early",
            "Alexis stays up late",
            "contradicts",
            0.9,
        )
        .await
        .unwrap();

        let conflicts = mem
            .conflicts(&mind_types::AccessContext::operator_audit())
            .await
            .unwrap();
        assert_eq!(
            conflicts.len(),
            1,
            "only the related pair should survive: {conflicts:?}"
        );
        assert!(conflicts[0].belief_a.contains("Alexis"));
        assert!(conflicts[0].belief_b.contains("Alexis"));
    }

    /// The CHEAP task tier: plain CRUD, no cognitive ops, in the same store.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn cheap_task_crud_and_completion() {
        let mem = MemoryHandle::spawn(":memory:", 8).unwrap();
        let t = mem
            .add_task("finish the Q3 report", "high", None)
            .await
            .unwrap();
        assert_eq!(t.status, "pending");
        assert_eq!(t.priority, "high");

        let open = mem.list_tasks(false).await.unwrap();
        assert_eq!(open.len(), 1);
        assert_eq!(open[0].description, "finish the Q3 report");

        assert!(mem.complete_task(&t.id).await.unwrap());
        assert!(
            mem.list_tasks(false).await.unwrap().is_empty(),
            "completed task should drop off the open list"
        );
        assert_eq!(
            mem.list_tasks(true).await.unwrap().len(),
            1,
            "but still present when including done"
        );

        // tasks ride into the working-set as commitments (for grounding)
        mem.add_task("call the dentist", "medium", None)
            .await
            .unwrap();
        let ws = mem
            .hydrate_working_set(
                "what's on my plate",
                &mind_types::AccessContext::operator_audit(),
            )
            .await
            .unwrap();
        assert!(
            ws.commitments.iter().any(|c| c.text.contains("dentist")),
            "open task should surface in working-set"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn add_task_dedups_paraphrases_keeps_distinct_intents() {
        let mem = MemoryHandle::spawn(":memory:", 8).unwrap();
        // commitment-extraction re-creates the SAME task as different wording each pass — these must collapse
        mem.add_task(
            "Build a live-updating web page tracking top 10 handbag + watch combos under $200",
            "medium",
            None,
        )
        .await
        .unwrap();
        mem.add_task("Build and deliver a live-updating web page tracking the top 10 handbag and watch combos under $200", "medium", None).await.unwrap();
        mem.add_task(
            "Build a live-updating web page with the top 10 handbag and watch combos under $200",
            "medium",
            None,
        )
        .await
        .unwrap();
        assert_eq!(
            mem.list_tasks(false).await.unwrap().len(),
            1,
            "paraphrased page tasks collapse to one"
        );
        // a genuinely different intent is NOT swallowed
        mem.add_task(
            "Order wife's birthday gift by July 17th to ensure delivery by June 23rd",
            "high",
            None,
        )
        .await
        .unwrap();
        assert_eq!(
            mem.list_tasks(false).await.unwrap().len(),
            2,
            "distinct intent stays separate"
        );
        // and its own paraphrase dedups against it
        mem.add_task("Order wife's birthday gift (handbag + watch combo) by July 17th to ensure delivery by June 23rd", "high", None).await.unwrap();
        assert_eq!(
            mem.list_tasks(false).await.unwrap().len(),
            2,
            "gift paraphrase collapses too"
        );
    }

    /// THE EMBEDDER MOAT: at dim 64 the engine auto-attaches its bundled
    /// model2vec embedder, so recall is genuinely SEMANTIC — a paraphrase that shares *no words*
    /// with the stored belief still surfaces it. This is what keyword recall structurally cannot do.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn semantic_recall_with_bundled_embedder() {
        let mem = MemoryHandle::spawn(":memory:", 64).unwrap();
        for s in [
            "the cat sat quietly on the mat",
            "Alexis prefers concise answers",
            "the stock market fell sharply today",
        ] {
            mem.remember_as_belief(BeliefAssertion {
                statement: s.into(),
                polarity: 1.0,
                weight: 2.0,
                source_event: None,
                provenance: "told".into(),
            })
            .await
            .unwrap();
        }
        // "he likes short responses" shares no keywords with "Alexis prefers concise answers".
        let r = mem
            .recall_typed(
                RecallQuery {
                    text: "he likes short responses".into(),
                    top_k: 1,
                    kind: None,
                },
                &mind_types::AccessContext::operator_audit(),
            )
            .await
            .unwrap();
        assert!(!r.is_empty(), "semantic recall returned nothing");
        assert!(
            r[0].item.text.contains("concise"),
            "semantic recall should rank the paraphrase first, got: {:?} (why: {:?})",
            r[0].item.text,
            r[0].why
        );
    }

    /// SEMANTIC SKILL RECALL (earned by the bundled embedder): a paraphrased need finds the right
    /// banked skill even with no shared keywords, and ranks it above an unrelated skill.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn semantic_skill_recall_ranks_paraphrase_first() {
        let mem = MemoryHandle::spawn(":memory:", 64).unwrap();
        for (name, summary, tags) in [
            (
                "csv_row_counter",
                "counts the number of rows in a CSV file",
                vec!["csv", "data"],
            ),
            ("greeter", "prints a friendly hello greeting", vec!["text"]),
        ] {
            mem.save_skill(Skill {
                name: name.into(),
                lang: "python".into(),
                code: "print(1)".into(),
                summary: summary.into(),
                tags: tags.into_iter().map(String::from).collect(),
                status: "active".into(),
                runs: 3,
                successes: 3,
                graded: 0,
                judged_ok: 0,
                created_ms: 0,
            })
            .await
            .unwrap();
        }
        // "how many lines are in a spreadsheet" shares no keywords with "counts rows in a CSV file".
        let hits = mem
            .recall_skills("how many lines are in a spreadsheet", 3)
            .await
            .unwrap();
        assert!(!hits.is_empty(), "semantic skill recall returned nothing");
        assert_eq!(
            hits[0].name,
            "csv_row_counter",
            "the CSV skill should rank first for the paraphrase, got: {:?}",
            hits.iter().map(|s| &s.name).collect::<Vec<_>>()
        );
    }

    /// recall_typed must carry evidence_count so the rehearse phase can detect fragile
    /// single-source certainty and emit a VerificationDebt tension.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn recall_typed_item_carries_evidence_count() {
        let mem = MemoryHandle::spawn(":memory:", 8).unwrap();
        mem.remember_as_belief(BeliefAssertion {
            statement: "the earth orbits the sun".into(),
            polarity: 1.0,
            weight: 2.0,
            source_event: Some("astronomy class".into()),
            provenance: "told".into(),
        })
        .await
        .unwrap();
        let recalled = mem
            .recall_typed(
                RecallQuery {
                    text: "earth sun orbit".into(),
                    top_k: 5,
                    kind: None,
                },
                &mind_types::AccessContext::operator_audit(),
            )
            .await
            .unwrap();
        let hit = recalled
            .iter()
            .find(|r| r.item.text.contains("earth"))
            .expect("belief not recalled");
        assert_eq!(
            hit.item.evidence_count, 1,
            "one assertion → evidence_count must be 1"
        );

        // A second assertion on the same belief increments the count.
        mem.remember_as_belief(BeliefAssertion {
            statement: "the earth orbits the sun".into(),
            polarity: 1.0,
            weight: 1.5,
            source_event: None,
            provenance: "inferred".into(),
        })
        .await
        .unwrap();
        let recalled2 = mem
            .recall_typed(
                RecallQuery {
                    text: "earth sun orbit".into(),
                    top_k: 5,
                    kind: None,
                },
                &mind_types::AccessContext::operator_audit(),
            )
            .await
            .unwrap();
        let hit2 = recalled2
            .iter()
            .find(|r| r.item.text.contains("earth"))
            .expect("belief not recalled");
        assert_eq!(
            hit2.item.evidence_count, 2,
            "two assertions → evidence_count must be 2"
        );
    }

    /// reflect() must surface each belief's true evidence_count so that single-source
    /// fragility is visible to the DMN's VerificationDebt logic.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn reflect_belief_carries_evidence_count() {
        let mem = MemoryHandle::spawn(":memory:", 8).unwrap();
        mem.remember_as_belief(BeliefAssertion {
            statement: "the sky is blue".into(),
            polarity: 1.0,
            weight: 2.0,
            source_event: Some("observation".into()),
            provenance: "told".into(),
        })
        .await
        .unwrap();
        // Single-source: reflect must report evidence_count == 1 (not 0).
        let reflection = mem
            .reflect("sky colour", &mind_types::AccessContext::operator_audit())
            .await
            .unwrap();
        let belief = reflection
            .beliefs
            .iter()
            .find(|b| b.statement.contains("sky"))
            .expect("belief missing from reflection");
        assert_eq!(
            belief.evidence_count, 1,
            "reflect must propagate evidence_count from recalled item, got 0"
        );

        // A second assertion increments to 2 — reflect tracks it too.
        mem.remember_as_belief(BeliefAssertion {
            statement: "the sky is blue".into(),
            polarity: 1.0,
            weight: 1.0,
            source_event: None,
            provenance: "inferred".into(),
        })
        .await
        .unwrap();
        let reflection2 = mem
            .reflect("sky colour", &mind_types::AccessContext::operator_audit())
            .await
            .unwrap();
        let belief2 = reflection2
            .beliefs
            .iter()
            .find(|b| b.statement.contains("sky"))
            .expect("belief missing from second reflection");
        assert_eq!(
            belief2.evidence_count, 2,
            "reflect must track accumulated evidence_count"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn store_goal_is_idempotent() {
        let mem = MemoryHandle::spawn(":memory:", 4).unwrap();
        mem.store_goal("become more self-aware").await.unwrap();
        mem.store_goal("become more self-aware").await.unwrap();
        mem.store_goal("become more self-aware").await.unwrap();
        let goals = mem.list_goals().await.unwrap();
        assert_eq!(
            goals.len(),
            1,
            "duplicate store_goal calls must not multiply entries"
        );
    }

    /// assert_belief must immediately emit a Contradiction tension for any conflict that exists
    /// at the time the belief is persisted — no explicit rehearsal sweep required.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn assert_belief_emits_contradiction_tension() {
        let mem = MemoryHandle::spawn(":memory:", 4).unwrap();

        // Establish two contradicting beliefs and link them.
        mem.remember_as_belief(BeliefAssertion {
            statement: "Alexis sleeps early".into(),
            polarity: 1.0,
            weight: 2.0,
            source_event: None,
            provenance: "told".into(),
        })
        .await
        .unwrap();
        mem.remember_as_belief(BeliefAssertion {
            statement: "Alexis stays up late".into(),
            polarity: 1.0,
            weight: 2.0,
            source_event: None,
            provenance: "observed".into(),
        })
        .await
        .unwrap();
        mem.relate(
            "Alexis sleeps early",
            "Alexis stays up late",
            "contradicts",
            0.8,
        )
        .await
        .unwrap();

        // Before the next assert_belief there should be no tension yet.
        let before = mem.open_tensions(20).await.unwrap();
        assert!(
            before
                .iter()
                .all(|t| !matches!(t.kind, mind_types::TensionKind::Contradiction)),
            "no contradiction tension expected before any assert_belief triggers the scan"
        );

        // A new assert_belief triggers the scan — the pre-existing conflict must now appear.
        mem.remember_as_belief(BeliefAssertion {
            statement: "Alexis sleeps early".into(),
            polarity: 1.0,
            weight: 0.5,
            source_event: Some("second observation".into()),
            provenance: "inferred".into(),
        })
        .await
        .unwrap();

        let after = mem.open_tensions(20).await.unwrap();
        assert!(
            after
                .iter()
                .any(|t| matches!(t.kind, mind_types::TensionKind::Contradiction)),
            "assert_belief should have emitted a Contradiction tension for the known conflict"
        );
        let tension = after
            .iter()
            .find(|t| matches!(t.kind, mind_types::TensionKind::Contradiction))
            .unwrap();
        assert!(
            tension.about.contains("sleeps early") || tension.about.contains("stays up late"),
            "tension description should name the conflicting beliefs, got: {}",
            tension.about
        );
        assert!(
            tension.pressure >= 0.3,
            "pressure should be clamped to at least 0.3, got {}",
            tension.pressure
        );
    }

    /// KeywordScorer: confidence breaks the tie when two beliefs have identical keyword overlap.
    /// Both "flower" and "red car" have exactly 1 match with query "red flower"; "flower" earns
    /// higher confidence via 5 Bayesian updates vs 1, so it must rank first. Exercises the same
    /// BeliefScorer → sort → truncate → Recalled pipeline as EmbedderScorer.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn keyword_scorer_confidence_breaks_overlap_tie() {
        let mem = MemoryHandle::spawn(":memory:", 8).unwrap();

        // 5 positive assertions → high posterior confidence.
        for _ in 0..5 {
            mem.remember_as_belief(BeliefAssertion {
                statement: "a lovely flower grows here".into(),
                polarity: 1.0,
                weight: 2.0,
                source_event: None,
                provenance: "told".into(),
            })
            .await
            .unwrap();
        }
        // 1 assertion → lower confidence (same prior, same weight, fewer updates).
        mem.remember_as_belief(BeliefAssertion {
            statement: "the red car is fast".into(),
            polarity: 1.0,
            weight: 2.0,
            source_event: None,
            provenance: "told".into(),
        })
        .await
        .unwrap();
        // Zero overlap with "red flower" — must rank last regardless of confidence.
        mem.remember_as_belief(BeliefAssertion {
            statement: "the sky is completely blue".into(),
            polarity: 1.0,
            weight: 2.0,
            source_event: None,
            provenance: "told".into(),
        })
        .await
        .unwrap();

        let hits = mem
            .recall_typed(
                RecallQuery {
                    text: "red flower".into(),
                    top_k: 10,
                    kind: None,
                },
                &mind_types::AccessContext::operator_audit(),
            )
            .await
            .unwrap();

        let flower_pos = hits
            .iter()
            .position(|r| r.item.text.contains("flower"))
            .expect("flower belief missing");
        let red_pos = hits
            .iter()
            .position(|r| r.item.text.contains("red car"))
            .expect("red car belief missing");
        let sky_pos = hits
            .iter()
            .position(|r| r.item.text.contains("blue"))
            .expect("sky belief missing");

        assert!(
            flower_pos < red_pos,
            "higher-confidence belief (5 assertions) must outrank equal-overlap lower-confidence one (1 assertion); got: {:?}",
            hits.iter().map(|r| (&r.item.text, r.score)).collect::<Vec<_>>()
        );
        assert!(
            sky_pos > red_pos,
            "zero-overlap belief must rank below any one-overlap belief; got: {:?}",
            hits.iter()
                .map(|r| (&r.item.text, r.score))
                .collect::<Vec<_>>()
        );
        // KeywordScorer always emits "confidence" in the why — distinguishes it from embedder path.
        assert!(
            hits.iter()
                .all(|r| r.why.iter().any(|w| w.contains("confidence"))),
            "KeywordScorer why strings must contain 'confidence'; got: {:?}",
            hits.iter().map(|r| &r.why).collect::<Vec<_>>()
        );
    }

    #[test]
    fn contradiction_config_sensitivity_knob() {
        // Default (s=0.5) must reproduce library defaults.
        let default = contradiction_config_from_env();
        assert!((default.min_confidence_for_conflict - 0.6).abs() < 1e-9);
        assert!((default.min_severity - 0.2).abs() < 1e-9);

        // High sensitivity (s=1.0): lower thresholds → more conflicts surfaced.
        std::env::set_var("YM_CONTRADICTION_SENSITIVITY", "1.0");
        let high = contradiction_config_from_env();
        assert!(
            high.min_confidence_for_conflict < default.min_confidence_for_conflict,
            "high sensitivity must lower min_confidence"
        );
        assert!(
            high.min_severity < default.min_severity,
            "high sensitivity must lower min_severity"
        );

        // Low sensitivity (s=0.0): higher thresholds → fewer conflicts surfaced.
        std::env::set_var("YM_CONTRADICTION_SENSITIVITY", "0.0");
        let low = contradiction_config_from_env();
        assert!(
            low.min_confidence_for_conflict > default.min_confidence_for_conflict,
            "low sensitivity must raise min_confidence"
        );
        assert!(
            low.min_severity > default.min_severity,
            "low sensitivity must raise min_severity"
        );

        // Out-of-range values are clamped, not panicked.
        std::env::set_var("YM_CONTRADICTION_SENSITIVITY", "9999.0");
        let clamped = contradiction_config_from_env();
        assert!(
            (clamped.min_confidence_for_conflict - high.min_confidence_for_conflict).abs() < 1e-9,
            "values >1.0 must clamp to 1.0 behaviour"
        );

        // Garbage value falls back to default.
        std::env::set_var("YM_CONTRADICTION_SENSITIVITY", "not_a_number");
        let fallback = contradiction_config_from_env();
        assert!(
            (fallback.min_confidence_for_conflict - 0.6).abs() < 1e-9,
            "unparseable env var must fall back to default"
        );

        // Clean up so other tests aren't affected.
        std::env::remove_var("YM_CONTRADICTION_SENSITIVITY");
    }
}

#[cfg(test)]
mod actor_ordering_tests {
    use super::*;

    /// READ-YOUR-WRITES THROUGH THE SINGLE QUEUE: a transcript write followed by a bulk read of
    /// the same table must observe the write. This is the causality the consolidation cursor
    /// depends on, and the property a naive two-lane design could have broken (kept from the
    /// lane experiment as the permanent regression lock for whatever scheduling comes later).
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_bulk_read_sees_every_prior_write() {
        let mem = MemoryHandle::spawn(":memory:", 8).unwrap();
        mem.append_message_scoped(
            "user",
            "the garage code is 4417",
            mind_types::Scope::Private("primary".into()),
        )
        .await
        .unwrap();
        let rows = mem.messages_since(0, 50).await.unwrap();
        assert!(
            rows.iter().any(|(_, _, t)| t.contains("4417")),
            "a bulk read must observe a prior write: {rows:?}"
        );
    }

    /// Same-caller ordering: writes issued before a bulk window are visible inside it; writes
    /// issued after are not required to be. Deterministic per caller — await-per-command is
    /// the ordering guarantee, independent of any future queue arrangement.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn same_caller_ordering_is_deterministic() {
        let mem = MemoryHandle::spawn(":memory:", 8).unwrap();
        for i in 0..5 {
            mem.append_message_scoped(
                "user",
                &format!("msg {i}"),
                mind_types::Scope::Private("primary".into()),
            )
            .await
            .unwrap();
        }
        let rows = mem.messages_since(0, 50).await.unwrap();
        let ids: Vec<i64> = rows.iter().map(|(id, _, _)| *id).collect();
        let mut sorted = ids.clone();
        sorted.sort();
        assert_eq!(ids, sorted, "bulk window returns ascending ids");
        assert_eq!(rows.len(), 5);
        // A write AFTER the consumed window must not retro-appear in it.
        mem.append_message_scoped(
            "user",
            "later msg",
            mind_types::Scope::Private("primary".into()),
        )
        .await
        .unwrap();
        assert!(!rows.iter().any(|(_, _, t)| t.contains("later msg")));
    }

    /// E.MQ0 starts from the store that actually backs Mind. The baseline must count every row
    /// after the cursor and preserve scope-level age evidence rather than borrowing persona-store
    /// digest numbers or reporting only the actor queue depth.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn curation_baseline_is_exact_and_namespaced() {
        let mem = MemoryHandle::spawn(":memory:", 8).unwrap();
        mem.append_message_scoped("user", "already distilled", mind_types::Scope::primary())
            .await
            .unwrap();
        mem.append_message_scoped("assistant", "primary pending", mind_types::Scope::primary())
            .await
            .unwrap();
        mem.append_message_scoped("user", "shared pending", mind_types::Scope::Shared)
            .await
            .unwrap();

        let baseline = mem.memory_curation_baseline(1, 40).await.unwrap();
        assert_eq!(baseline.substrate, "Mind/YantrikDB mind_transcript");
        assert_eq!(baseline.cursor_id, 1);
        assert_eq!(baseline.latest_id, 3);
        assert_eq!(baseline.pending, 2);
        assert!(baseline.oldest_pending_ms.is_some());
        assert_eq!(baseline.namespaces.len(), 2);
        assert_eq!(baseline.next_batch_limit, 40);
        assert_eq!(baseline.next_batch_namespaces.len(), 2);
        assert!(baseline
            .namespaces
            .iter()
            .any(|n| n.namespace == "private:primary" && n.pending == 1));
        assert!(baseline
            .namespaces
            .iter()
            .any(|n| n.namespace == "shared" && n.pending == 1));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn curation_baseline_audits_only_the_next_bounded_window() {
        let mem = MemoryHandle::spawn(":memory:", 8).unwrap();
        for i in 0..3 {
            mem.append_message_scoped(
                "user",
                &format!("primary {i}"),
                mind_types::Scope::primary(),
            )
            .await
            .unwrap();
        }
        mem.append_message_scoped("user", "shared later", mind_types::Scope::Shared)
            .await
            .unwrap();

        let baseline = mem.memory_curation_baseline(0, 3).await.unwrap();
        assert_eq!(
            baseline.namespaces.len(),
            2,
            "full backlog sees both scopes"
        );
        assert_eq!(baseline.next_batch_namespaces.len(), 1);
        assert_eq!(
            baseline.next_batch_namespaces[0].namespace,
            "private:primary"
        );
        assert_eq!(baseline.next_batch_namespaces[0].pending, 3);
    }

    #[test]
    fn curation_baseline_fails_closed_on_an_unreadable_namespace_row() {
        let db = YantrikDB::new(":memory:", 8).unwrap();
        ensure_transcript_table(&db);
        db.conn()
            .execute(
                "INSERT INTO mind_transcript (role, text, ts, scope) VALUES (?1, ?2, ?3, ?4)",
                rusqlite::params!["user", "candidate text", now_secs(), vec![0x80_u8]],
            )
            .unwrap();

        assert!(
            memory_curation_baseline(&db, 0, 40).is_err(),
            "an unreadable scope must invalidate the audit, not disappear and make the window look isolated"
        );
    }

    #[test]
    fn consolidation_window_fails_closed_on_an_unreadable_transcript_row() {
        let db = YantrikDB::new(":memory:", 8).unwrap();
        ensure_transcript_table(&db);
        db.conn()
            .execute(
                "INSERT INTO mind_transcript (role, text, ts, scope) VALUES (?1, ?2, ?3, ?4)",
                rusqlite::params!["user", vec![0x80_u8], now_secs(), "private:primary"],
            )
            .unwrap();

        assert!(
            messages_since(&db, 0, 40).is_err(),
            "a malformed candidate must stop the window, not be skipped while a later cursor advances past it"
        );
    }

    /// Under concurrent load nothing is lost, every reply arrives exactly once, and the backlog
    /// gauge drains back to zero — the actor's termination and accounting discipline.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_load_loses_nothing_and_drains_to_zero() {
        let mem = MemoryHandle::spawn(":memory:", 8).unwrap();
        let mut joins = Vec::new();
        for w in 0..8isize {
            let m = mem.clone();
            joins.push(tokio::spawn(async move {
                for i in 0..25 {
                    let txt = format!("worker {w} message {i}");
                    m.append_message_scoped(
                        "user",
                        &txt,
                        mind_types::Scope::Private("primary".into()),
                    )
                    .await
                    .unwrap();
                }
            }));
        }
        for _ in 0..10 {
            let _ = mem.messages_since(0, 100).await.unwrap();
            let _ = mem
                .recent_messages(5, &mind_types::AccessContext::operator_audit())
                .await
                .unwrap();
        }
        for j in joins {
            j.await.unwrap();
        }
        let all = mem.messages_since(0, 10_000).await.unwrap();
        assert_eq!(all.len(), 200, "every write must land exactly once");
        // The gauge is decremented just after the reply is sent, so the last reply can be seen
        // a moment before the gauge reads zero (flaky on slow CI runners). Wait for it to drain.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut d = mem.backlog_depth();
        while d.queued_or_running != 0 && std::time::Instant::now() < deadline {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            d = mem.backlog_depth();
        }
        assert!(d.high_water >= 1, "the queue was exercised: {d:?}");
        assert_eq!(d.queued_or_running, 0, "backlog must drain to zero: {d:?}");
    }
}

#[cfg(test)]
mod lane_experiment {
    use super::*;

    /// LATENCY EXPERIMENT (#[ignore]: seeds a large store; run with `cargo test -p mind-memory
    /// experiment_bulk -- --ignored --nocapture`). Demonstrates the property the lanes exist
    /// for: while a bulk command (snapshot copy) is IN FLIGHT, an interactive read issued
    /// mid-flight completes in a fraction of the bulk op's duration. Run once against the
    /// two-lane pump and once against a forced single-FIFO classification (Cmd::lane() ->
    /// always Interactive) to record both sides of the comparison in the experiment ledger.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "latency experiment: seeds a large store, slow; run manually"]
    async fn experiment_bulk_op_does_not_delay_live_reads() {
        let dir = mind_types::scratch::dir("lane_exp");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("exp.db").to_string_lossy().to_string();
        let mem = MemoryHandle::spawn(&db_path, 8).unwrap();

        // Seed transcript rows until a snapshot copy clears ~80ms (bounded calibration).
        let body = "x".repeat(300);
        let mut batches = 0u32;
        loop {
            for i in 0..500 {
                mem.append_message_scoped(
                    "user",
                    &format!("{batches}:{i} {body}"),
                    mind_types::Scope::Private("primary".into()),
                )
                .await
                .unwrap();
            }
            batches += 1;
            let t0 = std::time::Instant::now();
            let probe = dir.join(format!("probe_{batches}.db"));
            mem.snapshot_to(probe.to_string_lossy().to_string())
                .await
                .unwrap();
            if t0.elapsed() >= std::time::Duration::from_millis(80) || batches >= 40 {
                break;
            }
        }

        // Start the bulk op; wait until its destination file appears (= copy genuinely running).
        let dest_path = dir.join("final.db");
        let m2 = mem.clone();
        let bg = tokio::spawn(async move {
            let t = std::time::Instant::now();
            m2.snapshot_to(dest_path.to_string_lossy().to_string())
                .await
                .unwrap();
            t.elapsed()
        });
        let dest = dir.join("final.db");
        let mut waited = std::time::Duration::ZERO;
        while !dest.exists() && waited < std::time::Duration::from_secs(5) {
            tokio::time::sleep(std::time::Duration::from_millis(2)).await;
            waited += std::time::Duration::from_millis(2);
        }
        assert!(dest.exists(), "bulk op never started");

        let t0 = std::time::Instant::now();
        let _ = mem
            .recent_messages(10, &mind_types::AccessContext::operator_audit())
            .await
            .unwrap();
        let interactive_dt = t0.elapsed();
        let bg_dt = bg.await.unwrap();

        println!(
            "EXPERIMENT seed_batches={batches} interactive_read={interactive_dt:?} background_total={bg_dt:?}"
        );
        assert!(
            interactive_dt < bg_dt / 2,
            "live read serialized behind bulk op: interactive {interactive_dt:?} vs bg {bg_dt:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// P.3b (Codex's review of P.3a): a same-size re-seal in place is read on the very next scan
    /// with no sleep past any timestamp tick — the cache fingerprint is canonical path | size |
    /// mtime in NANOSECONDS, and a seal takes longer than the tick those round to. The cache holds
    /// one entry per file across re-seals, and the cost of a cold and a warm scan of a twelve-file
    /// library is measured here, not assumed.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_same_size_reseal_in_place_is_read_on_the_very_next_scan() {
        use mind_types::MemoryFacade;
        let dir = mind_types::scratch::dir("p3b_reseal");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let dest = dir.join("games.ydbpack");
        let seal = |cov: &str| {
            let _ = std::fs::remove_file(&dest);
            fixtures::seal_fixture_pack_full(
                dest.to_str().unwrap(),
                "yantrik",
                "game-feel",
                "0.1.0",
                "game_feel",
                &["one row"],
                Some(&[cov]),
                None,
                None,
            )
            .unwrap()
        };
        seal("alpha bravo one");
        let size1 = std::fs::metadata(&dest).unwrap().len();
        let mem = MemoryHandle::spawn(":memory:", 64).unwrap();
        mem.set_pack_library(dir.to_str().unwrap()).await.unwrap();
        assert_eq!(
            mem.available_packs().await.unwrap()[0].coverage,
            vec!["alpha bravo one".to_string()]
        );
        // Immediately: same name, same size, new coverage.
        seal("alpha bravo two");
        assert_eq!(
            std::fs::metadata(&dest).unwrap().len(),
            size1,
            "the re-seal must be the same size for this to test anything"
        );
        assert_eq!(
            mem.available_packs().await.unwrap()[0].coverage,
            vec!["alpha bravo two".to_string()]
        );
        // Bounded: two versions of one file, one cache entry. Third seal, then the pure function.
        seal("alpha bravo six");
        let mut cache: std::collections::HashMap<String, Option<ManifestView>> = Default::default();
        assert!(cached_manifest(&mut cache, dest.to_str().unwrap()).is_some());
        assert_eq!(cache.len(), 1);
        seal("alpha bravo ten");
        assert_eq!(
            cached_manifest(&mut cache, dest.to_str().unwrap()).map(|m| m.coverage.clone()),
            Some(vec!["alpha bravo ten".to_string()])
        );
        assert_eq!(
            cache.len(),
            1,
            "older fingerprints of the same path are evicted: {:?}",
            cache.keys().collect::<Vec<_>>()
        );
        // The bill: a twelve-file library, one cold scan and one warm scan.
        for i in 0..11 {
            let d = dir.join(format!("p{i:02}.ydbpack"));
            fixtures::seal_fixture_pack_full(
                d.to_str().unwrap(),
                "yantrik",
                &format!("pack-{i}"),
                "0.1.0",
                &format!("ns_{i}"),
                &["one row"],
                Some(&["a phrase"]),
                None,
                None,
            )
            .unwrap();
        }
        let t = std::time::Instant::now();
        let cat = mem.available_packs().await.unwrap();
        let cold = t.elapsed();
        let t = std::time::Instant::now();
        let again = mem.available_packs().await.unwrap();
        let warm = t.elapsed();
        assert_eq!(cat.len(), 12);
        assert_eq!(again.len(), 12);
        eprintln!(
            "catalog scan of {} library files: cold {cold:?}, warm {warm:?}",
            cat.len()
        );
        assert!(
            cold < std::time::Duration::from_secs(2) && warm < std::time::Duration::from_secs(1),
            "a scan must stay cheap: cold {cold:?} warm {warm:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// P.3b: one id, one entry, on BOTH loops — a second mounted entry with the same id is dropped
    /// deterministically (first wins), a library copy of a mounted pack is not listed twice, and a
    /// later file claiming an earlier file's id is dropped and named.
    #[test]
    fn duplicate_ids_resolve_first_wins_across_mounted_entries_too() {
        use mind_types::memory::PackCatalogEntry;
        let entry = |id: &str, path: &str, mounted: bool| PackCatalogEntry {
            pack_id: id.into(),
            path: path.into(),
            content_digest: Some(format!("d-{path}")),
            coverage: vec![format!("c-{path}")],
            floor: 0.55,
            mounted,
            signer: None,
        };
        let mut out = Vec::new();
        catalog_push(&mut out, entry("yantrik.a@1", "/m/a.ydbpack", true));
        catalog_push(&mut out, entry("yantrik.a@1", "/m/a-copy.ydbpack", true)); // a mounted duplicate
        catalog_push(&mut out, entry("yantrik.a@1", "/m/a.ydbpack", false)); // the library copy of the mount
        catalog_push(&mut out, entry("yantrik.b@1", "/lib/b.ydbpack", false));
        catalog_push(
            &mut out,
            entry("yantrik.b@1", "/lib/b-later.ydbpack", false),
        ); // a later file, same id
        assert_eq!(out.len(), 2, "{out:?}");
        assert!(
            out[0].mounted
                && out[0].path == "/m/a.ydbpack"
                && out[0].coverage == vec!["c-/m/a.ydbpack"],
            "{:?}",
            out[0]
        );
        assert!(
            !out[1].mounted && out[1].path == "/lib/b.ydbpack",
            "{:?}",
            out[1]
        );
    }

    async fn mounted_ids(mem: &MemoryHandle) -> Vec<String> {
        use mind_types::MemoryFacade;
        mem.mounted_packs()
            .await
            .unwrap()
            .into_iter()
            .map(|p| p.id)
            .collect()
    }

    /// P.4 v1 (E.PK4): a standing lease MOUNTS the library pack at grant and UNMOUNTS it at release
    /// — unless the pack is also installed, which a lease never removes. The cap holds, a second
    /// grant extends instead of duplicating, a refused grant mounts nothing, and releasing what is
    /// not leased is a no-op.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_standing_lease_mounts_at_grant_and_unmounts_at_release_unless_installed() {
        let _lease_tests = lease_test_lock().await;
        use mind_types::memory::{LeaseEnd, LEASE_CAP};
        use mind_types::MemoryFacade;
        let dir = mind_types::scratch::dir("p4_lease");
        let _ = std::fs::remove_dir_all(&dir);
        let lib = dir.join("library");
        std::fs::create_dir_all(&lib).unwrap();
        let mk = |file: &str, name: &str, ns: &str, cov: &[&str]| {
            fixtures::seal_fixture_pack_full(
                lib.join(file).to_str().unwrap(),
                "yantrik",
                name,
                "0.1.0",
                ns,
                &["one row"],
                Some(cov),
                None,
                None,
            )
            .unwrap()
        };
        let games = mk(
            "games.ydbpack",
            "game-feel",
            "game_feel",
            &["tuning the feel of a 2D platformer"],
        );
        let wages = mk(
            "wages.ydbpack",
            "uk-rates",
            "uk_rates",
            &["UK statutory rates"],
        );
        let cad = mk(
            "cad.ydbpack",
            "cad-craft",
            "cad_craft",
            &["parametric CAD modelling"],
        );
        let db = dir.join("mind.db");
        let mem = MemoryHandle::spawn(db.to_str().unwrap(), 64).unwrap();
        mem.set_pack_library(lib.to_str().unwrap()).await.unwrap();
        assert!(mem.leases().await.unwrap().is_empty());

        let l = mem
            .lease_pack(&games, 2, "platformer week", "operator")
            .await
            .unwrap();
        assert_eq!(l.pack_id, games);
        assert!(
            l.expires_ms > l.granted_ms
                && l.reason == "platformer week"
                && l.granted_by == "operator"
        );
        assert!(
            l.content_digest.is_some(),
            "the grant names the artifact it granted: {l:?}"
        );
        assert_eq!(
            mounted_ids(&mem).await,
            vec![games.clone()],
            "mounted at grant"
        );
        assert!(mem
            .available_packs()
            .await
            .unwrap()
            .iter()
            .any(|e| e.pack_id == games && e.mounted));

        let l2 = mem
            .lease_pack(&games, 5, "one more week", "operator")
            .await
            .unwrap();
        assert!(l2.expires_ms > l.expires_ms && l2.reason == "one more week");
        assert_eq!(
            mem.leases().await.unwrap().len(),
            1,
            "a second grant extends, it does not duplicate"
        );

        mem.lease_pack(&wages, 1, "payroll", "operator")
            .await
            .unwrap();
        let e = mem
            .lease_pack(&cad, 1, "cad", "operator")
            .await
            .unwrap_err()
            .to_string();
        assert!(
            e.contains("lease cap") && e.contains(&LEASE_CAP.to_string()),
            "{e}"
        );
        assert_eq!(
            mounted_ids(&mem).await.len(),
            2,
            "the refused lease mounted nothing"
        );

        let ended = mem
            .release_pack(&games, LeaseEnd::Released)
            .await
            .unwrap()
            .expect("was leased");
        assert_eq!(ended.pack_id, games);
        assert_eq!(
            mounted_ids(&mem).await,
            vec![wages.clone()],
            "unmounted at release"
        );
        assert!(
            mem.release_pack(&games, LeaseEnd::Released)
                .await
                .unwrap()
                .is_none(),
            "releasing what is not leased is a no-op"
        );

        // Installed: a lease never removes an adopted pack.
        mem.release_pack(&wages, LeaseEnd::Released).await.unwrap();
        assert!(mounted_ids(&mem).await.is_empty());
        mem.install_pack(lib.join("wages.ydbpack").to_str().unwrap())
            .await
            .unwrap();
        mem.lease_pack(&wages, 1, "payroll again", "operator")
            .await
            .unwrap();
        assert!(mem
            .release_pack(&wages, LeaseEnd::Released)
            .await
            .unwrap()
            .is_some());
        assert_eq!(
            mounted_ids(&mem).await,
            vec![wages.clone()],
            "installed stays mounted after its lease ends"
        );

        // Grants that are refused grant nothing.
        let e = mem
            .lease_pack(&games, 0, "zero days", "operator")
            .await
            .unwrap_err()
            .to_string();
        assert!(e.contains("days must be between 1 and 90"), "{e}");
        let e = mem
            .lease_pack(&games, 9999, "too long", "operator")
            .await
            .unwrap_err()
            .to_string();
        assert!(e.contains("days must be between 1 and 90"), "{e}");
        let e = mem
            .lease_pack("yantrik/nope@9.9.9", 1, "x", "operator")
            .await
            .unwrap_err()
            .to_string();
        assert!(e.contains("no pack"), "{e}");
        let e = mem
            .lease_pack(&games, 1, "   ", "operator")
            .await
            .unwrap_err()
            .to_string();
        assert!(e.contains("reason"), "{e}");
        assert!(mem.leases().await.unwrap().is_empty());
        assert_eq!(mounted_ids(&mem).await, vec![wages.clone()]);
        drop(mem);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// P.4 v1: expiry is swept on demand (the poll loop calls it with the clock), and an id two
    /// library files claim with different digests is refused — nothing is mounted under an
    /// ambiguous name.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_expired_lease_is_swept_and_an_ambiguous_artifact_is_refused() {
        let _lease_tests = lease_test_lock().await;
        use mind_types::MemoryFacade;
        let dir = mind_types::scratch::dir("p4_sweep");
        let _ = std::fs::remove_dir_all(&dir);
        let lib = dir.join("library");
        std::fs::create_dir_all(&lib).unwrap();
        let games = fixtures::seal_fixture_pack_full(
            lib.join("games.ydbpack").to_str().unwrap(),
            "yantrik",
            "game-feel",
            "0.1.0",
            "game_feel",
            &["one row"],
            Some(&["tuning the feel of a 2D platformer"]),
            None,
            None,
        )
        .unwrap();
        let mem = MemoryHandle::spawn(":memory:", 64).unwrap();
        mem.set_pack_library(lib.to_str().unwrap()).await.unwrap();

        let l = mem
            .lease_pack(&games, 1, "a day", "operator")
            .await
            .unwrap();
        assert!(
            mem.sweep_leases(l.expires_ms - 1).await.unwrap().is_empty(),
            "not due yet"
        );
        assert_eq!(mounted_ids(&mem).await, vec![games.clone()]);
        let ended = mem.sweep_leases(l.expires_ms).await.unwrap();
        assert_eq!(ended.len(), 1);
        assert_eq!(ended[0].pack_id, games);
        assert!(mounted_ids(&mem).await.is_empty(), "unmounted at expiry");
        assert!(mem.leases().await.unwrap().is_empty());

        // Two files, one id, different rows (so different digests): ambiguous, refused, nothing mounted.
        let a = fixtures::seal_fixture_pack_full(
            lib.join("dup-a.ydbpack").to_str().unwrap(),
            "yantrik",
            "dup",
            "0.1.0",
            "dup",
            &["alpha"],
            Some(&["dup"]),
            None,
            None,
        )
        .unwrap();
        let b = fixtures::seal_fixture_pack_full(
            lib.join("dup-b.ydbpack").to_str().unwrap(),
            "yantrik",
            "dup",
            "0.1.0",
            "dup",
            &["beta"],
            Some(&["dup"]),
            None,
            None,
        )
        .unwrap();
        assert_eq!(a, b, "same id by construction");
        let e = mem
            .lease_pack(&a, 1, "x", "operator")
            .await
            .unwrap_err()
            .to_string();
        assert!(e.contains("different digests"), "{e}");
        assert!(
            mounted_ids(&mem).await.is_empty(),
            "an ambiguous artifact mounts nothing"
        );
        assert!(mem.leases().await.unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The lease tests share one process-wide failure-seam switch, so they run one at a time.
    /// `cargo test` is parallel by default and a seam armed in one test would otherwise fail the
    /// mount inside another — which is exactly what it did the first time this suite ran.
    #[cfg(test)]
    static LEASE_TESTS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    #[cfg(test)]
    async fn lease_test_lock() -> tokio::sync::MutexGuard<'static, ()> {
        LEASE_TESTS.lock().await
    }

    /// A guard that owns the failure-seam switch, so a panicking assertion can never leave the
    /// seam armed for another test in the same process.
    #[cfg(test)]
    struct Seam;
    #[cfg(test)]
    impl Seam {
        fn arm(bits: u8) -> Seam {
            FAIL_SEAM.store(bits, std::sync::atomic::Ordering::SeqCst);
            Seam
        }
    }
    #[cfg(test)]
    impl Drop for Seam {
        fn drop(&mut self) {
            FAIL_SEAM.store(0, std::sync::atomic::Ordering::SeqCst);
        }
    }

    /// Windows keeps a mapped SQLite file open a moment after its owner is dropped, and an
    /// unchecked `remove_file` there silently does nothing — which once made a lease test assert
    /// against an artifact that was never actually deleted. Deleting is part of what these tests
    /// MEAN, so it is retried and then verified.
    #[cfg(test)]
    fn must_delete(path: &std::path::Path) {
        // The budget was 50 x 20ms = one second, which holds when this suite runs alone and does
        // NOT hold under `cargo test --workspace`, where seventeen test binaries compete for the
        // disk: the handle outlives the second and a green change gets a red suite for a reason
        // that has nothing to do with it. Back off up to ~10s instead — a passing run still costs
        // one attempt, so the ceiling is paid only by the case that would otherwise fail.
        let mut last = String::from("no attempt was made");
        for attempt in 0..80u32 {
            match std::fs::remove_file(path) {
                Ok(()) if !path.exists() => return,
                // Windows accepts the delete and defers it while any handle is open; the path
                // keeps resolving until the last one closes. That is a WAIT, not a failure.
                Ok(()) => last = "delete accepted but the path still resolves (deferred)".into(),
                Err(e) => last = e.to_string(),
            }
            std::thread::sleep(std::time::Duration::from_millis(u64::from(
                20 + attempt.min(10) * 12,
            )));
        }
        panic!(
            "could not delete {} — the test's premise never held; last attempt said: {last}",
            path.display()
        );
    }

    /// THE PREMISE THE RECONCILER EXISTS FOR: a plain `mount_pack` does NOT survive reopening the
    /// database. Asserted rather than assumed, because every restart guarantee in P.4a is built on
    /// it — if a future engine made mounts durable, the reconciler's remount would become a
    /// double-attach and this test is where that would be caught.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_mount_does_not_survive_a_reopen() {
        let _lease_tests = lease_test_lock().await;
        use mind_types::MemoryFacade;
        let dir = mind_types::scratch::dir("probe_mount");
        let _ = std::fs::remove_dir_all(&dir);
        let lib = dir.join("library");
        std::fs::create_dir_all(&lib).unwrap();
        let id = fixtures::seal_fixture_pack_full(
            lib.join("p.ydbpack").to_str().unwrap(),
            "yantrik",
            "probe",
            "0.1.0",
            "probe_ns",
            &["one row"],
            Some(&["a phrase"]),
            None,
            None,
        )
        .unwrap();
        let db = dir.join("mind.db");
        {
            let mem = MemoryHandle::spawn(db.to_str().unwrap(), 64).unwrap();
            mem.mount_pack(lib.join("p.ydbpack").to_str().unwrap())
                .await
                .unwrap();
            let briefs = mem.mounted_packs().await.unwrap();
            assert_eq!(briefs.len(), 1, "{briefs:?}");
            assert_eq!(briefs[0].id, id);
            assert!(!briefs[0].installed, "a plain mount is not an install");
        }
        {
            let mem = MemoryHandle::spawn(db.to_str().unwrap(), 64).unwrap();
            let briefs = mem.mounted_packs().await.unwrap();
            assert!(
                briefs.is_empty(),
                "a transient mount must not come back by itself: {briefs:?}"
            );
            assert!(
                mem.recall_from_packs("a phrase one row", 4)
                    .await
                    .unwrap()
                    .is_empty(),
                "and its rows must be unreachable"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// P.4a (Codex's review of P.4): THE FAILURE MATRIX. Every seam between "the pack is attached"
    /// and "the table says so" is forced to fail, and after each one the two must still agree —
    /// no untracked mounted pack, no active row over an unmounted pack, no lost record.
    /// Single-threaded: the seam switch is process-wide.
    #[tokio::test(flavor = "current_thread")]
    async fn every_lease_seam_that_can_fail_leaves_state_and_mounts_agreeing() {
        let _lease_tests = lease_test_lock().await;
        use mind_types::memory::{LeaseEnd, LeaseState};
        use mind_types::MemoryFacade;
        let dir = mind_types::scratch::dir("p4a_seams");
        let _ = std::fs::remove_dir_all(&dir);
        let lib = dir.join("library");
        std::fs::create_dir_all(&lib).unwrap();
        let games = fixtures::seal_fixture_pack_full(
            lib.join("games.ydbpack").to_str().unwrap(),
            "yantrik",
            "game-feel",
            "0.1.0",
            "game_feel",
            &["one row"],
            Some(&["platformer feel"]),
            None,
            None,
        )
        .unwrap();
        let mem = MemoryHandle::spawn(":memory:", 64).unwrap();
        mem.set_pack_library(lib.to_str().unwrap()).await.unwrap();

        // 1. MOUNT FAILS → no row, nothing mounted, no event.
        {
            let _seam = Seam::arm(SEAM_MOUNT);
            let e = mem
                .lease_pack(&games, 1, "mount fails", "operator")
                .await
                .unwrap_err()
                .to_string();
            assert!(e.contains("mount failed"), "{e}");
        }
        assert!(mem.leases().await.unwrap().is_empty());
        assert!(
            mounted_ids(&mem).await.is_empty(),
            "a failed mount leaves nothing attached"
        );
        assert!(
            mem.pending_lease_events().await.unwrap().is_empty(),
            "and nothing to record"
        );

        // 2. GRANT TRANSACTION FAILS after a successful mount → the mount is compensated.
        {
            let _seam = Seam::arm(SEAM_GRANT_TX);
            let e = mem
                .lease_pack(&games, 1, "tx fails", "operator")
                .await
                .unwrap_err()
                .to_string();
            assert!(e.contains("could not record the lease"), "{e}");
        }
        assert!(mem.leases().await.unwrap().is_empty(), "no row");
        assert!(
            mounted_ids(&mem).await.is_empty(),
            "and no untracked mounted pack"
        );
        assert!(mem.pending_lease_events().await.unwrap().is_empty());

        // A clean grant, for the release seams. Its event is durable immediately.
        let l = mem
            .lease_pack(&games, 1, "the real one", "operator")
            .await
            .unwrap();
        assert!(l.mounted_by_lease && l.state == LeaseState::Active);
        assert_eq!(mounted_ids(&mem).await, vec![games.clone()]);
        let queued = mem.pending_lease_events().await.unwrap();
        assert_eq!(queued.len(), 1);
        assert_eq!(queued[0].kind, "leased");
        assert!(
            queued[0].event_id.contains(&games),
            "{:?}",
            queued[0].event_id
        );

        // 3. UNMOUNT FAILS → the ending is already durable; the row waits in `releasing`, is not
        //    served, and the pack is still attached (nothing was lost either way).
        {
            let _seam = Seam::arm(SEAM_UNMOUNT);
            let e = mem
                .release_pack(&games, LeaseEnd::Released)
                .await
                .unwrap_err()
                .to_string();
            assert!(e.contains("unmount failed"), "{e}");
        }
        let ls = mem.leases().await.unwrap();
        assert_eq!(ls.len(), 1);
        assert_eq!(
            ls[0].state,
            LeaseState::Releasing,
            "never a healthy lease again"
        );
        assert!(
            !ls[0].is_serving(now_ms_i64()),
            "a releasing lease does not serve"
        );
        let events = mem.pending_lease_events().await.unwrap();
        assert_eq!(
            events.len(),
            2,
            "the end was recorded before the unmount was attempted: {events:?}"
        );
        assert!(events
            .iter()
            .any(|e| e.kind == "released" && e.end_reason == Some(LeaseEnd::Released)));

        // 4. DELETE FAILS after a successful unmount → still `releasing`, pack detached, retryable.
        {
            let _seam = Seam::arm(SEAM_RELEASE_TX);
            let e = mem
                .release_pack(&games, LeaseEnd::Released)
                .await
                .unwrap_err()
                .to_string();
            assert!(e.contains("release transaction failed"), "{e}");
        }
        assert!(
            mounted_ids(&mem).await.is_empty(),
            "the pack really was detached"
        );
        let ls = mem.leases().await.unwrap();
        assert_eq!(
            ls[0].state,
            LeaseState::Releasing,
            "an active row over an unmounted pack is never exposed"
        );
        assert_eq!(
            mem.pending_lease_events().await.unwrap().len(),
            2,
            "and the ending is recorded exactly once"
        );

        // 5. The retry completes it — the sweep picks up `releasing` rows without waiting for expiry.
        let ended = mem.sweep_leases(now_ms_i64()).await.unwrap();
        assert_eq!(ended.len(), 1, "the interrupted release finished");
        assert!(mem.leases().await.unwrap().is_empty());
        assert_eq!(
            mem.pending_lease_events().await.unwrap().len(),
            2,
            "still exactly two events — the id is the identity"
        );

        // 6. DUPLICATE DRAIN: acknowledging twice is a no-op, and a re-queued event with the same
        //    identity cannot become a second record.
        for e in mem.pending_lease_events().await.unwrap() {
            mem.ack_lease_event(&e.event_id).await.unwrap();
            mem.ack_lease_event(&e.event_id).await.unwrap();
        }
        assert!(mem.pending_lease_events().await.unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// P.4a: a lease never unmounts a pack it did not attach, and a pack adopted DURING a lease
    /// survives its ending.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_lease_unmounts_only_what_it_attached() {
        let _lease_tests = lease_test_lock().await;
        use mind_types::memory::LeaseEnd;
        use mind_types::MemoryFacade;
        let dir = mind_types::scratch::dir("p4a_own");
        let _ = std::fs::remove_dir_all(&dir);
        let lib = dir.join("library");
        std::fs::create_dir_all(&lib).unwrap();
        let games = fixtures::seal_fixture_pack_full(
            lib.join("games.ydbpack").to_str().unwrap(),
            "yantrik",
            "game-feel",
            "0.1.0",
            "game_feel",
            &["one row"],
            Some(&["platformer feel"]),
            None,
            None,
        )
        .unwrap();
        let mem = MemoryHandle::spawn(":memory:", 64).unwrap();
        mem.set_pack_library(lib.to_str().unwrap()).await.unwrap();

        // The operator mounted it themselves; the lease is granted over a pack already attached.
        mem.mount_pack(lib.join("games.ydbpack").to_str().unwrap())
            .await
            .unwrap();
        let l = mem
            .lease_pack(&games, 1, "borrowing what is already here", "operator")
            .await
            .unwrap();
        assert!(!l.mounted_by_lease, "the lease did not attach it: {l:?}");
        mem.release_pack(&games, LeaseEnd::Released).await.unwrap();
        assert_eq!(
            mounted_ids(&mem).await,
            vec![games.clone()],
            "the operator's own mount survives the lease"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// P.4a: RESTART. A file-backed mind is reopened at each durable state and must come back
    /// consistent — an active lease remounted, an expired one ended without ever being mounted, an
    /// interrupted release finished, and a lease whose artifact changed quarantined rather than
    /// silently re-granted over different content.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_restart_reconciles_every_durable_lease_state() {
        let _lease_tests = lease_test_lock().await;
        use mind_types::memory::{LeaseEnd, LeaseState};
        use mind_types::MemoryFacade;
        let dir = mind_types::scratch::dir("p4a_restart");
        let _ = std::fs::remove_dir_all(&dir);
        let lib = dir.join("library");
        std::fs::create_dir_all(&lib).unwrap();
        let mk = |file: &str, name: &str, ns: &str, rows: &[&str]| {
            fixtures::seal_fixture_pack_full(
                lib.join(file).to_str().unwrap(),
                "yantrik",
                name,
                "0.1.0",
                ns,
                rows,
                Some(&["a phrase"]),
                None,
                None,
            )
            .unwrap()
        };
        let games = mk("games.ydbpack", "game-feel", "game_feel", &["one row"]);
        let wages = mk("wages.ydbpack", "uk-rates", "uk_rates", &["one row"]);
        let db = dir.join("mind.db");
        let open = || MemoryHandle::spawn(db.to_str().unwrap(), 64).unwrap();

        // 1. ACTIVE ACROSS A RESTART: the transient mount is gone, and the lease is owed it back.
        {
            let mem = open();
            mem.set_pack_library(lib.to_str().unwrap()).await.unwrap();
            mem.lease_pack(&games, 30, "across a restart", "operator")
                .await
                .unwrap();
            assert_eq!(mounted_ids(&mem).await, vec![games.clone()]);
        }
        {
            // The actor reconciles at startup, BEFORE it serves a command — so the pack is already
            // back by the time anything can ask for it. That is the property under test; the
            // explicit call below only proves it is idempotent.
            let mem = open();
            assert_eq!(
                mounted_ids(&mem).await,
                vec![games.clone()],
                "an active lease is served again after a restart"
            );
            mem.set_pack_library(lib.to_str().unwrap()).await.unwrap();
            let again = mem.reconcile_leases().await.unwrap();
            assert!(
                again.is_empty(),
                "reconciling twice changes nothing: {again:?}"
            );
            let ls = mem.leases().await.unwrap();
            assert_eq!(ls[0].state, LeaseState::Active);
            assert!(ls[0].mounted_by_lease);
            assert_eq!(mounted_ids(&mem).await, vec![games.clone()]);
        }
        // 2. EXPIRED WHILE DOWN: ended on the way up, never mounted.
        {
            let mem = open();
            mem.set_pack_library(lib.to_str().unwrap()).await.unwrap();
            mem.release_pack(&games, LeaseEnd::Released).await.unwrap();
            mem.lease_pack(&wages, 1, "will expire", "operator")
                .await
                .unwrap();
        }
        {
            // Backdate it the way real time would have.
            let mem = open();
            mem.set_pack_library(lib.to_str().unwrap()).await.unwrap();
            mem.expire_lease_for_test(&wages).await.unwrap();
        }
        {
            let mem = open();
            assert!(
                mounted_ids(&mem).await.is_empty(),
                "an expired lease is never remounted"
            );
            assert!(
                mem.leases().await.unwrap().is_empty(),
                "it was ended on the way up"
            );
            assert!(
                mem.pending_lease_events()
                    .await
                    .unwrap()
                    .iter()
                    .any(|e| e.kind == "released" && e.end_reason == Some(LeaseEnd::Expired)),
                "and the ending is durable, waiting for the recorder"
            );
        }
        // 3. THE ARTIFACT CHANGED UNDER THE LEASE: quarantined, not mounted, visible.
        {
            let mem = open();
            mem.set_pack_library(lib.to_str().unwrap()).await.unwrap();
            for e in mem.pending_lease_events().await.unwrap() {
                mem.ack_lease_event(&e.event_id).await.unwrap();
            }
            mem.lease_pack(&games, 30, "granted over the old rows", "operator")
                .await
                .unwrap();
        }
        must_delete(&lib.join("games.ydbpack"));
        let regames = mk(
            "games.ydbpack",
            "game-feel",
            "game_feel",
            &["DIFFERENT rows entirely"],
        );
        assert_eq!(
            regames, games,
            "same id, different content — the case the wall exists for"
        );
        {
            let mem = open();
            assert!(
                mounted_ids(&mem).await.is_empty(),
                "a changed artifact is never silently mounted under an old lease"
            );
            mem.set_pack_library(lib.to_str().unwrap()).await.unwrap();
            let ls = mem.leases().await.unwrap();
            assert_eq!(ls[0].state, LeaseState::Quarantined, "{ls:?}");
            assert!(
                ls[0]
                    .note
                    .as_deref()
                    .unwrap_or("")
                    .contains("digest or signer changed"),
                "{ls:?}"
            );
            assert!(!ls[0].is_serving(now_ms_i64()));
            // Extending a quarantined lease is refused; releasing it clears it.
            let e = mem
                .lease_pack(&games, 5, "extend the quarantined", "operator")
                .await
                .unwrap_err()
                .to_string();
            assert!(e.contains("quarantined"), "{e}");
            assert!(mem
                .release_pack(&games, LeaseEnd::Released)
                .await
                .unwrap()
                .is_some());
            assert!(mem.leases().await.unwrap().is_empty());
        }
        // 4. THE ARTIFACT VANISHED: also quarantined, with its own reason.
        {
            let mem = open();
            mem.set_pack_library(lib.to_str().unwrap()).await.unwrap();
            mem.lease_pack(&wages, 30, "about to vanish", "operator")
                .await
                .unwrap();
        }
        must_delete(&lib.join("wages.ydbpack"));
        {
            let mem = open();
            let ls = mem.leases().await.unwrap();
            assert!(
                mounted_ids(&mem).await.is_empty(),
                "a lease whose artifact is gone must not be mounted: leases={ls:?}"
            );
            assert_eq!(ls[0].state, LeaseState::Quarantined, "{ls:?}");
            assert!(
                ls[0].note.as_deref().unwrap_or("").contains("gone"),
                "{ls:?}"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// P.4a: expiry is enforced where a pack becomes VISIBLE, so a frontend without the poll loop —
    /// or a stopped loop — can never serve an expired lease.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn expiry_is_enforced_at_the_visibility_boundary_not_only_by_the_poll_loop() {
        let _lease_tests = lease_test_lock().await;
        use mind_types::MemoryFacade;
        let dir = mind_types::scratch::dir("p4a_vis");
        let _ = std::fs::remove_dir_all(&dir);
        let lib = dir.join("library");
        std::fs::create_dir_all(&lib).unwrap();
        let games = fixtures::seal_fixture_pack_full(
            lib.join("games.ydbpack").to_str().unwrap(),
            "yantrik",
            "game-feel",
            "0.1.0",
            "game_feel",
            &["Coyote time: 80 to 100 ms after leaving a ledge."],
            Some(&["platformer feel"]),
            None,
            None,
        )
        .unwrap();
        let mem = MemoryHandle::spawn(":memory:", 64).unwrap();
        mem.set_pack_library(lib.to_str().unwrap()).await.unwrap();
        mem.lease_pack(&games, 1, "will expire", "operator")
            .await
            .unwrap();
        assert!(!mem
            .recall_from_packs("coyote time after a ledge", 4)
            .await
            .unwrap()
            .is_empty());
        mem.expire_lease_for_test(&games).await.unwrap();
        // No sweep is called. The very next recall must not see the pack.
        let hits = mem
            .recall_from_packs("coyote time after a ledge", 4)
            .await
            .unwrap();
        assert!(hits.is_empty(), "an expired lease served a turn: {hits:?}");
        assert!(
            mem.mounted_packs().await.unwrap().is_empty(),
            "and it was detached"
        );
        assert!(mem.leases().await.unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// P.4a: `packs-evil` must not look installed because `packs` is a prefix of it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_sibling_directory_sharing_a_prefix_is_not_the_install_dir() {
        let dir = mind_types::scratch::dir("p4a_prefix");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("packs")).unwrap();
        std::fs::create_dir_all(dir.join("packs-evil")).unwrap();
        let db_path = dir.join("mind.db");
        let db = YantrikDB::new(db_path.to_str().unwrap(), 64).unwrap();
        let Some(pack_dir) = db.pack_dir() else {
            let _ = std::fs::remove_dir_all(&dir);
            return; // no install dir on this build: nothing to confuse
        };
        let evil = format!("{}-evil/x.ydbpack", pack_dir.to_string_lossy());
        let inside = pack_dir.join("x.ydbpack").to_string_lossy().to_string();
        std::fs::create_dir_all(format!("{}-evil", pack_dir.to_string_lossy())).ok();
        assert!(
            !is_installed_path(&db, &evil),
            "a sibling sharing a prefix is not the install dir: {evil}"
        );
        assert!(
            is_installed_path(&db, &inside),
            "a file in the install dir is installed: {inside}"
        );
        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// P.4c (Codex's review of P.4a), P1-1: SERVING IS GATED BY THE DURABLE STATE, NOT THE MOUNT.
    /// An unmount that fails leaves the lease `releasing` and the pack physically attached — and
    /// P.4a went on answering from it, because everything downstream asked the engine what was
    /// mounted. The test asks what a TURN would actually get: recall rows and the prompt block.
    #[tokio::test(flavor = "current_thread")]
    async fn a_pack_whose_lease_stopped_serving_cannot_reach_a_turn_even_if_it_is_still_mounted() {
        let _lease_tests = lease_test_lock().await;
        use mind_types::memory::{LeaseEnd, LeaseState};
        use mind_types::MemoryFacade;
        let dir = mind_types::scratch::dir("p4c_vis");
        let _ = std::fs::remove_dir_all(&dir);
        let lib = dir.join("library");
        std::fs::create_dir_all(&lib).unwrap();
        let games = fixtures::seal_fixture_pack_full(
            lib.join("games.ydbpack").to_str().unwrap(),
            "yantrik",
            "game-feel",
            "0.1.0",
            "game_feel",
            &["Coyote time: allow the jump for 80 to 100 ms after leaving a ledge."],
            Some(&["tuning the feel of a 2D platformer"]),
            None,
            None,
        )
        .unwrap();
        let mem = MemoryHandle::spawn(":memory:", 64).unwrap();
        mem.set_pack_library(lib.to_str().unwrap()).await.unwrap();
        let q = "coyote time after leaving a ledge";

        mem.lease_pack(&games, 5, "serving", "operator")
            .await
            .unwrap();
        assert!(
            !mem.recall_from_packs(q, 4).await.unwrap().is_empty(),
            "a serving lease reaches a turn"
        );
        assert!(
            mem.pack_context().await.unwrap().is_some(),
            "and its rules reach the prompt"
        );

        // The unmount fails: the ending is durable and the pack is still attached. Everything
        // below stays inside the armed seam, because every read of the mounted list runs the
        // visibility gate — which would detach it, and that IS the behaviour under test.
        {
            let _seam = Seam::arm(SEAM_UNMOUNT);
            assert!(mem.release_pack(&games, LeaseEnd::Released).await.is_err());
            let ls = mem.leases().await.unwrap();
            assert_eq!(ls[0].state, LeaseState::Releasing);
            assert_eq!(
                mounted_ids(&mem).await,
                vec![games.clone()],
                "the premise: it really is still mounted"
            );

            // So: what does a TURN get?
            let hits = mem.recall_from_packs(q, 4).await.unwrap();
            assert!(
                hits.is_empty(),
                "a releasing lease's rows reached a turn: {hits:?}"
            );
            let ctx = mem.pack_context().await.unwrap();
            assert!(
                ctx.is_none(),
                "a releasing lease's rules reached the prompt: {ctx:?}"
            );
            assert!(
                mem.probe_packs(q, 4).await.unwrap().is_empty(),
                "and the probe must agree with the turn"
            );
        }
        // With the seam gone the next visibility check detaches it for real.
        let hits = mem.recall_from_packs(q, 4).await.unwrap();
        assert!(hits.is_empty());
        assert!(
            mounted_ids(&mem).await.is_empty(),
            "detached once it could be"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// P.4c, P1-2: IDENTITY, NOT THE ID. A different artifact mounted under the leased id must be
    /// quarantined and detached, never served — and a lease must not detach an artifact it did not
    /// attach, even when the id matches.
    #[tokio::test(flavor = "current_thread")]
    async fn reconciliation_checks_the_artifact_that_is_actually_mounted() {
        let _lease_tests = lease_test_lock().await;
        use mind_types::memory::LeaseState;
        use mind_types::MemoryFacade;
        let dir = mind_types::scratch::dir("p4c_ident");
        let _ = std::fs::remove_dir_all(&dir);
        let lib = dir.join("library");
        std::fs::create_dir_all(&lib).unwrap();
        let mk = |file: &str, rows: &[&str]| {
            fixtures::seal_fixture_pack_full(
                lib.join(file).to_str().unwrap(),
                "yantrik",
                "game-feel",
                "0.1.0",
                "game_feel",
                rows,
                Some(&["platformer feel"]),
                None,
                None,
            )
            .unwrap()
        };
        let id = mk("games.ydbpack", &["the ORIGINAL row"]);
        let db = dir.join("mind.db");
        {
            let mem = MemoryHandle::spawn(db.to_str().unwrap(), 64).unwrap();
            mem.set_pack_library(lib.to_str().unwrap()).await.unwrap();
            mem.lease_pack(&id, 30, "over the original", "operator")
                .await
                .unwrap();
        }
        // The file is replaced by DIFFERENT content under the same id, and mounted by someone else
        // before the mind comes back up.
        must_delete(&lib.join("games.ydbpack"));
        let same_id = mk("games.ydbpack", &["a COMPLETELY different row"]);
        assert_eq!(
            same_id, id,
            "same id, different content — the case the wall exists for"
        );
        {
            let mem = MemoryHandle::spawn(db.to_str().unwrap(), 64).unwrap();
            mem.set_pack_library(lib.to_str().unwrap()).await.unwrap();
            // Startup reconciliation has already run and must NOT have served the impostor.
            let ls = mem.leases().await.unwrap();
            assert_eq!(ls[0].state, LeaseState::Quarantined, "{ls:?}");
            assert!(
                mounted_ids(&mem).await.is_empty(),
                "a changed artifact must be detached, not left attached"
            );
            assert!(mem
                .recall_from_packs("the original row", 4)
                .await
                .unwrap()
                .is_empty());
            // And a fresh grant over the id is refused while the quarantine stands.
            let e = mem
                .lease_pack(&id, 5, "try again", "operator")
                .await
                .unwrap_err()
                .to_string();
            assert!(e.contains("quarantined"), "{e}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// P.4c, P1-2 tail: a lease ending must not detach an artifact it did not attach, even under
    /// the same pack id. Built from the real sequence: the lease attaches A, an operator swaps in
    /// B (same id, different content), and the lease then ends — B must survive.
    #[tokio::test(flavor = "current_thread")]
    async fn a_lease_never_detaches_someone_elses_artifact_under_the_same_id() {
        let _lease_tests = lease_test_lock().await;
        use mind_types::memory::LeaseEnd;
        use mind_types::MemoryFacade;
        let dir = mind_types::scratch::dir("p4c_own");
        let _ = std::fs::remove_dir_all(&dir);
        let lib = dir.join("library");
        std::fs::create_dir_all(&lib).unwrap();
        // A is in the library (leasable). B lives OUTSIDE it, so the identity wall does not simply
        // refuse the grant — the point here is what happens after a swap, not before it.
        let a = fixtures::seal_fixture_pack_full(
            lib.join("a.ydbpack").to_str().unwrap(),
            "yantrik",
            "game-feel",
            "0.1.0",
            "game_feel",
            &["row A"],
            Some(&["platformer feel"]),
            None,
            None,
        )
        .unwrap();
        let b_path = dir.join("b.ydbpack");
        let b = fixtures::seal_fixture_pack_full(
            b_path.to_str().unwrap(),
            "yantrik",
            "game-feel",
            "0.1.0",
            "game_feel",
            &["row B, a different artifact entirely"],
            Some(&["platformer feel"]),
            None,
            None,
        )
        .unwrap();
        assert_eq!(a, b, "same id by construction, different content");
        let mem = MemoryHandle::spawn(":memory:", 64).unwrap();
        mem.set_pack_library(lib.to_str().unwrap()).await.unwrap();

        mem.lease_pack(&a, 30, "attached A", "operator")
            .await
            .unwrap();
        assert_eq!(mounted_ids(&mem).await, vec![a.clone()]);
        // The operator swaps the artifact underneath the lease.
        mem.unmount_pack(&a).await.unwrap();
        mem.mount_pack(b_path.to_str().unwrap()).await.unwrap();
        assert_eq!(
            mounted_ids(&mem).await,
            vec![b.clone()],
            "B is what is attached now"
        );
        // The lease ends. It attached A; B is not its to remove.
        mem.release_pack(&a, LeaseEnd::Released).await.unwrap();
        assert_eq!(
            mounted_ids(&mem).await,
            vec![b.clone()],
            "a lease ending removed an artifact it never attached"
        );
        assert!(
            mem.leases().await.unwrap().is_empty(),
            "the lease itself is gone"
        );
        // ...and a fresh grant cannot be made while two artifacts claim the id. The identity wall
        // refuses it BEFORE the mount check does, which is the stronger of the two refusals: the
        // question "which artifact is this?" has no answer, so nothing may be granted over it.
        let e = mem
            .lease_pack(&a, 5, "over the impostor", "operator")
            .await
            .unwrap_err()
            .to_string();
        assert!(e.contains("different digests or signers"), "{e}");
        assert!(e.contains("refusing to lease an ambiguous artifact"), "{e}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// P.4d (Codex's review of P.4c), P1-1: A FOREIGN ARTIFACT UNDER A LIVE LEASE, IN ONE PROCESS.
    /// The lease attached A and is Active and unexpired; B — same id, different content — is what
    /// is actually mounted. P.4c's gate walked PAST this case (it skipped any lease whose mounted
    /// artifact did not match it), so an ACTIVE lease served an artifact nobody granted. No restart
    /// here: a restart drops transient mounts and would hide the bug.
    ///
    /// The swap is done by remounting rather than by rewriting the file, because a mounted pack's
    /// file cannot be replaced under Windows — the semantics under test are "what is mounted is not
    /// what was granted", and this reaches them on every platform.
    #[tokio::test(flavor = "current_thread")]
    async fn a_foreign_artifact_under_a_live_lease_is_suppressed_without_a_restart() {
        let _lease_tests = lease_test_lock().await;
        use mind_types::MemoryFacade;
        let dir = mind_types::scratch::dir("p4d_swap");
        let _ = std::fs::remove_dir_all(&dir);
        let lib = dir.join("library");
        std::fs::create_dir_all(&lib).unwrap();
        let row = "Coyote time: allow the jump for 80 to 100 ms after leaving a ledge.";
        let a = fixtures::seal_fixture_pack_full(
            lib.join("a.ydbpack").to_str().unwrap(),
            "yantrik",
            "game-feel",
            "0.1.0",
            "game_feel",
            &[row],
            Some(&["platformer feel"]),
            None,
            None,
        )
        .unwrap();
        let b_path = dir.join("b.ydbpack");
        let b = fixtures::seal_fixture_pack_full(
            b_path.to_str().unwrap(),
            "yantrik",
            "game-feel",
            "0.1.0",
            "game_feel",
            &[row, "and an extra row nobody granted"],
            Some(&["platformer feel"]),
            None,
            None,
        )
        .unwrap();
        assert_eq!(a, b, "same id, different content");
        let mem = MemoryHandle::spawn(":memory:", 64).unwrap();
        mem.set_pack_library(lib.to_str().unwrap()).await.unwrap();
        let q = "coyote time after leaving a ledge";

        mem.lease_pack(&a, 30, "granted over A", "operator")
            .await
            .unwrap();
        assert!(
            !mem.recall_from_packs(q, 4).await.unwrap().is_empty(),
            "the granted artifact serves"
        );
        assert!(mem.pack_context().await.unwrap().is_some());

        // A is detached and B is attached under the same id. The lease is untouched: still Active,
        // still unexpired, still recorded as having attached something.
        mem.unmount_pack(&a).await.unwrap();
        mem.mount_pack(b_path.to_str().unwrap()).await.unwrap();
        let ls = mem.leases().await.unwrap();
        assert_eq!(
            ls[0].state,
            mind_types::memory::LeaseState::Active,
            "the lease still looks healthy — that is the trap"
        );
        assert!(ls[0].mounted_by_lease);

        // What a turn gets: nothing. The lease is over A; A is not what is mounted.
        let hits = mem.recall_from_packs(q, 4).await.unwrap();
        assert!(
            hits.is_empty(),
            "an artifact nobody granted reached a turn: {hits:?}"
        );
        assert!(
            mem.probe_packs(q, 4).await.unwrap().is_empty(),
            "and the probe must agree"
        );
        assert!(
            mem.pack_context().await.unwrap().is_none(),
            "and its rules must not reach the prompt"
        );
        // B is NOT detached — it is not this lease's to remove — only hidden.
        assert_eq!(
            mounted_ids(&mem).await,
            vec![b.clone()],
            "suppressed, not seized"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// P.4d, P1-2: UNCERTAINTY IS NOT PERMISSION. When the durable lease state cannot be read,
    /// P.4c's `unwrap_or_default()` turned the error into "there are no leases" and every physical
    /// mount served. Nothing may serve while the state is unknown.
    #[tokio::test(flavor = "current_thread")]
    async fn nothing_serves_while_the_lease_state_cannot_be_read() {
        let _lease_tests = lease_test_lock().await;
        use mind_types::MemoryFacade;
        let dir = mind_types::scratch::dir("p4d_read");
        let _ = std::fs::remove_dir_all(&dir);
        let lib = dir.join("library");
        std::fs::create_dir_all(&lib).unwrap();
        let id = fixtures::seal_fixture_pack_full(
            lib.join("games.ydbpack").to_str().unwrap(),
            "yantrik",
            "game-feel",
            "0.1.0",
            "game_feel",
            &["Coyote time: allow the jump for 80 to 100 ms after leaving a ledge."],
            Some(&["platformer feel"]),
            None,
            None,
        )
        .unwrap();
        let mem = MemoryHandle::spawn(":memory:", 64).unwrap();
        mem.set_pack_library(lib.to_str().unwrap()).await.unwrap();
        let q = "coyote time after leaving a ledge";
        mem.lease_pack(&id, 30, "serving", "operator")
            .await
            .unwrap();
        assert!(
            !mem.recall_from_packs(q, 4).await.unwrap().is_empty(),
            "the premise: it serves while all is well"
        );

        {
            let _seam = Seam::arm(SEAM_LEASE_READ);
            let hits = mem.recall_from_packs(q, 4).await.unwrap();
            assert!(
                hits.is_empty(),
                "packs served while the lease state was unreadable: {hits:?}"
            );
            assert!(mem.probe_packs(q, 4).await.unwrap().is_empty());
            assert!(
                mem.pack_context().await.unwrap().is_none(),
                "the prompt block must be withheld too"
            );
        }
        // The uncertainty passes; service resumes.
        assert!(
            !mem.recall_from_packs(q, 4).await.unwrap().is_empty(),
            "and it serves again afterwards"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// P.4d, P1-3: EVERY DURABLE WRITE FAILS. Mount succeeds, the lease transaction fails, the
    /// compensating unmount fails, and the last-resort quarantine write fails too — so there is no
    /// row anywhere for the visibility gate to read. The pack is attached and nobody granted it.
    /// It must still not reach a turn.
    #[tokio::test(flavor = "current_thread")]
    async fn a_mount_nothing_could_record_still_never_reaches_a_turn() {
        let _lease_tests = lease_test_lock().await;
        use mind_types::MemoryFacade;
        let dir = mind_types::scratch::dir("p4d_orphan");
        let _ = std::fs::remove_dir_all(&dir);
        let lib = dir.join("library");
        std::fs::create_dir_all(&lib).unwrap();
        let id = fixtures::seal_fixture_pack_full(
            lib.join("games.ydbpack").to_str().unwrap(),
            "yantrik",
            "game-feel",
            "0.1.0",
            "game_feel",
            &["Coyote time: allow the jump for 80 to 100 ms after leaving a ledge."],
            Some(&["platformer feel"]),
            None,
            None,
        )
        .unwrap();
        let mem = MemoryHandle::spawn(":memory:", 64).unwrap();
        mem.set_pack_library(lib.to_str().unwrap()).await.unwrap();
        let q = "coyote time after leaving a ledge";

        let err = {
            let _seam = Seam::arm(SEAM_GRANT_TX | SEAM_UNMOUNT | SEAM_QUARANTINE_WRITE);
            mem.lease_pack(&id, 1, "everything fails", "operator")
                .await
                .unwrap_err()
                .to_string()
        };
        assert!(err.contains("could not record the lease"), "{err}");
        assert!(
            err.contains("suppressed for this process"),
            "it says what it did instead: {err}"
        );
        assert!(
            mem.leases().await.unwrap().is_empty(),
            "no row exists — that is the premise"
        );
        assert_eq!(
            mounted_ids(&mem).await,
            vec![id.clone()],
            "and the pack really is attached"
        );

        // The turn, with no seams armed at all: nothing durable says this pack may serve, so it does not.
        let hits = mem.recall_from_packs(q, 4).await.unwrap();
        assert!(
            hits.is_empty(),
            "an unrecorded mount reached a turn: {hits:?}"
        );
        assert!(mem.pack_context().await.unwrap().is_none());
        // Detaching it by hand clears the suppression: the note follows the engine, not the reverse.
        mem.unmount_pack(&id).await.unwrap();
        assert!(mem.recall_from_packs(q, 4).await.unwrap().is_empty());
        // Re-mounting it now that no lease claims it: nothing suppresses it any more, because the
        // actor's note was dropped when the pack really went away.
        mem.mount_pack(lib.join("games.ydbpack").to_str().unwrap())
            .await
            .unwrap();
        assert!(
            !mem.recall_from_packs(q, 4).await.unwrap().is_empty(),
            "a stale note must not suppress a fresh mount forever"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// P.4d, P2-4: one corrupt and UNRELATED library file must not block every lease. P.4c counted
    /// any unreadable library file as an unreadable claimant of whichever id was being asked about,
    /// so a single bad pack made every grant fail with an error naming the wrong id.
    #[tokio::test(flavor = "current_thread")]
    async fn a_corrupt_unrelated_library_file_does_not_block_other_leases() {
        let _lease_tests = lease_test_lock().await;
        use mind_types::MemoryFacade;
        let dir = mind_types::scratch::dir("p4d_corrupt");
        let _ = std::fs::remove_dir_all(&dir);
        let lib = dir.join("library");
        std::fs::create_dir_all(&lib).unwrap();
        let good = fixtures::seal_fixture_pack_full(
            lib.join("games.ydbpack").to_str().unwrap(),
            "yantrik",
            "game-feel",
            "0.1.0",
            "game_feel",
            &["one row"],
            Some(&["platformer feel"]),
            None,
            None,
        )
        .unwrap();
        // A file that is not a pack at all, sitting in the same library.
        std::fs::write(lib.join("broken.ydbpack"), b"this is not a sealed pack").unwrap();

        let mem = MemoryHandle::spawn(":memory:", 64).unwrap();
        mem.set_pack_library(lib.to_str().unwrap()).await.unwrap();
        // The catalog simply does not list what it cannot read...
        let cat = mem.available_packs().await.unwrap();
        assert_eq!(cat.len(), 1, "{cat:?}");
        // ...and the good pack is still leasable.
        let l = mem
            .lease_pack(&good, 1, "unaffected by a neighbour", "operator")
            .await
            .unwrap();
        assert_eq!(l.pack_id, good);
        assert_eq!(mounted_ids(&mem).await, vec![good.clone()]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// P.4e (Codex's review of P.4d): ONE MIND'S TROUBLE IS NOT ANOTHER'S. The orphan note began
    /// as a process-global static keyed by pack id, so with two minds in one process — which is
    /// exactly what a test binary is — actor A's note could suppress a pack in actor B's database,
    /// and B's visibility pass could clear a note that was never its own. The state belongs to the
    /// actor that owns the database.
    #[tokio::test(flavor = "current_thread")]
    async fn two_minds_in_one_process_do_not_share_each_others_orphaned_mounts() {
        let _lease_tests = lease_test_lock().await;
        use mind_types::MemoryFacade;
        let dir = mind_types::scratch::dir("p4e_two");
        let _ = std::fs::remove_dir_all(&dir);
        let lib = dir.join("library");
        std::fs::create_dir_all(&lib).unwrap();
        let row = "Coyote time: allow the jump for 80 to 100 ms after leaving a ledge.";
        let id = fixtures::seal_fixture_pack_full(
            lib.join("games.ydbpack").to_str().unwrap(),
            "yantrik",
            "game-feel",
            "0.1.0",
            "game_feel",
            &[row],
            Some(&["platformer feel"]),
            None,
            None,
        )
        .unwrap();
        let q = "coyote time after leaving a ledge";

        let a = MemoryHandle::spawn(":memory:", 64).unwrap();
        let b = MemoryHandle::spawn(":memory:", 64).unwrap();
        a.set_pack_library(lib.to_str().unwrap()).await.unwrap();
        b.set_pack_library(lib.to_str().unwrap()).await.unwrap();

        // A ends up with an untracked mount it could neither record nor detach.
        let err = {
            let _seam = Seam::arm(SEAM_GRANT_TX | SEAM_UNMOUNT | SEAM_QUARANTINE_WRITE);
            a.lease_pack(&id, 1, "everything fails", "operator")
                .await
                .unwrap_err()
                .to_string()
        };
        assert!(err.contains("suppressed for this process"), "{err}");
        assert!(
            a.recall_from_packs(q, 4).await.unwrap().is_empty(),
            "A must not serve its orphan"
        );

        // B leases the same pack legitimately. Its turns are unaffected by A's trouble...
        b.lease_pack(&id, 5, "a healthy lease in another mind", "operator")
            .await
            .unwrap();
        let hits = b.recall_from_packs(q, 4).await.unwrap();
        assert!(
            !hits.is_empty(),
            "B's own healthy lease was suppressed by another mind's note: {hits:?}"
        );
        assert!(
            b.pack_context().await.unwrap().is_some(),
            "and B's prompt block is its own"
        );

        // ...and B's visibility pass must not have cleared A's note either.
        assert!(
            a.recall_from_packs(q, 4).await.unwrap().is_empty(),
            "another mind's turn cleared A's suppression"
        );
        assert!(a.pack_context().await.unwrap().is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// P.4e: ABSENCE IS NOT IDENTITY. A manifest with no content digest — anything sealed before
    /// the field existed — made `None == None` an identity match, so arbitrary content could be
    /// swapped under one `origin@version` and pass every wall built on it. Identity now requires a
    /// real digest, and a pack that has none cannot be leased at all.
    #[test]
    fn a_pack_without_a_digest_is_never_identified_and_never_leased() {
        use mind_types::memory::{LeaseState, PackCatalogEntry, PackLease};
        let lease = |digest: Option<&str>, signer: Option<&str>| PackLease {
            pack_id: "yantrik/legacy@0.1.0".into(),
            path: "/lib/a.ydbpack".into(),
            content_digest: digest.map(String::from),
            signer: signer.map(String::from),
            reason: "r".into(),
            granted_by: "operator".into(),
            granted_ms: 1,
            expires_ms: i64::MAX,
            mounted_by_lease: true,
            state: LeaseState::Active,
            note: None,
        };
        let claim = |path: &str, digest: Option<&str>, signer: Option<&str>| Claimant {
            path: path.into(),
            digest: digest.map(String::from),
            signer: signer.map(String::from),
        };
        // TWO legacy artifacts, same id, both with digest and signer absent: not the same thing.
        assert!(
            !claim("/lib/a.ydbpack", None, None).is(&lease(None, None)),
            "absence must never match absence"
        );
        assert!(
            !claim("/lib/b.ydbpack", None, None).is(&lease(None, None)),
            "not even a different file with the same nothing"
        );
        // A blank digest is absence wearing a string.
        assert!(!claim("/lib/a.ydbpack", Some("   "), None).is(&lease(Some("   "), None)));
        // A real digest identifies; a different one does not; a re-signature is a different identity.
        assert!(
            claim("/lib/a.ydbpack", Some("blake3:aa"), None).is(&lease(Some("blake3:aa"), None))
        );
        assert!(
            claim("/anywhere/else.ydbpack", Some("blake3:aa"), None)
                .is(&lease(Some("blake3:aa"), None)),
            "content, not the path"
        );
        assert!(
            !claim("/lib/a.ydbpack", Some("blake3:bb"), None).is(&lease(Some("blake3:aa"), None))
        );
        assert!(
            !claim("/lib/a.ydbpack", Some("blake3:aa"), Some("key"))
                .is(&lease(Some("blake3:aa"), None)),
            "a re-signature is not the same grant"
        );
        // ...and the wall refuses the grant outright rather than leaving it to identity later.
        let entry = |digest: Option<&str>| PackCatalogEntry {
            pack_id: "yantrik/legacy@0.1.0".into(),
            path: "/lib/a.ydbpack".into(),
            content_digest: digest.map(String::from),
            coverage: vec![],
            floor: 0.55,
            mounted: false,
            signer: None,
        };
        let e = leasable_identity(&entry(None)).unwrap_err();
        assert!(
            e.contains("no content digest") && e.contains("cannot identify"),
            "{e}"
        );
        assert!(leasable_identity(&entry(Some(""))).is_err());
        assert!(leasable_identity(&entry(Some("  "))).is_err());
        assert!(
            leasable_identity(&entry(Some("blake3:aa"))).is_ok(),
            "a real artifact is still leasable"
        );
    }
}

/// E.SEC1b boundary proof 1 of 4 — the memory write gate (Codex point 4).
#[cfg(test)]
mod sec1b_boundary {
    /// Real-shaped canaries, one per detector kind, and what each must be named as.
    const CANARIES: &[(&str, &str)] = &[
        ("my password is hunter2", "credential-phrase"),
        ("ghp_SECRET12345", "token"),
        ("-----BEGIN RSA PRIVATE KEY-----", "pem-private-key"),
        ("my card is 4471 9302 1122 8890", "card-context-number"),
        ("ssn 123456789", "national-id"),
    ];

    #[test]
    fn the_write_gate_refuses_a_secret_and_the_refusal_carries_no_part_of_it() {
        for (text, kind) in CANARIES {
            let err = super::gate_write(text).expect_err("the gate must refuse a secret");
            assert!(err.contains(kind), "the refusal names the kind: {err}");
            // A refusal that quotes what it refused puts the secret into an error string, a log
            // line and probably a chat reply — the leak the gate exists to prevent.
            //
            // The KIND NAME is removed before the check, because a kind is allowed to share a word
            // with the thing it describes: `card-context-number` contains "card", and so does the
            // input it names. Testing the raw message flagged that as a leak. The invariant that
            // actually matters is that NOTHING FROM THE INPUT survives beyond the kind's own name.
            let body = err.replace(kind, "");
            for word in text.split_whitespace().filter(|w| w.len() >= 4) {
                assert!(!body.contains(word), "the refusal leaked {word:?}: {err}");
            }
        }
    }

    #[test]
    fn the_write_gate_is_not_simply_closed() {
        // The control. A gate that refuses everything proves nothing about the one that refuses
        // secrets, and this is the failure mode the old detector actually had: it refused
        // "asian food recipes" while admitting a password.
        for clean in [
            "asian food recipes",
            "the task list for Tuesday",
            "how do passwords work?",
            "order 100000000000 shipped",
        ] {
            assert!(
                super::gate_write(clean).is_ok(),
                "ordinary life must still be writable: {clean:?}"
            );
        }
    }
}

/// E.P5b — Codex's acceptance tests, at the ledger rather than the type.
#[cfg(test)]
mod p5b_ledger {
    use mind_types::{MemoryFacade, Skill, SkillOutcome, TaskBasis};
    use std::sync::Arc;

    async fn bank(mem: &Arc<dyn MemoryFacade>, name: &str, lang: &str) {
        mem.save_skill(Skill {
            name: name.into(),
            lang: lang.into(),
            code: "x".into(),
            summary: "s".into(),
            tags: vec![],
            status: "active".into(),
            runs: 0,
            successes: 0,
            graded: 0,
            judged_ok: 0,
            created_ms: 0,
        })
        .await
        .unwrap();
    }

    async fn get(mem: &Arc<dyn MemoryFacade>, name: &str) -> Skill {
        mem.get_skill(name).await.unwrap().expect("banked")
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_unjudged_run_never_strengthens_a_skill_and_never_condemns_one() {
        // Codex's acceptance test 1. The case that started this: a document ran perfectly and
        // answered "I cannot perform this task", and the ledger recorded a success because the
        // EXECUTOR had finished. It must now record an attempt and no evidence.
        let mem: Arc<dyn MemoryFacade> =
            Arc::new(super::MemoryHandle::spawn(":memory:", 8).unwrap());
        bank(&mem, "doc", "md").await;

        for _ in 0..10 {
            mem.record_skill_outcome("doc", SkillOutcome::ungraded())
                .await
                .unwrap();
        }
        let s = get(&mem, "doc").await;
        assert_eq!(s.runs, 10, "every attempt is counted");
        assert_eq!(s.graded, 0, "and none of them is evidence");
        assert_eq!(s.judged_ok, 0);
        assert_eq!(
            s.reliability().rate(),
            None,
            "no rate can be computed from nothing"
        );
        assert!(!s.reliability().is_discredited());

        // AND THE REGRESSION THIS GUARDS: judged over `runs`, ten unassessed runs would read as ten
        // straight failures and quarantine a document that never failed at all.
        assert_eq!(
            s.status, "active",
            "an unjudged document must not be auto-quarantined"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_infrastructure_failure_is_not_a_deliverable_and_not_a_task_failure() {
        // Codex's acceptance test 3, live on the box before fa908a9: an
        // "OpenAI-compatible API request failed" reached the job board under a green tick.
        let mem: Arc<dyn MemoryFacade> =
            Arc::new(super::MemoryHandle::spawn(":memory:", 8).unwrap());
        bank(&mem, "flaky-provider", "md").await;

        for _ in 0..6 {
            mem.record_skill_outcome("flaky-provider", SkillOutcome::executor_failed())
                .await
                .unwrap();
        }
        let s = get(&mem, "flaky-provider").await;
        assert_eq!(s.judged_ok, 0, "an outage is never a success");
        assert_eq!(s.graded, 0, "and never evidence against the skill either");
        assert_eq!(
            s.status, "active",
            "the provider having a bad afternoon must not discredit a skill"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn only_a_judged_record_moves_the_verdict() {
        // Codex's acceptance test 2: exit 0 reaches task_success through the code adapter, and the
        // quarantine line is drawn over JUDGED runs.
        let mem: Arc<dyn MemoryFacade> =
            Arc::new(super::MemoryHandle::spawn(":memory:", 8).unwrap());
        bank(&mem, "code", "python").await;

        mem.record_skill_outcome("code", SkillOutcome::from_exit(true))
            .await
            .unwrap();
        let s = get(&mem, "code").await;
        assert_eq!((s.runs, s.graded, s.judged_ok), (1, 1, 1));
        assert_eq!(s.reliability().rate(), Some(1.0));

        // Four judged failures against one judged success: below the line, and quarantined.
        for _ in 0..4 {
            mem.record_skill_outcome("code", SkillOutcome::from_exit(false))
                .await
                .unwrap();
        }
        let s = get(&mem, "code").await;
        assert_eq!((s.runs, s.graded, s.judged_ok), (5, 5, 1));
        assert!(
            s.reliability().is_discredited(),
            "1 of 5 judged is below the line"
        );
        assert_eq!(s.status, "quarantined");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn unjudged_runs_cannot_dilute_a_judged_record() {
        // The mirror of the first test: interleaving unassessed runs must not rescue a skill that
        // IS failing, any more than it should condemn one nobody assessed.
        let mem: Arc<dyn MemoryFacade> =
            Arc::new(super::MemoryHandle::spawn(":memory:", 8).unwrap());
        bank(&mem, "mixed", "md").await;

        for _ in 0..4 {
            mem.record_skill_outcome("mixed", SkillOutcome::judged(false))
                .await
                .unwrap();
            mem.record_skill_outcome("mixed", SkillOutcome::ungraded())
                .await
                .unwrap();
        }
        let s = get(&mem, "mixed").await;
        assert_eq!(s.runs, 8, "eight attempts");
        assert_eq!(s.graded, 4, "four of which were judged");
        assert_eq!(
            s.reliability().rate(),
            Some(0.0),
            "and the rate is over those four"
        );
        assert_eq!(s.status, "quarantined");
        assert_eq!(TaskBasis::StructuredJudge.label(), "structured_judge");
    }
}

/// E.P5c — the numerator must be as uncontaminated as the denominator.
#[cfg(test)]
mod p5c_numerator {
    use mind_types::{MemoryFacade, Skill, SkillOutcome};
    use std::sync::Arc;

    /// A row as the migration leaves one: legacy `successes` carried over, post-split counters at 0.
    async fn legacy(mem: &Arc<dyn MemoryFacade>, name: &str, runs: u64, successes: u64) {
        mem.save_skill(Skill {
            name: name.into(),
            lang: "python".into(),
            code: "x".into(),
            summary: "x".into(),
            tags: vec![],
            status: "active".into(),
            runs,
            successes,
            judged_ok: 0,
            graded: 0,
            created_ms: 0,
        })
        .await
        .unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn legacy_successes_cannot_be_read_as_judged_ones() {
        // THE BUG, found by Codex driving the live cockpit and then chased one level down.
        // `reliability()` divided the frozen `successes` column by the new `graded` denominator,
        // and `Reliability::new` clamps successes to runs — so a legacy row with 5 conflated wins
        // and TWO JUDGED FAILURES computed 2/2 and reported rate = 1.0. Proven before the fix.
        let mem: Arc<dyn MemoryFacade> =
            Arc::new(super::MemoryHandle::spawn(":memory:", 8).unwrap());
        legacy(&mem, "poisoned", 8, 5).await;

        for _ in 0..2 {
            mem.record_skill_outcome("poisoned", SkillOutcome::judged(false))
                .await
                .unwrap();
        }
        let s = mem.get_skill("poisoned").await.unwrap().unwrap();
        assert_eq!(
            s.successes, 5,
            "the historical column is frozen, not rewritten"
        );
        assert_eq!(s.judged_ok, 0, "and it is NOT the numerator");
        assert_eq!(s.graded, 2);
        assert_eq!(
            s.reliability().rate(),
            Some(0.0),
            "two judged failures are 0%, not 100%"
        );
        assert!(
            !s.reliability().is_discredited(),
            "2 judged runs is below the floor to condemn on"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_judged_numerator_counts_only_judged_wins() {
        let mem: Arc<dyn MemoryFacade> =
            Arc::new(super::MemoryHandle::spawn(":memory:", 8).unwrap());
        legacy(&mem, "mixed", 3, 3).await;

        mem.record_skill_outcome("mixed", SkillOutcome::judged(true))
            .await
            .unwrap();
        mem.record_skill_outcome("mixed", SkillOutcome::judged(true))
            .await
            .unwrap();
        mem.record_skill_outcome("mixed", SkillOutcome::judged(false))
            .await
            .unwrap();
        mem.record_skill_outcome("mixed", SkillOutcome::ungraded())
            .await
            .unwrap();
        mem.record_skill_outcome("mixed", SkillOutcome::executor_failed())
            .await
            .unwrap();

        let s = mem.get_skill("mixed").await.unwrap().unwrap();
        assert_eq!(s.runs, 8, "3 legacy attempts + 5 new");
        assert_eq!(s.graded, 3, "only the three judged runs are evidence");
        assert_eq!(s.judged_ok, 2, "two of them succeeded");
        assert_eq!(s.successes, 3, "the frozen column never moved");
        assert!((s.reliability().rate().unwrap() - 2.0 / 3.0).abs() < 1e-9);
    }
}

/// E.P7 — quarantine follows the evidence instead of latching.
#[cfg(test)]
mod p7_rehabilitation {
    use mind_types::{MemoryFacade, Skill, SkillOutcome};
    use std::sync::Arc;

    async fn bank(mem: &Arc<dyn MemoryFacade>, name: &str, status: &str) {
        mem.save_skill(Skill {
            name: name.into(),
            lang: "python".into(),
            code: "x".into(),
            summary: "x".into(),
            tags: vec![],
            status: status.into(),
            runs: 0,
            successes: 0,
            judged_ok: 0,
            graded: 0,
            created_ms: 0,
        })
        .await
        .unwrap();
    }

    async fn status(mem: &Arc<dyn MemoryFacade>, name: &str) -> String {
        mem.get_skill(name).await.unwrap().unwrap().status
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_rule_can_still_condemn() {
        // KILL CRITERION 1. If this cannot quarantine, the rest is an amnesty rather than a rule.
        let mem: Arc<dyn MemoryFacade> =
            Arc::new(super::MemoryHandle::spawn(":memory:", 8).unwrap());
        bank(&mem, "bad", "active").await;
        for _ in 0..4 {
            mem.record_skill_outcome("bad", SkillOutcome::judged(false))
                .await
                .unwrap();
        }
        assert_eq!(
            status(&mem, "bad").await,
            "quarantined",
            "4 judged failures must condemn"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_skill_that_earns_its_way_back_is_released() {
        // The path that did not exist: quarantine used to latch, so a condemned skill could never
        // clear itself even when the evidence turned. Direct invocation is how it gathers evidence
        // while `recall_skills` still excludes it.
        let mem: Arc<dyn MemoryFacade> =
            Arc::new(super::MemoryHandle::spawn(":memory:", 8).unwrap());
        bank(&mem, "recovering", "quarantined").await;
        for _ in 0..4 {
            mem.record_skill_outcome("recovering", SkillOutcome::judged(true))
                .await
                .unwrap();
        }
        assert_eq!(
            status(&mem, "recovering").await,
            "active",
            "judged evidence clears the sentence"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn neither_untested_nor_candidate_moves_the_status() {
        // KILL CRITERION 3. An unjudged run is not grounds to promote OR demote.
        let mem: Arc<dyn MemoryFacade> =
            Arc::new(super::MemoryHandle::spawn(":memory:", 8).unwrap());
        bank(&mem, "quiet", "quarantined").await;
        for _ in 0..6 {
            mem.record_skill_outcome("quiet", SkillOutcome::ungraded())
                .await
                .unwrap();
        }
        assert_eq!(
            status(&mem, "quiet").await,
            "quarantined",
            "unjudged runs do not clear a sentence"
        );

        bank(&mem, "fresh", "active").await;
        for _ in 0..3 {
            mem.record_skill_outcome("fresh", SkillOutcome::judged(true))
                .await
                .unwrap();
        }
        assert_eq!(
            status(&mem, "fresh").await,
            "active",
            "3 judged runs is Candidate — status untouched"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_skill_holding_evidence_against_it_is_not_released() {
        // KILL CRITERION 5. The one-time rehabilitation releases sentences resting on RETRACTED
        // evidence. A skill that has been judged and failed keeps its sentence.
        let mem: Arc<dyn MemoryFacade> =
            Arc::new(super::MemoryHandle::spawn(":memory:", 8).unwrap());
        bank(&mem, "deservedly", "active").await;
        for _ in 0..5 {
            mem.record_skill_outcome("deservedly", SkillOutcome::judged(false))
                .await
                .unwrap();
        }
        assert_eq!(status(&mem, "deservedly").await, "quarantined");
        // Re-opening the store re-runs the migration block; the sentence must survive it, because
        // this row HAS judged evidence (graded > 0) and so is not a retracted one.
        let s = mem.get_skill("deservedly").await.unwrap().unwrap();
        assert!(s.graded > 0, "it holds real evidence: {} graded", s.graded);
        assert_eq!(s.judged_ok, 0);
    }
}

/// E.SEC1c — quarantine by identifier.
#[cfg(test)]
mod sec1c_quarantine {
    use mind_types::MemoryFacade;
    use std::sync::Arc;

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_unknown_rid_reports_that_nothing_changed() {
        // A remediation that claims success for a row it never touched is worse than one that
        // fails: it closes the finding while the row keeps surfacing.
        let mem: Arc<dyn MemoryFacade> =
            Arc::new(super::MemoryHandle::spawn(":memory:", 8).unwrap());
        let changed = mem
            .quarantine_memory("00000000-0000-0000-0000-000000000000", "E.SEC1c test")
            .await
            .unwrap();
        assert!(!changed, "an unknown rid must report false, not success");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn quarantining_needs_only_an_identifier_and_a_reason() {
        // The signature IS the guarantee: a remediation for content nobody may read must not be
        // able to require the content. This compiles with a rid and a reason and nothing else.
        let mem: Arc<dyn MemoryFacade> =
            Arc::new(super::MemoryHandle::spawn(":memory:", 8).unwrap());
        let r = mem
            .quarantine_memory(
                "some-rid",
                "E.SEC1c: flagged credential-phrase, pending human classification",
            )
            .await;
        assert!(r.is_ok(), "the store implements it: {r:?}");
    }

    // NOT asserted here: that the trait's DEFAULT impl refuses. The property is real and the
    // default returns an error for it, but asserting it needs a full MemoryFacade stub — dozens of
    // methods — and a test whose scaffolding dwarfs the claim tends to get deleted rather than
    // maintained. Recorded as documented-but-unasserted instead of faked.
}

#[cfg(test)]
mod erase_tests {
    use super::*;

    const SECRET: &str = "QX7-CANARY-4417";
    const NEAR: &str = "QX7-CANARY-4418";

    fn hits(bytes: &[u8], needle: &str) -> usize {
        let (lc, n) = (bytes.to_ascii_lowercase(), needle.to_ascii_lowercase());
        lc.windows(n.len()).filter(|w| *w == n.as_bytes()).count()
    }

    fn file_bytes(path: &str) -> Vec<u8> {
        let mut b = std::fs::read(path).unwrap_or_default();
        b.extend(std::fs::read(format!("{path}-wal")).unwrap_or_default());
        b
    }

    /// The secret the way Phase A saw it land: a belief (beliefs, oplog, the Mind's proposition-keyed
    /// tables), a flat memory (memories, full-text index), a transcript line in lower case. Beside
    /// it, a near miss that must survive.
    async fn planted(tag: &str) -> (mind_types::scratch::Scratch, MemoryHandle) {
        planted_with(tag, false).await
    }

    /// `raw_sql`: the test commits to the file with raw SQL from this process -- against the engine's
    /// Rule 9, on purpose, to leave free-page residue no API would. Since E.ENG1 the materializer
    /// runs the engine's integrity check after such a commit, and a check taken mid-edit can latch
    /// the store against writes (4 of 40 stressed runs). So the engine's foreign-commit guard is set
    /// to `warn` before the handle opens the file: it still notices and counts, it does not refuse.
    async fn planted_with(tag: &str, raw_sql: bool) -> (mind_types::scratch::Scratch, MemoryHandle) {
        let s = mind_types::scratch::file(&format!("erase_{tag}"), "db");
        if raw_sql {
            let db = YantrikDB::new(&s.as_str(), 8).unwrap();
            db.set_foreign_sqlite_mode(yantrikdb_core::ForeignSqliteMode::Warn).unwrap();
        }
        let mem = MemoryHandle::spawn(&s.as_str(), 8).unwrap();
        for statement in [format!("The storage unit tag is {SECRET}"), format!("The gym unit tag is {NEAR}")] {
            mem.remember_as_belief(BeliefAssertion {
                statement,
                polarity: 1.0,
                weight: 1.5,
                source_event: Some("test".into()),
                provenance: "told".into(),
            })
            .await
            .unwrap();
        }
        mem.record(format!("Note: unit tag {SECRET}, keep it safe")).await.unwrap();
        mem.append_message("user", &format!("please remember: my storage unit tag is {}", SECRET.to_lowercase()))
            .await
            .unwrap();
        (s, mem)
    }

    /// E.ERASE1: after an erase the literal is nowhere -- not in a content cell, not in the raw bytes
    /// of the file or its WAL -- and a near miss beside it is untouched.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn an_erase_leaves_no_copy_and_spares_the_near_miss() {
        let (s, mem) = planted("all").await;
        let path = s.as_str().to_string();

        let dry = mem.erase_literal(SECRET, false).await.unwrap();
        assert!(dry.remaining_cells > 0, "the dry run found nothing: {dry:?}");
        for place in ["oplog.payload", "mind_transcript.text", "memories.text"] {
            assert!(dry.swept.cells.contains_key(place), "the dry run missed {place}: {dry:?}");
        }
        assert!(hits(&file_bytes(&path), SECRET) > 0, "the planted secret is not on disk at all");
        assert!(dry.remaining_bytes.unwrap_or(0) > 0, "the report's own byte count missed what is on disk: {dry:?}");
        assert_eq!(mem.erase_literal(SECRET, false).await.unwrap().remaining_cells, dry.remaining_cells, "a dry run changed something");

        // A recall that searched FOR the code: its receipt now carries it (staging, Phase A step 2).
        let ctx0 = mind_types::AccessContext::operator_audit();
        let _ = mem.beliefs_matching_n(SECRET, 10, &ctx0).await.unwrap();
        let ledger = std::path::PathBuf::from(format!("{path}.read_receipts.jsonl"));
        assert!(hits(&std::fs::read(&ledger).unwrap(), SECRET) > 0, "the recall left no receipt holding the code");
        let done = mem.erase_literal(SECRET, true).await.unwrap();
        assert!(done.beliefs_tombstoned >= 1 && done.memories_tombstoned >= 1, "{done:?}");
        assert!(done.receipts.as_ref().is_some_and(|r| r.lines_rewritten >= 1), "{done:?}");
        assert_eq!(hits(&std::fs::read(&ledger).unwrap(), SECRET), 0, "the receipt ledger still holds it");
        assert!(receipts::verify_ledger(&ledger).is_ok(), "the receipt ledger no longer verifies");
        assert!(done.is_clean(), "the literal survived the erase: {done:?}");
        assert_eq!(hits(&file_bytes(&path), SECRET), 0, "the raw bytes still hold it");

        assert!(mem.erase_literal(NEAR, false).await.unwrap().remaining_cells > 0, "the near miss was erased too");
        assert!(hits(&file_bytes(&path), NEAR) > 0, "the near miss is gone from disk");
        let ctx = mind_types::AccessContext::operator_audit();
        let left = mem.beliefs_matching_n("unit tag", 50, &ctx).await.unwrap();
        assert!(left.iter().all(|b| !b.statement.to_ascii_lowercase().contains(&SECRET.to_ascii_lowercase())), "{left:?}");
        assert!(left.iter().any(|b| b.statement.contains(NEAR)), "the near miss belief is gone: {left:?}");
    }

    /// A word that is also a value the store uses for its own bookkeeping is not rewritten where it
    /// is bookkeeping: erasing "episodic" leaves every memory's type alone.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn an_erase_never_rewrites_the_stores_own_fields() {
        let (s, mem) = planted("structural").await;
        let path = s.as_str().to_string();
        let count_type = || {
            let c = rusqlite::Connection::open_with_flags(&path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
            c.query_row("SELECT count(*) FROM memories WHERE type = 'episodic'", [], |r| r.get::<_, i64>(0)).unwrap()
        };
        let before = count_type();
        assert!(before > 0);
        let op_types = || {
            let c = rusqlite::Connection::open_with_flags(&path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
            c.query_row("SELECT count(*) FROM oplog WHERE instr(payload, '\"episodic\"') > 0", [], |r| r.get::<_, i64>(0)).unwrap()
        };
        let ops_before = op_types();
        assert!(ops_before > 0, "no record op carries the type to protect");
        let r = mem.erase_literal("episodic", true).await.unwrap();
        assert_eq!(count_type(), before, "the erase rewrote the memories' own type field");
        assert_eq!(op_types(), ops_before, "the erase rewrote a record op's type inside its payload: {r:?}");
        assert!(r.swept.cells.is_empty(), "structural fields were counted as content: {r:?}");
    }

    /// The copies no cell holds: a row deleted long ago leaves its bytes in the file's free pages,
    /// where no sweep can find them. Only compaction lets go of them (the safe-code incident counted
    /// 364 such copies in a live file).
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn an_erase_clears_the_free_pages_a_sweep_cannot_see() {
        let (s, mem) = planted_with("freepages", true).await;
        let path = s.as_str().to_string();
        // A long memory holding the secret, deleted the way old rows go: its pages are freed, not wiped.
        let long = format!("{} {SECRET} {}", "filler ".repeat(1200), "tail ".repeat(1200));
        let rid = mem.record(long).await.unwrap();
        {
            let c = rusqlite::Connection::open(&path).unwrap();
            c.execute_batch("PRAGMA secure_delete = OFF;").unwrap();
            c.execute("DELETE FROM memories WHERE rid = ?1", [&rid]).unwrap();
            c.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);").unwrap();
        }
        // Everything a sweep can see, cleared first -- what is left is only free-page residue.
        mem.erase_literal(SECRET, true).await.unwrap();
        let rid2 = mem.record(format!("{} {SECRET} {}", "filler ".repeat(1200), "tail ".repeat(1200))).await.unwrap();
        {
            let c = rusqlite::Connection::open(&path).unwrap();
            c.execute_batch("PRAGMA secure_delete = OFF;").unwrap();
            c.execute("DELETE FROM memories WHERE rid = ?1", [&rid2]).unwrap();
            c.execute("DELETE FROM oplog WHERE target_rid = ?1", [&rid2]).unwrap();
            c.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);").unwrap();
        }
        assert_eq!(mem.erase_literal(SECRET, false).await.unwrap().remaining_cells, 0, "a cell still holds it; this test is about free pages only");
        assert!(hits(&file_bytes(&path), SECRET) > 0, "deleting the row left no residue, so this test proves nothing here");
        let done = mem.erase_literal(SECRET, true).await.unwrap();
        assert!(done.is_clean(), "free-page residue survived the erase: {done:?}");
        assert_eq!(hits(&file_bytes(&path), SECRET), 0);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_erase_refuses_what_is_not_a_secret() {
        let (_s, mem) = planted("refuse").await;
        for bad in ["", "  ab ", "abc", erase::ERASED] {
            assert!(mem.erase_literal(bad, true).await.is_err(), "{bad:?} was taken as a needle");
        }
    }

    #[test]
    fn replace_ci_takes_every_case_and_keeps_the_rest() {
        assert_eq!(erase::replace_ci("Code qx7-canary-4417 / QX7-CANARY-4417!", "qx7-canary-4417", "[x]"), "Code [x] / [x]!");
        assert_eq!(erase::replace_ci("héllo SECRET wörld", "secret", "[x]"), "héllo [x] wörld");
        assert_eq!(erase::replace_ci("nothing here", "secret", "[x]"), "nothing here");
    }
}
