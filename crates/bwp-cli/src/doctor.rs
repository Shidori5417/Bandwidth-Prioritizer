//! Diagnostic checks for `bwp doctor`.
//!
//! Reports privilege level, configuration status, IPC / engine reachability, and
//! WinDivert SDK availability in a single command.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use bwp_core::config::resolve_config_path;
use bwp_core::ipc::{IpcCommand, IpcResponse};
use bwp_core::manager::ConfigManager;
use bwp_core::pid::{is_process_running, read_pid};

#[cfg(target_os = "windows")]
use bwp_core::ipc::windows::{PIPE_NAME, connect_client, is_elevated};

#[cfg(target_os = "linux")]
use bwp_core::ipc::linux::{SOCKET_PATH, connect_client};

/// Outcome severity of a single diagnostic check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckStatus {
    /// Check passed.
    Ok,
    /// Non-fatal caveat (for example, engine stopped or optional SDK absent).
    Warn,
    /// Actionable problem (for example, invalid config or denied IPC access).
    Fail,
}

impl CheckStatus {
    fn tag(self) -> &'static str {
        match self {
            Self::Ok => "OK  ",
            Self::Warn => "WARN",
            Self::Fail => "FAIL",
        }
    }
}

/// A single diagnostic finding shown by `bwp doctor`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckItem {
    /// Short label identifying the subsystem checked.
    pub name: &'static str,
    /// Pass/warn/fail classification.
    pub status: CheckStatus,
    /// Human-readable explanation.
    pub detail: String,
}

/// Runs all diagnostic checks and prints the formatted report to stdout.
pub async fn run_doctor() {
    let items = collect_checks().await;
    print!("{}", format_report(&items));
}

/// Collects live environment checks for the current host.
async fn collect_checks() -> Vec<CheckItem> {
    let mut items = Vec::new();
    items.push(check_platform());
    items.push(check_privileges());

    let config_path = resolve_config_path();
    items.push(check_config(&config_path));

    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf));
    let windivert_env = std::env::var_os("WINDIVERT_PATH").map(PathBuf::from);
    items.push(check_windivert(
        exe_dir.as_deref(),
        windivert_env.as_deref(),
    ));

    items.push(check_pid_file());
    items.push(check_ipc().await);
    items
}

fn check_platform() -> CheckItem {
    if cfg!(target_os = "windows") {
        CheckItem {
            name: "Platform",
            status: CheckStatus::Ok,
            detail: format!("{} ({})", std::env::consts::OS, std::env::consts::ARCH),
        }
    } else {
        CheckItem {
            name: "Platform",
            status: CheckStatus::Warn,
            detail: format!(
                "{} ({}) — bwp-engine only runs on Windows",
                std::env::consts::OS,
                std::env::consts::ARCH
            ),
        }
    }
}

#[cfg(target_os = "windows")]
fn check_privileges() -> CheckItem {
    match is_elevated() {
        Ok(true) => CheckItem {
            name: "Privileges",
            status: CheckStatus::Ok,
            detail: "Administrator (elevated token)".to_string(),
        },
        Ok(false) => CheckItem {
            name: "Privileges",
            status: CheckStatus::Warn,
            detail: "Not elevated — run as Administrator for IPC, service control, and WinDivert"
                .to_string(),
        },
        Err(e) => CheckItem {
            name: "Privileges",
            status: CheckStatus::Fail,
            detail: format!("Failed to query process elevation: {e}"),
        },
    }
}

#[cfg(not(target_os = "windows"))]
fn check_privileges() -> CheckItem {
    CheckItem {
        name: "Privileges",
        status: CheckStatus::Warn,
        detail: "Elevation check is Windows-only".to_string(),
    }
}

