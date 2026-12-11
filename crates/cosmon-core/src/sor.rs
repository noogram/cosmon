// SPDX-License-Identifier: AGPL-3.0-only

//! Budget-aware Smart Order Routing (SOR) and the authoritative ex-post
//! routing receipt (ADR-152, C3 of `delib-20260711-c6c8`).
//!
//! # Why this module exists
//!
//! ADR-142 places SOR as a **policy** above the launch-time `Incarnation`
//! selector, never a new core primitive: its output must be exactly one partial
//! `Incarnation` entering the single `cs tackle` resolution fold. C1 (ADR-150)
//! shipped the named directional policy that *produces* that partial
//! `Incarnation`; C2 (ADR-151) shipped the monotone criticality fold that says
//! *how much assurance* a subject demands. This module is C3: the pure ranking
//! that, given admissible venues and their observed state, **chooses the seat**
//! — and the durable receipt that records *why*.
//!
//! # Two failures the old surface could not distinguish
//!
//! 1. **Ex-ante events, mutable sidecar.** The existing `AdapterSelected` /
//!    `ModelSelected` events are minted *before* the availability probe, and
//!    `model-selection.json` is a mutable sidecar. Neither is an authoritative
//!    *ex-post* record of the decision the router actually made. A retrospective
//!    audit cannot replay "which venues were considered, what was observed, how
//!    they scored, why this one won". [`RoutingReceipt`] is that record — sealed
//!    with a content hash, appended once, replayed (not recomputed) on restart.
//!
//! 2. **`unreadable → empty` conflated with `absent → zero`.** The strong-model
//!    ceiling folds `events.jsonl` for the in-window strong-dispatch count. If
//!    the log is *unreadable* the old fold returned an empty vector — i.e. a
//!    count of **zero**, which *opens* the budget gate exactly when the evidence
//!    is missing. A budget ceiling must **fail closed**: unknown local history is
//!    [`LocalConsumption::Unavailable`], never `Available(0)`. See
//!    [`crate::model_budget::LocalHistory`] for the corrected fold semantics this
//!    module consumes.
//!
//! # The shape of a decision
//!
//! [`select`] is a **pure, total, deterministic** function:
//!
//! 1. **Hard filter.** Every candidate is checked against the request's hard
//!    constraints ([`admit`]): spawnability + carrier parity, an honoured literal
//!    pin, capacity, *fresh* calibration when the subject is critical, a known
//!    local allowance, and diversity. A rejected candidate is recorded with a
//!    typed [`RejectReason`]; it never silently disappears.
//! 2. **Score.** Survivors get a **versioned integer score** ([`score_candidate`],
//!    [`SCORE_VERSION`]) over quality, headroom, availability, cost, and a
//!    staleness penalty. Integer arithmetic keeps the order total and free of
//!    float-NaN hazards.
//! 3. **Tie-break.** Survivors are ordered by `(score desc, adapter asc, model
//!    asc)` — a **total** order, so the winner is deterministic even on ties.
//! 4. **Receipt or typed refusal.** If no candidate is admissible the result is a
//!    typed [`SorRefusal::NoAdmissibleCandidate`] carrying every reject — the
//!    router **never** falls back to a global provider default. Otherwise the
//!    result is a [`SorDecision`] with the chosen partial `Incarnation` and a
//!    sealed [`RoutingReceipt`].
//!
//! # Local consumption vs external observation
//!
//! The module keeps two provenance classes strictly apart, because they fail
//! differently:
//!
//! - **Local-attributed consumption** ([`LocalConsumption`]) is a fold over *our
//!   own* `events.jsonl`. Its only two honest states are `Available(n)` and
//!   `Unavailable` — there is no "stale" local fold, and `Unavailable` is never
//!   `0`.
//! - **External observations** ([`Observation`]) — quota, price, provider load,
//!   calibration freshness — are *reports about the world* that decay. They carry
//!   a value, a source, an `observed_at`, a TTL, a derived [`ObservationStatus`],
//!   and a content hash, so the receipt records exactly what was believed and how
//!   fresh it was.
//!
//! # Zero I/O
//!
//! Like [`crate::model_budget`] and [`crate::calibration`], this module is pure.
//! `now` is always supplied by the caller; nothing here reads a clock, a file, or
//! a socket. The seam that folds the event log, probes availability, and appends
//! the receipt is the `cs tackle` shell.

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};

use crate::criticality::CriticalityLevel;

/// The scoring-function version. Bumped whenever the *meaning* of a score
/// changes (new term, re-weighting, different normalisation) so two receipts are
/// only score-comparable when their [`CandidateScore::version`] agree — the same
/// discipline [`crate::calibration`] applies to `corpus_rev`.
pub const SCORE_VERSION: u32 = 1;

/// The [`RoutingReceipt`] schema version, bumped on any breaking field change so
/// a replayed receipt is only trusted when its schema matches.
pub const RECEIPT_SCHEMA_VERSION: u32 = 1;

/// Freshness verdict for one external [`Observation`], derived from its
/// `observed_at` + TTL against the decision instant.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ObservationStatus {
    /// Observed within its TTL — usable at full weight.
    Fresh,
    /// Observed, but older than its TTL — usable, but penalised and flagged.
    Stale,
    /// Never observed (no report available) — contributes no signal.
    Missing,
    /// The *local* history the observation would fold was unreadable. Distinct
    /// from [`Self::Missing`]: missing is "no evidence exists"; this is "evidence
    /// may exist but we could not read it", and a budget gate must **fail closed**
    /// on it, never treat it as zero.
    HistoryUnavailable,
}

impl ObservationStatus {
    /// Classify an observation from its `observed_at` and `ttl` against `now`.
    /// `None` `observed_at` → [`Self::Missing`]. A non-negative age within `ttl`
    /// is [`Self::Fresh`]; beyond `ttl` is [`Self::Stale`]. A future timestamp
    /// (clock skew) is treated as [`Self::Fresh`] (age clamped to zero).
    #[must_use]
    pub fn classify(observed_at: Option<DateTime<Utc>>, ttl: Duration, now: DateTime<Utc>) -> Self {
        match observed_at {
            None => Self::Missing,
            Some(at) => {
                let age = now.signed_duration_since(at);
                if age <= ttl {
                    Self::Fresh
                } else {
                    Self::Stale
                }
            }
        }
    }

    /// Whether the observation carries a usable value (fresh or stale). Missing
    /// and unavailable carry none.
    #[must_use]
    pub fn has_value(self) -> bool {
        matches!(self, Self::Fresh | Self::Stale)
    }
}

/// Where an external observation came from — the provenance axis the receipt
/// keeps separate from local-attributed consumption.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ObservationSource {
    /// A live probe of the provider endpoint (availability / load).
    Probe,
    /// A published or configured price / quota table.
    PriceTable,
    /// The judgment-quality calibration snapshot ([`crate::calibration`]).
    Calibration,
    /// An operator-declared config value.
    Config,
}

/// One decaying report about the world, carried through the router and recorded
/// verbatim in the receipt: a value, a source, an `observed_at`, a `TTL`, a
/// derived status, and a content hash.
///
/// The value is `Option` because [`ObservationStatus::Missing`] /
/// [`ObservationStatus::HistoryUnavailable`] carry none. The generic `T` is the
/// axis payload (an integer band for quality / availability / cost).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Observation<T> {
    /// The observed value, or `None` when the status carries no signal.
    pub value: Option<T>,
    /// Provenance class.
    pub source: ObservationSource,
    /// When the value was observed (`None` when never observed).
    pub observed_at: Option<DateTime<Utc>>,
    /// How long the value stays [`ObservationStatus::Fresh`], in seconds — stored
    /// as a plain integer so the envelope serialises without a chrono newtype.
    pub ttl_secs: i64,
    /// Freshness verdict, derived at decision time.
    pub status: ObservationStatus,
    /// Content hash of the observation (`blake3:<hex>`), so a receipt audit can
    /// detect a silently-rewritten observation.
    pub hash: String,
}

