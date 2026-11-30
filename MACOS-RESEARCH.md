# macOS 磁盘索引支持 调研

> 结论先行：macOS 没有 MFT / USN Journal 的公开对应物，但有等价能力组合：
>
> - **全量枚举** → `getattrlistbulk(2)`：一次系统调用返回成批目录项 + 名称/类型/大小/mtime/fileid，避免逐文件 `stat`。
> - **增量** → **FSEvents**：事件 ID 按卷持久化（`.fseventsd`），可从上次 ID 重放；默认目录粒度合并，配合 `MustScanSubDirs` / `UserDropped` / `KernelDropped` 标志重扫变更子树。
> - **文件 ID** → `ATTR_CMN_FILEID`（64-bit inode）+ 卷 UUID。
> - 纯用户态实现，不需要 kext，也不需要解析 APFS 原始结构；代价是需要 **Full Disk Access（TCC）** 才能覆盖受保护目录。
>
> GitHub 上已有两个架构几乎一致的完整实现可对照：**noahdunnagan/fsearch**（Rust / MIT / 2.2k★）与 **m-borg/see-everything**（C++20 + SwiftUI / MIT）。同语言的 fsearch 应作为首选参考。

---

## 0. 范围（本期）

- **只做 macOS 本机在线索引**：启动卷 `/` 为主，`--volume` 可选外接本地卷；不解析磁盘镜像、不做离线 APFS 恢复。
- 文件系统：**APFS 为主**，HFS+ 尽力兼容（外接盘常见）。
- 最低系统：**macOS 13+**（两个主要参考项目都以 13 为基线；`getattrlistbulk` 自 10.10 起可用，理论上可下探到 11/12，需真机验证）。
- 只做**文件名索引**；内容检索（trigram / grep）沿用现有思路另行评估，不阻塞本期。
- 不引入 App Sandbox；分发方式按「直接下载 + 自行授予 FDA」处理（参考 see-everything / fsearch）。

---

## 1. 参考项目清单（Observed，GitHub API + 源码）

