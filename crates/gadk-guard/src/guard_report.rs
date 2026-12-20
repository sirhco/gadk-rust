// Copyright 2026 Chris Olson
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! The guard report: each check's values on both sides of a rollout, the verdict and the
//! action, as text and JSON.

use std::fmt::Write as _;

use gadk_platform::time_text;
use jiff::{SignedDuration, Timestamp};
use serde::{Deserialize, Serialize};

use crate::error::MonitorError;
use crate::run::Window;

/// The outcome of one check.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    /// The rollout is no worse than the tolerance allows.
    Ok,
    /// The rollout is worse than the tolerance allows.
    Worse,
    /// The interval of harm straddles the tolerance: more data is needed.
    Unsure,
    /// A side has too few calls, scores or scored runs.
    Insufficient,
    /// The check cannot be computed (see the reason).
    Unknown,
}

impl Status {
    /// The status as printed: `ok`, `worse`, `unsure`, `insufficient` or `unknown`.
    pub fn as_str(&self) -> &'static str {
        match self {
            Status::Ok => "ok",
            Status::Worse => "worse",
            Status::Unsure => "unsure",
            Status::Insufficient => "insufficient",
            Status::Unknown => "unknown",
        }
    }
}

/// What the checks say about the rollout as a whole.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    /// Every check is `ok`: ramp up or promote.
    Advance,
    /// A check is `worse`: remove the rollout.
    Abort,
    /// Neither: run the guard again later.
    Wait,
}

impl Verdict {
    /// The verdict as printed: `advance`, `abort` or `wait`.
    pub fn as_str(&self) -> &'static str {
        match self {
            Verdict::Advance => "advance",
            Verdict::Abort => "abort",
            Verdict::Wait => "wait",
        }
    }
}

/// The prompt-store change a verdict calls for.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    /// Set the rollout's percent to this ramp step.
    Ramp(u8),
    /// Point the label at the rollout version (which clears the rollout).
    Promote,
    /// Remove the rollout.
    Abort,
    /// Change nothing.
    None,
}

/// How a check's values print.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Unit {
    /// A proportion (`1.20%`); its harm is absolute, in percentage points (`+0.20pt`).
    Rate,
    /// A plain number (`4.10`); its harm is relative (`+12.0%`).
    Number,
    /// US dollars (`$0.000123`); its harm is relative.
    Usd,
    /// Milliseconds (`1234 ms`); its harm is relative.
    Millis,
}

impl Unit {
    /// A value in this unit: `1.20%` (a rate times 100), `4.10`, `$0.000123` or `1234 ms`, or
    /// `—` when `v` is `None`.
    pub fn format_value(self, v: Option<f64>) -> String {
        let Some(v) = v else {
            return "—".to_owned();
        };
        match self {
            Unit::Rate => format!("{:.2}%", v * 100.0),
            Unit::Number => format!("{v:.2}"),
            Unit::Usd => format!("${v:.6}"),
            Unit::Millis => format!("{v:.0} ms"),
        }
    }

    /// A harm in this unit: signed percentage points for a rate (`+0.20pt`), a signed percent
    /// otherwise (`+12.0%`), or `—` when `h` is `None`.
    pub fn format_harm(self, h: Option<f64>) -> String {
        match (self, h) {
            (_, None) => "—".to_owned(),
            (Unit::Rate, Some(h)) => format!("{:+.2}pt", h * 100.0),
            (_, Some(h)) => format!("{:+.1}%", h * 100.0),
        }
    }
}

/// One side's value of a check and the sample size behind it.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct SideValue {
    /// The value (rate, mean, cost per call or latency), when there is one.
    pub value: Option<f64>,
    /// The calls, scores or scored runs counted.
    pub n: u64,
}

