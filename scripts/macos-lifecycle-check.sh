#!/bin/sh
set -eu

if [ "$#" -ne 1 ]; then
    echo "usage: $0 <path-to-calctl-binary>" >&2
    exit 2
fi

BIN="$1"
if [ ! -x "$BIN" ]; then
    echo "error: binary is not executable: $BIN" >&2
    exit 1
fi

BUNDLE_ID="io.github.giovacalle.calctl"
BASE_DIR="$HOME/Library/Application Support/calctl"
PLIST="$HOME/Library/LaunchAgents/$BUNDLE_ID.plist"
BUNDLE="$BASE_DIR/calctl.app"
READ_SOCK="$BASE_DIR/read.sock"
WRITE_SOCK="$BASE_DIR/write.sock"
LOG_FILE="$BASE_DIR/daemon.log"
UID_NUM="$(id -u)"

if [ -e "$PLIST" ] || [ -e "$BASE_DIR" ]; then
    echo "refusing to run: existing installation found ($PLIST or $BASE_DIR)" >&2
    exit 1
fi

run_with_timeout() {
    secs="$1"
    shift
    perl -e 'alarm shift; exec @ARGV or exit 127' "$secs" "$@"
}

TMP_DIR="$(mktemp -d)"
ORIG_KEYCHAINS="$(security list-keychains -d user)"

cleanup() {
    run_with_timeout 30 "$BIN" daemon uninstall >/dev/null 2>&1 || true
    rm -rf "$TMP_DIR"
}
trap cleanup EXIT INT TERM

EXPECTED_VERSION="$(run_with_timeout 10 "$BIN" --version | awk '{print $2}')"
if [ -z "$EXPECTED_VERSION" ]; then
    echo "FAIL: could not determine calctl version" >&2
    exit 1
fi

# 1. First install without consent must exit 11 (permission_denied).
set +e
run_with_timeout 60 "$BIN" daemon install --wait 5 >"$TMP_DIR/install1.out" 2>"$TMP_DIR/install1.err"
INSTALL1_RC=$?
set -e
if [ "$INSTALL1_RC" -ne 11 ]; then
    echo "FAIL: expected first install exit 11, got $INSTALL1_RC" >&2
    echo "stdout: $(cat "$TMP_DIR/install1.out")" >&2
    echo "stderr: $(cat "$TMP_DIR/install1.err")" >&2
    exit 1
fi
if ! grep -q '"code":"permission_denied"' "$TMP_DIR/install1.err"; then
    echo "FAIL: first install stderr missing permission_denied: $(cat "$TMP_DIR/install1.err")" >&2
    exit 1
fi

