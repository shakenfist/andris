//! Runs the built andris binary and checks what it prints.

// Test helpers, where a failed unwrap is a failed test. clippy's
// allow-unwrap-in-tests covers only #[test] functions themselves.
#![allow(clippy::unwrap_used)]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::ops::Range;
use std::os::linux::net::SocketAddrExt;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{SocketAddr, UnixStream};
use std::path::Path;
use std::process::{Child, Command, Output, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use tempfile::NamedTempFile;

fn andris(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_andris"))
        .args(args)
        .env_remove("DISPLAY")
        .env_remove("RUST_LOG")
        .output()
        .expect("andris could not be run")
}

#[test]
fn version_prints_banner_and_exits_successfully() {
    let output = andris(&["--version"]);
    assert!(
        output.status.success(),
        "andris exited with {}",
        output.status
    );

    let stdout = String::from_utf8(output.stdout).unwrap();
    let expected = format!("andris {}\n", env!("CARGO_PKG_VERSION"));
    assert_eq!(stdout, expected);
}

/// A local display number nothing is serving, so that andris waits for
/// it. Inside the devcontainer `make test` runs in there is no X server
/// at all, but the number is checked rather than assumed, since these
/// tests also run on a developer's host.
///
/// Drawn from [`ABSENT_DISPLAYS`], which is kept clear of
/// [`WEDGED_DISPLAYS`]: see the assertion beside them.
fn absent_display() -> String {
    for number in ABSENT_DISPLAYS {
        if !served(number.into()) {
            return format!(":{number}");
        }
    }
    panic!("every display in {ABSENT_DISPLAYS:?} is being served");
}

/// The numbers [`absent_display`] and [`wedged_display`] draw from, which
/// must not overlap. A client that finds no socket for `:N` tries TCP on
/// port 6000 + N, so a wedged display's listener in the absent range
/// would make an absent display block in the connect instead of failing
/// fast, and the tests run at once, so probing for the listener first
/// would race it.
const ABSENT_DISPLAYS: Range<u16> = 70..100;
const WEDGED_DISPLAYS: Range<u16> = 100..130;
const _: () = assert!(
    ABSENT_DISPLAYS.end <= WEDGED_DISPLAYS.start || WEDGED_DISPLAYS.end <= ABSENT_DISPLAYS.start,
    "the absent and wedged display numbers overlap"
);

/// Whether anything is serving display `number` on this machine.
///
/// Both the socket in `/tmp/.X11-unix` and the abstract socket of the
/// same name are looked for, because a server that could not create that
/// directory -- Xvfb in the devcontainer, for one -- listens on the
/// abstract socket alone and leaves no filesystem entry at all. Andris
/// would connect to such a display and never log the line this test
/// waits for.
fn served(number: u32) -> bool {
    let name = format!("/tmp/.X11-unix/X{number}");
    if Path::new(&name).exists() {
        return true;
    }
    SocketAddr::from_abstract_name(name.as_bytes())
        .is_ok_and(|address| UnixStream::connect_addr(&address).is_ok())
}

/// Wait up to [`WAIT`] for `child` to stop, and say how it stopped.
/// Kills it and fails if it does not.
fn wait_for_exit(child: &mut Child, what: &str) -> std::process::ExitStatus {
    let deadline = Instant::now() + WAIT;
    while Instant::now() < deadline {
        if let Some(status) = child.try_wait().unwrap() {
            return status;
        }
        thread::sleep(Duration::from_millis(20));
    }
    let _ = child.kill();
    panic!("andris did not {what} within {WAIT:?}");
}

/// How long any one wait in these tests may take.
const WAIT: Duration = Duration::from_secs(20);

/// `N` distinct ports nothing is listening on. All the probe listeners
/// are held until every port is chosen, so the kernel cannot hand one
/// port out twice; andris may still lose a race for one after they are
/// released, which is why the tests wait for the log line that says it
/// bound rather than assuming it did.
fn free_ports<const N: usize>() -> [u16; N] {
    let probes: Vec<TcpListener> = (0..N)
        .map(|_| TcpListener::bind("127.0.0.1:0").expect("a loopback port is free"))
        .collect();
    let ports: Vec<u16> = probes
        .iter()
        .map(|probe| {
            probe
                .local_addr()
                .expect("the listener has an address")
                .port()
        })
        .collect();
    ports.try_into().expect("one port per probe")
}

/// Andris's stderr, line by line, on a thread of its own so that a line
/// that never comes is a timeout rather than a blocked test.
fn log_lines(child: &mut Child) -> mpsc::Receiver<String> {
    let stderr = child.stderr.take().unwrap();
    let (lines, logged) = mpsc::channel();
    thread::spawn(move || {
        for line in BufReader::new(stderr).lines() {
            let Ok(line) = line else { return };
            if lines.send(line).is_err() {
                return;
            }
        }
    });
    logged
}

/// Wait for a logged line containing `what`, or kill `child` and fail.
fn wait_for_line(child: &mut Child, logged: &mpsc::Receiver<String>, what: &str) -> String {
    let deadline = Instant::now() + WAIT;
    while Instant::now() < deadline {
        if let Ok(line) = logged.recv_timeout(Duration::from_millis(100))
            && line.contains(what)
        {
            return line;
        }
    }
    let _ = child.kill();
    panic!("andris logged no line containing {what:?} within {WAIT:?}");
}

/// `GET path` on andris's metrics endpoint, as a scraper would: the
/// status line, the whole head and the body.
fn scrape(port: u16, path: &str) -> (String, String, String) {
    let mut stream =
        TcpStream::connect(("127.0.0.1", port)).expect("the metrics endpoint is listening");
    stream
        .set_read_timeout(Some(WAIT))
        .expect("a read timeout is set");
    write!(
        stream,
        "GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n"
    )
    .expect("the request is written");
    let mut response = String::new();
    stream
        .read_to_string(&mut response)
        .expect("the response is read");
    let (head, body) = response
        .split_once("\r\n\r\n")
        .expect("a header and a body");
    (
        head.lines().next().expect("a status line").to_string(),
        head.to_string(),
        body.to_string(),
    )
}

/// `--metrics-address` opens a Prometheus endpoint on the running
/// server, and every series is there from the first scrape with a value
/// of zero, so a dashboard reading one before a client arrives gets a
/// figure rather than nothing.
///
/// This drives the built binary, so it covers the whole path the unit
/// tests in `server::metrics` do not: the option parsing, the checks in
/// `Args::validate`, and the listener `Server::bind` opens.
#[test]
fn metrics_address_serves_an_endpoint_on_the_running_server() {
    let ticket = ticket_file(b"a-ticket-for-metrics\n");
    let [spice, metrics] = free_ports();
    let mut child = Command::new(env!("CARGO_BIN_EXE_andris"))
        .args([
            "--ticket-file",
            ticket.path().to_str().unwrap(),
            "--platform",
            "synthetic",
            "--listen",
            &format!("127.0.0.1:{spice}"),
            "--metrics-address",
            &format!("127.0.0.1:{metrics}"),
        ])
        .env_remove("DISPLAY")
        .env_remove("RUST_LOG")
        .stderr(Stdio::piped())
        .spawn()
        .expect("andris could not be run");
    let logged = log_lines(&mut child);
    let said = wait_for_line(&mut child, &logged, "metrics listener ready");
    assert!(
        said.contains(&metrics.to_string()),
        "the line names the port it bound: {said}"
    );

    let (status, head, body) = scrape(metrics, "/metrics");
    assert!(status.starts_with("HTTP/1.1 200"), "{status}");
    assert!(
        head.to_ascii_lowercase()
            .contains("content-type: text/plain; version=0.0.4"),
        "the exposition is served as Prometheus text: {head}"
    );
    for series in [
        "andris_draw_bytes_total{encoding=\"lz4\"} 0",
        "andris_channel_bytes_total{channel=\"display\"} 0",
        "andris_frames_total 0",
        "andris_sessions_live 0",
    ] {
        assert!(
            body.contains(series),
            "{series} is not in the exposition:\n{body}"
        );
    }

    // Not the metrics under another name.
    let (status, _, body) = scrape(metrics, "/");
    assert!(status.starts_with("HTTP/1.1 404"), "{status}");
    assert!(body.is_empty(), "{body}");

    let killed = Command::new("kill")
        .args(["-TERM", &child.id().to_string()])
        .status()
        .expect("kill could not be run");
    assert!(killed.success(), "kill -TERM failed: {killed}");
    assert_eq!(wait_for_exit(&mut child, "stop on SIGTERM").code(), Some(0));
}

/// Andris serves no metrics unless asked, so a desktop that was never
/// told to opens no second port at all.
#[test]
fn without_the_option_no_metrics_port_is_opened() {
    let ticket = ticket_file(b"a-ticket-without-metrics\n");
    let [spice, metrics] = free_ports();
    let mut child = Command::new(env!("CARGO_BIN_EXE_andris"))
        .args([
            "--ticket-file",
            ticket.path().to_str().unwrap(),
            "--platform",
            "synthetic",
            "--listen",
            &format!("127.0.0.1:{spice}"),
        ])
        .env_remove("DISPLAY")
        .env_remove("RUST_LOG")
        .stderr(Stdio::piped())
        .spawn()
        .expect("andris could not be run");
    let logged = log_lines(&mut child);
    wait_for_line(&mut child, &logged, "plain listener ready");
    assert!(
        TcpStream::connect(("127.0.0.1", metrics)).is_err(),
        "something answered on {metrics} without --metrics-address"
    );

    let killed = Command::new("kill")
        .args(["-TERM", &child.id().to_string()])
        .status()
        .expect("kill could not be run");
    assert!(killed.success(), "kill -TERM failed: {killed}");
    assert_eq!(wait_for_exit(&mut child, "stop on SIGTERM").code(), Some(0));
}

/// A metrics address only a network can reach is refused, with status
/// 2, which a supervisor does not restart into.
#[test]
fn a_remote_metrics_address_is_refused_without_the_flag() {
    let ticket = ticket_file(b"a-ticket-for-a-refusal\n");
    let output = andris(&[
        "--ticket-file",
        ticket.path().to_str().unwrap(),
        "--platform",
        "synthetic",
        "--metrics-address",
        "0.0.0.0:9187",
    ]);
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains("--metrics-allow-remote"), "{stderr}");
}

