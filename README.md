# SZU 校园网保活（Rust 核心与 GPUI Kit 界面）

这是 `vendor/szu-campus-keepalive` 的 Rust 核心逻辑复刻，并提供一个基于 Longbridge `gpui-kit` 的原生桌面界面。界面不包含 vendor 的 Web 面板，直接在同一个 GPUI 窗口中展示概览、账号设置和运行日志。

## 编译

需要 Rust/Cargo；界面基于 `gpui-kit` 0.12，Linux 原生构建还需要图形、字体开发库（Fontconfig、FreeType、X11 / Wayland 等）。Debian/Ubuntu 可先装：

```bash
sudo apt install build-essential pkg-config libfontconfig1-dev libfreetype6-dev \
    libxkbcommon-dev libxkbcommon-x11-dev libwayland-dev
```

Arch 对应安装 `base-devel pkgconf fontconfig freetype2 libxkbcommon wayland`。缺 fontconfig 的 pkg-config 文件时，`yeslogic-fontconfig-sys` 会让构建直接失败，装上开发包即可，或临时用 `RUST_FONTCONFIG_DLOPEN=1` 绕过。

开发与自测都用 debug 构建（`[profile.dev]` 设了 `opt-level = 3`，行为接近 release、构建更快）；release 只用于分发。

### Linux 原生

```bash
cargo build --bins               # 产出 target/debug/szu-net-{engine,ui,setup}
cargo run --bin szu-net-ui       # 启动界面（服务未安装时会提示后台服务未运行）
cargo build --release --bins     # 分发用，产物在 target/release/
```

排障时加 `--features http-dump` 编译（例如 `cargo build --bins --features http-dump`）：每个认证请求的状态码、地址（密码参数已脱敏）和完整响应正文都会写进运行日志，并追加一份到 `http-dump.log`。

改了 `src/bin/szu-net-ui.rs` 的事件处理后先跑 `tools/check-ui-thread.sh`：它检查界面进程里没有会泵消息的同步 Win32 调用（Windows 构建脚本会自动跑）。

### Windows 交叉编译（标准 Linux）

不需要 WSL / Windows SDK。需要 Rust 的 `x86_64-pc-windows-gnu` 目标、`mingw-w64` 的 `x86_64-w64-mingw32-gcc` / `x86_64-w64-mingw32-windres` 和 `python3`：

```bash
rustup target add x86_64-pc-windows-gnu
# Debian/Ubuntu: sudo apt install mingw-w64 python3
# Arch: sudo pacman -S mingw-w64-gcc python
./tools/build-windows.sh
```

脚本会依次编译三个二进制并打包出 `dist/SZU-Setup.exe`（安装器 + 内嵌的引擎与界面）；产物二进制在 `target/x86_64-pc-windows-gnu/release/szu-net-*.exe`。Windows 的系统 DLL 和运行库由目标 Windows 系统提供。

GPUI Kit 的 Release 构建要嵌入 DirectX 着色器字节码，而它自带的构建脚本只在 Windows 上调用 `fxc.exe`。Linux 交叉编译用的字节码已随仓库放在 `tools/gpui-shaders/`（`gpui-pre-windows` 0.3.15 的 `shaders.hlsl` 用 Windows SDK `fxc /O3` 生成，`manifest.json` 记录了源文件哈希和产物哈希）；脚本先正常编译，发现缺 `shaders_bytes.rs` 时把它解压进 Cargo 的 OUT_DIR 再重跑。升级 `gpui-kit` / `gpui-pre-windows` 后需要按新版本 shader 重新生成这份字节码，见 `tools/gpui-shaders/README.md`。

## 运行

