//! `run_task` for a host language in this process: the Python module and the Node addon call it.
//!
//! A run's params and its result are the JSON `serve` reads and writes, and its callbacks are the host's own
//! functions, so a binding converts values and adds no rule of its own. A request `serve` refuses is refused here
//! with the same code and message, and a callback that fails ends the run as the client's failure does there.

use std::sync::{Arc, Mutex};

use fastbrowse_clients::environment::Settings;
use fastbrowse_core::BoxFuture;
use fastbrowse_core::models::{Approval, Event, RunResult};
use fastbrowse_core::protocol::{ErrorCode, Method, RunParams, ServerMethod};
use fastbrowse_core::py::dump::Dump;
use fastbrowse_core::safety::learnt;
use serde_json::Value;

use crate::runner::{Cancel, Runner, default_runner};
use crate::serve::{Callbacks, ClientError, Refused, SettingsSource, arguments, read, refused, reply, secret_failure};

/// A host function the run awaits. An `Err` carries the message of what the host raised or threw.
pub type HostCall<A, R> = Arc<dyn Fn(A) -> BoxFuture<'static, Result<R, String>> + Send + Sync>;

/// `(name, origin)` to the value the host holds, or None.
pub type HostResolve = Arc<dyn Fn(String, String) -> BoxFuture<'static, Result<Option<String>, String>> + Send + Sync>;

/// The host's side of a run's callbacks. Each stands for the `serve` message of the same purpose.
#[derive(Clone, Default)]
pub struct Host {
    /// `run/event`: each event as the JSON that message carries in `event`.
    pub on_event: Option<HostCall<Value, ()>>,
    /// `run/frame`: one JPEG. Needed when the params set `frames`.
    pub on_frame: Option<HostCall<Vec<u8>, ()>>,
    /// `run/until`. Needed when the params set `until`.
    pub until: Option<HostCall<String, bool>>,
    /// `run/authorize`: the held step as the JSON that message carries, to whether the person approves it. An `Err`
    /// is no answer, as a failed `run/authorize` is over `serve`. Needed when the params set `authorize`.
    pub approve: Option<HostCall<Value, bool>>,
    /// Where the person's text for the run arrives, as `run/steer` delivers it over `serve`.
    pub steer: Option<fastbrowse_core::models::SteerInbox>,
    /// `secrets/resolve`, asked only for an origin the ref covers. Needed when the params name secrets. What it fails
    /// with is never repeated, since it may quote the value.
    pub resolve_secret: Option<HostResolve>,
}

/// Runs for one host: the runner, and the settings each run is checked against.
pub struct Embedded {
    runner: Arc<dyn Runner>,
    settings: SettingsSource,
    /// The params of every run, as the stand-in runs of the SDK's tests read them.
    #[cfg(feature = "scripted")]
    requests: Option<crate::scripted::Requests>,
}

impl Embedded {
    /// Runs with the real `run_task`. Settings are read for each run from the process environment with `env` over
    /// it, then `.env` in the working directory, as `serve` reads its own.
    ///
    /// With the `scripted` feature, FASTBROWSE_TEST_SERVER=scripted_run in `env` puts the stand-in FASTBROWSE_TEST_RUN
    /// names in place of `run_task`, as it does for the binary.
    pub fn new(env: Vec<(String, String)>) -> Embedded {
        #[cfg(feature = "scripted")]
        let (runner, requests) = {
            let named = |name: &str| env.iter().rev().find(|(key, _)| key == name).map(|(_, value)| value.clone());
            let requests = crate::scripted::Requests::default();
            match named("FASTBROWSE_TEST_SERVER").as_deref() {
                Some("scripted_run") => {
                    let run = format!("scripted_run:{}", named("FASTBROWSE_TEST_RUN").unwrap_or_default());
                    (crate::scripted::known(&run, requests.clone()), Some(requests))
                }
                Some(name) => crate::scripted::unknown_server(name),
                None => (default_runner(), None),
            }
        };
        #[cfg(not(feature = "scripted"))]
        let runner = {
            let stand_in = env.iter().any(|(key, _)| key == "FASTBROWSE_TEST_SERVER");
            assert!(!stand_in, "FASTBROWSE_TEST_SERVER needs a build with the `scripted` feature");
            default_runner()
        };
        let settings: SettingsSource = Arc::new(move || {
            let dotenv = std::fs::read_to_string(".env").ok();
            let mut vars: Vec<(String, String)> = std::env::vars().collect();
            vars.extend(env.iter().cloned());
            Settings::from_sources(&vars, dotenv.as_deref())
        });
        Embedded {
            runner,
            settings,
            #[cfg(feature = "scripted")]
            requests,
        }
    }

    /// Runs with `runner` in place of `run_task`, for a test.
    pub fn with_runner(runner: Arc<dyn Runner>, settings: SettingsSource) -> Embedded {
        Embedded {
            runner,
            settings,
            #[cfg(feature = "scripted")]
            requests: None,
        }
    }

