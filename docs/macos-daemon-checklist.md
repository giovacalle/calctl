# macOS Daemon Manual Verification Checklist

Manual verification steps for `calctl daemon install`, upgrade grant retention, `status`, idle exit, and `uninstall` on macOS.

## Ordering with automated lifecycle checks

`scripts/macos-lifecycle-check.sh` refuses to run when an installation already exists. Always run the automated lifecycle check **before** Step 1 or **after** Step 6, and make sure Step 6 finishes in the uninstalled state so automated checks can be re-run cleanly.

## Prerequisites

- A Mac with an active GUI (Aqua) user session (physical display or Screen Sharing).
- `calctl` built from source: `cargo build --locked`
- Record the current user keychain search list before installing:
  ```sh
  security list-keychains -d user
  ```
- Confirm no prior `calctl` LaunchAgent is loaded:
  ```sh
  launchctl print "gui/$(id -u)/io.github.giovacalle.calctl"
  ```

## 1. Install and consent over SSH

1. From an SSH session to the Mac, run:
   ```sh
   ./target/debug/calctl daemon install
   ```
2. On the Mac's screen, confirm a macOS Calendar consent dialog appears naming `calctl` and showing the full-access usage description.
3. Click **Allow**.
4. Confirm `calctl daemon install` exits `0` and prints JSON with `"agent_loaded": true` and `"calendar_access": "granted"`.
5. Run:
   ```sh
   ./target/debug/calctl calendars
   ```
   Confirm exit `0` and a JSON array of the Mac's real calendars with `id`, `title`, `source`, `source_type`, `color`, `writable`, and `default`.

## 2. Status and privacy-safe logging

1. Run:
   ```sh
   ./target/debug/calctl daemon status
   ```
   Confirm exit `0`, `"agent_loaded": true`, `"calendar_access": "granted"`, `"writes_enabled": true` (or `false` when `writes = false` is set in `~/.config/calctl/config.toml`), and `"daemon_version"` matching `./target/debug/calctl --version`.
2. Inspect `~/Library/Application Support/calctl/daemon.log`:
   - Confirm file mode is `600` (`stat -f %Lp`).
   - Confirm every line is JSON with keys `ts`, `op`, `ms`, and `outcome` only, and contains no calendar titles or personal data.

## 3. Upgrade keeps the Calendar grant

1. Record the installed bundle's CDHash and signing leaf:
   ```sh
   codesign -dvvv "$HOME/Library/Application Support/calctl/calctl.app" 2>&1 | grep CDHash=
   codesign -d -r- "$HOME/Library/Application Support/calctl/calctl.app"
   ```
2. Make a real, harmless source change (for example the `about` text in `src/main.rs`; touching a file is not enough) and rebuild:
   ```sh
   cargo build --locked
   ```
3. Re-run install over SSH:
   ```sh
   ./target/debug/calctl daemon install
   ```
4. Confirm:
   - No new Calendar consent prompt appears on screen.
   - The command exits `0` immediately with `"calendar_access": "granted"`.
   - `codesign -dvvv` shows a different CDHash (the binary really changed).
   - `codesign -d -r-` shows the same `identifier "io.github.giovacalle.calctl" and certificate leaf = H"<sha1>"`.
   - `./target/debug/calctl daemon status` reports `"calendar_access": "granted"`.
   - `./target/debug/calctl calendars` exits `0` and returns the real calendars.

## 4. Idle exit and socket re-activation

1. Wait ~65 seconds without invoking `calctl`.
2. Confirm no daemon process is running:
   ```sh
   pgrep -f 'calctl daemon agent'
   ```
3. Run `./target/debug/calctl ping` and confirm launchd activates the daemon on demand and returns exit `0`.

## 5. Optional peer-UID rejection check

Sockets are created with mode `0600` (`SockPathMode = 384`), which blocks other local users at the filesystem layer; the daemon also checks `getpeereid` on every accepted connection. If a second local macOS user account exists, verify it cannot connect to `~/Library/Application Support/calctl/read.sock`.

## 6. Uninstall

1. Run:
   ```sh
   ./target/debug/calctl daemon uninstall
   ```
   Confirm exit `0` and `{"uninstalled":true}`.
2. Re-run `./target/debug/calctl daemon uninstall` and confirm it is idempotent (exits `0`).
3. Confirm cleanup:
   - `calctl` is no longer listed in **System Settings > Privacy & Security > Calendars**.
   - `security list-keychains -d user` matches the exact pre-install list.
   - `launchctl print "gui/$(id -u)/io.github.giovacalle.calctl"` fails (agent unloaded).
   - `~/Library/LaunchAgents/io.github.giovacalle.calctl.plist` does not exist.
   - `~/Library/Application Support/calctl` does not exist.
