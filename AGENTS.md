# AGENTS.md — DefinerC 开发交接文档

面向参与 DefinerC 开发、维护与二次分发的人员（包括 AI 编码 Agent）。本文件随公开仓库发布，仅记录架构、工程约定、可复现的操作与已验证的技术坑。

## 1. 项目简介

DefinerC 是 Windows 摄像头防偷拍工具。它通过 **Device MFT（DMFT）** 插入 Windows 摄像头管线（Frame Server / DTM 加载），因此任意程序打开摄像头时都会先看到黑屏，随后才放行画面：

- 黑屏延迟：0–10 秒固定，或开启区间随机后在最低值与最高值之间为每次开摄像头抽一次。
- 高斯模糊：0–100% 可配置（黑屏结束后叠加）。
- 最大 FPS：通过重复上一帧定格实现。
- 主程序：WinUI 3（`naui 0.21`）托盘程序，提供摄像头状态、实时预览、参数滑块、安装/卸载保护、开机自启与状态指示器（HUD）。
- 状态管道：`\\.\pipe\DefinerCCameraState`，上报/聚合相机状态：`BLACKOUT(1) > LIVE(2) > IDLE(0)`。
- 共享配置：`%ProgramData%\DefinerC\settings.json`，形如 `{"version":1,"delay_ms":5000,"delay_random":false,"delay_min_ms":2000,"delay_max_ms":8000,"blur_pct":0,"max_fps":0,"downscale":0}`；DMFT 每 500ms 重读配置并检查 `dmft.off` 暂停开关。旧文件缺少 `delay_random` / `delay_min_ms` / `delay_max_ms` 时视为固定 `delay_ms`。
- 后台日志：`%TEMP%\DefinerC-ui.log`、`DefinerC-startup.log`、`DefinerC-script.log`、`DefinerC-preview.log`、`DefinerC-update.log`、`%ProgramData%\DefinerC\dmft.log`。

## 2. 架构

```
应用程序 ──► Frame Server / DTM ──► DefinerC DMFT (definerc_dmft.dll) ──► 摄像头驱动
                                          │  读取 settings.json / dmft.off
                                          │  通过命名管道上报相机状态
                                          ▼
                        DefinerC.exe (WinUI 3 托盘 + HUD + 预览)
                              │  安装/卸载脚本、开机自启、更新检查
                              ▼
                 静态发布源 (install.ps1 + manifest.json + 版本化 zip)
```

主程序可执行文件与 Windows App SDK 运行库一起分发，支持便携部署；保护组件是独立 DLL，由安装脚本复制到 `%ProgramData%\DefinerC` 并注册为 COM 类，插入到每个可用摄像头的 `CameraDeviceMftCLSIDChain`。这样即使移动或删除程序目录，保护仍然生效。

## 3. 目录结构

```
Cargo.toml                  workspace: definerc / definerc-core / definerc-dmft /
                            cam-probe / dmft-harness
.cargo/config.toml          target-dir = "target"
crates/definerc-core        config/blur/black/log/report/sys（共享核心与单测）
crates/definerc-dmft        DMFT COM 实现（transform.rs 状态机、pin.rs、lib.rs）
crates/definerc             WinUI 3 托盘主程序（main.rs、preview.rs、tray.rs、hud.rs、
                            pipe.rs、status.rs、autostart.rs、build.rs、winui_extra.rs、
                            alerts.rs、protection.rs、updater.rs、assets/tray.ico）
crates/cam-probe / dmft-harness   诊断与回归工具
scripts/dmft-install.ps1 / dmft-uninstall.ps1 / dmft-status.ps1 / *.cmd
scripts/install.ps1         最终用户一键安装脚本
scripts/dev/make-package.ps1 / make-release.ps1 / make-icons.py
dist/                       构建产物（已 gitignore）
```

`.gitignore` 排除：`/target/ /.deps/ /.ref/ /.scratch/ /.workbuddy-ai/ /dist/ /logs/ /.wrangler/ *.pdb`。

## 4. 构建与命令

