//! The hillclimb's pure core (adapted from conveyor `crates/domain/src/eval/climb.rs` and
//! `crates/domain/src/benchmark/mcnemar.rs`).
//!
//! A climb is a sequence of `eval_run` variants over **one** eval version, and this module is the machine that
//! decides what each round meant. Nothing here performs IO: the store writes what these functions resolved, and
//! the climb routes are the only caller.
//!
//! Four decisions live here and nowhere else:
//! - **Keep or revert** — [`keep_or_revert`]. The headline is the held-out number and the train split is the
//!   corroboration, never the other way round. A change that lifts train and leaves test flat is reverted.
//! - **When to stop** — [`stopping_reached`]. A plateau is `plateau_k` consecutive flat rounds, `k >= 3` because
//!   two flat rounds is still noise.
//! - **When content has stopped working** — [`triage_required`] / [`content_round_refused`]. After two flat rounds
//!   the next round must categorise the failure over exactly five buckets; after three flat rounds a content
//!   round is refused. A categorisation round counts toward the flat streak (never resets it).
//! - **What is comparable** — [`comparable`]. Two runs from different versions, grader sets or splits did not
//!   measure the same thing.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::split::means_within_noise;

/// The metric name that turns a climb into a cost hillclimb.
pub const COST_TARGET: &str = "cost_usd";

/// The cost walk's lever order (agent platform knobs): a round must be fought at the current lever, and only a
/// kept round advances it.
pub const LEVERS: [&str; 5] = [
    "model_choice",
    "prompt_audit",
    "retrieval_effort",
    "instruction_climb",
    "joint_confirm",
];

/// How many consecutive flat rounds are allowed before a round must categorise.
pub const FLAT_ROUNDS_BEFORE_TRIAGE: i32 = 2;
/// How many consecutive flat rounds make a further content round a refusal.
pub const FLAT_ROUNDS_BEFORE_REFUSAL: i32 = 3;

/// Why a climb value was refused. Vocabulary problems, never legality of a stored row.
#[derive(Clone, Debug, thiserror::Error, PartialEq)]
pub enum ClimbError {
    /// A field is not in its documented vocabulary.
    #[error("unknown {what} {value:?}")]
    Vocabulary {
        /// The field or vocabulary that refused the value.
        what: &'static str,
        /// The refused spelling.
        value: String,
    },
    /// The `goal` document is not a well-formed goal.
    #[error("goal: {0}")]
    Goal(String),
    /// The pre-registered prediction is not usable.
    #[error("prediction: {0}")]
    Prediction(String),
    /// A categorisation round's bucket report is not usable.
    #[error("buckets: {0}")]
    Buckets(String),
    /// `delta` is not a positive finite number.
    #[error("delta must be a positive finite number")]
    Delta,
}

/// Which way a goal improves.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Direction {
    /// A larger number is better (accuracy, pass rate).
    Higher,
    /// A smaller number is better (cost, latency).
    Lower,
}

impl Direction {
    /// Parse the column and wire spelling.
    pub fn parse(raw: &str) -> Result<Self, ClimbError> {
        match raw {
            "higher" => Ok(Direction::Higher),
            "lower" => Ok(Direction::Lower),
            other => Err(ClimbError::Vocabulary {
                what: "direction",
                value: other.to_owned(),
            }),
        }
    }

    /// The column spelling.
    pub fn as_str(self) -> &'static str {
        match self {
            Direction::Higher => "higher",
            Direction::Lower => "lower",
        }
    }

    /// How `after` compares with `before`, as an improvement: `Up` is better, whatever the sign.
    ///
    /// `delta` is the climb's noise-band width, so a movement smaller than it is `Flat`. The band's edge is
    /// **inclusive** ("moved by at least `delta`"), with a relative tolerance because `0.55 - 0.60` is
    /// `-0.04999999999999993` in f64: without it a movement of exactly one delta lands one ulp inside the band and
    /// reads as a tie, silently turning a real improvement into a `no_change` revert.
    pub fn movement(self, before: f64, after: f64, delta: f64) -> Movement {
        let signed = match self {
            Direction::Higher => after - before,
            Direction::Lower => before - after,
        };
        let d = delta.abs();
        // An upward move of exactly `delta` counts as Up (relative tolerance 1e-9); a regression must clear
        // `delta` within a tight tolerance (1e-15) so a value one ulp short at the boundary stays Flat.
        if signed >= d - d * 1e-9 {
            Movement::Up
        } else if signed <= -(d - d * 1e-15) {
            Movement::Down
        } else {
            Movement::Flat
        }
    }
}

/// One signal's direction of travel between two rounds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Movement {
    /// Improved by at least the climb's `delta`.
    Up,
    /// Moved by less than `delta` in either direction.
    Flat,
    /// Worsened by at least `delta`.
    Down,
}

/// A guardrail for a cost walk: a quality metric that must not fall below `min`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Hold {
    /// The `eval_metric.key` being protected.
    pub metric: String,
    /// The floor it must stay at or above.
    pub min: f64,
}

/// What the climb is trying to move, and what must not move with it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Goal {
    /// The metric key being moved, or [`COST_TARGET`].
    pub target: String,
    /// Which way it improves.
    pub direction: Direction,
    /// Guardrails. Required (non-empty) when `target = cost_usd`.
    #[serde(default)]
    pub hold: Vec<Hold>,
    /// The cost walk's position in [`LEVERS`]; always `0` for a quality goal.
    #[serde(default)]
    pub lever: usize,
}

