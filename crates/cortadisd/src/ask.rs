//! Questions and plans (#15): how a harness asks, and how the answer goes back.
//!
//! - **Questions** arrive as ACP `elicitation/create` in form mode (the
//!   daemon advertises form elicitation). Claude Code's shim
//!   (`claude-agent-acp`) sends AskUserQuestion that way: one `question_<n>`
//!   field per question (a titled `oneOf`, or an array of `anyOf` for a
//!   multi-select) and a `question_<n>_custom` free-text field beside it.
//!   Codex's shim (`codex-acp`) sends `request_user_input` the same way:
//!   one field per question id, a `oneOf` when it has choices, plus a note
//!   field tagged `_meta.codex.questionId`. Any other form field is a
//!   question of its own (free text, a number, yes or no). Each question
//!   becomes one decision, asked in order; the form is answered once all
//!   are, and cancelled when one is cancelled or times out without an answer.
//! - **Plans** arrive as `session/request_permission` of kind `switch_mode`
//!   carrying the plan (`rawInput.plan`, or the tool call's text): Claude
//!   Code's ExitPlanMode (options `exit-plan-*` and `reject`) and Codex's
//!   plan review (`implement_plan`, `revise_plan`). The decision offers yes,
//!   no and changes; yes picks the harness option that keeps the agent's
//!   `permissions`, no and changes pick its reject option, and changes then
//!   go to the session as its next prompt, within the same turn.

use agent_client_protocol_schema::v1 as acp;
use cortadis_daemon_protocol::agent::Permissions;
use cortadis_daemon_protocol::decision::{DecisionAnswer, DecisionOption, plan};
use serde_json::{Map, Value, json};

/// One question of a form.
#[derive(Debug, Clone, PartialEq)]
pub struct Question {
    /// The form field the answer goes to.
    pub key: String,
    pub prompt: String,
    /// Choices; empty for a free-text question.
    pub choices: Vec<Choice>,
    /// The answer is a list (multi-select).
    pub multi: bool,
    /// `string`, `number`, `integer` or `boolean`: how free text is sent.
    pub kind: String,
    /// The field for an answer in the user's own words, beside the choices.
    pub text_key: Option<String>,
    /// The value the choice field takes beside a free-text answer (Codex's
    /// "None of the above", which is not offered as a choice).
    pub other: Option<Value>,
    /// Index into `choices`.
    pub recommended: Option<usize>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Choice {
    /// What the harness gets back.
    pub value: Value,
    pub label: String,
    pub description: Option<String>,
}

impl Question {
    /// Decision options: `1`, `2`, ... (`yes` / `no` for a boolean).
    pub fn options(&self) -> Vec<DecisionOption> {
        self.choices
            .iter()
            .enumerate()
            .map(|(i, c)| DecisionOption {
                id: self.option_id(i),
                label: c.label.clone(),
                description: c.description.clone(),
            })
            .collect()
    }

    fn option_id(&self, i: usize) -> String {
        if self.kind == "boolean" {
            if i == 0 { "yes" } else { "no" }.to_string()
        } else {
            (i + 1).to_string()
        }
    }

    pub fn recommended_id(&self) -> Option<String> {
        self.recommended.map(|i| self.option_id(i))
    }

    pub fn allow_text(&self) -> bool {
        self.choices.is_empty() || self.text_key.is_some()
    }