```powershell
cargo check --workspace
cargo test -p definerc-core
cargo test -p definerc
cargo build --release -p definerc -p definerc-dmft

# 打包可移植目录与 zip（需要先复制 DMFT DLL）
cp target/release/definerc_dmft.dll dist/dmft/definerc_dmft.dll
powershell -NoProfile -ExecutionPolicy Bypass -File scripts\dev\make-package.ps1 -Profile release

# 生成发布托管目录（install.ps1 + manifest.json + 版本化 zip + _headers）
powershell -NoProfile -ExecutionPolicy Bypass -File scripts\dev\make-release.ps1

# 安装 / 卸载 / 查看保护状态（安装与卸载脚本会自动弹 UAC 提权）
powershell -ExecutionPolicy Bypass -File scripts\dmft-install.ps1 -Force
powershell -ExecutionPolicy Bypass -File scripts\dmft-uninstall.ps1
powershell -ExecutionPolicy Bypass -File scripts\dmft-status.ps1
```

产物：`target\release\DefinerC.exe`、`target\release\definerc_dmft.dll`、`dist\DefinerC-win-x64\`、`dist\DefinerC-win-x64.zip`。便携包布局为：

```
DefinerC.exe + Windows App SDK 运行库
scripts\dmft-install.ps1, dmft-uninstall.ps1
dist\dmft\definerc_dmft.dll
```

主程序 `status::home()` 会从 exe 所在目录向上查找 `scripts\dmft-install.ps1`，因此保持此布局即可从任意目录运行。

安装后若 Frame Server 仍加载旧 DLL，需要 `Restart-Service FrameServer -Force`（管理员）或等相机相关进程重启；通常停掉后首次打开摄像头会自动拉起。`dmft-install.ps1 -NoRestart` 可跳过服务重启。

## 5. 安装与发布体系

- `scripts/install.ps1`：默认把程序安装到 `C:\DefinerC`（`-InstallDir` 可改），支持本地 zip（`-ZipPath`）或远程 `manifest.json` + 版本化 zip；下载后校验 SHA256，用系统自带 `tar.exe` 解压（缺失时回退 `Expand-Archive`），提权运行 `DefinerC.exe --install-protection`（纯 Win32，不再拉起第二个 PowerShell），再启动托盘程序。重复运行即更新。支持 `-DryRun`、`-NoInstallProtection`、`-NoRestartFrameServer`、`-NoLaunch`。
- `scripts/dev/make-release.ps1`：构建并生成 `dist\release\`，包含烘焙了 `-BaseUrl` 的 `install.ps1`、`manifest.json`（版本、build 号、zipUrl、sha256、dmftSha256、size、partDir、partCount、partBaseUrl）、`packages\DefinerC-<version>.zip`、`packages\<version>\parts\00.bin...`（每片 3 MiB）与 `_headers`（manifest 为 `application/json; charset=utf-8`、install 为 `text/plain; charset=utf-8`，两者 `no-store`；packages 和分片用 `immutable`）。完整 zip 保留给旧客户端与 `-ZipPath`；分片供 0.1.10 起的安装脚本和内置更新并发下载（最多 6 条连接，单片重试，合并后校验整包 SHA256）。`-PartsBaseUrl` 可传多个镜像地址，用 `|` 分隔，写入 `manifest.json` 的 `partBaseUrl`；下载器按顺序尝试，再回退到 `BaseUrl/partDir` 和完整 zip。当前 `partBaseUrl` 指向 R2 自定义域名 `https://r2.definerc.baicaizhale.cn/packages/<version>/parts`，R2 桶名 `definerc-mirror`，更新域名 `update.definerc.baicaizhale.cn` 也由同一桶提供；`-ZipBaseUrl` 可把完整 zip 指向别处；`-Upload` 配合 `-Target r2` 使用 wrangler 上传，Pages 和 Workers 静态资源仍作为可选目标。
- 默认更新源为 `https://update.definerc.baicaizhale.cn`，该域名现由 Cloudflare R2 桶 `definerc-mirror` 提供（含 `install.ps1`、`manifest.json`、完整 zip 和分片），一行命令不变；`make-release.ps1` 的默认 `-Target` 已改为 `r2`，`-BaseUrl` 可覆盖。
- 托管要点：R2 自定义域需要 DNS CNAME 指向 `public.r2.dev` 且 `proxied=true`，再从 Pages 项目解绑同名域名；证书签发前 `ssl_status` 为 `pending`，区域 `automatic_https_rewrites=on` 会把 HTTP 验证 301 到 HTTPS 导致卡住，需临时关掉、签完恢复。实测同一链路 Pages 上 14 KB 的 `install.ps1` 要 14.5 秒、`manifest.json` 超时，迁到 R2 后分别约 1 秒，21.6 MB 完整 zip 5–8 秒。
- 认证：长期自动化部署使用带最小权限的 Cloudflare API Token（可设 `No expiration`），通过 `CLOUDFLARE_API_TOKEN` 和 `CLOUDFLARE_ACCOUNT_ID` 环境变量提供给 wrangler；浏览器 OAuth 登录会过期，不适合无人值守发布。凭据只放环境变量，切勿写入仓库。
- `irm <url>/install.ps1 | iex` 无法传参；需要自定义参数时先取脚本文本再以 scriptblock 执行：`& ([scriptblock]::Create((irm <url>/install.ps1))) -InstallDir ...`。
- 脚本文件保持纯 ASCII：Windows PowerShell 5.1 读取无 BOM 的 UTF-8 中文会乱码。

