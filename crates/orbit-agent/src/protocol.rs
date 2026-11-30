//! What goes over Orbit's agent socket.
//!
//! One JSON object per line, each way. The client sends requests,
//! `{"id": 1, "method": "open", "params": {"url": "…"}}`, and Orbit answers
//! each one, in whatever order they finish: `{"id": 1, "result": …}` or
//! `{"id": 1, "error": {"code": "refused", "message": "…"}}`.
//!
//! The first request on a connection is `hello`, saying who the client is and
//! which protocol it speaks. Everything after that is a tool of
//! [`crate::tools`], by name, with the tool's arguments as its params. One
//! connection is one agent: it gets its own window, and its window goes when
//! the connection does.

use std::path::{Path, PathBuf};

use serde_json::{json, Map, Value};

/// The protocol both ends speak. A change that an older end would misread
/// takes a new number, and `hello` refuses a number it does not know.
pub const PROTOCOL: u64 = 1;

/// The socket, in Orbit's profile folder.
pub const SOCKET_NAME: &str = "agent.sock";

/// What is added to the socket's name for the file beside it that is held
/// while a copy of Orbit serves the socket, so only one does.
pub const LOCK_SUFFIX: &str = ".lock";

/// The profile folder's name, under `~/Library/Application Support`. The app
/// has its own copy in `brand.rs`, and a test there checks they agree.
pub const PROFILE_FOLDER: &str = "Orbit Browser";

/// Puts the socket somewhere else, for tests and development. Both ends read
/// it; a signed release of Orbit ignores it, as it does every `ORBIT_DEV_`
/// variable.
pub const SOCKET_OVERRIDE: &str = "ORBIT_DEV_AGENT_SOCKET";

/// The longest line either end takes. A full-page screenshot is the biggest
/// thing that travels, as base64.
pub const MAX_LINE: usize = 48 * 1024 * 1024;

/// The longest socket path the kernel takes: `sun_path` is 104 bytes on
/// macOS and 108 on Linux, including the closing NUL.
#[cfg(target_os = "macos")]
pub const MAX_SOCKET_PATH: usize = 103;
#[cfg(not(target_os = "macos"))]
pub const MAX_SOCKET_PATH: usize = 107;

/// Where the socket is for the person running this: the override if set, or
/// the one for the profile folder under their home.
pub fn socket_path() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os(SOCKET_OVERRIDE).filter(|path| !path.is_empty()) {
        return Some(PathBuf::from(path));
    }
    let home = std::env::var_os("HOME")?;
    Some(socket_for_profile(&profile_in(Path::new(&home))))
}

/// The profile folder under `home`.
pub fn profile_in(home: &Path) -> PathBuf {
    home.join("Library")
        .join("Application Support")
        .join(PROFILE_FOLDER)
}

/// The socket of the Orbit whose profile folder is `profile`. Both ends
/// work it out with this, so they meet.
///
/// It is in the profile folder, where that leaves a path the kernel takes.
/// A home with a long name does not: the profile folder alone adds 43 bytes
/// to it. The socket is then in the person's own cache folder, which is
/// short whatever they are called, under a name made from the profile's
/// path, so each profile still has a socket of its own.
pub fn socket_for_profile(profile: &Path) -> PathBuf {
    socket_for(profile, short_folder())
}

fn socket_for(profile: &Path, short_folder: Option<PathBuf>) -> PathBuf {
    let own = profile.join(SOCKET_NAME);
    if own.as_os_str().len() <= MAX_SOCKET_PATH {
        return own;
    }
    match short_folder {
        Some(folder) => folder.join(format!("orbit-agent-{:016x}.sock", name_of(profile))),
        // Nowhere shorter: binding it says what is wrong.
        None => own,
    }
}

/// A number that stands for a path, the same in every build: FNV-1a.
fn name_of(path: &Path) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for byte in path.as_os_str().as_encoded_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// A folder of the person's own with a short path, for a socket that does
/// not fit in the profile folder.
///
/// On macOS, the account's cache folder, `/var/folders/…/C/`: nobody else
/// can read or write it, it is 49 bytes long for everyone, and unlike the
/// temporary folder beside it, macOS does not clear out of it what has not
/// been touched for three days. Asked of the system, not of `TMPDIR`, which
/// an agent's shell may have set to something else.
#[cfg(target_os = "macos")]
fn short_folder() -> Option<PathBuf> {
    use std::os::unix::ffi::OsStringExt;

    let mut buffer = vec![0u8; 1024];
    // SAFETY: confstr writes at most `buffer.len()` bytes into the buffer.
    let length = unsafe {
        libc::confstr(
            libc::_CS_DARWIN_USER_CACHE_DIR,
            buffer.as_mut_ptr().cast(),
            buffer.len(),
        )
    };
    // The length counts the closing NUL. Longer than the buffer is no path
    // a socket could use anyway.
    if length < 2 || length > buffer.len() {
        return None;
    }
    buffer.truncate(length - 1);
    Some(PathBuf::from(std::ffi::OsString::from_vec(buffer)))
}

