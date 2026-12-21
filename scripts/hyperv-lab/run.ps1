# From a non-elevated PowerShell. Only the bounded Hyper-V operations need UAC.
[CmdletBinding(DefaultParameterSetName='Existing')]
param(
    [Parameter(Mandatory=$true)][string]$Root,
    [Parameter(Mandatory=$true,ParameterSetName='Existing')][Guid]$Retest,
    [Parameter(Mandatory=$true,ParameterSetName='New')][switch]$Create
)
$ErrorActionPreference = 'Stop'
$Root = (Get-Item -LiteralPath $Root).FullName
if ($Root -notmatch '^[a-zA-Z]:\\[a-zA-Z0-9 _.-]+(\\[a-zA-Z0-9 _.-]+)*$') {throw 'use a local lab folder'}
$admin = Join-Path $PSScriptRoot 'lab.ps1'
$run = [guid]::NewGuid().ToString('N').Substring(0,12)
$log = "$Root\$run.admin.log"
$report = "$Root\$run.tests.log"
$arg = '-NoLogo -NoProfile -NonInteractive -File "' + $admin + '" -Root "' + $Root + '" -Run ' + $run
if ($PSCmdlet.ParameterSetName -eq 'Existing') {
    if ($Retest -eq [Guid]::Empty) {throw 'Retest requires a VMId'}
    $arg += ' -Retest ' + $Retest.ToString()
} elseif (!$Create) {throw 'missing Create switch'}

function Get-WslObservation {
    # Do not invoke wsl.exe, enter a guest, touch the proxy IPC or read its credentials.
    $processes = @(Get-Process -Name 'vmmemWSL','wsl-proxy*' -ErrorAction SilentlyContinue |
        Sort-Object Id | Select-Object ProcessName,Id)
    $interfaces = @(Get-NetIPAddress -AddressFamily IPv4 |
        Where-Object InterfaceAlias -like 'vEthernet (WSL*' |
        Sort-Object InterfaceIndex,IPAddress | Select-Object InterfaceIndex,IPAddress,PrefixLength)
    $routes = @(Get-NetRoute -AddressFamily IPv4 |
        Where-Object InterfaceAlias -like 'vEthernet (WSL*' |
        Sort-Object InterfaceIndex,DestinationPrefix | Select-Object InterfaceIndex,DestinationPrefix,NextHop,RouteMetric)
    $tcp = @(Get-NetTCPConnection -State Listen | Where-Object {
            $_.OwningProcess -in $processes.Id -and $_.LocalAddress -in $interfaces.IPAddress
        } | Sort-Object LocalPort | Select-Object LocalAddress,LocalPort,OwningProcess)
    $udp = @(Get-NetUDPEndpoint | Where-Object {
            $_.OwningProcess -in $processes.Id -and $_.LocalAddress -in $interfaces.IPAddress
        } | Sort-Object LocalPort | Select-Object LocalAddress,LocalPort,OwningProcess)
    [ordered]@{processes=$processes; interfaces=$interfaces; routes=$routes; tcp=$tcp; udp=$udp} |
        ConvertTo-Json -Depth 4 -Compress
}

foreach ($file in @('ingress.exe','pairing.key','seed.iso')) {
    if (!(Test-Path -LiteralPath (Join-Path $Root $file) -PathType Leaf)) {throw "not prepared: $file"}
}
$before = Get-WslObservation
Set-Content -LiteralPath "$Root\$run.before.json" -Value $before -Encoding UTF8
Write-Output "Starting test $run"
$job = Start-Process -FilePath "$env:SystemRoot\System32\WindowsPowerShell\v1.0\powershell.exe" -WindowStyle Hidden -Verb RunAs -WorkingDirectory $Root -ArgumentList $arg -PassThru
try {
    python -B -u "$PSScriptRoot\verify.py" $Root $run | Tee-Object -FilePath $report
    if ($LASTEXITCODE -ne 0) {throw 'test controller failed'}
} finally {
    if (!(Test-Path -LiteralPath "$Root\$run.done")) {
        Set-Content -LiteralPath "$Root\$run.abort" -Value 'abort'
    }
    $limit = (Get-Date).AddSeconds(70)
    do {
        Start-Sleep -Seconds 1
        $tail = Get-Content -LiteralPath $log -Encoding utf8 -Tail 1 -ErrorAction SilentlyContinue
    } while ($tail -notmatch 'finished success=' -and (Get-Date) -lt $limit)
    Get-Content -LiteralPath $log -Encoding utf8 -Tail 8
    $after = Get-WslObservation
    Set-Content -LiteralPath "$Root\$run.after.json" -Value $after -Encoding UTF8
    Write-Output "Same WSL observations: $($before -eq $after)"
    if ($before -ne $after) {Write-Warning "Review changes in $run.before.json and $run.after.json"}
}
if ($tail -notmatch 'finished success=True') {throw "check lab state in $log"}