    /// Put an answer into the form content. False: no answer (cancelled).
    pub fn fill(&self, a: &DecisionAnswer, content: &mut Map<String, Value>) -> bool {
        let text = a.text.as_deref().map(str::trim).filter(|t| !t.is_empty());
        let choice = a.option.as_deref().and_then(|o| {
            (0..self.choices.len())
                .find(|i| self.option_id(*i) == o)
                .map(|i| self.choices[i].value.clone())
        });
        if choice.is_none() && text.is_none() {
            return false;
        }
        if let Some(v) = choice.or_else(|| self.other.clone()) {
            let v = if self.multi { json!([v]) } else { v };
            content.insert(self.key.clone(), v);
        }
        if let Some(t) = text {
            match (&self.text_key, self.choices.is_empty()) {
                (Some(k), _) => {
                    content.insert(k.clone(), json!(t));
                }
                (None, true) => {
                    content.insert(self.key.clone(), typed(&self.kind, t));
                }
                (None, false) => {}
            }
        }
        true
    }
}

/// The choice codex-acp adds to a question that takes an answer of one's own.
const CODEX_OTHER: &str = "None of the above";

/// The session log line before a plan's changes go to the harness.
pub const REVISING: &str = "-- revising the plan";

fn typed(kind: &str, t: &str) -> Value {
    match kind {
        "integer" => t
            .parse::<i64>()
            .map(Value::from)
            .unwrap_or_else(|_| json!(t)),
        "number" => t
            .parse::<f64>()
            .map(Value::from)
            .unwrap_or_else(|_| json!(t)),
        "boolean" => match t.to_ascii_lowercase().as_str() {
            "yes" | "y" | "true" => json!(true),
            "no" | "n" | "false" => json!(false),
            _ => json!(t),
        },
        _ => json!(t),
    }
}

fn text(v: &Value, k: &str) -> Option<String> {
    v.get(k)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// Choices of a field: a titled `oneOf` / `anyOf` or a plain `enum`.
fn choices_of(p: &Value) -> Option<Vec<Choice>> {
    let titled = p.get("oneOf").or_else(|| p.get("anyOf"));
    if let Some(list) = titled.and_then(Value::as_array) {
        let v: Vec<Choice> = list
            .iter()
            .filter_map(|o| {
                let value = o.get("const")?.clone();
                let label = text(o, "title").unwrap_or_else(|| match &value {
                    Value::String(s) => s.clone(),
                    v => v.to_string(),
                });
                Some(Choice {
                    value,
                    label,
                    description: text(o, "description"),
                })
            })
            .collect();
        return (!v.is_empty()).then_some(v);
    }
    let list = p.get("enum").and_then(Value::as_array)?;
    let v: Vec<Choice> = list
        .iter()
        .map(|x| Choice {
            value: x.clone(),
            label: x
                .as_str()
                .map(str::to_string)
                .unwrap_or_else(|| x.to_string()),
            description: None,
        })
        .collect();
    (!v.is_empty()).then_some(v)
}

/// The choice field a free-text field belongs to, if it says so.
fn companion_of<'a>(key: &str, p: &Value, choice_keys: &'a [String]) -> Option<&'a String> {
    let tagged = p.pointer("/_meta/codex/questionId").and_then(Value::as_str);
    choice_keys.iter().find(|c| {
        tagged == Some(c.as_str()) || key == format!("{c}_custom") || key == format!("{c}_note")
    })
}

