# PowerShell 脚本与原生安装器复审

审查日期：2026-12-19
工作区：`D:\workspace\dick-wsl-proxy`
提交号：工作区当前未提交改动

## 盘点结果

本轮开始时仓库有五类项目自带 PowerShell 文件。

| 原文件 | 用途 | 处理 |
| --- | --- | --- |
| `packaging/windows/common.ps1` | 清单校验、权限检查、后台维护锁、事务替换、恢复 | 删除，迁入 `src/installer.rs` |
| `packaging/windows/install.ps1` | 安装和升级入口 | 删除，改为 `wsl-proxy-installer.exe install` |
| `packaging/windows/uninstall.ps1` | 卸载入口 | 删除，改为 `wsl-proxy-installer.exe uninstall` |
| `scripts/smoke-install-windows.ps1` | 发布包冒烟测试 | 删除，改为 `scripts/smoke-install-windows.py`，调用原生安装器 |
| `scripts/test-ingress-resources.ps1` | Windows 句柄、线程和私有内存采样 | 删除，改为 `scripts/test-ingress-resources.py`，通过 Windows API 采样 |

生产代码中桌面快捷方式原先通过 PowerShell `WScript.Shell` 创建，现改为
`IShellLinkW`、`IPersistFile` 和 Shell Known Folder COM 接口。桌面升级原先生成
PowerShell helper 并调用 `install.ps1`，现直接启动包内 `wsl-proxy-installer.exe`。

客机应用兼容性代码仍为受管链接识别 `powershell.exe`、`pwsh.exe`，但固定的时间查询现在
完全在客机内生成结果，不再启动宿主解释器。未知参数返回拒绝。`cmd.exe /c` 中直接或明显
提到 PowerShell、`pwsh` 的命令也在启动原始 `cmd.exe` 前拒绝，避免间接拉起宿主解释器。
其他 Windows 程序和绕过受管链接的显式路径仍属于 Windows 互操作边界，不由这个时间查询
shim 伪装成代理。

## 原生实现保留的安全边界

- 只接受 `x86_64-pc-windows-msvc`、固定产品名、固定版本格式和固定的三个 EXE。
- 逐文件核对 manifest 的路径、大小和 SHA-256，拒绝未知根文件、越界路径、重复记录、符号链接和重解析点。
- 读取 Windows 所有者和 DACL。当前用户、SYSTEM、Administrators 是可信写入者，其他可写身份会拒绝。
- 新建暂存目录时使用受保护 DACL，并把安装器写入的文件设为当前用户所有。
- 安装、升级、卸载和恢复继续使用同一用户的 controller maintenance 握手。活动接管、待恢复状态、窗口未关闭和外部 broker 都拒绝改变文件。
- 事务 journal 仍记录旧版本、新版本、文件 allowlist、stage 和 backup。恢复只会处理记录且哈希仍匹配的文件，运行时数据继续保留。
- 升级 helper 先把自身复制到更新目录，再由副本解压并启动新包安装器，避免运行中的安装器锁住目标目录里的安装器 EXE。
- 未实现管理员静默提权。当前包仍是当前用户安装模型，安装器不会调用 `runas`，也不会改变 UAC 或执行策略。
- 受管 PowerShell 时间查询只使用客机的时区文件和 Windows 时区 ID。未识别命令不再 `execv`
  原始 `powershell.exe` 或 `pwsh.exe`，`cmd.exe` 也不能通过明显的 PowerShell 命令间接启动它们。

## Argus 参考

参考了 Ray-lea/Argus 的[特权服务架构](https://github.com/Ray-lea/Argus/blob/main/docs/architecture/privileged-service.md)
和[Windows 安装器模板](https://github.com/Ray-lea/Argus/blob/main/packaging/windows/installer-template.nsi)。
Argus 的提权边界是显式用户动作调用 `ShellExecuteExW("runas")`，服务放在受保护目录，
通过固定 IPC、SID/令牌校验和 ACL 约束操作，并用新文件、旧文件 hard-link、原子替换和
失败回滚完成服务升级。

本项目没有照搬 `runas`。现有发布包是未签名、当前用户可写的 ZIP，把普通用户可写的
安装目录交给管理员 helper 会扩大提权风险。原生迁移保留了标准用户边界和现有事务语义。
若以后改成受保护 Program Files 安装，需要同时加入签名清单、受保护服务、固定 IPC 和
明确的 `runas` 用户确认，不能只给当前安装器加一个管理员参数。

## 验证

- Windows `cargo check --workspace --all-targets` 通过。
- Windows `cargo build --locked --workspace --release` 通过，生成
  `wsl-proxy-installer.exe`。
- Windows `cargo test --locked -p wsl-proxy-desktop --all-targets` 通过，154 项。
- `scripts/test_package_windows.py` 通过，7 项。
- 原生安装器冒烟测试通过，全新安装、同包重装无变化、篡改包拒绝、卸载清理均通过。
- `scripts/test-ingress-resources.py --samples 1` 通过，完成 10 个 TCP/UDP 生命周期，采样到
  7 个线程和 135 个句柄。
- 仓库中不再有项目自带 `.ps1` 文件。
- `src/guest/test_time_query.py` 的 12 项测试通过，覆盖客机内结果生成、拒绝未知命令和
  `cmd.exe` 间接调用拦截。

`README.md` 和 `README.en.md` 已改为原生安装器命令。历史决策、讨论和计划文档仍保留
当时的 PowerShell 描述，作为历史记录，后续设计文档统一更新时再合并现行结论。
