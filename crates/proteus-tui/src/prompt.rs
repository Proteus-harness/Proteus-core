//! The complete pending watch is authoritative, independent of transcript
//! snapshots. Keep form edits across unrelated updates, never across IDs.
use std::collections::BTreeSet;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use proteus_contracts::{
    app_protocol::{AppApprovalRequest, AppPendingRequests, StdioRequest},
    contracts::{
        ApprovalCacheScope, UserInputAnswer, UserInputQuestion, UserInputRequest, UserInputResponse,
    },
};

use crate::text::Editor;

pub(crate) enum Prompt {
    Approval {
        request: Box<AppApprovalRequest>,
        allow: bool,
    },
    Input(Box<Form>),
}

pub(crate) struct Form {
    pub request: UserInputRequest,
    pub step: usize,
    fields: Vec<Field>,
}

#[derive(Default)]
pub(crate) struct Field {
    pub index: usize,
    pub selected: BTreeSet<usize>,
    pub custom: Editor,
}

impl Prompt {
    pub fn update(current: &mut Option<Self>, pending: AppPendingRequests) {
        // An unrelated request must not interrupt a partially filled form.
        // Request IDs and their contents are immutable in the live Core.
        let still_pending = match current {
            Some(Self::Approval { request, .. }) => pending
                .approvals
                .iter()
                .any(|next| next.approval_id == request.approval_id),
            Some(Self::Input(form)) => pending
                .user_inputs
                .iter()
                .any(|next| next.request_id == form.request.request_id),
            None => false,
        };
        if still_pending {
            return;
        }
        *current = if let Some(request) = pending.approvals.into_iter().next() {
            Some(Self::Approval {
                request: Box::new(request),
                allow: false,
            })
        } else if let Some(request) = pending.user_inputs.into_iter().next() {
            let fields = request.questions.iter().map(|_| Field::default()).collect();
            Some(Self::Input(Box::new(Form {
                request,
                step: 0,
                fields,
            })))
        } else {
            None
        };
    }

    pub fn id(&self) -> &str {
        match self {
            Self::Approval { request, .. } => &request.approval_id,
            Self::Input(form) => &form.request.request_id,
        }
    }

    pub fn paste(&mut self, text: &str) {
        if let Self::Input(form) = self
            && let Some(question) = form.request.questions.get(form.step)
            && custom_allowed(question)
        {
            let field = &mut form.fields[form.step];
            field.index = question.options.len();
            field.custom.paste(text);
        }
    }

    pub fn key(&mut self, key: KeyEvent) -> Option<StdioRequest> {
        use KeyCode::*;
        match self {
            Self::Approval { request, allow } => {
                match key.code {
                    Right => *allow = true,
                    Left => *allow = false,
                    Tab | BackTab => *allow = !*allow,
                    Enter | Esc => {
                        return Some(StdioRequest::Approval {
                            id: None,
                            approval_id: request.approval_id.clone(),
                            approved: key.code == Enter && *allow,
                            note: None,
                            cache: ApprovalCacheScope::None,
                        });
                    }
                    _ => {}
                }
                None
            }
            Self::Input(form) => form.key(key).map(|response| StdioRequest::UserInput {
                id: None,
                request_id: form.request.request_id.clone(),
                response,
            }),
        }
    }
}

pub(crate) fn custom_allowed(question: &UserInputQuestion) -> bool {
    question.is_other || question.options.is_empty()
}

impl Form {
    pub fn current(&self) -> Option<(&UserInputQuestion, &Field)> {
        Some((
            self.request.questions.get(self.step)?,
            &self.fields[self.step],
        ))
    }