界面按登录来组织：在登录卡片里填校园网账号密码，点“登录”即开始保活；认证区域、检查间隔（0.5～1440 分钟）、连续失败次数（3～10）、失败冷却（10～60 分钟）和开机自启动收在“设置”里。**设置分两层**：保活参数（区域、间隔、失败次数、冷却）与账号无关，保活运行中也能改——运行面板里展开“设置”改完点“应用修改”，引擎会用新参数重开一轮；账号密码只能在登录时给，运行中要改得先注销。系统集成（后台服务启停、服务随系统启动、托盘随登录启动）任何时候都能改，其中“停止服务”要点两次确认，因为它会真的中断保活。运行状态占满同一个窗口，显示认证状态、外网连接和运行日志，点“注销”只停止保活并回到登录界面，不会让账号从校园网下线。状态值都是枚举，没有散落的字符串：网关是 `Portal`，检查结果是 `CheckState`，外网连通性是 `InternetState`，登录失败原因分 `ErrorKind`（可重试 / 需人工处理）。排障时可以带 `--features http-dump` 编译：每个认证请求的状态码、地址（密码参数已脱敏）和完整响应正文都会写进运行日志，并追加一份到 `http-dump.log`（与 `settings.json` 同目录，超过 8 MiB 从头重写）。运行日志保留最近 200 条、单条最多 16 KiB，点任意一行可复制该行（复制成功在底部弹一个 1.6 秒的提示，不写进日志），标题栏的“导出”会把全部日志另存到指定文件。

密码默认只存在本次进程的内存里。勾选“记住账号密码”后，只有在点“登录”的那一刻才会写入 Windows Credential Manager 或 Linux Secret Service，不写进设置文件；取消勾选再登录会删除系统凭据。注销、自动暂停和检查失败都不会再碰凭据库。Linux 桌面需运行 Secret Service；凭据库不可用时登录会失败并提示，取消勾选后即可仅本次使用。

登录卡片的“设置 → 登录时启动托盘”还能让托盘随登录出现。Windows 使用当前用户 Run 注册表项，Linux 使用 XDG autostart `.desktop` 项。

**分发形态**：一个安装包 `SZU-Setup.exe`，装出两个互不相干的二进制：

| 文件 | 角色 |
|---|---|
| `szu-net-engine.exe` | 后台引擎，由 SCM 托管为服务，无界面、不链接 GPUI |
| `szu-net-ui.exe` | 界面：托盘常驻 + 按需窗口；`--autostart` 时只留托盘 |
| `szu-net-setup.exe` | 安装器本体（约 0.35 MB，不含负载）：以后卸载直接跑它 |

三个二进制都带同一个图标（`res/app.ico`，`build.rs` 用 windres 嵌 `.rsrc`），资源管理器里能直接认出来；MSVC 目标上没有 windres，会跳过图标并在构建时打一行 warning。

