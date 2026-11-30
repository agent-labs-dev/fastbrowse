//! What is settled from the task alone, before any page is open: which addresses a run may begin on, and whether the
//! browser must leave cookie banners for the agent to answer.

use std::sync::Arc;

use fastbrowse_clients::validation::{Lines, jev_purpose, jev_spend};
use fastbrowse_core::decision::{Answer, DecisionClient, Question};
use fastbrowse_core::models::{CostComponent, JevPurpose};
use fastbrowse_core::navigation::writes_userinfo;
use fastbrowse_core::safety::consent_question;
use fastbrowse_core::telemetry::Ledger;
use indexmap::IndexMap;
use serde_json::json;

use crate::error::Result;
use crate::memory::split_scheme;

/// The proposed start page if it is one a browser can open. No origin to compare it against here, so the only gate is
/// the scheme: a run beginning at `file:` or `javascript:` would be reading this process's own disk rather than the
/// web.
///
/// An address with a user name or password is refused: no model is shown one, so any it writes is invented, or the
/// bullets of one withheld from it (`https://\u{2022}\u{2022}\u{2022}\u{2022}@host/`), which opened as a different
/// account or none (#1381).
pub fn accept_start(proposed: Option<&str>) -> Option<String> {
    proposed
        .filter(|url| matches!(split_scheme(url).0.as_str(), "http" | "https") && !writes_userinfo(url))
        .map(str::to_string)
}

/// Whether the task has the agent answer a cookie or consent banner itself, so the browser must leave such banners on
/// the page rather than refuse them. With no answer the banners are refused, as they would be without asking.
/// It runs before the agent's own spend scope, so it opens one on the run's ledger: a failed question's lost requests
/// are kept there while the run carries on with banners refused.
pub async fn answers_consent_itself(jev: &dyn DecisionClient, task: &str, ledger: &Arc<Ledger>) -> Result<bool> {
    ledger.reserve(CostComponent::Jev, 0.0, 1)?;
    let questions = IndexMap::from([("consent".to_string(), Question::Noul(consent_question()))]);
    let state = json!({"task": task});
    let asked = jev_purpose(JevPurpose::Authorization, jev.evaluate(&state, &questions));
    let evaluation = jev_spend(Lines::Ledger(ledger.clone()), Some(ledger.clone()), asked).await?;
    ledger.record([evaluation.cost.clone()])?;
    Ok(matches!(evaluation.answers.get("consent"), Some(Answer::Noul(answer)) if answer.probability > 0.5))
}

#[cfg(test)]
mod tests {
    use super::*;
    use fastbrowse_clients::validation::record_jev_spend;
    use fastbrowse_core::BoxFuture;
    use fastbrowse_core::decision::{DecisionError, DecisionProfile, Evaluation};
    use fastbrowse_core::models::{CostBasis, CostLine};
    use serde_json::Value;

    /// Fails as a provider adapter does after a request lost its response: the estimate goes to the spend scope.
    struct LostRequest;

    impl DecisionClient for LostRequest {
        fn profile(&self) -> DecisionProfile {
            DecisionProfile::jev()
        }

        fn evaluate<'a>(
            &'a self,
            _: &'a Value,
            _: &'a IndexMap<String, Question>,
        ) -> BoxFuture<'a, std::result::Result<Evaluation, DecisionError>> {
            Box::pin(async {
                record_jev_spend([CostLine::new(CostComponent::Jev, CostBasis::Estimated, Some(0.001))]);
                Err(DecisionError::transport_failed("timed out"))
            })
        }
    }

    /// The run carries on with banners refused, so a lost request is in its cost only if this call put it there.
    #[tokio::test]
    async fn a_failed_consent_question_keeps_what_it_may_have_spent() {
        let ledger = Arc::new(Ledger::new(Default::default()));
        assert!(answers_consent_itself(&LostRequest, "buy socks", &ledger).await.is_err());
        let lines = ledger.state().lines.clone();
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert_eq!((lines[0].basis, lines[0].dollars), (CostBasis::Estimated, Some(0.001)));
    }

    #[test]
    fn a_start_page_needs_a_web_scheme() {
        assert_eq!(accept_start(Some("HTTPS://example.test/")).as_deref(), Some("HTTPS://example.test/"));
        assert_eq!(accept_start(Some("file:///etc/passwd")), None);
        assert_eq!(accept_start(Some("example.test")), None);
        assert_eq!(accept_start(None), None);
        // A model is never shown credentials, so one it writes is invented or the withheld bullets (#1381).
        assert_eq!(accept_start(Some("https://\u{2022}\u{2022}\u{2022}\u{2022}@shop.test/orders")), None);
        assert_eq!(accept_start(Some("https://user:pass@shop.test/")), None);
    }
}
