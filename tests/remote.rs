mod common;

use std::ffi::OsStr;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde_json::Value;
use tempfile::TempDir;

use common::{BIN, Daemon, parse_stderr_error, raw_request, run_calctl_env, temp_socket_dir};

fn write_executable(path: &Path, body: &str) {
    fs::write(path, body).unwrap_or_else(|e| panic!("write {}: {e}", path.display()));
    fs::set_permissions(path, fs::Permissions::from_mode(0o755))
        .unwrap_or_else(|e| panic!("chmod {}: {e}", path.display()));
}

struct FakeRemote {
    _dir: TempDir,
    ssh_script: PathBuf,
    bin_dir: PathBuf,
    host_file: PathBuf,
    args_file: PathBuf,
}

impl FakeRemote {
    fn new(calctl_body: &str) -> Self {
        let dir = temp_socket_dir();
        let bin_dir = dir.path().join("bin");
        fs::create_dir_all(&bin_dir).expect("create fake bin dir");

        let host_file = dir.path().join("host.txt");
        let args_file = dir.path().join("args.bin");

        let ssh_script = dir.path().join("fake-ssh");
        write_executable(
            &ssh_script,
            "#!/bin/sh\nprintf '%s' \"$1\" > \"$FAKE_SSH_HOST_FILE\"\nshift\nexec sh -c \"$*\"\n",
        );

        let fake_calctl = bin_dir.join("calctl");
        write_executable(&fake_calctl, calctl_body);

        Self {
            _dir: dir,
            ssh_script,
            bin_dir,
            host_file,
            args_file,
        }
    }

    fn path_env(&self) -> String {
        let existing = std::env::var("PATH").unwrap_or_default();
        format!("{}:{existing}", self.bin_dir.display())
    }
}

