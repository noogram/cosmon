// SPDX-License-Identifier: AGPL-3.0-only

//! `DeepSeek` Harness (`dsh`) run-event receipt: usage, final status and
//! provider refusals (issue #244).
//!
//! A `dsh` worker runs one `dsh --profile headless --json` process per turn.
//! The pane driver appends every line of each run to the molecule's receipt,
//! so the receipt is a sequence of runs, each opened by a `session` event.
//! This module folds those lines into one reading without holding the file in
//! memory.
//!
//! # Event shapes relied on
//!
//! Taken from dsh 0.2.3-alpha.3 (`packages/bundle/headless/src/json-stream.ts`
//! and `src/index.ts` at deepseek-harness commit `841f76d3`):
//!
//! - `{"type":"session","sessionId":…,"cwd":…}` opens every run;
//! - `{"type":"status","phase":"step_end",…,"usage":{…}}` carries one step's
//!   token usage, and omits `usage` when any attempt of the step reported no
//!   sample (dsh will not publish a partial sum);
//! - `{"type":"final","sessionId":…,"reason":{"kind":…}|null,"text":…}` closes
//!   a run that reached the runner's end; `reason.error.code` names a failure;
//! - `{"type":"error","message":…}` replaces `final` when the runner failed
//!   outside a turn.
//!
//! Usage fields follow dsh's `TokenUsage`: `inputTokens` is *uncached* input,
//! cache reads and writes are separate optional buckets, and `totalTokens`,
//! when present, is dsh's own full-call total (input, output and both cache
//! buckets).

use cosmon_core::run_state::GhostKind;
use cosmon_core::usage::UsageRecord;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::usage_projection::add_count;

/// Cumulative token counts over every step recorded in the receipt.
///
/// `None` is "not observed", never zero: one step without a sample makes the
/// whole category unknown, because the sum of the remaining steps would read
/// as a complete total.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DshTotals {
    /// Inclusive input: uncached input plus cache reads and writes.
    pub input: Option<u64>,
    /// Input read from the provider's cache.
    pub cache_read: Option<u64>,
    /// Input written to the provider's cache.
    pub cache_write: Option<u64>,
    /// Output tokens, including any reasoning.
    pub output: Option<u64>,
    /// Reasoning subset of output, when the provider reports it.
    pub reasoning: Option<u64>,
}

impl DshTotals {
    /// One step's counts. A step without a usage object leaves every
    /// category unknown.
    fn from_step(usage: &Value) -> Self {
        let field = |key: &str| usage.get(key).and_then(Value::as_u64);
        let uncached = field("inputTokens");
        let cache_read = field("cacheReadTokens");
        let cache_write = field("cacheWriteTokens");
        let output = field("outputTokens");
        // dsh's own total is measured; the sum of the buckets is only known
        // when both optional cache buckets were reported.
        let input = field("totalTokens")
            .zip(output)
            .and_then(|(total, output)| total.checked_sub(output))
            .or_else(|| add_count(uncached, add_count(cache_read, cache_write)));
        Self {
            input,
            cache_read,
            cache_write,
            output,
            reasoning: field("reasoningTokens"),
        }
    }

    fn add(self, other: Self) -> Self {
        Self {
            input: add_count(self.input, other.input),
            cache_read: add_count(self.cache_read, other.cache_read),
            cache_write: add_count(self.cache_write, other.cache_write),
            output: add_count(self.output, other.output),
            reasoning: add_count(self.reasoning, other.reasoning),
        }
    }
}

/// A provider refusal named by the failure code of the last run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DshRefusal {
    /// `RATE_LIMIT`: the provider throttled the request (HTTP 429).
    RateLimited,
    /// `QUOTA` or `ACCOUNT_QUOTA`: the provider refused an exhausted quota or
    /// balance (HTTP 402 on the `DeepSeek` route).
    QuotaExhausted,
}

impl DshRefusal {
    fn from_code(code: &str) -> Option<Self> {
        match code {
            "RATE_LIMIT" => Some(Self::RateLimited),
            "QUOTA" | "ACCOUNT_QUOTA" => Some(Self::QuotaExhausted),
            _ => None,
        }
    }
}

impl std::fmt::Display for DshRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::RateLimited => "rate-limited",
            Self::QuotaExhausted => GhostKind::QuotaExhausted.as_str(),
        })
    }
}

/// How the last run in the receipt ended.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DshOutcome {
    /// The final turn completed (`final.reason.kind == "completed"`).
    Completed,
    /// The final turn was aborted.
    Aborted,
    /// The final turn ended in error, with dsh's failure code when it is a
    /// plain code word.
    Error {
        /// dsh's failure code (`QUOTA`, `RATE_LIMIT`, `HTTP_503`, …).
        #[serde(skip_serializing_if = "Option::is_none")]
        code: Option<String>,
    },
    /// The run ended without a terminal turn (`final.reason` was `null`).
    NoTurn,
    /// The runner failed outside a turn: an `error` event and no `final`.
    Failed,
}