安装器把这两个文件写到 `C:\Program Files\SZU Network Keepalive\`，并额外留一份自己的本体（只写负载之前的那一段，所以是 0.35 MB 而不是 17 MB 的整包），这样以后卸载直接运行安装目录里的 `szu-net-setup.exe --uninstall`，不必再找当初下载的文件；用这份本体执行安装会因为缺少内嵌负载而报错，属预期行为，并把引擎注册成服务；**开机自启动不归安装器管**，由界面「高级设置 → 开机自启动」按用户写 HKCU 的 Run 项（指向 `szu-net-ui.exe --autostart`），不想随登录启动就别开。Run 项里存的是绝对路径，所以升级换了文件名或目录后旧值会失效（注册表里还在，但指向的文件没了）；界面启动时会检测这种“指向别处”的项并按原意图改写到当前位置，并在日志里写一句。安装包是**自解压**的：打包脚本把两个二进制追加到安装器末尾，用 24 字节尾部记录（魔数 `SZUNPKG1` + 两段长度）描述位置，安装器从自身文件里读出来写盘，不需要解压库，也不需要旁边再放文件。`--uninstall` 停服务、删服务、删安装目录和机器级数据。安装器还兼着服务的管理命令：`--service-stop` / `--service-start`（停/启服务）和 `--service-manual` / `--service-auto`（服务是否随开机自动启动），都需要管理员；界面上「设置 → 后台保活服务」的“停止服务 / 启动服务”和“服务随系统启动”开关就是提权调用它们。

引擎与界面只通过本机回环 IPC 说话，界面连不上引擎时不会自己把它拉起来，而是照常开窗并提示“后台服务未运行”。托盘菜单的“登录”用已保存的账号密码直接开始保活，不需要打开窗口。

界面与引擎之间是**本机回环 TCP + 一次性票据**：引擎监听 `127.0.0.1` 的临时端口，把端口和 32 字节票据写进 `engine.endpoint`（服务模式下在机器级目录，普通用户只读），界面连上后首行出示票据才开始收状态；没这道票据就没法驱动引擎。选 TCP 而不是命名管道/Unix socket，是为了不用为两个平台各写一套 FFI，且能端到端测试。

唯一性按角色各一把锁，都在配置目录里，与 exe 路径和版本无关：引擎用 `instance.lock`（只有一个引擎，换新版本也一样），界面用 `ui.lock`（同时只开一个窗口）。锁由系统持有，进程崩溃也会自动释放。托盘菜单可打开主界面、立即检查、登录/注销和退出——退出只退出界面，服务由服务管理器停。若上次没有注销，引擎一启动（无论是开机自启还是被界面拉起）就会直接恢复保活——退出不改保活状态，只有“注销”才会保存停止状态。忘了勾“记住账号密码”时，重启后没有密码可用，程序会回到登录卡片并提示重新登录。每次启动的阶段（窗口、托盘、是否恢复保活）和崩溃信息都追加到 `startup.log`（与 `settings.json` 同目录，超过 256 KiB 从头重写），开机自启没效果时可查这个文件。

Linux 没有安装器，把引擎二进制交给 systemd（`/etc/systemd/system/szu-keepalived.service`）：

```ini
[Unit]
Description=SZU campus network keepalive
After=network-online.target
Wants=network-online.target

[Service]
Type=simple
ExecStart=/usr/local/bin/szu-net-engine
Restart=always
RestartSec=5