/// The result of one check.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CheckResult {
    /// The check as printed, for example `error_rate`, `feedback thumbs_up (any)` or `eval`.
    pub name: String,
    /// How the values and the harm print.
    pub unit: Unit,
    /// The label's version.
    pub baseline: SideValue,
    /// The rollout version.
    pub rollout: SideValue,
    /// The rollout's harm, positive = worse: absolute for rates, relative to the baseline
    /// otherwise.
    pub harm: Option<f64>,
    /// The one-sided bounds of the harm, when an interval was computed: each bound 95% on its
    /// own, or with the quantile [`z`](Self::z) when the spec set `sequential` or `confidence`.
    pub interval: Option<(f64, f64)>,
    /// The normal quantile of [`interval`](Self::interval), set exactly when an interval was
    /// computed under `sequential` or `confidence` (`None` for the default 1.6448536269514722).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub z: Option<f64>,
    /// The outcome.
    pub status: Status,
    /// Why the status is `insufficient` or `unknown`, or other detail.
    pub reason: Option<String>,
}

/// The result of one guard run.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GuardReport {
    /// The guard spec's name.
    pub spec: String,
    /// When the report was made (the end of the window).
    #[serde(with = "gadk_platform::time_text")]
    pub generated_at: Timestamp,
    /// The window the calls were made in.
    pub window: Window,
    /// The source, for example `bigquery:<project>.<dataset>.<table>`.
    pub source: String,
    /// The prompt name.
    pub prompt: String,
    /// The guarded label.
    pub label: String,
    /// The label's version.
    pub baseline: u32,
    /// The rollout version.
    pub rollout: u32,
    /// The rollout percent when the guard read it.
    pub percent: u8,
    /// One result per check, in spec order.
    pub checks: Vec<CheckResult>,
    /// The verdict.
    pub verdict: Verdict,
    /// The action the verdict calls for.
    pub action: Action,
    /// Whether the action was written to the prompt store.
    pub applied: bool,
    /// Why the verdict differs from what the checks say, for example
    /// `step at 25% is 3h old (< min_step_age 1d)` when `min_step_age` held back an `advance`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// How the interval checks chose their z, set when the spec has `sequential` or
    /// `confidence`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stats: Option<GuardStats>,
}

impl GuardReport {
    /// A text summary: a header line, the stats line (when there are
    /// [`stats`](Self::stats)), one row per check (baseline and rollout values with their sample
    /// sizes, harm, status and reason), the verdict, the note (when there is one) and the
    /// action. The header ends `window <duration>`, or with `sequential` stats
    /// `since <start> (<age>), lookback <window>`, where `<age>` is rounded down to two units
    /// (`1d 4h`).
    pub fn summary(&self) -> String {
        let length = self.window.to.duration_since(self.window.from);
        let span = match &self.stats {
            Some(stats) if stats.sequential => format!(
                "since {} ({}), lookback {}",
                time_text::format_pattern(self.window.from, "%Y-%m-%d %H:%M UTC"),
                age_text(length),
                duration_text(stats.lookback)
            ),
            _ => format!("window {}", duration_text(length)),
        };
        let mut out = format!(
            "guard {}: {}/{} v{} → v{} ({}%), {span}\n",
            self.spec, self.prompt, self.label, self.baseline, self.rollout, self.percent,
        );
        if let Some(stats) = &self.stats {
            let _ = writeln!(out, "stats: {}", stats.summary());
        }
        let header = ["check", "baseline", "rollout", "harm"];
        let rows: Vec<[String; 5]> = self
            .checks
            .iter()
            .map(|c| {
                let status = match &c.reason {
                    Some(reason) => format!("{}: {reason}", c.status.as_str()),
                    None => c.status.as_str().to_owned(),
                };
                [
                    c.name.clone(),
                    side(c.unit, &c.baseline),
                    side(c.unit, &c.rollout),
                    c.unit.format_harm(c.harm),
                    status,
                ]
            })
            .collect();
        let mut widths = header.map(|h| h.chars().count());
        for row in &rows {
            for (w, cell) in widths.iter_mut().zip(row.iter()) {
                *w = (*w).max(cell.chars().count());
            }
        }
        let [w0, w1, w2, w3] = widths;
        let _ = writeln!(
            out,
            "  {:<w0$}  {:<w1$}  {:<w2$}  {:<w3$}  status",
            header[0], header[1], header[2], header[3]
        );
        for [name, baseline, rollout, harm, status] in &rows {
            let _ = writeln!(
                out,
                "  {name:<w0$}  {baseline:<w1$}  {rollout:<w2$}  {harm:<w3$}  {status}"
            );
        }
        let _ = writeln!(out, "verdict: {}", self.verdict.as_str());
        if let Some(note) = &self.note {
            let _ = writeln!(out, "note: {note}");
        }
        let _ = writeln!(out, "action: {}", self.action_text());
        out
    }