/// Elsewhere, the folder for a session's own sockets, where there is one.
#[cfg(not(target_os = "macos"))]
fn short_folder() -> Option<PathBuf> {
    std::env::var_os("XDG_RUNTIME_DIR")
        .filter(|folder| !folder.is_empty())
        .map(PathBuf::from)
}

/// Why a request failed, as the `code` of its error. A client may act on
/// the code; the message is for the agent to read.
pub mod code {
    /// The params don't fit the method.
    pub const BAD_REQUEST: &str = "bad_request";
    /// There is no such method.
    pub const UNKNOWN_METHOD: &str = "unknown_method";
    /// Orbit won't: the person said no, a space is off limits, another agent
    /// has the window.
    pub const REFUSED: &str = "refused";
    /// Orbit tried and it didn't happen.
    pub const FAILED: &str = "failed";
    /// The person took the window over. Ask again after they hand it back.
    pub const PAUSED: &str = "paused";
    /// The person closed the window, or turned agents off.
    pub const STOPPED: &str = "stopped";
    /// A ref from a page that has changed since. Take a new snapshot.
    pub const STALE_REF: &str = "stale_ref";
    /// This Orbit doesn't do that yet.
    pub const NOT_YET: &str = "not_yet";
}

/// A request, as one end sends it.
#[derive(Debug, Clone, PartialEq)]
pub struct Request {
    pub id: u64,
    pub method: String,
    pub params: Value,
}

/// Why a request failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Error {
    pub code: String,
    pub message: String,
}

