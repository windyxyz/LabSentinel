//! UX 轮追加（2026-11-21，用户实测故障根治）：ffmpeg 孤儿进程治理——
//! Windows Job Object（kill-on-close）。
//!
//! 故障史：server 被任务管理器/taskkill 强杀时，其 ffmpeg 子进程**不随之死**
//! （taskkill /IM 只匹配 server 进程名；/T 杀树要调用方记得用）→ 孤儿 ffmpeg
//! 独占 dshow 摄像头 → 后续所有实例"摄像头被占用"卡 starting（本次实测踩坑）。
//!
//! 语义：每个 Ingest 持一个 Job 句柄（`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`），
//! 所有重连的 ffmpeg 子进程都 assign 进去——**server 进程以任何方式死亡**
//! （正常退出/崩溃/taskkill/任务管理器）时其句柄表销毁 → job 最后一个句柄
//! 关闭 → job 内全部 ffmpeg 被 Windows 内核杀死。无需看门狗线程，零泄漏面。
//!
//! **本模块是 ls-ingest 唯一允许 `unsafe_code` 的模块**（workspace lint=deny +
//! 模块级 allow；与 ls-server 的 wincon.rs/tray.rs 同收口模式）。FFI 清单
//! （windows-sys 0.61）：`CreateJobObjectW` / `SetInformationJobObject`
//! （JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE）/ `AssignProcessToJobObject` /
//! `CloseHandle`。

#![allow(unsafe_code)]

/// Job 句柄封装：Drop 关句柄 → 内核杀 job 内全部子进程。
#[cfg(windows)]
pub struct JobHandle {
    // HANDLE 是进程级的句柄值，可由任意线程关闭。
    handle: isize,
}

#[cfg(windows)]
impl JobHandle {
    /// 创建 kill-on-close job（失败返回 None——降级为旧行为，仅日志可查）。
    pub fn new() -> Option<Self> {
        use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
        use windows_sys::Win32::System::JobObjects::{
            CreateJobObjectW, JobObjectExtendedLimitInformation, SetInformationJobObject,
            JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        };
        unsafe {
            let handle = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            if handle.is_null() || handle == INVALID_HANDLE_VALUE {
                return None;
            }
            let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            let ok = SetInformationJobObject(
                handle,
                JobObjectExtendedLimitInformation,
                &info as *const _ as *const core::ffi::c_void,
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            );
            if ok == 0 {
                windows_sys::Win32::Foundation::CloseHandle(handle);
                return None;
            }
            Some(JobHandle {
                handle: handle as isize,
            })
        }
    }

    /// 把子进程 assign 进 job（spawn 后立刻调用；子进程已退出时返回 false——
    /// 无害，job 语义不受影响）。
    pub fn assign_child(&self, child: &std::process::Child) -> bool {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::System::JobObjects::AssignProcessToJobObject;
        unsafe { AssignProcessToJobObject(self.handle as _, child.as_raw_handle() as _) != 0 }
    }
}

#[cfg(windows)]
impl Drop for JobHandle {
    fn drop(&mut self) {
        unsafe {
            // 最后一个句柄关闭 → JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE 触发，
            // job 内所有进程被内核终止（server 死亡/Ingest drop 两路都到这）。
            windows_sys::Win32::Foundation::CloseHandle(self.handle as _);
        }
    }
}

/// LS-109：覆盖当前进程全部线程与受管子进程的整机 CPU 总占用硬上限（Windows 嵌套 Job Object）。
///
/// 使用 `JobObjectCpuRateControlInformation`（`ENABLE | HARD_CAP`，单位 0.01%，1000..=9000 对应 10%..=90%），
/// 以整机可用 CPU 总容量为基准，而非每路线程数。
pub struct GlobalCpuCap {
    #[cfg(windows)]
    handle: isize,
    #[cfg(windows)]
    assigned_self: bool,
    #[cfg(windows)]
    init_error: Option<String>,
    percent: Option<u32>,
    #[cfg(windows)]
    last_sample: Option<(std::time::Instant, u64)>,
}

