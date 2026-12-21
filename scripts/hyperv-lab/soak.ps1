# Observe one already active, TCP-only test VM. Never start or stop a VM,
# reconfigure networking, or follow a different session after an interruption.
[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$Root,
    [Parameter(Mandatory)][guid]$ExpectedVm,
    [Parameter(Mandatory)][ValidatePattern('^[a-f0-9]{12}$')][string]$ExpectedRun,
    [Parameter(Mandatory)][int]$OwnerId,
    [Parameter(Mandatory)][string]$OutputDir,
    [ValidateRange(1, 24)][int]$Hours = 12,
    [ValidatePattern('^[a-f0-9]{64}$')][string]$Baseline
)

$ErrorActionPreference = 'Stop'
$journal = Join-Path $Root 'hyperv-session.json'
$config = Join-Path $env:LOCALAPPDATA "WSLProxyLab-HyperV\$ExpectedVm\ssh_config"
$ssh = Join-Path $env:WINDIR 'System32\OpenSSH\ssh.exe'
$scriptText = [IO.File]::ReadAllText((Join-Path $PSScriptRoot 'soak_probe.py'))
$owner = Get-Process -Id $OwnerId
if ($owner.Name -ne 'wsl-proxyctl') { throw 'Unexpected process.' }
$image = $owner.Path.Replace('\', '/').Replace('//?/', '')
$stamp = $owner.StartTime.ToUniversalTime()
$limit = 3600 * $Hours
$samples = 0
$probes = 0
$failures = 0
$lastExit = 0
$lastProbe = -300
$next = 0
$flight = $null
$timer = [Diagnostics.Stopwatch]::StartNew()
$start = [datetime]::UtcNow
$out = (New-Item -ItemType Directory -Path $OutputDir).FullName

function Write-Sample([string]$Name, $Row) {
    $Row.utc = [datetime]::UtcNow.ToString('o')
    $Row.elapsed = [math]::Round($timer.Elapsed.TotalSeconds, 3)
    ($Row | ConvertTo-Json -Compress -Depth 5) | Add-Content -LiteralPath (Join-Path $out "$Name.jsonl") -Encoding UTF8
}

function Read-Health {
    $proc = Get-Process -Id $OwnerId
    if ($proc.StartTime.ToUniversalTime() -ne $stamp) { throw 'Owner changed.' }
    $state = Get-Content -LiteralPath $journal -Raw -Encoding UTF8 | ConvertFrom-Json
    $age = ([datetime]::UtcNow - [IO.File]::GetLastWriteTimeUtc($journal)).TotalSeconds
    $live = $state.live
    $c = $live.counters
    if ($state.run -cne $ExpectedRun -or $state.vm_id -ne "$ExpectedVm" -or $state.phase -ne 'active') {
        throw 'Session changed or no longer active.'
    }
    if ($live.healthy -ne $true -or $live.login -ne $true -or $live.udp -ne $false -or
        $age -ge 15 -or $c.direct_tcp -ne 0 -or $c.direct_udp -ne 0 -or
        $live.exit_checks -lt 1 -or $live.exit_checks -lt $lastExit) {
        throw 'Unconfirmed protection, stale heartbeat or unexpected route.'
    }
    return @{
        run=$state.run; owner=$OwnerId; age=[math]::Round($age, 2)
        working_bytes=$proc.WorkingSet64; private_bytes=$proc.PrivateMemorySize64
        handles=$proc.HandleCount; threads=$proc.Threads.Count; cpu_seconds=$proc.CPU
        exit_checks=$live.exit_checks; retry=$live.exit_retry; recoveries=$live.exit_recoveries
        active_tcp=$live.active_tcp; zone=$live.timezone; path=$live.residential_path
        chain_tcp=$c.chain_tcp; chain_udp=$c.chain_udp; direct_tcp=$c.direct_tcp; direct_udp=$c.direct_udp
        dns_tcp=$c.dns_tcp; dns_udp=$c.dns_udp; tcp_failures=$c.tcp_failures; udp_failures=$c.udp_failures
        metadata_failures=$c.metadata_transport_failures; tcp_capacity_rejections=$c.tcp_capacity_rejections
        udp_capacity_rejections=$c.udp_capacity_rejections
    }
}

function Start-GuestCheck {
    $conf = [IO.File]::ReadAllText($config)
    if (!$conf.Contains("--expected-vm $ExpectedVm --expected-run $ExpectedRun terminal-proxy") -or
        !$conf.Contains('ProxyCommand "' + $image + '"')) {
        throw 'The SSH proxy no longer identifies the selected controller and VM.'
    }
    $info = [Diagnostics.ProcessStartInfo]::new()
    $info.FileName = $ssh
    $info.Arguments = '-F "' + $config + '" -o BatchMode=yes -T hv0 "python3 -I -B -"'
    $info.CreateNoWindow = $true
    $info.UseShellExecute = $false
    $info.RedirectStandardInput = $true
    $info.RedirectStandardOutput = $true
    $info.RedirectStandardError = $true
    $client = [Diagnostics.Process]::Start($info)
    $stdout = $client.StandardOutput.ReadToEndAsync()
    $stderr = $client.StandardError.ReadToEndAsync()
    $client.StandardInput.WriteLine($scriptText)
    $client.StandardInput.Close()
    return @{client=$client; stdout=$stdout; stderr=$stderr; since=$timer.Elapsed.TotalSeconds}
}

try {
    Write-Sample events @{event='start'; run=$ExpectedRun; owner=$OwnerId; hours=$Hours; vm="$ExpectedVm"}
    while ($true) {
        $now = $timer.Elapsed.TotalSeconds
        if ($flight -and ($flight.client.HasExited -or $now - $flight.since -gt 80)) {
            $answer = $null
            if (!$flight.client.HasExited) {
                $flight.client.Kill()
                $flight.client.WaitForExit()
            } elseif ($flight.client.ExitCode -eq 0) {
                try { $answer = $flight.stdout.Result | ConvertFrom-Json } catch { $answer = $null }
            }
            $flight.client.Dispose()
            $flight = $null
            if (!$Baseline -and $answer.exit_digest -match '^[a-f0-9]{64}$') { $Baseline = $answer.exit_digest }
            $match = $Baseline -and $answer.exit_digest -ceq $Baseline
            $good = $match -and $answer.system_dns -eq $true -and $answer.zone -eq $health.zone -and
                $answer.dns_udp -in @(0,3) -and $answer.dns_tcp -in @(0,3) -and $answer.udp -eq 'blocked'
            $probes++
            if (!$good) { $failures++ }
            Write-Sample probes @{
                ok=$good; ssh=($null -ne $answer); same_exit=$match; system_dns=$answer.system_dns
                dns_tcp=$answer.dns_tcp; dns_udp=$answer.dns_udp; udp=$answer.udp; zone=$answer.zone
                https_ms=$answer.exit_digest_ms; https_error=$answer.exit_digest_error
                dns_tcp_ms=$answer.dns_tcp_ms; dns_udp_ms=$answer.dns_udp_ms
            }
            if ($answer.udp -eq 'received' -or ($answer.exit_digest -and !$match)) {
                throw 'Unexpected UDP response or exit changed.'
            }
        }
        if ($now -ge $next) {
            $health = Read-Health
            Write-Sample samples $health
            $samples++
            $lastExit = $health.exit_checks
            if ($now -ge $limit -and ([datetime]::UtcNow - $start).TotalSeconds -ge $limit) { break }
            if (!$flight -and ($next - $lastProbe) -ge 300) {
                $flight = Start-GuestCheck
                $lastProbe = $next
            }
            $next = 30 * ([math]::Floor($now / 30) + 1)
        }
        Start-Sleep -Milliseconds 500
    }
    Write-Sample events @{event='end'; run=$ExpectedRun; samples=$samples; probes=$probes; failures=$failures}
} catch {
    Write-Sample events @{event='interrupted'; run=$ExpectedRun; line=$_.InvocationInfo.ScriptLineNumber}
    throw
} finally {
    if ($flight) {
        if (!$flight.client.HasExited) { $flight.client.Kill() }
        $flight.client.Dispose()
    }
}
