# DefinerC 开发交接 / 待办

> 更新时间：2026-12-19  
> 工作目录：`D:\IdeaProjects\DefinerC`  
> 状态：**未完成**。虚拟摄像头媒体源 DLL 已有可编译原型，主程序（WinUI 3 / 托盘 / HUD / 安装器）尚未开始实现。

---

## 1. 原始需求与重要结论（先看这里）

### 原始需求
1. 用 Rust 实现；所有需要新下载的文件都放在 D 盘。
2. 假传摄像头：当程序开始调用摄像头时，先输出 **5 秒纯黑画面**，之后恢复正常画面；这 5 秒内屏幕左上角**闪烁红色感叹号**；程序持续调用期间左上角**淡红色圆点**；停止调用后消失。
3. 开机自启动、隐式启动、隐藏在托盘；点击托盘打开主界面；界面全部使用 **WinUI 3**。

### 用户后续补充的硬要求
- 不只要在这台电脑上跑，要能在**其他电脑**上用。
- **监听所有摄像头**。
- **不需要预先配置**（不要在 Zoom / Teams / 浏览器里手动选 DefinerC 摄像头）。
- 用户明确表示：**可以使用管理员权限**，问有没有 0 配置方法。

### 关键结论（务必让接手者知道）
- **虚拟摄像头方案（当前代码）做不到“所有应用 0 配置自动生效”**。Windows 没有全局默认摄像头开关；应用必须在自己的摄像头列表里选择 `DefinerC Windows Virtual Camera`。OBS 等虚拟摄像头产品也是这个模式。
- **管理员权限下，用户态可实现 0 配置的路线是 DMFT（Device MFT，设备 MFT）**：
  - DMFT 是相机驱动管线里的用户态 COM 插件（`IMFDeviceTransform` 等接口），挂在每台摄像头设备上，Frame Server / DevProxy 加载它；所有使用该摄像头的应用都会自动经过它，不需要应用内选择。
  - 注册方式：在相机设备接口键
    `HKLM\SYSTEM\CurrentControlSet\Control\DeviceClasses\{E5323777-F976-4f5b-9B55-B94699C46E44}\<设备符号链接>\#GLOBAL\Device Parameters`
    写入 `CameraDeviceMftClsid = "{CLSID}"`（多 DMFT 用 `CameraDeviceMftCLSIDChain`）。INF 里 `HKR,,CameraDeviceMftClsid,,...` 写的就是这个位置；管理员直接写注册表后需要重启 FrameServer/重新打开相机验证。新插入的摄像头需要后台提权组件自动补写。
  - 这项工作**工程量远大于虚拟摄像头**：需要实现 `IMFDeviceTransform`（20 个方法）、`IMFMediaEventGenerator`、`IMFShutdown`、`IMFRealTimeClientEx`、`IKsControl` 等，管理多 pin、媒体类型协商、样本队列、定时器驱动的 `ProcessOutput`、事件转发、KS 属性转发；还要处理 MJPG 等压缩格式的“黑帧”替换（可能需要强制输入为 NV12/YUY2，或生成对应编码的黑色帧）。
  - 微软官方 C++ 参考在 `.ref\Windows-driver-samples\avstream\sampledevicemft`（约 1.2 万行 C++），目前**没有找到现成 Rust DMFT crate/示例**。
  - 内核过滤驱动（挂在相机类 UpperFilters 拦截 `IOCTL_KS_READ_STREAM`）也能全应用生效，但**必须 EV 代码签名 + 微软认证**，个人项目不现实，且属于未公开支持的手段。
  - 注入/ Hook 各应用或 FrameServer 的方案不稳定、易被杀软拦截，不建议。
- **接手者需要先确认/决定的方向**：是（A）先完成虚拟摄像头版全部功能再单独做 DMFT，还是（B）直接做 DMFT 零配置版。用户还没有在 A/B 之间做最终确认，只是问了“管理员权限下有没有 0 配置方法”。建议先回复用户：有，DMFT，但周期和兼容性风险明显更高（并在 TODO 里记录决定）。
- 其他电脑可移植性还包括：主程序目前依赖系统已装的 Windows App Runtime 2.x；要任意 Win11 电脑可用，需要随包携带 Windows App SDK 运行时（`naui-winui3` 的 `self-contained` feature 可在构建时下载并随 exe 放置），或提供运行时安装器。虚拟摄像头要求 Win11 22000+；DMFT 要求 Win10 1703+。

