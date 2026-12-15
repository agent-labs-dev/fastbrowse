//! A bound on every wait for the browser, so a page that never answers ends the step instead of the run's patience.

use std::sync::Arc;
use std::time::Duration;

use fastbrowse_core::BoxFuture;
use fastbrowse_core::decision::Edges;
use fastbrowse_core::models::Artifact;
use fastbrowse_core::page::{
    ActResult, Action, BrowserError, CaptchaSolve, Capture, Failure, Observation, Page, PageResult, Unread,
};
use indexmap::IndexMap;

/// The longest the agent waits on one browser call: twice the browser's own ceiling for a command
/// (`CDP_COMMAND_SECONDS`, 120 s), which covers a command and the liveness probe and retry the browser makes after it.
/// The browser bounds each command it sends, but a page whose main thread is busy (a redirect loop) can hold a reply
/// the browser never marks as lost, and the `max_steps` and `max_dollars` limits are only checked between steps, so
/// without this the run waited on that one call for as long as the page stayed busy. A run with `max_seconds` is
/// stopped by its own deadline first when that is shorter.
pub(super) const PAGE_AWAIT_SECONDS: f64 = 240.0;

/// `inner`, with each call that waits on the browser ended as a `PageUnresponsive` failure once it has waited `bound`.
/// `wait` and `redrawn` are left alone: they carry their own time, the caller's, and may be unbounded by design.
pub(super) struct Deadlined {
    inner: Arc<dyn Page>,
    bound: Duration,
}

impl Deadlined {
    pub(super) fn new(inner: Arc<dyn Page>) -> Deadlined {
        Deadlined::within(inner, Duration::from_secs_f64(PAGE_AWAIT_SECONDS))
    }

    pub(super) fn within(inner: Arc<dyn Page>, bound: Duration) -> Deadlined {
        Deadlined { inner, bound }
    }

    fn bounded<'a, T: Send + 'a>(
        &self,
        call: &'static str,
        work: BoxFuture<'a, PageResult<T>>,
    ) -> BoxFuture<'a, PageResult<T>> {
        let bound = self.bound;
        Box::pin(async move {
            match tokio::time::timeout(bound, work).await {
                Ok(done) => done,
                Err(_) => Err(BrowserError::PageUnresponsive(Failure::new(
                    format!("{call}/deadline"),
                    format!("the page did not answer {call} within {} seconds", bound.as_secs_f64()),
                ))),
            }
        })
    }
}

impl Page for Deadlined {
    fn key_error(&self, key: &str) -> Option<String> {
        self.inner.key_error(key)
    }

    fn over_http(&self) -> bool {
        self.inner.over_http()
    }

    fn unread(&self) -> Option<Unread> {
        self.inner.unread()
    }

    fn needs_browser(&self, message: String) -> BrowserError {
        self.inner.needs_browser(message)
    }

    fn browser_address(&self) -> Option<String> {
        self.inner.browser_address()
    }

    fn artifacts(&self) -> Vec<Artifact> {
        self.inner.artifacts()
    }

