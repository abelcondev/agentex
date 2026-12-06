//! The ask_user_question tool, ZCode's AskUserQuestion: the model asks the
//! user 1-4 multiple-choice questions and gets the answers back as the tool
//! result. UIs always offer a free-text "Other" answer besides the options.

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::provider::ToolSpec;

pub const TOOL: &str = "ask_user_question";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Question {
    pub question: String,
    /// Very short label, shown as a chip.
    pub header: String,
    pub options: Vec<Choice>,
    #[serde(default, rename = "multiSelect")]
    pub multi_select: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Choice {
    pub label: String,
    #[serde(default)]
    pub description: String,
}

/// One answer per question, in order; `None` when the user skipped it. A
/// multi-select answer is the picked labels joined with ", ".
pub type Answers = Vec<Option<String>>;

pub fn spec() -> ToolSpec {
    ToolSpec {
        name: TOOL.into(),
        description: "\
Use this tool only when you are blocked on a decision that is genuinely the user's to make: one you cannot resolve from the request, the code, or sensible defaults.

Usage notes:
- Users will always be able to pick \"Other\" to type their own answer
- Use multiSelect: true to allow multiple answers to be selected for a question
- If you recommend a specific option, make that the first option in the list and add \"(Recommended)\" at the end of the label

Reserve this for decisions where the user's answer changes what you do next, not for choices with a conventional default or facts you can verify in the codebase yourself. In those cases pick the obvious option, mention it in your response, and proceed."
            .into(),
        schema: json!({
            "type": "object",
            "properties": {
                "questions": {
                    "type": "array",
                    "minItems": 1,
                    "maxItems": 4,
                    "description": "Questions to ask the user (1-4 questions)",
                    "items": {
                        "type": "object",
                        "properties": {
                            "question": { "type": "string", "description": "The complete question to ask the user. Should be clear, specific, and end with a question mark. If multiSelect is true, phrase it accordingly, e.g. \"Which features do you want to enable?\"" },
                            "header": { "type": "string", "description": "Very short label displayed as a chip/tag (max 12 chars). Examples: \"Auth method\", \"Library\", \"Approach\"." },
                            "options": {
                                "type": "array",
                                "minItems": 2,
                                "maxItems": 4,
                                "description": "The available choices for this question. Must have 2-4 options. Each option should be a distinct, mutually exclusive choice (unless multiSelect is enabled). There should be no 'Other' option, that will be provided automatically.",
                                "items": {
                                    "type": "object",
                                    "properties": {
                                        "label": { "type": "string", "description": "The display text for this option. Should be concise (1-5 words)." },
                                        "description": { "type": "string", "description": "Explanation of what this option means or what will happen if chosen." }
                                    },
                                    "required": ["label", "description"],
                                    "additionalProperties": false
                                }
                            },
                            "multiSelect": { "type": "boolean", "description": "Set to true to allow the user to select multiple options instead of just one. Use when choices are not mutually exclusive." }
                        },
                        "required": ["question", "header", "options", "multiSelect"],
                        "additionalProperties": false
                    }
                }
            },
            "required": ["questions"],
            "additionalProperties": false
        }),
    }
}

/// Parses and checks a call's input, with ZCode's rules: 1-4 questions with
/// distinct texts, 2-4 options each with distinct labels, none called "Other".
pub fn parse(input: &Value) -> Result<Vec<Question>> {
    let questions: Vec<Question> = serde_json::from_value(input["questions"].clone())
        .map_err(|e| anyhow::anyhow!("invalid questions: {e}"))?;
    if !(1..=4).contains(&questions.len()) {
        bail!("ask 1-4 questions");
    }
    for (i, q) in questions.iter().enumerate() {
        if q.question.trim().is_empty() {
            bail!("question {} is empty", i + 1);
        }
        if questions[..i].iter().any(|p| p.question == q.question) {
            bail!("question texts must be unique");
        }
        if !(2..=4).contains(&q.options.len()) {
            bail!("question \"{}\" needs 2-4 options", q.question);
        }
        for (j, o) in q.options.iter().enumerate() {
            if o.label.trim().eq_ignore_ascii_case("other") {
                bail!("do not include an Other option; the user can always type their own answer");
            }
            if q.options[..j].iter().any(|p| p.label == o.label) {
                bail!(
                    "option labels must be unique within question \"{}\"",
                    q.question
                );
            }
        }
    }
    Ok(questions)
}

/// One-line description of a call.
pub fn summarize(input: &Value) -> String {
    input["questions"]
        .as_array()
        .map(|qs| {
            qs.iter()
                .filter_map(|q| q["question"].as_str())
                .collect::<Vec<_>>()
                .join(" / ")
        })
        .unwrap_or_default()
}

/// The tool result for the model, worded as ZCode's.
pub fn format_answers(questions: &[Question], answers: &[Option<String>]) -> String {
    let given: Vec<String> = questions
        .iter()
        .zip(answers)
        .filter_map(|(q, a)| {
            let a = a.as_deref()?.trim();
            (!a.is_empty()).then(|| format!("\"{}\"=\"{a}\"", q.question))
        })
        .collect();
    if given.is_empty() {
        return "The user did not provide answers to these questions. Continue using your best judgment; do not treat this as a rejection or invent a user preference.".into();
    }
    let provided = given.join(", ");
    let skipped = questions.len() - given.len();
    if skipped > 0 {
        format!(
            "The user answered some questions and skipped {skipped}. Provided answers: {provided}. Continue with the provided answers and use your best judgment for the unanswered questions; do not invent user preferences."
        )
    } else {
        format!(
            "User has answered your questions: {provided}. You can now continue with the user's answers in mind."
        )
    }
}

/// Reads a typed answer to `q` (for the CLI): option numbers, comma-separated
/// for a multi-select question, pick those labels; anything else is the
/// user's own answer. Empty skips the question.
pub fn parse_typed(q: &Question, line: &str) -> Option<String> {
    let line = line.trim();
    if line.is_empty() {
        return None;
    }
    let picks: Option<Vec<&str>> = line
        .split(',')
        .map(|t| {
            let n: usize = t.trim().parse().ok()?;
            q.options.get(n.checked_sub(1)?).map(|o| o.label.as_str())
        })
        .collect();
    match picks {
        Some(p) if q.multi_select || p.len() == 1 => Some(p.join(", ")),
        _ => Some(line.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn question(multi: bool) -> Question {
        Question {
            question: "Which DB?".into(),
            header: "DB".into(),
            options: ["Postgres", "SQLite", "MySQL"]
                .iter()
                .map(|l| Choice {
                    label: l.to_string(),
                    description: String::new(),
                })
                .collect(),
            multi_select: multi,
        }
    }

    fn input(options: &[&str]) -> Value {
        let options: Vec<Value> = options
            .iter()
            .map(|l| json!({ "label": l, "description": "" }))
            .collect();
        json!({ "questions": [{ "question": "Q?", "header": "H", "options": options, "multiSelect": false }] })
    }

    #[test]
    fn parse_checks_zcode_rules() {
        assert_eq!(parse(&input(&["A", "B"])).unwrap()[0].options.len(), 2);
        assert!(parse(&input(&["A"])).is_err());
        assert!(parse(&input(&["A", "B", "C", "D", "E"])).is_err());
        assert!(parse(&input(&["A", "A"])).is_err());
        assert!(parse(&input(&["A", "other"])).is_err());
        assert!(parse(&json!({ "questions": [] })).is_err());
        assert!(parse(&json!({})).is_err());
        let q = input(&["A", "B"])["questions"][0].clone();
        assert!(parse(&json!({ "questions": [q.clone(), q] })).is_err());
    }

    #[test]
    fn typed_answers() {
        let single = question(false);
        assert_eq!(parse_typed(&single, " 2 "), Some("SQLite".into()));
        assert_eq!(parse_typed(&single, ""), None);
        assert_eq!(parse_typed(&single, "1,2"), Some("1,2".into()));
        assert_eq!(parse_typed(&single, "9"), Some("9".into()));
        assert_eq!(parse_typed(&single, "Mongo"), Some("Mongo".into()));
        let multi = question(true);
        assert_eq!(parse_typed(&multi, "1, 3"), Some("Postgres, MySQL".into()));
    }

    #[test]
    fn answers_are_worded_like_zcode() {
        let mut second = question(false);
        second.question = "Which ORM?".into();
        let qs = [question(false), second];
        assert!(format_answers(&qs, &[None, None]).starts_with("The user did not provide"));
        assert_eq!(
            format_answers(&qs, &[Some("SQLite".into()), Some("Diesel".into())]),
            "User has answered your questions: \"Which DB?\"=\"SQLite\", \"Which ORM?\"=\"Diesel\". You can now continue with the user's answers in mind."
        );
        assert!(
            format_answers(&qs, &[Some("SQLite".into()), Some(" ".into())])
                .starts_with("The user answered some questions and skipped 1.")
        );
    }
}