---

## 2. 当前进度

### 已完成 / 可编译
- Rust workspace、D 盘依赖目录和构建配置已建好。
- `crates/definerc-cam`：虚拟摄像头 Media Foundation 进程内 COM 服务原型（`cdylib`）：
  - COM 导出：`DllGetClassObject`（`IClassFactory` → `IMFActivate`）、`DllCanUnloadNow`、诊断导出 `DefinerCCamPing`。
  - `Activator` 实现 `IMFActivate` + `IMFAttributes` 转发；设置 `MF_VIRTUALCAMERA_PROVIDE_ASSOCIATED_CAMERA_SOURCES=1`、`MFT_TRANSFORM_CLSID_Attribute`。
  - `MediaSource` 实现 `IMFMediaSourceEx`、`IMFMediaEventGenerator`、`IMFGetService`、`IKsControl`、`IMFSampleAllocatorControl`、`IMFAttributes` 转发。
  - `MediaStream` 实现 `IMFMediaStream2`、`IMFMediaEventGenerator`、`IKsControl`、`IMFAttributes` 转发。
  - 固定输出 1280x720@30fps，提供 **NV12**（默认）和 **RGB32** 两种媒体类型。
  - 5 秒黑屏逻辑：`StreamCtl::start` 起泵线程，前 5 秒发纯黑帧（NV12: Y=16/UV=128；RGB32: 全 0），5 秒后使用采集线程的最新真实帧；启动时 `report_started`（phase 1），5 秒到 `report_live`（phase 2），停止/关闭 `report_stopped`（phase 0）。
  - 采集线程：用 `IMFSourceReader` 打开真实摄像头，优先尝试传入的关联摄像头 `IMFMediaSource`（Frame Server 通过 `MF_VIRTUALCAMERA_ASSOCIATED_CAMERA_SOURCES` 提供），失败则枚举并打开第一个物理摄像头（跳过名字含 `virtual camera` / `definerc` 的设备）；输出先尝试 NV12，再尝试 RGB32，按 1280x720@30 配置。
  - 像素转换：`convert.rs` 中 RGB32↔NV12（BT.709 limited range，CPU 整数实现）。
  - 状态上报：`report.rs` 实现命名管道客户端，管道名 `\\.\pipe\DefinerCCameraState`，协议为一行 ASCII：`STATE <phase> <pid> <seq>\n`。
  - 状态通过 `DEFINERC_CAM_LOG` 环境变量可选写文件日志（仅用于开发；Frame Server 服务默认没有这个变量），调试构建还会 `OutputDebugStringW`。
- `crates/cam-harness`：本地测试程序，不需要管理员权限/不注册虚拟摄像头；通过 `LoadLibraryW` + `DllGetClassObject` 加载 DLL，走 `IClassFactory` → `IMFActivate` → `IMFMediaSource` → 选择流 → 请求样本，打印帧统计并把关键帧写成 BMP（`logs/frame_*.bmp`）。
- 本地验证结果（在修复最后那次改动之前）：
  - COM 加载、源激活、流枚举（2 个 media type）、`Start`、`MENewStream`/`MESourceStarted`/`MEStreamStarted`、`RequestSample`/`MEMediaSample` 全部跑通。
  - 前 5 秒黑帧正常输出（NV12 `min=16 max=16`），帧率约 30fps（每秒约 30 帧，pull 约 31ms）。
  - 关闭顺序曾触发引用计数下溢（已定位为测试 harness 的 `PROPVARIANT` 所有权处理问题；最后一次改动换成了“借用 + clone”写法，但改完后 harness 出现段错误，**尚未验证**）。

### 尚未开始
- `crates/definerc` 主程序目前**只有空壳**：`Cargo.toml` 里有 `naui-winui3 = "0.21.0"`、`windows = "0.62"`，`src/main.rs` 只有 `fn main() {}`。WinUI 3 的 Application 组合、窗口、托盘、HUD、开机自启、安装器、管道服务端全部未写。
- DMFT 零配置方案尚未开始实现。

---

## 3. 目录结构

