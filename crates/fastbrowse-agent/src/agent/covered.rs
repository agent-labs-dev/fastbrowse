//! Actions the browser refused because something covered their target, offered again once the page changes.

use fastbrowse_core::models::Operation;
use fastbrowse_core::page::Observation;
use fastbrowse_core::py::text;

use crate::policy::takes;

use super::helpers::describe;

/// An action the browser refused because something covered its target.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Covered {
    pub operation: Operation,
    pub label: String,
    /// The observed target, distinct from any later control with the same label.
    pub target_id: String,
}

/// Name the covered actions whose target is still on the page once a performed action changed it, since that action
/// may have removed the cover, and forget the rest. A change the browser made while refusing one, as leaving the field a
/// cover came from, removed no cover.
pub(super) fn uncover(covered: &mut Vec<Covered>, before: &Observation, after: &Observation, summary: &mut String) {
    // Closing a route-backed overlay can change the URL while keeping the same document and control.
    let same_page =
        before.document_key == after.document_key && (!before.document_key.is_empty() || before.url == after.url);
    let available: Vec<String> = std::mem::take(covered)
        .into_iter()
        .filter(|action| {
            same_page
                && after.controls.iter().any(|control| {
                    control.id == action.target_id
                        && takes(control, action.operation)
                        && describe(control) == action.label
                })
        })
        .map(|action| format!("{} {}", action.operation, text::repr(&action.label)))
        .collect();
    if !available.is_empty() {
        summary.push_str(&format!(
            "; Previously covered, with the target still on the page: {}. These actions did not execute. If the task requires them, carry them out before any later step that needs them.",
            available.join(", ")
        ));
    }
}