impl GlobalCpuCap {
    pub const MIN_PERCENT: u32 = 10;
    pub const MAX_PERCENT: u32 = 90;
    pub const DEFAULT_PERCENT: u32 = 50;

    pub fn new() -> Self {
        #[cfg(windows)]
        {
            use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
            use windows_sys::Win32::System::JobObjects::{
                AssignProcessToJobObject, CreateJobObjectW,
            };
            use windows_sys::Win32::System::Threading::GetCurrentProcess;

            unsafe {
                let h = CreateJobObjectW(std::ptr::null(), std::ptr::null());
                if h.is_null() || h == INVALID_HANDLE_VALUE {
                    return Self {
                        handle: 0,
                        assigned_self: false,
                        init_error: Some("无法创建全局 CPU 限额 Job Object".into()),
                        percent: None,
                        last_sample: None,
                    };
                }
                if AssignProcessToJobObject(h, GetCurrentProcess()) == 0 {
                    CloseHandle(h);
                    return Self {
                        handle: 0,
                        assigned_self: false,
                        init_error: Some(
                            "无法在启动期将当前服务进程加入全局 CPU 限额作业（可能受宿主环境限制）"
                                .into(),
                        ),
                        percent: None,
                        last_sample: None,
                    };
                }
                Self {
                    handle: h as isize,
                    assigned_self: true,
                    init_error: None,
                    percent: None,
                    last_sample: None,
                }
            }
        }
        #[cfg(not(windows))]
        Self { percent: None }
    }

    pub fn active_percent(&self) -> Option<u32> {
        self.percent
    }

    pub fn is_active(&self) -> bool {
        self.percent.is_some()
    }

    /// 启用或实时调整整机 CPU 总占用硬上限（10%..=90%）。
    pub fn apply(&mut self, percent: u32) -> Result<u32, String> {
        if !(Self::MIN_PERCENT..=Self::MAX_PERCENT).contains(&percent) {
            return Err(format!(
                "全局 CPU 占用上限须在 {}% 至 {}% 之间",
                Self::MIN_PERCENT,
                Self::MAX_PERCENT
            ));
        }
        #[cfg(windows)]
        {
            use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
            use windows_sys::Win32::System::JobObjects::{
                AssignProcessToJobObject, CreateJobObjectW, JobObjectCpuRateControlInformation,
                SetInformationJobObject, JOBOBJECT_CPU_RATE_CONTROL_INFORMATION,
                JOBOBJECT_CPU_RATE_CONTROL_INFORMATION_0, JOB_OBJECT_CPU_RATE_CONTROL_ENABLE,
                JOB_OBJECT_CPU_RATE_CONTROL_HARD_CAP,
            };
            use windows_sys::Win32::System::Threading::GetCurrentProcess;

            unsafe {
                if self.handle == 0 {
                    let h = CreateJobObjectW(std::ptr::null(), std::ptr::null());
                    if h.is_null() || h == INVALID_HANDLE_VALUE {
                        let msg = self
                            .init_error
                            .clone()
                            .unwrap_or_else(|| "无法创建全局 CPU 限额 Job Object".into());
                        return Err(msg);
                    }
                    self.handle = h as isize;
                }
                if !self.assigned_self {
                    if AssignProcessToJobObject(self.handle as _, GetCurrentProcess()) == 0 {
                        let msg = self.init_error.clone().unwrap_or_else(|| {
                            "无法将当前服务进程加入全局 CPU 限额作业（可能受宿主环境限制）".into()
                        });
                        return Err(msg);
                    }
                    self.assigned_self = true;
                    self.init_error = None;
                }
                let info = JOBOBJECT_CPU_RATE_CONTROL_INFORMATION {
                    ControlFlags: JOB_OBJECT_CPU_RATE_CONTROL_ENABLE
                        | JOB_OBJECT_CPU_RATE_CONTROL_HARD_CAP,
                    Anonymous: JOBOBJECT_CPU_RATE_CONTROL_INFORMATION_0 {
                        CpuRate: percent * 100,
                    },
                };
                let ok = SetInformationJobObject(
                    self.handle as _,
                    JobObjectCpuRateControlInformation,
                    &info as *const _ as *const core::ffi::c_void,
                    std::mem::size_of::<JOBOBJECT_CPU_RATE_CONTROL_INFORMATION>() as u32,
                );
                if ok == 0 {
                    return Err(format!("操作系统拒绝应用 {percent}% 全局 CPU 硬上限"));
                }
            }
            self.percent = Some(percent);
            let _ = self.measure_cpu_percent();
            Ok(percent)
        }
        #[cfg(not(windows))]
        {
            let _ = percent;
            Err("当前操作系统尚未实现可强制执行的整机 CPU 总占用硬上限，已保持暂停".into())
        }
    }

