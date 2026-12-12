//! `fastbrowse doctor`: one pass over what a run needs, printed as `ok`, `FAIL` or `skip` lines, exiting 1 when any
//! check failed. A setup problem that used to surface as a bare CDP error now names itself here first.
//!
//! It reports names and paths only, never a secret's value: a missing key is named by its variable, never printed.

use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

#[cfg(not(windows))]
use tokio::io::AsyncReadExt;
use tokio::process::Command;

use fastbrowse_clients::environment::Settings;

use crate::cli::Build;
use crate::options;

/// How a check ended. `Skip` is a check that cannot be made on this machine, not a failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Level {
    Ok,
    Fail,
    Skip,
}

impl Level {
    fn label(self) -> &'static str {
        match self {
            Level::Ok => "ok",
            Level::Fail => "FAIL",
            Level::Skip => "skip",
        }
    }
}

/// The report and the exit code: 1 when any line failed, 0 otherwise.
fn report(lines: &[(Level, String)]) -> (String, i32) {
    let mut out = String::new();
    for (level, message) in lines {
        out.push_str(&format!("{:<4}  {message}\n", level.label()));
    }
    let failed = lines.iter().any(|(level, _)| *level == Level::Fail);
    (out, i32::from(failed))
}

/// What the installer left: a record of this fastbrowse as the extension's host, none, or a registry that could not be read.
enum Registration {
    Present,
    Missing,
    Unreadable(String),
}

/// `fastbrowse doctor` extension-host lines: the live connection and the installer registration, separately.
/// A connected browser is what a run needs; a missing or unreadable registration record only matters when nothing is connected.
fn extension_host_lines(registration: &Registration, connected: usize, unreachable: &[String]) -> Vec<(Level, String)> {
    let mut lines = Vec::new();
    if connected > 0 {
        lines.push((
            Level::Ok,
            format!("extension host: connected ({} browser{})", connected, if connected == 1 { "" } else { "s" }),
        ));
    } else if !unreachable.is_empty() {
        // A sandbox that hides the host directory or refuses its socket is not fixed by reinstalling the extension.
        lines.push((
            Level::Fail,
            format!(
                "extension host: not reachable from this process ({}); a sandbox around it must let it read the host directory and connect to its sockets",
                unreachable.join("; ")
            ),
        ));
    } else {
        lines.push((Level::Fail, "extension host: not connected; run `fastbrowse extension install`, add the extension in Chrome, and keep that Chrome open".into()));
    }
    let usable = if connected > 0 { Level::Ok } else { Level::Fail };
    lines.push(match registration {
        Registration::Present => (Level::Ok, "extension registration: present".into()),
        Registration::Missing if connected > 0 => {
            (Level::Ok, "extension registration: none, but a connected host is usable (run `fastbrowse extension install` to record it)".into())
        }
        Registration::Missing => (Level::Fail, "extension registration: none".into()),
        Registration::Unreadable(error) if connected > 0 => {
            (usable, format!("extension registration: unreadable ({error}), but a connected host is usable"))
        }
        Registration::Unreadable(error) => (usable, format!("extension registration: unreadable ({error})")),
    });
    lines
}

/// The extension-host lines from the output and exit code of `fastbrowse extension status --json`. A non-zero exit or
/// output that is not JSON is a failure of its own, never read as an empty status.
fn extension_status_lines(status: &str, code: i32) -> Vec<(Level, String)> {
    if code != 0 {
        return vec![(Level::Fail, format!("extension host: {}", status.trim()))];
    }
    let parsed: serde_json::Value = match serde_json::from_str(status) {
        Ok(parsed) => parsed,
        Err(error) => return vec![(Level::Fail, format!("extension host: status output is not JSON ({error})"))],
    };
    let registration = match parsed.get("registrationError").and_then(|v| v.as_str()) {
        Some(error) => Registration::Unreadable(error.to_string()),
        None if parsed.get("registered").and_then(|v| v.as_bool()) == Some(true) => Registration::Present,
        None => Registration::Missing,
    };
    let connected = parsed.get("connected").and_then(|v| v.as_array()).map_or(0, |a| a.len());
    let unreachable: Vec<String> = parsed
        .get("unreachable")
        .and_then(|v| v.as_array())
        .map(|a| a.iter().filter_map(|u| u.get("reason").and_then(|r| r.as_str()).map(String::from)).collect())
        .unwrap_or_default();
    extension_host_lines(&registration, connected, &unreachable)
}

