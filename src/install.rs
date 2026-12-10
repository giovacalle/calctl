use std::fs::{self, DirBuilder, OpenOptions, Permissions};
use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::client;
use crate::protocol::ErrorBody;

const BUNDLE_ID: &str = "io.github.giovacalle.calctl";
const CERT_CN: &str = "calctl local signing";
const OPENSSL_BIN: &str = "/usr/bin/openssl";
const LSREGISTER_BIN: &str = "/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister";
const USAGE_DESCRIPTION: &str =
    "calctl reads and updates your calendars on behalf of local and SSH commands.";

struct Paths {
    base_dir: PathBuf,
    bundle_dir: PathBuf,
    staging_dir: PathBuf,
    old_bundle_dir: PathBuf,
    read_sock: PathBuf,
    write_sock: PathBuf,
    keychain_path: PathBuf,
    keychain_pass_path: PathBuf,
    plist_path: PathBuf,
}

impl Paths {
    fn resolve() -> Result<Self, ErrorBody> {
        let base_dir = client::default_app_dir()?;
        let home = std::env::var_os("HOME").ok_or_else(|| {
            ErrorBody::new(
                "daemon_unavailable",
                "cannot resolve LaunchAgents directory: HOME is not set",
            )
        })?;
        let plist_path = PathBuf::from(home)
            .join("Library/LaunchAgents")
            .join(format!("{BUNDLE_ID}.plist"));

        Ok(Self {
            bundle_dir: base_dir.join("calctl.app"),
            staging_dir: base_dir.join("calctl.app.new"),
            old_bundle_dir: base_dir.join("calctl.app.old"),
            read_sock: base_dir.join("read.sock"),
            write_sock: base_dir.join("write.sock"),
            keychain_path: base_dir.join("signing.keychain-db"),
            keychain_pass_path: base_dir.join("signing.keychain.pass"),
            base_dir,
            plist_path,
        })
    }
}

struct SearchListGuard {
    original: Vec<String>,
    active: bool,
}

impl SearchListGuard {
    fn new(original: Vec<String>) -> Self {
        Self {
            original,
            active: true,
        }
    }

    fn restore(&mut self) -> Result<(), ErrorBody> {
        set_keychain_search_list(&self.original)?;
        self.active = false;
        Ok(())
    }

    fn arm(&mut self) {
        self.active = true;
    }
}

impl Drop for SearchListGuard {
    fn drop(&mut self) {
        if self.active {
            let _ = set_keychain_search_list(&self.original);
        }
    }
}

struct TempDirGuard {
    path: PathBuf,
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn current_uid() -> u32 {
    unsafe { libc::geteuid() }
}

fn launchd_domain() -> String {
    format!("gui/{}", current_uid())
}

fn launchd_service() -> String {
    format!("{}/{BUNDLE_ID}", launchd_domain())
}

fn run_step(step: &str, mut cmd: Command) -> Result<String, ErrorBody> {
    let output = cmd.output().map_err(|e| {
        ErrorBody::new(
            "daemon_unavailable",
            format!("{step}: failed to spawn command: {e}"),
        )
    })?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let detail = if stderr.is_empty() {
            format!("exited with status {}", output.status)
        } else {
            stderr
        };
        return Err(ErrorBody::new(
            "daemon_unavailable",
            format!("{step} failed: {detail}"),
        ));
    }

    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn parse_keychain_list(stdout: &str) -> Vec<String> {
    stdout
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(|line| line.trim_matches('"').to_string())
        .collect()
}

fn strip_keychain(list: Vec<String>, target: &Path) -> Vec<String> {
    let target_str = target.to_string_lossy();
    let target_canon = fs::canonicalize(target).ok();
    list.into_iter()
        .filter(|entry| {
            if entry == target_str.as_ref() {
                return false;
            }
            if let (Some(tc), Ok(ec)) = (&target_canon, fs::canonicalize(entry))
                && ec == *tc
            {
                return false;
            }
            true
        })
        .collect()
}

fn get_keychain_search_list() -> Result<Vec<String>, ErrorBody> {
    let mut cmd = Command::new("security");
    cmd.args(["list-keychains", "-d", "user"]);
    let out = run_step("security list-keychains", cmd)?;
    Ok(parse_keychain_list(&out))
}

fn set_keychain_search_list(list: &[String]) -> Result<(), ErrorBody> {
    let mut cmd = Command::new("security");
    cmd.args(["list-keychains", "-d", "user", "-s"]);
    for entry in list {
        cmd.arg(entry);
    }
    run_step("security list-keychains -s", cmd)?;
    Ok(())
}

fn remove_keychain_from_search_list(target: &Path) {
    if let Ok(current) = get_keychain_search_list() {
        let cleaned = strip_keychain(current.clone(), target);
        if cleaned.len() != current.len() {
            let _ = set_keychain_search_list(&cleaned);
        }
    }
}

fn generate_random_hex_password() -> Result<String, ErrorBody> {
    let mut file = fs::File::open("/dev/urandom").map_err(|e| {
        ErrorBody::new(
            "daemon_unavailable",
            format!("failed to open /dev/urandom: {e}"),
        )
    })?;
    let mut bytes = [0u8; 32];
    file.read_exact(&mut bytes).map_err(|e| {
        ErrorBody::new(
            "daemon_unavailable",
            format!("failed to read random bytes for keychain password: {e}"),
        )
    })?;
    let mut hex = String::with_capacity(64);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(hex, "{b:02x}");
    }
    Ok(hex)
}

