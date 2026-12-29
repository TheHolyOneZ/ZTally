use super::{Db, Mutex, RawWindow, Settings};
use std::{collections::HashSet, time::Instant};

#[derive(Default)]
pub struct Sampler {
    last: Option<(i64, Instant)>,
    #[cfg(windows)]
    cache: Option<(Instant, String, Vec<String>)>,
}

fn enabled(settings: &Settings, idle: Option<u64>, paused: bool) -> bool {
    !paused
        && (settings.runtime_idle
            || idle.unwrap_or_default() < settings.idle_threshold_s.max(30) * 1000)
}

fn valid_interval(delta: i64, elapsed: i64) -> bool {
    (1..=3000).contains(&delta) && (delta - elapsed).abs() < 250
}

fn group(name: &str) -> String {
    match name {
        "steamwebhelper" | "steamerrorreporter" => "steam",
        "discordhookhelper" | "discordhookhelper64" => "discord",
        "obs-browser-page" => "obs64",
        "firefoxcp web content" => "firefox",
        "msedgewebview2"
        | "crashpad_handler"
        | "crashreporter"
        | "chrome_proxy"
        | "werfault"
        | "conhost"
        | "dllhost"
        | "svchost"
        | "dwm"
        | "csrss"
        | "winlogon"
        | "wininit"
        | "sihost"
        | "taskhostw"
        | "fontdrvhost"
        | "ctfmon"
        | "runtimebroker"
        | "searchhost"
        | "searchapp"
        | "searchui"
        | "startmenuexperiencehost"
        | "shellexperiencehost"
        | "applicationframehost"
        | "textinputhost"
        | "lockapp"
        | "logonui"
        | "securityhealthsystray"
        | "backgroundtaskhost"
        | "systemsettingsbroker"
        | "smartscreen"
        | "audiodg"
        | "userinit"
        | "widgetservice"
        | "widgets"
        | "wudfhost"
        | "rdpclip"
        | "unsecapp"
        | "taskhost"
        | "musnotifyicon"
        | "windowspackagemanagerserver" => "",
        _ => name,
    }
    .into()
}

fn allowed(key: &str, st: &Settings) -> bool {
    !key.is_empty()
        && (key != "ztally" || st.track_self)
        && !st
            .ignored_apps
            .iter()
            .any(|a| a == key || a.eq_ignore_ascii_case(key))
}

impl Sampler {
    pub fn sample(
        &mut self,
        now: i64,
        window: Option<&RawWindow>,
        idle: Option<u64>,
        paused: bool,
        st: &Settings,
        db: &Mutex<Db>,
    ) {
        if !enabled(st, idle, paused) {
            *self = Self::default();
            return;
        }
        let at = Instant::now();
        let Some((start, last)) = self.last.replace((now, at)) else {
            return;
        };
        if !valid_interval(now - start, at.duration_since(last).as_millis() as i64) {
            #[cfg(windows)]
            {
                self.cache = None;
            }
            return;
        }
        #[cfg(windows)]
        let focus = window
            .and_then(|w| w.exe.as_deref())
            .map(crate::model::normalize_exe);
        #[cfg(not(windows))]
        let focus = window
            .cloned()
            .and_then(RawWindow::into_info)
            .map(|w| w.app_key);
        let focus = focus.as_deref().map(group).filter(|k| allowed(k, st));
        let mut apps = HashSet::new();
        #[cfg(windows)]
        if matches!(st.runtime_mode.as_str(), "open" | "running") {
            if self.cache.as_ref().is_none_or(|(t, m, _)| {
                m != &st.runtime_mode || at.duration_since(*t).as_secs() >= 3
            }) {
                self.cache = Some((
                    at,
                    st.runtime_mode.clone(),
                    enumerate(st.runtime_mode == "open"),
                ));
            }
            if let Some((_, _, names)) = &self.cache {
                apps.extend(names.iter().filter(|k| allowed(k, st)).cloned());
            }
        } else {
            self.cache = None;
        }
        apps.extend(focus.iter().cloned());
        if let Err(err) = db
            .lock()
            .record_runtime(start, now, &apps, focus.as_deref())
        {
            eprintln!("Runtime write failed: {err}");
        }
    }
}

