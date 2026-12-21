# Run with the Windows Hyper-V PowerShell module. No external switch, NAT or WSL operations.
[CmdletBinding()]
param(
    [Parameter(Mandatory=$true)][string]$Root,
    [Parameter(Mandatory=$true)][ValidatePattern('^[a-f0-9]{12}$')][string]$Run,
    [Guid]$Retest = [Guid]::Empty,
    [switch]$Managed,
    [switch]$LocalOnly,
    [int]$OwnerPid,
    [ValidatePattern('^[a-f0-9]{12}$')][string]$RecoverRun
)
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest
$Root = (Get-Item -LiteralPath $Root).FullName
$name = 'WPL-HV0-261220'
$switchName = "$name-Internal"
$alias = "vEthernet ($switchName)"
$address = '10.203.254.1'
$peer = '10.203.254.2'
$disk = Join-Path $Root 'lab.vhdx'
$service = 'HKLM:\SOFTWARE\Microsoft\Windows NT\CurrentVersion\Virtualization\GuestCommunicationServices\0000b694-facb-11e6-bd58-64006a7986d3'
$log = Join-Path $Root "$Run.admin.log"
$started = $false
$ownsTest = $false
$registered = $false
$firewall = @()
$vm = $null
$success = $false
$terminal = $null

# AF_HYPERV connect is privileged on this host. Bridge a single SSH service
# to local processes of the controller's user for the lifetime of this owner.
function Start-TerminalPipe([Guid]$Id, [int]$ProcessId, [string]$Session) {
    $process = Get-CimInstance -ClassName Win32_Process -Filter "ProcessId=$ProcessId"
    $sid = (Invoke-CimMethod -InputObject $process -MethodName GetOwnerSid).Sid
    if (!$sid -or $owner.HasExited) {throw 'cannot identify terminal user'}
    Add-Type -TypeDefinition @'
using System;
using System.IO.Pipes;
using System.Net;
using System.Net.Sockets;
using System.Security.AccessControl;
using System.Security.Principal;
using System.Threading;
using System.Threading.Tasks;

public sealed class VmTerminal : EndPoint {
    readonly Guid id;
    readonly string name;
    readonly PipeSecurity acl = new PipeSecurity();
    readonly SemaphoreSlim slots = new SemaphoreSlim(16);

    public VmTerminal(Guid id, string run, string owner) {
        this.id = id;
        name = "WSLProxyLab-HyperV-" + id + "-" + run;
        acl.SetAccessRuleProtection(true,false);
        acl.AddAccessRule(new PipeAccessRule(new SecurityIdentifier(WellKnownSidType.NetworkSid,null),
            PipeAccessRights.FullControl, AccessControlType.Deny));
        acl.AddAccessRule(new PipeAccessRule(new SecurityIdentifier(owner),
            PipeAccessRights.ReadWrite, AccessControlType.Allow));
        acl.AddAccessRule(new PipeAccessRule(new SecurityIdentifier(WellKnownSidType.BuiltinAdministratorsSid,null),
            PipeAccessRights.FullControl, AccessControlType.Allow));
    }
    public override AddressFamily AddressFamily { get { return (AddressFamily)34; } }
    public override SocketAddress Serialize() {
        var addr = new SocketAddress(AddressFamily,36);
        var vm = id.ToByteArray();
        var svc = new Guid("0000b698-facb-11e6-bd58-64006a7986d3").ToByteArray();
        for(int i=0;i<16;i++) {addr[i+4]=vm[i]; addr[i+20]=svc[i];}
        return addr;
    }
    NamedPipeServerStream Listen() {
        return new NamedPipeServerStream(name, PipeDirection.InOut, 17, PipeTransmissionMode.Byte,
            PipeOptions.Asynchronous, 65536,65536,acl);
    }
    public Task Start() {
        return Serve(Listen());
    }
    async Task Serve(NamedPipeServerStream listener) {
        while(true) {
            await listener.WaitForConnectionAsync().ConfigureAwait(false);
            var client = listener;
            listener = Listen();
            if (slots.Wait(0)) {
                ThreadPool.QueueUserWorkItem(Forward,client);
            } else client.Dispose();
        }
    }
    void Forward(object state) {
        try {
            using(var pipe = (NamedPipeServerStream)state)
            using(var socket = new Socket(AddressFamily,SocketType.Stream,(ProtocolType)1)) {
                var ar = socket.BeginConnect(this,null,null);
                if(!ar.AsyncWaitHandle.WaitOne(8000)) return;
                socket.EndConnect(ar);
                using(var guest = new NetworkStream(socket)) {
                    Task.WaitAny(pipe.CopyToAsync(guest,16384),guest.CopyToAsync(pipe,16384));
                }
            }
        } catch (Exception) {
            // A closed client or guest only terminates this SSH transport.
        } finally { slots.Release(); }
    }
}
'@
    $relay = [VmTerminal]::new($Id,$Session,$sid)
    return $relay.Start()
}

