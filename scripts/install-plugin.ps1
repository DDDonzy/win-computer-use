param(
    [switch]$SkipChecks,
    [switch]$SyncInstalled,
    [string]$CandidateRoot = "target\plugin-candidate\win-computer-use"
)

$ErrorActionPreference = "Stop"

$RepoRoot = Split-Path -Parent $PSScriptRoot
Push-Location $RepoRoot

function Invoke-Checked {
    param(
        [string]$Label,
        [scriptblock]$Command
    )
    Write-Host "==> $Label"
    & $Command
    if ($LASTEXITCODE -ne 0) {
        throw "$Label failed with exit code $LASTEXITCODE"
    }
}

try {
    if (-not $SkipChecks) {
        Invoke-Checked "cargo fmt --all -- --check" { cargo fmt --all -- --check }
        Invoke-Checked "cargo clippy --locked --offline --all-targets -- -D warnings" {
            cargo clippy --locked --offline --all-targets -- -D warnings
        }
        Invoke-Checked "cargo test --locked --offline" { cargo test --locked --offline }
    }

    Invoke-Checked "cargo build --release --locked --offline" {
        cargo build --release --locked --offline
    }

    $CandidateDir = if ([System.IO.Path]::IsPathRooted($CandidateRoot)) {
        $CandidateRoot
    } else {
        Join-Path $RepoRoot $CandidateRoot
    }

    if (Test-Path $CandidateDir) {
        Remove-Item -Path $CandidateDir -Recurse -Force
    }

    $BinDir = Join-Path $CandidateDir "bin"
    $RulesDir = Join-Path $CandidateDir "rules"
    $SkillDir = Join-Path $CandidateDir "skills\computer-use"
    New-Item -ItemType Directory -Path $BinDir, $RulesDir, $SkillDir -Force | Out-Null

    Copy-Item -Path (Join-Path $RepoRoot "plugin\plugin.json") -Destination (Join-Path $CandidateDir "plugin.json") -Force
    Copy-Item -Path (Join-Path $RepoRoot "plugin\mcp_config.json") -Destination (Join-Path $CandidateDir "mcp_config.json") -Force
    Copy-Item -Path (Join-Path $RepoRoot "plugin\rules\AGENTS.md") -Destination (Join-Path $RulesDir "AGENTS.md") -Force
    Copy-Item -Path (Join-Path $RepoRoot "plugin\skills\computer-use\SKILL.md") -Destination (Join-Path $SkillDir "SKILL.md") -Force

    $ReleaseExe = Join-Path $RepoRoot "target\release\win-computer-use.exe"
    $CandidateExe = Join-Path $BinDir "win-computer-use.exe"
    Copy-Item -Path $ReleaseExe -Destination $CandidateExe -Force

    $CandidateHash = (Get-FileHash -Path $CandidateExe -Algorithm SHA256).Hash
    Write-Host "Candidate plugin assembled at: $CandidateDir"
    Write-Host "Candidate binary SHA256: $CandidateHash"

    $ExpectedVersion = (Get-Content -Path (Join-Path $RepoRoot "plugin\plugin.json") -Raw | ConvertFrom-Json).version
    Write-Host "==> Clean-env E1 MCP handshake via cmd.exe /d /c (PATH=C:\Windows\System32)"
    $HandshakeInput = @(
        "{`"jsonrpc`":`"2.0`",`"id`":1,`"method`":`"initialize`",`"params`":{`"protocolVersion`":`"2025-11-25`",`"capabilities`":{},`"clientInfo`":{`"name`":`"e1-install-check`",`"version`":`"$ExpectedVersion`"}}}"
        '{"jsonrpc":"2.0","method":"notifications/initialized","params":{}}'
        '{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}'
        '{"jsonrpc":"2.0","id":3,"method":"resources/list","params":{}}'
        '{"jsonrpc":"2.0","id":4,"method":"prompts/list","params":{}}'
        '{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"computer_capabilities","arguments":{"include_monitors":true,"include_ocr_languages":true}}}'
        '{"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":"computer_exec","arguments":{"code":"help()"}}}'
    ) -join "`n"
    $HandshakeInput += "`n"

    $Psi = New-Object System.Diagnostics.ProcessStartInfo
    $Psi.FileName = "C:\Windows\System32\cmd.exe"
    $Psi.Arguments = "/d /c `"$CandidateExe`""
    $Psi.WorkingDirectory = $CandidateDir
    $Psi.UseShellExecute = $false
    $Psi.RedirectStandardInput = $true
    $Psi.RedirectStandardOutput = $true
    $Psi.RedirectStandardError = $true
    $Psi.CreateNoWindow = $true
    $Psi.EnvironmentVariables["PATH"] = "C:\Windows\System32"

    $Proc = New-Object System.Diagnostics.Process
    $Proc.StartInfo = $Psi
    [void]$Proc.Start()

    $Proc.StandardInput.Write($HandshakeInput)
    $Proc.StandardInput.Close()

    $Stdout = $Proc.StandardOutput.ReadToEnd()
    $Stderr = $Proc.StandardError.ReadToEnd()
    $Proc.WaitForExit()

    if ($Proc.ExitCode -ne 0) {
        throw "E1 handshake failed with exit code $($Proc.ExitCode). stderr: $Stderr"
    }
    if (-not [string]::IsNullOrWhiteSpace($Stderr)) {
        throw "E1 handshake produced non-empty stderr: $Stderr"
    }

    $Lines = $Stdout -split "\r?\n" | Where-Object { -not [string]::IsNullOrWhiteSpace($_) }
    if ($Lines.Count -ne 6) {
        throw "Expected 6 JSON-RPC response lines from E1 handshake, got $($Lines.Count):`n$Stdout"
    }

    $InitResp = $Lines[0] | ConvertFrom-Json
    $ToolsResp = $Lines[1] | ConvertFrom-Json
    $ResResp = $Lines[2] | ConvertFrom-Json
    $PromptsResp = $Lines[3] | ConvertFrom-Json
    $CapResp = $Lines[4] | ConvertFrom-Json
    $HelpResp = $Lines[5] | ConvertFrom-Json

    if ($InitResp.result.protocolVersion -ne "2025-11-25") {
        throw "Unexpected negotiated protocolVersion: $($InitResp.result.protocolVersion)"
    }
    if ($InitResp.result.serverInfo.name -ne "win-computer-use" -or $InitResp.result.serverInfo.version -ne $ExpectedVersion) {
        throw "Unexpected initialize serverInfo: $($InitResp.result.serverInfo | ConvertTo-Json -Compress)"
    }
    $ToolNames = @($ToolsResp.result.tools | ForEach-Object { $_.name })
    if ($ToolNames.Count -ne 2 -or $ToolNames[0] -ne "computer_capabilities" -or $ToolNames[1] -ne "computer_exec") {
        throw "Unexpected tools/list result: $($ToolNames -join ', ')"
    }
    if ($ToolsResp.result.tools[0].annotations.readOnlyHint -ne $true) {
        throw "Expected computer_capabilities readOnlyHint=true"
    }
    if ($ResResp.result.resources[0].uri -ne "computer-use://guide") {
        throw "Unexpected resources/list output: $($ResResp | ConvertTo-Json -Compress)"
    }
    if ($null -eq $PromptsResp.result.prompts) {
        throw "Expected prompts array in prompts/list response"
    }
    if ($CapResp.result.isError -ne $false) {
        throw "computer_capabilities returned isError=true"
    }
    $CapData = $CapResp.result.content[0].text | ConvertFrom-Json
    if ($CapData.server.name -ne "win-computer-use" -or $CapData.server.version -ne $ExpectedVersion) {
        throw "Unexpected capabilities server info: $($CapData.server | ConvertTo-Json -Compress)"
    }
    if ($HelpResp.result.isError -ne $false) {
        throw "computer_exec('help()') returned isError=true"
    }
    $HelpExec = $HelpResp.result.content[0].text | ConvertFrom-Json
    if (-not $HelpExec.ok -or $HelpExec.result.count -ne 28) {
        throw "Unexpected help() output: $($HelpResp.result.content[0].text)"
    }

    Write-Host "E1 handshake OK (name=$($CapData.server.name), version=$($CapData.server.version), proto=$($InitResp.result.protocolVersion), esc_monitor=$($CapData.server.esc_monitor), help_count=$($HelpExec.result.count), stderr=empty)."

    if ($SyncInstalled) {
        $InstalledDir = Join-Path $env:USERPROFILE ".gemini\config\plugins\win-computer-use"
        New-Item -ItemType Directory -Path $InstalledDir -Force | Out-Null
        $InstalledBinDir = Join-Path $InstalledDir "bin"
        New-Item -ItemType Directory -Path $InstalledBinDir -Force | Out-Null
        $InstalledExe = Join-Path $InstalledBinDir "win-computer-use.exe"
        $OldExe = Join-Path $InstalledBinDir "win-computer-use.exe.old"
        if (Test-Path $OldExe) {
            Remove-Item -Path $OldExe -Force -ErrorAction SilentlyContinue
        }
        if (Test-Path $InstalledExe) {
            try {
                Copy-Item -Path $CandidateExe -Destination $InstalledExe -Force -ErrorAction Stop
            } catch {
                # Running binary is locked on Windows; rename it aside so the new binary lands cleanly.
                $BackupExe = if (Test-Path $OldExe) { "$InstalledExe.old.$(Get-Date -Format 'yyyyMMddHHmmss')" } else { $OldExe }
                Move-Item -Path $InstalledExe -Destination $BackupExe -Force
                Copy-Item -Path $CandidateExe -Destination $InstalledExe -Force
            }
        } else {
            Copy-Item -Path $CandidateExe -Destination $InstalledExe -Force
        }
        Copy-Item -Path (Join-Path $CandidateDir "plugin.json") -Destination (Join-Path $InstalledDir "plugin.json") -Force
        Copy-Item -Path (Join-Path $CandidateDir "mcp_config.json") -Destination (Join-Path $InstalledDir "mcp_config.json") -Force
        New-Item -ItemType Directory -Path (Join-Path $InstalledDir "rules"), (Join-Path $InstalledDir "skills\computer-use") -Force | Out-Null
        Copy-Item -Path (Join-Path $CandidateDir "rules\AGENTS.md") -Destination (Join-Path $InstalledDir "rules\AGENTS.md") -Force
        Copy-Item -Path (Join-Path $CandidateDir "skills\computer-use\SKILL.md") -Destination (Join-Path $InstalledDir "skills\computer-use\SKILL.md") -Force
        $InstalledHash = (Get-FileHash -Path $InstalledExe -Algorithm SHA256).Hash
        if ($InstalledHash -ne $CandidateHash) {
            throw "Installed binary SHA256 mismatch: expected $CandidateHash, got $InstalledHash"
        }
        Write-Host "Synced independent plugin at $InstalledDir (SHA256 verified: $InstalledHash)"
    }
}
finally {
    Pop-Location
}