/// The questions of a form elicitation, in field order.
pub fn questions(message: &str, schema: &Value) -> Vec<Question> {
    let Some(props) = schema.get("properties").and_then(Value::as_object) else {
        return Vec::new();
    };
    let default_of = |p: &Value| p.get("default").cloned();
    // Choice fields first, so free-text fields can find theirs.
    let mut choice_keys = Vec::new();
    for (k, p) in props {
        let ty = p.get("type").and_then(Value::as_str).unwrap_or("string");
        let has = match ty {
            "array" => p.get("items").and_then(choices_of).is_some(),
            "boolean" => true,
            _ => choices_of(p).is_some(),
        };
        if has {
            choice_keys.push(k.clone());
        }
    }
    let mut out: Vec<Question> = Vec::new();
    let mut texts: Vec<(String, String)> = Vec::new();
    for (k, p) in props {
        let ty = p
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("string")
            .to_string();
        let title = text(p, "title");
        let desc = text(p, "description");
        let codex = p.pointer("/_meta/codex").is_some();
        // Codex puts the question in the title and the header in the
        // description; Claude Code the other way round. Else the longer one.
        let claude = props.contains_key(&format!("{k}_custom")) && k.starts_with("question_");
        let mut prompt = match (&title, &desc) {
            (Some(t), Some(_)) if codex => t.clone(),
            (Some(_), Some(d)) if claude => d.clone(),
            (Some(t), Some(d)) => {
                if d.len() > t.len() {
                    d.clone()
                } else {
                    t.clone()
                }
            }
            (Some(t), None) => t.clone(),
            (None, Some(d)) => d.clone(),
            (None, None) => k.clone(),
        };
        if !choice_keys.contains(k) {
            if let Some(c) = companion_of(k, p, &choice_keys) {
                texts.push((c.clone(), k.clone()));
                continue;
            }
            out.push(Question {
                key: k.clone(),
                prompt,
                choices: Vec::new(),
                multi: false,
                kind: ty,
                text_key: None,
                other: None,
                recommended: None,
            });
            continue;
        }
        let (choices, multi) = match ty.as_str() {
            "array" => (
                p.get("items").and_then(choices_of).unwrap_or_default(),
                true,
            ),
            "boolean" => (
                vec![
                    Choice {
                        value: json!(true),
                        label: "Yes".into(),
                        description: None,
                    },
                    Choice {
                        value: json!(false),
                        label: "No".into(),
                        description: None,
                    },
                ],
                false,
            ),
            _ => (choices_of(p).unwrap_or_default(), false),
        };
        let default = default_of(p);
        let recommended = choices
            .iter()
            .position(|c| c.label.to_ascii_lowercase().contains("(recommended)"))
            .or_else(|| {
                let d = default.as_ref()?;
                let d = d.as_array().and_then(|a| a.first()).unwrap_or(d);
                choices.iter().position(|c| &c.value == d)
            });
        if prompt == *k {
            prompt = message.to_string();
        }
        out.push(Question {
            key: k.clone(),
            prompt,
            choices,
            multi,
            kind: ty,
            text_key: None,
            other: None,
            recommended,
        });
    }
    for (c, t) in texts {
        if let Some(q) = out.iter_mut().find(|q| q.key == c) {
            q.text_key = Some(t);
            let codex_other = props
                .get(&c)
                .and_then(|p| p.pointer("/_meta/codex/isOther"))
                .and_then(Value::as_bool)
                == Some(true);
            if codex_other
                && q.choices.len() > 1
                && let Some(i) = q.choices.iter().position(|x| x.value == CODEX_OTHER)
            {
                q.other = Some(q.choices.remove(i).value);
                q.recommended = match q.recommended {
                    Some(r) if r == i => None,
                    Some(r) if r > i => Some(r - 1),
                    r => r,
                };
            }
        }
    }
    // One question: the form's message is the question (Claude: the field
    // title is only a header), except from Codex, whose message is a generic
    // line and whose field carries the question.
    if out.len() == 1
        && !message.trim().is_empty()
        && props
            .get(&out[0].key)
            .is_some_and(|p| p.pointer("/_meta/codex").is_none())
    {
        out[0].prompt = message.trim().to_string();
    }
    out
}

/// The plan text of a plan-approval permission request, if it is one.
pub fn plan_of(req: &acp::RequestPermissionRequest) -> Option<String> {
    let f = &req.tool_call.fields;
    let kind = f.kind.as_ref().map(crate::session::word);
    let plan_options = req.options.iter().any(|o| {
        let id = o.option_id.0.as_ref();
        id.starts_with("exit-plan-") || id == "implement_plan"
    });
    if kind.as_deref() != Some("switch_mode") && !plan_options {
        return None;
    }
    let from_input = f
        .raw_input
        .as_ref()
        .and_then(|v| v.get("plan"))
        .and_then(Value::as_str)
        .map(str::to_string);
    let from_content = || {
        let c = serde_json::to_value(f.content.as_ref()?).ok()?;
        let t: Vec<String> = c
            .as_array()?
            .iter()
            .filter_map(|b| b.pointer("/content/text").and_then(Value::as_str))
            .map(str::to_string)
            .collect();
        (!t.is_empty()).then(|| t.join("\n\n"))
    };
    let plan = from_input.or_else(from_content)?;
    let has = |k: &[&str]| {
        req.options
            .iter()
            .any(|o| k.contains(&crate::session::word(&o.kind).as_str()))
    };
    (!plan.trim().is_empty()
        && has(&["allow_once", "allow_always"])
        && has(&["reject_once", "reject_always"]))
    .then_some(plan)
}

