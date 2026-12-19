# limu-3 `test:proc` 完整应用链路审查

审查日期：2026-12-20  
工作区：`D:\workspace\dick-wsl-proxy`  
提交号：`1443329`

## 结论

limu-3 完整 `test:proc` 已通过。首次运行在 Docker 基础镜像首次拉取和构建上下文准备阶段达到测试脚本的 300 秒上限，应用测试尚未开始。预拉取 Dockerfile 的基础镜像后重试，完整测试输出 `全部通过`，耗时约 98.2 秒。

## 首次运行

测试使用 nvm 管理的 Node.js `v24.24.0` 和 Deno `2.9.0`，执行命令如下：

```bash
source /home/eric/.nvm/nvm.sh
nvm use 24.24.0
deno task --cwd components/edge-runtime test:proc
```

第一次运行在构建 `limu/edge-runtime:proctest-*` 时超时。超时点位于 Docker 基础镜像首次拉取和构建上下文准备期间，入口函数、数据库连接和应用断言尚未执行。测试脚本按设计中止构建进程。

## 重试结果

重试前缓存了以下 Docker 基础镜像，没有调整测试超时，也没有跳过构建或应用断言：

- `denoland/deno:alpine-2.9.0`
- `node:24.16.0`
- `supabase/edge-runtime:v1.74.0`

重试后的完整应用链路全部通过，覆盖以下内容：

- PostgreSQL 初始化、角色权限和 PgBouncer SCRAM 登录
- `notes.list`、`notes.create`、幂等键和版本缓存切换
- 服务角色经 PgBouncer 访问自己的 schema
- 入口函数到 Deno worker 的变量隔离和敏感文件隔离
- 服务出网白名单、非白名单、PostgreSQL 直连和本地地址拒绝
- 私有网段、回环、链路本地、IPv6、IPv4-mapped 和 NAT64 地址拒绝
- DNS 重绑定和混合解析结果处理
- 301、302、303、307、308 跳转到内部地址或内部 IP 的拒绝
- 面板后端的路径、调用者、请求头和出网能力隔离
- 代码包篡改检测和摘要不匹配拒绝
- 并发冷启动只创建一个 Deno worker
- 内存、CPU、请求超时和 worker 生命周期回收
- 正式档与 dev 档的数据库、角色、数据和代码选择隔离
- dev cron、dev hooks、正式 cron 和正式 hooks 的调用者约束
- 按摘要上线的服务和面板后端

完整输出保存在 `eric:/tmp/limu3-test-proc-rerun.log`。

## 清理验证

测试结束后检查了 `limu.test=edge-runtime-proc` 标签的容器和网络，均已清理。测试专用的 `limu/edge-runtime:proctest-*` 镜像也已清理，临时 Docker 网络没有残留。

测试期间原有 WBS PostgreSQL 和 PgBouncer 容器曾处于停止状态。收尾时重新启动并确认：

- PostgreSQL 容器状态为 `healthy`
- PgBouncer 容器状态为 `Up`
- 重启后映射端口重新分配为 PostgreSQL `32775`、PgBouncer `32776`
- limu-3 自身的 `PgConnection` 直连 PostgreSQL 成功
- limu-3 自身的 `PgPool` 经 PgBouncer 成功完成参数化查询、连接池并发查询和 `limu_tenant.revisions` 查询

## 接管状态

收尾检查时 `eric` 仍为 `forwarding_managed`，系统 DNS 处于受管状态，住宅路径为 `direct`，最近出口为 `204.0.31.129`。从发行版访问公网检测服务仍返回该住宅出口。

## 保留事项

本次完整测试使用 limu-3 的 fixture 数据和临时容器，验证了应用链路和隔离边界。首次 Docker 构建超时属于首次下载和构建准备耗时，重试完成基础镜像缓存后测试通过。
