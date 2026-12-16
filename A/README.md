@../AGENTS.md

## Git

- 凡是和 GitHub 远端打交道的操作都走 gh（GitHub CLI），不直接用 git 的凭据或网页（维护者约定）：
  - 克隆用 `gh repo clone`；PR 用 `gh pr`；Release 和 tag 发布用 `gh release`；Actions 用 `gh run`、`gh workflow`；其他 GitHub 查询用 `gh api`。
  - `git push`、`git fetch`、`git pull` 只能通过 gh 的认证进行：先确认 `gh auth status` 已登录，并已执行 `gh auth setup-git` 让 git 使用 gh 的凭据；gh 没登录就停下，请维护者登录，不要改用别的凭据。
- 提交、分支、合并、变基这类只在本地的操作 gh 做不了，照常用 git 命令。
- 提交作者统一用 gh 登录的 GitHub 账号 JungleZy：`JungleZy <39988332+JungleZy@users.noreply.github.com>`（维护者约定）。本机没有配置 git 身份时，提交命令带上 `-c user.name=JungleZy -c user.email=39988332+JungleZy@users.noreply.github.com`，不要借用 Windows 上 git 配置的其他身份。
