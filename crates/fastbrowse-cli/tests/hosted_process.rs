//! `fastbrowse --hosted` as its own process against a stand-in for the hosted API: what only the whole binary decides,
//! the process-wide trace, the working directory's `.env` and the wait after Ctrl-C.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::Command;
use std::time::Duration;

/// A response with `body` as its JSON.
fn answer(socket: &mut TcpStream, body: &str) {
    let response = format!(
        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = socket.write_all(response.as_bytes());
}

/// The first request on `socket`, as text.
fn request(socket: &mut TcpStream) -> String {
    let mut bytes = [0; 8192];
    let size = socket.read(&mut bytes).unwrap_or_default();
    String::from_utf8_lossy(&bytes[..size]).into_owned()
}

/// A stand-in that accepts one submission and reports the run finished. Never joined: a command that fails before it
/// connects would leave a join waiting on `accept` for good.
fn finishing_api() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        let Ok((mut socket, _)) = listener.accept() else { return };
        request(&mut socket);
        answer(&mut socket, r#"{"id":"run_1","state":"succeeded","status":"complete","answer":"done"}"#);
    });
    base
}

fn fastbrowse(directory: &std::path::Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_fastbrowse"));
    command.current_dir(directory).env_remove("FASTBROWSE_API_KEY").env_remove("FASTBROWSE_TRACE");
    command
}

/// A hosted run sends its secrets to the service, and the process-wide trace (`FASTBROWSE_TRACE`) took the submission
/// with each value in it: the hosted client's trace is redacted as a local run's is.
#[test]
fn a_hosted_submission_keeps_its_secrets_out_of_the_trace() {
    let directory = tempfile::tempdir().unwrap();
    let trace = directory.path().join("trace.jsonl");
    let base = finishing_api();
    let secret = "hosted-password-must-stay-private";
    let output = fastbrowse(directory.path())
        .env("FASTBROWSE_API_KEY", "fbh_test_trace")
        .env("FASTBROWSE_BASE_URL", base)
        .env("FASTBROWSE_TRACE", &trace)
        .env("HOSTED_PASSWORD", secret)
        .args(["Report done", "--hosted", "--start", "https://ops:addr3ss-pw@example.com/"])
        .args(["--secret", "password=HOSTED_PASSWORD"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    let written = std::fs::read_to_string(trace).unwrap();
    assert!(written.contains("\"http\""), "the submission was not traced: {written}");
    assert!(!written.contains(secret), "the trace holds the secret: {written}");
    assert!(!written.contains("addr3ss-pw"), "the trace holds the start address's password: {written}");
}

/// The hosted key and address are read from `.env` beneath the process environment, as every other key is.
#[test]
fn a_hosted_key_in_dotenv_starts_a_run() {
    let directory = tempfile::tempdir().unwrap();
    let base = finishing_api();
    let dotenv = format!("FASTBROWSE_API_KEY=fbh_test_dotenv\nFASTBROWSE_BASE_URL={base}\n");
    std::fs::write(directory.path().join(".env"), dotenv).unwrap();
    let output = fastbrowse(directory.path())
        .env_remove("FASTBROWSE_BASE_URL")
        .args(["Report done", "--hosted"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
}

/// Interrupted while a slow submission waits for the response naming its run, past the usual 15-second settle, the
/// command sees the response through and cancels the run, which otherwise kept browsing and billing on the service.
#[cfg(unix)]
#[test]
fn an_interrupted_slow_submission_is_cancelled_before_the_command_exits() {
    use std::sync::mpsc;
    use std::time::Instant;

    let directory = tempfile::tempdir().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let (accepted, acceptance) = mpsc::channel();
    let server = std::thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        assert!(request(&mut socket).starts_with("POST /v1/runs "));
        accepted.send(()).unwrap();
        std::thread::sleep(Duration::from_secs(17));
        answer(&mut socket, r#"{"id":"run_slow","state":"running","steps":[]}"#);
        listener.set_nonblocking(true).unwrap();
        let deadline = Instant::now() + Duration::from_secs(4);
        while Instant::now() < deadline {
            if let Ok((mut socket, _)) = listener.accept() {
                socket.set_nonblocking(false).unwrap();
                if request(&mut socket).starts_with("POST /v1/runs/run_slow/cancel ") {
                    answer(&mut socket, "{}");
                    return true;
                }
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        false
    });
    let mut child = fastbrowse(directory.path())
        .env("FASTBROWSE_API_KEY", "fbh_test_interrupt")
        .env("FASTBROWSE_BASE_URL", base)
        .args(["Report done", "--hosted"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    acceptance.recv_timeout(Duration::from_secs(10)).unwrap();
    // SAFETY: the child is ours and has not been waited on, so its id names it.
    assert_eq!(unsafe { libc::kill(child.id() as i32, libc::SIGINT) }, 0);
    assert_eq!(child.wait().unwrap().code(), Some(130));
    assert!(server.join().unwrap(), "the accepted run was left running on the service without a cancel");
}

/// A refusal that echoes the submitted input (a 422 detail holding a secret's value) reaches stderr and `--json`
/// stdout through the error text, so the hosted client redacts it as it does the trace.
#[test]
fn a_hosted_refusal_echoing_a_secret_keeps_it_out_of_the_output() {
    let directory = tempfile::tempdir().unwrap();
    let secret = "hosted-refusal-password-7f3a";
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        let Ok((mut socket, _)) = listener.accept() else { return };
        request(&mut socket);
        let body = serde_json::json!({"detail": [{"loc": ["body", "secrets", 0], "msg": "Invalid secret",
            "input": {"name": "password", "value": secret, "origins": ["https://example.com"]}}]})
        .to_string();
        let response = format!(
            "HTTP/1.1 422 Unprocessable\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = socket.write_all(response.as_bytes());
    });
    let output = fastbrowse(directory.path())
        .env("FASTBROWSE_API_KEY", "fbh_test_refusal")
        .env("FASTBROWSE_BASE_URL", base)
        .env("HOSTED_PASSWORD", secret)
        .args(["Report done", "--hosted", "--json", "--start", "https://example.com/"])
        .args(["--secret", "password=HOSTED_PASSWORD"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    for bytes in [&output.stdout, &output.stderr] {
        let text = String::from_utf8_lossy(bytes);
        assert!(!text.contains(secret), "the refusal leaked the secret: {text}");
    }
}
