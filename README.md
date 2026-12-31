<div align="center">

<img src="assets/shadowfilesync.svg" alt="ShadowFileSync Logo" width="80" height="80">

# ShadowFileSync

**更快、更现代、完全开源的 FreeFileSync 净室替代品**

用 Rust、CPUI 与 Jetpack Compose 编写，面向 Linux / macOS / Windows / Android 的跨平台文件比较与同步工具

[![Rust 1.89+](https://img.shields.io/badge/Rust-1.89%2B-B7410E?style=flat-square&logo=rust&logoColor=white)](https://www.rust-lang.org/)
[![License: MIT OR Apache-2.0](https://img.shields.io/badge/License-MIT%20OR%20Apache--2.0-2B6CB0?style=flat-square)](LICENSE-MIT)
[![Platforms: Linux | macOS | Windows | Android](https://img.shields.io/badge/Platforms-Linux%20%7C%20macOS%20%7C%20Windows%20%7C%20Android-4A5568?style=flat-square)](https://github.com/ShadowPower/ShadowFileSync/releases/latest)

[为什么选择 ShadowFileSync](#为什么选择-shadowfilesync) | [界面预览](#界面预览) | [性能对比](#性能对比) | [与 FreeFileSync 对比](#与-freefilesync-对比) | [净室开发原理](#净室开发原理) | [快速开始](#快速开始)

</div>

---

ShadowFileSync 是一款采用净室方式独立编写的跨平台文件比较与同步工具，提供桌面端、命令行与 Android 原生应用。它在兼容 FreeFileSync 任务配置与同步数据库的同时，带来了**数倍本地批处理提速**、**桌面与 Android 双向 TLS 1.3 加密设备联机**、**七种开发者忽略文件与 `CACHEDIR.TAG` 原生过滤**、**三平台零依赖 MTP 手机同步**、**远程文件编辑自动回写**以及**无捐赠版限制的 MIT / Apache-2.0 双重开源许可**。

![双栏比较与操作预览](docs/preview.png)

## 为什么选择 ShadowFileSync

- **全功能开源，没有捐赠版功能墙**：采用 `MIT OR Apache-2.0` 宽松双许可。多路并行、便携模式、邮件通知、命令行无头批处理、实时监视与设备联机全部开箱即用，不含捆绑推广组件。
- **快出数倍的原生 Rust 引擎**：桌面与命令行均为单个原生可执行文件，无浏览器内核开销，命令行批处理不依赖图形桌面会话。Linux 同环境实测对比 FreeFileSync 14.13，本地复制快 **1.6× – 6.5×**，内容比较快 **3.7× – 11.1×**，批量移动识别快 **1.4×**。
- **桌面与 Android 跨端联机，离线也能用**：桌面端（Linux / macOS / Windows）与 Android 端共用一套 Rust 同步与传输模块，支持局域网自动发现与 IP 直连互传（电脑 ↔ 电脑、电脑 ↔ 手机、手机 ↔ 手机）；Android 端同时提供本机离线文件夹同步。
- **懂开发者的智能过滤，不误删排除文件**：按原工具语法逐层读取 `.gitignore`、`.ignore`、`.rgignore`、`.dockerignore`、`.npmignore`、`.prettierignore`、`.eslintignore` 与标准 `CACHEDIR.TAG` 缓存标记；镜像删除目录时只移除空目录，目录内被排除的文件不会被连带清空。
- **本地、云端、局域网与手机多协议支持**：支持本地磁盘、网络共享、设备联机、FTP / 显式 FTPS、独立会话池 SFTP、Google Drive（含断点续传、共享盘与在线文档同步）以及三平台零 `libmtp`/`libusb` 依赖的原生 MTP 手机同步。
- **零门槛迁移 FreeFileSync，支持交替使用**：直接导入导出 `.ffs_gui`、`.ffs_batch`、`.ffs_real` 与 `GlobalSettings.xml`，支持读写 FreeFileSync v11 同步数据库，还能直接读取和恢复原版历史存档。

## 界面预览

### 桌面端

原生 Rust + CPUI 界面，支持浅色、深色与跟随系统主题，即时切换简体中文、English、繁體中文、日本語，并针对窄窗口自动收起次要列。

| 深色模式主界面 | 窄窗口自适应布局 |
| --- | --- |
| ![深色模式主界面](docs/dark.png) | ![窄窗口自适应布局](docs/compact.png) |

| 设备联机与跨端配对 | 目录概览与大小占比 |
| --- | --- |
| ![设备联机与跨端配对](docs/peer.png) | ![目录概览与大小占比](docs/overview.png) |

| 开发者忽略文件与缓存标记过滤 | 写后校验、目录锁与异常处理 |
| --- | --- |
| ![开发者忽略文件与缓存标记过滤](docs/filters.png) | ![写后校验、目录锁与异常处理](docs/execution.png) |

<details>
<summary>查看更多桌面端截图（模板批量改名、Google Drive、远程外部编辑回写、比较设置与自定义快捷键）</summary>

| 模板批量改名与操作预览 | Google Drive 连接与在线文档选项 |
| --- | --- |
| ![模板批量改名与操作预览](docs/rename.png) | ![Google Drive 连接与在线文档选项](docs/drive.png) |

| 远程文件外部编辑自动回写 | 比较方式与符号链接设置 |
| --- | --- |
| ![远程文件外部编辑自动回写](docs/remote-edit.png) | ![比较方式与符号链接设置](docs/comparison.png) |

| 自定义快捷键与离线检索 | |
| --- | --- |
| ![自定义快捷键与离线检索](docs/shortcuts.png) | |

</details>

### Android 端

原生 Jetpack Compose 界面，内置 Rust 同步与传输库（通过 JNI 调用），支持高刷新率流畅浏览、向导式文件夹同步与跨设备局域网直连。

| 局域网联机与手动直连 | 向导式同步方式配置 | 差异清单核对与一键同步 |
| :---: | :---: | :---: |
| <img src="docs/android-peer.png" alt="Android 设备联机界面" width="240"> | <img src="docs/android-sync.png" alt="Android 同步方式配置" width="240"> | <img src="docs/android-review.png" alt="Android 核对同步清单" width="240"> |

## 产品亮点

### 1. 桌面与 Android 跨端设备联机

- **加密直连与便捷配对**：局域网内自动发现同网段设备，也支持直接输入 IP（含 Tailscale、ZeroTier 等跨网段地址）连接。传输使用双向 TLS 1.3 加密与 Ed25519 设备指纹固定，首次配对核对 6 位数字与 3 组色块即可完成；任一侧移除已信任设备后，再次连接会自动引导重新配对。被控端可随时设为只读、限定共享根目录或断开连接。
- **低往返流水线传输**：扫描与忽略规则在文件所在设备上直接执行，比较期间双方实时展示双侧扫描进度与当前目录。小文件流式连续发送并在接收端并发落盘与校验，大文件支持分块断点续传与自适应 LZ4 压缩；速率按原始文件大小统计，同时显示实时每秒文件数与正在同步的文件名。
- **完整的 Android 原生体验**：Android 端提供本机离线文件夹同步与跨端联机同步，支持双向、镜像与增量更新、全部七种忽略文件与 `CACHEDIR.TAG` 过滤、「仅差异 / 全部」清单核对，以及同步期间自动保持屏幕常亮。

### 2. 为代码仓库与日常工作区设计的过滤能力

- **七种内置忽略文件**：直接按原工具语法逐层解析 `.gitignore`、`.ignore`、`.rgignore`、`.dockerignore`、`.npmignore`、`.prettierignore`、`.eslintignore`。任一侧命中的路径在两侧均受保护。
- **自动识别 `CACHEDIR.TAG`**：校验标准 43 字节缓存目录签名，自动跳过各类开发工具与系统缓存，无需手动维护冗长的排除清单。
- **兼容原版通配符与临时召回**：保留 FreeFileSync 通配符与按组局部规则；被大小或日期排除的文件可在「已排除项目」面板中勾选并临时纳入当次比较。

### 3. 远程存储与零依赖 MTP 手机同步

- **三平台原生 MTP，无需安装 `libmtp` / `libusb`**：Linux 优先桥接系统 GVFS 挂载（无需卸载手机，不与文件管理器争抢设备），自动回退内核 `usbfs` 纯 Rust PTP/MTP 1.1 协议栈；Windows 直连原生 WPD COM 接口；macOS 通过 `IOKit.framework` 驱动纯 Rust 协议栈，支持 4 GiB 以上大文件。
- **SFTP 多会话并发池**：按 `chan=N` 维护独立 SSH 会话池，校验 `~/.ssh/known_hosts` 主机密钥，支持密钥文件、SSH Agent 与 zlib 压缩，避免单会话串行锁瓶颈。
- **Google Drive 断点续传与在线文档**：支持个人盘、共享云端硬盘与星标文件夹；本机回环 OAuth PKCE 授权并将刷新令牌存入系统凭据库；超过 5 MiB 文件自动断点续传；可选只读跟随跨盘快捷方式（`|shortcuts`）及同账号 Google 在线文档云端同步（`|documents`，带强 ETag 与版本校验）。
- **远程文件外部编辑回写**：`Ctrl+E` 一键调用 `code --wait` 等本地编辑器修改远程文件，退出后自动逐项核验、备份旧版并回写；发生冲突时停止后续写入并保留完整副本与 `sources.json` 清单。

### 4. 默认防呆的文件保护与桌面效率工具

- **写前暂存、句柄复核与写后校验**：更新文件先写入私有临时文件，支持写后逐字节核对（`--verify`），发布前复核源文件与暂存句柄身份后再原子提交；同卷存档提交失败自动尝试回滚，跨卷存档提交前保留原件。
- **默认回收站保护与目录写锁**：新建任务默认将覆盖与删除的文件移到系统回收站（目标不支持回收站时明确提示永久删除），需要归档旧版时可开启保留历史版本；同步时独占创建并续期兼容 FreeFileSync 的 `sync.ffs_lock` 写入锁。
- **同类文件精准识别移动与根路径防误删**：结合两侧独立文件标识（含 Windows 128 位 `FILE_ID_INFO` / ReFS 指纹、FTP `unique` 标识及网络卷内容回退），即使多个文件大小和修改时间完全一致，也能准确识别改名与跨目录移动。实时监视与同步执行前会复核根目录与跟随外部符号链接身份，防止目录掉线或被替换成空目录时触发误删。
- **防误操作默认策略**：双侧比较默认打开「待同步」视图聚焦差异（可一键切至「全部」）；单组增删过大触发目录差异警告并支持自动暂停；命令行与双击任务文件默认只进入预览/编辑，显式指定 `--apply` 才会写入；所有密码、私钥口令与 OAuth 令牌绝不写入任务文件，子进程默认清空全部 `SFS_*` 环境变量。
- **高频桌面辅助**：单侧浏览模式、左右逐行混选 `Ctrl+T` 复制到其他目录、`F2` 编号模板批量改名、目录概览树、系统托盘与任务栏/Dock 进度指示，以及完整可编程命令行（`--json` / `--details` / `--export-csv` / `--realtime` / SMTP 邮件与电源动作）。

## 性能对比

在 Linux（AMD Ryzen 7 H 255、Btrfs NVMe 与 tmpfs）环境下，使用相同 FreeFileSync XML 任务与 FreeFileSync 14.13 进行热缓存批处理实测（五轮中位耗时，单位：毫秒，越低越快，每次完成后均在计时外逐文件校验 SHA-256）：

### 本地复制与内容比较

| 测试盘位 | 文件规模 | ShadowFileSync 复制 | FreeFileSync 复制 | 复制提速 | ShadowFileSync 内容比较 | FreeFileSync 内容比较 | 比较提速 |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| 同一 tmpfs | 4,000 × 1 KiB | **56.70 ms** | 324.34 ms | **5.7×** | **25.50 ms** | 283.59 ms | **11.1×** |
| NVMe → tmpfs | 8 × 16 MiB | **50.94 ms** | 265.06 ms | **5.2×** | **45.40 ms** | 251.53 ms | **5.5×** |
| 同一 NVMe | 2,000 × 4 KiB | **197.92 ms** | 323.53 ms | **1.6×** | **35.14 ms** | 258.45 ms | **7.4×** |
| 同一 NVMe | 512 混合 4 / 320 KiB | **73.52 ms** | 267.41 ms | **3.6×** | **36.75 ms** | 254.77 ms | **6.9×** |
| 同一 NVMe | 4 × 128 MiB | **47.92 ms** | 311.93 ms | **6.5×** | **79.62 ms** | 293.38 ms | **3.7×** |

### 2,000 个同大小同时间文件批量移动（同一 NVMe，含双侧历史写回）

| 程序 | 五轮中位耗时 | 耗时范围 | 速度对比 |
| --- | ---: | ---: | ---: |
| **ShadowFileSync** | **214.73 ms** | 196.04 – 219.38 ms | **1.4×** |
| FreeFileSync 14.13 | 291.56 ms | 285.88 – 296.37 ms | 1.0× |

### 提速来自哪里

1. **纯原生命令行启动**：批处理无需拉起图形框架或 X11 显示会话，进程启停开销极低。
2. **存储介质自动探测与自适应并发**：自动区分机械盘、SSD、NVMe、内存盘、网络共享及是否同盘，动态匹配线程数（1–8 路）与每路缓冲（512 KiB – 8 MiB），避免机械盘随机寻道抖动，充分利用 NVMe 并发带宽。
3. **内核零拷贝与写时复制**：按平台优先调用 Linux 同卷 Btrfs `FICLONE`（4 KiB – 256 MiB）、Linux 内核复制、macOS `fcopyfile` 与 Windows 区块克隆，不支持时平滑回退缓冲读写。
4. **小文件批量合并刷盘与线程池复用**：Linux 本地小文件按批次合并刷盘（上限 2,048 文件或 128 MiB），并在同轮多组任务间复用卷探测缓存、已编译过滤器与工作线程池。
5. **XXH3-128 运行时 SIMD 与双侧并行读取**：原生内容比较采用 XXH3-128 摘要，大文件在跨盘或双侧固态条件下并行读取两端。

> 注：数据为 Linux 热缓存批处理实测，计时包含进程启停与日志，每次完成后均在计时外逐文件校验 SHA-256；同卷 Btrfs 大文件受益于写时复制。

## 与 FreeFileSync 对比

| 对比项 | ShadowFileSync | FreeFileSync 14.13 |
| --- | --- | --- |
| **开源许可与完整度** | `MIT OR Apache-2.0` 双许可，全部功能免费开放 | GPLv3 源码发布；自动更新、便携版、免交互安装等部分特性绑定捐赠版 |
| **平台与跨端联机** | Linux / macOS / Windows 桌面与 CLI + Android 原生应用，支持双向 TLS 1.3 局域网联机与手机本机离线同步 | 仅提供桌面版，连接手机依赖 MTP 或第三方 SFTP/FTP 服务 |
| **批处理运行方式** | 单二进制无头 CLI，服务器与脚本直接运行 | Linux 批处理依赖桌面显示会话（无头环境常需 `xvfb-run`） |
| **开发者过滤规则** | 原生七种忽略文件（`.gitignore` / `.ignore` / `.rgignore` / `.dockerignore` / `.npmignore` / `.prettierignore` / `.eslintignore`）+ `CACHEDIR.TAG` | 需手动维护通配符，无逐层忽略文件与缓存签名支持 |
| **镜像删除保护** | 仅移除已清空目录，保护目录内已排除的文件 | 删除目标目录时递归移除目录内全部内容（含已排除文件） |
| **MTP 手机同步** | 零 `libmtp`/`libusb` 依赖；Linux 直接桥接 GVFS 不抢占挂载 | 依赖 libmtp 等外部接口；Linux 下易与桌面文件管理器冲突 |
| **远程编辑与云端** | 支持 `Ctrl+E` 远程文件编辑回写、Google 在线文档同步（`\|documents`）、>5 MiB 断点续传与 SFTP 独立连接池 | 远程侧重文件传输；默认跳过 Google 在线文档 |
| **命令行默认预览** | 命令行与文件关联默认预览/编辑，显式 `--apply` 写入；支持结构化 `--json` 报告 | 打开 `.ffs_batch` 直接执行同步 |

## 净室开发原理

ShadowFileSync 通过 **「一调度 + 双隔离子 Agent」** 的净室开发流程独立编写完成：

1. **调度 AI Agent（协调与验收）**：拆解功能清单、在两个子 Agent 之间传递纯文本需求说明，并通过自动化测试与对照脚本验证最终结果。
2. **观察研究子 Agent（只看参考，不写代码）**：运行并分析 FreeFileSync 的界面交互、配置文件结构（`.ffs_gui` / `.ffs_batch` / `.ffs_real` / `GlobalSettings.xml`）、v11 同步数据库及异常情况下的同步行为，输出独立的纯文本功能规格。
3. **代码编写子 Agent（只读规格，隔离源码）**：运行在无法直接读取 FreeFileSync 源代码的隔离环境中，仅依据纯文本功能规格，用 Rust、CPUI 与各平台原生系统接口从零编写代码与测试。

正因为采用净室隔离与独立的 Rust 架构，ShadowFileSync 并非逐行翻译版：它在文件保护默认策略、过滤器扩展、跨端联机、远程协议栈和命令行交互上都做了更贴合现代工作流的设计，具体功能与实现方式会与 FreeFileSync 存在一定差异。

## 快速开始

### 从源码编译桌面版

前置依赖：稳定版 **Rust 1.89+**。Linux 编译另需 C/C++ 工具链、CMake、OpenSSL、D-Bus、Fontconfig、Wayland、xkbcommon 与 `pkg-config`（Debian / Ubuntu）：

```sh
sudo apt-get install -y build-essential cmake libssl-dev libdbus-1-dev pkg-config \
  libfontconfig1-dev libxkbcommon-dev libwayland-dev
```

拉取源码后直接编译启动桌面版：

```sh
cargo run --locked --release
```

在窗口两侧拖入文件夹（或点击路径栏右侧菜单选择局域网联机设备 / FTP / SFTP / Google Drive / MTP），按 `F5` 比较差异，按 `F9` 确认同步。设置环境变量 `SFS_DATA_DIR` 指向同步目录外的绝对路径，即可便携运行。

旧任务中的标准忽略文件会自动转为对应的勾选项。如果旧任务含有自定义文件名或不匹配的语法前缀，程序会停止比较；请在 `F7` 过滤设置中核对并补充必要的排除规则后移除旧设置（移除设置不会删除磁盘上的文件）。

### 从源码编译 Android 版

前置依赖：JDK 17、Android SDK（Platform 36 / Build-Tools 36 / NDK 27）、`cargo-ndk` 与 Rust Android 目标（`aarch64-linux-android`、`x86_64-linux-android`）：

```sh
rustup target add aarch64-linux-android x86_64-linux-android
./scripts/build_android.sh --release
```

脚本会编译双架构 Rust 原生库并打包 R8 压缩后的 APK 到 `android/app/build/outputs/apk/release/app-release.apk`。仓库内置固定的调试签名证书（`android/app/debug.keystore`），本地与 GitHub Actions 构建的 APK 均可直接覆盖升级并保留数据。

### 常用命令行示例

默认仅执行只读比较预览，核对后加上 `--apply` 才会真正写入目标：

```sh
# 预览镜像同步，输出结构化逐项 JSON 报告
shadowfilesync /data/work /mnt/backup --mode mirror --details

# 确认执行镜像同步：开启写后校验 + 自动跳过缓存、.gitignore 和 .dockerignore 排除项
shadowfilesync /data/work /mnt/backup --mode mirror --apply --verify \
  --exclude-caches --exclude-cache-tag --ignore-file .gitignore --ignore-file .dockerignore

# 运行已保存的桌面任务
shadowfilesync --list-tasks
shadowfilesync --task "项目资料备份" --apply --task-log

# 合并多份 FreeFileSync 配置并导出为格式 23 XML
shadowfilesync one.ffs_gui two.ffs_batch --merge --export-ffs combined.ffs_gui

# 兼容 FreeFileSync 退出码（0 成功 / 1 警告 / 2 错误 / 3 取消）
shadowfilesync work.ffs_batch GlobalSettings.xml --apply --ffs-exit-codes --log-dir /mnt/logs

# 实时监视：文件变动静默 5 秒后自动镜像同步
shadowfilesync /data/work /mnt/backup --mode mirror --realtime 5 --apply

# SFTP 远程预览（凭据通过环境变量传入，绝不写入任务或命令行）
SFS_FTP_ACCOUNT='sftp://user@files.example.org:22|keyfile=/home/user/.ssh/id_ed25519' \
  shadowfilesync ./work 'sftp://user@files.example.org/archive|keyfile=/home/user/.ssh/id_ed25519' --details
```

## 开发与验证

```sh
cargo fmt --all --check
cargo clippy --workspace --locked --all-targets -- -D warnings
cargo test --workspace --locked
cargo build --locked --release
```

`scripts/` 目录另提供 Android 构建（`build_android.sh`）、FreeFileSync 互操作（`check_ffs.py`）、FTP/SFTP 回环（`check_ftp.py` / `check_sftp.py`）、取消与实时监视（`check_cancel.py` / `check_realtime.py`）及桌面自动化（`check_desktop.py`）等脚本。

## 许可证与署名

ShadowFileSync 采用 **`MIT OR Apache-2.0`** 双重开源许可，详见 [LICENSE-MIT](LICENSE-MIT) 与 [LICENSE-APACHE](LICENSE-APACHE)。

界面矢量图标来自 [Lucide](https://lucide.dev/)，编译期转换为 CPUI 图标资源，许可与署名见 [icons/LICENSE-LUCIDE](icons/LICENSE-LUCIDE)。
