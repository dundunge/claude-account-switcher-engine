//! macOS plumbing: the things that need the shell or LaunchServices. Its
//! counterpart is win.rs.

use super::{Output, run, secs, sq};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use tauri::{Runtime, WebviewWindow, image::Image};

pub const DEFAULT_HOTKEY: &str = "Alt+Command+C";
/// Which of a release's assets this build can install.
pub const ASSET_TAG: &str = "-mac-";

/// ~/Library/Application Support — where Claude keeps its default profile, where
/// CASE keeps its own data, and where the profiles it creates go.
pub fn app_data() -> PathBuf {
    dirs::data_dir().unwrap_or_default()
}

pub fn profile_root() -> PathBuf {
    app_data()
}

// ------------------------------------------------------------------ claude ---

const CLAUDE_APP: &str = "/Applications/Claude.app";

pub fn claude_installed() -> bool {
    Path::new(CLAUDE_APP).exists()
}

pub fn claude_hint() -> String {
    crate::locale::tr(
        "未在 /Applications 中找到 Claude，暂时无法打开账号。",
        "Claude is not installed in /Applications. Accounts cannot be opened.",
    )
    .into()
}

/// Open Claude on a profile.
///
/// `-n` is what gets a second instance out of a bundle that would otherwise just
/// front the first, and `--env` is the only way to hand a launched .app an
/// environment — macOS gives a GUI app the login session's, not this process's.
pub fn launch_claude(dir: &Path, is_default: bool) -> Result<(), Option<String>> {
    launch_claude_with_timeout(dir, is_default, secs(15))
}

/// As `launch_claude`, for a caller that cannot wait as long: `open` returns
/// in well under a second once LaunchServices has the request.
pub(crate) fn launch_claude_with_timeout(
    dir: &Path,
    is_default: bool,
    timeout: std::time::Duration,
) -> Result<(), Option<String>> {
    let mut args: Vec<OsString> = vec!["-n".into(), "-a".into(), "Claude".into()];
    if !is_default {
        // Both knobs, because neither is enough on its own. Claude 1.34493.1
        // deletes CLAUDE_USER_DATA_DIR during startup unless a signed
        // CLAUDE_CDP_AUTH token vouches for it, so on current builds the variable
        // alone lands every account on the default profile. --user-data-dir is a
        // Chromium switch Electron applies before any of the app's code runs, so
        // nothing can strip it. The variable stays because older builds honour it,
        // and because when it survives Claude keeps claude_desktop_config.json in
        // the profile rather than a sibling directory.
        //
        // --args goes last: open hands everything after it to the application.
        args.push("--env".into());
        args.push(prefixed("CLAUDE_USER_DATA_DIR=", dir));
        args.push("--args".into());
        args.push(prefixed("--user-data-dir=", dir));
    }
    if run("/usr/bin/open", &args, timeout).ok {
        Ok(())
    } else {
        Err(None)
    }
}

fn prefixed(prefix: &str, path: &Path) -> OsString {
    let mut s = OsString::from(prefix);
    s.push(path);
    s
}

/// Front the main process holding this profile, identified by its open files.
pub fn activate_profile(dir: &Path) {
    if let Some(pid) = pids_for_profile(dir).first() {
        run(
            "/usr/bin/osascript",
            &[
                "-l",
                "JavaScript",
                "-e",
                "ObjC.import('AppKit'); function run(args) { var app = $.NSRunningApplication.runningApplicationWithProcessIdentifier(Number(args[0])); app.activateWithOptions(2); }",
                pid,
            ],
            secs(8),
        );
    }
}

// ---------------------------------------------------------------- processes ---

const PROBES: [&str; 3] = [
    "Cookies",
    "Local Storage/leveldb/LOCK",
    "Network Persistent State",
];

fn probe_files(dir: &Path) -> Vec<PathBuf> {
    PROBES
        .iter()
        .map(|p| dir.join(p))
        .filter(|f| f.exists())
        .collect()
}

fn lsof_probes(files: &[PathBuf], pids: bool, limit: std::time::Duration) -> Output {
    let mut args: Vec<OsString> = Vec::with_capacity(files.len() + 2);
    if pids {
        args.push("-t".into());
    }
    args.push("--".into());
    args.extend(files.iter().map(|file| file.as_os_str().into()));
    run("/usr/sbin/lsof", &args, limit)
}

