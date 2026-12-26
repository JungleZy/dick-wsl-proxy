//! Each Hyper-V environment has a channel that never sends a VM name or
//! identifier to the WSL daemon. A viewer can reattach to a CLI-owned session.
use gpui_kit::component::WindowExt as _;
use gpui_kit::{prelude::*, *};
use serde_json::Value;
use std::{
    io::{BufRead, BufReader},
    os::windows::process::CommandExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::mpsc::{self, Receiver, Sender},
    time::{Duration, Instant},
};
use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;
use wsl_proxyctl::hyperv_desktop::{NAME, Observation, Phase, Target};

use super::{
    model::Page,
    state::{Desktop, Reminder},
    views::MessageDialog,
};
mod batch;
mod editor;
mod fleet;
mod operations;
mod residences;
mod utilities;
pub(crate) use fleet::Fleet;
mod views;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Action {
    Preflight,
    Start,
    Local,
    Stop,
    Recover,
    Probe,
    Delete,
}

impl Action {
    fn verb(self) -> &'static str {
        match self {
            Self::Start => "start",
            Self::Local => "local",
            Self::Stop => "stop",
            Self::Recover => "recover",
            Self::Preflight => "preflight",
            Self::Probe => "probe",
            Self::Delete => "delete",
        }
    }
    pub(super) fn title(self) -> &'static str {
        match self {
            Self::Start => "启动接管",
            Self::Local => "本地启动",
            Self::Stop => "停止并关机",
            Self::Recover => "恢复隔离",
            Self::Preflight => "离线预检",
            Self::Probe => "复查出口",
            Self::Delete => "删除环境",
        }
    }
    fn allowed(self, phase: Phase) -> bool {
        matches!(
            (self, phase),
            (Self::Preflight | Self::Start | Self::Local, Phase::Idle)
                | (Self::Delete, Phase::Idle | Phase::DeletePending)
                | (
                    Self::Stop,
                    Phase::Active | Phase::Local | Phase::Unconfirmed
                )
                | (Self::Probe, Phase::Active)
                | (Self::Recover, Phase::Recover)
        )
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Follow {
    StopAll,
    Exit,
}

type ResultMsg = Result<(), &'static str>;
#[derive(PartialEq, Eq)]
enum Completion {
    Confirmed,
    MetadataLeft,
}
enum Event {
    Utility(Result<utilities::Outcome, &'static str>),
    Bytes(u64),
    Maintenance(Result<String, &'static str>),
    Progress(&'static str),
    Created(fleet::Creation),
    Saved(ResultMsg),
    PartialEdit(&'static str),
    Sample(
        Result<Observation, String>,
        Option<fleet::DirectoryWatch>,
        Option<Box<Details>>,
    ),
    Console(ResultMsg),
    Finished(Action, Result<Completion, &'static str>),
}

// Read the selected VM once on its worker. The read-only view needs the
// proxy credentials, but not the guest password, verifier or SSH material.
struct ProxyDetails {
    server: String,
    username: String,
    password: String,
}

impl ProxyDetails {
    fn saved(value: &Value) -> Option<Self> {
        let host = value["ip"].as_str()?.trim();
        let port = u16::try_from(value["port"].as_u64()?).ok()?;
        if host.is_empty() || port == 0 {
            return None;
        }
        let field = |key: &str| {
            value[key]
                .as_str()
                .filter(|s| !s.is_empty())
                .unwrap_or("—")
                .to_owned()
        };
        Some(Self {
            server: format!("{host}:{port}"),
            username: field("username"),
            password: field("password"),
        })
    }
}

struct Details {
    username: Option<String>,
    proxy: Option<ProxyDetails>,
    disk_bytes: Option<u64>,
    last_zone: Option<String>,
    ubuntu_setup: Option<Value>,
    sampled: Instant,
    phase: Phase,
}
impl Details {
    fn read(target: &Target, obs: &Observation) -> Self {
        let profile = if obs.configured && obs.phase != Phase::DeletePending {
            target.profile().ok().flatten()
        } else {
            None
        };
        Self {
            proxy: if obs.proxy_ready {
                profile
                    .as_ref()
                    .and_then(|p| ProxyDetails::saved(&p.residential))
            } else {
                None
            },
            username: profile.map(|p| p.username),
            disk_bytes: std::fs::metadata(target.root.join("lab.vhdx"))
                .ok()
                .filter(|m| m.is_file())
                .map(|m| m.len()),
            last_zone: target.last_zone(),
            ubuntu_setup: target.ubuntu_setup(),
            sampled: Instant::now(),
            phase: obs.phase,
        }
    }
}

pub(crate) struct Machine {
    pub(super) name: String,
    spec: Option<wsl_proxyctl::hyperv_desktop::catalog::Spec>,
    ingress: String,
    guest: String,
    details: Option<Details>,
    created: Option<fleet::Creation>,
    editor: Option<editor::Editor>,
    saving: bool,
    target: Option<Target>,
    pub(super) sample: Option<Observation>,
    pending: Option<Action>,
    after: Option<Follow>,
    pub(super) message: Option<(bool, String)>,
    unavailable: bool,
    tx: Sender<Event>,
    rx: Receiver<Event>,
    reading: bool,
    watch: Option<fleet::DirectoryWatch>,
    opening_console: bool,
    last: Option<Instant>,
    probe_count: Option<u64>,
    diagnosis: Option<utilities::Diagnosis>,
}

fn memory_summary(spec: &wsl_proxyctl::hyperv_desktop::catalog::Spec) -> String {
    match spec.dynamic_memory {
        Some(m) => format!(
            "动态 {}–{} GiB · 启动 {} GiB",
            m.min_gb, m.max_gb, spec.memory_gb
        ),
        None => format!("启动 {} GiB", spec.memory_gb),
    }
}

fn explanation(error: &str) -> &'static str {
    match error {
        "vm_operations_store" => "无法保存或读取 Hyper-V 计划与日志，请检查用户目录和数据库占用。",
        "vm_manager_io" => "无法启动独立后台或读写运行状态，请检查安装目录和权限。",
        "vm_manager_timeout" => "独立后台没有及时响应。请查看组件状态，确认是否仍在运行。",
        "vm_manager_foreign" => "另一个安装目录的独立后台正在运行。请先从原入口停止后台。",
        "vm_manager_busy" => "独立后台正在处理任务，请稍后重试。",
        "vm_schedule_invalid" => "请核对时间、备份保留份数和恢复次数，启动和关机时间不能相同。",
        "vm_log_export" => "无法导出日志。请选择可写目录和未使用的文件名。",
        "vm_batch_busy" => "其他批量任务正在执行，请稍后再试。",
        "vm_batch_invalid" => "批量任务参数无效或虚拟机重复，请重新选择。",
        "vm_batch_skipped" => "其他行校验失败，整批代理均未写入。",
        "vm_batch_dns" => "DNS 或客机解析器检查失败。",
        "vm_batch_diagnosis" => "诊断未通过，请在该机详情中复查隔离和 HTTPS。",
        "vm_batch_unconfirmed" => "没有收到匹配当前虚拟机的操作回执，请刷新后核实。",
        "vm_memory_low" => "Windows 可用内存不足，启动后需要为宿主机预留 1 GiB。",
        "vm_disk_low" => "安装盘可用空间不足，操作后至少需要预留 1 GiB。",
        "vm_resource_unavailable" => "无法确认宿主机内存或安装盘可用空间，请检查存储位置。",
        "vm_file_path" => "路径不可用。请检查文件名、链接和两端路径，客机路径用 ~/ 或 / 开头。",
        "vm_file_exists" => "目标已存在，未覆盖任何文件。请换一个目录或先更名。",
        "vm_file_limit" => "目录过深、条目过多或路径过长，请分批传输。",
        "vm_file_io" => "无法读写文件，请确认路径存在、空间充足且当前账号有权限。",
        "vm_file_changed" | "vm_file_checksum" => "文件在传输时变化或校验失败，未发布副本。",
        "vm_file_connection" => "终端通道中断，未收到完整回执。请核对目标目录再重试。",
        "vm_owner_upgrade" => "请在方便时关机并用新版控制器重新接管，再执行网络诊断。",
        "vm_network_busy" => "这台虚拟机还有任务，请等待完成后重试。",
        "vm_network_unavailable" | "vm_network_timeout" => {
            "未取得完整诊断结果，请检查终端与控制器状态。"
        }
        "vm_disk_shrink" => "只支持扩容，不能缩小已有虚拟磁盘。",
        "vm_hardware_unsafe" | "vm_hardware_inventory" => {
            "无法确认关机、独占磁盘和检查点状态。请检查 Hyper-V 管理器。"
        }
        "vm_hardware_drift" => "实际硬件与登记不一致，请先核对 Hyper-V 的资源设置。",
        "vm_hardware_pending" => "硬件修改未全部确认。请按上次申请的规格重试。",
        "vm_filesystem_pending" => {
            "磁盘已扩容，客机文件系统尚未确认。请确认登录账号可用 sudo，再保存一次相同规格。"
        }
        "vm_backup_invalid" => "备份不完整或校验失败。请选择包含 backup.json 的完整备份目录。",
        "vm_backup_account" => "无法读取备份账号，请在生成备份的 Windows 账户下恢复。",
        "vm_backup_location" => "请将备份存放在应用和虚拟机目录以外的本地文件夹。",
        "vm_disk_in_use" => "磁盘正在使用，请先关闭虚拟机并卸载磁盘。",
        "vm_disk_identity" => "无法为复制的磁盘生成独立标识。",
        "vm_copy_io" => "复制失败，请检查可用空间和目标目录写入权限。",
        "vm_source_channel_busy" => "原机的配对通道正在使用，请先关闭原机再重试。",
        "vm_copy_boot" => "新机初始化未完成，请检查客机登录和 sudo 权限。",
        "vm_duplicate_name" => "已存在同名虚拟机，请更换名称。",
        "vm_name_invalid" => "名称以英文字母开头，限 32 位字母、数字、短横线或下划线。",
        "vm_size_invalid" => "处理器限 1–16 核，启动内存限 4–32 GiB，磁盘限 32–512 GB。",
        "vm_gpu_settings" => "GPU-P 设置无法读取，请检查虚拟机目录和权限。",
        "vm_gpu_host" => "没有找到匹配的 Intel GPU-P 显卡、WSL 内核或驱动。可关机后关闭 GPU-P。",
        "vm_gpu_prepare" => "GPU-P 离线准备失败。原生内核已保留，可在硬件配置中关闭 GPU-P。",
        "vm_gpu_boot" => "GPU-P 内核或显卡未就绪，未开放网络。关机后关闭 GPU-P 可回退。",
        "vm_dynamic_memory_invalid" => {
            "动态内存上下限须为 1–32 GiB 的整数。最小值要小于最大值，启动内存须在两者之间（含边界）。"
        }
        "vm_location_invalid" => {
            "请选择现有的本地磁盘文件夹，避开链接、其他虚拟机和程序目录。请缩短过长的路径。"
        }
        "vm_location_taken" => "安装位置已有同名文件或目录。请更换名称或位置，原文件不会被覆盖。",
        "vm_location_create" => "无法新建虚拟机目录，请检查所选位置的写入权限和磁盘空间。",
        "vm_exit_timezone_unavailable" => {
            "无法通过这台机器的住宅代理查询出口和时区，已取消网络接管。"
        }
        "vm_timezone_unconfirmed" => "客机未能确认住宅出口时区，已停止接管并进入隔离清理。",
        "vm_creation_io" | "vm_image_read" => {
            "无法读取 ISO 或写入新机目录。请检查本地完整路径、权限和磁盘空间。"
        }
        "vm_image_invalid" => "镜像校验未通过。请选择 Ubuntu 26.04.1 Desktop amd64 官方 ISO。",
        "vm_create_busy" => "正在创建或删除虚拟机，请等待完成后重试。",
        "vm_delete_in_use" => {
            "请先关闭虚拟机、断开网卡，确认没有检查点，且系统盘和专用交换机未被其他环境使用。"
        }
        "vm_delete_identity" => {
            "无法核实虚拟机、系统盘或专用交换机的归属，已停止删除。请检查 Hyper-V 和建机记录。"
        }
        "vm_delete_failed" => "未能确认 Hyper-V 删除结果。请检查管理权限和虚拟机状态后重试。",
        "vm_delete_provider" => {
            "无法读取 Hyper-V 管理服务或网络状态。请检查服务和管理员权限后重试。"
        }
        "vm_delete_disk" => "无法核实虚拟磁盘或差分盘的父盘。请确认磁盘路径可访问后重试。",
        "vm_delete_machine" => "Hyper-V 未确认虚拟机已删除。请检查电源状态和检查点后继续删除。",
        "vm_delete_switch" => {
            "Hyper-V 未确认专用交换机已删除。请检查是否有其他网卡连接后继续删除。"
        }
        "vm_delete_timeout" => "Hyper-V 尚未返回删除结果。请等管理任务结束后再点「继续删除」。",
        "vm_delete_incomplete" => {
            "删除尚未完成。请关闭占用该环境文件的程序，检查目录权限后重新点击删除。"
        }
        "vm_slots_full" => "没有空闲的虚拟机网段。",
        "vm_network_occupied" => "拟使用的网络或端口已占用，没有修改现有网络。",
        "vm_insufficient_memory" => "当前内存不足，安装至少需 6 GB 可用内存并为宿主机保留 3 GB。",
        "vm_provision_failed" => "新建失败，请检查 Hyper-V 管理权限、虚拟交换机和安装日志。",
        "vm_install_failed" => "未确认 Ubuntu 安装成功，请检查新机目录中的 install-serial.log。",
        "vm_database_binding" | "vm_database_error" => {
            "无法打开这台虚拟机的配置库，请使用保存配置的 Windows 用户并检查磁盘。"
        }
        "vm_login_invalid" => {
            "请检查登录名和密码。用户名限 32 位小写字母、数字、短横线或下划线，首位不能为数字或短横线。"
        }
        "vm_settings_stale" | "vm_user_fixed" => {
            "配置已变化，或登录名已绑定。请取消后重新打开配置。"
        }
        "vm_proxy_invalid" | "vm_policy_conflict" => {
            "请检查代理协议、服务器、端口、用户名和密码，以及公共策略是否冲突。"
        }
        "vm_key_error" => "无法校验专用登录密钥。请检查 Windows OpenSSH 及当前用户的密钥目录。",
        "vm_user_setup" => "客机未能配置日常账号，请检查用户名冲突、客机服务版本及启动光盘。",
        "vm_ssh_host_changed" => "虚拟机 SSH 主机密钥已变化，已拒绝连接。请先核对虚拟机身份。",
        "vm_busy" => "已有控制器在操作这台虚拟机，请等待状态刷新。",
        "vm_not_active" | "vm_missing_run" | "vm_session_changed" => "会话已变化，未操作新的会话。",
        "vm_ubuntu_unavailable" => "暂时无法开始优化，请检查接管状态及是否有正在执行的优化任务。",
        "vm_record_unavailable"
        | "vm_material_missing"
        | "vm_not_registered"
        | "vm_pointer_unavailable" => "无法读取登记目录或配对文件，请确认磁盘在线且有读取权限。",
        "vm_identity_changed" | "vm_recovery_mismatch" => {
            "虚拟机身份已变化，操作已取消。请核实 VMId 和登记文件。"
        }
        "vm_recovery_required" | "vm_shutdown_unconfirmed" | "shutdown_unconfirmed" => {
            "隔离尚未确认，请在详情中恢复隔离。"
        }
        "uac_cancelled" => "已取消管理员授权，未执行虚拟机操作。",
        "supervisor_failed" | "supervisor_timeout" => {
            "未能确认 Hyper-V 管理操作。请检查本机组件、权限和本轮管理日志。"
        }
        "vm_channel_bind" | "vm_channel_lost" | "vm_channel_closed" => {
            "无法连接虚拟机管理通道，请检查 Hyper-V 套接字和客机服务。"
        }
        "vm_ingress_unavailable" => "专用入口不可用，请检查内部交换机和端口占用。",
        "vm_residential_exit_unavailable"
        | "vm_guest_exit_unavailable"
        | "vm_guest_exit_changed"
        | "vm_residential_exit_mismatch" => {
            "住宅出口核验未通过，已停止本轮接管。请检查住宅代理后再试。"
        }
        "vm_profile_open_failed" | "vm_profile_read_failed" | "vm_policy_invalid" => {
            "无法读取已登记的公共策略，请检查配置库。"
        }
        "vm_settings_required" => "请先通过“更多 → 编辑”保存登录账号。",
        "vm_proxy_missing" => "尚未设置住宅代理，可先在本地启动。",
        "guest_pairing_timeout" => "客机配对超时。请核对客机服务和配对密钥。",
        _ => "操作未完成，请查看虚拟机状态及本轮管理日志。",
    }
}

fn controller_command(
    exe: &Path,
    target: &Target,
    action: Action,
    run: Option<&str>,
) -> Result<Command, &'static str> {
    let mut cmd = Command::new(exe);
    cmd.arg("hyperv")
        .arg("--root")
        .arg(&target.root)
        .arg("--expected-vm")
        .arg(&target.vm_id);
    if matches!(action, Action::Stop | Action::Recover | Action::Probe) {
        let run = run
            .filter(|s| wsl_proxyctl::hyperv_desktop::run_id(s))
            .ok_or("缺少会话编号，请等待状态自动更新。")?;
        cmd.arg("--expected-run").arg(run);
    } else if matches!(action, Action::Start | Action::Local | Action::Delete)
        && let Some(previous) = run
    {
        if !wsl_proxyctl::hyperv_desktop::run_id(previous) {
            return Err("会话编号无效，请等待状态自动更新。");
        }
        cmd.arg("--expected-run").arg(previous);
    }
    cmd.arg(action.verb())
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    Ok(cmd)
}

fn execute(
    exe: &Path,
    target: &Target,
    action: Action,
    run: Option<&str>,
) -> Result<Completion, &'static str> {
    let mut child = controller_command(exe, target, action, run)?
        .spawn()
        .map_err(|_| "无法启动 Hyper-V 控制器。")?;
    // 'start' stays alive for the entire session. Drain only protocol events;
    // never store raw controller output in the GUI log.
    let mut failure = None;
    let mut confirmed = false;
    let mut completion = Completion::Confirmed;
    if let Some(out) = child.stdout.take() {
        for line in BufReader::new(out).lines().map_while(Result::ok) {
            let Ok(v) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            if v["code"] == "hyperv" {
                failure = Some(explanation(v["message"].as_str().unwrap_or_default()));
            }
            confirmed = match action {
                Action::Preflight => {
                    v["step"] == "offline_preflight" && v["result"]["passed"] == true
                }
                Action::Start | Action::Local => {
                    v["step"] == "offline"
                        && v["result"]["success"] == true
                        && v["result"]["vm_disconnected"] == true
                }
                Action::Stop => v["step"] == "stopped" && v["result"] == true,
                Action::Recover => v["step"] == "recovered" && v["result"] == true,
                Action::Probe => v["step"] == "probe_requested" && v["result"] == true,
                Action::Delete => {
                    if v["result"]["metadata_left"] == true {
                        completion = Completion::MetadataLeft;
                    }
                    v["step"] == "deleted" && v["result"]["vm_id"] == target.vm_id
                }
            };
        }
    }
    if child.wait().is_ok_and(|code| code.success()) && confirmed {
        Ok(completion)
    } else {
        Err(failure.unwrap_or("没有收到有效的操作结果，请检查控制器版本和管理日志。"))
    }
}

fn vmconnect() -> Option<PathBuf> {
    use windows_sys::Win32::System::SystemInformation::GetSystemDirectoryW;
    let mut buf = [0u16; 1024];
    // SAFETY: the writable buffer contains exactly the number of UTF-16 units provided.
    let n = unsafe { GetSystemDirectoryW(buf.as_mut_ptr(), buf.len() as u32) } as usize;
    if n == 0 || n >= buf.len() {
        return None;
    }
    Some(PathBuf::from(String::from_utf16(&buf[..n]).ok()?).join("vmconnect.exe"))
}

fn open_console(target: &Target, expected_run: &str) -> ResultMsg {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::System::Com::{
        COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize,
    };
    use windows_sys::Win32::UI::{Shell::ShellExecuteW, WindowsAndMessaging::SW_SHOWNORMAL};
    // Target::load accepts only canonical UUIDs. Recheck binding immediately
    // before requesting UAC. Never elevate the app, a shell or a supplied path.
    if target.registered().is_err()
        || !target.observe().is_ok_and(|s| {
            matches!(s.phase, Phase::Active | Phase::Local)
                && s.run.as_deref() == Some(expected_run)
        })
    {
        return Err("虚拟机状态已变化，请等状态自动更新后重试。");
    }
    let exe = vmconnect()
        .filter(|p| p.is_file())
        .ok_or("找不到系统的 VMConnect，请检查 Hyper-V 管理工具。")?;
    let path: Vec<_> = exe.as_os_str().encode_wide().chain([0]).collect();
    let dir: Vec<_> = exe
        .parent()
        .ok_or("无法定位系统目录。")?
        .as_os_str()
        .encode_wide()
        .chain([0])
        .collect();
    let args: Vec<_> = format!("localhost -G {}", target.vm_id)
        .encode_utf16()
        .chain([0])
        .collect();
    let verb: Vec<_> = "runas".encode_utf16().chain([0]).collect();
    // This short-lived thread owns its COM apartment. A native permission
    // dialog must not enter the main window's event loop or stop its polls.
    // SAFETY: the reserved parameter is null. Balance every successful call.
    if unsafe { CoInitializeEx(std::ptr::null(), COINIT_APARTMENTTHREADED as u32) } < 0 {
        return Err("无法初始化 VMConnect 启动线程。");
    }
    // SAFETY: each string is NUL-terminated and outlives the call. A null
    // parent avoids making this VM console modal to the entire desktop.
    let instance = unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            verb.as_ptr(),
            path.as_ptr(),
            args.as_ptr(),
            dir.as_ptr(),
            SW_SHOWNORMAL,
        )
    };
    // SAFETY: paired with the successful initialization on this thread.
    unsafe { CoUninitialize() };
    if instance as isize <= 32 {
        return Err("未能打开控制台，请确认已授权 VMConnect。");
    }
    Ok(())
}

impl Machine {
    fn new(entry: Option<wsl_proxyctl::hyperv_desktop::catalog::Entry>, unavailable: bool) -> Self {
        let (tx, rx) = mpsc::channel();
        Self {
            name: entry
                .as_ref()
                .map_or_else(|| NAME.to_owned(), |e| e.spec.name.clone()),
            spec: entry.as_ref().map(|e| e.spec.clone()),
            guest: entry
                .as_ref()
                .map(|e| e.network().guest.to_string())
                .unwrap_or_default(),
            details: None,
            ingress: entry
                .as_ref()
                .map(|e| e.network().ingress.to_string())
                .unwrap_or_default(),
            created: None,
            editor: None,
            saving: false,
            target: entry.map(|e| e.target),
            tx,
            rx,
            unavailable,
            pending: None,
            after: None,
            reading: false,
            watch: None,
            opening_console: false,
            last: None,
            sample: None,
            probe_count: None,
            diagnosis: None,
            message: None,
        }
    }
    pub(super) fn visible(&self) -> bool {
        self.target.is_some() || self.unavailable
    }
    pub(super) fn phase(&self) -> Option<Phase> {
        if self.unavailable {
            return None;
        }
        match self.pending {
            Some(Action::Stop | Action::Recover) => Some(Phase::Stopping),
            Some(Action::Start | Action::Local) => Some(Phase::Starting),
            _ => self.sample.as_ref().map(|s| s.phase),
        }
    }
    pub(super) fn running(&self) -> bool {
        self.phase() == Some(Phase::Active)
    }
    pub(super) fn rechecking(&self) -> bool {
        self.live().is_some_and(|live| {
            live["exit_retry"].as_u64().unwrap_or(0) > 0
                || live["isolation"]["dns"]["rechecking"] == true
        })
    }
    pub(super) fn local(&self) -> bool {
        self.phase() == Some(Phase::Local)
    }
    fn local_start(&self) -> bool {
        self.sample
            .as_ref()
            .is_some_and(|s| s.configured && !s.proxy_ready)
    }
    pub(super) fn in_use(&self) -> bool {
        self.saving
            || self.pending.is_some()
            || self
                .sample
                .as_ref()
                .is_some_and(|s| !matches!(s.phase, Phase::Idle | Phase::DeletePending))
            || (self.target.is_some() && self.sample.is_none() && !self.unavailable)
    }
    pub(super) fn main_action(&self) -> Option<Action> {
        if self.pending.is_some()
            || self.saving
            || (self.editor.is_some() && !self.running() && !self.local())
        {
            return None;
        }
        match self.phase()? {
            Phase::Idle => Some(Action::Start),
            Phase::Active | Phase::Local | Phase::Unconfirmed => Some(Action::Stop),
            Phase::Recover => Some(Action::Recover),
            _ => None,
        }
    }
    pub(super) fn label(&self) -> &'static str {
        if self.deleting() {
            return "删除中";
        }
        match self.phase() {
            Some(Phase::Idle) => "未接管",
            Some(Phase::DeletePending) => "删除未完成",
            Some(Phase::Starting) => "启动中",
            Some(Phase::Active) if self.rechecking() => "断网重试中",
            Some(Phase::Active) => "接管中",
            Some(Phase::Local) => "仅本地",
            Some(Phase::Stopping) => "隔离中",
            Some(Phase::Recover) => "需要恢复",
            Some(Phase::Unconfirmed) => "保护待核实",
            Some(Phase::Verifying) => "验证中",
            None if self.unavailable => "无法读取",
            None => "读取中",
        }
    }
    pub(super) fn deleting(&self) -> bool {
        self.pending == Some(Action::Delete)
    }
    fn can_delete(&self) -> bool {
        self.target.is_some()
            && self.phase().is_some_and(|p| Action::Delete.allowed(p))
            && !self.in_use()
            && self.editor.is_none()
            && self.after.is_none()
            && !self.opening_console
    }
    pub(super) fn live(&self) -> Option<&Value> {
        self.sample
            .as_ref()
            .filter(|_| self.running())
            .map(|s| &s.live)
    }
    fn launch_console(&mut self) -> ResultMsg {
        if (!self.running() && !self.local()) || self.opening_console {
            return Err("请先确认虚拟机正在接管。");
        }
        let target = self.target.clone().ok_or("虚拟机未登记。")?;
        let run = self
            .sample
            .as_ref()
            .and_then(|s| s.run.clone())
            .ok_or("虚拟机会话未确认。")?;
        let tx = self.tx.clone();
        std::thread::Builder::new()
            .name("hyperv-console".into())
            .spawn(move || {
                let _ = tx.send(Event::Console(open_console(&target, &run)));
            })
            .map_err(|_| "无法启动控制台线程。")?;
        self.opening_console = true;
        Ok(())
    }
    pub(super) fn refresh_on_focus(&mut self) {
        if !self.reading
            && self
                .last
                .is_some_and(|at| at.elapsed() >= Duration::from_secs(2))
        {
            self.last = None;
        }
    }
    fn begin(
        &mut self,
        action: Action,
        expected: Option<&str>,
        follow: Option<Follow>,
    ) -> ResultMsg {
        let target = self.target.clone().ok_or("未登记虚拟机。")?;
        let current = self.sample.as_ref().ok_or("正在读取虚拟机状态。")?;
        if self.unavailable
            || self.saving
            || (self.editor.is_some() && matches!(action, Action::Start | Action::Local))
            || self.pending.is_some()
            || (action == Action::Delete && !self.can_delete())
            || !action.allowed(current.phase)
            || current.run.as_deref() != expected
        {
            return Err("虚拟机会话已变化，请等状态自动更新后重试。");
        }
        let exe = super::backend::hyperv_controller()?;
        let run = current.run.clone();
        let tx = self.tx.clone();
        std::thread::Builder::new()
            .name("hyperv-control".into())
            .spawn(move || {
                let result = execute(&exe, &target, action, run.as_deref());
                let _ = tx.send(Event::Finished(action, result));
            })
            .map_err(|_| "无法启动虚拟机操作线程。")?;
        self.pending = Some(action);
        self.watch = None;
        self.last = None;
        self.after = follow;
        if action == Action::Probe {
            self.probe_count = current.live["exit_checks"].as_u64();
        }
        self.message = None;
        Ok(())
    }
}