    fn key(&mut self, key: KeyEvent) -> Option<UserInputResponse> {
        use KeyCode::*;
        if key.code == Esc {
            return Some(UserInputResponse::empty());
        }
        let Some(question) = self.request.questions.get(self.step) else {
            return (key.code == Enter).then(UserInputResponse::empty);
        };
        let field = &mut self.fields[self.step];
        let count = question.options.len() + usize::from(custom_allowed(question));
        match key.code {
            Up => field.index = (field.index + count - 1) % count,
            Down | Tab => field.index = (field.index + 1) % count,
            BackTab => self.step = self.step.saturating_sub(1),
            Char(' ') if question.multi_select && field.index < question.options.len() => {
                field.toggle();
            }
            Enter
                if !key
                    .modifiers
                    .intersects(KeyModifiers::ALT | KeyModifiers::SHIFT) =>
            {
                if field.answers(question).is_empty() {
                    return None;
                }
                if self.step + 1 < self.fields.len() {
                    self.step += 1;
                } else {
                    let answers = self
                        .request
                        .questions
                        .iter()
                        .zip(&self.fields)
                        .map(|(q, f)| (q.id.clone(), UserInputAnswer::new(f.answers(q))))
                        .collect();
                    return Some(UserInputResponse::new(answers));
                }
            }
            _ if custom_allowed(question) && field.custom.key(key) => {
                field.index = question.options.len();
            }
            _ => {}
        }
        None
    }
}

impl Field {
    fn toggle(&mut self) {
        if !self.selected.insert(self.index) {
            self.selected.remove(&self.index);
        }
    }

    fn answers(&self, question: &UserInputQuestion) -> Vec<String> {
        let mut answers = Vec::new();
        if question.multi_select {
            for &choice in &self.selected {
                answers.push(question.options[choice].label.clone());
            }
        }
        if (question.multi_select || self.index == question.options.len())
            && !self.custom.text.trim().is_empty()
        {
            answers.push(self.custom.text.clone());
        }
        if answers.is_empty()
            && let Some(choice) = question.options.get(self.index)
        {
            answers.push(choice.label.clone());
        }
        answers
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proteus_contracts::{
        contracts::UserInputQuestionOption,
        domain::{ToolCall, new_session_id},
    };

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    #[test]
    fn approval_requires_explicit_selection_and_never_caches() {
        let mut pending = AppPendingRequests::new(new_session_id(), "test".into());
        pending.approvals.push(AppApprovalRequest::new(
            "one".into(),
            ToolCall::new("id", "fixture", serde_json::json!({})),
            "/".into(),
            "reason".into(),
            None,
        ));
        let mut prompt = None;
        Prompt::update(&mut prompt, pending.clone());
        let active = prompt.as_mut().unwrap();
        active.paste("yes\n");
        active.key(key(KeyCode::Char('y')));
        assert!(matches!(
            active.key(key(KeyCode::Enter)),
            Some(StdioRequest::Approval {
                approved: false,
                cache: ApprovalCacheScope::None,
                ..
            })
        ));
        active.key(key(KeyCode::Right));
        assert!(matches!(
            active.key(key(KeyCode::Enter)),
            Some(StdioRequest::Approval {
                approved: true,
                cache: ApprovalCacheScope::None,
                ..
            })
        ));
        pending.approvals[0].approval_id = "two".into();
        Prompt::update(&mut prompt, pending);
        assert!(matches!(
            prompt.unwrap().key(key(KeyCode::Enter)),
            Some(StdioRequest::Approval {
                approved: false,
                ..
            })
        ));
    }

    #[test]
    fn questions_support_multiple_explicit_choices_and_a_separate_masked_field() {
        let mut pending = AppPendingRequests::new(new_session_id(), "test".into());
        let options = ["A", "B", "C"]
            .into_iter()
            .map(|label| UserInputQuestionOption::new(label, ""))
            .collect();
        pending.user_inputs.push(UserInputRequest::new(
            "request",
            "/".into(),
            vec![
                UserInputQuestion::new("one", "", "?", options)
                    .with_multi_select(true)
                    .with_other(false),
                UserInputQuestion::new("two", "", "?", vec![]).with_secret(true),
            ],
        ));
        let mut prompt = None;
        Prompt::update(&mut prompt, pending.clone());
        let active = prompt.as_mut().unwrap();
        active.paste("not an option");
        for code in [
            KeyCode::Char(' '),
            KeyCode::Up,
            KeyCode::Char(' '),
            KeyCode::Enter,
        ] {
            assert!(active.key(key(code)).is_none());
        }
        active.paste("テスト");
        Prompt::update(&mut prompt, pending);
        let Some(StdioRequest::UserInput { response, .. }) =
            prompt.unwrap().key(key(KeyCode::Enter))
        else {
            panic!()
        };
        assert_eq!(response.answers["one"].answers, ["A", "C"]);
        assert_eq!(response.answers["two"].answers, ["テスト"]);
    }
}