## 6. 关键设计与已踩技术坑

- **`IMFDeviceTransform::GetStreamIDs`**：DTM 会对**输入轴**传 `(0, NULL)` 表示跳过，输出轴仍传 `1 + 有效指针`。两轴必须独立判断；返回 `MF_E_BUFFERTOOSMALL (0xC00D36B1)` 会让 Windows 相机报 `0xA00F429F <WindowShowFailed>`。已修复并保留诊断日志。
- **WinUI 3 / naui 布局**：`ScrollViewer` 必须是垂直 `Stack` 的 `Fill` 子项才有高度约束。主程序结构为 `shell(stack) → scroll(Never/Auto, fill) → root`，并在 `window.show()` / `on_resize` 用 `GetClientRect / (GetDpiForWindow / 96)` 调 `fit_scroll()` 设置 DIP 尺寸。
- **滑块与按钮尺寸**：滑块控件必须用 `field_sizing()`（`Fill` 宽 + `min_height(44.0)`）；若被挤到窄列会出现"只能停在 0/100"的假象。
- **响应式布局**：`Breakpoint::new(700, Horizontal)` 在宽窗口切双列、窄窗口切单列；`hero_canvas` 为手绘渐变状态卡，配色由 `palette(painter.is_dark())` 提供。
- **HUD 初始可见性**：WinUI 3 窗口创建即显示且默认尺寸约 1280×744 并置顶；`Hud::new` 创建后必须立刻 `Hide()` 并 `MoveAndResize(1×1)`，否则启动瞬间屏幕上会出现黑色遮挡块。
- **UI 回调重入**：`with(app, later, …)` 已持有 `App` 的可变借用，回调内部不能再 `app.borrow_mut()`，否则在 `extern "system"` 上 panic 会直接 abort。延迟/定时操作应使用 `App::preview_indicator` 的方式，从 `self.ctx` 取 `(app, later)` 再经 `with(...)` 调度。更隐蔽的坑是「回调循环」：`with()` 在借用冲突时把回调存进 `later`，由下次 blink 的 `drain()` 取出执行；如果在滑块 `on_change` 里调 `sync_sliders()`（内部对每个滑块 `set_value`），WinUI 的 `SetValue2` 同步触发 `ValueChanged`，每次拖动都会往队列里塞 3 个新回调，每个新回调又塞 3 个，队列指数增长，界面卡死并崩溃（0.1.15 最低延迟滑块实测）。滑块联动只能用 `set_slider_quiet()` 安静移动相邻滑块，且绝不从回调里调 `sync_sliders()`。
- **Win32 回调重入**：`Shell_NotifyIconW` / `DestroyWindow` 会同步回调 `window_proc`；`tray.rs` 全程使用 `try_borrow` 并先复制 `nid` 再调 API，`window_proc` 整体 `catch_unwind`。
- **退出卡顿**：不要在 UI 线程 `join` 预览线程或调 `MFShutdown`；`Preview::signal_stop()` 仅置标志并 detach，退出顺序 `hud.hide()` → `hud.close()` → `tray.remove()` → `ui.quit()`。
- **实时预览解码**：`Frame` 带会话 id，`on_preview_frame` 丢弃 id 不匹配的帧。不要信任 `MF_MT_DEFAULT_STRIDE`（可能缺失或与实际格式不符），`effective_stride()` 按缓冲区长度推导步幅；RGB32 每行是 `w * 4` 字节而非 `w`。首帧解码结果写 `%TEMP%\DefinerC-preview.log`。
- **分辨率降低（`downscale.rs` + `FramePixels::downscale`）**：0 或 1 为关闭，2..=8 表示每 N×N 源像素取平均合成一个，帧尺寸不变所以不触发媒体类型重协商；4:2:0 / 4:2:2 的色度平面用 `max(1, N/2)`，与亮度块对齐。DMFT 先降分辨率再模糊，日志里记 `pixelated=` 计数。缺字段时默认 0，旧 `settings.json` 无需迁移。
- **随机延迟区间（`config::DelayPicker`）**：UI 上「延迟随机区间」开关只改 `settings.json` 的 `delay_random` / `delay_min_ms` / `delay_max_ms`；DMFT 在每个 capture session 开始时用 SplitMix64（时间 + 原子序号种子，无新依赖）从闭区间抽一次，存到 `Session::delay_ms`，`live_at()` 只认这个字段，所以同一次开摄像头不会因每 500ms 重读配置反复重抽。运行中改配置且尚未放行时会重抽一次；已经放行不会倒回黑屏。旧配置文件只有 `delay_ms`，解析时 `min=max=delay_ms`，行为不变。
- **MJPG 黑屏期**：无法原地涂黑的 MJPG 帧采用丢帧（日志 `dropping frames during blackout`）；颜色流优先协商未压缩格式。
- **提示通道（`alerts.rs`）**：五个互相独立的通道，配置存在 `%ProgramData%\DefinerC\alerts.json`（与 `settings.json` 分开，DMFT 不读它）：`warning`（屏幕红色警示）、`pixel`（伪装坏点）、`sound`（提示音）、`toast`（伪装系统通知）、`osd`（系统原生音量浮层）。一次性通道只在相位进入 `PHASE_BLACKOUT` 的那条边上触发，声音最短间隔 3 秒，避免摄像头反复开关时变成机关枪。
- **系统音量浮层**：Windows 没有公开的「只显示音量 OSD」接口，`alerts::pulse_osd` 用 `SendInput(VK_VOLUME_MUTE)` 连发两次（间隔 80 ms）让 Shell 自己画原生音量条，音量值不变；先用 `IAudioEndpointVolume::GetMute` 读默认渲染设备，已经静音就跳过以免公共电脑突然出声。需要 `Win32_UI_Input_KeyboardAndMouse` 和 `Win32_Media_Audio_Endpoints` 两个 feature。Win10 浮层在左上角，Win11 在屏幕中下；不抢焦点、不留通知记录，但前台若是提权窗口会被 UIPI 拦截而静默失败。
- **提示音**：`PlaySoundW` 异步播放，三种来源：默认的钉钉 Ding（`ding_sound()` 从本机钉钉安装目录找 `ding.wav` 以 `SND_FILENAME` 播放原声；未安装钉钉时用 `chime()` 合成的 700 Hz + 1050 Hz 两击 16 bit 单声道 WAV，`SND_MEMORY` 且缓冲区放在 `OnceLock` 里，异步播放期间不会被释放）、`%SystemRoot%\Media` 下的系统音、用户填的路径。公开包不附带钉钉音频文件，只读取本机已有资源。
- **伪装通知**：走托盘图标的 `NIF_INFO` 气泡（`tray::Tray::balloon`），不弹窗口、不抢焦点；文案只报小更新和小清理，不写「即将重启」这类会让共用电脑上的别人惊慌的内容。
- **伪装坏点**：`hud::Look` 从枚举改成 `{warning, dot, pixel}` 三个独立布尔，窗口区域用 `CombineRgn(RGN_OR)` 合并；只开 `pixel` 时窗口挪到屏幕 63% / 41% 处，画一个 2 逻辑像素的灰点。
- **托盘图标与打开方式**：自 0.1.15 起 `crates/definerc/assets/tray.ico` 由 `scripts/dev/make-icons.py` 生成，外观仿 Win10「你的位置正在使用中」的同心圆（白环 + 白点 + 深色细描边，兼容深浅任务栏），悬停文字固定为「你的位置正在使用中」（`Tray::set_tooltip` 已删除）。左键连点 20 次才发 `Action::Open`（10 秒无点击清零；忽略 `WM_LBUTTONDBLCLK` 以免一次物理点击算两次），右键菜单去掉了「打开主界面」，只留暂停/恢复保护和退出。
- **托盘图标默认折叠**：Windows 10/11 按 exe 路径把每个通知图标的常驻状态存在 `HKCU\Control Panel\NotifyIconSettings\<GUID>\IsPromoted`（1 = 常驻任务栏，0/缺失 = 收在 `^` 隐藏图标区）。新图标默认就是折叠的；0.1.15/0.1.16 的 `promote_on_taskbar()` 会把它提成常驻，0.1.17 起改为 `hide_in_overflow()`，在后台等 Explorer 建好对应子键后把 `IsPromoted` 写回 0，Explorer 会实时把图标移回折叠区、无需重启，也兼容从旧版升级上来的机器（注册表由 `tray.rs` 写，仅 HKCU，不需要提权）。
- **DMFT DLL 同步**：改动 DMFT 后要同步 `target/release/definerc_dmft.dll`、`dist/dmft/`、`dist/DefinerC-win-x64/dist/dmft/` 与已安装的 `%ProgramData%\DefinerC\`；对比 sha256 并核对 `dmft.log` 时间戳确认加载的是新版本。
- **`irm | iex` 一行安装**：PowerShell 5.1 在无 charset 时会按系统 ANSI 解码，部分宿主用 `iex` 解析 `<# ... #>` 多行注释会报「多行注释中缺少终止符 `#>`」。发布端 `_headers` 显式声明 UTF-8 Content-Type、脚本头使用 `#` 单行注释；如仍受宿主差异影响，可用 `& ([scriptblock]::Create((irm <url>/install.ps1)))` 或先下载到文件再 `-File` 执行。更新器使用 WinHTTP，对 `127.0.0.1` / `localhost` 用 `WINHTTP_ACCESS_TYPE_NO_PROXY`，避免系统代理拦截回环测试。
- **大陆下载慢与分片**：Cloudflare 免费套餐在大陆无节点，Pages 静态资源对 `Range` 请求返回 200 而非 206，不能靠断点续传；实测同一出口下 Pages 分片仅约 7 KB/s 且频繁连接重置。0.1.10 起发布端把 zip 切成 3 MiB 的独立 `.bin` 文件，`manifest.json` 用 `partDir`、`partCount`、`partBaseUrl` 描述，多个镜像在 `partBaseUrl` 里用 `|` 分隔，按顺序回退到 `BaseUrl/partDir` 和完整 zip，并按整包 SHA256 校验。0.1.11 起首选自建 Cloudflare R2 自定义域名 `https://r2.definerc.baicaizhale.cn/packages/<version>/parts`（桶 `definerc-mirror`，`--location apac`，支持 `206 Partial Content`），次选公开仓库 `baicaizhale/DefinerC-mirror` 的 jsDelivr 地址（`@v<版本>` 固定版本；jsDelivr 单文件上限约 20 MB，所以必须切片）；`install.ps1` 用 `HttpClient` 最多 6 条连接并发，`updater.rs` 用 6 个线程并保留已下好的分片。实测 R2 自定义域名 7 片并发 21.6 MB 约 3 秒（约 7.2 MB/s），jsDelivr 约 5 至 8 秒。
- **R2 自定义域名证书**：`wrangler r2 bucket domain add <bucket> --domain <host> --zone-id <zone> --force` 会自动创建指向 `public.r2.dev` 的代理 CNAME；若区域 `automatic_https_rewrites=on`，HTTP 验证请求会被 301 到尚未签发证书的 HTTPS，导致 `ownership_status` 一直 `pending`、`ssl_status` 一直 `initializing`。临时把该区域设置改为 `off`，证书 `active` 后恢复 `on`。
- **命名约定**：`DefinerC`（产品名）、`definerc`（crate/路径）、`DEFINERC`（环境变量前缀）。CLSID GUID `{20195221-D3E8-4105-9AAB-877ABFEF000E}` 与 DMFT ping 魔数前缀 `0x5045_0000` 保持不变（用于安装前校验 DLL 身份）。
- **`config.rs` 单测**：使用纯函数 `parse(&str)`，不要直接读 `%ProgramData%`（会被本机设置污染）。