impl<T: Serialize> Observation<T> {
    /// Build a fully-classified observation from a value and its freshness
    /// inputs, computing the derived status and content hash. A `None` value
    /// yields [`ObservationStatus::Missing`].
    #[must_use]
    pub fn observed(
        value: Option<T>,
        source: ObservationSource,
        observed_at: Option<DateTime<Utc>>,
        ttl: Duration,
        now: DateTime<Utc>,
    ) -> Self {
        let status = if value.is_none() {
            ObservationStatus::Missing
        } else {
            ObservationStatus::classify(observed_at, ttl, now)
        };
        let mut obs = Self {
            value,
            source,
            observed_at,
            ttl_secs: ttl.num_seconds(),
            status,
            hash: String::new(),
        };
        obs.hash = obs.compute_hash();
        obs
    }

    /// An explicitly [`ObservationStatus::Missing`] observation (no signal).
    #[must_use]
    pub fn missing(source: ObservationSource) -> Self {
        let mut obs = Self {
            value: None,
            source,
            observed_at: None,
            ttl_secs: 0,
            status: ObservationStatus::Missing,
            hash: String::new(),
        };
        obs.hash = obs.compute_hash();
        obs
    }

    /// The content hash of everything but the `hash` field itself.
    fn compute_hash(&self) -> String {
        let canonical = serde_json::json!({
            "value": self.value,
            "source": self.source,
            "observed_at": self.observed_at,
            "ttl_secs": self.ttl_secs,
            "status": self.status,
        });
        hash_canonical(&canonical)
    }
}

/// Local-attributed consumption folded from *our own* `events.jsonl` — the
/// budget-headroom signal. Unlike an [`Observation`] it does not decay; it is
/// either a known count or unknown.
///
/// The two states are deliberately asymmetric: `Available(0)` means "we read the
/// log and there were no dispatches" (open budget), whereas [`Self::Unavailable`]
/// means "we could not read the log" — and a budget gate must **fail closed** on
/// the latter. Conflating them is the `unreadable → empty` bug this module
/// exists to prevent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case", tag = "state", content = "count")]
pub enum LocalConsumption {
    /// The event log was read; `n` matching dispatches were counted in-window.
    Available(u32),
    /// The event log could not be read — the count is *unknown*, not zero.
    Unavailable,
}

impl LocalConsumption {
    /// Remaining headroom under `cap`, or `None` when consumption is unknown
    /// (the caller must fail closed). `Available(n)` yields `cap - n` clamped at
    /// zero.
    #[must_use]
    pub fn headroom(self, cap: u32) -> Option<u32> {
        match self {
            Self::Available(n) => Some(cap.saturating_sub(n)),
            Self::Unavailable => None,
        }
    }

    /// Whether local history is known (readable). `false` for
    /// [`Self::Unavailable`].
    #[must_use]
    pub fn is_known(self) -> bool {
        matches!(self, Self::Available(_))
    }
}

/// Calibration freshness for a candidate's `(adapter, model-version)` — the
/// judgment-quality signal, made freshness-aware (the axis
/// [`crate::calibration::CalibrationSnapshot`] gained in this change).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CalibrationObs {
    /// The model version the snapshot scored, if any.
    pub model_version: Option<String>,
    /// Judgment-quality score in per-mille (0..=1000), `None` when unmeasured.
    pub score_permille: Option<i64>,
    /// When the snapshot was measured.
    pub measured_at: Option<DateTime<Utc>>,
    /// Freshness verdict derived at decision time.
    pub status: ObservationStatus,
}

impl CalibrationObs {
    /// Classify a calibration reading against `now` + `ttl`.
    #[must_use]
    pub fn new(
        model_version: Option<String>,
        score_permille: Option<i64>,
        measured_at: Option<DateTime<Utc>>,
        ttl: Duration,
        now: DateTime<Utc>,
    ) -> Self {
        let status = if score_permille.is_none() {
            ObservationStatus::Missing
        } else {
            ObservationStatus::classify(measured_at, ttl, now)
        };
        Self {
            model_version,
            score_permille,
            measured_at,
            status,
        }
    }

    /// An unmeasured calibration (no snapshot for this seat).
    #[must_use]
    pub fn missing() -> Self {
        Self {
            model_version: None,
            score_permille: None,
            measured_at: None,
            status: ObservationStatus::Missing,
        }
    }
}

/// One venue the router may choose — a resolved `(adapter, model)` seat plus its
/// hard-constraint flags and observed state.
///
/// The four booleans are *independent* admissibility gates, each with a distinct
/// [`RejectReason`] — not a bag of accidental flags. Bundling them into a
/// sub-struct would only obscure that each is a separately-resolved fact, so the
/// `struct_excessive_bools` lint is waived here deliberately.
#[allow(clippy::struct_excessive_bools)]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SorCandidate {
    /// Resolved adapter/carrier name.
    pub adapter: String,
    /// Resolved model id, `None` for the adapter's own floor.
    pub model: Option<String>,
    /// Optional effort hint carried into the chosen `Incarnation`.
    pub effort: Option<String>,
    /// Whether the carrier can actually transport this slot to its launch
    /// surface (carrier parity, ADR-150). A model pin on a carrier with no model
    /// carrier is **not** spawnable.
    pub spawnable: bool,
    /// Whether this candidate satisfies an active literal pin. `true` when no pin
    /// is in force. A `false` here means "a pin exists and this seat is not it".
    pub honors_pin: bool,
    /// Whether the venue has capacity right now.
    pub capacity_ok: bool,
    /// Whether this seat meets the diversity requirement (e.g. distinct provider
    /// family from the generator). `true` when no diversity requirement applies.
    pub diversity_ok: bool,
    /// Local-attributed budget consumption for this adapter (fold over our log).
    pub consumption: LocalConsumption,
    /// The per-galaxy strong-dispatch cap for this adapter, if configured.
    pub budget_cap: Option<u32>,
    /// Judgment-quality calibration for this seat.
    pub calibration: CalibrationObs,
    /// External availability / inverse-load, per-mille (higher is better).
    pub availability: Observation<i64>,
    /// External cost band (lower is cheaper). Compared relatively across
    /// candidates.
    pub cost: Observation<i64>,
}

impl SorCandidate {
    /// Stable identity for receipts/diagnostics: `adapter` or `adapter/model`.
    #[must_use]
    pub fn id(&self) -> String {
        match &self.model {
            Some(m) => format!("{}/{m}", self.adapter),
            None => self.adapter.clone(),
        }
    }
}

/// The typed reason a candidate was filtered out at the hard-constraint stage.
/// Every reject is recorded on the receipt; none is silent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RejectReason {
    /// The carrier cannot transport this slot (carrier parity / spawnability).
    NotSpawnable,
    /// A literal pin is in force and this seat is not it.
    PinMismatch,
    /// The venue has no capacity.
    CapacityExhausted,
    /// The subject is critical and this seat has no calibration reading.
    MissingCalibrationOnCritical,
    /// The subject is critical and this seat's calibration is stale.
    StaleCalibrationOnCritical,
    /// The subject is critical and local budget history is unreadable — fail
    /// closed rather than route on unknown consumption.
    LocalHistoryUnavailableOnCritical,
    /// The known budget headroom for this adapter is exhausted.
    BudgetExhausted,
    /// The seat does not meet the diversity requirement.
    DiversityRequirementUnmet,
}