    fn keep_capture<'a>(&'a self, name: &'a str, text: &'a str) -> BoxFuture<'a, PageResult<Option<Artifact>>> {
        self.bounded("keep_capture", self.inner.keep_capture(name, text))
    }

    fn keep_screenshot<'a>(&'a self, name: &'a str, png: &'a [u8]) -> BoxFuture<'a, PageResult<Option<Artifact>>> {
        self.bounded("keep_screenshot", self.inner.keep_screenshot(name, png))
    }

    fn observe(&self) -> BoxFuture<'_, PageResult<Observation>> {
        self.bounded("observe", self.inner.observe())
    }

    fn glance(&self) -> BoxFuture<'_, PageResult<Observation>> {
        self.bounded("glance", self.inner.glance())
    }

    fn document_changed<'a>(&'a self, observation: &'a Observation) -> BoxFuture<'a, PageResult<bool>> {
        self.bounded("document_changed", self.inner.document_changed(observation))
    }

    fn navigate<'a>(&'a self, url: &'a str, back_to: Option<&'a str>) -> BoxFuture<'a, PageResult<()>> {
        self.bounded("navigate", self.inner.navigate(url, back_to))
    }

    fn capture(&self) -> BoxFuture<'_, PageResult<Capture>> {
        self.bounded("capture", self.inner.capture())
    }

    fn act<'a>(&'a self, action: &'a Action, observation: &'a Observation) -> BoxFuture<'a, PageResult<ActResult>> {
        self.bounded("act", self.inner.act(action, observation))
    }

    fn wait<'a>(
        &'a self,
        action: &'a Action,
        observation: &'a Observation,
        seconds: f64,
    ) -> BoxFuture<'a, PageResult<ActResult>> {
        self.inner.wait(action, observation, seconds)
    }

    fn redrawn<'a>(
        &'a self,
        observation: &'a Observation,
        timeout_seconds: f64,
        target_id: Option<&'a str>,
    ) -> BoxFuture<'a, PageResult<bool>> {
        self.inner.redrawn(observation, timeout_seconds, target_id)
    }

    fn screenshot(&self) -> BoxFuture<'_, PageResult<Vec<u8>>> {
        self.bounded("screenshot", self.inner.screenshot())
    }

    fn pictures<'a>(&'a self, ids: &'a [String]) -> BoxFuture<'a, PageResult<IndexMap<String, Edges>>> {
        self.bounded("pictures", self.inner.pictures(ids))
    }

    fn edges<'a>(&'a self, ids: &'a [String]) -> BoxFuture<'a, PageResult<IndexMap<String, Edges>>> {
        self.bounded("edges", self.inner.edges(ids))
    }

    fn reveal<'a>(&'a self, id: &'a str) -> BoxFuture<'a, PageResult<()>> {
        self.bounded("reveal", self.inner.reveal(id))
    }

    fn withhold_frames(&self, withheld: bool) {
        self.inner.withhold_frames(withheld);
    }

    fn hold_images(&self) {
        self.inner.hold_images();
    }

    fn hand_over_tab(&self) {
        self.inner.hand_over_tab();
    }

    fn address(&self) -> BoxFuture<'_, PageResult<String>> {
        self.bounded("address", self.inner.address())
    }

    fn active_url(&self) -> BoxFuture<'_, PageResult<Option<String>>> {
        self.bounded("active_url", self.inner.active_url())
    }

    fn response_status(&self) -> BoxFuture<'_, PageResult<Option<i64>>> {
        self.bounded("response_status", self.inner.response_status())
    }

    fn lifecycle_mark(&self) -> u64 {
        self.inner.lifecycle_mark()
    }

    fn wait_for_lifecycle(&self, mark: u64, seconds: f64) -> BoxFuture<'_, bool> {
        self.inner.wait_for_lifecycle(mark, seconds)
    }

    fn captcha_solve(&self) -> Option<CaptchaSolve> {
        self.inner.captcha_solve()
    }

    fn loading(&self) -> Option<f64> {
        self.inner.loading()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A browser whose page never answers anything it is asked.
    struct Silent;

    impl Page for Silent {
        fn artifacts(&self) -> Vec<Artifact> {
            Vec::new()
        }
        fn observe(&self) -> BoxFuture<'_, PageResult<Observation>> {
            Box::pin(std::future::pending())
        }
        fn document_changed<'a>(&'a self, _: &'a Observation) -> BoxFuture<'a, PageResult<bool>> {
            Box::pin(std::future::pending())
        }
        fn navigate<'a>(&'a self, _: &'a str, _: Option<&'a str>) -> BoxFuture<'a, PageResult<()>> {
            Box::pin(std::future::pending())
        }
        fn capture(&self) -> BoxFuture<'_, PageResult<Capture>> {
            Box::pin(std::future::pending())
        }
        fn act<'a>(&'a self, _: &'a Action, _: &'a Observation) -> BoxFuture<'a, PageResult<ActResult>> {
            Box::pin(std::future::pending())
        }
        fn redrawn<'a>(&'a self, _: &'a Observation, _: f64, _: Option<&'a str>) -> BoxFuture<'a, PageResult<bool>> {
            Box::pin(std::future::pending())
        }
        fn screenshot(&self) -> BoxFuture<'_, PageResult<Vec<u8>>> {
            Box::pin(std::future::pending())
        }
        fn withhold_frames(&self, _: bool) {}
        fn address(&self) -> BoxFuture<'_, PageResult<String>> {
            Box::pin(std::future::pending())
        }
        fn response_status(&self) -> BoxFuture<'_, PageResult<Option<i64>>> {
            Box::pin(std::future::pending())
        }
        fn lifecycle_mark(&self) -> u64 {
            0
        }
        fn wait_for_lifecycle(&self, _: u64, _: f64) -> BoxFuture<'_, bool> {
            Box::pin(std::future::pending())
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_page_that_never_answers_ends_the_step_as_unresponsive() {
        let page = Deadlined::new(Arc::new(Silent));
        let Err(error) = page.observe().await else { panic!("a silent page answered") };
        assert!(matches!(error, BrowserError::PageUnresponsive(_)), "{error:?}");
        let Err(error) = page.navigate("https://example.test/", None).await else { panic!("a silent page answered") };
        assert!(matches!(error, BrowserError::PageUnresponsive(_)), "{error:?}");
        let Err(error) = page.address().await else { panic!("a silent page answered") };
        assert_eq!(fastbrowse_core::models::FailureKind::failure_kind(&error), "PageUnresponsive/address/deadline");
    }
}
