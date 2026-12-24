//! The call every entry point ends in: [`fastbrowse_run::run_task`], as a trait.
//!
//! The entry points code against [`Runner`], so the real one goes in with [`default_runner`] and the tests hand in
//! stand-ins.

use std::sync::Arc;

use fastbrowse_core::BoxFuture;
use fastbrowse_core::models::RunResult;
use fastbrowse_core::protocol::{
    SessionActResult, SessionAction, SessionClaim, SessionCloseResult, SessionDataCite, SessionDoneResult,
    SessionGiveUpResult, SessionGiveUpStatus, SessionOpenResult,
};
pub use fastbrowse_run::{Cancel, Host, RunError, RunTask};
use serde_json::Value;

/// An open externally driven session, or a test double for it.
pub trait SessionHandle: Send + Sync {
    fn act(&mut self, actions: Vec<SessionAction>) -> BoxFuture<'_, Result<SessionActResult, RunError>>;

    fn done(
        &mut self,
        answer: Vec<SessionClaim>,
        numbered: bool,
        data: Option<Value>,
        cites: Vec<SessionDataCite>,
    ) -> BoxFuture<'_, Result<SessionDoneResult, RunError>>;

    fn give_up(
        &mut self,
        status: SessionGiveUpStatus,
        reason: String,
    ) -> BoxFuture<'_, Result<SessionGiveUpResult, RunError>>;

    fn close(&mut self) -> BoxFuture<'_, SessionCloseResult>;
}

impl SessionHandle for fastbrowse_run::Session {
    fn act(&mut self, actions: Vec<SessionAction>) -> BoxFuture<'_, Result<SessionActResult, RunError>> {
        Box::pin(fastbrowse_run::Session::act(self, actions))
    }

    fn done(
        &mut self,
        answer: Vec<SessionClaim>,
        numbered: bool,
        data: Option<Value>,
        cites: Vec<SessionDataCite>,
    ) -> BoxFuture<'_, Result<SessionDoneResult, RunError>> {
        Box::pin(fastbrowse_run::Session::done(self, answer, numbered, data, cites))
    }

    fn give_up(
        &mut self,
        status: SessionGiveUpStatus,
        reason: String,
    ) -> BoxFuture<'_, Result<SessionGiveUpResult, RunError>> {
        Box::pin(fastbrowse_run::Session::give_up(self, status, reason))
    }

    fn close(&mut self) -> BoxFuture<'_, SessionCloseResult> {
        Box::pin(fastbrowse_run::Session::close(self))
    }
}

/// An opened session handle paired with its initial page reply.
pub type OpenedSession = (Box<dyn SessionHandle>, SessionOpenResult);

/// `run_task` and `Session::open`, or what stands in for them.
pub trait Runner: Send + Sync {
    fn run(&self, task: RunTask, host: Host) -> BoxFuture<'static, Result<RunResult, RunError>>;

    fn open_session(
        &self,
        session_id: String,
        task: RunTask,
        host: Host,
    ) -> BoxFuture<'static, Result<OpenedSession, RunError>> {
        Box::pin(async move {
            let (session, reply) = fastbrowse_run::Session::open(session_id, task, host).await?;
            Ok((Box::new(session) as Box<dyn SessionHandle>, reply))
        })
    }
}

impl<F> Runner for F
where
    F: Fn(RunTask, Host) -> BoxFuture<'static, Result<RunResult, RunError>> + Send + Sync,
{
    fn run(&self, task: RunTask, host: Host) -> BoxFuture<'static, Result<RunResult, RunError>> {
        self(task, host)
    }
}

/// The runner the binary uses when nothing stands in for it.
pub fn default_runner() -> Arc<dyn Runner> {
    Arc::new(|task: RunTask, host: Host| -> BoxFuture<'static, Result<RunResult, RunError>> {
        Box::pin(fastbrowse_run::run_task(task, host))
    })
}
