<#
.SYNOPSIS
    Captures deterministic README screenshots for Lightpad using an isolated temporary APPDATA.

.DESCRIPTION
    Reproduces all 6 documented scenes in docs/screenshots/ without touching the user's real
    %APPDATA%\Lightpad folder or any pre-existing lightpad.exe process:

      - plain-text-light            (1026x632, light theme, weekend-notes.txt)
      - structured-code-diagnostics (1066x652, dark theme, metrics.rs + config.json, live diagnostics)
      - markdown-preview-dark       (1166x712, dark theme, release-guide.md + side-by-side preview)
      - external-change-banner      (1026x399, light theme, deployment-log.txt dirty draft conflict)
      - compare-dark                (1166x519, dark theme, words_new.rs vs words_old.rs side-by-side diff)
      - follow-end-of-file          (1026x519, dark theme, >8 MiB service.log following EOF)

    By default, output is written to a fresh temp directory (never overwriting docs/screenshots/*.png).
    Only the child process PID spawned by this script and its temp APPDATA/fixture directories are
    cleaned up in try/finally blocks.

.PARAMETER OutDir
    Destination directory for captured PNG files. Defaults to a new temp directory.

.PARAMETER Binary
    Path to the lightpad.exe binary to launch. Defaults to target\release\lightpad.exe
    (falling back to target\debug\lightpad.exe if release is absent).

.PARAMETER Scene
    One or more scene names to capture, or 'all' (default).

.PARAMETER WaitMs
    Settle delay in milliseconds after the window renders before capturing. Defaults to 900.

.PARAMETER ListScenes
    Print available scene names, dimensions, and descriptions, then exit without launching Lightpad.

.PARAMETER DryRun
    Validate parameters and print planned captures without launching Lightpad or creating files.

.EXAMPLE
    powershell -NoProfile -ExecutionPolicy Bypass -File scripts/capture-screenshots.ps1 -ListScenes

.EXAMPLE
    powershell -NoProfile -ExecutionPolicy Bypass -File scripts/capture-screenshots.ps1 -OutDir "$env:TEMP\lp-shots" -Scene plain-text-light,markdown-preview-dark
#>
[CmdletBinding()]
param(
    [string]$OutDir = (Join-Path ([IO.Path]::GetTempPath()) ("lightpad-screenshots-" + [Guid]::NewGuid().ToString("N").Substring(0, 8))),

    [string]$Binary = "",

    [string[]]$Scene = @("all"),

    [ValidateRange(100, 15000)]
    [int]$WaitMs = 900,

    [switch]$ListScenes,

    [switch]$DryRun
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

$RepoRoot = (Resolve-Path (Join-Path $PSScriptRoot "..")).Path

$SceneSpecs = [ordered]@{
    "plain-text-light" = [ordered]@{
        File        = "plain-text-light.png"
        Width       = 1026
        Height      = 632
        Description = "Light theme plain-text note (weekend-notes.txt)"
    }
    "structured-code-diagnostics" = [ordered]@{
        File        = "structured-code-diagnostics.png"
        Width       = 1066
        Height      = 652
        Description = "Dark theme Rust + JSON tabs with live syntax diagnostics"
    }
    "markdown-preview-dark" = [ordered]@{
        File        = "markdown-preview-dark.png"
        Width       = 1166
        Height      = 712
        Description = "Dark theme Markdown with side-by-side native RTF preview"
    }
    "external-change-banner" = [ordered]@{
        File        = "external-change-banner.png"
        Width       = 1026
        Height      = 399
        Description = "Light theme dirty draft conflicting with modified file on disk"
    }
    "compare-dark" = [ordered]@{
        File        = "compare-dark.png"
        Width       = 1166
        Height      = 519
        Description = "Dark theme side-by-side tab comparison (words_new.rs vs words_old.rs)"
    }
    "follow-end-of-file" = [ordered]@{
        File        = "follow-end-of-file.png"
        Width       = 1026
        Height      = 519
        Description = "Dark theme >8 MiB log following end of file (service.log)"
    }
}

function Resolve-SelectedScenes {
    param([string[]]$Requested)
    $expanded = New-Object System.Collections.Generic.List[string]
    foreach ($raw in $Requested) {
        foreach ($part in ($raw -split ',')) {
            $trimmed = $part.Trim()
            if (-not [string]::IsNullOrEmpty($trimmed)) {
                [void]$expanded.Add($trimmed)
            }
        }
    }
    if ($expanded.Count -eq 0 -or $expanded.Contains("all")) {
        return @($SceneSpecs.Keys)
    }
    $unique = New-Object System.Collections.Generic.List[string]
    foreach ($name in $expanded) {
        if (-not $SceneSpecs.Contains($name)) {
            $valid = (@("all") + @($SceneSpecs.Keys)) -join ", "
            throw "Unknown scene '$name'. Valid values: $valid"
        }
        if (-not $unique.Contains($name)) {
            [void]$unique.Add($name)
        }
    }
    return $unique.ToArray()
}

function Resolve-LightpadBinary {
    param([string]$Requested)
    if (-not [string]::IsNullOrWhiteSpace($Requested)) {
        if (-not (Test-Path -LiteralPath $Requested -PathType Leaf)) {
            throw "Binary not found: $Requested"
        }
        return (Resolve-Path -LiteralPath $Requested).Path
    }
    $release = Join-Path $RepoRoot "target\release\lightpad.exe"
    if (Test-Path -LiteralPath $release -PathType Leaf) {
        return $release
    }
    $debug = Join-Path $RepoRoot "target\debug\lightpad.exe"
    if (Test-Path -LiteralPath $debug -PathType Leaf) {
        return $debug
    }
    throw "No lightpad.exe found under target\release or target\debug. Pass -Binary <path>."
}

$SelectedScenes = Resolve-SelectedScenes -Requested $Scene

if ($ListScenes) {
    foreach ($name in $SceneSpecs.Keys) {
        $spec = $SceneSpecs[$name]
        Write-Output ("{0,-30} {1}x{2,-5} {3}" -f $name, $spec.Width, $spec.Height, $spec.Description)
    }
    return
}

$ResolvedBinary = $null
if (-not [string]::IsNullOrWhiteSpace($Binary) -or -not $DryRun) {
    $ResolvedBinary = Resolve-LightpadBinary -Requested $Binary
} else {
    $candidateRelease = Join-Path $RepoRoot "target\release\lightpad.exe"
    $candidateDebug = Join-Path $RepoRoot "target\debug\lightpad.exe"
    if (Test-Path -LiteralPath $candidateRelease -PathType Leaf) {
        $ResolvedBinary = $candidateRelease
    } elseif (Test-Path -LiteralPath $candidateDebug -PathType Leaf) {
        $ResolvedBinary = $candidateDebug
    } else {
        $ResolvedBinary = "<unbuilt: pass -Binary>"
    }
}

$ResolvedOutDir = [IO.Path]::GetFullPath($OutDir)

if ($DryRun) {
    Write-Output "Binary: $ResolvedBinary"
    Write-Output "OutDir: $ResolvedOutDir"
    Write-Output "WaitMs: $WaitMs"
    Write-Output "Scenes:"
    foreach ($name in $SelectedScenes) {
        $spec = $SceneSpecs[$name]
        $dest = Join-Path $ResolvedOutDir $spec.File
        Write-Output ("  - {0} -> {1} ({2}x{3})" -f $name, $dest, $spec.Width, $spec.Height)
    }
    return
}

# Never launch alongside a pre-existing user Lightpad instance (single-instance handoff mutex).
$existing = @(Get-Process -Name "lightpad" -ErrorAction SilentlyContinue)
if ($existing.Count -gt 0) {
    $pids = ($existing | ForEach-Object { $_.Id }) -join ", "
    throw "Refusing to capture while lightpad.exe is already running (PID: $pids). Close it first so this script never hands off to or touches your session."
}

function Initialize-NativeHelpers {
    if ("LightpadCapture.Native" -as [type]) {
        return
    }
    Add-Type -AssemblyName System.Drawing
    Add-Type -AssemblyName System.Windows.Forms
    Add-Type -AssemblyName UIAutomationClient
    Add-Type -AssemblyName UIAutomationTypes
    Add-Type -TypeDefinition @"
using System;
using System.Runtime.InteropServices;

namespace LightpadCapture {
    [StructLayout(LayoutKind.Sequential)]
    public struct RECT {
        public int Left;
        public int Top;
        public int Right;
        public int Bottom;
    }

    public static class Native {
        public const uint PW_RENDERFULLCONTENT = 0x00000002;
        public const uint SWP_NOZORDER = 0x0004;
        public const uint SWP_SHOWWINDOW = 0x0040;
        public const int SW_RESTORE = 9;
        public static readonly IntPtr DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2 = new IntPtr(-4);

        [DllImport("user32.dll")]
        public static extern bool SetProcessDpiAwarenessContext(IntPtr value);

        [DllImport("user32.dll")]
        public static extern bool GetWindowRect(IntPtr hWnd, out RECT lpRect);

        [DllImport("user32.dll")]
        public static extern bool SetWindowPos(IntPtr hWnd, IntPtr hWndInsertAfter, int X, int Y, int cx, int cy, uint uFlags);

        [DllImport("user32.dll")]
        public static extern bool ShowWindow(IntPtr hWnd, int nCmdShow);

        [DllImport("user32.dll")]
        public static extern bool SetForegroundWindow(IntPtr hWnd);

        [DllImport("user32.dll")]
        public static extern bool PrintWindow(IntPtr hWnd, IntPtr hdcBlt, uint nFlags);

        [DllImport("user32.dll")]
        public static extern bool RedrawWindow(IntPtr hWnd, IntPtr lprcUpdate, IntPtr hrgnUpdate, uint flags);

        [DllImport("user32.dll")]
        public static extern bool PostMessageW(IntPtr hWnd, uint msg, IntPtr wParam, IntPtr lParam);
    }
}
"@ -ErrorAction Stop
    try {
        [void][LightpadCapture.Native]::SetProcessDpiAwarenessContext(
            [LightpadCapture.Native]::DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2
        )
    } catch {
        # Best effort on older Windows versions.
    }
}

function Write-Utf8NoBom {
    param([string]$Path, [string]$Content)
    $parent = Split-Path -Parent $Path
    if ($parent -and -not (Test-Path -LiteralPath $parent)) {
        [void](New-Item -ItemType Directory -Path $parent -Force)
    }
    $enc = New-Object System.Text.UTF8Encoding($false)
    [IO.File]::WriteAllText($Path, $Content, $enc)
}

function Write-Settings {
    param(
        [string]$TempAppData,
        [hashtable]$Overrides
    )
    $settings = [ordered]@{
        theme            = "light"
        wrap             = $false
        zoom             = 100
        line_numbers     = $true
        syntax_highlight = $true
        always_on_top    = $false
        markdown_preview = $false
        indent           = "spaces2"
        format_on_save   = $false
        restore_session  = $false
        live_diagnostics = $false
        update_channel   = "stable"
        window_width     = 1026
        window_height    = 632
        window_maximized = $false
        recent_files     = @()
    }
    foreach ($k in $Overrides.Keys) {
        $settings[$k] = $Overrides[$k]
    }
    $path = Join-Path $TempAppData "Lightpad\settings.json"
    Write-Utf8NoBom -Path $path -Content ($settings | ConvertTo-Json -Depth 4)
}

function Wait-MainWindow {
    param(
        [System.Diagnostics.Process]$Process,
        [int]$TimeoutMs = 15000
    )
    $deadline = [DateTime]::UtcNow.AddMilliseconds($TimeoutMs)
    while ([DateTime]::UtcNow -lt $deadline) {
        if ($Process.HasExited) {
            throw "Lightpad exited prematurely with code $($Process.ExitCode)."
        }
        $Process.Refresh()
        if ($Process.MainWindowHandle -ne [IntPtr]::Zero) {
            return $Process.MainWindowHandle
        }
        Start-Sleep -Milliseconds 100
    }
    throw "Timed out waiting for Lightpad main window (PID $($Process.Id))."
}

function Save-WindowCapture {
    param(
        [IntPtr]$Hwnd,
        [string]$OutPath
    )
    [void][LightpadCapture.Native]::RedrawWindow($Hwnd, [IntPtr]::Zero, [IntPtr]::Zero, 0x0581)
    Start-Sleep -Milliseconds 150
    $rect = New-Object LightpadCapture.RECT
    if (-not [LightpadCapture.Native]::GetWindowRect($Hwnd, [ref]$rect)) {
        throw "GetWindowRect failed for HWND $Hwnd."
    }
    $width = [Math]::Max(1, $rect.Right - $rect.Left)
    $height = [Math]::Max(1, $rect.Bottom - $rect.Top)
    $bmp = New-Object System.Drawing.Bitmap($width, $height, [System.Drawing.Imaging.PixelFormat]::Format32bppArgb)
    $gfx = [System.Drawing.Graphics]::FromImage($bmp)
    try {
        $hdc = $gfx.GetHdc()
        try {
            $ok = [LightpadCapture.Native]::PrintWindow(
                $Hwnd,
                $hdc,
                [LightpadCapture.Native]::PW_RENDERFULLCONTENT
            )
            if (-not $ok) {
                $ok = [LightpadCapture.Native]::PrintWindow($Hwnd, $hdc, 0)
            }
            if (-not $ok) {
                throw "PrintWindow failed for $OutPath."
            }
        } finally {
            $gfx.ReleaseHdc($hdc)
        }
        $bmp.Save($OutPath, [System.Drawing.Imaging.ImageFormat]::Png)
    } finally {
        $gfx.Dispose()
        $bmp.Dispose()
    }
}

function Invoke-MenuCommand {
    param(
        [IntPtr]$Hwnd,
        [string]$TopMenuName,
        [string]$ItemSubstring
    )
    [void][LightpadCapture.Native]::SetForegroundWindow($Hwnd)
    Start-Sleep -Milliseconds 150
    $root = [System.Windows.Automation.AutomationElement]::FromHandle($Hwnd)
    if ($null -eq $root) {
        throw "UI Automation could not attach to HWND $Hwnd."
    }
    $topCond = New-Object System.Windows.Automation.PropertyCondition(
        [System.Windows.Automation.AutomationElement]::NameProperty,
        $TopMenuName
    )
    $topItem = $root.FindFirst([System.Windows.Automation.TreeScope]::Descendants, $topCond)
    if ($null -eq $topItem) {
        throw "Could not find menu item '$TopMenuName'."
    }
    $invoke = $topItem.GetCurrentPattern([System.Windows.Automation.InvokePattern]::Pattern)
    $invoke.Invoke()
    Start-Sleep -Milliseconds 250

    # Win32 popup menus are top-level #32768 windows owned by the process under the desktop root.
    $desktop = [System.Windows.Automation.AutomationElement]::RootElement
    $pidCond = New-Object System.Windows.Automation.PropertyCondition(
        [System.Windows.Automation.AutomationElement]::ProcessIdProperty,
        $root.Current.ProcessId
    )
    $popupClassCond = New-Object System.Windows.Automation.PropertyCondition(
        [System.Windows.Automation.AutomationElement]::ClassNameProperty,
        "#32768"
    )
    $popupCond = New-Object System.Windows.Automation.AndCondition($pidCond, $popupClassCond)
    $menuItemCond = New-Object System.Windows.Automation.PropertyCondition(
        [System.Windows.Automation.AutomationElement]::ControlTypeProperty,
        [System.Windows.Automation.ControlType]::MenuItem
    )
    $popups = $desktop.FindAll([System.Windows.Automation.TreeScope]::Children, $popupCond)
    foreach ($popup in $popups) {
        $items = $popup.FindAll([System.Windows.Automation.TreeScope]::Descendants, $menuItemCond)
        foreach ($el in $items) {
            if ($el.Current.Name -like "*$ItemSubstring*") {
                $itemInvoke = $el.GetCurrentPattern([System.Windows.Automation.InvokePattern]::Pattern)
                $itemInvoke.Invoke()
                return
            }
        }
    }
    [System.Windows.Forms.SendKeys]::SendWait("{ESC}")
    Start-Sleep -Milliseconds 100
    throw "Could not find menu item matching '$ItemSubstring' under '$TopMenuName'."
}

function New-LargeServiceLog {
    param([string]$Path)
    # Generate slightly over 8 MiB (10.38 MiB target) so Lightpad opens in large-file paged mode.
    $sb = New-Object System.Text.StringBuilder(1024 * 64)
    $sw = [IO.File]::CreateText($Path)
    try {
        $totalLines = 190001
        $baseTime = [DateTime]::new(2026, 12, 22, 14, 0, 0)
        for ($i = 0; $i -lt $totalLines; $i++) {
            $ts = $baseTime.AddSeconds($i % 3600).ToString("yyyy-MM-dd HH:mm:ss")
            if ($i -eq ($totalLines - 1)) {
                [void]$sb.AppendLine("$ts WARN  request $i retried after timeout")
            } else {
                $ms = ($i * 7) % 90
                [void]$sb.AppendLine("$ts INFO  request $i handled in $ms ms")
            }
            if ($sb.Length -ge 65536) {
                $sw.Write($sb.ToString())
                [void]$sb.Clear()
            }
        }
        if ($sb.Length -gt 0) {
            $sw.Write($sb.ToString())
        }
    } finally {
        $sw.Dispose()
    }
}

function Start-IsolatedLightpad {
    param(
        [string]$TempAppData,
        [string[]]$Files,
        [int]$Width,
        [int]$Height
    )
    $psi = New-Object System.Diagnostics.ProcessStartInfo
    $psi.FileName = $ResolvedBinary
    $psi.UseShellExecute = $false
    $psi.EnvironmentVariables["APPDATA"] = $TempAppData
    $argParts = foreach ($f in $Files) { '"' + $f.Replace('"', '\"') + '"' }
    $psi.Arguments = ($argParts -join " ")
    $proc = [System.Diagnostics.Process]::Start($psi)
    if ($null -eq $proc) {
        throw "Failed to launch $ResolvedBinary."
    }
    try {
        $hwnd = Wait-MainWindow -Process $proc
        [void][LightpadCapture.Native]::ShowWindow($hwnd, [LightpadCapture.Native]::SW_RESTORE)
        [void][LightpadCapture.Native]::SetWindowPos(
            $hwnd,
            [IntPtr]::Zero,
            40,
            40,
            $Width,
            $Height,
            [LightpadCapture.Native]::SWP_NOZORDER -bor [LightpadCapture.Native]::SWP_SHOWWINDOW
        )
        Start-Sleep -Milliseconds $WaitMs
        return @{ Process = $proc; Hwnd = $hwnd }
    } catch {
        Stop-SpawnedProcess -Process $proc
        throw
    }
}

function Stop-SpawnedProcess {
    param([System.Diagnostics.Process]$Process)
    if ($null -eq $Process) {
        return
    }
    try {
        if (-not $Process.HasExited) {
            [void]$Process.CloseMainWindow()
            if (-not $Process.WaitForExit(1500)) {
                $Process.Kill()
                [void]$Process.WaitForExit(3000)
            }
        }
    } catch {
        # Best effort cleanup for the exact PID this script launched.
    } finally {
        $Process.Dispose()
    }
}

function Capture-Scene {
    param(
        [string]$SceneName,
        [string]$TempRoot
    )
    $spec = $SceneSpecs[$SceneName]
    $sceneDir = Join-Path $TempRoot $SceneName
    $appDataDir = Join-Path $sceneDir "appdata"
    $docsDir = Join-Path $sceneDir "docs"
    [void](New-Item -ItemType Directory -Path (Join-Path $appDataDir "Lightpad") -Force)
    [void](New-Item -ItemType Directory -Path $docsDir -Force)

    $files = @()
    $postAction = $null

    switch ($SceneName) {
        "plain-text-light" {
            $notePath = Join-Path $docsDir "weekend-notes.txt"
            Write-Utf8NoBom -Path $notePath -Content @"
UPDATE shopping list for Sunday

- Sourdough loaf, olive oil, cherry tomatoes
- Ground coffee (medium roast)
- AA batteries for the desk lamp
- Check delivery window before 3:00 PM

Notes from morning walk:
Keep the editor calm and fast for everyday plain text.
Ctrl+Shift+D inserts the local date/time while F5 stays Reload.
"@
            Write-Settings -TempAppData $appDataDir -Overrides @{
                theme         = "light"
                window_width  = $spec.Width
                window_height = $spec.Height
            }
            $files = @($notePath)
        }

        "structured-code-diagnostics" {
            $rsPath = Join-Path $docsDir "metrics.rs"
            $jsonPath = Join-Path $docsDir "config.json"
            Write-Utf8NoBom -Path $rsPath -Content @"
pub fn summarize(values: &[i64]) -> i64 {
    values.iter().copied().sum()
}
"@
            Write-Utf8NoBom -Path $jsonPath -Content @"
{
  "editor": "Lightpad",
  "features": {
    "plainTextDefault": true,
    "liveDiagnostics": true,
    "markdownPreview": "native-rtf",
    "encodings": [
      "UTF-8",
      "UTF-8 BOM",
      "UTF-16 LE",
      "UTF-16 BE",
      "Windows-1252",
      "ISO-8859-1"
    ]
  },
  "limits": {
    "editableMaxMiB": 8,
    "pageSizeKiB": 256,
    "findAllDisplayCap": 2000
  }
}
"@
            Write-Settings -TempAppData $appDataDir -Overrides @{
                theme            = "dark"
                live_diagnostics = $true
                window_width     = $spec.Width
                window_height    = $spec.Height
            }
            $files = @($rsPath, $jsonPath)
        }

        "markdown-preview-dark" {
            $mdPath = Join-Path $docsDir "release-guide.md"
            Write-Utf8NoBom -Path $mdPath -Content @'
# Lightpad Overview

A fast, native Windows editor with **Rich Edit** input and zero web runtime.

## What Improved

- [x] Transactional **Hot Exit** with manifest quarantine
- [x] Split view and **Compare** for open tabs
- [x] **Follow end of file** for large logs
- [ ] Optional **Live Diagnostics** when editing code

> Keep ordinary text inexpensive to work with, and surface structured tools only when needed.

| Shortcut | Action | Scope |
| --- | --- | --- |
| `Ctrl+K V` | Side-by-side preview | Markdown |
| `Ctrl+Shift+D` | Insert date/time | All tabs |
| `Ctrl+D` | Add next cursor | Multi-cursor |

```rust
pub fn count_text_stats(text: &str) -> TextStats {
    document::count_text_stats(text)
}
```
'@
            Write-Settings -TempAppData $appDataDir -Overrides @{
                theme            = "dark"
                markdown_preview = $true
                window_width     = $spec.Width
                window_height    = $spec.Height
            }
            $files = @($mdPath)
        }

        "external-change-banner" {
            $logPath = Join-Path $docsDir "deployment-log.txt"
            $diskText = "[09:15] Build artifact verified: lightpad.exe (release x64)`n[09:18] Checksum recorded in latest.json`n[09:20] Waiting for downstream sync...`n[09:24] Sync finished`n[09:26] External update appended`n"
            $draftText = "[09:15] Build artifact verified: lightpad.exe (release x64)`n[09:18] Checksum recorded in latest.json`n[09:20] Waiting for downstream sync...`n[09:24] Sync finished"
            Write-Utf8NoBom -Path $logPath -Content $diskText
            $draftId = "d-capture-external-1"
            $draftPath = Join-Path $appDataDir "Lightpad\drafts\$draftId.txt"
            Write-Utf8NoBom -Path $draftPath -Content $draftText

            $session = [ordered]@{
                version = 1
                windows = @(
                    [ordered]@{
                        active = 0
                        tabs   = @(
                            [ordered]@{
                                draft_id        = $draftId
                                path            = $logPath
                                canonical       = $logPath
                                label           = "deployment-log.txt"
                                language        = "plain"
                                language_locked = $false
                                format          = [ordered]@{
                                    encoding        = "utf8"
                                    eol             = "lf"
                                    mixed_eol       = $false
                                    no_bom          = $false
                                    altered_on_load = $false
                                }
                                disk_encoding   = "utf8"
                                dirty           = $true
                                caret_start     = $draftText.Length
                                caret_end       = $draftText.Length
                                stamp           = [ordered]@{
                                    len            = 100
                                    modified_secs  = 1700000000
                                    modified_nanos = 0
                                }
                                large_offset    = $null
                                large_pretty    = $false
                                pinned          = $false
                            }
                        )
                    }
                )
            }
            Write-Utf8NoBom -Path (Join-Path $appDataDir "Lightpad\session.json") -Content ($session | ConvertTo-Json -Depth 8)
            Write-Settings -TempAppData $appDataDir -Overrides @{
                theme           = "light"
                restore_session = $true
                window_width    = $spec.Width
                window_height   = $spec.Height
            }
            $files = @()
        }

        "compare-dark" {
            $newPath = Join-Path $docsDir "words_new.rs"
            $oldPath = Join-Path $docsDir "words_old.rs"
            Write-Utf8NoBom -Path $oldPath -Content @'
use std::collections::HashMap;

/// Counts how often each word occurs.
pub fn count_words(text: &str) -> HashMap<String, usize> {
    let mut counts = HashMap::new();
    for word in text.split_whitespace() {
        *counts.entry(word.to_string()).or_insert(0) += 1;
    }
    counts
}

fn main() {
    let text = "one two two";
    println!("{:?}", count_words(text));
}
'@
            Write-Utf8NoBom -Path $newPath -Content @'
use std::collections::HashMap;

pub fn count_words(text: &str) -> HashMap<String, usize> {
    let mut counts = HashMap::new();
    for word in text.split_whitespace() {
        *counts.entry(word.to_lowercase()).or_insert(0) += 1;
    }
    counts.retain(|_, n| *n > 1);
    counts
}

fn main() {
    let text = "one two two";
    println!("{:?}", count_words(text));
}
'@
            Write-Settings -TempAppData $appDataDir -Overrides @{
                theme         = "dark"
                window_width  = $spec.Width
                window_height = $spec.Height
            }
            $files = @($newPath, $oldPath)
            $postAction = {
                param($hwnd)
                Invoke-MenuCommand -Hwnd $hwnd -TopMenuName "View" -ItemSubstring "Compare two tabs"
                Start-Sleep -Milliseconds 500
            }
        }

        "follow-end-of-file" {
            $logPath = Join-Path $docsDir "service.log"
            New-LargeServiceLog -Path $logPath
            Write-Settings -TempAppData $appDataDir -Overrides @{
                theme         = "dark"
                window_width  = $spec.Width
                window_height = $spec.Height
            }
            $files = @($logPath)
            $postAction = {
                param($hwnd)
                Invoke-MenuCommand -Hwnd $hwnd -TopMenuName "View" -ItemSubstring "Follow end of file"
                Start-Sleep -Milliseconds 500
            }
        }
    }

    $sessionObj = $null
    try {
        $sessionObj = Start-IsolatedLightpad -TempAppData $appDataDir -Files $files -Width $spec.Width -Height $spec.Height
        if ($null -ne $postAction) {
            & $postAction $sessionObj.Hwnd
        }
        $outPath = Join-Path $ResolvedOutDir $spec.File
        Save-WindowCapture -Hwnd $sessionObj.Hwnd -OutPath $outPath
        Write-Output "Captured $SceneName -> $outPath"
    } finally {
        if ($null -ne $sessionObj) {
            Stop-SpawnedProcess -Process $sessionObj.Process
        }
    }
}

Initialize-NativeHelpers
if (-not (Test-Path -LiteralPath $ResolvedOutDir)) {
    [void](New-Item -ItemType Directory -Path $ResolvedOutDir -Force)
}

$TempRoot = Join-Path ([IO.Path]::GetTempPath()) ("lightpad-capture-work-" + [Guid]::NewGuid().ToString("N"))
[void](New-Item -ItemType Directory -Path $TempRoot -Force)
try {
    foreach ($name in $SelectedScenes) {
        Capture-Scene -SceneName $name -TempRoot $TempRoot
    }
} finally {
    if (Test-Path -LiteralPath $TempRoot) {
        Remove-Item -LiteralPath $TempRoot -Recurse -Force -ErrorAction SilentlyContinue
    }
}
