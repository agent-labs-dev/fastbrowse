//! What the run, the native host and the extension say to each other.
//!
//! Between Chrome and the host, messages use native messaging's framing: a 4-byte native-endian length, then JSON.
//! Between a run and the host, they are JSON lines on a per-user local socket. The host tags each run's messages
//! with its connection id (`conn`) on the way in and routes by it on the way out, so it reads nothing else.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::BrowserError;

/// The relay contract's version. A host or extension speaking another one fails the run before any spend.
pub const PROTOCOL: u32 = 1;

/// The native-messaging host name the extension connects to.
pub const HOST_NAME: &str = "dev.fastbrowse.host";

/// Extension ids allowed to start the host. The first is pinned by the manifest's `key`; its private key is in pass as
/// `dev/FASTBROWSE_EXTENSION_KEY_PEM`, for the first Web Store upload, which keeps the id.
pub const EXTENSION_IDS: [&str; 1] = ["ghodfgfhbfaghhfdabopagbfopdjgpop"];

/// Chrome refuses a message from the host to the extension above 1 MB; larger ones go in chunks.
pub const MAX_TO_EXTENSION: usize = 1024 * 1024;

/// Chrome sends the host messages up to 64 MiB.
pub const MAX_FROM_EXTENSION: usize = 64 * 1024 * 1024;

/// CDP commands the extension relays. Everything else is refused in the extension, so a run can reach the
/// user's profile only through the page: no cookies, storage or saved passwords.
pub const ALLOWED_METHODS: &str = include_str!("../../extension/allowed-methods.json");

/// The extension version that relays every method [`required_methods`] names. The extension reaches users from the
/// Chrome Web Store, on the Store's review schedule, while a fastbrowse release reaches them from PyPI hours after a
/// tag: the two drift unless a release is held, so a run names this version when the browser's copy is older.
pub const MIN_EXTENSION_VERSION: &str = "0.1.2";

/// Methods a run sends best-effort, which an older copy lacks and the run still works without. Each is logged as a
/// warning when the extension does not relay it, never a reason to refuse the run before it starts.
pub const BEST_EFFORT: [&str; 6] = [
    // Older Store copies release interception when closing the run detaches chrome.debugger instead.
    "Fetch.disable",
    // Only adds the chooser a page opens from a script: the session sends it and runs on when it is refused.
    "Page.setInterceptFileChooserDialog",
    // Where a same-site, cross-origin frame is drawn: without all four, such a frame is left unread.
    FRAME_GEOMETRY[0],
    FRAME_GEOMETRY[1],
    FRAME_GEOMETRY[2],
    FRAME_GEOMETRY[3],
];

/// The methods that map a point of a frame with no CDP session of its own onto its page.
pub const FRAME_GEOMETRY: [&str; 4] =
    ["DOM.getBoxModel", "DOM.getFrameOwner", "DOM.getNodeForLocation", "DOM.scrollIntoViewIfNeeded"];

/// What a connected browser's host writes next to its socket once it is listening, so a run can find it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HostRecord {
    /// A random id the extension keeps in its storage: one per browser profile.
    pub browser_id: String,
    /// The name the user gave this browser in the extension's popup, or the browser's own name.
    pub label: String,
    /// The browser's product, from its user agent: `Chrome`, `Edge`, `Brave` or `Chromium`.
    pub browser: String,
    pub version: String,
    pub protocol: u32,
    pub pid: u32,
    pub socket: PathBuf,
}

/// Where hosts put their sockets and records: a private per-user directory.
pub fn host_dir() -> PathBuf {
    host_dir_from(|name| std::env::var_os(name), Path::new("/run/user"))
}

