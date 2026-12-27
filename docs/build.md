# ソースからのビルド / Building from source

Rust 1.100.1（`rust-toolchain.toml` で指定）を使います。 / Uses Rust 1.100.1, as set in `rust-toolchain.toml`.

macOS（Apple シリコン、Xcode Command Line Tools）：

```bash
CARGO_TARGET_DIR="$PWD/target" MOMIJI_BUILD_PROFILE=release bash scripts/build-macos.sh "$PWD/target/Momiji Editor.app"
```

Windows（x86_64、Visual Studio の C++ ビルドツール / Visual Studio C++ build tools）：

```powershell
$env:CARGO_TARGET_DIR = "$PWD\target"
powershell -ExecutionPolicy Bypass -File scripts\build-windows.ps1
```

試験 / Tests：

```bash
cargo test --locked --workspace
```

全体で 20 分以上かかることがあります。10 分ほど進まないように見える試験が 1 つあります。
The whole run can take more than 20 minutes; one test alone can take about 10.

`gui-test` は試験だけの機能です。配布するビルドでは使わないでください。 / The `gui-test` feature is for tests only. Do not use it in a build that you distribute.