impl RejectReason {
    /// A stable, human-auditable label.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::NotSpawnable => "not-spawnable",
            Self::PinMismatch => "pin-mismatch",
            Self::CapacityExhausted => "capacity-exhausted",
            Self::MissingCalibrationOnCritical => "missing-calibration-on-critical",
            Self::StaleCalibrationOnCritical => "stale-calibration-on-critical",
            Self::LocalHistoryUnavailableOnCritical => "local-history-unavailable-on-critical",
            Self::BudgetExhausted => "budget-exhausted",
            Self::DiversityRequirementUnmet => "diversity-requirement-unmet",
        }
    }
}

/// The request context the router filters and scores against.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SorRequest {
    /// The subject (molecule) id.
    pub subject: String,
    /// The subject revision the decision applies to.
    pub revision: String,
    /// Effective criticality (the C2 monotone fold's result).
    pub criticality: CriticalityLevel,
    /// The decisive criticality actors (provenance carried into the receipt).
    pub criticality_actors: Vec<String>,
    /// Digest of the named routing policy/profile that produced the candidates
    /// (`blake3:<hex>` or a stable policy label).
    pub policy_digest: String,
    /// This dispatch attempt (1-based). A restart of the same attempt replays the
    /// existing receipt rather than recomputing.
    pub attempt: u32,
    /// The attempt this decision supersedes, if any.
    pub supersedes: Option<u32>,
}

/// A recorded rejection: candidate id + reason.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RejectRecord {
    /// The rejected candidate's [`SorCandidate::id`].
    pub candidate: String,
    /// Why it was rejected.
    pub reason: RejectReason,
}

/// The integer, versioned score of one admissible candidate. Every term is
/// recorded so the receipt shows *how* the winner was chosen, not just that it
/// won.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CandidateScore {
    /// The candidate's [`SorCandidate::id`].
    pub candidate: String,
    /// The scoring-function version ([`SCORE_VERSION`]).
    pub version: u32,
    /// Quality contribution (calibration score × weight).
    pub quality_term: i64,
    /// Headroom contribution (remaining budget × weight).
    pub headroom_term: i64,
    /// Availability contribution.
    pub availability_term: i64,
    /// Cost contribution (negative: cheaper scores higher).
    pub cost_term: i64,
    /// Staleness penalty (subtracted).
    pub stale_penalty: i64,
    /// The total (sum of the terms above).
    pub total: i64,
}

/// Integer weights for the five scoring terms. Tunable and testable; the
/// defaults encode "quality first, then headroom, then availability, then cost".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScoreWeights {
    /// Weight on calibration quality (per-mille).
    pub quality: i64,
    /// Weight on remaining budget headroom.
    pub headroom: i64,
    /// Weight on availability (per-mille).
    pub availability: i64,
    /// Weight on cost (applied to the negated cost band).
    pub cost: i64,
    /// Flat penalty per stale observation used.
    pub stale_penalty: i64,
}

impl Default for ScoreWeights {
    fn default() -> Self {
        Self {
            quality: 10,
            headroom: 5,
            availability: 3,
            cost: 2,
            stale_penalty: 1_000,
        }
    }
}

/// The chosen partial `Incarnation` — the single output that re-enters the
/// `cs tackle` resolution fold.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChosenIncarnation {
    /// The chosen adapter/carrier.
    pub adapter: String,
    /// The chosen model id, `None` for the adapter floor.
    pub model: Option<String>,
    /// The chosen effort hint, if any.
    pub effort: Option<String>,
}

/// The authoritative, append-once, ex-post record of one routing decision — the
/// payload of the `RoutingDecisionRecorded` / `IncarnationDecided` event.
///
/// It is **sealed** with a content hash ([`Self::seal`]): the hash covers every
/// field but itself, so a later audit can detect a silently-rewritten receipt.
/// Two [`select`] runs over byte-identical inputs produce byte-identical
/// receipts (and hashes) — which is exactly what makes *replay on restart* safe:
/// the consumer re-emits the recorded receipt rather than recomputing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoutingReceipt {
    /// Receipt schema version ([`RECEIPT_SCHEMA_VERSION`]).
    pub schema_version: u32,
    /// Scoring-function version ([`SCORE_VERSION`]).
    pub score_version: u32,
    /// Subject (molecule) id.
    pub subject: String,
    /// Subject revision.
    pub revision: String,
    /// This dispatch attempt.
    pub attempt: u32,
    /// The attempt this supersedes, if any.
    pub supersedes: Option<u32>,
    /// Digest of the policy/profile that produced the candidates.
    pub policy_digest: String,
    /// Effective criticality.
    pub criticality: CriticalityLevel,
    /// Decisive criticality actors (provenance).
    pub criticality_actors: Vec<String>,
    /// When the decision was taken (caller-supplied).
    pub decided_at: DateTime<Utc>,
    /// Every candidate considered, by id.
    pub candidates_considered: Vec<String>,
    /// Every rejected candidate + reason.
    pub rejects: Vec<RejectRecord>,
    /// Score breakdown for each admissible candidate.
    pub scores: Vec<CandidateScore>,
    /// The chosen partial `Incarnation`.
    pub chosen: ChosenIncarnation,
    /// Content hash (`blake3:<hex>`) of every field but this one.
    pub receipt_hash: String,
}

impl RoutingReceipt {
    /// Seal the receipt: compute the content hash over every field but
    /// `receipt_hash` and store it. Deterministic in the receipt's contents.
    #[must_use]
    pub fn seal(mut self) -> Self {
        self.receipt_hash = String::new();
        let canonical = serde_json::to_value(&self).unwrap_or(serde_json::Value::Null);
        self.receipt_hash = hash_canonical(&canonical);
        self
    }

    /// Whether the stored hash matches a re-computation over the current
    /// contents — the retrospective tamper check.
    #[must_use]
    pub fn verify_hash(&self) -> bool {
        let mut probe = self.clone();
        probe.receipt_hash = String::new();
        let canonical = serde_json::to_value(&probe).unwrap_or(serde_json::Value::Null);
        hash_canonical(&canonical) == self.receipt_hash
    }
}

/// A successful routing decision: the chosen `Incarnation` and its sealed
/// receipt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SorDecision {
    /// The chosen partial `Incarnation`.
    pub chosen: ChosenIncarnation,
    /// The sealed, authoritative receipt.
    pub receipt: RoutingReceipt,
}

/// Why the router produced no decision. It never falls back to a global provider
/// default — an empty admissible set is a typed refusal the caller must surface.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
pub enum SorRefusal {
    /// No candidate survived the hard-constraint filter. Every reject is carried
    /// so the operator sees *why* every venue was ineligible.
    #[error("no admissible routing candidate ({} rejected)", .rejects.len())]
    NoAdmissibleCandidate {
        /// The subject id.
        subject: String,
        /// The full reject list.
        rejects: Vec<RejectRecord>,
    },
    /// The candidate list was empty to begin with — nothing was offered.
    #[error("no routing candidates offered for `{subject}`")]
    NoCandidatesOffered {
        /// The subject id.
        subject: String,
    },
}