function Write-LabStatus([string]$Text) {
    # A diagnostic reader must not compete with shutdown for an exclusive file.
    $line = "{0:o} {1}`r`n" -f (Get-Date),$Text
    [IO.File]::AppendAllText($log, $line, [Text.Encoding]::UTF8)
}

function Wait-LabEvent([string]$Event, [int]$Seconds) {
    $end = (Get-Date).AddSeconds($Seconds)
    $nextCheck = (Get-Date).AddSeconds(5)
    do {
        if (Test-Path -LiteralPath (Join-Path $Root "$Run.abort") -PathType Leaf) { throw 'verification stopped' }
        if (Test-Path -LiteralPath (Join-Path $Root "$Run.$Event") -PathType Leaf) { return }
        if ($Managed -and $owner.HasExited) {throw 'owner exited'}
        if ($terminal -and $terminal.IsCompleted) {throw 'terminal listener stopped'}
        if ($Managed -and $Event -eq 'done' -and (Get-Date) -gt $nextCheck) {
            Assert-LabRules 6 -Quiet
            Assert-LabSwitch
            if ($LocalOnly) {
                if ((Get-LabNic).SwitchName) {throw 'local-only adapter connected'}
            } elseif ((Get-LabNic).SwitchName -ne $switchName) {throw 'adapter disconnected'}
            $nextCheck = (Get-Date).AddSeconds(10)
        }
        Start-Sleep -Milliseconds 400
    } while ($Seconds -eq 0 -or (Get-Date) -lt $end)
    throw "timeout waiting for $Event"
}

function Test-AddressOverlap([string]$Prefix) {
    $parts = $Prefix.Split('/')
    if ($parts[0].Contains(':')) {return $false}
    $base = [Net.IPAddress]::Parse($parts[0]).GetAddressBytes()
    $other = [Net.IPAddress]::Parse($address).GetAddressBytes()
    $limit = [Math]::Min([int]$parts[1],30)
    for ($bit=0; $bit -lt $limit; $bit++) {
        $i = $bit -shr 3
        $mask = 128 -shr ($bit % 8)
        if (($base[$i] -band $mask) -ne ($other[$i] -band $mask)) {return $false}
    }
    return $true
}

function Assert-LabNetwork {
    # A conflicting route is not ours to remove. Also reject a covering NAT.
    foreach ($route in @(Get-NetRoute -AddressFamily IPv4)) {
        if ($route.InterfaceAlias -ne $alias -and $route.DestinationPrefix -ne '0.0.0.0/0' -and
            (Test-AddressOverlap $route.DestinationPrefix)) {throw 'lab prefix conflicts with another interface'}
    }
    foreach ($nat in @(Get-NetNat)) {
        if (!$nat.InternalIPInterfaceAddressPrefix -or (Test-AddressOverlap $nat.InternalIPInterfaceAddressPrefix)) {
            throw 'NAT could cover the lab'
        }
    }
}

function Get-LabNic {
    $current = Get-VM -Id $vm.Id
    if ($current.Name -ne $name -or $current.Generation -ne 2) {throw 'VM identity changed'}
    $drives = @(Get-VMHardDiskDrive -VM $current)
    if ($drives.Count -ne 1 -or $drives[0].Path -ne $disk) {throw 'unexpected VM disk'}
    $nics = @(Get-VMNetworkAdapter -VM $current)
    if ($nics.Count -ne 1) {throw 'expected exactly one lab adapter'}
    if ($nics[0].SwitchName -and $nics[0].SwitchName -ne $switchName) {throw 'unexpected switch'}
    return $nics[0]
}