| 项目 | 语言 / 许可 | 活跃度 | 可借鉴点 | 采用建议 |
|---|---|---|---|---|
| [noahdunnagan/fsearch](https://github.com/noahdunnagan/fsearch) | Rust，MIT，**2,243★** | 2026-11 活跃 | 与目标最接近：8M 文件名称查询 ~1ms；`src/walk.rs` 用 rayon + `getattrlistbulk` 全盘并行，不跨 mount、跨 firmlink 只出现一次；`src/fsevents.rs` 目录粒度 FSEvents、event id 可重放、处理 `MUST_SCAN_SUBDIRS` / `USER_DROPPED` / `KERNEL_DROPPED`；`src/index.rs` mmap 名称索引；`src/live.rs` 增量应用 | **首选参考**：同语言、MIT、模块划分可直接对照 |
| [m-borg/see-everything](https://github.com/m-borg/see-everything) | C++20 + Swift，MIT，新项目 | 2026-11 活跃 | Everything 风格：`Scanner.hpp`（`getattrlistbulk` + **APFS firmlink/SSV 跳过清单**）、`FSEventsWatcher.hpp`（`FSEventsGetCurrentEventId()` 断点续传）、`IndexStore.hpp` / `QueryEngine.hpp`；README 自报 2.7M 文件 18.1s 冷扫、60ms 热启动 | **参考跳过清单与事件断点**；性能数字为自报，仅作量级参考 |
| [quivent/getattrlistbulk-rs](https://github.com/quivent/getattrlistbulk-rs) | Rust，MIT / Apache-2.0 双许可，5★ | 2026-08 | 安全封装 `read_dir()` + `RequestedAttributes`，只请求需要的字段；10k 文件 ~10 次 syscall（对比传统 ~20k 次） | **可直接依赖**（0.1.x）；不想引依赖时照其 FFI 布局自写 |
| [notify-rs/notify](https://github.com/notify-rs/notify) | Rust，MIT，3.5k★ | 2026-11 活跃 | 跨平台文件通知，macOS 后端走 FSEvents | 可先用来打通链路；但拿不到卷级 event id / 丢事件标志的完整控制 |
| [PhotonQuantum/fsevent-stream](https://github.com/PhotonQuantum/fsevent-stream) | Rust，MIT，6★ | 2024-10 | 基于 tokio Stream 的 FSEvents 绑定 | 需要精细控制时替换 notify 的候选 |
| [octplane/fsevent-rust](https://github.com/octplane/fsevent-rust) | Rust，MIT，47★ | 2025-11 | 回调式 FSEvents 绑定，API 简单 | 同上，轻量候选 |
| [HyperRays/ESSM](https://github.com/HyperRays/ESSM) | Rust + Elixir + Tauri，MIT，4★ | 2026-09 | 引擎/客户端分层（`findex` + `rust_client`）；默认只扫起始文件系统、不跨 mount；README 明确 FDA 与 APFS Data 卷重复遍历问题 | 参考工程分层与 CLI 选项，非核心 |
| [naaive/orange](https://github.com/naaive/orange) | Rust + Tauri，GPL-3.0，1.8k★ | **2023-10 停更** | 跨平台桌面搜索 UI | 仅 UI/交互参考；GPL 代码不复制 |
| [sist2app/sist2](https://github.com/sist2app/sist2) | C，GPL-3.0，1.3k★ | 2026-11 活跃 | 通用索引器（名称 + 内容 + 缩略图），支持 macOS 构建 | 仅索引格式/内容检索参考；GPL 代码不复制 |
| Spotlight / `mdfind` | 系统内置 | — | 现成索引，可作「兼容模式」回退 | **不作主引擎**：可被 `mdutil -i off` 关闭、支持隐私排除、无法保证覆盖与延迟 |

### 1.1 离线 APFS 解析（本期不做，仅记录）

| 项目 | 语言 / 许可 | 状态 | 用途 |
|---|---|---|---|
| [sgan81/apfs-fuse](https://github.com/sgan81/apfs-fuse) | C++，GPL-2.0，2.1k★ | 2024-08 | 最完整的 APFS 只读驱动，可读加密卷（需密码） |
| [libyal/libfsapfs](https://github.com/libyal/libfsapfs) | C，LGPL-3.0，437★ | 2026-11 活跃 | 库 + `fsapfsinfo` / `fsapfsmount` 工具，带格式文档 |
| [blacktop/go-apfs](https://github.com/blacktop/go-apfs) | Go，Apache-2.0，88★ | 2026-11 活跃 | 纯 Go APFS 解析，适合对照结构 |
| [linux-apfs/linux-apfs-rw](https://github.com/linux-apfs/linux-apfs-rw) | C，GPL-2.0 | 2026-11 活跃 | Linux 内核模块，读写实现参考 |

> 结论：若未来要做「解析 APFS 镜像」，从 `libfsapfs`（文档全）或 `apfs-fuse`（功能全）入手；在线索引不需要它们。

---

## 2. Windows → macOS 能力映射

| 能力 | Windows 现状（本仓库） | macOS 方案 |
|---|---|---|
| 全量枚举 | `FSCTL_ENUM_USN_DATA`（MFT） | `getattrlistbulk(2)` 深度优先 + rayon 并行 |
| 增量 | USN Journal `FSCTL_READ_USN_JOURNAL` | FSEvents，目录粒度 + 重扫；`kFSEventStreamCreateFlagFileEvents` 可选 |
| 断点 | 快照中的 `last_usn` | FSEvents `eventId`（按卷持久化，可从上次重放） |
| 文件 ID | FRN `u64` | `ATTR_CMN_FILEID` `u64` + 卷 UUID（跨卷不唯一） |
| 根 | `NTFS_ROOT_INDEX = 5` | 扫描根路径 `/`；firmlink 会让 `/Users` 等只出现一次 |
| 快照 | 自定义索引快照 | 同左 + `event_id` + 卷 UUID |
| 权限 | 管理员打开卷句柄 | 普通用户 + Full Disk Access（TCC） |
| 大小写 | 不敏感 | APFS 默认不敏感；检索统一 case-fold |
| Unicode | UTF-16 → UTF-8 | APFS 存 UTF-8（保留原字节、比较时归一化不敏感）；HFS+ 为 NFD，需归一化 |

映射要点：**现有 `VolumeIndex` 的检索热路径（arena + Entry + 前缀/子串匹配）可以原样复用**，需要重写的是「数据来源」层（`ntfs_sync.rs` / `win32_ntfs.rs` 的 macOS 对应物），以及 `index.rs` 里对 NTFS 的编译期耦合（`NTFS_ROOT_INDEX`、`frn_index`、48-bit 稀疏表假设）。

---

## 3. 关键差异与坑（实现前必须定案）

1. **TCC / Full Disk Access**
   - 未授权时，Desktop / Documents / Downloads、`~/Library/Mail`、Messages、Safari 等目录会返回 `EPERM`，打开某些目录还会弹隐私授权框并**阻塞**调用。
   - 处理：内置跳过/懒加载表（参考 fsearch 的 `SKIP` / `LAZY`），失败目录记录后继续；CLI 由 Terminal/iTerm 获得 FDA，打包 App 则给 App 授权；可提供打开「系统设置 → 隐私与安全性 → 完全磁盘访问权限」的深链。
   - 验收必须包含「无 FDA 时不崩溃、不卡死」。

2. **APFS firmlink / 密封系统卷（SSV）**
   - `/` 是系统卷 + 数据卷的 firmlink 合并视图；`/System/Volumes/Data` 是同一数据卷的另一个入口，**必须跳过**，否则重复索引。
   - 其余应跳过：`/System/Volumes/{VM,Preboot,Update,xarts,iSCPreboot,Recovery,Hardware,FieldService*}`、`/Volumes`（外接卷另开）、`/dev`、`/net`、`/home`、`/.vol`、`/.Spotlight-V100`、`/.fseventsd`、`/private/var/vm`、Time Machine 快照（`/Volumes/com.apple.TimeMachine.*`）。
   - see-everything 的 `should_skip_path()` 已给出可直接对照的清单。

3. **FSEvents 语义**
   - 默认**目录粒度**并会合并事件；`kFSEventStreamCreateFlagFileEvents` 可拿文件级事件，但量大，v1 建议目录粒度 + 重扫。
   - 高负载/日志被清理时会丢事件：`MustScanSubDirs` / `UserDropped` / `KernelDropped` → 重扫对应子树；`eventId = 0` 等价 `kFSEventStreamEventIdSinceNow`，快照恢复必须存真实 ID。
   - 网络卷（SMB/NFS）不支持 FSEvents；外接本地卷支持，但卷卸载/重挂后 event id 需重新校验。
   - 系统卷只读且 sealed，可只扫一次，后续忽略其事件。

4. **路径重建**
   - 现有索引靠 `parent_frn` 链回溯拼路径；macOS 在 DFS 时天然知道父目录，可直接写 `parent_idx`（目录 slot），比 NTFS 更简单。
   - 硬链接：同一 `fileid` 出现在多个父目录；按「路径条目」建索引（与现有 NTFS 行为对齐需确认）。
   - 快照恢复后父链必须仍然有效（目录被删除时整棵子树标记 dead）。

5. **大小写与 Unicode**
   - APFS 默认大小写不敏感；HFS+ 名称是 NFD。检索需 case-fold；要与 Finder 一致时先做 NFC/NFD 归一化再比较。
   - 现有按字节子串匹配对中文可用，但归一化差异（é 的两种写法）会漏；作为已知限制记录，后续加归一化开关。

6. **卷与挂载**
   - 默认只索引启动卷（与 fsearch / ESSM 一致）；`--volume` 显式指定外接卷。
   - 卷身份用 `statfs` / `getmntinfo` 的 `f_fstypename`（`apfs` / `hfs`）+ 卷 UUID；快照绑定 UUID，防止换盘后错配。

7. **权限与分发**
   - 非 App Store 分发最简单；App Sandbox 下无法全盘读，需要临时例外 entitlement，不建议。
   - 公证（notarization）与 hardened runtime 对 FSEvents/getattrlistbulk 无影响。

---

## 4. 本仓库改造点（代码级）

1. **`Cargo.toml`**
   - `[target.'cfg(target_os = "macos")'.dependencies]`：`libc`（必需）、`rayon`（并行扫描）、`memmap2`（可选，索引 mmap）。
   - `getattrlistbulk = "0.1"` 可直接用；FSEvents 先 `notify`，需要 event id 控制时换 `fsevent-stream` / `fsevent`。
   - Windows 相关代码全部加 `#[cfg(windows)]`，Linux CI 只做 `cargo check`。

2. **`src/lib.rs`**
   - `#[cfg(target_os = "macos")] pub mod macos;`（`scan` / `events` / `volume` 子模块）。
   - `#[cfg(windows)] pub mod ntfs_sync; pub mod win32_ntfs;`。

3. **`src/index.rs`**
   - 解耦 NTFS 专用 import（`NTFS_ROOT_INDEX`、`frn_index`）与 48-bit `PagedFrnMap` 假设。
   - macOS 用 `HashMap<u64, u32>`（fileid → slot）或直接以目录 slot 为父；检索/arena/Entry 布局不动。
   - 快照格式加 `platform` + `volume_uuid` + `event_id` 字段（向后兼容：旧快照按 NTFS 读）。

4. **`src/main.rs`**
   - 卷参数从盘符扩展为路径：`fastsearch /`、`fastsearch /Volumes/Ext`；Windows 分支保持 `fastsearch C:`。
   - `--snapshot` 增加 FSEvents 断点；新增 `--no-events`（只做全量）与 `--skip-protected` 调试开关。

5. **新增 `src/macos/`**
   - `scan.rs`：`getattrlistbulk` DFS、并行、跳过表、符号链接不跟随、mount 不跨越。
   - `events.rs`：FSEvents 流、event id 持久化、丢事件重扫、rename/delete 应用。
   - `volume.rs`：`statfs`/`getmntinfo` 判定与 UUID、FDA 检测与提示。
   - `fda.rs`（可选）：打开系统设置深链。

6. **CI**
   - GitHub Actions 加 `macos-latest` job：`cargo test` + 小目录 e2e（扫描 → 查询 → 改名 → 再查询）。
   - Windows job 保持；`cargo check --target x86_64-apple-darwin` 可在 Linux 上做编译检查（链接需 macOS）。

---

## 5. 分阶段任务

- [ ] **1/4 调研与方案定稿**（本 issue）：参考项目确认、范围/风险定案。
- [ ] **2/4 全量扫描**：`getattrlistbulk` DFS + 跳过表 + 索引构建 + 快照落盘/加载。
- [ ] **3/4 增量**：FSEvents 断点续传、丢事件重扫、rename/delete/新建处理。
- [ ] **4/4 CLI / 打包 / CI**：路径参数、FDA 提示、macOS runner、基准与 README。

---

## 6. 验收标准（建议）

| 项 | 目标 |
|---|---|
| 冷扫 | M 系列 Mac，≥2M 文件 ≤60s（参考：see-everything 18.1s / 2.7M，fsearch 0.18–1.2s / 文件夹，均为自报） |
| 热启动 | 加载快照 + 追平事件 ≤1s |
| 查询 | ≥1M 条目 P50 ≤20ms，Windows 现有基准不退化 |
| 正确性 | 与 `find / -xdev`（应用同一跳过表）条目数误差 <0.1% |
| 增量 | 新建 / 改名 / 删除 ≤1s 可见；重启后从 event id 续传；日志丢失时自动全量重扫 |
| 权限 | 无 FDA 不崩溃、跳过受保护目录并提示 |
| 平台 | macOS 13+，Apple Silicon + Intel |

---

## 7. 证据状态

- **Observed**：本仓库代码（`src/index.rs` / `src/ntfs_sync.rs` / `src/win32_ntfs.rs`）；参考项目 README 与源码（`walk.rs`、`fsevents.rs`、`Scanner.hpp`、`FSEventsWatcher.hpp`）；GitHub API 元数据（stars / license / pushed_at）。
- **Inferred**：FSEvents event id 在重启 / 日志清理后的可重放范围；现有 `VolumeIndex` 复用程度；硬链接路径条目与 NTFS 行为是否一致。
- **Assumed / 待验证**：`getattrlistbulk` 在 TCC 保护目录下的具体 errno 与弹窗行为；APFS 名称归一化对检索漏配的影响；外接卷重挂后 event id 的有效性。验证方式：真机（Apple Silicon + Intel）跑扫描 / 改名 / 重启 / 拔盘用例并记录。
