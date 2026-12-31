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
    cargo ndk -t arm64-v8a --platform 31 -o apps/android/app/src/main/jniLibs build --locked --release -p paddesk-client-ffi
    if ($LASTEXITCODE -ne 0) { throw "cargo ndk failed ($LASTEXITCODE)." }

    $library = 'apps/android/app/src/main/jniLibs/arm64-v8a/libpad_desk_client.so'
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

    $bindings = 'crates/paddesk-client-ffi/generated/kotlin/com/paddesk/client/ffi/pad_desk_client.kt'
    Copy-Item -LiteralPath $bindings -Destination 'apps/android/app/src/main/java/com/paddesk/client/ffi/pad_desk_client.kt'
    Set-Location $PSScriptRoot
    & .\gradlew.bat assembleRelease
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