    /// The action as printed, by whether it was applied: `would ramp to 25%` / `ramped to 25%`,
    /// `would promote v4` / `promoted v4` (the rollout version), `would abort` / `aborted`, or
    /// `none`.
    pub fn action_text(&self) -> String {
        match (self.action, self.applied) {
            (Action::Ramp(q), false) => format!("would ramp to {q}%"),
            (Action::Ramp(q), true) => format!("ramped to {q}%"),
            (Action::Promote, false) => format!("would promote v{}", self.rollout),
            (Action::Promote, true) => format!("promoted v{}", self.rollout),
            (Action::Abort, false) => "would abort".to_owned(),
            (Action::Abort, true) => "aborted".to_owned(),
            (Action::None, _) => "none".to_owned(),
        }
    }

    /// The process exit code for this report: 0 for `advance`, 1 for `abort`, 3 for `wait`.
    pub fn exit_code(&self) -> i32 {
        match self.verdict {
            Verdict::Advance => 0,
            Verdict::Abort => 1,
            Verdict::Wait => 3,
        }
    }

    /// The report as pretty-printed JSON.
    ///
    /// # Errors
    ///
    /// [`MonitorError::Io`] if serialization fails.
    pub fn to_json(&self) -> Result<String, MonitorError> {
        serde_json::to_string_pretty(self).map_err(|e| MonitorError::Io(e.into()))
    }

    /// A report from its JSON.
    ///
    /// # Errors
    ///
    /// [`MonitorError::Io`] (`InvalidData`) when `json` is not a guard report.
    pub fn from_json(json: &str) -> Result<Self, MonitorError> {
        serde_json::from_str(json).map_err(|e| MonitorError::Io(e.into()))
    }
}

/// How a guard run chose the z of its interval checks (`error_rate`, `feedback` and `eval`):
/// set on a [`GuardReport`] when the spec has `sequential` or `confidence`.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GuardStats {
    /// Whether the intervals are anytime-valid and measured from the rollout's first call.
    pub sequential: bool,
    /// The confidence the interval checks share (0.5-0.999).
    pub confidence: f64,
    /// The interval checks the error budget is split across.
    pub interval_checks: u32,
    /// The spec's `window`: with `sequential`, how far back the rollout's first call was
    /// looked for. Stored in JSON as whole seconds; a report whose lookback is longer than
    /// `i64::MAX` milliseconds, which no spec text can give, is written but not read back.
    #[serde(with = "lookback_seconds")]
    pub lookback: SignedDuration,
}

impl GuardStats {
    /// Stats of a run with `sequential`, the shared `confidence`, `interval_checks` interval
    /// checks and the spec's `window` as `lookback`.
    pub fn new(
        sequential: bool,
        confidence: f64,
        interval_checks: u32,
        lookback: SignedDuration,
    ) -> Self {
        Self {
            sequential,
            confidence,
            interval_checks,
            lookback,
        }
    }

    /// `sequential, 95% across 2 interval checks` (`fixed, …` without `sequential`); the
    /// confidence prints as a percent with at most one decimal and no trailing zero.
    pub fn summary(&self) -> String {
        format!(
            "{}, {}% across {} interval {}",
            if self.sequential {
                "sequential"
            } else {
                "fixed"
            },
            percent_text(self.confidence),
            self.interval_checks,
            if self.interval_checks == 1 {
                "check"
            } else {
                "checks"
            }
        )
    }
}

/// `confidence` as a percent with at most one decimal and no trailing zero: `95`, `99.5`.
fn percent_text(confidence: f64) -> String {
    let text = format!("{:.1}", confidence * 100.0);
    if let Some(whole) = text.strip_suffix(".0") {
        return whole.to_owned();
    }
    text
}