impl Goal {
    /// Parse and validate a goal document from the wire.
    pub fn parse(value: &serde_json::Value) -> Result<Self, ClimbError> {
        let object = value
            .as_object()
            .ok_or_else(|| ClimbError::Goal("`goal` must be an object".to_owned()))?;
        let target = object
            .get("target")
            .and_then(|value| value.as_str())
            .map(str::trim)
            .filter(|target| !target.is_empty())
            .ok_or_else(|| ClimbError::Goal("`goal.target` is required".to_owned()))?
            .to_owned();
        let direction = object
            .get("direction")
            .and_then(|value| value.as_str())
            .map(Direction::parse)
            .transpose()?
            .ok_or_else(|| {
                ClimbError::Prediction("`prediction.direction` is required".to_owned())
            })?;

        let mut hold = Vec::new();
        if let Some(entries) = object.get("hold") {
            let entries = entries
                .as_array()
                .ok_or_else(|| ClimbError::Goal("`goal.hold` must be an array".to_owned()))?;
            for entry in entries {
                let metric = entry
                    .get("metric")
                    .and_then(|value| value.as_str())
                    .map(str::trim)
                    .filter(|metric| !metric.is_empty())
                    .ok_or_else(|| ClimbError::Goal("every hold needs a `metric`".to_owned()))?;
                let min = entry
                    .get("min")
                    .and_then(|value| value.as_f64())
                    .ok_or_else(|| {
                        ClimbError::Goal("every hold needs a numeric `min`".to_owned())
                    })?;
                if !min.is_finite() {
                    return Err(ClimbError::Goal("a hold's `min` must be finite".to_owned()));
                }
                hold.push(Hold {
                    metric: metric.to_owned(),
                    min,
                });
            }
        }

        let lever = object
            .get("lever")
            .and_then(|value| value.as_u64())
            .map(|value| value as usize)
            .unwrap_or(0);
        if lever >= LEVERS.len() {
            return Err(ClimbError::Goal(format!(
                "`goal.lever` must be 0..{}",
                LEVERS.len()
            )));
        }

        let goal = Goal {
            target,
            direction,
            hold,
            lever,
        };
        goal.validate()?;
        Ok(goal)
    }

    /// The rules that do not depend on a caller: a cost walk carries at least one guardrail, and a quality goal
    /// never pretends to be at a lever.
    pub fn validate(&self) -> Result<(), ClimbError> {
        if self.is_cost() {
            if self.hold.is_empty() {
                return Err(ClimbError::Goal(
                    "a `cost_usd` climb needs at least one quality `hold` — a cost search with no \
                     guardrail is a race to the cheapest wrong answer"
                        .to_owned(),
                ));
            }
            if self.direction != Direction::Lower {
                return Err(ClimbError::Goal(
                    "a `cost_usd` climb always improves downward".to_owned(),
                ));
            }
        } else if self.lever != 0 {
            return Err(ClimbError::Goal(
                "`goal.lever` is the cost walk's position and is unused by a quality goal"
                    .to_owned(),
            ));
        } else if self.hold.iter().any(|hold| hold.metric == self.target) {
            return Err(ClimbError::Goal(format!(
                "`{}` cannot be both the target and its own guardrail",
                self.target
            )));
        }
        Ok(())
    }

    /// True when this is a `cost_usd` climb.
    pub fn is_cost(&self) -> bool {
        self.target == COST_TARGET
    }

    /// The lever a round must be fought at, when this is a cost walk.
    pub fn current_lever(&self) -> Option<&'static str> {
        if self.is_cost() {
            LEVERS.get(self.lever).copied()
        } else {
            None
        }
    }

    /// Whether `named` is the lever the walk is currently standing on. Skipping a lever is refused.
    pub fn lever_allows(&self, named: Option<&str>) -> bool {
        match (self.current_lever(), named) {
            (None, _) => true,
            (Some(current), Some(named)) => named == current,
            (Some(_), None) => false,
        }
    }

    /// Advance the staircase after a kept round. A reverted round stays where it is.
    pub fn advance_lever(&mut self) {
        if self.is_cost() && self.lever + 1 < LEVERS.len() {
            self.lever += 1;
        }
    }
}

/// A round's pre-registered prediction. Registering it before the run is what makes the round a test of a claim
/// rather than a story told afterwards.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Prediction {
    /// The metric this round claims to move. Must be the climb's target.
    pub metric: String,
    /// Which way it claims to move it.
    pub direction: Direction,
    /// The predicted range of the gain, `[low, high]` in the metric's own units (gain magnitudes).
    pub interval: [f64; 2],
    /// What observation would prove the prediction wrong.
    pub falsifier: String,
}

impl Prediction {
    /// Parse and validate a prediction from the wire.
    pub fn parse(value: &serde_json::Value) -> Result<Self, ClimbError> {
        let object = value
            .as_object()
            .ok_or_else(|| ClimbError::Prediction("`prediction` must be an object".to_owned()))?;
        let metric = object
            .get("metric")
            .and_then(|value| value.as_str())
            .map(str::trim)
            .filter(|metric| !metric.is_empty())
            .ok_or_else(|| ClimbError::Prediction("`prediction.metric` is required".to_owned()))?;
        let direction = object
            .get("direction")
            .and_then(|value| value.as_str())
            .map(Direction::parse)
            .transpose()?
            .ok_or_else(|| {
                ClimbError::Prediction("`prediction.direction` is required".to_owned())
            })?;
        let interval = object
            .get("interval")
            .and_then(|value| value.as_array())
            .filter(|values| values.len() == 2)
            .and_then(|values| Some([values[0].as_f64()?, values[1].as_f64()?]))
            .ok_or_else(|| {
                ClimbError::Prediction(
                    "`prediction.interval` must be `[low, high]`, two numbers".to_owned(),
                )
            })?;
        if !interval[0].is_finite() || !interval[1].is_finite() || interval[0] > interval[1] {
            return Err(ClimbError::Prediction(
                "`prediction.interval` must be `[low, high]` with low <= high".to_owned(),
            ));
        }
        if interval[0] < 0.0 {
            return Err(ClimbError::Prediction(
                "`prediction.interval` is a pair of gain MAGNITUDES in the improving direction; \
                 express a `lower` metric's expected fall as a positive number, not a negative one"
                    .to_owned(),
            ));
        }
        let falsifier = object
            .get("falsifier")
            .and_then(|value| value.as_str())
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .ok_or_else(|| {
                ClimbError::Prediction("`prediction.falsifier` is required".to_owned())
            })?;
        Ok(Prediction {
            metric: metric.to_owned(),
            direction,
            interval,
            falsifier: falsifier.to_owned(),
        })
    }