```
D:\IdeaProjects\DefinerC\
├─ Cargo.toml                       # workspace: definerc-cam, definerc, cam-harness
├─ .cargo\config.toml               # target-dir = D:/IdeaProjects/DefinerC/target
├─ .deps\cargo\                     # CARGO_HOME（所有新下载的 crate 在这里，D 盘）
├─ .ref\                            # 参考源码（已 .gitignore，D 盘）
│  ├─ Windows-Camera\Samples\VirtualCamera        # 微软官方虚拟摄像头 C++ 示例
│  ├─ VCamSample\                                 # smourier 的精简虚拟摄像头 C++ 示例
│  ├─ naui\                                       # Rust WinUI 3 框架（参考 Application 组合与 XAML 用法）
│  └─ Windows-driver-samples\avstream\sampledevicemft   # 微软官方 DMFT 示例（C++）
├─ crates\
│  ├─ definerc-cam\
│  │  ├─ Cargo.toml
│  │  └─ src\
│  │     ├─ lib.rs                  # COM 导出、ClassFactory、Activator、CLSID/名字常量
│  │     ├─ source.rs               # IMFMediaSource 实现、create_media_source()
│  │     ├─ stream.rs               # 媒体流、采集线程、帧泵、黑屏/真实帧切换、状态上报调用
│  │     ├─ attributes.rs           # IMFAttributes_Impl 转发宏
│  │     ├─ convert.rs              # 输出格式常量与像素转换/黑帧填充
│  │     ├─ report.rs               # 命名管道状态上报
│  │     └─ sys.rs                  # 错误/日志/宽字符串/PROPVARIANT/SendWrap 工具
│  ├─ cam-harness\
│  │  └─ src\main.rs                # 无管理员权限的 DLL 测试程序
│  └─ definerc\
│     ├─ Cargo.toml                 # 主程序（空壳）
│     └─ src\main.rs                # 空壳
├─ dist\                            # 预留发布目录（当前为空）
├─ logs\                            # harness 输出、cam.log、frame_*.bmp
└─ TODO.md                          # 本文件
```

关键标识：
- 虚拟摄像头 CLSID：`{6D3F1E2A-7B4C-4F8E-9A61-2C5D8E0B7F34}`
- 友好名传给 `MFCreateVirtualCamera`：`"DefinerC"`（系统会追加 "Windows Virtual Camera"，界面上显示为 `DefinerC Windows Virtual Camera`）
- 输出格式：1280x720 @ 30fps，NV12 / RGB32
- 状态管道：`\\.\pipe\DefinerCCameraState`
- 状态协议：`STATE <phase> <pid> <seq>\n`，phase：`0`=空闲，`1`=5 秒黑屏，`2`=正常转发
- 内部采集/泵调试日志环境变量：`DEFINERC_CAM_LOG=<文件路径>`

---

## 4. 构建与测试

**必须设置 CARGO_HOME 到 D 盘**（否则新 crate 会下到 C 盘）：

```bash
cd /d/IdeaProjects/DefinerC
export CARGO_HOME='D:\IdeaProjects\DefinerC\.deps\cargo'

cargo check -p definerc-cam
cargo build -p definerc-cam -p cam-harness
```

运行虚拟摄像头 harness（不需要管理员）：

```bash
DEFINERC_CAM_LOG='D:\IdeaProjects\DefinerC\logs\cam.log' \
  ./target/debug/cam-harness.exe target/debug/definerc_cam.dll 8 logs nv12
# 想测试 RGB32：
DEFINERC_CAM_LOG='D:\IdeaProjects\DefinerC\logs\cam.log' \
  ./target/debug/cam-harness.exe target/debug/definerc_cam.dll 8 logs rgb32
```

参数：`<dll路径> <运行秒数> <输出目录> <nv12|rgb32>`。

查看结果：
- `logs/harness.out` / 终端输出：每帧时间、黑帧/真实帧统计、最后黑帧/首帧真实帧时间
- `logs/cam.log`：采集线程日志（选中的物理摄像头、SourceReader 配置、错误）
- `logs/frame_0500ms.bmp`、`frame_3000ms.bmp`、`frame_6000ms.bmp`、`frame_7500ms.bmp`：可直接用图片查看器确认“先黑后真实画面”以及画面方向/颜色。

**注意：当前最后一次运行 harness 出现 Segmentation fault，见下方已知问题第 1 条；接手后先解决这个。**

---

## 5. 已知问题（按优先级）

