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

## License

Licensed under either of

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE))
- MIT license ([LICENSE-MIT](LICENSE-MIT))

at your option.
