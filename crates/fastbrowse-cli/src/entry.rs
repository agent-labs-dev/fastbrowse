//! The `fastbrowse` command: the CLI, `fastbrowse serve --stdio`, and, run under the name `fastbrowse-mcp`, the MCP
//! server. The binary calls [`main`], and so does the Python package's `fastbrowse` command, through its module.

use std::sync::Arc;

use crate::argparse::{Exit, Opt, Parser};
use crate::cli::{self, Build, Context, Invocation, Streams};
use crate::runner::default_runner;
use crate::serve::{self, Server, StdioTransport, Transport};
use crate::{log, mcp, options};

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread().enable_all().build().expect("a tokio runtime starts")
}

fn report(invocation: &Invocation, exit: Exit) -> i32 {
    match exit {
        Exit::Print(text) => {
            print!("{}", invocation.mask(&text));
            0
        }
        Exit::Usage(text) => {
            eprint!("{}", invocation.mask(&text));
            2
        }
    }
}

/// `trace_to()`: the trace goes where `FASTBROWSE_TRACE` says, if anywhere.
fn trace_from_environment(invocation: &Invocation, name: &str) -> Result<(), i32> {
    fastbrowse_core::telemetry::trace_to(None).map_err(|error| {
        eprintln!("{}", invocation.mask(&format!("{name}: cannot write the trace: {error}")));
        1
    })
}

fn serve_command(invocation: &Invocation, argv: &[String]) -> i32 {
    let mut options = vec![Opt::flag("--stdio").required()];
    // Tests that start this command need a run with no model behind it. It is left out of the help because it is no
    // part of what the command offers.
    if cfg!(feature = "scripted") {
        options.push(Opt::value("--run-task"));
    }
    let parser = Parser {
        prog: "fastbrowse serve",
        help: include_str!("../generated/serve.txt"),
        version: None,
        options,
        positional: None,
        exclusive: Vec::new(),
    };
    let check = |flag: &str, value: &str| {
        #[cfg(feature = "scripted")]
        if flag == "--run-task" && crate::scripted::named(value, Arc::default()).is_none() {
            let name = fastbrowse_core::py::text::repr(value);
            return Err(format!("{name} names nothing to call: no stand-in run of that name"));
        }
        let _ = (flag, value);
        Ok(())
    };
    let parsed = match parser.parse(argv, check) {
        Ok(parsed) => parsed,
        Err(exit) => return report(invocation, exit),
    };
    #[cfg(not(feature = "scripted"))]
    if std::env::var_os("FASTBROWSE_TEST_SERVER").is_some() {
        // Without the stand-ins, a test that asked for one would start the real runner, a real browser and a paid model.
        eprintln!("fastbrowse serve: FASTBROWSE_TEST_SERVER needs a build with `--features scripted`");
        return 2;
    }
    let transport: Arc<dyn Transport> = Arc::new(StdioTransport::start());
    #[cfg(feature = "scripted")]
    let (runner, protocol, transport) = crate::scripted::setup(parsed.value("--run-task"), transport);
    #[cfg(not(feature = "scripted"))]
    let (runner, protocol) = {
        let _ = parsed;
        (default_runner(), fastbrowse_core::protocol::PROTOCOL_VERSION)
    };
    log::init("fastbrowse");
    if let Err(code) = trace_from_environment(invocation, "fastbrowse") {
        return code;
    }
    runtime().block_on(async move {
        let code = Server::with_protocol(transport, runner, serve::load_settings(), protocol).serve().await;
        #[cfg(feature = "scripted")]
        crate::scripted::linger().await;
        code
    })
}

fn mcp_command(invocation: &Invocation, argv: &[String]) -> i32 {
    // stdout carries the protocol under stdio, so every log line goes to stderr.
    log::init("fastbrowse-mcp");
    if let Err(code) = trace_from_environment(invocation, "fastbrowse-mcp") {
        return code;
    }
    let args = match mcp::parse(argv) {
        Ok(args) => args,
        Err(exit) => return report(invocation, exit),
    };
    let configured = fastbrowse_clients::environment::Settings::load()
        .and_then(|settings| mcp::configure(&args, &settings, &options::environ()));
    let config = match configured {
        Ok(config) => config,
        Err(error) => {
            eprintln!("fastbrowse-mcp: {}", invocation.mask(&error.0));
            return 1;
        }
    };
    #[cfg(feature = "scripted")]
    let runner = args
        .run_task
        .as_deref()
        .and_then(|name| crate::scripted::named(name, Arc::default()))
        .unwrap_or_else(default_runner);
    #[cfg(not(feature = "scripted"))]
    let runner = default_runner();
    let server = mcp::McpServer::new(config, runner);
    runtime().block_on(async move {
        if args.transport == "stdio" {
            mcp::serve_stdio(server).await;
            return 0;
        }
        match mcp::http::serve(server, &args.host, args.port).await {
            Ok(()) => 0,
            Err(error) => {
                eprintln!("{}", invocation.mask(&format!("fastbrowse-mcp: {error}")));
                1
            }
        }
    })
}

