//! `--redact`: neutral labels for everything that identifies local work.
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

/// Replace project folders, file paths and session ids in place.
///
/// ensures: no original cwd, file name or id is left in any `Session` field, so
///   nothing rendered from the sessions afterwards can show one; equal originals
///   get equal labels, and the labels depend only on the sessions themselves, so
///   every command gives the same labels for the same logs. `session-N` is the
///   session at rank N of the report.
///
/// Only a short alphanumeric extension of a file survives. Model names, times and
/// amounts are kept.
pub fn redact(sessions: &mut [Session]) {
    let mut ids = Labels::default();
    let mut projects = Labels::default();
    let mut files = Labels::default();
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
        for call in session.detail.iter_mut().flat_map(|d| &mut d.calls) {
            call.path = files.file(&call.path);
        }
    }
}

#[cfg(test)]
#[path = "redact_tests.rs"]
mod tests;