/// Andris's user unit starts before the session's X server exists, so a
/// display that is not there yet is waited for rather than a failure to
/// restart into. The wait ends on SIGTERM, with status 0, so that
/// systemd's stop is not taken for a failure.
#[test]
fn an_absent_local_display_is_waited_for_until_a_signal_ends_it() {
    let ticket = ticket_file(b"waiting-for-a-display\n");
    let display = absent_display();
    let mut child = Command::new(env!("CARGO_BIN_EXE_andris"))
        .args([
            "--ticket-file",
            ticket.path().to_str().unwrap(),
            "--display",
            &display,
        ])
        .env_remove("DISPLAY")
        .env_remove("RUST_LOG")
        .stderr(Stdio::piped())
        .spawn()
        .expect("andris could not be run");

    // The log, read on a thread of its own so that a line that never
    // comes is a timeout here rather than a blocked test.
    let stderr = child.stderr.take().unwrap();
    let (lines, logged) = mpsc::channel();
    thread::spawn(move || {
        for line in BufReader::new(stderr).lines() {
            let Ok(line) = line else { return };
            if lines.send(line).is_err() {
                return;
            }
        }
    });

    let mut said = None;
    let deadline = Instant::now() + WAIT;
    while said.is_none() && Instant::now() < deadline {
        if let Ok(line) = logged.recv_timeout(Duration::from_millis(100))
            && line.contains("waiting for X display")
        {
            said = Some(line);
        }
    }
    let said = said.unwrap_or_else(|| {
        let _ = child.kill();
        panic!("andris logged no line about waiting for {display}");
    });
    assert!(
        said.contains(&display),
        "the line names the display: {said}"
    );
    assert!(
        child.try_wait().unwrap().is_none(),
        "andris exited instead of waiting for {display}"
    );

    // SIGTERM, as `systemctl --user stop` sends: status 0, which systemd
    // does not restart.
    //
    // SAFETY-free: libc::kill is unsafe, which this crate denies, so the
    // signal goes through kill(1), as a test may.
    let killed = Command::new("kill")
        .args(["-TERM", &child.id().to_string()])
        .status()
        .expect("kill could not be run");
    assert!(killed.success(), "kill -TERM failed: {killed}");
    let status = wait_for_exit(&mut child, "stop on SIGTERM");
    assert_eq!(
        status.code(),
        Some(0),
        "SIGTERM while waiting for a display stopped andris with {status}"
    );
}