/// Apply the hard-constraint filter to one candidate. `Ok(())` = admissible;
/// `Err(reason)` = the typed rejection recorded on the receipt.
///
/// The order encodes precedence of *why*: a pin mismatch is reported before
/// capacity, which is reported before the critical-only calibration/budget gates.
/// The critical gates are the fail-closed heart: a critical subject may not route
/// to a seat with missing/stale calibration or unknown local budget history.
pub fn admit(candidate: &SorCandidate, request: &SorRequest) -> Result<(), RejectReason> {
    if !candidate.spawnable {
        return Err(RejectReason::NotSpawnable);
    }
    if !candidate.honors_pin {
        return Err(RejectReason::PinMismatch);
    }
    if !candidate.capacity_ok {
        return Err(RejectReason::CapacityExhausted);
    }
    if !candidate.diversity_ok {
        return Err(RejectReason::DiversityRequirementUnmet);
    }

    let critical = candidate_is_critical(request.criticality);
    if critical {
        match candidate.calibration.status {
            ObservationStatus::Missing | ObservationStatus::HistoryUnavailable => {
                return Err(RejectReason::MissingCalibrationOnCritical);
            }
            ObservationStatus::Stale => {
                return Err(RejectReason::StaleCalibrationOnCritical);
            }
            ObservationStatus::Fresh => {}
        }
        // Fail closed: unknown local budget history on a critical subject is
        // ineligible, never "assume zero used".
        if !candidate.consumption.is_known() {
            return Err(RejectReason::LocalHistoryUnavailableOnCritical);
        }
    }

    // Budget headroom: a *known* exhausted budget is a hard reject; an *unknown*
    // budget is only fatal on critical (handled above) — on non-critical it is
    // permitted but scored conservatively (no headroom bonus).
    if let Some(cap) = candidate.budget_cap {
        if let Some(headroom) = candidate.consumption.headroom(cap) {
            if headroom == 0 {
                return Err(RejectReason::BudgetExhausted);
            }
        }
    }

    Ok(())
}

/// Whether a criticality level demands the fail-closed gates.
#[must_use]
fn candidate_is_critical(level: CriticalityLevel) -> bool {
    level.requires_committee()
}

/// Score one admissible candidate with the given weights. Pure integer
/// arithmetic; a missing observation contributes zero, a stale one is penalised.
#[must_use]
pub fn score_candidate(candidate: &SorCandidate, weights: &ScoreWeights) -> CandidateScore {
    let quality = candidate.calibration.score_permille.unwrap_or(0);
    let quality_term = quality * weights.quality;

    let headroom_term = candidate
        .budget_cap
        .and_then(|cap| candidate.consumption.headroom(cap))
        .map_or(0, |h| i64::from(h) * weights.headroom);

    let availability_term = candidate.availability.value.unwrap_or(0) * weights.availability;

    // Cheaper is better: negate the cost band so a low cost lifts the total.
    let cost_term = -candidate.cost.value.unwrap_or(0) * weights.cost;

    let mut stale_penalty = 0;
    if candidate.availability.status == ObservationStatus::Stale {
        stale_penalty += weights.stale_penalty;
    }
    if candidate.cost.status == ObservationStatus::Stale {
        stale_penalty += weights.stale_penalty;
    }
    if candidate.calibration.status == ObservationStatus::Stale {
        stale_penalty += weights.stale_penalty;
    }

    let total = quality_term + headroom_term + availability_term + cost_term - stale_penalty;

    CandidateScore {
        candidate: candidate.id(),
        version: SCORE_VERSION,
        quality_term,
        headroom_term,
        availability_term,
        cost_term,
        stale_penalty,
        total,
    }
}

/// Run the full SOR decision: hard filter → score → total tie-break → receipt or
/// typed refusal. Pure, total, and deterministic in `(request, candidates,
/// weights, now)`.
///
/// # Errors
/// [`SorRefusal::NoCandidatesOffered`] when `candidates` is empty, or
/// [`SorRefusal::NoAdmissibleCandidate`] when none survives the hard filter. The
/// router never substitutes a global provider default.
pub fn select(
    request: &SorRequest,
    candidates: &[SorCandidate],
    weights: &ScoreWeights,
    now: DateTime<Utc>,
) -> Result<SorDecision, SorRefusal> {
    if candidates.is_empty() {
        return Err(SorRefusal::NoCandidatesOffered {
            subject: request.subject.clone(),
        });
    }

    let considered: Vec<String> = candidates.iter().map(SorCandidate::id).collect();
    let mut rejects = Vec::new();
    let mut admissible = Vec::new();
    for candidate in candidates {
        match admit(candidate, request) {
            Ok(()) => admissible.push(candidate),
            Err(reason) => rejects.push(RejectRecord {
                candidate: candidate.id(),
                reason,
            }),
        }
    }

    if admissible.is_empty() {
        return Err(SorRefusal::NoAdmissibleCandidate {
            subject: request.subject.clone(),
            rejects,
        });
    }

    // Score every survivor, then order by the TOTAL tie-break:
    // (score desc, adapter asc, model asc). A total order → deterministic winner.
    let mut ranked: Vec<(&SorCandidate, CandidateScore)> = admissible
        .iter()
        .map(|c| (*c, score_candidate(c, weights)))
        .collect();
    ranked.sort_by(|(a, sa), (b, sb)| {
        sb.total
            .cmp(&sa.total)
            .then_with(|| a.adapter.cmp(&b.adapter))
            .then_with(|| a.model.cmp(&b.model))
    });

    let winner = ranked[0].0;
    let chosen = ChosenIncarnation {
        adapter: winner.adapter.clone(),
        model: winner.model.clone(),
        effort: winner.effort.clone(),
    };
    let scores: Vec<CandidateScore> = ranked.into_iter().map(|(_, s)| s).collect();

    let receipt = RoutingReceipt {
        schema_version: RECEIPT_SCHEMA_VERSION,
        score_version: SCORE_VERSION,
        subject: request.subject.clone(),
        revision: request.revision.clone(),
        attempt: request.attempt,
        supersedes: request.supersedes,
        policy_digest: request.policy_digest.clone(),
        criticality: request.criticality,
        criticality_actors: request.criticality_actors.clone(),
        decided_at: now,
        candidates_considered: considered,
        rejects,
        scores,
        chosen: chosen.clone(),
        receipt_hash: String::new(),
    }
    .seal();

    Ok(SorDecision { chosen, receipt })
}