    /// The best case the change claims — the upper end of the predicted gain. If even the best case sits inside
    /// the noise floor the keep/revert decision is a coin flip.
    pub fn best_case(&self) -> f64 {
        self.interval[1]
    }
}

/// One settled round's numbers, all computed in Rust from the run's result rows.
#[derive(Clone, Debug, PartialEq)]
pub struct RoundOutcome {
    /// The climb round this came from (`eval_run.round`).
    pub round: i32,
    /// Mean score over the `train` split.
    pub train: f64,
    /// Mean score over the `test` split — the headline.
    pub test: f64,
    /// Mean cost per case in the version's unit, for a cost walk.
    pub cost_cents: Option<f64>,
    /// How many results each mean is over.
    pub n_train: usize,
    /// How many results the test mean is over.
    pub n_test: usize,
    /// The guardrails' readings.
    pub holds: Vec<HoldReading>,
}

/// One guardrail's value on one run.
#[derive(Clone, Debug, PartialEq)]
pub struct HoldReading {
    /// The metric key.
    pub metric: String,
    /// Its mean on this run.
    pub value: f64,
    /// The floor it must stay at or above.
    pub min: f64,
}

impl HoldReading {
    /// Whether the guardrail still holds.
    pub fn satisfied(&self) -> bool {
        self.value >= self.min
    }
}

/// What the machine decided about a round.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decision {
    /// Keep the change: the next round builds on it.
    Keep,
    /// Revert the change: the next round starts from the last kept run.
    Revert(RevertReason),
}

impl Decision {
    /// The `eval_run.summary.decision` spelling.
    pub fn as_str(self) -> &'static str {
        match self {
            Decision::Keep => "keep",
            Decision::Revert(_) => "revert",
        }
    }

    /// Whether this round was flat — the plateau and stall counters both read it.
    pub fn is_flat(self) -> bool {
        matches!(
            self,
            Decision::Revert(RevertReason::HeldOutFlat | RevertReason::NoChange)
        )
    }
}

/// Why a round was reverted. The reason is recorded on the run, because "reverted" with no reason is
/// indistinguishable from a bug.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RevertReason {
    /// Train moved, the held-out split did not: the change did not transfer.
    HeldOutFlat,
    /// A single round's pattern with no predecessor: the one-off rule.
    OneOff,
    /// Nothing moved at all.
    NoChange,
    /// The trained split got worse.
    TrainDown,
    /// A cost walk broke one of its quality guardrails.
    HoldBroken,
    /// A cost walk did not move cost by the required delta.
    CostNotCleared,
    /// The run's cost ceiling stopped the round before every slot ran: its numbers cover part of the instrument.
    CeilingReached,
}

impl RevertReason {
    /// The `eval_run.summary.reason` spelling.
    pub fn as_str(self) -> &'static str {
        match self {
            RevertReason::HeldOutFlat => "held_out_flat",
            RevertReason::OneOff => "one_off",
            RevertReason::NoChange => "no_change",
            RevertReason::TrainDown => "train_down",
            RevertReason::HoldBroken => "hold_broken",
            RevertReason::CostNotCleared => "cost_not_cleared",
            RevertReason::CeilingReached => "cost_ceiling_reached",
        }
    }
}

/// The **previous** round's movement, as it was decided. Its one consumer is the one-off rule:
/// `train down / held-out up` is kept only when it repeats.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PriorPattern {
    /// How the previous round's train mean moved against its own base.
    pub train: Movement,
    /// How the previous round's held-out mean moved against its own base.
    pub test: Movement,
    /// Whether that round was kept.
    pub kept: bool,
}

/// **The keep/revert rule.** `base` is the run the candidate was measured against — the previous round, or the
/// baseline for round 1 — and `current` is the candidate.
///
/// `base_spend` and `current_spend` are the rounds' ledger spend — subject, judge and billed failed calls. A cost
/// goal decides on them; the result rows' copied cost is not the signal.
///
/// `prior` is the previous round's recorded pattern, which exists for one rule only: `train down / held-out up`
/// is kept **only if it repeats**, because that pattern is also exactly what an overfitted change looks like
/// when the split is small.
pub fn keep_or_revert(
    goal: &Goal,
    base: &RoundOutcome,
    current: &RoundOutcome,
    base_spend: f64,
    current_spend: f64,
    prior: Option<PriorPattern>,
    delta: f64,
) -> Decision {
    if delta <= 0.0 || !delta.is_finite() {
        return Decision::Revert(RevertReason::NoChange);
    }

    // A guardrail is checked before any gain can be claimed: a cost walk that broke quality has nothing to keep.
    if goal.is_cost() && current.holds.iter().any(|hold| !hold.satisfied()) {
        return Decision::Revert(RevertReason::HoldBroken);
    }

    // A cost walk keeps on one signal — cost fell by at least `delta` — after the guardrail check above.
    if goal.is_cost() {
        return if Direction::Lower.movement(base_spend, current_spend, delta) == Movement::Up {
            Decision::Keep
        } else {
            Decision::Revert(RevertReason::CostNotCleared)
        };
    }

    let train_move = goal.direction.movement(base.train, current.train, delta);
    let test_move = goal.direction.movement(base.test, current.test, delta);

    let repeats = prior.is_some_and(|prior: PriorPattern| {
        prior.kept && prior.train == Movement::Down && prior.test == Movement::Up
    });

    match (train_move, test_move) {
        // Progress on both signals is the only unambiguous keep.
        (Movement::Up, Movement::Up) => Decision::Keep,
        // Train moved, held out did not: the change fitted the visible set.
        (Movement::Up, Movement::Flat) => Decision::Revert(RevertReason::HeldOutFlat),
        (Movement::Up, Movement::Down) => Decision::Revert(RevertReason::TrainDown),
        // The pattern that needs a second witness.
        (Movement::Down, Movement::Up) => {
            if repeats {
                Decision::Keep
            } else {
                Decision::Revert(RevertReason::OneOff)
            }
        }
        (Movement::Flat, Movement::Up) => {
            if repeats {
                Decision::Keep
            } else {
                Decision::Revert(RevertReason::OneOff)
            }
        }
        (Movement::Down, _) => Decision::Revert(RevertReason::TrainDown),
        (_, Movement::Down) => Decision::Revert(RevertReason::TrainDown),
        (Movement::Flat, Movement::Flat) => Decision::Revert(RevertReason::NoChange),
    }
}

