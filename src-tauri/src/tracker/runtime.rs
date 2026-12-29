use super::{Db, Mutex, Settings};
use crate::db::runtime::{RuntimeBuckets, BUCKET_MS};
use std::{collections::HashSet, time::Instant};

const FLUSH_EVERY_MS: i64 = 10_000;
#[cfg(windows)]
const ENUMERATE_EVERY_S: u64 = 3;

#[derive(Default)]
pub struct Sampler {
    last: Option<(i64, Instant)>,
    flushed: i64,
    pending: RuntimeBuckets,
    #[cfg(windows)]
    cache: Option<(Instant, String, Vec<String>)>,
}

fn valid_interval(delta: i64, elapsed: i64) -> bool {
    (1..=3000).contains(&delta) && (delta - elapsed).abs() < 250
}

pub fn group(name: &str) -> &str {
    match name {
        "steamwebhelper" | "steamerrorreporter" => "steam",
        "discordhookhelper" | "discordhookhelper64" => "discord",
        "obs-browser-page" => "obs64",
        _ => name,
    }
}

#[cfg(windows)]
const SYSTEM_PROCESSES: &[&str] = &[
    "msedgewebview2", "crashpad_handler", "crashreporter", "chrome_proxy", "werfault", "conhost", "dllhost", "svchost",
    "dwm", "csrss", "winlogon", "wininit", "sihost", "taskhostw", "taskhost", "fontdrvhost", "ctfmon", "runtimebroker",
    "searchhost", "searchapp", "searchui", "startmenuexperiencehost", "shellexperiencehost", "applicationframehost",
    "textinputhost", "lockapp", "logonui", "securityhealthsystray", "backgroundtaskhost", "systemsettingsbroker",
    "smartscreen", "audiodg", "userinit", "widgetservice", "widgets", "wudfhost", "rdpclip", "unsecapp", "musnotifyicon",
    "windowspackagemanagerserver",
];

fn allowed(key: &str, st: &Settings) -> bool {
    !key.is_empty() && (key != "ztally" || st.track_self) && !st.ignored_apps.iter().any(|a| group(&a.to_lowercase()) == key)
}

impl Sampler {
    pub fn sample(&mut self, now: i64, focus: Option<&str>, counting: bool, st: &Settings) {
        if !counting {
            self.last = None;
            return;
        }
        let at = Instant::now();
        let Some((start, last)) = self.last.replace((now, at)) else { return };
        if !valid_interval(now - start, at.duration_since(last).as_millis() as i64) {
            return;
        }
        let focus = focus.map(group).filter(|k| allowed(k, st));
        let mut apps: HashSet<String> = self.others(at, st).into_iter().filter(|k| allowed(k, st)).collect();
        apps.extend(focus.map(str::to_owned));
        self.add(start, now, &apps, focus);
    }

    #[cfg(windows)]
    fn others(&mut self, at: Instant, st: &Settings) -> Vec<String> {
        let mode = st.runtime_mode.as_str();
        if !matches!(mode, "open" | "running") {
            self.cache = None;
            return vec![];
        }
        let fresh = self.cache.as_ref().is_some_and(|(t, m, _)| m == mode && at.duration_since(*t).as_secs() < ENUMERATE_EVERY_S);
        if !fresh {
            self.cache = Some((at, mode.into(), enumerate(mode == "open")));
        }
        self.cache.as_ref().map(|(_, _, names)| names.clone()).unwrap_or_default()
    }

    #[cfg(not(windows))]
    fn others(&mut self, _at: Instant, _st: &Settings) -> Vec<String> {
        vec![]
    }

    fn add(&mut self, mut start: i64, end: i64, apps: &HashSet<String>, focus: Option<&str>) {
        while start < end {
            let bucket = start.div_euclid(BUCKET_MS) * BUCKET_MS;
            let next = end.min(bucket + BUCKET_MS);
            for app in apps {
                let usage = self.pending.entry((bucket, app.clone())).or_default();
                usage.total += next - start;
                if focus == Some(app.as_str()) {
                    usage.focused += next - start;
                }
            }
            start = next;
        }
    }

    pub fn flush_if_due(&mut self, now: i64, db: &Mutex<Db>) {
        if (now - self.flushed).abs() >= FLUSH_EVERY_MS {
            self.flushed = now;
            self.flush(db);
        }
    }

