# DefinerC

Windows 摄像头防偷拍工具。

它的做法有点特别：不装驱动，不替换系统组件，而是往 Windows 自己的摄像头管线里插一个设备 MFT（Device MFT）。插进去之后，任何程序打开摄像头都会先撞上它，所以不管偷拍的是浏览器、聊天软件还是什么自写脚本，只要走系统摄像头管线就绕不过去。

打开摄像头时会发生什么：

1. 先显示纯黑画面，持续 0 到 10 秒（可调）。
2. 黑屏结束，画面放行，同时叠加 0 到 100% 的高斯模糊（可调）。
3. 之后按设定的最大 FPS 更新画面，超出的部分用上一帧定格。
4. 屏幕左上角闪一个红色感叹号，再留一个淡红色圆点。

主程序是 WinUI 3 写的托盘程序，负责显示摄像头状态、实时预览、调参数、装卸保护。

## 安装

在 PowerShell 里粘这一行，会装到 `C:\DefinerC`，然后自动装保护并启动程序：

```powershell
irm update.definerc.baicaizhale.cn/install.ps1|iex
```

装保护要写注册表，所以中途会弹一次 UAC，点「是」就行。重复跑同一条命令就是更新到最新版。

想换安装目录，`irm | iex` 传不了参，得先把脚本取成 scriptblock：

```powershell
& ([scriptblock]::Create((irm update.definerc.baicaizhale.cn/install.ps1))) -InstallDir D:\DefinerC
```

其他开关：`-DryRun` 只演练不改动任何东西，`-NoInstallProtection` 不装保护，`-NoLaunch` 装完不启动。完整列表见 `scripts/install.ps1` 开头的注释。

需要 Windows 10 或 11 的 64 位系统和至少一个摄像头。运行库随包分发，不用另装。

## 国内下载慢

安装包有 20 MB 左右，里面大部分是随包附带的 Windows App SDK 运行库。默认更新源在境外，大陆访问容易受跨境线路波动影响。0.1.13 起整个更新源（`install.ps1`、清单、zip、分片）都迁到了自建 Cloudflare R2 自定义域名 `update.definerc.baicaizhale.cn`，一行安装命令不变，不再经过 Cloudflare Pages 那条慢链路：

- **分片并发下载 + 多源回退**：发布时把 zip 切成 3 MB 一片，安装脚本和程序内置更新最多开 6 条连接同时拉，单片失败只重下这一片。优先从 R2 域名拉，失败再回退到更新源的分片和完整 zip。内置更新还会把已下好的分片留在临时目录，下一轮检查只补缺的片。本机实测 14 KB 的 `install.ps1` 约 1 秒、21.6 MB 完整 zip 约 5–8 秒；同一链路下 Pages 上 `install.ps1` 要 14.5 秒、`manifest.json` 会超时。不同运营商和时段会有波动。
- **离线装**：在一台机器上下载好 `DefinerC-<版本>.zip`，拷到 U 盘，在目标电脑上运行 `& ([scriptblock]::Create((irm update.definerc.baicaizhale.cn/install.ps1))) -ZipPath D:\DefinerC-0.1.13.zip`。安装脚本只有 14 KB，不占下载时间。
- **局域网自建源**：把 `manifest.json` 和 `packages\DefinerC-<版本>.zip` 放到一台内网电脑的目录里，跑 `python -m http.server 8000`，其他电脑用 `-BaseUrl http://192.168.1.10:8000` 安装；程序内置更新也可以设用户环境变量 `DEFINERC_UPDATE_URL=http://192.168.1.10:8000/manifest.json` 走内网。
- **换个大文件地址**：如果你自己有更快的静态托管，发布时加 `-ZipBaseUrl` 指向那个目录，`manifest.json` 里的 `zipUrl` 就会写成绝对地址，一键安装命令和程序内置更新都不用改。安装脚本和清单仍留在原更新源，只把大文件挪走。注意分片仍从 `BaseUrl` 拉取。

