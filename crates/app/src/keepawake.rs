//! Keep the computer awake while agents run and it's plugged in.
//!
//! "Agents run" is [`AppState::active_work_count`] — the same count the quit
//! guard uses (card runs, PR reviews, sessions; previews are not work). The
//! block is only held on AC power, so a laptop closed into a bag on battery
//! still sleeps.
//!
//! - **Linux:** a `systemd-inhibit --what=sleep:handle-lid-switch` child
//!   wrapping `cat` on a pipe we own. Dropping our end (or Usine dying — the
//!   pipe is `O_CLOEXEC`, so nothing else holds it) ends `cat`, which ends
//!   `systemd-inhibit` and frees the logind lock. logind then re-checks the
//!   lid and suspends if it's closed.
//! - **macOS:** `caffeinate -s -w <pid>`: system sleep is prevented on AC
//!   only, and the assertion goes when Usine does. It can't hold off sleep on
//!   lid close — that needs admin rights.
//! - Elsewhere: nothing, reported as unsupported.

use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use dioxus::prelude::*;
use futures::channel::mpsc::UnboundedReceiver;
use futures::StreamExt;

use crate::state::AppState;

/// What the Settings line and the usage-bar chip show.
#[derive(Clone, Debug, PartialEq)]
pub enum AwakeStatus {
    /// The setting is off.
    Disabled,
    /// No agents running (and the grace period is over).
    Idle,
    /// Agents running, but on battery — the computer may sleep.
    OnBattery,
    /// The block is held.
    Holding,
    /// This platform has no way to hold it.
    Unsupported(&'static str),
    /// Holding it failed; not retried until the work changes.
    Failed(String),
}

pub static KEEP_AWAKE: GlobalSignal<AwakeStatus> = Signal::global(|| AwakeStatus::Idle);

/// How often power and the held child are re-checked.
const POLL: Duration = Duration::from_secs(5);
/// How long the block outlives the last piece of work. Pipeline hand-offs
/// (implement → validation → review) can drop the count to 0 for a moment;
/// with the lid closed, releasing then would suspend at once.
const GRACE: Duration = Duration::from_secs(60);

/// The live block, kept here so [`release_now`] can free it on exit.
static HELD: Mutex<Option<Inhibitor>> = Mutex::new(None);

/// Drive the block from the app's work count and the setting.
pub fn use_keep_awake(state: AppState) {
    let want = use_memo(move || {
        let enabled = state.settings.read().keep_awake;
        (enabled, enabled && state.active_work_count() > 0)
    });
    let tx = use_coroutine(controller);
    use_effect(move || tx.send(want()));
}

/// Free the block now — on quit, ahead of the process exiting (which would
/// free it anyway).
pub fn release_now() {
    let held = HELD.lock().ok().and_then(|mut h| h.take());
    if let Some(mut inhibitor) = held {
        inhibitor.release_sync();
    }
}

async fn controller(mut rx: UnboundedReceiver<(bool, bool)>) {
    let mut enabled = false;
    let mut work = false;
    let mut work_ended: Option<Instant> = None;
    // Set when holding failed; cleared when the work changes or once nothing
    // needs holding, so a missing binary or a polkit refusal can't turn into
    // a spawn loop.
    let mut failed: Option<AwakeStatus> = None;
    loop {
        match tokio::time::timeout(POLL, rx.next()).await {
            Ok(Some((e, w))) => {
                if work && !w {
                    work_ended = Some(Instant::now());
                }
                if w {
                    work_ended = None;
                }
                // Turning the setting off releases at once, no grace.
                if !e {
                    work_ended = None;
                }
                enabled = e;
                work = w;
                failed = None;
            }
            Ok(None) => {
                release().await;
                return;
            }
            Err(_) => {}
        }
        reconcile(enabled, work, &mut work_ended, &mut failed).await;
    }
}

async fn reconcile(
    enabled: bool,
    work: bool,
    work_ended: &mut Option<Instant>,
    failed: &mut Option<AwakeStatus>,
) {
    let now = Instant::now();
    if work_ended.is_some_and(|t| now - t >= GRACE) {
        *work_ended = None;
    }
    let needed = work || work_ended.is_some();
    // Nothing left to hold for: a stale failure would otherwise linger in
    // Settings after the grace period until the next run starts.
    if !needed {
        *failed = None;
    }
    // Only look at power while it matters.
    let on_ac = if needed {
        on_ac().await.unwrap_or(true)
    } else {
        true
    };
    let hold = should_hold(work, *work_ended, on_ac, now);

    // A held child that exited on its own (no logind, polkit said no…).
    if let Some(mut inhibitor) = take_held() {
        match inhibitor.exited().await {
            Some(err) => {
                tracing::warn!("keep-awake: {err}");
                *failed = Some(AwakeStatus::Failed(err));
            }
            None => put_held(inhibitor),
        }
    }

    let status = if !enabled {
        release().await;
        AwakeStatus::Disabled
    } else if let Some(f) = failed.clone() {
        release().await;
        f
    } else if !hold {
        release().await;
        if needed && !on_ac {
            AwakeStatus::OnBattery
        } else {
            AwakeStatus::Idle
        }
    } else if is_held() {
        AwakeStatus::Holding
    } else {
        match Inhibitor::acquire().await {
            Ok(inhibitor) => {
                put_held(inhibitor);
                AwakeStatus::Holding
            }
            Err(AcquireError::Unsupported(why)) => {
                *failed = Some(AwakeStatus::Unsupported(why));
                AwakeStatus::Unsupported(why)
            }
            Err(AcquireError::Failed(err)) => {
                tracing::warn!("keep-awake: {err}");
                let status = AwakeStatus::Failed(err);
                *failed = Some(status.clone());
                status
            }
        }
    };
    if *KEEP_AWAKE.peek() != status {
        *KEEP_AWAKE.write() = status;
    }
}

fn take_held() -> Option<Inhibitor> {
    HELD.lock().ok().and_then(|mut h| h.take())
}

fn put_held(inhibitor: Inhibitor) {
    if let Ok(mut h) = HELD.lock() {
        *h = Some(inhibitor);
    }
}

fn is_held() -> bool {
    HELD.lock().map(|h| h.is_some()).unwrap_or(false)
}

async fn release() {
    if let Some(inhibitor) = take_held() {
        inhibitor.release().await;
    }
}

/// Whether to hold the block: only on AC, while work runs or within
/// [`GRACE`] of it ending.
fn should_hold(work: bool, work_ended: Option<Instant>, on_ac: bool, now: Instant) -> bool {
    on_ac && (work || work_ended.is_some_and(|t| now.saturating_duration_since(t) < GRACE))
}

/// Whether the machine runs on AC power; `None` when unknown (treated as AC).
async fn on_ac() -> Option<bool> {
    #[cfg(target_os = "linux")]
    {
        on_ac_sysfs(Path::new("/sys/class/power_supply"))
    }
    #[cfg(target_os = "macos")]
    {
        let out = tokio::process::Command::new("pmset")
            .args(["-g", "batt"])
            .output()
            .await
            .ok()?;
        parse_pmset_batt(&String::from_utf8_lossy(&out.stdout))
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        None
    }
}

/// AC from a `/sys/class/power_supply`-shaped tree: any non-battery supply
/// online (Mains, USB, USB_C…) means AC; so does having no system battery at
/// all (a desktop). Device-scoped batteries (a wireless mouse) don't count.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn on_ac_sysfs(root: &Path) -> Option<bool> {
    let read = |dir: &Path, name: &str| {
        std::fs::read_to_string(dir.join(name))
            .map(|s| s.trim().to_string())
            .unwrap_or_default()
    };
    let mut has_battery = false;
    for entry in std::fs::read_dir(root).ok()?.flatten() {
        let dir = entry.path();
        let kind = read(&dir, "type");
        if kind.is_empty() {
            continue;
        }
        if kind == "Battery" {
            if read(&dir, "scope") != "Device" {
                has_battery = true;
            }
        } else if read(&dir, "online") == "1" {
            return Some(true);
        }
    }
    Some(!has_battery)
}