/// [`GuardStats::lookback`] as a JSON integer of seconds.
mod lookback_seconds {
    use gadk_platform::time_unix;
    use jiff::SignedDuration;
    use serde::{Deserialize, Deserializer, Serializer};

    pub(super) fn serialize<S: Serializer>(d: &SignedDuration, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_i64(d.as_secs())
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<SignedDuration, D::Error> {
        let secs = i64::deserialize(d)?;
        time_unix::duration(secs, 1).ok_or_else(|| {
            serde::de::Error::custom(format!("a lookback of {secs} seconds is out of range"))
        })
    }
}

/// A duration in whole minutes (rounded down): `<n>d` when whole days, else `<n>h` when
/// whole hours, else `<n>m`.
pub(crate) fn duration_text(d: SignedDuration) -> String {
    let minutes = d.as_mins();
    if minutes != 0 && minutes % (24 * 60) == 0 {
        format!("{}d", minutes / (24 * 60))
    } else if minutes != 0 && minutes % 60 == 0 {
        format!("{}h", minutes / 60)
    } else {
        format!("{minutes}m")
    }
}

/// A measured age in whole minutes (rounded down; negative counts as 0): the largest non-zero
/// unit of days, hours and minutes, then the next lower unit when it is non-zero (`4d 3h`,
/// `1h 30m`, `45m`, `1d`, `0m`).
pub(crate) fn age_text(d: SignedDuration) -> String {
    let minutes = d.as_mins().max(0);
    let (days, hours, mins) = (minutes / 1440, minutes / 60 % 24, minutes % 60);
    let pair = |big: i64, big_unit: &str, small: i64, small_unit: &str| {
        if small == 0 {
            format!("{big}{big_unit}")
        } else {
            format!("{big}{big_unit} {small}{small_unit}")
        }
    };
    if days > 0 {
        pair(days, "d", hours, "h")
    } else if hours > 0 {
        pair(hours, "h", mins, "m")
    } else {
        format!("{mins}m")
    }
}

/// One side's cell: the value and `(n=<n>)`.
fn side(unit: Unit, v: &SideValue) -> String {
    format!("{} (n={})", unit.format_value(v.value), v.n)
}

#[cfg(test)]
mod tests {
    use gadk_platform::time_unix;

    use super::*;

    fn at(secs: i64) -> Timestamp {
        time_unix::from_unix(secs, 0).unwrap()
    }

    fn sv(value: Option<f64>, n: u64) -> SideValue {
        SideValue { value, n }
    }

    fn check(
        name: &str,
        unit: Unit,
        baseline: SideValue,
        rollout: SideValue,
        harm: Option<f64>,
        status: Status,
        reason: Option<&str>,
    ) -> CheckResult {
        CheckResult {
            name: name.into(),
            unit,
            baseline,
            rollout,
            harm,
            interval: harm.map(|h| (h - 0.01, h + 0.01)),
            z: None,
            status,
            reason: reason.map(str::to_owned),
        }
    }

    fn report() -> GuardReport {
        let to = at(1_800_000_000);
        GuardReport {
            spec: "support-guard".into(),
            generated_at: to,
            window: Window {
                from: to - SignedDuration::from_hours(24),
                to,
            },
            source: "bigquery:my-proj.agent_analytics.agent_events".into(),
            prompt: "support/answer".into(),
            label: "production".into(),
            baseline: 3,
            rollout: 4,
            percent: 10,
            checks: vec![
                check(
                    "error_rate",
                    Unit::Rate,
                    sv(Some(0.012), 1000),
                    sv(Some(0.014), 120),
                    Some(0.002),
                    Status::Ok,
                    None,
                ),
                check(
                    "feedback stars (any)",
                    Unit::Number,
                    sv(Some(4.1), 300),
                    sv(Some(3.6), 40),
                    Some(0.12195),
                    Status::Worse,
                    None,
                ),
                check(
                    "cost_per_call",
                    Unit::Usd,
                    sv(Some(0.000123), 1000),
                    sv(None, 120),
                    None,
                    Status::Unknown,
                    Some("no price for model gemini-x"),
                ),
                check(
                    "latency_p95",
                    Unit::Millis,
                    sv(Some(1234.4), 1000),
                    sv(Some(1100.0), 120),
                    Some(-0.1089),
                    Status::Ok,
                    None,
                ),
                check(
                    "eval",
                    Unit::Rate,
                    sv(Some(0.9), 8),
                    sv(None, 0),
                    None,
                    Status::Insufficient,
                    Some("fewer than 10 scored runs"),
                ),
            ],
            verdict: Verdict::Abort,
            action: Action::Abort,
            applied: false,
            note: None,
            stats: None,
        }
    }

