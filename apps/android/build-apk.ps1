param(
    [switch]$Fast,
    [switch]$SkipRust,
    [switch]$Offline
)

$ErrorActionPreference = 'Stop'
$repoRoot = Split-Path (Split-Path $PSScriptRoot -Parent) -Parent
if (-not $env:ANDROID_HOME) {
    $env:ANDROID_HOME = if ($env:ANDROID_SDK_ROOT) {
        $env:ANDROID_SDK_ROOT
    } else {
        Join-Path $env:LOCALAPPDATA 'Android/Sdk'
    }
}
if (-not $env:ANDROID_NDK_HOME) {
    $env:ANDROID_NDK_HOME = Join-Path $env:ANDROID_HOME 'ndk/30.0.16248370'
}

Push-Location $repoRoot
try {
    $library = 'apps/android/app/src/main/jniLibs/arm64-v8a/libpad_desk_client.so'
    if ($SkipRust) {
        if (-not (Test-Path -LiteralPath $library)) {
            throw "Native library not found at $library. Run once without -SkipRust first."
        }
        Write-Output "Skipping Rust cross-compilation (-SkipRust); reusing existing $library."
    } else {
        cargo ndk -t arm64-v8a --platform 31 -o apps/android/app/src/main/jniLibs build --locked --release -p paddesk-client-ffi
        if ($LASTEXITCODE -ne 0) { throw "cargo ndk failed ($LASTEXITCODE)." }

        $objdump = Join-Path $env:ANDROID_NDK_HOME 'toolchains/llvm/prebuilt/windows-x86_64/bin/llvm-objdump.exe'
        $headers = & $objdump -p $library
        if ($LASTEXITCODE -ne 0) { throw "llvm-objdump failed ($LASTEXITCODE)." }
        $segments = @($headers | Where-Object { $_ -match '^\s*LOAD\s' })
        $segments | Write-Output
        if ($segments.Count -eq 0) { throw 'No ELF LOAD segments found.' }
        foreach ($segment in $segments) {
            if ($segment -notmatch 'align\s+2\*\*(\d+)' -or [int]$Matches[1] -lt 14) {
                throw "ELF LOAD alignment is below 16 KiB. $segment"
            }
        }
    }

    $bindings = 'crates/paddesk-client-ffi/generated/kotlin/com/paddesk/client/ffi/pad_desk_client.kt'
    $bindingsDest = 'apps/android/app/src/main/java/com/paddesk/client/ffi/pad_desk_client.kt'
    $needsCopy = -not (Test-Path -LiteralPath $bindingsDest)
    if (-not $needsCopy) {
        $srcHash = (Get-FileHash -LiteralPath $bindings -Algorithm SHA256).Hash
        $dstHash = (Get-FileHash -LiteralPath $bindingsDest -Algorithm SHA256).Hash
        $needsCopy = ($srcHash -ne $dstHash)
    }
    if ($needsCopy) {
        Copy-Item -LiteralPath $bindings -Destination $bindingsDest
    } else {
        Write-Output 'Kotlin FFI bindings unchanged; skipped overwrite.'
    }

    Set-Location $PSScriptRoot
    $gradleArgs = @('assembleRelease')
    if ($Fast) {
        $gradleArgs += @('-x', 'lintVitalRelease', '-x', 'lintVitalAnalyzeRelease')
    }
    if ($Offline) {
        $gradleArgs += '--offline'
    }
    & .\gradlew.bat @gradleArgs
    if ($LASTEXITCODE -ne 0) { throw "assembleRelease failed ($LASTEXITCODE)." }

    $apk = Get-Item 'app/build/outputs/apk/release/app-release.apk'
    $zipalign = Join-Path $env:ANDROID_HOME 'build-tools/36.0.0/zipalign.exe'
    & $zipalign -c -P 16 4 $apk.FullName
    if ($LASTEXITCODE -ne 0) { throw "APK 16 KiB alignment check failed ($LASTEXITCODE)." }
    Write-Output 'Verified 16 KiB ELF LOAD and APK native library ZIP alignment.'
    Write-Output ('APK {0} ({1} bytes)' -f $apk.FullName, $apk.Length)
} finally {
    Pop-Location
}