impl Desktop {
    pub(super) fn forwarding_data(&self) -> impl Iterator<Item = &Value> {
        self.sessions
            .iter()
            .filter(|_| self.status_valid)
            .chain(self.vm.rows().filter_map(Machine::live))
    }
    pub(super) fn prompt_vm_first(
        &mut self,
        follow: Follow,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.vm.editing() {
            self.vm_notice("请先完成虚拟机的创建或编辑。", true);
            return;
        }
        if let Some(index) = self.vm.items.iter().position(Machine::in_use) {
            self.vm.index = index;
        }
        if let Some(action @ (Action::Stop | Action::Recover)) = self.vm.main_action() {
            self.vm_prompt(action, Some(follow), window, cx);
        } else {
            self.vm_notice("正在处理虚拟机，或状态尚未确认。请稍后重试。", true);
        }
    }
    pub(super) fn open_vm(&mut self, cx: &mut Context<Self>) {
        if self.environment_editor.is_some() {
            self.fail("请先保存或取消正在编辑的 WSL 环境，再切换到虚拟机。", cx);
            return;
        }
        self.vm.selected = true;
        self.vm.refresh_on_focus();
        self.open_page(Page::Environment, cx);
    }

    fn vm_notice(&mut self, message: impl Into<String>, warning: bool) {
        let message = message.into();
        self.vm.message = Some((warning, message.clone()));
        self.reminder = Some(Reminder {
            warning,
            message: format!("{} · {message}", self.vm.name),
        });
    }