/// macOS hides process environments, so there is no way to ask a running Claude
/// which profile it uses. The profile's own open files and Chromium's
/// SingletonLock symlink are the reliable signals, filtered to Claude's main binary.
pub fn is_running(dir: &Path) -> bool {
    !pids_for_profile(dir).is_empty()
}

fn singleton_lock_pid(dir: &Path) -> Option<String> {
    let target = std::fs::read_link(dir.join("SingletonLock")).ok()?;
    let text = target.to_string_lossy();
    let (_, pid) = text.rsplit_once('-')?;
    pid.parse::<u32>().ok().map(|v| v.to_string())
}

/// The Claude process holding a given profile directory. Helper processes turn up
/// too, so the list is filtered down to the main binary; ending that takes its
/// helpers with it.
pub(crate) fn pids_for_profile(dir: &Path) -> Vec<String> {
    let mut candidates = open_file_candidates(dir, secs(4));
    if let Some(pid) = singleton_lock_pid(dir) {
        candidates.insert(pid);
    }
    claude_main_pids(candidates, secs(8))
}

/// As `pids_for_profile`, with `limit` on each of lsof and ps.
pub(crate) fn pids_for_profile_timeout(dir: &Path, limit: std::time::Duration) -> Vec<String> {
    let mut candidates = open_file_candidates(dir, limit);
    if let Some(pid) = singleton_lock_pid(dir) {
        candidates.insert(pid);
    }
    claude_main_pids(candidates, limit)
}

/// As `pids_for_profile`, from open files alone, `limit` on each of lsof and
/// ps. A SingletonLock left behind can name a pid since reused by some other
/// Claude; a process that has the profile's own files open cannot be anyone
/// else's. For deciding what to quit.
pub(crate) fn open_pids_for_profile_timeout(dir: &Path, limit: std::time::Duration) -> Vec<String> {
    claude_main_pids(open_file_candidates(dir, limit), limit)
}

fn open_file_candidates(
    dir: &Path,
    limit: std::time::Duration,
) -> std::collections::BTreeSet<String> {
    let mut candidates = std::collections::BTreeSet::new();
    let probes = probe_files(dir);
    if !probes.is_empty() {
        let Output { ok, out } = lsof_probes(&probes, true, limit);
        if ok {
            for line in out.lines().map(str::trim) {
                if line.parse::<u32>().is_ok() {
                    candidates.insert(line.to_owned());
                }
            }
        }
    }
    candidates
}

fn claude_main_pids(
    candidates: std::collections::BTreeSet<String>,
    limit: std::time::Duration,
) -> Vec<String> {
    if candidates.is_empty() {
        return vec![];
    }
    let joined: Vec<String> = candidates.into_iter().collect();
    // comm, not command: the executable alone. The full command line of every
    // account but the default one ends in --user-data-dir=…, not in the binary.
    let ps = run(
        "/bin/ps",
        &["-o", "pid=,comm=", "-p", &joined.join(",")],
        limit,
    );
    ps.out
        .lines()
        .filter_map(|l| l.trim().split_once(char::is_whitespace))
        .filter(|(_, exe)| exe.trim().ends_with("Claude.app/Contents/MacOS/Claude"))
        .map(|(pid, _)| pid.to_owned())
        .collect()
}

/// Ask one Claude instance to quit, leaving any other account running.
pub fn quit_profile(dir: &Path) -> Result<usize, String> {
    let pids = pids_for_profile(dir);
    if pids.is_empty() {
        return Err(crate::locale::tr(
            "未找到该账号的 Claude 进程。",
            "Could not find the Claude process for this account.",
        )
        .into());
    }
    terminate(&pids, secs(8))
}

