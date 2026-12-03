//! The app's connection to the daemon: one request at a time, without an async runtime.

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use interprocess::local_socket::Stream;
use xolkit_core::{Action, Env, SETTINGS_SCHEMA};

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
            let hello = serde_json::to_string(&Hello::control())? + "\n";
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
                    // Another daemon answers next, perhaps an older one.
                    if request.saves_settings() {
                        self.check_version()?;
                    }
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
        // Only settings can carry what an older daemon would drop.
        if request.saves_settings() {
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

    /// Refuses to save settings through a daemon of an older settings schema, still running for
    /// agent sessions after an upgrade: it would drop what it doesn't know and answer that all
    /// went well. A newer daemon is let be: going back to an older app loses what it doesn't
    /// know either way.
    fn check_version(&mut self) -> Result<()> {
        if self.connection.is_some() && self.current {
            return Ok(());
        }
        let (version, schema) = match self.send(&Request::Status) {
            Ok(Response::Status(status)) => (status.version, status.schema),
            Ok(_) => ("of unknown version".to_owned(), 0),
            Err(e) => {
                self.connection = None;
                return Err(e);
            }
        };
        let ours = env!("CARGO_PKG_VERSION");
        if schema < SETTINGS_SCHEMA {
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

#[cfg(all(test, unix))]
mod tests {
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixListener;

    use super::*;

    /// A daemon from before 3.4 answers status without a schema: a settings save never reaches
    /// it, and other changes still do.
    #[test]
    fn saves_no_settings_through_an_older_daemon() {
        let home = tempfile::tempdir().unwrap();
        let env = Env::at(home.path());
        std::fs::create_dir_all(env.run_dir()).unwrap();
        let listener = UnixListener::bind(env.run_dir().join("daemon.sock")).unwrap();
        let old_daemon = std::thread::spawn(move || {
            let mut heard = Vec::new();
            // The client connects again after a refusal: one connection after another.
            for stream in listener.incoming() {
                let stream = stream.unwrap();
                let mut writer = stream.try_clone().unwrap();
                for line in BufReader::new(stream).lines().skip(1) {
                    let request: serde_json::Value = serde_json::from_str(&line.unwrap()).unwrap();
                    let kind = request["request"].as_str().unwrap().to_owned();
                    let answer = if kind == "status" {
                        r#"{"response":"status","pid":1,"version":"3.3.0","started":0,"idleMinutes":10,"sessions":[],"servers":[],"events":[]}"#
                    } else {
                        r#"{"response":"ok"}"#
                    };
                    writeln!(writer, "{answer}").unwrap();
                    heard.push(kind);
                    if heard.last().is_some_and(|k| k == "execute") {
                        return heard;
                    }
                }
            }
            heard
        });
        let mut client = Client::new(env, Path::new("/bin/false"));
        let save = vec![Action::SaveSettings {
            settings: Box::default(),
        }];
        let refused = client.execute(save).unwrap_err().to_string();
        assert!(
            refused.contains("restart it under Connections"),
            "{refused}"
        );
        client.execute(Vec::new()).unwrap();
        let heard = old_daemon.join().unwrap();
        assert_eq!(
            heard.iter().filter(|k| *k == "execute").count(),
            1,
            "{heard:?}"
        );
    }
}