/// The harness options for yes and no on a plan.
pub fn plan_answers(req: &acp::RequestPermissionRequest, p: Permissions) -> (String, String) {
    let kind = |o: &acp::PermissionOption| crate::session::word(&o.kind);
    let ids: Vec<(String, String)> = req
        .options
        .iter()
        .map(|o| (o.option_id.0.to_string(), kind(o)))
        .collect();
    // Claude Code's approve options set the mode the session goes on in:
    // keep the agent's permissions.
    let want: &[&str] = match p {
        Permissions::Ask => &["exit-plan-default"],
        Permissions::AutoEdits => &["exit-plan-accept-edits"],
        Permissions::Auto => &["exit-plan-bypass", "exit-plan-auto"],
    };
    let yes = want
        .iter()
        .find_map(|w| ids.iter().find(|(id, _)| id == w))
        .or_else(|| ids.iter().find(|(_, k)| k == "allow_once"))
        .or_else(|| ids.iter().find(|(_, k)| k.starts_with("allow")))
        .map(|(id, _)| id.clone())
        .unwrap_or_default();
    let no = ids
        .iter()
        .find(|(_, k)| k == "reject_once")
        .or_else(|| ids.iter().find(|(_, k)| k.starts_with("reject")))
        .map(|(id, _)| id.clone())
        .unwrap_or_default();
    (yes, no)
}

/// The options of a plan decision.
pub fn plan_options() -> Vec<DecisionOption> {
    let o = |id: &str, label: &str, d: &str| DecisionOption {
        id: id.into(),
        label: label.into(),
        description: Some(d.into()),
    };
    vec![
        o(
            plan::YES,
            "Yes, go ahead",
            "Approve the plan; the agent starts on it",
        ),
        o(
            plan::NO,
            "No, keep planning",
            "Reject the plan; the agent keeps planning",
        ),
        o(
            plan::CHANGES,
            "Change it",
            "Reject with what to change (text); the agent revises the plan",
        ),
    ]
}

