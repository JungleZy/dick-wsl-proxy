# PowerShell 兼容调用与 Windows 发布链路复审

审查日期：2026-12-19
工作区：`D:\workspace\dick-wsl-proxy`
提交号：工作区当前未提交改动

## 调用盘点

生产代码中没有安装器、升级器或快捷方式再启动 PowerShell。剩余产品调用集中在
`src/guest/time_query.py` 和 `src/guest/time_config.py`，它们为受管 WSL 客体内的
`powershell.exe`、`pwsh.exe`、`cmd.exe` 和 `tzutil.exe` 建立同名链接，用于时区和时间兼容。

GitHub Actions 中的 `shell: pwsh` 只负责 Windows runner 的构建编排，不会进入发布包。
README、计划、讨论和历史审查里的 PowerShell 文本是命令示例或历史记录，按仓库规则没有在
本实现任务中改写架构和决策文档。

发布 EXE 的字符串扫描还会在 `wsl-proxy-desktop.exe` 中看到 `powershell.exe` 和 `pwsh.exe`。
这来自 `gpui-pre-util/which` 的 Windows PATH 搜索常量，没有对应的项目调用点。

## 本轮替换

- `powershell.exe` 和 `pwsh.exe` 的固定时间查询在 WSL 客机内直接计算，不再启动宿主解释器。
- 支持的查询包括 Windows 时区 ID、常用时区属性、日期格式、`DateTimeOffset` 和 UTC 偏移。
- 未识别、脚本、编码命令、复合命令和网络命令返回 126，且不调用 `execv`。
- `cmd.exe /c` 中直接或明显提到 PowerShell、`pwsh` 的命令在启动原始 `cmd.exe` 前拒绝。
- 其他 Windows 程序的既有互操作路径保持不变。显式 Windows 路径、绕过受管链接的 PATH 或大小写仍属于 WSL Windows 互操作边界，不能由时间 shim 伪装成代理出口。

## 发布链路

Windows 原生 MSVC 工具链完成了三目标构建，目标是 `wsl-proxyctl.exe`、
`wsl-proxy-installer.exe` 和 `wsl-proxy-desktop.exe`。发布流程逐个检查三份 PE 的导入表，
三份文件都没有 C runtime DLL。构建记录、包清单和安装器 SHA-256 检查均通过。

原生安装器冒烟结果如下：

```text
installed_version: wsl-proxyctl 0.9.1
installed_files: 818
reinstall_unchanged: true
tampered_refused: true
uninstall_clean: true
```

## 测试结果

- Windows `cargo fmt --all -- --check` 通过
- Windows `cargo check --locked --workspace --all-targets` 通过
- Windows `cargo clippy --locked --workspace --all-targets -- -D warnings` 通过
- Windows `cargo build --locked --workspace --release` 通过
- Rust 测试套件报告 154、31 和 387 项通过，另有 1、3 项忽略
- 客体测试报告 107、4、16 和 12 项通过
- 打包测试报告 7 项通过
- 入口资源测试完成 10 个 TCP/UDP 生命周期

Rust 测试输出末尾出现过一次测试列表的非致命 BrokenPipe 文本，随后所有测试结果均为通过，
进程退出成功。包测试和安装冒烟在同一份 Windows release 工作区上重新执行并通过。

## 仍需注意

发布包仍未签名。SHA-256 能发现传输或文件篡改，不能单独证明发布者身份。受管链接无法阻止
用户使用显式 Windows 路径或其他 Windows 程序绕过 WSL 互操作规则，这不属于本轮 PowerShell
兼容调用的直接执行路径。