impl std::fmt::Display for DshOutcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Completed => f.write_str("completed"),
            Self::Aborted => f.write_str("aborted"),
            Self::Error { code: Some(code) } => write!(f, "error {code}"),
            Self::Error { code: None } => f.write_str("error"),
            Self::NoTurn => f.write_str("no turn"),
            Self::Failed => f.write_str("failed"),
        }
    }
}

/// Final status and provider refusal of the latest run.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DshStatus {
    /// How the latest run ended; absent while it runs or when no run ended.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub outcome: Option<DshOutcome>,
    /// The provider refusal that ended the latest run, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub refusal: Option<DshRefusal>,
}

impl DshStatus {
    /// Format the worker's canonical counters, API valuation, outcome and
    /// refusal, joined by `separator`.
    #[must_use]
    pub fn format_usage(
        &self,
        usage: Option<&UsageRecord>,
        format: impl Fn(u64) -> String,
        separator: &str,
    ) -> String {
        let words = [
            self.outcome.as_ref().map(ToString::to_string),
            self.refusal.as_ref().map(ToString::to_string),
        ];
        crate::usage_projection::format_receipt_usage(usage, format, separator, words.iter())
    }
}

/// The fold of a whole receipt.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DshReceipt {
    /// Cumulative usage; `None` until a step has ended.
    pub totals: Option<DshTotals>,
    /// Outcome and refusal of the latest run.
    pub status: DshStatus,
}

