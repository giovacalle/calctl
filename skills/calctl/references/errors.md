# Errors

On failure `calctl` prints `{"error":{"code":"…","message":"…"}}` on stderr and exits with the code below. Branch on the exit code or `code`; use `message` only as detail to show the user.

| Exit | `code` | Meaning | What to do |
| --- | --- | --- | --- |
| 2 | `usage` | Unknown flag, missing argument, or flags that cannot go together. | Fix the command from the message or `calctl <command> --help`, then retry. |
| 10 | `daemon_unavailable` | The daemon's socket on the calendar host is missing or refusing. | Stop. Tell the user the calctl daemon on the Mac is not running or not installed; the Mac owner checks it with `calctl daemon status`. |
| 11 | `permission_denied` | calctl does not have full Calendar access on the Mac. | Stop. Tell the user to grant calctl full access in the Mac's System Settings → Privacy & Security → Calendars, or re-run `calctl daemon install` at the Mac. |
| 12 | `not_found` | Unknown event, occurrence or calendar. | Re-read with `events` or `calendars` to get a current id or title. Ids can change after a sync, so re-resolve rather than retrying the same id. |
| 13 | `writes_disabled` | Writes are turned off in the daemon's config. | Stop. Tell the user writes are disabled on the calendar host; reads still work. |
| 14 | `invalid_input` | Bad date, duration, RRULE, span, or field value; also a timed `add` without `--end` or `--duration`, and `--no-repeat` without `--span all`. | Fix the value named in the message, then retry once. If the user's request cannot be expressed, say which part. |
| 15 | `protocol_mismatch` | Client and daemon speak different protocol versions. | Stop. Tell the user to upgrade `calctl` so both sides match; `calctl version` shows both. |
| 16 | `calendar_error` | EventKit refused the operation; the message carries its reason. | Report the message. A read-only calendar or a change the account does not allow is the usual cause; do not retry unchanged. |
| 20 | `host_unreachable` | SSH to the calendar host failed. | Stop. Tell the user the Mac could not be reached (asleep, offline, or SSH misconfigured), as distinct from a daemon problem. |

A fix that only corrects syntax (a flag spelling, an ISO format) and leaves the approved effect unchanged needs no new confirmation. A fix that changes the effect (another event, calendar, time or span) does.