/// `fastbrowse doctor`: build the checks, run them, and report. `program` is the command this install runs as, which
/// the extension host registration is keyed on.
pub async fn command(build: &Build, settings: &Settings, program: &str) -> (String, i32) {
    let mut lines: Vec<(Level, String)> = Vec::new();
    lines.push((Level::Ok, build.version_line()));

    // The model keys, named by their variable and never by value. A key that is missing is why a run stops before it
    // starts, and the error already names the one to set.
    match options::check_model_keys(settings) {
        Ok(()) => lines.push((Level::Ok, "model keys: present".into())),
        Err(error) => lines.push((Level::Fail, format!("model keys: {}", error.0))),
    }

    // Chrome, which a run that starts its own browser needs and which the extension also lives inside.
    match options::find_chrome(settings.chrome.as_deref()) {
        Some(path) => lines.push(check_chrome(&path).await),
        None => lines.push((Level::Fail, "chrome: not found; install Chrome, or name it in FASTBROWSE_CHROME".into())),
    }

    // The extension's host, from `fastbrowse extension status --json`. A run needs a connected browser, not a
    // registration record: the two are reported as separate lines, and the registration gap is not a failure while a
    // usable host is connected (#1657).
    let (status, code) = crate::extension::command(program, &["status".to_string(), "--json".to_string()]);
    lines.extend(extension_status_lines(&status, code));

    lines.push(temp_space());

    match memory() {
        Some(message) => lines.push((Level::Ok, message)),
        None => lines.push((Level::Skip, "memory: not reported on this system".into())),
    }

    // Orphan browsers are not counted here: reading the process table portably needs a dependency this binary does not
    // carry. Said out loud rather than passed off as clean.
    lines.push((Level::Skip, "orphan browsers: not checked".into()));

    report(&lines)
}

async fn check_chrome(binary: &Path) -> (Level, String) {
    let mut command = Command::new(binary);
    command.arg("--version");
    match probe_version(&mut command, Duration::from_secs(5)).await {
        Ok(version) => (Level::Ok, format!("chrome: {} ({version})", binary.display())),
        Err(error) => (Level::Fail, format!("chrome: {} {error}", binary.display())),
    }
}

const VERSION_OUTPUT_LIMIT: usize = 4096;

#[cfg(not(windows))]
async fn probe_version(command: &mut Command, limit: Duration) -> Result<String, String> {
    #[cfg(unix)]
    command.process_group(0);
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|error| format!("could not run --version: {error}"))?;
    let mut stdout = child.stdout.take().expect("stdout is piped");
    let mut bytes = Vec::new();
    // Read before waiting: a wrapper can leave stdout open in a helper after exiting, and reaping it first would
    // release the PID that names the process group we need to signal if the read times out.
    let result = tokio::time::timeout(limit, async {
        (&mut stdout).take((VERSION_OUTPUT_LIMIT + 1) as u64).read_to_end(&mut bytes).await?;
        if bytes.len() > VERSION_OUTPUT_LIMIT {
            return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "--version output exceeds 4096 bytes"));
        }
        child.wait().await
    });
    let status = match result.await {
        Ok(Ok(status)) => status,
        failure => {
            drop(stdout);
            #[cfg(unix)]
            if let Some(pid) = child.id().and_then(|id| libc::pid_t::try_from(id).ok()) {
                // SAFETY: the unreaped child still owns this PID, and process_group(0) made it the group leader.
                // A negative PID signals only that group, including helpers the wrapper left behind.
                unsafe { libc::kill(-pid, libc::SIGKILL) };
            }
            // Reap the child after the group signal, or kill it directly where there is no group signal.
            let _ = child.kill().await;
            return Err(match failure {
                Ok(Err(error)) => format!("could not read --version: {error}"),
                _ => format!("--version timed out after {} ms", limit.as_millis()),
            });
        }
    };
    version_text(status, &bytes)
}

