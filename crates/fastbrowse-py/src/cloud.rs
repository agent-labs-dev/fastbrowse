//! `open_cloud_browser` and `stop_cloud_browser` on the Rust core: a Browser Use Cloud browser that outlives a run,
//! started with the request `run_task` sends for its own, and stopped later by its id.

use std::collections::BTreeMap;

use fastbrowse_browser::adapters::browser_use_cloud::{
    BrowserUseCloudBrowser, BrowserUseCloudError, BrowserUseCloudOptions, BrowserUseRegion, CloudProxyUpdate,
    LiveViewOptions, live_viewer_url as build_live_viewer_url, real_time, region_origin,
};
use fastbrowse_clients::environment::Settings;
use pyo3::exceptions::{PyException, PyValueError};
use pyo3::prelude::*;
use serde::Deserialize;
use serde_json::json;

use crate::host::{awaitable, runtime};

pyo3::create_exception!(
    fastbrowse._native,
    CloudFailed,
    PyException,
    "A Browser Use Cloud failure: `args` is whether the service was unavailable and the message."
);

fn failed(error: BrowserUseCloudError) -> PyErr {
    CloudFailed::new_err((error.is_unavailable(), error.to_string()))
}

fn default_true() -> bool {
    true
}

/// `open_cloud_browser`'s arguments. `origin` stands in for Browser Use Cloud's, for tests.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Options {
    browser_api_key: String,
    profile: Option<String>,
    extensions: Vec<String>,
    timeout_minutes: i64,
    proxy_country: Option<String>,
    viewport: Option<(i64, i64)>,
    #[serde(default)]
    region: Option<BrowserUseRegion>,
    #[serde(default)]
    allow_resizing: bool,
    #[serde(default)]
    network_policy_id: Option<String>,
    #[serde(default = "default_true")]
    solve_captchas: bool,
    #[serde(default = "default_true")]
    pdf_renderer_enabled: bool,
    #[serde(default)]
    metadata: Option<BTreeMap<String, String>>,
    origin: Option<String>,
}

fn origin(given: Option<String>, region: BrowserUseRegion) -> String {
    given.unwrap_or_else(|| region_origin(region).to_owned())
}

fn parse_region(value: Option<&str>) -> PyResult<BrowserUseRegion> {
    match value {
        None => Ok(BrowserUseRegion::Us),
        Some(raw) => BrowserUseRegion::parse(&raw.trim().to_ascii_lowercase())
            .ok_or_else(|| PyValueError::new_err(format!("{raw:?} is not a cloud region: expected us or eu"))),
    }
}

fn out_of_range(name: &str) -> PyErr {
    PyValueError::new_err(format!("{name} is out of range"))
}

/// A started browser on its way to the caller, stopped if the caller stopped waiting before it arrived.
struct Unclaimed(Option<BrowserUseCloudBrowser>);

impl Drop for Unclaimed {
    fn drop(&mut self) {
        if let Some(mut cloud) = self.0.take() {
            runtime().spawn(async move { cloud.stop().await });
        }
    }
}

/// Start a cloud browser that no run owns: `options` as JSON. Awaiting it gives the browser's id, CDP and live view
/// addresses as JSON. A start that fails or is cancelled stops what it created.
#[pyfunction]
pub fn open_cloud_browser(py: Python<'_>, options: &str) -> PyResult<Py<PyAny>> {
    let options: Options = serde_json::from_str(options).map_err(|error| PyValueError::new_err(error.to_string()))?;
    let timeout_minutes = u32::try_from(options.timeout_minutes).map_err(|_| out_of_range("timeout_minutes"))?;
    let viewport = match options.viewport {
        None => None,
        Some((width, height)) => Some((
            u32::try_from(width).map_err(|_| out_of_range("viewport"))?,
            u32::try_from(height).map_err(|_| out_of_range("viewport"))?,
        )),
    };
    let region = match options.region {
        Some(region) => region,
        None => {
            Settings::load().map_err(|error| PyValueError::new_err(error.to_string()))?.cloud_region.unwrap_or_default()
        }
    };
    let cloud_options = BrowserUseCloudOptions {
        proxy_country: options.proxy_country,
        timeout_minutes,
        profile: options.profile,
        viewport,
        extensions: options.extensions,
        region,
        allow_resizing: options.allow_resizing,
        network_policy_id: options.network_policy_id,
        solve_captchas: options.solve_captchas,
        pdf_renderer_enabled: options.pdf_renderer_enabled,
        metadata: options.metadata.unwrap_or_default(),
        ..BrowserUseCloudOptions::default()
    };
    let (clock, sleep) = real_time();
    let mut cloud = BrowserUseCloudBrowser::with_seams(
        &options.browser_api_key,
        cloud_options,
        &origin(options.origin, region),
        clock,
        sleep,
    )
    .map_err(failed)?;
    let opening = async move {
        // A cancelled start drops this future, and the adapter's own drop stops a browser created by then.
        cloud.start().await.map(|_| Unclaimed(Some(cloud)))
    };
    let opened = awaitable(py, opening, move |py, started| {
        let mut cloud = started.map_err(failed)?.0.take().expect("a browser is claimed once");
        let connection = cloud.keep().map_err(failed)?;
        let browser = json!({
            "id": connection.browser_id,
            "cdp_url": connection.cdp_url,
            "live_url": connection.live_url,
            "region": region.as_str(),
        });
        Ok(browser.to_string().into_pyobject(py)?.into_any().unbind())
    })?;
    Ok(opened.unbind())
}

