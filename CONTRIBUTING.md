# 贡献指南

先谢一句。这项目不大，但摄像头管线这块坑不少，下面这些能帮你少走弯路。

## 动手之前

读一遍 [AGENTS.md](AGENTS.md)。里面写了架构、已验证的技术坑和测试方法，尤其是 `GetStreamIDs` 那条和 WinUI 3 布局那几条，改错了很难从症状反推。

`cam-probe` 和 `dmft-harness` 是诊断工具，不是产品代码。改它们之前先想清楚会不会影响回归测试。

## 环境

需要 Rust 工具链和 Windows SDK。提交前跑一遍：

```powershell
cargo check --workspace
cargo test -p definerc-core
cargo test -p definerc
```

`definerc-core` 的配置单测用的是纯函数 `parse(&str)`，不要改成直接读 `%ProgramData%`，否则会被本机设置污染。

## 改 DMFT 要注意

DMFT DLL 会被相机进程加载，改完之后要同步到四个地方，漏一个就会出现「代码改了但没生效」：

- `target/release/definerc_dmft.dll`
- `dist/dmft/`
- `dist/DefinerC-win-x64/dist/dmft/`
- 已安装的 `%ProgramData%\DefinerC\`

同步完对比 sha256，再看 `dmft.log` 的时间戳确认相机实际加载的是新版本。

CLSID `{20195221-D3E8-4105-9AAB-877ABFEF000E}` 和 ping 魔数前缀 `0x5045_0000` 不要动，安装脚本靠它们校验 DLL 身份。

## 几条硬规矩

- 不要在 UI 线程 `join` 预览线程或调 `MFShutdown`，退出时会卡住。
- UI 回调里不能再 `app.borrow_mut()`，`with(app, later, …)` 已经持有可变借用，在 `extern "system"` 上 panic 会直接 abort。
- Win32 回调（`Shell_NotifyIconW`、`DestroyWindow`）会同步重入 `window_proc`，全程用 `try_borrow`。
- 脚本文件保持纯 ASCII。Windows PowerShell 5.1 读无 BOM 的 UTF-8 中文会乱码。
- 不要弹窗、不要抢焦点、不要自动弹主窗口。报错写后台日志。

## 提交

Windows 下用 PowerShell 跑 `git`，GPG 签名能正常工作。不要用 `--no-verify`，也不要关掉签名校验。

安装和卸载脚本会写 HKLM 并重启相机 Frame Server，测的时候留意有没有程序正在用摄像头。

## 提 issue

带上这几样会快很多：

- Windows 版本和构建号。
- `%ProgramData%\DefinerC\dmft.log` 的相关片段。
- 摄像头型号，以及 `dmft-status.ps1` 的输出。
- 复现步骤。

用 `.github/ISSUE_TEMPLATE/` 里的模板就行。