/// A TCP listener on a display number nothing is serving, and the
/// `host:N` name of that display.
///
/// The kernel completes the handshake of a connection to a bound socket
/// whether or not anything accepts it, so a listener that answers
/// nothing is a wedged X server as andris meets one: the connect
/// succeeds and the reply to the X setup request never comes. The port
/// is 6000 + the display number, as the X protocol says.
///
/// Drawn from [`WEDGED_DISPLAYS`], clear of [`absent_display`]'s, so that
/// this test's sync point -- the connection arriving -- is its own
/// andris and not another test's.
fn wedged_display() -> (TcpListener, String) {
    for number in WEDGED_DISPLAYS {
        if let Ok(listener) = TcpListener::bind(("127.0.0.1", 6000 + number)) {
            return (listener, format!("127.0.0.1:{number}"));
        }
    }
    panic!("the TCP port of every display in {WEDGED_DISPLAYS:?} is taken");
}

/// A display whose X server is wedged blocks the connect andris makes to
/// it for as long as the server stays that way, and a remote display
/// behind a filter that drops packets blocks it for the kernel's SYN
/// timeout. SIGTERM must stop andris then as promptly as it does between
/// attempts: the connect is made on a thread of its own and raced against
/// the signals, and the runtime is shut down without waiting for the
/// thread the race leaves behind. Before that, the signal sat queued
/// behind the connect while systemd's stop timeout ran down to SIGKILL.
#[test]
fn a_signal_stops_andris_while_a_display_connect_is_blocked() {
    let ticket = ticket_file(b"stopping-a-blocked-connect\n");
    let (listener, display) = wedged_display();
    // Accepted on a thread, which hands the connection back to be held
    // open: closing it would fail the connect rather than block it, and
    // the handover is also how the test knows andris is in the connect.
    let (connected, connections) = mpsc::channel();
    thread::spawn(move || {
        if let Ok((stream, _)) = listener.accept() {
            let _ = connected.send(stream);
        }
    });

    let mut child = Command::new(env!("CARGO_BIN_EXE_andris"))
        .args([
            "--ticket-file",
            ticket.path().to_str().unwrap(),
            "--display",
            &display,
        ])
        .env_remove("DISPLAY")
        .env_remove("RUST_LOG")
        .spawn()
        .expect("andris could not be run");

    let held = connections.recv_timeout(WAIT).unwrap_or_else(|_| {
        let _ = child.kill();
        panic!("andris did not connect to {display} within {WAIT:?}");
    });
    assert!(
        child.try_wait().unwrap().is_none(),
        "andris exited instead of blocking in the connect to {display}"
    );

    // SIGTERM, as `systemctl --user stop` sends: status 0, which systemd
    // does not restart. Sent through kill(1) because libc::kill is unsafe
    // and this crate denies that.
    let killed = Command::new("kill")
        .args(["-TERM", &child.id().to_string()])
        .status()
        .expect("kill could not be run");
    assert!(killed.success(), "kill -TERM failed: {killed}");
    let status = wait_for_exit(&mut child, "stop while blocked in a display connect");
    assert_eq!(
        status.code(),
        Some(0),
        "SIGTERM during a blocked connect to {display} stopped andris with {status}"
    );
    // Held until the end, so that the connect never completes or fails.
    drop(held);
}