1. **[P0] harness 最新改动后段错误，未定位**
   - 为修复引用计数下溢，把 `crates/cam-harness/src/main.rs` 的 `pv_unknown()` 从 `IUnknown::from_raw(raw)`（接管引用）改成了对 `raw` 做 `&*(raw as *const IUnknown)` 再 `.clone()`（借用后 AddRef）。
   - 改完后运行 harness 立即 Segmentation fault，`logs/cam.log` 未生成；尚未看到输出/backtrace。
   - 需要：先恢复最小可运行状态，确认 `GetValue` 返回的 `PROPVARIANT` 的正确使用方式；C++ 标准做法是 `ev.GetValue(&var)` 后对 `var.punkVal` QueryInterface 再 `PropVariantClear(&var)`，不要手动 `Release` `punkVal`（详见 https://learn.microsoft.com/en-us/windows/win32/api/mfobjects/nf-mfobjects-imfmediaevent-getvalue ）。也可以干脆在 harness 中改用 C++ 等价的 `PropVariantClear`。
   - 之前用 `from_raw` 接管引用时，流数据能连续跑完 7 秒（211 帧），但关闭时 `MediaStream` 引用计数下溢（`windows_core::imp::weak_ref_count` panic，发生在 `drop(stream)` 或 `source.Shutdown()`）；需要确认是 harness 所有权问题还是 DLL 对象引用计数问题。

2. **[P0] 真实摄像头采集路径失败：`E_INVALIDARG (0x80070057)`**
   - `capture_loop` 里已选中物理摄像头 `Integrated Camera`（`\\?\usb#vid_1bcf&pid_2087&mi_00#7&eb6df8a&0&0000#{e5323777-f976-4f5b-9b55-b94699c46e44}\global`），随后报 `capture: failed: Error { code: HRESULT(0x80070057) }`。
   - 已在 `stream.rs` 的采集路径加入分步 `cam_log`：
     `capture: calling MFCreateDeviceSource` → `MFCreateDeviceSource ok` → `creating source reader attributes` → `creating source reader` → `configuring reader media type` → `configure_reader` 内部失败会打印 `capture: output type ... rejected`。
   - 下次运行 harness 后看 `logs/cam.log` 具体停在哪一步；常见原因：
     - `MFCreateDeviceSource` 后需要正确设置 `MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK`；
     - `IMFSourceReader::SetCurrentMediaType` 用固定的 1280x720@30 可能不被直接支持（需要设置 `MF_SOURCE_READER_ENABLE_ADVANCED_VIDEO_PROCESSING`/先调用 `GetNativeMediaType`，或从摄像头原生支持类型中选一个再交给 SourceReader 转换）；
     - 也可能需要调用 `reader.SetStreamSelection` 或处理 `MFCreateSourceReaderFromMediaSource` 的属性错误。
   - 目标是：5 秒后帧统计出现 `black=false`，`frame_6000ms.bmp` 是真实摄像头画面（若摄像头被物理遮挡则检查 min/max 或直接看 `logs/cam.log` 的 SourceReader 配置成功日志）。

3. **[P1] 真实帧画面方向/颜色未验证**
   - `normalize_rgb32()` 目前是空实现；`grab_frame` 使用 `ConvertToContiguousBuffer()` 假定连续布局且 RGB32 顶行朝下。
   - 需要用 harness 生成的 BMP 确认 RGB32 是否上下颠倒（SourceReader 某些格式可能是 bottom-up），以及 NV12↔RGB32 的 BT.709 矩阵和范围是否正确（偏色/发灰就调整）。

4. **[P1] 采集线程无法取消阻塞中的 `ReadSample`**
   - 当前停止采集只设 `AtomicBool stop`，不 join 采集线程；若 `ReadSample` 长时间阻塞，旧线程会滞留到进程退出。对 Frame Server 短会话通常可接受，但需要观察多次 start/stop 是否会累积线程或导致摄像头占用不释放。

5. **[P2] 多次 Start/Stop / 重新激活未测**
   - 一个 `MediaSource` 停止后再次 `Start`（或 Frame Server 多次激活/取消激活）没有测试；`StreamCtl.physical` 在第一次 `start` 时被 `take()`，停后再启动只能走默认摄像头枚举；`IMFMediaStream2::SetStreamState` 的 RUNNING/STOPPED 分支也未实测。

