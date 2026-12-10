# Recurring events

## Ids

- `series_id` identifies the whole series. In `events` output, every occurrence of a recurring event has its own `id`: `<series_id>@<UTC timestamp>`, for example `A1:B2@2026-03-10T14:00:00Z`. A `series_id` can itself contain `@` (invitation UIDs); only a trailing `@<UTC timestamp>` marks an occurrence.
- The timestamp after `@` is the occurrence's **original** start. An occurrence moved with `--span this` keeps its id, so the suffix no longer matches its `start`. Copy ids from fresh `events` or `get` output; never build them from a `start` value.
- A bare `series_id` with `--span this` targets the first occurrence. If that occurrence was deleted or detached, the command fails with `invalid_input` ("ambiguous bare series id"); use an occurrence id instead, and confirm which one with the user. `delete` with a bare `series_id` and `--span this` reports the deleted occurrence id.
- `add --repeat` returns the first occurrence, whose `id` already carries the `@` suffix.

## `--span`

`update` and `delete` take `--span`, defaulting to `this`:

| Span | Affects |
| --- | --- |
| `this` | Only the targeted occurrence. |
| `future` | The targeted occurrence and every later one; earlier ones are untouched. |
| `all` | The whole series the targeted id belongs to, past occurrences included. |

Pick the narrowest span that matches the user's words: "this Tuesday's standup" is `this`, "from now on" is `future`, "the standup, every week" is `all`. When the words do not settle it, ask. The confirmation names the span in plain words ("only the March 10 occurrence", "March 10 and every later one", "every occurrence, past ones too").

`update --span future` on a later occurrence **splits the series**: the targeted occurrence and everything after it become a new series with a new `series_id` and new ids, and the original series now ends before the split. Targeted at the first occurrence, it rewrites the whole series instead, which can drop earlier one-off edits to single occurrences and bring back occurrences deleted one at a time. Say this in the confirmation. After any `future` update, re-read with `events` before a further change; a later `--span all` on either part reaches only that part.

On a non-recurring event `--span` has no effect.

## Creating and changing the rule

`--repeat` takes an RRULE without the `RRULE:` prefix. Supported parts:

- `FREQ`: `DAILY`, `WEEKLY`, `MONTHLY`, `YEARLY` (required)
- `INTERVAL`: integer ≥ 1
- `COUNT`: integer ≥ 1, or `UNTIL`: `YYYYMMDD` or `YYYYMMDDTHHMMSSZ` (not both)
- `BYDAY`: plain `MO`…`SU`, comma-separated (no numeric prefixes like `1MO`)
- `BYMONTHDAY`: `1`…`31` or `-31`…`-1`

Examples: every Tuesday and Thursday until June 30: `FREQ=WEEKLY;BYDAY=TU,TH;UNTIL=20260630`; every other month on the 15th, six times: `FREQ=MONTHLY;INTERVAL=2;BYMONTHDAY=15;COUNT=6`. Anything outside this subset fails with `invalid_input`; tell the user which part cannot be expressed.

Changing the rule of an existing series with `update --repeat` needs `--span future` or `--span all`; with `this` it fails with `invalid_input`. `update --no-repeat` turns a series back into a single event and is accepted only with `--span all`.
