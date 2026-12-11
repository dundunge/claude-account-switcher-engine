//! Claude Desktop updates itself in the background. The instance that took the
//! update quits, ShipIt swaps the bundle, and then relaunches
//! /Applications/Claude.app — without the --user-data-dir that put it on an
//! account. It comes back on the default profile, signed out.
//!
//! This notices exactly that and undoes it: the signed-out default window is
//! asked to quit and the account that just updated is reopened. That account's
//! own `stealth-relaunch` file is left for Claude to restore its windows from.
//!
//! Idle cost is a handful of small file reads per tick. lsof and ps only run
//! once there is fresh update evidence on disk *and* the default profile shows
//! signs of life, and every update event is acted on at most once.

#![cfg_attr(not(target_os = "macos"), allow(dead_code))]

use crate::store::Account;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, UNIX_EPOCH};

pub const TICK: Duration = Duration::from_millis(2_500);
/// How old an update quit may be and still explain a signed-out default window.
const FRESH_PAST_MS: i64 = 300_000;
/// Clock skew allowed the other way.
const FRESH_FUTURE_MS: i64 = 30_000;
/// The fallback, read from weaker evidence, is held to a shorter window.
const FALLBACK_MS: i64 = 120_000;
const COOLDOWN_MS: i64 = 30_000;
/// Electron needs a moment before it answers a polite quit.
const SETTLE_MS: i64 = 1_200;
/// The relaunch comes after the quit that caused it; a default instance from
/// before that, less this much clock slack, was already open and is left be.
const CAUSAL_SLACK_MS: i64 = 2_000;
/// A quit the person chose this close to the saved windows says the save was
/// theirs, not an update's.
const VETO_SLACK_MS: i64 = 5_000;
/// After the default profile's files move, keep checking it for this long even
/// if its own marker says nothing.
const PENDING_MS: i64 = 60_000;
/// ShipIt relaunches within seconds of the quit. A default instance that
/// first turns up later than this was started by someone else.
const RELAUNCH_MS: i64 = 60_000;
/// While ShipIt is still seen at work, the relaunch may yet come this long after.
const UPDATER_GRACE_MS: i64 = 45_000;
const QUIT_POLL: Duration = Duration::from_millis(250);
/// lsof and ps, each, outside the operation lock.
const PROBE_LIMIT: Duration = Duration::from_secs(4);
/// The operation lock is held for at most LOCK_BUDGET_MS on a clock that never
/// runs backwards, since a manual switch waits on it. Every helper run under
/// it has a hard timeout, and each step starts only if what remains still
/// fits: a probe is lsof + ps at LOCKED_PROBE each, the quit request a probe
/// plus a JXA call, the launch one `open`.
const LOCK_BUDGET_MS: u64 = 8_000;
const LOCKED_PROBE: Duration = Duration::from_secs(1);
const PROBE_COST_MS: u64 = 2_000;
const QUIT_COST_MS: u64 = 3_500;
const LAUNCH_COST_MS: u64 = 1_500;
/// The default window gets at most this long to close; an empty one takes a
/// few hundred ms.
const QUIT_WAIT_MS: u64 = 4_000;
/// ShipIt's log is last written as it launches Claude; the relaunch writes
/// its marker about two seconds later. One started outside this span is
/// someone else's.
const SHIPIT_BEFORE_MS: i64 = 500;
const SHIPIT_AFTER_MS: i64 = 5_000;
const CONFIG_MAX: u64 = 1024 * 1024;
const MARK_MAX: u64 = 64 * 1024;
const STEALTH_MAX: u64 = 256 * 1024;

const RUNNING_MARK: &str = "mark-updaterRunningInstance";
const LAUNCH_MARK: &str = "mark-launch_in_progress";
const QUIT_MARK: &str = "mark-lastQuitCleanup";
const STEALTH: &str = "stealth-relaunch";

// -------------------------------------------------------------- evidence ---

fn mtime_ms(meta: &std::fs::Metadata) -> Option<i64> {
    let since = meta.modified().ok()?.duration_since(UNIX_EPOCH).ok()?;
    Some(since.as_millis() as i64)
}

