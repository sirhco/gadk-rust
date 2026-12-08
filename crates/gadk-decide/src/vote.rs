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

//! Pooled votes → smoothed, optionally calibrated probabilities → answers.
#![allow(dead_code)] // used by SamplingBackend; removed in Task 7

use std::collections::BTreeMap;

use crate::{Answer, Question};

/// Add-0.5 smoothed vote shares, `p_i = (c_i + 0.5) / (n + 0.5·m)`, then, with a temperature
/// `t`, `p_i ∝ exp(ln(p_i) / t)` renormalized.
pub(crate) fn probabilities(counts: &[usize], temperature: Option<f64>) -> Vec<f64> {
    let n: usize = counts.iter().sum();
    let m = counts.len() as f64;
    let denominator = n as f64 + 0.5 * m;
    let p: Vec<f64> = counts
        .iter()
        .map(|&c| (c as f64 + 0.5) / denominator)
        .collect();
    match temperature {
        None => p,
        Some(t) => {
            let scaled: Vec<f64> = p.iter().map(|x| (x.ln() / t).exp()).collect();
            let z: f64 = scaled.iter().sum();
            scaled.into_iter().map(|x| x / z).collect()
        }
    }
}

/// The answer to `question` from its vote `counts`.
pub(crate) fn answer(question: &Question, counts: &[usize], temperature: Option<f64>) -> Answer {
    let p = probabilities(counts, temperature);
    match question {
        Question::Noul { .. } => {
            let noul = p[0];
            Answer::noul(noul, noul.max(1.0 - noul))
        }
        Question::Choice { criteria, .. } => {
            let mut best = 0;
            for (i, x) in p.iter().enumerate() {
                if *x > p[best] {
                    best = i;
                }
            }
            let ids: Vec<&String> = criteria.keys().collect();
            let probabilities: BTreeMap<String, f64> = ids
                .iter()
                .zip(&p)
                .map(|(id, x)| ((*id).clone(), *x))
                .collect();
            Answer::choice(ids[best].clone(), probabilities, p[best])
        }
        Question::Score { criteria, .. } => {
            let score: f64 = p.iter().enumerate().map(|(k, x)| k as f64 * x).sum();
            let confidence = p.iter().copied().fold(0.0, f64::max);
            let probabilities: BTreeMap<String, f64> = p
                .iter()
                .enumerate()
                .map(|(k, x)| (k.to_string(), *x))
                .collect();
            let legend: BTreeMap<String, String> = criteria
                .iter()
                .enumerate()
                .map(|(k, l)| (k.to_string(), l.clone()))
                .collect();
            Answer::score(score, probabilities, legend, confidence)
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;

    fn close(a: f64, b: f64) {
        assert!((a - b).abs() < 1e-9, "{a} != {b}");
    }

    fn team() -> Question {
        Question::choice(
            "Team?",
            [("billing", ""), ("technical", ""), ("account", "")],
        )
    }

    #[test]
    fn smoothing_and_sum() {
        let p = probabilities(&[15, 9], None);
        close(p[0], 0.62);
        close(p[1], 0.38);
        let p = probabilities(&[0, 0, 0], None);
        for x in &p {
            close(*x, 1.0 / 3.0);
        }
    }

    #[test]
    fn noul_answers() {
        match answer(&Question::noul("x"), &[15, 9], None) {
            Answer::Noul { noul, confidence } => {
                close(noul, 0.62);
                close(confidence, 0.62);
            }
            other => panic!("{other:?}"),
        }
        match answer(&Question::noul("x"), &[9, 15], None) {
            Answer::Noul { noul, confidence } => {
                close(noul, 0.38);
                close(confidence, 0.62);
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn noul_with_calibration() {
        match answer(&Question::noul("x"), &[15, 9], Some(2.0)) {
            Answer::Noul { noul, confidence } => {
                close(noul, 0.560_889_816_748_067_1);
                close(confidence, 0.560_889_816_748_067_1);
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn choice_answer() {
        // counts in sorted option order: account, billing, technical
        match answer(&team(), &[0, 6, 2], None) {
            Answer::Choice {
                choice,
                probabilities,
                confidence,
            } => {
                assert_eq!(choice, "billing");
                close(probabilities["account"], 0.052_631_578_947_368_42);
                close(probabilities["billing"], 0.684_210_526_315_789_5);
                close(probabilities["technical"], 0.263_157_894_736_842_1);
                close(confidence, 0.684_210_526_315_789_5);
                close(probabilities.values().sum::<f64>(), 1.0);
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn choice_tie_goes_to_smallest_id() {
        match answer(&team(), &[4, 4, 0], None) {
            Answer::Choice {
                choice, confidence, ..
            } => {
                assert_eq!(choice, "account");
                close(confidence, 0.473_684_210_526_315_76);
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn choice_with_calibration_sharpens() {
        match answer(&team(), &[0, 6, 2], Some(0.5)) {
            Answer::Choice { probabilities, .. } => {
                close(probabilities["billing"], 0.866_666_666_666_666_8);
                close(probabilities.values().sum::<f64>(), 1.0);
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn score_answer() {
        let q = Question::score("Mood?", ["calm", "annoyed", "angry"]);
        match answer(&q, &[1, 6, 1], None) {
            Answer::Score {
                score,
                probabilities,
                legend,
                confidence,
            } => {
                close(score, 1.0);
                close(probabilities["0"], 0.157_894_736_842_105_25);
                close(probabilities["1"], 0.684_210_526_315_789_5);
                close(probabilities["2"], 0.157_894_736_842_105_25);
                assert_eq!(legend["0"], "calm");
                assert_eq!(legend["2"], "angry");
                close(confidence, 0.684_210_526_315_789_5);
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn score_with_calibration_sharpens() {
        let q = Question::score("Mood?", ["calm", "annoyed", "angry"]);
        match answer(&q, &[1, 6, 1], Some(0.5)) {
            Answer::Score {
                score,
                probabilities,
                confidence,
                ..
            } => {
                close(probabilities["0"], 0.048_128_342_245_989_28);
                close(probabilities["1"], 0.903_743_315_508_021_3);
                close(probabilities["2"], 0.048_128_342_245_989_28);
                close(score, 1.0);
                close(confidence, 0.903_743_315_508_021_3);
            }
            other => panic!("{other:?}"),
        }
    }
}