6. **[P2] 未清理的调试日志/死代码**
   - `stream.rs` 采集路径保留了分步 `cam_log`（建议保留到采集问题解决）。
   - `sys.rs` 有未使用的 `hresult_from_win32`、`OwnedHandle`、`result_unit`；`lib.rs` 常量命名警告（`CLSID_DefinerC_CAM` 等）。
   - `crates/definerc` 未编译过；`naui-winui3` 的 `XamlControlsResources` 等 API 需要按 `naui` 源码示例实装。

---

## 6. 下一步待办（checklist）

### A. 先让虚拟摄像头 DLL 完整可用（共用底座）
- [ ] 修复 harness 段错误 + 引用计数问题；验证 `source.Stop()` / `source.Shutdown()` / 多次 `Start` 不崩溃、不泄漏。
- [ ] 修复真实摄像头采集 `E_INVALIDARG`；用 `cam.log` 定位到具体调用。
- [ ] 验证 5 秒黑屏 → 真实画面（NV12 和 RGB32 各跑一次 harness）；检查 BMP 画面方向、颜色、黑帧纯净度。
- [ ] 验证状态上报命名管道：写一个极简服务端（或等主程序实现）确认 phase 1/2/0 的时序、PID 传递、断开重连、重复 Start/Stop。
- [ ] 清理警告与死代码，补一个最小单元测试（RGB32↔NV12 互转、黑帧填充）。

### B. 主程序 `crates/definerc`（WinUI 3，全部未开始）
- [ ] **WinUI 3 启动**：
  - `init_apartment(SingleThreaded)`；用 `naui_winui3::bootstrap::PackageDependency::initialize` 依次尝试 `Version::V2, V1_8, ...`（本机装有 Windows App Runtime 2.x 和 1.8；绑定来自 WASA 2.5.1）。
  - `Application::Start` + `IApplicationOverrides::OnLaunched`；可直接借用/改写 `.ref\naui\crates\naui-windows\src\app.rs` 的 `AppImpl` 模式（`naui_winui3::{ChildClass, Compose, CreateInstanceFn}`、`IApplicationOverrides_Impl`、`IXamlMetadataProvider_Impl`、`XamlControlsXamlMetaDataProvider::Initialize/new`、合并 `XamlControlsResources`）。
  - 或用先写一个最小 PoC 验证 `Application` 组合、`Window::new()`、`XamlReader::Load` + `IWindowNative::WindowHandle`。
- [ ] **主窗口 UI（WinUI 3）**：
  - 深色 Fluent 风格，约 940x680；标题 `DefinerC`，副标题“摄像头隐私防护”。
  - 状态卡（已启用/未安装/虚拟摄像头运行中/黑屏保护 5 秒/正在使用 + 客户端进程名）、虚拟摄像头说明（`DefinerC Windows Virtual Camera`）、开机自启 `ToggleSwitch`、安装/卸载按钮、“打开摄像头隐私设置”（`ms-settings:privacy-webcam`）、“打开相机应用测试”。
  - 用 XAML 字符串 + `XamlReader::Load` 可避开 `naui-winui3` 缺少 `Shapes::Ellipse`、`Colors`、`FontWeights` 绑定；用 `FrameworkElement::FindName` 取控件，事件用 Rust 调 `Button::Click`/`ToggleSwitch::Toggled`。
  - 关闭窗口时隐藏到托盘（Win32 子类拦截 `WM_CLOSE` 或 `AppWindow.Closing` 取消），只有托盘“退出”才真正退出（退出前清理托盘、HUD、虚拟摄像头 `Remove()`、管道、`MFShutdown`）。
- [ ] **托盘（Win32 `Shell_NotifyIconW`）**：
  - 隐藏顶层窗口接收回调消息；左键打开主窗口，右键弹出菜单“打开主界面 / 退出 DefinerC”。
  - 图标可用 GDI 或 32bpp DIB 运行时生成（`CreateIconIndirect`）；也设置主窗口 `WM_SETICON`。
- [ ] **开机自启**：`HKCU\Software\Microsoft\Windows\CurrentVersion\Run` 值 `DefinerC` = `"<exe>" --hidden`；默认开启，用户偏好存 `HKCU\Software\DefinerC`（例如 `AutoStart` DWORD）；启动时若 exe 路径变了要更新。
- [ ] **隐式启动 / 单实例**：
  - `--hidden`（自启参数）不显示主窗口，只驻留托盘/HUD。
  - 命名互斥体单实例；第二实例通过 `RegisterWindowMessageW` + `PostMessageW(HWND_BROADCAST, ...)` 通知已有实例显示主窗口后退出。
