# Used inside the supervisor's cleanup block. A guest shutdown can make
# Hyper-V briefly reject NIC changes, even on the correct adapter.
$disconnectTimer = [Diagnostics.Stopwatch]::StartNew()
$stopRequested = $false
$attempt = 0
while ($true) {
    $attempt++
    # Repeat the full ID, disk, adapter count and switch validation. Never
    # retry an identity failure or operate on a different switch.
    $n = Get-LabNic
    $machine = Get-VM -Id $vm.Id
    if (!$n.SwitchName -and $machine.State -eq 'Off') {break}
    if ($disconnectTimer.Elapsed.TotalSeconds -ge 45) {throw 'offline cleanup deadline exceeded'}
    try {
        if ($n.SwitchName -eq $switchName) {
            Disconnect-VMNetworkAdapter -VMNetworkAdapter $n -Confirm:$false -ErrorAction Stop
        }
        if ($started -and !$stopRequested -and (Get-VM -Id $vm.Id).State -eq 'Running') {
            Stop-VM -VM (Get-VM -Id $vm.Id) -Confirm:$false -ErrorAction Stop
            $stopRequested = $true
        }
    } catch {
        if ($attempt -ge 12) {throw}
        Write-LabStatus "retrying offline cleanup, attempt $attempt, state $($machine.State)"
    }
    Start-Sleep -Milliseconds 400
}