    fn refresh_vm_after_edit(&mut self) {
        self.vm.editor = None;
        self.vm.diagnosis = None;
        self.vm.details = None;
        self.vm.last = None;
        self.vm.spec = self
            .vm
            .target
            .as_ref()
            .and_then(|t| t.registered().ok())
            .map(|e| e.spec);
    }

    fn vm_begin(
        &mut self,
        action: Action,
        expected: Option<&str>,
        follow: Option<Follow>,
        cx: &mut Context<Self>,
    ) {
        if self.exiting || self.confirmation.is_some() {
            return;
        }
        if let Err(msg) = self.vm.begin(action, expected, follow) {
            self.vm_notice(msg, true);
        }
        cx.notify();
    }

    pub(super) fn vm_prompt(
        &mut self,
        action: Action,
        follow: Option<Follow>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if action == Action::Start && self.vm.sample.as_ref().is_some_and(|s| !s.configured) {
            self.open_vm(cx);
            if self.vm.selected {
                self.edit_vm(window, cx);
            }
            return;
        }
        let action = if action == Action::Start && self.vm.local_start() {
            Action::Local
        } else {
            action
        };
        let Some(phase) = self.vm.phase().filter(|p| action.allowed(*p)) else {
            self.vm_notice("请等待虚拟机操作结束，或先在详情里恢复隔离。", true);
            return;
        };
        let expected = self.vm.sample.as_ref().and_then(|s| s.run.clone());
        let expected_target = self.vm.target.clone();
        let message = match action {
            Action::Delete => {
                if !self.vm.can_delete() {
                    self.vm_notice("请先关闭虚拟机并等待当前操作结束。", true);
                    return;
                }
                "将永久删除这台虚拟机、系统盘及盘内所有文件，同时清除专用交换机、登录密钥和代理配置。此操作无法撤销，请先备份需要保留的文件。"
            }
            Action::Local => "虚拟机将在断开网卡的状态下启动。可以使用终端和控制台，无法访问外网。",
            Action::Start => {
                "只启动这台虚拟机。登录前按住宅出口同步时区，核对隔离和出口后开放网络。关闭窗口会保留接管。"
            }
            Action::Stop => "这台虚拟机将断网并关机，里面的程序都会退出。不会切换到直连。",
            Action::Recover => {
                "重新核对本轮记录，断开专用网卡并关闭这台虚拟机，清理它的临时许可。不会恢复直连。"
            }
            _ => {
                self.vm_begin(action, expected.as_deref(), follow, cx);
                return;
            }
        };
        let extra = match follow {
            Some(Follow::Exit) if super::backend::external_owner() => {
                "完成后会另行确认退出界面，保留已连接的 WSL 后台。"
            }
            Some(Follow::Exit) => "完成后会另行确认退出和 WSL 操作。",
            Some(Follow::StopAll) if !self.owned_sessions().is_empty() => {
                "完成后会另行确认是否停止 WSL 接管。"
            }
            _ => "本次操作只针对 Hyper-V 虚拟机。",
        };
        let text = if action == Action::Delete {
            let Some(target) = &expected_target else {
                return;
            };
            format!("{message}\n\nVMId：{}", target.vm_id)
        } else {
            format!("{message}\n\n{extra}")
        };
        let view = cx.entity().clone();
        let dialog = MessageDialog::confirm(
            "hyperv-confirm",
            format!("{} · {}", action.title(), self.vm.name),
            action.title(),
            move |_, cx| {
                view.update(cx, |this, cx| {
                    if this.vm.target != expected_target {
                        this.vm_notice("虚拟机已切换，操作已取消。", true);
                        return;
                    }
                    this.vm_begin(action, expected.as_deref(), follow, cx)
                });
            },
        );
        let dialog = if phase == Phase::Idle && action != Action::Delete {
            dialog
        } else {
            dialog.danger()
        };
        window.open_dialog(cx, move |d, _, cx| {
            dialog.render(d, div().text_sm().child(text.clone()), cx)
        });
    }

