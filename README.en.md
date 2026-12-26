<div align="center">

# dick-wsl-proxy

**Manage selected WSL2 distributions and Hyper-V virtual machines on Windows. Configure residential proxies, monitor outbound traffic and restore network isolation for each environment.**

Windows desktop app `wsl-proxy-desktop` · controller and CLI `wsl-proxyctl`

![Platform](https://img.shields.io/badge/platform-Windows%20x64-0078D6)
![WSL](https://img.shields.io/badge/WSL2-NAT%20mode-4E9A06)
![Hyper-V](https://img.shields.io/badge/Hyper--V-Ubuntu-informational)
[![Latest release](https://img.shields.io/github/v/release/JungleZy/dick-wsl-proxy?include_prereleases&label=latest%20release)](https://github.com/JungleZy/dick-wsl-proxy/releases)
![Rust](https://img.shields.io/badge/Rust-2024%20edition-B7410E)
[![License](https://img.shields.io/badge/license-MIT-blue)](LICENSE)

[简体中文](README.md) · English

</div>

> [!WARNING]
> **Every WSL takeover restarts the target distribution.** Before installing any rule, the controller sets the target's timezone to the residential exit's timezone and then restarts only that distribution, ending every program running in it. The CLI `start` command asks for no confirmation. Read [Read this first](#read-this-first) before you start.

**To use Hyper-V**, enable it in Windows and create a VM in the desktop app. The wizard currently accepts the official Ubuntu 26.04.1 Desktop amd64 ISO. Installation runs with the network adapter disconnected and shuts down the VM when complete. You can leave the residential proxy blank and configure it later in the editor. Update both the desktop and Hyper-V components before enabling dynamic memory. See the [Hyper-V guide and test notes in Chinese](docs/plans/hyperv/README.md). The rest of this guide focuses on WSL2.

The wizard enables Ubuntu optimization by default. The first successful proxy session sets up **Fcitx5 and Rime Ice** on Ubuntu Desktop. For an existing VM, update both components, start a new proxy session and choose **更多 → 优化 Ubuntu**. Close Firefox first. This runs the full setup, which configures Ghostty, makes Chrome the default browser and removes Firefox. Use `Ctrl + Space` to toggle the input method and left `Shift` to switch between Chinese and English. If running apps still use the old settings, sign out of Ubuntu and back in.

With Intel GPU-P enabled, the GNOME compositor uses software rendering by default. Chrome and other compatible applications can still use the GPU. To apply this change to an existing GPU-P desktop, run **更多 → 优化 Ubuntu**, save your work, then sign out of Ubuntu and sign back in. Reconnecting to the same enhanced session keeps the old compositor running.

If the residential proxy becomes unavailable during an active Hyper-V session, **断网重试中** means the desktop and terminal stay up while application traffic is blocked. The controller waits 5, 10 and 20 seconds after successive failures, then 30 seconds after each further failure. Traffic resumes automatically when both DNS transports and the original residential exit pass verification. If the exit IP changes, the VM stays isolated. After confirming the change, save your work, shut down and start a new proxy session to verify the new exit.

| Overview | Getting started | Reference | Development |
| --- | --- | --- | --- |
| [What it does](#what-it-does) | [Requirements](#requirements) | [Policy reference](#policy-reference) | [Building from source](#building-from-source) |
| [Features](#features) | [Installation](#installation) | [Stopping and recovery](#stopping-and-recovery) | [Repository layout](#repository-layout) |
| [How it works](#how-it-works) | [Desktop quick start](#desktop-quick-start) | [FAQ](#faq) | [Documentation](#documentation) |
| [Read this first](#read-this-first) | [Command line](#command-line) | [Security notes](#security-notes) | [Contributing](#contributing) |
| | | | [License](#license) |

## What it does

All WSL2 distributions share the Windows network exit. To send **one** distribution's traffic through a residential proxy, the usual options are configuring a proxy in every program (something always leaks) or running a global or TUN proxy on Windows (which also catches other distributions and Windows itself).

dick-wsl-proxy takes over only the distribution you choose, from the Windows side:

- Programs in the target need no proxy settings. New connections from the shell, from background services and from Docker containers are all taken over.
- Other distributions and native Windows programs keep their original routes.
- It changes neither the Windows system proxy nor WSL's shared `resolv.conf` or `.wslconfig`, and installs no proxy software or listener inside WSL.
- When something breaks, traffic is blocked rather than allowed to bypass the proxy. The original network path comes back only when you explicitly stop the takeover.

It is not a general-purpose VPN: it handles the WSL2 distributions you choose, and the backend has been validated only in WSL2 NAT networking mode. Several distributions can be taken over at once, each with its own residential proxy (the app assigns the Windows ingress port) and its rules in its own nft tables, without affecting each other; at most one of them may run Docker (they share one network stack, so `docker0` would clash).

## Features

- **Per-distribution takeover**: creates this instance's own nft tables in the target, matched by cgroup so that only this distribution's processes are redirected to the Windows ingress. Other distributions writing firewall rules cannot change these tables.
- **Direct allowlist**: IPs, CIDRs, exact domains and domain suffixes. Matching TCP is connected directly by Windows. A new configuration store comes pre-filled with suffixes of common services in mainland China.
- **Two-hop chain**: other traffic first goes through the SOCKS5 proxy already running on the host (first hop), then through a residential proxy with username/password authentication (SOCKS5, or an HTTP proxy that only carries TCP, so UDP is refused with it) (second hop).
- **Fail closed**: if either hop fails, the connection fails; faults keep traffic blocked rather than degrading to direct.
- **System DNS takeover**: the target's system DNS is answered by Windows and never falls back to a local or ISP resolver. Names outside the allowlist go through the configured DoH upstream over the proxy chain by default, with optional fake-ip resolution by the residential proxy; allowlisted names go to a domestic DoH resolver.
- **UDP and QUIC**: forwarded through the proxies' UDP ASSOCIATE. If the proxies do not support UDP, such UDP is refused for the rest of that takeover and never sent direct.
- **IPv6**: taken over when the target has global IPv6; otherwise the target's external IPv6 is blocked.
- **Docker containers**: traffic from Docker bridge networks in the target is proxied too.
- **Timezone follows the exit**: the target's timezone is set to the residential exit's timezone so that the timezone and IP agree.
- **Desktop app**: the home page lists every environment as a card that starts, stops and restores its takeover directly, above the traffic chart and event timeline; the title bar says how many environments are taken over and how many need recovery. The Environments page manages distributions (the create form has a hostname field, plus components, timezone, backup and delete) and their residential proxies, with a read-only detail that can test the proxy; an "Installed apps" window launches the environment's graphical apps, can put an app on the Windows desktop and upgrades packages in one click. Also rules, connection records, run log and settings; a tray icon that starts and stops each environment; a status island at the top of the screen. Why an action failed pops up as a notification at the top right of the window.
- **Crash recovery**: takeover state is written to recovery records. If the controller crashes, a separate holder process keeps the port and the rules keep blocking; `status` and `stop` restore explicitly.

## How it works

![How it works: new connections from the target are redirected by iptables to a Windows ingress; allowlisted TCP goes direct, other TCP and all UDP go through the host SOCKS5 and the residential SOCKS5 and are refused on failure; Windows takes over system DNS](docs/images/architecture.en.svg)

1. On start, the controller installs rules in the target as root, redirecting new connections from the target to an ingress that Windows listens on at the WSL virtual adapter (port 43531 by default).
2. For each connection, the ingress asks the target kernel's connection tracking table for the original destination through a read-only query process. That process is started by `wsl.exe`, talks only over stdin/stdout and opens no port. If no entry is found, or the entry does not belong to this takeover, the connection is refused; the destination is never guessed.
3. Only then does the ingress decide between a direct connection and the two-hop chain.

### Where traffic goes

| Traffic | Route |
| --- | --- |
| Allowlisted TCP | Direct from Windows |
| Other TCP (including IPv6 when managed IPv6 is on) | Host SOCKS5 → residential proxy (SOCKS5 or HTTP); if either hop fails, the connection fails |
| UDP, including QUIC, **allowlisted or not** | UDP ASSOCIATE through both proxies. If the startup probe fails, all such UDP is refused for that takeover and the desktop shows "UDP blocked" |
| System DNS (the resolver in the target's `resolv.conf`, UDP/TCP 53) | Answered by Windows; see the next section |
| Queries sent straight to another DNS server on port 53 (e.g. `dig @1.1.1.1`) | Refused, neither proxied nor direct |
| ICMP and other non-TCP/UDP protocols | Dropped |
| IPv6 | Taken over as above when the target has a global IPv6 address and default route; otherwise everything except loopback is blocked |

UDP never goes direct on purpose: a web page could use an allowlisted STUN server through WebRTC to learn the real Windows exit IP.

**Docker containers** on bridge networks reported by the target's Docker daemon are covered. The backend normally checks about every 3 seconds. While the guard is active, a new bridge cannot forward directly to the internet before synchronization. Access to a newly published port from the host may have to wait for the next sync. Docker still controls isolation between containers. Persistent Docker API failures put the takeover into recovery. WSL2 shares a network stack, so blocking unknown bridges can affect other distributions' containers. Other configurations such as Podman and rootless Docker have not been verified.

### How names are resolved

- **Names outside the allowlist use the proxy-chain resolver by default.** Queries go through both hops to the policy's DoH upstream `dns_upstream`. A new configuration store is pre-filled with Google DoH (`8.8.8.8:443`, `dns.google`).
- **With fake-ip on**, an A query is answered at once with a `198.19.x.x` stand-in (TTL 1 second); AAAA and HTTPS/SVCB queries get an empty answer. When a program connects to that address, the ingress hands the name to the residential proxy to resolve. If the residential proxy cannot connect by name, the takeover runs without fake-ip.
- **Allowlisted names** are sent by Windows straight to a domestic DoH upstream, AliDNS by default (`223.5.5.5:443`, `dns.alidns.com`), so directly connected sites get nearby addresses. If that upstream is unreachable or answers unusably, the query goes through both hops instead. After two consecutive transport failures, the environment skips direct DoH for 30 seconds. The next allowlisted query that needs an upstream then tests the direct route. The target receives a `198.18.x.x` alias address, and only TCP to that alias goes direct.
- Each environment caches up to 4,096 DNS answers. Response data, query names and TTL offsets share an 8 MiB budget. When either limit is reached, the earliest expiring answers are evicted first. Cached answers that expired less than an hour ago are returned with a 30-second TTL while they refresh in the background. These answers also come from the configured upstream.
- Each environment allows up to eight simultaneous upstream DNS requests on each path. A request waits up to two seconds for a slot. A timeout on the direct path sends the query through both hops. A timeout on the two-hop path returns SERVFAIL.
- **Errors are answered, not left to time out**: a failed upstream query gets SERVFAIL, a query refused locally gets REFUSED, and a malformed message gets FORMERR. Error answers are not cached.

## Read this first

**1. A takeover changes the target's timezone and restarts the target.**
On every start of a takeover, after the preflight passes and you confirm, and before any rule is installed:

- Windows queries `my.ippure.com` through both hops for the residential exit's timezone; on failure it retries once, then asks `ip.net.coffee` through both hops (first the exit IP, then that IP's timezone);
- the target's timezone is set to it;
- `[time] useWindowsTimezone=false` is written into the target's `/etc/wsl.conf`, otherwise WSL would put the Windows timezone back the next time the target starts;
- only that distribution is restarted, and every program running in it is ended. This happens even when the timezone was already right.

**Windows interop settings stay intact.** Before restarting, the controller looks for the Windows tools below on the target's default `PATH`. For available tools it installs `/usr/local/lib/wsl-proxy-time-query` as root inside the target and creates matching links in `/usr/local/bin`. Calls by name through these links use fixed guest-side implementations for the standalone queries below, so they never start the host PowerShell interpreter. The Windows timezone and UTC clock stay unchanged.

| Call from WSL | Examples of supported queries |
| --- | --- |
| `tzutil.exe` | `/g` returns the corresponding Windows timezone ID |
| `cmd.exe /c` | `tzutil /g`, `date /t`, `time /t`, `echo %DATE% %TIME%`. Dates use `YYYY-MM-DD` and times use a 24-hour clock |
| `powershell.exe -Command` or `pwsh.exe -Command` | `Get-TimeZone`, `(Get-TimeZone).Id`, `[TimeZoneInfo]::Local.Id`, `Get-Date`, `Get-Date -Format o`, `[DateTimeOffset]::Now.Offset.TotalMinutes`. A standalone `[DateTimeOffset]::Now` prints an ISO timestamp with the offset |

**The host timezone can still be read** through explicit Windows paths, a different `PATH` or filename case that bypasses the links, interactive sessions, script files, encoded commands, and other Windows applications. PowerShell and `pwsh` calls through the managed links accept only the fixed read-only queries above. Other arguments are rejected without starting the host interpreter, and `cmd.exe /c` commands mentioning PowerShell or `pwsh` are rejected as well. Linux processes can still set their own `TZ`.

The takeover stops before installing rules if the exit lookup fails, timezone data or a required Windows mapping is missing, or a filename conflicts. Existing user files are preserved. After restarting, the controller checks the timezone files, effective offsets, script and command paths as the distribution's default user. A failed check also blocks the takeover and leaves changes already made in place.

Stopping keeps the timezone and script. To remove the script and its own links, run `sudo /usr/local/lib/wsl-proxy-time-query --remove` in the target. The next takeover reinstalls them.

**2. Stopping a takeover from the desktop app shuts the distribution down.**
Once the stop succeeds and the environment is idle, the backend runs `wsl --terminate` on it, so programs started during the takeover exit instead of carrying on with a direct connection. This applies to a single stop, **Restore** when recovery is needed, **Stop all takeovers** and the stops before quitting the app; a distribution that was not running counts as shut down. If shutting it down fails, the stop still stands, and the UI and run log say it could not be confirmed. The CLI `stop` does not shut the distribution down.

**3. Connections opened before the rules are in place stop working during the takeover.**
A program that connects after the restart but before the rules are installed (a VPN or Tailscale started at boot, for example) is neither proxied nor left direct:

- its TCP connections are reset on their next packet, and the program reconnects through the proxy;
- its UDP packets are dropped. A fixed-port UDP program such as WireGuard stays down for the whole takeover, and restarting it does not help (same port, same old connection-tracking entry). Turn off its start at boot and start it once the takeover is running, so its traffic goes through the residential proxy like other UDP (not tested).

**4. A target with global IPv6 cannot use domain allowlists.**
In that case any domain or domain-suffix entry in the policy makes the start fail (`ipv6_domain_allowlist_unsupported`). A new configuration store already contains suffixes, so clear both domain columns on the Rules page first. The refusal happens after the timezone change and restart.

**5. Two side effects of fake-ip.**
`198.19.x.x` addresses inside the target are expected. A name that does not exist shows up as a failed connection rather than NXDOMAIN.

**6. The residential password is stored in plain text.**
The residential server, username and password are kept in `desktop.sqlite` next to the EXE, with no extra encryption beyond the Windows account's file permissions. Uninstalling does not delete it. Never commit an `.env` file or a password.

**7. Process exit does not mean the network is restored.**
Closing the window, killing a process or a controller crash does not restore direct routing; the rules keep blocking. You must stop explicitly; see [Stopping and recovery](#stopping-and-recovery).

**Start the takeover again after restarting Windows or shutting down and powering back on.** Once the backend confirms that the restart ended the previous takeover, the environment is idle. Starting the desktop app at login leaves the proxy off. Programs in the distribution may connect directly until you start the takeover.

A distribution can lose its rules when it restarts, including after an idle shutdown or `wsl --shutdown`. **New connections may go direct until the block takes effect.** The backend checks each environment independently about every 3 seconds. It checks sooner if the lookup process exits, the target stops running or a check fails. The check and rule installation can take time, so there is no fixed upper bound on this interval.

When the backend confirms a restart or missing rules, it marks the environment as needing recovery and tries to block new outbound connections except loopback. It also blocks traffic forwarded by Docker bridges recorded during the takeover. Unseen bridges remain outside this block. If the target is stopped, the backend waits for it to run again. While the backend is down, the process holding the ingress ports performs periodic checks. Click **Restore** to restore direct routing.

**8. Isolation has been measured on one kernel only.**
"Other distributions are unaffected" was measured only on WSL kernel 6.18.58.1. A target whose kernel is older or cannot be read is refused by the preflight until WSL is updated. Whether an update gets past this floor has not been tested.

**9. Release packages are unsigned.**
The SHA-256 checksum shows the file is intact; it does not identify the publisher. Packages released after v0.1.11 also carry a GitHub build provenance attestation, which shows the release pipeline of this repository built them; that is not a code signature either, and Windows still warns about an unknown publisher.

## Requirements

**Windows**

- Windows x64. Running it needs no administrator rights.
- An existing SOCKS5 proxy on this machine as the first hop. Its address must be a loopback IPv4 address with no authentication, for example the SOCKS5 port of a local proxy app. A new configuration store is pre-filled with `127.0.0.1:7892`.
- A residential proxy with username/password authentication: SOCKS5, or an HTTP proxy (TCP only; all UDP is then refused).
- For UDP (including QUIC) to work, **both** the host proxy and the residential proxy must support UDP ASSOCIATE. If either lacks it, the takeover still starts but UDP is refused.

**Target distribution**

- WSL2 in NAT networking mode. WSL1, mirrored, bridged and other modes are not supported.
- WSL kernel 6.18.58.1 or newer.
- systemd as PID 1.
- `nft` (the `nftables` package): the rules go into this instance's own nft tables (decision 41), and the preflight reports `tooling.nft_missing` without it. Environments the app creates get it installed; for an existing distribution run `apt install nftables` yourself.
- `iptables-nft` and `ip6tables-nft`: used to find and remove rules an older version wrote into the shared tables. The preflight still checks for `iptables-legacy` and `ip6tables-legacy`; the Ubuntu `iptables` package ships both.
- The kernel needs `xt_cgroup`, `nft_compat`, `nf_conntrack`, `nf_nat`, `iptable_nat`, `ip6table_nat`, and IPv4/IPv6 REJECT. Preflight checks for `/sys/module/nft_compat` or the built-in kernel setting `CONFIG_NFT_COMPAT=y`. With `CONFIG_NFT_COMPAT=m`, the module must be loaded first. See the cold-start instructions below.
- An executable `/usr/bin/python3`. The preflight checks this path before the timezone change and restart.
- Timezone data under `/usr/share/zoneinfo`, and basic tools such as `awk`, `od`, `sha256sum` and `ip`.

## Installation

> [!NOTE]
> Prebuilt packages are published on GitHub Releases from [v0.1.11](https://github.com/JungleZy/dick-wsl-proxy/releases/tag/v0.1.11) on: v0.1.11 is a pre-release, and from v0.1.12 on they are regular releases. The packages are unsigned and nobody has yet confirmed the third-party redistribution obligations. The older `v0.1.4`–`v0.1.7` tags have no packages.

### Download a release package

The release pipeline runs when a `v*` tag is pushed. It builds natively on a GitHub Windows runner, runs the format check, clippy, every test, an import-table check and an install smoke test, then packages and publishes a release on [GitHub Releases](https://github.com/JungleZy/dick-wsl-proxy/releases). Each version has two files:

- `wsl-proxy-<version>-windows-x64.zip`: three EXEs including the native installer, the build record and the third-party license inventory;
- `wsl-proxy-<version>-windows-x64.zip.sha256`: the checksum.

In PowerShell:

```powershell
# 1. Check the checksum against the one on the release page
Get-FileHash -Algorithm SHA256 .\wsl-proxy-<version>-windows-x64.zip

# Optional: check the build provenance (releases after v0.1.11, needs the GitHub CLI)
gh attestation verify .\wsl-proxy-<version>-windows-x64.zip -R JungleZy/dick-wsl-proxy

# 2. Extract to a new directory (not into the install directory)
Expand-Archive .\wsl-proxy-<version>-windows-x64.zip -DestinationPath .\wsl-proxy-<version>
cd .\wsl-proxy-<version>

# 3. Install for the current user, by default to %LOCALAPPDATA%\Programs\WslProxy
.\wsl-proxy-installer.exe install
```

- To run a portable copy, open `wsl-proxy-desktop.exe` after step 2. Keep the full extracted package together, including `release.json`, the installer and `licenses`. Choose a private directory because the settings contain plaintext credentials.
- The installer is a native Rust program. It does not execute PowerShell and needs no administrator rights.
- `--install-dir` picks another location. The directory has limits: a local drive, at most 180 characters, and a parent owned by the current user, SYSTEM or Administrators. See the [M5 release notes](docs/plans/m5/README.md) for the full conditions.
- The installer only copies files: no shortcuts, no PATH change, no registry entries. Afterwards, open `wsl-proxy-desktop.exe` in the install directory.

### Upgrade and uninstall

1. **Stop the takeover, then close the window.** The installer refuses while a takeover is active or needs recovery, or while the desktop window from the install directory is open, and it never kills a process.
2. **Upgrade**. Installed and portable copies support [one-click upgrades](#update-check-and-one-click-upgrade). If an older version disables the button because it cannot find an installation record, or if 0.9.8 reports Windows error 5 when setting permissions on `.wsl-proxy-tmp-…`, extract the complete fixed release to a separate directory. Run `.\wsl-proxy-installer.exe install --install-dir "<original directory>"` once from the **new directory**. The old About page launches the old installer. After this upgrade, use About for subsequent upgrades without manually changing permissions. Portable copies accept only newer releases and remain portable. Downgrades of installed copies require `--allow-downgrade`.
3. **Uninstall an installed copy**. Run `.\wsl-proxy-installer.exe uninstall --install-dir <directory>` from the extracted directory. It removes only the program files and leaves these three items in place.
   - `desktop.sqlite` in the install directory, with the residential password in plain text;
   - `%LOCALAPPDATA%\WSLProxyLab`, holding the controller lock, recovery records and the DNS alias ledger;
   - the start-at-login registry entry. Turn off start at login under **Settings › Desktop** before uninstalling.

   To remove everything, delete the first two directories by hand.
4. If the backend runs as administrator, a normal installer cannot reach it; the installer reports that the controller lock is held and changes nothing. Run the native installer from an administrator command prompt in that case.
5. If an interrupted upgrade cannot recover automatically, keep the transaction directory and run `.\wsl-proxy-installer.exe recover --install-dir "<original directory>"` from the same complete new package. Check which version was restored before retrying.

### Build from source

See [Building from source](#building-from-source).

## Desktop quick start

Keep `wsl-proxy-desktop.exe` and the matching version of `wsl-proxyctl.exe` in the same directory (the installer already does), and open the former. On first launch it starts `wsl-proxyctl.exe` in the background as the current user, as a resident backend.

The first time the main window opens, a guided tour starts and walks through the steps below page by page. You can skip it at any time and run it again from "Onboarding" under Settings › About.

1. **Settings**: under **Network and DNS**, check the host SOCKS5 address, adjust DNS if needed, and click **Save settings**. A fresh install must save once before any takeover can start.
2. **Rules**: fill the direct rules one per line in three columns (IP / CIDR, exact domain, domain suffix), then click **Save rules**. A new configuration store comes pre-filled with suffixes of common services in mainland China.
3. On **Environments**, click the distribution to take over. The read-only **Residential proxy** section shows the protocol, server, username, password and the ingress port assigned by the app. To change the proxy, choose **Other → Edit** at the top right of the details.
   - in the **Residential proxy** section, pick the protocol (SOCKS5 or HTTP, whichever the provider gives for the address), then enter its server address, port, username and password (the password is shown in plain text). The server address is an IPv4 address or a domain name, without `http://` or a port; a domain name is resolved by the host SOCKS5, so a takeover never asks this machine's DNS for it;
   - click **Save** at the bottom of the form. When only the residential proxy changed, only it is saved, with no component reinstall and no restart; each environment is saved separately.
   - To check the residential proxy first, click **Test** at the bottom right of the **Residential proxy** section. It asks for confirmation, because the direct path sends the username and password in plain text without the first hop; the result opens in a dialog.
4. Click **Start** at the top right of the details, on the right of an environment row or on a home page card. You can also start an environment from **Start or stop takeover** in the tray menu. Without a saved residential proxy, or with unsaved changes on a page, a notification at the top right of the window explains why the takeover cannot start.
   - The preflight runs automatically.
   - If the distribution has no `nftables`, the app asks whether to install it with apt; once installed it runs the preflight again.
   - If kernel modules are missing, the app asks whether to load the ones already in the distribution.
   - A confirmation dialog then states that the timezone will change and the target will restart. The takeover starts once you confirm.
   - While one environment starts, stops or checks its exit, you can work with another. The button for each environment shows its progress. Actions on the same environment run in sequence. **Stop all takeovers** still follows the order you confirmed.
   - Several environments can be taken over at once, each started and stopped on its own. At most one of them may run Docker: starting an environment whose Docker is running is refused while another takeover already covers container networks.
5. **Stop**: click **Stop** on the environment list, a home card or the top right of the details, or use that environment's **Stop takeover** under **Start or stop takeover** in the tray menu, or **Stop all takeovers**. Once the stop succeeds, the distribution is shut down (see item 2 of [Read this first](#read-this-first)).

When an action fails (a takeover that does not start, a preflight that does not pass), the reason pops up as a notification at the top right of the window. It stays until you close it with × or start the next action.

When **creating an environment**, the default user name and password and the environment's residential proxy (protocol, server, port, username, password) are all required before **Create and set up** can be clicked; an optional hostname can be entered (empty means the environment name); the proxy is saved to the new environment once it exists, and the app assigns its ingress port.

When upgrading from 0.1.17 or earlier, the single saved residential proxy and ingress port move to the distribution that was set as the target. If that distribution is gone, the environment details show a residential proxy that is "not assigned to any environment"; assign it to the environment you are viewing, or discard it.

The desktop UI is in Chinese; the labels above are translations.

### The six pages

| Page | Purpose |
| --- | --- |
| Home | One fixed-size card per environment, laid out horizontally and scrolled sideways when they overflow; each card starts, stops or restores its takeover, and clicking it opens the environment. Below is the traffic chart summed over all environments (a zero baseline and time axis while idle) and the event timeline |
| Environments | Distribution list on the left (each row shows proxy/takeover state, with its start/stop button) and a read-only detail on the right: system information, residential proxy and ingress port (test result in a dialog), capabilities and takeover basics. Changes go through **Edit WSL environment**. Create, edit components, change timezone, back up and delete (the last four require that this environment is not taken over); **Apps** opens the installed apps window |
| Rules | Direct rules in three columns: IP / CIDR, exact domain, domain suffix |
| Connections | Connection records (the newest 50,000 finished connections are kept), forwarding performance, check public exit, export redacted diagnostics, reset DNS aliases |
| Logs | Run log with search and All / Errors / Warnings filters |
| Settings | Network and DNS, forwarding limits, desktop (start at login, status island, system notifications, opacity of the island and the apps window), WSL platform, about (update check and upgrade, rerun the guided tour) |

When several environments are under takeover, use **Check exit** (检测出口) on **Connections** to choose one. Filtering by environment also filters the public exit result. The global UDP indicator still covers all environments and identifies the source of a warning.

On **Connections**, click **Forwarding performance** (转发性能) to see measurements for each environment's current takeover. TCP and UDP each report lookup latency, queue depth, timeouts, helper restarts, proxy setup latency and failure rate. DNS shows the fresh cache hit rate, cache usage, capacity evictions and occupied slots on each route. When direct DoH is configured, it also shows consecutive failures, skipped attempts and recovery status. P95 shows an upper bound covering at least 95% of samples. A dash means there are no samples yet or the metric is unavailable.

### Tray and closing the window

- **Closing the window only hides it to the tray; the proxy keeps running.** If the tray icon could not be shown (for example, Explorer was not ready at login), closing quits the window and leaves the backend running.
- **The tray icon shows whether a takeover is running.** A green shield with a light sweeping along its pulse line means a takeover is running; a still grey shield means idle; red means recovery is needed; amber with a flat line means the backend state is unconfirmed (a takeover may still be in effect). Hover to see the state and the target distribution, or "N environments" when several are taken over; the icon is red as soon as any environment needs recovery.
- Click the tray icon to open the main window. The right-click menu shows the current state at the top, and its main action follows the state: **Open Environments** when idle, **Stop all takeovers** during a takeover (one confirmation, then each environment is stopped in turn), **Go to recovery** (opens that environment's page) when recovery is needed, **Reconnect backend** when the backend is not reachable. It also offers **Check public exit**, **View connection records**, **View run log**, **Start at login** and **Show status island**.
- **Start or stop takeover** in the tray menu lists what each environment can do (start takeover, stop takeover, restore direct). Starting needs the preflight and confirmation in the main window, so it brings the window up; stopping and restoring are confirmed right there in a system message box (the default button is **No**) and then run without opening the main window. **Stop all takeovers** is confirmed the same way.
- When an environment needs recovery, when the backend is lost for more than 30 seconds after it had been confirmed, or when a one-click upgrade fails, the tray shows a Windows notification; turn it off under **Settings › Desktop**.
- The status island at the top of the screen shows the takeover state, exit and speeds; it expands when the pointer rests on it and can check the exit or stop the takeover. Turn it off in Settings or the tray menu.
- When started at login, only the tray icon and the status island appear, not the main window.
- **Exit** in the tray menu: when idle, it shuts the backend down and quits; during a takeover it asks first, then stops the takeover, restores direct routing, shuts the backend down and quits. It does not quit if any step fails.
- If the desktop process is killed or crashes, the backend keeps running; reopen the app to reconnect.
- Only one desktop window runs at a time. Opening it again brings the existing window to the front.

### Kernel modules after a cold start

After WSL starts cold or restarts, the shared kernel may not have the required modules loaded. If the preflight before a start finds them missing, the desktop asks whether to load them. Once you confirm, it does three things:

- loads only modules already present under the target's `/lib/modules` and registers empty filter/nat tables;
- writes the module list to `/etc/modules-load.d/wsl-proxy.conf`;
- writes and enables a `wsl-proxy-tables.service`, so later WSL starts are ready without asking.

It installs no packages and does not touch `.wslconfig`. From 0.1.11 the REJECT modules (used to reset old connections) are needed too, so a kernel prepared by an earlier version is asked once more. If the target kernel is older than 6.18.58.1 the app does not offer this, because loading modules cannot fix it; update WSL first. See [M6](docs/plans/m6/README.md).

### WSL platform and updates

**Settings › WSL platform** shows the `wsl.exe` version, the WSL2 kernel, the default version and the registered distributions. While no takeover is running, it can also run `wsl --update` explicitly. Note:

- it stops every distribution;
- it waits at most 30 minutes; past that the update process is ended, and WSL may be left half updated;
- while waiting, do not close the app, quit the backend or start another environment task, or the result may be lost or reported as a failure;
- after a failure, a timeout or no result, check with `wsl --version` in PowerShell and run `wsl --update` yourself if needed.

See [M7](docs/plans/m7/README.md).

### Update check and one-click upgrade

The "Updates" group under Settings › About:

- **Check**. The app checks GitHub 15 seconds after startup and then once a day. Select "Check for updates" to check immediately. Checks and downloads use only the saved host SOCKS5 proxy and stop if it is missing or unavailable.
- **Notice**: a newer release is announced once, and the status bar shows it next to the version.
- **Upgrade**. Select "Upgrade to vX" to verify the current directory in the background. Once you confirm, the app downloads the package, checks its published SHA-256 and verifies the current directory again. The window closes while the installer updates the program files in place. Wait for the app to reopen automatically.

Before upgrading, save or discard pending changes, let other operations finish, resolve any recovery state and stop all takeovers. **Stopping a takeover restores direct connections.** The updater never stops a takeover automatically.

Portable copies need no installation record. Extract the full release to a local directory where your account can create, move and delete files. The installer sets private permissions when creating temporary directories and files, without changing ownership of existing directories. Portable upgrades leave `desktop.sqlite` and its companion files in place. Missing, modified or unrelated files and damaged installation records block the update. Correct the reported problem and retry. Recover any interrupted transaction first.

The package is unsigned: the SHA-256 check catches a broken download but does not prove who published it, the same trust as downloading by hand. Only program files are replaced; the settings database, start-at-login entry and recovery records stay. If the upgrade does not finish, the reopened window explains why and gives the command to run by hand; if replacing files was interrupted, the app does not reopen and a message box gives the `recover` command. See [M8](docs/plans/m8/README.md).

### Environment management

The Environments page can create a distribution (Ubuntu-24.04 by default, optionally with zsh, Chrome, and a Chinese input method), edit its components, change its timezone, back it up to a file, or delete it.

These tasks and package upgrades run one at a time in the background. The Environments page shows progress, and the details pane indicates when it is loading. During a task, a details lookup or a preflight check, you can still stop another environment, restore its direct connection or abandon the record of an unregistered environment.

- The **hostname** field on the create form sets `[network] hostname` in `/etc/wsl.conf`. Desktop apps such as A/ display this value as the device name. If you leave it blank, the environment name is used with underscores replaced by hyphens and the name capped at 63 bytes. Only letters, digits, dots and hyphens are allowed, and case is preserved. Editing an existing environment leaves its hostname unchanged.
- A new distribution with `apt-get` (such as Ubuntu or Debian) gets the system language `LANG=en_US.UTF-8` and `LANGUAGE=en_US:en` with no `LC_ALL`; Chrome in it reports en-US for both its language (`navigator.language`) and the Intl locale (not yet tested by creating a distribution from the desktop app). The Chinese input method only adds fcitx5 Pinyin and the zh_CN locale without making it the default language, and Pinyin stays the default input method;
- saving an edit with Chrome or the Chinese input method selected switches the system language to that en_US setting;
- creating or editing an environment gives every user in the distribution (including users added later) a default login keyring with no password, so programs that store passwords through libsecret, such as Chrome and VS Code, no longer ask for a password at every start; the cost is that the passwords they store are kept in plain text in the user's home directory. Users who already have a `login.keyring` are left alone;
- the edit form has a single **Save**: when only the residential proxy changed, nothing is reinstalled and nothing restarts; when components change and the distribution must restart, it asks first;
- editing components or changing the timezone restarts the distribution;
- deleting unregisters the distribution and removes all its files;
- reading a distribution's details starts it if it is not running.

### Installed apps window

**Apps** at the top right of the environment details opens the "Installed apps" window, which lists the environment's graphical apps; click one to launch it as the default user. Press Tab to select an app, Enter or Space to launch it, and Shift+F10 to open its context menu. The window warns about direct connections when the backend confirms the environment is idle. If the backend disconnects, click **Reconnect** to check the status again.

- Right-click an app: **Hide** stops listing it; **Put on desktop** creates a Windows desktop shortcut that launches it through WSL's own `wslg.exe`, with no console window.
- The upgrade icon in its title bar runs `apt-get update` and `apt-get -y upgrade` as root in the environment right away, shows the stage and progress, and writes the result at the top of the window. It also works during a takeover, downloading through that environment's takeover.

## Command line

Everything can also be done from PowerShell with `wsl-proxyctl.exe`.

> [!NOTE]
> Every subcommand except `rpc` first takes the controller lock, of which each Windows account has exactly one. While the desktop backend is running, they report `controller_busy` (exit code 3). Send the request to the backend with `rpc` instead, or quit the desktop app from the tray first.

### Preflight

```powershell
$ctl = '.\wsl-proxyctl.exe'
& $ctl list                        # list registered distributions; starts none
& $ctl preflight Ubuntu-24.04      # read-only preflight; use a name from list
```

`preflight` may wake the target but installs no rules. Check `passed` and `blockers` in the JSON output: `passed: true` only means the checks passed, not that the proxy is active. Exit code 0 means passed, 2 means blocked.

If the blockers include `capability.kernel.*` or `baseline.ip*tables*`, the shared kernel is cold. Load the modules and run the preflight again:

```powershell
& $ctl prepare-kernel Ubuntu-24.04 --confirm
& $ctl preflight Ubuntu-24.04
```

`prepare-kernel` requires that no takeover is running and does the same as the desktop prompt. To undo the boot-time loading, run `systemctl disable wsl-proxy-tables.service` in the target, then delete `/etc/modules-load.d/wsl-proxy.conf` and `/etc/systemd/system/wsl-proxy-tables.service`.

### Import the residential proxy settings

Residential proxies are saved per environment, so the import names the distribution with `--target` (name or registry GUID). Prepare an `.env` file. These four keys are required, and `ip` is the server's IPv4 address or domain name (without `http://` or a port); for an HTTP residential proxy add `protocol=http` (the default is `socks5`), and the username must then not contain a colon:

```ini
ip=203.0.113.10
port=1080
username=user01
password=change-me
```

```powershell
& $ctl import-credential --name my-residence --target Ubuntu-24.04 --env-file D:\path\to\residential.env
```

The settings are written to that environment's row in `desktop.sqlite` next to the EXE, with the password in plain text; the first save of an environment also gives it an ingress port from 43531 up. `--name` is only a label recorded in the policy. When you no longer need them, `forget-credential --name my-residence --target Ubuntu-24.04` clears that environment's residential proxy; it is refused while that environment is taken over. Without `--target`, `forget-credential` only discards the one left by an older version that is not assigned to any environment.

### Start, inspect, stop

Prepare a policy JSON file (fields under [Policy reference](#policy-reference)), then enter session mode and submit JSON commands one per line:

```powershell
& $ctl session
```

```jsonl
{"command":"start","target":"Ubuntu-24.04","profile":"D:\\path\\to\\policy.json"}
{"command":"status"}
{"command":"stop"}
```

- `start` runs: preflight → timezone sync and target restart (**no confirmation**) → preflight again → install rules → readiness probes. It returns `forwarding_managed` only when the DNS and HTTPS readiness probes pass. Any failure leaves the state as "recovery required", which needs an explicit `stop`.
- `profile` may also point to `desktop.sqlite` next to the EXE. The desktop app must then have saved its settings at least once; a CLI import alone does not count, and the start fails with `desktop_store_not_saved`; the target also needs its own saved residential proxy, or the start fails with `residential_credential_incomplete`.
- The residential proxy is always the target's own, with a policy file too. Without `port`, `desktop.sqlite` uses the ingress port saved for the environment and a policy file uses 43531.
- Closing the session's standard input (EOF) also stops the takeover.

### Subcommands

| Subcommand | Purpose |
| --- | --- |
| `list` | List distributions; read-only, wakes none |
| `preflight <target> [--port 43531]` | Read-only preflight; may wake the target |
| `prepare-kernel <target> --confirm` | Load existing modules, register empty tables, write boot configuration; requires that this target is not taken over |
| `wsl-platform` | Read-only report on the WSL platform |
| `wsl-platform-update --confirm` | Run `wsl --update`; requires idle and stops every distribution |
| `start <target> --profile <policy> [--port <port>]` | Start a takeover with the target's own residential proxy (changes the timezone and restarts the target), then stay in the foreground and stop when stdin closes; refused while another takeover exists |
| `status` | Print each environment's state as JSON: `{"sessions":[...]}`, each with its `scope` (the distribution GUID), phase and operation generation |
| `stop [--target <target>] [--expected-generation <N>]` | Stop one environment's takeover or run recovery; `--target` may be left out while only one environment is taken over; repeating it when idle still succeeds |
| `abandon --confirm [--target <GUID>]` | Drop the record of a target that was unregistered when `stop` cannot finish; while another environment is taken over, also deletes its rule tables from that one |
| `import-credential --name <label> --target <target> --env-file <path>` | Import one environment's residential proxy settings |
| `forget-credential --name <label> [--target <target>]` | Clear one environment's residential proxy; without `--target`, discard the unassigned one |
| `reset-dns-aliases --confirm` | Clear the alias ledger when allowlisted-name aliases run out; requires idle |
| `session` | Session mode: read JSON commands line by line, stop the takeover when stdin closes |
| `rpc` | Read one JSON request from stdin and hand it to the running desktop backend |

In `status`, each session's `phase` is normally `idle`, `forwarding_managed` (takeover running), `forwarding_scoped` (diagnostic mode) or `recovery_required`. When the desktop backend reports `operation_in_progress: true`, the session may show its last confirmed snapshot or a temporary `busy` phase if idle status cannot be confirmed. Read the state and operation generation again after the operation finishes. See [M2](docs/plans/m2/README.md) and [M3](docs/plans/m3/README.md) for details.

## Policy reference

The policy is a JSON file of at most 1 MiB; unknown fields are rejected. Minimal example:

```json
{
  "first_hop": "127.0.0.1:7892",
  "credential": "my-residence",
  "dns_upstream": "8.8.8.8:443",
  "dns_tls_name": "dns.google",
  "direct_ips": [],
  "direct_domains": [],
  "direct_suffixes": []
}
```

| Field | Required | Default | Meaning |
| --- | --- | --- | --- |
| `first_hop` | yes | | First-hop SOCKS5; must be a loopback IPv4:port |
| `credential` | yes | | Label for the residential settings; not used for lookup |
| `dns_upstream` | yes | | DoH upstream reached through both hops, as IPv4:port |
| `dns_tls_name` | yes | | TLS host name of that upstream, used for certificate checks |
| `direct_ips` | yes | | Direct IPs or CIDRs, IPv4 or IPv6; a CIDR must name its network address |
| `direct_domains` | yes | | Exact domains to connect directly |
| `direct_suffixes` | yes | | Domain suffixes to connect directly; match the suffix itself and every subdomain |
| `health_domain` | no | `ippure.com` | HTTPS host used by the readiness probe; must not be allowlisted |
| `fake_ip` | no | `false` | Give names outside the allowlist a stand-in address and let the residential proxy resolve them |
| `direct_dns_upstream` | no | `"223.5.5.5:443"` | Domestic DoH for allowlisted names; must be a public IPv4:port; `null` turns it off |
| `direct_dns_tls_name` | no | `dns.alidns.com` | TLS host name of the domestic DoH |
| `max_tcp_connections` | no | `256` | Concurrent TCP limit (including DNS over TCP), 16–1024; new connections beyond it are refused, not queued |
| `tcp_idle_timeout_seconds` | no | `1800` | Close after this long with no data in either direction, 30–86400 |
| `tcp_half_close_timeout_seconds` | no | `60` | Close after one side finishes and the other sends nothing for this long, 5–3600 |

- The ingress port is not part of the policy. Set it with `--port`, at least 1024; without it, `desktop.sqlite` uses the port saved for the environment and a policy file uses 43531.
- The allowlist must not match `my.ippure.com` (the timezone lookup has to go through the proxy) or `health_domain`; matching the fallback `ip.net.coffee` is not an error, it only leaves no fallback when ippure fails.
- The desktop Settings and Rules pages are a graphical editor for this policy, saved in `desktop.sqlite`; residential proxies and ingress ports are not in the policy and are saved per environment in the same store.

## Stopping and recovery

**Normal stop**

- Desktop: **Stop** at the top right of the details or on the environment list or a home card, or stop it under **Start or stop takeover** in the tray menu, or **Stop all takeovers**. Once the stop succeeds, the distribution is shut down.
- CLI: send `{"command":"stop"}` in the original session.

**Windows shut down or restarted during a takeover**

The next time the desktop backend starts, it checks each environment separately. Once it confirms that the previous takeover ended, you can click **Start** without clicking **Restore** first. The check leaves running and stopped distributions as they are. The CLI also runs the check before `session`, `start` and `start-scoped`. Running `status` alone is read-only.

Recovery is still required for older records without a Windows boot ID, an unconfirmed Windows restart, or an interrupted start or stop. Follow the recovery prompts if only the distribution restarted, you ran `wsl --shutdown`, or the backend crashed.

**Window closed, backend still running**

Stop through the backend from the install directory:

```powershell
$ctl = Join-Path $env:LOCALAPPDATA 'Programs\WslProxy\wsl-proxyctl.exe'
$state = '{"command":"status"}' | & $ctl rpc | ConvertFrom-Json
@{command='stop'; expected_generation=$state.operation_generation} | ConvertTo-Json -Compress | & $ctl rpc
'{"command":"status"}' | & $ctl rpc
```

Once it is back to `idle`, `{"command":"shutdown_daemon"}` makes the backend exit.

**After a controller crash**

In a new PowerShell, run:

```powershell
& $ctl status    # should show recovery_required; may wake the target
& $ctl stop      # removes rules and mappings, frees the port, deletes the recovery records
```

The expected result is `phase` `idle` and `active_target` `null`. `controller_busy` means another program holds the lock; it does not mean the network was restored.

**Target unregistered during a takeover**

`stop` reports `journal_distribution_no_longer_matches_registration`. Run `& $ctl abandon --confirm --target <GUID>` (on the desktop, **Abandon record** on the environment list or a home card, or **Abandon** at the top right of the details). While another environment is taken over, the backend deletes the abandoned one's rule tables from it by name; otherwise run `wsl --shutdown` once to clear any rules left inside WSL.

> [!IMPORTANT]
> Do not delete `m1-active.json` or `m3-operation.json` under `%LOCALAPPDATA%\WSLProxyLab`, and do not flush shared firewall rules or the connection-tracking table. Deleting recovery records does not restore the network; it only removes what recovery needs.

## FAQ

**Names in the target resolve to `198.19.x.x`. Is that normal?**
Yes, those are fake-ip stand-ins. When a program connects to one, the ingress hands the real name to the residential proxy to resolve. Allowlisted names resolve to `198.18.x.x` alias addresses instead.

**Why does a name that doesn't exist give a connection failure instead of NXDOMAIN?**
With fake-ip on, every name outside the allowlist first gets a stand-in address; only the residential proxy finds out the name does not exist. To enable this behavior, turn on **Network and DNS › Remote resolution** in Settings, or set `"fake_ip": true` in the policy.

**The desktop shows "UDP blocked".**
With an HTTP residential proxy this is expected: HTTP proxies only carry TCP. Otherwise the UDP probe at startup failed: the host proxy or the residential proxy (or both) does not support UDP ASSOCIATE. All UDP, including QUIC, is refused for this takeover and never sent direct; TCP and system DNS are unaffected. The next start probes again.

**Why does UDP to allowlisted sites go through the proxy?**
To keep WebRTC from leaking the real exit IP. A web page sends UDP to a STUN server to learn its own public address; if an allowlisted STUN server could be reached directly, the page would see the Windows exit IP.

**Why was the target restarted, and why did its timezone change?**
That is part of every takeover; see item 1 of [Read this first](#read-this-first).

**The start fails with `ipv6_domain_allowlist_unsupported`.**
The target has global IPv6 and the policy has domain or domain-suffix entries. Clear both domain columns on the Rules page and start again.

**The CLI reports `controller_busy`.**
The desktop backend or another session holds the controller lock. Use `'{"command":"status"}' | .\wsl-proxyctl.exe rpc`, or quit the desktop app from the tray first.

**Does `dig @8.8.8.8 example.com` fail?**
Yes. Only queries to the system resolver are taken over; queries sent straight to another DNS server on port 53 are refused, neither proxied nor direct. DoH or DoT built into a program is ordinary TCP and goes through the proxy.

**The preflight blocks because the kernel is older than 6.18.58.1.**
Update WSL first: **Settings › WSL platform** in the desktop app, or `wsl --update` in PowerShell.

**Is the proxy still running after I close the window?**
Yes. Closing only hides the window to the tray, and the backend keeps the takeover. To stop, use **Stop** on a home card or the tray menu.

**How do I remove everything after uninstalling?**
Turn off start at login in Settings before uninstalling, then delete the install directory (with `desktop.sqlite`) and `%LOCALAPPDATA%\WSLProxyLab` by hand. If the time query script was installed, remove it as described in [Read this first](#read-this-first). Inside the distribution, remove the timezone setting in `/etc/wsl.conf`, `/etc/modules-load.d/wsl-proxy.conf` and `wsl-proxy-tables.service` yourself.

## Building from source

Final builds, tests and packaging must happen on Windows with the Windows Rust toolchain. The controller and the desktop app are Windows programs, and much of their code is not compiled on Linux, so a successful build in WSL says nothing about whether the Windows build works.

**Prerequisites**

- Rust stable with the `x86_64-pc-windows-msvc` host. The project uses the Rust 2024 edition; the repository pins no minimum version, and the maintainer uses 1.100.0.
- Run `rustup target add x86_64-unknown-linux-musl` once on Windows. The controller build embeds the Hyper-V guest service using Rust's bundled linker. The host executables still target Windows MSVC.
- Visual Studio C++ build tools.
- The Windows SDK: building the desktop app uses its `fxc.exe` to compile shaders. You can point `GPUI_FXC_PATH` at it instead.
- Leave `RUSTFLAGS` unset. The repository's `.cargo/config.toml` turns on the static C runtime (`+crt-static`) for MSVC targets; setting `RUSTFLAGS` overrides it, and the EXEs would then depend on the VC++ runtime.
- Packaging needs Python 3.11 or newer.

**Build and test** (PowerShell, at the repository root)

```powershell
cargo build --locked --release                                       # controller wsl-proxyctl only
cargo build --locked --release -p wsl-proxyctl -p wsl-proxy-desktop  # controller and desktop app
cargo test --locked --workspace
```

Output goes to `target\release\`. The default Cargo member is the controller alone, so building the CLI does not compile GPUI.

**Packaging**

The release packaging steps are defined by [`.github/workflows/release.yml`](.github/workflows/release.yml): check the import tables, export `cargo metadata` for the Windows platform only (`--filter-platform x86_64-pc-windows-msvc`), write the build record, package with `scripts/package-windows.py`, then run the install smoke test; a separate job checks third-party licenses with `cargo-deny` against `deny.toml` at the repository root. The package's `THIRD-PARTY-NOTICES.json` and `licenses/` cover only the Windows dependency graph (erring on the side of too many); where a dependency ships no license file, the standard text of the license it declares is included (`packaging/licenses/`). Script arguments and the local acceptance records are in [M5](docs/plans/m5/README.md). The scripts refuse to overwrite existing output files; `work/` and `dist/` are not in `.gitignore`, so write the output outside the repository.

`scripts/build-desktop-windows.sh` can cross-compile Windows EXEs from WSL, but that is only a development check; its output must not go into a release package.

## Repository layout

```text
src/                  controller wsl-proxyctl
  command.rs, main.rs   CLI and session commands
  controller*, transition*  takeover start/stop and recovery records
  ingress*              Windows ingress: TCP, UDP and IPv6 forwarding
  managed_dns*          managed DNS: cache, fake-ip, allowlist alias ledger
  policy*               policy parsing, two-hop dialer, domestic suffix list
  query_bridge*         asks the target kernel for original destinations via wsl.exe
  ipc*                  named pipe between the desktop app and the backend
  environment*          distribution management and timezone sync
  guest/                scripts run inside the target: rules, preflight, kernel preparation, probes
desktop/              GPUI desktop app wsl-proxy-desktop
packaging/windows/    Native Rust installer documentation and support resources
scripts/              packaging, build record, import check, release notes, smoke test and resource sampling
.github/workflows/    release.yml release pipeline
CHANGELOG.md          per-version change list in Chinese; the release notes take their Changes section from it
docs/                 architecture, decisions, roadmap, discussions, reviews
design/               desktop UI specification and early prototypes
```

## Documentation

The project documentation is written in Chinese.

| Document | Contents |
| --- | --- |
| [Architecture](docs/arch/README.md) | Current design and isolation boundaries |
| [Decisions](docs/decisions.md) | Numbered decision log; superseded entries are kept |
| [Discussions](docs/discussions/) | Design rationale; accepted conclusions are folded into the architecture and recorded as decisions |
| [Reviews](docs/review/) | Project, code and UI review records |
| [Roadmap](docs/plans/README.md) | Milestones, acceptance criteria and implementation records |
| [M0: target identification and preflight](docs/plans/m0/README.md) | Distribution enumeration, identity, read-only preflight |
| [M1: reversible ingress](docs/plans/m1/README.md) | Rule installation, connection ownership checks, crash recovery |
| [M2: two hops, allowlist and DNS](docs/plans/m2/README.md) | Policy JSON, credential import, session commands, routing and failure semantics |
| [M3: switching and recovery](docs/plans/m3/README.md) | Switch sequence, operation generations, recovery |
| [M4: desktop app](docs/plans/m4/README.md) | Desktop operation, backend and failure boundaries, residential proxy test |
| [M5: release and compatibility](docs/plans/m5/README.md) | Install, upgrade, uninstall, supported scope, performance measurements, release pipeline |
| [M6: kernel preparation](docs/plans/m6/README.md) | Loading existing modules and registering empty tables after a cold start |
| [M7: WSL platform check and update](docs/plans/m7/README.md) | Read-only check and explicit `wsl --update` |
| [M8: update check and one-click upgrade](docs/plans/m8/README.md) | Find a newer GitHub release, download and check it, hand it to the installer |
| [M9: residential proxy per environment](docs/plans/m9/README.md) | Each environment's own residential proxy and ingress port, start and stop on the environment page (decision 40, phase 1) |
| [UI specification](design/ui-design-spec.md) | Current desktop UI; the code wins where they differ |

## Contributing

Issues and pull requests are welcome. Contributions of code and documentation are licensed under the project's [MIT License](LICENSE). Read [AGENTS.md](AGENTS.md) first; the main points:

- **Verify on Windows.** Final builds, tests and runs use the Windows Rust toolchain on the same working tree. `cargo build`, `cargo test` and cross-compiles in WSL are only intermediate checks and cannot be reported as passing.
- **Before submitting, run the checks the pipeline runs:**

  ```powershell
  cargo fmt --all --check
  cargo clippy --locked --workspace --all-targets -- -D warnings
  cargo test --locked --workspace
  python src/guest/test_kernel.py
  python src/guest/test_https_probe.py
  python src/guest/test_kernel_env.py
  python src/guest/test_time_query.py
  python scripts/test_package_windows.py
  cargo deny --workspace check licenses   # install once: cargo install cargo-deny --locked
  ```

- **Documentation rules:**
  - `docs/arch/` describes only the current design;
  - discussions go in `docs/discussions/` and review records in `docs/review/`;
  - accepted decisions are recorded in `docs/decisions.md`;
  - file names follow `date-category-topic.md`, with no commit hashes;
  - examples never use real people's names.
- **Never commit** an `.env` file, a password or any residential proxy credential.

## Security notes

- Residential proxy credentials are stored in plain text in `desktop.sqlite` next to the EXE, protected only by the Windows account's file permissions.
- The keyring the app gives the distribution's users has no password, so passwords that Chrome and similar programs store in it are kept in plain text in that user's home directory, readable by anyone who can read the directory.
- The named pipe between the desktop app and the backend accepts only processes of the same Windows account whose integrity level is not lower than the backend's ([decision 21](docs/decisions.md)). When the backend runs as administrator, normal-privilege processes cannot reach it.
- The direct path of the residential proxy test sends the residential username and password in plain text without the first hop, and the residential provider sees your real IP; when the server is a domain name, this path also looks it up with this machine's DNS. The app therefore asks for confirmation before testing.
- "Export redacted diagnostics" keeps only states and numeric counters, with no destination addresses, domains or credentials; still treat the file as internal.
- Release packages are unsigned and nobody has yet confirmed the third-party redistribution obligations; from v0.1.12 on they are still published as regular releases, and each release note lists both under its known limitations. Packages released after v0.1.11 carry a GitHub build provenance attestation; see [Installation](#installation).
- This project does not defend against a local administrator or against root inside the target distribution.

## License

This project is released under the [MIT License](LICENSE), copyright JungleZy.

Release packages also carry the licenses of third-party dependencies: `THIRD-PARTY-NOTICES.json` lists every package in the Windows dependency graph with its license, and `licenses/` holds the license texts. Where a package ships no license file, the standard text of the license it declares is included. The release pipeline checks dependency licenses with `cargo-deny` against [`deny.toml`](deny.toml).