    #[test]
    fn summary_golden() {
        let expected = "\
guard support-guard: support/answer/production v3 → v4 (10%), window 1d
  check                 baseline            rollout          harm     status
  error_rate            1.20% (n=1000)      1.40% (n=120)    +0.20pt  ok
  feedback stars (any)  4.10 (n=300)        3.60 (n=40)      +12.2%   worse
  cost_per_call         $0.000123 (n=1000)  — (n=120)        —        unknown: no price for model gemini-x
  latency_p95           1234 ms (n=1000)    1100 ms (n=120)  -10.9%   ok
  eval                  90.00% (n=8)        — (n=0)          —        insufficient: fewer than 10 scored runs
verdict: abort
action: would abort
";
        assert_eq!(report().summary(), expected);
    }

    #[test]
    fn summary_prints_the_note_after_the_verdict() {
        let mut r = report();
        r.verdict = Verdict::Wait;
        r.action = Action::None;
        r.note = Some("step at 10% is 3h old (< min_step_age 1d)".into());
        let summary = r.summary();
        assert!(
            summary.ends_with(
                "verdict: wait\nnote: step at 10% is 3h old (< min_step_age 1d)\naction: none\n"
            ),
            "{summary}"
        );
    }

    #[test]
    fn durations_print_in_the_largest_whole_unit() {
        for (d, text) in [
            (SignedDuration::from_hours(24 * 7), "7d"),
            (SignedDuration::from_hours(36), "36h"),
            (SignedDuration::from_mins(90), "90m"),
            (SignedDuration::from_mins(45), "45m"),
            (SignedDuration::from_secs(179), "2m"),
            (SignedDuration::from_secs(59), "0m"),
        ] {
            assert_eq!(duration_text(d), text);
        }
    }

    #[test]
    fn ages_print_in_two_units_rounded_down() {
        for (d, text) in [
            (SignedDuration::ZERO, "0m"),
            (SignedDuration::from_mins(-5), "0m"),
            (SignedDuration::from_secs(59), "0m"),
            (SignedDuration::from_mins(45), "45m"),
            (SignedDuration::from_mins(60), "1h"),
            (SignedDuration::from_mins(90), "1h 30m"),
            (SignedDuration::from_hours(3), "3h"),
            (
                SignedDuration::from_hours(24) + SignedDuration::from_mins(30),
                "1d",
            ),
            (SignedDuration::from_hours(28), "1d 4h"),
            (SignedDuration::from_hours(24 * 2), "2d"),
            (SignedDuration::from_mins(5974), "4d 3h"),
        ] {
            assert_eq!(age_text(d), text, "{d:?}");
        }
    }

    #[test]
    fn summary_window_lengths() {
        let mut r = report();
        let to = r.window.to;
        for (length, text) in [
            (SignedDuration::from_hours(24 * 7), "window 7d"),
            (SignedDuration::from_hours(36), "window 36h"),
            (SignedDuration::from_mins(90), "window 90m"),
            (SignedDuration::from_mins(45), "window 45m"),
        ] {
            r.window.from = to - length;
            let summary = r.summary();
            let first = summary.lines().next().unwrap();
            assert!(first.ends_with(text), "{first}");
        }
    }