#[test]
fn ticket_file_is_required() {
    let output = andris(&[]);
    assert!(!output.status.success());
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains("--ticket-file"), "{stderr}");
}

#[test]
fn ticket_file_open_to_others_is_refused() {
    let mut ticket = NamedTempFile::new().unwrap();
    ticket.write_all(b"secret\n").unwrap();
    std::fs::set_permissions(ticket.path(), std::fs::Permissions::from_mode(0o644)).unwrap();

    let path = ticket.path().to_str().unwrap();
    let output = andris(&["--ticket-file", path, "--platform", "synthetic"]);
    assert!(!output.status.success());
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains("--ticket-file"), "{stderr}");
    assert!(stderr.contains("chmod 600"), "{stderr}");
}

/// A ticket file of `contents`, mode 0600.
fn ticket_file(contents: &[u8]) -> NamedTempFile {
    let mut ticket = NamedTempFile::new().unwrap();
    ticket.write_all(contents).unwrap();
    std::fs::set_permissions(ticket.path(), std::fs::Permissions::from_mode(0o600)).unwrap();
    ticket
}

/// Run andris on the synthetic platform with `ticket` and `extra`, and
/// return what it printed to stderr; it must have refused the
/// configuration, which is exit status 2.
fn refused(ticket: &NamedTempFile, extra: &[&str]) -> String {
    let path = ticket.path().to_str().unwrap();
    let mut args = vec!["--ticket-file", path, "--platform", "synthetic"];
    args.extend_from_slice(extra);
    let output = andris(&args);
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert_eq!(
        output.status.code(),
        Some(2),
        "andris {args:?} exited with {}: {stderr}",
        output.status
    );
    stderr
}

