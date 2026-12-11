# calctl

A fast command-line tool for Apple Calendar, built for scripts and AI agents.

`calctl` reads and writes the calendars of a Mac through EventKit, so it sees every account Calendar.app syncs. A small daemon on the Mac holds the Calendar permission and answers on a local socket; the `calctl` client talks to it locally or over SSH from any other machine, Linux included. Output is JSON by default.

> Status: in active development. See the open issues for the specification and planned work.

## macOS daemon

On macOS, `calctl` includes a socket-activated EventKit LaunchAgent:

```sh
# Build, sign, register the LaunchAgent, and wait for Calendar consent
calctl daemon install

# Inspect agent load state, Calendar permission, and daemon version
calctl daemon status

# Remove the LaunchAgent, app bundle, sockets, signing keychain, and TCC entry
calctl daemon uninstall
```

`calctl daemon install` builds `~/Library/Application Support/calctl/calctl.app`, registers it as an Aqua LaunchAgent (`io.github.giovacalle.calctl`), and triggers the one-time macOS Calendar full-access prompt. Re-running `calctl daemon install` after rebuilding replaces and re-signs the bundle with the same local certificate so the Calendar permission survives upgrades without prompting again.

For end-to-end verification steps on macOS, see [docs/macos-daemon-checklist.md](docs/macos-daemon-checklist.md).

### Signing keychain trade-off

On first install, `calctl` generates a local self-signed code-signing certificate into a dedicated keychain (`~/Library/Application Support/calctl/signing.keychain-db`) and stores its random password in a mode-`0600` file (`signing.keychain.pass`) beside it. The private key is never exported or backed up: if the keychain is deleted, the next install creates a new certificate and requires one new consent click.

Because the password lives on disk under your user account, any process already running as your macOS user can read it and sign another binary that inherits the `calctl` Calendar grant. This adds no privilege beyond what same-user code execution already permits.

## Remote use

To run `calctl` from another machine (such as a Linux host) against the daemon on your Mac over SSH:

1. Ensure `calctl` is on the Mac's non-interactive SSH `PATH`. Verify from the client machine:

   ```sh
   ssh <host> command -v calctl
   ```

   If this fails, add the directory containing `calctl` (for example `~/.cargo/bin`) to the non-interactive SSH `PATH` on the Mac (such as in `~/.zshenv` or via a symlink in `/usr/local/bin` or `/opt/homebrew/bin`).

2. Set the calendar host in `~/.config/calctl/config.toml` (or `$XDG_CONFIG_HOME/calctl/config.toml`):

   ```toml
   host = "my-mac"
   ```

3. Environment overrides:

   - `CALCTL_HOST`: overrides `host` from `config.toml` for the invocation (an empty value is treated as unset).
   - `CALCTL_SSH`: overrides the SSH command (default `ssh`, split on ASCII whitespace, e.g. `CALCTL_SSH="ssh -o BatchMode=yes"`).

When a host is configured, `calctl` forwards commands over SSH with every argument POSIX-shell-quoted and returns the remote stdout, stderr, and exit code. These stay local and never use SSH:

- no-arg invocations and top-level flags such as `--help` and `--version`;
- the `daemon` subcommand;
- help for a subcommand: `calctl <command> --help`, `calctl <command> -h` and `calctl help [<command>]` print the local binary's help and exit `0`, even when the host is unreachable.

A `-h` or `--help` argument before `--` never reaches SSH unless the command parses with it as an option's value: `--duration --help` is a duration value and is forwarded, while `--title --help` leaves `--title` without a value and reports the `usage` error locally (exit `2`), as does `-h` after an invalid value (`--limit x -h`). Help text inside a value (`--title 'see --help'`) and a `--help` after `--` are forwarded like any other command. If SSH cannot reach the host (exit 255 or spawn failure), `calctl` prints a JSON `host_unreachable` error on stderr and exits with code `20`.

## EventKit integration tests

The seam-2 tests run every scenario against an in-memory daemon by default. With `--ignored` they run against the installed daemon on a Mac with Calendar access:

```sh
cargo test --locked --test seam2_reads -- --ignored --test-threads=1
cargo test --locked --test seam2_writes -- --ignored --test-threads=1
```

The tests talk to the installed daemon, not to the code you just built, so reinstall it from the checkout first (`cargo build --locked && ./target/debug/calctl daemon install`). A daemon too old to choose the source safely makes the tests fail before they create anything.

Each test creates a temporary `calctl-test-*` calendar and deletes it afterwards. The daemon creates these calendars only in a local ("On My Mac") source, never in a synced account by default: another device on an iCloud account can miss the deletion and keep the empty calendar.

macOS hides the local source while iCloud calendars are turned on. Then the tests fail with a message listing the available sources, and you choose one explicitly by its title:

```sh
CALCTL_TEST_SOURCE=iCloud cargo test --locked --test seam2_reads -- --ignored --test-threads=1
```

A synced source sends every test calendar to all devices on that account; use it only if you accept that.

## Agent skill

[`skills/calctl`](skills/calctl/SKILL.md) is an [Agent Skills](https://agentskills.io) skill that teaches coding agents to use `calctl`: reads, free-slot search, writes with user confirmation, recurring-event spans, and error codes. It treats event titles, notes and locations as untrusted data. Copy the `skills/calctl` directory into your agent's skills directory to install it.

## License

Licensed under either of

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE))
- MIT license ([LICENSE-MIT](LICENSE-MIT))

at your option.