/// What a plan answer means: approve, or reject with the changes (if any).
/// None: cancelled.
pub fn plan_verdict(a: &DecisionAnswer) -> Option<Result<(), Option<String>>> {
    let text = a
        .text
        .as_deref()
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .map(str::to_string);
    match a.option.as_deref() {
        Some(plan::YES) => Some(Ok(())),
        Some(plan::NO) => Some(Err(None)),
        Some(_) => Some(Err(text)),
        None if text.is_some() => Some(Err(text)),
        None => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn answer(option: Option<&str>, text: Option<&str>) -> DecisionAnswer {
        DecisionAnswer {
            option: option.map(Into::into),
            text: text.map(Into::into),
            by: "owner".into(),
            via: "cli".into(),
            at: 0,
        }
    }

    /// claude-agent-acp's AskUserQuestion form (one question).
    fn claude_one() -> Value {
        json!({"type": "object", "properties": {
            "question_0": {"type": "string", "title": "Database", "oneOf": [
                {"const": "Postgres (Recommended)", "title": "Postgres (Recommended)", "description": "Scales"},
                {"const": "SQLite", "title": "SQLite"},
            ]},
            "question_0_custom": {"type": "string", "title": "Other", "description": "Type your own answer, or add a note to the option you chose above (optional)."},
        }})
    }

    #[test]
    fn claude_ask_user_question() {
        let qs = questions("Which database?", &claude_one());
        assert_eq!(qs.len(), 1);
        let q = &qs[0];
        assert_eq!(q.prompt, "Which database?");
        assert_eq!(q.text_key.as_deref(), Some("question_0_custom"));
        assert_eq!(q.recommended_id().as_deref(), Some("1"));
        let ids: Vec<String> = q.options().into_iter().map(|o| o.id).collect();
        assert_eq!(ids, ["1", "2"]);
        assert!(q.allow_text());

        let mut c = Map::new();
        assert!(q.fill(&answer(Some("2"), None), &mut c));
        assert_eq!(Value::Object(c), json!({"question_0": "SQLite"}));
        let mut c = Map::new();
        assert!(q.fill(&answer(None, Some(" MySQL ")), &mut c));
        assert_eq!(Value::Object(c), json!({"question_0_custom": "MySQL"}));
        assert!(!q.fill(&answer(None, None), &mut Map::new()));
    }

    #[test]
    fn claude_two_questions_and_multi_select() {
        let schema = json!({"type": "object", "properties": {
            "question_0": {"type": "string", "title": "Db", "description": "Which database?", "oneOf": [{"const": "a", "title": "a"}]},
            "question_0_custom": {"type": "string", "title": "Other"},
            "question_1": {"type": "array", "title": "Features", "description": "Which features?", "items": {"anyOf": [{"const": "x", "title": "x"}, {"const": "y", "title": "y"}]}},
            "question_1_custom": {"type": "string", "title": "Other"},
        }});
        let qs = questions("Please answer the following questions.", &schema);
        assert_eq!(qs.len(), 2);
        assert_eq!(qs[0].prompt, "Which database?");
        assert_eq!(qs[1].prompt, "Which features?");
        assert!(qs[1].multi);
        let mut c = Map::new();
        assert!(qs[1].fill(&answer(Some("2"), Some("z")), &mut c));
        assert_eq!(
            Value::Object(c),
            json!({"question_1": ["y"], "question_1_custom": "z"})
        );
    }

    /// codex-acp's request_user_input form.
    #[test]
    fn codex_request_user_input() {
        let schema = json!({"type": "object", "properties": {
            "env": {"type": "string", "title": "Which environment should I deploy to?", "description": "Env",
                "oneOf": [{"const": "Staging", "title": "Staging"}, {"const": "None of the above", "title": "None of the above"}],
                "_meta": {"codex": {"isOther": true, "isSecret": false}}},
            "env_note": {"type": "string", "title": "Additional answer or note",
                "_meta": {"codex": {"questionId": "env", "role": "user_note", "isSecret": false}}},
            "name": {"type": "string", "title": "Name it?", "description": "Service name",
                "_meta": {"codex": {"isOther": false, "isSecret": false}}},
        }, "required": ["env", "name"]});
        let qs = questions("Codex needs your input to continue.", &schema);
        assert_eq!(qs.len(), 2);
        assert_eq!(qs[0].prompt, "Which environment should I deploy to?");
        assert_eq!(qs[0].text_key.as_deref(), Some("env_note"));
        assert_eq!(qs[0].recommended, None);
        // "None of the above" only points at the note field: it goes back
        // beside a free-text answer.
        assert_eq!(qs[0].choices.len(), 1);
        let mut c = Map::new();
        assert!(qs[0].fill(&answer(None, Some("canary")), &mut c));
        assert_eq!(
            Value::Object(c),
            json!({"env": "None of the above", "env_note": "canary"})
        );
        assert_eq!(qs[1].prompt, "Name it?");
        assert!(qs[1].choices.is_empty() && qs[1].allow_text());
        let mut c = Map::new();
        assert!(qs[1].fill(&answer(None, Some("billing")), &mut c));
        assert_eq!(Value::Object(c), json!({"name": "billing"}));
    }

    #[test]
    fn booleans_numbers_and_defaults() {
        let schema = json!({"type": "object", "properties": {
            "ok": {"type": "boolean", "title": "Proceed?"},
            "n": {"type": "integer", "title": "How many?"},
            "c": {"type": "string", "title": "Color", "enum": ["red", "blue"], "default": "blue"},
        }});
        let qs = questions("x", &schema);
        assert_eq!(qs[0].options()[0].id, "yes");
        assert_eq!(qs[2].recommended_id().as_deref(), Some("2"));
        let mut c = Map::new();
        assert!(qs[0].fill(&answer(Some("no"), None), &mut c));
        assert!(qs[1].fill(&answer(None, Some("3")), &mut c));
        assert_eq!(Value::Object(c), json!({"ok": false, "n": 3}));
    }

    fn req(v: Value) -> acp::RequestPermissionRequest {
        serde_json::from_value(v).unwrap()
    }

    #[test]
    fn claude_exit_plan_mode() {
        let r = req(json!({
            "sessionId": "s",
            "toolCall": {"toolCallId": "t", "title": "Ready to code?", "kind": "switch_mode", "rawInput": {"plan": "1. Do it"}},
            "options": [
                {"optionId": "exit-plan-auto", "name": "Yes, and use auto mode", "kind": "allow_always"},
                {"optionId": "exit-plan-bypass", "name": "Yes, and bypass permissions", "kind": "allow_always"},
                {"optionId": "exit-plan-default", "name": "Yes, manually approve edits", "kind": "allow_once"},
                {"optionId": "reject", "name": "No, keep planning", "kind": "reject_once"},
            ],
        }));
        assert_eq!(plan_of(&r).as_deref(), Some("1. Do it"));
        assert_eq!(
            plan_answers(&r, Permissions::Ask),
            ("exit-plan-default".into(), "reject".into())
        );
        assert_eq!(plan_answers(&r, Permissions::Auto).0, "exit-plan-bypass");
        // No accept-edits option offered: the manual one.
        assert_eq!(
            plan_answers(&r, Permissions::AutoEdits).0,
            "exit-plan-default"
        );
    }

    #[test]
    fn codex_plan_review_and_not_a_plan() {
        let r = req(json!({
            "sessionId": "s",
            "toolCall": {"toolCallId": "plan-review:1", "title": "Implement this plan?", "kind": "switch_mode",
                "content": [{"type": "content", "content": {"type": "text", "text": "# Plan"}}]},
            "options": [
                {"optionId": "implement_plan", "name": "Yes, implement this plan", "kind": "allow_once"},
                {"optionId": "revise_plan", "name": "No, and tell Codex what to do differently", "kind": "reject_once"},
            ],
        }));
        assert_eq!(plan_of(&r).as_deref(), Some("# Plan"));
        assert_eq!(
            plan_answers(&r, Permissions::Auto),
            ("implement_plan".into(), "revise_plan".into())
        );
        // EnterPlanMode: switch_mode, no plan.
        let r = req(json!({
            "sessionId": "s",
            "toolCall": {"toolCallId": "t", "title": "Plan mode", "kind": "switch_mode", "rawInput": {}},
            "options": [
                {"optionId": "allow-once", "name": "Yes", "kind": "allow_once"},
                {"optionId": "reject", "name": "No", "kind": "reject_once"},
            ],
        }));
        assert_eq!(plan_of(&r), None);
    }

    #[test]
    fn plan_verdicts() {
        assert_eq!(plan_verdict(&answer(Some("yes"), None)), Some(Ok(())));
        assert_eq!(
            plan_verdict(&answer(Some("no"), Some("x"))),
            Some(Err(None))
        );
        assert_eq!(
            plan_verdict(&answer(Some("changes"), Some(" use sqlite "))),
            Some(Err(Some("use sqlite".into())))
        );
        assert_eq!(
            plan_verdict(&answer(None, Some("smaller"))),
            Some(Err(Some("smaller".into())))
        );
        assert_eq!(plan_verdict(&answer(None, None)), None);
    }
}