/// Validates the configuration file at `path`.
pub fn check_config(path: &Path) -> CheckItem {
    if !path.exists() {
        return CheckItem {
            name: "Config",
            status: CheckStatus::Warn,
            detail: format!(
                "{} not found (engine will use built-in defaults)",
                path.display()
            ),
        };
    }

    match ConfigManager::new(path) {
        Ok(mgr) => {
            let cfg = mgr.get_shared_config().load_full();
            CheckItem {
                name: "Config",
                status: CheckStatus::Ok,
                detail: format!(
                    "{} valid ({} critical apps, experimental_windivert={})",
                    path.display(),
                    cfg.critical_apps.len(),
                    cfg.shaping.experimental_windivert
                ),
            }
        }
        Err(e) => CheckItem {
            name: "Config",
            status: CheckStatus::Fail,
            detail: format!("{} failed to parse: {e}", path.display()),
        },
    }
}

/// Checks whether the optional WinDivert runtime files are present next to the binary
/// or in `WINDIVERT_PATH`.
pub fn check_windivert(exe_dir: Option<&Path>, windivert_env: Option<&Path>) -> CheckItem {
    let has_runtime =
        |dir: &Path| dir.join("WinDivert.dll").is_file() && dir.join("WinDivert64.sys").is_file();

    if let Some(dir) = exe_dir.filter(|d| has_runtime(d)) {
        return CheckItem {
            name: "WinDivert",
            status: CheckStatus::Ok,
            detail: format!(
                "WinDivert.dll and WinDivert64.sys found in {}",
                dir.display()
            ),
        };
    }

    if let Some(dir) = windivert_env {
        if has_runtime(dir) {
            return CheckItem {
                name: "WinDivert",
                status: CheckStatus::Ok,
                detail: format!(
                    "SDK found via WINDIVERT_PATH={} (copy DLL/SYS next to bwp-engine.exe for runtime)",
                    dir.display()
                ),
            };
        }
        return CheckItem {
            name: "WinDivert",
            status: CheckStatus::Warn,
            detail: format!(
                "WINDIVERT_PATH={} is set, but WinDivert.dll/WinDivert64.sys were not both found",
                dir.display()
            ),
        };
    }

    CheckItem {
        name: "WinDivert",
        status: CheckStatus::Warn,
        detail: "Optional experimental WinDivert SDK not found (default build runs without packet shaping)"
            .to_string(),
    }
}

fn check_pid_file() -> CheckItem {
    match read_pid() {
        Ok(Some(pid)) if is_process_running(pid) => CheckItem {
            name: "Engine PID",
            status: CheckStatus::Ok,
            detail: format!("Running (PID {pid})"),
        },
        Ok(Some(pid)) => CheckItem {
            name: "Engine PID",
            status: CheckStatus::Warn,
            detail: format!("Stale PID file points to exited PID {pid}"),
        },
        Ok(None) => CheckItem {
            name: "Engine PID",
            status: CheckStatus::Warn,
            detail: "No PID file found (engine not started via CLI)".to_string(),
        },
        Err(e) => CheckItem {
            name: "Engine PID",
            status: CheckStatus::Fail,
            detail: format!("Failed to read PID file: {e}"),
        },
    }
}

async fn check_ipc() -> CheckItem {
    #[cfg(target_os = "windows")]
    let endpoint = PIPE_NAME;
    #[cfg(target_os = "linux")]
    let endpoint = SOCKET_PATH;
    #[cfg(not(any(target_os = "windows", target_os = "linux")))]
    let endpoint = "unsupported";

    let mut conn = match connect_client().await {
        Ok(c) => c,
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
            return CheckItem {
                name: "IPC",
                status: CheckStatus::Fail,
                detail: format!(
                    "{endpoint}: permission denied ({e}) — run elevated as Administrator"
                ),
            };
        }
        Err(e) => {
            return CheckItem {
                name: "IPC",
                status: CheckStatus::Warn,
                detail: format!("{endpoint}: unreachable ({e}) — is bwp-engine running?"),
            };
        }
    };

    if let Err(e) = conn.send_command(&IpcCommand::Status).await {
        return CheckItem {
            name: "IPC",
            status: CheckStatus::Fail,
            detail: format!("{endpoint}: failed to send status probe: {e}"),
        };
    }

    match tokio::time::timeout(Duration::from_secs(2), conn.recv_response()).await {
        Ok(Ok(Some(IpcResponse::StatusPayload {
            state,
            active_profile,
            throttled_pids_count,
            priority_pids_count,
            ..
        }))) => CheckItem {
            name: "IPC",
            status: CheckStatus::Ok,
            detail: format!(
                "{endpoint}: connected (state={state}, profile={}, priority_pids={priority_pids_count}, throttled_pids={throttled_pids_count})",
                active_profile.as_deref().unwrap_or("None")
            ),
        },
        Ok(Ok(Some(IpcResponse::Error(msg)))) => CheckItem {
            name: "IPC",
            status: CheckStatus::Fail,
            detail: format!("{endpoint}: engine returned error: {msg}"),
        },
        Ok(Ok(_)) => CheckItem {
            name: "IPC",
            status: CheckStatus::Warn,
            detail: format!("{endpoint}: unexpected or empty response"),
        },
        Ok(Err(e)) => CheckItem {
            name: "IPC",
            status: CheckStatus::Fail,
            detail: format!("{endpoint}: read failed: {e}"),
        },
        Err(_) => CheckItem {
            name: "IPC",
            status: CheckStatus::Fail,
            detail: format!("{endpoint}: status probe timed out"),
        },
    }
}

