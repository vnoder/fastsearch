# Issue #1 调研：ReFS 磁盘格式支持

> 结论先行：Issue #1 标题「缺少refs磁盘格式的支持00」正文为空，owner 评论「可以转入开发」。
> 调研后确认「refs」= **ReFS（Resilient File System）**。社区有两条路线：
>
> - **路线 A（在线卷，改动小）**：继续走 Win32 FSCTL，只是把 USN 记录从 V2 升级到 V3、FRN 从 64 位升到 128 位。适合本仓库现有架构（MFT + USN 增量索引）。
> - **路线 B（离线镜像解析，改动大）**：直接解析 ReFS on-disk 格式（boot / SUPB / CHKP / Minstore B+tree / container）。适合 Issue 字面上的「磁盘格式」若指离线镜像支持。

---

## 0. 版本调研：只支持最新版（2026-11 结论）

ReFS 版本号是 `major.minor` 打包值，位于 VBR 偏移 `0x28`，随格式化它的 Windows 版本走：

| 版本 | 对应系统 | 备注 |
|---|---|---|
| 1.1 | Windows Server 2012 | 初版 |
| 1.2 | Windows 8.1 / Server 2012 R2 / Win10 1507–1607 | 传统 v1 |
| 2.0 / 2.2 | Server 2016 TP / Win10 预览 | 未正式发布，已不可挂载 |
| 3.0 / 3.1 | Server 2016 TP / Server 2016 RTM | 3.x 起点 |
| 3.2 / 3.3 | Win10 1703 / 1709、Server 1703/1709 | 支持去重（Server） |
| 3.4 | Win10 1803、**Server 2019** | 长期支持版本基线 |
| 3.5 / 3.6 | Win11 预览 | 新增硬链接（仅新格式化卷） |
| 3.7 | **Win11 21H2、Server 2022** | 文件级快照（Server 2022） |
| 3.9 | Win11 22H2 | LZ4/ZSTD 压缩 |
| 3.10 | Win11 23H2 | 紧凑页引用、声明 CRC64 |
| **3.14** | **Win11 24H2 / 25H2、Server 2025、Azure Local 23H2** | **当前最新正式版**：CRC64 强制校验、间接根列表、EFS |
| 3.15 | Server vNext Insider build 29531 / Canary 27954 | 仅预览，**没有任何公开卷格式化为 3.15** |

结论：

1. **目标版本 = ReFS 3.14**（唯一在售 GA 版本；Win11 24H2/25H2 + Server 2025 都格式化为 3.14）。
2. 在线支持**不需要按 3.x 小版本写分支**：`USN_RECORD_V3` 自 Windows 8 / Server 2012 起就是稳定接口，卷格式从 3.4 到 3.14 的变化只影响 on-disk 结构（离线解析才需要区分），不影响 `FSCTL_ENUM_USN_DATA` / `FSCTL_READ_USN_JOURNAL` 的返回契约。
3. 旧卷在 Win11 上被挂载时会被**就地升级**，VBR 版本直接写成 3.14，所以在线看到的绝大多数卷都报 3.14；但结构可能仍是旧版（`CHKP` 标志位可区分）——这同样只影响离线解析。
4. 版本号只用于**探测 + 日志/提示**（`GetVolumeInformation` 拿文件系统名，VBR `0x28` 或 `fsutil fsinfo refsinfo` 拿版本），不参与索引逻辑分支。

