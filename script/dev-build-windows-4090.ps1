# dev-build-windows-4090.ps1 -- re-apply the mirror-local Windows build patches (issues 059/039).
# ASCII-ONLY on purpose: Windows PowerShell 5.1 reads a BOM-less UTF-8 script as ANSI/cp1252,
# where an em-dash's trailing byte (0x94) decodes to U+201D -- and PowerShell accepts curly
# quotes as string delimiters, so every em-dash inside a string truncates it mid-string and
# explodes the parse (2026-12-07, job 2d295c4f). Keep this file ASCII-only.
# Idempotent: run after any fresh clone or cargo-checkout reset, before `cargo build`.
# Quirk 2 writes the clang-cl [env] block into .cargo/config.toml (never committed: cargo's
# [env] is global-only and would hijack macOS/Linux cc selection).
# Quirk 3 patches jsep.h's `class PeerContext;` to `struct` in the cargo checkout (wiped on
# re-checkout; NOT fixed upstream at rev 0a1c519 or main as of 2026-12-03 -- see
# .docs/039_windows_build_recipe_4090.md).
param(
    [string]$RepoRoot = (Get-Location).Path
)

$ErrorActionPreference = "Stop"

if (-not (Test-Path (Join-Path $RepoRoot "Cargo.toml"))) {
    Write-Error "run from the zed repo root (or pass -RepoRoot)"
}

# ---------- quirk 2: clang-cl via [env] ----------
$clangCl = "C:\Program Files\LLVM\bin\clang-cl.exe"
if (-not (Test-Path $clangCl)) {
    Write-Warning "clang-cl not found at $clangCl -- install LLVM or fix the path"
}

$configPath = Join-Path $RepoRoot ".cargo\config.toml"
$config = if (Test-Path $configPath) { Get-Content $configPath -Raw } else { "" }
# The committed repo config may already carry an [env] table (e.g. MACOSX_DEPLOYMENT_TARGET);
# TOML forbids a second header, so keys must be spliced into the existing table, never appended
# as a new block (2026-12-07 job eb31c9e7: the appended duplicate [env] broke cargo config parse).
$envHeaderCount = ([regex]::Matches($config, "(?m)^\[env\]\s*$")).Count
if ($config -match "(?m)^\s*CC\s*=\s*.*clang-cl") {
    if ($envHeaderCount -gt 1) {
        # self-repair a file this script (pre-fix) appended a second [env] header to: drop every
        # extra bare [env] header -- its keys fall under the first table, which is valid TOML
        $seen = 0
        $kept = foreach ($line in ($config -split "\r?\n")) {
            if ($line -match "^\[env\]\s*$") {
                $seen++
                if ($seen -gt 1) { continue }
            }
            $line
        }
        Set-Content -Path $configPath -Value (($kept -join "`r`n") + "`r`n") -NoNewline -Encoding utf8
        Write-Host "deduped $($seen - 1) extra [env] header(s) in $configPath (keys kept under the first table)"
    } else {
        Write-Host "[env] clang-cl block already present"
    }
} elseif ($envHeaderCount -gt 0) {
    $lines = @($config -split "\r?\n")
    $ix = 0
    for ($i = 0; $i -lt $lines.Count; $i++) { if ($lines[$i] -match "^\[env\]\s*$") { $ix = $i; break } }
    $envKeys = @(
        "CC = `"C:\\Program Files\\LLVM\\bin\\clang-cl.exe`"",
        "CXX = `"C:\\Program Files\\LLVM\\bin\\clang-cl.exe`""
    )
    $out = @($lines[0..$ix]) + $envKeys
    if ($ix + 1 -lt $lines.Count) { $out += @($lines[($ix + 1)..($lines.Count - 1)]) }
    Set-Content -Path $configPath -Value (($out -join "`r`n") + "`r`n") -NoNewline -Encoding utf8
    Write-Host "added clang-cl CC/CXX into the existing [env] table in $configPath (file is now mirror-local dirty -- expected)"
} else {
    $block = @"

# 4090-local (script/dev-build-windows-4090.ps1): cc-rs must pick clang-cl for the
# webrtc-sys C++ bridge; MSVC cl chokes on cxxbridge output (C2146). NEVER commit:
# cargo [env] is global-only and would hijack macOS/Linux cc selection.
[env]
CC = "C:\\Program Files\\LLVM\\bin\\clang-cl.exe"
CXX = "C:\\Program Files\\LLVM\\bin\\clang-cl.exe"
"@
    $config = $config.TrimEnd() + "`n" + $block + "`n"
    Set-Content -Path $configPath -Value $config -NoNewline -Encoding utf8
    Write-Host "wrote clang-cl [env] block to $configPath (file is now mirror-local dirty -- expected; see rig sync residue)"
}

# ---------- quirk 3: jsep.h class-key, inside the cargo checkout ----------
# The checkout lives under %USERPROFILE%\.cargo\git\checkouts\livekit-rust-sdks-<hash>\<rev>\.
$checkoutRoot = Join-Path $env:USERPROFILE ".cargo\git\checkouts"
$jsepFiles = if (Test-Path $checkoutRoot) {
    Get-ChildItem $checkoutRoot -Directory -Filter "livekit-rust-sdks-*" |
        Get-ChildItem -Directory |
        ForEach-Object { Join-Path $_.FullName "webrtc-sys\include\livekit\jsep.h" } |
        Where-Object { Test-Path $_ }
} else { @() }

if (-not $jsepFiles) {
    Write-Warning "no livekit-rust-sdks cargo checkout found -- run the build once (cargo fetches it), then re-run this script"
} else {
    foreach ($jsep in $jsepFiles) {
        $text = Get-Content $jsep -Raw
        if ($text -match "(?m)^struct PeerContext;") {
            Write-Host "jsep.h already patched: $jsep"
        } elseif ($text -match "(?m)^class PeerContext;") {
            $text = $text -replace "(?m)^class PeerContext;", "struct PeerContext;"
            Set-Content -Path $jsep -Value $text -NoNewline -Encoding utf8
            Write-Host "patched class->struct PeerContext in $jsep"
        } else {
            Write-Host "jsep.h shape changed upstream (no PeerContext forward decl found): $jsep -- re-verify against .docs/039"
        }
    }
}

Write-Host "`nbuild with: cd E:\git\zed ; cargo build --release --package zed --bin zed (toolchain resolves from CWD, never --manifest-path)"
