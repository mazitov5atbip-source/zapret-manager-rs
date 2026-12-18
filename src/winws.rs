//! Управление процессом bin/winws(2).exe: запуск, остановка, Job Object, лог.

use std::ffi::OsStr;
use std::fs::OpenOptions;
use std::io::{Read, Seek, SeekFrom};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::AsRawHandle;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread::sleep;
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
    SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
};
use windows_sys::Win32::System::Services::{
    CloseServiceHandle, OpenSCManagerW, OpenServiceW, QueryServiceStatus, SC_MANAGER_CONNECT,
    SERVICE_QUERY_STATUS, SERVICE_STATUS,
};
use windows_sys::Win32::System::Threading::{OpenProcess, TerminateProcess, PROCESS_TERMINATE};

use crate::strategies::Strategy;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
const SERVICE_STOPPED: u32 = 1;
const SERVICE_RUNNING: u32 = 4;

pub struct WinwsError(pub String);

fn wide_os(s: &OsStr) -> Vec<u16> {
    s.encode_wide().chain(std::iter::once(0)).collect()
}

// ------------------------------------------------------------------ processes

/// Список процессов (PID, имя exe) через Toolhelp API.
pub fn list_processes() -> Vec<(u32, String)> {
    let mut out: Vec<(u32, String)> = Vec::new();
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snap.is_null() || snap == INVALID_HANDLE_VALUE {
            return out;
        }
        let mut entry: PROCESSENTRY32W = std::mem::zeroed();
        entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        if Process32FirstW(snap, &mut entry) != 0 {
            loop {
                let len = entry
                    .szExeFile
                    .iter()
                    .position(|&c| c == 0)
                    .unwrap_or(entry.szExeFile.len());
                out.push((
                    entry.th32ProcessID,
                    String::from_utf16_lossy(&entry.szExeFile[..len]),
                ));
                if Process32NextW(snap, &mut entry) == 0 {
                    break;
                }
            }
        }
        CloseHandle(snap);
    }
    out
}

/// Завершает все процессы winws.exe/winws2.exe.
pub fn winws_pids() -> Vec<u32> {
    list_processes()
        .into_iter()
        .filter(|(_, n)| {
            matches!(
                n.to_lowercase().as_str(),
                "winws.exe" | "winws" | "winws2.exe" | "winws2"
            )
        })
        .map(|(pid, _)| pid)
        .collect()
}

/// PID запущенного Python-менеджера Zapret Manager (не Rust-версии).
pub fn python_manager_pids() -> Vec<u32> {
    list_processes()
        .into_iter()
        .filter(|(_, n)| n.eq_ignore_ascii_case("ZapretManager.exe"))
        .map(|(pid, _)| pid)
        .collect()
}

pub fn kill_processes_by_names(names: &[&str]) {
    for (pid, name) in list_processes() {
        if names.iter().any(|n| n.eq_ignore_ascii_case(&name)) {
            terminate_pid(pid);
        }
    }
}

pub fn terminate_pid(pid: u32) {
    unsafe {
        let h = OpenProcess(PROCESS_TERMINATE, 0, pid);
        if !h.is_null() {
            TerminateProcess(h, 1);
            CloseHandle(h);
        }
    }
}

/// Запускает скрытую консольную команду и возвращает код выхода (None — таймаут/ошибка).
pub fn run_hidden_status(program: &str, args: &[&str], timeout: Duration) -> Option<i32> {
    run_hidden(program, args, timeout)
}

fn run_hidden(program: &str, args: &[&str], timeout: Duration) -> Option<i32> {
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .ok()?;
    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Some(status.code().unwrap_or(-1)),
            Ok(None) => {
                if started.elapsed() >= timeout {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
                sleep(Duration::from_millis(50));
            }
            Err(_) => return None,
        }
    }
}

/// Состояние службы Windows без разбора локализованного текста sc.exe.
pub fn service_state(name: &str) -> Option<u32> {
    let name_w = wide_os(OsStr::new(name));
    unsafe {
        let mgr = OpenSCManagerW(std::ptr::null(), std::ptr::null(), SC_MANAGER_CONNECT);
        if mgr.is_null() {
            return None;
        }
        let svc = OpenServiceW(mgr, name_w.as_ptr(), SERVICE_QUERY_STATUS);
        if svc.is_null() {
            CloseServiceHandle(mgr);
            return None;
        }
        let mut status: SERVICE_STATUS = std::mem::zeroed();
        let ok = QueryServiceStatus(svc, &mut status);
        CloseServiceHandle(svc);
        CloseServiceHandle(mgr);
        if ok != 0 {
            Some(status.dwCurrentState)
        } else {
            None
        }
    }
}

