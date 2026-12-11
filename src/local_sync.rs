//! Local installation hook; all account data stays in official Claude profiles.
use serde::Serialize;
use serde_json::Value;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

const BRIDGE_TIMEOUT: Duration = Duration::from_secs(180);

#[derive(Default)]
pub struct Outcome {
    pub bootstrap: bool,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UnfinishedSnapshot {
    pub id: String,
    pub state: String,
    pub operations: usize,
}

fn terminate_bridge_child(child: &mut std::process::Child) {
    #[cfg(unix)]
    {
        let pid = child.id() as i32;
        if pid > 0 {
            let _ = unsafe { libc::kill(pid, libc::SIGTERM) };
            let grace = Instant::now() + Duration::from_secs(3);
            while Instant::now() < grace {
                if let Ok(Some(_)) = child.try_wait() {
                    return;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

fn read_stdout(child: &mut std::process::Child) -> Result<Vec<u8>, String> {
    let mut stdout = child.stdout.take().ok_or_else(|| {
        crate::locale::tr("同步没有返回结果", "The sync process returned no output").to_owned()
    })?;
    let mut output = Vec::new();
    stdout.read_to_end(&mut output).map_err(|_| {
        crate::locale::tr("无法读取同步结果", "Could not read the sync result").to_owned()
    })?;
    Ok(output)
}

fn stage_reader(child: &mut std::process::Child) -> Receiver<String> {
    let (sender, receiver) = mpsc::channel();
    let Some(stderr) = child.stderr.take() else {
        return receiver;
    };
    std::thread::spawn(move || {
        for line in BufReader::new(stderr).lines().map_while(Result::ok) {
            if let Some(stage) = line.strip_prefix("CASE_STAGE ") {
                let _ = sender.send(stage.to_owned());
            }
        }
    });
    receiver
}

fn drain_stages<F: FnMut(&str)>(receiver: &Receiver<String>, on_stage: &mut F) {
    while let Ok(stage) = receiver.try_recv() {
        on_stage(&stage);
    }
}

fn discard_stages(receiver: &Receiver<String>) {
    while receiver.try_recv().is_ok() {}
}

fn checked_file(path: &Path) -> Result<(), String> {
    checked_file_with_limit(path, 1024 * 1024)
}

fn checked_file_with_limit(path: &Path, max_bytes: u64) -> Result<(), String> {
    if !path.is_absolute() {
        return Err(crate::locale::tr(
            "同步文件路径必须为绝对路径",
            "Sync file paths must be absolute.",
        )
        .into());
    }
    for p in path.ancestors() {
        let meta = std::fs::symlink_metadata(p).map_err(|_| {
            crate::locale::tr(
                "同步文件或目录不存在",
                "A sync file or directory is missing.",
            )
        })?;
        if crate::platform::runtime::is_redirected(&meta) {
            return Err(crate::locale::tr(
                "同步文件路径含符号链接，已停止打开账号",
                "A sync path contains a symlink. Account launch stopped.",
            )
            .into());
        }
    }
    let meta = std::fs::metadata(path)
        .map_err(|_| crate::locale::tr("无法读取同步文件", "Could not read a sync file."))?;
    if !meta.is_file() || meta.len() > max_bytes {
        return Err(
            crate::locale::tr("同步文件类型或大小无效", "Invalid sync file type or size.").into(),
        );
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let system_python = path == Path::new("/usr/bin/python3") && meta.uid() == 0;
        if (!system_python && meta.nlink() != 1) || meta.permissions().mode() & 0o022 != 0 {
            return Err(crate::locale::tr(
                "同步文件权限不安全，已停止打开账号",
                "Unsafe sync file permissions. Account launch stopped.",
            )
            .into());
        }
    }
    Ok(())
}

fn config_path() -> Result<PathBuf, String> {
    Ok(crate::platform::app_data().join("ClaudeSessionSync/CASE/hook.json"))
}

pub fn unfinished_snapshots() -> Vec<UnfinishedSnapshot> {
    let Ok(config) = config_path() else {
        return vec![];
    };
    if checked_file(&config).is_err() {
        return vec![];
    }
    let Ok(bytes) = std::fs::read(&config) else {
        return vec![];
    };
    let Ok(hook) = serde_json::from_slice::<Value>(&bytes) else {
        return vec![];
    };
    if hook.get("hook_enabled") != Some(&Value::Bool(true)) {
        return vec![];
    }
    let state_dir = hook
        .get("state_dir")
        .and_then(Value::as_str)
        .map(PathBuf::from)
        .or_else(|| {
            let src = PathBuf::from(hook.get("source_config_path")?.as_str()?);
            checked_file(&src).ok()?;
            let raw = std::fs::read(src).ok()?;
            let parsed: Value = serde_json::from_slice(&raw).ok()?;
            Some(PathBuf::from(parsed.get("state_dir")?.as_str()?))
        })
        .unwrap_or_else(|| crate::platform::app_data().join("ClaudeSessionSync/state"));
    let snapshots = state_dir.join("snapshots");
    let Ok(entries) = std::fs::read_dir(&snapshots) else {
        return vec![];
    };
    let mut names: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    names.sort();
    let mut out = Vec::new();
    for dir in names {
        if std::fs::symlink_metadata(&dir)
            .map(|m| crate::platform::runtime::is_redirected(&m) || !m.is_dir())
            .unwrap_or(true)
        {
            continue;
        }
        let manifest_path = dir.join("manifest.json");
        let Ok(raw) = std::fs::read(&manifest_path) else {
            continue;
        };
        let Ok(manifest) = serde_json::from_slice::<Value>(&raw) else {
            continue;
        };
        let state = manifest
            .get("state")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        if matches!(state, "completed" | "rolled_back") {
            continue;
        }
        let operations = manifest
            .get("operations")
            .and_then(Value::as_array)
            .map_or(0, Vec::len);
        let Some(id) = dir.file_name().map(|n| n.to_string_lossy().into_owned()) else {
            continue;
        };
        out.push(UnfinishedSnapshot {
            id,
            state: state.to_owned(),
            operations,
        });
    }
    out
}

/// Whether something unattended must hold off launching Claude: a sync left
/// unfinished, or a sync state that cannot be read well enough to say there is
/// none. `unfinished_snapshots` lists what it can for the page and skips the
/// rest; this answers "yes" for anything it cannot vouch for.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn sync_blocking_or_unverified() -> bool {
    config_path().map_or(true, |config| sync_blocking_at(&config))
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn sync_blocking_at(config: &Path) -> bool {
    use std::io::ErrorKind::NotFound;
    match std::fs::symlink_metadata(config) {
        Err(e) if e.kind() == NotFound => return false,
        Err(_) => return true,
        Ok(_) => {}
    }
    if checked_file(config).is_err() {
        return true;
    }
    let Some(hook) = std::fs::read(config)
        .ok()
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
    else {
        return true;
    };
    match hook.get("hook_enabled") {
        Some(Value::Bool(true)) => {}
        Some(Value::Bool(false)) => return false,
        _ => return true,
    }
    // As tools/case_sync_bridge.py: a source config, when named, is where the
    // engine keeps its state. A state_dir in hook.json as well, if it differs,
    // is checked too — whichever the bridge last used, neither may be dirty.
    let mut state_dirs = Vec::new();
    match hook.get("source_config_path") {
        None | Some(Value::Null) => {}
        Some(Value::String(src)) if src.is_empty() => {}
        Some(Value::String(src)) => {
            let src = PathBuf::from(src);
            let dir = checked_file(&src)
                .ok()
                .and_then(|()| std::fs::read(&src).ok())
                .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
                .and_then(|c| state_path(c.get("state_dir")?.as_str()?));
            let Some(dir) = dir else {
                return true;
            };
            state_dirs.push(dir);
        }
        Some(_) => return true,
    }
    match hook.get("state_dir") {
        None | Some(Value::Null) => {}
        Some(Value::String(dir)) => {
            let Some(dir) = state_path(dir) else {
                return true;
            };
            if !state_dirs.contains(&dir) {
                state_dirs.push(dir);
            }
        }
        Some(_) => return true,
    }
    // Neither: the bridge cannot run, and nothing here can say it never did.
    state_dirs.is_empty() || state_dirs.iter().any(|d| snapshots_unclean(d))
}

/// A state_dir as the engine reads it: `~` expanded, as Python's expanduser
/// does. Anything still relative would resolve against wherever CASE happens
/// to run, so it names nothing that can be vouched for.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn state_path(raw: &str) -> Option<PathBuf> {
    let path = if raw == "~" {
        dirs::home_dir()?
    } else if let Some(rest) = raw.strip_prefix("~/") {
        // join() would take a leading slash as a new root: "~//x" is ~/x.
        dirs::home_dir()?.join(rest.trim_start_matches('/'))
    } else {
        PathBuf::from(raw)
    };
    path.is_absolute().then_some(path)
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn snapshots_unclean(state_dir: &Path) -> bool {
    use crate::platform::runtime::is_redirected;
    let snapshots = state_dir.join("snapshots");
    match std::fs::symlink_metadata(&snapshots) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return false,
        Ok(m) if !is_redirected(&m) && m.is_dir() => {}
        _ => return true,
    }
    let Ok(entries) = std::fs::read_dir(&snapshots) else {
        return true;
    };
    for entry in entries {
        let Ok(entry) = entry else {
            return true;
        };
        if entry.file_name() == ".DS_Store" {
            continue;
        }
        let dir = entry.path();
        match std::fs::symlink_metadata(&dir) {
            Ok(m) if !is_redirected(&m) && m.is_dir() => {}
            _ => return true,
        }
        let manifest = dir.join("manifest.json");
        match std::fs::symlink_metadata(&manifest) {
            Ok(m) if m.file_type().is_file() => {}
            _ => return true,
        }
        let state = std::fs::read(&manifest)
            .ok()
            .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
            .and_then(|m| m.get("state")?.as_str().map(str::to_owned));
        if !matches!(state.as_deref(), Some("completed" | "rolled_back")) {
            return true;
        }
    }
    false
}

/// As `before_launch`, with progress callbacks for the launcher UI.  The
/// callback runs on the sync polling thread and never touches Claude itself.
pub fn before_launch_with_stage<F: FnMut(&str)>(
    target: &Path,
    mut on_stage: F,
) -> Result<Outcome, String> {
    let config = config_path()?;
    before_launch_with_config_stage(target, &config, &mut on_stage)
}

/// Run the configured index sync without launching another Claude profile.
///
/// The bridge still requests a normal Claude quit before writing indexes. This
/// keeps an explicit sync subject to the same process guard and transaction
/// rules as an account switch, while leaving the user in control of which
/// profile (if any) they open next.
pub fn sync_now_with_stage<F: FnMut(&str)>(
    target: &Path,
    mut on_stage: F,
) -> Result<Value, String> {
    let config = config_path()?;
    match run_bridge_with_config_stage(target, &config, &["--sync-only"], &mut on_stage)? {
        Some(result) => Ok(result),
        None => Err(crate::locale::tr(
            "同步配置未启用，无法主动同步会话。",
            "Sync is not enabled, so sessions cannot be synced manually.",
        )
        .into()),
    }
}

/// Roll back unfinished sync snapshots after verifying no conflicting edits
/// exist, then reconcile all configured partitions cleanly.
pub fn recover_sync_with_stage<F: FnMut(&str)>(
    target: &Path,
    mut on_stage: F,
) -> Result<Value, String> {
    let config = config_path()?;
    match run_bridge_with_config_stage(target, &config, &["--recover"], &mut on_stage)? {
        Some(result) => Ok(result),
        None => Err(crate::locale::tr(
            "同步配置未启用，无法恢复同步快照。",
            "Sync is not enabled, so sync snapshots cannot be recovered.",
        )
        .into()),
    }
}

/// Run a health repair through the same Python engine transaction used before a
/// launch.  The caller already holds the shared CASE operation lock and must not
/// ask Claude to quit on the user's behalf; the engine's stopped-process guard
/// remains authoritative.
pub fn rebuild_session(
    account: &crate::store::Account,
    orphan: &crate::health::Orphan,
) -> Result<Value, String> {
    let config = config_path()?;
    checked_file(&config)?;
    let value: Value = serde_json::from_slice(&std::fs::read(&config).map_err(|_| {
        crate::locale::tr("无法读取同步配置", "Could not read the sync configuration.")
    })?)
    .map_err(|_| crate::locale::tr("同步配置无效", "Invalid sync configuration."))?;
    if value.get("hook_enabled") != Some(&Value::Bool(true)) {
        return Err(crate::locale::tr(
            "同步配置未启用，无法通过同步引擎恢复会话。",
            "Sync is not enabled, so the session cannot be repaired through the sync engine.",
        )
        .into());
    }
    let file = |key: &str| -> Result<PathBuf, String> {
        let path = value
            .get(key)
            .and_then(Value::as_str)
            .map(PathBuf::from)
            .ok_or(crate::locale::tr(
                "同步配置缺少文件路径",
                "A file path is missing from the sync configuration.",
            ))?;
        checked_file_with_limit(
            &path,
            if key == "python_path" {
                100 * 1024 * 1024
            } else {
                1024 * 1024
            },
        )?;
        Ok(path)
    };
    let python = file("python_path")?;
    let bridge = file("bridge_path")?;
    let mut child = Command::new(python)
        .arg(bridge)
        .args(["--config"])
        .arg(&config)
        .arg("--target")
        .arg(&account.dir)
        .arg("--repair")
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .env("CASE_PROGRESS", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|_| crate::locale::tr("无法启动本地同步", "Could not start local sync"))?;
    if let Some(mut input) = child.stdin.take() {
        let data = serde_json::to_vec(orphan)
            .map_err(|_| crate::locale::tr("恢复数据无效", "The repair data is invalid."))?;
        input
            .write_all(&data)
            .map_err(|_| crate::locale::tr("无法发送恢复数据", "Could not send repair data."))?;
    }
    let stages = stage_reader(&mut child);
    let started = Instant::now();
    loop {
        // Repair has no visible stage consumer today, but drain the side
        // channel so the helper cannot block on a full stderr pipe.
        discard_stages(&stages);
        match child.try_wait() {
            Ok(Some(status)) => {
                discard_stages(&stages);
                let output = read_stdout(&mut child)?;
                let result: Value = serde_json::from_slice(&output).map_err(|_| {
                    crate::locale::tr(
                        "同步结果无效；请检查同步状态后重试",
                        "Invalid sync result. Review the sync state before trying again.",
                    )
                })?;
                if status.success() {
                    return Ok(result);
                }
                let code = result
                    .get("code")
                    .and_then(Value::as_str)
                    .unwrap_or("SYNC_FAILED");
                let detail = match code {
                    "CLAUDE_MUST_BE_FULLY_CLOSED" => crate::locale::tr(
                        "Claude 仍在运行。请正常退出后再恢复会话。",
                        "Claude is still running. Quit normally before repairing the session.",
                    ),
                    "SESSION_MARKED_DELETED" => crate::locale::tr(
                        "该会话已有主动删除标记，未恢复。",
                        "This session has an explicit deletion marker and was not rebuilt.",
                    ),
                    "RECOVERY_REQUIRED" => crate::locale::tr(
                        "存在未完成的同步，需要先按快照恢复。",
                        "An unfinished sync requires recovery from its snapshot first.",
                    ),
                    _ => crate::locale::tr(
                        "会话恢复未通过，请检查同步状态。",
                        "Session repair was blocked. Review the sync state.",
                    ),
                };
                return Err(format!("{detail}\n{code}"));
            }
            Ok(None) if started.elapsed() < BRIDGE_TIMEOUT => {
                std::thread::sleep(Duration::from_millis(100));
            }
            _ => {
                terminate_bridge_child(&mut child);
                return Err(crate::locale::tr(
                    "同步超时，未恢复会话；请检查同步状态。",
                    "Sync timed out. The session was not repaired; review the sync state.",
                )
                .into());
            }
        }
    }
}

#[cfg(all(test, target_os = "macos"))]
fn before_launch_with_config(target: &Path, config: &Path) -> Result<Outcome, String> {
    before_launch_with_config_stage(target, config, &mut |_| {})
}

fn before_launch_with_config_stage<F: FnMut(&str)>(
    target: &Path,
    config: &Path,
    on_stage: &mut F,
) -> Result<Outcome, String> {
    let Some(result) = run_bridge_with_config_stage(target, config, &[], on_stage)? else {
        return Ok(Outcome::default());
    };
    let bootstrap = result
        .get("bootstrap")
        .and_then(Value::as_bool)
        .ok_or_else(|| {
            crate::locale::tr(
                "同步结果无效，目标账号没有打开。",
                "Invalid sync result. The target account was not opened.",
            )
            .to_owned()
        })?;
    Ok(Outcome { bootstrap })
}

/// Invoke the reviewed Python bridge and return its final JSON result. `None`
/// means the installation explicitly disabled the hook, which is a valid
/// no-op for account launching but an error for a manual sync request.
fn run_bridge_with_config_stage<F: FnMut(&str)>(
    target: &Path,
    config: &Path,
    extra_args: &[&str],
    on_stage: &mut F,
) -> Result<Option<Value>, String> {
    checked_file(config)?;
    let value: Value = serde_json::from_slice(&std::fs::read(config).map_err(|_| {
        crate::locale::tr("无法读取同步配置", "Could not read the sync configuration.")
    })?)
    .map_err(|_| crate::locale::tr("同步配置无效", "Invalid sync configuration."))?;
    if value.get("hook_enabled") == Some(&Value::Bool(false)) {
        return Ok(None);
    }
    if value.get("hook_enabled") != Some(&Value::Bool(true)) {
        return Err(crate::locale::tr(
            "同步配置未启用，已停止打开账号",
            "Sync is not enabled. Account launch stopped.",
        )
        .into());
    }
    let file = |key: &str| -> Result<PathBuf, String> {
        let path = value
            .get(key)
            .and_then(Value::as_str)
            .map(PathBuf::from)
            .ok_or(crate::locale::tr(
                "同步配置缺少文件路径",
                "A file path is missing from the sync configuration.",
            ))?;
        checked_file_with_limit(
            &path,
            if key == "python_path" {
                100 * 1024 * 1024
            } else {
                1024 * 1024
            },
        )?;
        Ok(path)
    };
    let python = file("python_path")?;
    let bridge = file("bridge_path")?;
    let mut child = Command::new(python)
        .arg(bridge)
        .args(["--config"])
        .arg(config)
        .arg("--target")
        .arg(target)
        .args(extra_args)
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .env("CASE_PROGRESS", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|_| {
            crate::locale::tr(
                "无法启动本地同步，已停止打开账号",
                "Could not start local sync. Account launch stopped.",
            )
        })?;
    let stages = stage_reader(&mut child);
    let start = Instant::now();
    loop {
        drain_stages(&stages, on_stage);
        match child.try_wait() {
            Ok(Some(status)) => {
                drain_stages(&stages, on_stage);
                let output = read_stdout(&mut child)?;
                let result: Value = serde_json::from_slice(&output).map_err(|_| {
                    crate::locale::tr(
                        "同步结果无效；请检查同步状态后重试",
                        "Invalid sync result. Review the sync state before trying again.",
                    )
                })?;
                if status.success() {
                    let valid = matches!(
                        result.get("status").and_then(Value::as_str),
                        Some("completed" | "unchanged")
                    );
                    if !valid {
                        return Err(crate::locale::tr(
                            "同步结果无效；请检查同步状态后重试",
                            "Invalid sync result. Review the sync state before trying again.",
                        )
                        .into());
                    }
                    return Ok(Some(result));
                }
                let code = result
                    .get("code")
                    .and_then(Value::as_str)
                    .unwrap_or("SYNC_FAILED");
                let detail = match code {
                    "CLAUDE_STILL_RUNNING" | "CLAUDE_MUST_BE_FULLY_CLOSED" => crate::locale::tr(
                        "Claude 仍在运行。请完成任务并正常退出后重试。",
                        "Claude is still running. Finish your work and quit normally before trying again.",
                    ),
                    "CLAUDE_QUIT_REQUEST_FAILED" => crate::locale::tr(
                        "无法请求 Claude 正常退出。请手动退出后重试。",
                        "Could not request a normal Claude quit. Quit it manually and try again.",
                    ),
                    "RECOVERY_REQUIRED" => crate::locale::tr(
                        "存在未完成的同步，请在“会话状态”中按快照恢复。",
                        "An unfinished sync requires recovery in Session health first.",
                    ),
                    "RESTORE_CONFLICT" => crate::locale::tr(
                        "快照恢复检测到后续新增改动，已拒绝覆盖；请先核查快照状态。",
                        "Snapshot recovery detected newer user edits and refused to overwrite them.",
                    ),
                    "MULTIPLE_PROFILE_PARTITIONS" => crate::locale::tr(
                        "一个登录目录内发现多个账号或组织，需要先明确同步范围。",
                        "Multiple accounts or organizations were found in one profile. Specify the sync scope first.",
                    ),
                    "PROFILE_SCOPE_CHANGED_RETRY" => crate::locale::tr(
                        "登录目录刚完成初始化，请重试打开账号。",
                        "The profile has just been initialized. Try opening it again.",
                    ),
                    _ => crate::locale::tr(
                        "本地会话同步未通过，目标账号没有打开。请检查同步状态。",
                        "Local session sync failed. The target account was not opened. Review session health.",
                    ),
                };
                let safe_code = if code
                    .bytes()
                    .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == b'_')
                    && code.len() <= 80
                {
                    code
                } else {
                    "SYNC_FAILED"
                };
                let snapshot_suffix = result
                    .get("snapshot")
                    .and_then(Value::as_str)
                    .filter(|s| {
                        !s.is_empty()
                            && s.len() <= 40
                            && s.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-')
                    })
                    .map(|s| format!(" ({s})"))
                    .unwrap_or_default();
                return Err(format!("{detail}\n{safe_code}{snapshot_suffix}"));
            }
            Ok(None) if start.elapsed() < BRIDGE_TIMEOUT => {
                std::thread::sleep(Duration::from_millis(100))
            }
            _ => {
                terminate_bridge_child(&mut child); // Only our hook child; never a Claude process.
                return Err(crate::locale::tr("同步超时，已停止打开账号；请在“会话状态”中检查是否需要按快照恢复。", "Sync timed out. Account launch stopped. Check Session health for snapshot recovery.").into());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A fresh directory with no symlinks above it.
    #[cfg(unix)]
    fn guard_root() -> PathBuf {
        let root = std::env::temp_dir()
            .canonicalize()
            .unwrap()
            .join(format!("case-sync-guard-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    /// A private JSON file, as checked_file wants one.
    #[cfg(unix)]
    fn private_json(file: &Path, v: serde_json::Value) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::write(file, serde_json::to_vec(&v).unwrap()).unwrap();
        std::fs::set_permissions(file, std::fs::Permissions::from_mode(0o600)).unwrap();
    }

    /// A hook.json with its own state directory, and that directory's snapshots.
    #[cfg(unix)]
    fn sync_state(hook: serde_json::Value) -> (PathBuf, PathBuf) {
        let root = guard_root();
        let snapshots = root.join("state/snapshots");
        std::fs::create_dir_all(&snapshots).unwrap();
        let mut hook = hook;
        hook["state_dir"] = serde_json::json!(root.join("state"));
        let config = root.join("hook.json");
        private_json(&config, hook);
        (config, snapshots)
    }

    #[cfg(unix)]
    fn snapshot(snapshots: &Path, name: &str, manifest: &[u8]) {
        std::fs::create_dir_all(snapshots.join(name)).unwrap();
        std::fs::write(snapshots.join(name).join("manifest.json"), manifest).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn the_background_sync_guard_blocks_on_anything_it_cannot_vouch_for() {
        let missing = std::env::temp_dir().join("case-missing-hook-5f0c9e1d/hook.json");
        assert!(!sync_blocking_at(&missing), "no hook, no sync");

        let (config, snapshots) = sync_state(serde_json::json!({ "hook_enabled": true }));
        assert!(!sync_blocking_at(&config), "an empty snapshot folder");
        std::fs::write(snapshots.join(".DS_Store"), b"").unwrap();
        snapshot(&snapshots, "a", br#"{"state":"completed"}"#);
        snapshot(&snapshots, "b", br#"{"state":"rolled_back"}"#);
        assert!(!sync_blocking_at(&config), "only finished snapshots");

        snapshot(&snapshots, "c", b"{ not json");
        assert!(sync_blocking_at(&config), "a corrupt manifest");
        snapshot(&snapshots, "c", br#"{"state":"applying"}"#);
        assert!(sync_blocking_at(&config), "an unfinished snapshot");
        std::fs::remove_dir_all(snapshots.join("c")).unwrap();
        std::fs::create_dir_all(snapshots.join("d")).unwrap();
        assert!(sync_blocking_at(&config), "a snapshot with no manifest");
        std::fs::remove_dir_all(snapshots.join("d")).unwrap();
        std::fs::write(snapshots.join("e"), b"").unwrap();
        assert!(
            sync_blocking_at(&config),
            "a stray file where a snapshot goes"
        );
        std::fs::remove_file(snapshots.join("e")).unwrap();
        assert!(!sync_blocking_at(&config));

        std::fs::write(&config, b"{ not json").unwrap();
        assert!(sync_blocking_at(&config), "an unreadable hook");

        let (config, _) = sync_state(serde_json::json!({ "hook_enabled": true }));
        private_json(
            &config,
            serde_json::json!({ "hook_enabled": true, "state_dir": 7 }),
        );
        assert!(sync_blocking_at(&config), "a state_dir that is not a path");

        private_json(&config, serde_json::json!({ "hook_enabled": true }));
        assert!(sync_blocking_at(&config), "no state directory at all");
    }

    #[cfg(unix)]
    #[test]
    fn only_a_literal_false_turns_the_sync_guard_off() {
        let (config, snapshots) = sync_state(serde_json::json!({ "hook_enabled": false }));
        snapshot(&snapshots, "a", br#"{"state":"applying"}"#);
        assert!(!sync_blocking_at(&config), "sync turned off");
        for enabled in [
            serde_json::Value::Null,
            serde_json::json!("true"),
            serde_json::json!(1),
        ] {
            let (config, _) = sync_state(serde_json::json!({ "hook_enabled": enabled }));
            assert!(sync_blocking_at(&config), "{enabled}");
        }
        let (config, _) = sync_state(serde_json::json!({}));
        assert!(sync_blocking_at(&config), "missing");
    }

    #[cfg(unix)]
    #[test]
    fn the_source_configs_state_dir_and_hooks_own_are_both_held_clean() {
        let root = guard_root();
        let (source_state, hook_state) = (root.join("source-state"), root.join("hook-state"));
        for d in [&source_state, &hook_state] {
            std::fs::create_dir_all(d.join("snapshots")).unwrap();
        }
        let source = root.join("config.json");
        private_json(
            &source,
            serde_json::json!({ "schema_version": 2, "state_dir": source_state }),
        );
        let config = root.join("hook.json");
        let hook = |state_dir: Option<&Path>| {
            let mut v = serde_json::json!({ "hook_enabled": true, "source_config_path": source });
            if let Some(d) = state_dir {
                v["state_dir"] = serde_json::json!(d);
            }
            private_json(&config, v);
        };

        hook(None);
        assert!(!sync_blocking_at(&config));
        snapshot(
            &source_state.join("snapshots"),
            "s",
            br#"{"state":"applying"}"#,
        );
        assert!(
            sync_blocking_at(&config),
            "the bridge's state lives in the source config's state_dir"
        );

        hook(Some(&hook_state));
        assert!(
            sync_blocking_at(&config),
            "a dirty source state_dir still counts"
        );
        snapshot(
            &source_state.join("snapshots"),
            "s",
            br#"{"state":"completed"}"#,
        );
        assert!(!sync_blocking_at(&config));
        snapshot(&hook_state.join("snapshots"), "h", b"{ not json");
        assert!(
            sync_blocking_at(&config),
            "and so does a dirty hook state_dir"
        );

        private_json(&source, serde_json::json!({ "schema_version": 2 }));
        hook(None);
        assert!(
            sync_blocking_at(&config),
            "a source config with no state_dir"
        );
        private_json(
            &config,
            serde_json::json!({ "hook_enabled": true, "source_config_path": root.join("absent.json") }),
        );
        assert!(
            sync_blocking_at(&config),
            "a source config that cannot be read"
        );
    }

    #[test]
    fn a_state_dir_is_expanded_like_the_engine_and_must_end_up_absolute() {
        let home = dirs::home_dir().unwrap();
        assert_eq!(state_path("~"), Some(home.clone()));
        assert_eq!(state_path("~/sync/state"), Some(home.join("sync/state")));
        assert_eq!(state_path("~//case-state"), Some(home.join("case-state")));
        assert_eq!(state_path("~///case-state"), Some(home.join("case-state")));
        let abs = std::env::temp_dir().join("abs-state");
        assert_eq!(state_path(abs.to_str().unwrap()), Some(abs));
        for relative in ["state", "./state", "~other/state", ""] {
            assert_eq!(state_path(relative), None, "{relative}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_relative_state_dir_blocks_rather_than_reading_as_empty() {
        let (config, _) = sync_state(serde_json::json!({ "hook_enabled": true }));
        private_json(
            &config,
            serde_json::json!({ "hook_enabled": true, "state_dir": "case-relative-state" }),
        );
        assert!(sync_blocking_at(&config));

        let root = config.parent().unwrap();
        let source = root.join("config.json");
        private_json(
            &source,
            serde_json::json!({ "state_dir": "relative/state" }),
        );
        private_json(
            &config,
            serde_json::json!({ "hook_enabled": true, "source_config_path": source }),
        );
        assert!(sync_blocking_at(&config), "nor from the source config");
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_snapshot_folder_is_not_vouched_for() {
        let (config, snapshots) = sync_state(serde_json::json!({ "hook_enabled": true }));
        let elsewhere = snapshots.parent().unwrap().join("elsewhere");
        std::fs::create_dir_all(&elsewhere).unwrap();
        std::os::unix::fs::symlink(&elsewhere, snapshots.join("f")).unwrap();
        assert!(sync_blocking_at(&config));
    }

    #[test]
    fn a_relative_hook_path_is_rejected() {
        assert!(checked_file(Path::new("relative.json")).is_err());
    }

    #[test]
    fn a_missing_hook_file_is_rejected() {
        assert!(checked_file(&std::env::temp_dir().join("case-missing-hook-62a224bb")).is_err());
    }

    #[cfg(target_os = "macos")]
    fn hook_fixture(body: &str) -> Result<Outcome, String> {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir()
            .canonicalize()
            .unwrap()
            .join(format!("case-hook-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        let script = dir.join("bridge.py");
        std::fs::write(&script, body).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o600)).unwrap();
        let config = dir.join("hook.json");
        std::fs::write(
            &config,
            serde_json::to_vec(&serde_json::json!({
                "hook_enabled": true, "python_path": "/usr/bin/python3", "bridge_path": script
            }))
            .unwrap(),
        )
        .unwrap();
        std::fs::set_permissions(&config, std::fs::Permissions::from_mode(0o600)).unwrap();
        let result = before_launch_with_config(&dir, &config);
        std::fs::remove_dir_all(dir).unwrap();
        result
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn successful_bootstrap_is_reported_to_the_launcher() {
        assert!(
            hook_fixture("print('{\"status\":\"unchanged\",\"bootstrap\":true}')")
                .unwrap()
                .bootstrap
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn failed_sync_blocks_the_launcher_with_a_safe_code() {
        let result = hook_fixture(
            "import sys\nprint('{\"status\":\"blocked\",\"code\":\"CLAUDE_STILL_RUNNING\"}')\nsys.exit(2)",
        );
        assert!(result.err().unwrap().contains("CLAUDE_STILL_RUNNING"));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn malformed_or_incomplete_results_block_the_launcher() {
        assert!(hook_fixture("print('not JSON')").is_err());
        assert!(hook_fixture("print('{\"status\":\"blocked\"}')").is_err());
    }
}