fn write_secret_file(path: &Path, content: &str) -> Result<(), ErrorBody> {
    let mut file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .mode(0o600)
        .open(path)
        .map_err(|e| {
            ErrorBody::new(
                "daemon_unavailable",
                format!("failed to create {}: {e}", path.display()),
            )
        })?;
    file.write_all(content.as_bytes()).map_err(|e| {
        ErrorBody::new(
            "daemon_unavailable",
            format!("failed to write {}: {e}", path.display()),
        )
    })?;
    fs::set_permissions(path, Permissions::from_mode(0o600)).map_err(|e| {
        ErrorBody::new(
            "daemon_unavailable",
            format!("failed to chmod {}: {e}", path.display()),
        )
    })?;
    Ok(())
}

fn ensure_signing_keychain(
    paths: &Paths,
    guard: &mut SearchListGuard,
) -> Result<String, ErrorBody> {
    if paths.keychain_path.exists() && paths.keychain_pass_path.exists() {
        let pass = fs::read_to_string(&paths.keychain_pass_path).map_err(|e| {
            ErrorBody::new(
                "daemon_unavailable",
                format!(
                    "failed to read signing keychain password {}: {e}",
                    paths.keychain_pass_path.display()
                ),
            )
        })?;
        return Ok(pass.trim().to_string());
    }

    // Clean up any half-created state before creating a fresh keychain.
    if paths.keychain_path.exists() {
        let _ = Command::new("security")
            .arg("delete-keychain")
            .arg(&paths.keychain_path)
            .output();
    }
    let _ = fs::remove_file(&paths.keychain_pass_path);

    let pass = generate_random_hex_password()?;
    write_secret_file(&paths.keychain_pass_path, &pass)?;

    let cert_tmp_path = paths
        .base_dir
        .join(format!(".cert-tmp-{}", std::process::id()));
    if cert_tmp_path.exists() {
        let _ = fs::remove_dir_all(&cert_tmp_path);
    }
    DirBuilder::new()
        .mode(0o700)
        .create(&cert_tmp_path)
        .map_err(|e| {
            ErrorBody::new(
                "daemon_unavailable",
                format!(
                    "failed to create temp certificate dir {}: {e}",
                    cert_tmp_path.display()
                ),
            )
        })?;
    let _tmp_guard = TempDirGuard {
        path: cert_tmp_path.clone(),
    };

    let cnf_path = cert_tmp_path.join("openssl.cnf");
    let key_path = cert_tmp_path.join("key.pem");
    let cert_path = cert_tmp_path.join("cert.pem");
    let p12_path = cert_tmp_path.join("cert.p12");

    let openssl_cnf = format!(
        "[req]\n\
         distinguished_name = dn\n\
         x509_extensions = v3_codesign\n\
         prompt = no\n\
         \n\
         [dn]\n\
         CN = {CERT_CN}\n\
         \n\
         [v3_codesign]\n\
         basicConstraints = critical, CA:FALSE\n\
         keyUsage = critical, digitalSignature\n\
         extendedKeyUsage = critical, codeSigning\n"
    );
    fs::write(&cnf_path, openssl_cnf).map_err(|e| {
        ErrorBody::new(
            "daemon_unavailable",
            format!("failed to write openssl config: {e}"),
        )
    })?;

    let mut req_cmd = Command::new(OPENSSL_BIN);
    req_cmd
        .args([
            "req",
            "-x509",
            "-newkey",
            "rsa:2048",
            "-nodes",
            "-days",
            "3650",
            "-extensions",
            "v3_codesign",
            "-config",
        ])
        .arg(&cnf_path)
        .arg("-keyout")
        .arg(&key_path)
        .arg("-out")
        .arg(&cert_path);
    run_step("openssl req", req_cmd)?;

    let mut p12_cmd = Command::new(OPENSSL_BIN);
    p12_cmd
        .args(["pkcs12", "-export", "-inkey"])
        .arg(&key_path)
        .arg("-in")
        .arg(&cert_path)
        .arg("-out")
        .arg(&p12_path)
        .arg("-passout")
        .arg(format!("file:{}", paths.keychain_pass_path.display()));
    run_step("openssl pkcs12", p12_cmd)?;

    // `security create-keychain` modifies the user search list; arm the guard
    // and restore immediately after creation and import complete.
    guard.arm();

    let mut create_cmd = Command::new("security");
    create_cmd
        .args(["create-keychain", "-p", &pass])
        .arg(&paths.keychain_path);
    run_step("security create-keychain", create_cmd)?;

    let mut settings_cmd = Command::new("security");
    settings_cmd
        .arg("set-keychain-settings")
        .arg(&paths.keychain_path);
    run_step("security set-keychain-settings", settings_cmd)?;

    let mut unlock_cmd = Command::new("security");
    unlock_cmd
        .args(["unlock-keychain", "-p", &pass])
        .arg(&paths.keychain_path);
    run_step("security unlock-keychain", unlock_cmd)?;

    let mut import_cmd = Command::new("security");
    import_cmd
        .arg("import")
        .arg(&p12_path)
        .arg("-k")
        .arg(&paths.keychain_path)
        .args(["-P", &pass, "-T", "/usr/bin/codesign"]);
    run_step("security import", import_cmd)?;

    guard.restore()?;
    Ok(pass)
}

