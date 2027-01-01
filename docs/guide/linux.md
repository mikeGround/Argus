# Linux 版

本页面向 Linux 用户，说明 Linux 版的安装、去除的功能、特权服务与已知限制。Linux 版与 Windows 版使用同一套界面，未在本页列出的功能用法相同。

## 系统要求

| 项目 | 要求 |
| --- | --- |
| 处理器架构 | x86-64 |
| 系统 | 使用 systemd 的发行版；从源码构建需要与 `.rust-version` 相符的 Rust |
| 图形 | 支持 Vulkan 或 OpenGL 的驱动；Wayland 或 X11 桌面；在 Wayland 上使用桌面监控需要 XWayland |
| 可选组件 | UDisks2（磁盘健康）、polkit 的 `pkexec`（特权服务与以 root 运行）、NVIDIA 驱动附带的 NVML（NVIDIA 显卡读数） |

AppImage 需要 glibc 2.39 或更高版本，即 Ubuntu 24.04 及同期的发行版。

主要面向 AnduinOS 2.1.1（GNOME）与最新的 CachyOS（默认使用 KDE Plasma）。目前仅在 AnduinOS 2.1.1 的 Wayland 会话中实测。

## 安装

Linux 版只支持当前用户安装，不需要 root 权限。先从源码构建，再运行安装脚本：

```bash
node scripts/build.mjs
scripts/install-linux.sh
```

构建所需的软件包如下：

| 发行版 | 安装命令 |
| --- | --- |
| AnduinOS、Ubuntu | `sudo apt install build-essential pkg-config libxcb1-dev libxkbcommon-dev libxkbcommon-x11-dev libfontconfig1-dev libwayland-dev nodejs` |
| CachyOS、Arch Linux | `sudo pacman -S --needed base-devel libxcb libxkbcommon libxkbcommon-x11 fontconfig wayland nodejs` |

程序安装到 `~/.local/opt/argus`，并添加应用菜单项与 `~/.local/bin/argus` 链接。重新构建后再次运行脚本即可更新。运行 `scripts/install-linux.sh --uninstall` 可卸载程序，设置与历史记录保留在 `~/.config/dev.argus.taskmanager` 与 `~/.local/share/dev.argus.taskmanager`。

### 生成 AppImage

AppImage 是可直接运行的单个文件，不需要安装。生成时需要 `mksquashfs` 与 AppImage 运行时，运行时的下载地址由脚本给出，文件摘要不符时不会使用：

```bash
curl --fail --location --output runtime-x86_64 "$(node scripts/appimage.mjs --runtime-url)"
node scripts/appimage.mjs --runtime runtime-x86_64
```

结果位于 `target/appimage`。AppImage 要求的 glibc 不低于构建所用系统的版本，因此供其他电脑使用的文件应在较旧的系统上构建。

### 选择窗口系统

在 Wayland 会话中，Argus 的主窗口、工具窗口与对话框均为原生 Wayland 窗口，收起到托盘与重新调到前台也经 Wayland 完成。只有桌面监控及其卡片经 XWayland 显示，因为 Wayland 不允许程序决定窗口的位置。未开启桌面监控时，Argus 不经 XWayland 显示任何窗口。

主窗口与工具窗口自行绘制边框、阴影与圆角，最大化或贴靠屏幕边缘时，对应的角为直角。

主窗口的位置由桌面决定：再次打开或从托盘恢复时，保留的是大小与最大化状态，不是位置。

在 X11 会话中，全部窗口均为 X11 窗口，位置也会恢复。保存的位置不在任何显示器上时，窗口移到最近的显示器内。将环境变量 `ARGUS_X11` 设为 `1`，可在 Wayland 会话中让全部窗口经 XWayland 显示，从而恢复窗口位置。

### 全局快捷键

在 X11 会话中，全局快捷键直接向 X 服务器注册。在 Wayland 会话中经桌面的 GlobalShortcuts 门户注册，GNOME 48 与 KDE Plasma 6 及更高版本均支持。首次经门户注册某个组合时，桌面会询问是否允许；拒绝后可在**设置 → 快捷键**中重试或更换组合。

## 去除的功能

下列功能在 Linux 上没有对应的机制或可靠的数据来源，因此不在界面中显示。设置文件中与它们有关的值会保留，不影响使用。

### 系统集成

