# Docker 新网桥与 UDP 冷启动复测

审查基线为 `dc81dde`（`v0.9.11`）。本地控制器基于同一工作区，用 Windows x64 MSVC release 构建，版本号仍为 0.9.11。实机运行的控制器 SHA-256 为 `4badd20bf993bad0917406cff6a6f2b34728366030d21dffa69fa11761575d15`。

## 复现与修复

在已接管的 WSL 2 发行版中，创建 Docker 网桥后立即启动本地 Deno 容器。按 STUN 事务 ID 分别统计发往代理入口的报文和来自住宅出口的应答。测试不等待网桥同步，也不重发丢失的请求。

- 正式版两轮首发分别在 369、403 毫秒，首次观察到网桥规则分别在 3402、3182 毫秒。两轮都是后 2 个请求进入代理，前 6 个被阻断。
- 单独启用网桥修复，保留旧版 Windows 转发逻辑。同一端口连续发送 8 包，两轮均有 8 包进入代理，但都只有首包收到应答。原来 SOCKS5 UDP 关联建立期间只保留第一个报文。
- 接管会话现在监听 Linux 网桥变化，按本发行版 Docker 清单核实归属，在原有锁内复验身份、规则完整性和撤销状态。先更新独立防护，再按地址族原子提交自有链上的变化。周期检查继续处理漏报和监听器退出。
- Windows 双栈转发对每个建立中的映射按序保留最多 8 包或 128 KiB。发送前复核连接代次、原始目标和路由。队列满、映射失效或代理拒绝时丢弃，保留直连限制。

## Windows 与实机验证

| 检查 | 结果 |
| --- | --- |
| Windows 工作区 | 格式和 Clippy 通过，594 项通过，4 项默认忽略 |
| Windows release 控制器测试 | 399 项通过，3 项性能基准默认忽略 |
| Guest 脚本 | 4 组共 151 项通过 |
| 立即启动并连续发包 | 3 轮同端口、3 轮混合端口、2 轮复用自定义桥名，64/64 通过，所有首包均在规则就绪后发出 |
| 规则可见时间 | 从调用建网到首次观察到 IPv4 网桥规则约 271～405 毫秒，采样间隔约 50 毫秒 |
| 阻断代理入口 | 仅丢弃本轮 8 个测试事务，全部命中已重定向路径，0 应答，0 未经代理的同事务报文 |
| 监听器中断 | 单独结束监听进程，2.94 秒后发现替代进程，新网桥再发 8 包全部匹配住宅出口 |
| 应用链路 | `deno task --cwd components/edge-runtime test:proc` 用时 72.82 秒，185 项通过，含 PostgreSQL 和 PgBouncer。容器、网络、卷、镜像清单与 Git 工作区状态前后一致 |
| 撤除临时规则后 | WSL、默认网桥、新网桥各 5 次 STUN 均匹配住宅出口，3 处 HTTPS 均匹配，WSL 和 Docker 的 HTTP/3 均协商出 h3 并匹配住宅出口 |

切换控制器前先加临时出站保护。它在切换期间拦截了 17 个不符合放行条件的报文，未采集这些报文的目的地址，无法断定其来源或用途。恢复接管后移除了该保护。在随后覆盖冷启动、应用测试和故障演练的独立出站审计中，未匹配接管规则的 TCP、UDP、DNS、IPv6 和其他报文计数均为 0。另在隔离网络命名空间中验证 32 条路径，防护生效期间的网桥增删、规则刷新、服务重绑和重定向撤销均无直连包通过。

## 复测方法与边界

从 Windows 对已接管且已核验住宅出口的环境运行。需要本地镜像 `denoland/deno:alpine-2.9.0` 和可用的 Cloudflare STUN。脚本结束时删除本轮容器、网络和临时计数表。

```powershell
python -X utf8 scripts/test-docker-udp-startup.py --controller $controller --distro $distro --rounds 3 --burst
python -X utf8 scripts/test-docker-udp-startup.py --controller $controller --distro $distro --rounds 3
python -X utf8 scripts/test-docker-udp-startup.py --controller $controller --distro $distro --rounds 2 --burst --named-bridge
python -X utf8 scripts/test-docker-udp-startup.py --controller $controller --distro $distro --block-ingress
python -X utf8 scripts/test-docker-guard.py --distro $distro
```

本次实机采用控制器直连住宅 SOCKS5，未强制双跳或执行整机睡眠。白名单 TCP 保留原有直连策略。事件通知不能保证内核调度、Docker 发布网络清单和上游应答的时间上限。规则未就绪时仍可能丢包。测试结果仅覆盖以上样本。
