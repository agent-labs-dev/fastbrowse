//! The cards of pictured controls and scrolling a control into view.

use fastbrowse_core::decision::Edges;
use indexmap::IndexMap;
use serde_json::json;

use super::CdpPage;
use super::scripts::TOP_RECT_JS;
use crate::error::BrowserError;

impl CdpPage {
    /// The card the snapshot marked for each `pictured` control among `ids`, as fractions of the visual viewport, cut to
    /// it. A control in another process's frame, gone from the page or wholly out of view has none.
    pub async fn pictures(&self, ids: &[String]) -> Result<IndexMap<String, Edges>, BrowserError> {
        self.regions(ids, "pictured").await
    }

    /// Where each control among `ids` itself sits, as `pictures` measures a card.
    pub async fn edges(&self, ids: &[String]) -> Result<IndexMap<String, Edges>, BrowserError> {
        self.regions(ids, "nodes").await
    }

    /// Scroll control `id` into view, by the rule the hit test scrolls by, unless it is already in full view. A
    /// control gone from the page stays where it is: the action on it finds it stale.
    pub async fn reveal(&self, id: &str) -> Result<(), BrowserError> {
        let Some(target) = self.last().and_then(|last| last.controls.get(id).cloned()) else { return Ok(()) };
        let script = format!(
            "(() => {{ const e = window.__fastbrowse?.nodes.get({}); if (!e?.isConnected) return; \
             for (let node = e; node; node = node.ownerDocument.defaultView.frameElement) {{ \
             const w = node.ownerDocument.defaultView, v = node.getBoundingClientRect(); \
             if (v.top >= 0 && v.left >= 0 && v.bottom <= w.innerHeight && v.right <= w.innerWidth) continue; \
             e.scrollIntoView({{block: 'center', inline: 'nearest', behavior: 'instant'}}); break; }} }})()",
            target.2
        );
        self.evaluate(&target.0, &script).await?;
        Ok(())
    }

    /// The element `registry` holds for each of `ids` in the map named `map`, measured against the visual viewport.
    async fn regions(&self, ids: &[String], map: &str) -> Result<IndexMap<String, Edges>, BrowserError> {
        let session_id = self.session.active_session_id()?;
        let Some(last) = self.last() else { return Ok(IndexMap::new()) };
        let nodes: Vec<(&String, i64)> = ids
            .iter()
            .filter_map(|id| last.controls.get(id).filter(|target| target.0 == session_id).map(|target| (id, target.2)))
            .collect();
        if nodes.is_empty() {
            return Ok(IndexMap::new());
        }
        let script = format!(
            "((pairs, map) => {{ const v = window.visualViewport, out = {{}}; \
             for (const [id, node] of pairs) {{ const e = window.__fastbrowse?.[map]?.get(node); \
             if (!e?.isConnected) continue; const r = ({TOP_RECT_JS})(e); if (!r) continue; \
             const f = (a, o, n) => Math.min(1, Math.max(0, (a - o) / n)); \
             const box = {{left: f(r.left, v.offsetLeft, v.width), right: f(r.right, v.offsetLeft, v.width), \
             top: f(r.top, v.offsetTop, v.height), bottom: f(r.bottom, v.offsetTop, v.height)}}; \
             if (box.right > box.left && box.bottom > box.top) out[id] = box; }} return out; }})({}, {})",
            json!(nodes.iter().map(|(id, node)| json!([id, node])).collect::<Vec<_>>()),
            json!(map)
        );
        let found = self.evaluate(&session_id, &script).await?;
        Ok(serde_json::from_value(found).unwrap_or_default())
    }
}