/// Which stopping condition the climb declared.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stopping {
    /// `plateau_k` consecutive flat rounds.
    Plateau {
        /// How many flat rounds end it (>= 3).
        k: i32,
    },
    /// A fixed number of rounds.
    Rounds {
        /// The maximum.
        max_rounds: i32,
    },
    /// Only the stop action ends it.
    Manual,
}

impl Stopping {
    /// Parse the column's vocabulary.
    pub fn parse(
        stopping: &str,
        plateau_k: i32,
        max_rounds: Option<i32>,
    ) -> Result<Self, ClimbError> {
        match stopping {
            "plateau" => {
                if plateau_k < 3 {
                    return Err(ClimbError::Vocabulary {
                        what: "plateau_k (two flat rounds is still noise)",
                        value: plateau_k.to_string(),
                    });
                }
                Ok(Stopping::Plateau { k: plateau_k })
            }
            "rounds" => {
                let max_rounds = max_rounds.ok_or_else(|| ClimbError::Vocabulary {
                    what: "max_rounds (required when stopping = rounds)",
                    value: "null".to_owned(),
                })?;
                if max_rounds < 1 {
                    return Err(ClimbError::Vocabulary {
                        what: "max_rounds",
                        value: max_rounds.to_string(),
                    });
                }
                Ok(Stopping::Rounds { max_rounds })
            }
            "manual" => Ok(Stopping::Manual),
            other => Err(ClimbError::Vocabulary {
                what: "stopping",
                value: other.to_owned(),
            }),
        }
    }
}

/// Why a climb stopped on its own.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StopReason {
    /// `plateau_k` consecutive flat rounds.
    Plateau,
    /// The declared round count is exhausted.
    RoundsExhausted,
}

impl StopReason {
    /// The machine code an operator greps.
    pub fn as_str(self) -> &'static str {
        match self {
            StopReason::Plateau => "plateau",
            StopReason::RoundsExhausted => "rounds_exhausted",
        }
    }
}

/// Whether the climb's own stopping condition has been met.
///
/// `flat_streak` counts the settled rounds the machine called flat, most recent first; a categorisation round
/// **counts toward** the streak (it moved the diagnosis, not the number).
pub fn stopping_reached(
    stopping: Stopping,
    rounds_run: i32,
    flat_streak: i32,
) -> Option<StopReason> {
    match stopping {
        Stopping::Plateau { k } => (flat_streak >= k).then_some(StopReason::Plateau),
        Stopping::Rounds { max_rounds } => {
            (rounds_run >= max_rounds).then_some(StopReason::RoundsExhausted)
        }
        Stopping::Manual => None,
    }
}

/// One row of a categorisation round: a bucket, how many failures it explains, and one line of why.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BucketCount {
    /// The bucket.
    pub bucket: Bucket,
    /// How many of the observed failures it covers.
    pub count: u32,
    /// One line naming the evidence.
    pub line: String,
}

/// The stall-triage vocabulary. Exactly these five: a categorisation round that invents a sixth has not
/// diagnosed anything.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Bucket {
    /// The answer is not in the material the flow was given.
    ArtifactGap,
    /// The grader is wrong, so the number is not the model's.
    GraderDisagreement,
    /// The harness — serving, timeouts, a mismatch — loses the case.
    Harness,
    /// The flow's shape prevents it: a missing step, a dead branch.
    Structural,
    /// The cases disagree with themselves.
    Variance,
}

impl Bucket {
    /// The wire and `change_md` spelling.
    pub fn as_str(self) -> &'static str {
        match self {
            Bucket::ArtifactGap => "artifact_gap",
            Bucket::GraderDisagreement => "grader_disagreement",
            Bucket::Harness => "harness",
            Bucket::Structural => "structural",
            Bucket::Variance => "variance",
        }
    }

    /// Parse the bucket vocabulary.
    pub fn parse(raw: &str) -> Result<Self, ClimbError> {
        match raw {
            "artifact_gap" => Ok(Bucket::ArtifactGap),
            "grader_disagreement" => Ok(Bucket::GraderDisagreement),
            "harness" => Ok(Bucket::Harness),
            "structural" => Ok(Bucket::Structural),
            "variance" => Ok(Bucket::Variance),
            other => Err(ClimbError::Vocabulary {
                what: "bucket",
                value: other.to_owned(),
            }),
        }
    }
}

/// A categorisation round's payload.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BucketReport {
    /// One entry per bucket the operator could name. At least one.
    pub buckets: Vec<BucketCount>,
}