#[test]
fn args_arrive_intact_through_remote_shell() {
    let remote = FakeRemote::new("#!/bin/sh\nprintf '%s\\0' \"$@\" > \"$FAKE_CALCTL_ARGS_FILE\"\n");
    let sock_dir = temp_socket_dir();
    let path_env = remote.path_env();
    let ssh_str = remote.ssh_script.to_str().expect("utf8 path");
    let host_file = remote.host_file.to_str().expect("utf8 path");
    let args_file = remote.args_file.to_str().expect("utf8 path");

    let sent_args = [
        "get",
        "spaces here",
        "it's",
        "say \"hi\"",
        "$HOME",
        "🎉 emoji",
        "--leading-dash",
        "*",
        "",
    ];

    let out = run_calctl_env(
        &sent_args,
        sock_dir.path(),
        &[
            ("CALCTL_HOST", "mac"),
            ("CALCTL_SSH", ssh_str),
            ("PATH", &path_env),
            ("FAKE_SSH_HOST_FILE", host_file),
            ("FAKE_CALCTL_ARGS_FILE", args_file),
        ],
    );

    assert_eq!(
        out.status.code(),
        Some(0),
        "expected exit 0, stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.stdout.is_empty());
    assert!(out.stderr.is_empty());

    let recorded_host = fs::read_to_string(&remote.host_file).expect("read recorded host");
    assert_eq!(recorded_host, "mac");

    let recorded_bytes = fs::read(&remote.args_file).expect("read recorded args");
    let mut expected_bytes = Vec::new();
    for arg in sent_args {
        expected_bytes.extend_from_slice(arg.as_bytes());
        expected_bytes.push(0);
    }
    assert_eq!(
        recorded_bytes,
        expected_bytes,
        "remote args mismatch: got {:?}",
        String::from_utf8_lossy(&recorded_bytes)
    );
}

#[test]
fn remote_output_and_exit_code_pass_through() {
    let remote = FakeRemote::new(
        "#!/bin/sh\n\
         if [ -n \"$FAKE_STDOUT\" ]; then printf '%s' \"$FAKE_STDOUT\"; fi\n\
         if [ -n \"$FAKE_STDERR\" ]; then printf '%s' \"$FAKE_STDERR\" >&2; fi\n\
         exit \"${FAKE_EXIT:-0}\"\n",
    );
    let sock_dir = temp_socket_dir();
    let path_env = remote.path_env();
    let ssh_str = remote.ssh_script.to_str().expect("utf8 path");
    let host_file = remote.host_file.to_str().expect("utf8 path");

    // Case 1: exit 0 with multi-line stdout
    let expected_stdout = "line one\nline two\n";
    let out_ok = run_calctl_env(
        &["calendars"],
        sock_dir.path(),
        &[
            ("CALCTL_HOST", "mac"),
            ("CALCTL_SSH", ssh_str),
            ("PATH", &path_env),
            ("FAKE_SSH_HOST_FILE", host_file),
            ("FAKE_STDOUT", expected_stdout),
            ("FAKE_EXIT", "0"),
        ],
    );
    assert_eq!(out_ok.status.code(), Some(0));
    assert_eq!(out_ok.stdout, expected_stdout.as_bytes());
    assert!(out_ok.stderr.is_empty());

    // Case 2: exit 12 with not_found JSON on stderr
    let expected_stderr = "{\"error\":{\"code\":\"not_found\",\"message\":\"missing event\"}}\n";
    let out_err = run_calctl_env(
        &["get", "nope"],
        sock_dir.path(),
        &[
            ("CALCTL_HOST", "mac"),
            ("CALCTL_SSH", ssh_str),
            ("PATH", &path_env),
            ("FAKE_SSH_HOST_FILE", host_file),
            ("FAKE_STDERR", expected_stderr),
            ("FAKE_EXIT", "12"),
        ],
    );
    assert_eq!(out_err.status.code(), Some(12));
    assert!(out_err.stdout.is_empty());
    assert_eq!(out_err.stderr, expected_stderr.as_bytes());
}

#[test]
fn large_remote_stderr_does_not_deadlock() {
    let remote = FakeRemote::new(
        "#!/bin/sh\n\
         i=0\n\
         chunk='0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef'\n\
         while [ $i -lt 2048 ]; do\n\
           printf '%s\\n' \"$chunk\" >&2\n\
           i=$((i + 1))\n\
         done\n\
         exit 14\n",
    );
    let sock_dir = temp_socket_dir();
    let path_env = remote.path_env();
    let ssh_str = remote.ssh_script.to_str().expect("utf8 path");
    let host_file = remote.host_file.to_str().expect("utf8 path");

    let out = run_calctl_env(
        &["ping"],
        sock_dir.path(),
        &[
            ("CALCTL_HOST", "mac"),
            ("CALCTL_SSH", ssh_str),
            ("PATH", &path_env),
            ("FAKE_SSH_HOST_FILE", host_file),
        ],
    );
    assert_eq!(out.status.code(), Some(14));
    assert!(out.stdout.is_empty());
    assert_eq!(out.stderr.len(), 2048 * 65);
}

#[test]
fn ssh_255_maps_to_host_unreachable() {
    let dir = temp_socket_dir();
    let sock_dir = temp_socket_dir();
    let ssh_script = dir.path().join("fail-ssh");
    write_executable(
        &ssh_script,
        "#!/bin/sh\necho 'ssh: connect to host mac port 22: Operation timed out' >&2\nexit 255\n",
    );

    let out = run_calctl_env(
        &["ping"],
        sock_dir.path(),
        &[
            ("CALCTL_HOST", "mac"),
            ("CALCTL_SSH", ssh_script.to_str().expect("utf8 path")),
        ],
    );

    assert_eq!(
        out.status.code(),
        Some(20),
        "expected exit 20, stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        out.stdout.is_empty(),
        "expected empty stdout, got: {}",
        String::from_utf8_lossy(&out.stdout)
    );
    let err = parse_stderr_error(&out);
    assert_eq!(err["error"]["code"], "host_unreachable");
    let msg = err["error"]["message"].as_str().expect("error message");
    assert!(
        msg.contains("Operation timed out"),
        "expected ssh stderr in message, got: {msg:?}"
    );

    // Spawn failure (missing ssh binary) also maps to host_unreachable (exit 20).
    let missing_ssh = dir.path().join("does-not-exist-ssh");
    let out_missing = run_calctl_env(
        &["ping"],
        sock_dir.path(),
        &[
            ("CALCTL_HOST", "mac"),
            ("CALCTL_SSH", missing_ssh.to_str().expect("utf8 path")),
        ],
    );
    assert_eq!(out_missing.status.code(), Some(20));
    assert!(out_missing.stdout.is_empty());
    let err_missing = parse_stderr_error(&out_missing);
    assert_eq!(err_missing["error"]["code"], "host_unreachable");
}

#[test]
fn config_host_used_when_env_absent() {
    let remote = FakeRemote::new("#!/bin/sh\nprintf '%s\\0' \"$@\" > \"$FAKE_CALCTL_ARGS_FILE\"\n");
    let xdg_dir = temp_socket_dir();
    let config_dir = xdg_dir.path().join("calctl");
    fs::create_dir_all(&config_dir).expect("create config dir");
    fs::write(
        config_dir.join("config.toml"),
        "host = \"cfg-mac\"\nwrites = false\n",
    )
    .expect("write config.toml");

    let sock_dir = temp_socket_dir();
    let path_env = remote.path_env();
    let ssh_str = remote.ssh_script.to_str().expect("utf8 path");
    let host_file = remote.host_file.to_str().expect("utf8 path");
    let args_file = remote.args_file.to_str().expect("utf8 path");
    let xdg_str = xdg_dir.path().to_str().expect("utf8 path");

    // Unset CALCTL_HOST uses config host.
    let out = run_calctl_env(
        &["ping"],
        sock_dir.path(),
        &[
            ("XDG_CONFIG_HOME", xdg_str),
            ("CALCTL_SSH", ssh_str),
            ("PATH", &path_env),
            ("FAKE_SSH_HOST_FILE", host_file),
            ("FAKE_CALCTL_ARGS_FILE", args_file),
        ],
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        fs::read_to_string(&remote.host_file).expect("read host"),
        "cfg-mac"
    );

    // Empty CALCTL_HOST counts as unset, still uses config host.
    fs::remove_file(&remote.host_file).expect("clear host file");
    let out_empty = run_calctl_env(
        &["ping"],
        sock_dir.path(),
        &[
            ("XDG_CONFIG_HOME", xdg_str),
            ("CALCTL_HOST", ""),
            ("CALCTL_SSH", ssh_str),
            ("PATH", &path_env),
            ("FAKE_SSH_HOST_FILE", host_file),
            ("FAKE_CALCTL_ARGS_FILE", args_file),
        ],
    );
    assert_eq!(out_empty.status.code(), Some(0));
    assert_eq!(
        fs::read_to_string(&remote.host_file).expect("read host"),
        "cfg-mac"
    );

    // Non-empty CALCTL_HOST overrides config host.
    fs::remove_file(&remote.host_file).expect("clear host file");
    let out_env = run_calctl_env(
        &["ping"],
        sock_dir.path(),
        &[
            ("XDG_CONFIG_HOME", xdg_str),
            ("CALCTL_HOST", "env-mac"),
            ("CALCTL_SSH", ssh_str),
            ("PATH", &path_env),
            ("FAKE_SSH_HOST_FILE", host_file),
            ("FAKE_CALCTL_ARGS_FILE", args_file),
        ],
    );
    assert_eq!(out_env.status.code(), Some(0));
    assert_eq!(
        fs::read_to_string(&remote.host_file).expect("read host"),
        "env-mac"
    );

    // Fallback to $HOME/.config/calctl/config.toml when XDG_CONFIG_HOME is unset.
    let home_dir = temp_socket_dir();
    let home_cfg_dir = home_dir.path().join(".config/calctl");
    fs::create_dir_all(&home_cfg_dir).expect("create home config dir");
    fs::write(home_cfg_dir.join("config.toml"), "host = \"home-mac\"\n")
        .expect("write home config");
    fs::remove_file(&remote.host_file).expect("clear host file");

    let out_home = Command::new(BIN)
        .args(["ping"])
        .env_remove("CALCTL_HOST")
        .env_remove("XDG_CONFIG_HOME")
        .env("HOME", home_dir.path())
        .env("CALCTL_SOCKET", sock_dir.path())
        .env("CALCTL_SSH", ssh_str)
        .env("PATH", &path_env)
        .env("FAKE_SSH_HOST_FILE", host_file)
        .env("FAKE_CALCTL_ARGS_FILE", args_file)
        .output()
        .expect("run calctl with HOME fallback");
    assert_eq!(
        out_home.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&out_home.stderr)
    );
    assert_eq!(
        fs::read_to_string(&remote.host_file).expect("read host"),
        "home-mac"
    );

    // Malformed config.toml exits 14 (invalid_input) with the path in the message.
    let bad_xdg = temp_socket_dir();
    let bad_cfg_dir = bad_xdg.path().join("calctl");
    fs::create_dir_all(&bad_cfg_dir).expect("create bad config dir");
    let bad_cfg_path = bad_cfg_dir.join("config.toml");
    fs::write(&bad_cfg_path, "host = [unclosed\n").expect("write malformed config");

    let out_bad = run_calctl_env(
        &["ping"],
        sock_dir.path(),
        &[("XDG_CONFIG_HOME", bad_xdg.path().to_str().expect("utf8"))],
    );
    assert_eq!(out_bad.status.code(), Some(14));
    assert!(out_bad.stdout.is_empty());
    let err = parse_stderr_error(&out_bad);
    assert_eq!(err["error"]["code"], "invalid_input");
    let msg = err["error"]["message"].as_str().expect("error message");
    assert!(
        msg.contains(&bad_cfg_path.display().to_string()),
        "expected config path in error message, got: {msg:?}"
    );
}