## 用起来

主界面从上到下是状态卡、摄像头与预览、保护参数、常规开关、操作按钮，底部折叠着详情和最近记录。

参数和开关改完立刻生效，不用重启任何东西：

| 参数 | 范围 | 说明 |
|---|---|---|
| 延迟打开画面 | 0 到 10 秒固定，或最低–最高随机 | 每次打开摄像头先黑多久；打开「延迟随机区间」后，每次开摄像头在区间内随机取一个时间，不固定 |
| 实时画面高斯模糊 | 0 到 100% | 黑屏结束后叠加，0 是不模糊 |
| 最大 FPS | 0 到 30 | 0 是不限；超出的帧用上一帧定格 |
| 分辨率降低 | 不降低，或 2 到 8 倍 | 每 N×N 个源像素合成 1 个，有效分辨率变成原来的 1/N，画面出现马赛克 |

随机区间按 0.5 秒一档调整，最低不会超过最高；从旧版固定延迟切过来时会自动在原来数值附近展开一个 ±3 秒的区间。每次抽中的延迟会记进 `%ProgramData%\DefinerC\dmft.log`。

摄像头列表里点一个摄像头就能看实时预览。预览走的是和其他程序完全相同的管线，所以你看到的就是别人看到的：受保护的摄像头在预览里也会先黑屏、再模糊。

「暂停保护」打开后，从下一次打开摄像头起画面直接放行，不黑不模糊。「开机自动启动」写的是当前用户的 Run 键，不需要管理员权限。

托盘图标长得像 Win10「你的位置正在使用中」的同心圆图标，悬停文字也是「你的位置正在使用中」，默认收在任务栏右下角的隐藏图标区（`^` 展开才看得到），不占常驻托盘位置。连续左点二十次才会打开主界面（间隔超过 10 秒重新计数），右键菜单只有暂停或恢复保护、退出；从托盘退出程序，保护照样生效。

## 提示方式

「提示方式」那一组里是几个独立的勾选项，可以只开一个，也可以同时开几个，都不会抢焦点、不会打断你正在做的事。

| 提示 | 表现 | 隐蔽程度 |
|---|---|---|
| 屏幕红色警示 | 屏幕左上角闪红色感叹号，摄像头开着时留一个淡红点 | 明显，别人一眼能看出 |
| 伪装坏点 | 屏幕中间偏右多一个两像素的灰色小点，看着像屏幕坏点 | 极高，只有你知道位置 |
| 提示音 | 摄像头刚被打开时响一声钉钉 Ding，像聊天软件收到消息 | 高，但会出声 |
| 伪装系统通知 | 右下角弹一条显卡驱动更新、输入法词库同步之类的气泡 | 高，但会出现在通知列表里 |
| 系统音量浮层 | 摄像头刚被打开时，Windows 原生音量条闪一下，音量数值不变 | 极高，看着像有人碰了一下静音键 |

音量浮层走的是 Windows 自己的静音键，Win10 在左上角、Win11 在屏幕中下，不归程序绘制，也不留通知记录；系统本来就是静音时会跳过，不会让公共电脑突然出声。

声音和通知只在摄像头刚被打开的那一下触发一次，之后不再重复；摄像头反复开关时最短隔三秒才再响。默认的「钉钉 Ding 提示音」会先找本机已安装的钉钉，直接播放钉钉目录里的 `ding.wav`；机器上没装钉钉时，改播一段按同一组频率和节奏（700 Hz + 1050 Hz 两声，间隔 0.26 秒）合成的近似音。另外还能选 Windows 自带的设备连接音，或填自己的 `.wav` 路径。

伪装类提示的思路是让别人以为那是系统或聊天软件的消息，所以在公共电脑上别指望它醒目。托盘图标和悬停文字固定伪装成 Win10 的位置使用指示，不会跟着摄像头状态变。