/// Run the command `program` names with `args`, the arguments after the program, and return its exit code. `build`
/// is the commit the CLI reports.
pub fn main(program: &str, args: &[String], build: Build) -> i32 {
    // Before any runtime, logger or argument parsing: a helper writes nothing but its reply.
    if let Some(code) = fastbrowse_run::helper::serve(args) {
        return code;
    }
    let program_name = program;
    let identity =
        build.identity.as_ref().map_or_else(|| program_name.to_string(), |path| path.to_string_lossy().into_owned());
    let invocation = Invocation::learn(
        &std::iter::once(program.to_string()).chain(args.iter().cloned()).collect::<Vec<_>>(),
        &options::environ(),
    );
    let program = std::path::Path::new(program).file_stem();
    if program.is_some_and(|name| name == "fastbrowse-mcp") {
        mcp_command(&invocation, args)
    } else if args.first().is_some_and(|arg| arg == "native-host") {
        // Chrome starts this when the extension connects, with the extension's origin as the first argument.
        if let Some(code) = crate::extension::delegate(&args[1..]) {
            return code;
        }
        let origin = args.get(1).map_or("", String::as_str);
        match runtime().block_on(fastbrowse_browser::extension::host::run(origin)) {
            Ok(()) => 0,
            Err(error) => {
                eprintln!("{}", invocation.mask(&format!("fastbrowse native-host: {error}")));
                1
            }
        }
    } else if args.first().is_some_and(|arg| arg == "extension") {
        let (text, code) = crate::extension::command(&identity, &args[1..]);
        let text = invocation.mask(&text);
        if code == 0 {
            print!("{text}");
        } else {
            eprint!("{text}");
        }
        code
    } else if args.first().is_some_and(|arg| arg == "doctor") {
        let settings = match serve::load_settings()() {
            Ok(settings) => settings,
            Err(error) => {
                eprintln!("{}", invocation.mask(&format!("fastbrowse doctor: {}", error.0)));
                return 1;
            }
        };
        let (text, code) = runtime().block_on(crate::doctor::command(&build, &settings, &identity));
        let text = invocation.mask(&text);
        if code == 0 {
            print!("{text}");
        } else {
            eprint!("{text}");
        }
        code
    } else if args.first().is_some_and(|arg| arg == "stats") {
        let (text, code) = crate::stats::command(&args[1..], &options::environ());
        let text = invocation.mask(&text);
        if code == 0 {
            print!("{text}");
        } else {
            eprint!("{text}");
        }
        code
    } else if args.first().is_some_and(|arg| arg == "self-update") {
        let (text, code) = crate::update::command(&args[1..], &build);
        let text = invocation.mask(&text);
        if code == 0 {
            print!("{text}");
        } else {
            eprint!("{text}");
        }
        code
    } else if args.first().is_some_and(|arg| arg == "serve") {
        // Only as the first argument, so a task that mentions the word, or `--local serve`, is still a task.
        serve_command(&invocation, &args[1..])
    } else {
        // Retries, failovers and a recording that could not be written are warnings; say whose they are.
        log::init("fastbrowse");
        let context = Context {
            runner: default_runner(),
            settings: serve::load_settings(),
            environ: options::environ(),
            streams: Streams::stdio(),
            build,
            kept_at: crate::kept_trace::KeptAt::default(),
            holds: crate::cli::Holds::default(),
        };
        runtime().block_on(async {
            // Installed before the run is polled: a signal that arrives once the run has started must not find the
            // default handler, which ends the process without the exit code or the stats record.
            let interrupt = interrupted();
            until_interrupted(cli::main(args, &context), interrupt, INTERRUPT_SETTLE, &context.kept_at, &context.holds)
                .await
        })
    }
}

/// How long an interrupted run gets to stop what it started, such as a cloud browser that bills until its timeout.
const INTERRUPT_SETTLE: std::time::Duration = std::time::Duration::from_secs(15);