#[test]
fn no_host_uses_local_socket() {
    let daemon = Daemon::start();
    let marker_dir = temp_socket_dir();
    let marker_file = marker_dir.path().join("ssh-ran");
    let ssh_script = marker_dir.path().join("marker-ssh");
    write_executable(
        &ssh_script,
        &format!(
            "#!/bin/sh\necho ran > '{}'\nexit 99\n",
            marker_file.display()
        ),
    );

    let out = run_calctl_env(
        &["ping"],
        daemon.socket_dir(),
        &[("CALCTL_SSH", ssh_script.to_str().expect("utf8 path"))],
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout: Value = serde_json::from_slice(&out.stdout).expect("ping JSON");
    assert_eq!(stdout["protocol"], 1);
    assert!(
        !marker_file.exists(),
        "CALCTL_SSH must not run when no host is configured"
    );
}

#[test]
fn daemon_subcommand_never_forwarded() {
    let marker_dir = temp_socket_dir();
    let marker_file = marker_dir.path().join("ssh-ran");
    let ssh_script = marker_dir.path().join("marker-ssh");
    write_executable(
        &ssh_script,
        &format!(
            "#!/bin/sh\necho ran > '{}'\nexit 99\n",
            marker_file.display()
        ),
    );

    // Even with CALCTL_HOST set and a malformed config.toml, `daemon serve` stays local.
    let bad_xdg = temp_socket_dir();
    let bad_cfg_dir = bad_xdg.path().join("calctl");
    fs::create_dir_all(&bad_cfg_dir).expect("create bad config dir");
    fs::write(bad_cfg_dir.join("config.toml"), "not valid toml = [\n").expect("write bad config");

    let sock_dir = temp_socket_dir();
    let mut child = Command::new(BIN)
        .args(["daemon", "serve", "--socket-dir"])
        .arg(sock_dir.path())
        .env("CALCTL_HOST", "mac")
        .env("CALCTL_SSH", &ssh_script)
        .env("XDG_CONFIG_HOME", bad_xdg.path())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn local daemon with CALCTL_HOST set");

    let read_sock = sock_dir.path().join("read.sock");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let mut ready = false;
    while std::time::Instant::now() < deadline {
        if let Some(status) = child.try_wait().expect("poll daemon") {
            panic!("daemon exited unexpectedly: {status}");
        }
        if let Ok(resp) = raw_request(
            &read_sock,
            r#"{"v":1,"id":"local","op":"ping","params":{}}"#,
        ) && resp["ok"] == true
        {
            ready = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }

    let _ = child.kill();
    let _ = child.wait();

    assert!(ready, "daemon did not start locally when CALCTL_HOST set");
    assert!(
        !marker_file.exists(),
        "CALCTL_SSH must not run for `daemon` subcommand"
    );
}

#[test]
fn help_and_no_args_stay_local_with_host_set() {
    let sock_dir = temp_socket_dir();
    let marker_dir = temp_socket_dir();
    let marker_file = marker_dir.path().join("ssh-ran");
    let ssh_script = marker_dir.path().join("marker-ssh");
    write_executable(
        &ssh_script,
        &format!(
            "#!/bin/sh\necho ran > '{}'\nexit 99\n",
            marker_file.display()
        ),
    );
    let ssh_str = ssh_script.to_str().expect("utf8 path");

    let out_help = run_calctl_env(
        &["--help"],
        sock_dir.path(),
        &[("CALCTL_HOST", "mac"), ("CALCTL_SSH", ssh_str)],
    );
    assert_eq!(out_help.status.code(), Some(0));
    assert!(
        String::from_utf8_lossy(&out_help.stdout).contains("Usage:"),
        "expected help output on stdout"
    );
    assert!(
        !marker_file.exists(),
        "`--help` must stay local even with CALCTL_HOST set"
    );

    let out_empty = run_calctl_env(
        &[],
        sock_dir.path(),
        &[("CALCTL_HOST", "mac"), ("CALCTL_SSH", ssh_str)],
    );
    assert_eq!(out_empty.status.code(), Some(2));
    let err = parse_stderr_error(&out_empty);
    assert_eq!(err["error"]["code"], "usage");
    assert!(
        !marker_file.exists(),
        "no-args must stay local even with CALCTL_HOST set"
    );
}

#[test]
fn calctl_ssh_splits_whitespace_flags() {
    let dir = temp_socket_dir();
    let sock_dir = temp_socket_dir();
    let argv_file = dir.path().join("ssh-argv.bin");
    let ssh_script = dir.path().join("record-ssh");
    write_executable(
        &ssh_script,
        "#!/bin/sh\nprintf '%s\\0' \"$@\" > \"$FAKE_SSH_ARGV_FILE\"\n",
    );

    let ssh_cmd = format!("{} -o BatchMode=yes", ssh_script.display());
    let out = run_calctl_env(
        &["ping"],
        sock_dir.path(),
        &[
            ("CALCTL_HOST", "mac"),
            ("CALCTL_SSH", &ssh_cmd),
            ("FAKE_SSH_ARGV_FILE", argv_file.to_str().expect("utf8")),
        ],
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let recorded = fs::read(&argv_file).expect("read ssh argv");
    let expected = b"-o\0BatchMode=yes\0mac\0calctl\0'ping'\0";
    assert_eq!(recorded, expected);
}

#[test]
fn non_utf8_remote_arg_exits_14() {
    let sock_dir = temp_socket_dir();
    let bad_arg = OsStr::from_bytes(b"\xff\xfe");
    let out = Command::new(BIN)
        .arg("get")
        .arg(bad_arg)
        .env("CALCTL_HOST", "mac")
        .env("CALCTL_SOCKET", sock_dir.path())
        .env("XDG_CONFIG_HOME", sock_dir.path().join("xdg"))
        .output()
        .expect("run calctl with non-utf8 arg");

    assert_eq!(out.status.code(), Some(14));
    assert!(out.stdout.is_empty());
    let err = parse_stderr_error(&out);
    assert_eq!(err["error"]["code"], "invalid_input");
}

/// A fake `CALCTL_SSH` that appends one line per call (its arguments) to a calls file
/// and exits 99, so a test can tell "forwarded" from "handled locally".
struct RecordingSsh {
    dir: TempDir,
}

impl RecordingSsh {
    fn new() -> Self {
        let dir = temp_socket_dir();
        let calls = dir.path().join("calls.txt");
        write_executable(
            &dir.path().join("recording-ssh"),
            &format!(
                "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\nexit 99\n",
                calls.display()
            ),
        );
        Self { dir }
    }

    fn run(&self, args: &[&str]) -> std::process::Output {
        let sock_dir = temp_socket_dir();
        let ssh = self.dir.path().join("recording-ssh");
        run_calctl_env(
            args,
            sock_dir.path(),
            &[
                ("CALCTL_HOST", "mac"),
                ("CALCTL_SSH", ssh.to_str().expect("utf8 path")),
            ],
        )
    }

    fn calls(&self) -> Vec<String> {
        fs::read_to_string(self.dir.path().join("calls.txt"))
            .map(|s| s.lines().map(str::to_string).collect())
            .unwrap_or_default()
    }
}

#[test]
fn subcommand_help_stays_local_with_host_set() {
    let ssh = RecordingSsh::new();
    let cases: [(&[&str], &str); 6] = [
        (&["events", "--help"], "Usage: calctl events"),
        (&["events", "-h"], "Usage: calctl events"),
        (&["add", "--help"], "Usage: calctl add"),
        (&["help", "events"], "Usage: calctl events"),
        (&["--human", "free", "-h"], "Usage: calctl free"),
        (&["help"], "Usage: calctl"),
    ];
    for (args, expected) in cases {
        let out = ssh.run(args);
        assert_eq!(
            out.status.code(),
            Some(0),
            "{args:?} stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(stdout.contains(expected), "{args:?} stdout: {stdout}");
        assert!(ssh.calls().is_empty(), "{args:?} must not invoke SSH");
    }
}

#[test]
fn help_text_inside_values_is_still_forwarded() {
    let ssh = RecordingSsh::new();
    // A value that merely contains help text, an argument after `--`, and a value
    // clap takes as an option value (`--duration` accepts hyphen values) parse as a
    // normal command, so they are forwarded.
    let cases: [&[&str]; 3] = [
        &[
            "add",
            "--calendar",
            "Home",
            "--title",
            "see --help",
            "--start",
            "today",
        ],
        &["get", "--", "--help"],
        &[
            "add",
            "--calendar",
            "Home",
            "--title",
            "T",
            "--start",
            "today",
            "--duration",
            "--help",
        ],
    ];
    for (idx, args) in cases.iter().enumerate() {
        let out = ssh.run(args);
        assert_eq!(
            out.status.code(),
            Some(99),
            "{args:?} must be forwarded; stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(ssh.calls().len(), idx + 1, "{args:?} must invoke SSH once");
    }
}

#[test]
fn help_flag_in_an_invalid_command_reports_usage_locally() {
    let ssh = RecordingSsh::new();
    // `-h`/`--help` before `--` in a command that does not parse locally: clap reads
    // it as the help flag after an option left without a value, or meets a bad value
    // first. The usage error is reported locally instead of over SSH.
    let cases: [&[&str]; 4] = [
        &["add", "--title", "--help"],
        &["update", "x", "--title", "-h"],
        &["events", "--limit", "x", "-h"],
        &["help", "bogus"],
    ];
    for args in cases {
        let out = ssh.run(args);
        assert_eq!(
            out.status.code(),
            Some(2),
            "{args:?} stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(parse_stderr_error(&out)["error"]["code"], "usage");
        assert!(ssh.calls().is_empty(), "{args:?} must not invoke SSH");
    }
}