impl BucketReport {
    /// Parse and validate a bucket report.
    pub fn parse(value: &serde_json::Value) -> Result<Self, ClimbError> {
        let entries = value
            .as_array()
            .ok_or_else(|| ClimbError::Buckets("`buckets` must be an array".to_owned()))?;
        if entries.is_empty() {
            return Err(ClimbError::Buckets(
                "a categorisation round names at least one bucket".to_owned(),
            ));
        }
        let mut buckets = Vec::with_capacity(entries.len());
        for entry in entries {
            let bucket = entry
                .get("bucket")
                .and_then(|value| value.as_str())
                .map(Bucket::parse)
                .transpose()?
                .ok_or_else(|| ClimbError::Buckets("every entry needs a `bucket`".to_owned()))?;
            let count = entry
                .get("count")
                .and_then(|value| value.as_u64())
                .ok_or_else(|| ClimbError::Buckets("every entry needs a `count`".to_owned()))?;
            let line = entry
                .get("line")
                .and_then(|value| value.as_str())
                .map(str::trim)
                .filter(|line| !line.is_empty())
                .ok_or_else(|| {
                    ClimbError::Buckets("every entry needs a one-line `line`".to_owned())
                })?;
            buckets.push(BucketCount {
                bucket,
                count: u32::try_from(count).map_err(|_| {
                    ClimbError::Buckets("a bucket's `count` is out of range".to_owned())
                })?,
                line: line.to_owned(),
            });
        }
        if buckets.iter().all(|bucket| bucket.count == 0) {
            return Err(ClimbError::Buckets(
                "a categorisation round that counts nothing has not categorised anything"
                    .to_owned(),
            ));
        }
        Ok(BucketReport { buckets })
    }

    /// The report as the markdown that replaces a diff in `change_md`.
    pub fn to_markdown(&self) -> String {
        let mut out = String::from("## Stall triage\n\n| bucket | count | why |\n|---|---|---|\n");
        for entry in &self.buckets {
            out.push_str(&format!(
                "| `{}` | {} | {} |\n",
                entry.bucket.as_str(),
                entry.count,
                entry.line.replace('|', "\\|")
            ));
        }
        out
    }
}

/// Whether the next round must categorise rather than change content.
pub fn triage_required(flat_streak: i32) -> bool {
    flat_streak >= FLAT_ROUNDS_BEFORE_TRIAGE
}

/// Whether a content round is refused outright — the fourth against the same wall.
///
/// The count is the number of consecutive flat rounds already settled: three flat rounds mean the round now being
/// proposed would be the fourth content round, and it is refused.
pub fn content_round_refused(flat_streak: i32) -> bool {
    flat_streak >= FLAT_ROUNDS_BEFORE_REFUSAL
}

/// The noise floor a `delta` must sit above, from the held-out sample's own size.
///
/// Delegates to [`means_within_noise`]: the half-width is `1/sqrt(n·reps)`, the standard error of a proportion at
/// `p = 0.5` before any baseline exists.
pub fn noise_floor(test_cases: usize, reps: u32) -> f64 {
    means_within_noise(0.0, 0.0, test_cases, reps).1
}

/// Whether a `delta` is measurable at this sample size. `Err(floor)` carries the number to say out loud.
pub fn delta_above_floor(delta: f64, test_cases: usize, reps: u32) -> Result<(), f64> {
    let floor = noise_floor(test_cases, reps);
    if !delta.is_finite() || delta <= 0.0 || delta < floor {
        Err(floor)
    } else {
        Ok(())
    }
}

/// A run's measurement identity, for the comparability refusal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RunSignature {
    /// The frozen instrument.
    pub version_id: Uuid,
    /// The instrument digest as the run recorded it.
    pub digest: String,
    /// The version's locked split hash.
    pub split_sha256: Option<String>,
}

/// Why two runs cannot be compared.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NotComparable {
    /// Different instrument versions: scores from before and after an edit are two scales.
    Version,
    /// Same version, different graders: the number changed meaning without the cases moving.
    Graders,
    /// Different splits: the held-out halves are different questions.
    Split,
}

impl NotComparable {
    /// The machine code and the sentence a caller can act on.
    pub fn as_str(self) -> &'static str {
        match self {
            NotComparable::Version => "version",
            NotComparable::Graders => "graders",
            NotComparable::Split => "split",
        }
    }
}

/// **The refusal, before any counting.** Two runs measure the same thing only when the frozen instrument, the
/// graders and the split all agree.
pub fn comparable(a: &RunSignature, b: &RunSignature) -> Result<(), NotComparable> {
    if a.version_id != b.version_id {
        return Err(NotComparable::Version);
    }
    if a.digest != b.digest {
        return Err(NotComparable::Graders);
    }
    if a.split_sha256 != b.split_sha256 {
        return Err(NotComparable::Split);
    }
    Ok(())
}

/// Whether a case counts as resolved at `threshold`.
pub fn resolved(score: f64, threshold: f64) -> bool {
    score >= threshold
}

/// A paired delta and its interval: `delta ± z · sd / sqrt(n)` over the per-case differences.
///
/// This is the climb's own arithmetic, not the test: significance is McNemar's ([`pair_maps`]) and the two must
/// not be confused for each other. A zero `n` has no interval at all, so the caller gets `(0.0, 0.0, 0.0)`.
pub fn paired_delta_ci(differences: &[f64], z: f64) -> (f64, f64, f64) {
    let n = differences.len();
    if n == 0 {
        return (0.0, 0.0, 0.0);
    }
    let mean = differences.iter().sum::<f64>() / n as f64;
    if n == 1 {
        return (mean, mean, mean);
    }
    let variance = differences
        .iter()
        .map(|difference| (difference - mean) * (difference - mean))
        .sum::<f64>()
        / (n as f64 - 1.0);
    let standard_error = (variance / n as f64).sqrt();
    (mean, mean - z * standard_error, mean + z * standard_error)
}