fn host_dir_from(
    var: impl Fn(&str) -> Option<OsString>,
    #[cfg_attr(not(target_os = "linux"), allow(unused_variables))] run_user: &Path,
) -> PathBuf {
    if let Some(dir) = var("FASTBROWSE_EXTENSION_DIR") {
        return PathBuf::from(dir);
    }
    #[cfg(target_os = "linux")]
    if let Some(runtime) = var("XDG_RUNTIME_DIR").map(PathBuf::from).or_else(|| login_runtime_dir(run_user)) {
        return runtime.join("fastbrowse-hosts");
    }
    let home = var("HOME").or_else(|| var("USERPROFILE")).map(PathBuf::from);
    let home = home.unwrap_or_else(std::env::temp_dir);
    if cfg!(target_os = "macos") {
        home.join("Library/Caches/fastbrowse/hosts")
    } else if cfg!(windows) {
        var("LOCALAPPDATA").map_or_else(|| home.join("AppData/Local"), PathBuf::from).join("fastbrowse/hosts")
    } else {
        home.join(".cache/fastbrowse/hosts")
    }
}

/// The user's runtime directory under `run_user`, which systemd-logind creates and sets XDG_RUNTIME_DIR to. The
/// host Chrome starts has the variable, but a shell whose tool keeps only a core environment (Codex's
/// `inherit = "core"`) does not, so a run there read another directory and found no browser connected. Reading
/// the directory itself puts both on the same one. Only a directory the user owns is used, since a host's socket
/// must not land where another user can reach it.
#[cfg(target_os = "linux")]
fn login_runtime_dir(run_user: &Path) -> Option<PathBuf> {
    use std::os::unix::fs::MetadataExt;
    // SAFETY: getuid cannot fail.
    let uid = unsafe { libc::getuid() };
    let dir = run_user.join(uid.to_string());
    std::fs::metadata(&dir).is_ok_and(|meta| meta.is_dir() && meta.uid() == uid).then_some(dir)
}

/// The CDP methods in [`ALLOWED_METHODS`].
pub fn allowed_methods() -> Vec<String> {
    serde_json::from_str(ALLOWED_METHODS).expect("the extension's allowed-methods.json is a JSON list of strings")
}

/// The CDP methods a run cannot start without: every allowed method except the [`BEST_EFFORT`] ones. An extension
/// that relays these drives any task; a copy that lacks one would refuse a command mid-task, so the run is refused
/// before it spends anything and names what is missing.
pub fn required_methods() -> Vec<String> {
    allowed_methods().into_iter().filter(|method| !BEST_EFFORT.contains(&method.as_str())).collect()
}

/// Split one message for the extension into frames Chrome accepts. A message that fits goes as it is; a larger one
/// becomes `{"chunk": {"id", "index", "count", "data"}}` frames the extension joins before parsing.
pub fn frames_for_extension(message: &str, chunk_id: u64) -> Vec<String> {
    if message.len() <= MAX_TO_EXTENSION {
        return vec![message.to_owned()];
    }
    // Room for the envelope and for JSON-escaping the slice, which at worst doubles a quote or backslash.
    let room = MAX_TO_EXTENSION / 2 - 256;
    let mut pieces = vec![];
    let mut rest = message;
    while !rest.is_empty() {
        let mut end = rest.len().min(room);
        while !rest.is_char_boundary(end) {
            end -= 1;
        }
        pieces.push(&rest[..end]);
        rest = &rest[end..];
    }
    let count = pieces.len();
    pieces
        .into_iter()
        .enumerate()
        .map(|(index, data)| {
            serde_json::json!({"chunk": {"id": chunk_id, "index": index, "count": count, "data": data}}).to_string()
        })
        .collect()
}

/// The browsers a run can reach, read from the host records in a directory.
#[derive(Debug, Default)]
pub struct HostScan {
    /// Every browser whose extension is connected to a running host, by label.
    pub connected: Vec<(PathBuf, HostRecord)>,
    /// Why the directory, a record, or a record's host could not be read or reached from this process, other than
    /// its host being gone. A record's entry keeps it, so a run that names that browser is told why it cannot use it.
    pub unreachable: Vec<(Option<HostRecord>, String)>,
}

