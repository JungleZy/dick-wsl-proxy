# Attached to the validated network/NIC helper definitions by the controller.
# The installer only sees the new empty disk, with its single NIC disconnected.
$ErrorActionPreference='Stop'
if ($Root -ne $PSScriptRoot -or $Managed -or $Retest -ne [guid]::Empty -or $RecoverRun) {throw 'bad creation request'}
if (![Security.Principal.WindowsPrincipal]::new([Security.Principal.WindowsIdentity]::GetCurrent()).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
    try {
        $child=Start-Process -FilePath "$PSHOME\powershell.exe" -Verb RunAs -PassThru -Wait -WindowStyle Hidden -ArgumentList (
            '-NoProfile -NoLogo -NonInteractive -File "{0}" -Root "{1}" -Run {2}' -f $PSCommandPath,$Root,$Run)
        exit $child.ExitCode
    } catch {exit 22}
}

$switch=$null
$vhd=$null
$code=25
try {
    Import-Module Hyper-V
    foreach ($path in @($Root,"$Root\install.iso","$Root\answers.iso","$Root\managed.iso")) {
        if ((Get-Item -LiteralPath $path).Attributes -band [IO.FileAttributes]::ReparsePoint) {throw 'linked material'}
    }
    if ((Test-Path -LiteralPath $disk) -or (Test-Path -LiteralPath "$Root\$name") -or
        (Test-Path -LiteralPath "$Root\created.id") -or (Test-Path -LiteralPath $service)) {throw 'occupied workspace'}
    if (@(Get-VM | Where-Object Name -eq $name).Count -or
        @(Get-VMSwitch | Where-Object Name -eq $switchName).Count) {$code=23; throw 'duplicate name'}
    $code=24
    Assert-LabNetwork
    if (Get-NetAdapter -Name $alias -ErrorAction SilentlyContinue) {throw 'interface already exists'}
    if ((Get-NetTCPConnection -State Listen -ErrorAction SilentlyContinue | Where-Object LocalPort -in @($ingress,$witness)) -or
        (Get-NetUDPEndpoint -ErrorAction SilentlyContinue | Where-Object LocalPort -in @($ingress,$witness))) {throw 'port occupied'}
    $code=25
    $setupMemory=[Math]::Max(6,[int]$ramGB)*1GB
    if ((Get-CimInstance Win32_OperatingSystem).FreePhysicalMemory*1KB -lt ($setupMemory+3GB)) {$code=26;throw 'low free memory'}
    $vhd=New-VHD -Path $disk -SizeBytes ($diskGB * 1GB) -Dynamic
    if ($vhd.ParentPath -or $vhd.VhdType -ne 'Dynamic' -or $vhd.Size -ne ($diskGB * 1GB)) {throw 'unexpected VHDX'}
    $vm=New-VM -Name $name -Generation 2 -MemoryStartupBytes $setupMemory -Path $Root -VHDPath $disk
    $Retest=$vm.Id
    Write-LabStatus "new VM $Retest"
    Set-VM -VM $vm -ProcessorCount $cpus -AutomaticStartAction Nothing -AutomaticStopAction ShutDown -AutomaticCheckpointsEnabled $false -CheckpointType Disabled
    $boot=Add-VMDvdDrive -VMName $name -Path "$Root\install.iso" -Passthru
    $answers=Add-VMDvdDrive -VMName $name -Path "$Root\answers.iso" -Passthru
    Set-VMFirmware -VM $vm -EnableSecureBoot On -SecureBootTemplate MicrosoftUEFICertificateAuthority -FirstBootDevice $boot
    $n=Get-LabNic
    if ($n.SwitchName) {throw 'NIC must be disconnected'}
    Set-VMNetworkAdapter -VMNetworkAdapter $n -DhcpGuard On -RouterGuard On -MacAddressSpoofing Off
    Add-VMNetworkAdapterExtendedAcl -VMNetworkAdapter $n -Action Deny -Direction Outbound -Weight 1
    Add-VMNetworkAdapterExtendedAcl -VMNetworkAdapter $n -Action Deny -Direction Inbound -Weight 2
    Add-LabAllow 100 $ingress
    Assert-LabRules 6
    $switch=New-VMSwitch -Name $switchName -SwitchType Internal
    Write-LabStatus "new internal switch $($switch.Id)"
    $adapter=$null
    for ($i=0;$i -lt 40 -and !$adapter;$i++) {
        Start-Sleep -Milliseconds 400
        $adapter=Get-NetAdapter -Name $alias -ErrorAction SilentlyContinue
    }
    if (!$adapter) {throw 'adapter unavailable'}
    $idx=$adapter.InterfaceIndex
    Set-NetIPInterface -InterfaceIndex $idx -AddressFamily IPv4 -Dhcp Disabled -Forwarding Disabled
    Set-NetIPInterface -InterfaceIndex $idx -AddressFamily IPv6 -Forwarding Disabled -RouterDiscovery Disabled
    Set-DnsClient -InterfaceIndex $idx -RegisterThisConnectionsAddress $false
    New-NetIPAddress -InterfaceIndex $idx -IPAddress $address -PrefixLength 30 -AddressFamily IPv4 | Out-Null
    Start-Sleep -Seconds 3
    Assert-LabSwitch
    Assert-LabRules 6
    $code=27
    $pipeName="WplInstall-$Retest"
    Set-VMComPort -VM $vm -Number 1 -Path "\\.\pipe\$pipeName"
    if ((Get-LabNic).SwitchName -or (Get-VM -Id $Retest).State -ne 'Off') {throw 'unexpected state'}
    Write-LabStatus 'starting unattended install; no network'
    Start-VM -VM $vm
    $end=(Get-Date).AddMinutes(35)
    $pipe=[IO.Pipes.NamedPipeClientStream]::new('.', $pipeName, [IO.Pipes.PipeDirection]::InOut, [IO.Pipes.PipeOptions]::Asynchronous)
    try {
        $pipe.Connect(20000)
        $buffer=[byte[]]::new(8192)
        $read=$pipe.ReadAsync($buffer,0,$buffer.Length)
        $serial=Join-Path $Root 'install-serial.log'
        $tail=''
        $complete=$false
        $grace=$null
        $next=(Get-Date)
        while ((Get-Date) -lt $end) {
            if ((Get-Date) -ge $next) {
                if ((Get-VM -Id $Retest).State -eq 'Off') {break}
                if ((Get-LabNic).SwitchName) {throw 'adapter connected while installing'}
                if ($complete -and $grace -and (Get-Date) -gt $grace) {
                    # Some desktop installers stay on the media removal screen.
                    # Only after the final hook and sync, request guest shutdown.
                    Write-LabStatus 'requesting clean shutdown of completed installer'
                    Stop-VM -VM (Get-VM -Id $Retest) -Confirm:$false
                    break
                }
                $next=(Get-Date).AddSeconds(3)
            }
            if (!$read) {Start-Sleep -Milliseconds 500; continue}
            if (!$read.Wait(800)) {continue}
            if (!$read.Result) {$read=$null;continue}
            $part=[Text.Encoding]::UTF8.GetString($buffer,0,$read.Result)
            [IO.File]::AppendAllText($serial,$part)
            $tail+=$part
            if (!$complete -and $tail.Contains('WPL-INSTALL-OK')) {
                $complete=$true
                $grace=(Get-Date).AddSeconds(180)
                Write-LabStatus 'installer completed target setup and disk sync'
            }
            if ($tail.Length -gt 512) {$tail=$tail.Substring($tail.Length-512)}
            $read=$pipe.ReadAsync($buffer,0,$buffer.Length)
        }
    } finally {$pipe.Dispose()}
    if ((Get-VM -Id $Retest).State -ne 'Off' -or !$complete) {throw 'installer completion unconfirmed'}
    Write-LabStatus 'installer finished, removing installation media'
    Set-VMComPort -VM $vm -Number 1 -Path $null
    Set-VMFirmware -VM $vm -FirstBootDevice (Get-VMHardDiskDrive -VM $vm)
    Remove-VMDvdDrive -VMDvdDrive $answers -Confirm:$false
    Set-VMDvdDrive -VMDvdDrive $boot -Path $null
    Set-VM -VM $vm -MemoryStartupBytes ($ramGB * 1GB)
    Start-Sleep -Seconds 1
    $fresh=Get-VM -Id $Retest
    if ($fresh.State -ne 'Off' -or (Get-LabNic).SwitchName -or $fresh.ProcessorCount -ne $cpus -or
        $fresh.MemoryStartup -ne ($ramGB * 1GB) -or (Get-LabDvd).Path -or
        (Get-VMFirmware -VM $fresh).SecureBoot -ne 'On') {throw 'verification failed'}
    Write-LabStatus "created VM $Retest off, disconnected, secure boot, address $address port $ingress"
    # Persist both identities separately from the diagnostic logs. Use a new
    # file so a pre-existing file or link is never overwritten by the helper.
    $diskId = [guid](Get-VHD -Path $disk).DiskIdentifier
    if ($diskId -eq [guid]::Empty) {throw 'missing disk identifier'}
    $resources = @{vmId=$Retest.ToString(); diskId=$diskId.ToString(); switchId=$switch.Id.ToString()}
    $bytes = [Text.Encoding]::UTF8.GetBytes(($resources | ConvertTo-Json -Compress))
    $file = [IO.File]::Open("$Root\created.resources.json", [IO.FileMode]::CreateNew)
    try { $file.Write($bytes, 0, $bytes.Length); $file.Flush($true) } finally { $file.Dispose() }
    [IO.File]::WriteAllText("$Root\created.id",$Retest.ToString(),[Text.Encoding]::ASCII)
    $success=$true
} catch {
    Write-LabStatus "create failed at $($_.InvocationInfo.ScriptLineNumber) $($_.Exception.Message)"
    # Only undo objects returned by New-* in this invocation. Never match a
    # pre-existing machine or switch by its display name during rollback.
    if ($vm) {
        $ours=Get-VM -Id $vm.Id
        if ($ours.State -eq 'Running' -and !(Get-LabNic).SwitchName) {
            Stop-VM -VM $ours -TurnOff -Confirm:$false
        }
        if ((Get-VM -Id $vm.Id).State -eq 'Off' -and !(Get-LabNic).SwitchName -and !$success) {
            Remove-VM -VM $ours -Force -Confirm:$false
        }
    }
    if ($switch) {
        $attached=@(Get-VMNetworkAdapter -All | Where-Object { !$_.IsManagementOs -and $_.SwitchId -eq $switch.Id })
        if (!$attached.Count) {Remove-VMSwitch -VMSwitch $switch -Force -Confirm:$false}
    }
    # Reclaim only the failed install's own detached disk. If identity or
    # ownership cannot be established, keep the directory for inspection.
    if ($vhd -and $vhd.DiskIdentifier -and !$success -and !(Test-Path -LiteralPath "$Root\created.id") -and
        !((Get-Item -LiteralPath $disk).Attributes -band [IO.FileAttributes]::ReparsePoint)) {
        $candidate=Get-VHD -Path $disk
        if (!$candidate.Attached -and $candidate.DiskIdentifier -eq $vhd.DiskIdentifier -and
            $candidate.Path -eq $disk -and !(Get-VM | Get-VMHardDiskDrive | Where-Object Path -eq $disk)) {
            Remove-Item -LiteralPath $disk -ErrorAction Stop
        }
    }
}
if (!$success) {exit $code}