/// BLAKE3 content hash of a value over its **canonical** (key-sorted,
/// whitespace-free) serialization, `blake3:<64-hex>` — the same prefix
/// convention as [`crate::avatar`], via the shared [`cosmon_hash`] plumbing so
/// two semantically-identical receipts always hash identically regardless of
/// field order.
#[must_use]
fn hash_canonical(value: &serde_json::Value) -> String {
    match cosmon_hash::hash_value(value) {
        Ok(h) => format!("blake3:{}", h.to_hex()),
        Err(_) => "blake3:unhashable".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn now() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-07-12T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc)
    }

    fn fresh_avail(v: i64) -> Observation<i64> {
        Observation::observed(
            Some(v),
            ObservationSource::Probe,
            Some(now() - Duration::minutes(1)),
            Duration::hours(1),
            now(),
        )
    }

    fn fresh_cost(v: i64) -> Observation<i64> {
        Observation::observed(
            Some(v),
            ObservationSource::PriceTable,
            Some(now() - Duration::minutes(1)),
            Duration::hours(1),
            now(),
        )
    }

    fn fresh_calib(score: i64) -> CalibrationObs {
        CalibrationObs::new(
            Some("v1".into()),
            Some(score),
            Some(now() - Duration::minutes(1)),
            Duration::hours(24),
            now(),
        )
    }

    fn candidate(adapter: &str, model: Option<&str>) -> SorCandidate {
        SorCandidate {
            adapter: adapter.into(),
            model: model.map(str::to_string),
            effort: None,
            spawnable: true,
            honors_pin: true,
            capacity_ok: true,
            diversity_ok: true,
            consumption: LocalConsumption::Available(0),
            budget_cap: Some(10),
            calibration: fresh_calib(800),
            availability: fresh_avail(900),
            cost: fresh_cost(100),
            plan: Observation::missing(ObservationSource::WorkerSample),
            billing: BillingClass::Subscription,
            in_declared_seat_set: true,
        }
    }

    fn request(level: CriticalityLevel) -> SorRequest {
        SorRequest {
            subject: "task-1".into(),
            revision: "rev-1".into(),
            criticality: level,
            criticality_actors: vec!["operator".into()],
            policy_digest: "policy:default".into(),
            attempt: 1,
            supersedes: None,
        }
    }

    /// Every term of the score is its observation times its weight: quality is
    /// the calibration per-mille scaled by the quality weight, so a calibrated
    /// seat outranks an uncalibrated one by exactly that product.
    #[test]
    fn score_candidate_multiplies_each_observation_by_its_weight() {
        let weights = ScoreWeights {
            quality: 4,
            headroom: 7,
            availability: 3,
            cost: 2,
            stale_penalty: 1_000,
            ..ScoreWeights::default()
        };
        let mut seat = candidate("claude", Some("claude-opus-4-8"));
        seat.calibration = fresh_calib(750);
        seat.budget_cap = Some(10);
        seat.consumption = LocalConsumption::Available(4);
        seat.availability = fresh_avail(900);
        seat.cost = fresh_cost(100);

        let score = score_candidate(&seat, &weights);
        assert_eq!(score.quality_term, 3_000, "750 per-mille x weight 4");
        assert_eq!(score.headroom_term, 42, "6 units of headroom x weight 7");
        assert_eq!(score.availability_term, 2_700, "900 per-mille x weight 3");
        assert_eq!(score.cost_term, -200, "cost band 100 negated x weight 2");
        assert_eq!(score.stale_penalty, 0);
        assert_eq!(score.total, 3_000 + 42 + 2_700 - 200);

        let default_score = score_candidate(&seat, &ScoreWeights::default());
        assert_eq!(default_score.quality_term, 7_500, "750 x default weight 10");

        let mut uncalibrated = seat.clone();
        uncalibrated.calibration =
            CalibrationObs::new(None, None, None, Duration::hours(24), now());
        assert_eq!(score_candidate(&uncalibrated, &weights).quality_term, 0);
    }

    #[test]
    fn candidate_id_is_adapter_or_adapter_slash_model() {
        assert_eq!(candidate("codex", None).id(), "codex");
        assert_eq!(
            candidate("claude", Some("claude-sonnet-5-5")).id(),
            "claude/claude-sonnet-5-5"
        );
    }

    #[test]
    fn reject_reason_label_is_the_wire_name_of_each_reason() {
        for reason in [
            RejectReason::NotSpawnable,
            RejectReason::PinMismatch,
            RejectReason::CapacityExhausted,
            RejectReason::MissingCalibrationOnCritical,
            RejectReason::StaleCalibrationOnCritical,
            RejectReason::LocalHistoryUnavailableOnCritical,
            RejectReason::BudgetExhausted,
            RejectReason::DiversityRequirementUnmet,
            RejectReason::PlanWindowExhausted,
            RejectReason::WouldSpend,
            RejectReason::BelowClassFloor,
            RejectReason::BillingClassNotAdmitted,
        ] {
            let wire = serde_json::to_string(&reason).unwrap();
            assert_eq!(
                format!("\"{}\"", reason.label()),
                wire,
                "the label of {reason:?} is what the receipt serialises"
            );
        }
    }

    #[test]
    fn status_classify_fresh_stale_missing() {
        let ttl = Duration::hours(1);
        assert_eq!(
            ObservationStatus::classify(Some(now() - Duration::minutes(30)), ttl, now()),
            ObservationStatus::Fresh
        );
        assert_eq!(
            ObservationStatus::classify(Some(now() - Duration::hours(2)), ttl, now()),
            ObservationStatus::Stale
        );
        assert_eq!(
            ObservationStatus::classify(None, ttl, now()),
            ObservationStatus::Missing
        );
        // A future timestamp (clock skew, or a forged capture time) is never
        // `Fresh`: it must not buy the full-weight treatment of a real reading.
        assert_eq!(
            ObservationStatus::classify(Some(now() + Duration::minutes(5)), ttl, now()),
            ObservationStatus::Future
        );
        assert!(!ObservationStatus::Future.has_value());
    }

    #[test]
    fn local_consumption_unavailable_is_not_zero() {
        // The load-bearing distinction: unavailable history yields no headroom,
        // whereas Available(0) yields the full cap.
        assert_eq!(LocalConsumption::Available(0).headroom(10), Some(10));
        assert_eq!(LocalConsumption::Available(3).headroom(10), Some(7));
        assert_eq!(LocalConsumption::Available(20).headroom(10), Some(0)); // saturating
        assert_eq!(LocalConsumption::Unavailable.headroom(10), None);
        assert!(LocalConsumption::Available(0).is_known());
        assert!(!LocalConsumption::Unavailable.is_known());
    }

    #[test]
    fn deterministic_selection_and_receipt_hash() {
        let cands = vec![
            candidate("claude", Some("claude-opus-4-8")),
            candidate("openai", Some("gpt-5")),
        ];
        let req = request(CriticalityLevel::Routine);
        let w = ScoreWeights::default();
        let a = select(&req, &cands, &w, now()).expect("a decision");
        let b = select(&req, &cands, &w, now()).expect("a decision");
        // Byte-identical inputs → byte-identical receipt (replay-safe).
        assert_eq!(a.receipt.receipt_hash, b.receipt.receipt_hash);
        assert!(a.receipt.verify_hash());
        // Both seats are equal on quality/headroom/availability/cost, so the
        // tie-break falls to adapter asc: claude < openai.
        assert_eq!(a.chosen.adapter, "claude");
    }

    #[test]
    fn higher_quality_wins() {
        let mut good = candidate("openai", Some("gpt-5"));
        good.calibration = fresh_calib(950);
        let mut weak = candidate("claude", Some("claude-opus-4-8"));
        weak.calibration = fresh_calib(200);
        let req = request(CriticalityLevel::Routine);
        let dec = select(&req, &[weak, good], &ScoreWeights::default(), now()).unwrap();
        assert_eq!(dec.chosen.adapter, "openai");
    }

    #[test]
    fn missing_calibration_on_critical_is_ineligible() {
        let mut c = candidate("claude", Some("claude-opus-4-8"));
        c.calibration = CalibrationObs::missing();
        let req = request(CriticalityLevel::Security);
        let err = select(&req, &[c], &ScoreWeights::default(), now()).unwrap_err();
        match err {
            SorRefusal::NoAdmissibleCandidate { rejects, .. } => {
                assert_eq!(rejects.len(), 1);
                assert_eq!(
                    rejects[0].reason,
                    RejectReason::MissingCalibrationOnCritical
                );
            }
            SorRefusal::NoCandidatesOffered { .. } => panic!("expected NoAdmissibleCandidate"),
        }
    }

    #[test]
    fn stale_calibration_on_critical_is_ineligible_but_fine_when_routine() {
        let mut c = candidate("claude", Some("claude-opus-4-8"));
        c.calibration = CalibrationObs::new(
            Some("v1".into()),
            Some(800),
            Some(now() - Duration::hours(48)), // older than the 24h ttl
            Duration::hours(24),
            now(),
        );
        assert_eq!(c.calibration.status, ObservationStatus::Stale);
        // Critical: rejected.
        let crit = select(
            &request(CriticalityLevel::Root),
            std::slice::from_ref(&c),
            &ScoreWeights::default(),
            now(),
        )
        .unwrap_err();
        assert!(matches!(crit, SorRefusal::NoAdmissibleCandidate { .. }));
        // Routine: admissible, but the stale penalty applies.
        let routine = select(
            &request(CriticalityLevel::Routine),
            &[c],
            &ScoreWeights::default(),
            now(),
        )
        .unwrap();
        assert!(routine.receipt.scores[0].stale_penalty > 0);
    }

    #[test]
    fn unknown_local_history_fails_closed_on_critical() {
        let mut c = candidate("claude", Some("claude-opus-4-8"));
        c.consumption = LocalConsumption::Unavailable;
        // Critical → fail closed (never assume zero used).
        let crit = select(
            &request(CriticalityLevel::Max),
            std::slice::from_ref(&c),
            &ScoreWeights::default(),
            now(),
        )
        .unwrap_err();
        match crit {
            SorRefusal::NoAdmissibleCandidate { rejects, .. } => assert_eq!(
                rejects[0].reason,
                RejectReason::LocalHistoryUnavailableOnCritical
            ),
            SorRefusal::NoCandidatesOffered { .. } => panic!("expected fail-closed reject"),
        }
        // Routine → admissible, but scored with no headroom bonus.
        let routine = select(
            &request(CriticalityLevel::Routine),
            &[c],
            &ScoreWeights::default(),
            now(),
        )
        .unwrap();
        assert_eq!(routine.receipt.scores[0].headroom_term, 0);
    }

    #[test]
    fn exhausted_known_budget_is_rejected() {
        let mut c = candidate("claude", Some("claude-opus-4-8"));
        c.consumption = LocalConsumption::Available(10); // cap is 10 → headroom 0
        let err = select(
            &request(CriticalityLevel::Routine),
            &[c],
            &ScoreWeights::default(),
            now(),
        )
        .unwrap_err();
        match err {
            SorRefusal::NoAdmissibleCandidate { rejects, .. } => {
                assert_eq!(rejects[0].reason, RejectReason::BudgetExhausted);
            }
            SorRefusal::NoCandidatesOffered { .. } => panic!("expected budget reject"),
        }
    }

    #[test]
    fn not_spawnable_and_pin_mismatch_are_rejected_not_dropped() {
        let mut unspawnable = candidate("opencode", Some("gpt-5"));
        unspawnable.spawnable = false;
        let mut wrong_pin = candidate("claude", Some("claude-opus-4-8"));
        wrong_pin.honors_pin = false;
        let ok = candidate("openai", Some("gpt-5"));
        let dec = select(
            &request(CriticalityLevel::Routine),
            &[unspawnable, wrong_pin, ok],
            &ScoreWeights::default(),
            now(),
        )
        .unwrap();
        assert_eq!(dec.chosen.adapter, "openai");
        // Both bad candidates are recorded, none silently dropped.
        assert_eq!(dec.receipt.rejects.len(), 2);
        let reasons: Vec<_> = dec.receipt.rejects.iter().map(|r| r.reason).collect();
        assert!(reasons.contains(&RejectReason::NotSpawnable));
        assert!(reasons.contains(&RejectReason::PinMismatch));
    }

    #[test]
    fn empty_candidate_list_is_typed_refusal_never_global_default() {
        let err = select(
            &request(CriticalityLevel::Routine),
            &[],
            &ScoreWeights::default(),
            now(),
        )
        .unwrap_err();
        assert!(matches!(err, SorRefusal::NoCandidatesOffered { .. }));
    }

    #[test]
    fn restart_same_attempt_reproduces_identical_receipt() {
        // Replay safety: recomputing the same attempt yields the same sealed
        // receipt, so the consumer can replay rather than re-decide.
        let cands = vec![candidate("claude", Some("claude-opus-4-8"))];
        let req = request(CriticalityLevel::Root);
        let w = ScoreWeights::default();
        let first = select(&req, &cands, &w, now()).unwrap();
        let replay = select(&req, &cands, &w, now()).unwrap();
        assert_eq!(first.receipt, replay.receipt);
        assert_eq!(first.receipt.attempt, 1);
    }

    #[test]
    fn tampered_receipt_fails_hash_verification() {
        let cands = vec![candidate("claude", Some("claude-opus-4-8"))];
        let mut dec = select(
            &request(CriticalityLevel::Routine),
            &cands,
            &ScoreWeights::default(),
            now(),
        )
        .unwrap();
        assert!(dec.receipt.verify_hash());
        // Silently rewrite the chosen adapter without re-sealing.
        dec.receipt.chosen.adapter = "evil".into();
        assert!(!dec.receipt.verify_hash());
    }

    #[test]
    fn observation_missing_has_no_value_and_stable_hash() {
        let m: Observation<i64> = Observation::missing(ObservationSource::Probe);
        assert_eq!(m.status, ObservationStatus::Missing);
        assert!(m.value.is_none());
        let m2: Observation<i64> = Observation::missing(ObservationSource::Probe);
        assert_eq!(m.hash, m2.hash);
    }

    #[test]
    fn score_version_is_recorded_on_every_score() {
        let cands = vec![candidate("claude", Some("claude-opus-4-8"))];
        let dec = select(
            &request(CriticalityLevel::Routine),
            &cands,
            &ScoreWeights::default(),
            now(),
        )
        .unwrap();
        assert!(dec
            .receipt
            .scores
            .iter()
            .all(|s| s.version == SCORE_VERSION));
        assert_eq!(dec.receipt.score_version, SCORE_VERSION);
    }

    // ---- plan quota (ADR-193, plan 0089 C2) -------------------------------

    fn window(used_permille: u32, resets_in: Duration, length: Duration) -> PlanWindow {
        PlanWindow {
            used_permille,
            resets_at: Some(now() + resets_in),
            window_secs: length.num_seconds(),
        }
    }

    fn long_window(used_permille: u32, resets_in: Duration) -> PlanWindow {
        window(used_permille, resets_in, Duration::days(7))
    }

    fn reading(
        long: Option<PlanWindow>,
        short: Option<PlanWindow>,
        captured_ago: Duration,
    ) -> Observation<PlanHeadroom> {
        Observation::plan(
            Some(PlanHeadroom {
                limit_reached: false,
                credits_present: false,
                long,
                short,
            }),
            Some(now() - captured_ago),
            Duration::minutes(15),
            now(),
        )
    }

    fn with_plan(adapter: &str, plan: Observation<PlanHeadroom>) -> SorCandidate {
        let mut seat = candidate(adapter, Some("model"));
        seat.plan = plan;
        seat
    }

    fn pick(seats: &[SorCandidate]) -> SorDecision {
        select(
            &request(CriticalityLevel::Routine),
            seats,
            &ScoreWeights::default(),
            now(),
        )
        .expect("a decision")
    }

    fn only_reject(seat: SorCandidate) -> RejectReason {
        match select(
            &request(CriticalityLevel::Routine),
            &[seat],
            &ScoreWeights::default(),
            now(),
        ) {
            Err(SorRefusal::NoAdmissibleCandidate { rejects, .. }) => rejects[0].reason,
            other => panic!("expected a typed rejection, got {other:?}"),
        }
    }

    /// A stale reading claiming 95 % headroom must not beat a fresh 55 % one.
    /// Under the v1 additive stale penalty it could; the ordinal key cannot.
    #[test]
    fn a_stale_reading_never_beats_a_fresh_one() {
        let stale_rich = with_plan(
            "aaa",
            reading(
                Some(long_window(50, Duration::hours(1))),
                None,
                Duration::hours(3),
            ),
        );
        let fresh_poor = with_plan(
            "zzz",
            reading(
                Some(long_window(450, Duration::hours(4))),
                None,
                Duration::minutes(1),
            ),
        );
        let dec = pick(&[stale_rich.clone(), fresh_poor.clone()]);
        assert_eq!(dec.chosen.adapter, "zzz");

        // Control: the same seat with a fresh capture does win, so the test
        // discriminates on freshness and not on the adapter name.
        let mut fresh_rich = stale_rich;
        fresh_rich.plan = reading(
            Some(long_window(50, Duration::hours(1))),
            None,
            Duration::minutes(1),
        );
        assert_eq!(pick(&[fresh_rich, fresh_poor]).chosen.adapter, "aaa");
    }

    #[test]
    fn the_additive_stale_penalty_never_applies_to_a_plan_reading() {
        let seat = with_plan(
            "aaa",
            reading(
                Some(long_window(50, Duration::hours(1))),
                None,
                Duration::hours(3),
            ),
        );
        let dec = pick(&[seat]);
        assert_eq!(dec.receipt.scores[0].stale_penalty, 0);
    }

    /// Usage only rises inside a window, so an exhausted reading stays a valid
    /// rejection however old it is, until its `resets_at`.
    #[test]
    fn an_aged_reading_at_the_limit_still_rejects_before_resets_at() {
        let aged = with_plan(
            "aaa",
            reading(
                Some(long_window(1_000, Duration::hours(2))),
                None,
                Duration::hours(30),
            ),
        );
        assert_eq!(only_reject(aged), RejectReason::PlanWindowExhausted);
    }

    #[test]
    fn an_exhausted_reading_stops_rejecting_once_its_window_has_reset() {
        let reset = with_plan(
            "aaa",
            reading(
                Some(long_window(1_000, -Duration::minutes(1))),
                None,
                Duration::hours(30),
            ),
        );
        let dec = pick(&[reset]);
        assert_eq!(dec.chosen.adapter, "aaa");
        // The expired window is not a positive claim either.
        assert_eq!(dec.receipt.scores[0].plan.as_ref().unwrap().urgency_rank, None);
    }

    #[test]
    fn an_exhausted_reading_without_resets_at_rejects_only_while_fresh() {
        let exhausted = |captured_ago: Duration| {
            let mut obs = reading(None, None, captured_ago);
            if let Some(v) = obs.value.as_mut() {
                v.limit_reached = true;
            }
            with_plan("aaa", obs)
        };
        assert_eq!(
            only_reject(exhausted(Duration::minutes(1))),
            RejectReason::PlanWindowExhausted
        );
        assert_eq!(pick(&[exhausted(Duration::hours(5))]).chosen.adapter, "aaa");
    }

    #[test]
    fn a_future_dated_reading_is_not_fresh_and_carries_no_positive_claim() {
        let future = reading(
            Some(long_window(0, Duration::hours(1))),
            None,
            -Duration::minutes(10),
        );
        assert_eq!(future.status, ObservationStatus::Future);
        let forged = with_plan("aaa", future);
        let honest = with_plan(
            "zzz",
            reading(
                Some(long_window(900, Duration::hours(5))),
                None,
                Duration::minutes(1),
            ),
        );
        let dec = pick(&[forged, honest]);
        assert_eq!(dec.chosen.adapter, "zzz");
    }

    #[test]
    fn a_future_dated_exhausted_reading_still_rejects() {
        let mut obs = reading(
            Some(long_window(1_000, Duration::hours(1))),
            None,
            -Duration::minutes(10),
        );
        assert_eq!(obs.status, ObservationStatus::Future);
        if let Some(v) = obs.value.as_mut() {
            v.limit_reached = true;
        }
        assert_eq!(
            only_reject(with_plan("aaa", obs)),
            RejectReason::PlanWindowExhausted
        );
    }

    #[test]
    fn a_reading_from_another_window_is_not_a_positive_claim() {
        // Captured one minute ago, but the window that resets in an hour is
        // only 60 s long: the reading belongs to an earlier window.
        let other_window = with_plan(
            "aaa",
            reading(
                Some(window(0, Duration::hours(1), Duration::seconds(60))),
                None,
                Duration::minutes(1),
            ),
        );
        let honest = with_plan(
            "zzz",
            reading(
                Some(long_window(900, Duration::hours(5))),
                None,
                Duration::minutes(1),
            ),
        );
        assert_eq!(pick(&[other_window, honest]).chosen.adapter, "zzz");
    }

    #[test]
    fn limit_reached_with_credits_is_would_spend() {
        let mut obs = reading(
            Some(long_window(1_000, Duration::hours(2))),
            None,
            Duration::minutes(1),
        );
        if let Some(v) = obs.value.as_mut() {
            v.limit_reached = true;
            v.credits_present = true;
        }
        assert_eq!(only_reject(with_plan("aaa", obs)), RejectReason::WouldSpend);
    }

    #[test]
    fn credits_are_never_headroom() {
        // Credits present, window not at the limit: credits add nothing, the
        // seat is ranked on its window alone and is not rejected.
        let mut obs = reading(
            Some(long_window(400, Duration::hours(2))),
            None,
            Duration::minutes(1),
        );
        if let Some(v) = obs.value.as_mut() {
            v.credits_present = true;
        }
        let with_credits = with_plan("aaa", obs);
        let without = with_plan(
            "zzz",
            reading(
                Some(long_window(300, Duration::hours(2))),
                None,
                Duration::minutes(1),
            ),
        );
        assert_eq!(pick(&[with_credits, without]).chosen.adapter, "zzz");
    }

    #[test]
    fn utilization_above_one_is_would_spend() {
        let overage = with_plan(
            "aaa",
            reading(
                Some(long_window(1_100, Duration::hours(2))),
                None,
                Duration::minutes(1),
            ),
        );
        assert_eq!(only_reject(overage), RejectReason::WouldSpend);
    }

    #[test]
    fn a_short_window_below_the_reserve_floor_rejects() {
        let drained_short = with_plan(
            "aaa",
            reading(
                Some(long_window(100, Duration::hours(2))),
                Some(window(960, Duration::minutes(30), Duration::hours(5))),
                Duration::minutes(1),
            ),
        );
        assert_eq!(only_reject(drained_short), RejectReason::PlanWindowExhausted);
    }

    #[test]
    fn the_short_window_is_an_admission_gate_never_a_ranking_term() {
        let roomy_short = with_plan(
            "zzz",
            reading(
                Some(long_window(500, Duration::hours(2))),
                Some(window(0, Duration::minutes(30), Duration::hours(5))),
                Duration::minutes(1),
            ),
        );
        let tight_short = with_plan(
            "aaa",
            reading(
                Some(long_window(500, Duration::hours(2))),
                Some(window(900, Duration::minutes(30), Duration::hours(5))),
                Duration::minutes(1),
            ),
        );
        // Same long window: the short window does not break the tie, so the
        // v1 order (adapter ascending) decides.
        assert_eq!(pick(&[roomy_short, tight_short]).chosen.adapter, "aaa");
    }

    #[test]
    fn an_api_key_billed_seat_is_never_admitted() {
        let mut keyed = candidate("aaa", Some("model"));
        keyed.billing = BillingClass::ApiKey;
        keyed.calibration = fresh_calib(1_000);
        assert_eq!(only_reject(keyed.clone()), RejectReason::BillingClassNotAdmitted);

        let plain = candidate("zzz", Some("model"));
        assert_eq!(pick(&[keyed, plain]).chosen.adapter, "zzz");

        let mut local = candidate("local", None);
        local.billing = BillingClass::Local;
        assert_eq!(pick(&[local]).chosen.adapter, "local");
    }

    #[test]
    fn a_seat_outside_the_declared_set_is_below_class_floor() {
        let mut outside = candidate("aaa", Some("model"));
        outside.in_declared_seat_set = false;
        assert_eq!(only_reject(outside.clone()), RejectReason::BelowClassFloor);
        let declared = candidate("zzz", Some("model"));
        assert_eq!(pick(&[outside, declared]).chosen.adapter, "zzz");
    }

    /// D4 key 1: the earlier observed long-window reset wins, even over more
    /// headroom.
    #[test]
    fn the_earlier_reset_wins_over_more_headroom() {
        let soon_but_fuller = with_plan(
            "zzz",
            reading(
                Some(long_window(600, Duration::hours(2))),
                None,
                Duration::minutes(1),
            ),
        );
        let later_but_emptier = with_plan(
            "aaa",
            reading(
                Some(long_window(100, Duration::hours(50))),
                None,
                Duration::minutes(1),
            ),
        );
        let dec = pick(&[later_but_emptier, soon_but_fuller]);
        assert_eq!(dec.chosen.adapter, "zzz");
        let ranks: Vec<_> = dec
            .receipt
            .scores
            .iter()
            .map(|s| (s.candidate.clone(), s.plan.as_ref().unwrap().urgency_rank))
            .collect();
        assert_eq!(
            ranks,
            vec![
                ("zzz/model".to_string(), Some(0)),
                ("aaa/model".to_string(), Some(1))
            ]
        );
    }

    /// D4 key 2: equal resets fall to long-window headroom, descending.
    #[test]
    fn equal_resets_fall_to_headroom_then_to_the_v1_total() {
        let emptier = with_plan(
            "aaa",
            reading(
                Some(long_window(700, Duration::hours(2))),
                None,
                Duration::minutes(1),
            ),
        );
        let fuller = with_plan(
            "zzz",
            reading(
                Some(long_window(200, Duration::hours(2))),
                None,
                Duration::minutes(1),
            ),
        );
        assert_eq!(pick(&[emptier, fuller.clone()]).chosen.adapter, "zzz");

        // Equal resets and equal headroom: the v1 additive total decides.
        let mut better_quality = with_plan("zzz", fuller.plan.clone());
        better_quality.calibration = fresh_calib(950);
        let twin = with_plan("aaa", fuller.plan.clone());
        assert_eq!(pick(&[twin, better_quality]).chosen.adapter, "zzz");
    }

    #[test]
    fn a_seat_without_a_usable_reading_sorts_after_every_seat_with_one() {
        let usable_late = with_plan(
            "zzz",
            reading(
                Some(long_window(900, Duration::days(6))),
                None,
                Duration::minutes(1),
            ),
        );
        let no_reading = candidate("aaa", Some("model"));
        assert_eq!(pick(&[no_reading, usable_late]).chosen.adapter, "zzz");
    }

    /// Without any plan observation, keys 1 and 2 tie and the order is v1's.
    #[test]
    fn inputs_without_plan_observations_order_exactly_as_v1() {
        let mut strong = candidate("zzz", Some("model"));
        strong.calibration = fresh_calib(950);
        let weak = candidate("aaa", Some("model"));
        let dec = pick(&[weak.clone(), strong.clone()]);
        assert_eq!(dec.chosen.adapter, "zzz", "quality still decides");
        assert!(dec.receipt.scores.iter().all(|s| s.plan.is_none()));
        assert_eq!(dec.receipt.score_version, 2);

        let tie = pick(&[candidate("zzz", None), candidate("aaa", None)]);
        assert_eq!(tie.chosen.adapter, "aaa", "adapter ascending breaks ties");
    }

    /// A receipt recorded under `SCORE_VERSION = 1` carries none of the v2
    /// fields. It deserialises, verifies against its own seal, and
    /// re-serialises to the same document, so replay re-emits it unchanged.
    #[test]
    fn a_recorded_v1_receipt_replays_unchanged() {
        let mut doc = serde_json::json!({
            "schema_version": 1,
            "score_version": 1,
            "subject": "task-1",
            "revision": "rev-1",
            "attempt": 1,
            "supersedes": null,
            "policy_digest": "policy:default",
            "criticality": "routine",
            "criticality_actors": ["operator"],
            "decided_at": "2026-07-12T12:00:00Z",
            "candidates_considered": ["claude/claude-opus-4-8"],
            "rejects": [],
            "scores": [{
                "candidate": "claude/claude-opus-4-8",
                "version": 1,
                "quality_term": 8000,
                "headroom_term": 50,
                "availability_term": 2700,
                "cost_term": -200,
                "stale_penalty": 0,
                "total": 10550
            }],
            "chosen": {
                "adapter": "claude",
                "model": "claude-opus-4-8",
                "effort": null
            },
            "receipt_hash": ""
        });
        doc["receipt_hash"] = serde_json::Value::String(hash_canonical(&doc));

        let receipt: RoutingReceipt = serde_json::from_value(doc.clone()).unwrap();
        assert!(receipt.verify_hash(), "the v1 seal still verifies");
        assert_eq!(receipt.score_version, 1);
        assert_eq!(serde_json::to_value(&receipt).unwrap(), doc);
    }

    #[test]
    fn a_recorded_v1_candidate_deserialises_with_neutral_plan_fields() {
        let seat = candidate("claude", Some("claude-opus-4-8"));
        let mut doc = serde_json::to_value(&seat).unwrap();
        for key in ["plan", "billing", "in_declared_seat_set"] {
            doc.as_object_mut().unwrap().remove(key);
        }
        let back: SorCandidate = serde_json::from_value(doc).unwrap();
        assert_eq!(back, seat);
    }

    /// D5: the sealed receipt keeps source, status, ranks and the rejection,
    /// never a raw plan quantity.
    #[test]
    fn the_receipt_holds_ranks_and_no_raw_plan_term() {
        let soon = with_plan(
            "zzz",
            reading(
                Some(long_window(437, Duration::minutes(137))),
                Some(window(311, Duration::minutes(41), Duration::hours(5))),
                Duration::minutes(1),
            ),
        );
        let exhausted = with_plan(
            "bbb",
            reading(
                Some(long_window(1_000, Duration::hours(9))),
                None,
                Duration::minutes(1),
            ),
        );
        let dec = pick(&[soon.clone(), exhausted]);
        let wire = serde_json::to_string(&dec.receipt).unwrap();

        let resets_at = soon.plan.value.as_ref().unwrap().long.as_ref().unwrap().resets_at;
        let resets_wire = serde_json::to_string(&resets_at).unwrap();
        for forbidden in [
            resets_wire.trim_matches('"'),
            "used_permille",
            "window_secs",
            "resets_at",
            "credits_present",
            "limit_reached",
        ] {
            assert!(
                !wire.contains(forbidden),
                "receipt leaks `{forbidden}`: {wire}"
            );
        }

        let record = dec.receipt.scores[0].plan.as_ref().unwrap();
        assert_eq!(record.source, ObservationSource::WorkerSample);
        assert_eq!(record.status, ObservationStatus::Fresh);
        assert_eq!(record.urgency_rank, Some(0));
        assert_eq!(record.headroom_rank, Some(0));
        assert_eq!(dec.receipt.rejects.len(), 1);
        assert_eq!(dec.receipt.rejects[0].reason, RejectReason::PlanWindowExhausted);
        assert!(dec.receipt.verify_hash());
    }

    #[test]
    fn a_plan_observation_carries_no_plain_digest() {
        let obs = reading(
            Some(long_window(437, Duration::hours(2))),
            None,
            Duration::minutes(1),
        );
        assert!(obs.hash.is_empty(), "a plain hash over a plan term is reversible");
        assert_eq!(obs.source, ObservationSource::WorkerSample);
    }
}