fn parse_cert_sha1(stdout: &str) -> Option<String> {
    for line in stdout.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("SHA-1 hash:") {
            let hash = rest.trim();
            if hash.len() == 40 && hash.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Some(hash.to_ascii_uppercase());
            }
        }
    }
    None
}

fn find_cert_sha1(keychain_path: &Path) -> Result<String, ErrorBody> {
    let mut cmd = Command::new("security");
    cmd.args(["find-certificate", "-c", CERT_CN, "-Z"])
        .arg(keychain_path);
    let out = run_step("security find-certificate", cmd)?;
    parse_cert_sha1(&out).ok_or_else(|| {
        ErrorBody::new(
            "daemon_unavailable",
            format!("security find-certificate did not return a valid SHA-1 hash for {CERT_CN:?}"),
        )
    })
}

fn xml_escape(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            other => out.push(other),
        }
    }
    out
}

fn render_info_plist(version: &str) -> String {
    let ver = xml_escape(version);
    let desc = xml_escape(USAGE_DESCRIPTION);
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleIdentifier</key>
    <string>{BUNDLE_ID}</string>
    <key>CFBundleName</key>
    <string>calctl</string>
    <key>CFBundleExecutable</key>
    <string>calctl</string>
    <key>CFBundlePackageType</key>
    <string>APPL</string>
    <key>CFBundleShortVersionString</key>
    <string>{ver}</string>
    <key>CFBundleVersion</key>
    <string>{ver}</string>
    <key>LSUIElement</key>
    <true/>
    <key>NSCalendarsFullAccessUsageDescription</key>
    <string>{desc}</string>
</dict>
</plist>
"#
    )
}

