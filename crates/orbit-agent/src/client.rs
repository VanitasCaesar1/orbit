//! One connection to Orbit, as an agent's end holds it.
//!
//! Requests can overlap: an agent may ask for a screenshot while Orbit is
//! still waiting for the person to answer a `switch_space` to a space that
//! asks first. So every request
//! carries its own id, a thread reads Orbit's answers as they come, and each
//! goes to the call waiting for it.

use std::{
    collections::HashMap,
    io::{self, BufRead, BufReader, Read, Write},
    os::unix::net::UnixStream,
    path::Path,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc, Arc, Mutex,
    },
    time::Duration,
};

use serde_json::Value;

use crate::{
    protocol::{self, code, Error, Reply, Request, MAX_LINE},
    socket,
};

type Waiting = Arc<Mutex<HashMap<u64, mpsc::Sender<Result<Value, Error>>>>>;

/// See the module documentation.
pub struct Client {
    writer: Mutex<UnixStream>,
    waiting: Waiting,
    next_id: AtomicU64,
    open: Arc<AtomicBool>,
    /// What Orbit said to `hello`.
    pub orbit: Value,
}

/// What a call is told when Orbit goes away before answering.
pub const ORBIT_LEFT: &str = "Orbit closed the connection: it quit, or agents were turned off.";

impl Client {
    /// Connects to the socket at `path` and says hello as `name` `version`.
    pub fn connect(path: &Path, name: &str, version: &str) -> Result<Self, Error> {
        let stream = socket::connect(path).map_err(|error| not_reachable(path, &error))?;
        let reader = stream
            .try_clone()
            .map_err(|error| Error::new(code::FAILED, error.to_string()))?;
        let waiting: Waiting = Arc::default();
        let open = Arc::new(AtomicBool::new(true));
        {
            let waiting = waiting.clone();
            let open = open.clone();
            std::thread::Builder::new()
                .name("orbit-replies".into())
                .spawn(move || read_replies(reader, &waiting, &open))
                .map_err(|error| Error::new(code::FAILED, error.to_string()))?;
        }
        let mut client = Self {
            writer: Mutex::new(stream),
            waiting,
            next_id: AtomicU64::new(1),
            open,
            orbit: Value::Null,
        };
        client.orbit = client.call(
            "hello",
            protocol::hello_params(name, version),
            Some(Duration::from_secs(10)),
        )?;
        Ok(client)
    }

    /// Sends `method` and waits for Orbit's answer, for up to `timeout` if
    /// one is given.
    pub fn call(
        &self,
        method: &str,
        params: Value,
        timeout: Option<Duration>,
    ) -> Result<Value, Error> {
        if !self.is_open() {
            return Err(Error::new(code::FAILED, ORBIT_LEFT));
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (sender, answer) = mpsc::channel();
        self.lock_waiting().insert(id, sender);
        let request = Request {
            id,
            method: method.to_string(),
            params,
        };
        let mut line = request.to_line();
        line.push('\n');
        let sent = self
            .writer
            .lock()
            .map_err(|_| io::Error::other("the connection broke"))
            .and_then(|mut writer| writer.write_all(line.as_bytes()));
        if let Err(error) = sent {
            self.lock_waiting().remove(&id);
            return Err(Error::new(
                code::FAILED,
                format!("Couldn't reach Orbit: {error}"),
            ));
        }
        let received = match timeout {
            Some(timeout) => answer.recv_timeout(timeout).map_err(|error| match error {
                mpsc::RecvTimeoutError::Timeout => Error::new(
                    code::FAILED,
                    format!(
                        "Orbit didn't answer {method} within {} s.",
                        timeout.as_secs()
                    ),
                ),
                mpsc::RecvTimeoutError::Disconnected => Error::new(code::FAILED, ORBIT_LEFT),
            }),
            None => answer
                .recv()
                .map_err(|_| Error::new(code::FAILED, ORBIT_LEFT)),
        };
        if received.is_err() {
            self.lock_waiting().remove(&id);
        }
        received?
    }

    /// Hangs up. Calls still waiting fail at once, and Orbit learns that this
    /// agent is done.
    pub fn close(&self) {
        if let Ok(writer) = self.writer.lock() {
            writer.shutdown(std::net::Shutdown::Both).ok();
        }
    }

    /// Whether Orbit is still on the other end, as far as is known.
    pub fn is_open(&self) -> bool {
        self.open.load(Ordering::Relaxed)
    }

    fn lock_waiting(
        &self,
    ) -> std::sync::MutexGuard<'_, HashMap<u64, mpsc::Sender<Result<Value, Error>>>> {
        self.waiting
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        // Ends the reading thread too.
        self.close();
    }
}

fn read_replies(stream: UnixStream, waiting: &Waiting, open: &AtomicBool) {
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    loop {
        line.clear();
        match (&mut reader).take(MAX_LINE as u64 + 1).read_line(&mut line) {
            Ok(0) | Err(_) => break,
            Ok(_) if line.len() > MAX_LINE => break,
            Ok(_) => {}
        }
        let Some(reply) = Reply::from_line(line.trim_end()) else {
            continue;
        };
        let sender = waiting
            .lock()
            .ok()
            .and_then(|mut waiting| waiting.remove(&reply.id));
        if let Some(sender) = sender {
            sender.send(reply.outcome).ok();
        }
    }
    open.store(false, Ordering::Relaxed);
    // Everyone still waiting hears that Orbit is gone: dropping their
    // senders ends their waits.
    if let Ok(mut waiting) = waiting.lock() {
        waiting.clear();
    }
}