/// The 2×2 table and the pair bookkeeping of a paired comparison.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PairedCounts {
    /// Instances both runs resolved.
    pub both: usize,
    /// Instances neither run resolved.
    pub neither: usize,
    /// Resolved by `a` only.
    pub a_only: usize,
    /// Resolved by `b` only.
    pub b_only: usize,
    /// Instances present in both verdict maps (`both + neither + a_only + b_only`).
    pub paired: usize,
    /// Instances graded in exactly one arm and therefore excluded from the pairing.
    pub missing_in_one: usize,
}

/// The paired comparison's result.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct McNemar {
    pub counts: PairedCounts,
    pub p_value: f64,
    /// No discordant pair: the arms agree on every instance, so no test is performed (`p = 1`).
    pub identical: bool,
}

/// Exact two-sided McNemar over the intersection of two `case id → resolved` maps:
/// `p = min(1, 2 · Σ_{i=0..min(a_only, b_only)} C(n, i) / 2^n), n = a_only + b_only`.
/// Instances graded in only one arm are counted in `missing_in_one` and never silently dropped.
pub fn pair_maps(a: &BTreeMap<String, bool>, b: &BTreeMap<String, bool>) -> McNemar {
    let paired: Vec<(&String, bool, bool)> = a
        .iter()
        .filter_map(|(id, a_resolved)| b.get(id).map(|b_resolved| (id, *a_resolved, *b_resolved)))
        .collect();
    let both = paired.iter().filter(|(_, x, y)| *x && *y).count();
    let neither = paired.iter().filter(|(_, x, y)| !*x && !*y).count();
    let a_only = paired.iter().filter(|(_, x, y)| *x && !*y).count();
    let b_only = paired.iter().filter(|(_, x, y)| !*x && *y).count();
    let missing_in_one = a.len() + b.len() - 2 * paired.len();
    let counts = PairedCounts {
        both,
        neither,
        a_only,
        b_only,
        paired: paired.len(),
        missing_in_one,
    };
    let n = a_only + b_only;
    if n == 0 {
        return McNemar {
            counts,
            p_value: 1.0,
            identical: true,
        };
    }
    McNemar {
        counts,
        p_value: exact_mcnemar(a_only, b_only),
        identical: false,
    }
}

/// The exact two-sided McNemar p over `a_only + b_only` discordant pairs.
pub fn exact_mcnemar(a_only: usize, b_only: usize) -> f64 {
    let n = a_only + b_only;
    if n == 0 {
        return 1.0;
    }
    let k = a_only.min(b_only);
    let tail: u128 = (0..=k).map(|i| binomial(n, i)).sum();
    if n < 128 {
        let denom = 1u128 << n;
        (2.0 * tail as f64 / denom as f64).min(1.0)
    } else {
        (2.0 * tail as f64 / 2f64.powi(n as i32)).min(1.0)
    }
}

