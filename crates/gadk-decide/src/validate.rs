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

//! Request validation shared by every backend.

use crate::{DecideError, DecisionInput, DecisionRequest, Question};

const MAX_OPTIONS: usize = 255;

/// Checks `req` against the rules every backend shares: at least one question, non-empty input
/// text, question IDs of 1–64 characters of `[A-Za-z0-9_-]`, non-empty instructions and
/// paraphrases, 2–255 choice options with valid option IDs, and 2–255 non-empty score levels.
pub fn validate(req: &DecisionRequest) -> Result<(), DecideError> {
    if req.questions.is_empty() {
        return Err(invalid("the request has no questions"));
    }
    let has_text = req.input.iter().any(|i| match i {
        DecisionInput::Text(t) => !t.trim().is_empty(),
    });
    if !has_text {
        return Err(invalid("the input has no text"));
    }
    for (id, question) in &req.questions {
        check_question(id, question)?;
    }
    Ok(())
}

fn invalid(message: impl Into<String>) -> DecideError {
    DecideError::Invalid(message.into())
}

fn valid_id(id: &str) -> bool {
    (1..=64).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn valid_option_id(option: &str) -> bool {
    !option.is_empty()
        && option.len() <= 128
        && !option.chars().any(char::is_control)
        && option.trim() == option
}

fn check_question(id: &str, question: &Question) -> Result<(), DecideError> {
    if !valid_id(id) {
        return Err(invalid(format!(
            "question id {id:?} must be 1 to 64 characters of A-Z, a-z, 0-9, '_' or '-'"
        )));
    }
    if question.instructions().trim().is_empty() {
        return Err(invalid(format!("question {id:?}: instructions are empty")));
    }
    for (i, p) in question.paraphrases().iter().enumerate() {
        if p.trim().is_empty() {
            return Err(invalid(format!("question {id:?}: paraphrase {i} is empty")));
        }
    }
    match question {
        Question::Noul { .. } => {}
        Question::Choice { criteria, .. } => {
            let n = criteria.len();
            if !(2..=MAX_OPTIONS).contains(&n) {
                return Err(invalid(format!(
                    "question {id:?}: choice needs 2 to 255 options, got {n}"
                )));
            }
            if let Some(bad) = criteria.keys().find(|o| !valid_option_id(o)) {
                return Err(invalid(format!(
                    "question {id:?}: option id {bad:?} must be non-empty, at most 128 bytes, \
                     without control characters or leading or trailing whitespace"
                )));
            }
        }
        Question::Score { criteria, .. } => {
            let n = criteria.len();
            if !(2..=MAX_OPTIONS).contains(&n) {
                return Err(invalid(format!(
                    "question {id:?}: score needs 2 to 255 levels, got {n}"
                )));
            }
            if let Some(k) = criteria.iter().position(|l| l.trim().is_empty()) {
                return Err(invalid(format!("question {id:?}: level {k} is empty")));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;

    fn err(req: DecisionRequest) -> String {
        match validate(&req) {
            Err(DecideError::Invalid(m)) => m,
            other => panic!("expected Invalid, got {other:?}"),
        }
    }

    fn one(id: &str, q: Question) -> DecisionRequest {
        DecisionRequest::new("ticket").question(id, q)
    }

    #[test]
    fn valid_request_passes() {
        let req = DecisionRequest::new("ticket")
            .question(
                "urgent",
                Question::noul("Urgent?").with_paraphrases(["Needs action?"]),
            )
            .question(
                "team",
                Question::choice("Team?", [("billing", ""), ("account", "")]),
            )
            .question("mood", Question::score("Mood?", ["calm", "angry"]));
        validate(&req).unwrap();
    }

    #[test]
    fn no_questions() {
        assert_eq!(
            err(DecisionRequest::new("ticket")),
            "the request has no questions"
        );
    }

    #[test]
    fn empty_input() {
        let req = DecisionRequest::new("  ").question("q", Question::noul("x"));
        assert_eq!(err(req), "the input has no text");
        let req = DecisionRequest::from_inputs(vec![]).question("q", Question::noul("x"));
        assert_eq!(err(req), "the input has no text");
    }

    #[test]
    fn bad_id_characters() {
        assert_eq!(
            err(one("bad id", Question::noul("x"))),
            "question id \"bad id\" must be 1 to 64 characters of A-Z, a-z, 0-9, '_' or '-'"
        );
    }

    #[test]
    fn id_too_long() {
        let id = "a".repeat(65);
        assert_eq!(
            err(one(&id, Question::noul("x"))),
            format!("question id \"{id}\" must be 1 to 64 characters of A-Z, a-z, 0-9, '_' or '-'")
        );
        validate(&one(&"a".repeat(64), Question::noul("x"))).unwrap();
    }

    #[test]
    fn empty_instructions() {
        assert_eq!(
            err(one("q", Question::noul(" "))),
            "question \"q\": instructions are empty"
        );
    }

    #[test]
    fn empty_paraphrase() {
        let q = Question::noul("x").with_paraphrases(["ok", ""]);
        assert_eq!(err(one("q", q)), "question \"q\": paraphrase 1 is empty");
    }

    #[test]
    fn choice_option_count() {
        assert_eq!(
            err(one("q", Question::choice("x", [("a", "")]))),
            "question \"q\": choice needs 2 to 255 options, got 1"
        );
        let many = (0..256).map(|i| (format!("o{i}"), String::new()));
        assert_eq!(
            err(one("q", Question::choice("x", many))),
            "question \"q\": choice needs 2 to 255 options, got 256"
        );
    }

    #[test]
    fn bad_option_ids() {
        let msg = |o: &str| {
            format!(
                "question \"q\": option id {o:?} must be non-empty, at most 128 bytes, without \
                 control characters or leading or trailing whitespace"
            )
        };
        for bad in ["", " a", "a ", "a\nb"] {
            assert_eq!(
                err(one("q", Question::choice("x", [(bad, ""), ("ok", "")]))),
                msg(bad)
            );
        }
        let long = "o".repeat(129);
        assert_eq!(
            err(one(
                "q",
                Question::choice("x", [(long.as_str(), ""), ("ok", "")])
            )),
            msg(&long)
        );
    }

    #[test]
    fn score_levels() {
        assert_eq!(
            err(one("q", Question::score("x", ["only"]))),
            "question \"q\": score needs 2 to 255 levels, got 1"
        );
        assert_eq!(
            err(one("q", Question::score("x", vec!["l"; 256]))),
            "question \"q\": score needs 2 to 255 levels, got 256"
        );
        assert_eq!(
            err(one("q", Question::score("x", ["calm", " "]))),
            "question \"q\": level 1 is empty"
        );
    }
}