/// Every browser whose extension is connected to a running host, read from the records in `dir`.
pub fn connected_hosts(dir: &Path) -> HostScan {
    let mut scan = HostScan::default();
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return scan,
        Err(error) => {
            scan.unreachable.push((None, format!("cannot read {}: {error}", dir.display())));
            return scan;
        }
    };
    let paths = entries
        .flatten()
        .map(|entry| entry.path())
        // A record being written is a dot file until it is renamed into place.
        .filter(|path| {
            path.extension().is_some_and(|x| x == "json")
                && !path.file_name().is_some_and(|name| name.to_string_lossy().starts_with('.'))
        });
    for path in paths {
        let bytes = match std::fs::read(&path) {
            Ok(bytes) => bytes,
            // The host removed its record between the listing and this read: it has gone.
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            // A record this process may not read can be a connected browser's, so dropping it told the run to
            // install an extension that was already connected.
            Err(error) => {
                scan.unreachable.push((None, format!("cannot read {}: {error}", path.display())));
                continue;
            }
        };
        let Ok(record) = serde_json::from_slice::<HostRecord>(&bytes) else { continue };
        match host_listening(&record) {
            Ok(true) => scan.connected.push((path, record)),
            Ok(false) => {}
            Err(error) => {
                let why = format!("cannot connect to {}: {error}", record.socket.display());
                scan.unreachable.push((Some(record), why));
            }
        }
    }
    scan.connected.sort_by(|a, b| a.1.label.cmp(&b.1.label));
    scan
}

/// Whether the host that wrote a record still listens. A host that was killed leaves its record and socket file
/// behind, and that socket refuses. The record's pid is no proof either way: an agent's sandbox, such as Codex's
/// bwrap, runs this process in its own PID namespace where the host's pid does not exist, so every connected browser
/// looked gone (#1344). Connecting asks the question the run needs answered; the host serves the probe as a run
/// that sends nothing, and its release names no tab.
#[cfg(unix)]
fn host_listening(record: &HostRecord) -> std::io::Result<bool> {
    let socket = socket2::Socket::new(socket2::Domain::UNIX, socket2::Type::STREAM, None)?;
    // A host that stopped accepting, such as one in a paused browser, fills its accept queue, and a blocking connect
    // waits until it accepts again: a run that named another browser hung on it. Non-blocking, it answers at once.
    socket.set_nonblocking(true)?;
    match socket.connect(&socket2::SockAddr::unix(&record.socket)?) {
        Ok(()) => Ok(true),
        // Linux answers a full accept queue with EAGAIN: the host is there and listening, only not accepting yet.
        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => Ok(true),
        Err(error) if matches!(error.kind(), std::io::ErrorKind::ConnectionRefused | std::io::ErrorKind::NotFound) => {
            Ok(false)
        }
        Err(error) => Err(error),
    }
}