// ------------------------------------------------------------------ manager

pub struct WinwsManager {
    root: PathBuf,
    logs_dir: PathBuf,
    proc: Option<Child>,
    current: Option<Strategy>,
    last_exe: Option<PathBuf>,
    log_path: Option<PathBuf>,
    job: Option<HANDLE>,
    service_checked: bool,
    closed: bool,
}

impl WinwsManager {
    pub fn new(root: PathBuf, logs_dir: PathBuf) -> Self {
        Self {
            root,
            logs_dir,
            proc: None,
            current: None,
            last_exe: None,
            log_path: None,
            job: None,
            service_checked: false,
            closed: false,
        }
    }

    pub fn last_log_path(&self) -> Option<&Path> {
        self.log_path.as_deref()
    }

    /// Фактический exe, запущенный последним (winws.exe или winws2.exe).
    pub fn last_exe(&self) -> Option<&Path> {
        self.last_exe.as_deref()
    }

    pub fn exe(&self) -> PathBuf {
        for name in ["winws.exe", "winws2.exe"] {
            let candidate = self.root.join("bin").join(name);
            if candidate.is_file() {
                return candidate;
            }
        }
        self.root.join("bin").join("winws.exe")
    }

    pub fn bin_dir(&self) -> PathBuf {
        self.root.join("bin")
    }

    /// Повторяет :load_user_lists из service.bat — winws не стартует без файлов.
    pub fn ensure_user_lists(&self) -> Vec<String> {
        let lists = self.root.join("lists");
        let mut msgs: Vec<String> = Vec::new();
        if let Err(e) = std::fs::create_dir_all(&lists) {
            msgs.push(format!("Не удалось подготовить папку lists: {}", e));
            return msgs;
        }
        let defaults = [
            ("ipset-exclude-user.txt", "203.0.113.113/32\n"),
            (
                "list-general-user.txt",
                "# Never leave this file empty\ndomain.example.abc\n",
            ),
            ("list-exclude-user.txt", "domain.example.abc\n"),
        ];
        for (name, content) in defaults {
            let path = lists.join(name);
            if !path.exists() {
                match std::fs::write(&path, content.as_bytes()) {
                    Ok(()) => msgs.push(format!("Создан отсутствующий список: {}", name)),
                    Err(e) => msgs.push(format!("Не удалось создать {}: {}", name, e)),
                }
            }
        }
        msgs
    }

    /// Останавливает Windows-службу zapret, если она запущена (конфликт WinDivert).
    pub fn stop_conflicting_service(&mut self) -> Option<String> {
        if self.service_checked {
            return None;
        }
        self.service_checked = true;
        if service_state("zapret") != Some(SERVICE_RUNNING) {
            return None;
        }
        let mut msg =
            String::from("Обнаружена служба zapret — останавливаю, чтобы избежать конфликта WinDivert");
        run_hidden("sc", &["stop", "zapret"], Duration::from_secs(25));
        for _ in 0..40 {
            sleep(Duration::from_millis(250));
            if matches!(service_state("zapret"), None | Some(SERVICE_STOPPED)) {
                msg.push_str(". Служба zapret остановлена");
                return Some(msg);
            }
        }
        msg.push_str(". Служба zapret всё ещё в состоянии RUNNING");
        Some(msg)
    }

    pub fn any_running(&self) -> bool {
        !winws_pids().is_empty()
    }

    /// Завершает все winws.exe/winws2.exe и ждёт полного завершения.
    pub fn kill_all(&mut self, _reason: &str) -> bool {
        self.terminate_own();
        let pids = winws_pids();
        if pids.is_empty() {
            return true;
        }
        for pid in &pids {
            terminate_pid(*pid);
        }
        for _ in 0..30 {
            if winws_pids().is_empty() {
                return true;
            }
            sleep(Duration::from_millis(100));
        }
        false
    }

    fn terminate_own(&mut self) {
        if let Some(mut child) = self.proc.take() {
            match child.try_wait() {
                Ok(Some(_)) => {}
                _ => {
                    let _ = child.kill();
                    let _ = child.wait();
                }
            }
        }
        self.current = None;
    }

    pub fn stop(&mut self) {
        self.terminate_own();
        if self.any_running() {
            self.kill_all("остановка");
        }
    }

    /// Запрещает новые запуски и гарантированно убивает winws.
    pub fn close(&mut self) {
        self.closed = true;
        self.terminate_own();
        if let Some(job) = self.job.take() {
            unsafe { CloseHandle(job) };
        }
        if self.any_running() {
            self.kill_all("закрытие приложения");
        }
    }

