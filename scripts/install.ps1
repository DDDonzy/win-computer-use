[CmdletBinding(SupportsShouldProcess = $true)]
param(
    [string[]]$Client = @("auto"),
    [string]$InstallDir = (Join-Path $env:USERPROFILE "mcp\win-computer-use"),
    [string]$BinaryPath = "",
    [string]$Version = "latest",
    [switch]$FromSource,
    [switch]$SkipVerify
)

$ErrorActionPreference = "Stop"

$RepoSlug = "DDDonzy/win-computer-use"
$ServerName = "win-computer-use"
$RepoRoot = Split-Path -Parent $PSScriptRoot

function Write-Step {
    param([string]$Message)
    Write-Host "==> $Message"
}

function Resolve-ClientList {
    param([string[]]$RawClients)
    $flat = @()
    foreach ($entry in $RawClients) {
        foreach ($part in ($entry -split ',')) {
            $trimmed = $part.Trim().ToLowerInvariant()
            if (-not [string]::IsNullOrWhiteSpace($trimmed)) {
                $flat += $trimmed
            }
        }
    }
    if ($flat.Count -eq 0 -or $flat -contains "auto") {
        $detected = @()
        if (Test-Path (Join-Path $env:USERPROFILE ".gemini")) { $detected += "agy" }
        if (Test-Path (Join-Path $env:USERPROFILE ".omp")) { $detected += "omp" }
        if (Test-Path (Join-Path $env:USERPROFILE ".codex")) { $detected += "codex" }
        if (Test-Path (Join-Path $env:USERPROFILE ".cursor")) { $detected += "cursor" }
        if (Test-Path (Join-Path $env:USERPROFILE ".codeium\windsurf")) { $detected += "windsurf" }
        if (Test-Path (Join-Path $env:APPDATA "Claude")) { $detected += "claude-desktop" }
        if (Get-Command claude -ErrorAction SilentlyContinue) { $detected += "claude-code" }
        return $detected
    }
    if ($flat -contains "none") {
        return @()
    }
    $valid = @("agy", "omp", "codex", "cursor", "windsurf", "claude-desktop", "claude-code", "vscode")
    foreach ($c in $flat) {
        if ($valid -notcontains $c) {
            throw "Unsupported client '$c'. Supported: auto, none, $($valid -join ', ')"
        }
    }
    return ($flat | Select-Object -Unique)
}

function Copy-BinarySafely {
    param(
        [string]$SourceExe,
        [string]$TargetExe
    )
    $targetDir = Split-Path -Parent $TargetExe
    if (-not (Test-Path $targetDir)) {
        New-Item -ItemType Directory -Path $targetDir -Force | Out-Null
    }
    $oldExe = "$TargetExe.old"
    if (Test-Path $oldExe) {
        Remove-Item -Path $oldExe -Force -ErrorAction SilentlyContinue
    }
    if (Test-Path $TargetExe) {
        try {
            Copy-Item -Path $SourceExe -Destination $TargetExe -Force -ErrorAction Stop
        } catch {
            # Running executable is locked on Windows; rename it aside so the new binary lands cleanly.
            $backupExe = if (Test-Path $oldExe) { "$TargetExe.old.$(Get-Date -Format 'yyyyMMddHHmmss')" } else { $oldExe }
            Move-Item -Path $TargetExe -Destination $backupExe -Force
            Copy-Item -Path $SourceExe -Destination $TargetExe -Force
        }
    } else {
        Copy-Item -Path $SourceExe -Destination $TargetExe -Force
    }
}

function Ensure-JsonMcpEntry {
    param(
        [string]$ConfigPath,
        [string]$RootKey,
        [string]$ExePath,
        [switch]$IncludeStdioType
    )
    $dir = Split-Path -Parent $ConfigPath
    if (-not (Test-Path $dir)) {
        New-Item -ItemType Directory -Path $dir -Force | Out-Null
    }

    $rootObj = $null
    if (Test-Path $ConfigPath) {
        $raw = Get-Content -Path $ConfigPath -Raw -Encoding UTF8
        if (-not [string]::IsNullOrWhiteSpace($raw)) {
            Copy-Item -Path $ConfigPath -Destination "$ConfigPath.bak" -Force
            $rootObj = $raw | ConvertFrom-Json
        }
    }
    if ($null -eq $rootObj) {
        $rootObj = [PSCustomObject]@{}
    }

    if ($null -eq $rootObj.PSObject.Properties[$RootKey]) {
        $rootObj | Add-Member -NotePropertyName $RootKey -NotePropertyValue ([PSCustomObject]@{})
    }
    $servers = $rootObj.$RootKey

    $entry = if ($IncludeStdioType) {
        [PSCustomObject]@{
            type    = "stdio"
            command = $ExePath
            args    = @()
        }
    } else {
        [PSCustomObject]@{
            command = $ExePath
            args    = @()
        }
    }

    if ($null -eq $servers.PSObject.Properties[$ServerName]) {
        $servers | Add-Member -NotePropertyName $ServerName -NotePropertyValue $entry
    } else {
        $servers.$ServerName = $entry
    }

    $json = $rootObj | ConvertTo-Json -Depth 12
    [System.IO.File]::WriteAllText($ConfigPath, $json + "`n", (New-Object System.Text.UTF8Encoding($false)))
}