/// A dead host's pipe is gone with it. Listing the pipes, rather than opening this one, leaves the host's waiting
/// instance free for the run that dials it.
#[cfg(windows)]
fn host_listening(record: &HostRecord) -> std::io::Result<bool> {
    let Some(name) = record.socket.file_name() else { return Ok(false) };
    Ok(std::fs::read_dir(r"\\.\pipe\")?.flatten().any(|pipe| pipe.file_name() == name))
}

/// Whether `wanted` names the browser a record belongs to: its label, browser id or product, any case.
pub fn names_host(record: &HostRecord, wanted: &str) -> bool {
    [&record.label, &record.browser_id, &record.browser].iter().any(|name| name.eq_ignore_ascii_case(wanted))
}

/// The connected browser a run uses: the one named `wanted` (its label, browser id or product, any case), or the
/// only one connected. Nothing connected is an outage, so the run ends `error`, with `retryable` true, before any spend.
pub fn pick_host(dir: &Path, wanted: Option<&str>) -> Result<(PathBuf, HostRecord), BrowserError> {
    let HostScan { connected: mut hosts, unreachable } = connected_hosts(dir);
    let names = |hosts: &[(PathBuf, HostRecord)]| {
        hosts.iter().map(|(_, r)| format!("{} ({} {})", r.label, r.browser, r.version)).collect::<Vec<_>>().join(", ")
    };
    let matches = names_host;
    // A sandbox that hides the directory or refuses the socket is not fixed by reinstalling the extension.
    let refused = |reasons: Vec<&str>| {
        BrowserError::Unavailable(format!(
            "no browser's fastbrowse extension can be reached from this process ({}). A sandbox around this \
             process must let it read {} and connect to the sockets in it, or the run needs that sandbox off",
            reasons.join("; "),
            dir.display()
        ))
    };
    if hosts.is_empty() && !unreachable.is_empty() {
        return Err(refused(unreachable.iter().map(|(_, why)| why.as_str()).collect()));
    }
    if hosts.is_empty() {
        // Naming the directory shows a run and a host that disagree on it, which a reinstall does not fix. A Chrome
        // that closed between runs, and an agent shell with no display, each sent the caller away with no way forward
        // named (#1510): `--open-chrome` is the desktop's, `--cloud` the one a shell with no window has.
        return Err(BrowserError::Unavailable(format!(
            "no browser has the fastbrowse extension connected (looked in {}). Run `fastbrowse extension status` to see the installs the \
             extension would start, `fastbrowse extension install` if none is registered, add the extension to Chrome, \
             and keep that Chrome open. On a desktop, `--open-chrome` starts Chrome and waits for it to connect; a shell \
             with no display has no Chrome to open, so a task that needs none of its sign-ins runs there with `--cloud`",
            dir.display()
        )));
    }
    match wanted {
        Some(wanted) => {
            let mut found: Vec<_> = hosts.iter().filter(|(_, r)| matches(r, wanted)).cloned().collect();
            let blocked: Vec<&str> = unreachable
                .iter()
                // A record this process could not read may be the named browser's.
                .filter(|(record, _)| record.as_ref().is_none_or(|r| matches(r, wanted)))
                .map(|(_, why)| why.as_str())
                .collect();
            match found.len() {
                1 => Ok(found.remove(0)),
                // The named browser is connected but this process may not reach it, while another browser it can.
                0 if !blocked.is_empty() => Err(refused(blocked)),
                0 => Err(BrowserError::failed(
                    "extension/unnamed",
                    format!("no connected browser is named {wanted:?}; connected: {}", names(&hosts)),
                )),
                _ => Err(BrowserError::failed(
                    "extension/ambiguous",
                    format!(
                        "{wanted:?} names more than one connected browser ({}); give each a label in the extension's \
                     popup",
                        names(&found)
                    ),
                )),
            }
        }
        None if hosts.len() == 1 => Ok(hosts.remove(0)),
        None => Err(BrowserError::failed(
            "extension/ambiguous",
            format!(
                "more than one browser has the fastbrowse extension connected ({}); pick one with --extension-browser",
                names(&hosts)
            ),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_small_message_goes_whole() {
        assert_eq!(frames_for_extension("{\"id\":1}", 7), vec!["{\"id\":1}".to_owned()]);
    }

    #[test]
    fn a_large_message_goes_in_frames_under_chromes_limit_that_join_back_to_it() {
        let script = "a\"\\é".repeat(700_000);
        let message = serde_json::json!({"id": 3, "op": "cdp", "params": {"expression": script}}).to_string();
        let frames = frames_for_extension(&message, 9);
        assert!(frames.len() > 1);
        let mut joined = String::new();
        for (index, frame) in frames.iter().enumerate() {
            assert!(frame.len() <= MAX_TO_EXTENSION, "frame {index} is {} bytes", frame.len());
            let chunk: serde_json::Value = serde_json::from_str(frame).unwrap();
            assert_eq!(chunk["chunk"]["index"], index);
            assert_eq!(chunk["chunk"]["count"], frames.len());
            joined.push_str(chunk["chunk"]["data"].as_str().unwrap());
        }
        assert_eq!(joined, message);
    }

    #[test]
    fn every_cdp_command_the_browser_layer_sends_is_relayed_or_answered_by_the_shim() {
        let allowed = allowed_methods();
        let source_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut sent = std::collections::BTreeSet::new();
        let mut stack = vec![source_dir];
        while let Some(dir) = stack.pop() {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    stack.push(path);
                } else if path.extension().is_some_and(|ext| ext == "rs") {
                    let text = std::fs::read_to_string(&path).unwrap();
                    for (at, _) in text.match_indices(".send(\"").chain(text.match_indices(".call(\"")) {
                        let rest = &text[at..];
                        let start = rest.find('"').unwrap() + 1;
                        let end = start + rest[start..].find('"').unwrap();
                        sent.insert(rest[start..end].to_owned());
                    }
                }
            }
        }
        let domains = super::super::shim::ENABLED_DOMAINS.iter().map(|domain| format!("{domain}.enable"));
        sent.extend(domains);
        let missing: Vec<_> = sent
            .iter()
            .filter(|method| method.contains('.'))
            .filter(|method| !allowed.contains(method) && !super::super::shim::ANSWERED.contains(&method.as_str()))
            .collect();
        assert!(missing.is_empty(), "add to extension/allowed-methods.json or answer in the shim: {missing:?}");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_shell_without_xdg_runtime_dir_finds_the_hosts_its_login_session_started() {
        let run_user = std::env::temp_dir().join(format!("fbx-run-user-{}", std::process::id()));
        // SAFETY: getuid cannot fail.
        let uid = unsafe { libc::getuid() };
        let runtime = run_user.join(uid.to_string());
        std::fs::create_dir_all(&runtime).unwrap();
        let var = |set: Option<&'static str>| {
            move |name: &str| match name {
                "HOME" => Some(OsString::from("/home/someone")),
                "XDG_RUNTIME_DIR" => set.map(OsString::from),
                _ => None,
            }
        };
        assert_eq!(host_dir_from(var(None), &run_user), runtime.join("fastbrowse-hosts"));
        assert_eq!(host_dir_from(var(Some("/elsewhere")), &run_user), Path::new("/elsewhere/fastbrowse-hosts"));
        std::fs::remove_dir_all(&run_user).unwrap();
        // Without a login session's directory, the user's cache is the only private place left.
        assert_eq!(host_dir_from(var(None), &run_user), Path::new("/home/someone/.cache/fastbrowse/hosts"));
    }

    /// A host record in `dir`; `listening` binds its socket, as a running host does.
    #[cfg(unix)]
    fn write_record(dir: &Path, label: &str, pid: u32, listening: bool) -> Option<std::os::unix::net::UnixListener> {
        let record = HostRecord {
            browser_id: format!("id{label}"),
            label: label.into(),
            browser: "Chrome".into(),
            version: "150".into(),
            protocol: PROTOCOL,
            pid,
            socket: dir.join(format!("id{label}.sock")),
        };
        std::fs::write(dir.join(format!("id{label}.json")), serde_json::to_vec(&record).unwrap()).unwrap();
        // A killed host leaves its socket file, which refuses.
        let listener = std::os::unix::net::UnixListener::bind(&record.socket).unwrap();
        listening.then_some(listener)
    }

    #[cfg(unix)]
    #[test]
    fn a_run_picks_the_only_browser_or_the_one_it_names() {
        let dir = std::env::temp_dir().join(format!("fbx-pick-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let unavailable = pick_host(&dir, None).unwrap_err();
        assert!(unavailable.is_unavailable(), "{unavailable}");
        assert!(unavailable.to_string().contains(&format!("looked in {}", dir.display())), "{unavailable}");
        // A Chrome that closed, or a shell with no display, each has a way forward the error names (#1510).
        for way in ["--open-chrome", "--cloud"] {
            assert!(unavailable.to_string().contains(way), "{unavailable}");
        }
        let _work = write_record(&dir, "Work", std::process::id(), true);
        // A record whose host is gone is not a connected browser, even when its pid now names another process.
        write_record(&dir, "Gone", std::process::id(), false);
        std::fs::write(dir.join(".idWork.json.1"), "{").unwrap();
        assert_eq!(pick_host(&dir, None).unwrap().1.label, "Work");
        let _home = write_record(&dir, "Home", std::process::id(), true);
        let several = pick_host(&dir, None).unwrap_err().to_string();
        assert!(several.contains("Home (Chrome 150), Work (Chrome 150)"), "{several}");
        assert_eq!(pick_host(&dir, Some("home")).unwrap().1.label, "Home");
        assert!(pick_host(&dir, Some("Gone")).unwrap_err().to_string().contains("no connected browser"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Codex's sandbox runs the CLI in its own PID namespace, where the host's pid names no process: the host still
    /// listens, so the browser is connected (#1344).
    #[cfg(unix)]
    #[test]
    fn a_host_whose_pid_this_process_cannot_see_is_connected_while_it_listens() {
        let dir = std::env::temp_dir().join(format!("fbx-pidns-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let _chromium = write_record(&dir, "Chromium", u32::MAX - 1, true);
        assert_eq!(pick_host(&dir, Some("Chromium")).unwrap().1.label, "Chromium");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A named browser whose socket this process may not open is reported as refused, even while another browser
    /// is reachable: a socket without write permission refuses the connection as a sandbox does.
    #[cfg(unix)]
    #[test]
    fn a_named_browser_this_process_cannot_reach_is_reported_as_refused() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("fbx-refused-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let _home = write_record(&dir, "Home", std::process::id(), true);
        let _work = write_record(&dir, "Work", std::process::id(), true);
        let socket = dir.join("idWork.sock");
        std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o000)).unwrap();
        let error = pick_host(&dir, Some("Work")).unwrap_err();
        assert_eq!(pick_host(&dir, None).unwrap().1.label, "Home");
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(error.is_unavailable(), "{error}");
        let error = error.to_string();
        assert!(error.contains(&format!("cannot connect to {}", socket.display())), "{error}");
    }

    /// A browser whose host stopped accepting, as a paused one does, fills its accept queue. Probing it must not
    /// block a run that names another browser, and a host that is there but busy is still connected.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_stalled_host_does_not_block_a_run_that_names_another_browser() {
        let dir = std::env::temp_dir().join(format!("fbx-stalled-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let _home = write_record(&dir, "Home", std::process::id(), true);
        let work = write_record(&dir, "Work", std::process::id(), true).unwrap();
        // A backlog of none, then connections nobody accepts, fills Work's queue as a host that stopped would.
        socket2::SockRef::from(&work).listen(0).unwrap();
        let mut queued = vec![];
        loop {
            let socket = socket2::Socket::new(socket2::Domain::UNIX, socket2::Type::STREAM, None).unwrap();
            socket.set_nonblocking(true).unwrap();
            match socket.connect(&socket2::SockAddr::unix(dir.join("idWork.sock")).unwrap()) {
                Ok(()) => queued.push(socket),
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(error) => panic!("{error}"),
            }
        }
        let (send, picked) = std::sync::mpsc::channel();
        let scanned = dir.clone();
        std::thread::spawn(move || {
            let home = pick_host(&scanned, Some("Home")).map(|(_, r)| r.label);
            let work = pick_host(&scanned, Some("Work")).map(|(_, r)| r.label);
            send.send((home, work)).unwrap();
        });
        let picked = picked.recv_timeout(std::time::Duration::from_secs(10));
        std::fs::remove_dir_all(&dir).unwrap();
        let (home, work) = picked.expect("probing a stalled host blocked the run");
        assert_eq!(home.unwrap(), "Home");
        assert_eq!(work.unwrap(), "Work");
    }

    /// A record this process may not read can be a connected browser's: the run says it cannot reach it, not that
    /// no extension is installed.
    #[cfg(unix)]
    #[test]
    fn a_record_this_process_cannot_read_is_reported_as_refused() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("fbx-unreadable-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let _work = write_record(&dir, "Work", std::process::id(), true);
        let record = dir.join("idWork.json");
        std::fs::set_permissions(&record, std::fs::Permissions::from_mode(0o000)).unwrap();
        let alone = pick_host(&dir, None).unwrap_err();
        let _home = write_record(&dir, "Home", std::process::id(), true);
        let named = pick_host(&dir, Some("Work")).unwrap_err();
        std::fs::remove_dir_all(&dir).unwrap();
        for error in [alone, named] {
            assert!(error.is_unavailable(), "{error}");
            let error = error.to_string();
            assert!(error.contains(&format!("cannot read {}", record.display())), "{error}");
        }
    }

    /// A directory this process may not read is named with why, not reported as a browser with no extension.
    #[cfg(unix)]
    #[test]
    fn a_host_directory_this_process_cannot_read_names_the_sandbox() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("fbx-hidden-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o000)).unwrap();
        let error = pick_host(&dir, None).unwrap_err();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(error.is_unavailable(), "{error}");
        let error = error.to_string();
        assert!(error.contains(&format!("cannot read {}", dir.display())) && error.contains("sandbox"), "{error}");
    }
}