> 依据：[forefst Version Evolution](https://xbpt.gitlab.io/forefst/concepts/version_evolution/)、[Wikipedia ReFS Versions](https://en.wikipedia.org/wiki/ReFS)、[XenoPanther gist](https://gist.github.com/XenoPanther/15d8fad49fbd51c6bd946f2974084ef8)、[Microsoft ReFS overview](https://learn.microsoft.com/en-us/windows-server/storage/refs/refs-overview)。

---

## 1. 本仓库现状（Observed，读代码确认）

| 位置 | 现状 | 对 ReFS 的影响 |
|---|---|---|
| `src/ntfs_sync.rs:46` | `build_index_from_mft` 用 `FSCTL_ENUM_USN_DATA` 全量枚举 | `MFT_ENUM_DATA_V0` 未声明版本范围；ReFS 需要 `MFT_ENUM_DATA_V1` + `MaxMajorVersion=3` |
| `src/win32_ntfs.rs` | `MftEnumDataV0` / `ReadUsnJournalDataV0` / `parse_usn_buffer` 按 `USN_RECORD_V2` 解析 | ReFS 返回 V3（128-bit ID），V2 布局解析会读错字段 |
| `src/index.rs:62,71,121,506,629` | `PagedFrnMap` 用 `HashMap<u64,…>`；FRN = `(seq << 48) | idx`；`Entry` 16 字节 | 128-bit ReFS File ID 无法直接装入；根哨兵 `NTFS_ROOT_INDEX`（MFT 记录 5）在 ReFS 上不存在 |
| `src/main.rs:17` | `VolumeHandle::open` 只按 NTFS 卷打开 | 需按卷实际文件系统分流 |

核心矛盾：**NTFS 的 64 位 FRN / MFT 序号语义无法表示 ReFS 的 128 位 File ID**，这是改动主线，不是简单换个 FSCTL。

---

## 2. GitHub / 社区项目清单（按可复用度排序）

| 项目 | 技术栈 / 许可 | 状态 | 覆盖的 ReFS 版本与能力 | 对本仓库价值 |
|---|---|---|---|---|
| [libyal/libfsrefs](https://github.com/libyal/libfsrefs) | C，LGPL-3.0，202 stars，2026-11 仍活跃 | experimental；只读支持 **v1**，明确不支持 v2/v3 | 有完整 on-disk 规格文档（boot、SUPB、CHKP、Minstore、对象表、目录项属性）；工具 `fsrefsinfo` | **格式文档首选**；代码只适合 v1，且 LGPL 与 Rust 集成成本高 |
| [docs.rs/librefs](https://docs.rs/librefs/latest/librefs/)（crates.io `librefs` 0.1.0） | Rust，MIT，9.5k 行，2026-08-16 发布，246 次下载 | 0.1.0；`repository` 指向的 [ReFS-Linux/librefs](https://github.com/ReFS-Linux/librefs) 目前 **404**，源码只留在 crates.io tarball | 跨平台 `ReadAt/WriteAt` 后端；boot/SUPB/checksum/CRC32C+CRC64/btree/container/object/metadata/dir/stream/**usn**/upcase/reparse；带 `write` feature | 功能最贴近需求（**唯一带 `usn` 模块的 Rust 库**），但源码不可见、版本极新、维护风险高；可下载 crate 包审读 |
| [SecurityRonin/refs-forensic](https://github.com/SecurityRonin/refs-forensic) / `refs-core` 0.1.0 | Rust，Apache-2.0，2026-07 发布，201 次下载 | v3.x only，非 v3 直接报错；`#![forbid(unsafe_code)]`、100% line coverage、fuzz；作者自评结构元数据仅 Tier-2 | boot VBR、版本检测、SUPB、checkpoint、object table、container 虚拟地址解析、Minstore B+tree、目录遍历；**明确写明 USN 解析是后续阶段** | **离线解析路线最合适的底座**（许可友好、代码质量高、v3 覆盖）；USN 需自己补 |
| [forefst（GitLab）ReFS Forensics Reference](https://xbpt.gitlab.io/forefst/structures/usn_journal/) | Python 工具 + 文档，2026-11-28 更新 | 实测 ReFS 3.4–3.14 语料（43 卷） | **目前最详细的 ReFS v3 USN on-disk 资料**：V3 布局、128-bit File ID、4 KiB 分页、环形日志、OID 0x520 Change Journal、$Max 布局、重名场景、路径解析陷阱 | **实现 USN 离线解析的必读参考**（非 GitHub，但证据最扎实） |
| [microsoft/BuildXL](https://github.com/microsoft/BuildXL/blob/main/Public/Src/Utilities/Native/IO/Windows/FileSystem.Win.cs) | C#，MIT，微软生产代码 | 活跃 | `ReadFileUsnData.NtfsAndReFSCompatible = { MinMajorVersion=2, MaxMajorVersion=3 }`；同时定义 `NativeUsnRecordV2`（0x40）与 `NativeUsnRecordV3`（0x50，含两个 `FileId`），按 major version 分流 | **路线 A 的权威工程范例**：证明生产环境用版本范围兼容 NTFS/ReFS |
| [unsound/openrefs](https://github.com/unsound/openrefs)、[Dafti/pyrefs](https://github.com/Dafti/pyrefs) | C / Python |  immature；pyrefs 只测过 v1.1 | 基础读取函数 | 参考价值低 |
| [wxtla](https://docs.rs/wxtla/latest/src/wxtla/filesystems/refs/parser.rs.html) | Rust | 最小 ReFS v1 解析器 | boot / metadata block header v1/v3 / checkpoint | 可借用 v1/v3 头定义常量 |

> GitHub 搜索「ReFS parser」会混入大量 JSON Schema `$ref` 项目，与文件系统无关，已排除。

---

## 3. 微软官方口径（关键事实，Observed）

1. [`MFT_ENUM_DATA_V1`](https://learn.microsoft.com/en-us/windows-hardware/drivers/ddi/ntifs/ns-ntifs-mft_enum_data_v1)：「for ReFS volumes」, `MaxMajorVersion=3` 时 `FSCTL_ENUM_USN_DATA` 返回 V2 或 V3 记录。
   ⚠️ 但 [Win32 `FSCTL_ENUM_USN_DATA`](https://learn.microsoft.com/en-us/windows/win32/api/winioctl/ni-winioctl-fsctl_enum_usn_data) 页面仍写「volume must be NTFS」——两处文档冲突，**上线前必须在真实 ReFS 卷实测**（`fsutil fsinfo volumeinfo X:` / 试跑枚举）。
2. [`READ_USN_JOURNAL_DATA_V1`](https://learn.microsoft.com/en-us/windows/win32/api/winioctl/ns-winioctl-read_usn_journal_data_v1) 引入原因就是「支持 ReFS 的 128-bit file identifiers」；`READ_FILE_USN_DATA` 文档明确 `MaxMajorVersion >= 3` 才能拿到 ReFS 128-bit ID。
3. [`USN_RECORD_V3`](https://learn.microsoft.com/en-us/windows/win32/api/winioctl/ns-winioctl-usn_record_v3)：`FileReferenceNumber` / `ParentFileReferenceNumber` 均为 `FILE_ID_128`；最小记录 0x50 字节，按 8 字节对齐，按 `RecordLength` 步进。
4. [MS-FSA](https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-fsa/4e3695bd-7574-4f24-a223-b4679c065b63)：USN journal 在所有版本 ReFS 上受支持；ReFS 记录长度按 V3 字段计算。
5. [forefst 实测](https://xbpt.gitlab.io/forefst/structures/usn_journal/)：ReFS 的 USN 记录**全部是 V3**（V2/V4 不会出现）；128-bit File ID 的低 8 字节是目录内序号，高 8 字节是「创建时所在目录」的 OID；父 ID 的序号恒为 0；`$J` 是 4 KiB 分页的**原地环形日志**，记录 USN = 其在 `$J` 中的虚拟字节偏移。

---

## 4. 路线 A：在线卷支持（推荐先做，改动最小）

改造点（具体到文件）：

1. `src/win32_ntfs.rs`
   - 新增 `MftEnumDataV1 { start_frn: u64, low_usn: i64, high_usn: i64, min_major: u16, max_major: u16 }`，`enum_usn_data` 按 `size_of` 分流发送 V0/V1；
   - `ReadUsnJournalDataV1` 同理，`MinMajorVersion=2, MaxMajorVersion=3`；
   - `parse_usn_buffer` 按 `MajorVersion` 分流：2 → `USN_RECORD_V2`（现有），3 → `USN_RECORD_V3`（offset 0x08/0x18 各 16 字节，name length 0x48、offset 0x4A，filename 0x4C）。
2. `src/index.rs`
   - FRN 统一为 `u128`（或做 128→u64 的 intern 表以保持 `Entry` 16 字节和现有检索性能）；
   - `NTFS_ROOT_INDEX=5` 换成「按记录自身 is_dir + 无父」判定根；ReFS 根目录 OID 通常是 0x600，不要硬编码到索引逻辑里；
   - `mft_seq` 字段（FRN 高 16 位）在 ReFS 上语义不同，需与 128-bit ID 解耦。
3. `src/ntfs_sync.rs`
   - 卷类型探测（`GetVolumeInformation` 的文件系统名 == `ReFS`）→ 选择 V1 结构；
   - `query_ntfs_volume_data` 在 ReFS 上可能失败，MFT 容量估算要改用注册表/文件数或 `FSCTL_ENUM_USN_DATA` 动态增长；
   - USN 恢复：ReFS 上 `createjournal` 重开会保留 journal id 但 USN 从 0 重启（forefst 实测），快照里的 `last_usn` 需要额外校验 journal 起止 USN。
4. 验证：`fsutil usn createjournal X: ...`（ReFS 新卷默认无 journal）→ 建文件/改名/删除 → 跑 `fastsearch X: --query xxx` → 与 `fsutil usn queryjournal X:` 对照。

**参考实现**：BuildXL 的 `NativeUsnRecordV3`/`NativeUsnRecordV2` 双布局 + 版本范围请求；forefst 的 V3 字段偏移与环形日志处理。

---

## 5. 路线 B：离线 ReFS 镜像解析（Issue 字面含义）

最小可行组合：

- 底座：**`refs-core`**（Apache-2.0，纯 Rust，v3.x，已有 boot → SUPB → checkpoint → object table → Minstore B+tree → 目录遍历）；
- 格式规格：**libfsrefs 的 asciidoc 文档**（覆盖 v1/v3 头定义）；v1 镜像可借 `wxtla` 常量；
- USN 离线解析：按 **forefst 文档**自己写——OID 0x520 中 `Change Journal` 条目 → `$J` extents → 4 KiB 分页 → V3 记录；`$Max` 取 UsnJournalID / MaximumSize；注意环形日志与 USN 重启。
- 不推荐直接依赖：`libfsrefs`（只 v1 + LGPL）、`librefs`（源码仓库 404、0.1.0、无人验证）；可下载 crates.io tarball 作为“实现参考”，不要直接加依赖。

架构提示：路线 B 走的是「读原始字节 + B+tree 遍历」，与现有「FSCTL 批量枚举 + u64 FRN 稀疏表」的内存布局完全不同，建议独立成 `src/refs_image.rs`，索引层只接收 `(id: u128, parent_id: u128, name, is_dir)` 统一输入，避免把现有热路径改坏（当前最新提交正是 `perf(index)` 优化）。

---

## 6. 范围确认（已由 owner 确认）

- **只做在线 ReFS**：`fastsearch X:` 直接索引本机 ReFS 卷（路线 A）。
- **只支持最新正式版 ReFS 3.14**；3.15 仅预览、无公开卷，不做。
- **离线镜像解析（路线 B）不做**，相关调研仅作为资料保留。

任务拆分见 GitHub issue（由 #1 跟踪）。

---

## 7. 证据状态

- Observed：本地代码读取、GitHub API 元数据、crates.io 元数据、微软文档原文、forefst 文档。
- Inferred：「ReFS 128-bit ID 必须改造 `PagedFrnMap`」——基于代码类型 + USN_RECORD_V3 结构推导。
- Observed（2026-12-01，Hyper-V VHDX / ReFS 3.14 / build 26300）：
  - `FSCTL_QUERY_USN_JOURNAL` 正常；
  - `FSCTL_ENUM_USN_DATA`（V0 和 V1）返回 `ERROR_INVALID_FUNCTION (1)`，ReFS **不支持 MFT 枚举**；
  - `FSCTL_READ_USN_JOURNAL` + `READ_USN_JOURNAL_DATA_V1` 正常，返回 `USN_RECORD_V3`（major=3）。

  因此在线全量建库改为 **USN Journal 回放**，见 issue #7。

---

## 8. 实现状态（2026-12-01，工作区未提交）

| Issue | 状态 | 主要落点 |
|---|---|---|
| #2 卷探测 + FSCTL 分流 | 代码完成；真机确认 ReFS 不支持 ENUM | `VolumeKind`、`MftEnumDataV1`/`ReadUsnJournalDataV1`、ReFS 容量回退、记录版本日志 |
| #3 USN_RECORD_V3 解析 | 代码 + 单测 + 真机完成 | `FileId128`、V3 高低 8 字节、V2 高位补 0、未知版本跳过 |
| #4 索引层 128-bit | 代码 + 单测 + 真机完成 | `FileIdInterner`、快照 v4、ReFS root OID 0x600、compact 回收 interner |
| #5 增量恢复 + 回归 | 代码 + 脚本完成，真机 PASS | USN 重启检测（`last_usn > next_usn`）、`scripts/refs-smoke.ps1` |
| #7 ReFS 枚举架构调整 | 代码 + 真机 PASS | `FSCTL_ENUM_USN_DATA` 在 ReFS 不可用；全量改走递归目录遍历（`FileIdExtdDirectoryInfo`），USN 只做增量追平 |

测试与基准：

- `cargo test`：19 passed（10 单元 + 9 集成）。
- NTFS 回归：原有快照/压缩/路径检索全绿，新增「根 FRN 带序列号」用例。
- ReFS 模拟：128-bit ID 路径解析、文件移动后父目录跟随、快照 interner 恢复、compact 回收、日志重建检测。
- 合成基准（debug，200k 条目）：入库 73 ms，Parent 解析 11 ms，检索 3–7 ms，内存 ~19 MB。

待真机验证：管理员运行 `scripts/refs-smoke.ps1 -Drive <ReFS盘>`，确认：

1. `FSCTL_ENUM_USN_DATA` + `MFT_ENUM_DATA_V1` 在 ReFS 3.14 上可用；
2. 返回记录为 `USN_RECORD_V3`；
3. 全量建库 / 快照增量 / 改名 / 删除 / 新建结果一致。

---

## 9. ReFS 真机验证（2026-12-01）

环境：Hyper-V VHDX（50 GB 动态）、Windows 11 26H2 build 26300、**ReFS 3.14**、CRC64。

探针结果：

| 调用 | 结果 |
|---|---|
| `FSCTL_QUERY_USN_JOURNAL` | OK |
| `FSCTL_ENUM_USN_DATA` V0 | ERR 1 `ERROR_INVALID_FUNCTION` |
| `FSCTL_ENUM_USN_DATA` V1 (2..=3) | ERR 1 `ERROR_INVALID_FUNCTION` |
| `FSCTL_READ_USN_JOURNAL` V1 | OK，410 条 `USN_RECORD_V3` |

架构调整（issue #7）：

- **全量建库 = 递归目录遍历**：用 `GetFileInformationByHandleEx(FileIdExtdDirectoryInfo)` 拿到每个条目的 128-bit `FILE_ID_128`、属性和名称，父 ID 就是当前目录 ID。这样不依赖 USN 日志窗口，历史文件不会丢。
- **USN 只做增量**：遍历前记录 `NextUsn`，遍历结束后回放这段区间的记录，追平遍历期间发生的变更。
- 没有 journal 时仍可完成全量遍历，只是增量恢复不可用（CLI 会告警）。
- 日志回绕不再影响全量结果的完整性，只影响遍历期间变更的追平。

端到端 smoke（`scripts/refs-smoke.ps1`）结果 **PASS**：

- 全量：目录遍历 103 条，`report_099.txt` 命中；
- 增量：改名/删除/新增后读取 34 条，`renamed_000.txt` 保留、`report_001.txt` 消失、`report_109.txt` 可见。

「文件早于 journal」专项（`scripts/refs-prejournal.ps1`）结果 **PASS**：

1. 删除 journal → 创建 5 个文件 → 全量遍历仍找到全部 5 个（`JournalID=0`，告警提示增量不可用）；
2. 用 `FSCTL_CREATE_USN_JOURNAL` 创建 journal → 重建；
3. 改名一个旧文件 + 新增文件 → 快照增量从 USN 0→360 追平：旧文件仍在、改名后的新名称可见、旧名称消失、新增文件可见。

这直接证明：**USN 窗口之外的文件不会丢失**。

复现：

```powershell
# 创建/挂载 ReFS VHDX，保留磁盘
.\scripts\refs-vhdx.ps1 -RunSmoke -Keep -Exe .\target\debug\fastsearch.exe

# 或对已挂载的 ReFS 卷单独跑 smoke
.\scripts\refs-smoke.ps1 -Drive R -Exe .\target\debug\fastsearch.exe
```

清理：

```powershell
Dismount-VHD -Path "$env:TEMP\fastsearch-refs-test.vhdx"
Remove-Item "$env:TEMP\fastsearch-refs-test.vhdx"
```

---

## 10. ReFS 有没有 MFT 等价物？

**磁盘上有，在线 API 没有。**

| 结构 | 作用 | 是否包含普通文件 |
|---|---|---|
| Object Table（root #0/#5） | OID → 对象 B+tree 位置，是 ReFS 里最接近 `$MFT` 的表 | ❌ 只有目录和系统对象；普通文件没有自己的 Object Table 条目 |
| Parent-Child Table（root #4） | 目录 → 目录的父子关系，支持自顶向下遍历 | ❌ 只记录目录到目录/安全映射，不记录普通文件 |
| 每个目录自己的 B+tree | 目录项（文件名、File ID、属性、数据位置） | ✅ 文件是**父目录 B+tree 里的行**，不在任何全局平面表里 |

微软文档里的相关 FSCTL：

- `FSCTL_GET_REFS_VOLUME_DATA`（`0x902D8`）：只返回卷版本、扇区/簇大小、空闲簇等元数据，**不枚举文件**。
- `FSCTL_ENUM_USN_DATA`：文档明确要求 NTFS 卷；ReFS 实测返回 `ERROR_INVALID_FUNCTION`。
- `FSCTL_READ_USN_JOURNAL`：读变更日志，不是全量快照。

所以在线枚举只有两条路：

1. **目录遍历**（当前实现）：`GetFileInformationByHandleEx(FileIdExtdDirectoryInfo)` 逐目录拿 128-bit ID + 名称 + 属性；
2. **直接解析原始卷**：打开 `\\.\X:` 读扇区，按 VBR → SUPB → CHKP → Container Table → Object Table → 各目录 B+tree 走一遍。这等价于离线解析器（libfsrefs / forefst）在线运行，能拿到 Object Table 和 Parent-Child Table，但：

   - 格式未公开、版本碎片化（3.4–3.14 结构有差异）；
   - 卷在运行中持续 CoW 写入，读到的是不一致快照；
   - 实现量远大于目录遍历。

**结论**：ReFS 没有 NTFS `$MFT` 那种「一张平面表扫全卷」的在线接口。目录遍历是微软支持的在线路径；对象表/Parent-Child 表只在离线原始镜像解析里有意义。若后续目录遍历性能不够，再考虑并行遍历或原始卷 B+tree 解析。

---

## 11. Everything 的 ReFS 实现（对照）

本地逆向工程 `D:\craft\everything-rs` 复刻的是 **Everything 1.4.1.1032**：

- 只有 NTFS `$MFT` + USN 路径；
- `engine/elevate.rs::is_ntfs()` 只匹配字符串 `"NTFS"`，ReFS 被判为非 NTFS；
- 非 NTFS 卷走 `engine/index/walk.rs` 的并行目录遍历，walk 出来的 `Item.frn = 0`，没有 ReFS 专用代码；
- 源码中搜索 `ReFS` / `REFS` **零命中**。

Everything **1.5** 才原生支持 ReFS，官方文档与论坛给出的机制是：

- 初始索引：没有 MFT，用 **`FileIdExtdDirectoryInfo`** 爬目录，所以比 NTFS 慢；
- 变更监听：**USN Journal**；
- INI 有 `refs_file_id_extd_directory_info_buffer_size`，默认 **64 KB**；
- 根目录 OID 固定 `0x600`。

这与本项目当前实现一致：`FileIdExtdDirectoryInfo` + 64 KB 缓冲 + USN 增量 + 根 OID 0x600。区别是我们额外把 128-bit ID intern 成 u64 以保持 16 字节 `Entry`，并用快照持久化 interner。

参考：

- <https://www.voidtools.com/en-us/support/everything/indexes/>（ReFS 索引 / USN Journal）
- <https://www.voidtools.com/en-us/support/everything/whats_new/>（Everything 1.5 新增 ReFS Support）
- <https://www.voidtools.com/forum/viewtopic.php?t=17861>（void：「ReFS uses FileIdExtdDirectoryInfo for indexing and the USN Journal for live updates」）