function Assert-LabSwitch {
    $sw = Get-VMSwitch -Name $switchName
    if ($sw.SwitchType -ne 'Internal' -or $sw.Id -ne $switch.Id) {throw 'unexpected switch type or ID'}
    $members = @(Get-VMNetworkAdapter -All | Where-Object { $_.SwitchName -eq $switchName -and !$_.IsManagementOs })
    foreach ($member in $members) {
        if ($member.VMId -ne $vm.Id) {throw 'another VM on test switch'}
    }
    $adapter = Get-NetAdapter -Name $alias
    if ($adapter.InterfaceIndex -ne $idx) {throw 'internal adapter changed'}
    if (@(Get-NetIPInterface -InterfaceIndex $idx | Where-Object { $_.Forwarding -eq 'Enabled' }).Count) {
        throw 'IP forwarding on lab interface'
    }
    $ips = @(Get-NetIPAddress -InterfaceIndex $idx -AddressFamily IPv4)
    if ($ips.Count -ne 1 -or $ips[0].IPAddress -ne $address -or $ips[0].PrefixLength -ne 30) {
        throw 'unexpected internal interface address'
    }
    if (@(Get-NetRoute -InterfaceIndex $idx -ErrorAction SilentlyContinue |
            Where-Object { $_.DestinationPrefix -in @('0.0.0.0/0','::/0') }).Count) {throw 'unexpected gateway'}
    Assert-LabNetwork
}

function Add-LabAllow([int]$Base, [int]$Port) {
    $n = Get-LabNic
    $weight = $Base
    foreach ($dir in @('Outbound','Inbound')) {
        foreach ($proto in @('TCP','UDP')) {
            Add-VMNetworkAdapterExtendedAcl -VMNetworkAdapter $n -Action Allow -Direction $dir -Weight $weight -Protocol $proto -LocalIPAddress $peer -RemoteIPAddress $address -RemotePort "$Port"
            $weight++
        }
    }
}

function Remove-LabWitness {
    $n = Get-LabNic
    $list = @(Get-VMNetworkAdapterExtendedAcl -VMNetworkAdapter $n)
    foreach ($entry in $list) {
        if ($entry.Weight -ge 200 -and $entry.Weight -le 203) {
            Remove-VMNetworkAdapterExtendedAcl -VMNetworkAdapter $n -Direction $entry.Direction -Weight $entry.Weight -Confirm:$false
        }
    }
}

function Assert-LabRules([int]$Count, [switch]$Quiet) {
    $list = @(Get-VMNetworkAdapterExtendedAcl -VMNetworkAdapter (Get-LabNic))
    if ($list.Count -ne $Count) {throw "unexpected ACL count $($list.Count), need $Count"}
    $weights = @($list | ForEach-Object {[int]$_.Weight} | Sort-Object)
    $expected = if ($Count -eq 6) { '1,2,100,101,102,103' } else { '1,2,100,101,102,103,200,201,202,203' }
    if (($weights -join ',') -ne $expected) {throw 'unexpected ACL priorities'}
    foreach ($entry in $list) {
        $w = [int]$entry.Weight
        if ($entry.Stateful -or $entry.LocalPort -ne 'ANY') {throw "unexpected ACL scope at $w"}
        if ($w -le 2) {
            $dir = if ($w -eq 1) { 'Outbound' } else { 'Inbound' }
            if ($entry.Direction -ne $dir -or $entry.Action -ne 'Deny' -or $entry.Protocol -ne 'ANY' -or
                $entry.LocalIPAddress -ne 'ANY' -or $entry.RemoteIPAddress -ne 'ANY' -or
                $entry.RemotePort -ne 'ANY') {throw "missing unconditional $dir deny"}
        } else {
            $dir = if (($w % 100) -lt 2) { 'Outbound' } else { 'Inbound' }
            $proto = if ($w % 2) { 'UDP' } else { 'TCP' }
            $port = if ($w -lt 200) { '46739' } else { '46740' }
            if ($entry.Direction -ne $dir -or $entry.Action -ne 'Allow' -or $entry.Protocol -ne $proto -or
                $entry.LocalIPAddress -ne $peer -or $entry.RemoteIPAddress -ne $address -or
                $entry.RemotePort -ne $port) {throw "unexpected ACL allowance at $w"}
        }
    }
    if (!$Quiet) { Write-LabStatus "ACL count $Count, default deny in both directions" }
}

function Get-LabDvd {
    # A previously fetched VM object can still contain the ejected image.
    $drives = @(Get-VMDvdDrive -VM (Get-VM -Id $Retest))
    if ($drives.Count -ne 1) {throw 'expected one lab DVD'}
    return $drives[0]
}