    pub fn flush(&mut self, db: &Mutex<Db>) {
        if self.pending.is_empty() {
            return;
        }
        match db.lock().add_runtime(&self.pending) {
            Ok(()) => self.pending.clear(),
            Err(err) => eprintln!("[ztally] runtime write failed: {err}"),
        }
    }
}

#[cfg(windows)]
#[derive(Default)]
struct Windows {
    pids: HashSet<u32>,
    store_apps: HashSet<String>,
    store_pids: HashSet<u32>,
}

#[cfg(windows)]
unsafe extern "system" fn visit(
    hwnd: windows::Win32::Foundation::HWND,
    data: windows::Win32::Foundation::LPARAM,
) -> windows::core::BOOL {
    use windows::core::{w, BOOL, PCWSTR};
    use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED};
    use windows::Win32::UI::WindowsAndMessaging::*;
    let found = &mut *(data.0 as *mut Windows);
    if !IsWindowVisible(hwnd).as_bool()
        || GetWindowLongW(hwnd, GWL_EXSTYLE) as u32 & WS_EX_TOOLWINDOW.0 != 0
        || hwnd == GetShellWindow()
    {
        return BOOL(1);
    }
    let title = super::windows::window_title(hwnd);
    if title.trim().is_empty() {
        return BOOL(1);
    }
    let mut class = [0u16; 64];
    let len = GetClassNameW(hwnd, &mut class).max(0) as usize;
    let mut pid = 0;
    match String::from_utf16_lossy(&class[..len]).as_str() {
        "Windows.UI.Core.CoreWindow" => {}
        "ApplicationFrameWindow" => {
            if let Ok(child) = FindWindowExW(Some(hwnd), None, w!("Windows.UI.Core.CoreWindow"), PCWSTR::null()) {
                GetWindowThreadProcessId(child, Some(&mut pid));
                found.store_pids.insert(pid);
            }
            let mut cloaked = 0u32;
            let _ = DwmGetWindowAttribute(hwnd, DWMWA_CLOAKED, &mut cloaked as *mut u32 as *mut _, 4);
            if cloaked == 0 {
                let raw = crate::model::RawWindow { title, exe: Some("applicationframehost.exe".into()), ..Default::default() };
                found.store_apps.extend(raw.into_info().map(|i| i.app_key));
            }
        }
        _ => {
            GetWindowThreadProcessId(hwnd, Some(&mut pid));
            found.pids.insert(pid);
        }
    }
    BOOL(1)
}

#[cfg(windows)]
fn enumerate(open_only: bool) -> Vec<String> {
    use windows::Win32::Foundation::{CloseHandle, LPARAM};
    use windows::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
    };
    use windows::Win32::System::RemoteDesktop::ProcessIdToSessionId;
    use windows::Win32::UI::WindowsAndMessaging::EnumWindows;
    let mut found = Windows::default();
    let mut apps = HashSet::new();
    unsafe {
        let mut session = 0;
        if EnumWindows(Some(visit), LPARAM(&mut found as *mut Windows as isize)).is_err()
            || ProcessIdToSessionId(std::process::id(), &mut session).is_err()
        {
            return vec![];
        }
        let Ok(snapshot) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else { return vec![] };
        let mut entry = PROCESSENTRY32W { dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
        let mut next = Process32FirstW(snapshot, &mut entry);
        while next.is_ok() {
            let pid = entry.th32ProcessID;
            let mut owner = 0;
            if (!open_only || found.pids.contains(&pid))
                && !found.store_pids.contains(&pid)
                && ProcessIdToSessionId(pid, &mut owner).is_ok()
                && owner == session
            {
                let name = String::from_utf16_lossy(entry.szExeFile.split(|c| *c == 0).next().unwrap_or_default());
                let key = crate::model::normalize_exe(&name);
                if !SYSTEM_PROCESSES.contains(&key.as_str()) {
                    apps.insert(group(&key).to_owned());
                }
            }
            next = Process32NextW(snapshot, &mut entry);
        }
        let _ = CloseHandle(snapshot);
    }
    apps.extend(found.store_apps);
    apps.into_iter().collect()
}