- [ ] **状态监控线程 & HUD**：
  - 线程创建命名管道服务端 `\\.\pipe\DefinerCCameraState`（SDDL 需允许 `SY`、`LS`、`AU`：`D:(A;;GA;;;SY)(A;;GA;;;LS)(A;;GA;;;AU)`，因为 Frame Server 以 LocalService / LocalSystem 运行）；解析 `STATE <phase> <pid> <seq>`；断开连接时重置为空闲；用 `QueryFullProcessImageNameW` 解析 pid 显示应用名。
  - HUD 为独立 **WinUI 3** 无边框小窗口（约 88x88 DIP），放屏幕左上角（主屏 work area 左上 + 24px，按 DPI 换算；`AppWindow.MoveAndResize`）：
    - 5 秒阶段：显示闪烁红色感叹号（可用 TextBlock `!` + 粗体/红色 + 每约 300ms 切 Opacity）；持续调用阶段：淡红色圆点（可用 `Border` + `CornerRadius` 或 XAML Ellipse）；停止：隐藏窗口。
    - 鼠标穿透：`WS_EX_TRANSPARENT | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_LAYERED` + `SetLayeredWindowAttributes(LWA_ALPHA)`；`OverlappedPresenter` 去边框标题栏、`IsAlwaysOnTop`、`IsShownInSwitchers=false`；`SetWindowPos(HWND_TOPMOST, SWP_NOACTIVATE)`。
    - **不要用 LWA_COLORKEY**：WinUI 3 通过 DirectComposition 渲染，`LWA_COLORKEY` 无效（微软 by design）。用小型圆角深色/亚克力（`DesktopAcrylicBackdrop` 若绑定存在）底片 + 图标即可。
    - HUD 的 5 秒计时可在主程序本地按 phase 1 到达时间自行切到圆点，避免依赖 DLL 下一次样本的 phase 2 延迟；收到 phase 0 立即隐藏。
  - UI 刷新建议用 `DispatcherQueueTimer`（100ms）轮询 `Arc<MonitorState>`，避免把 WinUI 对象跨线程传递。
- [ ] **虚拟摄像头安装/启用（非提权部分）**：
  - 普通权限启动时，检查 HKLM COM 注册是否存在；若已注册则调用 `MFStartup(MF_VERSION, MFSTARTUP_LITE)` → `MFCreateVirtualCamera(SoftwareCameraSource, Lifetime_Session, Access_CurrentUser, "DefinerC", "{6D3F...}", None)` → 枚举第一个物理摄像头符号链接并 `AddDeviceSourceInfo` → `Start(None)`；持有 `IMFVirtualCamera` 直到退出，退出时 `Remove()`。
  - 注意：DLL 侧也会自带默认摄像头枚举兜底，所以即使没加 `AddDeviceSourceInfo` 也能工作。
- [ ] **管理员安装/卸载（必须由用户点击按钮后单次触发，不要自动循环弹 UAC！）**：
  - 主程序带参数 `--install-camera` / `--uninstall-camera` 时走纯 Win32 分支（不初始化 WinUI、不触发单实例广播）：
    - 安装：写 `HKLM\Software\Classes\CLSID\{6D3F...}\InProcServer32` 默认值为 `<exe目录>\definerc_cam.dll`，`ThreadingModel="Both"`；写 `WOW6432Node` 视需要；64 位 FrameServer 只需要 64 位 DLL。
    - 卸载：`RegDeleteTreeW(HKLM, Software\Classes\CLSID\{6D3F...})`。
    - 退出码表示成功/失败；不要把日志写到系统目录以外。
  - 主程序用 `ShellExecuteExW(lpVerb="runas", lpFile=<自身exe>, lpParameters="--install-camera")` + 等待进程、取退出码；用户取消 UAC 时显示“已取消安装”。**不要用 `sudo.exe` 自动反复弹 UAC**（之前已惹恼用户）。
  - 安装后主程序刷新状态并自动启动虚拟摄像头。
  - 确保 DLL 路径对 LocalService/LocalSystem 可读：`D:\IdeaProjects\DefinerC` 的 ACL 目前 Users 有 RX、Authenticated Users 有 M；正式发布建议放到 `D:\ProgramData\DefinerC` 或 `D:\DefinerC` 并显式授权 `Users:(RX)` / `LOCAL SERVICE:(RX)`；不要放用户目录。
  - DLL 需在 `HKLM` 注册（VCamSample/微软示例明确：`HKCU` Frame Server 访问不到）。