impl Error {
    pub fn new(code: &str, message: impl Into<String>) -> Self {
        Self {
            code: code.to_string(),
            message: message.into(),
        }
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

/// An answer to request `id`.
#[derive(Debug, Clone, PartialEq)]
pub struct Reply {
    pub id: u64,
    pub outcome: Result<Value, Error>,
}

impl Request {
    /// The request as a line, without its newline.
    pub fn to_line(&self) -> String {
        json!({ "id": self.id, "method": self.method, "params": self.params }).to_string()
    }

    /// Reads a request. An id that can't be read means no answer can be
    /// matched to it, so the error carries the id when there is one.
    pub fn from_line(line: &str) -> Result<Self, (Option<u64>, Error)> {
        let value: Value = serde_json::from_str(line)
            .map_err(|_| (None, Error::new(code::BAD_REQUEST, "That isn't JSON.")))?;
        let id = value.get("id").and_then(Value::as_u64);
        let Some(id) = id else {
            return Err((
                None,
                Error::new(code::BAD_REQUEST, "A request needs a whole-number id."),
            ));
        };
        let method = value.get("method").and_then(Value::as_str).ok_or_else(|| {
            (
                Some(id),
                Error::new(code::BAD_REQUEST, "A request needs a method."),
            )
        })?;
        let params = match value.get("params") {
            None | Some(Value::Null) => Value::Object(Map::new()),
            Some(params @ Value::Object(_)) => params.clone(),
            Some(_) => {
                return Err((
                    Some(id),
                    Error::new(code::BAD_REQUEST, "A request's params must be an object."),
                ))
            }
        };
        Ok(Self {
            id,
            method: method.to_string(),
            params,
        })
    }
}

impl Reply {
    pub fn ok(id: u64, result: Value) -> Self {
        Self {
            id,
            outcome: Ok(result),
        }
    }

    pub fn error(id: u64, error: Error) -> Self {
        Self {
            id,
            outcome: Err(error),
        }
    }

    /// The reply as a line, without its newline. A reply to a request whose
    /// id couldn't be read has `"id": null`.
    pub fn to_line(&self) -> String {
        Self::line(Some(self.id), &self.outcome)
    }

    /// An error for a request that had no readable id.
    pub fn line_without_id(error: &Error) -> String {
        Self::line(None, &Err(error.clone()))
    }

    fn line(id: Option<u64>, outcome: &Result<Value, Error>) -> String {
        match outcome {
            Ok(result) => json!({ "id": id, "result": result }),
            Err(error) => json!({
                "id": id,
                "error": { "code": error.code, "message": error.message },
            }),
        }
        .to_string()
    }

    /// Reads a reply. `None` for a line that isn't one, or one with no id,
    /// which no request is waiting for.
    pub fn from_line(line: &str) -> Option<Self> {
        let value: Value = serde_json::from_str(line).ok()?;
        let id = value.get("id")?.as_u64()?;
        let outcome = match value.get("error") {
            Some(error) => Err(Error {
                code: error
                    .get("code")
                    .and_then(Value::as_str)
                    .unwrap_or(code::FAILED)
                    .to_string(),
                message: error
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("Orbit gave no reason.")
                    .to_string(),
            }),
            None => Ok(value.get("result").cloned().unwrap_or(Value::Null)),
        };
        Some(Self { id, outcome })
    }
}

/// The params of `hello`, the first request on a connection.
pub fn hello_params(client_name: &str, client_version: &str) -> Value {
    json!({
        "protocol": PROTOCOL,
        "client": { "name": client_name, "version": client_version },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_request_goes_there_and_back() {
        let request = Request {
            id: 4,
            method: "open".into(),
            params: json!({ "url": "https://example.com" }),
        };
        assert_eq!(Request::from_line(&request.to_line()), Ok(request));
    }

    #[test]
    fn a_request_without_params_has_empty_ones() {
        let request = Request::from_line(r#"{"id": 1, "method": "tabs"}"#).unwrap();
        assert_eq!(request.params, json!({}));
    }

    #[test]
    fn a_bad_request_says_which_one_when_it_can() {
        let (id, error) = Request::from_line(r#"{"id": 9, "params": {}}"#).unwrap_err();
        assert_eq!(id, Some(9));
        assert_eq!(error.code, code::BAD_REQUEST);
        let (id, _) = Request::from_line(r#"{"method": "tabs"}"#).unwrap_err();
        assert_eq!(id, None);
        let (id, _) = Request::from_line("not json").unwrap_err();
        assert_eq!(id, None);
        let (id, _) = Request::from_line(r#"{"id": 2, "method": "x", "params": [1]}"#).unwrap_err();
        assert_eq!(id, Some(2));
    }

    #[test]
    fn replies_go_there_and_back() {
        let ok = Reply::ok(3, json!({ "tab": "w1-t2" }));
        assert_eq!(Reply::from_line(&ok.to_line()), Some(ok));
        let refused = Reply::error(5, Error::new(code::REFUSED, "Personal is off limits."));
        assert_eq!(Reply::from_line(&refused.to_line()), Some(refused));
    }

    #[test]
    fn a_reply_without_an_id_is_nobodys() {
        let line = Reply::line_without_id(&Error::new(code::BAD_REQUEST, "no"));
        assert_eq!(Reply::from_line(&line), None);
        assert!(line.contains(r#""id":null"#));
    }

    #[test]
    fn the_socket_is_in_the_profile_folder() {
        let short = Some(PathBuf::from("/var/folders/ab/cdef/C"));
        assert_eq!(
            socket_for(&profile_in(Path::new("/Users/someone")), short),
            PathBuf::from("/Users/someone/Library/Application Support/Orbit Browser/agent.sock")
        );
    }

    #[test]
    fn a_profile_too_deep_for_a_socket_has_it_somewhere_short() {
        let home = PathBuf::from(format!("/Users/{}", "n".repeat(60)));
        let profile = profile_in(&home);
        assert!(profile.join(SOCKET_NAME).as_os_str().len() > MAX_SOCKET_PATH);
        let short = PathBuf::from("/var/folders/ab/cdefghijklmnopqrstuvwxyz0123456789/C");
        let socket = socket_for(&profile, Some(short.clone()));
        assert_eq!(socket.parent(), Some(short.as_path()));
        assert!(socket.as_os_str().len() <= MAX_SOCKET_PATH);
        // The same every time, so both ends meet, and another profile's is
        // another socket.
        assert_eq!(socket, socket_for(&profile, Some(short.clone())));
        let other = profile_in(&PathBuf::from(format!("/Users/{}", "m".repeat(60))));
        assert_ne!(socket, socket_for(&other, Some(short)));
    }

    #[test]
    fn with_nowhere_shorter_the_socket_stays_where_binding_can_say_so() {
        let profile = profile_in(&PathBuf::from(format!("/Users/{}", "n".repeat(60))));
        assert_eq!(socket_for(&profile, None), profile.join(SOCKET_NAME));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn this_account_has_a_short_folder_of_its_own() {
        let folder = short_folder().unwrap();
        assert!(folder.is_dir());
        crate::socket::check_private_folder(&folder).unwrap();
        // Room for the socket's name, and for the lock beside it.
        assert!(
            folder.as_os_str().len() + "/orbit-agent-0123456789abcdef.sock.lock".len()
                <= MAX_SOCKET_PATH
        );
    }
}
