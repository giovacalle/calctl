# Errors

On failure `calctl` prints `{"error":{"code":"…","message":"…"}}` on stderr and exits with the code below. Branch on the exit code or `code`; use `message` only as detail to show the user.

After a failed write, a retry is a new command. It may run on the original yes only when it differs from the approved command in syntax alone (a flag spelling, a date format) and targets the same id, calendar, times, span and values. Any other difference (another id, even for an event with the same title; a wider span; a different calendar or time) goes back to the user as a new confirmation showing the new command.

| Exit | `code` | Meaning | What to do |
| --- | --- | --- | --- |
| 2 | `usage` | Unknown flag, missing argument, or flags that cannot go together. | Fix the syntax from the message or `calctl <command> --help`, then retry under the rule above. |
| 10 | `daemon_unavailable` | The daemon's socket on the calendar host is missing or refusing. | Stop. Tell the user the calctl daemon on the Mac is not running or not installed; the Mac owner checks it with `calctl daemon status` on the Mac. |
| 11 | `permission_denied` | calctl does not have full Calendar access on the Mac. | Stop. Tell the user to grant calctl full access in the Mac's System Settings → Privacy & Security → Calendars, or re-run `calctl daemon install` at the Mac. |
| 12 | `not_found` | Unknown event, occurrence or calendar. | Re-read with `events` or `calendars`. Ids can change after a sync or a `--span future` split; a re-resolved id is a new target and needs a new confirmation. |
| 13 | `writes_disabled` | Writes are turned off in the daemon's config. | Stop. Tell the user writes are disabled on the calendar host; reads still work. |
| 14 | `invalid_input` | Bad date, duration, RRULE, span or field value; a timed `add` without `--end` or `--duration`; `--no-repeat` without `--span all`; `--repeat` with `--span this` on a recurring event; an ambiguous bare series id; a read-only calendar, as the `--calendar` target or as the calendar the event already sits in. | Read the message; take any replacement id from fresh `events` or `get` output, never from the message. A pure format fix retries under the rule above; anything that changes the effect (a wider span, an occurrence id, another calendar) goes back to the user. If the request cannot be expressed, say which part. |
| 15 | `protocol_mismatch` | Client and daemon speak different protocol versions. | Stop. Tell the user to install the same `calctl` version on every machine involved and re-run `calctl daemon install` on the Mac. |
| 16 | `calendar_error` | EventKit refused the operation; the message carries its reason. | Report the message and stop; retrying the same command gives the same refusal. |
| 20 | `host_unreachable` | SSH to the calendar host failed. | Stop. Tell the user the Mac could not be reached (asleep, offline, or SSH misconfigured), as distinct from a daemon problem. |