## 7. 测试与验证

- **核心单测**：`cargo test -p definerc-core`（配置解析等 5 项）；`cargo test -p definerc`（updater 版本比较、JSON 解析、URL 拆分与回环 HTTP 下载 + SHA256 校验共 4 项，无需联网或摄像头）。
- **相机参考客户端**：`cam-probe` 以普通 Media Foundation 应用方式打开摄像头并统计黑帧/首帧转亮时间，用于验证 DMFT 状态机。
- **GUI 自动化**：可用 Python `comtypes` 调用 `UIAutomationCore.dll` 枚举控件并操作：`InvokePattern(10000)`、`TogglePattern(10015)`、`RangeValuePattern(10003)`、`ExpandCollapsePattern(10005)`。截图请使用 `PrintWindow(hwnd, hdc, 2)`（`BitBlt` 抓不到 WinUI 3 内容），抓屏进程先 `SetProcessDpiAwareness(2)` 以避免 DPI 虚拟化裁切。
- **安装流程验证**：`install.ps1 -DryRun` 可无副作用检查全流程；`-ZipPath ... -NoInstallProtection -NoLaunch` 可离线验证解压、哈希与文件复制。

## 8. 已知限制与后续方向

- 真机触屏手势、低分辨率下窗口收口未完全验证。
- `dmft-harness` 第二轮像素判定报 `live frame 0.00s after the first frame`：DMFT 日志显示两轮各 151 黑帧、约 5.068s 转 live，工具侧判定逻辑仍待核对。
- MJPG 黑屏期丢帧而非涂黑，与纯黑画面描述存在偏差。
- `dmft-install.ps1 -NoRestart` 已实现但尚未在管理员环境实测。
- 应用内自动更新已实现（`updater.rs`）：启动 30s 后及**每小时**在后台读取 `manifest.json`，仅当版本号更高时下载 zip 并校验 SHA256，下载结果写入 `%TEMP%\DefinerC-update\ready.json`，失败只记录 `%TEMP%\DefinerC-update.log`，不弹窗、不抢焦点、不弹主窗口、界面没有任何更新提示或按钮。摄像头正被使用时推迟到下一次检查。
- 若 `manifest.json` 的 `dmftSha256` 与已安装的 `%ProgramData%\DefinerC\definerc_dmft.dll` 不一致，自动更新通过 `ShellExecuteExW(runas)` 对自身 exe 弹**唯一一次 UAC**，以 `--apply-update-elevated` 启动隐藏提权副本：解压替换文件、用 Win32 直接覆盖 DMFT DLL 并停止 FrameServer 服务（不拉起 PowerShell，因此没有额外脚本窗口或安全软件脚本提示），完成后写 `%TEMP%\DefinerC-update\done` 并由非提权的 `--wait-update` 副本带 `--hidden` 重新拉起主程序。其余情况走普通 `--apply-update`，全程无任何窗口。正式发布包若要防托管被篡改，建议增加离线签名校验，而不仅是 SHA256。
- 主界面的「安装保护…」「卸载保护并退出」自 0.1.7 起同样改为**自身 exe 提权 + 纯 Win32**（`protection.rs`，`--install-protection` / `--uninstall-protection`），不再启动隐藏 PowerShell：只弹一次 UAC，避免第三方安全软件拦截脚本宿主导致 `0x80070005`；`scripts/dmft-install.ps1`、`dmft-uninstall.ps1` 保留供管理员终端手动使用。
- 自动更新测试开关：`DEFINERC_NO_UPDATE=1` 关闭后台检查，`DEFINERC_UPDATE_URL` 指向自定义 `manifest.json`（如本地 HTTP 服务）。`updater.rs` 内含回环 HTTP 单测，覆盖版本比较、JSON 解析、下载与 SHA256 校验。

## 9. 贡献约定

- 改动前先阅读对应源码；`cam-probe` 与 `dmft-harness` 是诊断工具，修改前先确认影响范围。
- 安装/卸载脚本会写 HKLM 并重启相机 Frame Server，测试时注意是否有程序正在使用摄像头。
- Windows 下建议使用 PowerShell 运行 `git` 提交（GPG 签名可正常工作）；不要关闭签名校验或跳过 hooks。
- `.workbuddy-ai/` 是本地工作区数据目录（已 gitignore），清理工作区时请勿误删。