    #[test]
    fn summary_action_texts() {
        let mut r = report();
        for (verdict, action, applied, text) in [
            (
                Verdict::Advance,
                Action::Ramp(25),
                false,
                "action: would ramp to 25%",
            ),
            (
                Verdict::Advance,
                Action::Ramp(25),
                true,
                "action: ramped to 25%",
            ),
            (
                Verdict::Advance,
                Action::Promote,
                false,
                "action: would promote v4",
            ),
            (
                Verdict::Advance,
                Action::Promote,
                true,
                "action: promoted v4",
            ),
            (Verdict::Abort, Action::Abort, false, "action: would abort"),
            (Verdict::Abort, Action::Abort, true, "action: aborted"),
            (Verdict::Wait, Action::None, false, "action: none"),
            (Verdict::Wait, Action::None, true, "action: none"),
        ] {
            r.verdict = verdict;
            r.action = action;
            r.applied = applied;
            let summary = r.summary();
            let lines: Vec<&str> = summary.lines().collect();
            assert_eq!(
                lines[lines.len() - 2],
                format!("verdict: {}", verdict.as_str())
            );
            assert_eq!(lines[lines.len() - 1], text);
        }
    }

    #[test]
    fn exit_codes() {
        let mut r = report();
        for (verdict, code) in [
            (Verdict::Advance, 0),
            (Verdict::Abort, 1),
            (Verdict::Wait, 3),
        ] {
            r.verdict = verdict;
            assert_eq!(r.exit_code(), code);
            r.applied = !r.applied;
            assert_eq!(r.exit_code(), code);
        }
    }

    #[test]
    fn json_round_trip() {
        let mut r = report();
        r.action = Action::Ramp(25);
        r.verdict = Verdict::Advance;
        r.applied = true;
        let json = r.to_json().unwrap();
        assert!(json.contains("\"verdict\": \"advance\""), "{json}");
        assert!(json.contains("\"ramp\": 25"), "{json}");
        assert!(json.contains("\"status\": \"insufficient\""), "{json}");
        assert!(json.contains("\"unit\": \"millis\""), "{json}");
        assert_eq!(GuardReport::from_json(&json).unwrap(), r);
        for action in [Action::Promote, Action::Abort, Action::None] {
            r.action = action;
            assert_eq!(GuardReport::from_json(&r.to_json().unwrap()).unwrap(), r);
        }
        assert!(!r.to_json().unwrap().contains("note"));
        r.note = Some("step at 25% is 1h old (< min_step_age 1d)".into());
        let json = r.to_json().unwrap();
        assert!(
            json.contains("\"note\": \"step at 25% is 1h old (< min_step_age 1d)\""),
            "{json}"
        );
        assert_eq!(GuardReport::from_json(&json).unwrap(), r);
        // A report stored before `note` existed still parses.
        r.note = None;
        let mut old: serde_json::Value = serde_json::from_str(&r.to_json().unwrap()).unwrap();
        assert!(old.as_object_mut().unwrap().remove("note").is_none());
        assert_eq!(GuardReport::from_json(&old.to_string()).unwrap(), r);
        assert!(matches!(
            GuardReport::from_json("{}"),
            Err(MonitorError::Io(e)) if e.kind() == std::io::ErrorKind::InvalidData
        ));
    }

    #[test]
    fn values_print_in_their_unit() {
        assert_eq!(Unit::Rate.format_value(Some(0.012)), "1.20%");
        assert_eq!(Unit::Number.format_value(Some(4.1)), "4.10");
        assert_eq!(Unit::Usd.format_value(Some(0.000123)), "$0.000123");
        assert_eq!(Unit::Millis.format_value(Some(1234.4)), "1234 ms");
        for unit in [Unit::Rate, Unit::Number, Unit::Usd, Unit::Millis] {
            assert_eq!(unit.format_value(None), "—");
        }
    }

    #[test]
    fn harms_print_as_points_for_rates_and_percent_otherwise() {
        assert_eq!(Unit::Rate.format_harm(Some(0.002)), "+0.20pt");
        assert_eq!(Unit::Rate.format_harm(Some(-0.015)), "-1.50pt");
        assert_eq!(Unit::Number.format_harm(Some(0.12195)), "+12.2%");
        assert_eq!(Unit::Usd.format_harm(Some(0.5)), "+50.0%");
        assert_eq!(Unit::Millis.format_harm(Some(-0.1089)), "-10.9%");
        for unit in [Unit::Rate, Unit::Number, Unit::Usd, Unit::Millis] {
            assert_eq!(unit.format_harm(None), "—");
        }
    }