### C. 零配置目标（DMFT，待用户确认后做；工程量大）
- [ ] 先向用户说明：虚拟摄像头 = 需要一次性在应用里选；真正 0 配置 = DMFT（管理员安装）；内核驱动需签名不可行。
- [ ] 做技术验证（建议先用 C++ 官方 sample 或最小 Rust PoC 验证）：
  - 手写 `CameraDeviceMftClsid` 到现有摄像头接口键 → 停 FrameServer → 打开相机 → 确认 DMFT 被加载（日志/ETW/Process Monitor 看 DLL 被 svchost 加载）。
  - 确认在 Win11 默认 FrameServer 模式下只需 64 位 DMFT；确认 UWP 相机、Chrome、Teams/旧 DShow 应用是否都经过。
- [ ] 实现 Rust DMFT（至少单视频 pin、pass-through）：
  - COM 类 + `DllGetClassObject`；实现 `IMFDeviceTransform`、`IMFMediaEventGenerator`、`IMFShutdown`、`IMFRealTimeClientEx`、`IKsControl`（`IMFTransform` 是否需要取决于 `MF_DEVICEMFT_ALLOW_MFT0_LOAD`）；`InitializeTransform` 读 `MF_DEVICEMFT_CONNECTED_FILTER_KSCONTROL` 上游 `IMFTransform`/`IKsControl`，按上游 output stream 数建 input/output pin 并一一桥接。
  - 参考 `.ref\Windows-driver-samples\avstream\sampledevicemft`（`multipinmft.cpp`、`basepin.cpp`、`multipinmfthelpers.cpp`、`mftpeventgenerator.cpp`）。
  - 样本处理：在输出/输入样本链路前 5 秒把画面替换为黑帧，5 秒后透传；上报 phase 到同一命名管道（DLL 在 Frame Server 进程内，管道客户端可直接复用 `report.rs` 思路）。
  - 处理压缩格式：DMFT 可能直接看到 MJPG 等编码样本；需验证实际拿到的 media type，必要时协商为 NV12/YUY2 或生成合法黑色编码帧。
- [ ] 安装器：列出所有相机设备接口（`HKLM\SYSTEM\CurrentControlSet\Control\DeviceClasses\{E5323777-F976-4f5b-9B55-B94699C46E44}\*`），写入 `CameraDeviceMftClsid`；通过服务/计划任务（SYSTEM 权限）监视新摄像头热插拔并自动注册；停止 `FrameServer` 让新管线生效；提供卸载清理。
- [ ] 兼容性与回滚：DMFT 实例化失败会导致相机不可用（文档指出是 fatal error），安装器需能一键撤销注册并重启 FrameServer；需要多摄像头/多机实测。