#[cfg(windows)]
fn enumerate(open_only: bool) -> Vec<String> {
    use windows::{
        core::BOOL,
        Win32::{
            Foundation::{CloseHandle, HWND, LPARAM},
            System::{Diagnostics::ToolHelp::*, RemoteDesktop::ProcessIdToSessionId},
            UI::WindowsAndMessaging::*,
        },
    };
    unsafe extern "system" fn visit(hwnd: HWND, data: LPARAM) -> BOOL {
        unsafe {
            if IsWindowVisible(hwnd).as_bool()
                && GetWindowLongW(hwnd, GWL_EXSTYLE) & WS_EX_TOOLWINDOW.0 as i32 == 0
                && hwnd != GetShellWindow()
            {
                let mut pid = 0;
                GetWindowThreadProcessId(hwnd, Some(&mut pid));
                // EnumWindows calls synchronously while the set is alive.
                (*(data.0 as *mut HashSet<u32>)).insert(pid);
            }
        }
        BOOL(1)
    }
    let mut visible = HashSet::<u32>::new();
    let mut apps = HashSet::new();
    unsafe {
        if open_only && EnumWindows(Some(visit), LPARAM(&mut visible as *mut _ as isize)).is_err() {
            return vec![];
        }
        let mut session = 0;
        if ProcessIdToSessionId(std::process::id(), &mut session).is_err() || session == 0 {
            return vec![];
        }
        let Ok(snapshot) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else {
            return vec![];
        };
        let mut entry = PROCESSENTRY32W {
            dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        let mut ok = Process32FirstW(snapshot, &mut entry);
        while ok.is_ok() {
            let pid = entry.th32ProcessID;
            let mut sid = 0;
            if (!open_only || visible.contains(&pid))
                && ProcessIdToSessionId(pid, &mut sid).is_ok()
                && sid == session
            {
                let name = String::from_utf16_lossy(
                    entry
                        .szExeFile
                        .split(|c| *c == 0)
                        .next()
                        .unwrap_or_default(),
                );
                let key = group(&crate::model::normalize_exe(&name));
                if !key.is_empty() {
                    apps.insert(key);
                }
            }
            ok = Process32NextW(snapshot, &mut entry);
        }
        let _ = CloseHandle(snapshot);
    }
    apps.into_iter().collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn grouping_and_exclusions() {
        let keys: HashSet<_> = [
            "Firefox.exe",
            "firefox.exe",
            "steam.exe",
            "steamwebhelper.exe",
            "svchost.exe",
            "ztally.exe",
        ]
        .iter()
        .map(|n| group(&crate::model::normalize_exe(n)))
        .filter(|k| allowed(k, &Settings::default()))
        .collect();
        assert_eq!(keys, HashSet::from(["firefox".into(), "steam".into()]));
    }
    #[test]
    fn idle_pause_and_gaps() {
        let mut st: Settings = serde_json::from_str("{}").unwrap();
        assert_eq!(st.runtime_mode, "focused");
        assert!(!enabled(&st, Some(180000), false));
        st.runtime_idle = true;
        assert!(enabled(&st, Some(180000), false));
        assert!(!enabled(&st, None, true));
        assert!(valid_interval(1001, 1000));
        assert!(!valid_interval(-100, 1000));
        assert!(!valid_interval(2000, 1000));
        assert!(!valid_interval(9000, 9000));
    }
}

#[cfg(all(test, windows))]
#[test]
fn interactive_session_snapshot_includes_this_process_once() {
    let exe = std::env::current_exe().unwrap();
    let key = crate::model::normalize_exe(&exe.to_string_lossy());
    let running = enumerate(false);
    assert_eq!(running.iter().filter(|k| **k == key).count(), 1);
    let open = enumerate(true);
    assert!(!open.contains(&key));
}
