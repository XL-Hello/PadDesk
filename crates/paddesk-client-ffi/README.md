# PadDesk Android 客户端绑定

## 构建与生成

在仓库根目录运行以下 PowerShell 命令。绑定生成器读取 ARM64 发布库中的元数据，并使用 `Cargo.lock` 锁定的 UniFFI 版本。

```powershell
$env:ANDROID_HOME = 'C:\Users\16416\AppData\Local\Android\Sdk'
$env:ANDROID_NDK_HOME = Join-Path $env:ANDROID_HOME 'ndk/30.0.16248370'
cargo ndk -t arm64-v8a --platform 31 build --release -p paddesk-client-ffi

$library = 'target/aarch64-linux-android/release/libpad_desk_client.so'
cargo run --locked -p paddesk-client-ffi --features bindgen --bin uniffi-bindgen -- generate $library --language kotlin --config crates/paddesk-client-ffi/uniffi.toml --out-dir crates/paddesk-client-ffi/generated/kotlin --no-format
$bindings = Join-Path (Get-Location) 'crates/paddesk-client-ffi/generated/kotlin/com/paddesk/client/ffi/pad_desk_client.kt'
$source = [IO.File]::ReadAllText($bindings)
$source = [regex]::Replace($source, '(?m)[ \t]+(?=\r?$)', '').TrimEnd() + "`n"
[IO.File]::WriteAllText($bindings, $source)
& "$env:ANDROID_NDK_HOME/toolchains/llvm/prebuilt/windows-x86_64/bin/llvm-objdump.exe" -p $library
```

检查 `libpad_desk_client.so` 的每个 `LOAD` 段均显示 `align 2**14` 或更高。将 `generated/kotlin` 加入 Android 模块的 Kotlin 源目录，并将共享库放入 `src/main/jniLibs/arm64-v8a/`。绑定包名为 `com.paddesk.client.ffi`。Android 构建依赖 `net.java.dev.jna:jna:5.19.1@aar` 和 `androidx.annotation:annotation:1.9.1`，并使用 `compileSdk >= 34`。建议将生成的 Kotlin 文件与同一次构建的共享库一起更新。

## Kotlin 调用约定

- `PadDeskClient` 接收应用私有的可写状态目录。将 `discoverHosts`、`connectLan`、`listenUsbAbstract` 与 `disconnect` 放在后台线程执行。USB 等待期间可从另一线程调用 `cancelUsbListen()`。待监听返回 `FfiException.UsbListenCanceled` 后可开始下一次等待。
- 在单个解码喂帧线程调用 `nextVideoFrame(timeoutMs)`。超时返回 `null`，会话关闭后抛出 `FfiException.SessionClosed`。视频帧为完整 Annex-B 字节数组，解码配置以 `negotiatedDisplay()` 为准。
- 调用 `cursorSnapshot(lastShapeId)` 时传入最近成功安装的光标图像 ID。没有安装过图像时可传 `0uL`。快照的图像字段为空时可继续使用已安装的图像处理光标位置更新。
- 触点动作使用协议值 `0`（按下）、`1`（更新）、`2`（抬起）、`3`（取消）。`reportDecodeMetrics` 接收微秒值，`presentUs = 0u` 表示本次没有上屏时间样本。
- 结束会话时先调用 `disconnect(reclaimNow)` 通知主机释放策略，再通过生成对象的 `close()` 释放 Kotlin 侧持有的原生资源。