/// A failure code is shown only when it is a plain code word, so a malformed
/// receipt cannot put terminal control characters on an operator's screen.
fn plain_code(code: &str) -> Option<String> {
    (!code.is_empty()
        && code.len() <= 64
        && code
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_'))
    .then(|| code.to_owned())
}

/// Fold dsh `--json` run events into one reading. Lines that are not JSON
/// objects (dsh's `dsh:` stderr diagnostics, a partly written line) are
/// skipped.
#[must_use]
pub fn parse_dsh_receipt(lines: impl IntoIterator<Item = impl AsRef<[u8]>>) -> DshReceipt {
    let mut receipt = DshReceipt::default();
    for line in lines {
        let Ok(event) = serde_json::from_slice::<Value>(line.as_ref()) else {
            continue;
        };
        match event.get("type").and_then(Value::as_str) {
            Some("session") => receipt.status = DshStatus::default(),
            Some("status") if event.get("phase").and_then(Value::as_str) == Some("step_end") => {
                let step = event
                    .get("usage")
                    .filter(|usage| usage.is_object())
                    .map_or_else(DshTotals::default, DshTotals::from_step);
                receipt.totals = Some(receipt.totals.map_or(step, |totals| totals.add(step)));
            }
            Some("final") => {
                let reason = &event["reason"];
                let code = reason["error"]["code"].as_str();
                receipt.status = DshStatus {
                    outcome: Some(match reason["kind"].as_str() {
                        Some("completed") => DshOutcome::Completed,
                        Some("aborted") => DshOutcome::Aborted,
                        Some("error") => DshOutcome::Error {
                            code: code.and_then(plain_code),
                        },
                        _ => DshOutcome::NoTurn,
                    }),
                    refusal: code.and_then(DshRefusal::from_code),
                };
            }
            Some("error") => {
                receipt.status = DshStatus {
                    outcome: Some(DshOutcome::Failed),
                    refusal: None,
                };
            }
            _ => {}
        }
    }
    receipt
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn lines(events: &[Value]) -> Vec<String> {
        events.iter().map(Value::to_string).collect()
    }

    fn step(usage: Value) -> Value {
        json!({"type":"status","phase":"step_end","turn":1,"step":1,"usage":usage})
    }

    #[test]
    fn sums_steps_across_runs_and_keeps_the_latest_outcome() {
        let receipt = parse_dsh_receipt(lines(&[
            json!({"type":"session","sessionId":"session-a","cwd":"/w"}),
            json!({"type":"status","phase":"turn_start","turn":1}),
            step(
                json!({"inputTokens":10,"outputTokens":4,"cacheReadTokens":90,"cacheWriteTokens":0}),
            ),
            json!({"type":"status","phase":"turn_end","turn":1,"reason":{"kind":"completed"}}),
            json!({"type":"final","sessionId":"session-a","reason":{"kind":"completed"},"text":"ok"}),
            json!({"type":"session","sessionId":"session-a","cwd":"/w"}),
            step(json!({"inputTokens":5,"outputTokens":2,"totalTokens":107,"cacheReadTokens":100})),
        ]));
        let totals = receipt.totals.expect("two steps ended");
        assert_eq!(
            totals.input,
            Some(100 + 105),
            "turn status events are not steps"
        );
        assert_eq!(totals.cache_read, Some(190));
        assert_eq!(totals.cache_write, None, "the second step omitted it");
        assert_eq!(totals.output, Some(6));
        assert_eq!(totals.reasoning, None);
        assert_eq!(
            receipt.status,
            DshStatus::default(),
            "a resumed run that has not ended has no outcome yet"
        );
    }

    #[test]
    fn a_step_without_a_usage_sample_makes_the_totals_unknown() {
        let receipt = parse_dsh_receipt(lines(&[
            json!({"type":"session","sessionId":"s","cwd":"/w"}),
            step(
                json!({"inputTokens":1,"outputTokens":1,"cacheReadTokens":0,"cacheWriteTokens":0}),
            ),
            json!({"type":"status","phase":"step_end","turn":1,"step":2}),
        ]));
        assert_eq!(receipt.totals, Some(DshTotals::default()));
    }

    #[test]
    fn inclusive_input_is_unknown_without_a_total_or_both_cache_buckets() {
        let receipt = parse_dsh_receipt(lines(&[step(
            json!({"inputTokens":4,"outputTokens":2,"cacheReadTokens":3}),
        )]));
        let totals = receipt.totals.unwrap();
        assert_eq!(totals.input, None);
        assert_eq!(totals.cache_read, Some(3));
        assert_eq!(totals.output, Some(2));
    }

    #[test]
    fn a_quota_or_rate_limit_failure_is_a_typed_refusal() {
        for (code, refusal) in [
            ("QUOTA", Some(DshRefusal::QuotaExhausted)),
            ("ACCOUNT_QUOTA", Some(DshRefusal::QuotaExhausted)),
            ("RATE_LIMIT", Some(DshRefusal::RateLimited)),
            ("SERVER", None),
        ] {
            let receipt = parse_dsh_receipt(lines(&[
                json!({"type":"session","sessionId":"s","cwd":"/w"}),
                json!({"type":"final","sessionId":"s","text":"",
                       "reason":{"kind":"error","error":{"code":code,"message":"m"}}}),
            ]));
            assert_eq!(receipt.status.refusal, refusal, "{code}");
            assert_eq!(
                receipt.status.outcome,
                Some(DshOutcome::Error {
                    code: Some(code.to_owned())
                })
            );
        }
    }

    #[test]
    fn a_new_run_clears_the_previous_refusal() {
        let receipt = parse_dsh_receipt(lines(&[
            json!({"type":"final","sessionId":"s","text":"",
                   "reason":{"kind":"error","error":{"code":"QUOTA","message":"m"}}}),
            json!({"type":"session","sessionId":"s","cwd":"/w"}),
        ]));
        assert_eq!(receipt.status, DshStatus::default());
    }

    #[test]
    fn outcomes_follow_the_final_reason_and_the_error_event() {
        let outcome = |events: &[Value]| parse_dsh_receipt(lines(events)).status.outcome;
        assert_eq!(
            outcome(&[json!({"type":"final","reason":{"kind":"completed"},"text":"ok"})]),
            Some(DshOutcome::Completed)
        );
        assert_eq!(
            outcome(&[json!({"type":"final","reason":{"kind":"aborted"},"text":""})]),
            Some(DshOutcome::Aborted)
        );
        assert_eq!(
            outcome(&[json!({"type":"final","reason":null,"text":""})]),
            Some(DshOutcome::NoTurn)
        );
        assert_eq!(
            outcome(&[json!({"type":"error","message":"session \"x\" does not exist"})]),
            Some(DshOutcome::Failed)
        );
        assert_eq!(outcome(&[]), None);
    }

    #[test]
    fn a_failure_code_with_control_characters_is_not_shown() {
        let receipt = parse_dsh_receipt(lines(&[json!({"type":"final","text":"",
            "reason":{"kind":"error","error":{"code":"BAD\u{1b}[2J","message":"m"}}})]));
        assert_eq!(
            receipt.status.outcome,
            Some(DshOutcome::Error { code: None })
        );
    }

    #[test]
    fn stderr_lines_and_a_torn_last_line_are_skipped() {
        let receipt = parse_dsh_receipt([
            "dsh: reasoning:".as_bytes(),
            br#"{"type":"status","phase":"step_end","usage":{"inputTokens":1,"outputTokens":1,"totalTokens":5}}"#,
            br#"{"type":"final","reason":{"kind":"comp"#,
        ]);
        assert_eq!(receipt.totals.and_then(|t| t.input), Some(4));
        assert_eq!(receipt.status.outcome, None);
    }

    #[test]
    fn formats_counters_outcome_and_refusal() {
        let status = DshStatus {
            outcome: Some(DshOutcome::Error {
                code: Some("QUOTA".into()),
            }),
            refusal: Some(DshRefusal::QuotaExhausted),
        };
        assert_eq!(
            status.format_usage(None, |n| n.to_string(), "  "),
            "-/-/-/-  API equiv. unavailable  error QUOTA  quota-exhausted"
        );
        assert_eq!(
            DshStatus::default().format_usage(None, |n| n.to_string(), "\n"),
            "-/-/-/-\nAPI equiv. unavailable"
        );
    }
}