| 去除的功能 | 原因 | 替代做法 |
| --- | --- | --- |
| 替换系统任务管理器，用 Ctrl+Shift+Esc 打开 | 依赖 Windows 的映像劫持机制 | 使用 Argus 的全局快捷键，或在桌面设置中为 `argus` 指定快捷键 |
| 重启资源管理器 | Linux 没有对应的外壳进程，结束桌面进程可能会注销会话 | 无 |
| 任务栏监控，包括其样式、间距、分组与编辑窗口 | 桌面环境不提供向面板嵌入窗口的通用接口 | 托盘图标与桌面监控；桌面监控的编辑窗口可用 |
| 托盘悬停卡片（包括**悬停卡片提示**）与快捷面板 | 托盘由桌面绘制，不告知图标的位置 | 托盘菜单与提示文字 |
| 窗口置顶，包括主窗口与桌面监控 | 由桌面负责，Wayland 不允许程序自行置顶 | 标题栏右键菜单中的置顶选项；桌面监控始终位于其他窗口下方 |
| 云母材质与 Windows 强调色 | Windows 专有的窗口效果 | 主题与强调色设置 |
| 窗口淡入淡出 | 由窗口管理器负责 | 桌面的动画设置 |
| 实验性文字平滑模式 | 依赖 Windows 的 DirectWrite | 桌面的字体渲染设置 |
| **接通电源时，熄屏后继续记录** | 该选项针对 Windows 的现代待机 | 无需设置：熄屏后照常记录，直到系统睡眠 |
| 以管理员身份运行整个界面 | 图形程序不应以 root 运行 | [特权服务](#特权服务) |
| 应用内更新、安装程序与便携版清理 | 上游不发布 Linux 文件 | 重新构建后再次运行安装脚本 |

### 进程与规则

| 去除的功能 | 原因 | 替代做法 |
| --- | --- | --- |
| 效率模式、内存优先级与 CPU 集 | Windows 调度器专有 | 优先级（nice）、I/O 优先级与 CPU 相关性 |
| 数字签名、公司与发布者 | Linux 程序不含 Authenticode 签名与版本资源 | 查看程序路径与所属软件包 |
| 分页与非分页缓冲池、峰值提交大小 | 内核没有对应的统计 | 物理内存、专用内存与共享内存 |
| 进程检查中的**隐藏 ETW 句柄** | ETW 是 Windows 的事件跟踪机制 | 按类型筛选与**隐藏无名称句柄** |
| “其他”I/O 与每进程磁盘操作次数 | 内核不统计 | 磁盘读写字节数 |
| 内存转储文件 | 由系统的核心转储机制负责 | `gcore` 或 `coredumpctl` |
| 释放工作集与清空备用列表 | 需要特权，且内核会自行回收 | 无 |
| 窗口标题、“未响应”状态与按窗口选取进程 | Wayland 不向程序提供其他程序的窗口 | 按名称、PID 或路径搜索 |
| 以其他用户、SYSTEM 或 TrustedInstaller 身份运行新任务 | 后两者是 Windows 的账户，前者需要对方的密码 | 以当前用户运行，或经 `pkexec` 以 root 运行 |

### 服务、连接与硬件

| 去除的功能 | 原因 | 替代做法 |
| --- | --- | --- |
| 删除服务与“自动（延迟启动）” | 服务单元属于软件包，systemd 没有延迟启动类型 | 启动、停止、启用与停用 |
| 打开服务控制台 | Windows 专有的程序 | `systemctl` |
| 内核传感器（PawnIO），包括直接读取主板监测芯片，以及异常中断后跳过探测的说明 | PawnIO 是 Windows 驱动 | hwmon 提供的[主板读数](#主板读数)与温度，以及 RAPL 功耗 |
| 处理器自身报告的核心电压、内存时序与完整的 SMU 读数，包括功耗与电流限制 | hwmon 不提供 | 驱动注明名称时，显示主板测得的 Vcore |
| 由 Argus 解读各厂商的 SATA 硬盘健康属性，以及 ATA 设备统计 | 直接读取硬盘需要 root | UDisks2 提供的磁盘健康 |
| DirectX 版本与显卡驱动日期 | Linux 没有对应的信息 | 驱动版本 |
| 驱动未报告的共享 GPU 内存 | 没有数据来源 | 专用 GPU 内存 |
| NPU 的内存容量、总内存与驱动日期 | 驱动不报告 | 利用率、物理位置与已用的共享内存 |

### 主板读数

主板的风扇、温度与电压来自内核的 hwmon 驱动，需要内核带有监测芯片对应的驱动：

- 风扇转速全部显示。驱动注明接口时，编号旁列出接口名，例如 `CPU_FAN`。
- 温度与电压只显示驱动注明名称的输入，例如 Vcore、+12 V 与 CPU 插座温度。未注明名称的输入无从判断用途与分压，因此省略。

### NPU 读数

已用的共享内存需要 Intel NPU 驱动（`intel_vpu`）提供 `npu_memory_utilization`，没有时不显示该项。随内核提供的驱动没有单独的版本号，**驱动版本**显示“—”。

### 资源等待时间

性能页的 CPU、内存与磁盘页列出**等待 CPU**、**等待内存**与**等待磁盘**：两次采样之间，至少有一个程序在等待该资源的时间占比。指针悬停在数值上，可查看说明，以及所有活动程序同时等待内存或磁盘的时间占比。磁盘一项按全部磁盘合计，各磁盘页显示的数值相同。

历史页也记录这三项读数。数据来自内核的压力阻塞信息（PSI，`/proc/pressure`），不需要 root，但内核须启用 `CONFIG_PSI`，且未以 `psi=0` 启动；不满足时不显示，也不记录。Windows 不提供对应的数据，因此 Windows 版没有这些读数。

### AI 访问

[AI 访问](settings/ai-access.md)的工具与 Windows 版相同，以下内容有所不同：

- `get_overview` 另含 `pressure`，即[资源等待时间](#资源等待时间)。
- `get_process` 不含签名、发布者、完整性级别、窗口标题、效率模式与内存优先级。`elevated` 表示进程以 root 运行。
- `inspect_process` 的 `handles` 列出文件描述符的编号、类型与打开方式，`modules` 列出程序与动态库。线程只有状态，没有等待原因与起始地址。
- `find_file_users` 接受本机上的绝对路径，例如 `/home/user/report.odt`，不接受含 `..` 的路径。`/net` 等由 autofs 按名称挂载的文件夹也不接受，以免查询时连接其他计算机。
- 安装特权服务后，`inspect_process`、`find_file_users` 与 `list_connections` 包含其他用户的进程。没有它时，只能读取其他用户进程的线程。

Argus 与客户端经当前用户的 Unix 套接字通信，其他普通用户无法连接。

## 特权服务

特权服务 `argus-helperd` 是可选组件，默认不安装。没有它时，Argus 读取不到其他用户进程的程序路径、磁盘读写、网络连接、打开的文件、已加载的库与 GPU 占用，也不能管理这些进程，并且不能断开 TCP 连接。查找占用文件的进程时，结果下方会注明无法访问的进程数。

在**设置 → 权限**中安装或卸载该服务，系统会经 polkit 请求管理员授权。安装后，服务提供以下操作：

- 读取其他用户进程的程序路径与 I/O 计数，以及套接字所属的进程。
- 在其他用户的进程中查找占用指定文件或文件夹的进程，并读取其在 AMD 与 Intel 显卡上的占用。
- 列出其他用户的进程打开的文件与已加载的库，只有名称，不含内容。
- 断开任意进程已建立的 TCP 连接，支持 IPv4 与 IPv6。
- 读取处理器能耗计数与内存模块信息。
- 向进程发送结束、暂停与继续信号，以及调整优先级、I/O 优先级与 CPU 相关性。

> [!WARNING]
> 服务只核对账户，不核对程序：以该账户运行的任何程序都能使用上述操作。只在个人账户上安装。

服务不执行请求中给出的命令，也不打开请求中给出的路径，只将其与内核给出的路径比较。它拒绝操作 1 号进程、内核线程与自身，并在操作前核对进程的启动时间，避免 PID 复用造成误操作。断开连接需要 `CAP_NET_ADMIN` 权限，并与系统共用网络命名空间；systemd 单元仍禁止服务打开 IPv4 或 IPv6 套接字。

更新 Argus 后，如果已安装的服务版本较旧，**设置 → 权限**会提示更新。更新之前，较旧的服务继续提供原有操作。

## 已知限制

以下情况由数据来源或桌面环境决定：

- 每进程网络流量只包括 TCP。两次采样之间打开又关闭的连接不会计入。
- 在 AMD 与 Intel 显卡上，没有特权服务时无法读取其他用户进程的 GPU 占用。
- 磁盘健康以 UDisks2 的解释为准，部分厂商属性不显示。
- 处理器能耗计数通常只有 root 能读取。没有特权服务时不显示功耗。
- 多处理器电脑按插槽显示温度，仅限 Intel 处理器（`coretemp` 驱动）。
- 查找残留进程时，只有在 Argus 运行期间失去父进程的进程才会计入。Linux 会立即为这些进程指定新的父进程，此前的情况无从得知。
- 托盘图标需要桌面支持 StatusNotifierItem。GNOME 需要 AppIndicator 扩展。
- 计划任务来自 systemd 定时器，可以启用与停用，不能删除。

AMD 与 Intel 显卡、NPU、电池、多处理器电脑以及 KDE 桌面（包括 CachyOS）已有实现，但尚未在实机上验证。