/// As `quit_profile`, but only if the profile's files are still held by
/// exactly the processes the caller decided about. Anything else — the one it
/// saw already gone, a new one started since — is refused, never quit in its
/// place. `proceed` is asked once more just before the request goes out.
pub(crate) fn quit_profile_pids(
    dir: &Path,
    expected_pids: &[String],
    proceed: &dyn Fn() -> bool,
) -> Result<usize, String> {
    let mut expected = expected_pids.to_vec();
    expected.sort();
    expected.dedup();
    // Short throughout: this runs with the operation lock held, and an empty
    // signed-out window answers at once.
    let mut current = open_pids_for_profile_timeout(dir, std::time::Duration::from_secs(1));
    current.sort();
    current.dedup();
    if expected.is_empty() || current != expected {
        return Err(crate::locale::tr(
            "Claude 进程已变化，未发送退出请求。",
            "The Claude process changed. No quit request was sent.",
        )
        .into());
    }
    if !proceed() {
        return Err(
            crate::locale::tr("已取消退出请求。", "The quit request was cancelled.").into(),
        );
    }
    terminate(&expected, std::time::Duration::from_millis(1_500))
}

fn terminate(pids: &[String], timeout: std::time::Duration) -> Result<usize, String> {
    for pid in pids {
        let result = run(
            "/usr/bin/osascript",
            &[
                "-l",
                "JavaScript",
                "-e",
                "ObjC.import('AppKit'); function run(args) { var app = $.NSRunningApplication.runningApplicationWithProcessIdentifier(Number(args[0])); if (!app.terminate) throw new Error('Quit request declined'); }",
                pid,
            ],
            timeout,
        );
        if !result.ok {
            return Err(crate::locale::tr("Claude 未接受正常退出请求，请在 Claude 内完成任务后退出。", "Claude did not accept the quit request. Finish your work and quit normally in Claude.").into());
        }
    }
    Ok(pids.len())
}

// ---------------------------------------------------------------- shortcut ---

/// This launcher's .app bundle, derived from the running executable:
/// …/CASE.app/Contents/MacOS/CASE → …/CASE.app
pub fn install_path() -> Option<PathBuf> {
    Some(
        std::env::current_exe()
            .ok()?
            .parent()?
            .parent()?
            .parent()?
            .to_path_buf(),
    )
}

pub fn install_looks_sane(p: &Path) -> bool {
    p.extension().is_some_and(|e| e == "app")
}

