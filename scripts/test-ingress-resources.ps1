# Run just the loopback lifetime test. Other tests would distort process totals.
param([ValidateRange(1, 100)][int]$Samples = 10)
$ErrorActionPreference = 'Stop'
Push-Location (Join-Path $PSScriptRoot '..')
try {
    $messages = cargo test --locked --bin wsl-proxyctl --no-run --message-format=json
    if ($LASTEXITCODE) { throw "cargo test --no-run failed" }
    $binary = $messages | ForEach-Object { ConvertFrom-Json -InputObject $_ } |
        Where-Object { $_.target.name -eq 'wsl-proxyctl' -and $_.profile.test -and $_.executable } |
        Select-Object -ExpandProperty executable -First 1
    if (!$binary) { throw 'Missing controller test executable' }

    $test = [System.Diagnostics.Process]::new()
    $test.StartInfo.FileName = $binary
    $test.StartInfo.Arguments = '--exact ingress::tests::repeated_live_tcp_udp_shutdown_releases_every_owner --nocapture'
    $test.StartInfo.UseShellExecute = $false
    $test.StartInfo.RedirectStandardInput = $true
    $test.StartInfo.RedirectStandardOutput = $true
    $test.StartInfo.EnvironmentVariables['WSL_PROXY_TEST_CYCLES'] = [string]($Samples * 10)
    $test.StartInfo.EnvironmentVariables['WSL_PROXY_TEST_SAMPLE'] = '1'
    if (!$test.Start()) { throw 'Cannot start lifetime test' }
    try {
        $count = 0
        while ($null -ne ($line = $test.StandardOutput.ReadLine())) {
            if ($line -match 'INGRESS_CYCLE (\d+)') {
                # Let the loopback origin finish handling the final EOF.
                Start-Sleep -Milliseconds 100
                $test.Refresh()
                [pscustomobject]@{
                    Cycles = [int]$Matches[1]
                    Threads = $test.Threads.Count
                    Handles = $test.HandleCount
                    PrivateBytes = $test.PrivateMemorySize64
                }
                $test.StandardInput.WriteLine('continue')
                $count++
            } else {
                Write-Verbose $line
            }
        }
        $test.WaitForExit()
        if ($test.ExitCode -or $count -ne $Samples) { throw 'Incomplete lifetime test' }
    } finally {
        $test.StandardInput.Close()
        $test.Dispose()
    }
} finally {
    Pop-Location
}
