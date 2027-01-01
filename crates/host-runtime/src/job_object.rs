use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
};

#[cfg(not(windows))]
use std::sync::Mutex;

#[cfg(windows)]
mod windows_job {
    use std::ffi::c_void;
    use std::ptr;

    pub type Handle = isize;
    pub const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x2000;
    pub const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION: u32 = 9;
    pub const PROCESS_SET_QUOTA: u32 = 0x0100;
    pub const PROCESS_TERMINATE: u32 = 0x0001;
    pub const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;

    #[repr(C)]
    #[derive(Default, Clone, Copy)]
    pub struct FILETIME {
        pub dw_low_date_time: u32,
        pub dw_high_date_time: u32,
    }

    #[repr(C)]
    pub struct JOBOBJECT_BASIC_LIMIT_INFORMATION {
        pub per_process_user_time_limit: i64,
        pub per_job_user_time_limit: i64,
        pub limit_flags: u32,
        pub minimum_working_set_size: usize,
        pub maximum_working_set_size: usize,
        pub active_process_limit: u32,
        pub affinity: usize,
        pub priority_class: u32,
        pub scheduling_class: u32,
    }

    #[repr(C)]
    pub struct IO_COUNTERS {
        pub read_operation_count: u64,
        pub write_operation_count: u64,
        pub other_operation_count: u64,
        pub read_transfer_count: u64,
        pub write_transfer_count: u64,
        pub other_transfer_count: u64,
    }

    #[repr(C)]
    pub struct JOBOBJECT_EXTENDED_LIMIT_INFORMATION {
        pub basic_limit_information: JOBOBJECT_BASIC_LIMIT_INFORMATION,
        pub io_info: IO_COUNTERS,
        pub process_memory_limit: usize,
        pub job_memory_limit: usize,
        pub peak_process_memory_used: usize,
        pub peak_job_memory_used: usize,
    }

    #[link(name = "kernel32")]
    extern "system" {
        pub fn CreateJobObjectW(attributes: *mut c_void, name: *const u16) -> Handle;
        pub fn SetInformationJobObject(
            job: Handle,
            class: u32,
            info: *const c_void,
            length: u32,
        ) -> i32;
        pub fn OpenProcess(access: u32, inherit: i32, pid: u32) -> Handle;
        pub fn AssignProcessToJobObject(job: Handle, process: Handle) -> i32;
        pub fn GetProcessTimes(
            process: Handle,
            creation: *mut FILETIME,
            exit: *mut FILETIME,
            kernel: *mut FILETIME,
            user: *mut FILETIME,
        ) -> i32;
        pub fn CloseHandle(handle: Handle) -> i32;
        pub fn GetLastError() -> u32;
    }

    pub fn last_error() -> String {
        format!("Windows error {}", unsafe { GetLastError() })
    }
    pub fn null_handle(handle: Handle) -> bool {
        handle == 0
    }
    pub fn null_ptr() -> *const u16 {
        ptr::null()
    }
}

#[cfg(windows)]
#[derive(Debug)]
pub struct ProcessJobGuard {
    handle: isize,
}

#[cfg(not(windows))]
#[derive(Debug)]
pub struct ProcessJobGuard {
    pids: Mutex<Vec<u32>>,
}

#[cfg(windows)]
unsafe impl Send for ProcessJobGuard {}
#[cfg(windows)]
unsafe impl Sync for ProcessJobGuard {}

impl ProcessJobGuard {
    pub fn new() -> Result<Self, String> {
        #[cfg(windows)]
        {
            let handle = unsafe {
                windows_job::CreateJobObjectW(std::ptr::null_mut(), windows_job::null_ptr())
            };
            if windows_job::null_handle(handle) {
                return Err(windows_job::last_error());
            }
            let mut limits = windows_job::JOBOBJECT_EXTENDED_LIMIT_INFORMATION {
                basic_limit_information: windows_job::JOBOBJECT_BASIC_LIMIT_INFORMATION {
                    per_process_user_time_limit: 0,
                    per_job_user_time_limit: 0,
                    limit_flags: windows_job::JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
                    minimum_working_set_size: 0,
                    maximum_working_set_size: 0,
                    active_process_limit: 0,
                    affinity: 0,
                    priority_class: 0,
                    scheduling_class: 0,
                },
                io_info: windows_job::IO_COUNTERS {
                    read_operation_count: 0,
                    write_operation_count: 0,
                    other_operation_count: 0,
                    read_transfer_count: 0,
                    write_transfer_count: 0,
                    other_transfer_count: 0,
                },
                process_memory_limit: 0,
                job_memory_limit: 0,
                peak_process_memory_used: 0,
                peak_job_memory_used: 0,
            };
            let ok = unsafe {
                windows_job::SetInformationJobObject(
                    handle,
                    windows_job::JOB_OBJECT_EXTENDED_LIMIT_INFORMATION,
                    (&mut limits as *mut _) as *const _,
                    std::mem::size_of_val(&limits) as u32,
                )
            };
            if ok == 0 {
                unsafe {
                    windows_job::CloseHandle(handle);
                }
                return Err(windows_job::last_error());
            }
            Ok(Self { handle })
        }
        #[cfg(not(windows))]
        {
            Ok(Self {
                pids: Mutex::new(Vec::new()),
            })
        }
    }