    /// Only an acknowledged deletion of this row may remove it from the fleet.
    fn vm_poll_one(&mut self, traffic_changed: &mut bool, cx: &mut Context<Self>) -> bool {
        while let Ok(event) = self.vm.rx.try_recv() {
            match event {
                Event::Utility(result) => self.finish_utility(result),
                Event::Bytes(n) => {
                    self.vm.message = Some((
                        false,
                        format!("已传输 {:.2} MiB，完成后将校验文件。", n as f64 / 1048576.),
                    ))
                }
                Event::Progress(progress) => self.vm.message = Some((false, progress.into())),
                Event::Created(result) => self.vm.created = Some(result),
                Event::Maintenance(result) => {
                    self.vm.saving = false;
                    self.vm.last = None;
                    match result {
                        Ok(message) => {
                            self.refresh_vm_after_edit();
                            self.vm_notice(message, false);
                        }
                        Err(error) => self.vm_notice(error, true),
                    }
                }
                Event::PartialEdit(error) => {
                    self.vm.saving = false;
                    self.refresh_vm_after_edit();
                    self.vm_notice(
                        format!("账号与代理已保存。硬件修改未完成，请重新编辑。{error}"),
                        true,
                    );
                }
                Event::Saved(result) => {
                    self.vm.saving = false;
                    match result {
                        Ok(()) => {
                            self.vm.diagnosis = None;
                            self.vm.editor = None;
                            self.vm.details = None;
                            self.vm_notice(
                                "已保存，下次启动时应用。可通过“更多 → 编辑”查看登录密码。",
                                false,
                            );
                            self.vm.last = None;
                        }
                        Err(message) => self.vm_notice(message, true),
                    }
                }
                Event::Console(result) => {
                    self.vm.opening_console = false;
                    self.vm.last = None;
                    if let Err(message) = result {
                        self.vm_notice(message, true);
                    }
                }
                Event::Sample(result, watch, details) => {
                    self.vm.reading = false;
                    // A command started or completed after this read began.
                    if self.vm.last.is_none() {
                        continue;
                    }
                    self.vm.last = Some(Instant::now());
                    if let Some(details) = details {
                        self.vm.details = Some(*details);
                        cx.notify();
                    } else if result.is_err() {
                        self.vm.details = None;
                    }
                    *traffic_changed |= self.vm.running()
                        || result.as_ref().is_ok_and(|obs| obs.phase == Phase::Active);
                    match result {
                        Ok(obs) => {
                            self.vm.watch = watch;
                            if !self.vm.unavailable
                                && self.vm.sample.as_ref() == Some(&obs)
                                && self.vm.pending.is_none()
                                && self.vm.probe_count.is_none()
                            {
                                continue;
                            }
                            if self.vm.unavailable {
                                self.vm.unavailable = false;
                                self.vm.message = None;
                            }
                            let ready = obs.phase == Phase::Active;
                            let local = obs.phase == Phase::Local;
                            let updated = self.vm.probe_count.is_some_and(|old| {
                                obs.live["exit_checks"].as_u64().is_some_and(|n| n > old)
                            });
                            if self
                                .vm
                                .sample
                                .as_ref()
                                .is_none_or(|old| old.phase != obs.phase || old.run != obs.run)
                            {
                                self.vm.diagnosis = None;
                            }
                            self.vm.sample = Some(obs);
                            if local && self.vm.pending == Some(Action::Local) {
                                self.vm.pending = None;
                                self.vm_notice("可以打开终端了。网卡已断开，仅限本地使用。", false);
                            }
                            if ready && self.vm.pending == Some(Action::Start) {
                                self.vm.pending = None;
                                self.vm_notice("接管已就绪，住宅出口核验一致。", false);
                            }
                            if updated {
                                self.vm.probe_count = None;
                                self.vm_notice("复查通过，住宅出口一致。", false);
                            }
                            if !ready {
                                self.vm.probe_count = None;
                            }
                        }
                        Err(e) => {
                            self.vm.watch = None;
                            let message = explanation(&e);
                            if self.vm.unavailable
                                && self.vm.message.as_ref().is_some_and(|(_, m)| m == message)
                            {
                                continue;
                            }
                            self.vm.unavailable = true;
                            self.vm.message = Some((true, message.into()));
                        }
                    }
                }
                Event::Finished(action, result) => {
                    let owned = self.vm.pending == Some(action);
                    if owned {
                        self.vm.pending = None;
                    }
                    if let Err(error) = result {
                        if owned {
                            self.vm.after = None;
                        }
                        self.vm.probe_count = None;
                        self.vm_notice(error, true);
                    } else if owned {
                        match action {
                            Action::Delete => {
                                if result == Ok(Completion::MetadataLeft) {
                                    self.vm_notice("虚拟机、系统盘和专属数据已删除，部分登记或锁文件未能清理。", true);
                                } else {
                                    self.vm_notice("已删除虚拟机、系统盘和专属数据。", false);
                                }
                                cx.notify();
                                return true;
                            }
                            Action::Start | Action::Local => self.vm_notice("会话已结束。", false),
                            Action::Preflight => {
                                self.vm_notice("离线预检通过，启动时还会检查虚拟机及网络。", false)
                            }
                            Action::Probe => self.vm_notice("正在复查住宅出口。", false),
                            Action::Stop | Action::Recover => {
                                self.vm_notice("已确认虚拟机关机、网卡断开。", false);
                            }
                        }
                    }
                    self.vm.last = None;
                }
            }
            cx.notify();
        }
        false
    }