### D. 打包与发布
- [ ] 构建 release（`cargo build --release`），产物复制到 `dist\`：`DefinerC.exe` + `definerc_cam.dll`（+ 可选 `definerc_dmft.dll`）。
- [ ] 让程序可在没有预装 Windows App Runtime 的 Win11 电脑运行：启用 `naui-winui3` 的 `self-contained` feature（构建时下载 WASA 文件到 D 的 target；文件放 exe 旁），或随包附带 Windows App Runtime 安装器。
- [ ] 安装/首次运行说明文档；卸载说明（删除 HKLM CLSID、自启 Run 项、HKCU 偏好、DMFT 注册项）。
- [ ] 清理 C 盘早期下载（可选）：`~\.cargo` 里本次会话在切换 CARGO_HOME 前下过的 `windows-0.101.0`、`windows-core-0.101.0`、`windows-implement-0.101.0`、`naui-winui3-0.21.0`、`winio-winui3-0.7.0-alpha.8` 及对应 `.crate` 缓存；如需严格满足“新下载都在 D 盘”。

---

## 7. 参考与注意事项

### 参考源码（都在 D 盘 `.ref\`）
- `Windows-Camera\Samples\VirtualCamera`：微软官方虚拟摄像头示例（MFCreateVirtualCamera、IMFActivate、HWMediaSource、`MF_VIRTUALCAMERA_PROVIDE_ASSOCIATED_CAMERA_SOURCES`）。
- `VCamSample\VCamSampleSource`：精简 C++ 虚拟摄像头（合成 RGB32/NV12、`DllGetClassObject`、COM 注册要求 HKLM）。
- `naui\crates\naui-windows\src\app.rs`、`lib.rs`、`sdk.rs`：Rust 下 WinUI 3 `Application::Start` + 组合 `IApplicationOverrides` + `XamlControlsResources` 的写法；`naui-winui3` crate 源码已在 `.deps\cargo\registry\src\...\naui-winui3-0.21.0\src\bindings.rs`。
- `Windows-driver-samples\avstream\sampledevicemft`：DMFT 官方 C++ 示例（约 1.2 万行）。

### 外部文档链接
- MFCreateVirtualCamera: https://learn.microsoft.com/en-us/windows/win32/api/mfvirtualcamera/nf-mfvirtualcamera-mfcreatevirtualcamera
- IMFMediaEvent::GetValue（PROPVARIANT 所有权）: https://learn.microsoft.com/en-us/windows/win32/api/mfobjects/nf-mfobjects-imfmediaevent-getvalue
- DMFT 设计指南: https://learn.microsoft.com/en-nz/windows-hardware/drivers/stream/dmft-design
- UVC/DMFT INF 配置: https://learn.microsoft.com/en-us/windows-hardware/drivers/stream/uvc-camera-implementation-guide
- WinUI 3 `LWA_COLORKEY` 无效（by design）: microsoft-ui-xaml issue #8469

### 注意事项 / 踩坑记录
- `naui-winui3` 0.21.0 基于 **Windows App SDK 2.5.1** 绑定，依赖 `windows 0.62` / `windows-core 0.62`（不要升级到 0.101，绑定 API 不兼容）；本机已装多个 Windows App Runtime 版本，bootstrap 按 `V2 → V1_8 → ...` 尝试。
- `naui-winui3` 的投影**没有** `Shapes::Ellipse`、`Colors`、`FontWeights` 等，HUD/主界面优先用 XAML 字符串 + `XamlReader::Load`，或 `Border` + `CornerRadius` 画圆点。
- `IMFMediaSourceEx` / `IMFMediaStream2` / `IMFAttributes` 等 COM 实现使用 `#[implement(...)]` + `_Impl` trait；`IMFAttributes_Impl` 已用转发宏 `impl_attrs_forward!` 实现；新增接口时注意 windows 0.62 宏展开作用域（宏里使用完整路径，不要依赖调用处的 `use`）。
- `windows` 0.62 的 COM 接口（`IUnknown`/`IMFMediaSource` 等）默认 **不是 `Send`**；需要跨线程传递时使用 `sys::SendWrap<T>`（已实现），闭包里要调用 `SendWrap::into_inner(self)` 让闭包整体捕获包装器，避免 Rust 2021 精确捕获绕过包装器导致编译失败。
- `IUnknown` 实现对象在 `#[implement]` 里的 `From<T>` 只生成显式列出的接口（及 `IUnknown`/`IInspectable`）；要得到 `IMFMediaSource`/`IMFMediaStream` 等基接口，先 `let unk: IUnknown = obj.into(); let x: IMFMediaSource = unk.cast()?;`。
- 状态管道跨会话：Frame Server 服务运行在 LocalService/LocalSystem，主程序在用户会话；不要用 `Local\` 共享内存，直接使用命名管道（全局命名空间）。
- 用户明确反感反复弹 UAC：**严禁自动循环调用 `sudo.exe` 或 `Start-Process -Verb RunAs`**。所有提权操作必须是用户在界面上主动点击按钮后的一次性动作；测试阶段先做不需要管理员的 harness 测试。
- 不要把新下载的依赖放到 C 盘；所有 cargo 命令前先 `export CARGO_HOME='D:\IdeaProjects\DefinerC\.deps\cargo'`；`target-dir` 已在 `.cargo/config.toml` 指向 D 盘。`.ref` 是参考仓库（内部有 .git，可整体删除而不影响构建）。
- 本机（测试机）信息：Windows 11 家庭中文版 Build 26300，x64，Rust 1.98.1，VS Build Tools 2022 在 `D:\BuildTools`，Windows SDK 10.0.26100；摄像头 `Integrated Camera`（USB\VID_1BCF&PID_2087）；FrameServer 服务为 LocalService 手动启动。当前终端不是管理员，用户组在 Administrators 里，UAC 开启。