/// Why Orbit couldn't be reached, said so the agent can tell its person what
/// to do.
fn not_reachable(path: &Path, error: &io::Error) -> Error {
    let message = match error.kind() {
        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused => {
            "Orbit isn't running, or agents are turned off. Ask the person to open Orbit and \
             turn on Settings › Agents › Let agents use Orbit."
                .to_string()
        }
        io::ErrorKind::PermissionDenied => format!(
            "Orbit's socket at {} belongs to someone else, so it wasn't used: {error}",
            path.display()
        ),
        _ => format!("Couldn't reach Orbit at {}: {error}", path.display()),
    };
    Error::new(code::FAILED, message)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::socket::{tests::Folder, Listener};
    use serde_json::json;

    /// A stand-in for Orbit: answers `hello`, echoes `echo`, holds `wait`
    /// until `release` arrives, says with `held` how many it holds, and hangs
    /// up on `bye`.
    pub(crate) fn fake_orbit(listener: Listener) -> std::thread::JoinHandle<()> {
        std::thread::spawn(move || {
            let stream = listener.accept().unwrap();
            let mut writer = stream.try_clone().unwrap();
            let mut held: Vec<u64> = Vec::new();
            for line in BufReader::new(stream).lines() {
                let Ok(line) = line else { break };
                let request = Request::from_line(&line).unwrap();
                let reply = match request.method.as_str() {
                    "hello" => Some(Reply::ok(
                        request.id,
                        json!({ "protocol": 1, "orbit": "test" }),
                    )),
                    "echo" => Some(Reply::ok(request.id, request.params)),
                    "wait" => {
                        held.push(request.id);
                        None
                    }
                    "held" => Some(Reply::ok(request.id, json!(held.len()))),
                    "release" => {
                        for id in held.drain(..) {
                            let line = Reply::ok(id, json!("released")).to_line() + "\n";
                            writer.write_all(line.as_bytes()).unwrap();
                        }
                        Some(Reply::ok(request.id, json!("done")))
                    }
                    "bye" => break,
                    other => Some(Reply::error(
                        request.id,
                        Error::new(code::UNKNOWN_METHOD, format!("no {other}")),
                    )),
                };
                if let Some(reply) = reply {
                    writer
                        .write_all((reply.to_line() + "\n").as_bytes())
                        .unwrap();
                }
            }
        })
    }

    #[test]
    fn it_says_hello_and_gets_answers() {
        let folder = Folder::new("client");
        let path = folder.0.join("agent.sock");
        let orbit = fake_orbit(Listener::bind(&path).unwrap());
        let client = Client::connect(&path, "test", "1").unwrap();
        assert_eq!(client.orbit["orbit"], "test");
        let echoed = client.call("echo", json!({ "a": 1 }), None).unwrap();
        assert_eq!(echoed, json!({ "a": 1 }));
        let error = client.call("nope", json!({}), None).unwrap_err();
        assert_eq!(error.code, code::UNKNOWN_METHOD);
        drop(client);
        orbit.join().unwrap();
    }

    #[test]
    fn calls_overlap() {
        let folder = Folder::new("overlap");
        let path = folder.0.join("agent.sock");
        let orbit = fake_orbit(Listener::bind(&path).unwrap());
        let client = Arc::new(Client::connect(&path, "test", "1").unwrap());
        let waiting = {
            let client = client.clone();
            std::thread::spawn(move || client.call("wait", json!({}), None))
        };
        // Once the first is waiting in Orbit, another is still answered.
        while client.call("held", json!({}), None).unwrap() != json!(1) {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(
            client.call("echo", json!({ "n": 2 }), None).unwrap(),
            json!({ "n": 2 })
        );
        assert_eq!(
            client.call("release", json!({}), None).unwrap(),
            json!("done")
        );
        assert_eq!(waiting.join().unwrap().unwrap(), json!("released"));
        drop(client);
        orbit.join().unwrap();
    }

    #[test]
    fn a_waiting_call_hears_when_orbit_leaves() {
        let folder = Folder::new("leaves");
        let path = folder.0.join("agent.sock");
        let orbit = fake_orbit(Listener::bind(&path).unwrap());
        let client = Arc::new(Client::connect(&path, "test", "1").unwrap());
        let waiting = {
            let client = client.clone();
            std::thread::spawn(move || client.call("wait", json!({}), None))
        };
        while client.call("held", json!({}), None).unwrap() != json!(1) {
            std::thread::sleep(Duration::from_millis(5));
        }
        client
            .call("bye", json!({}), Some(Duration::from_millis(500)))
            .ok();
        let error = waiting.join().unwrap().unwrap_err();
        assert_eq!(error.message, ORBIT_LEFT);
        assert!(!client.is_open());
        orbit.join().unwrap();
    }

    #[test]
    fn no_orbit_says_what_to_do() {
        let folder = Folder::new("none");
        let error = Client::connect(&folder.0.join("agent.sock"), "test", "1")
            .err()
            .unwrap();
        assert!(
            error.message.contains("Settings › Agents"),
            "{}",
            error.message
        );
    }
}