# 2. daemon status must exit 0 with agent_loaded=true and matching daemon_version.
run_with_timeout 15 "$BIN" daemon status >"$TMP_DIR/status.out" 2>"$TMP_DIR/status.err"
perl -MJSON::PP -e '
    my ($file, $expected_ver) = @ARGV;
    open my $fh, "<", $file or die "open $file: $!";
    local $/;
    my $data = decode_json(<$fh>);
    die "agent_loaded is not true\n" unless $data->{agent_loaded};
    die "daemon_version mismatch: got " . ($data->{daemon_version} // "null") . ", expected $expected_ver\n"
        unless defined $data->{daemon_version} && $data->{daemon_version} eq $expected_ver;
    die "calendar_access missing\n" unless defined $data->{calendar_access} && length($data->{calendar_access}) > 0;
    die "writes_enabled is not a boolean\n" unless JSON::PP::is_bool($data->{writes_enabled});
' "$TMP_DIR/status.out" "$EXPECTED_VERSION"

# 3. calendars without consent must exit 11 with permission_denied.
set +e
run_with_timeout 15 "$BIN" calendars >"$TMP_DIR/cal.out" 2>"$TMP_DIR/cal.err"
CAL_RC=$?
set -e
if [ "$CAL_RC" -ne 11 ]; then
    echo "FAIL: expected calendars exit 11, got $CAL_RC" >&2
    echo "stdout: $(cat "$TMP_DIR/cal.out")" >&2
    echo "stderr: $(cat "$TMP_DIR/cal.err")" >&2
    exit 1
fi
if ! grep -q '"code":"permission_denied"' "$TMP_DIR/cal.err"; then
    echo "FAIL: calendars stderr missing permission_denied: $(cat "$TMP_DIR/cal.err")" >&2
    exit 1
fi

# 4. Both sockets must be mode 600.
for sock in "$READ_SOCK" "$WRITE_SOCK"; do
    if [ ! -S "$sock" ]; then
        echo "FAIL: missing socket $sock" >&2
        exit 1
    fi
    MODE="$(stat -f %Lp "$sock")"
    if [ "$MODE" != "600" ]; then
        echo "FAIL: expected mode 600 on $sock, got $MODE" >&2
        exit 1
    fi
done

# 5. Record designated requirement and leaf hash, reinstall, and verify unchanged.
REQ1="$(codesign -d -r- "$BUNDLE" 2>&1)"
LEAF1="$(printf '%s\n' "$REQ1" | perl -ne 'print "$1\n" if /identifier "io\.github\.giovacalle\.calctl" and certificate leaf = H"([0-9a-fA-F]{40})"/')"
if [ -z "$LEAF1" ]; then
    echo "FAIL: unexpected codesign designated requirement after first install:" >&2
    printf '%s\n' "$REQ1" >&2
    exit 1
fi

set +e
run_with_timeout 60 "$BIN" daemon install --wait 5 >"$TMP_DIR/install2.out" 2>"$TMP_DIR/install2.err"
INSTALL2_RC=$?
set -e
if [ "$INSTALL2_RC" -ne 11 ]; then
    echo "FAIL: expected second install exit 11, got $INSTALL2_RC" >&2
    echo "stdout: $(cat "$TMP_DIR/install2.out")" >&2
    echo "stderr: $(cat "$TMP_DIR/install2.err")" >&2
    exit 1
fi

REQ2="$(codesign -d -r- "$BUNDLE" 2>&1)"
LEAF2="$(printf '%s\n' "$REQ2" | perl -ne 'print "$1\n" if /identifier "io\.github\.giovacalle\.calctl" and certificate leaf = H"([0-9a-fA-F]{40})"/')"
if [ "$LEAF1" != "$LEAF2" ]; then
    echo "FAIL: signing leaf changed across reinstall ($LEAF1 vs $LEAF2)" >&2
    exit 1
fi

# 6. daemon.log must exist, be mode 600, and contain only JSON lines with ts/op/ms/outcome.
if [ ! -s "$LOG_FILE" ]; then
    echo "FAIL: daemon.log missing or empty: $LOG_FILE" >&2
    exit 1
fi
LOG_MODE="$(stat -f %Lp "$LOG_FILE")"
if [ "$LOG_MODE" != "600" ]; then
    echo "FAIL: expected mode 600 on $LOG_FILE, got $LOG_MODE" >&2
    exit 1
fi
perl -MJSON::PP -e '
    my ($file) = @ARGV;
    open my $fh, "<", $file or die "open $file: $!";
    my $count = 0;
    my %allowed_ops = map { $_ => 1 } qw(ping calendars invalid connect);
    while (my $line = <$fh>) {
        chomp $line;
        next if $line eq "";
        my $obj = eval { decode_json($line) };
        die "non-JSON line in daemon.log: $line\n" if $@ || ref($obj) ne "HASH";
        my @keys = sort keys %$obj;
        die "unexpected keys in daemon.log: @keys ($line)\n"
            unless join(",", @keys) eq "ms,op,outcome,ts";
        die "unexpected op in daemon.log: $obj->{op}\n"
            unless $allowed_ops{$obj->{op}};
        $count++;
    }
    die "no log entries found in daemon.log\n" if $count == 0;
' "$LOG_FILE"

# 7. Uninstall twice (idempotent) and verify complete cleanup and unchanged keychain list.
run_with_timeout 30 "$BIN" daemon uninstall >"$TMP_DIR/uninstall1.out" 2>"$TMP_DIR/uninstall1.err"
if ! grep -q '"uninstalled":true' "$TMP_DIR/uninstall1.out"; then
    echo "FAIL: unexpected uninstall output: $(cat "$TMP_DIR/uninstall1.out")" >&2
    exit 1
fi
run_with_timeout 30 "$BIN" daemon uninstall >"$TMP_DIR/uninstall2.out" 2>"$TMP_DIR/uninstall2.err"

if [ -e "$PLIST" ]; then
    echo "FAIL: plist still exists after uninstall: $PLIST" >&2
    exit 1
fi
if launchctl print "gui/$UID_NUM/$BUNDLE_ID" >/dev/null 2>&1; then
    echo "FAIL: LaunchAgent still loaded after uninstall" >&2
    exit 1
fi
if [ -e "$BASE_DIR" ]; then
    echo "FAIL: base directory still exists after uninstall: $BASE_DIR" >&2
    exit 1
fi

AFTER_KEYCHAINS="$(security list-keychains -d user)"
if [ "$AFTER_KEYCHAINS" != "$ORIG_KEYCHAINS" ]; then
    echo "FAIL: user keychain search list changed" >&2
    echo "before:" >&2
    printf '%s\n' "$ORIG_KEYCHAINS" >&2
    echo "after:" >&2
    printf '%s\n' "$AFTER_KEYCHAINS" >&2
    exit 1
fi

echo "PASS: macOS daemon lifecycle check succeeded (leaf=$LEAF1, version=$EXPECTED_VERSION)"
