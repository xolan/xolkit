//! The app's connection to the daemon: one request at a time, without an async runtime.

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use interprocess::local_socket::Stream;
use xolkit_core::{Action, Env};

use crate::ipc;
use crate::protocol::{Hello, Request, Response, Status};

/// How many times a request goes to a daemon that says it is stopping before giving up.
const STOPPING_RETRIES: usize = 5;

pub struct Client {
    env: Env,
    exe: PathBuf,
    connection: Option<Stream>,
    /// Whether the daemon behind `connection` is known not to be older than this program.
    current: bool,
}

/// Whether version `a` comes before version `b`, as in `3.3.0` before `3.10.0`.
fn older(a: &str, b: &str) -> bool {
    let parts = |v: &str| -> Vec<u64> { v.split('.').map(|p| p.parse().unwrap_or(0)).collect() };
    parts(a) < parts(b)
}

impl Client {
    /// A client for the daemon of `env`, which `exe daemon` starts when it isn't running.
    /// Connects on the first request.
    pub fn new(env: Env, exe: &Path) -> Client {
        Client {
            env,
            exe: exe.to_path_buf(),
            connection: None,
            current: false,
        }
    }

    fn connect(&mut self) -> Result<&Stream> {
        if self.connection.is_none() {
            let mut stream = ipc::connect_or_start_blocking(&self.env, &self.exe)?;
            let hello = serde_json::to_string(&Hello::Control)? + "\n";
            stream.write_all(hello.as_bytes())?;
            self.connection = Some(stream);
            self.current = false;
        }
        Ok(self.connection.as_ref().expect("just connected"))
    }

    /// Sends a request, connecting again while the daemon says it is stopping: it took nothing
    /// from that connection, so even a change is safe to send to the next daemon.
    fn send(&mut self, request: &Request) -> Result<Response> {
        for _ in 0..STOPPING_RETRIES {
            match self.send_once(request)? {
                // What was asked is happening anyway; a new daemon to stop would be wasted.
                Response::Stopping if matches!(request, Request::Shutdown) => {
                    self.connection = None;
                    return Ok(Response::Ok);
                }
                Response::Stopping => {
                    self.connection = None;
                    std::thread::sleep(Duration::from_millis(200));
                }
                response => return Ok(response),
            }
        }
        bail!("the daemon keeps stopping")
    }

    fn send_once(&mut self, request: &Request) -> Result<Response> {
        let line = serde_json::to_string(request)? + "\n";
        let mut stream = self.connect()?;
        stream.write_all(line.as_bytes())?;
        stream.flush()?;
        // One answer per request, so a reader per request loses nothing it buffered.
        let mut answer = String::new();
        if BufReader::new(stream).read_line(&mut answer)? == 0 {
            bail!("the daemon closed the connection");
        }
        serde_json::from_str(&answer).context("the daemon answered something unexpected")
    }

    /// Sends a request, connecting again if the daemon went away since the last one. A change is
    /// never sent twice: the connection is checked with a status request first, as a change
    /// that got through but lost its answer would otherwise run again.
    pub fn request(&mut self, request: &Request) -> Result<Response> {
        let read_only = matches!(request, Request::Status);
        if !read_only && self.connection.is_some() && self.send(&Request::Status).is_err() {
            self.connection = None;
        }
        // Only these carry settings an older daemon could drop.
        if matches!(
            request,
            Request::Execute { .. } | Request::SaveServer { .. }
        ) {
            self.check_version()?;
        }
        let had_connection = self.connection.is_some();
        match self.send(request) {
            Ok(response) => Ok(response),
            Err(_) if read_only && had_connection => {
                self.connection = None;
                self.send(request)
            }
            Err(e) => {
                self.connection = None;
                Err(e)
            }
        }
    }

    /// Refuses to send a change to a daemon older than this program, still running for agent
    /// sessions after an upgrade: it would drop what it doesn't know, such as settings added
    /// since, and answer that all went well. A newer daemon is let be: going back to an older
    /// app loses what it doesn't know either way.
    fn check_version(&mut self) -> Result<()> {
        if self.connection.is_some() && self.current {
            return Ok(());
        }
        let version = match self.send(&Request::Status) {
            Ok(Response::Status(status)) => status.version,
            Ok(_) => String::new(),
            Err(e) => {
                self.connection = None;
                return Err(e);
            }
        };
        let ours = env!("CARGO_PKG_VERSION");
        if older(&version, ours) {
            self.connection = None;
            bail!(
                "the xolkit daemon running ({version}) is older than the app ({ours}) and \
                 would not keep this change; restart it under Connections, then try again"
            );
        }
        self.current = true;
        Ok(())
    }

    /// Sends a request that answers `Ok` or an error.
    pub fn call(&mut self, request: &Request) -> Result<()> {
        match self.request(request)? {
            Response::Ok => Ok(()),
            Response::Error { message } => bail!(message),
            other => bail!("unexpected answer: {other:?}"),
        }
    }

    pub fn execute(&mut self, actions: Vec<Action>) -> Result<()> {
        self.call(&Request::Execute { actions })
    }

    pub fn status(&mut self) -> Result<Status> {
        match self.request(&Request::Status)? {
            Response::Status(status) => Ok(*status),
            Response::Error { message } => bail!(message),
            other => bail!("unexpected answer: {other:?}"),
        }
    }

    /// Starts signing in to server `name`; returns the page to open in a browser.
    pub fn sign_in(&mut self, name: &str) -> Result<String> {
        let request = Request::SignIn {
            name: name.to_owned(),
        };
        match self.request(&request)? {
            Response::SignIn { page } => Ok(page),
            // A daemon from before sign-ins, still running for agent sessions.
            Response::Error { message } if message.contains("unknown variant `signIn`") => bail!(
                "the xolkit daemon running is older than the app; restart it under \
                 Connections, then sign in again"
            ),
            Response::Error { message } => bail!(message),
            other => bail!("unexpected answer: {other:?}"),
        }
    }

    /// Drops the connection, so the daemon can count the app as gone.
    pub fn disconnect(&mut self) {
        self.connection = None;
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn versions_compare_by_number() {
        assert!(super::older("3.3.0", "3.4.0"));
        assert!(super::older("3.9.0", "3.10.0"));
        assert!(!super::older("3.4.0", "3.4.0"));
        assert!(!super::older("3.10.0", "3.9.1"));
    }
}
