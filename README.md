# calctl

A fast command-line tool for Apple Calendar, built for scripts and AI agents.

`calctl` reads and writes the calendars of a Mac through EventKit, so it sees every account Calendar.app syncs. A small daemon on the Mac holds the Calendar permission and answers on a local socket; the `calctl` client talks to it locally or over SSH from any other machine, Linux included. Output is JSON by default.

> Status: in design. See the open issues for the specification and the planned work.

## License

Licensed under either of

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE))
- MIT license ([LICENSE-MIT](LICENSE-MIT))

at your option.
