//! `--redact`: neutral labels for everything that identifies local work.
use crate::pricing;
use crate::report::ranked_order;
use crate::sources::Session;
use std::collections::HashMap;

/// Longest extension kept; anything longer is more likely part of a name.
const MAX_EXTENSION: usize = 8;

#[derive(Default)]
struct Labels(HashMap<String, usize>);

impl Labels {
    fn number(&mut self, original: &str) -> usize {
        let next = self.0.len() + 1;
        *self.0.entry(original.to_string()).or_insert(next)
    }

    fn file(&mut self, path: &str) -> String {
        let number = self.number(path);
        let name = path.rsplit(['/', '\\']).next().unwrap_or(path);
        match name.rsplit_once('.') {
            Some((stem, extension))
                if !stem.is_empty()
                    && (1..=MAX_EXTENSION).contains(&extension.len())
                    && extension.bytes().all(|b| b.is_ascii_alphanumeric()) =>
            {
                format!("file-{number}.{extension}")
            }
            _ => format!("file-{number}"),
        }
    }
}

/// Priced models keep their plain public name. Any other name was typed in by
/// someone (a local model, a path, a deployment), so it gets a label.
fn model_label(models: &mut Labels, model: &str) -> String {
    if matches!(model, "" | "<synthetic>") {
        model.to_string()
    } else if pricing::price_for(model, 0).is_some() {
        pricing::canonical_id(model)
    } else {
        format!("model-{}", models.number(model))
    }
}

/// Replace project folders, file paths, session ids and unknown model names in
/// place.
///
/// ensures: no original cwd, file name, id or unpriced model name is left in any `Session` field, so
///   nothing rendered from the sessions afterwards can show one; equal originals
///   get equal labels, and the labels depend only on the sessions themselves, so
///   every command gives the same labels for the same logs. `session-N` is the
///   session at rank N of the report.
///
/// Only a short alphanumeric extension of a file survives. Names of priced models,
/// times and amounts are kept.
pub fn redact(sessions: &mut [Session]) {
    let mut ids = Labels::default();
    let mut projects = Labels::default();
    let mut files = Labels::default();
    let mut models = Labels::default();
    // Number in report order first, so the files a report shows come early.
    let order = ranked_order(sessions);
    for session in order.iter().map(|&index| &sessions[index]) {
        ids.number(&session.id);
        if !session.cwd.is_empty() {
            projects.number(&session.cwd);
        }
        if !session.top_reread_file.is_empty() {
            files.number(&session.top_reread_file);
        }
    }
    for index in order {
        let session = &mut sessions[index];
        session.id = format!("session-{}", ids.number(&session.id));
        session.parent = session
            .parent
            .as_ref()
            .map(|id| format!("session-{}", ids.number(id)));
        if !session.cwd.is_empty() {
            session.cwd = format!("project-{}", projects.number(&session.cwd));
        }
        if !session.top_reread_file.is_empty() {
            session.top_reread_file = files.file(&session.top_reread_file);
        }
        session.model = model_label(&mut models, &session.model);
        for model in &mut session.unpriced_models {
            *model = model_label(&mut models, model);
        }
        if let Some(detail) = &mut session.detail {
            for call in &mut detail.calls {
                call.path = files.file(&call.path);
            }
            for response in &mut detail.responses {
                response.model = model_label(&mut models, &response.model);
            }
        }
    }
}

#[cfg(test)]
#[path = "redact_tests.rs"]
mod tests;
