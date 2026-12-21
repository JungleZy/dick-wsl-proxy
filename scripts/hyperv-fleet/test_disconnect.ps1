# Offline supervisor tests. No Hyper-V module, UAC, registered VM or real NIC.
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest
Import-Module Microsoft.PowerShell.Management, Microsoft.PowerShell.Utility
$PSModuleAutoLoadingPreference = 'None'

function Invoke-DisconnectCase([string]$Case) {
    $vm = @{Id = 'vm-test'}
    $nic = @{SwitchName = 'internal'}
    $switchName = 'internal'
    $started = $true
    $observed = @{reads=0;disconnections=0;stops=0;retries=0;state='Running'}
    function Get-LabNic {
        $observed.reads++
        if ($Case -eq 'changed' -and $observed.reads -gt 1) {throw 'identity mismatch'}
        return $nic
    }
    function Get-VM($Id) {
        if ($Id -ne $vm.Id) {throw 'wrong guest'}
        return @{Id=$Id;State=$observed.state}
    }
    function Write-LabStatus([string]$Text) {
        if ($Text -like 'retrying offline cleanup*') {$observed.retries++}
    }
    function Disconnect-VMNetworkAdapter($VMNetworkAdapter, $Confirm, $ErrorAction) {
        if ($VMNetworkAdapter -ne $nic -or $Confirm) {throw 'wrong adapter'}
        $observed.disconnections++
        if ($Case -in 'denied','changed') {throw 'refused'}
        if ($Case -eq 'transition' -and $observed.disconnections -eq 1) {
            $observed.state='Off'
            throw 'busy during shutdown'
        }
        $nic.SwitchName = ''
    }
    function Stop-VM($VM, $Confirm, $ErrorAction) {
        if ($VM.Id -ne 'vm-test' -or $Confirm -or $nic.SwitchName) {throw 'unsafe stop'}
        $observed.stops++
        $observed.state='Off'
    }
    $failure = ''
    try { . "$PSScriptRoot\disconnect.ps1" } catch { $failure = $_.Exception.Message }
    switch ($Case) {
        'transition' {
            if ($failure -or $observed.retries -ne 1 -or $observed.disconnections -ne 2 -or
                $observed.stops -ne 0 -or $nic.SwitchName) {throw 'transition retry failed'}
        }
        'normal' {
            if ($failure -or $observed.stops -ne 1 -or $observed.disconnections -ne 1 -or $nic.SwitchName) {throw 'normal cleanup failed'}
        }
        'changed' {
            if ($failure -ne 'identity mismatch' -or $observed.disconnections -ne 1 -or $observed.stops -ne 0) {throw 'identity change was ignored'}
        }
        'denied' {
            if ($failure -ne 'refused' -or $observed.disconnections -ne 12 -or $observed.stops -ne 0) {throw 'retry limit failed'}
        }
    }
    Write-Output "$Case passed"
}

foreach ($caseName in 'normal','transition','changed','denied') {Invoke-DisconnectCase $caseName}