    fn vm_follow(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(follow) = self.vm.after
            && self.vm.pending.is_none()
            && !self.vm.reading
            && self.vm.phase() == Some(Phase::Idle)
            && !window.has_active_dialog(cx)
        {
            self.vm.after = None;
            if self.vm.in_use() {
                self.prompt_vm_first(follow, window, cx);
                return;
            }
            match follow {
                Follow::Exit => self.request_exit(cx),
                Follow::StopAll if !self.owned_sessions().is_empty() => {
                    self.prompt_stop_all(window, cx)
                }
                _ => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Action, Path, PathBuf, Phase, Target, controller_command, explanation};

    #[test]
    fn residential_details_read_saved_proxy_for_this_vm_only() {
        use super::{Details, Observation, ProxyDetails};
        use serde_json::json;
        use wsl_proxyctl::hyperv_desktop::settings::Profile;

        let root = std::env::temp_dir().join(format!("wpl-proxy-details-{}", std::process::id()));
        std::fs::create_dir(&root).unwrap();
        let mut target = Target {
            root: root.clone(),
            vm_id: "00000000-0000-0000-0000-000000000001".into(),
        };
        let mut profile = Profile {
            revision: 1,
            username: "dev".into(),
            password: "guest-example".into(),
            crypt: String::new(),
            residential: json!({"protocol":"socks5","ip":"proxy.example","port":1080,
                "username":"sample-account","password":"p@ss:Test-123!"}),
            public_key: String::new(),
            host_key: None,
        };
        let mut obs = Observation {
            phase: Phase::Idle,
            run: None,
            offline_confirmed: true,
            configured: true,
            proxy_ready: true,
            proxy: "SOCKS5 · 已保存".into(),
            live: json!(null),
        };
        assert!(Details::read(&target, &obs).proxy.is_none());
        target.save_profile(&profile, 0).unwrap();
        for phase in [Phase::Idle, Phase::Local, Phase::Active] {
            obs.phase = phase;
            let d = Details::read(&target, &obs);
            let r = d.proxy.unwrap();
            assert_eq!(d.username.as_deref(), Some("dev"));
            assert_eq!(r.server, "proxy.example:1080");
            assert_eq!(r.username, "sample-account");
            assert_eq!(r.password, "p@ss:Test-123!");
        }
        profile.revision = 2;
        profile.residential = json!({"protocol":"http","ip":"192.0.2.20","port":8080});
        target.save_profile(&profile, 1).unwrap();
        obs.phase = Phase::Idle;
        obs.proxy = "HTTP · 已保存".into();
        let changed = Details::read(&target, &obs).proxy.unwrap();
        assert_eq!(changed.server, "192.0.2.20:8080");
        assert_eq!(
            (changed.username.as_str(), changed.password.as_str()),
            ("—", "—")
        );
        obs.proxy_ready = false;
        assert!(Details::read(&target, &obs).proxy.is_none());
        obs.proxy_ready = true;
        target.vm_id = "00000000-0000-0000-0000-000000000002".into();
        assert!(Details::read(&target, &obs).proxy.is_none());
        assert!(ProxyDetails::saved(&json!({"ip":"","port":0})).is_none());
        assert!(ProxyDetails::saved(&json!({"ip":"proxy.example","port":65536})).is_none());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn every_vm_command_is_scoped_and_contains_no_wsl_or_secret_options() {
        let vm = Target {
            root: PathBuf::from(r"D:\VM lab"),
            vm_id: "00000000-0000-0000-0000-000000000001".into(),
        };
        let exe = Path::new(r"D:\Program\wsl-proxyctl.exe");
        for action in [
            Action::Start,
            Action::Local,
            Action::Preflight,
            Action::Recover,
            Action::Stop,
            Action::Probe,
            Action::Delete,
        ] {
            let cmd = controller_command(exe, &vm, action, Some("deadbeef1234")).unwrap();
            let args: Vec<_> = cmd.get_args().map(|s| s.to_str().unwrap()).collect();
            let mut expected = vec!["hyperv", "--root", r"D:\VM lab", "--expected-vm", &vm.vm_id];
            if action != Action::Preflight {
                expected.extend(["--expected-run", "deadbeef1234"]);
            }
            expected.push(action.verb());
            assert_eq!(args, expected);
        }
        for action in [Action::Stop, Action::Probe, Action::Recover] {
            assert!(controller_command(exe, &vm, action, None).is_err());
            assert!(controller_command(exe, &vm, action, Some("../bad")).is_err());
        }
        assert!(controller_command(exe, &vm, Action::Delete, Some("../bad")).is_err());
    }

    #[test]
    fn no_desktop_mutation_during_verification_and_no_start_from_uncertain_state() {
        for action in [
            Action::Start,
            Action::Local,
            Action::Preflight,
            Action::Recover,
            Action::Stop,
            Action::Probe,
            Action::Delete,
        ] {
            for phase in [Phase::Verifying, Phase::Stopping, Phase::Starting] {
                assert!(!action.allowed(phase));
            }
        }
        assert!(!Action::Start.allowed(Phase::Unconfirmed));
        assert!(Action::Stop.allowed(Phase::Unconfirmed));
        assert!(!Action::Probe.allowed(Phase::Recover));
        assert!(Action::Recover.allowed(Phase::Recover));
        assert!(Action::Probe.allowed(Phase::Active));
        assert!(Action::Start.allowed(Phase::Idle));
        assert!(Action::Local.allowed(Phase::Idle));
        assert!(!Action::Local.allowed(Phase::Active));
        assert!(Action::Stop.allowed(Phase::Local));
        assert!(!Action::Probe.allowed(Phase::Local));
    }

    #[test]
    fn only_known_diagnostics_are_translated() {
        assert!(!explanation("unknown secret example").contains("secret"));
        assert!(explanation("vm_identity_changed").contains("VMId"));
        assert!(explanation("vm_session_changed").contains("会话"));
        assert!(explanation("uac_cancelled").contains("取消"));
    }
}