/// A small regular file's bytes and modification time. A symlink, a FIFO or
/// anything over `max` reads as absent: these files sit in a folder Claude
/// writes, and nothing there decides what CASE quits.
fn read_small(path: &Path, max: u64) -> Option<(Vec<u8>, i64)> {
    use std::io::Read;
    let meta = std::fs::symlink_metadata(path).ok()?;
    if !meta.file_type().is_file() || meta.len() > max {
        return None;
    }
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // Swapped for a link or a pipe between the two looks: still refused.
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = opts.open(path).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() > max {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(max + 1).read_to_end(&mut bytes).ok()?;
    if bytes.len() as u64 > max {
        return None;
    }
    Some((bytes, mtime_ms(&meta)?))
}

fn read_json(path: &Path, max: u64) -> Option<(Value, i64)> {
    let (bytes, mtime) = read_small(path, max)?;
    Some((serde_json::from_slice(&bytes).ok()?, mtime))
}

fn as_ms(v: &Value) -> Option<i64> {
    v.as_i64()
        .or_else(|| v.as_f64().filter(|f| f.is_finite()).map(|f| f as i64))
}

/// What Claude writes into a profile while an instance runs on it.
#[derive(Debug, Clone)]
struct Running {
    pid: i64,
    version: Option<String>,
    launched_ms: Option<i64>,
}

fn running_mark(dir: &Path) -> Option<Running> {
    let (v, _) = read_json(&dir.join(RUNNING_MARK), MARK_MAX)?;
    Some(Running {
        pid: v.get("pid").and_then(as_ms)?,
        version: v
            .get("appVersion")
            .and_then(Value::as_str)
            .map(str::to_owned),
        launched_ms: v.get("launchedEpochMs").and_then(as_ms),
    })
}

/// Claude's own record of a profile's last quit.
#[derive(Debug, Clone)]
struct QuitMark {
    stamp_ms: i64,
    /// Taken to install an update, rather than chosen by the person.
    for_update: bool,
    /// The version that quit.
    app_version: Option<String>,
}

fn quit_mark(dir: &Path) -> Option<QuitMark> {
    let (v, mtime) = read_json(&dir.join(QUIT_MARK), MARK_MAX)?;
    Some(QuitMark {
        stamp_ms: v.get("quit_epoch_ms").and_then(as_ms).unwrap_or(mtime),
        for_update: v.get("for_update").and_then(Value::as_bool) == Some(true)
            || v.get("quit_cause").and_then(Value::as_str) == Some("update"),
        app_version: v
            .get("quit_app_version")
            .and_then(Value::as_str)
            .map(str::to_owned),
    })
}

/// When Claude saved its windows to come back to, unless the person quit.
fn stealth_relaunch_ms(dir: &Path) -> Option<i64> {
    let (v, mtime) = read_json(&dir.join(STEALTH), STEALTH_MAX)?;
    (v.get("userQuit").and_then(Value::as_bool) != Some(true)).then_some(mtime)
}

type Print = [Option<(i64, u64)>; 3];

/// Metadata only, no reads: whether anything has started on the default profile.
fn fingerprint(dir: &Path) -> Print {
    [RUNNING_MARK, LAUNCH_MARK, "Cookies"].map(|name| {
        let meta = std::fs::symlink_metadata(dir.join(name)).ok()?;
        Some((mtime_ms(&meta).unwrap_or(0), meta.len()))
    })
}

fn fresh(stamp: i64, now: i64, past: i64) -> bool {
    stamp >= now - past && stamp <= now + FRESH_FUTURE_MS
}

/// The one candidate, or none: between two, CASE does not guess.
fn only<T>(mut found: Vec<T>) -> Option<T> {
    if found.len() == 1 { found.pop() } else { None }
}

/// The same folder, also when one of the two paths reaches it through a link.
fn same_profile_dir(a: &Path, b: &Path) -> bool {
    a == b
        || matches!(
            (std::fs::canonicalize(a), std::fs::canonicalize(b)),
            (Ok(x), Ok(y)) if x == y
        )
}

/// Whether the person has added the default profile to CASE as an account.
fn registers_default(accounts: &[Account], default: &Path) -> bool {
    accounts.iter().any(|a| same_profile_dir(&a.dir, default))
}

fn same_pids(a: &[String], b: &[String]) -> bool {
    let (mut a, mut b) = (a.to_vec(), b.to_vec());
    a.sort();
    b.sort();
    a == b
}

/// A default instance started before the quit it is meant to follow is one
/// the person already had open.
fn launched_before(default_mark: Option<&Running>, stamp: i64) -> bool {
    default_mark
        .and_then(|m| m.launched_ms)
        .is_some_and(|t| t < stamp - CAUSAL_SLACK_MS)
}

// ------------------------------------------------------------------ host ---

/// The setting as of this moment. accounts.json says the same once a save
/// lands; this one is seen by a pass already under way, between its steps.
static LIVE: AtomicBool = AtomicBool::new(true);

pub fn set_live_enabled(on: bool) {
    LIVE.store(on, Ordering::SeqCst);
}

pub fn live_enabled() -> bool {
    LIVE.load(Ordering::SeqCst)
}

/// Everything the watcher asks of the machine, so tests can answer instead.
pub trait Host {
    fn now_ms(&self) -> i64;
    /// A clock that only moves forward, for bounding how long the lock is held.
    fn mono_ms(&self) -> u64;
    /// The setting and the account list, read together.
    fn config(&self) -> (bool, Vec<Account>);
    /// The setting this instant, without a file read.
    fn still_enabled(&self) -> bool;
    fn default_dir(&self) -> PathBuf;
    fn claude_installed(&self) -> bool;
    fn pid_alive(&self, pid: i64) -> bool;
    /// Claude main processes with the default profile's files open, `limit`
    /// on each helper. Expensive.
    fn pids(&self, dir: &Path, limit: Duration) -> Vec<String>;
    /// Claude main processes an account's profile might be held by, erring on
    /// the side of more, `limit` on each helper. Expensive.
    fn account_pids(&self, dir: &Path, limit: Duration) -> Vec<String>;
    /// ShipIt still at work on the bundle.
    fn updater_busy(&self) -> bool;
    /// When ShipIt last wrote its log, which it does as it launches Claude.
    /// None if it never ran.
    fn shipit_launch_ms(&self) -> Option<i64>;
    /// Whether the default profile's cookie store holds a claude.ai session,
    /// or cannot be shown not to.
    fn default_has_session_cookie(&self, default_dir: &Path) -> bool;
    /// An unfinished sync, or sync state that cannot be vouched for.
    fn sync_unfinished(&self) -> bool;
    /// Ask exactly these processes on `dir` to quit, and nothing if the
    /// profile is no longer held by exactly them.
    fn quit(&self, dir: &Path, pids: &[String]) -> Result<(), String>;
    fn sleep(&self, d: Duration);
    fn launch(&self, account: &Account) -> Result<(), ()>;
}

#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    Idle,
    /// Something to do, not yet safe to do it. Tried again next tick.
    Waiting(&'static str),
    /// A switch, sync or archive holds the operation lock. Tried again next tick.
    Busy,
    Restored(String),
    /// Tried and stopped short. Never tried again for this event.
    Abandoned(&'static str),
}

/// An isolated account's own instance, last seen alive.
struct Seen {
    dir: PathBuf,
    version: Option<String>,
    alive_ms: i64,
}

type Key = (String, i64);

#[derive(Default)]
pub struct Watch {
    seen: HashMap<String, Seen>,
    default_print: Option<Print>,
    pending_until: i64,
    /// Whether the default profile has had its first look since watching
    /// began: whatever is open then is older than anything seen later.
    bootstrapped: bool,
    /// The default-profile processes and when they were first seen.
    default_since: Option<(Vec<String>, i64)>,
    /// (account id, event time): each update event is acted on once, whatever
    /// came of it.
    attempted: HashSet<Key>,
    /// The default-profile process each update event first found. Its
    /// relaunch, if any; any other process is someone else's.
    bound_pid: HashMap<Key, String>,
    /// Default-profile processes already asked to quit, and when.
    asked: HashMap<String, i64>,
    last_attempt: Option<i64>,
    /// Until when ShipIt, last seen at work, may still be relaunching.
    updater_grace_until: i64,
}

impl Watch {
    pub fn tick<H: Host>(&mut self, host: &H, lock: &Mutex<()>) -> Outcome {
        let now = host.now_ms();
        self.prune(now);
        let (enabled, accounts) = host.config();
        let default = host.default_dir();
        // A default profile the person added to CASE is theirs to keep open.
        if !enabled || registers_default(&accounts, &default) {
            // Whatever is open when watching resumes predates it.
            self.bootstrapped = false;
            return Outcome::Idle;
        }
        let isolated: Vec<&Account> = accounts
            .iter()
            .filter(|a| !same_profile_dir(&a.dir, &default))
            .collect();

        let mut alive = HashSet::new();
        for a in &isolated {
            if let Some(m) = running_mark(&a.dir).filter(|m| host.pid_alive(m.pid)) {
                alive.insert(a.id.clone());
                self.seen.insert(
                    a.id.clone(),
                    Seen {
                        dir: a.dir.clone(),
                        version: m.version,
                        alive_ms: now,
                    },
                );
            }
        }

        let default_mark = running_mark(&default).filter(|m| host.pid_alive(m.pid));
        let print = fingerprint(&default);
        let moved = self.default_print.as_ref() != Some(&print);
        if moved {
            self.default_print = Some(print);
            self.pending_until = now + PENDING_MS;
        }

        // Keep track of what runs on the default profile, and since when,
        // before any update is in view: a window opened earlier must never
        // pass for the relaunch. A process its own marker already names, and
        // that was seen before, needs no second look.
        let mut probed = None;
        if !self.bootstrapped {
            self.bootstrapped = true;
            let pids = host.pids(&default, PROBE_LIMIT);
            self.default_since =
                (!pids.is_empty()).then(|| (pids.clone(), now - FRESH_PAST_MS - 1));
            probed = Some(pids);
        } else if match &default_mark {
            Some(m) => !self.known(m.pid),
            None => moved,
        } {
            let pids = host.pids(&default, PROBE_LIMIT);
            self.observe(&pids, now);
            probed = Some(pids);
        }
        if default_mark.is_none() && now > self.pending_until {
            return Outcome::Idle;
        }

        let Some((target, stamp)) = self.event(&isolated, &alive, default_mark.as_ref(), now)
        else {
            return Outcome::Idle;
        };
        let key = (target.id.clone(), stamp);
        if self.attempted.contains(&key) {
            return Outcome::Idle;
        }
        if self.last_attempt.is_some_and(|t| now - t < COOLDOWN_MS) {
            return Outcome::Waiting("cooldown");
        }

        let pids = probed.unwrap_or_else(|| host.pids(&default, PROBE_LIMIT));
        self.observe(&pids, now);
        if pids.is_empty() {
            return Outcome::Idle;
        }
        self.pending_until = self.pending_until.max(now + PENDING_MS);
        // One process, and the one the profile's own marker names.
        let [pid] = pids.as_slice() else {
            return Outcome::Idle;
        };
        if default_mark
            .as_ref()
            .is_some_and(|m| m.pid.to_string() != *pid)
        {
            return Outcome::Idle;
        }
        if self.asked.contains_key(pid) {
            return Outcome::Idle;
        }
        // A default instance has already run and quit since the update — the
        // relaunch, closed before this looked. Whatever runs now came later.
        if quit_mark(&default).is_some_and(|q| q.stamp_ms >= stamp) {
            self.attempted.insert(key);
            return Outcome::Idle;
        }
        let since = self.default_since.as_ref().map_or(now, |(_, t)| *t);
        // Seen on the default profile before the quit it would be following.
        if since < stamp - CAUSAL_SLACK_MS {
            self.attempted.insert(key);
            return Outcome::Idle;
        }
        // Nothing is decided about a process until the profile's own marker
        // names it and says when it started.
        let Some(launched) = default_mark.as_ref().and_then(|m| m.launched_ms) else {
            return Outcome::Waiting("settling");
        };
        // The first process an update finds is its relaunch. Once that one has
        // gone, whatever replaces it was opened by someone, and this update no
        // longer explains anything.
        match self.bound_pid.get(&key) {
            None => {
                self.bound_pid.insert(key.clone(), pid.clone());
            }
            Some(bound) if bound != pid => {
                self.attempted.insert(key);
                return Outcome::Idle;
            }
            Some(_) => {}
        }
        if launched > (stamp + RELAUNCH_MS).max(self.updater_grace_until) {
            if host.updater_busy() {
                self.updater_grace_until = now + UPDATER_GRACE_MS;
                return Outcome::Waiting("updater");
            }
            self.attempted.insert(key);
            return Outcome::Idle;
        }
        if now - since < SETTLE_MS || now - launched < SETTLE_MS {
            return Outcome::Waiting("settling");
        }
        if !host.claude_installed() {
            return Outcome::Idle;
        }
        if host.updater_busy() {
            self.updater_grace_until = now + UPDATER_GRACE_MS;
            return Outcome::Waiting("updater");
        }
        // ShipIt done, its log final: it must have run after this update, and
        // launched this very instance. No log, no relaunch to speak of.
        let by_shipit = host.shipit_launch_ms().is_some_and(|shipit| {
            shipit >= stamp - CAUSAL_SLACK_MS
                && launched >= shipit.saturating_sub(SHIPIT_BEFORE_MS)
                && launched <= shipit.saturating_add(SHIPIT_AFTER_MS)
        });
        // And only a window with nobody signed in is ever closed.
        if !by_shipit || !self.signed_out(host, &default) {
            self.attempted.insert(key);
            return Outcome::Idle;
        }
        // The account must be closed, and the process about to be quit must
        // not be any account's.
        for a in &isolated {
            let held = host.account_pids(&a.dir, PROBE_LIMIT);
            if (a.id == target.id && !held.is_empty()) || held.contains(pid) {
                return Outcome::Idle;
            }
        }
        if host.sync_unfinished() {
            return Outcome::Waiting("sync");
        }
        let settled = pids.clone();

        let Ok(_operation) = lock.try_lock() else {
            return Outcome::Busy;
        };
        let budget = host.mono_ms() + LOCK_BUDGET_MS;
        let fits = |cost: u64| host.mono_ms() + cost <= budget;
        // Everything above again, now that nothing else can be switching.
        let (enabled, accounts) = host.config();
        if !enabled || registers_default(&accounts, &default) {
            return Outcome::Idle;
        }
        let Some(target) = accounts
            .iter()
            .find(|a| a.id == target.id && a.dir == target.dir)
            .cloned()
        else {
            return Outcome::Idle;
        };
        let locked = host.pids(&default, LOCKED_PROBE);
        if !same_pids(&locked, &settled) {
            // Gone, or joined by one started since: whatever it is now has not
            // been looked at, so it starts over.
            self.observe(&locked, host.now_ms());
            return Outcome::Waiting("settling");
        }
        if !host.account_pids(&target.dir, LOCKED_PROBE).is_empty()
            || host.sync_unfinished()
            || !self.signed_out(host, &default)
        {
            return Outcome::Idle;
        }
        // Only start what can be finished: the quit, its wait's last check, a
        // final probe and the launch.
        if !host.still_enabled() || !fits(QUIT_COST_MS + PROBE_COST_MS + LAUNCH_COST_MS) {
            return Outcome::Idle;
        }

        self.attempted.insert(key);
        self.last_attempt = Some(now);
        self.asked.insert(pid.clone(), now);
        if host.quit(&default, &settled).is_err() {
            return Outcome::Abandoned("quit refused");
        }
        // Signal 0 to the process asked, not lsof: free to repeat while the
        // lock is held. lsof once at the end, for anything else on the profile.
        let wait_until = (host.mono_ms() + QUIT_WAIT_MS)
            .min(budget.saturating_sub(PROBE_COST_MS + LAUNCH_COST_MS));
        while pid.parse::<i64>().is_ok_and(|p| host.pid_alive(p)) {
            if host.mono_ms() + QUIT_POLL.as_millis() as u64 > wait_until {
                return Outcome::Abandoned("default still running");
            }
            host.sleep(QUIT_POLL);
        }
        if !fits(PROBE_COST_MS + LAUNCH_COST_MS) {
            return Outcome::Abandoned("too slow");
        }
        if !host.pids(&default, LOCKED_PROBE).is_empty() {
            return Outcome::Abandoned("default still running");
        }
        let (enabled, accounts) = host.config();
        if !enabled
            || !host.still_enabled()
            || registers_default(&accounts, &default)
            || !accounts
                .iter()
                .any(|a| a.id == target.id && a.dir == target.dir)
        {
            return Outcome::Abandoned("turned off");
        }
        if !fits(LAUNCH_COST_MS) {
            return Outcome::Abandoned("too slow");
        }
        if host.launch(&target).is_err() {
            return Outcome::Abandoned("launch failed");
        }
        Outcome::Restored(target.id)
    }

    /// Whether the default profile is signed out, by both of Claude's own
    /// records of it. Anything unreadable counts as signed in.
    fn signed_out<H: Host>(&self, host: &H, default: &Path) -> bool {
        let config = default.join("config.json");
        let window_signed_in = match std::fs::symlink_metadata(&config) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(false),
            _ => read_json(&config, CONFIG_MAX).map(|(v, _)| {
                v.get("windowSizeWasSignedIn").and_then(Value::as_bool) == Some(true)
            }),
        };
        window_signed_in == Some(false) && !host.default_has_session_cookie(default)
    }

    /// Whether this process was already seen on the default profile.
    fn known(&self, pid: i64) -> bool {
        self.default_since
            .as_ref()
            .is_some_and(|(seen, _)| seen.contains(&pid.to_string()))
    }

    /// Record what holds the default profile now, keeping the first-seen time
    /// of the same processes.
    fn observe(&mut self, pids: &[String], now: i64) {
        match &self.default_since {
            _ if pids.is_empty() => self.default_since = None,
            Some((seen, _)) if same_pids(seen, pids) => {}
            _ => self.default_since = Some((pids.to_vec(), now)),
        }
    }

    /// Which account the update took away, if exactly one can be named.
    fn event(
        &self,
        isolated: &[&Account],
        alive: &HashSet<String>,
        default_mark: Option<&Running>,
        now: i64,
    ) -> Option<(Account, i64)> {
        let quits: Vec<(&Account, QuitMark)> = isolated
            .iter()
            .filter_map(|a| Some((*a, quit_mark(&a.dir)?)))
            .collect();
        let primary: Vec<&(&Account, QuitMark)> = quits
            .iter()
            .filter(|(_, m)| m.for_update && fresh(m.stamp_ms, now, FRESH_PAST_MS))
            .collect();
        if !primary.is_empty() {
            let (a, m) = only(primary)?;
            if launched_before(default_mark, m.stamp_ms) {
                return None;
            }
            // An update relaunches on a different version than the one that quit.
            let new_version = default_mark.and_then(|d| d.version.as_deref());
            if m.app_version
                .as_deref()
                .zip(new_version)
                .is_some_and(|(old, new)| old == new)
            {
                return None;
            }
            return Some(((*a).clone(), m.stamp_ms));
        }

        // For a Claude that stops writing the quit marker: an account seen
        // running moments ago, gone now, with windows saved for a relaunch the
        // person did not ask for, and a default profile on a newer version.
        let new_version = default_mark?.version.as_deref()?;
        let fallback: Vec<(Account, i64)> = isolated
            .iter()
            .filter(|a| !alive.contains(&a.id))
            .filter_map(|a| {
                let seen = self.seen.get(&a.id)?;
                let recent = seen.dir == a.dir && fresh(seen.alive_ms, now, FALLBACK_MS);
                let upgraded = seen.version.as_deref().is_some_and(|v| v != new_version);
                if !recent || !upgraded {
                    return None;
                }
                let t = stealth_relaunch_ms(&a.dir)?;
                if !fresh(t, now, FALLBACK_MS) || launched_before(default_mark, t) {
                    return None;
                }
                // A recent quit Claude recorded as not for an update overrules
                // what the saved windows suggest.
                let vetoed = quits.iter().any(|(q, m)| {
                    q.id == a.id
                        && !m.for_update
                        && (m.stamp_ms >= t - VETO_SLACK_MS
                            || fresh(m.stamp_ms, now, FRESH_PAST_MS))
                });
                (!vetoed).then(|| ((*a).clone(), t))
            })
            .collect();
        only(fallback)
    }

    /// Forget what can no longer matter: an event outside every freshness
    /// window can never be chosen again, so its key has done its job.
    fn prune(&mut self, now: i64) {
        let horizon = now - FRESH_PAST_MS - FRESH_FUTURE_MS - 60_000;
        self.attempted.retain(|(_, t)| *t >= horizon);
        self.bound_pid.retain(|(_, t), _| *t >= horizon);
        self.asked.retain(|_, t| *t >= horizon);
        self.seen
            .retain(|_, s| s.alive_ms >= now - FALLBACK_MS - FRESH_FUTURE_MS);
    }
}

// ---------------------------------------------------------------- system ---

#[cfg(target_os = "macos")]
struct System;

#[cfg(target_os = "macos")]
impl Host for System {
    fn now_ms(&self) -> i64 {
        crate::now_ms()
    }

    fn mono_ms(&self) -> u64 {
        static START: std::sync::LazyLock<std::time::Instant> =
            std::sync::LazyLock::new(std::time::Instant::now);
        START.elapsed().as_millis() as u64
    }

    fn still_enabled(&self) -> bool {
        live_enabled()
    }

    fn config(&self) -> (bool, Vec<Account>) {
        let c = crate::store::load();
        (
            c.settings.restore_after_claude_update,
            c.accounts().to_vec(),
        )
    }

    fn default_dir(&self) -> PathBuf {
        crate::default_profile()
    }

    fn claude_installed(&self) -> bool {
        crate::platform::claude_installed()
    }

    fn pid_alive(&self, pid: i64) -> bool {
        // 0 and negatives address process groups, not a process.
        pid > 0 && pid <= i64::from(i32::MAX) && unsafe { libc::kill(pid as libc::pid_t, 0) } == 0
    }

    fn pids(&self, dir: &Path, limit: Duration) -> Vec<String> {
        crate::platform::open_pids_for_profile_timeout(dir, limit)
    }

    fn account_pids(&self, dir: &Path, limit: Duration) -> Vec<String> {
        crate::platform::pids_for_profile_timeout(dir, limit)
    }

    fn updater_busy(&self) -> bool {
        let ps = crate::platform::run("/bin/ps", &["-xo", "comm="], crate::platform::secs(4));
        // Unknown counts as busy: waiting a tick costs nothing.
        !ps.ok
            || ps.out.lines().any(|l| {
                l.trim().ends_with(
                    "/Claude.app/Contents/Frameworks/Squirrel.framework/Resources/ShipIt",
                )
            })
    }

    fn shipit_launch_ms(&self) -> Option<i64> {
        let log = dirs::home_dir()?
            .join("Library/Caches/com.anthropic.claudefordesktop.ShipIt/ShipIt_stderr.log");
        match std::fs::symlink_metadata(log) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            // Present but not a plain file, or unreadable: a launch long ago,
            // which matches no relaunch.
            Ok(m) if m.file_type().is_file() => Some(mtime_ms(&m).unwrap_or(0)),
            _ => Some(0),
        }
    }

    fn default_has_session_cookie(&self, default_dir: &Path) -> bool {
        let cookies = default_dir.join("Cookies");
        match std::fs::symlink_metadata(&cookies) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return false,
            Ok(m) if m.file_type().is_file() => {}
            _ => return true,
        }
        // Read-only, and only whether the row exists: no cookie value leaves
        // the database. Fails closed on any error, a lock included.
        let out = crate::platform::run(
            "/usr/bin/sqlite3",
            &[
                std::ffi::OsStr::new("-readonly"),
                cookies.as_os_str(),
                std::ffi::OsStr::new("SELECT 1 FROM cookies WHERE name='sessionKey' LIMIT 1;"),
            ],
            crate::platform::secs(1),
        );
        !out.ok || !out.out.trim().is_empty()
    }

    fn sync_unfinished(&self) -> bool {
        crate::local_sync::sync_blocking_or_unverified()
    }

    fn quit(&self, dir: &Path, pids: &[String]) -> Result<(), String> {
        crate::platform::quit_profile_pids(dir, pids, &live_enabled).map(|_| ())
    }

    fn sleep(&self, d: Duration) {
        std::thread::sleep(d);
    }

    // The same account going back to the folder it just left, so none of the
    // cross-account sync a switch runs applies.
    fn launch(&self, a: &Account) -> Result<(), ()> {
        if !live_enabled() {
            return Err(());
        }
        crate::touch(&a.id);
        let _ = crate::health::backup_index(a, &crate::store::backup_root());
        let _ = std::fs::create_dir_all(&a.dir);
        crate::platform::launch_claude_with_timeout(
            &a.dir,
            false,
            Duration::from_millis(LAUNCH_COST_MS),
        )
        .map_err(|_| ())
    }
}