    /// 确认或显式将子进程（如 llama-server/ffmpeg）附着到全局 CPU 限额作业。
    /// 若在 `apply()` 前由已加入 Job 的主进程 spawn，则 Windows 嵌套 Job 已自动继承，此检查返回 `true`。
    pub fn attach_child(&self, child: &std::process::Child) -> bool {
        #[cfg(windows)]
        {
            if self.handle == 0 || !self.is_active() {
                return false;
            }
            use std::os::windows::io::AsRawHandle;
            use windows_sys::Win32::System::JobObjects::{
                AssignProcessToJobObject, IsProcessInJob,
            };
            let mut in_job = 0;
            unsafe {
                if IsProcessInJob(child.as_raw_handle() as _, self.handle as _, &mut in_job) != 0
                    && in_job != 0
                {
                    return true;
                }
                AssignProcessToJobObject(self.handle as _, child.as_raw_handle() as _) != 0
            }
        }
        #[cfg(not(windows))]
        {
            let _ = child;
            false
        }
    }

    /// 解除硬上限（回到 GPU 模式或停止全部降级任务后调用）。
    pub fn clear(&mut self) {
        #[cfg(windows)]
        if self.handle != 0 && self.percent.is_some() {
            use windows_sys::Win32::System::JobObjects::{
                JobObjectCpuRateControlInformation, SetInformationJobObject,
                JOBOBJECT_CPU_RATE_CONTROL_INFORMATION, JOBOBJECT_CPU_RATE_CONTROL_INFORMATION_0,
            };
            let info = JOBOBJECT_CPU_RATE_CONTROL_INFORMATION {
                ControlFlags: 0,
                Anonymous: JOBOBJECT_CPU_RATE_CONTROL_INFORMATION_0 { CpuRate: 0 },
            };
            unsafe {
                let _ = SetInformationJobObject(
                    self.handle as _,
                    JobObjectCpuRateControlInformation,
                    &info as *const _ as *const core::ffi::c_void,
                    std::mem::size_of::<JOBOBJECT_CPU_RATE_CONTROL_INFORMATION>() as u32,
                );
            }
        }
        self.percent = None;
        #[cfg(windows)]
        {
            self.last_sample = None;
        }
    }