fn render_launchd_plist(executable: &Path, read_sock: &Path, write_sock: &Path) -> String {
    let exe = xml_escape(&executable.to_string_lossy());
    let read = xml_escape(&read_sock.to_string_lossy());
    let write = xml_escape(&write_sock.to_string_lossy());
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{BUNDLE_ID}</string>
    <key>Program</key>
    <string>{exe}</string>
    <key>ProgramArguments</key>
    <array>
        <string>{exe}</string>
        <string>daemon</string>
        <string>agent</string>
    </array>
    <key>LimitLoadToSessionType</key>
    <string>Aqua</string>
    <key>AssociatedBundleIdentifiers</key>
    <array>
        <string>{BUNDLE_ID}</string>
    </array>
    <key>RunAtLoad</key>
    <false/>
    <key>StandardErrorPath</key>
    <string>/dev/null</string>
    <key>Sockets</key>
    <dict>
        <key>read</key>
        <dict>
            <key>SockPathName</key>
            <string>{read}</string>
            <key>SockPathMode</key>
            <integer>384</integer>
        </dict>
        <key>write</key>
        <dict>
            <key>SockPathName</key>
            <string>{write}</string>
            <key>SockPathMode</key>
            <integer>384</integer>
        </dict>
    </dict>
</dict>
</plist>
"#
    )
}

fn stage_bundle(paths: &Paths) -> Result<(), ErrorBody> {
    if paths.staging_dir.exists() {
        fs::remove_dir_all(&paths.staging_dir).map_err(|e| {
            ErrorBody::new(
                "daemon_unavailable",
                format!(
                    "failed to remove stale staging bundle {}: {e}",
                    paths.staging_dir.display()
                ),
            )
        })?;
    }

    let macos_dir = paths.staging_dir.join("Contents/MacOS");
    fs::create_dir_all(&macos_dir).map_err(|e| {
        ErrorBody::new(
            "daemon_unavailable",
            format!("failed to create {}: {e}", macos_dir.display()),
        )
    })?;

    let info_plist = render_info_plist(env!("CARGO_PKG_VERSION"));
    let info_path = paths.staging_dir.join("Contents/Info.plist");
    fs::write(&info_path, info_plist).map_err(|e| {
        ErrorBody::new(
            "daemon_unavailable",
            format!("failed to write {}: {e}", info_path.display()),
        )
    })?;

    let current_exe = std::env::current_exe().map_err(|e| {
        ErrorBody::new(
            "daemon_unavailable",
            format!("failed to determine current executable path: {e}"),
        )
    })?;
    let dest_exe = macos_dir.join("calctl");
    fs::copy(&current_exe, &dest_exe).map_err(|e| {
        ErrorBody::new(
            "daemon_unavailable",
            format!(
                "failed to copy {} to {}: {e}",
                current_exe.display(),
                dest_exe.display()
            ),
        )
    })?;
    fs::set_permissions(&dest_exe, Permissions::from_mode(0o755)).map_err(|e| {
        ErrorBody::new(
            "daemon_unavailable",
            format!("failed to chmod {}: {e}", dest_exe.display()),
        )
    })?;

    Ok(())
}

fn sign_staged_bundle(
    paths: &Paths,
    pass: &str,
    sha1: &str,
    original_list: &[String],
    guard: &mut SearchListGuard,
) -> Result<(), ErrorBody> {
    // Keep the modified keychain search-list window limited to the codesign steps.
    let mut with_signing = original_list.to_vec();
    with_signing.push(paths.keychain_path.to_string_lossy().into_owned());

    guard.arm();
    set_keychain_search_list(&with_signing)?;

    let mut unlock_cmd = Command::new("security");
    unlock_cmd
        .args(["unlock-keychain", "-p", pass])
        .arg(&paths.keychain_path);
    run_step("security unlock-keychain", unlock_cmd)?;

    let mut part_cmd = Command::new("security");
    part_cmd
        .args([
            "set-key-partition-list",
            "-S",
            "apple-tool:,apple:,codesign:",
            "-s",
            "-k",
            pass,
        ])
        .arg(&paths.keychain_path);
    run_step("security set-key-partition-list", part_cmd)?;

    let mut sign_cmd = Command::new("codesign");
    sign_cmd
        .args(["--force", "--sign", sha1, "--keychain"])
        .arg(&paths.keychain_path)
        .arg(&paths.staging_dir);
    run_step("codesign", sign_cmd)?;

    guard.restore()?;
    Ok(())
}