#[cfg(target_os = "macos")]
pub fn start(app: tauri::AppHandle) {
    set_live_enabled(crate::store::settings().restore_after_claude_update);
    std::thread::spawn(move || {
        let mut watch = Watch::default();
        loop {
            std::thread::sleep(TICK);
            if let Outcome::Restored(_) = watch.tick(&System, &crate::store::OPERATION_LOCK) {
                crate::changed(&app);
            }
        }
    });
}

/// Only the Mac build relaunches through ShipIt.
#[cfg(not(target_os = "macos"))]
pub fn start(_app: tauri::AppHandle) {}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::cell::{Cell, RefCell};

    const NEW: &str = "19.9903.1";
    const OLD: &str = "19.9902.0";

    struct Fake {
        now: Cell<i64>,
        mono: Cell<u64>,
        /// The wall clock runs backwards while the watcher sleeps.
        rewind: Cell<bool>,
        enabled: Cell<bool>,
        /// The in-memory switch, which can be off before the file says so.
        live: Cell<bool>,
        accounts: RefCell<Vec<Account>>,
        default: PathBuf,
        alive: RefCell<HashSet<i64>>,
        running: RefCell<HashMap<PathBuf, Vec<String>>>,
        exits_on_quit: Cell<bool>,
        disable_on_quit: Cell<bool>,
        launch_ok: Cell<bool>,
        sync_pending: Cell<bool>,
        updater_busy_ticks: Cell<u32>,
        default_probes: Cell<usize>,
        account_probes: Cell<usize>,
        /// On this probe of the default profile, its process is replaced by
        /// a new one with this pid.
        swap: Cell<Option<(usize, i64)>>,
        /// When ShipIt last wrote its log. Unset: 1.5 s before whatever the
        /// default profile's marker says it launched, as ShipIt does.
        shipit: Cell<Option<Option<i64>>>,
        session_cookie: Cell<bool>,
        /// From this probe of the default profile on, a session cookie shows.
        cookie_from_probe: Cell<Option<usize>>,
        /// After the quit request, every probe costs this much.
        quit_slows_probes_ms: Cell<u64>,
        /// What each lsof costs on the monotonic clock.
        probe_cost_ms: Cell<u64>,
        /// The default window takes this long to close once asked.
        exit_after_ms: Cell<Option<u64>>,
        dies_at: Cell<Option<u64>>,
        sleeps: Cell<u32>,
        calls: RefCell<Vec<String>>,
    }

    impl Host for Fake {
        fn now_ms(&self) -> i64 {
            self.now.get()
        }
        fn mono_ms(&self) -> u64 {
            self.mono.get()
        }
        fn config(&self) -> (bool, Vec<Account>) {
            (self.enabled.get(), self.accounts.borrow().clone())
        }
        fn still_enabled(&self) -> bool {
            self.enabled.get() && self.live.get()
        }
        fn default_dir(&self) -> PathBuf {
            self.default.clone()
        }
        fn claude_installed(&self) -> bool {
            true
        }
        fn pid_alive(&self, pid: i64) -> bool {
            self.alive.borrow().contains(&pid)
        }
        fn pids(&self, dir: &Path, _: Duration) -> Vec<String> {
            assert_eq!(
                dir, self.default,
                "open-file probe is for the default profile"
            );
            self.default_probes.set(self.default_probes.get() + 1);
            self.mono.set(self.mono.get() + self.probe_cost_ms.get());
            if let Some((at, pid)) = self.swap.get()
                && at == self.default_probes.get()
            {
                for old in self.running.borrow().get(dir).into_iter().flatten() {
                    self.alive.borrow_mut().remove(&old.parse().unwrap());
                }
                self.relaunch_default(pid);
            }
            self.running.borrow().get(dir).cloned().unwrap_or_default()
        }
        fn account_pids(&self, dir: &Path, _: Duration) -> Vec<String> {
            self.account_probes.set(self.account_probes.get() + 1);
            self.running.borrow().get(dir).cloned().unwrap_or_default()
        }
        fn shipit_launch_ms(&self) -> Option<i64> {
            self.shipit.get().unwrap_or_else(|| {
                running_mark(&self.default)
                    .and_then(|m| m.launched_ms)
                    .map(|t| t - 1_500)
            })
        }
        fn default_has_session_cookie(&self, dir: &Path) -> bool {
            assert_eq!(dir, self.default);
            self.session_cookie.get()
                || self
                    .cookie_from_probe
                    .get()
                    .is_some_and(|n| self.default_probes.get() >= n)
        }
        fn updater_busy(&self) -> bool {
            let busy = self.updater_busy_ticks.get();
            self.updater_busy_ticks.set(busy.saturating_sub(1));
            busy > 0
        }
        fn sync_unfinished(&self) -> bool {
            self.sync_pending.get()
        }
        fn quit(&self, dir: &Path, pids: &[String]) -> Result<(), String> {
            assert_eq!(dir, self.default, "only the default profile is ever quit");
            assert_eq!(
                self.running.borrow().get(dir).map(Vec::as_slice),
                Some(pids),
                "only the processes decided about"
            );
            self.calls
                .borrow_mut()
                .push(format!("quit_default:{}", pids.join(",")));
            if self.disable_on_quit.get() {
                self.enabled.set(false);
            }
            self.probe_cost_ms
                .set(self.probe_cost_ms.get() + self.quit_slows_probes_ms.get());
            if let Some(ms) = self.exit_after_ms.get() {
                self.dies_at.set(Some(self.mono.get() + ms));
            } else if self.exits_on_quit.get() {
                self.close_default();
            }
            Ok(())
        }
        fn sleep(&self, d: Duration) {
            self.sleeps.set(self.sleeps.get() + 1);
            assert!(self.sleeps.get() < 1_000, "a wait that never gives up");
            let ms = d.as_millis() as i64;
            self.mono.set(self.mono.get() + ms as u64);
            let wall = if self.rewind.get() { -ms } else { ms };
            self.now.set(self.now.get() + wall);
            if self.dies_at.get().is_some_and(|t| t <= self.mono.get()) {
                self.dies_at.set(None);
                self.close_default();
            }
        }
        fn launch(&self, a: &Account) -> Result<(), ()> {
            self.calls
                .borrow_mut()
                .push(format!("launch_isolated:{}", a.id));
            if !self.launch_ok.get() {
                return Err(());
            }
            self.running
                .borrow_mut()
                .insert(a.dir.clone(), vec!["900".into()]);
            Ok(())
        }
    }

    impl Fake {
        fn close_default(&self) {
            let gone = self.running.borrow_mut().remove(&self.default);
            for p in gone.into_iter().flatten() {
                self.alive.borrow_mut().remove(&p.parse().unwrap());
            }
        }
        fn step(&self, ms: i64) {
            self.now.set(self.now.get() + ms);
            self.mono.set(self.mono.get() + ms as u64);
        }
        fn calls(&self) -> Vec<String> {
            self.calls.borrow().clone()
        }
        fn dir(&self, id: &str) -> PathBuf {
            let a = self.accounts.borrow();
            a.iter().find(|a| a.id == id).unwrap().dir.clone()
        }
        /// ShipIt's relaunch: Claude on the default profile, a newer version.
        fn relaunch_default(&self, pid: i64) {
            put(
                &self.default,
                RUNNING_MARK,
                json!({ "pid": pid, "appVersion": NEW, "launchedEpochMs": self.now.get() - 1_000 }),
            );
            self.alive.borrow_mut().insert(pid);
            self.running
                .borrow_mut()
                .insert(self.default.clone(), vec![pid.to_string()]);
        }
        /// A default window with no running marker, its cookies just written.
        fn open_unmarked_default(&self, pid: i64) {
            std::fs::write(self.default.join("Cookies"), self.now.get().to_string()).unwrap();
            self.alive.borrow_mut().insert(pid);
            self.running
                .borrow_mut()
                .insert(self.default.clone(), vec![pid.to_string()]);
        }
        fn update_quit(&self, id: &str, at: i64) {
            put(
                &self.dir(id),
                QUIT_MARK,
                json!({ "for_update": true, "quit_cause": "update", "quit_app_version": OLD, "quit_epoch_ms": at }),
            );
        }
        fn person_quit(&self, id: &str, at: i64) {
            put(
                &self.dir(id),
                QUIT_MARK,
                json!({ "for_update": false, "quit_cause": "person", "quit_app_version": OLD, "quit_epoch_ms": at }),
            );
        }
    }

    fn put(dir: &Path, name: &str, v: Value) {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(dir.join(name), serde_json::to_vec(&v).unwrap()).unwrap();
    }

    fn account(id: &str, dir: PathBuf) -> Account {
        let mut a = crate::store::new_account(id, dir);
        a.id = id.into();
        a
    }

    /// Two isolated accounts and an empty default profile, nothing running.
    fn scene() -> Fake {
        let root = crate::platform::temp_dir("case-update-relaunch-").unwrap();
        let default = root.join("Claude");
        std::fs::create_dir_all(&default).unwrap();
        let accounts = ["work", "home"]
            .map(|id| {
                let dir = root.join(format!("Claude-{id}"));
                std::fs::create_dir_all(&dir).unwrap();
                account(id, dir)
            })
            .to_vec();
        Fake {
            now: Cell::new(crate::now_ms()),
            mono: Cell::new(1_000_000),
            rewind: Cell::new(false),
            enabled: Cell::new(true),
            live: Cell::new(true),
            accounts: RefCell::new(accounts),
            default,
            alive: RefCell::default(),
            running: RefCell::default(),
            exits_on_quit: Cell::new(true),
            disable_on_quit: Cell::new(false),
            launch_ok: Cell::new(true),
            sync_pending: Cell::new(false),
            updater_busy_ticks: Cell::new(0),
            default_probes: Cell::new(0),
            account_probes: Cell::new(0),
            swap: Cell::new(None),
            shipit: Cell::new(None),
            session_cookie: Cell::new(false),
            cookie_from_probe: Cell::new(None),
            quit_slows_probes_ms: Cell::new(0),
            probe_cost_ms: Cell::new(0),
            exit_after_ms: Cell::new(None),
            dies_at: Cell::new(None),
            sleeps: Cell::new(0),
            calls: RefCell::default(),
        }
    }

    /// A watcher that has had its first look, with nothing on the default
    /// profile: CASE running well before any update.
    fn watching(f: &Fake, lock: &Mutex<()>) -> Watch {
        let mut w = Watch::default();
        assert_eq!(w.tick(f, lock), Outcome::Idle);
        w
    }

    /// Tick as the background thread would, until something other than the
    /// settling delay comes back.
    fn run(w: &mut Watch, f: &Fake, lock: &Mutex<()>) -> Outcome {
        for _ in 0..6 {
            f.step(TICK.as_millis() as i64);
            match w.tick(f, lock) {
                Outcome::Waiting("settling") => continue,
                other => return other,
            }
        }
        panic!("never settled");
    }

    /// Twelve ticks that must all leave everything alone.
    fn stays_idle(w: &mut Watch, f: &Fake, lock: &Mutex<()>) {
        for _ in 0..12 {
            f.step(TICK.as_millis() as i64);
            assert_eq!(w.tick(f, lock), Outcome::Idle);
        }
        assert!(f.calls().is_empty(), "{:?}", f.calls());
    }

    /// The common case: the account quit for an update moments ago and ShipIt
    /// relaunched on the default profile.
    fn updated(f: &Fake) {
        f.update_quit("work", f.now.get() - 8_000);
        f.relaunch_default(200);
    }

    #[test]
    fn an_update_quit_reopens_that_account_after_closing_the_default_window() {
        for mark in [
            json!({ "for_update": true, "quit_cause": "update", "quit_app_version": OLD }),
            json!({ "quit_cause": "update" }),
            json!({ "for_update": true }),
        ] {
            let f = scene();
            let lock = Mutex::new(());
            let mut w = watching(&f, &lock);
            let mut mark = mark;
            mark["quit_epoch_ms"] = json!(f.now.get() - 8_000);
            put(&f.dir("work"), QUIT_MARK, mark);
            f.relaunch_default(200);
            assert_eq!(w.tick(&f, &lock), Outcome::Waiting("settling"));
            assert!(f.calls().is_empty(), "nothing before Electron has settled");
            assert_eq!(run(&mut w, &f, &lock), Outcome::Restored("work".into()));
            assert_eq!(f.calls(), ["quit_default:200", "launch_isolated:work"]);
        }
    }

    #[test]
    fn a_quit_the_person_chose_never_closes_the_default_window() {
        let f = scene();
        let lock = Mutex::new(());
        let mut w = watching(&f, &lock);
        f.person_quit("work", f.now.get() - 8_000);
        f.relaunch_default(200);
        stays_idle(&mut w, &f, &lock);
        assert_eq!(
            f.account_probes.get(),
            0,
            "no evidence, no lsof on accounts"
        );
        assert_eq!(
            f.default_probes.get(),
            2,
            "the first look, and one for a process its marker names that was not seen before"
        );
    }

    #[test]
    fn an_update_quit_older_than_five_minutes_is_not_evidence() {
        let f = scene();
        let lock = Mutex::new(());
        let mut w = watching(&f, &lock);
        f.update_quit("work", f.now.get() + 2_500 - 300_001);
        f.relaunch_default(200);
        f.step(2_500);
        assert_eq!(w.tick(&f, &lock), Outcome::Idle);

        // Without its own timestamp, the file's age decides.
        put(
            &f.dir("work"),
            QUIT_MARK,
            json!({ "for_update": true, "quit_cause": "update" }),
        );
        let old = std::time::SystemTime::now() - Duration::from_secs(600);
        std::fs::File::options()
            .write(true)
            .open(f.dir("work").join(QUIT_MARK))
            .unwrap()
            .set_modified(old)
            .unwrap();
        stays_idle(&mut w, &f, &lock);
    }

    #[test]
    fn a_default_window_that_was_open_before_the_update_is_left_open() {
        // Its marker says it started before the account quit for its update.
        let f = scene();
        let lock = Mutex::new(());
        let mut w = watching(&f, &lock);
        f.update_quit("work", f.now.get() - 8_000);
        f.relaunch_default(200);
        put(
            &f.default,
            RUNNING_MARK,
            json!({ "pid": 200, "appVersion": NEW, "launchedEpochMs": f.now.get() - 60_000 }),
        );
        stays_idle(&mut w, &f, &lock);

        // On the very version that quit: not a relaunch after an update.
        let f = scene();
        let mut w = watching(&f, &lock);
        put(
            &f.dir("work"),
            QUIT_MARK,
            json!({ "for_update": true, "quit_app_version": NEW, "quit_epoch_ms": f.now.get() - 8_000 }),
        );
        f.relaunch_default(200);
        stays_idle(&mut w, &f, &lock);
    }

    #[test]
    fn an_unmarked_window_open_when_watching_began_is_never_taken_for_the_relaunch() {
        // CASE starts after the update quit, with a default window already up
        // and nothing to say when it opened.
        let f = scene();
        f.update_quit("work", f.now.get() - 20_000);
        f.open_unmarked_default(200);
        let lock = Mutex::new(());
        let mut w = Watch::default();
        assert_eq!(w.tick(&f, &lock), Outcome::Idle);
        assert_eq!(
            f.default_probes.get(),
            1,
            "the first look happens regardless"
        );
        f.open_unmarked_default(200);
        stays_idle(&mut w, &f, &lock);
    }

    #[test]
    fn an_unmarked_window_opened_before_the_update_keeps_its_earlier_first_sighting() {
        let f = scene();
        let lock = Mutex::new(());
        let mut w = watching(&f, &lock);
        f.step(2_500);
        f.open_unmarked_default(200);
        assert_eq!(w.tick(&f, &lock), Outcome::Idle);
        f.step(60_000);
        f.update_quit("work", f.now.get() - 3_000);
        f.open_unmarked_default(200);
        stays_idle(&mut w, &f, &lock);
    }

    #[test]
    fn a_default_window_that_turns_up_long_after_the_update_is_someone_elses() {
        let f = scene();
        let lock = Mutex::new(());
        let mut w = watching(&f, &lock);
        f.update_quit("work", f.now.get() - 100_000);
        f.relaunch_default(200);
        stays_idle(&mut w, &f, &lock);

        // Unless ShipIt is seen still at work: then it may be the relaunch.
        let f = scene();
        let mut w = watching(&f, &lock);
        f.update_quit("work", f.now.get() - 100_000);
        f.relaunch_default(200);
        f.updater_busy_ticks.set(1);
        assert_eq!(run(&mut w, &f, &lock), Outcome::Waiting("updater"));
        assert_eq!(run(&mut w, &f, &lock), Outcome::Restored("work".into()));
    }

    #[test]
    fn a_default_profile_added_to_case_is_never_closed() {
        let f = scene();
        f.accounts
            .borrow_mut()
            .push(account("main", f.default.clone()));
        updated(&f);
        stays_idle(&mut Watch::default(), &f, &Mutex::new(()));
    }

    #[cfg(unix)]
    #[test]
    fn a_default_profile_added_through_a_symlink_is_never_closed() {
        let f = scene();
        let link = f.default.parent().unwrap().join("Claude-link");
        std::os::unix::fs::symlink(&f.default, &link).unwrap();
        f.accounts.borrow_mut().push(account("main", link));
        updated(&f);
        stays_idle(&mut Watch::default(), &f, &Mutex::new(()));
        assert_eq!(f.default_probes.get() + f.account_probes.get(), 0);
    }

    #[test]
    fn the_setting_turned_off_leaves_everything_alone() {
        let f = scene();
        f.enabled.set(false);
        updated(&f);
        stays_idle(&mut Watch::default(), &f, &Mutex::new(()));
        assert_eq!(f.default_probes.get() + f.account_probes.get(), 0);
    }

    #[test]
    fn each_update_is_acted_on_once_whatever_came_of_it() {
        // The default window ignores the quit request.
        let f = scene();
        f.exits_on_quit.set(false);
        let lock = Mutex::new(());
        let mut w = watching(&f, &lock);
        updated(&f);
        let before = f.now.get();
        assert_eq!(
            run(&mut w, &f, &lock),
            Outcome::Abandoned("default still running")
        );
        assert!(f.now.get() - before < 2 * 2_500 + QUIT_WAIT_MS as i64 + 500);
        for _ in 0..40 {
            f.step(2_500);
            assert_eq!(w.tick(&f, &lock), Outcome::Idle);
        }
        assert_eq!(f.calls(), ["quit_default:200"]);

        // The account fails to open, and the default profile comes back.
        let f = scene();
        f.launch_ok.set(false);
        let mut w = watching(&f, &lock);
        updated(&f);
        assert_eq!(run(&mut w, &f, &lock), Outcome::Abandoned("launch failed"));
        f.step(40_000);
        f.relaunch_default(201);
        for _ in 0..20 {
            f.step(2_500);
            assert_eq!(w.tick(&f, &lock), Outcome::Idle);
        }
        assert_eq!(f.calls(), ["quit_default:200", "launch_isolated:work"]);

        // Restored, then the person opens the default Claude on purpose.
        let f = scene();
        let mut w = watching(&f, &lock);
        updated(&f);
        assert_eq!(run(&mut w, &f, &lock), Outcome::Restored("work".into()));
        f.running.borrow_mut().remove(&f.dir("work"));
        f.step(40_000);
        f.relaunch_default(202);
        for _ in 0..20 {
            f.step(2_500);
            assert_eq!(w.tick(&f, &lock), Outcome::Idle);
        }
        assert_eq!(f.calls(), ["quit_default:200", "launch_isolated:work"]);
    }

    #[test]
    fn the_lock_is_let_go_on_a_clock_that_cannot_be_set_back() {
        let f = scene();
        f.exits_on_quit.set(false);
        f.rewind.set(true);
        let lock = Mutex::new(());
        let mut w = watching(&f, &lock);
        updated(&f);
        let mono = f.mono.get();
        assert_eq!(
            run(&mut w, &f, &lock),
            Outcome::Abandoned("default still running")
        );
        assert!(f.mono.get() - mono <= 2 * 2_500 + QUIT_WAIT_MS + 250);
        assert!(lock.try_lock().is_ok());
    }

    #[test]
    fn a_busy_operation_lock_defers_without_spending_the_event() {
        let f = scene();
        let lock = Mutex::new(());
        let mut w = watching(&f, &lock);
        updated(&f);
        {
            let _switching = lock.lock().unwrap();
            assert_eq!(run(&mut w, &f, &lock), Outcome::Busy);
            assert!(f.calls().is_empty());
        }
        assert_eq!(run(&mut w, &f, &lock), Outcome::Restored("work".into()));
    }

    #[test]
    fn a_default_process_replaced_before_the_lock_is_never_quit() {
        let f = scene();
        let lock = Mutex::new(());
        let mut w = watching(&f, &lock);
        updated(&f);
        assert_eq!(w.tick(&f, &lock), Outcome::Waiting("settling"));
        // The next tick settles on 200; the look under the lock finds 201.
        f.swap.set(Some((f.default_probes.get() + 2, 201)));
        f.step(2_500);
        assert_eq!(w.tick(&f, &lock), Outcome::Waiting("settling"));
        // 201 is not the relaunch this update produced, however long it runs.
        stays_idle(&mut w, &f, &lock);
    }

    #[test]
    fn a_window_opened_after_the_relaunch_closed_itself_is_left_open() {
        let f = scene();
        let lock = Mutex::new(());
        let mut w = watching(&f, &lock);
        updated(&f);
        assert_eq!(w.tick(&f, &lock), Outcome::Waiting("settling"));
        // The person closes the signed-out window, then opens Claude again.
        f.running.borrow_mut().remove(&f.default);
        f.alive.borrow_mut().remove(&200);
        f.step(2_500);
        assert_eq!(w.tick(&f, &lock), Outcome::Idle);
        f.step(5_000);
        f.relaunch_default(201);
        stays_idle(&mut w, &f, &lock);
    }

    #[test]
    fn only_a_single_default_process_named_by_its_marker_is_quit() {
        let f = scene();
        let lock = Mutex::new(());
        let mut w = watching(&f, &lock);
        updated(&f);
        f.running
            .borrow_mut()
            .insert(f.default.clone(), vec!["200".into(), "300".into()]);
        stays_idle(&mut w, &f, &lock);

        let f = scene();
        let mut w = watching(&f, &lock);
        updated(&f);
        f.running
            .borrow_mut()
            .insert(f.default.clone(), vec!["300".into()]);
        stays_idle(&mut w, &f, &lock);
    }

    #[test]
    fn a_default_process_that_an_account_also_holds_is_not_quit() {
        let f = scene();
        let lock = Mutex::new(());
        let mut w = watching(&f, &lock);
        updated(&f);
        f.running
            .borrow_mut()
            .insert(f.dir("home"), vec!["200".into()]);
        assert_eq!(run(&mut w, &f, &lock), Outcome::Idle);
        stays_idle(&mut w, &f, &lock);
    }

    #[test]
    fn a_busy_updater_defers_and_the_next_tick_still_restores() {
        // The default profile's files stop moving after the first look.
        let f = scene();
        let lock = Mutex::new(());
        let mut w = watching(&f, &lock);
        updated(&f);
        f.updater_busy_ticks.set(1);
        assert_eq!(run(&mut w, &f, &lock), Outcome::Waiting("updater"));
        assert!(f.calls().is_empty());
        assert_eq!(run(&mut w, &f, &lock), Outcome::Restored("work".into()));
        assert_eq!(f.calls(), ["quit_default:200", "launch_isolated:work"]);
    }

    /// Ticks in which nothing may be quit or launched, whatever they answer.
    fn never_acts(w: &mut Watch, f: &Fake, lock: &Mutex<()>) {
        for _ in 0..12 {
            f.step(TICK.as_millis() as i64);
            let outcome = w.tick(f, lock);
            assert!(
                matches!(outcome, Outcome::Idle | Outcome::Waiting(_)),
                "{outcome:?}"
            );
        }
        assert!(f.calls().is_empty(), "{:?}", f.calls());
    }

    #[test]
    fn a_default_process_its_marker_does_not_name_with_a_start_time_is_waited_on() {
        let f = scene();
        let lock = Mutex::new(());
        let mut w = watching(&f, &lock);
        f.update_quit("work", f.now.get() - 8_000);
        f.open_unmarked_default(200);
        never_acts(&mut w, &f, &lock);

        let f = scene();
        let mut w = watching(&f, &lock);
        f.update_quit("work", f.now.get() - 8_000);
        f.relaunch_default(200);
        put(
            &f.default,
            RUNNING_MARK,
            json!({ "pid": 200, "appVersion": NEW }),
        );
        never_acts(&mut w, &f, &lock);
        // Once the marker lands, the relaunch is followed as usual.
        f.relaunch_default(200);
        assert_eq!(run(&mut w, &f, &lock), Outcome::Restored("work".into()));
    }

    #[test]
    fn a_relaunch_that_already_quit_spends_the_update() {
        // ShipIt's 200 was closed before the first look; the person then
        // opened 201 from the Dock.
        let f = scene();
        let lock = Mutex::new(());
        let mut w = watching(&f, &lock);
        f.update_quit("work", f.now.get() - 8_000);
        put(
            &f.default,
            QUIT_MARK,
            json!({ "for_update": false, "quit_cause": "person", "quit_epoch_ms": f.now.get() - 4_000 }),
        );
        f.relaunch_default(201);
        stays_idle(&mut w, &f, &lock);

        // A default quit from before the update says nothing about it.
        let f = scene();
        let mut w = watching(&f, &lock);
        put(
            &f.default,
            QUIT_MARK,
            json!({ "quit_cause": "person", "quit_epoch_ms": f.now.get() - 600_000 }),
        );
        updated(&f);
        assert_eq!(run(&mut w, &f, &lock), Outcome::Restored("work".into()));
    }

    #[test]
    fn the_relaunch_has_to_match_shipits_own_launch() {
        // ShipIt launched it moments ago, after the update.
        let f = scene();
        let lock = Mutex::new(());
        let mut w = watching(&f, &lock);
        updated(&f);
        f.shipit.set(Some(Some(f.now.get() - 3_000)));
        assert_eq!(run(&mut w, &f, &lock), Outcome::Restored("work".into()));

        // Each way of not matching, alone.
        let unmatched: [(&str, i64, Option<i64>); 4] = [
            // ShipIt last ran before this update; the launch would pass.
            ("before the update", -3_000, Some(-5_500)),
            // Opened from the Dock well after ShipIt finished.
            ("long after ShipIt", -30_000, Some(-25_000)),
            // Started before ShipIt got to launching anything.
            ("before ShipIt", -8_000, Some(-400)),
            // ShipIt never wrote its log at all.
            ("no ShipIt log", -8_000, None),
        ];
        for (why, quit, shipit) in unmatched {
            let f = scene();
            let mut w = watching(&f, &lock);
            f.update_quit("work", f.now.get() + quit);
            f.relaunch_default(200);
            f.shipit.set(Some(shipit.map(|s| f.now.get() + s)));
            assert_eq!(run(&mut w, &f, &lock), Outcome::Idle, "{why}");
            stays_idle(&mut w, &f, &lock);
        }
    }

    #[test]
    fn only_a_signed_out_default_window_is_ever_closed() {
        let lock = Mutex::new(());
        let signed_out = scene();
        let mut w = watching(&signed_out, &lock);
        put(
            &signed_out.default,
            "config.json",
            json!({ "windowSizeWasSignedIn": false }),
        );
        updated(&signed_out);
        assert_eq!(
            run(&mut w, &signed_out, &lock),
            Outcome::Restored("work".into())
        );

        type Prepare<'a> = &'a dyn Fn(&Fake);
        let cases: [(&str, Prepare); 4] = [
            ("signed in, by its window state", &|f| {
                put(
                    &f.default,
                    "config.json",
                    json!({ "windowSizeWasSignedIn": true }),
                )
            }),
            ("a config that cannot be read", &|f| {
                std::fs::write(f.default.join("config.json"), "{ not json").unwrap()
            }),
            ("signed in, by its session cookie", &|f| {
                f.session_cookie.set(true)
            }),
            ("a config reached through a link", &|f| {
                let real = f.default.parent().unwrap().join("config-elsewhere.json");
                put(
                    real.parent().unwrap(),
                    "config-elsewhere.json",
                    json!({ "windowSizeWasSignedIn": false }),
                );
                #[cfg(unix)]
                std::os::unix::fs::symlink(&real, f.default.join("config.json")).unwrap();
                #[cfg(not(unix))]
                std::fs::write(f.default.join("config.json"), "{ not json").unwrap();
            }),
        ];
        for (why, prepare) in cases {
            let f = scene();
            let mut w = watching(&f, &lock);
            updated(&f);
            prepare(&f);
            assert_eq!(run(&mut w, &f, &lock), Outcome::Idle, "{why}");
            stays_idle(&mut w, &f, &lock);
        }

        // Signed in between the last look and the lock.
        let f = scene();
        let mut w = watching(&f, &lock);
        updated(&f);
        assert_eq!(w.tick(&f, &lock), Outcome::Waiting("settling"));
        f.cookie_from_probe.set(Some(f.default_probes.get() + 2));
        never_acts(&mut w, &f, &lock);
    }

    #[test]
    fn the_operation_lock_is_held_for_a_bounded_pass() {
        // Closes in three seconds: well within the wait, and the launch follows.
        let f = scene();
        f.exit_after_ms.set(Some(3_000));
        let lock = Mutex::new(());
        let mut w = watching(&f, &lock);
        updated(&f);
        assert_eq!(run(&mut w, &f, &lock), Outcome::Restored("work".into()));

        // Longer than the four seconds the wait allows.
        let f = scene();
        f.exit_after_ms.set(Some(4_500));
        let mut w = watching(&f, &lock);
        updated(&f);
        assert_eq!(
            run(&mut w, &f, &lock),
            Outcome::Abandoned("default still running")
        );

        // A probe under the lock so slow that quit, final probe and launch
        // would no longer fit: nothing is started, and nothing spent.
        let f = scene();
        let mut w = watching(&f, &lock);
        updated(&f);
        assert_eq!(w.tick(&f, &lock), Outcome::Waiting("settling"));
        f.probe_cost_ms.set(1_200);
        f.step(2_500);
        assert_eq!(w.tick(&f, &lock), Outcome::Idle);
        assert!(f.calls().is_empty());
        f.probe_cost_ms.set(0);
        assert_eq!(run(&mut w, &f, &lock), Outcome::Restored("work".into()));

        // The final probe overran its share: no time left for the launch.
        let f = scene();
        f.exit_after_ms.set(Some(500));
        f.quit_slows_probes_ms.set(7_000);
        let mut w = watching(&f, &lock);
        updated(&f);
        assert_eq!(run(&mut w, &f, &lock), Outcome::Abandoned("too slow"));
        assert_eq!(f.calls(), ["quit_default:200"]);
    }

    #[test]
    fn the_switch_turned_off_mid_pass_stops_it() {
        // Off while waiting for the default window to close: nothing reopens.
        let f = scene();
        f.disable_on_quit.set(true);
        let lock = Mutex::new(());
        let mut w = watching(&f, &lock);
        updated(&f);
        assert_eq!(run(&mut w, &f, &lock), Outcome::Abandoned("turned off"));
        assert_eq!(f.calls(), ["quit_default:200"]);

        // Off in memory before the file says so: nothing is quit, and the
        // event is not spent.
        let f = scene();
        f.live.set(false);
        let mut w = watching(&f, &lock);
        updated(&f);
        assert_eq!(run(&mut w, &f, &lock), Outcome::Idle);
        assert!(f.calls().is_empty());
        f.live.set(true);
        assert_eq!(run(&mut w, &f, &lock), Outcome::Restored("work".into()));
    }

    #[test]
    fn the_live_switch_reads_back_what_was_set() {
        set_live_enabled(false);
        assert!(!live_enabled());
        set_live_enabled(true);
        assert!(live_enabled());
    }

    #[test]
    fn nothing_happens_while_the_account_runs_or_a_sync_is_unfinished() {
        let f = scene();
        let lock = Mutex::new(());
        let mut w = watching(&f, &lock);
        updated(&f);
        f.running
            .borrow_mut()
            .insert(f.dir("work"), vec!["300".into()]);
        assert_eq!(run(&mut w, &f, &lock), Outcome::Idle);
        f.running.borrow_mut().remove(&f.dir("work"));
        f.sync_pending.set(true);
        assert_eq!(run(&mut w, &f, &lock), Outcome::Waiting("sync"));
        assert!(f.calls().is_empty());
        f.sync_pending.set(false);
        assert_eq!(run(&mut w, &f, &lock), Outcome::Restored("work".into()));
    }

    #[test]
    fn two_accounts_that_both_quit_for_an_update_are_not_guessed_between() {
        let f = scene();
        let lock = Mutex::new(());
        let mut w = watching(&f, &lock);
        let t = f.now.get() - 8_000;
        f.update_quit("work", t);
        f.update_quit("home", t + 1);
        f.relaunch_default(200);
        stays_idle(&mut w, &f, &lock);
        f.person_quit("home", t + 1);
        assert_eq!(run(&mut w, &f, &lock), Outcome::Restored("work".into()));
    }

    #[cfg(unix)]
    #[test]
    fn evidence_behind_a_symlink_is_ignored() {
        let f = scene();
        let lock = Mutex::new(());
        let mut w = watching(&f, &lock);
        let real = f.default.parent().unwrap().join("elsewhere");
        put(
            &real,
            QUIT_MARK,
            json!({ "for_update": true, "quit_epoch_ms": f.now.get() - 8_000 }),
        );
        std::os::unix::fs::symlink(real.join(QUIT_MARK), f.dir("work").join(QUIT_MARK)).unwrap();
        f.relaunch_default(200);
        stays_idle(&mut w, &f, &lock);
        assert!(quit_mark(&f.dir("work")).is_none());
        assert!(quit_mark(&real).is_some());

        // An oversized marker reads as absent too.
        put(&real, "big", json!({ "pad": "x".repeat(70 * 1024) }));
        assert!(read_json(&real.join("big"), MARK_MAX).is_none());
    }

    /// The account seen running on the old version, then gone, and the default
    /// profile up on a newer one — with no update quit marker to say why.
    fn fallback_scene(
        stealth: Value,
        default_version: &str,
        prepare: impl Fn(&Fake),
    ) -> (Fake, Outcome) {
        let f = scene();
        put(
            &f.dir("work"),
            RUNNING_MARK,
            json!({ "pid": 100, "appVersion": OLD, "launchedEpochMs": f.now.get() - 600_000 }),
        );
        f.alive.borrow_mut().insert(100);
        let lock = Mutex::new(());
        let mut w = watching(&f, &lock);

        f.alive.borrow_mut().remove(&100);
        f.now.set(crate::now_ms() + 1_000);
        put(&f.dir("work"), STEALTH, stealth);
        f.relaunch_default(200);
        put(
            &f.default,
            RUNNING_MARK,
            json!({ "pid": 200, "appVersion": default_version, "launchedEpochMs": f.now.get() - 1_000 }),
        );
        prepare(&f);
        let mut last = Outcome::Idle;
        for _ in 0..4 {
            f.step(2_500);
            last = w.tick(&f, &lock);
            if !matches!(last, Outcome::Waiting(_) | Outcome::Idle) {
                break;
            }
        }
        (f, last)
    }

    #[test]
    fn without_a_quit_marker_a_relaunch_the_person_did_not_ask_for_is_followed() {
        let (f, outcome) = fallback_scene(json!({ "history": ["/chat/1"] }), NEW, |_| {});
        assert_eq!(outcome, Outcome::Restored("work".into()));
        assert_eq!(f.calls(), ["quit_default:200", "launch_isolated:work"]);

        let (f, outcome) = fallback_scene(
            json!({ "history": ["/chat/1"], "userQuit": true }),
            NEW,
            |_| {},
        );
        assert_eq!(outcome, Outcome::Idle, "the person quit");
        assert!(f.calls().is_empty());

        let (f, outcome) = fallback_scene(json!({ "history": [] }), OLD, |_| {});
        assert_eq!(outcome, Outcome::Idle, "no version change, no update");
        assert!(f.calls().is_empty());
    }

    #[test]
    fn a_recorded_quit_by_the_person_vetoes_the_fallback() {
        let (f, outcome) = fallback_scene(json!({ "history": ["/chat/1"] }), NEW, |f| {
            f.person_quit("work", f.now.get() - 1_000)
        });
        assert_eq!(outcome, Outcome::Idle);
        assert!(f.calls().is_empty());

        // A person's quit from long before this session does not count.
        let (f, outcome) = fallback_scene(json!({ "history": ["/chat/1"] }), NEW, |f| {
            f.person_quit("work", f.now.get() - 3_600_000)
        });
        assert_eq!(outcome, Outcome::Restored("work".into()));
        assert_eq!(f.calls(), ["quit_default:200", "launch_isolated:work"]);
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_stealth_relaunch_is_not_fallback_evidence() {
        let f = scene();
        let real = f.default.parent().unwrap().join("elsewhere");
        put(&real, STEALTH, json!({ "history": [] }));
        std::os::unix::fs::symlink(real.join(STEALTH), f.dir("work").join(STEALTH)).unwrap();
        assert!(stealth_relaunch_ms(&f.dir("work")).is_none());
        assert!(stealth_relaunch_ms(&real).is_some());
    }
}