fn is_pinned() -> bool {
    let Some(app) = install_path() else {
        return false;
    };
    let Output { ok, out } = run(
        "/usr/bin/defaults",
        &["read", "com.apple.dock", "persistent-apps"],
        secs(8),
    );
    if !ok {
        return false;
    }
    // The Dock rewrites entries percent-encoded ("Claude%20Accounts.app"), so a
    // literal path never matches what it stored. Decode before comparing.
    let re = regex::Regex::new(r#""_CFURLString"\s*=\s*"([^"]+)""#).expect("valid pattern");
    re.captures_iter(&out).any(|m| {
        let url = percent_decode(&m[1]);
        Path::new(url.trim_start_matches("file://").trim_end_matches('/')) == app
    })
}

pub struct ShortcutStatus {
    pub present: bool,
    pub blurb: &'static str,
    pub cta: &'static str,
    pub tip: &'static str,
}

pub fn shortcut_status() -> ShortcutStatus {
    ShortcutStatus {
        present: is_pinned(),
        blurb: crate::locale::tr(
            "固定到程序坞，方便随时打开账号列表。",
            "Keep CASE in the Dock to open the account list at any time.",
        ),
        cta: crate::locale::tr("保留在程序坞", "Keep in Dock"),
        tip: crate::locale::tr(
            "固定到程序坞（会重启程序坞）",
            "Keep in the Dock permanently (restarts the Dock)",
        ),
    }
}

/// Add the launcher to the Dock permanently. The Dock only re-reads its
/// preferences on restart, so `killall Dock` is part of the operation, not an
/// optional extra — without it the tile does not appear until the next login.
/// Answers whether it was already there.
pub fn shortcut_create() -> Result<bool, String> {
    if is_pinned() {
        return Ok(true);
    }
    let app = install_path().ok_or("Could not work out where this app is installed.")?;
    let tile = format!(
        "<dict><key>tile-data</key><dict><key>file-data</key><dict>\
         <key>_CFURLString</key><string>file://{}/</string>\
         <key>_CFURLStringType</key><integer>15</integer>\
         </dict></dict><key>tile-type</key><string>file-tile</string></dict>",
        percent_encode(&app.to_string_lossy())
    );
    let w = run(
        "/usr/bin/defaults",
        &[
            "write",
            "com.apple.dock",
            "persistent-apps",
            "-array-add",
            &tile,
        ],
        secs(8),
    );
    if !w.ok {
        return Err(
            crate::locale::tr("无法写入程序坞设置。", "Could not write Dock preferences.").into(),
        );
    }
    run("/usr/bin/killall", &["Dock"], secs(8));
    // The Dock takes a moment to come back and rewrite its plist.
    std::thread::sleep(std::time::Duration::from_millis(1500));
    if is_pinned() {
        Ok(false)
    } else {
        Err(crate::locale::tr(
            "程序坞未接受快捷方式。",
            "The Dock did not accept the shortcut.",
        )
        .into())
    }
}

/// encodeURI: everything but the characters a URL may carry as they are.
fn percent_encode(s: &str) -> String {
    let keep = |b: u8| b.is_ascii_alphanumeric() || b";,/?:@&=+$-_.!~*'()#".contains(&b);
    s.bytes()
        .map(|b| {
            if keep(b) {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

/// decodeURIComponent, keeping the input as it was if it is not valid.
fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' {
            match b
                .get(i + 1..i + 3)
                .and_then(|h| u8::from_str_radix(std::str::from_utf8(h).ok()?, 16).ok())
            {
                Some(v) => {
                    out.push(v);
                    i += 3;
                    continue;
                }
                None => return s.to_owned(),
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|_| s.to_owned())
}

// ------------------------------------------------------------- login item ---

/// A LaunchAgent rather than a login item: it is a file, so whether it is there
/// is a question with a plain answer, and it can carry --hidden.
fn launch_agent() -> PathBuf {
    dirs::home_dir()
        .unwrap_or_default()
        .join("Library/LaunchAgents/local.launcher.case.plist")
}

pub fn open_at_login() -> bool {
    launch_agent().exists()
}

pub fn set_open_at_login(on: bool) {
    let file = launch_agent();
    if !on {
        let _ = std::fs::remove_file(&file);
        return;
    }
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let esc = |s: &str| {
        s.replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
    };
    let plist = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>local.launcher.case</string>
  <key>ProgramArguments</key>
  <array><string>{}</string><string>--hidden</string></array>
  <key>RunAtLoad</key><true/>
</dict>
</plist>
"#,
        esc(&exe.to_string_lossy())
    );
    if let Some(parent) = file.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::write(file, plist);
}

// ------------------------------------------------------------- self-update ---

/// `ditto`, not `unzip`: the bundle contains symlinks inside its framework and
/// signature metadata beside them, and only ditto puts both back as they were —
/// which is also what the release build used to make the archive.
pub fn unpack(zip: &Path, dest: &Path) -> Result<(), String> {
    std::fs::create_dir_all(dest).map_err(|e| e.to_string())?;
    let out = Command::new("/usr/bin/ditto")
        .arg("-x")
        .arg("-k")
        .arg(zip)
        .arg(dest)
        .output()
        .map_err(|e| e.to_string())?;
    if out.status.success() {
        Ok(())
    } else {
        Err(String::from_utf8_lossy(&out.stderr).trim().to_owned())
    }
}

/// The app inside an unpacked download, refused unless it is recognisably ours.
pub fn find_fresh(unpacked: &Path) -> Result<PathBuf, String> {
    let fresh = std::fs::read_dir(unpacked)
        .map_err(|e| e.to_string())?
        .flatten()
        .map(|e| e.path())
        .find(|p| install_looks_sane(p))
        .ok_or("The download did not contain an app.")?;
    match std::fs::read_to_string(fresh.join("Contents/Info.plist")) {
        Ok(plist) if plist.contains("local.launcher.case") => Ok(fresh),
        Ok(_) => Err(crate::locale::tr(
            "下载内容不是 CASE，已停止安装。",
            "The download is not CASE. Installation stopped.",
        )
        .into()),
        Err(_) => Err(crate::locale::tr(
            "下载内容不是有效的 macOS 应用。",
            "The download is not a valid macOS app bundle.",
        )
        .into()),
    }
}

/// Replace the bundle and relaunch. This cannot happen in-process — the code
/// doing it lives inside the bundle being replaced — so it is handed to a
/// detached shell script that waits for this process to exit first. The old
/// bundle is moved aside rather than deleted, and moved back if the copy fails,
/// so a failure here leaves a working app rather than none.
pub fn swap_and_relaunch(dest: &Path, fresh: &Path, stage: &Path, pid: u32) -> Result<(), String> {
    use std::os::unix::{fs::PermissionsExt, process::CommandExt};
    let script = stage.join("swap.sh");
    let body = format!(
        r#"#!/bin/sh
# Wait for CASE to exit before touching its own bundle.
for i in $(seq 1 200); do
  kill -0 {pid} 2>/dev/null || break
  sleep 0.1
done

DEST={dest}
FRESH={fresh}
STAGE={stage}

rm -rf "$DEST.old"
mv "$DEST" "$DEST.old" || exit 1
if ! cp -R "$FRESH" "$DEST"; then
  rm -rf "$DEST"
  mv "$DEST.old" "$DEST"
  exit 1
fi
xattr -dr com.apple.quarantine "$DEST" 2>/dev/null
rm -rf "$DEST.old"
open "$DEST"
rm -rf "$STAGE"
"#,
        dest = sq(&dest.to_string_lossy()),
        fresh = sq(&fresh.to_string_lossy()),
        stage = sq(&stage.to_string_lossy()),
    );
    std::fs::write(&script, body).map_err(|e| e.to_string())?;
    let _ = std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755));
    Command::new("/bin/sh")
        .arg(&script)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0) // outlives CASE, which is the point
        .spawn()
        .map(drop)
        .map_err(|e| e.to_string())
}