fn swap_bundle(paths: &Paths) -> Result<(), ErrorBody> {
    if paths.old_bundle_dir.exists() {
        let _ = fs::remove_dir_all(&paths.old_bundle_dir);
    }

    let had_existing = paths.bundle_dir.exists();
    if had_existing {
        fs::rename(&paths.bundle_dir, &paths.old_bundle_dir).map_err(|e| {
            ErrorBody::new(
                "daemon_unavailable",
                format!(
                    "failed to move existing bundle {} aside: {e}",
                    paths.bundle_dir.display()
                ),
            )
        })?;
    }

    if let Err(e) = fs::rename(&paths.staging_dir, &paths.bundle_dir) {
        if had_existing {
            let _ = fs::rename(&paths.old_bundle_dir, &paths.bundle_dir);
        }
        return Err(ErrorBody::new(
            "daemon_unavailable",
            format!(
                "failed to move staged bundle {} into place: {e}",
                paths.staging_dir.display()
            ),
        ));
    }

    if paths.old_bundle_dir.exists() {
        let _ = fs::remove_dir_all(&paths.old_bundle_dir);
    }

    Ok(())
}

fn is_agent_loaded() -> bool {
    Command::new("launchctl")
        .args(["print", &launchd_service()])
        .output()
        .is_ok_and(|o| o.status.success())
}

fn load_or_upgrade_agent(paths: &Paths, plist_changed: bool) -> Result<(), ErrorBody> {
    let domain = launchd_domain();
    let service = launchd_service();
    let loaded = is_agent_loaded();

    if loaded && !plist_changed {
        let mut kickstart = Command::new("launchctl");
        kickstart.args(["kickstart", "-k", &service]);
        run_step("launchctl kickstart", kickstart)?;
        return Ok(());
    }

    if loaded && plist_changed {
        let _ = Command::new("launchctl")
            .args(["bootout", &service])
            .output();
        thread::sleep(Duration::from_millis(200));
    }

    let mut bootstrap = Command::new("launchctl");
    bootstrap
        .args(["bootstrap", &domain])
        .arg(&paths.plist_path);
    if let Err(first_err) = run_step("launchctl bootstrap", bootstrap) {
        // Retry once after a short pause in case a prior bootout is still settling.
        thread::sleep(Duration::from_millis(300));
        let mut retry = Command::new("launchctl");
        retry.args(["bootstrap", &domain]).arg(&paths.plist_path);
        run_step("launchctl bootstrap", retry).map_err(|_| first_err)?;
    }

    Ok(())
}