    #[test]
    fn action_texts() {
        let mut r = report();
        for (action, applied, text) in [
            (Action::Ramp(25), false, "would ramp to 25%"),
            (Action::Ramp(25), true, "ramped to 25%"),
            (Action::Promote, false, "would promote v4"),
            (Action::Promote, true, "promoted v4"),
            (Action::Abort, false, "would abort"),
            (Action::Abort, true, "aborted"),
            (Action::None, false, "none"),
            (Action::None, true, "none"),
        ] {
            r.action = action;
            r.applied = applied;
            assert_eq!(r.action_text(), text);
        }
    }

    #[test]
    fn status_and_verdict_names() {
        let statuses = [
            Status::Ok,
            Status::Worse,
            Status::Unsure,
            Status::Insufficient,
            Status::Unknown,
        ];
        let names: Vec<_> = statuses.iter().map(Status::as_str).collect();
        assert_eq!(names, ["ok", "worse", "unsure", "insufficient", "unknown"]);
        for s in statuses {
            assert_eq!(
                serde_json::to_string(&s).unwrap(),
                format!("\"{}\"", s.as_str())
            );
        }
        let verdicts = [Verdict::Advance, Verdict::Abort, Verdict::Wait];
        let names: Vec<_> = verdicts.iter().map(Verdict::as_str).collect();
        assert_eq!(names, ["advance", "abort", "wait"]);
        for v in verdicts {
            assert_eq!(
                serde_json::to_string(&v).unwrap(),
                format!("\"{}\"", v.as_str())
            );
        }
    }

    fn utc(text: &str) -> Timestamp {
        time_text::parse(text).unwrap()
    }

    /// The lines of `report()`'s summary after its header.
    fn plain_body() -> Vec<String> {
        report()
            .summary()
            .lines()
            .skip(1)
            .map(str::to_owned)
            .collect()
    }

    #[test]
    fn a_sequential_summary_shows_the_sample_start_and_the_lookback() {
        let mut r = report();
        r.window = Window {
            from: utc("2026-11-24T08:00:00Z"),
            to: utc("2026-11-25T12:00:00Z"),
        };
        r.stats = Some(GuardStats::new(
            true,
            0.95,
            2,
            SignedDuration::from_hours(24 * 30),
        ));
        let summary = r.summary();
        let lines: Vec<String> = summary.lines().map(str::to_owned).collect();
        assert_eq!(
            lines[0],
            "guard support-guard: support/answer/production v3 → v4 (10%), \
             since 2026-11-24 08:00 UTC (1d 4h), lookback 30d"
        );
        assert_eq!(lines[1], "stats: sequential, 95% across 2 interval checks");
        assert_eq!(lines[2..], plain_body()[..]);
    }

    #[test]
    fn a_fixed_summary_keeps_the_window_and_adds_the_stats_line() {
        let mut r = report();
        r.stats = Some(GuardStats::new(
            false,
            0.995,
            3,
            SignedDuration::from_hours(24),
        ));
        let summary = r.summary();
        let lines: Vec<String> = summary.lines().map(str::to_owned).collect();
        assert_eq!(
            lines[0],
            "guard support-guard: support/answer/production v3 → v4 (10%), window 1d"
        );
        assert_eq!(lines[1], "stats: fixed, 99.5% across 3 interval checks");
        assert_eq!(lines[2..], plain_body()[..]);
    }

    #[test]
    fn stats_print_the_confidence_as_a_short_percent() {
        for (confidence, text) in [
            (0.95, "95%"),
            (0.995, "99.5%"),
            (0.5, "50%"),
            (0.999, "99.9%"),
            (0.9, "90%"),
        ] {
            assert_eq!(
                GuardStats::new(false, confidence, 1, SignedDuration::from_hours(1)).summary(),
                format!("fixed, {text} across 1 interval check")
            );
        }
        assert_eq!(
            GuardStats::new(true, 0.95, 4, SignedDuration::from_hours(24 * 30)).summary(),
            "sequential, 95% across 4 interval checks"
        );
    }