/// `run`'s exit code, or `interrupt`'s when that ends first. An interrupted run is dropped, which sets off the stops
/// its resources' `Drop` spawns, and those get up to `settle` to finish before the process exits (#773); work in
/// `holds` is waited for until its own deadline. The trace a dropped run keeps is named here, since the run no longer
/// can.
async fn until_interrupted(
    run: impl std::future::Future<Output = i32>,
    interrupt: impl std::future::Future<Output = i32>,
    settle: std::time::Duration,
    kept_at: &crate::kept_trace::KeptAt,
    holds: &crate::cli::Holds,
) -> i32 {
    let mut run = Box::pin(run);
    let code = tokio::select! {
        code = &mut run => return code,
        code = interrupt => code,
    };
    drop(run);
    eprintln!("{}", interrupted_notice(kept_at));
    let metrics = tokio::runtime::Handle::current().metrics();
    let settled = tokio::time::Instant::now() + settle;
    // Every task gets the settle, which an idle pooled connection's would otherwise outlast; held work gets its own.
    while (metrics.num_alive_tasks() > 0 && tokio::time::Instant::now() < settled) || holds.held() {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    code
}

/// What an interrupted run prints: that it stops, and where its trace is kept when it keeps one.
fn interrupted_notice(kept_at: &crate::kept_trace::KeptAt) -> String {
    let kept = kept_at.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
    match kept {
        Some(path) => format!("fastbrowse: interrupted, stopping the browser\n  trace: {}", path.display()),
        None => "fastbrowse: interrupted, stopping the browser".to_owned(),
    }
}

/// The exit code of the first Ctrl-C or SIGTERM: 130 or 143, as a shell reports a process those signals ended. The
/// handlers are installed when this is called, not when the future is first polled, so a caller that calls it before
/// starting the run knows the signals are caught from then on.
fn interrupted() -> impl std::future::Future<Output = i32> {
    // A handler that cannot be installed leaves the signal to end the process as it always did.
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut interrupt = signal(SignalKind::interrupt()).ok();
        let mut terminate = signal(SignalKind::terminate()).ok();
        async move {
            let wait = |stream: &mut Option<tokio::signal::unix::Signal>| {
                let stream = stream.take();
                async move {
                    match stream {
                        Some(mut stream) => {
                            stream.recv().await;
                        }
                        None => std::future::pending::<()>().await,
                    }
                }
            };
            tokio::select! {
                () = wait(&mut interrupt) => 130,
                () = wait(&mut terminate) => 143,
            }
        }
    }
    #[cfg(not(unix))]
    async {
        if tokio::signal::ctrl_c().await.is_err() {
            std::future::pending::<()>().await;
        }
        130
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    use super::{interrupted_notice, until_interrupted};

    /// Spawns, when dropped, a task that marks `stopped` a little later, as a cloud browser's stop does.
    struct StopsOnDrop(Arc<AtomicBool>);

    impl Drop for StopsOnDrop {
        fn drop(&mut self) {
            let stopped = self.0.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(100)).await;
                stopped.store(true, Ordering::SeqCst);
            });
        }
    }

    #[tokio::test]
    async fn an_interrupted_run_stops_what_it_started_before_exiting() {
        let stopped = Arc::new(AtomicBool::new(false));
        let guard = StopsOnDrop(stopped.clone());
        let run = async move {
            let _guard = guard;
            std::future::pending::<i32>().await
        };
        let code = until_interrupted(
            run,
            std::future::ready(130),
            Duration::from_secs(5),
            &Default::default(),
            &Default::default(),
        )
        .await;
        assert_eq!(code, 130);
        assert!(stopped.load(Ordering::SeqCst), "the stop the run's drop spawned was cut off");
    }

    #[test]
    fn an_interrupted_run_names_the_trace_it_keeps() {
        let kept_at = crate::kept_trace::KeptAt::default();
        assert!(!interrupted_notice(&kept_at).contains("trace:"));
        *kept_at.lock().unwrap() = Some(std::path::PathBuf::from("/state/fastbrowse/traces/1-abcdef01.jsonl"));
        assert!(interrupted_notice(&kept_at).ends_with("\n  trace: /state/fastbrowse/traces/1-abcdef01.jsonl"));
    }

    #[tokio::test]
    async fn a_run_that_ends_first_gives_its_own_code() {
        assert_eq!(
            until_interrupted(
                async { 3 },
                std::future::pending(),
                Duration::ZERO,
                &Default::default(),
                &Default::default()
            )
            .await,
            3
        );
    }
}