function Test-LabDvdGrant([string]$Image) {
    return [bool]((Get-Acl -LiteralPath $Image).Access | Where-Object {
        $_.IdentityReference.Value -like "*\$Retest" -and $_.AccessControlType -eq 'Allow' -and
            ($_.FileSystemRights -band [Security.AccessControl.FileSystemRights]::ReadData)
    })
}

try {
    Write-LabStatus 'starting offline lab'
    if ($LocalOnly -and (!$Managed -or $RecoverRun)) {throw 'local mode requires enrolled VM'}
    if (![Security.Principal.WindowsPrincipal]::new([Security.Principal.WindowsIdentity]::GetCurrent()).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
        throw 'elevated Windows session required'
    }
    Import-Module Hyper-V -ErrorAction Stop
    $materials = if ($Managed) { $Root, $disk } else { $Root, "$Root\seed.iso", "$Root\ingress.exe" }
    foreach ($path in $materials) {
        if ((Get-Item -LiteralPath $path).Attributes -band [IO.FileAttributes]::ReparsePoint) {throw 'unexpected reparse point'}
    }
    if ($Managed) {
        if ($Retest -eq [Guid]::Empty) {throw 'managed mode requires an enrolled VM'}
        $owner = Get-Process -Id $OwnerPid
        if ($owner.ProcessName -ne 'wsl-proxyctl') {throw 'controller identity mismatch'}
        $program = $owner.Path
        if ($RecoverRun) {
            $vm = Get-VM -Id $Retest
            $n = Get-LabNic
            $previous = Join-Path $Root "$RecoverRun.admin.log"
            if (!(Test-Path -LiteralPath $previous) -or
                !(Select-String -LiteralPath $previous -SimpleMatch "VM $Retest gen=2")) {
                if ($vm.State -ne 'Off' -or $n.SwitchName -or (Test-Path -LiteralPath $service) -or
                    @(Get-NetFirewallRule -Name "$name-$RecoverRun-*" -ErrorAction SilentlyContinue).Count) {
                    throw 'missing recovery evidence'
                }
                Assert-LabRules 6
                Write-LabStatus 'confirmed offline, disconnected and no partial resources'
                $success = $true
                return
            }
            $ownsTest = $true
            $started = $vm.State -eq 'Running'
            $registered = Test-Path -LiteralPath $service
            foreach ($proto in @('TCP','UDP')) {
                $prior = "$name-$RecoverRun-$proto"
                if (Get-NetFirewallRule -Name $prior -ErrorAction SilentlyContinue) { $firewall += $prior }
            }
            $success = $true
            return
        }
    } else {
        $program = "$Root\ingress.exe"
    }
    if (Test-Path -LiteralPath $service) {throw 'lab service ID already in use'}
    foreach ($event in @('id','paired','connected','isolated','calibrated','locked','done','abort','finished','failed')) {
        if (Test-Path -LiteralPath (Join-Path $Root "$Run.$event")) {throw 'run identifier must be fresh'}
    }
    Assert-LabNetwork
    if ($Retest -eq [Guid]::Empty) {
        if (@(Get-VM | Where-Object Name -eq $name).Count -or @(Get-VMSwitch | Where-Object Name -eq $switchName).Count) {
            throw 'reserved VM or switch name in use'
        }
        if ((Test-Path -LiteralPath $disk) -or (Test-Path -LiteralPath "$Root\$name")) {throw 'existing disk or VM directory'}
        Write-LabStatus 'converting verified source disk'
        Convert-VHD -Path "$Root\source.vhd" -DestinationPath $disk -VHDType Dynamic
        Resize-VHD -Path $disk -SizeBytes 12GB
        $vm = New-VM -Name $name -Generation 2 -MemoryStartupBytes 4GB -Path $Root -VHDPath $disk
        Write-LabStatus "VM $($vm.Id) created"
        Set-VM -VM $vm -ProcessorCount 2 -AutomaticStartAction Nothing -AutomaticStopAction ShutDown -AutomaticCheckpointsEnabled $false -CheckpointType Disabled
        Set-VMFirmware -VM $vm -EnableSecureBoot On -SecureBootTemplate MicrosoftUEFICertificateAuthority -FirstBootDevice (Get-VMHardDiskDrive -VM $vm)
        Add-VMDvdDrive -VMName $name -Path "$Root\seed.iso"
        $n = Get-LabNic
        if ($n.SwitchName) {throw 'expected disconnected adapter'}
        Set-VMNetworkAdapter -VMNetworkAdapter $n -DhcpGuard On -RouterGuard On -MacAddressSpoofing Off
        Add-VMNetworkAdapterExtendedAcl -VMNetworkAdapter $n -Action Deny -Direction Outbound -Weight 1
        Add-VMNetworkAdapterExtendedAcl -VMNetworkAdapter $n -Action Deny -Direction Inbound -Weight 2
        Add-LabAllow 100 46739
        Assert-LabRules 6
        $switch = New-VMSwitch -Name $switchName -SwitchType Internal
        Write-LabStatus "new internal switch $($switch.Id)"
        $adapter = $null
        for ($i=0; $i -lt 40 -and !$adapter; $i++) {
            Start-Sleep -Milliseconds 400
            $adapter = Get-NetAdapter -Name $alias -ErrorAction SilentlyContinue
        }
        if (!$adapter) {throw 'lab interface missing'}
        $idx = $adapter.InterfaceIndex
        Set-NetIPInterface -InterfaceIndex $idx -AddressFamily IPv4 -Dhcp Disabled -Forwarding Disabled
        Set-NetIPInterface -InterfaceIndex $idx -AddressFamily IPv6 -Forwarding Disabled -RouterDiscovery Disabled
        Set-DnsClient -InterfaceIndex $idx -RegisterThisConnectionsAddress $false
        New-NetIPAddress -InterfaceIndex $idx -IPAddress $address -PrefixLength 30 -AddressFamily IPv4 | Out-Null
        Start-Sleep -Seconds 3
    } else {
        $vm = Get-VM -Id $Retest
        $n = Get-LabNic
        if ($vm.State -ne 'Off' -or $n.SwitchName) {throw 'retest requires disconnected offline VM'}
        $switch = Get-VMSwitch -Name $switchName
        $idx = (Get-NetAdapter -Name $alias).InterfaceIndex
        Assert-LabRules 6
    }
    Assert-LabSwitch
    $ownsTest = $true
    $activeDisk = Get-VHD -Path $disk
    if ($activeDisk.ParentPath -or $activeDisk.VhdFormat -ne 'VHDX') {throw 'expected independent VHDX'}
    $fw = Get-VMFirmware -VM $vm
    $machine = Get-VM -Id $vm.Id
    Write-LabStatus "VM $($machine.Id) gen=$($machine.Generation) vCPU=$($machine.ProcessorCount) memory=$($machine.MemoryStartup) disk=$($activeDisk.Size) secureboot=$($fw.SecureBoot) autostart=$($machine.AutomaticStartAction)"
    Write-LabStatus "internal switch $($switch.Id) interface $idx, host forwarding disabled"
    if ($Managed) {
        $seed = Get-Item -LiteralPath "$Root\managed.iso"
        if ($seed.Attributes -band [IO.FileAttributes]::ReparsePoint) {throw 'unexpected seed link'}
        $dvd = Get-LabDvd
        if ($dvd.Path -and $dvd.Path -notin @("$Root\seed.iso",$seed.FullName)) {throw 'unexpected DVD'}
        if ($dvd.Path -eq $seed.FullName -and !(Test-LabDvdGrant $seed.FullName)) {
            # Replacing an ISO at the same path drops its per-VM read grant.
            Set-VMDvdDrive -VMDvdDrive $dvd -Path $null
            for ($attempt=0; $attempt -lt 25; $attempt++) {
                Start-Sleep -Milliseconds 200
                $dvd = Get-LabDvd
                if (!$dvd.Path) {break}
            }
            if ($dvd.Path) {throw 'DVD eject unconfirmed'}
        }
        if ($dvd.Path -ne $seed.FullName) {
            Set-VMDvdDrive -VMDvdDrive $dvd -Path $seed.FullName
            for ($attempt=0; $attempt -lt 25; $attempt++) {
                Start-Sleep -Milliseconds 200
                if ((Get-LabDvd).Path -eq $seed.FullName -and (Test-LabDvdGrant $seed.FullName)) {break}
            }
        }
        if ((Get-LabDvd).Path -ne $seed.FullName -or !(Test-LabDvdGrant $seed.FullName)) {
            throw 'managed DVD or VM read grant unconfirmed'
        }
        Write-LabStatus 'verified managed DVD and VM read grant'
    }
    New-Item -Path $service -ErrorAction Stop | Out-Null
    $registered = $true
    New-ItemProperty -LiteralPath $service -Name ElementName -PropertyType String -Value $name | Out-Null
    foreach ($proto in @('TCP','UDP')) {
        if ($LocalOnly) {break}
        $rule = "$name-$Run-$proto"
        $ports = if ($Managed) { '46739' } else { '46739','46740' }
        New-NetFirewallRule -Name $rule -DisplayName $rule -Action Allow -Direction Inbound -Protocol $proto -InterfaceAlias $alias -LocalAddress $address -RemoteAddress $peer -LocalPort $ports -Program $program -Profile Any | Out-Null
        $firewall += $rule
    }
    # Positive control. Only this second test port will be removed, while its
    # listener and host firewall rule remain unchanged.
    $numRules = 6
    if (!$Managed) { Add-LabAllow 200 46740; $numRules = 10 }
    Assert-LabRules $numRules
    Write-LabStatus "starting VM disconnected, interface $idx"
    Start-VM -VM $vm
    $started = $true
    [IO.File]::WriteAllText("$Root\$Run.id.tmp", $vm.Id.ToString(), [Text.Encoding]::ASCII)
    [IO.File]::Move("$Root\$Run.id.tmp", "$Root\$Run.id")
    Wait-LabEvent 'paired' 240
    if ($Managed) {
        $terminal = Start-TerminalPipe $vm.Id $OwnerPid $Run
        Write-LabStatus 'local terminal pipe ready'
    }
    Assert-LabSwitch
    Assert-LabRules $numRules
    if ($LocalOnly) {
        if ((Get-LabNic).SwitchName) {throw 'unexpected link'}
        Write-LabStatus 'paired, local only, no switch or IP ingress'
        Set-Content -LiteralPath "$Root\$Run.isolated" -Value 1
    } else {
        Connect-VMNetworkAdapter -VMNetworkAdapter (Get-LabNic) -SwitchName $switchName
        Start-Sleep -Seconds 2
        Assert-LabSwitch
        Write-LabStatus 'paired, connected to internal switch only'
        Set-Content -LiteralPath "$Root\$Run.connected" -Value 1
    }
    if ($Managed) {
        Wait-LabEvent 'done' 0
    } else {
        Wait-LabEvent 'calibrated' 120
        Remove-LabWitness
        Assert-LabRules 6
        Assert-LabSwitch
        Write-LabStatus 'witness allowance revoked'
        Set-Content -LiteralPath "$Root\$Run.locked" -Value 1
        Wait-LabEvent 'done' 240
    }
    Assert-LabRules 6
    Assert-LabSwitch
    $success = $true
} catch {
    Write-LabStatus "ERROR at $($_.InvocationInfo.ScriptLineNumber) $($_.Exception.Message)"
} finally {
    if ($ownsTest) {
        try {
            $n = Get-LabNic
            if ($n.SwitchName -eq $switchName) {Disconnect-VMNetworkAdapter -VMNetworkAdapter $n}
            if ($started -and (Get-VM -Id $vm.Id).State -eq 'Running') {
                Stop-VM -VM (Get-VM -Id $vm.Id) -Confirm:$false
            }
            Remove-LabWitness
            Assert-LabRules 6
            $fresh = Get-VM -Id $vm.Id
            Write-LabStatus "final state $($fresh.State), switch [$((Get-LabNic).SwitchName)]"
            if ($fresh.State -ne 'Off' -or (Get-LabNic).SwitchName) {throw 'failed to disconnect and shut down lab VM'}
        } catch {
            $success = $false
            Write-LabStatus "cleanup VM error $($_.Exception.Message)"
        }
    }
    foreach ($rule in $firewall) {
        Remove-NetFirewallRule -Name $rule -ErrorAction Continue
    }
    if ($registered -and (Get-ItemPropertyValue -LiteralPath $service -Name ElementName) -eq $name) {
        Remove-Item -LiteralPath $service
    }
    if ($registered -and (Test-Path -LiteralPath $service)) { $success = $false }
    foreach ($rule in $firewall) {
        if (Get-NetFirewallRule -Name $rule -ErrorAction SilentlyContinue) { $success = $false }
    }
    Write-LabStatus "finished success=$success"
    if ($Managed) {
        # Publish completion only after checking isolation and temporary resources.
        # Readers never have to open the log while this process is writing it.
        $result = if ($success) { 'finished' } else { 'failed' }
        [IO.File]::Open("$Root\$Run.$result", [IO.FileMode]::CreateNew).Dispose()
    }
}
if (!$success) {exit 1}