pub fn install(wait_secs: u64) -> Result<Value, ErrorBody> {
    let paths = Paths::resolve()?;

    if !paths.base_dir.exists() {
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&paths.base_dir)
            .map_err(|e| {
                ErrorBody::new(
                    "daemon_unavailable",
                    format!(
                        "failed to create application directory {}: {e}",
                        paths.base_dir.display()
                    ),
                )
            })?;
    }

    // Record the user keychain search list before creating or modifying any
    // keychain, stripping our own signing keychain in case a prior run died
    // before restoring it.
    let original_list = strip_keychain(get_keychain_search_list()?, &paths.keychain_path);
    let mut guard = SearchListGuard::new(original_list.clone());

    let pass = ensure_signing_keychain(&paths, &mut guard)?;
    let sha1 = find_cert_sha1(&paths.keychain_path)?;

    stage_bundle(&paths)?;
    sign_staged_bundle(&paths, &pass, &sha1, &original_list, &mut guard)?;
    drop(guard);

    swap_bundle(&paths)?;

    let mut lsreg = Command::new(LSREGISTER_BIN);
    lsreg.arg("-f").arg(&paths.bundle_dir);
    run_step("lsregister -f", lsreg)?;

    if let Some(plist_parent) = paths.plist_path.parent()
        && !plist_parent.exists()
    {
        fs::create_dir_all(plist_parent).map_err(|e| {
            ErrorBody::new(
                "daemon_unavailable",
                format!(
                    "failed to create LaunchAgents directory {}: {e}",
                    plist_parent.display()
                ),
            )
        })?;
    }

    let bundle_exe = paths.bundle_dir.join("Contents/MacOS/calctl");
    let new_plist = render_launchd_plist(&bundle_exe, &paths.read_sock, &paths.write_sock);
    let existing_plist = fs::read_to_string(&paths.plist_path).ok();
    let plist_changed = existing_plist.as_deref() != Some(new_plist.as_str());

    fs::write(&paths.plist_path, &new_plist).map_err(|e| {
        ErrorBody::new(
            "daemon_unavailable",
            format!(
                "failed to write LaunchAgent plist {}: {e}",
                paths.plist_path.display()
            ),
        )
    })?;

    load_or_upgrade_agent(&paths, plist_changed)?;

    // Ping the installed socket until Calendar access is resolved or --wait expires.
    let deadline = Instant::now() + Duration::from_secs(wait_secs);
    let mut last_access: Option<String> = None;
    let mut last_ping_err: Option<ErrorBody> = None;

    loop {
        match client::send_read_at(&paths.read_sock, "ping", json!({})) {
            Ok(val) => {
                let access = val
                    .get("calendar_access")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown")
                    .to_string();
                let version = val
                    .get("daemon")
                    .and_then(Value::as_str)
                    .map(ToString::to_string);

                if access == "granted" {
                    return Ok(json!({
                        "agent_loaded": true,
                        "calendar_access": access,
                        "daemon_version": version,
                    }));
                }

                last_access = Some(access.clone());
                if access != "not_determined" {
                    break;
                }
            }
            Err(err) => {
                last_ping_err = Some(err);
            }
        }

        let now = Instant::now();
        if now >= deadline {
            break;
        }
        let sleep_for = (deadline - now).min(Duration::from_secs(1));
        thread::sleep(sleep_for);
    }

    if let Some(access) = last_access {
        return Err(ErrorBody::new(
            "permission_denied",
            format!(
                "Daemon is installed and loaded, but Calendar full access is {access}. Click Allow on the Calendar prompt on the Mac's screen, or enable calctl in System Settings > Privacy & Security > Calendars, then verify with `calctl daemon status`."
            ),
        ));
    }

    Err(last_ping_err.unwrap_or_else(|| {
        ErrorBody::new(
            "daemon_unavailable",
            "Daemon was loaded but did not respond to ping on read.sock",
        )
    }))
}

pub fn status() -> Result<Value, ErrorBody> {
    let paths = Paths::resolve()?;
    let loaded = is_agent_loaded();

    if !loaded {
        return Ok(json!({
            "agent_loaded": false,
            "calendar_access": "unknown",
            "writes_enabled": Value::Null,
            "daemon_version": Value::Null,
        }));
    }

    match client::send_read_at(&paths.read_sock, "ping", json!({})) {
        Ok(val) => {
            let access = val
                .get("calendar_access")
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            let version = val.get("daemon").and_then(Value::as_str);
            let writes = val.get("writes_enabled").and_then(Value::as_bool);
            Ok(json!({
                "agent_loaded": true,
                "calendar_access": access,
                "writes_enabled": writes,
                "daemon_version": version,
            }))
        }
        Err(_) => Ok(json!({
            "agent_loaded": true,
            "calendar_access": "unknown",
            "writes_enabled": Value::Null,
            "daemon_version": Value::Null,
        })),
    }
}

