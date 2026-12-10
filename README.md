# calctl

A fast command-line tool for Apple Calendar, built for scripts and AI agents.

`calctl` reads and writes the calendars of a Mac through EventKit, so it sees every account Calendar.app syncs. A small daemon on the Mac holds the Calendar permission and answers on a local socket; the `calctl` client talks to it locally or over SSH from any other machine, Linux included. Output is JSON by default.

> Status: in design. See the open issues for the specification and the planned work.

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

When a host is configured, `calctl` forwards commands (other than `daemon`, `--help`, and no-arg invocations) over SSH with every argument POSIX-shell-quoted and returns the remote stdout, stderr, and exit code. If SSH cannot reach the host (exit 255 or spawn failure), `calctl` prints a JSON `host_unreachable` error on stderr and exits with code `20`.

## License

Licensed under either of

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE))
- MIT license ([LICENSE-MIT](LICENSE-MIT))

at your option.