pub fn curl() -> &'static str {
    "/usr/bin/curl"
}

// -------------------------------------------------------------------- misc ---

pub fn set_badge<R: Runtime>(win: &WebviewWindow<R>, n: usize) {
    let _ = win.set_badge_count((n > 0).then_some(n as i64));
}

/// Disk usage in bytes. `du` beats walking the tree: 8 GB measured in ~110 ms,
/// and it counts what Finder counts.
pub fn profile_size(dir: &Path) -> Option<u64> {
    if !dir.exists() {
        return None;
    }
    let out = run(
        "/usr/bin/du",
        &[OsString::from("-sk"), dir.into()],
        secs(20),
    );
    let kb: u64 = out.out.split_whitespace().next()?.parse().ok()?;
    out.ok.then_some(kb * 1024)
}

/// Template images are recoloured by macOS to suit the menu bar, including when
/// it inverts for dark mode or a highlighted menu.
pub fn tray_image() -> (Image<'static>, bool) {
    let img = Image::from_bytes(include_bytes!("../../assets/trayTemplate@2x.png"))
        .expect("bundled tray icon");
    (img, true)
}

/// Nothing to re-read on a theme change: the template recolours itself.
pub fn forget_theme() {}

pub fn reveal(path: &Path) {
    run(
        "/usr/bin/open",
        &[OsString::from("-R"), path.into()],
        secs(8),
    );
}

pub fn open_url(url: &str) {
    run("/usr/bin/open", &[url], secs(8));
}

/// Whether the current user may write into `dir`, without writing anything.
pub fn can_write(dir: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    let Ok(c) = std::ffi::CString::new(dir.as_os_str().as_bytes()) else {
        return false;
    };
    // SAFETY: a valid NUL-terminated path; access(2) only reads it.
    unsafe { libc::access(c.as_ptr(), libc::W_OK) == 0 }
}

pub mod chrome {
    use super::*;

    pub fn installed() -> bool {
        Path::new("/Applications/Google Chrome.app").exists()
    }

    pub fn root() -> PathBuf {
        app_data().join("Google/Chrome")
    }

    /// Open a Chrome window on a profile. Creates the profile if it does not exist.
    pub fn launch(profile_dir: &str, url: Option<&str>) {
        let mut args = vec![
            "-na".to_owned(),
            "Google Chrome".into(),
            "--args".into(),
            format!("--profile-directory={profile_dir}"),
        ];
        args.extend(url.map(str::to_owned));
        run("/usr/bin/open", &args, secs(15));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dock_urls_round_trip_through_percent_encoding() {
        let p = "/Users/me/Applications/CASE copy é.app";
        assert_eq!(percent_decode(&percent_encode(p)), p);
        assert_eq!(percent_encode("/a b"), "/a%20b");
        assert_eq!(
            percent_decode("bad%zz"),
            "bad%zz",
            "an invalid escape leaves the input alone"
        );
    }
}
