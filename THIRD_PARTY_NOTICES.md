# Third-Party Notices

PadDesk incorporates or depends on the following third-party open-source software components. Each component remains subject to its own copyright and license terms.

---

## 1. Bundled Third-Party Binary Component

### Virtual Display Driver (`MttVDD` 26.12.3.103, x64 Driver-Only)

- **Upstream Repository**: https://github.com/VirtualDrivers/Virtual-Display-Driver
- **Included Files**: `drivers/vdd/MttVDD.inf`, `drivers/vdd/MttVDD.dll`, `drivers/vdd/MttVDD.cat` (unmodified, signed by SignPath Foundation for open-source distribution; embedded in `PadDesk-Host.exe` and included in the Windows portable package)
- **License**: MIT License

```text
MIT License

Copyright (c) 2024 Virtual Display

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.
```

---

## 2. MPL-2.0 Covered Open-Source Components

The following unmodified open-source libraries are licensed under the **Mozilla Public License 2.0 (MPL-2.0)**. In accordance with MPL-2.0, their source code is publicly available from their respective upstream repositories (license text: https://mozilla.org/MPL/2.0/):

| Component | Version | License | Upstream Source |
| --- | --- | --- | --- |
| `uniffi` / `uniffi_core` / `uniffi_macros` / `uniffi_meta` / `uniffi_pipeline` / `uniffi_internal_macros` | 0.31.2 | MPL-2.0 | https://github.com/mozilla/uniffi-rs |
| `cssparser` / `cssparser-macros` | 0.38.0 / 0.7.1 | MPL-2.0 | https://github.com/servo/rust-cssparser |
| `selectors` | 0.41.0 | MPL-2.0 | https://github.com/servo/stylo |
| `dtoa-short` | 0.3.5 | MPL-2.0 | https://github.com/upsuper/dtoa-short |
| `option-ext` | 0.2.0 | MPL-2.0 | https://github.com/soc/option-ext |

---

## 3. Core Open-Source Dependencies

### Rust Workspace Dependencies

| Component | Version | License | Upstream Repository |
| --- | --- | --- | --- |
| `tauri` / `tauri-build` | 2.13.1 / 2.8.1 | Apache-2.0 OR MIT | https://github.com/tauri-apps/tauri |
| `tauri-plugin-single-instance` | 2.5.5 | Apache-2.0 OR MIT | https://github.com/tauri-apps/plugins-workspace |
| `tokio` | 1.55.1 | MIT | https://github.com/tokio-rs/tokio |
| `quinn` | 0.11.12 | MIT OR Apache-2.0 | https://github.com/quinn-rs/quinn |
| `rustls` | 0.23.49 | Apache-2.0 OR ISC OR MIT | https://github.com/rustls/rustls |
| `ring` | 0.17.14 | Apache-2.0 AND ISC | https://github.com/briansmith/ring |
| `rcgen` | 0.14.12 | MIT OR Apache-2.0 | https://github.com/rustls/rcgen |
| `nusb` | 0.2.11 | Apache-2.0 OR MIT | https://github.com/kevinmehall/nusb |
| `reed-solomon-simd` | 3.1.0 | MIT AND BSD-3-Clause | https://github.com/AndersTrier/reed-solomon-simd |
| `mdns-sd` | 0.18.2 | Apache-2.0 OR MIT | https://github.com/keepsimple1/mdns-sd |
| `windows` / `windows-core` | 0.62.2 | MIT OR Apache-2.0 | https://github.com/microsoft/windows-rs |
| `winit` | 0.30.13 | Apache-2.0 | https://github.com/rust-windowing/winit |
| `lz4_flex` | 0.11.7 | MIT | https://github.com/pseitz/lz4_flex |
| `xxhash-rust` | 0.8.21 | BSL-1.0 (Boost Software License 1.0) | https://github.com/DoumanAsh/xxhash-rust |
| `serde` / `serde_json` | 1.0.230 / 1.0.158 | MIT OR Apache-2.0 | https://github.com/serde-rs/serde |
| `postcard` | 1.2.0 | MIT OR Apache-2.0 | https://github.com/jamesmunns/postcard |
| `clap` | 4.6.10 | MIT OR Apache-2.0 | https://github.com/clap-rs/clap |
| `roxmltree` | 0.20.0 | MIT OR Apache-2.0 | https://github.com/RazrFalcon/roxmltree |
| `rsa` | 0.9.10 | MIT OR Apache-2.0 | https://github.com/RustCrypto/RSA |

All remaining transitive Rust crates are licensed under permissive open-source licenses (`MIT`, `Apache-2.0`, `BSD-2-Clause`, `BSD-3-Clause`, `ISC`, `Zlib`, `0BSD`, `Unicode-3.0`, `CC0-1.0`, `Unlicense`). Dual/tri-licensed crates such as `r-efi` (`MIT OR Apache-2.0 OR LGPL-2.1-or-later`) are used under `MIT` / `Apache-2.0`.

### Windows Host UI Frontend Dependencies (`apps/host-ui`)

| Component | License | Upstream Repository |
| --- | --- | --- |
| `@tauri-apps/api` | Apache-2.0 OR MIT | https://github.com/tauri-apps/tauri |
| `qrcode` | MIT | https://github.com/soldair/node-qrcode |
| `vite` / `typescript` (build-time) | MIT / Apache-2.0 | https://github.com/vitejs/vite |

### Android Client Dependencies (`apps/android`)

| Component | Version | License | Upstream Repository |
| --- | --- | --- | --- |
| AndroidX Jetpack Compose / Activity / Core / Lifecycle | Compose BOM 2025.10.01 | Apache-2.0 | https://android.googlesource.com/platform/frameworks/support |
| AndroidX CameraX (`camera-core`, `camera-camera2`, `camera-lifecycle`, `camera-view`) | 1.4.2 | Apache-2.0 | https://android.googlesource.com/platform/frameworks/support |
| ZXing Core (`com.google.zxing:core`) | 3.5.3 | Apache-2.0 | https://github.com/zxing/zxing |
| Kotlin & `kotlinx-coroutines-android` | 2.2.21 / 1.10.2 | Apache-2.0 | https://github.com/Kotlin/kotlinx.coroutines |
| Java Native Access (`net.java.dev.jna:jna`) | 5.19.1 | Apache-2.0 OR LGPL-2.1 (used under Apache-2.0) | https://github.com/java-native-access/jna |

---

## 4. Trademarks

Windows is a registered trademark of Microsoft Corporation. Android is a trademark of Google LLC. Xiaomi and Xiaomi Pad are trademarks of Xiaomi Inc. All other product names and trademarks referenced in documentation (such as spacedesk, SuperDisplay, Sunshine, and Moonlight) are the property of their respective owners and are used solely for identification and compatibility comparison.