#[test]
fn refused_configuration_exits_with_status_two_and_says_why() {
    // A ticket file others can read is refused before anything starts.
    // Status 2, not 1, tells systemd not to restart andris over it.
    let mut ticket = NamedTempFile::new().unwrap();
    ticket.write_all(b"secret\n").unwrap();
    std::fs::set_permissions(ticket.path(), std::fs::Permissions::from_mode(0o644)).unwrap();

    let stderr = refused(&ticket, &[]);
    let error = stderr
        .lines()
        .find(|line| line.starts_with("Error: "))
        .unwrap_or_else(|| panic!("no Error: line in {stderr}"));
    assert!(error.contains("--ticket-file"), "{stderr}");
    assert!(stderr.contains("chmod 600"), "{stderr}");
}

#[test]
fn non_loopback_listener_without_tls_is_refused() {
    let ticket = ticket_file(b"a-long-enough-ticket\n");
    let stderr = refused(&ticket, &["--listen", "0.0.0.0:5900"]);
    assert!(stderr.contains("--listen 0.0.0.0:5900"), "{stderr}");
    assert!(stderr.contains("--tls-listen"), "{stderr}");
}

#[test]
fn tls_certificate_that_cannot_be_read_is_refused() {
    // Loaded while validating, so that systemd does not retry it.
    let ticket = ticket_file(b"a-long-enough-ticket\n");
    let stderr = refused(
        &ticket,
        &[
            "--tls-listen",
            "127.0.0.1:0",
            "--tls-cert",
            "/nonexistent/cert.pem",
            "--tls-key",
            "/nonexistent/key.pem",
        ],
    );
    assert!(
        stderr.contains("--tls-cert /nonexistent/cert.pem"),
        "{stderr}"
    );
}

#[test]
fn empty_ticket_file_is_refused() {
    let ticket = ticket_file(b"");
    let stderr = refused(&ticket, &[]);
    assert!(stderr.contains("--ticket-file"), "{stderr}");
    assert!(stderr.contains("is empty"), "{stderr}");
}

#[test]
fn ticket_over_sixty_bytes_is_refused() {
    let ticket = ticket_file(&[b'a'; 61]);
    let stderr = refused(&ticket, &[]);
    assert!(stderr.contains("--ticket-file"), "{stderr}");
    assert!(stderr.contains("at most 60"), "{stderr}");
}