/// `pmset -g batt`'s first line: "Now drawing from 'AC Power'" or
/// "'Battery Power'".
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn parse_pmset_batt(out: &str) -> Option<bool> {
    let first = out.lines().next()?;
    if first.contains("'AC Power'") {
        Some(true)
    } else if first.contains("'Battery Power'") {
        Some(false)
    } else {
        None
    }
}

enum AcquireError {
    #[cfg_attr(any(target_os = "linux", target_os = "macos"), allow(dead_code))]
    Unsupported(&'static str),
    Failed(String),
}

/// A held sleep block; [`Inhibitor::release`] (or dropping it — the child is
/// `kill_on_drop`) frees it.
struct Inhibitor {
    #[cfg_attr(not(any(target_os = "linux", target_os = "macos")), allow(dead_code))]
    child: tokio::process::Child,
}

impl Inhibitor {
    async fn acquire() -> Result<Inhibitor, AcquireError> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            use std::process::Stdio;
            #[cfg(target_os = "linux")]
            let mut cmd = {
                let mut cmd = tokio::process::Command::new("systemd-inhibit");
                cmd.args([
                    "--what=sleep:handle-lid-switch",
                    "--mode=block",
                    // Never pop a polkit password dialog from the background:
                    // a refusal exits at once and surfaces as Failed.
                    "--no-ask-password",
                    "--who=Usine",
                    "--why=Agents are running",
                    "cat",
                ])
                .stdin(Stdio::piped());
                cmd
            };
            #[cfg(target_os = "macos")]
            let mut cmd = {
                let mut cmd = tokio::process::Command::new("caffeinate");
                cmd.args(["-s", "-w", &std::process::id().to_string()])
                    .stdin(Stdio::null());
                cmd
            };
            cmd.stdout(Stdio::null())
                .stderr(Stdio::piped())
                .kill_on_drop(true);
            let child = cmd.spawn().map_err(|e| {
                AcquireError::Failed(format!(
                    "couldn't start {:?}: {e}",
                    cmd.as_std().get_program()
                ))
            })?;
            let mut inhibitor = Inhibitor { child };
            // A refusal (polkit, no logind) exits at once: catch it here
            // rather than flashing "Active" until the next poll.
            tokio::time::sleep(Duration::from_millis(300)).await;
            match inhibitor.exited().await {
                Some(err) => Err(AcquireError::Failed(err)),
                None => Ok(inhibitor),
            }
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            Err(AcquireError::Unsupported("not supported on this platform"))
        }
    }

    /// `Some(reason)` if the child has exited — the block is gone.
    async fn exited(&mut self) -> Option<String> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            use tokio::io::AsyncReadExt;
            let status = match self.child.try_wait() {
                Ok(None) => return None,
                Ok(Some(status)) => status.to_string(),
                Err(e) => e.to_string(),
            };
            let mut stderr = String::new();
            if let Some(mut err) = self.child.stderr.take() {
                let _ =
                    tokio::time::timeout(Duration::from_secs(1), err.read_to_string(&mut stderr))
                        .await;
            }
            let stderr = stderr.trim();
            Some(if stderr.is_empty() {
                format!("the sleep block ended ({status})")
            } else {
                stderr.to_string()
            })
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            None
        }
    }

    /// Free the block, letting the child exit on its own first.
    async fn release(mut self) {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            // Linux: EOF on `cat` ends `systemd-inhibit` cleanly.
            drop(self.child.stdin.take());
            #[cfg(target_os = "macos")]
            let _ = self.child.start_kill();
            if tokio::time::timeout(Duration::from_secs(2), self.child.wait())
                .await
                .is_err()
            {
                let _ = self.child.start_kill();
                let _ = self.child.wait().await;
            }
        }
    }

    /// Free the block without awaiting (on quit). Killing `systemd-inhibit`
    /// closes its lock fd, which is what frees the lock.
    fn release_sync(&mut self) {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            drop(self.child.stdin.take());
            let _ = self.child.start_kill();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn holds_only_on_ac_while_working_or_within_grace() {
        let now = Instant::now();
        assert!(should_hold(true, None, true, now));
        assert!(!should_hold(true, None, false, now));
        assert!(should_hold(
            false,
            Some(now - Duration::from_secs(30)),
            true,
            now
        ));
        assert!(!should_hold(
            false,
            Some(now - Duration::from_secs(61)),
            true,
            now
        ));
        assert!(!should_hold(
            false,
            Some(now - Duration::from_secs(30)),
            false,
            now
        ));
        assert!(!should_hold(false, None, true, now));
    }

    fn supply(root: &Path, name: &str, files: &[(&str, &str)]) {
        let dir = root.join(name);
        std::fs::create_dir_all(&dir).unwrap();
        for (file, value) in files {
            std::fs::write(dir.join(file), format!("{value}\n")).unwrap();
        }
    }

    #[test]
    fn unplugged_laptop_is_on_battery() {
        let tmp = tempfile::tempdir().unwrap();
        supply(tmp.path(), "AC", &[("type", "Mains"), ("online", "0")]);
        supply(
            tmp.path(),
            "BAT0",
            &[("type", "Battery"), ("scope", "System")],
        );
        assert_eq!(on_ac_sysfs(tmp.path()), Some(false));
    }

    #[test]
    fn plugged_mains_is_ac() {
        let tmp = tempfile::tempdir().unwrap();
        supply(
            tmp.path(),
            "macsmc-ac",
            &[("type", "Mains"), ("online", "1")],
        );
        supply(tmp.path(), "macsmc-battery", &[("type", "Battery")]);
        assert_eq!(on_ac_sysfs(tmp.path()), Some(true));
    }

    #[test]
    fn usb_power_is_ac() {
        let tmp = tempfile::tempdir().unwrap();
        supply(
            tmp.path(),
            "ucsi-source-psy",
            &[("type", "USB"), ("online", "1")],
        );
        supply(tmp.path(), "BAT0", &[("type", "Battery")]);
        assert_eq!(on_ac_sysfs(tmp.path()), Some(true));
    }

    #[test]
    fn no_battery_is_ac() {
        let tmp = tempfile::tempdir().unwrap();
        assert_eq!(on_ac_sysfs(tmp.path()), Some(true));
    }

    #[test]
    fn a_device_battery_alone_is_ac() {
        let tmp = tempfile::tempdir().unwrap();
        supply(
            tmp.path(),
            "hidpp_battery_0",
            &[("type", "Battery"), ("scope", "Device")],
        );
        assert_eq!(on_ac_sysfs(tmp.path()), Some(true));
    }

    #[test]
    fn missing_tree_is_unknown() {
        assert_eq!(on_ac_sysfs(Path::new("/nonexistent/power_supply")), None);
    }

    #[test]
    fn pmset_output_is_parsed() {
        assert_eq!(
            parse_pmset_batt(
                "Now drawing from 'AC Power'\n -InternalBattery-0 (id=1)\t100%; charged; 0:00 remaining present: true\n"
            ),
            Some(true)
        );
        assert_eq!(
            parse_pmset_batt(
                "Now drawing from 'Battery Power'\n -InternalBattery-0 (id=1)\t80%; discharging; 5:12 remaining present: true\n"
            ),
            Some(false)
        );
        assert_eq!(parse_pmset_batt("garbage"), None);
        assert_eq!(parse_pmset_batt(""), None);
    }

    /// Takes and frees a real logind lock; needs a session with logind, so
    /// run it by hand: `cargo test -p usine-app keepawake -- --ignored`.
    #[cfg(target_os = "linux")]
    #[tokio::test(flavor = "current_thread")]
    #[ignore]
    async fn a_real_lock_is_taken_and_freed() {
        let listed = || {
            let out = std::process::Command::new("systemd-inhibit")
                .arg("--list")
                .output()
                .unwrap();
            String::from_utf8_lossy(&out.stdout).contains("Agents are running")
        };
        let inhibitor = match Inhibitor::acquire().await {
            Ok(i) => i,
            Err(AcquireError::Failed(e)) => panic!("{e}"),
            Err(AcquireError::Unsupported(e)) => panic!("{e}"),
        };
        assert!(listed());
        inhibitor.release().await;
        assert!(!listed());
    }
}