[Install]
WantedBy=multi-user.target
```

把 release 版的 `szu-net-engine` 放到 `/usr/local/bin/`，再 `sudo systemctl enable --now szu-keepalived`；日志在 `/var/lib/szu-network-keepalive/service.log`，也可以 `journalctl -u szu-keepalived`。界面仍是 `szu-net-ui`。

**安装**：双击 `SZU-Setup.exe`（会弹 UAC）。它把 `szu-net-engine.exe` 和 `szu-net-ui.exe` 写到 `C:\Program Files\SZU Network Keepalive\`，把引擎注册成自动启动的服务（延迟启动、失败重启 5/15/60 秒），并在**公共桌面**和「所有用户」的开始菜单里各放一个「SZU 校园网保活」快捷方式（指向 `szu-net-ui.exe`），同时写一条 `HKLM\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\SzuNetworkKeepalive`（`src/programs.rs`，走注册表 API 而不是 `reg.exe`），所以「设置 → 应用 → 已安装的应用」里能直接看到并卸载。它**不写开机自启动项**：装完后手动运行一次 `szu-net-ui.exe`，在「设置 → 登录时启动托盘」里打开，才会随登录启动托盘（HKCU Run，按用户）。卸载：`SZU-Setup.exe --uninstall`（或在「设置 → 应用」里点卸载），会停服务、删服务、删卸载条目与快捷方式、删掉界面写的 HKCU 自启动项、删安装目录，并清掉 `C:\ProgramData\szu-network-keepalive`（里面有加密保存的校园网密码）。升级就是再跑一次安装包：它会先停服务和界面再覆盖文件——停不下来时（旧版本收不到停止信号会卡在 STOP_PENDING）先撤掉失败重启策略、直接结束引擎进程，再退避重试写文件。安装目录里那份 `szu-net-setup.exe` 副本放在最后写，写不进去（比如旧实例还挂在消息框上攥着自己）只记一行日志、不影响安装结果。从「设置 → 应用」卸载时跑的是安装目录里那份副本，而它正占着要删的目录——Windows 不允许删除运行中的 exe，所以卸载会先把本体复制到 `%TEMP%\szu-network-keepalive-uninstall\szu-net-setup.exe`、提权启动它、原进程退出，由临时副本删干净后再把自己删掉。安装器的每一步都写进 `C:\ProgramData\szu-network-keepalive\startup.log`，装不上时看它比看弹窗有用。

命令行等价物：`szu-net-setup.exe --install|--uninstall [--quiet]`。

**服务的启停**：安装之后服务随开机（延迟）自动启动，所以不需要任何人登录就能保活。界面「设置 → 后台保活服务」有两个动作：**停止服务 / 启动服务**（只影响这台机器上正在跑的保活，重启电脑后按启动方式恢复），和 **服务随系统启动** 开关（对应 SCM 的自动 / 手动启动方式，关掉后开机不再自动保活）。两者都要改系统服务，所以每次点击都会弹一次 UAC——界面是普通用户进程，它提权调用安装目录里的 `szu-net-setup.exe --service-stop|--service-start|--service-manual|--service-auto`，然后轮询服务状态刷新显示；服务重新起来后界面会自动重连，不用重启界面。

**服务模式**（`szu-net-engine.exe`）：以 SYSTEM / root 运行，配置、凭据、日志、IPC 端点都放在机器级目录（Windows `%ProgramData%\szu-network-keepalive`，Linux `/var/lib/szu-network-keepalive`），开机即起、不需要任何人登录，所以能赶在用户登录前完成校园网登录。密码不再进凭据管理器（那是按用户加密、登录后才解锁的），而是由服务自己保存：Windows 用 DPAPI-NG，保护描述符限定 `SID=S-1-5-18`（仅 SYSTEM 可解），普通用户即使读到密文也解不开；Linux 上是 0600 的 root 文件。管理员仍然可以接管服务拿到明文——这是本机权限模型的上限。

有些机器上 DPAPI-NG 会直接失败（`NCryptProtectSecret` 返回 `NTE_ENCRYPTION_FAILURE` 0x80090034）。这时按 `SID=S-1-5-18` → `LOCAL=user`（同样只有 SYSTEM 能解）→ **受限明文** 三级降级，最后一级靠 `secret.bin` 的 DACL 兜底（只给 SYSTEM 与管理员，普通用户读不到），并在 `startup.log` 里记一行。服务每次启动都会自检并把实际使用的方案写进 `startup.log`：`密码保护：DPAPI-NG (SID=SYSTEM)` 是最理想的状态。

服务模式下的日志落在机器级目录的 `service.log`（滚动：`service.log` + `.1` + `.2`，各 1 MiB，总占用固定 3 MiB），普通用户可读不可改，界面里的“日志”页显示内存里最近 200 条。装好服务后，用户级引擎不会再启动，避免两条保活同时跑。

版本：`Cargo.toml` 的 `version` 编进程序（标题栏、托盘提示、`startup.log`），并随每份状态快照里的 `State.version` 发给界面。界面拿它跟自己比，不一致就在窗口顶部挂一条红色提示“界面 vX 与后台引擎 vY 版本不一致”——服务和界面现在是两个进程、可能来自不同次构建（服务装在 `Program Files`，界面可能刚下载了新版本），这条提示是唯一能提前发现错配的地方。

内部结构：`src/session.rs` 是与界面无关的会话引擎——界面只发命令（登录、恢复、立即检查、注销、记一条日志、清空日志），引擎回状态快照（是否保活、是否在检查、最近结果、日志、错误）。凭据读写、`settings.json`、退避策略、保活线程都在引擎里，托盘和窗口在 `szu-net-ui`；`src/ipc.rs` 负责两者之间的传输，`src/bin/` 下的三个入口只做角色分发、输入校验和渲染。

## 核心流程

1. 查询所选区域的认证状态；自动模式会先分别查询教学区和宿舍区。
2. 状态接口有在线记录就不再登录；接口按请求来源 IP 返回本机会话，所以不需要、也不会去注销或替换别的会话。
3. 确认没有在线记录后，教学区按 Srun challenge、HMAC-MD5、xencode/`{SRBX1}`、SHA-1 校验流程登录；宿舍区根据网关返回的 `login_method` 使用相应 Dr.COM 协议。
4. 登录响应只代表请求被接受：随后重新查询在线状态，最多确认 3 次，核对登录 IP。
5. 账号/密码错误等需要人工处理的响应会暂停本轮自动重试；普通网络错误则下个周期再检查。

   自动模式下两个认证网关都可达，但只有当前区域的那个接受登录。程序记住上次登录成功的区域并优先尝试；同一区域连续失败达到设定次数后按设定的冷却时间停止尝试，避免反复提交密码。两个区域都在冷却时会清空冷却各试一次，避免换区域后长时间不恢复。

   `chkstatus` / `rad_user_info` 都是按**请求来源 IP** 返回会话（同一时间两台设备在线时，各设备只能看到自己那条）。返回的 `uid` 是校园卡卡号，与登录用的学号一一对应但接口里拿不到学号，所以账号不参与判定：状态接口有记录就当在线，没有才登录。借道别的设备（手机或另一台机器做热点共享）时也一样——流量既然已经通过那条会话出去，本机就已经在线，不需要再区分会话是不是本机登录的。保活等待期间由系统事件触发提前检查：Windows 用 `PowerRegisterSuspendResumeNotification` 监听休眠恢复、`NotifyIpInterfaceChange` 监听接口变化；Linux 用 logind 的 `PrepareForSleep` 信号和 netlink 的路由/地址事件。这些事件和“立即检查”按钮（或托盘同名项）都会打断等待；事件不可用时每 500 ms 还会比较墙钟与单调钟作为兜底。等待结束时能分辨出原因，日志会写“网络发生变化，提前检查”“系统从休眠中恢复，提前检查”或“到达检查间隔，开始下一轮检查”。一次重连会在几秒内连发链路、地址、路由多个事件，所以从第一个事件起有 10 秒合并窗口（`EVENT_SETTLE`）：窗口内到达的事件先攒着，合并成窗口结束时的**一次**提前检查，“立即检查”不受这个窗口限制。唤醒或网络变化触发的检查如果所有认证站点都只在传输层失败（DNS、无路由、连接超时），会按 5/10/15/20 秒线性退避重试，20 秒档最多再重试 2 次（连同 20 秒档共 6 次重试），期间不提交登录，也不把传输失败记入区域冷却；重试耗尽才报认证入口不可达。请求失败时日志会保留超时/域名解析/无法连接等具体类别。
6. 外网连通性单独探测，不把外网探测结果当成校园网认证结果。

教学区直接实现共享核心中的 Srun 协议；vendor 的 Linux 桌面版另外使用学校官方 `portal` 可执行文件进行教学区认证。学校调整认证页面或协议时，Rust 版本也可能需要更新。

## 许可证

本项目采用 GNU General Public License v3.0（`GPL-3.0-only`），完整条款见 [LICENSE](LICENSE)。

## 验证

```bash
cargo fmt --all -- --check
cargo test --all-targets
cargo clippy --all-targets -- -D warnings
```

Windows 包的打包/解包可以在这台机器上验证（不需要 Windows）：`cargo build --bins` 后把三个二进制按自解压格式拼起来，跑 `--extract-to <dir>`，再和原始文件 `cmp`——三段都应逐字节一致。

其中 Srun 加密及登录参数测试使用 vendor Python 实现生成的已知结果对照，不会连接认证服务器。