/// Run `andris install-unit` with `config_home` as both `XDG_CONFIG_HOME`
/// and `HOME`, and no display, so that it can write nowhere else and the
/// next steps it prints carry the placeholder instance.
fn install_unit(config_home: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_andris"))
        .arg("install-unit")
        .env_remove("DISPLAY")
        .env_remove("XAUTHORITY")
        .env_remove("RUST_LOG")
        .env("XDG_CONFIG_HOME", config_home)
        .env("HOME", config_home)
        .output()
        .expect("andris could not be run")
}

fn mode(path: &Path) -> u32 {
    std::fs::metadata(path).unwrap().permissions().mode() & 0o777
}

/// Through the built binary, not the library, so that what is checked is
/// what an operator runs. `install-unit` refuses to run as root, so this
/// fails, with that refusal in its message, if the tests run as root.
#[test]
fn install_unit_installs_for_the_running_binary() {
    let home = tempfile::tempdir().unwrap();
    let output = install_unit(home.path());
    let stdout = String::from_utf8(output.stdout).unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(
        output.status.success(),
        "andris install-unit exited with {}: {stderr}",
        output.status
    );

    let unit = std::fs::read_to_string(home.path().join("systemd/user/andris@.service")).unwrap();
    let exec_start = unit
        .lines()
        .find(|line| line.starts_with("ExecStart="))
        .unwrap_or_else(|| panic!("no ExecStart= in {unit}"));
    let exe = env!("CARGO_BIN_EXE_andris");
    assert!(
        exec_start.starts_with(&format!("ExecStart=\"{exe}\" --display :%i ")),
        "{exec_start}"
    );

    let config_dir = home.path().join("andris");
    assert_eq!(mode(&config_dir), 0o700);
    assert_eq!(mode(&config_dir.join("ticket")), 0o600);
    assert!(
        stdout.contains("systemctl --user restart andris@N\n"),
        "{stdout}"
    );
}

/// `--display` takes its default from `DISPLAY`, and serving options may
/// not be mixed with a subcommand, so a clap that counted a value from
/// the environment as an option given would refuse `install-unit` on
/// every desktop. `:99` is only read, never opened.
#[test]
fn install_unit_works_with_display_set_and_names_its_instance() {
    let home = tempfile::tempdir().unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_andris"))
        .arg("install-unit")
        .env("DISPLAY", ":99")
        .env_remove("XAUTHORITY")
        .env_remove("RUST_LOG")
        .env("XDG_CONFIG_HOME", home.path())
        .env("HOME", home.path())
        .output()
        .expect("andris could not be run");
    let stdout = String::from_utf8(output.stdout).unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(
        output.status.success(),
        "andris install-unit exited with {}: {stderr}",
        output.status
    );
    assert!(
        stdout.contains("systemctl --user restart andris@99\n"),
        "{stdout}"
    );
}

#[test]
fn install_unit_fails_on_an_unusable_config_home() {
    // A file where the configuration directory should be.
    let file = NamedTempFile::new().unwrap();
    let output = install_unit(file.path());
    assert!(!output.status.success());
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(
        stderr.contains("cannot create the unit directory"),
        "{stderr}"
    );
}

/// A configuration directory open to others gets no ticket, so andris
/// could not start, and install-unit says so by failing: a script that
/// installs andris stops there rather than starting a unit that cannot
/// come up. What the operator sees gives the remedy once, in the report,
/// and the error only points back at it.
#[test]
fn install_unit_fails_on_a_config_directory_open_to_others() {
    let home = tempfile::tempdir().unwrap();
    let config_dir = home.path().join("andris");
    std::fs::create_dir(&config_dir).unwrap();
    std::fs::set_permissions(&config_dir, std::fs::Permissions::from_mode(0o755)).unwrap();

    let output = install_unit(home.path());
    let stdout = String::from_utf8(output.stdout).unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(!output.status.success(), "{stdout}{stderr}");
    assert!(!config_dir.join("ticket").exists());
    assert!(stderr.contains("no ticket was written"), "{stderr}");
    let shown = format!("{stdout}{stderr}");
    assert_eq!(shown.matches("chmod 700").count(), 1, "{shown}");
    assert!(
        !stdout.contains("systemctl --user"),
        "start instructions for a unit that cannot start: {stdout}"
    );
}