#[cfg(windows)]
async fn probe_version(command: &mut Command, limit: Duration) -> Result<String, String> {
    use std::io::Read;
    use std::os::windows::io::AsRawHandle;
    use std::ptr::null_mut;
    use windows_sys::Win32::{Foundation::ERROR_BROKEN_PIPE, System::Pipes::PeekNamedPipe};

    let (mut reader, writer) = std::io::pipe().map_err(|error| format!("could not capture --version: {error}"))?;
    let spawned =
        command.stdin(Stdio::null()).stdout(Stdio::from(writer)).stderr(Stdio::null()).kill_on_drop(true).spawn();
    command.stdout(Stdio::null());
    let mut child = spawned.map_err(|error| format!("could not run --version: {error}"))?;

    let mut bytes = [0; VERSION_OUTPUT_LIMIT + 1];
    let mut length = 0;
    // The launcher may exit while its helper holds the writer. Read only bytes already in the pipe, so no
    // blocking background read can keep the runtime alive after the timeout or the launcher exits.
    let result = tokio::time::timeout(limit, async {
        loop {
            let status = child.try_wait()?;
            let mut available = 0;
            // SAFETY: the pipe reader owns a valid handle and available is a writable DWORD.
            let peeked =
                unsafe { PeekNamedPipe(reader.as_raw_handle(), null_mut(), 0, null_mut(), &mut available, null_mut()) };
            if peeked == 0 {
                let error = std::io::Error::last_os_error();
                if error.raw_os_error() != Some(ERROR_BROKEN_PIPE as i32) {
                    return Err(error);
                }
            }
            let count = (available as usize).min(bytes.len() - length);
            if count > 0 {
                // No other reader can consume these bytes between the peek and read.
                reader.read_exact(&mut bytes[length..length + count])?;
                length += count;
                if length > VERSION_OUTPUT_LIMIT {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "--version output exceeds 4096 bytes",
                    ));
                }
            }
            if let Some(status) = status {
                return Ok(status);
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;

    match result {
        Ok(Ok(status)) => version_text(status, &bytes[..length]),
        failure => {
            drop(reader);
            let _ = child.kill().await;
            Err(match failure {
                Ok(Err(error)) => format!("could not read --version: {error}"),
                _ => format!("--version timed out after {} ms", limit.as_millis()),
            })
        }
    }
}

fn version_text(status: std::process::ExitStatus, bytes: &[u8]) -> Result<String, String> {
    if !status.success() {
        return Err(format!("--version exited with {status}"));
    }
    let text = String::from_utf8_lossy(bytes);
    let version = text.trim();
    if version.is_empty() {
        return Err("--version returned no output".into());
    }
    Ok(version.into())
}

/// Whether the temporary directory can be written to, which a download, a recording or an attachment needs.
fn temp_space() -> (Level, String) {
    let dir = std::env::temp_dir();
    match tempfile::NamedTempFile::new_in(&dir) {
        Ok(_) => (Level::Ok, format!("temp space: {} is writable", dir.display())),
        Err(error) => (Level::Fail, format!("temp space: {} is not writable: {error}", dir.display())),
    }
}

/// Total and available memory from `/proc/meminfo`, where the kernel offers it.
fn memory() -> Option<String> {
    let text = std::fs::read_to_string("/proc/meminfo").ok()?;
    let field = |name: &str| {
        text.lines().find_map(|line| {
            let (key, rest) = line.split_once(':')?;
            (key == name).then(|| rest.split_whitespace().next().map(str::to_string)).flatten()
        })
    };
    let total = field("MemTotal")?;
    let available = field("MemAvailable")?;
    Some(format!("memory: {available} kB available of {total} kB"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn chrome_probe_rejects_oversized_output() {
        let mut fixture = Command::new(std::env::current_exe().unwrap());
        fixture.args(["--ignored", "--exact", "doctor::tests::chrome_probe_oversized_fixture", "--nocapture"]);
        let error = probe_version(&mut fixture, Duration::from_secs(5)).await.unwrap_err();
        assert!(error.contains("--version output exceeds"), "{error}");
    }

    #[test]
    #[ignore = "launched by the version-probe output regression"]
    fn chrome_probe_oversized_fixture() {
        print!("{}", "x".repeat(VERSION_OUTPUT_LIMIT + 1));
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn chrome_probe_captures_windows_command_output() {
        let mut shell = Command::new("cmd.exe");
        shell.args(["/d", "/c", "echo Chrome 123"]);
        assert_eq!(probe_version(&mut shell, Duration::from_secs(5)).await.unwrap(), "Chrome 123");
    }

    /// The probe returns once the launcher exits, though the launcher's helper still holds its stdout, and the runtime
    /// that ran the probe shuts down with that helper alive. Every step waits on an event: the launcher prints only
    /// after its helper says it started, the probe thread reports only after its runtime is dropped, and the helper
    /// holds a socket to this test that closes when it exits. The limits below only bound a hang; no step passes on
    /// elapsed time.
    #[cfg(windows)]
    #[test]
    fn chrome_probe_runtime_exits_while_helper_holds_stdout() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let (send, receive) = std::sync::mpsc::channel();
        let probe = std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
            let mut command = Command::new(std::env::current_exe().unwrap());
            command
                .args(["--ignored", "--exact", "doctor::tests::chrome_probe_windows_fixture", "--nocapture"])
                .env("FASTBROWSE_DOCTOR_FIXTURE", address.to_string())
                .env_remove("FASTBROWSE_DOCTOR_HELPER");
            let result = runtime.block_on(probe_version(&mut command, Duration::from_secs(60)));
            drop(runtime);
            send.send(result).unwrap();
        });

        let result = receive.recv_timeout(Duration::from_secs(120)).expect("the probe and runtime exited");
        probe.join().unwrap();
        // Checked before waiting on the helper, which a failed probe may never have started.
        let version = result.expect("the probe returned the launcher's output");
        // The helper connected before the launcher printed, so it is waiting in the backlog and still holds stdout.
        let (mut helper, _) = listener.accept().unwrap();
        helper.write_all(b"stop").unwrap();
        helper.set_read_timeout(Some(Duration::from_secs(120))).unwrap();
        helper.read_to_end(&mut Vec::new()).expect("the helper exited");
        // The launcher is a test binary run with --nocapture, so its own harness lines share the captured output.
        assert!(version.contains("Chrome 123"), "{version}");
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "launched by the Windows version-probe regression"]
    fn chrome_probe_windows_fixture() {
        use std::io::{BufRead, Read, Write};
        let arguments = ["--ignored", "--exact", "doctor::tests::chrome_probe_windows_fixture", "--nocapture"];
        if std::env::var_os("FASTBROWSE_DOCTOR_HELPER").is_some() {
            let address = std::env::var("FASTBROWSE_DOCTOR_FIXTURE").unwrap();
            let mut test = std::net::TcpStream::connect(address).unwrap();
            // Tell the launcher this process runs and holds stdout, then hold it until the test says stop.
            eprintln!("started");
            let _ = test.read(&mut [0; 4]).unwrap();
            // The socket closing as this process exits is the test's signal that the helper is gone.
        } else {
            let mut helper = std::process::Command::new(std::env::current_exe().unwrap())
                .args(arguments)
                .env("FASTBROWSE_DOCTOR_HELPER", "1")
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            let mut started = String::new();
            std::io::BufReader::new(helper.stderr.take().unwrap()).read_line(&mut started).unwrap();
            assert_eq!(started.trim(), "started");
            // Simulate a wrapper exiting without closing the helper's copy of stdout.
            drop(helper);
            println!("Chrome 123");
            std::io::stdout().flush().unwrap();
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn chrome_probe_requires_output_and_success() {
        let limit = Duration::from_secs(5);
        let mut shell = Command::new("/bin/sh");
        shell.args(["-c", "printf 'Chrome 123\n'"]);
        assert_eq!(probe_version(&mut shell, limit).await.unwrap(), "Chrome 123");
        let mut shell = Command::new("/bin/sh");
        shell.args(["-c", "printf 'Chrome 123\n'; exit 7"]);
        assert!(probe_version(&mut shell, limit).await.unwrap_err().contains("exit status: 7"));
        let mut shell = Command::new("/bin/sh");
        shell.args(["-c", "exit 0"]);
        assert_eq!(probe_version(&mut shell, limit).await.unwrap_err(), "--version returned no output");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn chrome_probe_times_out_after_stdout_closes() {
        let mut shell = Command::new("/bin/sh");
        // The shell itself stalls, so this test leaves no separate process to clean up.
        shell.args(["-c", "exec 1>&-; while :; do :; done"]);
        let error = probe_version(&mut shell, Duration::from_millis(50)).await.unwrap_err();
        assert_eq!(error, "--version timed out after 50 ms");
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn timed_out_chrome_probe_kills_helper_after_wrapper_exits() {
        let pid_file = std::env::temp_dir().join(format!("fastbrowse-doctor-helper-{}", std::process::id()));
        let mut shell = Command::new("/bin/sh");
        // The helper inherits the pipe. It exits on its own after a few seconds even if group cleanup regresses.
        shell.args(["-c", r#"sleep 5 & printf '%s' "$!" > "$1"; exit 0"#, "wrapper"]).arg(&pid_file);
        let error = probe_version(&mut shell, Duration::from_millis(300)).await.unwrap_err();
        let pid = std::fs::read_to_string(&pid_file);
        std::fs::remove_file(&pid_file).unwrap();
        let stat = format!("/proc/{}/stat", pid.unwrap().parse::<u32>().unwrap());
        assert_eq!(error, "--version timed out after 300 ms");
        tokio::time::timeout(Duration::from_secs(1), async {
            // A killed helper may remain a zombie until its new Unix parent reaps it.
            while std::fs::read_to_string(&stat)
                .is_ok_and(|text| text.rsplit_once(") ").is_some_and(|(_, state)| !state.starts_with('Z')))
            {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the timeout kills the wrapper's helper");
    }

    #[test]
    fn a_failed_line_makes_the_exit_code_one() {
        let (text, code) = report(&[(Level::Ok, "a".into()), (Level::Fail, "b".into())]);
        assert_eq!(code, 1);
        assert!(text.contains("FAIL  b"));
    }

    #[test]
    fn skips_and_oks_alone_exit_zero() {
        let (text, code) = report(&[(Level::Ok, "a".into()), (Level::Skip, "c".into())]);
        assert_eq!(code, 0);
        assert!(text.contains("skip  c"));
    }
    #[test]
    fn extension_host_lines_treat_connected_unregistered_as_usable() {
        let lines = extension_host_lines(&Registration::Missing, 1, &[]);
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].0, Level::Ok);
        assert!(lines[0].1.contains("connected"), "{}", lines[0].1);
        assert_eq!(lines[1].0, Level::Ok);
        assert!(lines[1].1.contains("usable"), "{}", lines[1].1);
    }

    #[test]
    fn extension_host_lines_fail_when_nothing_is_connected() {
        let lines = extension_host_lines(&Registration::Missing, 0, &[]);
        assert_eq!(lines[0].0, Level::Fail);
        assert_eq!(lines[1].0, Level::Fail);
        let (text, code) = report(&lines);
        assert_eq!(code, 1, "{text}");
    }

    #[test]
    fn extension_host_lines_name_an_unreachable_host_instead_of_prescribing_a_reinstall() {
        let lines = extension_host_lines(&Registration::Present, 0, &["cannot read /d: denied".to_string()]);
        assert_eq!(lines[0].0, Level::Fail);
        assert!(lines[0].1.contains("cannot read /d: denied"), "{}", lines[0].1);
        assert!(!lines[0].1.contains("extension install"), "{}", lines[0].1);
    }

    #[test]
    fn extension_host_lines_pass_when_registered_and_connected() {
        let lines = extension_host_lines(&Registration::Present, 2, &[]);
        assert!(lines.iter().all(|(level, _)| *level == Level::Ok), "{lines:?}");
        let (_, code) = report(&lines);
        assert_eq!(code, 0);
    }

    #[test]
    fn a_connected_host_passes_beside_unreachable_ones() {
        let status = r#"{"registered":true,"connected":[{"label":"Work"}],"unreachable":[{"reason":"cannot connect to /x.sock: denied"}]}"#;
        let lines = extension_status_lines(status, 0);
        assert_eq!(lines[0].0, Level::Ok);
        assert!(lines[0].1.contains("connected (1 browser)"), "{}", lines[0].1);
        assert_eq!(report(&lines).1, 0);
    }

    #[test]
    fn an_unreadable_registry_is_the_registration_line_and_the_connection_still_counts() {
        let status = r#"{"registered":false,"registrationError":"cannot read installs.json: denied","connected":[{"label":"Work"}],"unreachable":[]}"#;
        let lines = extension_status_lines(status, 0);
        assert_eq!(lines[0].0, Level::Ok);
        assert!(lines[1].1.contains("cannot read installs.json: denied"), "{}", lines[1].1);
        assert_eq!(lines[1].0, Level::Ok);

        let nothing = r#"{"registered":false,"registrationError":"cannot read installs.json: denied","connected":[],"unreachable":[]}"#;
        let lines = extension_status_lines(nothing, 0);
        assert_eq!(lines[0].0, Level::Fail);
        assert_eq!(lines[1].0, Level::Fail);
        assert!(lines[1].1.contains("unreadable"), "{}", lines[1].1);
    }

    #[test]
    fn unparseable_status_output_is_its_own_failure() {
        let lines = extension_status_lines("not json", 0);
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].0, Level::Fail);
        assert!(lines[0].1.contains("not JSON"), "{}", lines[0].1);
    }

    #[test]
    fn a_failing_status_command_reports_its_message() {
        let lines = extension_status_lines("fastbrowse: boom\n", 1);
        assert_eq!(lines, vec![(Level::Fail, "extension host: fastbrowse: boom".to_string())]);
    }
}
