# SZU 校园网保活（Rust 核心与 GPUI Kit 界面）

这是 `vendor/szu-campus-keepalive` 的 Rust 核心逻辑复刻，并提供一个基于 Longbridge `gpui-kit` 的原生桌面界面。界面不包含 vendor 的 Web 面板，直接在同一个 GPUI 窗口中展示概览、账号设置和运行日志。

## 运行

需要 Rust/Cargo，以及 GPUI Kit 所需的 Linux 图形、字体开发库（例如 Fontconfig、FreeType、X11 或 Wayland 开发包）。启动原生窗口：

```bash
cargo run --release
```

界面按登录来组织：在登录卡片里填校园网账号密码，点“登录”即开始保活；认证区域、检查间隔（0.5～1440 分钟）、连续失败次数（3～10）、失败冷却（10～60 分钟）和开机自启动收在“高级设置”里。运行状态占满同一个窗口，显示认证状态、外网连接和运行日志，点“注销”只停止保活并回到登录界面，不会让账号从校园网下线。排障时可以带 `--features http-dump` 编译：每个认证请求的状态码、地址（密码参数已脱敏）和完整响应正文都会写进运行日志，并追加一份到 `http-dump.log`（与 `settings.json` 同目录，超过 8 MiB 从头重写）。运行日志保留最近 200 条、单条最多 16 KiB，点任意一行可复制该行，标题栏的“导出”会把全部日志另存到指定文件。

密码默认只存在本次进程的内存里。勾选“记住账号密码”后，只有在点“登录”的那一刻才会写入 Windows Credential Manager 或 Linux Secret Service，不写进设置文件；取消勾选再登录会删除系统凭据。注销、自动暂停和检查失败都不会再碰凭据库。Linux 桌面需运行 Secret Service；凭据库不可用时登录会失败并提示，取消勾选后即可仅本次使用。

登录卡片的“高级设置”里还可启用“登录系统时启动”。Windows 使用当前用户 Run 注册表项，Linux 使用 XDG autostart `.desktop` 项。应用启动后会创建系统托盘图标；关闭窗口后窗口会真正销毁，进程继续驻留托盘，账号密码框内容、运行日志和保活状态都保留，点击托盘图标或菜单里的“打开主界面”重新打开窗口，只有托盘菜单的“退出程序”才会结束进程。以 `--autostart` 启动时不打开窗口，只创建托盘图标并在需要时恢复保活。托盘菜单可打开主界面、立即检查、登录/注销或退出程序。若上次退出前仍是登录状态，登录系统后会自动恢复保活；点“注销”会保存停止状态。

调试构建：`cargo build --release --features http-dump`。

GPUI 界面是 `gpui-kit` 0.12 版本组件实现。Linux 若提示缺少 `fontconfig`，请安装对应开发包后再编译。

Windows 交叉编译：正常 Release 构建需要 Windows SDK 的 `fxc.exe`。本项目提供 `tools/build-windows-wsl.sh`：脚本先尝试标准编译；如果 GPUI Kit 的 Release shader 生成器无法在 WSL 中直接启动 `fxc.exe`，它会通过 Windows SDK 从 WSL 调用编译器，生成 GPUI 所需的 DirectX shader 字节码后再构建：

```bash
./tools/build-windows-wsl.sh
```

也可用 `GPUI_FXC_PATH` 指定 SDK 中 `fxc.exe` 的 WSL 路径。产物位于 `target/x86_64-pc-windows-gnu/release/szu-network-keepalive.exe`；Windows 的系统 DLL 和运行库由目标 Windows 系统提供。

## 核心流程

1. 查询所选区域的认证状态；自动模式会先分别查询教学区和宿舍区。
2. 状态接口有在线记录就不再登录；接口按请求来源 IP 返回本机会话，所以不需要、也不会去注销或替换别的会话。
3. 确认没有在线记录后，教学区按 Srun challenge、HMAC-MD5、xencode/`{SRBX1}`、SHA-1 校验流程登录；宿舍区根据网关返回的 `login_method` 使用相应 Dr.COM 协议。
4. 登录响应只代表请求被接受：随后重新查询在线状态，最多确认 3 次，核对登录 IP。
5. 账号/密码错误等需要人工处理的响应会暂停本轮自动重试；普通网络错误则下个周期再检查。

   自动模式下两个认证网关都可达，但只有当前区域的那个接受登录。程序记住上次登录成功的区域并优先尝试；同一区域连续失败达到设定次数后按设定的冷却时间停止尝试，避免反复提交密码。两个区域都在冷却时会清空冷却各试一次，避免换区域后长时间不恢复。

   `chkstatus` / `rad_user_info` 都是按**请求来源 IP** 返回会话（同一时间两台设备在线时，各设备只能看到自己那条）。返回的 `uid` 是校园卡卡号，与登录用的学号一一对应但接口里拿不到学号，所以账号不参与判定：状态接口有记录就当在线，没有才登录。借道别的设备（手机或另一台机器做热点共享）时也一样——流量既然已经通过那条会话出去，本机就已经在线，不需要再区分会话是不是本机登录的。保活等待期间会比较墙钟与单调钟，检测到系统从休眠恢复时提前触发检查；“立即检查”按钮或托盘同名项也会立刻打断等待。
6. 外网连通性单独探测，不把外网探测结果当成校园网认证结果。

教学区直接实现共享核心中的 Srun 协议；vendor 的 Linux 桌面版另外使用学校官方 `portal` 可执行文件进行教学区认证。学校调整认证页面或协议时，Rust 版本也可能需要更新。

## 验证

```bash
cargo test --all-targets
cargo clippy --all-targets -- -D warnings
```

其中 Srun 加密及登录参数测试使用 vendor Python 实现生成的已知结果对照，不会连接认证服务器。