/// `C(n, k)` in exact integer arithmetic. `k <= n` is the caller's invariant.
fn binomial(n: usize, k: usize) -> u128 {
    let k = k.min(n - k);
    let mut out: u128 = 1;
    for i in 0..k {
        out = out * (n - i) as u128 / (i + 1) as u128;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn goal(direction: Direction) -> Goal {
        Goal {
            target: "acc".into(),
            direction,
            hold: Vec::new(),
            lever: 0,
        }
    }

    fn outcome(train: f64, test: f64) -> RoundOutcome {
        RoundOutcome {
            round: 1,
            train,
            test,
            cost_cents: None,
            n_train: 10,
            n_test: 10,
            holds: Vec::new(),
        }
    }

    #[test]
    fn movement_band_is_inclusive_with_relative_tolerance() {
        let higher = Direction::Higher;
        assert_eq!(higher.movement(0.5, 0.6, 0.1), Movement::Up);
        assert_eq!(higher.movement(0.5, 0.59, 0.1), Movement::Flat);
        assert_eq!(higher.movement(0.5, 0.4, 0.1), Movement::Down);
        assert_eq!(
            higher.movement(0.60, 0.55, 0.05),
            Movement::Flat,
            "0.55 - 0.60 is one ulp inside the band; the tolerance keeps it Flat"
        );
        assert_eq!(
            higher.movement(0.55, 0.60, 0.05),
            Movement::Up,
            "exactly one delta upward is Up"
        );
        let lower = Direction::Lower;
        assert_eq!(lower.movement(0.6, 0.5, 0.1), Movement::Up);
        assert_eq!(lower.movement(0.5, 0.6, 0.1), Movement::Down);
    }

    #[test]
    fn keep_or_revert_table() {
        let g = goal(Direction::Higher);
        let base = outcome(0.5, 0.5);
        let d = 0.1;
        let cases = [
            ((0.6, 0.6), Decision::Keep),                              // (Up, Up)
            ((0.6, 0.5), Decision::Revert(RevertReason::HeldOutFlat)), // (Up, Flat)
            ((0.6, 0.4), Decision::Revert(RevertReason::TrainDown)),   // (Up, Down)
            ((0.4, 0.6), Decision::Revert(RevertReason::OneOff)),      // (Down, Up) no prior
            ((0.5, 0.6), Decision::Revert(RevertReason::OneOff)),      // (Flat, Up) no prior
            ((0.4, 0.5), Decision::Revert(RevertReason::TrainDown)),   // (Down, Flat)
            ((0.5, 0.4), Decision::Revert(RevertReason::TrainDown)),   // (Flat, Down)
            ((0.5, 0.5), Decision::Revert(RevertReason::NoChange)),    // (Flat, Flat)
        ];
        for ((train, test), expected) in cases {
            let got = keep_or_revert(&g, &base, &outcome(train, test), 0.0, 0.0, None, d);
            assert_eq!(got, expected, "train {train} test {test}");
        }
        assert!(Decision::Revert(RevertReason::HeldOutFlat).is_flat());
        assert!(Decision::Revert(RevertReason::NoChange).is_flat());
        assert!(!Decision::Revert(RevertReason::OneOff).is_flat());
        assert!(!Decision::Keep.is_flat());
    }

    #[test]
    fn the_one_off_rule_keeps_only_a_repeated_pattern() {
        let g = goal(Direction::Higher);
        let base = outcome(0.5, 0.5);
        let prior = PriorPattern {
            train: Movement::Down,
            test: Movement::Up,
            kept: true,
        };
        assert_eq!(
            keep_or_revert(&g, &base, &outcome(0.4, 0.6), 0.0, 0.0, Some(prior), 0.1),
            Decision::Keep,
            "(Down, Up) repeating a kept (Down, Up) is kept"
        );
        assert_eq!(
            keep_or_revert(&g, &base, &outcome(0.5, 0.6), 0.0, 0.0, Some(prior), 0.1),
            Decision::Keep,
            "(Flat, Up) repeating a kept (Down, Up) is kept"
        );
        let not_kept = PriorPattern {
            kept: false,
            ..prior
        };
        assert_eq!(
            keep_or_revert(&g, &base, &outcome(0.4, 0.6), 0.0, 0.0, Some(not_kept), 0.1),
            Decision::Revert(RevertReason::OneOff),
            "a prior round that was reverted is not a witness"
        );
        let other = PriorPattern {
            train: Movement::Up,
            test: Movement::Up,
            kept: true,
        };
        assert_eq!(
            keep_or_revert(&g, &base, &outcome(0.4, 0.6), 0.0, 0.0, Some(other), 0.1),
            Decision::Revert(RevertReason::OneOff)
        );
    }

    #[test]
    fn a_cost_climb_keeps_on_cheaper_spend_after_holds() {
        let g = Goal {
            target: COST_TARGET.into(),
            direction: Direction::Lower,
            hold: vec![Hold {
                metric: "acc".into(),
                min: 0.8,
            }],
            lever: 0,
        };
        let mut base = outcome(0.0, 0.0);
        base.holds = vec![HoldReading {
            metric: "acc".into(),
            value: 0.9,
            min: 0.8,
        }];
        let mut cheaper = base.clone();
        assert_eq!(
            keep_or_revert(&g, &base, &cheaper, 10.0, 5.0, None, 1.0),
            Decision::Keep
        );
        assert_eq!(
            keep_or_revert(&g, &base, &cheaper, 10.0, 9.5, None, 1.0),
            Decision::Revert(RevertReason::CostNotCleared)
        );
        cheaper.holds[0].value = 0.5;
        assert_eq!(
            keep_or_revert(&g, &base, &cheaper, 10.0, 5.0, None, 1.0),
            Decision::Revert(RevertReason::HoldBroken)
        );
        assert_eq!(
            keep_or_revert(&g, &base, &cheaper, 10.0, 5.0, None, 0.0),
            Decision::Revert(RevertReason::NoChange)
        );
    }

    #[test]
    fn goal_validation_rules() {
        let ok = Goal::parse(&json!({"target": "acc", "direction": "higher"})).expect("goal");
        assert_eq!(ok.lever, 0);
        assert!(ok.lever_allows(None) && ok.lever_allows(Some("anything")));

        assert!(Goal::parse(&json!({"direction": "higher"})).is_err());
        assert!(Goal::parse(&json!({"target": "acc", "direction": "sideways"})).is_err());
        assert!(
            Goal::parse(&json!({"target": "acc", "hold": [{"metric": "acc", "min": 0.5}]}))
                .is_err(),
            "a target cannot be its own guardrail"
        );
        assert!(
            Goal::parse(&json!({"target": COST_TARGET, "direction": "lower"})).is_err(),
            "a cost climb needs a hold"
        );
        assert!(
            Goal::parse(&json!({"target": COST_TARGET, "direction": "higher", "hold": [{"metric": "acc", "min": 0.5}]})).is_err()
        );
        let cost = Goal::parse(&json!({
            "target": COST_TARGET,
            "direction": "lower",
            "hold": [{"metric": "acc", "min": 0.5}]
        }))
        .expect("cost goal");
        assert_eq!(cost.current_lever(), Some(LEVERS[0]));
        assert!(cost.lever_allows(Some("model_choice")));
        assert!(!cost.lever_allows(Some("prompt_audit")));
        assert!(!cost.lever_allows(None));
        let mut advanced = cost.clone();
        advanced.advance_lever();
        assert_eq!(advanced.current_lever(), Some(LEVERS[1]));
    }

    #[test]
    fn prediction_requires_a_positive_gain_interval_and_a_falsifier() {
        let ok = Prediction::parse(&json!({
            "metric": "acc",
            "direction": "higher",
            "interval": [0.05, 0.2],
            "falsifier": "test delta below 0.05"
        }))
        .expect("prediction");
        assert_eq!(ok.best_case(), 0.2);
        for bad in [
            json!({"metric": "acc", "interval": [0.1, 0.2], "falsifier": "x"}),
            json!({"metric": "acc", "interval": [0.2, 0.1], "falsifier": "x"}),
            json!({"metric": "acc", "interval": [-0.1, 0.2], "falsifier": "x"}),
            json!({"metric": "acc", "interval": [0.1, 0.2]}),
            json!({"metric": "acc", "interval": [0.1], "falsifier": "x"}),
        ] {
            assert!(Prediction::parse(&bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn plateau_needs_k_at_least_three_and_counts_flat_rounds() {
        assert!(Stopping::parse("plateau", 2, None).is_err());
        let s = Stopping::parse("plateau", 3, None).expect("plateau");
        assert_eq!(stopping_reached(s, 0, 2), None);
        assert_eq!(stopping_reached(s, 3, 3), Some(StopReason::Plateau));
        assert_eq!(stopping_reached(s, 3, 2), None);
        let rounds = Stopping::parse("rounds", 3, Some(4)).expect("rounds");
        assert_eq!(stopping_reached(rounds, 3, 0), None);
        assert_eq!(
            stopping_reached(rounds, 4, 0),
            Some(StopReason::RoundsExhausted)
        );
        assert!(Stopping::parse("rounds", 3, None).is_err());
        assert_eq!(stopping_reached(Stopping::Manual, 100, 100), None);
    }

    #[test]
    fn triage_after_two_flat_rounds_and_refusal_after_three() {
        assert!(!triage_required(1));
        assert!(triage_required(2));
        assert!(!content_round_refused(2));
        assert!(
            content_round_refused(3),
            "the fourth content round is refused"
        );
        let report = BucketReport::parse(&json!([
            {"bucket": "grader_disagreement", "count": 3, "line": "rubric too strict on tone"},
            {"bucket": "variance", "count": 1, "line": "one flaky case"}
        ]))
        .expect("buckets");
        assert!(report.to_markdown().contains("grader_disagreement"));
        assert_eq!(
            Bucket::parse("bogus").unwrap_err().to_string(),
            "unknown bucket \"bogus\""
        );
        for bad in [
            json!([]),
            json!([{"bucket": "nope", "count": 1, "line": "x"}]),
            json!([{"bucket": "harness", "count": 0, "line": "x"}]),
            json!([{"bucket": "harness", "count": 1, "line": "  "}]),
            json!([{"bucket": "harness", "line": "x"}]),
        ] {
            assert!(BucketReport::parse(&bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn delta_must_sit_above_the_noise_floor() {
        // 16 test cases at 1 rep → floor 1/sqrt(16) = 0.25.
        assert!((noise_floor(16, 1) - 0.25).abs() < 1e-12);
        assert!(
            delta_above_floor(0.25, 16, 1).is_ok(),
            "exactly at the floor is measurable"
        );
        assert_eq!(delta_above_floor(0.2, 16, 1), Err(0.25));
        assert!(delta_above_floor(0.0, 16, 1).is_err());
        assert!(delta_above_floor(f64::NAN, 16, 1).is_err());
    }

    #[test]
    fn comparability_refuses_version_graders_and_split_mismatches() {
        let a = RunSignature {
            version_id: Uuid::from_u128(1),
            digest: "d1".into(),
            split_sha256: Some("s1".into()),
        };
        assert_eq!(comparable(&a, &a.clone()), Ok(()));
        let mut b = a.clone();
        b.version_id = Uuid::from_u128(2);
        assert_eq!(comparable(&a, &b), Err(NotComparable::Version));
        let mut b = a.clone();
        b.digest = "d2".into();
        assert_eq!(comparable(&a, &b), Err(NotComparable::Graders));
        let mut b = a.clone();
        b.split_sha256 = Some("s2".into());
        assert_eq!(comparable(&a, &b), Err(NotComparable::Split));
    }

    #[test]
    fn paired_delta_ci_over_differences() {
        assert_eq!(paired_delta_ci(&[], 1.96), (0.0, 0.0, 0.0));
        assert_eq!(paired_delta_ci(&[0.5], 1.96), (0.5, 0.5, 0.5));
        let (mean, low, high) = paired_delta_ci(&[-1.0, 0.0, 1.0], 1.96);
        assert!(mean.abs() < 1e-12);
        assert!(low < 0.0 && high > 0.0 && (low + high).abs() < 1e-12);
    }

    #[test]
    fn exact_mcnemar_matches_the_banked_vectors() {
        // 2 a-only, 7 b-only → p = 0.180 (conveyor report-arms vector).
        let p = exact_mcnemar(2, 7);
        assert!((p - 0.1797).abs() < 0.001, "p = {p}");
        // 2 vs 6 → p = 0.289.
        let p = exact_mcnemar(2, 6);
        assert!((p - 0.2891).abs() < 0.001, "p = {p}");
        assert_eq!(exact_mcnemar(0, 0), 1.0);
        // 5 vs 0: 2 * C(5,0)/2^5 = 2/32 = 0.0625.
        assert!((exact_mcnemar(5, 0) - 0.0625).abs() < 1e-12);
        // Symmetry.
        assert_eq!(exact_mcnemar(3, 9), exact_mcnemar(9, 3));
    }

    #[test]
    fn pair_maps_counts_the_2x2_table_and_missing_cases() {
        let mut a = BTreeMap::new();
        let mut b = BTreeMap::new();
        for i in 0..21 {
            a.insert(format!("both-{i}"), true);
            b.insert(format!("both-{i}"), true);
        }
        for i in 0..20 {
            a.insert(format!("neither-{i}"), false);
            b.insert(format!("neither-{i}"), false);
        }
        for i in 0..2 {
            a.insert(format!("a-only-{i}"), true);
            b.insert(format!("a-only-{i}"), false);
        }
        for i in 0..7 {
            a.insert(format!("b-only-{i}"), false);
            b.insert(format!("b-only-{i}"), true);
        }
        a.insert("only-a".into(), true);
        b.insert("only-b".into(), false);
        let m = pair_maps(&a, &b);
        assert_eq!(m.counts.both, 21);
        assert_eq!(m.counts.neither, 20);
        assert_eq!(m.counts.a_only, 2);
        assert_eq!(m.counts.b_only, 7);
        assert_eq!(m.counts.paired, 50);
        assert_eq!(m.counts.missing_in_one, 2);
        assert!((m.p_value - 0.180).abs() < 0.001, "p = {}", m.p_value);
        assert!(!m.identical);

        let same: BTreeMap<String, bool> = [("x".to_string(), true)].into_iter().collect();
        let identical = pair_maps(&same, &same);
        assert!(identical.identical);
        assert_eq!(identical.p_value, 1.0);
        assert!(resolved(0.5, 0.5));
        assert!(!resolved(0.49, 0.5));
    }
}