    pub fn assign_pid(&self, pid: u32) -> Result<(), String> {
        #[cfg(windows)]
        {
            let process = unsafe {
                windows_job::OpenProcess(
                    windows_job::PROCESS_SET_QUOTA | windows_job::PROCESS_TERMINATE,
                    0,
                    pid,
                )
            };
            if windows_job::null_handle(process) {
                return Err(windows_job::last_error());
            }
            let ok = unsafe { windows_job::AssignProcessToJobObject(self.handle, process) };
            unsafe {
                windows_job::CloseHandle(process);
            }
            if ok == 0 {
                return Err(windows_job::last_error());
            }
            Ok(())
        }
        #[cfg(not(windows))]
        {
            self.pids
                .lock()
                .map_err(|_| "process job lock poisoned".to_string())?
                .push(pid);
            Ok(())
        }
    }
}

impl Drop for ProcessJobGuard {
    fn drop(&mut self) {
        #[cfg(windows)]
        unsafe {
            windows_job::CloseHandle(self.handle);
        }
        #[cfg(not(windows))]
        if let Ok(mut pids) = self.pids.lock() {
            for pid in pids.drain(..) {
                let pgid = format!("-{pid}");
                let _ = std::process::Command::new("kill")
                    .args(["-TERM", &pgid])
                    .status();
                let _ = std::process::Command::new("kill")
                    .args(["-KILL", &pgid])
                    .status();
                let _ = std::process::Command::new("kill")
                    .args(["-KILL", &pid.to_string()])
                    .status();
            }
        }
    }
}

#[derive(Debug, Serialize, Deserialize, Default)]
struct PidRecord {
    pid: u32,
    recorded_at: i64,
    #[serde(default)]
    start_id: Option<u64>,
}

fn process_start_id(pid: u32) -> Option<u64> {
    #[cfg(windows)]
    {
        use windows_job::*;
        unsafe {
            let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if null_handle(h) {
                return None;
            }
            let (mut c, mut e, mut k, mut u) = (
                FILETIME::default(),
                FILETIME::default(),
                FILETIME::default(),
                FILETIME::default(),
            );
            let ok = GetProcessTimes(h, &mut c, &mut e, &mut k, &mut u) != 0;
            CloseHandle(h);
            ok.then(|| ((c.dw_high_date_time as u64) << 32) | (c.dw_low_date_time as u64))
        }
    }
    #[cfg(target_os = "linux")]
    {
        let raw = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let after_comm = raw.rsplit_once(") ")?.1;
        // field 22 (starttime) is index 19 after field 2 (comm)
        after_comm.split_whitespace().nth(19)?.parse::<u64>().ok()
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        let _ = pid;
        None
    }
}

pub struct PidRegistry {
    path: PathBuf,
    records: HashMap<u32, PidRecord>,
}

impl PidRegistry {
    pub fn open(data_dir: &Path) -> Result<Self, String> {
        fs::create_dir_all(data_dir).map_err(|e| e.to_string())?;
        let path = data_dir.join("host-pids.json");
        let records: HashMap<u32, PidRecord> = fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        let current = std::process::id();
        for (pid, rec) in &records {
            if *pid == current || *pid == 0 || *pid == 1 {
                continue;
            }
            // 必须精确核验进程创建时间（Windows FILETIME / Linux starttime），绝不误杀重启后被系统复用的 PID。
            if let Some(expected) = rec.start_id {
                if process_start_id(*pid) == Some(expected) {
                    terminate_pid(*pid);
                }
            }
        }
        let registry = Self {
            path,
            records: HashMap::new(),
        };
        registry.persist()?;
        Ok(registry)
    }

    pub fn register(&mut self, pid: u32) -> Result<(), String> {
        self.records.insert(
            pid,
            PidRecord {
                pid,
                recorded_at: chrono::Utc::now().timestamp(),
                start_id: process_start_id(pid),
            },
        );
        self.persist()
    }

    pub fn unregister(&mut self, pid: u32) -> Result<(), String> {
        self.records.remove(&pid);
        self.persist()
    }

    fn persist(&self) -> Result<(), String> {
        fs::write(
            &self.path,
            serde_json::to_vec_pretty(&self.records).map_err(|e| e.to_string())?,
        )
        .map_err(|e| e.to_string())
    }
}

fn terminate_pid(pid: u32) {
    #[cfg(windows)]
    {
        let _ = std::process::Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .status();
    }
    #[cfg(not(windows))]
    {
        let _ = std::process::Command::new("kill")
            .args(["-TERM", &pid.to_string()])
            .status();
    }
}

#[cfg(all(test, windows, target_arch = "x86_64"))]
mod tests {
    use super::*;
    use std::process::Command;
    use std::time::{Duration, Instant};

    #[test]
    fn layout_basic() {
        assert_eq!(
            std::mem::size_of::<windows_job::JOBOBJECT_BASIC_LIMIT_INFORMATION>(),
            64
        );
        assert_eq!(
            std::mem::offset_of!(windows_job::JOBOBJECT_BASIC_LIMIT_INFORMATION, limit_flags),
            16
        );
    }
    #[test]
    fn layout_extended() {
        assert_eq!(
            std::mem::size_of::<windows_job::JOBOBJECT_EXTENDED_LIMIT_INFORMATION>(),
            144
        );
    }
    #[test]
    fn job_guard_kills_child_on_drop() {
        let mut child = Command::new("cmd")
            .args(["/C", "ping", "-n", "30", "127.0.0.1", ">nul"])
            .spawn()
            .unwrap();
        {
            let guard = ProcessJobGuard::new().unwrap();
            guard.assign_pid(child.id()).unwrap();
        }
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            if child.try_wait().unwrap().is_some() {
                return;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        panic!("child was not terminated by job close");
    }
}
