//! `sakana -i` in a pseudo-terminal, against a local model server. The
//! `keychain` feature is left out: the sign-in here must stay in a file.
#![cfg(all(unix, not(feature = "keychain")))]

use std::fs::File;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::os::fd::{FromRawFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::ptr::{from_mut, null_mut};
use std::sync::mpsc::{channel, Receiver};
use std::time::{Duration, Instant};

const WAIT: Duration = Duration::from_secs(30);

#[test]
fn a_first_prompt_waits_for_sign_in_and_is_sent_once() {
    let mut sakana = start(&["-i", "fix the tests"], |command| {
        command.env_remove("SAKANA_API_KEY")
    });

    // A step at a time: keys that arrive all at once are taken for a paste.
    sakana.wait_for("Paste an API key");
    sakana.terminal.write_all(b"2\r").unwrap();
    sakana.wait_for("Paste your API key");
    assert!(sakana.requests.try_recv().is_err(), "sent before sign-in");
    sakana.terminal.write_all(b"test-key\r").unwrap();
    let request = sakana.requests.recv_timeout(WAIT).expect("a request");
    assert!(request.contains("fix the tests"), "{request}");
    sakana.wait_for("Done.");
    let second = sakana.requests.recv_timeout(Duration::from_secs(1));
    assert!(second.is_err(), "sent again: {second:?}");
}

#[test]
fn a_blank_first_prompt_leaves_the_composer_empty() {
    let mut sakana = start(&["-i", "  "], |command| command);

    sakana.wait_for("Ask Sakana Code");
    // Ctrl+D quits only while the composer is empty.
    sakana.terminal.write_all(b"\x04").unwrap();
    assert_eq!(sakana.exit_code(), Some(0));
    assert!(sakana.requests.try_recv().is_err(), "sent a blank prompt");
}

#[test]
fn a_redirected_stdin_or_stdout_is_refused() {
    let redirects: [fn(&mut Command) -> &mut Command; 2] = [
        |command| command.stdin(Stdio::null()),
        |command| command.stdout(Stdio::null()),
    ];
    for redirect in redirects {
        let mut sakana = start(&["-i", "fix the tests"], redirect);
        sakana.wait_for("`-i` needs a terminal");
        assert_eq!(sakana.exit_code(), Some(1));
        assert!(sakana.requests.try_recv().is_err(), "sent the prompt");
    }
}

#[test]
fn a_first_prompt_with_a_subcommand_is_refused() {
    let mut sakana = start(&["-i", "fix the tests", "resume"], |command| command);
    sakana.wait_for("cannot be combined with a subcommand");
    assert_eq!(sakana.exit_code(), Some(2));
}

/// The CLI in a terminal and a home of its own, killed when dropped.
struct Sakana {
    process: Child,
    terminal: File,
    /// What it prints, in pieces.
    screen: Receiver<String>,
    /// The body of each model request it makes.
    requests: Receiver<String>,
    _home: tempfile::TempDir,
}

impl Drop for Sakana {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

impl Sakana {
    /// Block until `text` has been printed since the last wait.
    fn wait_for(&self, text: &str) {
        let deadline = Instant::now() + WAIT;
        let mut seen = String::new();
        while !seen.contains(text) {
            let left = deadline.saturating_duration_since(Instant::now());
            assert!(!left.is_zero(), "{text:?} was not printed in time");
            seen += &self.screen.recv_timeout(left).expect(text);
        }
    }

    /// Wait for it to exit by itself.
    fn exit_code(&mut self) -> Option<i32> {
        let deadline = Instant::now() + WAIT;
        loop {
            if let Some(status) = self.process.try_wait().unwrap() {
                return status.code();
            }
            assert!(Instant::now() < deadline, "still running");
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

/// Run `sakana` with `args`, signed in unless `adjust` changes that.
fn start(args: &[&str], adjust: impl FnOnce(&mut Command) -> &mut Command) -> Sakana {
    let home = tempfile::tempdir().unwrap();
    let (url, requests) = model_server();
    let (terminal, tty) = open_pty();
    let mut command = Command::new(env!("CARGO_BIN_EXE_sakana"));
    command
        .args(args)
        .current_dir(home.path())
        .env("HOME", home.path())
        .env("SAKANA_HOME", home.path().join("state"))
        .env("SAKANA_API_KEY", "test-key")
        .env("SAKANA_BASE_URL", url)
        .env("SAKANA_DISABLE_AUTOUPDATE", "1")
        .env("SAKANA_THEME", "dark")
        .env("NO_PROXY", "127.0.0.1")
        .stdin(tty.try_clone().unwrap())
        .stdout(tty.try_clone().unwrap())
        .stderr(tty);
    adjust(&mut command);
    // Its own controlling terminal, or it takes the size of the one the tests
    // run in. Set through stderr, which no test redirects.
    // SAFETY: both calls are async-signal-safe and touch no memory of ours.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() < 0 || libc::ioctl(2, libc::TIOCSCTTY as _, 0) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let process = command.spawn().unwrap();

    // Read to the end, whatever the test waits for: a full buffer stops the UI.
    let (screen_tx, screen) = channel();
    let mut output = terminal.try_clone().unwrap();
    std::thread::spawn(move || {
        let mut chunk = [0; 4096];
        while let Ok(n @ 1..) = output.read(&mut chunk) {
            let _ = screen_tx.send(String::from_utf8_lossy(&chunk[..n]).into_owned());
        }
    });
    Sakana {
        process,
        terminal,
        screen,
        requests,
        _home: home,
    }
}

/// A new pseudo-terminal: our end, and the one the CLI runs on.
fn open_pty() -> (File, OwnedFd) {
    let (mut ours, mut theirs) = (0, 0);
    // A new one has no rows or columns, and the UI would draw nothing.
    let mut size = libc::winsize {
        ws_row: 24,
        ws_col: 80,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    let null = null_mut();
    // SAFETY: both descriptors are out-parameters, `size` outlives the call,
    // and null asks for no name and the default settings.
    let status =
        unsafe { libc::openpty(&mut ours, &mut theirs, null, null as _, from_mut(&mut size)) };
    assert_eq!(status, 0, "{}", std::io::Error::last_os_error());
    // SAFETY: `openpty` succeeded, so both are open and owned by nobody else.
    unsafe { (File::from_raw_fd(ours), OwnedFd::from_raw_fd(theirs)) }
}

/// The URL of a server that completes every turn, and the body of each model
/// request it gets.
fn model_server() -> (String, Receiver<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let (body_tx, bodies) = channel();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let mut reader = BufReader::new(&stream);
            let mut headers = reader.by_ref().lines().map(Result::unwrap);
            let discovery = headers.next().unwrap().starts_with("GET ");
            let len = headers
                .take_while(|s| !s.is_empty())
                .filter_map(|s| {
                    s.to_lowercase()
                        .strip_prefix("content-length: ")?
                        .parse()
                        .ok()
                })
                .last()
                .unwrap_or(0);
            let mut body = vec![0; len];
            reader.read_exact(&mut body).unwrap();
            let reply = if discovery {
                "\r\n{\"data\":[]}"
            } else {
                body_tx.send(String::from_utf8(body).unwrap()).unwrap();
                "Content-Type: text/event-stream\r\n\r\n\
                 data: {\"type\":\"response.output_text.delta\",\"delta\":\"Done.\"}\n\n\
                 data: {\"type\":\"response.completed\"}\n\n"
            };
            write!(stream, "HTTP/1.1 200 OK\r\nConnection: close\r\n{reply}").unwrap();
        }
    });
    (url, bodies)
}