选择存在 `%ProgramData%\DefinerC\alerts.json`，和摄像头参数分开。

操作按钮那一行：「安装保护…」给这台电脑的每个摄像头装上保护，「卸载保护并退出」移除保护并关闭程序，「刷新」重新读一遍状态，「预览指示器」在屏幕左上角演示一遍黑屏警告，「退出」只关程序、不动保护。前面两个要管理员确认。

## 卸载

不能只删 `C:\DefinerC` 文件夹。保护本体是一个注册在 HKLM 里的 COM 类，同时挂在每个摄像头的 `CameraDeviceMftCLSIDChain` 上，删掉文件夹会留下一个指向不存在 DLL 的注册项，摄像头可能直接打不开。

正确做法是点主界面的「卸载保护并退出」，或者手动跑一次：

```powershell
powershell -ExecutionPolicy Bypass -File C:\DefinerC\scripts\dmft-uninstall.ps1
```

两条路都会弹一次 UAC。卸载会把摄像头链恢复成安装前的样子，之后才该删文件夹。你的参数设置和日志会保留。

## 自动更新

程序启动 30 秒后开始查更新，之后每小时查一次。整个过程没有窗口、没有通知、界面上也没有更新按钮，失败只往 `%TEMP%\DefinerC-update.log` 写一行。

只有一种情况会弹窗：更新包里的 DMFT DLL 和已装的不一样。替换 DLL 要写注册表并重启相机服务，这个躲不开 UAC，所以会弹一次让你确认。摄像头正在被使用时，更新顺延到下一次检查。

更新包只校验 SHA256，没有离线签名。想防托管被篡改的话，这是个该补的洞。

调试用：`DEFINERC_NO_UPDATE=1` 关掉后台检查，`DEFINERC_UPDATE_URL` 指向自定义的 `manifest.json`。

## 已知问题

- MJPG 压缩帧没法原地改写。这种格式下黑屏期是丢帧而不是涂黑；DMFT 会优先协商同尺寸的未压缩格式，但相机只给 MJPG 时就没办法。
- 触屏手势和低分辨率窗口的收口没有在真机上完整验证过。
- `dmft-harness` 的第二轮像素判定会报 `live frame 0.00s after the first frame`，DMFT 自己的日志是正常的，判定逻辑还没查。

## 从源码构建

需要 Rust 工具链和 Windows SDK。

```powershell
cargo test -p definerc-core
cargo test -p definerc
cargo build --release -p definerc -p definerc-dmft
```

打包便携目录和 zip：

```powershell
cp target/release/definerc_dmft.dll dist/dmft/definerc_dmft.dll
powershell -NoProfile -ExecutionPolicy Bypass -File scripts\dev\make-package.ps1 -Profile release
```

生成发布目录（`install.ps1` + `manifest.json` + 版本化 zip + `_headers`）：

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File scripts\dev\make-release.ps1
```

## 目录

```
crates/definerc        WinUI 3 托盘主程序
crates/definerc-core   配置、画面处理、日志等共享代码
crates/definerc-dmft   设备 MFT 的 COM 实现
crates/cam-probe       相机参考客户端，用来做黑帧统计
crates/dmft-harness    DMFT 回归测试工具
scripts/               安装、卸载、状态查询与发布脚本
```

日志都在后台文件里：`%TEMP%\DefinerC-ui.log`、`DefinerC-update.log`、`DefinerC-preview.log`，以及 `%ProgramData%\DefinerC\dmft.log`。参数存在 `%ProgramData%\DefinerC\settings.json`。

## 想改代码

架构说明、踩过的坑、测试方法都写在 [AGENTS.md](AGENTS.md) 里，动手前先看它。贡献流程见 [CONTRIBUTING.md](CONTRIBUTING.md)，版本变化见 [CHANGELOG.md](CHANGELOG.md)。

## 许可证

MIT，见 [LICENSE](LICENSE)。