    pub fn is_running(&mut self) -> bool {
        match self.proc.as_mut() {
            Some(child) => matches!(child.try_wait(), Ok(None)),
            None => false,
        }
    }

    pub fn poll(&mut self) -> Option<i32> {
        match self.proc.as_mut() {
            Some(child) => match child.try_wait() {
                Ok(Some(status)) => Some(status.code().unwrap_or(-1)),
                _ => None,
            },
            None => None,
        }
    }

    fn ensure_job(&mut self) -> Option<HANDLE> {
        if let Some(job) = self.job {
            return Some(job);
        }
        unsafe {
            let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            if job.is_null() {
                return None;
            }
            let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            let ok = SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                &info as *const _ as *const core::ffi::c_void,
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            );
            if ok == 0 {
                CloseHandle(job);
                return None;
            }
            self.job = Some(job);
            Some(job)
        }
    }

    fn assign_job(&mut self) {
        let Some(job) = self.ensure_job() else {
            return;
        };
        let Some(child) = self.proc.as_ref() else {
            return;
        };
        let handle = child.as_raw_handle() as HANDLE;
        unsafe {
            AssignProcessToJobObject(job, handle);
        }
    }

    pub fn start(&mut self, strategy: &Strategy) -> Result<(), WinwsError> {
        if self.closed {
            return Err(WinwsError(
                "Приложение завершается — запуск winws отменён".to_string(),
            ));
        }
        let bin_dir = self.bin_dir();
        let mut exe = bin_dir.join(&strategy.exe_name);
        if !exe.is_file() {
            exe = self.exe();
        }
        if !exe.is_file() {
            return Err(WinwsError(format!("Не найден {}", exe.display())));
        }
        if !bin_dir.is_dir() {
            return Err(WinwsError(format!(
                "Не найдена папка {}",
                bin_dir.display()
            )));
        }

        let had_running = self.proc.is_some() || self.any_running();
        self.kill_all("перед запуском");
        if had_running {
            // Даём WinDivert освободить фильтр после убитого процесса: без паузы новый
            // winws2 изредка падал при инициализации с кодом 0xC0000142 (-1073741502).
            sleep(Duration::from_millis(350));
        }
        self.ensure_user_lists();
        self.stop_conflicting_service();

        let timestamp = chrono::Local::now().format("%Y%m%d-%H%M%S").to_string();
        let safe_name: String = strategy
            .name
            .chars()
            .map(|ch| {
                if ch.is_alphanumeric() || ch == '-' || ch == '_' {
                    ch
                } else {
                    '_'
                }
            })
            .take(40)
            .collect();
        let _ = std::fs::create_dir_all(&self.logs_dir);
        let log_path = self
            .logs_dir
            .join(format!("winws-{}-{}.log", timestamp, safe_name));
        let log_file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log_path)
            .map_err(|e| WinwsError(format!("Не удалось открыть лог winws: {}", e)))?;
        let log_err = log_file
            .try_clone()
            .map_err(|e| WinwsError(format!("Не удалось открыть лог winws: {}", e)))?;

        let child = Command::new(&exe)
            .args(&strategy.args)
            .current_dir(&bin_dir)
            .stdin(Stdio::null())
            .stdout(Stdio::from(log_file))
            .stderr(Stdio::from(log_err))
            .creation_flags(CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP)
            .spawn()
            .map_err(|e| WinwsError(format!("Не удалось запустить winws: {}", e)))?;

        self.proc = Some(child);
        self.current = Some(strategy.clone());
        self.last_exe = Some(exe);
        self.log_path = Some(log_path);
        self.assign_job();
        Ok(())
    }

    /// Последние строки лога текущего запуска winws.
    pub fn tail(&self, max_lines: usize) -> String {
        let Some(path) = &self.log_path else {
            return String::new();
        };
        let Ok(mut f) = std::fs::File::open(path) else {
            return String::new();
        };
        let size = f.metadata().map(|m| m.len()).unwrap_or(0);
        let start = size.saturating_sub(8192);
        if f.seek(SeekFrom::Start(start)).is_err() {
            return String::new();
        }
        let mut buf: Vec<u8> = Vec::new();
        if f.read_to_end(&mut buf).is_err() {
            return String::new();
        }
        let text = String::from_utf8_lossy(&buf).replace('\0', "");
        let lines: Vec<&str> = text
            .lines()
            .map(|l| l.trim())
            .filter(|l| !l.is_empty())
            .collect();
        let skip = lines.len().saturating_sub(max_lines);
        lines[skip..].join("\n")
    }
}