/// Stop the cloud browser `browser_id`. Awaiting it gives None once the service took the stop.
#[pyfunction]
#[pyo3(signature = (browser_api_key, browser_id, *, region=None, origin=None))]
pub fn stop_cloud_browser(
    py: Python<'_>,
    browser_api_key: &str,
    browser_id: &str,
    region: Option<String>,
    origin: Option<String>,
) -> PyResult<Py<PyAny>> {
    let region = parse_region(region.as_deref())?;
    let (clock, sleep) = real_time();
    let mut cloud = BrowserUseCloudBrowser::running_with_seams(
        browser_api_key,
        browser_id,
        &self::origin(origin, region),
        clock,
        sleep,
    );
    let stopping = async move { cloud.stop().await };
    let stopped = awaitable(py, stopping, |py, stopped| {
        stopped.map_err(failed)?;
        Ok(py.None())
    })?;
    Ok(stopped.unbind())
}

/// Build a Browser Use Cloud live viewer URL with query options placed before `#wss=...`.
#[pyfunction]
#[pyo3(signature = (live_url, *, read_only=false, ui=None, fit=false, stats=false))]
pub fn live_viewer_url(live_url: &str, read_only: bool, ui: Option<bool>, fit: bool, stats: bool) -> String {
    build_live_viewer_url(live_url, LiveViewOptions { read_only, ui, fit, stats })
}

/// Read the current proxy state (`GET /browsers/{id}/proxy`) of a kept Browser Use Cloud browser without stopping it.
#[pyfunction]
#[pyo3(signature = (browser_api_key, browser_id, *, region=None, origin=None))]
pub fn cloud_browser_proxy(
    py: Python<'_>,
    browser_api_key: &str,
    browser_id: &str,
    region: Option<String>,
    origin: Option<String>,
) -> PyResult<Py<PyAny>> {
    let region = parse_region(region.as_deref())?;
    let (clock, sleep) = real_time();
    let cloud = BrowserUseCloudBrowser::inspect_with_seams(
        browser_api_key,
        browser_id,
        &self::origin(origin, region),
        clock,
        sleep,
    );
    let reading = async move { cloud.get_proxy().await };
    let fetched = awaitable(py, reading, |py, view| {
        let view = view.map_err(failed)?;
        let encoded = serde_json::to_string(&view).map_err(|error| PyValueError::new_err(error.to_string()))?;
        Ok(encoded.into_pyobject(py)?.into_any().unbind())
    })?;
    Ok(fetched.unbind())
}

/// Update the proxy state (`PATCH /browsers/{id}/proxy`) of a kept Browser Use Cloud browser without stopping it.
#[pyfunction]
#[pyo3(signature = (browser_api_key, browser_id, update_json, *, region=None, origin=None))]
pub fn update_cloud_browser_proxy(
    py: Python<'_>,
    browser_api_key: &str,
    browser_id: &str,
    update_json: &str,
    region: Option<String>,
    origin: Option<String>,
) -> PyResult<Py<PyAny>> {
    let region = parse_region(region.as_deref())?;
    let update: CloudProxyUpdate =
        serde_json::from_str(update_json).map_err(|error| PyValueError::new_err(error.to_string()))?;
    let (clock, sleep) = real_time();
    let cloud = BrowserUseCloudBrowser::inspect_with_seams(
        browser_api_key,
        browser_id,
        &self::origin(origin, region),
        clock,
        sleep,
    );
    let updating = async move { cloud.update_proxy(update).await };
    let updated = awaitable(py, updating, |py, view| {
        let view = view.map_err(failed)?;
        let encoded = serde_json::to_string(&view).map_err(|error| PyValueError::new_err(error.to_string()))?;
        Ok(encoded.into_pyobject(py)?.into_any().unbind())
    })?;
    Ok(updated.unbind())
}

/// List downloaded files (`GET /browsers/{id}/downloads`) of a kept Browser Use Cloud browser without stopping it.
#[pyfunction]
#[pyo3(signature = (browser_api_key, browser_id, *, limit=None, cursor=None, include_urls=false, region=None, origin=None))]
#[allow(clippy::too_many_arguments)]
pub fn cloud_browser_downloads(
    py: Python<'_>,
    browser_api_key: &str,
    browser_id: &str,
    limit: Option<i64>,
    cursor: Option<String>,
    include_urls: bool,
    region: Option<String>,
    origin: Option<String>,
) -> PyResult<Py<PyAny>> {
    let region = parse_region(region.as_deref())?;
    let limit = match limit {
        None => None,
        Some(limit) => Some(u32::try_from(limit).map_err(|_| out_of_range("limit"))?),
    };
    let (clock, sleep) = real_time();
    let cloud = BrowserUseCloudBrowser::inspect_with_seams(
        browser_api_key,
        browser_id,
        &self::origin(origin, region),
        clock,
        sleep,
    );
    let listing = async move { cloud.downloads(limit, cursor.as_deref(), include_urls).await };
    let listed = awaitable(py, listing, |py, downloads| {
        let downloads = downloads.map_err(failed)?;
        let encoded = serde_json::to_string(&downloads).map_err(|error| PyValueError::new_err(error.to_string()))?;
        Ok(encoded.into_pyobject(py)?.into_any().unbind())
    })?;
    Ok(listed.unbind())
}