    /// Run the task `params` describes, a `run` request's params as JSON, until it ends or `cancel` is tripped.
    pub async fn run(&self, params: &str, host: Host, cancel: Cancel) -> Result<RunResult, Refused> {
        let params: Value = serde_json::from_str(params).map_err(|_| refusal("run: params are not JSON".into()))?;
        #[cfg(feature = "scripted")]
        if let Some(requests) = &self.requests {
            requests.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).push(params.clone());
        }
        let redactor = learnt(&params);
        let mask_refusal = |mut error: Refused| {
            error.message = redactor.redact(&error.message);
            error
        };
        let params: RunParams = read(Method::Run, params).map_err(mask_refusal)?;
        // `serve` asks the client for what the params say it holds, so a host that holds less has to say so here.
        if params.frames && host.on_frame.is_none() {
            return Err(refusal("run: frames is set and no frame callback was given".into()));
        }
        if params.until && host.until.is_none() {
            return Err(refusal("run: until is set and no until callback was given".into()));
        }
        if params.authorize && host.approve.is_none() {
            return Err(refusal("run: authorize is set and no approve callback was given".into()));
        }
        if !params.secrets.is_empty() && host.resolve_secret.is_none() {
            return Err(refusal("run: secrets are named and no resolver was given".into()));
        }
        let failed = Failed { cancel: cancel.clone(), failure: Arc::default() };
        let callbacks = callbacks(host, &failed);
        let run_id = params.run_id.clone();
        let (task, run_host) = arguments(params, &self.settings, callbacks).map_err(mask_refusal)?;
        let outcome = self.runner.run(task, run_host).await;
        let failure = failed.failure.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).take();
        reply(outcome, failure, &run_id).map_err(mask_refusal)
    }
}

fn refusal(message: String) -> Refused {
    refused(ErrorCode::InvalidParams, message)
}

/// The first callback the host failed, which stops the run.
#[derive(Clone)]
struct Failed {
    cancel: Cancel,
    failure: Arc<Mutex<Option<ClientError>>>,
}

impl Failed {
    fn fail<T: Default>(&self, method: ServerMethod, message: String) -> T {
        // A host function's `Err` is a callback that raised or threw, which a client of `serve` answers with the
        // internal error code. Without that code the embedded run was named an unusable reply, unlike the same
        // failure over stdio.
        let failure = ClientError { method, message, code: Some(ErrorCode::InternalError.code()) };
        self.failure.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).get_or_insert(failure);
        self.cancel.trip();
        T::default()
    }
}

fn callbacks(host: Host, failed: &Failed) -> Callbacks {
    let Host { on_event, on_frame, until, approve, steer, resolve_secret } = host;
    let events = failed.clone();
    let frames = failed.clone();
    let checks = failed.clone();
    let secrets = failed.clone();
    Callbacks {
        cancel: failed.cancel.clone(),
        on_event: Arc::new(move |event: Event| {
            let (on_event, failed) = (on_event.clone(), events.clone());
            Box::pin(async move {
                if let Some(on_event) = on_event
                    && let Err(message) = on_event(event.dump()).await
                {
                    failed.fail::<()>(ServerMethod::RunEvent, message);
                }
            })
        }),
        on_frame: on_frame.map(|on_frame| -> fastbrowse_core::models::FrameHandler {
            Arc::new(move |frame: Vec<u8>| {
                let (on_frame, failed) = (on_frame.clone(), frames.clone());
                Box::pin(async move {
                    if let Err(message) = on_frame(frame).await {
                        failed.fail::<()>(ServerMethod::RunFrame, message);
                    }
                })
            })
        }),
        until: until.map(|until| -> fastbrowse_core::models::UntilCheck {
            Arc::new(move |url: String| {
                let (until, failed) = (until.clone(), checks.clone());
                Box::pin(async move {
                    until(url).await.unwrap_or_else(|message| failed.fail(ServerMethod::RunUntil, message))
                })
            })
        }),
        approve: approve.map(|approve| -> fastbrowse_core::models::Approver {
            Arc::new(move |request: fastbrowse_core::models::AuthorizeRequest| {
                let approve = approve.clone();
                Box::pin(async move {
                    let request = serde_json::to_value(request).unwrap_or(Value::Null);
                    match approve(request).await {
                        Ok(true) => Approval::Approved,
                        Ok(false) => Approval::Declined,
                        Err(_) => Approval::Unanswered,
                    }
                })
            })
        }),
        steer,
        resolve: resolve_secret.map(|resolve| -> crate::serve::Resolve {
            Arc::new(move |name: String, origin: String| {
                let (resolve, failed) = (resolve.clone(), secrets.clone());
                Box::pin(async move {
                    let failure = secret_failure(&name);
                    resolve(name, origin).await.unwrap_or_else(|_| failed.fail(ServerMethod::SecretsResolve, failure))
                })
            })
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[should_panic(expected = "no test server named")]
    fn a_test_server_name_that_names_nothing_stops_rather_than_starting_the_real_runner() {
        Embedded::new(vec![("FASTBROWSE_TEST_SERVER".into(), "scripted-run".into())]);
    }

    #[tokio::test]
    async fn test_embed_does_not_echo_quoted_credentials_in_a_refusal() {
        let params = serde_json::json!({
            "run_id": "test",
            "task": "Read the page",
            "fetch": r#"https://ops:pa"ss9@shop.test/"#
        });
        let error = Embedded::new(Vec::new())
            .run(&params.to_string(), Host::default(), Cancel::default())
            .await
            .expect_err("a URL is not a boolean");
        assert_eq!(error.code, ErrorCode::InvalidParams);
        assert!(!error.message.contains("ss9"));
    }
}