/// Formats diagnostic items into a human-readable report.
pub fn format_report(items: &[CheckItem]) -> String {
    let mut out = String::from("Bandwidth-Prioritizer Doctor\n");
    out.push_str("----------------------------\n");
    for item in items {
        let _ = writeln!(
            out,
            "[{}] {:<12} {}",
            item.status.tag(),
            item.name,
            item.detail
        );
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static DIR_SEQ: AtomicUsize = AtomicUsize::new(0);

    fn temp_dir(tag: &str) -> PathBuf {
        let seq = DIR_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("bwp_doctor_{tag}_{}_{}", std::process::id(), seq));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn check_config_reports_missing_valid_and_invalid() {
        let dir = temp_dir("cfg");

        let missing = check_config(&dir.join("does_not_exist.toml"));
        assert_eq!(missing.status, CheckStatus::Warn);

        let valid_path = dir.join("valid.toml");
        fs::write(
            &valid_path,
            "critical_apps = [\"discord\"]\ndefault_throttle_limit_kbps = 500\n",
        )
        .unwrap();
        let valid = check_config(&valid_path);
        assert_eq!(valid.status, CheckStatus::Ok);
        assert!(valid.detail.contains("1 critical apps"));

        let bad_path = dir.join("invalid.toml");
        fs::write(&bad_path, "critical_apps = [not valid toml").unwrap();
        let bad = check_config(&bad_path);
        assert_eq!(bad.status, CheckStatus::Fail);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn check_windivert_detects_present_partial_and_absent_files() {
        let dir = temp_dir("wd");

        let absent = check_windivert(Some(&dir), None);
        assert_eq!(absent.status, CheckStatus::Warn);

        let sdk_dir = dir.join("sdk");
        fs::create_dir_all(&sdk_dir).unwrap();
        fs::write(sdk_dir.join("WinDivert.dll"), b"dll").unwrap();
        let partial = check_windivert(Some(&dir), Some(&sdk_dir));
        assert_eq!(partial.status, CheckStatus::Warn);

        fs::write(sdk_dir.join("WinDivert64.sys"), b"sys").unwrap();
        let via_env = check_windivert(Some(&dir), Some(&sdk_dir));
        assert_eq!(via_env.status, CheckStatus::Ok);
        assert!(via_env.detail.contains("WINDIVERT_PATH"));

        fs::write(dir.join("WinDivert.dll"), b"dll").unwrap();
        fs::write(dir.join("WinDivert64.sys"), b"sys").unwrap();
        let next_to_exe = check_windivert(Some(&dir), None);
        assert_eq!(next_to_exe.status, CheckStatus::Ok);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn format_report_renders_tags_and_details() {
        let report = format_report(&[
            CheckItem {
                name: "Platform",
                status: CheckStatus::Ok,
                detail: "windows".to_string(),
            },
            CheckItem {
                name: "IPC",
                status: CheckStatus::Fail,
                detail: "denied".to_string(),
            },
        ]);
        assert!(report.contains("[OK  ] Platform"));
        assert!(report.contains("[FAIL] IPC"));
        assert!(report.contains("denied"));
    }
}