function Ensure-CodexTomlEntry {
    param(
        [string]$ConfigPath,
        [string]$ExePath
    )
    $dir = Split-Path -Parent $ConfigPath
    if (-not (Test-Path $dir)) {
        New-Item -ItemType Directory -Path $dir -Force | Out-Null
    }

    $escapedExe = $ExePath.Replace('\', '\\')
    $block = @(
        "[mcp_servers.$ServerName]"
        "command = `"$escapedExe`""
        "args = []"
    ) -join "`n"

    $content = ""
    if (Test-Path $ConfigPath) {
        Copy-Item -Path $ConfigPath -Destination "$ConfigPath.bak" -Force
        $content = Get-Content -Path $ConfigPath -Raw -Encoding UTF8
    }

    $pattern = "(?ms)^\[mcp_servers\.$([regex]::Escape($ServerName))\]\r?\n.*?(?=^\[|\z)"
    if ($content -match $pattern) {
        $updated = [regex]::Replace($content, $pattern, $block + "`n`n")
    } else {
        $trimmed = $content.TrimEnd()
        if ([string]::IsNullOrEmpty($trimmed)) {
            $updated = $block + "`n"
        } else {
            $updated = $trimmed + "`n`n" + $block + "`n"
        }
    }

    [System.IO.File]::WriteAllText($ConfigPath, $updated, (New-Object System.Text.UTF8Encoding($false)))
}

function Test-McpBinary {
    param([string]$ExePath)
    $payload = @(
        '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"installer-check","version":"1.0"}}}'
        '{"jsonrpc":"2.0","method":"notifications/initialized","params":{}}'
        '{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}'
    ) -join "`n"
    $payload += "`n"

    $psi = New-Object System.Diagnostics.ProcessStartInfo
    $psi.FileName = $ExePath
    $psi.UseShellExecute = $false
    $psi.RedirectStandardInput = $true
    $psi.RedirectStandardOutput = $true
    $psi.RedirectStandardError = $true
    $psi.CreateNoWindow = $true

    $proc = New-Object System.Diagnostics.Process
    $proc.StartInfo = $psi
    [void]$proc.Start()
    $proc.StandardInput.Write($payload)
    $proc.StandardInput.Close()
    $stdout = $proc.StandardOutput.ReadToEnd()
    $stderr = $proc.StandardError.ReadToEnd()
    $proc.WaitForExit()

    if ($proc.ExitCode -ne 0 -or -not [string]::IsNullOrWhiteSpace($stderr)) {
        throw "MCP verification failed (exit=$($proc.ExitCode)): $stderr"
    }
    $lines = @($stdout -split "\r?\n" | Where-Object { -not [string]::IsNullOrWhiteSpace($_) })
    if ($lines.Count -lt 2) {
        throw "Unexpected MCP verification output: $stdout"
    }
    $init = $lines[0] | ConvertFrom-Json
    $tools = $lines[1] | ConvertFrom-Json
    Write-Host "Verified MCP server: $($init.result.serverInfo.name) v$($init.result.serverInfo.version) ($($tools.result.tools.Count) tools)"
}

$TargetExe = Join-Path $InstallDir "$ServerName.exe"
$SourceExe = ""
$TempDownload = ""

try {
    if (-not [string]::IsNullOrWhiteSpace($BinaryPath)) {
        $resolved = (Resolve-Path -Path $BinaryPath).Path
        $SourceExe = $resolved
        Write-Step "Using local binary: $SourceExe"
    } elseif ($FromSource) {
        Write-Step "Building release binary from source in $RepoRoot"
        Push-Location $RepoRoot
        try {
            & cargo build --release --locked
            if ($LASTEXITCODE -ne 0) {
                throw "cargo build --release --locked failed with exit code $LASTEXITCODE"
            }
        } finally {
            Pop-Location
        }
        $SourceExe = Join-Path $RepoRoot "target\release\$ServerName.exe"
    } else {
        $url = if ($Version -eq "latest") {
            "https://github.com/$RepoSlug/releases/latest/download/$ServerName.exe"
        } else {
            $tag = if ($Version.StartsWith("v")) { $Version } else { "v$Version" }
            "https://github.com/$RepoSlug/releases/download/$tag/$ServerName.exe"
        }
        $TempDownload = Join-Path ([System.IO.Path]::GetTempPath()) "$ServerName-download-$([guid]::NewGuid().ToString('N')).exe"
        Write-Step "Downloading $url"
        if ($PSCmdlet.ShouldProcess($TargetExe, "Download from $url")) {
            [Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12
            Invoke-WebRequest -Uri $url -OutFile $TempDownload -UseBasicParsing
            $SourceExe = $TempDownload
        }
    }

    if (-not [string]::IsNullOrWhiteSpace($SourceExe)) {
        if ($PSCmdlet.ShouldProcess($TargetExe, "Install binary")) {
            Copy-BinarySafely -SourceExe $SourceExe -TargetExe $TargetExe
            $hash = (Get-FileHash -Path $TargetExe -Algorithm SHA256).Hash
            Write-Host "Installed: $TargetExe (SHA256: $hash)"
        }
    }

    if (-not $SkipVerify -and -not $WhatIfPreference -and (Test-Path $TargetExe)) {
        Write-Step "Running MCP handshake smoke check"
        Test-McpBinary -ExePath $TargetExe
    }

    $clients = Resolve-ClientList -RawClients $Client
    if ($clients.Count -eq 0) {
        Write-Host "No MCP clients selected/detected. Binary installed at: $TargetExe"
    }

    foreach ($c in $clients) {
        switch ($c) {
            "agy" {
                $cfg = Join-Path $env:USERPROFILE ".gemini\config\mcp_config.json"
                if ($PSCmdlet.ShouldProcess($cfg, "Register $ServerName for Antigravity (AGY)")) {
                    Ensure-JsonMcpEntry -ConfigPath $cfg -RootKey "mcpServers" -ExePath $TargetExe
                    Write-Host "Configured AGY: $cfg"
                }
            }
            "omp" {
                $cfg = Join-Path $env:USERPROFILE ".omp\agent\mcp.json"
                if ($PSCmdlet.ShouldProcess($cfg, "Register $ServerName for OMP")) {
                    Ensure-JsonMcpEntry -ConfigPath $cfg -RootKey "mcpServers" -ExePath $TargetExe
                    Write-Host "Configured OMP: $cfg"
                }
            }
            "cursor" {
                $cfg = Join-Path $env:USERPROFILE ".cursor\mcp.json"
                if ($PSCmdlet.ShouldProcess($cfg, "Register $ServerName for Cursor")) {
                    Ensure-JsonMcpEntry -ConfigPath $cfg -RootKey "mcpServers" -ExePath $TargetExe
                    Write-Host "Configured Cursor: $cfg"
                }
            }
            "windsurf" {
                $cfg = Join-Path $env:USERPROFILE ".codeium\windsurf\mcp_config.json"
                if ($PSCmdlet.ShouldProcess($cfg, "Register $ServerName for Windsurf")) {
                    Ensure-JsonMcpEntry -ConfigPath $cfg -RootKey "mcpServers" -ExePath $TargetExe
                    Write-Host "Configured Windsurf: $cfg"
                }
            }
            "claude-desktop" {
                $cfg = Join-Path $env:APPDATA "Claude\claude_desktop_config.json"
                if ($PSCmdlet.ShouldProcess($cfg, "Register $ServerName for Claude Desktop")) {
                    Ensure-JsonMcpEntry -ConfigPath $cfg -RootKey "mcpServers" -ExePath $TargetExe
                    Write-Host "Configured Claude Desktop: $cfg"
                }
            }
            "vscode" {
                $cfg = Join-Path (Get-Location).Path ".vscode\mcp.json"
                if ($PSCmdlet.ShouldProcess($cfg, "Register $ServerName for VS Code")) {
                    Ensure-JsonMcpEntry -ConfigPath $cfg -RootKey "servers" -ExePath $TargetExe -IncludeStdioType
                    Write-Host "Configured VS Code: $cfg"
                }
            }
            "codex" {
                $cfg = Join-Path $env:USERPROFILE ".codex\config.toml"
                if ($PSCmdlet.ShouldProcess($cfg, "Register $ServerName for Codex CLI")) {
                    Ensure-CodexTomlEntry -ConfigPath $cfg -ExePath $TargetExe
                    Write-Host "Configured Codex CLI: $cfg"
                }
            }
            "claude-code" {
                if ($PSCmdlet.ShouldProcess("claude mcp add $ServerName", "Register $ServerName for Claude Code CLI")) {
                    & claude mcp add $ServerName -- $TargetExe
                    if ($LASTEXITCODE -ne 0) {
                        throw "claude mcp add failed with exit code $LASTEXITCODE"
                    }
                    Write-Host "Configured Claude Code CLI"
                }
            }
        }
    }
}
finally {
    if (-not [string]::IsNullOrWhiteSpace($TempDownload) -and (Test-Path $TempDownload)) {
        Remove-Item -Path $TempDownload -Force -ErrorAction SilentlyContinue
    }
}