    #[test]
    fn stats_and_z_round_trip_through_json() {
        let mut r = report();
        r.stats = Some(GuardStats::new(
            true,
            0.95,
            2,
            SignedDuration::from_hours(24 * 30),
        ));
        r.checks[0].z = Some(3.0351224130285512);
        let json = r.to_json().unwrap();
        let v: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(
            v["stats"],
            serde_json::json!({
                "sequential": true,
                "confidence": 0.95,
                "interval_checks": 2,
                "lookback": 2592000
            })
        );
        assert_eq!(v["checks"][0]["z"], serde_json::json!(3.0351224130285512));
        assert!(v["checks"][1].get("z").is_none(), "{json}");
        assert_eq!(GuardReport::from_json(&json).unwrap(), r);
    }

    #[test]
    fn a_report_without_stats_or_z_has_neither_key_and_still_parses() {
        let r = report();
        let json = r.to_json().unwrap();
        assert!(!json.contains("\"stats\""), "{json}");
        assert!(!json.contains("\"z\""), "{json}");
        let parsed = GuardReport::from_json(&json).unwrap();
        assert_eq!(parsed.stats, None);
        assert!(parsed.checks.iter().all(|c| c.z.is_none()));
        assert_eq!(parsed, r);
    }

    #[test]
    fn an_out_of_range_lookback_is_invalid_data() {
        let mut r = report();
        r.stats = Some(GuardStats::new(
            true,
            0.95,
            2,
            SignedDuration::from_hours(24 * 30),
        ));
        let mut v: serde_json::Value = serde_json::from_str(&r.to_json().unwrap()).unwrap();
        v["stats"]["lookback"] = serde_json::json!(i64::MAX);
        assert!(matches!(
            GuardReport::from_json(&v.to_string()),
            Err(MonitorError::Io(e)) if e.kind() == std::io::ErrorKind::InvalidData
        ));
    }

    /// The summary's window text, report JSON and duration texts, recorded from gadk 0.5.x. Do
    /// not edit the data file.
    #[test]
    fn times_match_the_recording() {
        let at = |secs, nanos| time_unix::from_unix(secs, nanos).unwrap();
        let windows = [
            (at(1_767_323_045, 123_456_789), at(1_767_330_000, 0)),
            (at(-2, 999_999_500), at(1_767_323_045, 0)),
        ];
        let reports = windows.map(|(from, to)| {
            let mut r = report();
            r.generated_at = to;
            r.window = Window { from, to };
            r.stats = Some(GuardStats::new(
                true,
                0.95,
                2,
                SignedDuration::from_secs(90),
            ));
            r.checks.clear();
            let text = serde_json::to_string(&r).unwrap();
            assert_eq!(serde_json::from_str::<GuardReport>(&text).unwrap(), r);
            serde_json::json!({ "header": r.summary().lines().next(), "json": text })
        });
        let durations: serde_json::Map<String, serde_json::Value> = [
            -90_061,
            -59,
            0,
            59,
            179,
            3_600,
            5_400,
            100_800,
            172_800,
            358_440,
            9_223_372_036_854_775,
        ]
        .into_iter()
        .map(|secs| {
            let d = SignedDuration::from_secs(secs);
            (secs.to_string(), [duration_text(d), age_text(d)].into())
        })
        .collect();
        let lookbacks: serde_json::Map<String, serde_json::Value> = [
            "90",
            "-1",
            "9223372036854775",
            "9223372036854776",
            "-9223372036854775",
            "-9223372036854776",
            "9223372036854775807",
        ]
        .into_iter()
        .map(|secs| {
            let json = format!(
                r#"{{"sequential":true,"confidence":0.5,"interval_checks":1,"lookback":{secs}}}"#
            );
            let value = serde_json::from_str(&json).unwrap();
            let got = match serde_json::from_value::<GuardStats>(value) {
                Ok(stats) => serde_json::to_string(&stats).unwrap(),
                Err(e) => e.to_string(),
            };
            (secs.to_owned(), got.into())
        })
        .collect();

        let got = serde_json::json!({
            "reports": reports,
            "duration_text, age_text": durations,
            "lookback": lookbacks,
        });
        let recorded: serde_json::Value =
            serde_json::from_str(include_str!("../testdata/time/guard_report.json")).unwrap();
        assert_eq!(got, recorded);
    }
}
