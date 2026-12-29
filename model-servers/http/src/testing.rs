//! Starting a built server from its own tests. Only with the `testing` feature.
use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};

/// A server program on a free loopback port, stopped on drop.
pub struct Program {
    process: Child,
    url: String,
}

impl Program {
    /// Start `program` and read its log until the model is loaded.
    ///
    /// # Panics
    ///
    /// The program cannot be started or ends before its model is loaded.
    pub fn start(program: &str, args: &[&str]) -> Self {
        Self::run(Command::new(program).args(args))
    }

    /// [`Program::start`] with an environment or anything else of its own.
    ///
    /// # Panics
    ///
    /// As [`Program::start`].
    pub fn run(program: &mut Command) -> Self {
        let mut process = program
            .args(["--listen", "127.0.0.1:0"])
            .stderr(Stdio::piped())
            .spawn()
            .expect("start the server");
        let mut url = None;
        let mut loaded = false;
        let log = BufReader::new(process.stderr.take().expect("the log"));
        for line in log.lines() {
            let line = line.expect("a line of the log");
            if let Some((_, rest)) = line.split_once("listening on ") {
                url = rest.split(' ').next().map(str::to_owned);
            }
            loaded = line.contains("model loaded");
            if loaded {
                break;
            }
            eprintln!("{line}");
        }
        assert!(loaded, "the server ended before its model was loaded");
        let url = url.expect("the server never said where it listens");
        Self { process, url }
    }

    pub fn url(&self, path: &str) -> String {
        format!("{}{path}", self.url)
    }
}

impl Drop for Program {
    fn drop(&mut self) {
        if self.process.try_wait().expect("child status").is_none() {
            self.process.kill().expect("stop the server");
            self.process.wait().expect("reap the server");
        }
    }
}

/// Run `program` on a free loopback port and return its log. It must fail.
///
/// # Panics
///
/// The program cannot be started or succeeds.
pub fn refused(program: &str, args: &[&str]) -> String {
    let output = Command::new(program)
        .args(["--listen", "127.0.0.1:0"])
        .args(args)
        .output()
        .expect("run the server");
    assert!(!output.status.success(), "the server ran");
    String::from_utf8(output.stderr).expect("a log in UTF-8")
}

/// The value of an environment variable a test cannot do without.
///
/// # Panics
///
/// The variable is not set.
pub fn required(variable: &str) -> String {
    std::env::var(variable).unwrap_or_else(|_| panic!("{variable} is not set"))
}