pub fn uninstall() -> Result<Value, ErrorBody> {
    let paths = Paths::resolve()?;

    let _ = Command::new("launchctl")
        .args(["bootout", &launchd_service()])
        .output();

    let _ = Command::new("tccutil")
        .args(["reset", "Calendar", BUNDLE_ID])
        .output();

    if paths.bundle_dir.exists() {
        let _ = Command::new(LSREGISTER_BIN)
            .arg("-u")
            .arg(&paths.bundle_dir)
            .output();
    }

    remove_keychain_from_search_list(&paths.keychain_path);

    if paths.keychain_path.exists() {
        let _ = Command::new("security")
            .arg("delete-keychain")
            .arg(&paths.keychain_path)
            .output();
    }

    // Re-strip after delete-keychain in case security failed or left the entry.
    remove_keychain_from_search_list(&paths.keychain_path);

    if let Err(e) = fs::remove_file(&paths.plist_path)
        && e.kind() != std::io::ErrorKind::NotFound
    {
        return Err(ErrorBody::new(
            "daemon_unavailable",
            format!(
                "failed to remove LaunchAgent plist {}: {e}",
                paths.plist_path.display()
            ),
        ));
    }

    if let Err(e) = fs::remove_dir_all(&paths.base_dir)
        && e.kind() != std::io::ErrorKind::NotFound
    {
        return Err(ErrorBody::new(
            "daemon_unavailable",
            format!(
                "failed to remove application directory {}: {e}",
                paths.base_dir.display()
            ),
        ));
    }

    Ok(json!({ "uninstalled": true }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_keychain_list_extracts_quoted_paths() {
        let raw = "    \"/Users/example/Library/Keychains/login.keychain-db\"\n    \"/Users/example/Library/Keychains/extra.keychain-db\"\n";
        let list = parse_keychain_list(raw);
        assert_eq!(
            list,
            vec![
                "/Users/example/Library/Keychains/login.keychain-db",
                "/Users/example/Library/Keychains/extra.keychain-db",
            ]
        );
    }

    #[test]
    fn strip_keychain_removes_signing_keychain_only() {
        let target =
            Path::new("/Users/example/Library/Application Support/calctl/signing.keychain-db");
        let list = vec![
            "/Users/example/Library/Keychains/login.keychain-db".to_string(),
            target.to_string_lossy().into_owned(),
            "/Users/example/Library/Keychains/extra.keychain-db".to_string(),
        ];
        assert_eq!(
            strip_keychain(list, target),
            vec![
                "/Users/example/Library/Keychains/login.keychain-db",
                "/Users/example/Library/Keychains/extra.keychain-db",
            ]
        );
    }

    #[test]
    fn parse_cert_sha1_reads_security_output() {
        let out = "SHA-256 hash: 0123456789ABCDEF\nSHA-1 hash: 0123456789abcdef0123456789abcdef01234567\nkeychain: \"test\"\n";
        assert_eq!(
            parse_cert_sha1(out),
            Some("0123456789ABCDEF0123456789ABCDEF01234567".to_string())
        );
    }

    #[test]
    fn xml_escape_handles_special_chars() {
        assert_eq!(
            xml_escape(r#"/tmp/a&b/<c>"d"'e'"#),
            "/tmp/a&amp;b/&lt;c&gt;&quot;d&quot;&apos;e&apos;"
        );
    }

    #[test]
    fn render_launchd_plist_contains_required_keys() {
        let plist = render_launchd_plist(
            Path::new(
                "/Users/u/Library/Application Support/calctl/calctl.app/Contents/MacOS/calctl",
            ),
            Path::new("/Users/u/Library/Application Support/calctl/read.sock"),
            Path::new("/Users/u/Library/Application Support/calctl/write.sock"),
        );
        assert!(plist.contains("<string>io.github.giovacalle.calctl</string>"));
        assert!(plist.contains("<key>LimitLoadToSessionType</key>"));
        assert!(plist.contains("<string>Aqua</string>"));
        assert!(plist.contains("<key>AssociatedBundleIdentifiers</key>"));
        assert!(plist.contains("<key>RunAtLoad</key>\n    <false/>"));
        assert!(plist.contains("<integer>384</integer>"));
        assert!(plist.contains("<key>StandardErrorPath</key>\n    <string>/dev/null</string>"));
    }
}