    /// 测量作业内所有进程（主进程全部线程 + 全部子进程）相对整机可用容量的实时 CPU 占用百分比。
    pub fn measure_cpu_percent(&mut self) -> Option<f32> {
        #[cfg(windows)]
        {
            if self.handle == 0 {
                return None;
            }
            use windows_sys::Win32::System::JobObjects::{
                JobObjectBasicAccountingInformation, QueryInformationJobObject,
                JOBOBJECT_BASIC_ACCOUNTING_INFORMATION,
            };
            let mut acct: JOBOBJECT_BASIC_ACCOUNTING_INFORMATION = unsafe { std::mem::zeroed() };
            let ok = unsafe {
                QueryInformationJobObject(
                    self.handle as _,
                    JobObjectBasicAccountingInformation,
                    &mut acct as *mut _ as *mut core::ffi::c_void,
                    std::mem::size_of::<JOBOBJECT_BASIC_ACCOUNTING_INFORMATION>() as u32,
                    std::ptr::null_mut(),
                )
            };
            if ok == 0 {
                return None;
            }
            let total_100ns = (acct.TotalUserTime.max(0) as u64)
                .saturating_add(acct.TotalKernelTime.max(0) as u64);
            let now = std::time::Instant::now();
            match self.last_sample {
                None => {
                    self.last_sample = Some((now, total_100ns));
                    None
                }
                Some((prev_at, prev_ticks)) => {
                    let wall_secs = now.duration_since(prev_at).as_secs_f64();
                    if wall_secs < 0.05 {
                        return None;
                    }
                    self.last_sample = Some((now, total_100ns));
                    let cpus = std::thread::available_parallelism()
                        .map(|n| n.get() as f64)
                        .unwrap_or(1.0)
                        .max(1.0);
                    let cpu_secs = total_100ns.saturating_sub(prev_ticks) as f64 * 1e-7;
                    let pct = ((cpu_secs / (wall_secs * cpus)) * 100.0).clamp(0.0, 100.0);
                    Some((pct * 10.0).round() as f32 / 10.0)
                }
            }
        }
        #[cfg(not(windows))]
        {
            None
        }
    }
}

impl Default for GlobalCpuCap {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(windows)]
impl Drop for GlobalCpuCap {
    fn drop(&mut self) {
        self.clear();
        if self.handle != 0 {
            unsafe {
                // 不带 KILL_ON_JOB_CLOSE，因此关闭限额 Job 句柄不会终止主进程。
                windows_sys::Win32::Foundation::CloseHandle(self.handle as _);
            }
            self.handle = 0;
        }
    }
}

// 非 Windows：无 job 概念（POSIX 侧可用 process group——当前 Windows 优先路线
// 暂不做；server 正常退出路径已有显式 kill_slot）。
#[cfg(not(windows))]
pub struct JobHandle;

#[cfg(not(windows))]
impl JobHandle {
    pub fn new() -> Option<Self> {
        None
    }

    pub fn assign_child(&self, _child: &std::process::Child) -> bool {
        false
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn global_cpu_cap_enforces_bounds_and_applies_live_updates() {
        let mut cap = GlobalCpuCap::new();
        assert!(cap.apply(5).is_err(), "below min percent rejected");
        assert!(cap.apply(95).is_err(), "above max percent rejected");
        assert!(!cap.is_active());

        assert_eq!(cap.apply(50).unwrap(), 50);
        assert_eq!(cap.active_percent(), Some(50));
        assert_eq!(cap.apply(30).unwrap(), 30);
        assert_eq!(cap.active_percent(), Some(30));

        cap.clear();
        assert!(!cap.is_active());
    }

    #[test]
    fn child_spawned_before_apply_inherits_preattached_job() {
        let mut cap = GlobalCpuCap::new();
        let mut cmd = std::process::Command::new("cmd");
        cmd.args(["/C", "ping -n 3 127.0.0.1 >nul"]);
        let mut child = cmd.spawn().expect("spawn sleep cmd");
        // Apply AFTER child was spawned: Windows nested Job inherited from startup attach.
        let apply_res = cap.apply(40);
        assert_eq!(apply_res.unwrap(), 40);
        let attached = cap.attach_child(&child);
        let _ = child.kill();
        let _ = child.wait();
        assert!(
            attached,
            "child spawned before cap.apply() must inherit the pre-attached GlobalCpuCap job"
        );
    }

    #[test]
    fn rapid_polls_do_not_starve_cpu_measurement() {
        let mut cap = GlobalCpuCap::new();
        assert_eq!(cap.apply(50).unwrap(), 50);
        // 连续 <50ms 快速轮询不得覆盖基准采样点
        for _ in 0..5 {
            assert!(cap.measure_cpu_percent().is_none());
        }
        std::thread::sleep(std::time::Duration::from_millis(65));
        let measured = cap.measure_cpu_percent();
        assert!(
            measured.is_some_and(|pct| (0.0..=100.0).contains(&pct)),
            "expected valid CPU percentage after 65ms window, got {measured:?}"
        );
    }
}
